import NurVoiceDesign
import NurVoiceKit
import SwiftUI

struct RootView: View {
    @Environment(AppModel.self) private var model
    @Environment(RecordingController.self) private var recorder
    @Environment(\.scenePhase) private var phase
    /// Two minutes at ten values a second: the disc draws up to that much.
    @State private var pegel = PegelSammler(kapazitaet: 1200)
    @AppStorage("scheibenBild") private var scheibenBild = ScheibenBild.spirale
    @State private var suche = ""

    /// Locked, or in the app switcher with the lock enabled.
    private var covered: Bool {
        model.lock.isLocked || phase != .active && model.settings.appLock
    }

    /// 12:58, the widest time of a day, for the collection's time column.
    static let mittag = Calendar.current.date(bySettingHour: 12, minute: 58, second: 0, of: Date()) ?? Date()

    var body: some View {
        // tapping the tab that is already open goes back to its first page
        TabView(selection: Binding(get: { model.tab }, set: { neu in
            if neu == model.tab { model.zurWurzel(neu) }
            model.tab = neu
        })) {
            Tab("Record", systemImage: "mic", value: AppTab.record) {
                RecordView()
            }
            Tab("Collection", systemImage: "tray", value: AppTab.collection) {
                CollectionView()
            }
            Tab("Settings", systemImage: "gearshape", value: AppTab.settings) {
                SettingsView()
            }
            .badge(model.needsAttention)
            Tab("Search", systemImage: "magnifyingglass", value: AppTab.search, role: .search) {
                SearchView(query: $suche)
            }
        }
        // on the tab view, so the search tab becomes the system search field
        .searchable(text: $suche, prompt: "Titles, notes, transcript")
        .tint(T.ink)
        // a screen whose content fits does not move; only taller content scrolls
        .scrollBounceBehavior(.basedOnSize, axes: [.vertical, .horizontal])
        // line icons like the desktop rail, not the filled tab bar default
        .environment(\.symbolVariants, .none)
        .environment(\.haptikAn, model.settings.haptics)
        .environment(\.scheibenBild, scheibenBild)
        .environment(\.zeitMuster, Clock.compact(Self.mittag, style: model.settings.clock))
        .modifier(RecordingAccessory(show: recorder.isRecording && model.tab != .record))
        .environment(pegel)
        .task(id: recorder.isRecording && phase == .active) {
            // the level track samples only while a recording is on screen
            guard recorder.isRecording, phase == .active else { return }
            pegel.leeren()
            #if DEBUG
            if SampleData.active?.recording == true {
                for v in SampleData.pegelVerlauf { pegel.neu(v) }
            }
            #endif
            while !Task.isCancelled {
                pegel.neu(recorder.isInterrupted ? 0 : recorder.level)
                try? await Task.sleep(for: .milliseconds(100))
            }
        }
        .task(id: phase) {
            if phase == .active { await model.erlaubnisse.pruefen() }
        }
        #if DEBUG
        .overlay {
            if let s = SampleData.active, s == .aktivitaet || s == .widgets {
                AktivitaetVorschau(scene: s)
            }
        }
        #endif
        .overlay {
            // Fallback below the lock window, e.g. before it is up.
            if covered {
                LockCover(unlocksOnAppear: false)
            }
        }
        .onChange(of: covered, initial: true) { _, visible in
            LockWindow.shared.update(visible: visible, model: model)
        }
        .overlay(alignment: .bottom) {
            if let text = model.toast {
                ToastView(text: text) { model.toast = nil }
                    .padding(.bottom, 100)
            }
        }
        // Sheets of the root view close when the lock closes; deep links
        // that would open them wait in AppModel until it opens.
        .sheet(item: Binding(
            get: { model.lock.isLocked ? nil : model.pendingPairingCode.map(IdentifiedText.init) },
            set: { model.pendingPairingCode = $0?.text }
        )) { code in
            PairingSheet(initialCode: code.text)
                .scrollBounceBehavior(.basedOnSize, axes: [.vertical, .horizontal])
        }
        .sheet(isPresented: Binding(
            get: { model.showPairing && !model.lock.isLocked },
            set: { model.showPairing = $0 }
        )) {
            PairingSheet(initialCode: nil)
                .scrollBounceBehavior(.basedOnSize, axes: [.vertical, .horizontal])
        }
        .onChange(of: model.radioMic.isStreaming) { _, streaming in
            // started by Siri or the Action button: show what is going on
            if streaming { model.showRadioMic = true }
        }
        .sheet(isPresented: Binding(
            get: { model.showRadioMic && !model.lock.isLocked },
            set: { model.showRadioMic = $0 }
        )) {
            RadioMicView()
                .scrollBounceBehavior(.basedOnSize, axes: [.vertical, .horizontal])
                .presentationDetents([.medium, .large])
                // swiping it away would leave the stream running unseen
                .interactiveDismissDisabled(model.radioMic.isStreaming)
        }
        .alert("Couldn’t open the archive", isPresented: Binding(
            get: { model.openError != nil },
            set: { if !$0 { model.openError = nil } }
        )) {
            Button("OK") {}
        } message: {
            Text(verbatim: model.openError ?? "")
        }
    }
}

