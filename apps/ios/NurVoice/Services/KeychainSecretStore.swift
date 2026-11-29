import Foundation
import Security

/// The core's secrets (device tokens of the paired nodes, the iroh key) in
/// the keychain instead of its database and key file: readable after the
/// first unlock (background transfers and pushes run while the phone is
/// locked), never synced and never part of a backup or a restore onto
/// another phone. Only the app itself uses them, so no keychain access
/// group is shared with the extensions.
///
/// The core takes it at `NurVoiceCore.openWithSecrets` and moves what
/// earlier versions kept in its database and key file into it.
final class KeychainSecretStore: SecretStore, @unchecked Sendable {
    private let service: String

    init(service: String = (Bundle.main.bundleIdentifier ?? "nurvoice") + ".core-secrets") {
        self.service = service
    }

    func get(key: String) throws -> Data? {
        var query = base(key)
        query[kSecReturnData as String] = true
        query[kSecMatchLimit as String] = kSecMatchLimitOne
        var out: CFTypeRef?
        let status = SecItemCopyMatching(query as CFDictionary, &out)
        switch status {
        case errSecSuccess: return out as? Data
        case errSecItemNotFound: return nil
        default: throw KeychainError(status: status).forCore
        }
    }

    func set(key: String, value: Data) throws {
        let attrs: [String: Any] = [
            kSecValueData as String: value,
            kSecAttrAccessible as String: kSecAttrAccessibleAfterFirstUnlockThisDeviceOnly,
        ]
        let status = SecItemUpdate(base(key) as CFDictionary, attrs as CFDictionary)
        if status == errSecItemNotFound {
            let add = base(key).merging(attrs) { _, new in new }
            let added = SecItemAdd(add as CFDictionary, nil)
            guard added == errSecSuccess else { throw KeychainError(status: added).forCore }
        } else if status != errSecSuccess {
            throw KeychainError(status: status).forCore
        }
    }

    func delete(key: String) throws {
        let status = SecItemDelete(base(key) as CFDictionary)
        guard status == errSecSuccess || status == errSecItemNotFound else {
            throw KeychainError(status: status).forCore
        }
    }

    private func base(_ key: String) -> [String: Any] {
        [
            kSecClass as String: kSecClassGenericPassword,
            kSecAttrService as String: service,
            kSecAttrAccount as String: key,
        ]
    }

    struct KeychainError: LocalizedError {
        let status: OSStatus
        var errorDescription: String? {
            let text = SecCopyErrorMessageString(status, nil) as String? ?? "OSStatus \(status)"
            return String(localized: "Keychain: \(text)")
        }
        /// The error type the core's protocol carries.
        var forCore: SecretError { .Unavailable(message: errorDescription ?? "OSStatus \(status)") }
    }
}
