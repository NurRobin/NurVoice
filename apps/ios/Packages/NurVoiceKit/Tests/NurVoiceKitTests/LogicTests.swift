import Foundation
import Testing
@testable import NurVoiceKit
#if canImport(FoundationNetworking)
import FoundationNetworking
#endif

@Suite struct TranscriptTests {
    let lines = [
        TimedLine(startMs: 0, endMs: 2_000, text: "Hallo."),
        TimedLine(startMs: 2_500, endMs: 5_000, text: "Wie geht's?"),
        TimedLine(startMs: 9_000, endMs: 12_000, text: "Gut."),
    ]

    @Test func followerFindsTheSpokenLine() {
        let f = TranscriptFollower(lines: lines.reversed())
        #expect(f.index(at: 0) == 0)
        #expect(f.index(at: 2_499) == 0)
        #expect(f.index(at: 2_500) == 1)
        // in the gap the last line stays
        #expect(f.index(at: 7_000) == 1)
        #expect(f.index(at: 60_000) == 2)
        #expect(f.seekTarget(for: 1) == 2_350)
        #expect(f.seekTarget(for: 0) == 0)
        #expect(TranscriptFollower(lines: []).index(at: 5) == nil)
        let late = TranscriptFollower(lines: [TimedLine(startMs: 1_000, endMs: 2_000, text: "x")])
        #expect(late.index(at: 999) == nil)
    }

    @Test func speakerLabels() {
        #expect(SpeakerLabel.label(for: nil, names: [:]) == nil)
        #expect(SpeakerLabel.label(for: 0, names: [:]) == "Speaker 1")
        #expect(SpeakerLabel.label(for: 1, names: [1: "Mia"]) == "Mia")
        #expect(SpeakerLabel.label(for: 1, names: [1: "  "]) == "Speaker 2")
    }

    @Test func sentencesFromWords() {
        let words = [
            TimedWord(startMs: 0, endMs: 300, text: "Das"),
            TimedWord(startMs: 300, endMs: 600, text: " ist"),
            TimedWord(startMs: 600, endMs: 900, text: " gut."),
            TimedWord(startMs: 1_000, endMs: 1_200, text: " Und"),
            TimedWord(startMs: 1_200, endMs: 1_500, text: " dann"),
            // long pause ends the line without punctuation
            TimedWord(startMs: 4_000, endMs: 4_300, text: "weiter"),
            TimedWord(startMs: 4_300, endMs: 4_400, text: ","),
            TimedWord(startMs: 4_400, endMs: 4_800, text: "ja"),
        ]
        let out = SentenceBuilder.lines(from: words)
        #expect(out == [
            TimedLine(startMs: 0, endMs: 900, text: "Das ist gut."),
            TimedLine(startMs: 1_000, endMs: 1_500, text: "Und dann"),
            TimedLine(startMs: 4_000, endMs: 4_800, text: "weiter, ja"),
        ])
    }

    @Test func longLinesAreSplit() {
        let words = (0..<30).map { i in
            TimedWord(startMs: UInt64(i) * 1_000, endMs: UInt64(i) * 1_000 + 900, text: "w\(i)")
        }
        let out = SentenceBuilder.lines(from: words, maxMs: 10_000)
        #expect(out.count >= 3)
        #expect(out.allSatisfy { $0.endMs - $0.startMs <= 10_000 })
        #expect(out.map(\.text).joined(separator: " ").split(separator: " ").count == 30)
    }
}