/// The tabs of the root view. The queue is no tab any more: its items
/// show their state in the collection, and "stand." is pushed from there.
enum AppTab: Hashable { case record, collection, settings, search }

struct IdentifiedText: Identifiable {
    var text: String
    var id: String { text }
}

/// The running recording over the tab bar on every tab but "Record":
/// LED, kind, clock, level and stop. Tapping it goes back to the recording.
private struct RecordingAccessory: ViewModifier {
    let show: Bool

    func body(content: Content) -> some View {
        if #available(iOS 26.1, *) {
            content.tabViewBottomAccessory(isEnabled: show) {
                RecordingAccessoryView()
            }
        } else {
            content
        }
    }
}

private struct RecordingAccessoryView: View {
    @Environment(AppModel.self) private var model
    @Environment(RecordingController.self) private var recorder
    @Environment(PegelSammler.self) private var pegel
    @Environment(\.tabViewBottomAccessoryPlacement) private var placement

    var body: some View {
        HStack(spacing: 12) {
            Led(recorder.isInterrupted ? .gelb : .signal, recorder.isInterrupted ? .steht : .atmet)
            if placement != .inline, recorder.journal?.kind == .meeting {
                Beschriftung(RecordingKindKey.meeting.title, farbe: T.ink)
                    .lineLimit(1)
            }
            Spacer(minLength: 4)
            TimelineView(.periodic(from: .now, by: 1)) { _ in
                Anzeige(uhr(ms: recorder.recordedMs()), .s)
            }
            if placement != .inline {
                Pegelspur(werte: pegel.werte, hoehe: 18, mitRahmen: false, breite: 3, abstand: 2)
                    .frame(width: 50, height: 18)
            }
            Button {
                Task { try? await recorder.stop() }
            } label: {
                Image(systemName: "stop.fill")
                    .font(.system(size: 14))
                    .frame(width: 36, height: 36)
                    .contentShape(Circle())
            }
            .buttonStyle(.plain)
            .foregroundStyle(T.ink)
            .accessibilityLabel("Stop recording")
        }
        .padding(.leading, 18)
        .padding(.trailing, 8)
        .contentShape(Rectangle())
        .onTapGesture { model.tab = .record }
        .accessibilityElement(children: .contain)
        .accessibilityLabel("Recording in progress")
        .accessibilityAction(named: "Go to recording") { model.tab = .record }
    }
}

struct ToastView: View {
    var text: String
    var dismiss: () -> Void

    var body: some View {
        Karte(rand: T.ink) {
            Text(text)
                .nvStil(.klein)
                .foregroundStyle(T.ink)
                .padding(.horizontal, 16)
                .padding(.vertical, 12)
        }
        .padding(.horizontal, T.Raum.rand)
        .onTapGesture(perform: dismiss)
        .onAppear { AccessibilityNotification.Announcement(text).post() }
        .task {
            try? await Task.sleep(for: .seconds(4))
            dismiss()
        }
        .transition(.move(edge: .bottom).combined(with: .opacity))
    }
}
