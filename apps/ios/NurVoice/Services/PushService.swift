import Foundation
import NurVoiceKit
import UIKit

extension KeychainSecretStore: PushSecretStore {}

/// Registration with a NurVoice Connect push gateway. The app gives the
/// gateway its APNs token and gets an anonymous handle; only the handle
/// goes to the node, which then asks the gateway to "wake handle X". No
/// account and no content: pushes are either silent or a fixed text key.
@MainActor
final class PushService {
    private let settings: () -> AppSettings
    private let update: (AppSettings) -> Void
    private let attestation = PushAttestation(service: AppleAppAttest(), store: PushAttestKeychain(),
                                              installation: PushAttestKeychain.installation())
    private let secrets = PushSecrets(store: KeychainSecretStore(service: (Bundle.main.bundleIdentifier ?? "nurvoice") + ".push"))
    private var restoration: Task<Bool, Never>?
    private var cleanupAfter = Date.distantPast
    private var registering = false
    private var nextToken: String?
    private var clearPending = false
    private let nodeSync = PushNodeSync()
    var activeNode: () -> String? = { nil }
    /// Hands the handle (or nil: no pushes) and its gateway to the active
    /// node (`PUT /v1/push` through the core). True only on acknowledgement.
    var toNode: @MainActor (String?, String?) async -> Bool = { _, _ in false }
    var pairedGateways: () -> [String] = { [] }
    /// How the registration stands after each step that can fail.
    var onStand: (PushStand) -> Void = { _ in }

    init(settings: @escaping () -> AppSettings, update: @escaping (AppSettings) -> Void) {
        self.settings = settings
        self.update = update
    }

    /// APNs, connection and settings callbacks can all race the first read.
    private func restore() async -> Bool {
        if let restoration { return await restoration.value }
        let task = Task { () -> Bool in
            do {
                let saved = try await secrets.restore(fileHandle: settings().pushHandle)
                var current = settings()
                if current.pushHandle != nil || saved != nil {
                    current.pushHandle = saved?.handle
                    current.pushGateway = saved?.gateway
                    current.pushToken = saved?.token
                    update(current)
                }
                return true
            } catch {
                // A locked keychain isn't an empty one. Retry on activation.
                return false
            }
        }
        restoration = task
        let loaded = await task.value
        if !loaded { restoration = nil }
        return loaded
    }

    func resume() async {
        guard settings().pushViaConnect else { await unregister(); return }
        if await restore(), settings().currentPushHandle != nil { cleanUpLegacy() }
    }

    /// Tells the active node the current handle; after connecting, since
    /// the node may be a new one or may have lost it.
    func handOverToNode() async {
        if settings().pushActive, !(await restore()) { return }
        await nodeSync.refresh(settings: settings, activeNode: activeNode, send: toNode)
    }

    /// Asks iOS for a device token if push via Connect is wanted.
    func registerIfWanted() {
        Task { await resume() }
        guard settings().pushActive else { return }
        UIApplication.shared.registerForRemoteNotifications()
    }

    /// From `application(_:didFailToRegisterForRemoteNotificationsWithError:)`.
    func didFail(_ text: String) {
        onStand(.nichtAngemeldet("apple: \(text.lowercased())"))
    }

    /// From `application(_:didRegisterForRemoteNotificationsWithDeviceToken:)`.
    func didReceive(deviceToken: Data) async {
        // Serialize callbacks through both Apple and Connect, keeping token rotations.
        nextToken = hexString(deviceToken)
        guard !registering else { return }
        registering = true
        defer { registering = false }
        guard await restore() else { return }
        while let token = nextToken {
            nextToken = nil
            await register(token: token)
        }
    }

