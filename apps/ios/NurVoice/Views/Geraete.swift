import NurVoiceDesign
import NurVoiceKit
import SwiftUI

// MARK: - 01 devices

/// The user's own devices with the cloud, other people's machines, and the
/// exchange between them. Where there is room, the chosen device stands
/// beside the list.
struct GeraeteSeite: View {
    @Environment(AppModel.self) private var model

    var body: some View {
        let offen = model.zweispaltig ? model.geraetAuswahl.flatMap { model.geraet($0) } : nil
        HStack(spacing: 0) {
            GeraeteListe(offen: offen?.id)
            if let offen {
                Rectangle()
                    .fill(T.rule)
                    .frame(width: 1)
                    .ignoresSafeArea(edges: .bottom)
                    .accessibilityHidden(true)
                GeraetInhalt(m: offen)
                    .id(offen.id)
                    .environment(\.krumen, model.krumen(einstellungen: .geraet(offen.id)))
            }
        }
        .environment(\.seitenrand, offen == nil ? T.Raum.rand : 32)
        .background(T.paper)
        .seitenrahmen(Seite.geraete.titel)
        .task { await model.frageGeraete() }
        .modifier(OnlineAblauf())
    }
}

/// "Online" ends some time after the last contact, which is no event: the
/// visible page looks again when the next one runs out, and only then. Each
/// page needs it, a pushed one ends the tasks of the page below.
private struct OnlineAblauf: ViewModifier {
    @Environment(AppModel.self) private var model

    func body(content: Content) -> some View {
        let naechster = model.schwarm.compactMap(\.onlineUntil).min()
        content.task(id: naechster) {
            guard let naechster else { return }
            try? await Task.sleep(for: .seconds(max(1, naechster.timeIntervalSinceNow + 1)))
            if !Task.isCancelled { model.ladeGeraete() }
        }
    }
}

private struct GeraeteListe: View {
    @Environment(AppModel.self) private var model
    /// The device shown beside the list.
    let offen: String?

    var body: some View {
        let gruppen = DeviceSections(model.devices) { $0.ownership }
        // before any rule is known none is missed; later a device without one stands out
        let regeln = model.schwarm.contains { $0.shareNew != nil || $0.receive != nil }
        SeitenInhalt(kopf: "\(Seite.geraete.nummer) \(Seite.geraete.titel)", titel: Seite.geraete.titel) {
            Taste(String(localized: "add device"), art: model.allNodes.isEmpty && model.schwarm.count < 2 ? .primary : .normal,
                  symbol: "qrcode") {
                model.showPairing = true
            }
        } inhalt: {
            let oben = SwarmSyncTrouble.onTop(reasons: model.schwarmAbgleich.failures.map(\.reason),
                                              anyOtherOnline: model.schwarm.contains { !$0.local && $0.reachable == true })
            if oben { AbgleichFehler() }

            SeitenAbschnitt(String(localized: "my swarm"), rechts: String(localized: "\(model.schwarm.count) devices"))
            ForEach(model.schwarm) { m in
                SchwarmZeile(m: m, gewaehlt: m.id == offen, regeln: regeln, eingerueckt: offen != nil)
            }
            if model.cloudOffered { CloudZeile(eingerueckt: offen != nil) }

            if !gruppen.unasked.isEmpty {
                SeitenAbschnitt(String(localized: "whose machine?"))
                ForEach(gruppen.unasked, id: \.id) { ZuordnungsZeile(device: $0) }
            }
            if !gruppen.foreign.isEmpty {
                SeitenAbschnitt(String(localized: "other people’s computers"))
                ForEach(gruppen.foreign, id: \.id) { FremdeZeile(device: $0) }
            }

            // a device alone has nobody to exchange with
            if model.schwarm.count > 1 || !model.conflicts.isEmpty {
                SeitenAbschnitt(String(localized: "sync"))
                AbgleichZeilen(fehlend: oben ? [] : model.schwarmAbgleich.failures)
            }
            if model.cloudOffered, model.cloudAngemeldet || model.cloudNumber != nil || model.abonnementZeile != nil {
                SeitenAbschnitt("cloud")
                CloudKonto()
            }
            if !model.nodes.isEmpty {
                SeitenAbschnitt(String(localized: "with the pc"))
                MitDemPC()
            }
        }
    }
}

