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
    let failNextWrite = Mutex(false)
    private let items = Mutex<[String: Data]>([:])
    func get(key: String) -> Data? { items.withLock { $0[key] } }
    func set(key: String, value: Data) throws {
        let fail = failNextWrite.withLock { flag in
            defer { flag = false }
            return flag
        }
        if fail || locked.withLock({ $0 }) { throw Failure.locked }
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

    @MainActor @Test func optOutWithoutHandleRetriesUntilTheActiveNodeConfirms() async throws {
        let sync = PushNodeSync()
        let secrets = PushSecrets(store: store)
        _ = try await secrets.restore(fileHandle: "old")
        var settings = AppSettings()
        settings.pushViaConnect = false
        var node = "first"
        var attempts = 0
        func connect() async {
            await sync.refresh(settings: { settings }, activeNode: { node }) { handle, gateway in
                #expect(handle == nil && gateway == nil)
                attempts += 1
                return attempts > 1
            }
        }
        await connect()
        await connect()
        await connect()
        #expect(attempts == 2)
        node = "second"
        await connect()
        #expect(attempts == 3)
        #expect(try await secrets.pendingLegacy() == ["old"])
    }

    @MainActor @Test func optOutWinsOverAnInFlightNodeUpdate() async {
        let sync = PushNodeSync()
        var s = AppSettings()
        s.pushHandle = "existing"
        s.pushGateway = gateway
        s.connectURL = gateway
        var sent: [String?] = []
        func refresh() async {
            await sync.refresh(settings: { s }, activeNode: { "node" }) { handle, _ in
                if handle != nil {
                    s.pushViaConnect = false
                    await refresh()
                }
                sent.append(handle)
                return true
            }
        }
        await refresh()
        #expect(sent == ["existing", nil])
    }

    @Test func retryKeychainWriteAndPreserveLastDurableRegistrationOnFailure() async throws {
        let secrets = PushSecrets(store: store)
        var s = AppSettings()
        s.pushHandle = "first"
        s.pushGateway = gateway
        store.failNextWrite.withLock { $0 = true }
        try await secrets.save(s)
        s.pushHandle = "second"
        store.locked.withLock { $0 = true }
        await #expect(throws: FakePushStore.Failure.self) { try await secrets.save(s) }
        let restored = try await PushSecrets(store: store).restore(fileHandle: nil)
        #expect(restored?.handle == "first")
    }

    @Test func unconfirmedDeletesBackOffAcrossLaunchesAndStopAtThirtyDays() async throws {
        let secrets = PushSecrets(store: store)
        _ = try await secrets.restore(fileHandle: "old")
        var now = Date(timeIntervalSince1970: 100)
        for days in [1, 2, 4, 8, 16, 30, 30] {
            let restarted = PushSecrets(store: store)
            #expect(try await restarted.cleanupBatch(now: now) == ["old"])
            now.addTimeInterval(Double(days) * 86400)
            #expect(try await restarted.cleanupBatch(now: now.addingTimeInterval(-1)).isEmpty)
        }
        #expect(try await secrets.pendingLegacy() == ["old"])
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
