import NurVoiceDesign
import NurVoiceKit
import SwiftUI

/// "sammlung.": every recording once, right after the stop, with its way
/// to the PC in the row. The status card opens "stand."; the filter
/// options sit under the title, projects in the menu at the top.
struct CollectionView: View {
    @Environment(AppModel.self) private var model
    @Environment(RecordingController.self) private var recorder
    @Environment(\.horizontalSizeClass) private var weite
    @State private var filingRecording: RecordingSummary?

    private var breit: Bool { weite == .regular }

    var body: some View {
        @Bindable var model = model
        NavigationStack(path: $model.collectionPath) {
            List {
                kopf
                    .listRowInsets(EdgeInsets(top: 0, leading: T.Raum.rand, bottom: 4, trailing: T.Raum.rand))
                    .listRowSeparator(.hidden)
                    .listRowBackground(T.canvas)
                if model.recordings.isEmpty && !recorder.isRecording {
                    leer
                        .listRowSeparator(.hidden)
                        .listRowBackground(T.canvas)
                }
                ForEach(Tag.gruppen(model.recordings, laufend: recorder.isRecording), id: \.start) { tag in
                    Section {
                        if tag.laufend, let j = recorder.journal {
                            LaufendeZeile(journal: j)
                                .zeilenRahmen()
                        }
                        ForEach(tag.aufnahmen, id: \.id) { r in
                            zeile(r)
                        }
                    } header: {
                        Tageskopf(titel: tag.titel)
                    }
                }
            }
            .listStyle(.plain)
            .lesespalte()
            .scrollContentBackground(.hidden)
            .background(T.canvas)
            .navigationTitle("collection.")
            .navigationBarTitleDisplayMode(breit ? .inline : .large)
            .toolbar {
                // in a wide window the title stands over its column, not in the bar
                if breit { ToolbarItem(placement: .principal) { Color.clear.frame(width: 1, height: 1) } }
                ToolbarItem(placement: .topBarTrailing) { filterMenu }
            }
            .refreshable { await model.aktualisieren() }
            .navigationDestination(for: CollectionRoute.self) { route in
                Group {
                    switch route {
                    case .recording(let id): RecordingDetailScreen(recordingID: id)
                    case .stand: StandView()
                    case .geraet(let device):
                        if let node = model.allNodes.first(where: { $0.device == device }) { NodeDetail(node: node) }
                    }
                }
                .environment(\.krumen, model.krumen(sammlung: route))
            }
            .sheet(item: $filingRecording) { r in
                ProjectPicker(recording: r)
            }
        }
    }

    // MARK: head: status card and filter options

    private var kopf: some View {
        VStack(alignment: .leading, spacing: 8) {
            if breit { SpaltenTitel(String(localized: "collection.")) }
            Button {
                model.collectionPath.append(.stand)
            } label: {
                Statuskarte(led: model.routeLed, links: model.routeName, rechts: model.unterwegsText)
            }
            .buttonStyle(.plain)
            .accessibilityHint("Shows what is on its way to the PC right now.")
            Optionen(String(localized: "List"), auswahl: Binding(get: { model.filter }, set: { model.filter = $0 }),
                     optionen: filterOptionen)
        }
        .padding(.top, 14)
    }

    private var filterOptionen: [(wert: CollectionFilter, text: String)] {
        var o: [(wert: CollectionFilter, text: String)] = [(.inbox, String(localized: "inbox")), (.all, String(localized: "all"))]
        switch model.filter {
        case .project, .tag: o.append((model.filter, model.filter.title))
        default: break
        }
        o.append((.trash, String(localized: "trash")))
        return o
    }

    private var filterMenu: some View {
        Menu {
            Picker("List", selection: Binding(get: { model.filter }, set: { model.filter = $0 })) {
                Label("Inbox", systemImage: "tray").tag(CollectionFilter.inbox)
                Label("All", systemImage: "tray.full").tag(CollectionFilter.all)
                ForEach(model.projects, id: \.self) { p in
                    Label(p, systemImage: "folder").tag(CollectionFilter.project(p))
                }
                Label("Trash", systemImage: "trash").tag(CollectionFilter.trash)
            }
        } label: {
            Image(systemName: "line.3.horizontal.decrease")
        }
        .accessibilityLabel("Filter and projects")
    }

    private var leer: some View {
        VStack(alignment: .leading, spacing: 8) {
            Text(model.filter == .inbox ? String(localized: "inbox empty.")
                 : model.filter == .trash ? String(localized: "trash empty.") : String(localized: "nothing here."))
                .nvStil(.titelBlatt)
                .foregroundStyle(T.ink)
        }
        .padding(.vertical, 40)
        .frame(maxWidth: .infinity, alignment: .leading)
    }

    // MARK: rows

