import NurVoiceDesign
import NurVoiceKit
import SwiftUI

/// "stand.": what is on its way to the PC. Pushed from the collection's
/// status card (and opened by the status widget); it replaced the queue
/// tab. Devices with their way, every item on its way with band, progress,
/// reason and its one fix, and what finished today.
struct StandView: View {
    @Environment(AppModel.self) private var model
    @Environment(\.krumen) private var krumen

    var body: some View {
        let unterwegs = model.queue.filter { $0.stage.key.isOpen || $0.stage == .failed || $0.id == model.abgebrochen }
        let fertig = model.queue.filter { [.transcribed, .summarized].contains($0.stage) && Self.heute($0.updatedMs) }
        List {
            VStack(alignment: .leading, spacing: 8) {
                Brotkrumen(krumen + [Krume("stand")])
                Text("stand.")
                    .nvStil(.titel)
                    .foregroundStyle(T.ink)
                    .accessibilityAddTraits(.isHeader)
            }
            .padding(.bottom, 10)
            .standZeile()
            Lampenreihe(model.verbindungsLampen, klein: true).standZeile()
            Abschnitt("geräte").padding(.top, 8).standZeile()
            Geraete().standZeile()

            Abschnitt("mit dem pc").padding(.top, T.Raum.abschnitt).standZeile()
            MitDemPC().standZeile()

            Abschnitt("unterwegs", rechts: "\(unterwegs.count)").padding(.top, T.Raum.abschnitt).standZeile()
            if unterwegs.isEmpty {
                EZeile("nichts unterwegs.") {
                    EmptyView()
                }
                .standZeile()
            }
            ForEach(unterwegs, id: \.id) { item in
                UnterwegsZeile(item: item).standZeile()
            }

            if !fertig.isEmpty {
                Abschnitt("heute fertig", rechts: "\(fertig.count)").padding(.top, T.Raum.abschnitt).standZeile()
                ForEach(fertig, id: \.id) { item in
                    FertigZeile(item: item).standZeile()
                }
            }
        }
        .listStyle(.plain)
        .scrollContentBackground(.hidden)
        .background(T.canvas)
        .navigationTitle("stand")
        .navigationBarTitleDisplayMode(.inline)
        .toolbar {
            // the title stands large on the page, under its breadcrumbs
            ToolbarItem(placement: .principal) { Color.clear.frame(width: 1, height: 1) }
        }
        .refreshable {
            await model.connect()
            await model.pump()
        }
        .nvAnimation(T.dauer, value: model.abgebrochen)
    }

    static func heute(_ ms: UInt64) -> Bool {
        Calendar.current.isDateInToday(Date(timeIntervalSince1970: Double(ms) / 1000))
    }
}

private extension View {
    func standZeile() -> some View {
        listRowInsets(EdgeInsets(top: 0, leading: T.Raum.rand, bottom: 0, trailing: T.Raum.rand))
            .listRowSeparator(.hidden)
            .listRowBackground(T.canvas)
    }
}

extension AppModel {
    /// The modem's lamps for the way to the active PC, small on "stand.":
    /// where a connection hangs shows as the orange lamp.
    var verbindungsLampen: [Lampe] {
        let code: Lampe.Zustand = nodes.isEmpty ? .aus : routeProblem?.key.needsPairing == true ? .fehler : .an
        let link: Lampe.Zustand = route != nil ? .an : nodes.isEmpty ? .aus
            : routeProblem.map { $0.key.needsPairing ? .aus : .fehler } ?? .wartet
        let geprueft: Lampe.Zustand = route != nil && lastSync != nil ? .an : route != nil ? .wartet : .aus
        return [Lampe("strom", .an), Lampe("code", code), Lampe("link", link), Lampe("geprüft", geprueft)]
    }

