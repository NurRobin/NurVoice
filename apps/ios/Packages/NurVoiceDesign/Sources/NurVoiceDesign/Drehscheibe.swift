import SwiftUI

/// The spin of the disc as a first-order system: the speed approaches
/// `ziel` (degrees per second) with time constant `tau`, so the disc spins
/// up when a recording starts and coasts out when it stops. The angle is a
/// closed formula of the time, so a `TimelineView` can draw it at any
/// frame without state of its own.
public struct Schwung: Equatable, Sendable {
    var t0: Date
    var a0: Double
    var v0: Double
    public private(set) var ziel: Double
    var tau: Double

    public init(winkel: Double = 0, jetzt: Date = .now) {
        t0 = jetzt
        a0 = winkel
        v0 = 0
        ziel = 0
        tau = 0.5
    }

    /// Angle in degrees at `t`.
    public func winkel(_ t: Date) -> Double {
        let s = max(0, t.timeIntervalSince(t0))
        return a0 + ziel * s + (v0 - ziel) * tau * (1 - exp(-s / tau))
    }

    /// Speed in degrees per second at `t`.
    public func geschwindigkeit(_ t: Date) -> Double {
        let s = max(0, t.timeIntervalSince(t0))
        return ziel + (v0 - ziel) * exp(-s / tau)
    }

    /// From now on, approach `ziel` with time constant `tau`.
    public mutating func setze(ziel: Double, tau: Double, jetzt: Date = .now) {
        a0 = winkel(jetzt)
        v0 = geschwindigkeit(jetzt)
        t0 = jetzt
        self.ziel = ziel
        self.tau = max(0.02, tau)
    }

    /// A push: the speed becomes `v` at once, then decays towards `ziel`.
    public mutating func stoss(_ v: Double, tau: Double, jetzt: Date = .now) {
        a0 = winkel(jetzt)
        v0 = v
        t0 = jetzt
        self.tau = max(0.02, tau)
    }

    /// Puts the disc at `winkel`, standing (a finger holds it).
    public mutating func halte(_ winkel: Double, jetzt: Date = .now) {
        a0 = winkel
        v0 = 0
        ziel = 0
        t0 = jetzt
    }

    /// Nothing moves any more: the timeline can pause.
    public func ruht(_ t: Date) -> Bool {
        ziel == 0 && abs(geschwindigkeit(t)) < 0.5
    }
}

/// The recorder's turntable: a platter with grooves and an orange index
/// mark that turns with `winkel`, standing on an ink base like a key cap,
/// and the round orange record key in the middle. Pressed, the platter
/// sinks onto its base and the key gives a little; latched (`rast`), the
/// orange ring around the key lights up. Drawing only: the gestures belong
/// to the screen that uses it.
public struct Drehscheibe: View {
    public enum Mitte: Sendable, Equatable {
        /// Ready to record: a dark dot.
        case aufnahme
        /// Recording latched: a square, tap stops.
        case stopp
        case play
        case pause
        /// Interrupted (a call): two bars, tap continues.
        case fortsetzen
    }

    let winkel: Double
    let gedrueckt: Bool
    let rast: Bool
    let mitte: Mitte
    let aktiv: Bool
    let marken: [Double]
    let nadel: Bool
    let spur: Tonspur?
    @Environment(\.scheibenBild) private var bild

    /// `marken`: angles on the platter (degrees, 0 = the index mark) where
    /// a mark sits, drawn as orange notches on the rim that turn with it.
    /// `nadel`: a fixed ink pointer above the disc, the "now" a notch
    /// passes when its time is reached. `spur`: the audio to draw in the
    /// chosen picture (`\.scheibenBild`) instead of the plain grooves; its
    /// marks replace the notches.
    public init(winkel: Double, gedrueckt: Bool = false, rast: Bool = false, mitte: Mitte = .aufnahme,
                aktiv: Bool = true, marken: [Double] = [], nadel: Bool = false, spur: Tonspur? = nil) {
        self.spur = spur
        self.winkel = winkel
        self.gedrueckt = gedrueckt
        self.rast = rast
        self.mitte = mitte
        self.aktiv = aktiv
        self.marken = marken
        self.nadel = nadel
    }