    private func zeile(_ r: RecordingSummary) -> some View {
        let item = model.wegItem(for: r.id)
        return Button {
            model.collectionPath.append(.recording(r.id))
        } label: {
            AufnahmeZeile(summary: r, item: item)
        }
        .buttonStyle(.zeile)
        .zeilenRahmen()
        .accessibilityElement(children: .ignore)
        .accessibilityLabel(AufnahmeZeile.gesprochen(r, item: item, freigabe: model.freigabe(r.share)))
        .accessibilityAddTraits(.isButton)
        .accessibilityActions {
            if let item, let l = model.weg(item).loesung {
                Button(l.menueTitel) { model.loese(l, item) }
            }
            if r.share.editable, let geteilt = r.share.shared {
                Button(geteilt ? String(localized: "Switch to local") : String(localized: "Switch to shared")) {
                    model.teile(r.id, !geteilt)
                }
            }
        }
        .swipeActions(edge: .leading, allowsFullSwipe: model.filter == .trash) { leadingActions(r) }
        .swipeActions(edge: .trailing, allowsFullSwipe: model.filter != .trash) { trailingActions(r) }
        .contextMenu { kontextmenue(r, item: item) }
    }

    @ViewBuilder
    private func leadingActions(_ r: RecordingSummary) -> some View {
        if model.filter == .trash {
            Button("Restore", systemImage: "arrow.uturn.backward") {
                model.perform { try $0.restoreRecording(recording: r.id) }
            }
            .tint(T.gruen)
        } else {
            Button("Project", systemImage: "folder") { filingRecording = r }
                .tint(T.aktion)
        }
    }

    @ViewBuilder
    private func trailingActions(_ r: RecordingSummary) -> some View {
        if model.filter == .trash {
            // no full swipe here: this one cannot be undone
            Button("Delete forever", systemImage: "trash.slash", role: .destructive) {
                model.perform { try $0.purgeRecording(recording: r.id) }
            }
            .tint(T.signal)
        } else {
            Button("Trash", systemImage: "trash", role: .destructive) {
                model.perform { try $0.deleteRecording(recording: r.id) }
            }
            .tint(T.signal)
            if model.filter == .inbox {
                // "done": out of the inbox without a project name of its own
                Button("File away", systemImage: "archivebox") {
                    model.perform { try $0.setProject(recording: r.id, project: "Archiv") }
                }
                // not ink: in dark mode ink is light grey under the white glyph
                .tint(T.aktion)
            }
        }
    }

    @ViewBuilder
    private func kontextmenue(_ r: RecordingSummary, item: QueueItem?) -> some View {
        Button("Open", systemImage: "doc.text") { model.collectionPath.append(.recording(r.id)) }
        if let item {
            let w = model.weg(item)
            if let l = Weg.eigeneLoesung(w.loesung) {
                Button(l.menueTitel, systemImage: "arrow.right.circle") { model.loese(l, item) }
            }
            if item.stage.key.isOpen {
                Button(item.urgent ? String(localized: "No longer urgent") : String(localized: "Urgent"), systemImage: "bolt") {
                    model.setUrgent(item, !item.urgent)
                }
                Button(Weg.abbrechenTitel(item), systemImage: "xmark.circle", role: .destructive) { model.cancel(item) }
            }
            if Weg.erneutMoeglich(item) {
                Button("Try again", systemImage: "arrow.clockwise") { model.retry(item) }
            }
        }
        Divider()
        if model.filter == .trash {
            Button("Restore", systemImage: "arrow.uturn.backward") {
                model.perform { try $0.restoreRecording(recording: r.id) }
            }
            Button("Delete forever", systemImage: "trash.slash", role: .destructive) {
                model.perform { try $0.purgeRecording(recording: r.id) }
            }
        } else {
            if r.share.editable, let geteilt = r.share.shared {
                Picker("sharing of a recording", selection: Binding(get: { geteilt }, set: { model.teile(r.id, $0) })) {
                    Label("local", systemImage: FreigabeZeichen.symbol(.local)).tag(false)
                    Label("shared", systemImage: FreigabeZeichen.symbol(.shared)).tag(true)
                }
                .pickerStyle(.inline)
            }
            Button("Project …", systemImage: "folder") { filingRecording = r }
            if r.project == nil {
                Button("File away", systemImage: "archivebox") {
                    model.perform { try $0.setProject(recording: r.id, project: "Archiv") }
                }
            }
            Button("Trash", systemImage: "trash", role: .destructive) {
                model.perform { try $0.deleteRecording(recording: r.id) }
            }
        }
    }
}