    /// The LED of the way to the active PC.
    var routeLed: Led.Farbe {
        if nodes.isEmpty { return .aus }
        if route != nil { return .gruen }
        if let p = routeProblem { return p.key.needsPairing ? .signal : .gelb }
        if ueberBruecke { return .gelb }
        return .aus
    }

    /// No direct way, and the bridge carries the uploads instead.
    var ueberBruecke: Bool {
        route == nil && settings.bridgeActive && (nodes.first(where: \.active)?.bridge ?? false)
            && routeProblem?.key.needsPairing != true
    }

    /// The active PC's name, or what is missing.
    var routeName: String {
        if nodes.isEmpty { return "kein pc gekoppelt" }
        return route?.nodeName ?? (nodes.first(where: \.active) ?? nodes[0]).name
    }

    /// "2 unterwegs", or "alles da" when nothing is on its way.
    var unterwegsText: String {
        let n = queue.filter { $0.stage.key.isOpen }.count
        return n == 0 ? "alles da" : "\(n) unterwegs"
    }

    /// The way the active PC answered last, as a word: heimnetz (HTTPS in
    /// the home network), adresse (HTTPS to the ticket's address, a VPN),
    /// direkt or relay (iroh), brücke (only the bridge carries uploads).
    var routeWort: String {
        if let r = route { return r.wort }
        if ueberBruecke { return "brücke" }
        if let p = routeProblem { return p.key.title.lowercased() }
        if routeFehler != nil { return "fehler" }
        return "nicht geprüft"
    }

    /// The title of a queue item's recording; "schnipsel, 13:05" without one.
    func titel(of item: QueueItem) -> String {
        if let s = recordings.first(where: { $0.id == item.recording }) ?? detail(item.recording)?.summary {
            if let t = s.title, !t.isEmpty { return t }
            if let e = s.excerpt, !e.isEmpty { return e }
            return "\((s.kind?.key ?? .memo).title.lowercased()), \(s.startedAt.formatted(date: .omitted, time: .shortened))"
        }
        return "aufnahme, \(Date(timeIntervalSince1970: Double(item.createdMs) / 1000).formatted(date: .omitted, time: .shortened))"
    }
}

extension RouteInfo {
    /// The way as a state word. iroh starts on a relay and goes direct once
    /// hole punching worked; before iroh said, it counts as relay.
    var wort: String {
        switch path {
        case .homeNetwork: "heimnetz"
        case .url: "adresse"
        case .iroh: irohDirect == true ? "direkt" : "relay"
        }
    }
}

/// The paired PCs: name, model and load, the way as an LED label. Tapping
/// one opens its page (make active, unpair).
private struct Geraete: View {
    @Environment(AppModel.self) private var model

    var body: some View {
        VStack(alignment: .leading, spacing: 0) {
            if model.nodes.isEmpty {
                EZeile("kein pc gekoppelt") {
                    Taste("koppeln", art: .primary) { model.showPairing = true }
                }
            }
            ForEach(model.nodes, id: \.device) { node in
                Button {
                    model.collectionPath.append(.geraet(node.device))
                } label: {
                    EZeile(node.name, hinweis: hinweis(node)) {
                        zustand(node)
                    }
                }
                .buttonStyle(.zeile)
                if node.active, let hosts = model.route?.hosts, !hosts.isEmpty {
                    // the PCs behind a router, as it saw them last
                    ForEach(hosts, id: \.name) { h in
                        EZeile(h.name, hinweis: hinweis(h)) {
                            if !h.reachable {
                                Zustand(.aus, "aus")
                            } else {
                                Zustand(h.busy ? .gelb : .gruen, h.busy ? "beschäftigt" : "frei")
                            }
                        }
                        .padding(.leading, 16)
                    }
                }
            }
            if !model.nodes.isEmpty, model.heimnetz == .gesperrt {
                EZeile("heimnetz") {
                    HStack(spacing: 14) {
                        Zustand(.signal, "gesperrt", tinte: true)
                        Button("erlauben") { Erlaubnisse.systemEinstellungen() }
                            .buttonStyle(.textknopf)
                    }
                }
            }
            if !model.nodes.isEmpty {
                WegPruefung()
            }
            if let p = model.routeProblem, !model.nodes.isEmpty, model.route == nil, p.key.needsPairing {
                Taste("neu koppeln") { model.showPairing = true }
                    .padding(.vertical, 12)
            }
        }
    }

