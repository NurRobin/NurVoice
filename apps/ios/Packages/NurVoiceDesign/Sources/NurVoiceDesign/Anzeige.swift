import Observation
import SwiftUI

/// A measured value in Doto: recording time, player time, percent, MB,
/// the pairing code. VoiceOver reads `gesprochen` ("4 Minuten 31").
public struct Anzeige: View {
    let text: String
    let groesse: AnzeigeGroesse
    let farbe: Color
    let gesprochen: String?

    public init(_ text: String, _ groesse: AnzeigeGroesse = .s, farbe: Color = T.ink, gesprochen: String? = nil) {
        self.text = text
        self.groesse = groesse
        self.farbe = farbe
        self.gesprochen = gesprochen
    }

    public var body: some View {
        DotoText(text, font: Stil.anzeige(groesse).font, farbe: farbe, schein: groesse.schein, geist: groesse != .s)
            .lineLimit(1)
            .minimumScaleFactor(0.5)
            .dynamicTypeSize(...DynamicTypeSize.accessibility2)
            .accessibilityLabel(gesprochen ?? text)
    }

    /// "4 minutes 31 seconds" for 271 s, as VoiceOver should say a time.
    public static func gesprochen(sekunden: Int) -> String {
        let h = sekunden / 3600, m = (sekunden % 3600) / 60, s = sekunden % 60
        var teile: [String] = []
        if h > 0 { teile.append(h == 1 ? String(localized: "1 hour") : String(localized: "\(h) hours")) }
        if m > 0 { teile.append(m == 1 ? String(localized: "1 minute") : String(localized: "\(m) minutes")) }
        if s > 0 || teile.isEmpty { teile.append(s == 1 ? String(localized: "1 second") : String(localized: "\(s) seconds")) }
        return teile.joined(separator: " ")
    }
}

/// The four strokes of a recording's way (recorded › sent › waiting at the
/// PC › recognised): done in ink, the current one orange, open ones sunken.
public struct Band: View {
    let fertig: Int
    let jetzt: Int?
    let gesamt: Int

    /// `fertig` strokes are done; `jetzt` (0-based) is the current one.
    public init(fertig: Int, jetzt: Int?, gesamt: Int = 4) {
        self.fertig = fertig
        self.jetzt = jetzt
        self.gesamt = gesamt
    }

    public var body: some View {
        HStack(spacing: 3) {
            ForEach(0..<gesamt, id: \.self) { i in
                Rectangle()
                    .fill(i < fertig ? T.ink : i == jetzt ? T.signal : T.sunken)
                    .frame(width: 18, height: 4)
            }
        }
        .nvAnimation(T.dauer, value: fertig)
        .accessibilityHidden(true)
    }
}

/// Keeps the last levels of a recording for the level track and the disc:
/// while it runs, and after its stop, until the next recording begins.
///
/// It belongs to the app, not to a screen, so it goes on collecting while
/// the app is in the background; what it still missed (the app was
/// suspended) is put in from the audio by whoever owns the recording.
@MainActor
@Observable
public final class PegelSammler {
    public private(set) var werte: [Float] = []
    /// Highest level since the start, 0…1 (linear amplitude).
    public private(set) var spitze: Float = 0
    /// The recording the values belong to (its journal's id), if any.
    public private(set) var herkunft: UUID?
    /// Recorded time at the newest value, in milliseconds.
    public private(set) var laengeMs: UInt64 = 0
    /// Marks of the recording in seconds of recorded time.
    public private(set) var marken: [Double] = []
    /// The recording still runs; false once it was closed, the values stand.
    public private(set) var laeuft = false
    /// How many values came in since `beginne`, so a caller can tell how many
    /// arrived while it was busy (`seit`).
    public private(set) var gesamt = 0
    /// Time passed that no value covers (the app was suspended): to be
    /// rebuilt from the audio. Cleared by `ersetze`.
    public private(set) var luecke = false
    let kapazitaet: Int

    public init(kapazitaet: Int = 90) {
        self.kapazitaet = kapazitaet
    }

    /// A new recording: forgets the last one.
    public func beginne(herkunft: UUID?) {
        leeren()
        self.herkunft = herkunft
        laeuft = true
    }

    public func neu(_ wert: Float) {
        let v = min(1, max(0, wert))
        werte.append(v)
        if werte.count > kapazitaet { werte.removeFirst(werte.count - kapazitaet) }
        spitze = max(spitze, v)
        gesamt += 1
    }

    public func markiereLuecke() {
        luecke = true
    }

    /// The collection starts in the middle of a recording (the app came to the
    /// foreground while it ran): the time before is silence for now, to be
    /// rebuilt from the audio. Only fills what is missing before the values.
    public func fuelleLeereBis(laengeMs ms: UInt64, binMs: Double) {
        let soll = min(kapazitaet, Int(Double(ms) / binMs))
        if werte.count < soll { werte.insert(contentsOf: [Float](repeating: 0, count: soll - werte.count), at: 0) }
        laengeMs = ms
        luecke = true
    }

    /// A value of the running recording with its length so far and its marks.
    public func neu(_ wert: Float, laengeMs: UInt64, marken: [Double]) {
        // time that passed without a value (a late tick) keeps the values on the time line
        if self.laengeMs > 0, laengeMs > self.laengeMs {
            let fehlt = Int(Double(laengeMs - self.laengeMs) / 100) - 1
            if fehlt > 0 { werte.append(contentsOf: [Float](repeating: 0, count: min(fehlt, kapazitaet))) }
        }
        neu(wert)
        self.laengeMs = laengeMs
        if self.marken != marken { self.marken = marken }
    }

