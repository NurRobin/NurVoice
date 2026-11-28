import CarPlay
import NurVoiceKit
import Observation
import UIKit

/// NurVoice in the car: one big button to record a note, and the list of
/// what is on its way to the PC. The recording is the app's normal one
/// (journal, Live Activity, upload); the car is only another remote.
///
/// Built around three CarPlay traps:
/// - Button handlers run on the head unit's XPC queue. They are written as
///   `@Sendable` closures that hop to the main actor themselves; a closure
///   that inherits main-actor isolation traps on entry.
/// - `CPVoiceControlState.actionButtons` exist from iOS 26.4 only. The root
///   is a grid; from 26.4 the voice template is presented on top while the
///   car's recording runs. The voice-conversation entitlement itself needs
///   26.4, so on a device the scene never connects below that; the grid
///   alone is what the CarPlay Simulator shows on older runtimes.
/// - The head unit swallows voice-state changes less than ~0.5 s apart and
///   then sends taps to the old state's button. State activations are
///   paced (``ActivationPacer``, 0.7 s), and every button goes through one
///   toggle that looks at the recorder, never at which button was tapped.
final class CarPlaySceneDelegate: UIResponder, CPTemplateApplicationSceneDelegate {
    private var interfaceController: CPInterfaceController?
    private var grid: CPGridTemplate?
    private var voiceTemplate: CPVoiceControlTemplate?
    private var queueList: CPListTemplate?
    private var isVoicePresented = false
    private var isConnected = false
    private var pacer = ActivationPacer(minimumGap: 0.7)
    /// The recording was started from the car (only then the voice
    /// template covers the grid; a phone recording is just mirrored).
    private var carOwnsRecording = false
    private var stickyStatus: String?

    private enum StateID {
        static let recording = "recording"
        static let saving = "saving"
    }

    private enum Phase: Equatable {
        case ready
        case recording
        case saving
    }

    // MARK: - Scene

