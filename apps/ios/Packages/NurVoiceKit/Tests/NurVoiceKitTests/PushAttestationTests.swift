import Foundation
import Synchronization
import Testing
@testable import NurVoiceKit

private final class MemoryKeychain: AttestKeyStore {
    private let value = Mutex<Data?>(nil)
    func load() -> Data? { value.withLock { $0 } }
    func save(_ data: Data?) { value.withLock { $0 = data } }
}

private actor FakeApple: AppAttesting {
    enum Failure: Error { case invalidKey }
    let isSupported: Bool
    var keys = 0
    var attempts: [String] = []
    var inputs: [Data] = []
    var errors: [any Error]

    init(supported: Bool = true, errors: [any Error] = []) {
        isSupported = supported
        self.errors = errors
    }

    func generateKey() -> String {
        keys += 1
        return "key-\(keys)"
    }

    func attest(keyID: String, clientData: Data) throws -> Data {
        attempts.append(keyID)
        inputs.append(clientData)
        if !errors.isEmpty { throw errors.removeFirst() }
        return Data([0xfb, 0xff])
    }
}

@Suite struct PushAttestationTests {
    private let token = String(repeating: "0123456789abcdef", count: 4)
    private let store = MemoryKeychain()
    private let now = Date(timeIntervalSince1970: 100)
    private var request: Connect.Register {
        Connect.Register(platform: .apns, channel: .device, token: token, topic: "app.example.voice")
    }

    private func client(_ apple: FakeApple, installation: String = "one") -> PushAttestation {
        PushAttestation(service: apple, store: store, installation: installation)
    }

    @Test func wireFormatAndTransportRetry() async throws {
        let apple = FakeApple()
        let c = client(apple)
        var r = request
        r.token = token.uppercased()
        let body = try #require(await c.prepare(r, registeredToken: nil))
        #expect(await apple.inputs == [Data("\(token)\napp.example.voice".utf8)])
        #if canImport(CryptoKit)
        #expect(hexString(appAttestHash(r.clientData)) == "af312fad2fbefc7b63c1ed4ce322bf8c553b12a7e48b6d68d6fc6aee02ac5999")
        #endif
        let post = try Connect.registerRequest(base: URL(string: "https://connect.example")!, body: body)
        let decoded = try JSONDecoder().decode(Connect.Register.self, from: #require(post.httpBody))
        #expect(decoded.attestation == "+/8=")
        #expect(await c.prepare(r, registeredToken: nil) == body)
        #expect(await apple.attempts == ["key-1"])
    }

    @Test func onlyTheIssuingGatewayGetsTheHandle() throws {
        var settings = AppSettings()
        settings.pushHandle = "existing"
        settings.connectURL = "https://first.example"
        #expect(settings.currentPushHandle == nil)
        settings.pushGateway = settings.effectiveConnectURL
        #expect(settings.currentPushHandle == "existing")
        settings.connectURL = "https://second.example"
        #expect(settings.currentPushHandle == nil)
        let stored = try JSONEncoder().encode(settings)
        let decoded = try JSONDecoder().decode(AppSettings.self, from: stored)
        #expect(decoded.pushGateway == nil && decoded.pushHandle == nil)
    }

    @Test func unsupportedUsesExistingRegistrationPath() async throws {
        let apple = FakeApple(supported: false)
        let c = client(apple)
        #expect(await c.prepare(request, registeredToken: nil) == request)
        var cached = request
        cached.previous = "existing"
        #expect(await c.prepare(cached, registeredToken: token) == nil)
        #expect(await apple.keys == 0)
        #expect(store.load() == nil)
    }

    @Test func temporaryFailureUpgradesFallbackWithSameKey() async throws {
        let apple = FakeApple(errors: [AppAttestUnavailable()])
        let c = client(apple)
        let fallback = try #require(await c.prepare(request, registeredToken: nil, now: now))
        #expect(fallback.attestation == nil)
        await c.registered(fallback)
        var cached = request
        cached.previous = "existing"
        #expect(await c.prepare(cached, registeredToken: token, now: now) == nil)
        #expect(await apple.attempts.count == 1)
        let upgrade = try #require(await c.prepare(cached, registeredToken: token, now: now.addingTimeInterval(60)))
        #expect(upgrade.previous == "existing")
        #expect(upgrade.attestation != nil)
        #expect(await apple.attempts == ["key-1", "key-1"])
        await c.registered(upgrade)
        #expect(await client(apple).prepare(cached, registeredToken: token) == nil)
        #expect(await apple.keys == 1)
        let reinstall = await client(apple, installation: "two").prepare(cached, registeredToken: token)
        #expect(reinstall?.attestation != nil)
        #expect(await apple.keys == 2)
    }

    @Test func pendingKeySurvivesRelaunchButInvalidKeyDoesNot() async throws {
        let apple = FakeApple(errors: [AppAttestUnavailable(), FakeApple.Failure.invalidKey])
        #expect(await client(apple).prepare(request, registeredToken: nil) == request)
        let c = client(apple)
        #expect(await c.prepare(request, registeredToken: nil, now: now) == request)
        #expect(store.load() == nil)
        let retry = await c.prepare(request, registeredToken: nil, now: now.addingTimeInterval(60))
        #expect(retry?.attestation != nil)
        #expect(await apple.attempts == ["key-1", "key-1", "key-2"])
    }

    @Test func rejectedProofAndTokenRotation() async throws {
        let apple = FakeApple()
        let c = client(apple)
        let first = try #require(await c.prepare(request, registeredToken: nil, now: now))
        await c.rejected(first, now: now)
        #expect(await c.prepare(request, registeredToken: nil, now: now) == request)
        let retry = try #require(await c.prepare(request, registeredToken: nil, now: now.addingTimeInterval(60)))
        await c.registered(retry)
        var rotated = request
        rotated.previous = "existing"
        rotated.token = String(repeating: "ab", count: 32)
        let update = try #require(await c.prepare(rotated, registeredToken: token))
        #expect(update.attestation != nil)
        #expect(await apple.inputs.last == rotated.clientData)
        #expect(await apple.attempts == ["key-1", "key-2", "key-3"])
    }
}