    public var body: some View {
        GeometryReader { g in
            let d = min(g.size.width, g.size.height)
            let hub = max(3, d * 0.018)
            ZStack {
                // the base the platter stands on
                Circle().fill(T.ink)
                    .frame(width: d - hub, height: d - hub)
                    .offset(y: hub / 2)
                teller(d: d - hub)
                    .offset(y: gedrueckt ? hub / 2 - 0.5 : -hub / 2)
                    .shadow(color: .black.opacity(gedrueckt ? 0.05 : 0.14), radius: gedrueckt ? 1 : 5,
                            y: gedrueckt ? 0 : 3)
            }
            .frame(width: d, height: d)
            .overlay(alignment: .top) {
                if nadel {
                    // 10 × 8 on the 210 pt wheel, in proportion on the small disc
                    let h = max(4, d * 0.038)
                    Nadel().fill(T.ink).frame(width: h * 1.25, height: h).offset(y: -(h + 1))
                }
            }
            .position(x: g.size.width / 2, y: g.size.height / 2)
        }
        .aspectRatio(1, contentMode: .fit)
        .accessibilityHidden(true)
    }

    private func teller(d: CGFloat) -> some View {
        let r = d / 2
        return ZStack {
            Circle().fill(T.paper)
            if let spur {
                Canvas { ctx, size in
                    ScheibenZeichnung.zeichne(bild, ctx, c: CGPoint(x: size.width / 2, y: size.height / 2), r: r,
                                              spur: spur)
                }
                Canvas { ctx, size in
                    strich(ctx, CGPoint(x: size.width / 2, y: size.height / 2), r, grad: 0, von: 0.88, bis: 0.98,
                           farbe: T.signal, breite: max(2, r * 0.022))
                }
                .rotationEffect(.degrees(winkel))
            } else {
                rillen(r: r)
            }
            Circle().strokeBorder(T.ink, lineWidth: 1.5)
            // the ring around the key: dark when free, orange when latched
            Circle()
                .stroke(rast ? T.signal : T.rule, lineWidth: rast ? max(3, r * 0.035) : 1)
                .frame(width: r * 0.74, height: r * 0.74)
                .shadow(color: rast ? T.signal.opacity(0.55) : .clear, radius: rast ? 6 : 0)
            taste(r: r)
        }
        .frame(width: d, height: d)
    }

    /// The plain platter: grooves, the index mark and the marks as notches,
    /// all turning with it.
    private func rillen(r: CGFloat) -> some View {
        Canvas { ctx, size in
            let c = CGPoint(x: size.width / 2, y: size.height / 2)
            // grooves between the label and the rim
            let rillen = 15
            for i in 0..<rillen {
                let rr = r * (0.42 + 0.53 * CGFloat(i) / CGFloat(rillen - 1))
                ctx.stroke(Path(ellipseIn: CGRect(x: c.x - rr, y: c.y - rr, width: rr * 2, height: rr * 2)),
                           with: .color(T.rule), lineWidth: i % 5 == 4 ? 1 : 0.5)
            }
            // three short ink strokes (the tone arm's landmarks) and the index mark
            for (grad, innen, aussen) in [(118.0, 0.5, 0.86), (212.0, 0.6, 0.93), (305.0, 0.55, 0.8)] {
                strich(ctx, c, r, grad: grad, von: innen, bis: aussen, farbe: T.ink, breite: 1.2)
            }
            strich(ctx, c, r, grad: 0, von: 0.72, bis: 0.98, farbe: T.signal, breite: max(2, r * 0.022))
            // the marks: orange notches on the rim
            let k = max(r < 40 ? 3 : 5, r * 0.05)
            for m in marken {
                let a = (m - 90) * .pi / 180
                let p = CGPoint(x: c.x + cos(a) * r * 0.93, y: c.y + sin(a) * r * 0.93)
                ctx.fill(Path(CGRect(x: p.x - k / 2, y: p.y - k / 2, width: k, height: k)), with: .color(T.signal))
            }
        }
        .rotationEffect(.degrees(winkel))
    }

    private func strich(_ ctx: GraphicsContext, _ c: CGPoint, _ r: CGFloat, grad: Double, von: CGFloat, bis: CGFloat,
                        farbe: Color, breite: CGFloat) {
        let a = (grad - 90) * .pi / 180
        var p = Path()
        p.move(to: CGPoint(x: c.x + cos(a) * r * von, y: c.y + sin(a) * r * von))
        p.addLine(to: CGPoint(x: c.x + cos(a) * r * bis, y: c.y + sin(a) * r * bis))
        ctx.stroke(p, with: .color(farbe), style: StrokeStyle(lineWidth: breite, lineCap: .butt))
    }

