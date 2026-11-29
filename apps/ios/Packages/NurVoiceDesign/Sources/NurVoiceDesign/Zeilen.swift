import SwiftUI

/// A setting row (desktop `EZeile`): name and hint on the left, the
/// control on the right, a 1 pt rule under it. "● gesichert" slides in next
/// to the name after a change. At accessibility sizes the control goes
/// under the text.
public struct EZeile<Steuerung: View>: View {
    let name: String
    let hinweis: String?
    let info: String?
    let gesichert: Bool
    let fett: Bool
    let linie: Bool
    let steuerung: Steuerung
    @Environment(\.dynamicTypeSize) private var typeSize

    /// `linie: false` leaves out the rule, for a row whose control (options,
    /// a slider) follows under it. `info`: an explanation behind a small (i)
    /// next to the name, never shown on the page itself.
    public init(_ name: String, hinweis: String? = nil, info: String? = nil, gesichert: Bool = false,
                fett: Bool = false, linie: Bool = true, @ViewBuilder steuerung: () -> Steuerung) {
        self.name = name
        self.hinweis = hinweis
        self.info = info
        self.gesichert = gesichert
        self.fett = fett
        self.linie = linie
        self.steuerung = steuerung()
    }

    public var body: some View {
        let layout = typeSize.isAccessibilitySize
            ? AnyLayout(VStackLayout(alignment: .leading, spacing: T.Raum.x2))
            : AnyLayout(HStackLayout(alignment: .center, spacing: T.Raum.x4))
        layout {
            VStack(alignment: .leading, spacing: 3) {
                HStack(spacing: 10) {
                    Text(name)
                        .nvStil(fett ? .textTitel : .textName)
                        .foregroundStyle(T.ink)
                    if let info {
                        InfoKnopf(name, info)
                    }
                    if gesichert {
                        Zustand(.gruen, String(localized: "saved"))
                            .transition(.move(edge: .leading).combined(with: .opacity))
                    }
                }
                if let hinweis {
                    Text(hinweis)
                        .nvStil(.fein)
                        .foregroundStyle(T.faint)
                        .fixedSize(horizontal: false, vertical: true)
                }
            }
            .frame(maxWidth: .infinity, alignment: .leading)
            steuerung
        }
        .padding(.vertical, 13)
        .frame(minHeight: 56)
        .overlay(alignment: .bottom) { if linie { Linie() } }
        .nvAnimation(T.dauer, value: gesichert)
    }
}

/// A recording in a list (desktop `Eintrag`): time column (42 pt), title
/// (two lines), meta line, the duration or state on the right, and under
/// it the status line (LED or band, reason, the one fix).
public struct Eintrag<Titel: View, Rechts: View, Status: View>: View {
    let zeit: String
    let meta: String?
    let titel: Titel
    let rechts: Rechts
    let status: Status
    @ScaledMetric(relativeTo: .footnote) private var zeitSpalte: CGFloat = 42
    @Environment(\.zeitMuster) private var zeitMuster
    @Environment(\.dynamicTypeSize) private var typeSize

    public init(zeit: String, meta: String?, @ViewBuilder titel: () -> Titel,
                @ViewBuilder rechts: () -> Rechts, @ViewBuilder status: () -> Status) {
        self.zeit = zeit
        self.meta = meta
        self.titel = titel()
        self.rechts = rechts()
        self.status = status()
    }

    public var body: some View {
        if typeSize.isAccessibilitySize {
            VStack(alignment: .leading, spacing: 4) {
                HStack {
                    zeitText
                    Spacer()
                    rechts
                }
                mitte
            }
            .padding(.vertical, 12)
        } else {
            HStack(alignment: .firstTextBaseline, spacing: T.Raum.x3) {
                // as wide as the widest time, so every row's title starts alike
                ZStack(alignment: .leading) {
                    Text(verbatim: zeitMuster).nvStil(.feinZeit).monospacedDigit().hidden()
                    zeitText
                }
                .frame(minWidth: zeitSpalte, alignment: .leading)
                // the status line runs under title and duration
                VStack(alignment: .leading, spacing: 0) {
                    HStack(alignment: .firstTextBaseline, spacing: T.Raum.x3) {
                        text.frame(maxWidth: .infinity, alignment: .leading)
                        rechts
                    }
                    status
                }
            }
            .padding(.top, 12)
            .padding(.bottom, 11)
        }
    }

    private var zeitText: some View {
        Text(zeit)
            .nvStil(.feinZeit)
            .monospacedDigit()
            .foregroundStyle(T.faint)
    }

    private var mitte: some View {
        VStack(alignment: .leading, spacing: 0) {
            text
            status
        }
    }