// MARK: a device in the list

extension SwarmMember.Kind {
    var symbol: Geraetesymbol.Art {
        switch self {
        case .pc: .pc
        case .laptop: .laptop
        case .iphone: .iphone
        case .ipad: .ipad
        case .server: .server
        case .other: .geraet
        }
    }
}

/// "● ONLINE", or since when it is not.
private struct Praesenz: View {
    let m: SwarmMember
    @Environment(\.dynamicTypeSize) private var typeSize

    var body: some View {
        if m.presence == .online {
            Zustand(.gruen, String(localized: "online"), tinte: true)
        } else {
            VStack(alignment: typeSize.isAccessibilitySize ? .leading : .trailing, spacing: 3) {
                HStack(spacing: 7) {
                    Led(.ring)
                    Beschriftung(String(localized: "last online"), farbe: T.muted)
                }
                Text(seit)
                    .nvStil(.fein)
                    .foregroundStyle(T.muted)
            }
            .accessibilityElement(children: .combine)
        }
    }

    private var seit: String {
        if case .last(let d) = m.presence { return SwarmTime.text(d) }
        return String(localized: "unknown")
    }
}

/// Both rules of a device in words, and which one is not confirmed
/// everywhere yet.
private struct RegelWorte: View {
    let m: SwarmMember

    var body: some View {
        if m.shareNew == nil, m.receive == nil {
            wort("questionmark", String(localized: "sharing unknown"))
        } else {
            ViewThatFits(in: .horizontal) {
                HStack(spacing: 14) { worte }
                VStack(alignment: .leading, spacing: 3) { worte }
            }
        }
    }

    @ViewBuilder
    private var worte: some View {
        if let w = m.word(.shareNew) { wort(m.shareNew == true ? "arrow.up" : "minus", w, offen: m.sharePending) }
        if let w = m.word(.receive) { wort(m.receive == true ? "arrow.down" : "minus", w, offen: m.receivePending) }
    }

    private func wort(_ symbol: String, _ text: String, offen: Bool = false) -> some View {
        HStack(spacing: 5) {
            Image(systemName: symbol)
                .font(.caption2.weight(.semibold))
                .foregroundStyle(T.ink)
                .frame(minWidth: 11)
                .accessibilityHidden(true)
            Text(text)
                .nvStil(.fein)
                .foregroundStyle(T.muted)
            if offen {
                Led(.gelb).padding(.leading, 5)
                Text("sync pending")
                    .nvStil(.fein)
                    .foregroundStyle(T.ink)
            }
        }
    }
}

/// One own device: what it is and does, whether it is there, whether it
/// shares and receives. Opens it.
private struct SchwarmZeile: View {
    @Environment(AppModel.self) private var model
    @Environment(\.dynamicTypeSize) private var typeSize
    let m: SwarmMember
    let gewaehlt: Bool
    let regeln: Bool
    /// Beside an opened device the rows stand in from the edge of the selection.
    let eingerueckt: Bool
    @State private var entfernen = false

