import CoreHaptics
import SwiftUI
import UIKit

/// Haptics instead of the desktop's click sounds, one per kind of control
/// or event. Everything hangs on the setting "Haptik" (`\.haptikAn`).
/// What each one feels like is in `HaptikKarte`.
public enum Haptik: Sendable, Equatable, CaseIterable {
    /// A key cap touches its base.
    case taste
    case aufnahmeStart
    case aufnahmeStopp
    case marke
    case schalterAn
    case schalterAus
    /// An option is chosen, a slider snaps to a mark, the mode keys.
    case auswahl
    /// Paired, saved, copied, sent to the PC's clipboard.
    case erfolg
    /// An error, an invalid pairing, a code that does not match.
    case fehler
    /// The disc's centre key goes down onto its base.
    case scheibeDruck
    /// The centre key locks in (a tap latched the recording).
    case rast
    /// The held key comes back up and the snippet ends.
    case loslassen
    /// One detent of the jog wheel, one second of the scrubber.
    case tick
    /// The playhead crosses a sentence of the transcript.
    case satz
    /// The playhead hits the start or the end.
    case anschlag
    /// The spinning disc's index mark passes the top while a finger holds it.
    case umdrehung
    /// A lamp of the modem lights up.
    case lampe
    /// A lane was added to the multitrack display.
    case spur
    /// A key that is locked right now (the other mode while recording).
    case gesperrt

    /// The system haptic, for where Core Haptics is not there.
    public var feedback: SensoryFeedback {
        switch self {
        case .taste, .lampe, .umdrehung: .impact(weight: .light, intensity: 0.6)
        case .aufnahmeStart: .start
        case .aufnahmeStopp: .stop
        case .marke, .spur: .impact(weight: .medium)
        case .schalterAn: .impact(weight: .light, intensity: 0.8)
        case .schalterAus, .auswahl, .tick, .satz: .selection
        case .erfolg: .success
        case .fehler: .error
        case .scheibeDruck: .impact(flexibility: .rigid, intensity: 0.75)
        case .rast: .impact(weight: .heavy, intensity: 1)
        case .loslassen: .impact(flexibility: .soft, intensity: 0.6)
        case .anschlag: .impact(weight: .heavy, intensity: 0.9)
        case .gesperrt: .impact(flexibility: .soft, intensity: 0.4)
        }
    }
}

/// The haptic map: every event as transients (a click) and continuous
/// parts (a short buzz), each with intensity (how strong, 0…1) and
/// sharpness (0 dull thud … 1 crisp click), at a time in seconds. Tune
/// here; nothing else holds numbers.
public enum HaptikKarte {
    public struct Teil: Sendable {
        public let zeit: Double
        public let intensitaet: Float
        public let schaerfe: Float
        /// > 0: a continuous part of this length.
        public let dauer: Double

        static func klick(_ i: Float, _ s: Float, bei t: Double = 0) -> Teil {
            Teil(zeit: t, intensitaet: i, schaerfe: s, dauer: 0)
        }

        static func summen(_ i: Float, _ s: Float, bei t: Double = 0, dauer: Double) -> Teil {
            Teil(zeit: t, intensitaet: i, schaerfe: s, dauer: dauer)
        }
    }

    /// Faint texture: the turning disc under a finger, quiet lamps.
    public static let leise: Float = 0.22
    /// Ordinary controls.
    public static let normal: Float = 0.5
    /// The record key, marks, the hard stop.
    public static let fest: Float = 0.9

    public static func teile(_ h: Haptik) -> [Teil] {
        switch h {
        case .taste: [.klick(normal, 0.55)]
        case .schalterAn: [.klick(0.6, 0.7)]
        case .schalterAus: [.klick(0.4, 0.5)]
        case .auswahl: [.klick(0.45, 0.8)]
        case .lampe: [.klick(0.3, 0.35)]
        case .spur: [.klick(0.6, 0.4), .klick(0.35, 0.8, bei: 0.07)]
        case .tick: [.klick(0.4, 0.75)]
        case .satz: [.klick(0.6, 0.95)]
        case .umdrehung: [.klick(leise, 0.3)]
        // sharp: a mark is a point in time
        case .marke: [.klick(fest, 0.85), .summen(0.25, 0.5, bei: 0.01, dauer: 0.04)]
        // dull and short twice: nothing gives way
        case .gesperrt: [.klick(0.45, 0.05), .klick(0.3, 0.05, bei: 0.05)]
        case .anschlag: [.klick(1, 0.1), .summen(0.5, 0.05, bei: 0.005, dauer: 0.07)]
        // heavy and dull: the platter goes down onto its base
        case .scheibeDruck: [.klick(fest, 0.2), .summen(0.35, 0.1, bei: 0.005, dauer: 0.04)]
        // crisp double click: the key locks in
        case .rast: [.klick(1, 0.95), .klick(0.7, 1, bei: 0.055)]
        // soft: the key comes back up
        case .loslassen: [.klick(0.55, 0.3)]
        case .aufnahmeStart: [.klick(0.7, 0.5), .summen(0.35, 0.3, bei: 0.02, dauer: 0.12)]
        case .aufnahmeStopp: [.klick(fest, 0.45), .klick(0.45, 0.2, bei: 0.09)]
        case .erfolg: [.klick(0.5, 0.6), .klick(0.7, 0.6, bei: 0.08), .klick(1, 0.7, bei: 0.16)]
        case .fehler: [.klick(0.9, 0.9), .klick(0.9, 0.9, bei: 0.12), .klick(0.6, 0.5, bei: 0.24)]
        }
    }
}

