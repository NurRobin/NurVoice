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
    let uploadFortschritt: Double?
    let uploadLaeuft: Bool
    let kranz: Bool
    @Environment(\.scheibenBild) private var bild
    @Environment(\.colorSchemeContrast) private var kontrast
    @Environment(\.accessibilityReduceTransparency) private var ohneTransparenz
    @Environment(\.accessibilityReduceMotion) private var reduceMotion
    @Environment(\.colorScheme) private var schema

    /// `marken`: angles on the platter (degrees, 0 = the index mark) where
    /// a mark sits, drawn as orange notches on the rim that turn with it.
    /// `nadel`: a fixed ink pointer above the disc, the "now" a notch
    /// passes when its time is reached. `spur`: the audio to draw in the
    /// chosen picture (`\.scheibenBild`) instead of the plain grooves; its
    /// marks replace the notches.
    public init(winkel: Double, gedrueckt: Bool = false, rast: Bool = false, mitte: Mitte = .aufnahme,
                aktiv: Bool = true, marken: [Double] = [], nadel: Bool = false, spur: Tonspur? = nil,
                uploadFortschritt: Double? = nil, uploadLaeuft: Bool = false, kranz: Bool = false) {
        self.uploadFortschritt = uploadFortschritt
        self.uploadLaeuft = uploadLaeuft
        self.kranz = kranz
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
                // the base the platter stands on, with the platter's shadow on the device
                TellerBasis(d: d - hub, hub: hub, gedrueckt: gedrueckt)
                teller(d: d - hub)
                    .offset(y: gedrueckt ? hub / 2 - 0.5 : -hub / 2)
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

    /// Bottom to top: the matt surface, the grooves and the standing glints
    /// (rastered once, they never move), then what turns or is redrawn
    /// (spiral, marks, index), the wreath of upload lights, the bevel, the key.
    private func teller(d: CGFloat) -> some View {
        let r = d / 2
        let kraeftig = kontrast == .increased
        // with the wreath of lights on the rim the picture keeps inside it
        let ri = kranz && d >= 80 ? r * 0.915 : r
        return ZStack {
            TellerFlaeche(d: d)
            TellerRillen(d: d, kraeftig: kraeftig, glanz: !ohneTransparenz)
            if let spur {
                Canvas { ctx, size in
                    ScheibenZeichnung.zeichne(bild, ctx, c: CGPoint(x: size.width / 2, y: size.height / 2), r: ri,
                                              spur: spur)
                }
                Canvas { ctx, size in
                    strich(ctx, CGPoint(x: size.width / 2, y: size.height / 2), ri, grad: 0, von: 0.88, bis: 0.98,
                           farbe: T.signal, breite: max(2, ri * 0.022))
                }
                .rotationEffect(.degrees(winkel))
            } else {
                markierungen(r: ri)
            }
            if kranz && d >= 80 {
                UploadKranz(d: d, anteil: uploadFortschritt.flatMap { $0.isFinite ? max(0, min(1, $0)) : nil },
                            laeuft: uploadLaeuft)
            }
            TellerFase(d: d, kraeftig: kraeftig)
            Circle().strokeBorder(schema == .dark ? Color.white.opacity(kraeftig ? 0.4 : 0.2) : T.ink,
                                  lineWidth: schema == .dark ? 1 : 1.5)
            // the slit around the key: a backlit opening, unlit when free, orange (breathing) when latched
            Schlitz(durchmesser: r * 0.74, breite: max(1.6, r * 0.016), an: rast,
                    bewegung: rast && !reduceMotion ? .puls : .ruhig)
            TellerTaste(k: r * 0.56, aktiv: aktiv, gedrueckt: gedrueckt, mitte: mitte)
        }
        .frame(width: d, height: d)
    }

    /// The plain platter's marks: the tone arm's landmarks, the index mark and
    /// the marks as notches, all turning with it.
    private func markierungen(r: CGFloat) -> some View {
        Canvas { ctx, size in
            let c = CGPoint(x: size.width / 2, y: size.height / 2)
            // three short ink strokes and the index mark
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
}

/// A layer rastered once at a fixed size and scaled to the disc, so a disc
/// that grows or shrinks (the player's 30 to 210 pt) scales a texture
/// instead of drawing the layer again on every frame.
private extension View {
    func gerastert(referenz: CGFloat, auf d: CGFloat) -> some View {
        frame(width: referenz, height: referenz)
            .drawingGroup()
            .scaleEffect(d / referenz)
            .frame(width: d, height: d)
    }
}

/// The slit round the key. Unlit it is a fine joint in the surface (a thin
/// shadowed groove with a pale lip below); latched, the light of an opening
/// of the same width shines through it, breathing in brightness only.
private struct Schlitz: View {
    let durchmesser: CGFloat
    let breite: CGFloat
    let an: Bool
    let bewegung: Bewegung
    @Environment(\.colorScheme) private var schema
    @Environment(\.colorSchemeContrast) private var kontrast
    @Environment(\.accessibilityReduceMotion) private var reduceMotion

    var body: some View {
        let form = RingForm(breite: breite)
        let dunkel = schema == .dark
        let stark: Double = kontrast == .increased ? 1.6 : 1
        ZStack {
            // the joint of the unlit slit gives way to the light and comes back with its afterglow
            ZStack {
                form.fill(.white.opacity((dunkel ? 0.1 : 0.7) * stark)).offset(y: 0.8)
                form.fill(.black.opacity((dunkel ? 0.6 : 0.2) * stark))
            }
            .opacity(an ? 0 : 1)
            .animation(reduceMotion ? nil : an ? T.Glueh.an(T.Glueh.kernAn) : T.Glueh.aus(T.Glueh.hofAus), value: an)
            Oeffnung(form: form, farbe: an ? T.signal : nil, bewegung: bewegung, ohneGrund: true, groesse: durchmesser,
                     hof: max(3, durchmesser * 0.07), fase: max(0.6, breite * 0.3))
        }
        .frame(width: durchmesser, height: durchmesser)
    }
}

/// A ring as a filled shape: the circle of the rect minus one `breite` smaller all round.
private struct RingForm: Shape {
    let breite: CGFloat

    func path(in rect: CGRect) -> Path {
        Path(ellipseIn: rect).subtracting(Path(ellipseIn: rect.insetBy(dx: breite, dy: breite)))
    }
}

/// The base the platter stands on and the shadow the platter throws on the
/// device. Light mode: an ink base like a key cap's body. Dark mode: a dark
/// base with a fine lit edge at the bottom. Rastered at a fixed size.
private struct TellerBasis: View {
    let d: CGFloat
    let hub: CGFloat
    let gedrueckt: Bool
    @Environment(\.colorScheme) private var schema

    var body: some View {
        // the texture is drawn at 400 pt whatever the disc's size: shadow in proportion
        let ref: CGFloat = 400
        Circle().fill(schema == .dark
                      ? AnyShapeStyle(LinearGradient(colors: [T.tellerSockel, T.tellerSockel.mix(with: T.tellerSockelKante, by: 0.15), T.tellerSockelKante],
                                                     startPoint: .top, endPoint: .bottom))
                      : AnyShapeStyle(T.ink))
            .frame(width: ref, height: ref)
            .shadow(color: .black.opacity(gedrueckt ? 0.1 : 0.24), radius: gedrueckt ? 4 : 14, y: gedrueckt ? 2 : 7)
            .padding(ref * 0.12)
            .drawingGroup()
            .padding(-ref * 0.12)
            .scaleEffect(d / ref)
            .frame(width: d, height: d)
            .offset(y: hub / 2)
    }
}

/// The matt surface: pale in light mode, black vinyl in dark mode, a little
/// lighter in the middle.
private struct TellerFlaeche: View {
    let d: CGFloat

    var body: some View {
        Circle().fill(RadialGradient(colors: [T.tellerMitte, T.tellerMitte, T.tellerRand],
                                     center: UnitPoint(x: 0.5, y: 0.45), startRadius: 0, endRadius: d * 0.62))
    }
}

/// Fine concentric grooves and two pairs of soft anisotropic glints: light
/// wedges across from each other, with dark ones between, as the sheen of
/// matt vinyl or brushed metal. This layer does not turn: the platter turns
/// beneath the light. Rastered once at a fixed size; a small disc has
/// neither grooves nor glints.
private struct TellerRillen: View {
    let d: CGFloat
    let kraeftig: Bool
    let glanz: Bool
    @Environment(\.colorScheme) private var schema

    var body: some View {
        if d >= 80 {
            inhalt(r: 200).gerastert(referenz: 400, auf: d)
        }
    }

    private func inhalt(r: CGFloat) -> some View {
        ZStack {
            Canvas { ctx, size in
                let c = CGPoint(x: size.width / 2, y: size.height / 2)
                let n = 38
                for i in 0..<n {
                    let rr = r * (0.44 + 0.53 * CGFloat(i) / CGFloat(n - 1))
                    ctx.stroke(Path(ellipseIn: CGRect(x: c.x - rr, y: c.y - rr, width: rr * 2, height: rr * 2)),
                               with: .color(T.ink.opacity(i % 6 == 5 ? (kraeftig ? 0.14 : 0.075) : (kraeftig ? 0.08 : 0.04))),
                               lineWidth: 0.5)
                }
            }
            if glanz {
                AngularGradient(gradient: Gradient(stops: keile), center: .center, angle: .degrees(-90))
                    .mask {
                        Circle().fill(RadialGradient(colors: [.clear, .black], center: .center,
                                                     startRadius: r * 0.38, endRadius: r * 0.8))
                    }
                    .clipShape(Circle())
            }
        }
    }

    /// Light wedges at 40° and 220°, dark ones at 130° and 310° (clockwise
    /// from 12 o'clock), each 50° wide and soft. Dark: a faint sheen; light:
    /// the plate is a little darker than white so the light wedges show.
    private var keile: [Gradient.Stop] {
        func keil(_ mitte: Double, _ farbe: Color) -> [Gradient.Stop] {
            [.init(color: .clear, location: (mitte - 26) / 360),
             .init(color: farbe.opacity(0.5), location: (mitte - 9) / 360),
             .init(color: farbe, location: mitte / 360),
             .init(color: farbe.opacity(0.5), location: (mitte + 9) / 360),
             .init(color: .clear, location: (mitte + 26) / 360)]
        }
        let dunkelModus = schema == .dark
        let hell = Color.white.opacity(dunkelModus ? 0.15 : 0.6)
        let dunkel = Color.black.opacity(dunkelModus ? 0.1 : 0.045)
        return [.init(color: .clear, location: 0)] + keil(40, hell) + keil(130, dunkel) + keil(220, hell)
            + keil(310, dunkel) + [.init(color: .clear, location: 1)]
    }
}

/// The platter's rim: a chamfer that catches light at the upper left and is
/// in shadow at the lower right. Rastered at a fixed size.
private struct TellerFase: View {
    let d: CGFloat
    let kraeftig: Bool

    var body: some View {
        // drawn at 400 pt: a rim of 4.8 pt, 2 pt in from the edge; scaled with the disc
        let ref: CGFloat = 400
        Circle().inset(by: 2)
            .strokeBorder(
                LinearGradient(colors: [.white.opacity(kraeftig ? 0.7 : 0.45), .white.opacity(0), .black.opacity(kraeftig ? 0.5 : 0.28)],
                               startPoint: .topLeading, endPoint: .bottomTrailing),
                lineWidth: 4.8)
            .gerastert(referenz: ref, auf: d)
    }
}

/// The wreath of 24 small openings on the platter's rim: the upload's
/// progress. It does not turn (it belongs to the housing, the picture turns
/// inside it). Unlit it is plastic; lit the light shows through the
/// diffuser. Lit from 12 o'clock clockwise as far as the progress goes, the
/// last light only partly; without a known progress one light runs round
/// (with Reduce Motion it stands at 12 o'clock).
private struct UploadKranz: View {
    let d: CGFloat
    let anteil: Double?
    let laeuft: Bool
    @Environment(\.accessibilityReduceMotion) private var reduceMotion
    private let n = 24

    var body: some View {
        if anteil == nil && laeuft && !reduceMotion {
            TimelineView(.periodic(from: .now, by: 0.09)) { ctx in
                kranz(kopf: Int(ctx.date.timeIntervalSinceReferenceDate / 0.09) % n)
            }
        } else {
            kranz(kopf: 0)
        }
    }

    private func staerke(_ i: Int, kopf: Int) -> Double {
        if let anteil {
            let x = anteil * Double(n) - Double(i)
            // a running upload at 0 % already shows its first light, faintly
            return x >= 1 ? 1 : x <= 0 ? (i == 0 ? 0.25 : 0) : 0.25 + 0.75 * x
        }
        guard laeuft else { return 0 }
        // the head and a tail of three dimmer lights behind it
        switch (kopf - i + n) % n {
        case 0: return 1
        case 1 where !reduceMotion: return 0.75
        case 2 where !reduceMotion: return 0.5
        case 3 where !reduceMotion: return 0.3
        default: return 0
        }
    }

    private func kranz(kopf: Int) -> some View {
        let r = d / 2
        let punkt = max(6, d * 0.022)
        // the running light is a little bigger with more halo, so it shows on the pale plate too
        let gross = anteil == nil
        return ZStack {
            ForEach(0..<n, id: \.self) { i in
                let w = staerke(i, kopf: kopf)
                let a = Double(i) / Double(n) * 2 * .pi
                ZStack {
                    Praegung(groesse: punkt)
                    // The light lies over the impression, so a dim one stays yellow; a dimmer one is
                    // smaller. Always there (unlit it draws nothing), so it warms up and glows out like a
                    // lamp. Drawn at its full size and only scaled, so the rastered layers stay the same.
                    let g = (gross ? punkt * 1.25 : punkt)
                    Oeffnung(form: Circle(), farbe: w > 0 ? T.gelb : nil, staerke: max(w, 0), ohneGrund: true,
                             huschend: gross, glatt: !gross, groesse: g, hof: g * (gross ? 0.65 : 0.45),
                             fase: max(0.5, g * 0.07))
                        .scaleEffect(0.7 + 0.3 * max(w, 0))
                }
                .offset(x: CGFloat(sin(a)) * r * 0.94, y: -CGFloat(cos(a)) * r * 0.94)
            }
        }
        .frame(width: d, height: d)
    }
}

/// An unlit light of the wreath: hardly more than a fine impression in the
/// surface, a faint dimple with a pale lip below, nothing like a dot.
private struct Praegung: View {
    let groesse: CGFloat
    @Environment(\.colorScheme) private var schema
    @Environment(\.colorSchemeContrast) private var kontrast

    var body: some View {
        let dunkel = schema == .dark
        let stark: Double = kontrast == .increased ? 2.2 : 1
        Circle().fill(.white.opacity((dunkel ? 0.09 : 0.6) * stark)).offset(y: 0.7)
            .overlay { Circle().fill(.black.opacity((dunkel ? 0.3 : 0.07) * stark)) }
            .frame(width: groesse * 0.8, height: groesse * 0.8)
    }
}

/// The round record key: soft-touch rubber, matt and orange, its top
/// slightly dished (a thumb rest: darker inside at the top, a fine lit lip
/// at the bottom of the dish, like the openings' edges), a narrow rim
/// round it and a solid shadow on the platter. Pressed it sits lower, the
/// shadow smaller and the dish deeper. No highlight: nothing glossy.
private struct TellerTaste: View {
    let k: CGFloat
    let aktiv: Bool
    let gedrueckt: Bool
    let mitte: Drehscheibe.Mitte

    var body: some View {
        // drawn once at 112 pt (with room for the shadow) and scaled to the key
        let ref: CGFloat = 112
        TasteBild(k: ref, aktiv: aktiv, gedrueckt: gedrueckt, mitte: mitte)
            .frame(width: ref * 1.4, height: ref * 1.4)
            .drawingGroup()
            .scaleEffect(k / ref)
            .frame(width: k, height: k)
            .scaleEffect(gedrueckt ? 0.95 : 1)
    }
}

private struct TasteBild: View {
    let k: CGFloat
    let aktiv: Bool
    let gedrueckt: Bool
    let mitte: Drehscheibe.Mitte

    var body: some View {
        let grund = (aktiv ? T.signal : T.led).mix(with: .black, by: 0.03)
        let rand = max(1.5, k * 0.035)
        let tiefe: Double = gedrueckt ? 1.35 : 1
        ZStack {
            // the body: opaque, it casts the shadow and shows as the rim
            Circle().fill(grund.mix(with: .black, by: 0.28))
                .shadow(color: .black.opacity(gedrueckt ? 0.4 : 0.6), radius: gedrueckt ? 1.2 : max(2.5, k * 0.045),
                        y: gedrueckt ? 0.8 : max(2, k * 0.04))
            Circle().fill(grund).padding(rand)
            // the dish: shadow of the upper wall, a touch of light below
            Circle().fill(LinearGradient(colors: [.black.opacity(0.17 * tiefe), .black.opacity(0.03 * tiefe), .white.opacity(0.05 * tiefe)],
                                         startPoint: .top, endPoint: .bottom))
                .padding(rand)
            Circle().inset(by: k * 0.11)
                .strokeBorder(LinearGradient(stops: [
                    .init(color: .black.opacity(0.2 * tiefe), location: 0),
                    .init(color: .clear, location: 0.4),
                    .init(color: .clear, location: 0.6),
                    .init(color: .white.opacity(0.22 * tiefe), location: 1),
                ], startPoint: .top, endPoint: .bottom), lineWidth: max(1, k * 0.022))
            glyph(k: k)
                .foregroundStyle(T.onSignal)
        }
        .frame(width: k, height: k)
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
