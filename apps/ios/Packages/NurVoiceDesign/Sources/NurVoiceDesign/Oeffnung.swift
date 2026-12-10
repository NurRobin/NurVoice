import SwiftUI

/// How a lit opening moves: LED brightness, never size.
enum Bewegung: Equatable, Sendable {
    case ruhig, puls, blinken
}

/// An opening in the display's front plate with a diffuser behind it and an
/// LED behind that. Unlit it is dull, milky plastic; lit the light has a
/// hotspot in the middle that falls off towards the edge, and a little of it
/// spills onto the plate around. The edge has depth: the upper wall is in
/// shadow, the lower lip catches light.
///
/// The light switches like a filament (`T.Glueh`): the core warms up
/// slowly, the halo follows a little later, and an opening that goes out
/// glows on for a moment. Core and halo are rastered once (`drawingGroup`),
/// so warming up, afterglow and a pulse only change the opacity of a
/// texture. For the transitions an opening has to stay in the view tree
/// while its `farbe` changes (nil is unlit), not be replaced by another.
struct Oeffnung<F: Shape>: View {
    let form: F
    /// The LED's colour; nil is unlit.
    var farbe: Color?
    /// Brightness of the lit layer, 0...1 (a calm "done" is dimmer).
    var staerke: Double = 1
    /// The light that climbs from the bottom, 0...1; nil lights the whole opening.
    var fuellung: Double?
    var bewegung: Bewegung = .ruhig
    /// Without the unlit plastic underneath: the light lies over whatever the
    /// caller drew there (a partly lit light stays the colour of its LED).
    var ohneGrund = false
    /// A lamp of a running light: lights quickly, its afterglow is the tail.
    var huschend = false
    /// Changes of `staerke` run in a ramp (an LED that breathes in steps);
    /// false lets them jump (a flash that has to stay crisp).
    var glatt = true
    let groesse: CGFloat
    let hof: CGFloat
    let fase: CGFloat
    @Environment(\.colorSchemeContrast) private var kontrast
    @Environment(\.accessibilityReduceTransparency) private var ohneTransparenz
    @Environment(\.accessibilityReduceMotion) private var reduceMotion
    /// The brightness the lamp had while lit, so its afterglow fades from
    /// there when the caller already sends 0 together with "unlit".
    @State private var gemerkt: Double = 1

    /// What the lit layer shows: `staerke`, or the last one while it goes out.
    private var wirkung: Double { farbe == nil ? gemerkt : staerke }

    private var kraeftig: Bool { kontrast == .increased }

    var body: some View {
        ZStack {
            if !ohneGrund { unbeleuchtet }
            ZStack {
                if let farbe {
                    if !ohneTransparenz {
                        gefuellt(Hof(form: form, farbe: farbe, groesse: groesse, hof: hof, kraeftig: kraeftig))
                            .id(farbe)
                            .transition(uebergang(hof: true))
                    }
                    gefuellt(Kern(form: form, farbe: farbe, groesse: groesse, kraeftig: kraeftig))
                        .id(farbe)
                        .transition(uebergang(hof: false))
                }
            }
            .animation(reduceMotion ? nil : T.Glueh.an(kernAn), value: farbe)
            .opacity(wirkung)
            // a pulse in steps (an LED that breathes) runs in smooth ramps
            .animation(reduceMotion || !glatt ? nil : .linear(duration: T.Glueh.glaettung), value: wirkung)
            .onChange(of: staerke, initial: true) { _, neu in
                if farbe != nil { gemerkt = neu }
            }
            .modifier(Bewegt(bewegung: bewegung))
            if ohneGrund {
                // without a plastic underneath the edge belongs to the light
                ZStack {
                    if farbe != nil {
                        Kante(form: form, groesse: groesse, fase: fase, kraeftig: kraeftig)
                            .transition(uebergang(hof: false))
                    }
                }
                .animation(reduceMotion ? nil : T.Glueh.an(kernAn), value: farbe != nil)
            } else {
                Kante(form: form, groesse: groesse, fase: fase, kraeftig: kraeftig)
            }
        }
        .frame(width: groesse, height: groesse)
    }

    private var kernAn: Double { huschend ? T.Glueh.huschAn : T.Glueh.kernAn }

    /// Warming up (the halo a little later) and the afterglow, as opacity.
    private func uebergang(hof: Bool) -> AnyTransition {
        guard !reduceMotion else { return .identity }
        let an = huschend ? T.Glueh.huschAn : hof ? T.Glueh.hofAn : T.Glueh.kernAn
        let aus = huschend ? T.Glueh.huschAus : hof ? T.Glueh.hofAus : T.Glueh.kernAus
        let verzug = hof && !huschend ? T.Glueh.hofVerzug : 0
        return .asymmetric(insertion: .opacity.animation(T.Glueh.an(an).delay(verzug)),
                           removal: .opacity.animation(T.Glueh.aus(aus)))
    }

