import AVFoundation
import NurVoiceKit
import SwiftUI
import WatchKit

/// NurVoice on the Apple Watch: record a note on the wrist (it goes to the
/// phone and from there to the PC like every other recording), or use the
/// watch as the remote of a recording on the phone.
@main
struct NurVoiceWatchApp: App {
    @State private var link: WatchLink
    @State private var recorder: WatchRecorder

    init() {
        let link = WatchLink()
        _link = State(initialValue: link)
        _recorder = State(initialValue: WatchRecorder(link: link))
        link.activate()
    }

    var body: some Scene {
        WindowGroup {
            NavigationStack {
                WatchRecordView()
            }
            .environment(link)
            .environment(recorder)
        }
    }
}

/// How the record key tells a tap from a hold (as on the phone).
private enum WatchGeste {
    /// Up within this many seconds: a tap (latch); longer: a hold (snippet).
    static let tippGrenze: TimeInterval = 0.3
}

/// The phone's two modes on the wrist. Solo: one big record key; hold =
/// snippet (ends on release), tap = the long note latches until the next
/// tap. A take starts on touch-down as a snippet, so nothing of the first
/// word is lost; a quick release turns it into a long note. Conversation
/// has its own key in the bottom bar: tap to start, the record key stops.
struct WatchRecordView: View {
    @Environment(WatchLink.self) private var link
    @Environment(WatchRecorder.self) private var recorder
    @State private var phoneFailed = false
    @State private var gedrueckt = false
    @State private var druckSeit = Date()
    @State private var aktion = Aktion.nichts
    @State private var startLaeuft = false
    @State private var losNach: TimeInterval?

    enum Aktion { case nichts, halten, stoppen }

    private var bereit: Bool { !recorder.isRecording && !startLaeuft }

    /// A held snippet: the finger is on the key and the take ends with it.
    private var gehalten: Bool {
        recorder.isRecording && recorder.kind == .memo && gedrueckt && aktion == .halten
    }

    /// MARKE is there while a take is latched (a held snippet ends on
    /// release, a mark would be lost in it).
    private var markeMoeglich: Bool {
        recorder.isRecording && recorder.kind != .memo
    }

    var body: some View {
        Group {
            if bereit, link.phoneStatus.recording {
                PhoneRemote()
            } else {
                VStack(spacing: 6) {
                    kopfzeile
                        .frame(height: 34)
                    taste
                }
            }
        }
        .toolbar {
            ToolbarItemGroup(placement: .bottomBar) {
                if bereit, !link.phoneStatus.recording {
                    Button {
                        starte(.meeting)
                    } label: {
                        Image(systemName: RecordingKindKey.meeting.systemImage)
                    }
                    .accessibilityLabel(RecordingKindKey.meeting.title)
                    Spacer()
                    if link.reachable {
                        Button {
                            Task { phoneFailed = !(await link.command(.startOnPhone)) }
                        } label: {
                            Image(systemName: "iphone")
                        }
                        .accessibilityLabel("Record on the iPhone")
                    }
                } else if markeMoeglich {
                    Button {
                        recorder.marker()
                        spiele(.directionUp)
                    } label: {
                        Image(systemName: "flag.fill")
                    }
                    .tint(.orange)
                    .accessibilityLabel("Marker")
                    Spacer()
                }
            }
        }
        .onAppear(perform: erscheint)
    }

    // MARK: top line

    @ViewBuilder
    private var kopfzeile: some View {
        if recorder.isRecording, let since = recorder.startedAt {
            HStack(spacing: 6) {
                if recorder.kind == .meeting {
                    Image(systemName: RecordingKindKey.meeting.systemImage)
                        .foregroundStyle(.secondary)
                        .accessibilityLabel(RecordingKindKey.meeting.title)
                }
                Text(timerInterval: since...Date.distantFuture, countsDown: false)
                    .font(.title2.monospacedDigit())
                if !recorder.markers.isEmpty {
                    Label(String(recorder.markers.count), systemImage: "flag.fill")
                        .font(.footnote.monospacedDigit())
                        .foregroundStyle(.orange)
                        .accessibilityLabel("\(recorder.markers.count) markers")
                }
            }
        } else if let e = recorder.lastError {
            zeile(e, farbe: .red)
        } else if phoneFailed {
            // iOS lets the microphone start only in the foreground
            zeile(String(localized: "Open NurVoice on the iPhone, then it works from here."), farbe: .secondary)
        } else if link.waiting > 0 {
            Label(link.waiting == 1 ? "1 waiting for the iPhone" : "\(link.waiting) waiting for the iPhone",
                  systemImage: "iphone.and.arrow.forward")
                .font(.footnote)
                .foregroundStyle(.secondary)
                .lineLimit(1)
                .minimumScaleFactor(0.8)
        } else if link.phoneStatus.openItems > 0 {
            zeile(String(localized: "\(link.phoneStatus.openItems) on the way to the PC"), farbe: .secondary)
        } else {
            Color.clear
        }
    }

    private func zeile(_ text: String, farbe: Color) -> some View {
        Text(text)
            .font(.footnote)
            .foregroundStyle(farbe)
            .multilineTextAlignment(.center)
            .lineLimit(2)
            .minimumScaleFactor(0.8)
    }

    // MARK: the record key