@Suite struct TextTests {
    @Test func snippetRuns() {
        let s = Snippet(marked: "wir [treffen] uns am [Montag]")
        #expect(s.runs == [
            .init("wir ", hit: false), .init("treffen", hit: true),
            .init(" uns am ", hit: false), .init("Montag", hit: true),
        ])
        #expect(s.plain == "wir treffen uns am Montag")
        #expect(Snippet(marked: "offen [ende").plain == "offen [ende")
    }

    @Test func formats() {
        #expect(Format.duration(ms: 0) == "0:00")
        #expect(Format.duration(ms: 65_400) == "1:05")
        #expect(Format.duration(ms: 3_726_000) == "1:02:06")
        #expect(Format.bytes(999) == "999 B")
        #expect(Format.bytes(12_000) == "12 KB")
        #expect(Format.bytes(3_456_000, locale: Locale(identifier: "de_DE")) == "3,5 MB")
        #expect(Format.bytes(3_456_000, locale: Locale(identifier: "en_US")) == "3.5 MB")
        #expect(Format.bytes(250_000_000) == "250 MB")
        #expect(Format.bytes(1_200_000_000, locale: Locale(identifier: "de_DE")) == "1,2 GB")
    }

    @Test func actionItems() {
        #expect(ActionItems.clean(["- Angebot schicken", "angebot schicken", "  ", "• Rückruf"]) ==
            ["Angebot schicken", "Rückruf"])
        let md = ActionItems.markdown(title: "Termin", summary: "Kurz.", tasks: ["A"], questions: ["Wann?"])
        #expect(md == "# Termin\n\nKurz.\n\n## Tasks\n- [ ] A\n\n## Open questions\n- Wann?")
    }
}

@Suite struct QueueTests {
    @Test func everyCauseHasTextAndHint() {
        for b in BlockKey.allCases {
            #expect(!b.title.isEmpty)
            #expect(b.hint.hasSuffix("."))
        }
        #expect(BlockKey.nodeOffline.fix == nil)
        #expect(BlockKey.tokenInvalid.needsPairing)
        #expect(!BlockKey.nodeBusy.needsPairing)
    }

    @Test func reasonsAreAStateAndAFixNotAnExplanation() {
        for b in BlockKey.allCases {
            #expect(b.title.count <= 24, "\(b): \(b.title)")
            #expect(b.hint.count <= 45, "\(b): \(b.hint)")
        }
        #expect(BlockKey.foregroundOnly.title == "Only with the app open")
        #expect(BlockKey.foregroundOnly.fix == .bridgeOn)
        #expect(BlockKey.waitingForWifi.fix == .urgent)
        #expect(BlockKey.relayUnreachable.fix == .relaySettings)
        #expect(BlockKey.nodeBusy.fix == nil)
    }

    @Test func eachItemSaysItsOwnState() {
        // the screenshot: two items, both "next in line"; one was never sent
        #expect(QueueWords.word(stage: .recorded, blocked: .foregroundOnly, position: nil) == "only with the app open")
        #expect(QueueWords.word(stage: .recorded, blocked: nil, position: nil) == "ready to send")
        // at the PC but nothing polls it in the background: no old place, no old progress
        #expect(QueueWords.word(stage: .waiting, blocked: .foregroundOnly, position: 0) == "at the pc")
        #expect(QueueWords.word(stage: .transcribing, blocked: .foregroundOnly, position: nil) == "at the pc")
        #expect(QueueWords.word(stage: .waiting, blocked: nil, position: 0) == "next in line")
        #expect(QueueWords.word(stage: .waiting, blocked: nil, position: 2) == "at the pc · place 3")
        #expect(QueueWords.word(stage: .waiting, blocked: .nodeBusy, position: 1) == "pc busy · place 2")
        #expect(QueueWords.word(stage: .waiting, blocked: nil, position: nil, busy: true) == "pc busy")
        #expect(QueueWords.word(stage: .uploading, blocked: .waitingForWifi, position: nil) == "uploading")
        #expect(QueueWords.word(stage: .uploading, blocked: .noNetwork, position: nil) == "no network")
        #expect(QueueWords.word(stage: .transcribing, blocked: .nodeOffline, position: nil) == "pc not reachable")
        #expect(QueueWords.word(stage: .transcribing, blocked: .nodeBusy, position: nil) == "transcribing …")
        #expect(QueueWords.word(stage: .waiting, blocked: nil, position: nil) == "at the pc")
        #expect(QueueWords.word(stage: .uploading, blocked: nil, position: 0) == "uploading")
        #expect(QueueWords.word(stage: .transcribing, blocked: nil, position: 0) == "transcribing …")
        #expect(QueueWords.word(stage: .transcribed, blocked: nil, position: nil) == "done")
    }

