import NurVoiceDesign
import NurVoiceKit
import SwiftUI
import UIKit

/// One recording on a paper page: breadcrumbs with kind, date and
/// length, title, tags, the views TRANSCRIPT · OVERVIEW · NOTE,
/// versions, and the player at the bottom with the level timeline as
/// scrubber. The tab bar is hidden here.
///
/// The player's disc is one disc in two sizes: open, the jog wheel stands
/// above the keys; reading on (scrolling the page by hand) shrinks it into
/// the time row, following the finger; a tap on the small disc opens it
/// again. A newer transcript from the PC replaces the shown one in place,
/// once the finger is off the page.
struct RecordingDetailScreen: View {
    @Environment(AppModel.self) private var model
    @Environment(\.krumen) private var krumen
    @Environment(\.accessibilityReduceMotion) private var reduceMotion
    let recordingID: String
    @State private var detail: RecordingDetail?
    /// The core has no such recording (any more).
    @State private var fehlt = false
    @State private var player = PlayerModel()
    @State private var pane = Pane.transcript
    @State private var renaming: UInt32?
    @State private var speakerName = ""
    @State private var editingTitle = false
    @State private var title = ""
    /// 1: the jog wheel is open; 0: the disc is small in the time row.
    @State private var scheibe: CGFloat = RecordingDetailScreen.scheibeAnfangs
    /// Shrunk all the way by scrolling: stays small until tapped.
    @State private var scheibeZu = RecordingDetailScreen.scheibeAnfangs == 0
    /// A finger moves the page (or it coasts from a fling).
    @State private var rollt = false
    /// Points scrolled since the wheel opened (Reduce Motion: no sizes in between).
    @State private var gerolltSeitAuf: CGFloat = 0
    /// A newer version that came while the finger was on the page.
    @State private var aufgeschoben: RecordingDetail?
    /// For a moment after the PC's transcript replaced the phone's preview.
    @State private var neuVomPC = false
    @State private var exportieren = RecordingDetailScreen.exportAnfangs
    /// "Load audio" from the menu runs (0…1 once the core reports bytes).
    @State private var audioLaden: Double? = RecordingDetailScreen.audioLadenAnfangs

    /// Points of scrolling that take the wheel from open to small.
    private static let strecke: CGFloat = 160

    private static var exportAnfangs: Bool {
        #if DEBUG
        return SampleData.active == .export
        #else
        return false
        #endif
    }

    private static var audioLadenAnfangs: Double? {
        #if DEBUG
        return SampleData.active == .detailwartet ? 0.42 : nil
        #else
        return nil
        #endif
    }

    private static var scheibeAnfangs: CGFloat {
        #if DEBUG
        return SampleData.active == .scheibezu ? 0 : 1
        #else
        return 1
        #endif
    }

    /// Where the page stands and how far it can go, without the insets.
    struct Rollstand: Equatable {
        var y: CGFloat
        var max: CGFloat
    }

    enum Pane: Hashable { case transcript, summary, notes }

    var body: some View {
        Group {
            if let d = detail {
                content(d)
            } else if fehlt {
                ContentUnavailableView {
                    Text("Not found.").nvStil(.titelBlatt).foregroundStyle(T.ink)
                }
            } else {
                Lauflicht(farbe: T.ink)
                    .frame(maxWidth: .infinity, maxHeight: .infinity)
            }
        }
        .navigationTitle(detail?.summary.displayTitle ?? String(localized: "recording"))
        .navigationBarTitleDisplayMode(.inline)
        .toolbar {
            // the title stands large on the page, not again in the bar
            ToolbarItem(placement: .principal) { Color.clear.frame(width: 1, height: 1) }
        }
        .background(T.paper)
        .toolbar(.hidden, for: .tabBar)
        .task(id: model.revision) { await reload() }
        .onDisappear { player.unload() }
    }

    @ViewBuilder
    private func content(_ d: RecordingDetail) -> some View {
        ScrollViewReader { proxy in
            ScrollView {
                VStack(alignment: .leading, spacing: 0) {
                    header(d)
                    FreigabeZeile(share: d.summary.share)
                    Optionen(String(localized: "View"), auswahl: $pane, optionen: panes(d))
                        .frame(maxWidth: .infinity, alignment: .leading)
                        .padding(.top, 12)
                        .padding(.bottom, 4)
                        .overlay(alignment: .bottom) { Linie(2, farbe: T.ink) }
                    switch pane {
                    case .transcript:
                        TranscriptPane(detail: d, player: player) { speaker in
                            renaming = speaker
                            speakerName = d.speakerNames[speaker] ?? ""
                        }
                        Versionen(detail: d)
                    case .summary:
                        SummaryPane(detail: d)
                    case .notes:
                        NotesPane(detail: d)
                    }
                }
                .padding(.horizontal, T.Raum.rand)
                .padding(.bottom, 24)
                .frame(maxWidth: T.Raum.spalte + 2 * T.Raum.rand)
                .frame(maxWidth: .infinity)
            }
            .scrollDismissesKeyboard(.interactively)
            .onScrollPhaseChange { _, phase in
                // only a hand on the page moves the disc, not the player's own scrolling
                rollt = phase == .interacting || phase == .decelerating
                if phase == .idle {
                    einrasten()
                    if let neu = aufgeschoben {
                        aufgeschoben = nil
                        spaeterAnwenden(neu)
                    }
                }
            }
            .onScrollGeometryChange(for: Rollstand.self) { g in
                Rollstand(y: g.contentOffset.y + g.contentInsets.top,
                          max: g.contentSize.height + g.contentInsets.top + g.contentInsets.bottom - g.containerSize.height)
            } action: { alt, neu in
                gerollt(von: alt, nach: neu)
            }
            .onChange(of: player.currentLine) { _, i in
                guard let i, player.isPlaying, pane == .transcript else { return }
                withAnimation(T.kurve(T.dauer)) { proxy.scrollTo(TranscriptPane.absatzID(of: i, in: d), anchor: .center) }
            }
        }
        .safeAreaInset(edge: .bottom, spacing: 0) {
            PlayerBar(player: player, markers: d.markers, scheibe: scheibe, aufklappen: aufklappen,
                      kopieren: { copyText(d) })
        }
        .toolbar { toolbar(d) }
        .alert("Name speaker", isPresented: Binding(get: { renaming != nil }, set: { if !$0 { renaming = nil } })) {
            TextField("Name", text: $speakerName)
            Button("Save") {
                if let s = renaming {
                    let name = speakerName.trimmingCharacters(in: .whitespaces)
                    model.perform { try $0.setSpeakerName(recording: d.summary.id, speaker: s, name: name.isEmpty ? nil : name) }
                }
            }
            Button("Cancel", role: .cancel) {}
        }
        .sheet(isPresented: $exportieren) { ExportBlatt(note: d.exportNote) }
        .alert("Title", isPresented: $editingTitle) {
            TextField("Title", text: $title)
            Button("Save") {
                let t = title.trimmingCharacters(in: .whitespaces)
                model.perform { try $0.setTitle(recording: d.summary.id, title: t.isEmpty ? nil : t) }
            }
            Button("Cancel", role: .cancel) {}
        }
    }