    /// Milky plastic with the room's light on its upper half.
    private var unbeleuchtet: some View {
        ZStack {
            // the plate's own lower edge, just below the opening
            form.fill(.white.opacity(kraeftig ? 0.2 : 0.1)).offset(y: fase)
            form.fill(RadialGradient(
                colors: [T.aussparung.mix(with: .white, by: 0.14), T.aussparung, T.aussparung.mix(with: .black, by: 0.3)],
                center: UnitPoint(x: 0.5, y: 0.4), startRadius: 0, endRadius: groesse * 0.7))
            form.fill(LinearGradient(colors: [.white.opacity(kraeftig ? 0.16 : 0.09), .clear],
                                     startPoint: .top, endPoint: .center))
        }
    }

    @ViewBuilder private func gefuellt<V: View>(_ licht: V) -> some View {
        if let p = fuellung {
            licht.mask(alignment: .top) { steigend(max(0, min(1, p))) }
                .opacity(p > 0 ? 1 : 0)
        } else {
            licht
        }
    }

    /// The front of the light climbing behind the diffuser: soft at its edge.
    private func steigend(_ p: Double) -> some View {
        // above 90 % the front moves on out of the symbol so the glow above it is whole
        let ueber = max(0, (p - 0.9) / 0.1) * hof
        let front = groesse * (1 - p) - ueber
        return Rectangle()
            .frame(width: groesse + 6 * hof, height: groesse + 2 * hof - front)
            .blur(radius: 1.5)
            .offset(y: front)
            .frame(width: groesse, height: groesse, alignment: .top)
    }
}

/// The halo an LED throws on the plate around its opening. Not shown with
/// Reduce Transparency. Rastered once.
private struct Hof<F: Shape>: View {
    let form: F
    let farbe: Color
    let groesse: CGFloat
    let hof: CGFloat
    let kraeftig: Bool

    var body: some View {
        ZStack {
            form.fill(farbe).blur(radius: hof * 0.9).opacity(kraeftig ? 0.7 : 0.55)
            form.fill(farbe).blur(radius: hof * 0.3).opacity(kraeftig ? 0.8 : 0.6)
        }
        .frame(width: groesse, height: groesse)
        .padding(hof * 3)
        .drawingGroup()
        .padding(-hof * 3)
    }
}

/// What the LED makes of the opening itself: the diffuser's hotspot that
/// falls off towards the edge. Rastered once.
private struct Kern<F: Shape>: View {
    let form: F
    let farbe: Color
    let groesse: CGFloat
    let kraeftig: Bool

    var body: some View {
        form.fill(RadialGradient(
            colors: [farbe.mix(with: .white, by: kraeftig ? 0.7 : 0.45),
                     farbe.mix(with: .white, by: 0.16),
                     farbe,
                     farbe.mix(with: .black, by: 0.18)],
            center: .center, startRadius: 0, endRadius: groesse * 0.72))
            .frame(width: groesse, height: groesse)
            .drawingGroup()
    }
}

/// The depth of the cut: the upper wall in shadow, a fine lit lip below.
private struct Kante<F: Shape>: View {
    let form: F
    let groesse: CGFloat
    let fase: CGFloat
    let kraeftig: Bool

    var body: some View {
        ZStack {
            Rectangle().fill(.black.opacity(kraeftig ? 0.85 : 0.7))
                .mask { rand(versatz: fase) }
            Rectangle().fill(.white.opacity(kraeftig ? 0.42 : 0.3))
                .mask { rand(versatz: -fase) }
        }
        .frame(width: groesse, height: groesse)
        .drawingGroup()
    }

    /// The opening minus itself moved by `versatz`: a thin crescent along one side.
    private func rand(versatz: CGFloat) -> some View {
        ZStack {
            form.fill(.white)
            form.fill(.black).offset(y: versatz).blendMode(.destinationOut)
        }
        .compositingGroup()
        .blur(radius: 0.3)
    }
}

/// LED brightness: a pulse breathes between full and dim, softly, a blink
/// flips quickly but not at once. The same view structure for every
/// movement, so a change of movement (Reduce Motion switched while a stage
/// is active) restarts it cleanly.
private struct Bewegt: ViewModifier {
    let bewegung: Bewegung
    @State private var tief = false
    @State private var lauf = 0

    func body(content: Content) -> some View {
        content
            .opacity(bewegung != .ruhig && tief ? (bewegung == .blinken ? T.Glueh.blinkTiefe : T.Glueh.atemTiefe) : 1)
            .onAppear { starte() }
            .onChange(of: bewegung) { starte() }
    }

    private func starte() {
        // back to full brightness without animation, then (a turn later) dim with the repeating one
        withTransaction(Transaction(animation: nil)) { tief = false }
        lauf += 1
        let mein = lauf
        guard bewegung != .ruhig else { return }
        let kurve: Animation = bewegung == .blinken
            ? .easeInOut(duration: T.Glueh.blink).delay(T.ledSchritt).repeatForever(autoreverses: true)
            : .easeInOut(duration: T.Glueh.atem).repeatForever(autoreverses: true)
        // only the newest start counts: a quick change of movement must not be overtaken by an older one
        Task { @MainActor in if mein == lauf { withAnimation(kurve) { tief = true } } }
    }
}
