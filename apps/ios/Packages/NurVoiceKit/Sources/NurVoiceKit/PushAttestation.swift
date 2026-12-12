import Foundation
#if canImport(CryptoKit)
import CryptoKit
#endif

extension Connect.Register {
    /// The gateway hashes the lowercase hex string, not the raw APNs bytes.
    public var clientData: Data { Data("\(token.lowercased())\n\(topic)".utf8) }

    public func stillWanted(at gateway: String, in settings: AppSettings) -> Bool {
        settings.pushViaConnect && settings.effectiveConnectURL == gateway && settings.currentPushHandle == previous
    }

    /// A failed proof upgrade doesn't invalidate the existing registration.
    public func reportFailure(at gateway: String, in settings: AppSettings) -> Bool {
        stillWanted(at: gateway, in: settings) && (previous == nil || settings.pushToken != token)
    }
}

#if canImport(CryptoKit)
public func appAttestHash(_ clientData: Data) -> Data {
    Data(SHA256.hash(data: clientData))
}
#endif

public protocol AppAttesting: Sendable {
    var isSupported: Bool { get }
    func generateKey() async throws -> String
    func attest(keyID: String, clientData: Data) async throws -> Data
}

/// Only this DeviceCheck error allows retrying with the same key and hash.
public struct AppAttestUnavailable: Error {
    public init() {}
}

public protocol AttestKeyStore: Sendable {
    func load() throws -> Data?
    func save(_ data: Data?) throws
}

/// One installation key. Connect v1 needs a fresh attestation if the APNs
/// binding changes; it doesn't accept assertions from an already certified key.
public actor PushAttestation {
    private struct Key: Codable {
        let id: String
        let installation: String
        let platform: Connect.Platform
        let clientData: Data
        var sent = false
    }

    private let service: any AppAttesting
    private let store: any AttestKeyStore
    private let installation: String
    private var retryAfter = Date.distantPast
    private var delay: TimeInterval = 60
    // Keep an unsent object in memory across transport failures, never on disk.
    private var pending: (key: Key, proof: String)?

    public init(service: any AppAttesting, store: any AttestKeyStore, installation: String) {
        self.service = service
        self.store = store
        self.installation = installation
    }

    /// Called serially on APNs callbacks (including each foreground entry).
    /// An existing handle needs one upgrade, not a new POST on every failure.
    public func prepare(_ request: Connect.Register, registeredToken: String?,
                        now: Date = Date()) async -> Connect.Register? {
        let current = request.previous != nil && request.token == registeredToken
        let fallback = current ? nil : request
        guard service.isSupported, now >= retryAfter else { return fallback }
        var body = request
        do {
            let saved = try store.load().flatMap { try? JSONDecoder().decode(Key.self, from: $0) }
            let key: Key
            if let saved, saved.installation == installation,
               saved.platform == request.platform, saved.clientData == request.clientData,
               !saved.sent || current {
                if saved.sent { return nil }
                key = saved
            } else {
                pending = nil
                key = Key(id: try await service.generateKey(), installation: installation,
                          platform: request.platform, clientData: request.clientData)
                try store.save(JSONEncoder().encode(key))
            }
            if let pending, pending.key.id == key.id {
                body.attestation = pending.proof
            } else {
                let object: Data
                do {
                    object = try await service.attest(keyID: key.id, clientData: key.clientData)
                } catch {
                    if !(error is AppAttestUnavailable) { try store.save(nil) }
                    throw error
                }
                let proof = object.base64EncodedString()
                pending = (key, proof)
                body.attestation = proof
            }
            return body
        } catch {
            backOff(now)
            return fallback
        }
    }

    /// A fallback registration must not suppress the next attestation attempt.
    public func registered(_ body: Connect.Register) {
        guard var key = pending?.key, body.attestation == pending?.proof else { return }
        key.sent = true
        try? store.save(JSONEncoder().encode(key))
        pending = nil
        delay = 60
        retryAfter = .distantPast
    }

    public func rejected(_ body: Connect.Register, now: Date = Date()) {
        guard let proof = body.attestation, proof == pending?.proof else { return }
        pending = nil
        try? store.save(nil)
        backOff(now)
    }

    private func backOff(_ now: Date) {
        retryAfter = now.addingTimeInterval(delay)
        delay = min(delay * 2, 3600)
    }
}
