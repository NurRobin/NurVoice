import Foundation
import Testing
@testable import NurVoiceKit

private func waitTime(_ d: ActivationPacer.Decision) -> Double? {
    if case .wait(let t) = d { return t }
    return nil
}

@Suite struct CarPlayPacerTests {
    @Test func firstActivationIsImmediate() {
        var p = ActivationPacer()
        #expect(p.request("recording", at: 10) == .activate("recording"))
        #expect(p.request("recording", at: 10.1) == .none)
    }

    @Test func tooEarlyWaitsAndTheLastWins() {
        var p = ActivationPacer(minimumGap: 0.7)
        _ = p.request("ready", at: 0)
        guard case .wait(let d) = p.request("recording", at: 0.2) else {
            Issue.record("expected a wait")
            return
        }
        #expect(abs(d - 0.5) < 1e-9)
        // more changes while waiting: no second timer, the last one counts
        #expect(p.request("saving", at: 0.3) == .none)
        #expect(p.request("failed", at: 0.4) == .none)
        #expect(p.fire(at: 0.7) == "failed")
        #expect(p.shown == "failed")
        // the next one again keeps the gap from this activation
        #expect(waitTime(p.request("recording", at: 1.0)).map { abs($0 - 0.4) < 1e-9 } == true)
        #expect(p.pending == "recording")
    }

    @Test func backToTheShownStateCancelsTheWait() {
        var p = ActivationPacer()
        _ = p.request("ready", at: 0)
        _ = p.request("recording", at: 0.1)
        #expect(p.request("ready", at: 0.2) == .none)
        #expect(p.fire(at: 0.7) == nil)
        #expect(p.shown == "ready")
        #expect(!p.scheduled)
    }

    @Test func afterTheGapItIsImmediateAgain() {
        var p = ActivationPacer()
        _ = p.request("ready", at: 0)
        #expect(p.request("recording", at: 0.7) == .activate("recording"))
        p.reset()
        // after a reset the gap still counts from the last real activation
        #expect(waitTime(p.request("recording", at: 0.8)).map { abs($0 - 0.6) < 1e-9 } == true)
    }
}

@Suite struct PushPayloadTests {
    @Test func connectAlert() {
        let info: [AnyHashable: Any] = [
            "aps": ["alert": ["loc-key": "NV_TRANSCRIPT_READY"], "mutable-content": 1],
            "nv": ["kind": "alert", "key": "transcript_ready", "job": "0190a1b2-0000-7000-8000-000000000001"],
        ]
        let p = PushPayload(userInfo: info)
        #expect(p.kind == "alert")
        #expect(p.alert == .transcriptReady)
        #expect(p.job == "0190a1b2-0000-7000-8000-000000000001")
    }

    @Test func olderNodeShape() {
        let info: [AnyHashable: Any] = [
            "aps": ["alert": ["loc-key": "job_failed"]],
            "job": "abc",
        ]
        let p = PushPayload(userInfo: info)
        #expect(p.alert == .jobFailed)
        #expect(p.kind == "alert")
        #expect(p.job == "abc")
    }

    @Test func backgroundHasNoAlert() {
        let p = PushPayload(userInfo: ["aps": ["content-available": 1], "nv": ["kind": "background"]])
        #expect(p.kind == "background")
        #expect(p.alert == nil)
        #expect(PushAlert.transcriptReady.title(recording: "Einkauf") == "Transcript ready: Einkauf")
        #expect(PushAlert.syncConflict.title(recording: "x") == "Sync conflict")
    }

