import Foundation
import NurVoiceKit
import UIKit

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
    private var registering = false
    private var nextToken: String?
    /// Hands the handle (or nil: no pushes) and its gateway to the active
    /// node (`PUT /v1/push` through the core).
    var toNode: (String?, String?) async -> Void = { _, _ in }
    /// How the registration stands after each step that can fail.
    var onStand: (PushStand) -> Void = { _ in }

    init(settings: @escaping () -> AppSettings, update: @escaping (AppSettings) -> Void) {
        self.settings = settings
        self.update = update
    }

    /// Tells the active node the current handle; after connecting, since
    /// the node may be a new one or may have lost it.
    func handOverToNode() async {
        let s = settings()
        guard s.pushViaConnect, let handle = s.currentPushHandle else { return }
        await toNode(handle, s.effectiveConnectURL)
    }

    /// Asks iOS for a device token if push via Connect is wanted.
    func registerIfWanted() {
        let s = settings()
        guard s.pushViaConnect, s.effectiveConnectURL != nil else { return }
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
        func stillWanted() -> Bool {
            let current = settings()
            return current.pushViaConnect && current.effectiveConnectURL == gateway
                && current.pushHandle == s.pushHandle
        }
        guard let body = await attestation.prepare(request, registeredToken: s.pushToken),
              stillWanted() else { return }
        do {
            let req = try Connect.registerRequest(base: base, body: body)
            let (data, response) = try await URLSession.shared.data(for: req)
            guard let http = response as? HTTPURLResponse, (200..<300).contains(http.statusCode) else {
                let code = (response as? HTTPURLResponse)?.statusCode ?? 0
                if code == 403, APIErrorBody.parse(data)?.param == "attestation" {
                    await attestation.rejected(body)
                }
                guard stillWanted() else { return }
                onStand(.nichtAngemeldet(String(localized: "connect answers \(code)")))
                return
            }
            let reg = try JSONDecoder().decode(Connect.Registered.self, from: data)
            guard stillWanted() else { return }
            var current = settings()
            current.pushHandle = reg.handle
            current.pushToken = token
            current.pushGateway = gateway
            update(current)
            await attestation.registered(body)
            await handOverToNode()
        } catch {
            // Push is optional: the result long poll and local notices still work.
            guard stillWanted() else { return }
            onStand(.nichtAngemeldet(userMessage(error)))
        }
    }

    /// Removes the registration (push turned off in the settings).
    func unregister() async {
        var s = settings()
        guard !s.pushActive, let handle = s.pushHandle else { return }
        let base = s.pushGateway.flatMap(URL.init(string:))
        s.pushHandle = nil
        s.pushToken = nil
        s.pushGateway = nil
        update(s)
        onStand(.unbekannt)
        await toNode(nil, nil)
        if let base {
            _ = try? await URLSession.shared.data(for: Connect.unregisterRequest(base: base, handle: handle))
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

/// The push handle and the APNs token it was issued for, in the keychain
/// (this device only, readable after the first unlock): whoever holds the
/// handle can wake this phone and remove its registration.
enum PushSecrets {
    private static let store = KeychainSecretStore(service: (Bundle.main.bundleIdentifier ?? "nurvoice") + ".push")
    struct Registration: Codable {
        let handle: String
        let token: String?
        let gateway: String?
    }

    static func load() -> Registration? {
        if let data = try? store.get(key: "registration") {
            return try? JSONDecoder().decode(Registration.self, from: data)
        }
        // Older versions didn't record the issuing gateway. Request a new
        // handle rather than disclosing the old one to a possibly new server.
        guard let data = try? store.get(key: "handle"), let handle = String(data: data, encoding: .utf8),
              !handle.isEmpty else { return nil }
        let token = (try? store.get(key: "token")).flatMap { String(data: $0, encoding: .utf8) }
        return Registration(handle: handle, token: token, gateway: nil)
    }

    /// Keep the handle and its issuing gateway in a single keychain update.
    @discardableResult
    static func save(handle: String?, token: String?, gateway: String? = nil) -> Bool {
        do {
            if let handle {
                let record = Registration(handle: handle, token: token, gateway: gateway)
                try store.set(key: "registration", value: JSONEncoder().encode(record))
            } else {
                try store.delete(key: "registration")
            }
            try store.delete(key: "handle")
            try store.delete(key: "token")
            return true
        } catch {
            return false
        }
    }
}
