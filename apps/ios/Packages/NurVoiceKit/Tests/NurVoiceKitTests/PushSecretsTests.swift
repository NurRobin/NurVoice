import Foundation
import Synchronization
import Testing
#if canImport(CryptoKit)
import CryptoKit
#endif
@testable import NurVoiceKit

private final class FakePushStore: PushSecretStore {
    enum Failure: Error { case locked }
    let locked = Mutex(false)
    private let items = Mutex<[String: Data]>([:])
    func get(key: String) -> Data? { items.withLock { $0[key] } }
    func set(key: String, value: Data) throws {
        if locked.withLock({ $0 }) { throw Failure.locked }
        items.withLock { $0[key] = value }
    }
    func delete(key: String) { items.withLock { $0[key] = nil } }
}

@Suite struct PushSecretsTests {
    private let store = FakePushStore()
    private let gateway = "https://first.example"

    @Test func legacySurvivesReplacementAndOptOutUntilConfirmed() async throws {
        let secrets = PushSecrets(store: store)
        try store.set(key: "handle", value: Data("old".utf8))
        try store.set(key: "token", value: Data("token".utf8))
        let restored = try await secrets.restore(fileHandle: "old")
        #expect(restored == nil)
        #expect(store.get(key: "handle") == nil && store.get(key: "token") == nil)
        var settings = AppSettings()
        settings.pushHandle = "new"
        settings.pushToken = "token"
        settings.pushGateway = gateway
        try await secrets.save(settings)
        let next = PushSecrets(store: store)
        let active = try await next.restore(fileHandle: nil)
        #expect(active?.handle == "new" && active?.gateway == gateway)
        try await next.save(AppSettings())
        let now = Date(timeIntervalSince1970: 100)
        #expect(try await next.cleanupBatch(now: now) == ["old"])
        let restarted = PushSecrets(store: store)
        #expect(try await restarted.cleanupBatch(now: now).isEmpty)
        #expect(try await restarted.cleanupBatch(now: now.addingTimeInterval(86400)) == ["old"])
        try await next.confirmedRemoval(of: "old")
        #expect(try await next.pendingLegacy().isEmpty)
    }

    @Test func unscopedRegistrationAndSettingsMigrateOnlyAfterDurableWrite() async throws {
        let secrets = PushSecrets(store: store)
        let data = Data(#"{"handle":"unscoped","token":"token"}"#.utf8)
        try store.set(key: "registration", value: data)
        store.locked.withLock { $0 = true }
        await #expect(throws: FakePushStore.Failure.self) {
            _ = try await secrets.restore(fileHandle: "file")
        }
        #expect(store.get(key: "registration") == data)
        store.locked.withLock { $0 = false }
        _ = try await secrets.restore(fileHandle: "file")
        #expect(try await secrets.pendingLegacy() == ["file", "unscoped"])
        #expect(store.get(key: "registration") == nil)
    }

    @Test func onlyAProofUpgradeKeepsThePreviousStatus() {
        var s = AppSettings()
        s.pushHandle = "existing"
        s.pushToken = "ab"
        s.pushGateway = gateway
        s.connectURL = gateway
        var r = Connect.Register(platform: .apns, channel: .device, token: "ab", topic: "app.example.voice",
                                 previous: s.currentPushHandle, attestation: "proof")
        #expect(r.stillWanted(at: gateway, in: s))
        #expect(!r.reportFailure(at: gateway, in: s))
        r.token = "cd"
        #expect(r.reportFailure(at: gateway, in: s))
        s.pushViaConnect = false
        #expect(!r.stillWanted(at: gateway, in: s))
        #expect(!r.reportFailure(at: gateway, in: s))
        s.pushViaConnect = true
        s.connectURL = "https://second.example"
        #expect(!r.stillWanted(at: gateway, in: s))
    }

    #if canImport(CryptoKit)
    @Test func sealedDeleteMatchesGatewayAndRequiresReceipt() throws {
        let handle = String(repeating: "A", count: 26)
        let nonce = try AES.GCM.Nonce(data: Data(0..<12))
        let removal = try LegacyPushDeletion(handle: handle, nonce: nonce)
        let req = removal.request(base: URL(string: gateway)!)
        #expect(req.httpMethod == "DELETE")
        let auth = try #require(req.value(forHTTPHeaderField: "Authorization"))
        #expect(!auth.contains(handle))
        #expect(auth == "LegacyPushV1 BvRpyXwU6Ex0hTu5aqeTBQABAgMEBQYHCAkKC8xrAuUxf6FSv1CoasatL766c9md34ZULdRuKJ+DQMF2UH10IYjHNQZtpg==")
        #expect(!removal.confirmed(by: Data()))
        #expect(removal.confirmed(by: Data("BzT8UvhI7F/JsczSf0vwaw59CsJCeA2DyKrCDA/xfSo=".utf8)))
    }
    #endif
}
