import SwiftUI

/// What the platter shows of the audio. Chosen in the settings; every
/// picture keeps the turning disc and its time scale of 24° a second (one
/// turn is 15 s), with 12 o'clock as now.
public enum ScheibenBild: String, CaseIterable, Sendable {
    /// A record groove: the audio written along an inward spiral that winds
    /// tighter the longer it runs and spills off at the label ring.
    case spirale
    /// A polar dot matrix: 48 spokes of five dots, lit with the level.
    case punkte
    /// Three scales: 15 s of level outside, the running minute, the minutes
    /// of the recording inside.
    case ringe

    public var titel: String {
        switch self {
        case .spirale: String(localized: "spiral")
        case .punkte: String(localized: "dots")
        case .ringe: String(localized: "rings")
        }
    }
}

extension EnvironmentValues {
    @Entry public var scheibenBild: ScheibenBild = .spirale
}

/// The audio a platter draws: the level over time around `jetzt`.
public struct Tonspur: Sendable {
    public enum Art: Sendable {
        /// Listening: the whole recording is known, what is still to hear lies ahead.
        case player
        /// Recording: only the past exists.
        case recorder
    }

    public var art: Art
    /// Seconds.
    public var jetzt: Double
    /// Seconds; for the recorder the length so far.
    public var dauer: Double
    /// Linear level 0…1, `rate` values a second, the first at `start`.
    public var werte: [Float]
    public var rate: Double
    public var start: Double
    /// Seconds.
    public var marken: [Double]

    public init(art: Art, jetzt: Double, dauer: Double, werte: [Float], rate: Double, start: Double = 0,
                marken: [Double] = []) {
        self.art = art
        self.jetzt = jetzt
        self.dauer = dauer
        self.werte = werte
        self.rate = rate
        self.start = start
        self.marken = marken
    }

    /// Where nothing is known any more.
    var ende: Double { art == .recorder ? jetzt : dauer }

    /// The loudest value in `[t, t + d)`, as perceived loudness (square
    /// root of the amplitude); `nil` outside the audio.
    func pegel(_ t: Double, _ d: Double) -> CGFloat? {
        guard rate > 0, t >= 0, t < ende, !werte.isEmpty else { return nil }
        let a = Int(((t - start) * rate).rounded(.down))
        let b = max(a + 1, Int(((t + d - start) * rate).rounded(.up)))
        let von = max(0, a), bis = min(werte.count, b)
        guard von < bis else { return nil }
        var m: Float = 0
        for i in von..<bis { m = max(m, werte[i]) }
        return CGFloat(m.squareRoot())
    }
}

/// Drawing of the pictures in the platter's screen frame (they do not turn
/// with the view; time moves them). Angles are degrees clockwise from
/// 12 o'clock.
enum ScheibenZeichnung {
    static let grad = 24.0

    static func zeichne(_ bild: ScheibenBild, _ ctx: GraphicsContext, c: CGPoint, r: CGFloat, spur: Tonspur) {
        switch bild {
        case .spirale: spirale(ctx, c: c, r: r, spur: spur)
        case .punkte: punkte(ctx, c: c, r: r, spur: spur)
        case .ringe: ringe(ctx, c: c, r: r, spur: spur)
        }
    }

    static func ort(_ c: CGPoint, _ r: CGFloat, _ g: Double) -> CGPoint {
        let a = g * .pi / 180
        return CGPoint(x: c.x + CGFloat(sin(a)) * r, y: c.y - CGFloat(cos(a)) * r)
    }

    static func strahl(_ p: inout Path, _ c: CGPoint, _ g: Double, _ r0: CGFloat, _ r1: CGFloat) {
        p.move(to: ort(c, r0, g))
        p.addLine(to: ort(c, r1, g))
    }

    static func punkt(_ p: inout Path, _ c: CGPoint, _ g: Double, _ r: CGFloat, _ rr: CGFloat) {
        let q = ort(c, r, g)
        p.addEllipse(in: CGRect(x: q.x - rr, y: q.y - rr, width: rr * 2, height: rr * 2))
    }

    static func glatt(_ x: Double) -> Double {
        let t = min(1, max(0, x))
        return t * t * (3 - 2 * t)
    }

    /// Strokes collected by opacity, so a frame draws a few paths instead
    /// of hundreds.
    struct Stufen {
        var pfade = [Path](repeating: Path(), count: 12)
        mutating func dazu(_ alpha: Double, _ bauen: (inout Path) -> Void) {
            guard alpha > 0.02 else { return }
            let i = min(11, Int(alpha * 12))
            bauen(&pfade[i])
        }
        func strich(_ ctx: GraphicsContext, _ farbe: Color, breite: CGFloat) {
            for (i, p) in pfade.enumerated() where !p.isEmpty {
                ctx.stroke(p, with: .color(farbe.opacity((Double(i) + 0.5) / 12)),
                           style: StrokeStyle(lineWidth: breite, lineCap: .butt))
            }
        }
        func fuell(_ ctx: GraphicsContext, _ farbe: Color) {
            for (i, p) in pfade.enumerated() where !p.isEmpty {
                ctx.fill(p, with: .color(farbe.opacity((Double(i) + 0.5) / 12)))
            }
        }
    }