    var body: some View {
        Button { model.oeffne(geraet: m.id) } label: {
            VStack(alignment: .leading, spacing: 6) {
                HStack(spacing: 12) {
                    Geraetesymbol(m.shape.symbol).foregroundStyle(T.muted)
                    kopf
                }
                if regeln, !m.isServer {
                    HStack(spacing: 12) {
                        // the words start where the name does
                        Geraetesymbol(m.shape.symbol).hidden().frame(height: 0)
                        RegelWorte(m: m)
                    }
                }
            }
            .padding(.vertical, 12)
            .padding(.horizontal, eingerueckt ? 12 : 0)
            .overlay(alignment: .bottom) { Linie() }
            .accessibilityElement(children: .combine)
        }
        .buttonStyle(.zeile)
        .background(gewaehlt ? T.sunken : .clear)
        .overlay(alignment: .leading) {
            if gewaehlt { Rectangle().fill(T.signal).frame(width: 3).accessibilityHidden(true) }
        }
        .accessibilityAddTraits(gewaehlt ? .isSelected : [])
        .contextMenu {
            if !m.local {
                Button(role: .destructive) { entfernen = true } label: { Label("remove", systemImage: "trash") }
            }
        }
        .modifier(EntfernenFrage(m: m, offen: $entfernen) { model.toast = $0 })
    }

    @ViewBuilder
    private var kopf: some View {
        let layout = typeSize.isAccessibilitySize
            ? AnyLayout(VStackLayout(alignment: .leading, spacing: 6))
            : AnyLayout(HStackLayout(alignment: .center, spacing: 10))
        layout {
            VStack(alignment: .leading, spacing: 3) {
                ViewThatFits(in: .horizontal) {
                    HStack(alignment: .firstTextBaseline, spacing: 10) { name }
                    VStack(alignment: .leading, spacing: 3) { name }
                }
                Text(m.summary)
                    .nvStil(.fein)
                    .foregroundStyle(T.muted)
                    .fixedSize(horizontal: false, vertical: true)
            }
            .frame(maxWidth: .infinity, alignment: .leading)
            HStack(spacing: 10) {
                Praesenz(m: m)
                    .fixedSize(horizontal: !typeSize.isAccessibilitySize, vertical: true)
                if !typeSize.isAccessibilitySize {
                    Image(systemName: "chevron.right")
                        .font(.system(size: 13))
                        .foregroundStyle(T.faint)
                        .accessibilityHidden(true)
                }
            }
        }
    }

    @ViewBuilder
    private var name: some View {
        Text(verbatim: m.name)
            .nvStil(.textName)
            .foregroundStyle(T.ink)
            .multilineTextAlignment(.leading)
        if m.local { Beschriftung(String(localized: "this device"), farbe: T.muted) }
    }
}

// MARK: the cloud

/// The cloud beside the devices: why it may be used, the state in a word
/// and the switch. Without a subscription it is there but cannot be turned
/// on. Turning it on is the consent; the text for it is behind the (i).
private struct CloudZeile: View {
    @Environment(AppModel.self) private var model
    @Environment(\.dynamicTypeSize) private var typeSize
    let eingerueckt: Bool

    var body: some View {
        let line = model.cloudLine
        let gesperrt = model.cloudGesperrt
        let layout = typeSize.isAccessibilitySize
            ? AnyLayout(VStackLayout(alignment: .leading, spacing: 6))
            : AnyLayout(HStackLayout(alignment: .center, spacing: 10))
        HStack(spacing: 12) {
            Geraetesymbol(.cloud).foregroundStyle(gesperrt ? T.led : T.muted)
            layout {
                VStack(alignment: .leading, spacing: 3) {
                    HStack(spacing: 10) {
                        Text(verbatim: "NurVoice Cloud")
                            .nvStil(.textName)
                            .foregroundStyle(gesperrt ? T.muted : T.ink)
                        InfoKnopf("NurVoice Cloud", Erklaerung.cloud(processor: model.cloud.processor))
                    }
                    Text([String(localized: "transcribes"), model.cloudAccess.word].compactMap { $0 }.joined(separator: " · "))
                        .nvStil(.fein)
                        .foregroundStyle(T.muted)
                }
                .frame(maxWidth: .infinity, alignment: .leading)
                HStack(spacing: 12) {
                    HStack(spacing: 7) {
                        Led(led(line, gesperrt))
                        Beschriftung(wort(line, gesperrt), farbe: line.kind == .active ? T.ink : T.muted)
                    }
                    .accessibilityElement(children: .combine)
                    // its word keeps one line, the name gives way
                    .layoutPriority(1)
                    Toggle(isOn: Binding(get: { model.cloud.enabled && line.kind != .unavailable },
                                         set: { on in Task { await model.setCloud(on) } })) { EmptyView() }
                        .toggleStyle(.schalter)
                        .fixedSize()
                        .disabled(gesperrt)
                        .accessibilityLabel("NurVoice Cloud")
                }
                .layoutPriority(1)
            }
        }
        .padding(.vertical, 12)
        .padding(.horizontal, eingerueckt ? 12 : 0)
        .overlay(alignment: .bottom) { Linie() }
    }

