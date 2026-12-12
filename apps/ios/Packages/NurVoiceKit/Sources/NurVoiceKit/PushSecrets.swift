import Foundation
#if canImport(CryptoKit)
import CryptoKit
#endif

public protocol PushSecretStore: Sendable {
    func get(key: String) throws -> Data?
    func set(key: String, value: Data) throws
    func delete(key: String) throws
}

/// The keychain can block. Read, migrate and write push credentials on one
/// serial executor, never from a settings observer on the main actor.
public actor PushSecrets {
    public struct Registration: Codable, Sendable {
        public let handle: String
        public let token: String?
        public let gateway: String?
    }

    private let store: any PushSecretStore

    public init(store: any PushSecretStore) { self.store = store }

    /// Older versions stored just a handle and token, in settings or in two
    /// keychain items. Never infer the issuer from today's selected gateway.
    public func restore(fileHandle: String?) throws -> Registration? {
        let saved = try store.get(key: "registration").map { try JSONDecoder().decode(Registration.self, from: $0) }
        let old = try store.get(key: "handle").flatMap { String(data: $0, encoding: .utf8) }
        let active = saved?.gateway == nil ? nil : saved
        let unscoped = [fileHandle, old, active == nil ? saved?.handle : nil].compactMap { $0 }
        if !unscoped.isEmpty {
            var pending = try pendingLegacy()
            for handle in unscoped where !handle.isEmpty && handle != active?.handle && !pending.contains(handle) {
                pending.append(handle)
            }
            // Make cleanup durable before dropping any old storage, even if a
            // new registration will replace the old one immediately afterwards.
            try store.set(key: "legacyCleanup", value: JSONEncoder().encode(pending))
            if saved != nil && active == nil { try store.delete(key: "registration") }
            if old != nil {
                try store.delete(key: "token")
                try store.delete(key: "handle")
            }
        }
        return active
    }

    public func save(_ settings: AppSettings) throws {
        guard let handle = settings.pushHandle, let gateway = settings.pushGateway else {
            try store.delete(key: "registration")
            return
        }
        let record = Registration(handle: handle, token: settings.pushToken, gateway: gateway)
        try store.set(key: "registration", value: JSONEncoder().encode(record))
    }

    public func pendingLegacy() throws -> [String] {
        guard let data = try store.get(key: "legacyCleanup") else { return [] }
        return try JSONDecoder().decode([String].self, from: data)
    }

    /// An attested registration may already have removed the old row. Don't
    /// keep probing every time the app launches if no issuer can confirm it.
    public func cleanupBatch(now: Date = Date()) throws -> [String] {
        let pending = try pendingLegacy()
        guard !pending.isEmpty else { return [] }
        if let data = try store.get(key: "legacyRetry"),
           let next = try? JSONDecoder().decode(Date.self, from: data), next > now { return [] }
        try store.set(key: "legacyRetry", value: JSONEncoder().encode(now.addingTimeInterval(86400)))
        return pending
    }

    public func confirmedRemoval(of handle: String) throws {
        let pending = try pendingLegacy().filter { $0 != handle }
        if pending.isEmpty {
            try store.delete(key: "legacyCleanup")
            try store.delete(key: "legacyRetry")
        } else {
            try store.set(key: "legacyCleanup", value: JSONEncoder().encode(pending))
        }
    }
}

#if canImport(CryptoKit)
/// DELETE without giving a bearer credential to a candidate gateway. Only
/// the issuer has the full SHA-256(handle) in its database. The first 16
/// bytes locate the row; the remaining 16 protect the handle with AES-GCM.
public struct LegacyPushDeletion: Sendable {
    private let packet: Data
    private let digest: Data

    public init(handle: String) throws {
        try self.init(handle: handle, nonce: AES.GCM.Nonce())
    }

    init(handle: String, nonce: AES.GCM.Nonce) throws {
        let bytes = Data(handle.utf8)
        let key = Data(SHA256.hash(data: bytes))
        let sealed = try AES.GCM.seal(bytes, using: SymmetricKey(data: key.suffix(16)), nonce: nonce,
                                      authenticating: Data("NurVoice legacy unregister v1".utf8))
        digest = key
        packet = Data(key.prefix(16)) + Data(nonce) + sealed.ciphertext + sealed.tag
    }

    public func request(base: URL) -> URLRequest {
        var r = URLRequest(url: Connect.endpoint(base, Connect.registerPath), timeoutInterval: 10)
        r.httpMethod = "DELETE"
        r.setValue("LegacyPushV1 " + packet.base64EncodedString(), forHTTPHeaderField: "Authorization")
        return r
    }

    /// A generic 2xx from a different server isn't a deletion receipt.
    public func confirmed(by data: Data) -> Bool {
        guard let mac = Data(base64Encoded: data) else { return false }
        return HMAC<SHA256>.isValidAuthenticationCode(mac, authenticating: packet, using: SymmetricKey(data: digest))
    }
}
#endif