    @Test func onlyTheSameReadyJobSuppressesTheFallback() {
        let id = UUID().uuidString
        let ready = PushPayload(userInfo: ["nv": ["job": id.lowercased(), "key": "transcript_ready"]])
        let legacy = PushPayload(userInfo: ["job": id, "aps": ["alert": ["loc-key": "NV_TRANSCRIPT_READY"]]])
        #expect(TranscriptNotice.identifier(id) == id.lowercased())
        #expect(!TranscriptNotice.shouldPost(job: id, received: false, delivered: [ready]))
        #expect(!TranscriptNotice.shouldPost(job: id, received: false, delivered: [legacy]))
        #expect(!TranscriptNotice.shouldPost(job: id, received: true, delivered: []))
        #expect(TranscriptNotice.shouldPost(job: id, received: false, delivered: []))
        #expect(TranscriptNotice.shouldPost(job: UUID().uuidString, received: false, delivered: [ready]))
        #expect(TranscriptNotice.shouldPost(job: id, received: false, delivered: [
            .init(alert: .jobFailed, job: id), .init(kind: "background", job: id), .init(alert: .transcriptReady),
        ]))
        #expect(TranscriptNotice.shouldPost(job: nil, received: false, delivered: [ready]))
        #expect(TranscriptNotice.identifier("../unknown") == nil)
    }

    @Test func onlyTheFirstReadyBannerIsPresented() {
        for remote in [false, true] {
            #expect(TranscriptNotice.shouldPresent(remote: remote, localDelivered: false,
                                                 remoteReceived: remote, alreadyPresented: false))
            #expect(!TranscriptNotice.shouldPresent(remote: remote, localDelivered: true,
                                                  remoteReceived: true, alreadyPresented: false))
            #expect(!TranscriptNotice.shouldPresent(remote: remote, localDelivered: false,
                                                  remoteReceived: true, alreadyPresented: true))
        }
        #expect(!TranscriptNotice.shouldPresent(remote: false, localDelivered: false,
                                              remoteReceived: true, alreadyPresented: false))
        #expect(!TranscriptNotice.quietReplacement(localDelivered: false, previousPush: false))
        #expect(TranscriptNotice.quietReplacement(localDelivered: true, previousPush: false))
        #expect(TranscriptNotice.quietReplacement(localDelivered: false, previousPush: true))
    }

    @Test func noticeIndexIsCapped() throws {
        var i = NoticeIndex()
        for n in 0..<(NoticeIndex.limit + 5) {
            i.record(.init(job: "J\(n)", recording: "r\(n)", title: "t\(n)", addedMs: UInt64(n)))
        }
        #expect(i.entries.count == NoticeIndex.limit)
        #expect(i.lookup(job: "J0") == nil)
        #expect(i.lookup(job: "j204")?.recording == "r204")
        i.record(.init(job: "J204", recording: "r204", title: "neu", addedMs: 999))
        #expect(i.entries.count == NoticeIndex.limit)
        #expect(i.lookup(job: "J204")?.title == "neu")

        let url = FileManager.default.temporaryDirectory
            .appendingPathComponent(UUID().uuidString).appendingPathComponent(NoticeIndex.fileName)
        try i.write(to: url)
        #expect(NoticeIndex.read(from: url) == i)
    }
}

@Suite struct RecorderStatusTests {
    @Test func roundTripAndNoRewriteWhenUnchanged() throws {
        let url = FileManager.default.temporaryDirectory
            .appendingPathComponent(UUID().uuidString).appendingPathComponent(RecorderStatus.fileName)
        #expect(RecorderStatus.read(from: url) == .idle)
        var s = RecorderStatus(recording: true, kind: .meeting, clockStartMs: 1_000, openItems: 2,
                               latest: "Waiting at the PC", updatedMs: 5)
        #expect(try s.write(to: url))
        #expect(RecorderStatus.read(from: url) == s)
        s.updatedMs = 9
        #expect(try !s.write(to: url), "only the time changed")
        s.openItems = 1
        #expect(try s.write(to: url))
        #expect(RecorderStatus(applicationContext: s.applicationContext) == s)
        #expect(RecorderStatus(applicationContext: [:]) == nil)
    }
}

@Suite struct WatchHandoverTests {
    @Test func metadataRoundTrip() {
        let h = WatchHandover(kind: .note, startedMs: 1_700_000_000_123, durationMs: 61_000, markers: [5_000, 30_000])
        let back = WatchHandover(metadata: h.metadata)
        #expect(back == h)
        #expect(h.fileExtension == "m4a")
        #expect(WatchHandover(metadata: ["nv.id": "x"]) == nil)
        #expect(WatchHandover(metadata: nil) == nil)
        #expect(WatchCommand(message: WatchCommand.stopOnPhone.message) == .stopOnPhone)
        #expect(WatchCommand(message: ["nv.cmd": "explode"]) == nil)
    }

    @Test func ackRoundTrip() {
        let id = UUID()
        #expect(WatchAck.id(in: WatchAck.userInfo(for: id)) == id)
        #expect(WatchAck.id(in: ["nv.ack": "nope"]) == nil)
        #expect(WatchAck.id(in: [:]) == nil)
    }

    @Test func receivedTakesRememberAndForgetTheOldest() throws {
        var r = ReceivedTakes()
        let first = UUID()
        r.insert(first)
        r.insert(first)
        #expect(r.ids == [first])
        for _ in 0..<ReceivedTakes.limit { r.insert(UUID()) }
        #expect(r.ids.count == ReceivedTakes.limit)
        #expect(!r.contains(first))

        let url = FileManager.default.temporaryDirectory.appendingPathComponent("received-\(UUID()).json")
        defer { try? FileManager.default.removeItem(at: url) }
        try r.save(to: url)
        #expect(ReceivedTakes.load(from: url) == r)
        #expect(ReceivedTakes.load(from: url.appendingPathExtension("missing")) == ReceivedTakes())
    }
}