    @Test func aBackoffSaysTheTryAndItsTime() {
        var cal = Calendar(identifier: .gregorian)
        cal.timeZone = TimeZone(identifier: "Europe/Berlin")!
        let now = cal.date(from: DateComponents(year: 2026, month: 11, day: 27, hour: 14, minute: 0))!
        let at = cal.date(from: DateComponents(year: 2026, month: 11, day: 27, hour: 14, minute: 32))!
        let tomorrow = cal.date(from: DateComponents(year: 2026, month: 11, day: 28, hour: 9, minute: 5))!
        let de = Locale(identifier: "de_DE")
        #expect(QueueWords.retry(attempts: 2, at: at, now: now, calendar: cal, locale: de) == "try 3 · 14:32")
        #expect(QueueWords.retry(attempts: 0, at: at, now: now, calendar: cal, locale: de) == "try 2 · 14:32")
        #expect(QueueWords.retry(attempts: 2, at: now, now: at, calendar: cal, locale: de) == "try 3 · due")
        #expect(QueueWords.retry(attempts: 1, at: tomorrow, now: now, calendar: cal, locale: de) == "try 2 · 28.11. 09:05")
    }

    @Test func aTriedWayReadsInTheAppsWords() {
        #expect(TriedWay("lan https://192.0.2.20:7473: timeout")
            == TriedWay(way: "home network", route: "https://192.0.2.20:7473", reason: "no answer", detail: nil))
        #expect(TriedWay("url https://10.0.0.5:7473: no_route (network unreachable)")
            == TriedWay(way: "address", route: "https://10.0.0.5:7473", reason: "no way there",
                        detail: "network unreachable"))
        #expect(TriedWay("iroh iroh:ab12: busy (30 s)").reason == "busy")
        // an older core's text stays readable
        #expect(TriedWay("https://192.0.2.20:7473: Timeout")
            == TriedWay(way: "", route: "https://192.0.2.20:7473", reason: "timeout", detail: nil))
    }

    @Test func stagesInOrder() {
        #expect(StageKey.recorded < StageKey.uploading)
        #expect(StageKey.transcribed.stepIndex == 4)
        #expect(StageKey.failed.stepIndex == nil)
        #expect(StageKey.waiting.isOpen && !StageKey.transcribed.isOpen)
    }
}

@Suite struct TransferTests {
    let hash = String(repeating: "ab", count: 32)