    private func led(_ line: CloudLine, _ gesperrt: Bool) -> Led.Farbe {
        if gesperrt { return .ring }
        switch line.kind {
        case .active: return .gruen
        case .off, .unavailable: return .ring
        case .blocked: return .signal
        case .settingUp, .waiting, .dailyLimit, .needsConsent: return .gelb
        }
    }

    private func wort(_ line: CloudLine, _ gesperrt: Bool) -> String {
        gesperrt && line.kind != .unavailable ? String(localized: "locked") : line.shortWord
    }
}

/// What belongs to the cloud besides its switch: its measured number, the
/// subscription with the store's price, and deleting what the server keeps.
private struct CloudKonto: View {
    @Environment(AppModel.self) private var model
    @State private var confirmForget = false

    var body: some View {
        if let number = model.cloudNumber {
            EZeile(String(localized: "speed")) { Wert(number) }
        }
        if let t = model.abonnementZeile {
            EZeile(String(localized: "subscription"), hinweis: [t.introText, t.priceText].compactMap { $0 }.joined(separator: " · "),
                   info: model.cloud.processor.map { Erklaerung.kauf(processor: $0) }) {
                if model.store.entitled {
                    Zustand(.gruen, String(localized: "active"))
                } else {
                    Taste(String(localized: "subscribe")) { model.showPurchase = true }
                        .disabled(!model.kaufMoeglich)
                }
            }
        }
        if model.cloudAngemeldet {
            EZeile(String(localized: "my data on the server")) {
                Button("delete") { confirmForget = true }
                    .buttonStyle(.textknopf(.warnung))
                    .disabled(model.vergisst)
            }
            .confirmationDialog("Delete my data on the server?", isPresented: $confirmForget, titleVisibility: .visible) {
                Button("Delete", role: .destructive) { Task { await model.vergessen() } }
            }
        }
    }
}

// MARK: machines that are not (yet) the user's

/// Changes whose machine a paired node is, after a confirmation; the
/// confirmation names the new answer. Becoming the user's own PC starts the
/// list exchange (`AppModel.setOwnership`); the other way only leaves the
/// machine out here, the other devices keep their list.
struct ZuordnungAendern: ViewModifier {
    @Environment(AppModel.self) private var model
    let id: String
    let name: String
    let bisher: Ownership
    @Binding var ziel: Ownership?

    func body(content: Content) -> some View {
        content.confirmationDialog(titel, isPresented: Binding(get: { ziel != nil }, set: { if !$0 { ziel = nil } }),
                                   titleVisibility: .visible) {
            if let neu = ziel, OwnershipChange(from: bisher, to: neu) != nil {
                Button(neu == .mine ? String(localized: "my pc") : String(localized: "someone else’s machine")) {
                    Task { await model.setOwnership(id, neu) }
                }
            }
        }
    }

    private var titel: String {
        ziel == .mine ? String(localized: "Make \(name) my pc?")
            : String(localized: "Make \(name) someone else’s machine?")
    }
}

/// A paired PC that was not asked about yet (a pairing from before the
/// question, or one left unanswered): the two answers right in the row.
private struct ZuordnungsZeile: View {
    @Environment(AppModel.self) private var model
    let device: DeviceInfo