    // MARK: spirale

    /// The groove runs from 12 o'clock outside to 12 o'clock at the label
    /// ring and gains a turn every 20 s of audio, winding in over 3 s, up to
    /// five. The audio is written at 24° a second and spills off the inner
    /// end once it is longer than the groove. Recorder: the past, clockwise
    /// inwards. Player: what is still to hear, mirrored, so it turns the way
    /// the disc does and plays out towards 12 o'clock.
    static func spirale(_ ctx: GraphicsContext, c: CGPoint, r: CGFloat, spur: Tonspur) {
        let rec = spur.art == .recorder
        let rich: Double = rec ? 1 : -1
        let inhalt = max(0, rec ? spur.jetzt : spur.dauer - spur.jetzt)
        var runden = 1.0
        for n in 1..<5 { runden += glatt((inhalt - Double(n) * 20) / 3) }
        let voll = runden * 360
        let rille = voll / grad
        let aussen = 0.86, innen = 0.42
        let q = pow(innen / aussen, 1 / runden)
        let radius = { (dt: Double) -> CGFloat in r * CGFloat(aussen * pow(innen / aussen, dt * grad / voll)) }
        let winkel = { (dt: Double) -> Double in rich * dt * grad }
        let sicht = { (dt: Double) -> Double in max(0, 1 - dt * grad / voll) }

        // the groove, always all the way in, fading to a trace
        var rillen = Stufen()
        var dt = 0.0
        let schritt = r < 40 ? 1.0 : 0.25
        while dt < rille {
            let e = min(rille, dt + schritt)
            rillen.dazu(0.35 + 0.65 * sicht(dt)) { p in
                p.move(to: ort(c, radius(dt), winkel(dt)))
                p.addLine(to: ort(c, radius(e), winkel(e)))
            }
            dt = e
        }
        rillen.strich(ctx, T.rule, breite: r < 40 ? 0.5 : 0.6)
        guard r >= 40 else { return }

        // level bars, 100 % at now, 0 % at the inner end
        let bis = min(inhalt, rille)
        let st = max(1 / 8, 1 / max(spur.rate, 1))
        let phase = (spur.jetzt / st).truncatingRemainder(dividingBy: 1)
        var balken = Stufen()
        dt = rec ? phase * st : (1 - phase).truncatingRemainder(dividingBy: 1) * st
        while dt < bis {
            let t = rec ? spur.jetzt - dt : spur.jetzt + dt
            if let p = spur.pegel(t, st) {
                // the outer turns are wide: keep a loud bar inside the rim
                let rr = radius(dt), h = max(0.5, p * min(rr * CGFloat(1 - q) * 0.44, r * 0.95 - rr))
                let g = winkel(dt)
                balken.dazu(sicht(dt)) { pfad in strahl(&pfad, c, g, rr - h, rr + h) }
            }
            dt += st
        }
        balken.strich(ctx, T.ink, breite: min(2.2, max(0.6, r * 0.016)))

        // marks in the groove at their time
        var marken = Stufen()
        for m in spur.marken {
            let d = rec ? spur.jetzt - m : m - spur.jetzt
            guard d >= 0, d < bis else { continue }
            let rr = radius(d), k = max(3, rr * 0.06), mitte = ort(c, rr, winkel(d))
            marken.dazu(sicht(d)) { p in
                p.addRect(CGRect(x: -k / 2, y: -k / 2, width: k, height: k),
                          transform: CGAffineTransform(translationX: mitte.x, y: mitte.y)
                              .rotated(by: winkel(d) * .pi / 180))
            }
        }
        marken.fuell(ctx, T.signal)
    }

    // MARK: punkte

    /// The 15 s on the platter: the player shows 7.5 s behind and ahead
    /// (the seam at 6 o'clock fades), the recorder the last 15 s.
    static func fenster(_ spur: Tonspur) -> (von: Double, bis: Double, sicht: (Double) -> Double) {
        let jetzt = spur.jetzt
        if spur.art == .recorder {
            return (jetzt - 15, jetzt, { t in min(1, max(0, (15 - (jetzt - t)) / 3.75)) })
        }
        return (jetzt - 7.5, jetzt + 7.5, { t in min(1, max(0, (7.5 - abs(jetzt - t)) / 1.5)) })
    }