private extension View {
    /// A list row of the collection: page margins, no system separator, a
    /// 1 pt rule under it, canvas behind.
    func zeilenRahmen() -> some View {
        listRowInsets(EdgeInsets(top: 0, leading: T.Raum.rand, bottom: 0, trailing: T.Raum.rand))
            .listRowSeparator(.hidden)
            .listRowBackground(T.canvas)
            .overlay(alignment: .bottom) { Linie() }
    }
}

/// A day heading: TODAY, YESTERDAY, MONDAY, NOVEMBER 23, with a rule.
private struct Tageskopf: View {
    @Environment(\.spaltenrand) private var spaltenrand
    let titel: String

    var body: some View {
        Beschriftung(titel)
            .frame(maxWidth: .infinity, alignment: .leading)
            .padding(.top, 8)
            .padding(.bottom, 8)
            .overlay(alignment: .bottom) { Linie() }
            .padding(.horizontal, T.Raum.rand + spaltenrand)
            .background(T.canvas)
            .listRowInsets(EdgeInsets())
            .accessibilityAddTraits(.isHeader)
    }
}

/// The recordings of one day, newest first.
private struct Tag {
    let start: Date
    let titel: String
    let aufnahmen: [RecordingSummary]
    let laufend: Bool

    static func gruppen(_ recordings: [RecordingSummary], laufend: Bool) -> [Tag] {
        let cal = Calendar.current
        let heute = cal.startOfDay(for: .now)
        var tage: [Date: [RecordingSummary]] = [:]
        for r in recordings { tage[cal.startOfDay(for: r.startedAt), default: []].append(r) }
        if laufend, tage[heute] == nil { tage[heute] = [] }
        return tage.keys.sorted(by: >).map { tag in
            Tag(start: tag, titel: titel(tag, heute: heute, cal: cal),
                aufnahmen: tage[tag]!.sorted { $0.startedMs > $1.startedMs },
                laufend: laufend && tag == heute)
        }
    }

    private static func titel(_ tag: Date, heute: Date, cal: Calendar) -> String {
        let tage = cal.dateComponents([.day], from: tag, to: heute).day ?? 0
        switch tage {
        case 0: return String(localized: "today")
        case 1: return String(localized: "yesterday")
        case 2..<7: return tag.formatted(.dateTime.weekday(.wide))
        default: return tag.formatted(.dateTime.day().month(.wide))
        }
    }
}

/// One recording as a row: time, title (title in 450 and the excerpt in
/// muted, or the phone's preview text, or "no text yet."), meta line,
/// duration, and its way to the PC while it is on it.
struct AufnahmeZeile: View {
    @Environment(AppModel.self) private var model
    let summary: RecordingSummary
    let item: QueueItem?

    var body: some View {
        let freigabe = model.freigabe(summary.share)
        Eintrag(zeit: Self.zeit(summary),
                meta: Self.meta(summary, ohneArt: !Self.hatText(summary), freigabe: freigabe)) {
            titel
        } rechts: {
            VStack(alignment: .trailing, spacing: 5) {
                Text(Format.duration(ms: summary.durationMs))
                    .nvStil(.feinZeit)
                    .monospacedDigit()
                    .foregroundStyle(T.faint)
                if model.holtAudio.contains(summary.id) {
                    Lauflicht().frame(height: 15)
                } else if let freigabe {
                    FreigabeZeichen(freigabe)
                }
            }
        } status: {
            if let item { WegStatus(item: item) }
        }
    }

    static func zeit(_ s: RecordingSummary) -> String {
        Clock.compact(s.startedAt)
    }

    private static func leer(_ t: String?) -> Bool {
        t?.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty ?? true
    }

    static func hatText(_ s: RecordingSummary) -> Bool {
        !leer(s.title) || !leer(s.excerpt)
    }

    @ViewBuilder
    private var titel: some View {
        if let t = summary.title, !Self.leer(t) {
            (Text(t).font(Stil.textTitel.font).foregroundStyle(T.ink)
                + Text(summary.excerpt.map { " " + $0 } ?? "").font(Stil.text.font).foregroundStyle(T.muted))
                .lineSpacing(3)
        } else if let e = summary.excerpt, !Self.leer(e) {
            Text(e).nvStil(.text).foregroundStyle(T.ink)
        } else {
            // no text yet: what it is and when, so the row is never blank
            Text("\((summary.kind?.key ?? .memo).title.lowercased()) from \(Self.zeit(summary))")
                .nvStil(.text).foregroundStyle(T.muted)
        }
    }