    var body: some View {
        EZeile(device.name) {
            HStack(spacing: 14) {
                Button("my pc") { Task { await model.setOwnership(device.id, .mine) } }
                    .buttonStyle(.textknopf)
                Button("someone else’s machine") { Task { await model.setOwnership(device.id, .foreign) } }
                    .buttonStyle(.textknopf)
            }
        }
        .accessibilityElement(children: .contain)
    }
}

/// Someone else's machine (a tester's, an app review's): treated like the
/// cloud. It takes single jobs only while its own switch is on; it is never
/// on the device list and gets no archive or sync. The (i) says who sees what.
private struct FremdeZeile: View {
    @Environment(AppModel.self) private var model
    let device: DeviceInfo
    @State private var ziel: Ownership?

    var body: some View {
        let hinweis = [String(localized: "transcription only"), device.line.number].compactMap { $0 }.joined(separator: " · ")
        EZeile(device.name, hinweis: hinweis, info: Erklaerung.fremderRechner) {
            HStack(spacing: 12) {
                Beschriftung(device.enabled ? String(localized: "yes") : String(localized: "no"),
                             farbe: device.enabled ? T.ink : T.muted)
                    .accessibilityHidden(true)
                Toggle(isOn: Binding(get: { device.enabled },
                                     set: { on in Task { await model.setNodeEnabled(device.id, on) } })) { EmptyView() }
                    .toggleStyle(.schalter)
                    .fixedSize()
                    .accessibilityLabel(device.name)
            }
        }
        .contextMenu {
            Button { ziel = .mine } label: { Label("my pc", systemImage: "desktopcomputer") }
            Button(role: .destructive) { model.perform { try $0.unpair(device: device.id) } } label: {
                Label("unpair", systemImage: "trash")
            }
        }
        .accessibilityAction(named: Text("my pc")) { ziel = .mine }
        .modifier(ZuordnungAendern(id: device.id, name: device.name, bisher: device.ownership, ziel: $ziel))
    }
}

// MARK: the exchange

/// On top of the page when the last exchange with a device failed. The
/// list below stays as it was.
private struct AbgleichFehler: View {
    @Environment(AppModel.self) private var model

    var body: some View {
        let layout = ViewThatFits(in: .horizontal) {
            HStack(spacing: 12) {
                text
                Spacer(minLength: 0)
                knopf
            }
            VStack(alignment: .leading, spacing: 0) {
                text
                knopf
            }
        }
        HStack(alignment: .top, spacing: 12) {
            Image(systemName: "exclamationmark.triangle")
                .font(.body.weight(.light))
                .foregroundStyle(T.signal)
                .frame(minWidth: 22)
                .padding(.top, 2)
                .accessibilityHidden(true)
            layout.frame(maxWidth: .infinity, alignment: .leading)
        }
        .padding(.top, 20)
        .padding(.bottom, 10)
        .overlay(alignment: .bottom) { Linie() }
    }

    private var text: some View {
        VStack(alignment: .leading, spacing: 3) {
            Text("Sync failed")
                .nvStil(.textName)
                .foregroundStyle(T.ink)
            Group {
                Text(model.schwarmAbgleich.failures.map(\.line).joined(separator: " · "))
                if let ms = model.schwarmAbgleich.lastOkMs {
                    Text("Last sync: \(SwarmTime.text(ms: ms))")
                }
            }
            .nvStil(.fein)
            .foregroundStyle(T.muted)
        }
        .accessibilityElement(children: .combine)
    }

    @ViewBuilder
    private var knopf: some View {
        if model.schwarmAbgleich.failures.contains(where: \.unpaired) {
            // another try would only fail again
            ViewThatFits(in: .horizontal) {
                HStack(spacing: 24) { neuBeitreten }
                VStack(alignment: .leading, spacing: 0) { neuBeitreten }
            }
        } else {
            AbgleichKnopf(titel: String(localized: "try again"))
        }
    }

    @ViewBuilder
    private var neuBeitreten: some View {
        Button("pair again") { model.showPairing = true }
            .buttonStyle(.textknopf)
        if let hier = model.schwarm.first(where: \.local), model.geraetAuswahl != hier.id {
            Button("renew device") { model.oeffne(geraet: hier.id) }
                .buttonStyle(.textknopf)
        }
    }
}

