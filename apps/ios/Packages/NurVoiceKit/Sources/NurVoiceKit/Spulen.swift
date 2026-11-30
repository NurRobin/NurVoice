/// What the playhead passed when it moved from one position to another,
/// for the player's haptics (jog wheel, waveform scrubber): the strongest
/// thing wins: an end, then a mark, then the start of a sentence, then a
/// whole second.
public enum Spulereignis: Equatable, Sendable {
    /// The playhead hit the start or the end (a hard stop).
    case anschlag
    case marke
    case satz
    case sekunde

    /// `nil` when nothing was passed (the same second, no mark, no sentence).
    /// `marken` and `saetze` are times in milliseconds, in any order.
    public static func zwischen(_ von: UInt64, _ bis: UInt64, dauer: UInt64, marken: [UInt64],
                                saetze: [UInt64]) -> Spulereignis? {
        guard von != bis else { return nil }
        if dauer > 0, bis == 0 || bis >= dauer {
            return .anschlag
        }
        let lo = min(von, bis), hi = max(von, bis)
        // a point counts when the playhead arrives on it or passes it
        let ueber = { (t: UInt64) -> Bool in von < bis ? (t > lo && t <= hi) : (t >= lo && t < hi) }
        if marken.contains(where: ueber) { return .marke }
        if saetze.contains(where: { $0 > 0 && ueber($0) }) { return .satz }
        if von / 1000 != bis / 1000 { return .sekunde }
        return nil
    }

    /// Moves `position` by `sekunden`, clamped to `0...dauer`.
    public static func ziel(_ position: UInt64, um sekunden: Int, dauer: UInt64) -> UInt64 {
        ziel(position, um: sekunden, schrittMs: 1000, dauer: dauer)
    }

    /// Moves `position` by `schritte` detents of `schrittMs`, clamped to `0...dauer`.
    public static func ziel(_ position: UInt64, um schritte: Int, schrittMs: UInt64, dauer: UInt64) -> UInt64 {
        let t = Int64(position) + Int64(schritte) * Int64(schrittMs)
        return UInt64(max(0, min(Int64(dauer), t)))
    }

    /// Milliseconds per detent of the jog wheel: one second for recordings
    /// of 30 s and more; shorter ones spread over about two turns
    /// (30 detents), in steps of 50 ms and at least 100 ms, so a short
    /// snippet does not end after two detents.
    public static func schritt(dauer: UInt64) -> UInt64 {
        let roh = (dauer / 30 + 49) / 50 * 50
        return min(1000, max(100, roh))
    }
}