    private func register(token: String) async {
        let s = settings()
        guard s.pushViaConnect, let gateway = s.effectiveConnectURL,
              let base = URL(string: gateway) else { return }
        let request = Connect.Register(
            platform: Self.platform, channel: .device, token: token,
            topic: Bundle.main.bundleIdentifier ?? "", previous: s.currentPushHandle
        )
        guard let body = await attestation.prepare(request, registeredToken: s.pushToken),
              body.stillWanted(at: gateway, in: settings()) else { return }
        do {
            let req = try Connect.registerRequest(base: base, body: body)
            let (data, response) = try await URLSession.shared.data(for: req)
            guard let http = response as? HTTPURLResponse, (200..<300).contains(http.statusCode) else {
                let code = (response as? HTTPURLResponse)?.statusCode ?? 0
                if code == 403, APIErrorBody.parse(data)?.param == "attestation" {
                    await attestation.rejected(body)
                }
                guard body.reportFailure(at: gateway, in: settings()) else { return }
                onStand(.nichtAngemeldet(String(localized: "connect answers \(code)")))
                return
            }
            let reg = try JSONDecoder().decode(Connect.Registered.self, from: data)
            var candidate = settings()
            guard body.stillWanted(at: gateway, in: candidate) else {
                // Push was turned off or the gateway changed during the POST.
                if !candidate.pushActive || reg.handle != body.previous { await remove(reg.handle, from: base) }
                return
            }
            candidate.pushHandle = reg.handle
            candidate.pushToken = token
            candidate.pushGateway = gateway
            do {
                try await secrets.save(candidate)
            } catch {
                // Compensate a new POST if even the retries failed. A rotation
                // can return the existing handle, which must remain usable.
                if reg.handle != body.previous { await remove(reg.handle, from: base) }
                throw error
            }
            var current = settings()
            guard body.stillWanted(at: gateway, in: current) else {
                // A settings change can also race the keychain write itself.
                if !current.pushActive || reg.handle != body.previous { await remove(reg.handle, from: base) }
                let latest = settings()
                try await secrets.save(latest.pushActive ? latest : AppSettings())
                return
            }
            current.pushHandle = reg.handle
            current.pushToken = token
            current.pushGateway = gateway
            clearPending = false
            update(current)
            cleanUpLegacy()
            if let previous = s.pushHandle, let issuer = s.pushGateway, issuer != gateway,
               let old = URL(string: issuer) {
                Task { await remove(previous, from: old) }
            }
            await attestation.registered(body)
            await handOverToNode()
        } catch {
            // Push is optional: the result long poll and local notices still work.
            guard body.reportFailure(at: gateway, in: settings()) else { return }
            onStand(.nichtAngemeldet(userMessage(error)))
        }
    }

    /// Removes the registration (push turned off in the settings).
    func unregister() async {
        guard !settings().pushActive else { return }
        onStand(.unbekannt)
        // The PC may still hold an old target even with no local handle,
        // an unavailable keychain or a gateway that predates sealed DELETE.
        await handOverToNode()
        guard await restore() else { return }
        var s = settings()
        guard !s.pushActive else { return }
        cleanUpLegacy()
        let handle = s.pushHandle
        let base = s.pushGateway.flatMap(URL.init(string:))
        guard handle != nil || registering || clearPending else { return }
        s.pushHandle = nil
        s.pushToken = nil
        s.pushGateway = nil
        update(s)
        do {
            try await secrets.save(s)
            clearPending = false
        } catch {
            // Retry the local clear on activation without delaying the DELETE.
            clearPending = !settings().pushActive
        }
        if let handle, let base { await remove(handle, from: base) }
    }

    private func remove(_ handle: String, from base: URL) async {
        _ = try? await URLSession.shared.data(for: Connect.unregisterRequest(base: base, handle: handle))
    }

    /// Only try known Connect addresses. An older gateway won't accept the
    /// sealed DELETE yet; keep it in the keychain and retry on activation.
    private func cleanUpLegacy() {
        guard Date() >= cleanupAfter else { return }
        cleanupAfter = .distantFuture
        Task {
            do {
                let s = settings()
                let known = [s.effectiveConnectURL, s.pushGateway, BuildConfig.connectURL].compactMap { $0 } + pairedGateways()
                let candidates = Set(known.compactMap(AppSettings.normalizedURL).compactMap(URL.init(string:)))
                guard !candidates.isEmpty else { cleanupAfter = .distantPast; return }
                let pending = try await secrets.cleanupBatch()
                for handle in pending {
                    for base in candidates {
                        let deletion = try LegacyPushDeletion(handle: handle)
                        guard let (data, response) = try? await URLSession.shared.data(for: deletion.request(base: base)),
                              (response as? HTTPURLResponse)?.statusCode == 200, deletion.confirmed(by: data) else { continue }
                        try await secrets.confirmedRemoval(of: handle)
                        break
                    }
                }
                cleanupAfter = Date().addingTimeInterval(3600)
            } catch {
                cleanupAfter = Date().addingTimeInterval(60)
            }
        }
    }

    /// Development builds get sandbox tokens.
    static var platform: Connect.Platform {
        #if DEBUG
        .apnsSandbox
        #else
        .apns
        #endif
    }
}

/// Where the registration for pushes stands: at Apple and Connect (a
/// handle), and whether the active PC took the handle.
enum PushStand: Equatable {
    case unbekannt
    /// Connect gave a handle and the PC took it.
    case angemeldet
    /// A handle exists, but the PC could not be told yet (not reached).
    case pcOffen
    /// Apple or Connect refused or did not answer; the reason in words.
    case nichtAngemeldet(String)
    /// The PC refused the handle (e.g. a gateway it does not allow).
    case abgelehnt(String)
}