    @Test func idsRoundTrip() {
        let ids: [TransferID] = [
            .upload(item: 7), .result(item: 7), .bridgeUpload(item: 1), .bridgeResult(item: 2),
            .blobChunk(hash: hash, start: 8_388_608), .download(hash: hash),
        ]
        for id in ids { #expect(TransferID(id.text) == id) }
        #expect(TransferID("up:7")!.isUpload)
        #expect(!TransferID("res:7")!.isUpload)
        #expect(TransferID("blob:\(hash):0")!.isUpload)
        #expect(TransferID("res:3")?.item == 3)
        // planned again after the recording was kept on this phone
        #expect(TransferID("up:7:2") == .upload(item: 7))
        #expect(TransferID("bup:7:1") == .bridgeUpload(item: 7))
        #expect(TransferID("bwait:7") == .bridgeResult(item: 7))
    }

    @Test func foreignTaskDescriptionsAreIgnored() {
        #expect(TransferID("") == nil)
        #expect(TransferID("up:") == nil)
        #expect(TransferID("up:x") == nil)
        #expect(TransferID("up:7:") == nil && TransferID("up:7:x") == nil && TransferID("up:7:1:1") == nil)
        #expect(TransferID("dl:XYZ") == nil)
        #expect(TransferID("dl:\(hash.uppercased())") == nil)
        #expect(TransferID("blob:\(hash)") == nil)
        #expect(TransferID("other:1") == nil)
    }

    @Test func mediaTypes() {
        #expect(MediaType.mime(for: URL(fileURLWithPath: "/a/PTT-20261124-WA0001.opus")) == "audio/ogg")
        #expect(MediaType.mime(forExtension: "M4A") == "audio/mp4")
        #expect(MediaType.mime(forExtension: "xyz") == nil)
        #expect(MediaType.kind(forMime: "video/mp4", durationMs: 1_000) == .meeting)
        #expect(MediaType.kind(forMime: "audio/ogg", durationMs: 30_000) == .memo)
        #expect(MediaType.kind(forMime: "audio/mp4", durationMs: 600_000) == .note)
        #expect(retryAfterSeconds(" 12 ") == 12)
        #expect(retryAfterSeconds("Wed, 21 Oct 2015 07:28:00 GMT") == nil)
    }
}

@Suite struct ConnectTests {
    @Test func registerBodyMatchesTheProtocol() throws {
        let body = Connect.Register(platform: .apnsSandbox, channel: .liveActivity,
                                    token: hexString([0x0a, 0xff]), topic: "org.example.NurVoice")
        let r = try Connect.registerRequest(base: URL(string: "https://connect.example/")!, body: body)
        #expect(r.url?.absoluteString == "https://connect.example/connect/v1/push/register")
        #expect(r.httpMethod == "POST")
        let json = String(decoding: r.httpBody!, as: UTF8.self)
        #expect(json == #"{"channel":"live_activity","platform":"apns_sandbox","token":"0aff","topic":"org.example.NurVoice"}"#)

        let back = try JSONDecoder().decode(Connect.Registered.self,
                                            from: Data(#"{"handle":"h1","limit_per_hour":60,"x":1}"#.utf8))
        #expect(back == Connect.Registered(handle: "h1", limitPerHour: 60))
    }

    @Test func activityRetriesUntilBoundOrUnsupported() throws {
        var policy = ActivityBinding()
        let url = try #require(URL(string: "https://connect.example/activity"))
        for status in [200, 204, 299] {
            #expect(policy.response(endpoint: url, status: status, retryAfter: nil, attempt: 0) == .bound)
        }
        for status in [nil, 300, 400, 408, 429, 500, 503] {
            #expect(policy.response(endpoint: url, status: status, retryAfter: nil, attempt: 1) == .retry(4))
        }
        #expect(policy.response(endpoint: url, status: 429, retryAfter: "90", attempt: 0) == .retry(90))
        #expect(policy.response(endpoint: url, status: 503, retryAfter: "Thu, 01 Jan 1970 00:01:30 GMT",
                               attempt: 0, now: Date(timeIntervalSince1970: 0)) == .retry(90))
        #expect(policy.response(endpoint: url, status: 404, unknownHandle: true, retryAfter: nil, attempt: 8) == .retry(60))
        #expect(policy.supports(url))
        #expect(policy.response(endpoint: url, status: 404, retryAfter: nil, attempt: 0) == .unsupported)
        #expect(!policy.supports(url))
        #expect(policy.supports(URL(string: "https://other.example/activity")!))
        #expect(ActivityBinding.action(stages: [.waiting, .transcribed]) == .bind)
        #expect(ActivityBinding.action(stages: [.transcribed]) == .done)
        #expect(ActivityBinding.action(stages: [.waiting, .failed]) == .failed)
        #expect(ActivityBinding.action(stages: [.cancelled]) == .dismiss)
    }

    @Test func activityUsesOnlyTheRegisteredDeviceAndGateway() throws {
        var s = AppSettings()
        s.pushViaConnect = true
        s.connectURL = "https://connect.example"
        s.pushGateway = s.connectURL
        s.pushHandle = "h"
        s.pushToken = "device"
        func request() -> URLRequest? {
            Connect.activityRequest(settings: s, token: Data([10, 255]), jobs: ["a", "b"])
        }
        let r = try #require(request())
        #expect(r.url?.absoluteString == "https://connect.example/connect/v1/push/activity")
        #expect(r.httpMethod == "POST")
        #expect(String(decoding: r.httpBody!, as: UTF8.self) == #"{"activity_token":"0aff","device_token":"device","handle":"h","jobs":["a","b"]}"#)
        s.connectURL = "https://other.example"
        #expect(request() == nil)
        s.connectURL = s.pushGateway
        s.pushViaConnect = false
        #expect(request() == nil)
    }

    @Test func unregisterUsesTheHandleAsBearer() {
        let r = Connect.unregisterRequest(base: URL(string: "https://connect.example")!, handle: "h1")
        #expect(r.httpMethod == "DELETE")
        #expect(r.value(forHTTPHeaderField: "Authorization") == "Bearer h1")
    }