    static func meta(_ s: RecordingSummary, ohneArt: Bool = false, freigabe: ShareMark? = nil) -> String? {
        var teile = ohneArt ? [] : [(s.kind?.key ?? .memo).title.lowercased()]
        if case .received(let name?) = freigabe { teile.append(String(localized: "from \(name)")) }
        if s.hasOnlyPreview { teile.append(String(localized: "preview from the iphone")) }
        if let p = s.project { teile.append(p) }
        if !s.tags.isEmpty { teile.append(s.tags.map { "#\($0)" }.joined(separator: " ")) }
        if s.conflicts > 0 { teile.append(s.conflicts == 1 ? String(localized: "1 conflict") : String(localized: "\(s.conflicts) conflicts")) }
        if !s.audioOnDevice { teile.append(String(localized: "audio on the pc")) }
        return teile.isEmpty ? nil : teile.joined(separator: " · ")
    }

    /// What VoiceOver says for the row: title, kind, time, length, state.
    static func gesprochen(_ s: RecordingSummary, item: QueueItem?, freigabe: ShareMark?) -> String {
        var teile = [s.displayTitle, (s.kind?.key ?? .memo).title,
                     Clock.time(s.startedAt),
                     Anzeige.gesprochen(sekunden: Int(s.durationMs / 1000))]
        if let freigabe { teile.append(freigabe.spoken) }
        if let item { teile.append(Weg(item).wort) }
        return teile.joined(separator: ", ")
    }
}

/// The small sign of where a recording is: this one device, or the swarm.
/// What it means is part of the row's spoken label.
struct FreigabeZeichen: View {
    let mark: ShareMark

    init(_ mark: ShareMark) { self.mark = mark }

    var body: some View {
        Geraetesymbol(mark != .local ? .schwarm : UIDevice.current.userInterfaceIdiom == .pad ? .ipad : .iphone, groesse: 15)
            .foregroundStyle(T.muted)
    }

    /// The system's symbol nearest to it, for menus.
    static func symbol(_ mark: ShareMark) -> String {
        guard mark == .local else { return "point.3.connected.trianglepath.dotted" }
        return UIDevice.current.userInterfaceIdiom == .pad ? "ipad" : "iphone"
    }
}

/// The recording that is running right now, on top of today.
private struct LaufendeZeile: View {
    @Environment(AppModel.self) private var model
    @Environment(RecordingController.self) private var recorder
    let journal: RecordingJournal

    var body: some View {
        Button {
            model.tab = .record
        } label: {
            Eintrag(zeit: Clock.compact(Date(timeIntervalSince1970: Double(journal.startedMs) / 1000)),
                    meta: journal.kind.title.lowercased()) {
                Text("recording right now …").nvStil(.text).foregroundStyle(T.faint)
            } rechts: {
                HStack(spacing: 7) {
                    Led(.signal, .atmet)
                    TimelineView(.periodic(from: .now, by: 1)) { _ in
                        Beschriftung(Format.duration(ms: recorder.recordedMs()), farbe: T.ink)
                            .monospacedDigit()
                    }
                }
            }
        }
        .buttonStyle(.zeile)
        .accessibilityLabel("Recording right now, \(journal.kind.title)")
        .accessibilityHint("Opens the running recording.")
    }
}

extension RecordingSummary: Identifiable {}

struct SnippetText: View {
    let snippet: Snippet

    var body: some View {
        snippet.runs.reduce(Text(verbatim: "")) { acc, run in
            acc + (run.hit ? Text(run.text).foregroundStyle(T.ink).bold() : Text(run.text))
        }
    }
}

/// Files an inbox recording into a project (new or existing) and tags.
struct ProjectPicker: View {
    @Environment(AppModel.self) private var model
    @Environment(\.dismiss) private var dismiss
    let recording: RecordingSummary
    @State private var newProject = ""

    var body: some View {
        NavigationStack {
            List {
                Section {
                    HStack {
                        TextField("Name", text: $newProject)
                            .nvStil(.text)
                        Button("File away") { file(newProject) }
                            .buttonStyle(.textknopf)
                            .disabled(newProject.trimmingCharacters(in: .whitespaces).isEmpty)
                    }
                } header: {
                    Beschriftung(String(localized: "new project"))
                }
                Section {
                    ForEach(model.projects, id: \.self) { p in
                        Button(p) { file(p) }
                            .nvStil(.text)
                            .foregroundStyle(T.ink)
                    }
                } header: {
                    Beschriftung(String(localized: "projects"))
                }
                if recording.project != nil {
                    Button("Back to the inbox") { file(nil) }
                        .buttonStyle(.textknopf)
                }
            }
            .scrollContentBackground(.hidden)
            .background(T.paper)
            .navigationTitle(recording.displayTitle)
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .cancellationAction) { Button("Cancel", role: .cancel) { dismiss() } }
            }
        }
        .presentationDetents([.medium, .large])
    }

    private func file(_ project: String?) {
        let p = project?.trimmingCharacters(in: .whitespaces)
        model.perform { try $0.setProject(recording: recording.id, project: p?.isEmpty == true ? nil : p) }
        dismiss()
    }
}