    /// 48 spokes a turn with five dots each, lit from the inside out with
    /// the level; heard in ink, ahead in LED grey; a mark lights the outer
    /// dot of its spoke orange. Small: one ring of twelve dots.
    static func punkte(_ ctx: GraphicsContext, c: CGPoint, r: CGFloat, spur: Tonspur) {
        let klein = r < 40
        let speichen = klein ? 12.0 : 48.0, n = speichen / 15, reihen = klein ? 1 : 5
        let f = fenster(spur)
        var tinte = Stufen(), grau = Stufen(), leer = Stufen(), orange = Stufen()
        let k0 = Int((f.von * n).rounded(.down)), k1 = Int((f.bis * n).rounded(.down))
        guard k0 <= k1 else { return }
        for k in k0...k1 {
            let t0 = Double(k) / n, tm = (Double(k) + 0.5) / n
            guard tm >= 0, t0 <= spur.ende, let L = spur.pegel(t0, 1 / n) else { continue }
            let an = max(0, min(reihen, Int((Double(L) * Double(reihen) - 0.3).rounded(.up))))
            let g = (spur.jetzt - tm) * grad
            let marke = spur.marken.contains { $0 <= spur.ende && Int(($0 * n).rounded(.down)) == k }
            let alpha = f.sicht(tm)
            for j in 0..<reihen {
                let rr = klein ? r * 0.68 : r * (0.47 + CGFloat(j) * 0.093)
                let voll = klein ? 1.7 : rr * 0.034
                if marke && j == reihen - 1 {
                    orange.dazu(alpha) { punkt(&$0, c, g, rr, voll) }
                } else if j < an {
                    if t0 <= spur.jetzt { tinte.dazu(alpha) { punkt(&$0, c, g, rr, voll) } }
                    else { grau.dazu(alpha) { punkt(&$0, c, g, rr, voll) } }
                } else {
                    leer.dazu(alpha) { punkt(&$0, c, g, rr, voll * 0.55) }
                }
            }
        }
        leer.fuell(ctx, T.rule)
        grau.fuell(ctx, T.led)
        tinte.fuell(ctx, T.ink)
        orange.fuell(ctx, T.signal)
    }

    // MARK: ringe

    /// Outside 15 s of level on the turning platter, in the middle the
    /// running minute (a tick a second, standing), inside one dot for every
    /// minute of the recording (60 to the circle, like an hour), heard in
    /// ink. There is no ring to fill, so nothing looks like an end.
    static func ringe(_ ctx: GraphicsContext, c: CGPoint, r: CGFloat, spur: Tonspur) {
        let sek = spur.jetzt.truncatingRemainder(dividingBy: 60)
        if r < 40 {
            // small: the running minute as twelve ticks
            var an = Path(), aus = Path()
            for i in 0..<12 {
                if spur.jetzt > 0 && Double(i) * 5 <= sek { strahl(&an, c, Double(i) * 30, r * 0.5, r * 0.78) }
                else { strahl(&aus, c, Double(i) * 30, r * 0.5, r * 0.78) }
            }
            ctx.stroke(aus, with: .color(T.rule), lineWidth: 1)
            ctx.stroke(an, with: .color(T.ink), lineWidth: 1.2)
            return
        }
        // outer: level bars, 1/6 s each
        let n = 6.0, f = fenster(spur)
        var tinte = Stufen(), grau = Stufen()
        var k = Int((f.von * n).rounded(.down))
        while Double(k) <= f.bis * n {
            let t0 = Double(k) / n, tm = (Double(k) + 0.5) / n
            if tm >= 0, let L = spur.pegel(t0, 1 / n) {
                let len = r * (0.012 + 0.14 * L), g = (spur.jetzt - tm) * grad
                if tm <= spur.jetzt { tinte.dazu(f.sicht(tm)) { strahl(&$0, c, g, r * 0.78 - len / 2, r * 0.78 + len / 2) } }
                else { grau.dazu(f.sicht(tm)) { strahl(&$0, c, g, r * 0.78 - len / 2, r * 0.78 + len / 2) } }
            }
            k += 1
        }
        let breite = max(1.2, r * 0.018)
        grau.strich(ctx, T.led, breite: breite)
        tinte.strich(ctx, T.ink, breite: breite)

        // middle: the running minute
        var an = Path(), aus = Path()
        for i in 0..<60 {
            let innen = r * (i % 15 == 0 ? 0.565 : 0.585)
            if spur.jetzt > 0 && Double(i) <= sek { strahl(&an, c, Double(i) * 6, innen, r * 0.625) }
            else { strahl(&aus, c, Double(i) * 6, innen, r * 0.625) }
        }
        ctx.stroke(aus, with: .color(T.rule), lineWidth: 1.2)
        ctx.stroke(an, with: .color(T.ink), lineWidth: 1.2)

        // inner: a dot per minute (per five beyond an hour)
        let einheit = spur.ende > 3600 ? 300.0 : 60.0
        let anzahl = min(60, Int((spur.ende / einheit).rounded(.up)))
        var gehoert = Path(), offen = Path()
        let rr = r * 0.47, voll = max(1.5, r * 0.02)
        for i in 0..<anzahl {
            if Double(i) * einheit <= spur.jetzt { punkt(&gehoert, c, Double(i) * 6, rr, voll) }
            else { punkt(&offen, c, Double(i) * 6, rr, voll) }
        }
        ctx.fill(offen, with: .color(T.led))
        ctx.fill(gehoert, with: .color(T.ink))
        var marken = Path()
        for m in spur.marken where m <= spur.ende {
            strahl(&marken, c, m / einheit * 6, r * 0.43, r * 0.51)
        }
        ctx.stroke(marken, with: .color(T.signal), lineWidth: 2)
    }
}