    private var taste: some View {
        AufnahmeTaste(zustand: gehalten ? .gehalten : recorder.isRecording ? .rast : .bereit,
                      gedrueckt: gedrueckt)
            .frame(maxWidth: .infinity, maxHeight: .infinity)
            .contentShape(Circle())
            .gesture(
                DragGesture(minimumDistance: 0)
                    .onChanged { _ in druck() }
                    .onEnded { _ in los() }
            )
            .accessibilityElement()
            .accessibilityLabel("Record key")
            .accessibilityValue(recorder.isRecording ? "\(recorder.kind.title) running" : "ready")
            .accessibilityAddTraits(.isButton)
            .accessibilityAction { voiceOverTippen() }
            .accessibilityAction(named: RecordingKindKey.memo.title) { voiceOverSchnipsel() }
    }

    // MARK: gestures

    private func spiele(_ h: WKHapticType) {
        WKInterfaceDevice.current().play(h)
    }

    private func druck() {
        guard !gedrueckt else { return }
        gedrueckt = true
        druckSeit = .now
        phoneFailed = false
        if recorder.isRecording {
            aktion = .stoppen
        } else if startLaeuft {
            aktion = .nichts
        } else if AVAudioApplication.shared.recordPermission == .undetermined {
            // the system's question takes the screen; ask first, record on the next press
            aktion = .nichts
            Task { _ = await AVAudioApplication.requestRecordPermission() }
        } else {
            aktion = .halten
            starte(.memo)
        }
    }

    private func los() {
        guard gedrueckt else { return }
        gedrueckt = false
        let dauer = Date().timeIntervalSince(druckSeit)
        switch aktion {
        case .stoppen:
            stoppe()
        case .halten:
            if startLaeuft { losNach = dauer } else { entscheide(dauer) }
        case .nichts:
            break
        }
        aktion = .nichts
    }

    /// The finger came up after `dauer`: a tap latches the long note, a
    /// hold ends the snippet.
    private func entscheide(_ dauer: TimeInterval) {
        guard recorder.isRecording else { return }
        if dauer < WatchGeste.tippGrenze {
            recorder.wechsleArt(.note)
            spiele(.click)
        } else {
            stoppe()
        }
    }

    private func starte(_ kind: RecordingKindKey) {
        guard bereit else { return }
        startLaeuft = true
        losNach = nil
        phoneFailed = false
        Task {
            defer {
                startLaeuft = false
                losNach = nil
            }
            await recorder.start(kind: kind)
            guard recorder.isRecording else {
                spiele(.failure)
                return
            }
            spiele(.start)
            if kind == .memo, let d = losNach { entscheide(d) }
        }
    }

    private func stoppe() {
        recorder.stop()
        spiele(.stop)
    }

    private func voiceOverTippen() {
        if recorder.isRecording {
            stoppe()
        } else {
            starte(.note)
        }
    }

    private func voiceOverSchnipsel() {
        // stays a snippet: the next activation stops it
        if !recorder.isRecording { starte(.memo) }
    }

    private func erscheint() {
        #if DEBUG
        switch UserDefaults.standard.string(forKey: "nvSample") {
        case "watch-rast": recorder.showSample(kind: .note, seit: 94, markers: 2)
        case "watch-gehalten":
            recorder.showSample(kind: .memo, seit: 4, markers: 0)
            gedrueckt = true
            aktion = .halten
        case "watch-gespraech": recorder.showSample(kind: .meeting, seit: 754, markers: 0)
        default: break
        }
        #endif
    }
}

/// The big round key: red with a microphone when ready, a white ring while
/// a snippet is held, an orange ring and a stop square once latched.
private struct AufnahmeTaste: View {
    enum Zustand { case bereit, gehalten, rast }

    let zustand: Zustand
    let gedrueckt: Bool

    var body: some View {
        ZStack {
            Circle().fill(Color.red.gradient)
            switch zustand {
            case .bereit:
                Image(systemName: "mic.fill")
                    .font(.system(size: 36, weight: .semibold))
            case .gehalten:
                Circle().strokeBorder(.white, lineWidth: 5)
                Image(systemName: "waveform")
                    .font(.system(size: 36, weight: .semibold))
            case .rast:
                Circle().strokeBorder(.orange, lineWidth: 5)
                Image(systemName: "stop.fill")
                    .font(.system(size: 30, weight: .semibold))
            }
        }
        .foregroundStyle(.white)
        .aspectRatio(1, contentMode: .fit)
        .scaleEffect(gedrueckt ? 0.94 : 1)
        .animation(.easeOut(duration: 0.12), value: gedrueckt)
        .animation(.easeInOut(duration: 0.2), value: zustand)
    }
}

/// A recording runs on the phone: the watch shows its clock and is the remote.
private struct PhoneRemote: View {
    @Environment(WatchLink.self) private var link

    var body: some View {
        VStack(spacing: 8) {
            Label("iPhone is recording", systemImage: "iphone.radiowaves.left.and.right")
                .font(.headline)
            if let start = link.phoneStatus.clockStartMs, !link.phoneStatus.interrupted {
                Text(timerInterval: Date(timeIntervalSince1970: Double(start) / 1000)...Date.distantFuture,
                     countsDown: false)
                    .font(.title3.monospacedDigit())
            }
            HStack {
                Button {
                    Task { _ = await link.command(.markerOnPhone) }
                } label: {
                    Image(systemName: "flag.fill")
                }
                .tint(.orange)
                .accessibilityLabel("Marker")
                Button {
                    Task { _ = await link.command(.stopOnPhone) }
                } label: {
                    Image(systemName: "stop.fill")
                }
                .tint(.red)
                .accessibilityLabel("Stop")
            }
            .disabled(!link.reachable)
        }
    }
}