    @Test func errorBody() {
        let e = APIErrorBody.parse(Data(#"{"error":{"message":"slow down","type":"rate_limit_error","code":"rate_limited","param":null,"retry_after_s":30}}"#.utf8))
        #expect(e?.code == "rate_limited")
        #expect(e?.retryAfterS == 30)
        #expect(APIErrorBody.parse(Data("nope".utf8)) == nil)
    }
}

@Suite struct SettingsTests {
    @Test func relayChoices() {
        var s = AppSettings()
        #expect(s.coreOptions == CoreOptions(connectURL: nil, relayURLs: [], irohEnabled: true, bridgeEnabled: false))
        s.connectURL = " https://connect.example/ "
        s.bridgeEnabled = true
        #expect(s.coreOptions == CoreOptions(connectURL: "https://connect.example",
                                             relayURLs: ["https://connect.example"],
                                             irohEnabled: true, bridgeEnabled: true))
        s.relay = .custom
        s.customRelayURL = "https://relay.example"
        #expect(s.coreOptions.relayURLs == ["https://relay.example"])
        s.relay = .n0
        #expect(s.coreOptions.relayURLs.isEmpty && s.coreOptions.irohEnabled)
        s.relay = .off
        #expect(!s.coreOptions.irohEnabled)
        s.connectURL = "ftp://x"
        #expect(s.coreOptions.connectURL == nil && !s.coreOptions.bridgeEnabled)
    }

