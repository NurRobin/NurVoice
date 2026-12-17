import Foundation
import Testing
@testable import NurVoiceKit

@Suite struct DeviceLineTests {
    private func line(computeOnly: Bool = false, paired: Bool = true, reachable: Bool = true,
                      measuring: Bool = false, minute: Double? = nil,
                      ownership: Ownership = .mine, enabled: Bool = false) -> DeviceLine {
        DeviceLine(name: "desk", computeOnly: computeOnly, paired: paired, reachable: reachable,
                   measuring: measuring, minuteSeconds: minute, ownership: ownership, enabled: enabled)
    }

    @Test func aMeasuredDeviceShowsTimeForAMinute() {
        #expect(line(minute: 3).number == "1 min ≈ 3 s")
        #expect(line(minute: 0.4).number == "1 min ≈ 1 s")
        #expect(line(minute: 20.4).number == "1 min ≈ 20 s")
        // from a minute and a half on, whole minutes
        #expect(line(minute: 89).number == "1 min ≈ 89 s")
        #expect(line(minute: 120).number == "1 min ≈ 2 min")
    }

    @Test func aDeviceWithoutANumberIsMeasuring() {
        #expect(line(measuring: true).number == "measuring…")
        #expect(line().number == nil)
    }

    @Test func anUnreachableDeviceKeepsItsNumberAndIsDimmed() {
        let l = line(reachable: false, minute: 3)
        #expect(l.dimmed)
        #expect(l.number == "1 min ≈ 3 s")
        #expect(!line().dimmed)
    }

    @Test func aDeviceTheyAreNotPairedWithSaysSo() {
        #expect(line(paired: false, reachable: false, measuring: true).number == "not paired")
    }

    @Test func onlyTheNarrowRoleIsNamed() {
        #expect(line(computeOnly: true).hint == "computes only")
        #expect(line().hint == nil)
    }

    @Test func aForeignMachineIsDimmedAndHasNoNumberWhileItsSwitchIsOff() {
        let off = line(measuring: false, minute: 3, ownership: .foreign, enabled: false)
        #expect(off.dimmed)
        #expect(off.number == nil)
        let on = line(minute: 3, ownership: .foreign, enabled: true)
        #expect(!on.dimmed)
        #expect(on.number == "1 min ≈ 3 s")
        // the switch means nothing for the user's own PC
        #expect(!line(minute: 3, ownership: .mine, enabled: false).dimmed)
    }
}

@Suite struct OwnershipTests {
    @Test func theCoreAnswerMapsBothWays() {
        #expect(Ownership(own: true) == .mine)
        #expect(Ownership(own: false) == .foreign)
        #expect(Ownership(own: nil) == .unasked)
        #expect(Ownership.mine.own == true)
        #expect(Ownership.foreign.own == false)
        #expect(Ownership.unasked.own == nil)
    }

    @Test func theNodesWordOnlyPreselects() {
        #expect(Ownership.suggested(claimsOwn: true) == .mine)
        #expect(Ownership.suggested(claimsOwn: false) == .foreign)
        // a machine that said nothing preselects nothing
        #expect(Ownership.suggested(claimsOwn: nil) == .unasked)
    }

    @Test func changingTheAnswerIsConfirmedAndOnlyBecomingMineSyncsTheList() throws {
        let toMine = try #require(OwnershipChange(from: .foreign, to: .mine))
        #expect(toMine.needsConfirmation && toMine.syncsList)
        let toForeign = try #require(OwnershipChange(from: .mine, to: .foreign))
        #expect(toForeign.needsConfirmation && !toForeign.syncsList)
        // an unasked machine answered from the page is a change too
        #expect(OwnershipChange(from: .unasked, to: .mine)?.syncsList == true)
        // no change, and no way back to "not asked"
        #expect(OwnershipChange(from: .mine, to: .mine) == nil)
        #expect(OwnershipChange(from: .mine, to: .unasked) == nil)
    }

    @Test func thePageSeparatesOwnDevicesFromForeignMachinesAndThoseNotAskedAbout() {
        let all: [(String, Ownership)] = [("desk", .mine), ("tester", .foreign), ("new", .unasked),
                                          ("laptop", .mine), ("review", .foreign)]
        let s = DeviceSections(all) { $0.1 }
        #expect(s.own.map(\.0) == ["desk", "laptop"])
        #expect(s.foreign.map(\.0) == ["tester", "review"])
        #expect(s.unasked.map(\.0) == ["new"])
    }
}

@Suite struct SyncNoticeTests {
    @Test func aNodeWithoutAnswerIsNamedInsteadOfAllSynced() {
        #expect(SyncNotice(unasked: 1, received: 0, sent: 0) == .assignPc)
        #expect(SyncNotice(unasked: 2, received: 3, sent: 1) == .assignPc)
        #expect(SyncNotice(unasked: 0, received: 0, sent: 0) == .allSynced)
        #expect(SyncNotice(unasked: 0, received: 3, sent: 1) == .synced(received: 3, sent: 1))
    }

    @Test func theSheetPreselectsFromTheClaimAndNeedsEveryAnswer() {
        var a = OwnershipAnswers([("a", true), ("b", false), ("c", nil)])
        #expect(a["a"] == .mine)
        #expect(a["b"] == .foreign)
        #expect(a["c"] == .unasked)
        #expect(!a.complete, "a node that said nothing has to be chosen for")
        a["c"] = .foreign
        #expect(a.complete)
        #expect(!OwnershipAnswers([]).complete)
    }

    @Test func writesLeaveOutAnswersGivenMeanwhile() {
        var a = OwnershipAnswers([("a", true), ("b", nil), ("c", false)])
        a["b"] = .mine
        // "c" was answered in the settings while the sheet was open
        let w = a.writes(stillUnasked: ["a", "b"])
        #expect(w.map(\.device) == ["a", "b"])
        #expect(w.map(\.own) == [true, true])
        #expect(OwnershipAnswers([("x", nil)]).writes(stillUnasked: ["x"]).isEmpty)
    }
}