    /// The overview is there for long notes and conversations; a snippet
    /// has transcript and note only.
    private func panes(_ d: RecordingDetail) -> [(wert: Pane, text: String)] {
        var p: [(wert: Pane, text: String)] = [(.transcript, String(localized: "transcript"))]
        if d.summary.kind?.key != .memo { p.append((.summary, String(localized: "overview"))) }
        p.append((.notes, String(localized: "note")))
        return p
    }

    private func header(_ d: RecordingDetail) -> some View {
        VStack(alignment: .leading, spacing: 0) {
            Brotkrumen(krumen + [Krume((d.summary.kind?.key ?? .memo).title),
                                 Krume(Self.datum(d.summary.startedAt)),
                                 Krume(Format.duration(ms: d.summary.durationMs))])
            if neuVomPC {
                Zustand(.gruen, String(localized: "new version from the pc"), tinte: true)
                    .padding(.top, 8)
                    .transition(.opacity)
            }
            Button {
                title = d.summary.title ?? ""
                editingTitle = true
            } label: {
                Text(d.summary.displayTitle)
                    .nvStil(.titelBlatt)
                    .foregroundStyle(T.ink)
                    .multilineTextAlignment(.leading)
                    .fixedSize(horizontal: false, vertical: true)
            }
            .buttonStyle(.plain)
            .padding(.top, 10)
            .accessibilityAddTraits(.isHeader)
            .accessibilityHint("Change title")
            let tags = d.summary.tags.map { "#\($0)" } + (d.summary.project.map { [$0] } ?? [])
            if !tags.isEmpty {
                Text(tags.joined(separator: "  ")).nvStil(.fein).foregroundStyle(T.faint)
                    .padding(.top, 8)
            }
            if let t = d.transcript, t.preview {
                if let item = model.wegItem(for: d.summary.id) {
                    WegStatus(item: item, vorsatz: String(localized: "preview from the iphone"))
                } else {
                    Zustand(.gelb, String(localized: "preview from the iphone")).padding(.top, 8)
                }
            }
            if let p = ladeFortschritt(d) {
                HStack(spacing: 10) {
                    Lauflicht()
                    Beschriftung(String(localized: "loading audio from the pc"), farbe: T.ink)
                    Spacer()
                    Anzeige("\(Int(p * 100)) %", .s, farbe: T.muted)
                }
                .padding(.top, 10)
                .accessibilityElement(children: .combine)
            }
        }
        .frame(maxWidth: .infinity, alignment: .leading)
        .padding(.top, 4)
        .nvAnimation(T.dauer, value: neuVomPC)
    }

    // MARK: the disc between open and small

    /// The page moved by hand from `alt` to `neu`: reading on shrinks the
    /// open wheel in step with the finger; reading back keeps it as it is.
    private func gerollt(von alt: Rollstand, nach neu: Rollstand) {
        guard rollt, !scheibeZu else { return }
        // the bounce at either end is no reading
        guard alt.y >= 0, neu.y >= 0, alt.y <= alt.max, neu.y <= neu.max else { return }
        let delta = neu.y - alt.y
        if reduceMotion {
            gerolltSeitAuf = max(0, gerolltSeitAuf + delta)
            if gerolltSeitAuf > 60 {
                withAnimation(.easeInOut(duration: 0.2)) { scheibe = 0 }
                scheibeZu = true
            }
            return
        }
        scheibe = min(1, max(0, scheibe - delta / Self.strecke))
        if scheibe == 0 { scheibeZu = true }
    }

    /// The finger let go halfway: the disc settles on the nearer size.
    private func einrasten() {
        guard !reduceMotion, scheibe > 0, scheibe < 1 else { return }
        let ziel: CGFloat = scheibe < 0.5 ? 0 : 1
        withAnimation(T.kurve(T.dauer)) { scheibe = ziel }
        if ziel == 0 { scheibeZu = true }
    }

    private func aufklappen() {
        gerolltSeitAuf = 0
        scheibeZu = false
        withAnimation(reduceMotion ? .easeInOut(duration: 0.2) : .spring(response: 0.45, dampingFraction: 0.86)) {
            scheibe = 1
        }
    }

    /// "23. nov, 08:47" ("nov 23, 8:47 AM"): short lower-case months like
    /// the desktop, the time in the locale's format.
    static func datum(_ d: Date) -> String {
        let monate = [String(localized: "jan"), String(localized: "feb"), String(localized: "mar"),
                      String(localized: "apr"), String(localized: "may"), String(localized: "jun"),
                      String(localized: "jul"), String(localized: "aug"), String(localized: "sep"),
                      String(localized: "oct"), String(localized: "nov"), String(localized: "dec")]
        let c = Calendar.current.dateComponents([.day, .month], from: d)
        let tag = c.day ?? 0
        let monat = monate[(c.month ?? 1) - 1]
        let zeit = Clock.time(d)
        return String(localized: "\(monat) \(tag), \(zeit)", comment: "recording date: month, day, time")
    }

