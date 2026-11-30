import Testing
@testable import NurVoiceKit

@Suite struct SpulenTests {
    let dauer: UInt64 = 60_000
    let marken: [UInt64] = [12_000]
    let saetze: [UInt64] = [0, 4_500, 20_000]

    func e(_ von: UInt64, _ bis: UInt64) -> Spulereignis? {
        Spulereignis.zwischen(von, bis, dauer: dauer, marken: marken, saetze: saetze)
    }

    @Test func aWholeSecondTicks() {
        #expect(e(1_200, 1_900) == nil)
        #expect(e(1_900, 2_100) == .sekunde)
        #expect(e(2_100, 1_900) == .sekunde)
    }

    @Test func sentencesAndMarksWinOverSeconds() {
        #expect(e(4_000, 5_000) == .satz)
        #expect(e(5_000, 4_000) == .satz)
        #expect(e(11_000, 13_000) == .marke)
        // a mark and a sentence in one move: the mark
        #expect(Spulereignis.zwischen(3_000, 30_000, dauer: dauer, marken: marken, saetze: saetze) == .marke)
        // the sentence at 0 is the start, not a sentence to tick
        #expect(e(900, 300) == nil)
    }

    @Test func arrivingOnAPointCountsOnce() {
        #expect(e(11_000, 12_000) == .marke)
        #expect(e(12_000, 12_500) == nil)
    }

    @Test func theEndsAreAHardStop() {
        #expect(e(500, 0) == .anschlag)
        #expect(e(59_000, 60_000) == .anschlag)
        #expect(e(0, 0) == nil)
    }

    @Test func targetsStayInside() {
        #expect(Spulereignis.ziel(3_000, um: -5, dauer: dauer) == 0)
        #expect(Spulereignis.ziel(58_000, um: 10, dauer: dauer) == 60_000)
        #expect(Spulereignis.ziel(10_000, um: 1, dauer: dauer) == 11_000)
        #expect(Spulereignis.ziel(500, um: 3, schrittMs: 100, dauer: 2_000) == 800)
        #expect(Spulereignis.ziel(1_900, um: 5, schrittMs: 100, dauer: 2_000) == 2_000)
    }

    @Test func shortRecordingsGetFinerDetents() {
        #expect(Spulereignis.schritt(dauer: 2_000) == 100)
        #expect(Spulereignis.schritt(dauer: 9_000) == 300)
        #expect(Spulereignis.schritt(dauer: 30_000) == 1_000)
        #expect(Spulereignis.schritt(dauer: 3_600_000) == 1_000)
        #expect(Spulereignis.schritt(dauer: 0) == 100)
    }
}
