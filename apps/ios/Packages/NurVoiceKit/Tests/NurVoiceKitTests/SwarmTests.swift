import Foundation
import Testing
@testable import NurVoiceKit

@Suite struct SwarmMemberTests {
    private func member(local: Bool = false, kind: String? = nil, profile: String? = nil, tasks: [String] = [],
                        share: Bool? = nil, receive: Bool? = nil, editable: Bool = true) -> SwarmMember {
        SwarmMember(id: "a", name: "Falter", local: local, kind: kind, profile: profile, tasks: tasks,
                    shareNew: share, receive: receive, editable: editable)
    }

    @Test func theKindComesFromTheDeviceElseFromItsProfile() {
        #expect(member(kind: "laptop", profile: "desktop").shape == .laptop)
        #expect(member(profile: "desktop").shape == .other)
        #expect(member(profile: "gpu").isServer)
        // a kind a newer version sends is shown neutrally
        #expect(member(kind: "watch").kindWord == "device")
        #expect(member(kind: "watch").tasks.isEmpty)
    }

    @Test func tasksReadAsWordsInOneOrder() {
        #expect(member(kind: "pc", profile: "desktop", tasks: ["collection", "compute"]).summary == "PC · transcribes")
        #expect(member(kind: "iphone", profile: "mobile", tasks: ["record", "collection"]).summary == "iPhone · records")
        #expect(member(kind: "server", profile: "home", tasks: ["collection", "router", "compute", "later"]).taskWords
            == ["transcribes", "routes jobs", "stores recordings"])
        #expect(member(kind: "server", tasks: ["compute.external", "cache"]).taskWords
            == ["transcribes through a service", "stores temporarily"])
    }

    @Test func theListLeavesOutWhatEveryDeviceDoes() {
        let pc = member(kind: "pc", tasks: ["collection", "compute"])
        #expect(pc.taskWords == ["transcribes", "stores recordings"])
        #expect(pc.summary == "PC · transcribes")
        #expect(member(kind: "pc", tasks: ["collection"]).summary == "PC · stores recordings")
        #expect(member(kind: "server", tasks: ["compute", "collection"]).summary == "Server · transcribes · stores recordings")
    }

    @Test func onlyARecentContactIsOnline() {
        var m = member()
        #expect(m.presence == .unknown)
        m.lastSeenMs = 1_000_000
        #expect(m.presence == .last(Date(timeIntervalSince1970: 1000)))
        #expect(m.onlineUntil == nil)
        m.reachable = false
        #expect(m.presence == .last(Date(timeIntervalSince1970: 1000)))
        m.reachable = true
        #expect(m.presence == .online)
        #expect(m.onlineUntil == Date(timeIntervalSince1970: 1120))
        m.local = true
        #expect(m.onlineUntil == nil)
    }

    @Test func anotherDeviceCanOnlyBeRestricted() {
        let open = member(share: true, receive: true)
        #expect(open.canChange(.shareNew) && open.canChange(.receive))
        #expect(!open.locked(.shareNew))
        let half = member(share: false, receive: true)
        #expect(!half.canChange(.shareNew) && half.locked(.shareNew))
        #expect(half.canChange(.receive))
    }

    @Test func thisDeviceChangesBothWays() {
        let me = member(local: true, share: false, receive: true)
        #expect(me.canChange(.shareNew) && me.canChange(.receive))
        #expect(!me.locked(.shareNew))
    }

    @Test func unknownRulesAreNeverAPermission() {
        let old = member()
        #expect(old.word(.shareNew) == nil && old.word(.receive) == nil)
        #expect(!old.canChange(.shareNew) && !old.locked(.shareNew))
        #expect(!member(share: true, editable: false).canChange(.shareNew))
        #expect(!member(kind: "server", share: true, receive: true).canChange(.receive))
    }

    @Test func theOverviewSaysBothRules() {
        let m = member(share: true, receive: false)
        #expect(m.word(.shareNew) == "shares new")
        #expect(m.word(.receive) == "receives nothing")
        #expect(member(share: false, receive: true).word(.shareNew) == "new stays local")
    }
}

@Suite struct SwarmSyncTroubleTests {
    @Test func aDeviceThatIsOffIsNoAlarm() {
        #expect(!SwarmSyncTrouble.onTop(reasons: [], anyOtherOnline: false))
        #expect(!SwarmSyncTrouble.onTop(reasons: ["unreachable"], anyOtherOnline: true))
        #expect(SwarmSyncTrouble.onTop(reasons: ["unreachable"], anyOtherOnline: false))
        #expect(SwarmSyncTrouble.onTop(reasons: ["unreachable", "failed"], anyOtherOnline: true))
    }
}

@Suite struct SwarmTimeTests {
    private var cal: Calendar {
        var c = Calendar(identifier: .gregorian)
        c.timeZone = TimeZone(identifier: "Europe/Berlin")!
        return c
    }