    @ToolbarContentBuilder
    private func toolbar(_ d: RecordingDetail) -> some ToolbarContent {
        ToolbarItem(placement: .topBarTrailing) {
            ShareLink(item: shareText(d), subject: Text(d.summary.displayTitle)) {
                Image(systemName: "square.and.arrow.up")
            }
            .accessibilityLabel("Share")
        }
        ToolbarItem(placement: .topBarTrailing) {
            Menu {
                Button {
                    title = d.summary.title ?? ""
                    editingTitle = true
                } label: { Label("Change title", systemImage: "pencil") }
                Button {
                    Zwischenablage.kopiere(d.transcript?.text ?? "")
                    model.toast = String(localized: "Transcript copied.")
                } label: { Label("Copy transcript", systemImage: "doc.on.doc") }
                Button {
                    Zwischenablage.kopiere(shareText(d))
                    model.toast = String(localized: "Everything copied.")
                } label: { Label("Copy everything", systemImage: "doc.on.clipboard") }
                Button {
                    exportieren = true
                } label: { Label("Export …", systemImage: "square.and.arrow.down") }
                if let text = d.transcript?.text, !text.isEmpty, !model.zwischenablagePCs.isEmpty {
                    let pcs = model.zwischenablagePCs
                    if pcs.count == 1 {
                        Button { anPC(text, pcs[0]) } label: {
                            Label("To \(pcs[0].name)", systemImage: "arrow.right.circle")
                        }
                    } else {
                        Menu {
                            ForEach(pcs, id: \.device) { node in
                                Button(node.active ? String(localized: "\(node.name) · active") : node.name) { anPC(text, node) }
                            }
                        } label: { Label("To PC clipboard", systemImage: "arrow.right.circle") }
                    }
                }
                Divider()
                Button {
                    model.transcribe(d.summary.id, urgent: true)
                } label: { Label("Transcribe urgently", systemImage: "bolt") }
                if d.transcripts.count > 1 {
                    Menu("Version") {
                        Button("Newest") { model.perform { try $0.setShownTranscript(recording: d.summary.id, transcript: nil) } }
                        ForEach(d.transcripts, id: \.id) { t in
                            Button(t.preview ? String(localized: "\(t.model) (Preview)") : t.model) {
                                model.perform { try $0.setShownTranscript(recording: d.summary.id, transcript: t.id) }
                            }
                        }
                    }
                }
                Toggle(isOn: Binding(
                    get: { d.keepAudio },
                    set: { keep in model.perform { try $0.setKeepAudio(recording: d.summary.id, keep: keep) } }
                )) {
                    Label("Keep audio on the iPhone", systemImage: "pin")
                }
                if !d.summary.audioOnDevice {
                    Button {
                        downloadAudio(d)
                    } label: { Label("Load audio", systemImage: "arrow.down.circle") }
                }
                if let item = model.wegItem(for: d.summary.id), item.stage.key.isOpen || Weg.erneutMoeglich(item) {
                    Divider()
                    if Weg.erneutMoeglich(item) {
                        Button { model.retry(item) } label: { Label("Try again", systemImage: "arrow.clockwise") }
                    }
                    if item.stage.key.isOpen {
                        Button(role: .destructive) { model.cancel(item) } label: {
                            Label(Weg.abbrechenTitel(item), systemImage: "xmark.circle")
                        }
                    }
                }
                Divider()
                Button(role: .destructive) {
                    model.perform { try $0.deleteRecording(recording: d.summary.id) }
                } label: { Label("Move to trash", systemImage: "trash") }
            } label: {
                Image(systemName: "ellipsis")
            }
            .accessibilityLabel("More")
        }
    }

    private func timedLines(_ d: RecordingDetail) -> String? {
        guard let t = d.transcript else { return nil }
        let lines = t.segments.map { s in
            let who = SpeakerLabel.label(for: s.speaker, names: d.speakerNames).map { "\($0): " } ?? ""
            return "[\(Format.duration(ms: s.startMs))] \(who)\(s.text)"
        }
        return lines.isEmpty ? t.text : lines.joined(separator: "\n")
    }

    /// COPY: the transcript's plain text onto the iPhone's clipboard;
    /// with times it goes through "export".
    private func copyText(_ d: RecordingDetail) -> Bool {
        guard let text = d.transcript?.text, !text.isEmpty else {
            model.toast = String(localized: "No text yet.")
            return false
        }
        Zwischenablage.kopiere(text)
        return true
    }

    private func shareText(_ d: RecordingDetail) -> String {
        var parts: [String] = []
        parts.append(ActionItems.markdown(title: d.summary.displayTitle, summary: d.latestSummary?.text,
                                          tasks: d.latestSummary?.actionItems ?? [],
                                          questions: d.latestSummary?.openQuestions ?? []))
        if let t = timedLines(d) { parts.append(String(localized: "## Transcript") + "\n" + t) }
        if let n = d.notes, !n.isEmpty { parts.append(String(localized: "## Notes") + "\n" + n) }
        return parts.joined(separator: "\n\n")
    }

    /// The transcript onto a PC's clipboard (the iPhone's own is "copy").
    private func anPC(_ text: String, _ node: PairedNode) {
        Task {
            do {
                try await model.inZwischenablage(text, auf: node)
                model.toast = String(localized: "In the clipboard of \(node.name).")
            } catch {
                model.toast = userMessage(error)
            }
        }
    }

    /// How far "Load audio" is, while the audio is not on the phone yet:
    /// the core's bytes, or the background session's for its downloads.
    private func ladeFortschritt(_ d: RecordingDetail) -> Double? {
        #if DEBUG
        if SampleData.active == .detailwartet { return audioLaden }
        #endif
        guard !d.summary.audioOnDevice else { return nil }
        let session = d.tracks.compactMap { model.audioGeladen[$0.hash] }.max()
        guard let p = audioLaden ?? session else { return nil }
        return max(p, session ?? 0)
    }

