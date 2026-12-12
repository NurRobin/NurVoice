import DeviceCheck
import Foundation
import NurVoiceKit

struct AppleAppAttest: AppAttesting {
    var isSupported: Bool { DCAppAttestService.shared.isSupported }

    func generateKey() async throws -> String {
        try await DCAppAttestService.shared.generateKey()
    }

    func attest(keyID: String, clientData: Data) async throws -> Data {
        do {
            return try await DCAppAttestService.shared.attestKey(keyID, clientDataHash: appAttestHash(clientData))
        } catch let error as DCError where error.code == .serverUnavailable {
            throw AppAttestUnavailable()
        }
    }
}

struct PushAttestKeychain: AttestKeyStore {
    private let store = KeychainSecretStore(service: (Bundle.main.bundleIdentifier ?? "nurvoice") + ".push")
    private let key = "appAttest"

    func load() throws -> Data? { try store.get(key: key) }

    func save(_ data: Data?) throws {
        if let data { try store.set(key: key, value: data) }
        else { try store.delete(key: key) }
    }

    // Keychain items can outlive an installation; Secure Enclave keys cannot.
    static func installation() -> String {
        let name = "pushAttestInstallation"
        if let id = UserDefaults.standard.string(forKey: name) { return id }
        let id = UUID().uuidString
        UserDefaults.standard.set(id, forKey: name)
        return id
    }
}