    private func at(_ y: Int, _ m: Int, _ d: Int, _ h: Int, _ min: Int) -> Date {
        cal.date(from: DateComponents(year: y, month: m, day: d, hour: h, minute: min))!
    }

    private func text(_ d: Date) -> String {
        SwarmTime.text(d, now: at(2026, 3, 1, 10, 31), style: .h24, locale: Locale(identifier: "de_DE"), calendar: cal)
    }

    @Test func nearTimesAreWordsAndOldOnesDates() {
        #expect(text(at(2026, 3, 1, 8, 15)) == "today, 08:15")
        #expect(text(at(2026, 2, 28, 21, 40)) == "yesterday, 21:40")
        #expect(text(at(2026, 1, 12, 9, 0)) == "12. Jan.")
        #expect(text(at(2025, 8, 12, 9, 0)) == "12. Aug. 2025")
    }
}

@Suite struct ShareMarkTests {
    @Test func theSignSaysWhereARecordingIs() {
        #expect(ShareMark(shared: nil, madeHere: true, originName: nil) == nil)
        #expect(ShareMark(shared: false, madeHere: true, originName: nil) == .local)
        #expect(ShareMark(shared: true, madeHere: true, originName: nil) == .shared)
        #expect(ShareMark(shared: true, madeHere: false, originName: "Folio") == .received(from: "Folio"))
        #expect(ShareMark.received(from: "Folio").spoken == "shared, from Folio")
        #expect(ShareMark.received(from: nil).spoken == "shared")
    }
}

@Suite struct CloudAccessTests {
    private func access(entitled: Bool = false, _ grant: String? = nil, approval: Bool = false,
                        testFlight: Bool? = false) -> CloudAccess {
        CloudAccess(entitled: entitled, grantClass: grant, hasApproval: approval, testFlight: testFlight)
    }

    @Test func aSubscriptionTestFlightOrAnApprovalOpenTheCloud() {
        #expect(access(entitled: true, "beta") == .subscription)
        #expect(access("subscription") == .subscription)
        #expect(access("beta") == .testFlight)
        #expect(access(testFlight: true) == .testFlight)
        #expect(access("trial") == .trial)
        #expect(access(approval: true) == .granted)
    }

    @Test func onlyAStoreCopyWithoutAnyIsLocked() {
        #expect(access() == .none)
        #expect(access().word == "no subscription")
        // the store did not answer: nothing is claimed
        #expect(access(testFlight: nil) == .granted)
        #expect(CloudAccess.granted.word == nil)
    }
}

@Suite struct RevokedTransfersTests {
    private func entry(_ task: Int, _ transfer: String, active: Bool = true) -> RevokedTransfers.Entry {
        .init(task: task, transfer: transfer, active: active)
    }

    @Test func aCancelledUploadBlocksItsJobUntilTheSessionLetsGo() {
        var revoked = RevokedTransfers()
        let running = [entry(1, "up:7"), entry(2, "up:8"), entry(3, "res:9")]
        let first = revoked.revoke(["up:7"], among: running)
        #expect(first == [1])

        // cancelled, but its answer can still come
        let ending = [entry(1, "up:7", active: false), entry(2, "up:8"), entry(3, "res:9")]
        #expect(revoked.inFlight(ending) == ["up:7", "up:8", "res:9"])
        let second = revoked.revoke(["up:7"], among: ending)
        #expect(second.isEmpty)

        let ended = [1, 1, 2].map { revoked.ended($0) }
        #expect(ended == [true, false, false])
        #expect(revoked.inFlight([entry(2, "up:8")]) == ["up:8"])
    }

    @Test func aTaskCancelledByTheUserIsNotInFlight() {
        let revoked = RevokedTransfers()
        #expect(revoked.inFlight([entry(1, "up:7", active: false)]).isEmpty)
    }
}

@Suite struct NoteDraftTests {
    @Test func aNoteIsWrittenOnceAndOnlyWhenItDiffers() {
        var draft = NoteDraft()
        var written: [String?] = []
        draft.type("a", saved: "a", recording: "r")
        draft.save(of: "r") { written.append($0) }
        draft.type("", saved: "a", recording: "r")
        draft.save(of: "r") { written.append($0) }
        draft.save(of: "r") { written.append($0) }
        #expect(written == [nil])
        draft.type("b", saved: "a", recording: "r")
        draft.type("a", saved: "a", recording: "r")
        #expect(!draft.waits(for: "r"))
    }

    @Test func aFailedWriteKeepsTheTextAndAnotherRecordingLeavesItAlone() {
        struct Broken: Error {}
        var draft = NoteDraft()
        draft.type("b", saved: "", recording: "r")
        #expect(throws: Broken.self) { try draft.save(of: "r") { _ in throw Broken() } }
        draft.type("x", saved: "x", recording: "other")
        draft.save(of: "other") { _ in Issue.record("not its note") }
        draft.move(from: "r", to: "s")
        var written: String?
        draft.save(of: "s") { written = $0 }
        #expect(written == "b" && !draft.waits(for: "s"))
    }
}