    private func downloadAudio(_ d: RecordingDetail) {
        guard let core = model.core else { return }
        audioLaden = 0
        Task {
            if core.route() == nil { await model.connect() }
            var fetched = false
            var imHintergrund = false
            let fehlend = d.tracks.filter { $0.localPath == nil }
            let gesamt = Double(max(1, fehlend.reduce(UInt64(0)) { $0 + $1.size }))
            var vorher: UInt64 = 0
            for t in fehlend {
                if let plan = try? core.audioDownload(hash: t.hash) {
                    model.transfers.start(plan)
                    imHintergrund = true
                    continue
                }
                // no direct route for a background download: fetch it now
                // through the core (iroh included) and keep it
                let basis = vorher
                let relay = FetchProgressRelay { received in
                    Task { @MainActor in audioLaden = min(1, Double(basis + received) / gesamt) }
                }
                do {
                    let file = try await core.fetchAudio(
                        hash: t.hash, dir: PlayerModel.cacheDirectory.path, progress: relay)
                    _ = try core.adoptAudio(hash: t.hash, path: file)
                    fetched = true
                    vorher += t.size
                } catch {
                    model.toast = userMessage(error)
                    break
                }
            }
            // the session's downloads report on their own until the audio is here
            if !imHintergrund { audioLaden = nil }
            if fetched {
                model.reloadAll()
                model.toast = String(localized: "The audio is now on the iPhone.")
            }
        }
    }

    private func reload() async {
        #if DEBUG
        if let probe = SampleData.active?.detail(recordingID) {
            if detail == nil {
                detail = probe
                player.zeigeProbe(durationMs: probe.summary.durationMs,
                                  wellen: SampleData.wellen(dauerMs: probe.summary.durationMs),
                                  positionMs: min(72_000, probe.summary.durationMs / 3), lines: probe.transcript?.lines ?? [])
            } else if probe.transcripts.map(\.id) != detail?.transcripts.map(\.id) {
                if rollt { aufgeschoben = probe } else { await anwenden(probe) }
            }
            return
        }
        #endif
        let gefunden = model.detail(recordingID)
        fehlt = gefunden == nil && model.core != nil
        guard let d = gefunden else { return }
        // a new version while a finger is on the text waits until it lets go
        if detail != nil, rollt, d.transcript?.id != detail?.transcript?.id {
            aufgeschoben = d
            return
        }
        await anwenden(d)
    }

    /// Shows `d`; the player reloads only when the audio changed, a new
    /// transcript just gives it the new sentences.
    private func anwenden(_ d: RecordingDetail) async {
        let changedAudio = detail?.tracks.map(\.localPath) != d.tracks.map(\.localPath)
        let changedText = detail != nil && detail?.transcript?.id != d.transcript?.id
        let vomPC = detail?.transcript?.preview == true && d.transcript?.preview == false
        detail = d
        if vomPC { meldeNeueFassung() }
        if changedText, !changedAudio {
            player.setzeZeilen(d.transcript?.lines ?? [])
        }
        if changedAudio {
            let core = model.core
            if d.tracks.contains(where: { $0.localPath == nil }), core?.route() == nil {
                await model.connect()
            }
            await player.load(detail: d, lines: d.transcript?.lines ?? []) { hash in
                try? core?.audioDownload(hash: hash)
            } fetch: { hash, progress in
                guard let core else { throw MobileError.NotPaired }
                return try await core.fetchAudio(
                    hash: hash, dir: PlayerModel.cacheDirectory.path, progress: progress)
            }
        }
    }

    private func spaeterAnwenden(_ d: RecordingDetail) {
        Task { await anwenden(d) }
    }

    private func meldeNeueFassung() {
        neuVomPC = true
        AccessibilityNotification.Announcement(String(localized: "New version from the PC")).post()
        Task {
            try? await Task.sleep(for: .seconds(4))
            neuVomPC = false
        }
    }
}

// MARK: - transcript

/// The transcript as running text in paragraphs: a new paragraph at every
/// speaker change and every mark (with "■ MARKER · 01:12" above it). Each
/// sentence is a link: tapping it plays from there. The spoken sentence
/// sits on `sunken`.
private struct TranscriptPane: View {
    let detail: RecordingDetail
    let player: PlayerModel
    let rename: (UInt32) -> Void

    struct Absatz: Identifiable {
        let id: Int
        let sprecher: UInt32?
        let marke: MarkerView?
        var zeilen: [(index: Int, line: TimedLine)]
    }

    static func absaetze(_ d: RecordingDetail) -> [Absatz] {
        let lines = d.transcript?.lines ?? []
        var markenOffen = d.markers.sorted { $0.atMs < $1.atMs }
        var out: [Absatz] = []
        for (i, line) in lines.enumerated() {
            // a mark belongs to the sentence it falls in, or the next one
            var marke: MarkerView?
            if let m = markenOffen.first, m.atMs < line.endMs {
                marke = m
                markenOffen.removeFirst()
                while let n = markenOffen.first, n.atMs < line.endMs { markenOffen.removeFirst() }
            }
            if let last = out.last, last.sprecher == line.speaker, marke == nil, last.zeilen.count < 6 {
                out[out.count - 1].zeilen.append((i, line))
            } else {
                out.append(Absatz(id: i, sprecher: line.speaker, marke: marke, zeilen: [(i, line)]))
            }
        }
        return out
    }

    static func absatzID(of line: Int, in d: RecordingDetail) -> Int {
        absaetze(d).last { $0.id <= line }?.id ?? 0
    }

    var body: some View {
        let absaetze = Self.absaetze(detail)
        if absaetze.isEmpty {
            if let t = detail.transcript, !t.text.isEmpty {
                Text(t.text)
                    .nvStil(.gross)
                    .foregroundStyle(T.ink)
                    .textSelection(.enabled)
                    .padding(.top, 14)
            } else {
                NochKeinText(recording: detail.summary.id)
            }
        } else {
            VStack(alignment: .leading, spacing: 0) {
                ForEach(absaetze) { a in
                    absatz(a).id(a.id)
                }
            }
            .padding(.top, 2)
            .environment(\.openURL, OpenURLAction { url in
                if url.scheme == "nvzeile", let i = Int(url.host() ?? "") {
                    player.jump(toLine: i)
                }
                return .handled
            })
        }
    }