/// Starts an exchange, and shows it while one runs instead.
private struct AbgleichKnopf: View {
    @Environment(AppModel.self) private var model
    let titel: String

    var body: some View {
        if model.gleichtAb || model.prueft || model.syncing || model.schwarmAbgleich.running {
            HStack(spacing: 10) {
                Lauflicht()
                Beschriftung(String(localized: "syncing …"), farbe: T.ink)
            }
            .frame(minHeight: T.treffer)
            .accessibilityElement(children: .combine)
        } else {
            Button(titel) { Task { await model.gleicheAb() } }
                .buttonStyle(.textknopf)
                .disabled(model.nodes.isEmpty)
        }
    }
}

private struct AbgleichZeilen: View {
    @Environment(AppModel.self) private var model
    /// Devices the last exchange did not reach, where that is no alarm.
    let fehlend: [SwarmSyncFailure]

    var body: some View {
        EZeile(model.schwarmAbgleich.lastOkMs.map { SwarmTime.text(ms: $0) } ?? String(localized: "not synced yet"),
               hinweis: fehlend.isEmpty ? nil : fehlend.map(\.line).joined(separator: " · "), info: Erklaerung.abgleich) {
            AbgleichKnopf(titel: String(localized: "sync now"))
        }
        if let trouble = model.lastSync?.troubleText {
            Text(trouble)
                .nvStil(.fein)
                .foregroundStyle(T.signal)
                .padding(.vertical, 8)
        }
        NavigationLink(value: EinstellungsZiel.konflikte) {
            EZeile(String(localized: "conflicts"), info: Erklaerung.konflikte) {
                HStack(spacing: 8) {
                    if model.conflicts.isEmpty {
                        Beschriftung(String(localized: "none"))
                    } else {
                        Zustand(.signal, "\(model.conflicts.count)", tinte: true)
                    }
                    Image(systemName: "chevron.right")
                        .font(.system(size: 13))
                        .foregroundStyle(T.faint)
                        .accessibilityHidden(true)
                }
            }
        }
        .buttonStyle(.zeile)
    }
}

// MARK: - one device

/// A device as a page of its own.
struct GeraetDetail: View {
    @Environment(AppModel.self) private var model
    let id: String

    var body: some View {
        if let m = model.geraet(id) {
            GeraetInhalt(m: m)
                .seitenrahmen(m.name)
                .modifier(OnlineAblauf())
        }
    }
}

/// What a device is, its two rules, and leaving the swarm. A machine
/// without a user interface shows its role instead of rules: it is set up
/// where it stands.
struct GeraetInhalt: View {
    @Environment(AppModel.self) private var model
    @Environment(RecordingController.self) private var recorder
    @Environment(\.dynamicTypeSize) private var typeSize
    let m: SwarmMember
    @State private var entfernen = false
    @State private var erneuern = false
    @State private var laeuft = false
    @State private var fehler: String?
    /// The rule whose last change failed, with the reason.
    @State private var abgelehnt: (rule: SwarmMember.Rule, text: String)?

    private var kante: HorizontalAlignment { typeSize.isAccessibilitySize ? .leading : .trailing }