/// Plays the haptic map on the Taptic Engine through Core Haptics, at
/// once (from gesture code, faster than a view update). Without Core
/// Haptics it falls back to the UIKit generators. The engine shuts itself
/// down when idle and restarts after a reset or an interruption.
@MainActor
public final class HaptikGeber {
    public static let shared = HaptikGeber()

    private var engine: CHHapticEngine?
    private let kannCore = CHHapticEngine.capabilitiesForHardware().supportsHaptics
    private var muster: [Haptik: CHHapticPattern] = [:]
    private var letzterTick = Date.distantPast
    private let starr = UIImpactFeedbackGenerator(style: .rigid)
    private let wahl = UISelectionFeedbackGenerator()
    private let meldung = UINotificationFeedbackGenerator()

    private init() {}

    /// Call when a finger lands: the first pulse then comes without delay.
    public func vorbereiten() {
        if kannCore {
            _ = laufendeEngine()
        } else {
            starr.prepare()
        }
    }

    /// Plays `h` if `an` (the setting "Haptik"). `staerke` scales the
    /// intensity (the jog wheel ticks harder the faster it turns). Ticks
    /// closer than 20 ms are merged: the engine cannot tell them apart.
    public func spiele(_ h: Haptik, an: Bool, staerke: Float = 1) {
        guard an else { return }
        if h == .tick || h == .umdrehung || h == .satz {
            let jetzt = Date()
            guard jetzt.timeIntervalSince(letzterTick) > 0.02 else { return }
            letzterTick = jetzt
        }
        guard kannCore, let engine = laufendeEngine(), let pattern = muster(h, staerke: staerke) else {
            ersatz(h)
            return
        }
        do {
            try engine.makePlayer(with: pattern).start(atTime: CHHapticTimeImmediate)
        } catch {
            ersatz(h)
        }
    }

    private func laufendeEngine() -> CHHapticEngine? {
        if let engine { return engine }
        do {
            let e = try CHHapticEngine()
            e.playsHapticsOnly = true
            e.isAutoShutdownEnabled = true
            e.stoppedHandler = { _ in
                Task { @MainActor in HaptikGeber.shared.engine = nil }
            }
            e.resetHandler = {
                Task { @MainActor in
                    let g = HaptikGeber.shared
                    g.muster = [:]
                    try? g.engine?.start()
                }
            }
            try e.start()
            engine = e
            return e
        } catch {
            return nil
        }
    }

    private func muster(_ h: Haptik, staerke: Float) -> CHHapticPattern? {
        if staerke == 1, let m = muster[h] { return m }
        let events = HaptikKarte.teile(h).map { t -> CHHapticEvent in
            let p = [
                CHHapticEventParameter(parameterID: .hapticIntensity, value: min(1, t.intensitaet * staerke)),
                CHHapticEventParameter(parameterID: .hapticSharpness, value: t.schaerfe),
            ]
            return t.dauer > 0
                ? CHHapticEvent(eventType: .hapticContinuous, parameters: p, relativeTime: t.zeit, duration: t.dauer)
                : CHHapticEvent(eventType: .hapticTransient, parameters: p, relativeTime: t.zeit)
        }
        guard let m = try? CHHapticPattern(events: events, parameters: []) else { return nil }
        if staerke == 1 { muster[h] = m }
        return m
    }

    private func ersatz(_ h: Haptik) {
        switch h {
        case .schalterAus, .auswahl, .tick, .satz: wahl.selectionChanged()
        case .erfolg: meldung.notificationOccurred(.success)
        case .fehler: meldung.notificationOccurred(.error)
        default: starr.impactOccurred(intensity: CGFloat(HaptikKarte.teile(h).first?.intensitaet ?? 0.5))
        }
    }
}

public extension EnvironmentValues {
    /// The setting "Haptik"; off silences every `haptik(_:trigger:)`.
    @Entry var haptikAn: Bool = true
}

public extension View {
    /// Plays `haptik` whenever `trigger` changes (if haptics are on).
    func haptik<V: Equatable>(_ haptik: Haptik, trigger: V) -> some View {
        modifier(HaptikModifier(trigger: trigger) { _, _ in haptik })
    }

    /// Plays what `haptik` returns for a change of `trigger`, nothing for `nil`.
    func haptik<V: Equatable>(trigger: V, _ haptik: @escaping (V, V) -> Haptik?) -> some View {
        modifier(HaptikModifier(trigger: trigger, haptik: haptik))
    }
}

private struct HaptikModifier<V: Equatable>: ViewModifier {
    @Environment(\.haptikAn) private var an
    let trigger: V
    let haptik: (V, V) -> Haptik?

    func body(content: Content) -> some View {
        content.onChange(of: trigger) { old, new in
            if let h = haptik(old, new) { HaptikGeber.shared.spiele(h, an: an) }
        }
    }
}