    private func hinweis(_ node: PairedNode) -> String {
        if node.active, let r = model.route {
            var teile: [String] = []
            if let m = r.model { teile.append(m) }
            if r.speakers { teile.append("sprechertrennung") }
            teile.append(r.busy ? "beschäftigt" : "frei")
            if r.queueLen > 0 { teile.append("\(r.queueLen) in der schlange") }
            return teile.joined(separator: " · ")
        }
        if node.roles.contains(.router) && !node.roles.contains(.compute) { return "läuft immer" }
        return node.active ? "aktiver pc" : "gekoppelt, nicht aktiv"
    }

    private func hinweis(_ h: HostInfo) -> String? {
        guard h.reachable else {
            return h.seenMs.map { ms in
                let d = Date(timeIntervalSince1970: Double(ms) / 1000)
                return "zuletzt " + (StandView.heute(ms) ? d.formatted(date: .omitted, time: .shortened)
                                                         : d.formatted(.dateTime.day().month()))
            }
        }
        var teile: [String] = []
        if let m = h.model { teile.append(m) }
        if h.speakers { teile.append("sprechertrennung") }
        if h.queueLen > 0 { teile.append("\(h.queueLen) in der schlange") }
        return teile.isEmpty ? nil : teile.joined(separator: " · ")
    }

    @ViewBuilder
    private func zustand(_ node: PairedNode) -> some View {
        if node.active {
            HStack(spacing: 10) {
                Zustand(model.routeLed, model.routeWort, tinte: true)
                InfoKnopf("weg", Erklaerung.weg)
            }
        } else if node.bridge {
            Zustand(.aus, "brücke", tinte: true)
        } else {
            Zustand(.aus, "bereit")
        }
    }
}

/// When the way to the active PC was checked, the check while it runs,
/// and the ways it tried, opened on a tap.
private struct WegPruefung: View {
    @Environment(AppModel.self) private var model
    @State private var offen = WegPruefung.offenAnfangs

    private static var offenAnfangs: Bool {
        #if DEBUG
        return SampleData.active == .standweg
        #else
        return false
        #endif
    }

    var body: some View {
        let wege = (model.route.map(\.tried) ?? model.versuchteWege).map(TriedWay.init)
        VStack(alignment: .leading, spacing: 0) {
            EZeile("geprüft", hinweis: model.routeFehler) {
                if model.prueft {
                    HStack(spacing: 10) {
                        Lauflicht()
                        Beschriftung("prüft", farbe: T.ink)
                    }
                    .accessibilityElement(children: .combine)
                } else {
                    HStack(spacing: 14) {
                        if let ms = model.geprueftMs ?? model.route?.checkedMs {
                            Beschriftung(Self.zeit(ms))
                        }
                        Button("prüfen") { Task { await model.connect() } }
                            .buttonStyle(.textknopf)
                    }
                }
            }
            if !wege.isEmpty {
                Button {
                    withAnimation(T.kurve(T.dauer)) { offen.toggle() }
                } label: {
                    EZeile("versuchte wege", linie: !offen) {
                        HStack(spacing: 10) {
                            Beschriftung("\(wege.count)")
                            Image(systemName: "chevron.down")
                                .font(.footnote.weight(.semibold))
                                .foregroundStyle(T.muted)
                                .rotationEffect(.degrees(offen ? 180 : 0))
                        }
                    }
                }
                .buttonStyle(.zeile)
                .accessibilityValue(offen ? "offen" : "zu")
                if offen {
                    VStack(alignment: .leading, spacing: 0) {
                        ForEach(Array(wege.enumerated()), id: \.offset) { _, w in
                            VersuchterWeg(weg: w)
                        }
                    }
                    .padding(.leading, 16)
                    .overlay(alignment: .bottom) { Linie() }
                    .transition(.opacity)
                }
            }
        }
    }