@Suite struct RadioMicTests {
    @Test func wavHeaderForAStream() {
        let h = StreamingWAV.header(sampleRate: 16_000)
        #expect(h.count == 44)
        #expect(String(decoding: h[0..<4], as: UTF8.self) == "RIFF")
        #expect(Array(h[4..<8]) == [0xFF, 0xFF, 0xFF, 0xFF])
        #expect(String(decoding: h[8..<16], as: UTF8.self) == "WAVEfmt ")
        // byte rate 32000
        #expect(Array(h[28..<32]) == [0x00, 0x7D, 0x00, 0x00])
        #expect(String(decoding: h[36..<40], as: UTF8.self) == "data")
        #expect(Array(h[40..<44]) == [0xFF, 0xFF, 0xFF, 0xFF])
    }

    @Test func pcmClamps() {
        let s: [Float] = [0, 1, -1, 2]
        let d = s.withUnsafeBufferPointer { StreamingWAV.pcm16($0) }
        #expect(Array(d) == [0, 0, 0xFF, 0x7F, 0x01, 0x80, 0xFF, 0x7F])
    }

    @Test func multipartPieces() {
        let m = MultipartStream(boundary: "b")
        let head = String(decoding: m.head(fields: RadioMic.fields(language: "de", toClipboard: true),
                                           fileName: "live.wav", mime: RadioMic.mime), as: UTF8.self)
        #expect(head.hasPrefix("--b\r\nContent-Disposition: form-data; name=\"response_format\"\r\n\r\njson\r\n"))
        #expect(head.contains("name=\"archive\"\r\n\r\nfalse\r\n"))
        #expect(head.contains("name=\"deliver\"\r\n\r\nclipboard\r\n"))
        #expect(head.contains("name=\"language\"\r\n\r\nde\r\n"))
        #expect(head.hasSuffix("filename=\"live.wav\"\r\nContent-Type: audio/wav\r\n\r\n"))
        #expect(String(decoding: m.tail, as: UTF8.self) == "\r\n--b--\r\n")
        #expect(m.contentType == "multipart/form-data; boundary=b")
        #expect(!RadioMic.fields(language: nil, toClipboard: false).contains { $0.0 == "deliver" })
    }
}

@Suite struct SecondMicTests {
    let pc = SecondMic.Candidate(id: "pc", startedMs: 100_000, durationMs: 600_000, source: "nurvoiced", isMeeting: true)

    @Test func matchesTheOverlappingConversation() {
        let other = SecondMic.Candidate(id: "short", startedMs: 650_000, durationMs: 30_000, source: nil, isMeeting: true)
        let m = SecondMic.match(phoneStartMs: 102_500, phoneDurationMs: 590_000, candidates: [other, pc])
        #expect(m?.recording == "pc")
        #expect(m?.offsetMs == 2_500)
    }

    @Test func phoneFirstGivesANegativeOffset() {
        let m = SecondMic.match(phoneStartMs: 99_000, phoneDurationMs: 300_000, candidates: [pc])
        #expect(m?.offsetMs == -1_000)
    }

    @Test func noMatchForOwnOrDistantOrNonMeeting() {
        let own = SecondMic.Candidate(id: "own", startedMs: 100_000, durationMs: 600_000, source: "ios", isMeeting: true)
        let memo = SecondMic.Candidate(id: "memo", startedMs: 100_000, durationMs: 600_000, source: nil, isMeeting: false)
        #expect(SecondMic.match(phoneStartMs: 100_000, phoneDurationMs: 60_000, candidates: [own, memo]) == nil)
        // only 10 s of 60 s overlap
        #expect(SecondMic.match(phoneStartMs: 690_000, phoneDurationMs: 60_000, candidates: [pc]) == nil)
        #expect(SecondMic.match(phoneStartMs: 0, phoneDurationMs: 0, candidates: [pc]) == nil)
    }

    @Test func aTakeKeepsWaitingUnderItsNewId() {
        var p = SecondMic.Pending(takes: [
            .init(recording: "a", startedMs: 5, durationMs: 6, addedMs: 7),
            .init(recording: "b", startedMs: 0, durationMs: 1, addedMs: 0),
        ])
        p.replace(recording: "a", with: "c")
        #expect(p.takes == [.init(recording: "c", startedMs: 5, durationMs: 6, addedMs: 7),
                            .init(recording: "b", startedMs: 0, durationMs: 1, addedMs: 0)])
    }

    @Test func pendingExpires() throws {
        var p = SecondMic.Pending(takes: [
            .init(recording: "a", startedMs: 0, durationMs: 1, addedMs: 0),
            .init(recording: "b", startedMs: 0, durationMs: 1, addedMs: SecondMic.Pending.maxAgeMs),
        ])
        let gone = p.expire(now: SecondMic.Pending.maxAgeMs + 1)
        #expect(gone.map(\.recording) == ["a"])
        #expect(p.takes.map(\.recording) == ["b"])
        let url = FileManager.default.temporaryDirectory
            .appendingPathComponent(UUID().uuidString).appendingPathComponent(SecondMic.Pending.fileName)
        try p.write(to: url)
        #expect(SecondMic.Pending.read(from: url) == p)
    }
}