    private func taste(r: CGFloat) -> some View {
        let k = r * 0.56
        return ZStack {
            Circle().fill(aktiv ? T.signal : T.led)
            // a darker lip at the bottom: the key has a height
            Circle()
                .strokeBorder(
                    LinearGradient(colors: [.white.opacity(gedrueckt ? 0 : 0.18), .black.opacity(gedrueckt ? 0.25 : 0.12)],
                                   startPoint: .top, endPoint: .bottom),
                    lineWidth: max(1.5, k * 0.04))
            glyph(k: k)
                .foregroundStyle(T.onSignal)
        }
        .frame(width: k, height: k)
        .scaleEffect(gedrueckt ? 0.93 : 1)
    }

    @ViewBuilder
    private func glyph(k: CGFloat) -> some View {
        switch mitte {
        case .aufnahme:
            Circle().frame(width: k * 0.2, height: k * 0.2)
        case .stopp:
            Rectangle().frame(width: k * 0.24, height: k * 0.24)
        case .play:
            Image(systemName: "play.fill").font(.system(size: k * 0.26, weight: .bold)).offset(x: k * 0.02)
        case .pause:
            Image(systemName: "pause.fill").font(.system(size: k * 0.26, weight: .bold))
        case .fortsetzen:
            Image(systemName: "playpause.fill").font(.system(size: k * 0.22, weight: .bold))
        }
    }
}

/// The fixed pointer above the disc: a small triangle pointing down.
private struct Nadel: Shape {
    func path(in r: CGRect) -> Path {
        var p = Path()
        p.move(to: CGPoint(x: r.minX, y: r.minY))
        p.addLine(to: CGPoint(x: r.maxX, y: r.minY))
        p.addLine(to: CGPoint(x: r.midX, y: r.maxY))
        p.closeSubpath()
        return p
    }
}

/// The disc as a jog wheel: turning it moves by detents (one detent every
/// `rasterGrad`); spun fast, a detent counts more (shuttle) and ticks
/// harder; let go while turning, it coasts out and keeps moving. A tap on
/// the key is play/pause. `schritte` gets the detents (times the shuttle
/// factor) and the speed, and answers the haptic of that move (a tick, a
/// mark, the hard stop at either end). VoiceOver: one adjustable element
/// whose default action is play/pause.
public struct JogRad: View {
    let laeuft: Bool
    let rasterGrad: Double
    /// Detents moved (negative: back) times the shuttle factor, and the
    /// speed in degrees per second; answers the haptic to play.
    let schritte: (Int, Double) -> Haptik?
    let tippen: () -> Void
    let beschriftung: String
    let wert: String
    let anzeige: Double?
    let marken: [Double]
    let spur: Tonspur?
    @Environment(\.haptikAn) private var haptikAn
    @Environment(\.accessibilityReduceMotion) private var reduceMotion

    @State private var schwung = Schwung()
    @State private var gedrueckt = false
    @State private var letzterFinger: Double?
    @State private var letzteZeit = Date.distantPast
    @State private var tempo: Double = 0
    @State private var gedreht: Double = 0
    @State private var gezaehlt = 0
    @State private var auslauf: Task<Void, Never>?

    /// `anzeige`: the angle to draw (the playhead's position times
    /// `rasterGrad`), so the disc stands where the recording is and its
    /// mark notches reach the pointer at their time; `nil` draws the
    /// finger's angle.
    public init(laeuft: Bool, rasterGrad: Double = 24, beschriftung: String = String(localized: "Jog wheel"), wert: String = "",
                anzeige: Double? = nil, marken: [Double] = [], spur: Tonspur? = nil,
                schritte: @escaping (Int, Double) -> Haptik?, tippen: @escaping () -> Void) {
        self.spur = spur
        self.anzeige = anzeige
        self.marken = marken
        self.laeuft = laeuft
        self.rasterGrad = rasterGrad
        self.schritte = schritte
        self.tippen = tippen
        self.beschriftung = beschriftung
        self.wert = wert
    }