    @ViewBuilder
    private func absatz(_ a: Absatz) -> some View {
        VStack(alignment: .leading, spacing: 8) {
            if let m = a.marke {
                HStack(spacing: 8) {
                    Rectangle().fill(T.signal).frame(width: 6, height: 6)
                    Beschriftung(String(localized: "marker · \(uhr(ms: m.atMs))") + (m.label.map { " · \($0)" } ?? ""), farbe: T.signal)
                }
                .accessibilityElement(children: .combine)
            }
            if let s = a.sprecher, let who = SpeakerLabel.label(for: s, names: detail.speakerNames) {
                Button { rename(s) } label: {
                    Beschriftung(who, farbe: T.ink)
                        .frame(minHeight: 24)
                        .contentShape(Rectangle())
                }
                .buttonStyle(.plain)
                .accessibilityHint("Name speaker")
            }
            Text(text(a))
                .nvStil(.gross)
                .foregroundStyle(T.ink)
                .tint(T.ink)
                .fixedSize(horizontal: false, vertical: true)
        }
        .padding(.top, 14)
    }

    private func text(_ a: Absatz) -> AttributedString {
        var s = AttributedString()
        for (k, z) in a.zeilen.enumerated() {
            var run = AttributedString(z.line.text)
            run.link = URL(string: "nvzeile://\(z.index)")
            if player.currentLine == z.index {
                run.backgroundColor = T.sunken
            }
            s += run
            if k < a.zeilen.count - 1 { s += AttributedString(" ") }
        }
        return s
    }
}

/// The transcript versions as an LED list; tapping one shows it.
private struct Versionen: View {
    @Environment(AppModel.self) private var model
    let detail: RecordingDetail

    var body: some View {
        let alle = detail.transcripts
        if !alle.isEmpty {
            VStack(alignment: .leading, spacing: 0) {
                Beschriftung(String(localized: "versions"))
                    .padding(.bottom, 7)
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .overlay(alignment: .bottom) { Linie() }
                ForEach(Array(alle.enumerated()), id: \.element.id) { i, t in
                    let gezeigt = t.id == detail.transcript?.id
                    let text = String(localized: "version \(alle.count - i)") + " · "
                        + (t.preview ? String(localized: "preview from the iphone") : t.model)
                        // where this version was made: a PC's name or "cloud"
                        + (t.place.map { " · " + $0 } ?? "")
                        + (gezeigt ? " · " + String(localized: "current") : "")
                    Button {
                        guard !gezeigt else { return }
                        model.perform { try $0.setShownTranscript(recording: detail.summary.id, transcript: t.id) }
                    } label: {
                        HStack(spacing: 10) {
                            Led(gezeigt ? .signal : .ring)
                            Text(text)
                                .font(.custom(Schrift.archivo300, size: 14, relativeTo: .subheadline))
                                .foregroundStyle(gezeigt ? T.ink : T.faint)
                            Spacer(minLength: 0)
                        }
                        .frame(minHeight: T.treffer)
                        .contentShape(Rectangle())
                    }
                    .buttonStyle(.plain)
                    .accessibilityAddTraits(gezeigt ? [.isSelected] : [])
                }
            }
            .padding(.top, 28)
        }
    }
}

// MARK: - overview

private struct SummaryPane: View {
    @Environment(AppModel.self) private var model
    let detail: RecordingDetail
    @State private var exporting = false

    var body: some View {
        VStack(alignment: .leading, spacing: 0) {
            if let s = detail.latestSummary {
                Text(s.text)
                    .nvStil(.gross)
                    .foregroundStyle(T.ink)
                    .textSelection(.enabled)
                    .padding(.top, 14)
                let aufgaben = ActionItems.clean(s.actionItems)
                if !aufgaben.isEmpty {
                    Abschnitt(String(localized: "tasks"), rechts: "\(aufgaben.count)").padding(.top, T.Raum.abschnitt)
                    ForEach(aufgaben, id: \.self) { punkt($0) }
                    Button("to reminders") { exportTasks(s.actionItems) }
                        .buttonStyle(.textknopf)
                        .disabled(exporting)
                        .padding(.top, 6)
                }
                let fragen = ActionItems.clean(s.openQuestions)
                if !fragen.isEmpty {
                    Abschnitt(String(localized: "open questions"), rechts: "\(fragen.count)").padding(.top, T.Raum.abschnitt)
                    ForEach(fragen, id: \.self) { punkt($0) }
                }
            } else {
                Text("no overview yet.")
                    .nvStil(.titelBlatt)
                    .foregroundStyle(T.faint)
                    .padding(.top, 18)
            }
        }
    }

    private func punkt(_ text: String) -> some View {
        HStack(alignment: .firstTextBaseline, spacing: 12) {
            Rectangle().fill(T.ink).frame(width: 6, height: 6).alignmentGuide(.firstTextBaseline) { $0[.bottom] }
            Text(text).nvStil(.text).foregroundStyle(T.ink).textSelection(.enabled)
            Spacer(minLength: 0)
        }
        .padding(.vertical, 10)
        .overlay(alignment: .bottom) { Linie() }
    }

    private func exportTasks(_ tasks: [String]) {
        exporting = true
        Task {
            defer { exporting = false }
            do {
                let n = try await RemindersExport.add(tasks: tasks, recordingTitle: detail.summary.displayTitle)
                model.toast = n == 1 ? String(localized: "1 reminder created.") : String(localized: "\(n) reminders created.")
            } catch {
                model.toast = error.localizedDescription
            }
        }
    }
}

// MARK: - note

/// The note saves itself a moment after typing stops; tags below it.
private struct NotesPane: View {
    @Environment(AppModel.self) private var model
    let detail: RecordingDetail
    @State private var text = ""
    @State private var loaded = false
    @State private var gesichert = false

