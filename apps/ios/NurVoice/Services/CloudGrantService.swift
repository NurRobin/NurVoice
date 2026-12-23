import CryptoKit
import DeviceCheck
import Foundation
import NurVoiceKit
import StoreKit

/// Gets the cloud's approval ("Zusage") from the gate in NurVoice Connect:
/// App Attest proves the app on this phone is the real one, the App Store
/// receipt (AppTransaction) and the device verification id say whose
/// install it is, the core binds both to the phone's own key and builds the
/// request, the app posts it and hands the answer back.
///
/// Only the main app does this (App Attest does not work in extensions):
/// at the first tap on "cloud", quietly at every start or return to the
/// foreground that finds no approval, one that ends soon or one the gate
/// wants attested again, and in the app's background runs. The share
/// extension uses the stored approval and cannot renew it.
///
/// App Attest does not exist in the simulator (`isSupported` is false):
/// there the cloud is "not available" and nothing here runs.
actor CloudGrantService {
    static let shared = CloudGrantService()

    /// The device can attest at all.
    nonisolated static var isSupported: Bool { DCAppAttestService.shared.isSupported }

    /// A request that is in flight is not started twice. One that is asked
    /// for meanwhile (a purchase) is made once more when the first is done,
    /// since the first may have gone out before it.
    private var running = false
    private var again = false
    /// A "forget" that waits for the request in flight.
    private var waiters: [CheckedContinuation<Void, Never>] = []
    private let store = KeychainSecretStore(service: (Bundle.main.bundleIdentifier ?? "nurvoice") + ".cloud-attest")
    private let stateKey = "state"

    /// An attestation made but not yet answered by the gate. It can be sent
    /// again as it is (the gate's window is 24 h); a key cannot be attested
    /// twice, so once the window is over the key is dropped.
    private static let pendingLifetime: TimeInterval = 20 * 3600

    private struct Pending: Codable {
        var attestation: Data
        var timestamp: Int64
        var appTransaction: String
        var deviceVerificationID: String
    }

    private struct KeyState: Codable {
        var keyID: String
        /// The gate accepted an attestation of this key: assertions from now on.
        var attested = false
        var pending: Pending?
    }

    /// Asks for an approval and returns the core's state after it, or `nil`
    /// when nothing could be asked now (no network, no App Attest, Apple's
    /// proofs not there): the state stays as it was and the next run tries
    /// again.
    func obtain(core: NurVoiceCore) async -> CloudState? {
        guard Self.isSupported else { return nil }
        guard !running else {
            again = true
            return nil
        }
        running = true
        defer { endRun() }
        var state: CloudState?
        repeat {
            again = false
            guard let proofs = await Self.appleProofs() else { return state }
            // the held subscriptions are read for every request: the gate
            // makes the approval a subscription's from them
            let held = await SubscriptionStore.heldTransactions()
            // a second round only when the gate did not know the key an
            // assertion was made with: it attests a new key right away
            for _ in 0..<2 {
                guard let answer = await attempt(core: core, proofs: proofs, transactions: held) else { break }
                state = answer.state
                guard answer.usedAssertion, answer.unknownKey else { break }
            }
        } while again
        return state
    }

    private func endRun() {
        running = false
        let w = waiters
        waiters = []
        for c in w { c.resume() }
    }

    /// The gate has accepted a key of this installation.
    nonisolated var registered: Bool { load()?.attested == true }

    /// Asks the gate to drop what it keeps for this installation, and on a
    /// yes the core forgets the stored approval and this service its App
    /// Attest key (the gate no longer knows it). `false`: nothing happened
    /// (no network, no proof, the gate said no); everything stays as it was.
    /// A grant request in flight is waited for first: it may register the
    /// installation anew, which the forget has to see.
    func forget(core: NurVoiceCore) async -> Bool {
        while running {
            await withCheckedContinuation { waiters.append($0) }
        }
        running = true
        defer { endRun() }
        // no key the gate has accepted: it holds nothing for this install
        guard let s = load(), s.attested else {
            try? core.cloudForgetGrant()
            return true
        }
        guard Self.isSupported, let proofs = await Self.appleProofs() else { return false }
        do {
            let now = Int64(Date().timeIntervalSince1970)
            let data = try core.cloudGrantClientData(deviceVerificationId: proofs.id, appTransactionJws: proofs.jws,
                                                     timestamp: now)
            let assertion = try await DCAppAttestService.shared.generateAssertion(s.keyID, clientDataHash: appAttestHash(data))
            let request = try core.cloudForgetRequest(keyId: s.keyID, assertion: assertion, appTransactionJws: proofs.jws,
                                                      deviceVerificationId: proofs.id, timestamp: now)
            guard let (status, body, _) = await Self.post(request) else { return false }
            try core.cloudForgetAnswer(status: status, body: body)
            drop()
            return true
        } catch {
            return false
        }
    }

    private struct Answer {
        var state: CloudState
        var status: UInt16
        var usedAssertion: Bool
        /// The gate's 401 for a key it does not know.
        var unknownKey: Bool
    }

    /// One request. `nil`: not sent or not answered.
    private func attempt(core: NurVoiceCore, proofs: (jws: String, id: String), transactions: [String]) async -> Answer? {
        do {
            let prepared = try await prepare(core: core, proofs: proofs)
            let request = try core.cloudGrantRequest(
                keyId: prepared.keyID, proof: prepared.proof, appTransactionJws: prepared.jws,
                deviceVerificationId: prepared.id, timestamp: prepared.timestamp, transactions: transactions)
            guard let (status, body, retry) = await Self.post(request) else { return nil }
            let state = try core.cloudGrantAnswer(status: status, body: body, retryAfterS: retry)
            let unknown = CloudWords.isUnknownKey(status: status, body: body)
            record(status: status, unknownKey: unknown)
            return Answer(state: state, status: status, usedAssertion: !prepared.attesting, unknownKey: unknown)
        } catch {
            return nil
        }
    }

    private struct Prepared {
        var keyID: String
        var proof: AppAttestProof
        var timestamp: Int64
        var jws: String
        var id: String
        var attesting: Bool
    }

    private func prepare(core: NurVoiceCore, proofs: (jws: String, id: String)) async throws -> Prepared {
        let service = DCAppAttestService.shared
        var state = load()
        let now = Int64(Date().timeIntervalSince1970)
        if let s = state, let p = s.pending {
            if Double(now - p.timestamp) < Self.pendingLifetime {
                return Prepared(keyID: s.keyID, proof: .attestation(data: p.attestation), timestamp: p.timestamp,
                                jws: p.appTransaction, id: p.deviceVerificationID, attesting: true)
            }
            // the attestation is stale and the key cannot be attested again
            state = nil
        }
        let keyID: String
        if let s = state { keyID = s.keyID } else { keyID = try await service.generateKey() }
        let data = try core.cloudGrantClientData(deviceVerificationId: proofs.id, appTransactionJws: proofs.jws,
                                                 timestamp: now)
        let hash = appAttestHash(data)
        if state?.attested == true {
            let assertion = try await service.generateAssertion(keyID, clientDataHash: hash)
            return Prepared(keyID: keyID, proof: .assertion(data: assertion), timestamp: now, jws: proofs.jws,
                            id: proofs.id, attesting: false)
        }
        let attestation = try await service.attestKey(keyID, clientDataHash: hash)
        save(KeyState(keyID: keyID, attested: false, pending: Pending(
            attestation: attestation, timestamp: now, appTransaction: proofs.jws, deviceVerificationID: proofs.id)))
        return Prepared(keyID: keyID, proof: .attestation(data: attestation), timestamp: now, jws: proofs.jws,
                        id: proofs.id, attesting: true)
    }

    /// What the gate's answer means for the key: accepted (2xx) makes it an
    /// attested key; the 401 that says "unknown key" means the gate does not
    /// know it, so it is dropped and a new one is attested next; any other
    /// answer, other 401s included, keeps the state (an attestation stays
    /// to be sent again).
    private func record(status: UInt16, unknownKey: Bool) {
        if (200..<300).contains(status) {
            guard var s = load() else { return }
            s.attested = true
            s.pending = nil
            save(s)
        } else if unknownKey {
            drop()
        }
    }

    // MARK: Apple's proofs

    private static func appleProofs() async -> (jws: String, id: String)? {
        guard let id = AppStore.deviceVerificationID?.uuidString,
              let transaction = try? await AppTransaction.shared else { return nil }
        // verified or not: the gate checks the signature itself
        return (transaction.jwsRepresentation, id)
    }

    // MARK: the request

    /// The gate is a public HTTPS server: the system's trust applies (the
    /// core's own client pins node certificates and is not used here).
    private static func post(_ request: CloudHttpRequest) async -> (UInt16, Data, UInt64?)? {
        guard let url = URL(string: request.url) else { return nil }
        var r = URLRequest(url: url, timeoutInterval: 20)
        r.httpMethod = request.method
        for h in request.headers { r.setValue(h.value, forHTTPHeaderField: h.name) }
        r.httpBody = request.body
        guard let (data, response) = try? await URLSession(configuration: .ephemeral).data(for: r),
              let http = response as? HTTPURLResponse else { return nil }
        let retry = http.value(forHTTPHeaderField: "Retry-After").flatMap { UInt64($0.trimmingCharacters(in: .whitespaces)) }
        return (UInt16(clamping: http.statusCode), data, retry)
    }

    // MARK: the key's state in the keychain

    private nonisolated func load() -> KeyState? {
        guard let data = try? store.get(key: stateKey) else { return nil }
        return try? JSONDecoder().decode(KeyState.self, from: data)
    }

    private func save(_ s: KeyState) {
        if let data = try? JSONEncoder().encode(s) { try? store.set(key: stateKey, value: data) }
    }

    private func drop() {
        try? store.delete(key: stateKey)
    }
}