    var body: some View {
        SeitenInhalt(kopf: m.name, titel: m.name) {
            if m.local { Beschriftung(String(localized: "this device"), farbe: T.muted) }
        } inhalt: {
            kopf
            if m.isServer {
                if !m.taskWords.isEmpty {
                    SeitenAbschnitt(String(localized: "role"))
                    ForEach(m.taskWords, id: \.self) { w in EZeile(w) { EmptyView() } }
                }
            } else {
                SeitenAbschnitt(String(localized: "sharing"))
                neueInhalte
                empfangen
            }
            if let node = model.nodes.first(where: { $0.device == m.id && $0.own == true }) { verbindung(node) }
            SeitenAbschnitt(String(localized: "swarm"))
            mitgliedschaft
        }
        #if DEBUG
        .task {
            // the scenes' questions, once the page stands
            guard let s = SampleData.active, s == .schwarmEntfernen || s == .schwarmErneuern else { return }
            try? await Task.sleep(for: .seconds(1))
            entfernen = s == .schwarmEntfernen
            erneuern = s == .schwarmErneuern
        }
        #endif
        .modifier(EntfernenFrage(m: m, offen: $entfernen, laeuft: $laeuft) { fehler = $0 })
        .alert("Renew this device?", isPresented: $erneuern) {
            Button("Cancel", role: .cancel) {}
            Button("Renew", role: .destructive) { erneuere() }
        } message: {
            Text("\(m.name) gets a new identity and has to be paired again. The recordings stay.")
        }
    }

    private var kopf: some View {
        let layout = typeSize.isAccessibilitySize
            ? AnyLayout(VStackLayout(alignment: .leading, spacing: 8))
            : AnyLayout(HStackLayout(alignment: .center, spacing: 10))
        return HStack(spacing: 14) {
            Geraetesymbol(m.shape.symbol, groesse: 30).foregroundStyle(T.muted)
            layout {
                VStack(alignment: .leading, spacing: 3) {
                    Text(m.kindWord)
                        .nvStil(.textName)
                        .foregroundStyle(T.ink)
                    if !m.isServer, !m.taskWords.isEmpty {
                        Text(m.taskWords.joined(separator: " · "))
                            .nvStil(.fein)
                            .foregroundStyle(T.muted)
                            .fixedSize(horizontal: false, vertical: true)
                    }
                }
                .frame(maxWidth: .infinity, alignment: .leading)
                Praesenz(m: m).fixedSize(horizontal: !typeSize.isAccessibilitySize, vertical: true)
            }
        }
        .padding(.top, 22)
        .accessibilityElement(children: .combine)
    }

    // MARK: the two rules

    private var neueInhalte: some View {
        EZeile(String(localized: "new content")) {
            VStack(alignment: kante, spacing: 2) {
                if m.shareNew == nil {
                    unbekannt
                } else {
                    Optionen(String(localized: "new content"), auswahl: wahl(.shareNew),
                             optionen: [(false, String(localized: "local")), (true, String(localized: "shared"))])
                        .fixedSize(horizontal: !typeSize.isAccessibilitySize, vertical: false)
                        .disabled(!m.canChange(.shareNew))
                }
                stand(.shareNew)
            }
        }
    }

    private var empfangen: some View {
        EZeile(String(localized: "receive shared recordings")) {
            VStack(alignment: kante, spacing: 2) {
                if let an = m.receive {
                    HStack(spacing: 12) {
                        Beschriftung(an ? String(localized: "yes") : String(localized: "no"), farbe: T.ink)
                            .accessibilityHidden(true)
                        Schalter(String(localized: "receive shared recordings"), an: wahl(.receive))
                            .disabled(!m.canChange(.receive))
                            .accessibilityHint(m.locked(.receive) ? gesperrtText : "")
                    }
                } else {
                    unbekannt
                }
                stand(.receive)
            }
        }
    }

    private var unbekannt: some View {
        Beschriftung(String(localized: "unavailable"), farbe: T.muted)
            .frame(minHeight: T.treffer)
    }

    private var gesperrtText: String { String(localized: "enable only on \(m.name)") }

    /// Under a rule: that only the device itself lifts it, that the change
    /// is still on its way, or why it was refused.
    @ViewBuilder
    private func stand(_ rule: SwarmMember.Rule) -> some View {
        if m.locked(rule) {
            HStack(alignment: .firstTextBaseline, spacing: 6) {
                Image(systemName: "lock")
                    .font(.footnote.weight(.light))
                    .accessibilityHidden(true)
                Text(gesperrtText).nvStil(.fein)
            }
            .foregroundStyle(T.muted)
        }
        if m.pending(rule) {
            Zustand(.gelb, String(localized: "sync pending"), tinte: true)
                .fixedSize(horizontal: !typeSize.isAccessibilitySize, vertical: true)
                .padding(.top, 6)
        }
        if let a = abgelehnt, a.rule == rule {
            Text(a.text)
                .nvStil(.fein)
                .foregroundStyle(T.signal)
                .fixedSize(horizontal: false, vertical: true)
                .padding(.top, 4)
        }
    }