    var body: some View {
        VStack(alignment: .leading, spacing: 0) {
            if !detail.noteConflicts.isEmpty {
                Abschnitt(String(localized: "changed at the same time")).padding(.top, 18)
                ForEach(detail.noteConflicts, id: \.stamp) { v in
                    VStack(alignment: .leading, spacing: 6) {
                        Text(v.text).nvStil(.text).foregroundStyle(T.ink)
                        Button("keep this version") {
                            model.perform { try $0.resolveNotes(recording: detail.summary.id, notes: v.text) }
                        }
                        .buttonStyle(.textknopf)
                    }
                    .padding(.vertical, 10)
                    .overlay(alignment: .bottom) { Linie() }
                }
                Button("keep my version") {
                    model.perform { try $0.resolveNotes(recording: detail.summary.id, notes: text) }
                }
                .buttonStyle(.textknopf)
            }
            HStack(spacing: 10) {
                Beschriftung(String(localized: "note"))
                if gesichert { Zustand(.gruen, String(localized: "saved")).transition(.opacity) }
            }
            .frame(minHeight: 24)
            .padding(.top, 18)
            TextEditor(text: $text)
                .nvStil(.gross)
                .foregroundStyle(T.ink)
                .scrollContentBackground(.hidden)
                .frame(minHeight: 180)
                .overlay(alignment: .bottom) { Linie() }
                .accessibilityLabel("Note")

            Abschnitt(String(localized: "tags")).padding(.top, T.Raum.abschnitt)
            TagEditor(recording: detail.summary.id, tags: detail.summary.tags)
        }
        .nvAnimation(T.dauer, value: gesichert)
        .onAppear {
            if !loaded {
                text = detail.notes ?? ""
                loaded = true
            }
        }
        .onChange(of: text) {
            guard loaded else { return }
            model.notiz.type(text, saved: detail.notes ?? "", recording: detail.summary.id)
        }
        // sharing it or keeping it back gives the recording a new id
        .onChange(of: detail.summary.id) { alt, neu in model.notiz.move(from: alt, to: neu) }
        .onDisappear { model.sichereNotiz(detail.summary.id) }
        .task(id: [detail.summary.id, text]) {
            let recording = detail.summary.id
            guard model.notiz.waits(for: recording) else { return }
            try? await Task.sleep(for: .seconds(1))
            guard !Task.isCancelled, model.sichereNotiz(recording) else { return }
            gesichert = true
            AccessibilityNotification.Announcement(String(localized: "saved")).post()
            try? await Task.sleep(for: .seconds(2.5))
            gesichert = false
        }
    }
}

private struct TagEditor: View {
    @Environment(AppModel.self) private var model
    let recording: String
    let tags: [String]
    @State private var new = ""

    var body: some View {
        VStack(alignment: .leading, spacing: 0) {
            ForEach(tags, id: \.self) { t in
                EZeile("#\(t)") {
                    Button("remove") { model.perform { try $0.removeTag(recording: recording, tag: t) } }
                        .buttonStyle(.textknopf(.leise))
                }
            }
            HStack(spacing: 12) {
                TextField("new tag", text: $new)
                    .textInputAutocapitalization(.never)
                    .nvStil(.text)
                    .foregroundStyle(T.ink)
                    .onSubmit(add)
                Button("add", action: add)
                    .buttonStyle(.textknopf)
                    .disabled(new.trimmingCharacters(in: .whitespaces).isEmpty)
            }
            .frame(minHeight: 52)
            .overlay(alignment: .bottom) { Linie() }
        }
    }

    private func add() {
        let t = new.trimmingCharacters(in: .whitespaces)
        guard !t.isEmpty else { return }
        model.perform { try $0.addTag(recording: recording, tag: t) }
        new = ""
    }
}

// MARK: - player

/// Whether the other devices get this recording. The device that made it
/// decides; on every other one the row only says where it came from.
private struct FreigabeZeile: View {
    @Environment(AppModel.self) private var model
    @Environment(\.dynamicTypeSize) private var typeSize
    let share: RecordingShare

    var body: some View {
        if let mark = model.freigabe(share) {
            // one line of its own height: the page below is for reading
            let layout = typeSize.isAccessibilitySize
                ? AnyLayout(VStackLayout(alignment: .leading, spacing: 0))
                : AnyLayout(HStackLayout(spacing: T.Raum.x4))
            layout {
                Text("sharing of a recording")
                    .nvStil(.textName)
                    .foregroundStyle(T.ink)
                    .frame(maxWidth: .infinity, alignment: .leading)
                if model.holtAudio.contains(share.recording) {
                    HStack(spacing: 10) {
                        Lauflicht()
                        Beschriftung(String(localized: "loading audio from the pc"), farbe: T.ink)
                    }
                    .frame(minHeight: T.treffer)
                    .accessibilityElement(children: .combine)
                } else if share.editable {
                    Optionen(String(localized: "sharing of a recording"), auswahl: Binding(
                        get: { share.shared ?? false },
                        set: { an in if an != share.shared { model.teile(share.recording, an) } }
                    ), optionen: [(false, String(localized: "local")), (true, String(localized: "shared"))])
                    .fixedSize(horizontal: !typeSize.isAccessibilitySize, vertical: false)
                } else {
                    HStack(spacing: 8) {
                        if !share.madeHere {
                            Image(systemName: "lock")
                                .font(.footnote.weight(.light))
                                .foregroundStyle(T.muted)
                        }
                        Beschriftung(mark == .local ? String(localized: "local") : String(localized: "shared"), farbe: T.muted)
                        if case .received(let name?) = mark {
                            Text("from \(name)").nvStil(.fein).foregroundStyle(T.muted)
                        }
                    }
                    .frame(minHeight: T.treffer)
                    .accessibilityElement(children: .ignore)
                    .accessibilityLabel(mark.spoken)
                }
            }
            .padding(.top, 8)
            .overlay(alignment: .bottom) { Linie() }
        }
    }
}

