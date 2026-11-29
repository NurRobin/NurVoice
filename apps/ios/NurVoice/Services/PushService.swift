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
        guard s.pushViaConnect, let handle = s.pushHandle else { return }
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
        await register(token: hexString(deviceToken), channel: .device)
    }

    private func register(token: String, channel: Connect.Channel) async {
        var s = settings()
        guard s.pushViaConnect, let base = s.effectiveConnectURL.flatMap(URL.init(string:)) else {
            return
        }
        if channel == .device, s.pushToken == token, s.pushHandle != nil { return }
        let body = Connect.Register(
            platform: Self.platform,
            channel: channel,
            token: token,
            topic: Bundle.main.bundleIdentifier ?? "",
            previous: channel == .device ? s.pushHandle : nil
        )
        do {
            let req = try Connect.registerRequest(base: base, body: body)
            let (data, response) = try await URLSession.shared.data(for: req)
            guard let http = response as? HTTPURLResponse, (200..<300).contains(http.statusCode) else {
                let code = (response as? HTTPURLResponse)?.statusCode ?? 0
                onStand(.nichtAngemeldet(String(localized: "connect answers \(code)")))
                return
            }
            let reg = try JSONDecoder().decode(Connect.Registered.self, from: data)
            if channel == .device {
                s.pushHandle = reg.handle
                s.pushToken = token
                update(s)
                await toNode(reg.handle, s.effectiveConnectURL)
            }
        } catch {
            // Push is optional: the result long poll and local notices still work.
            onStand(.nichtAngemeldet(userMessage(error)))
        }
    }

    /// Removes the registration (push turned off in the settings).
    func unregister() async {
        var s = settings()
        guard let handle = s.pushHandle,
              let base = s.effectiveConnectURL.flatMap(URL.init(string:)) else { return }
        _ = try? await URLSession.shared.data(for: Connect.unregisterRequest(base: base, handle: handle))
        await toNode(nil, nil)
        s.pushHandle = nil
        s.pushToken = nil
        update(s)
        onStand(.unbekannt)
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
    private static let handleKey = "handle"
    private static let tokenKey = "token"

    static func load() -> (handle: String, token: String?)? {
        guard let h = (try? store.get(key: handleKey)).flatMap({ $0 }).flatMap({ String(data: $0, encoding: .utf8) }),
              !h.isEmpty else { return nil }
        let t = (try? store.get(key: tokenKey)).flatMap { $0 }.flatMap { String(data: $0, encoding: .utf8) }
        return (h, t)
    }

    /// Whether the keychain holds what was asked for.
    @discardableResult
    static func save(handle: String?, token: String?) -> Bool {
        do {
            if let handle {
                try store.set(key: handleKey, value: Data(handle.utf8))
            } else {
                try store.delete(key: handleKey)
            }
            if let token {
                try store.set(key: tokenKey, value: Data(token.utf8))
            } else {
                try store.delete(key: tokenKey)
            }
            return true
        } catch {
            return false
        }
    }
}