    private func wahl(_ rule: SwarmMember.Rule) -> Binding<Bool> {
        Binding(get: { m.value(rule) ?? false }, set: { an in
            guard an != m.value(rule), m.canChange(rule) else { return }
            abgelehnt = model.setzeRegel(rule, an, geraet: m.id).map { (rule, String(localized: "Change failed") + ". " + $0) }
        })
    }

    // MARK: how this device reaches it

    /// The way there has a page of its own, where another PC becomes the active one.
    @ViewBuilder
    private func verbindung(_ node: PairedNode) -> some View {
        SeitenAbschnitt(String(localized: "connection"))
        NavigationLink(value: EinstellungsZiel.verbindung(node.device)) {
            EZeile(node.active ? String(localized: "active pc") : String(localized: "paired, not active")) {
                HStack(spacing: 10) {
                    if let number = model.devices.first(where: { $0.id == m.id })?.line.number {
                        Wert(number).fixedSize()
                    }
                    Image(systemName: "chevron.right")
                        .font(.system(size: 13))
                        .foregroundStyle(T.faint)
                        .accessibilityHidden(true)
                }
            }
        }
        .buttonStyle(.zeile)
    }

    // MARK: membership

    @ViewBuilder
    private var mitgliedschaft: some View {
        EZeile(m.name) {
            if laeuft {
                Lauflicht()
            } else if m.local {
                aktion(String(localized: "renew device"), "arrow.triangle.2.circlepath") { erneuern = true }
                    .disabled(recorder.isRecording)
            } else {
                aktion(String(localized: "remove"), "trash") { entfernen = true }
            }
        }
        if let fehler {
            Text(fehler)
                .nvStil(.fein)
                .foregroundStyle(T.signal)
                .fixedSize(horizontal: false, vertical: true)
                .padding(.vertical, 8)
        }
    }

    private func aktion(_ text: String, _ symbol: String, _ tun: @escaping () -> Void) -> some View {
        Button(action: tun) {
            HStack(spacing: 8) {
                Image(systemName: symbol)
                    .font(.subheadline)
                    .foregroundStyle(T.signal)
                Beschriftung(text, farbe: T.ink)
            }
            .frame(minHeight: T.treffer)
            .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .accessibilityLabel(text)
    }

    private func erneuere() {
        guard !laeuft else { return }
        laeuft = true
        fehler = nil
        Task {
            fehler = await model.erneuereGeraet()
            laeuft = false
            // its pairings ended with the old identity: the next step is a new one
            if fehler == nil { model.showPairing = true }
        }
    }
}

/// Asks before a device leaves the swarm, and removes it. What went wrong
/// goes to `fehlgeschlagen`; the device is still there then.
private struct EntfernenFrage: ViewModifier {
    @Environment(AppModel.self) private var model
    let m: SwarmMember
    @Binding var offen: Bool
    var laeuft: Binding<Bool> = .constant(false)
    let fehlgeschlagen: (String) -> Void

    func body(content: Content) -> some View {
        content.alert("Remove “\(m.name)” from the swarm?", isPresented: $offen) {
            Button("Cancel", role: .cancel) {}
            Button("Remove", role: .destructive) {
                guard !laeuft.wrappedValue else { return }
                laeuft.wrappedValue = true
                Task {
                    let grund = await model.removeDevice(m.id)
                    laeuft.wrappedValue = false
                    if let grund { fehlgeschlagen(String(localized: "Removal failed") + ". " + grund) }
                }
            }
        } message: {
            Text("\(m.name) will lose access to the swarm and stop syncing.")
        }
    }
}
