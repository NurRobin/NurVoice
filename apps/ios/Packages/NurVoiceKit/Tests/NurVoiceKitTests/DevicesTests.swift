import Foundation
import Testing
@testable import NurVoiceKit

@Suite struct DeviceLineTests {
    private func line(computeOnly: Bool = false, paired: Bool = true, reachable: Bool = true,
                      measuring: Bool = false, minute: Double? = nil) -> DeviceLine {
        DeviceLine(name: "desk", computeOnly: computeOnly, paired: paired, reachable: reachable,
                   measuring: measuring, minuteSeconds: minute)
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
}