    @MainActor
    func templateApplicationScene(_ templateApplicationScene: CPTemplateApplicationScene,
                                  didConnect interfaceController: CPInterfaceController) {
        AppModel.shared.start()
        self.interfaceController = interfaceController
        isConnected = true
        pacer.reset()
        let grid = CPGridTemplate(title: Self.appTitle, gridButtons: makeButtons(for: .ready))
        self.grid = grid
        if #available(iOS 26.4, *) {
            voiceTemplate = Self.makeVoiceTemplate(onStop: { [weak self] in self?.toggle() })
        }
        interfaceController.setRootTemplate(grid, animated: false) { [weak self] _, _ in
            Task { @MainActor in self?.render() }
        }
        observe()
    }

    @MainActor
    func templateApplicationScene(_ templateApplicationScene: CPTemplateApplicationScene,
                                  didDisconnectInterfaceController interfaceController: CPInterfaceController) {
        // A recording goes on when the car disconnects; the Live Activity
        // on the phone still offers Stopp.
        isConnected = false
        isVoicePresented = false
        grid = nil
        voiceTemplate = nil
        queueList = nil
        self.interfaceController = nil
    }

    // MARK: - Recording

    /// The one action behind every record/stop button. It decides from
    /// the recorder's real state, so a tap that CarPlay delivered to a
    /// stale button still does the right thing.
    @MainActor
    private func toggle() {
        let recorder = AppModel.shared.recorder
        stickyStatus = nil
        Task { @MainActor in
            do {
                if recorder.isRecording {
                    try await recorder.stop()
                } else if !recorder.isFinishing {
                    carOwnsRecording = true
                    try await recorder.start(kind: .note, origin: "carplay")
                }
            } catch {
                carOwnsRecording = false
                stickyStatus = String(localized: "Could not start – see iPhone")
            }
            render()
        }
    }

    /// Re-renders on every change of the recorder or the queue, without
    /// any timer.
    @MainActor
    private func observe() {
        guard isConnected else { return }
        let model = AppModel.shared
        withObservationTracking {
            _ = model.recorder.journal
            _ = model.recorder.isFinishing
            _ = model.queue
        } onChange: { [weak self] in
            Task { @MainActor in
                guard let self, self.isConnected else { return }
                self.render()
                self.observe()
            }
        }
    }

    @MainActor
    private func render() {
        guard isConnected, let grid else { return }
        let recorder = AppModel.shared.recorder
        let phase: Phase = recorder.isRecording ? .recording : recorder.isFinishing ? .saving : .ready
        if phase == .ready { carOwnsRecording = false }

        let title: String
        switch phase {
        case .recording:
            title = recorder.isInterrupted ? String(localized: "Interrupted") :
                carOwnsRecording ? String(localized: "Recording – tap Stop when you are done") : String(localized: "Recording (started on the iPhone)")
        case .saving:
            title = String(localized: "Saving …")
        case .ready:
            title = stickyStatus ?? Self.appTitle
        }
        grid.updateTitle(title)
        grid.updateGridButtons(makeButtons(for: phase))
        renderQueue()

        if #available(iOS 26.4, *) {
            renderVoiceTemplate(phase: phase)
        }
    }

    @available(iOS 26.4, *)
    @MainActor
    private func renderVoiceTemplate(phase: Phase) {
        guard let interfaceController, voiceTemplate != nil else { return }
        let wants = carOwnsRecording && phase != .ready
        if wants, !isVoicePresented, let voiceTemplate {
            isVoicePresented = true
            pacer.reset()
            interfaceController.presentTemplate(voiceTemplate, animated: true) { [weak self] ok, _ in
                Task { @MainActor in if !ok { self?.isVoicePresented = false } }
            }
        } else if !wants, isVoicePresented {
            isVoicePresented = false
            interfaceController.dismissTemplate(animated: true) { _, _ in }
        }
        guard wants else { return }
        activate(phase == .saving ? StateID.saving : StateID.recording)
    }

    /// Activates a voice state, keeping the minimum gap between two.
    @available(iOS 26.4, *)
    @MainActor
    private func activate(_ id: String) {
        switch pacer.request(id, at: ProcessInfo.processInfo.systemUptime) {
        case .activate(let s):
            voiceTemplate?.activateVoiceControlState(withIdentifier: s)
        case .wait(let delay):
            Task { @MainActor [weak self] in
                try? await Task.sleep(for: .seconds(delay))
                guard let self, self.isVoicePresented,
                      let s = self.pacer.fire(at: ProcessInfo.processInfo.systemUptime) else { return }
                self.voiceTemplate?.activateVoiceControlState(withIdentifier: s)
            }
        case .none:
            break
        }
    }

    // MARK: - Queue list

    @MainActor
    private func showQueue() {
        let list = CPListTemplate(title: String(localized: "On the way to the PC"), sections: [queueSection()])
        list.emptyViewTitleVariants = [String(localized: "Nothing on the way")]
        queueList = list
        interfaceController?.pushTemplate(list, animated: true) { _, _ in }
    }

    @MainActor
    private func renderQueue() {
        queueList?.updateSections([queueSection()])
    }

    @MainActor
    private func queueSection() -> CPListSection {
        let model = AppModel.shared
        let titles = Dictionary(model.recordings.map { ($0.id, $0.displayTitle) }, uniquingKeysWith: { a, _ in a })
        let items = model.queue
            .sorted { $0.updatedMs > $1.updatedMs }
            .prefix(12)
            .map { item -> CPListItem in
                let stage = item.stage.key
                let detail = item.blocked.map { $0.key.title } ?? stage.title
                let li = CPListItem(text: titles[item.recording] ?? String(localized: "Recording"), detailText: detail,
                                    image: UIImage(systemName: stage.systemImage))
                return li
            }
        return CPListSection(items: Array(items))
    }

    // MARK: - Templates

    private static let appTitle = "NurVoice"

    @MainActor
    private func makeButtons(for phase: Phase) -> [CPGridButton] {
        let mic = UIImage(systemName: "mic.fill") ?? UIImage()
        let main: CPGridButton
        switch phase {
        case .ready:
            main = CPGridButton(titleVariants: [String(localized: "Record")], image: mic) { @Sendable [weak self] _ in
                Task { @MainActor in self?.toggle() }
            }
        case .recording:
            main = CPGridButton(titleVariants: [String(localized: "Stop")], image: UIImage(systemName: "stop.fill") ?? mic) {
                @Sendable [weak self] _ in
                Task { @MainActor in self?.toggle() }
            }
        case .saving:
            main = CPGridButton(titleVariants: [String(localized: "Saving …")], image: UIImage(systemName: "ellipsis") ?? mic) {
                @Sendable _ in
            }
            main.isEnabled = false
        }
        let open = AppModel.shared.queue.filter { $0.stage.key.isOpen }.count
        let queue = CPGridButton(titleVariants: [open > 0 ? String(localized: "On the way (\(open))") : String(localized: "On the way")],
                                 image: UIImage(systemName: "arrow.up.circle") ?? mic) { @Sendable [weak self] _ in
            Task { @MainActor in self?.showQueue() }
        }
        return [main, queue]
    }

    @available(iOS 26.4, *)
    @MainActor
    private static func makeVoiceTemplate(onStop: @escaping @MainActor () -> Void) -> CPVoiceControlTemplate {
        let mic = UIImage(systemName: "mic.circle.fill") ?? UIImage()
        let recording = CPVoiceControlState(identifier: StateID.recording, titleVariants: [
            String(localized: "Recording – tap Stop when you are done"),
            String(localized: "Recording"),
        ], image: UIImage(systemName: "waveform") ?? mic, repeats: true)
        recording.actionButtons = [
            CPButton(image: UIImage(systemName: "stop.fill") ?? mic) { @Sendable _ in
                Task { @MainActor in onStop() }
            },
        ]
        let saving = CPVoiceControlState(identifier: StateID.saving, titleVariants: [String(localized: "Saving …")],
                                         image: UIImage(systemName: "ellipsis") ?? mic, repeats: true)
        return CPVoiceControlTemplate(voiceControlStates: [recording, saving])
    }
}