    /// "14:30" today, else "26.11. 14:30".
    static func zeit(_ ms: UInt64) -> String {
        let d = Date(timeIntervalSince1970: Double(ms) / 1000)
        return StandView.heute(ms) ? d.formatted(.dateTime.hour(.twoDigits(amPM: .omitted)).minute(.twoDigits))
            : d.formatted(.dateTime.day().month(.defaultDigits).hour(.twoDigits(amPM: .omitted)).minute(.twoDigits))
    }
}

/// One tried way: which, why it failed, the address.
private struct VersuchterWeg: View {
    let weg: TriedWay

    var body: some View {
        VStack(alignment: .leading, spacing: 4) {
            HStack(spacing: 10) {
                Text(weg.way.isEmpty ? "weg" : weg.way)
                    .nvStil(.textName)
                    .foregroundStyle(T.ink)
                Spacer(minLength: 8)
                Zustand(.signal, weg.reason.isEmpty ? "fehlgeschlagen" : weg.reason, tinte: true)
            }
            Text(weg.route + (weg.detail.map { " · \($0)" } ?? ""))
                .font(.caption.monospaced())
                .foregroundStyle(T.faint)
                .lineLimit(2)
                .textSelection(.enabled)
        }
        .padding(.vertical, 10)
        .frame(maxWidth: .infinity, alignment: .leading)
        .accessibilityElement(children: .combine)
    }
}

/// One item on its way: title and percent, band with the stage, an
/// orange progress line, size and way, and the reason with its fix.
private struct UnterwegsZeile: View {
    @Environment(AppModel.self) private var model
    let item: QueueItem