/// The player on paper at the bottom: the level timeline as scrubber with
/// playhead and marks, position and remaining time in Doto, the disc with
/// the round skip keys beside it, and COPY. The disc is the recorder's disc as a jog wheel: turned it moves
/// by seconds, spun by five or ten. `scheibe` places it between open (1:
/// the wheel with the keys) and small (0: in the time row, where it keeps
/// turning with the playhead and shows the same marks and pointer); the
/// sizes in between are drawn as the page scrolls.
private struct PlayerBar: View {
    let player: PlayerModel
    let markers: [MarkerView]
    let scheibe: CGFloat
    let aufklappen: () -> Void
    let kopieren: () -> Bool
    @State private var kopiert = false
    @State private var tastenHoehe: CGFloat = 75
    @Environment(\.accessibilityReduceMotion) private var reduceMotion

    static let gross: CGFloat = 210
    static let klein: CGFloat = 30
    static let zeile: CGFloat = 44
    static let luft: CGFloat = 10
    /// Degrees per detent.
    static let grad: Double = 24

    var body: some View {
        VStack(alignment: .leading, spacing: 0) {
            if let p = player.fetchProgress {
                HStack(spacing: 10) {
                    Lauflicht()
                    Beschriftung(String(localized: "loading audio from the pc"), farbe: T.ink)
                    Spacer()
                    Anzeige("\(Int(p * 100)) %", .s, farbe: T.muted)
                }
                .padding(.bottom, 8)
            } else if let e = player.error {
                Text(e)
                    .nvStil(.fein)
                    .foregroundStyle(T.faint)
                    .fixedSize(horizontal: false, vertical: true)
                    .padding(.bottom, 8)
            }
            Scrubber(player: player, markers: markers)
            HStack(spacing: 10) {
                Anzeige(uhr(ms: player.positionMs), .s,
                        gesprochen: String(localized: "Position \(Anzeige.gesprochen(sekunden: Int(player.positionMs / 1000)))"))
                if player.isStreaming {
                    Zustand(.gelb, String(localized: "from the pc"))
                }
                Spacer()
                let rest = player.durationMs > player.positionMs ? player.durationMs - player.positionMs : 0
                Anzeige("-" + uhr(ms: rest), .s, farbe: T.muted,
                        gesprochen: String(localized: "\(Anzeige.gesprochen(sekunden: Int(rest / 1000))) left"))
            }
            .frame(height: Self.zeile)
            // the disc hangs from the middle of the time row; open, it reaches
            // down into the room kept for it below
            .overlay { scheibenAnsicht }
            .padding(.top, 8)
            .zIndex(1)
            Color.clear
                .frame(height: (Self.gross + Self.luft) * stufe)
                .accessibilityHidden(true)
                .overlay(alignment: .top) {
                    if offen {
                        HStack {
                            Sprungtaste(vor: false) { player.skip(seconds: -15) }
                                .frame(width: Self.seite)
                            Spacer(minLength: Self.gross)
                            Sprungtaste(vor: true) { player.skip(seconds: 15) }
                                .frame(width: Self.seite)
                        }
                        .frame(height: Self.gross)
                        .padding(.top, Self.luft)
                        .opacity(Double(max(0, stufe - 0.5) * 2))
                    }
                }
            // the key row folds away with the disc: small, the page is for
            // reading, and copying is in the menu
            Color.clear
                .frame(height: tastenHoehe * stufe)
                .overlay(alignment: .top) {
                    kopie
                        .padding(.top, 12)
                        .fixedSize(horizontal: false, vertical: true)
                        .onGeometryChange(for: CGFloat.self) { $0.size.height } action: { tastenHoehe = $0 }
                        .opacity(Double(stufe))
                        .allowsHitTesting(offen)
                        .accessibilityHidden(!offen)
                }
                .clipped()
        }
        .padding(.horizontal, T.Raum.rand)
        .padding(.top, 14)
        .padding(.bottom, 6)
        .frame(maxWidth: T.Raum.spalte + 2 * T.Raum.rand)
        .frame(maxWidth: .infinity)
        .background(T.paper)
        .overlay(alignment: .top) { Linie() }
        .haptik(.erfolg, trigger: kopiert)
    }

    static let seite: CGFloat = 60

    /// Open, the round skip keys stand beside the wheel and its centre
    /// plays, so the key row is COPY alone. The skip keys do not grow
    /// with the text size, so they fit beside the wheel at every size.
    private var offen: Bool { stufe > 0.5 }

    /// With Reduce Motion there are no sizes in between, only open or small.
    private var stufe: CGFloat {
        reduceMotion ? (scheibe > 0.5 ? 1 : 0) : scheibe
    }

    /// Milliseconds per detent: one second, finer for short recordings.
    private var schrittMs: UInt64 { Spulereignis.schritt(dauer: player.durationMs) }
    private var winkel: Double { Double(player.positionMs) / Double(schrittMs) * Self.grad }
    private var markenWinkel: [Double] { markers.map { -Double($0.atMs) / Double(schrittMs) * Self.grad } }

    /// The audio in detents instead of seconds, so the picture on the
    /// platter turns with the wheel also when a detent is shorter.
    private var spur: Tonspur {
        let k = 1000 / Double(schrittMs)
        return Tonspur(art: .player, jetzt: Double(player.positionMs) / 1000 * k,
                       dauer: Double(player.durationMs) / 1000 * k, werte: player.wellen,
                       rate: player.wellenRate / k, marken: markers.map { Double($0.atMs) / 1000 * k })
    }