    /// The recording ended: the values stand as they are.
    public func schliesse(laengeMs: UInt64) {
        self.laengeMs = laengeMs
        laeuft = false
    }

    /// A trace from the disk: stands, belongs to a finished recording.
    public func stelleHer(werte: [Float], herkunft: UUID, laengeMs: UInt64, marken: [Double]) {
        leeren()
        self.werte = Array(werte.suffix(kapazitaet))
        spitze = self.werte.max() ?? 0
        self.herkunft = herkunft
        self.laengeMs = laengeMs
        self.marken = marken
        laeuft = false
    }

    /// The values of a recording that keeps running, recomputed from its
    /// audio (the caller adds what came in meanwhile, see `neueste`).
    public func ersetze(durch werte: [Float]) {
        self.werte = Array(werte.suffix(kapazitaet))
        spitze = max(spitze, self.werte.max() ?? 0)
        luecke = false
    }

    /// The newest `anzahl` values.
    public func neueste(_ anzahl: Int) -> [Float] {
        Array(werte.suffix(max(0, anzahl)))
    }

    public func leeren() {
        werte = []
        spitze = 0
        herkunft = nil
        laengeMs = 0
        marken = []
        laeuft = false
        gesamt = 0
        luecke = false
    }

    /// The peak in dBFS, e.g. "-9 dB"; "–" before anything was heard.
    public var spitzeDB: String {
        guard spitze > 0.0001 else { return "–" }
        return "\(Int((20 * log10(spitze)).rounded())) dB"
    }
}

/// The level track of a running recording (desktop `Pegelspur`): 4 pt bars,
/// newest on the right, fading to the left; yellow clip lines, clipping
/// bars orange, silence as a 2 pt dash.
public struct Pegelspur: View {
    let werte: [Float]
    let hoehe: CGFloat
    let clip: Float
    let mitRahmen: Bool
    let breite: CGFloat
    let abstand: CGFloat

    public init(werte: [Float], hoehe: CGFloat = 74, clip: Float = 0.89, mitRahmen: Bool = true,
                breite: CGFloat = 4, abstand: CGFloat = 2) {
        self.werte = werte
        self.hoehe = hoehe
        self.clip = clip
        self.mitRahmen = mitRahmen
        self.breite = breite
        self.abstand = abstand
    }

    public var body: some View {
        Canvas { ctx, size in
            let schritt = breite + abstand
            let n = max(1, Int((size.width + abstand) / schritt))
            let sichtbar = Array(werte.suffix(n))
            let start = size.width - CGFloat(sichtbar.count) * schritt + abstand
            for (i, v) in sichtbar.enumerated() {
                // perceived loudness: square root of the amplitude
                let laut = CGFloat(sqrt(v))
                let h = v < 0.003 ? 2 : max(3, laut * hoehe)
                let x = start + CGFloat(i) * schritt
                let rect = CGRect(x: x, y: (size.height - h) / 2, width: breite, height: h)
                let alpha = mitRahmen ? 0.18 + 0.82 * Double(i + n - sichtbar.count) / Double(max(1, n - 1)) : 1
                let farbe = v >= clip ? T.signal : T.ink
                ctx.fill(Path(roundedRect: rect, cornerRadius: T.Radius.pegel), with: .color(farbe.opacity(alpha)))
            }
            if mitRahmen {
                let oben = (size.height - hoehe) / 2
                for y in [oben, size.height - oben] {
                    ctx.fill(Path(CGRect(x: 0, y: y, width: size.width, height: 1)), with: .color(T.gelb))
                }
            }
        }
        .frame(height: mitRahmen ? hoehe + 30 : hoehe)
        .overlay(alignment: .top) { if mitRahmen { Linie() } }
        .overlay(alignment: .bottom) { if mitRahmen { Linie() } }
        .accessibilityHidden(true)
    }
}

#Preview("Anzeige hell") {
    AnzeigeVorschau()
}

#Preview("Anzeige dunkel") {
    AnzeigeVorschau().preferredColorScheme(.dark)
}

private struct AnzeigeVorschau: View {
    var body: some View {
        VStack(alignment: .leading, spacing: 14) {
            Anzeige("04:31", .xl, gesprochen: Anzeige.gesprochen(sekunden: 271))
            HStack { Anzeige("62", .m); Text(verbatim: "%").nvStil(.klein).foregroundStyle(T.muted) }
            Anzeige("A3F9 2C71", .m)
            HStack(spacing: 10) { Band(fertig: 1, jetzt: 1); Beschriftung("uploading", farbe: T.ink) }
            HStack(spacing: 10) { Band(fertig: 3, jetzt: 3); Lauflicht(); Beschriftung("transcribing …") }
            Pegelspur(werte: (0..<80).map { i in
                i == 70 ? 0.95 : (18...21).contains(i) ? 0 : Float(0.05 + 0.35 * abs(sin(Double(i) * 0.31)))
            })
            Pegelspur(werte: (0..<10).map { Float(0.1 + 0.08 * Double($0 % 4)) }, hoehe: 18, mitRahmen: false,
                      breite: 3, abstand: 2)
                .frame(width: 50)
        }
        .padding(T.Raum.rand)
        .frame(maxHeight: .infinity, alignment: .top)
        .background(T.canvas)
    }
}

extension AnzeigeGroesse {
    /// Radius of the phosphor glow in a display.
    var schein: CGFloat {
        switch self {
        case .xl: 6
        case .l: 4
        case .m: 3
        case .s: 2
        }
    }
}