    var body: some View {
        let w = model.weg(item)
        VStack(alignment: .leading, spacing: 0) {
            HStack(alignment: .firstTextBaseline) {
                Text(model.titel(of: item))
                    .nvStil(.textTitel)
                    .foregroundStyle(T.ink)
                    .lineLimit(2)
                Spacer(minLength: 8)
                if let p = w.prozent {
                    HStack(alignment: .firstTextBaseline, spacing: 3) {
                        Anzeige("\(p)", .m)
                        Text("%").nvStil(.klein).foregroundStyle(T.muted)
                    }
                    .accessibilityElement(children: .ignore)
                    .accessibilityLabel("\(p) Prozent")
                }
            }
            HStack(spacing: 10) {
                if let f = w.fertig, item.stage != .recorded || item.blocked == nil {
                    Band(fertig: f, jetzt: w.jetzt)
                    if w.lauflicht { Lauflicht() }
                    Beschriftung(w.wort, farbe: T.ink)
                } else {
                    if let f = w.fertig { Band(fertig: f, jetzt: w.jetzt) }
                    Zustand(w.led, w.wort, verhalten: w.verhalten, tinte: true)
                }
                if item.urgent { Zustand(.signal, "eilig") }
            }
            .padding(.top, 10)
            if let p = w.prozent {
                GeometryReader { g in
                    ZStack(alignment: .leading) {
                        Rectangle().fill(T.sunken)
                        Rectangle().fill(T.signal).frame(width: g.size.width * CGFloat(p) / 100)
                    }
                }
                .frame(height: 2)
                .padding(.top, 12)
                .nvAnimation(T.dauer, value: p)
                .accessibilityHidden(true)
            }
            if item.stage == .uploading, item.size > 0 {
                Text("\(Format.bytes(item.sent)) von \(Format.bytes(item.size))" + (item.via == .bridge ? " · über brücke" : model.route.map { " · über \($0.wort)" } ?? ""))
                    .nvStil(.fein)
                    .foregroundStyle(T.faint)
                    .padding(.top, 8)
            }
            if w.hinweis != nil || w.loesung != nil {
                ViewThatFits(in: .horizontal) {
                    HStack(alignment: .center, spacing: 14) { hinweisUndLoesung(w) }
                    VStack(alignment: .leading, spacing: 8) { hinweisUndLoesung(w) }
                }
                .padding(.top, 10)
            }
            if let at = w.wiederholung {
                Wiederholung(attempts: item.attempts, at: at)
                    .padding(.top, 8)
            }
        }
        .padding(.vertical, 14)
        .frame(maxWidth: .infinity, alignment: .leading)
        .overlay(alignment: .bottom) { Linie() }
        .contentShape(Rectangle())
        .onTapGesture { model.collectionPath.append(.recording(item.recording)) }
        .accessibilityElement(children: .combine)
        .accessibilityAddTraits(.isButton)
        .swipeActions(edge: .leading) {
            if item.stage.key.isOpen {
                Button(item.urgent ? "Nicht eilig" : "Eilig", systemImage: "bolt") { model.setUrgent(item, !item.urgent) }
                    .tint(T.gelb)
            }
        }
        .swipeActions(edge: .trailing) {
            if item.stage.key.isOpen {
                Button("Abbrechen", systemImage: "xmark", role: .destructive) { model.cancel(item) }
                    .tint(T.signal)
            }
            if Weg.erneutMoeglich(item) {
                Button("Erneut", systemImage: "arrow.clockwise") { model.retry(item) }
                    .tint(T.aktion)
            }
        }
        .contextMenu {
            Button("Aufnahme öffnen", systemImage: "doc.text") {
                model.collectionPath.append(.recording(item.recording))
            }
            if let l = Weg.eigeneLoesung(w.loesung) {
                Button(l.menueTitel, systemImage: "arrow.right.circle") { model.loese(l, item) }
            }
            if item.stage.key.isOpen {
                Button(item.urgent ? "Nicht mehr eilig" : "Eilig", systemImage: "bolt") { model.setUrgent(item, !item.urgent) }
                Button(Weg.abbrechenTitel(item), systemImage: "xmark.circle", role: .destructive) { model.cancel(item) }
            }
            if Weg.erneutMoeglich(item) {
                Button("Erneut versuchen", systemImage: "arrow.clockwise") { model.retry(item) }
            }
        }
    }

    @ViewBuilder
    private func hinweisUndLoesung(_ w: Weg) -> some View {
        if let h = w.hinweis {
            Text(h)
                .nvStil(.fein)
                .foregroundStyle(T.faint)
                .fixedSize(horizontal: false, vertical: true)
                .frame(maxWidth: .infinity, alignment: .leading)
        }
        if let l = w.loesung {
            Taste(l.titel) { model.loese(l, item) }
        }
    }
}

/// Finished today: green LED, title, time.
private struct FertigZeile: View {
    @Environment(AppModel.self) private var model
    let item: QueueItem

    var body: some View {
        HStack(spacing: 10) {
            Led(.gruen, wort: "fertig")
            Text(model.titel(of: item))
                .nvStil(.klein)
                .foregroundStyle(T.ink)
                .lineLimit(1)
            Spacer(minLength: 8)
            Beschriftung(Date(timeIntervalSince1970: Double(item.updatedMs) / 1000)
                .formatted(.dateTime.hour(.twoDigits(amPM: .omitted)).minute(.twoDigits)))
        }
        .frame(minHeight: 46)
        .overlay(alignment: .bottom) { Linie() }
        .contentShape(Rectangle())
        .onTapGesture { model.collectionPath.append(.recording(item.recording)) }
        .accessibilityElement(children: .combine)
        .accessibilityAddTraits(.isButton)
    }
}