    private var text: some View {
        VStack(alignment: .leading, spacing: 0) {
            titel
                .lineLimit(typeSize.isAccessibilitySize ? 4 : 2)
                .fixedSize(horizontal: false, vertical: true)
            if let meta {
                Text(meta)
                    .nvStil(.fein)
                    .foregroundStyle(T.faint)
                    .lineLimit(2)
                    .padding(.top, 3)
            }
        }
    }
}

public extension Eintrag where Status == EmptyView {
    init(zeit: String, meta: String?, @ViewBuilder titel: () -> Titel, @ViewBuilder rechts: () -> Rechts) {
        self.init(zeit: zeit, meta: meta, titel: titel, rechts: rechts) { EmptyView() }
    }
}

/// The status line under a row's text: LED or band, the reason, and on the
/// right the one fix as a text button. Stacks at accessibility sizes.
public struct Statuszeile<Anzeiger: View, Loesung: View>: View {
    let anzeiger: Anzeiger
    let loesung: Loesung
    @Environment(\.dynamicTypeSize) private var typeSize

    public init(@ViewBuilder anzeiger: () -> Anzeiger, @ViewBuilder loesung: () -> Loesung) {
        self.anzeiger = anzeiger()
        self.loesung = loesung()
    }

    public var body: some View {
        Group {
            if typeSize.isAccessibilitySize {
                gestapelt
            } else {
                // side by side while the state fits on one line, else stacked
                ViewThatFits(in: .horizontal) {
                    HStack(spacing: 10) {
                        HStack(spacing: 10) { anzeiger }.fixedSize()
                        Spacer(minLength: 0)
                        loesung.fixedSize()
                    }
                    gestapelt
                }
            }
        }
        .padding(.top, 8)
        .frame(minHeight: 20)
    }

    private var gestapelt: some View {
        VStack(alignment: .leading, spacing: 0) {
            HStack(spacing: 10) { anzeiger }
            loesung
        }
    }
}

/// A whole row as a button: no tint, the row goes `sunken` while pressed.
public struct ZeileStyle: ButtonStyle {
    public init() {}

    public func makeBody(configuration: Configuration) -> some View {
        configuration.label
            .frame(maxWidth: .infinity, alignment: .leading)
            .contentShape(Rectangle())
            .background(configuration.isPressed ? T.sunken : .clear)
    }
}

public extension ButtonStyle where Self == ZeileStyle {
    static var zeile: ZeileStyle { ZeileStyle() }
}

#Preview("Zeilen hell") {
    ZeilenVorschau()
}

#Preview("Zeilen dunkel") {
    ZeilenVorschau().preferredColorScheme(.dark)
}

#Preview("Zeilen AX") {
    ZeilenVorschau().dynamicTypeSize(.accessibility2)
}

private struct ZeilenVorschau: View {
    @State private var wlan = true

    var body: some View {
        ScrollView {
            VStack(alignment: .leading, spacing: 0) {
                Abschnitt("when")
                EZeile("only on wi-fi", hinweis: "cellular only for urgent recordings.", gesichert: true) {
                    Toggle("only on wi-fi", isOn: $wlan).labelsHidden().toggleStyle(.schalter)
                }
                EZeile("radio mic", hinweis: "the iphone becomes the pc's microphone.") {
                    Button("connect") {}.buttonStyle(.textknopf)
                }
                Eintrag(zeit: "13:05", meta: "snippet · preview from the iphone") {
                    Text(verbatim: "rückruf beim vermieter wegen der heizung, am besten vor freitag")
                        .nvStil(.text).foregroundStyle(T.ink)
                } rechts: {
                    Text(verbatim: "0:18").nvStil(.feinZeit).foregroundStyle(T.faint)
                } status: {
                    Statuszeile {
                        Zustand(.gelb, "waiting for wi-fi")
                    } loesung: {
                        Button("send now") {}.buttonStyle(.textknopf)
                    }
                }
                Linie()
                Eintrag(zeit: "11:20", meta: "long note") {
                    Text("no text yet.").nvStil(.text).foregroundStyle(T.faint)
                } rechts: {
                    Text(verbatim: "12:04").nvStil(.feinZeit).foregroundStyle(T.faint)
                } status: {
                    Statuszeile {
                        Band(fertig: 1, jetzt: 1)
                        Beschriftung("uploading", farbe: T.ink)
                    } loesung: {
                        Anzeige("62 %", .s, farbe: T.muted)
                    }
                }
                Linie()
            }
            .padding(T.Raum.rand)
        }
        .background(T.canvas)
    }
}

public extension EnvironmentValues {
    /// The widest time the time column of an `Eintrag` shows ("12:58",
    /// "12:58 p" with 12 hours); the column takes its width.
    @Entry var zeitMuster: String = "00:00"
}