    public var body: some View {
        GeometryReader { g in
            let d = min(g.size.width, g.size.height)
            let mitte = CGPoint(x: g.size.width / 2, y: g.size.height / 2)
            TimelineView(.animation(paused: anzeige != nil || schwung.ruht(.now))) { ctx in
                Drehscheibe(winkel: anzeige ?? schwung.winkel(ctx.date), gedrueckt: gedrueckt,
                            mitte: laeuft ? .pause : .play, marken: marken, nadel: anzeige != nil, spur: spur)
            }
            .contentShape(Circle())
            .gesture(
                DragGesture(minimumDistance: 0)
                    .onChanged { v in gezogen(v, mitte: mitte, d: d) }
                    .onEnded { v in losgelassen(v, mitte: mitte, d: d) }
            )
        }
        .aspectRatio(1, contentMode: .fit)
        .accessibilityElement()
        .accessibilityLabel(beschriftung)
        .accessibilityValue(wert)
        .accessibilityAddTraits(.allowsDirectInteraction)
        .accessibilityAdjustableAction { r in
            _ = schritte(r == .increment ? 5 : -5, 0)
        }
        .accessibilityAction { tippen() }
        .onDisappear { auslauf?.cancel() }
    }

    private func grad(_ p: CGPoint, _ m: CGPoint) -> Double {
        atan2(Double(p.y - m.y), Double(p.x - m.x)) * 180 / .pi
    }

    private func gezogen(_ v: DragGesture.Value, mitte: CGPoint, d: CGFloat) {
        let jetzt = Date()
        if letzterFinger == nil {
            auslauf?.cancel()
            HaptikGeber.shared.vorbereiten()
            gedrueckt = true
            schwung.halte(schwung.winkel(jetzt), jetzt: jetzt)
            letzterFinger = grad(v.location, mitte)
            letzteZeit = jetzt
            gedreht = 0
            tempo = 0
            return
        }
        // too close to the middle to read an angle: a tap on the key
        let abstand = hypot(v.location.x - mitte.x, v.location.y - mitte.y)
        guard abstand > d * 0.12 else { return }
        let f = grad(v.location, mitte)
        var delta = f - (letzterFinger ?? f)
        if delta > 180 { delta -= 360 }
        if delta < -180 { delta += 360 }
        letzterFinger = f
        let dt = max(0.001, jetzt.timeIntervalSince(letzteZeit))
        letzteZeit = jetzt
        tempo = 0.7 * tempo + 0.3 * (delta / dt)
        gedreht += abs(delta)
        schwung.halte(schwung.winkel(jetzt) + delta, jetzt: jetzt)
        zaehle(schwung.winkel(jetzt), tempo: tempo)
    }

    private func losgelassen(_ v: DragGesture.Value, mitte: CGPoint, d: CGFloat) {
        gedrueckt = false
        letzterFinger = nil
        let abstand = hypot(v.location.x - mitte.x, v.location.y - mitte.y)
        if gedreht < 6 {
            if abstand < d * 0.3 {
                HaptikGeber.shared.spiele(.taste, an: haptikAn)
                tippen()
            }
            return
        }
        // a fling coasts out and keeps moving the playhead
        guard abs(tempo) > 120, !reduceMotion else { return }
        let start = Date()
        schwung.stoss(max(-1800, min(1800, tempo)), tau: 0.45, jetzt: start)
        let s = tempo
        auslauf = Task { @MainActor in
            while !Task.isCancelled {
                let t = Date()
                zaehle(schwung.winkel(t), tempo: schwung.geschwindigkeit(t))
                if schwung.ruht(t) || abs(schwung.geschwindigkeit(t)) < abs(s) * 0.05 { break }
                try? await Task.sleep(for: .milliseconds(16))
            }
            schwung.halte(schwung.winkel(.now))
        }
    }

    /// Emits the detents between the last counted one and `winkel`.
    private func zaehle(_ winkel: Double, tempo: Double) {
        let raster = Int((winkel / rasterGrad).rounded(.down))
        let n = raster - gezaehlt
        guard n != 0 else { return }
        gezaehlt = raster
        let faktor = abs(tempo) > 1100 ? 10 : abs(tempo) > 500 ? 5 : 1
        guard let h = schritte(n * faktor, tempo) else { return }
        let staerke = h == .tick ? Float(min(1, 0.45 + abs(tempo) / 1400)) : 1
        HaptikGeber.shared.spiele(h, an: haptikAn, staerke: staerke)
    }
}

#Preview("Scheibe") {
    VStack(spacing: 24) {
        HStack {
            Drehscheibe(winkel: 0)
            Drehscheibe(winkel: 40, gedrueckt: true)
        }
        HStack {
            Drehscheibe(winkel: 200, rast: true, mitte: .stopp)
            JogRad(laeuft: false, schritte: { _, _ in .tick }, tippen: {})
        }
    }
    .padding()
    .background(T.canvas)
}