    @ViewBuilder
    private var scheibenAnsicht: some View {
        let p = stufe
        let d = Self.klein + (Self.gross - Self.klein) * p
        Group {
            if p >= 1 {
                // one detent per `schrittMs`: the disc stands at the playhead,
                // a mark's notch reaches the pointer at its time
                JogRad(laeuft: player.isPlaying, beschriftung: String(localized: "Jog wheel"),
                       wert: Anzeige.gesprochen(sekunden: Int(player.positionMs / 1000)),
                       anzeige: winkel, marken: markenWinkel, spur: spur) { n, _ in
                    let von = player.positionMs
                    let bis = Spulereignis.ziel(von, um: n, schrittMs: schrittMs, dauer: player.durationMs)
                    player.seek(toMs: bis)
                    return PlayerBar.haptik(von, bis, player: player, markers: markers) ?? .tick
                } tippen: {
                    player.toggle()
                }
            } else {
                Button(action: aufklappen) {
                    Drehscheibe(winkel: winkel, mitte: player.isPlaying ? .pause : .play, marken: markenWinkel,
                                nadel: true, spur: spur)
                        .frame(width: d, height: d)
                        .frame(minWidth: T.treffer, minHeight: T.treffer)
                        .contentShape(Rectangle())
                }
                .buttonStyle(.plain)
                .accessibilityLabel("Jog wheel")
                .accessibilityValue(Anzeige.gesprochen(sekunden: Int(player.positionMs / 1000)))
                .accessibilityHint("Opens the wheel.")
            }
        }
        .frame(width: max(d, T.treffer), height: max(d, T.treffer))
        .offset(y: (Self.zeile / 2 + Self.luft + Self.gross / 2) * p)
        // Reduce Motion: the two sizes cross-fade instead of moving
        .id(reduceMotion ? p >= 1 : true)
        .transition(.opacity)
    }

    /// The haptic for a move of the playhead from `von` to `bis`.
    static func haptik(_ von: UInt64, _ bis: UInt64, player: PlayerModel, markers: [MarkerView]) -> Haptik? {
        switch Spulereignis.zwischen(von, bis, dauer: player.durationMs, marken: markers.map(\.atMs),
                                     saetze: player.saetze) {
        case .anschlag: .anschlag
        case .marke: .marke
        case .satz: .satz
        case .sekunde: .tick
        case nil: nil
        }
    }

    /// COPY copies the plain text; with times it goes through
    /// "export" in the menu.
    private var kopie: some View {
        Taste(kopiert ? String(localized: "copied") : String(localized: "copy"), art: .primary, breit: true, hoehe: 60, quittiert: kopiert) {
            if kopieren() {
                kopiert = true
                Task {
                    try? await Task.sleep(for: .seconds(2))
                    kopiert = false
                }
            }
        }
    }
}

/// The recording's loudness as bars: played part in ink, the rest in LED
/// grey, the orange playhead and the marks as small orange squares above.
/// Drag or tap to move.
private struct Scrubber: View {
    let player: PlayerModel
    let markers: [MarkerView]
    @Environment(\.haptikAn) private var haptikAn

    var body: some View {
        GeometryReader { g in
            let w = g.size.width
            let dauer = Double(max(player.durationMs, 1))
            let kopf = CGFloat(Double(player.positionMs) / dauer) * w
            ZStack(alignment: .topLeading) {
                Canvas { ctx, size in
                    let breite: CGFloat = 4, abstand: CGFloat = 2
                    let n = max(1, Int((size.width + abstand) / (breite + abstand)))
                    let werte = Self.verteile(player.wellen, auf: n)
                    let mitte = size.height / 2 + 4
                    for i in 0..<n {
                        let x = CGFloat(i) * (breite + abstand)
                        let v = CGFloat(werte[i])
                        let h = max(4, (0.15 + 0.85 * v.squareRoot()) * 30)
                        let rect = CGRect(x: x, y: mitte - h / 2, width: breite, height: h)
                        ctx.fill(Path(roundedRect: rect, cornerRadius: T.Radius.pegel),
                                 with: .color(x + breite / 2 <= kopf ? T.ink : T.led))
                    }
                }
                Rectangle().fill(T.signal)
                    .frame(width: 2, height: 40)
                    .offset(x: min(max(0, kopf - 1), w - 2), y: 2)
                ForEach(markers, id: \.id) { m in
                    Rectangle().fill(T.signal)
                        .frame(width: 6, height: 6)
                        .offset(x: min(max(0, CGFloat(Double(m.atMs) / dauer) * w - 3), w - 6), y: -6)
                }
            }
            .contentShape(Rectangle())
            .gesture(
                DragGesture(minimumDistance: 0)
                    .onChanged { v in
                        let f = min(1, max(0, v.location.x / max(w, 1)))
                        let von = player.positionMs
                        let bis = UInt64(f * dauer)
                        player.seek(toMs: bis)
                        if let h = PlayerBar.haptik(von, bis, player: player, markers: markers) {
                            HaptikGeber.shared.spiele(h, an: haptikAn, staerke: h == .tick ? 0.6 : 1)
                        }
                    }
            )
        }
        .frame(height: 44)
        .padding(.top, 6)
        .accessibilityElement()
        .accessibilityLabel("Timeline")
        .accessibilityValue("\(Anzeige.gesprochen(sekunden: Int(player.positionMs / 1000))) of \(Anzeige.gesprochen(sekunden: Int(player.durationMs / 1000)))")
        .accessibilityAdjustableAction { r in
            player.skip(seconds: r == .increment ? 15 : -15)
        }
    }

    /// `werte` stretched or shrunk onto `n` bars; flat low bars without data.
    static func verteile(_ werte: [Float], auf n: Int) -> [Float] {
        guard !werte.isEmpty else { return Array(repeating: 0.08, count: n) }
        return (0..<n).map { i in
            let a = i * werte.count / n
            let b = max(a + 1, (i + 1) * werte.count / n)
            return werte[a..<min(b, werte.count)].max() ?? 0
        }
    }
}

/// Without a transcript the placeholder says where the recording is on its
/// way to the PC, with the fix.
private struct NochKeinText: View {
    @Environment(AppModel.self) private var model
    let recording: String

    var body: some View {
        VStack(alignment: .leading, spacing: 8) {
            Text("no text yet.").nvStil(.titelBlatt).foregroundStyle(T.faint)
            if let item = model.wegItem(for: recording) {
                WegStatus(item: item)
                if let h = model.weg(item).hinweis {
                    Text(h).nvStil(.fein).foregroundStyle(T.faint)
                }
            }
        }
        .padding(.top, 18)
        .frame(maxWidth: .infinity, alignment: .leading)
    }
}