    @Test func oldSettingsDecodeWithDefaults() throws {
        let s = try JSONDecoder().decode(AppSettings.self, from: Data(#"{"appLock":true,"relay":"something-new"}"#.utf8))
        #expect(s.appLock)
        #expect(s.relay == .connect)
        #expect(s.language == "de")
        #expect(s.haptics)
        let off = try JSONDecoder().decode(AppSettings.self, from: Data(#"{"haptics":false}"#.utf8))
        #expect(!off.haptics)
        let again = try JSONDecoder().decode(AppSettings.self, from: JSONEncoder().encode(s))
        #expect(again == s)
    }

    @Test func bridgeIsOnByDefaultAlsoForOldFiles() throws {
        #expect(AppSettings().bridgeEnabled)
        // the old key was `false` in every file only because it was the default
        let old = try JSONDecoder().decode(AppSettings.self, from: Data(#"{"bridgeEnabled":false}"#.utf8))
        #expect(old.bridgeEnabled)
        var off = AppSettings()
        off.bridgeEnabled = false
        let back = try JSONDecoder().decode(AppSettings.self, from: JSONEncoder().encode(off))
        #expect(!back.bridgeEnabled)
    }

    @Test func connectFallsBackToThePCsServerAndOnlyCountsWhenKnown() throws {
        var s = AppSettings()
        #expect(s.effectiveConnectURL == nil)
        #expect(!s.pushActive && !s.bridgeActive, "switched on, but no server: not active")
        s.fallbackConnectURL = "https://connect.example/"
        #expect(s.effectiveConnectURL == "https://connect.example")
        #expect(s.pushActive && s.bridgeActive)
        #expect(s.coreOptions == CoreOptions(connectURL: "https://connect.example",
                                             relayURLs: ["https://connect.example"],
                                             irohEnabled: true, bridgeEnabled: true))
        s.connectURL = "https://own.example"
        #expect(s.effectiveConnectURL == "https://own.example")
        // the fallback is not stored
        let back = try JSONDecoder().decode(AppSettings.self, from: JSONEncoder().encode(s))
        #expect(back.fallbackConnectURL == nil && back.connectURL == "https://own.example")
    }

    @Test func pairingCodes() {
        #expect(PairingCode.looksLikeTicket("NV1ABCDEFGHIJKLMNOPQRSTUVWXYZ234567"))
        #expect(PairingCode.looksLikeTicket("nurvoice://pair/nv1abcd-efgh ijkl-mnop-qrst"))
        #expect(!PairingCode.looksLikeTicket("NV1ABC"))
        #expect(!PairingCode.looksLikeTicket("https://example.org"))
        #expect(!PairingCode.looksLikeTicket("NV1ABCDEFGHIJKLMNOPQRS0189"))
    }

    @Test func fingerprints() {
        let a = String(repeating: "0f", count: 32)
        let colon = stride(from: 0, to: 64, by: 2).map { i -> String in
            let s = a.index(a.startIndex, offsetBy: i)
            return String(a[s..<a.index(s, offsetBy: 2)]).uppercased()
        }.joined(separator: ":")
        #expect(Fingerprint.normalize(colon) == a)
        #expect(Fingerprint.matches(a, colon))
        #expect(!Fingerprint.matches(a, String(repeating: "0e", count: 32)))
        #expect(!Fingerprint.matches(a, "short"))
        #expect(Fingerprint.short(a) == "0f0f0f0f")
    }
}

@Suite struct ClockTests {
    let at = Date(timeIntervalSince1970: 1_764_340_320) // 2025-11-28 14:32 UTC
    var cal: Calendar { var c = Calendar(identifier: .gregorian); c.timeZone = TimeZone(identifier: "UTC")!; return c }

    @Test func styleOverridesTheLocale() {
        let de = Locale(identifier: "de_DE"), us = Locale(identifier: "en_US")
        #expect(Clock.time(at, style: .automatic, locale: de, calendar: cal) == "14:32")
        #expect(Clock.time(at, style: .h24, locale: us, calendar: cal) == "14:32")
        #expect(Clock.time(at, style: .h12, locale: us, calendar: cal).hasPrefix("2:32"))
        #expect(Clock.time(at, style: .automatic, locale: us, calendar: cal).hasPrefix("2:32"))
        #expect(Clock.uses12Hours(.automatic, locale: us) && !Clock.uses12Hours(.automatic, locale: de))
        #expect(!Clock.compact(at, style: .h24, locale: us, calendar: cal).contains("p"))
        #expect(QueueWords.retry(attempts: 2, at: at, now: at - 60, calendar: cal, locale: de, clock: .h12)
            .hasPrefix("try 3 · 2:32"))
    }
}

@Suite struct CloudTests {
    let now = Date(timeIntervalSince1970: 1_800_000_000)

    private func line(_ s: CloudStateKey, enabled: Bool = true, attest: Bool = true) -> CloudLine {
        CloudLine(state: s, enabled: enabled, attestSupported: attest, now: now)
    }

    @Test func rowStates() {
        #expect(line(.off, enabled: false).kind == .off)
        #expect(line(.off, enabled: false).word() == "off")
        #expect(line(.noGrant).kind == .settingUp)
        #expect(line(.refused(.reattest, retryAtMs: nil)).kind == .settingUp)
        let until = Int64(now.timeIntervalSince1970) + 20 * 86_400
        let a = line(.valid(expiresAt: until))
        #expect(a.kind == .active && a.until != nil && a.isOn)
        #expect(line(.expiresSoon(expiresAt: until)).kind == .active)
        #expect(line(.refused(.blocked, retryAtMs: nil)).kind == .blocked)
        #expect(line(.refused(.other, retryAtMs: nil)).kind == .waiting)
        #expect(line(.notConfigured).kind == .unavailable)
        #expect(!line(.notConfigured).isOn)
    }

    @Test func onlyTheUnknownKeyAnswerMeansAttestAgain() {
        func body(_ message: String) -> Data {
            Data(#"{"error":{"message":"\#(message)","type":"x","code":"invalid_token"}}"#.utf8)
        }
        #expect(CloudWords.isUnknownKey(status: 401, body: body("unknown key")))
        #expect(!CloudWords.isUnknownKey(status: 401, body: body("assertion counter did not advance")))
        #expect(!CloudWords.isUnknownKey(status: 403, body: body("unknown key")))
        #expect(!CloudWords.isUnknownKey(status: 401, body: Data("nonsense".utf8)))
    }

    @Test func aBlockIsShownUntilItsRetryIsDue() {
        let nowMs = UInt64(now.timeIntervalSince1970 * 1000)
        #expect(line(.refused(.blocked, retryAtMs: nowMs + 3_600_000)).kind == .blocked)
        #expect(line(.refused(.blocked, retryAtMs: nowMs - 1)).kind == .waiting)
    }

    @Test func noAppAttestMeansNotAvailable() {
        // the simulator: even a valid state is not offered
        #expect(line(.noGrant, attest: false).kind == .unavailable)
        #expect(line(.off, enabled: false, attest: false).word() == "not available")
    }

    @Test func waitingBecomesTheDailyLimitWhenItLastsHours() {
        let nowMs = UInt64(now.timeIntervalSince1970 * 1000)
        #expect(line(.refused(.later, retryAtMs: nowMs + 15 * 60_000)).kind == .waiting)
        #expect(line(.refused(.later, retryAtMs: nowMs + 9 * 3_600_000)).kind == .dailyLimit)
        #expect(CloudWords.isDailyLimit(detail: "x is used up for today; the job waits", retryAtMs: nil, now: now))
        #expect(!CloudWords.isDailyLimit(detail: "busy", retryAtMs: nowMs + 60_000, now: now))
        #expect(!CloudWords.isDailyLimit(detail: nil, retryAtMs: nil, now: now))
    }

    @Test func grantIsWantedOnlyWhereAskingHelps() {
        #expect(CloudStateKey.noGrant.wantsGrant)
        #expect(CloudStateKey.expiresSoon(expiresAt: 1).wantsGrant)
        #expect(CloudStateKey.refused(.reattest, retryAtMs: nil).wantsGrant)
        #expect(!CloudStateKey.valid(expiresAt: 1).wantsGrant)
        #expect(!CloudStateKey.refused(.blocked, retryAtMs: nil).wantsGrant)
        #expect(!CloudStateKey.refused(.later, retryAtMs: 5).wantsGrant)
        #expect(!CloudStateKey.off.wantsGrant)
    }

    @Test func buildKeysMustBeSixtyFourHexDigits() {
        let k = String(repeating: "Ab", count: 32)
        #expect(CloudKeys.normalized(k) == k.lowercased())
        #expect(CloudKeys.normalized(" \(k)\n") == k.lowercased())
        #expect(CloudKeys.normalized("") == nil)
        #expect(CloudKeys.normalized(nil) == nil)
        #expect(CloudKeys.normalized(String(repeating: "g", count: 64)) == nil)
        #expect(CloudKeys.normalized("abcd") == nil)
    }

    @Test func cloudBlocksHaveWordsAndOnlyTheGrantOneHasAFix() {
        #expect(BlockKey.cloudNeedsGrant.fix == .cloudGrant)
        for b in [BlockKey.cloudWaiting, .cloudDailyLimit, .cloudRefused] { #expect(b.fix == nil) }
        #expect(QueueWords.word(stage: .recorded, blocked: .cloudWaiting, position: nil) == "waiting")
        #expect(QueueWords.word(stage: .recorded, blocked: .cloudDailyLimit, position: nil) == "limit, runs tomorrow")
        #expect(QueueWords.word(stage: .waiting, blocked: nil, position: 3, atCloud: true) == "at the cloud")
        #expect(QueueWords.word(stage: .waiting, blocked: nil, position: 3) == "at the pc · place 4")
    }
}

@Suite struct BackupTests {
    @Test func onlyTheDatabaseAndItsLogFilesGoIntoABackup() {
        for n in ["nurvoice.db", "nurvoice.db-wal", "nurvoice.db-shm"] { #expect(BackupPolicy.isDatabaseFile(n)) }
        for n in ["audio", "staging", "settings.json", "transfer-pins.json", "nurvoice.db-journal", "x.db"] {
            #expect(!BackupPolicy.isDatabaseFile(n))
        }
    }

    @Test func restoreIsAnArchiveWithoutItsMarkerThatWasBackedUp() {
        #expect(RestoreCheck.isRestored(databaseExists: true, markerPresent: false, backupWasOn: true))
        // normal start
        #expect(!RestoreCheck.isRestored(databaseExists: true, markerPresent: true, backupWasOn: true))
        // update from a version that kept no marker and never backed up
        #expect(!RestoreCheck.isRestored(databaseExists: true, markerPresent: false, backupWasOn: false))
        // first start
        #expect(!RestoreCheck.isRestored(databaseExists: false, markerPresent: false, backupWasOn: false))
    }
}
