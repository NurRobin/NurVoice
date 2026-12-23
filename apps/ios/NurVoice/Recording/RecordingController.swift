import AVFoundation
import Foundation
import NurVoiceKit
import Observation
import UIKit

/// Owns the recording in progress: audio session, capture, journal, Live
/// Activity, interruptions, and the handover into the core when it ends.
///
/// The journal on disk is the truth until the core has every piece. A call
/// closes the current piece; when the call ends, a new piece of the same
/// recording starts. After a crash, ``recoverPending()`` finishes whatever
/// journals are left.
@MainActor
@Observable
final class RecordingController: RecordingCommandHandler {
    private(set) var journal: RecordingJournal?
    private(set) var lastError: String?
    /// The running recording could not be written to disk (a segment or the
    /// journal): the record screen's "saved" LED turns orange with this.
    private(set) var writeError: String?
    /// A handover (assembly, core, preview) is running.
    private(set) var isFinishing = false
    /// The recording stopped last in this run, for the record screen's
    /// result card; its core id arrives with the handover.
    private(set) var zuletzt: Abgeschlossen? {
        didSet { if oldValue != zuletzt { speichereErgebnis() } }
    }
    /// Bumped when Apple's preview transcript of a recording is in the core.
    private(set) var vorschauStand = 0
    /// Recordings whose speech analysis really runs (not its preparation).
    private(set) var laufendeVorschauen: Set<String> = []
    private(set) var fehlgeschlageneVorschauen: Set<String> = []

    struct Abgeschlossen: Equatable {
        let journal: UUID
        let kind: RecordingKindKey
        let recordedMs: UInt64
        var recording: String?
    }

    @ObservationIgnored private let store: JournalStore
    @ObservationIgnored private let box: CoreBox
    @ObservationIgnored private let capture = AudioCapture()
    /// The preview's lifecycle by recording; `laufendeVorschauen` and
    /// `fehlgeschlageneVorschauen` mirror it for the views.
    @ObservationIgnored private let vorschau = PreviewLifecycle()
    /// Where the shown result is kept for the next launch.
    @ObservationIgnored private let ergebnisDatei: URL?
    @ObservationIgnored let activity = LiveActivityController()
    @ObservationIgnored private var observers: [NSObjectProtocol] = []
    @ObservationIgnored private let policy = SegmentPolicy()
    @ObservationIgnored var settings: () -> AppSettings = { AppSettings() }
    /// Called with the core recording id and whether it is urgent, after the
    /// recording is queued; the app then starts the upload.
    @ObservationIgnored var onQueued: ((String, Bool) -> Void)?
    /// Called at the stop with the closed journal and its recorded length,
    /// before the handover assembles the segments and removes their folder:
    /// the last moment the level track can still be completed from them.
    @ObservationIgnored var onStopped: ((RecordingJournal, UInt64) async -> Void)?
    /// Called with the core recording id, start and length of a take
    /// recorded as the second microphone of a PC conversation.
    @ObservationIgnored var onSecondMicTake: ((String, UInt64, UInt64) -> Void)?

    init(store: JournalStore, box: CoreBox, ergebnisDatei: URL? = nil) {
        self.store = store
        self.box = box
        self.ergebnisDatei = ergebnisDatei
        vorschau.station = { recording, outcome in
            let step: PreviewStep = switch outcome {
            case nil: .started
            case .saved: .saved
            case .notNeeded: .skipped
            case .failed: .failed
            case .cancelled: .cancelled
            }
            box.core?.previewStation(recording: recording, step: step)
        }
        vorschau.changed = { [weak self] in
            guard let self else { return }
            laufendeVorschauen = vorschau.running
            fehlgeschlageneVorschauen = vorschau.failed
        }
        observeSession()
        capture.onConfigurationChange = { [weak self] in
            Task { @MainActor in self?.inputChanged() }
        }
        capture.onWriteFailure = { [weak self] piece, ms, message in
            Task { @MainActor in self?.writeFailed(piece: piece, at: ms, message: message) }
        }
    }

    var isRecording: Bool {
        journal?.state == .recording || journal?.state == .interrupted
    }

    var isInterrupted: Bool { journal?.state == .interrupted }

    var level: Float {
        #if DEBUG
        if SampleData.active?.recording == true {
            // a speaking voice for the screenshot scenes
            let t = Date().timeIntervalSinceReferenceDate
            return Float(0.04 + 0.3 * abs(sin(t * 2.3)) * abs(sin(t * 0.7 + 1)))
        }
        #endif
        return capture.level
    }

    #if DEBUG
    /// A screenshot scene's running recording, without microphone.
    func showSample(_ j: RecordingJournal) {
        journal = j
    }

    /// The scene's recording ends: the result card takes the display.
    func stopSample() {
        journal = nil
    }

    /// A screenshot scene's finished recording.
    func showSample(zuletzt z: Abgeschlossen) {
        zuletzt = z
    }
    #endif

    /// Turns the running solo recording into the other solo kind: a tap
    /// on the record key starts it as a snippet and latches it as a long
    /// note once the finger is up. Nothing is lost, the audio so far stays.
    func wechsleArt(_ kind: RecordingKindKey) {
        guard var j = journal, isRecording, j.kind != kind,
              j.kind != .meeting, kind != .meeting else { return }
        j.kind = kind
        save(j)
        journal = j
    }

    /// Forgets the result card's recording (the card was closed).
    func vergiss() {
        zuletzt = nil
    }

    /// Takes the result of the last launch back, if its recording is still
    /// valid; nothing to show after a restart otherwise. A running or newer
    /// result is never replaced.
    func stelleErgebnisWiederHer(isValid: (String) -> Bool) {
        guard zuletzt == nil, journal == nil, let url = ergebnisDatei,
              let r = LastResult.restore(from: url, isValid: isValid) else { return }
        zuletzt = Abgeschlossen(journal: r.journal, kind: r.kind, recordedMs: r.recordedMs, recording: r.recording)
    }

    /// Drops the shown result and stops its preview once its recording is
    /// gone (trash, deletion, a tombstone from the sync).
    func pruefeErgebnis(isValid: (String) -> Bool) {
        guard let id = zuletzt?.recording, !isValid(id) else { return }
        vorschau.cancel(id)
        zuletzt = nil
    }

    /// The core gave a recording another id: what was kept with the old one
    /// goes on with the new one.
    func ersetze(_ alt: String, durch neu: String) {
        if zuletzt?.recording == alt { zuletzt?.recording = neu }
        if activity.recording == alt { activity.recording = neu }
        vorschau.rename(alt, to: neu)
        store.replace(recording: alt, with: neu)
    }

    private func speichereErgebnis() {
        #if DEBUG
        if SampleData.active != nil { return }
        #endif
        guard let url = ergebnisDatei else { return }
        guard let z = zuletzt, let rec = z.recording else { return LastResult.clear(at: url) }
        try? LastResult(journal: z.journal, kind: z.kind, recordedMs: z.recordedMs, recording: rec).save(to: url)
    }

    // MARK: - RecordingCommandHandler

    func startRecording(kind: RecordingKindIntentValue, origin: String) async throws {
        try await start(kind: RecordingKindKey(rawValue: kind.rawValue) ?? .memo, origin: origin)
    }

    func stopRecording() async throws {
        try await stop()
    }

    func addMarker() async throws {
        marker(label: nil)
    }

    // MARK: - Start / stop

    func start(kind: RecordingKindKey, origin: String = "app") async throws {
        guard !isRecording else { return }
        lastError = nil
        writeError = nil
        guard await AVAudioApplication.requestRecordPermission() else {
            throw RecorderError.microphoneDenied
        }
        try activateSession(for: kind)
        let started = nowMs()
        var j = RecordingJournal(kind: kind, startedMs: started, origin: origin)
        let first = j.beginPiece(at: started, fileExtension: AudioCapture.fileExtension)
        try store.create(j)
        journal = j
        zuletzt = nil
        do {
            try startCapture(journal: j, firstFile: first)
        } catch {
            journal = nil
            try? store.remove(j.id)
            try? AVAudioSession.sharedInstance().setActive(false, options: .notifyOthersOnDeactivation)
            throw error
        }
        activity.start(journal: j.id, kind: kind.rawValue,
                       since: Date(timeIntervalSince1970: Double(started) / 1000),
                       push: settings().pushActive && kind != .memo && origin != SecondMic.origin)
    }

    func stop() async throws {
        guard var j = journal, isRecording else { return }
        if j.state == .recording { capture.stop() }
        j.closePiece(at: nowMs(), interrupted: false)
        save(j)
        journal = nil
        if j.origin != SecondMic.origin {
            zuletzt = Abgeschlossen(journal: j.id, kind: j.kind, recordedMs: j.recordedMs(now: nowMs()))
        }
        try? AVAudioSession.sharedInstance().setActive(false, options: .notifyOthersOnDeactivation)
        if j.kind == .memo {
            // a snippet's activity is the recording only; its text lands on the PC
            activity.end(state: nil)
        } else {
            activity.update(.init(state: "uploading", recordedMs: j.recordedMs(now: nowMs()), markers: j.markers.count))
        }
        // "sichert" from the stop on, not only once the handover starts, and the
        // app stays awake until the segments are in the archive, also from the background
        isFinishing = true
        let aufgabe = HintergrundAufgabe()
        aufgabe.beginne(name: "stop")
        await onStopped?(j, j.recordedMs(now: nowMs()))
        let job = await handOver(j)
        isFinishing = false
        aufgabe.beende()
        if let job { await makePreview(job) }
    }

    /// Continues after an interruption the system did not resume by itself.
    /// The journal takes the new piece only once the capture runs, so a
    /// failed start leaves it interrupted (and resumable) instead of
    /// claiming a piece nothing is written to.
    func resume() {
        guard let current = journal, current.state == .interrupted else { return }
        var j = current
        do {
            try activateSession(for: j.kind)
            let file = j.beginPiece(at: nowMs(), fileExtension: AudioCapture.fileExtension)
            try startCapture(journal: j, firstFile: file)
            save(j)
            journal = j
            lastError = nil
            writeError = nil
            activity.update(.recording(since: clockStart(j), markers: j.markers.count))
        } catch {
            try? AVAudioSession.sharedInstance().setActive(false, options: .notifyOthersOnDeactivation)
            lastError = String(localized: "Recording paused: \(userMessage(error)). Tap the record key to go on.")
        }
    }

    func marker(label: String?) {
        guard var j = journal, isRecording else { return }
        j.addMarker(at: nowMs(), label: label)
        save(j)
        journal = j
        if j.state == .recording {
            activity.update(.recording(since: clockStart(j), markers: j.markers.count))
        }
    }

    func setUrgent(_ urgent: Bool) {
        guard var j = journal else { return }
        j.urgent = urgent
        save(j)
        journal = j
    }

    /// Where the segment files of a recording in progress are.
    func segmentFolder(for id: UUID) -> URL {
        store.folder(for: id)
    }

    /// Recorded time without the pauses, for the clock.
    func recordedMs(at now: UInt64 = nowMs()) -> UInt64 {
        journal?.recordedMs(now: now) ?? 0
    }

    // MARK: - Session and capture

    private func activateSession(for kind: RecordingKindKey) throws {
        let s = AVAudioSession.sharedInstance()
        // Conversations: no voice processing, so the other side of the table
        // is not filtered out as "echo".
        try s.setCategory(.record, mode: kind == .meeting ? .measurement : .default, options: [])
        // without this iOS mutes the Taptic Engine while the microphone is
        // open, and the record key's latch, marks and stop are not felt
        try? s.setAllowHapticsAndSystemSoundsDuringRecording(true)
        try s.setActive(true)
    }

    private func startCapture(journal j: RecordingJournal, firstFile: String) throws {
        let id = j.id
        let piece = j.pieces.count - 1
        try capture.start(folder: store.folder(for: id), piece: piece, firstFile: firstFile, policy: policy) {
            [weak self] closedAt, next in
            Task { @MainActor in self?.segmentRotated(journal: id, at: closedAt, next: next) }
        }
    }

    private func segmentRotated(journal id: UUID, at ms: UInt64, next: String) {
        guard var j = journal, j.id == id else { return }
        let name = j.rotateSegment(at: ms, fileExtension: AudioCapture.fileExtension)
        assert(name == next, "journal and writer disagree on segment names")
        save(j)
        journal = j
    }

    private func clockStart(_ j: RecordingJournal) -> Date {
        let now = nowMs()
        return Date(timeIntervalSince1970: Double(now - j.recordedMs(now: now)) / 1000)
    }

    private func save(_ j: RecordingJournal) {
        do {
            try store.save(j)
        } catch {
            lastError = String(localized: "Journal could not be saved: \(error.localizedDescription)")
            if journal != nil { writeError = lastError }
        }
    }

    // MARK: - Interruptions

    private func observeSession() {
        let nc = NotificationCenter.default
        observers.append(nc.addObserver(forName: AVAudioSession.interruptionNotification, object: nil, queue: .main) {
            [weak self] note in
            let type = (note.userInfo?[AVAudioSessionInterruptionTypeKey] as? UInt)
                .flatMap(AVAudioSession.InterruptionType.init(rawValue:))
            let options = AVAudioSession.InterruptionOptions(
                rawValue: note.userInfo?[AVAudioSessionInterruptionOptionKey] as? UInt ?? 0)
            Task { @MainActor in self?.interruption(type, options: options) }
        })
        observers.append(nc.addObserver(forName: AVAudioSession.mediaServicesWereResetNotification, object: nil,
                                        queue: .main) { [weak self] _ in
            Task { @MainActor in
                guard let self else { return }
                self.interruption(.began, options: [])
                // every audio object from before the reset is dead
                self.capture.reset()
                self.resume()
            }
        })
        observers.append(nc.addObserver(forName: AVAudioSession.routeChangeNotification, object: nil,
                                        queue: .main) { [weak self] _ in
            Task { @MainActor in
                // the engine may have stopped without telling (no config change)
                guard let self, self.journal?.state == .recording, !self.capture.isRunning else { return }
                self.inputChanged()
            }
        })
    }

    /// The input changed under a running recording (AirPods, a headset or
    /// CarPlay connected or gone, a category change): the engine stopped
    /// itself. The piece so far is closed and a new one starts with the new
    /// input's format, as after a call.
    private func inputChanged() {
        guard var j = journal, j.state == .recording else { return }
        capture.stop()
        j.closePiece(at: nowMs(), interrupted: true)
        save(j)
        journal = j
        resume()
    }

    /// The writer could not open or write a segment (most likely the disk
    /// is full). The piece ends where the audio ends; the recording waits
    /// as after a call, and the user is told instead of recording silence.
    private func writeFailed(piece: Int, at ms: UInt64, message: String) {
        guard var j = journal, j.state == .recording, j.pieces.count - 1 == piece else { return }
        capture.stop()
        j.closePiece(at: ms, interrupted: true)
        save(j)
        journal = j
        lastError = String(localized: "Recording stopped, the file could not be written (\(message)). Free up storage, then tap the record key.")
        writeError = lastError
        activity.update(.init(state: "interrupted", recordedMs: j.recordedMs(now: nowMs()), markers: j.markers.count))
    }

    private func interruption(_ type: AVAudioSession.InterruptionType?, options: AVAudioSession.InterruptionOptions) {
        guard var j = journal else { return }
        switch type {
        case .began:
            guard j.state == .recording else { return }
            capture.stop()
            j.closePiece(at: nowMs(), interrupted: true)
            save(j)
            journal = j
            activity.update(.init(state: "interrupted", recordedMs: j.recordedMs(now: nowMs()), markers: j.markers.count))
        case .ended:
            // A recording is meant to go on after a call, whatever the
            // system suggests in `options`.
            _ = options
            resume()
        default:
            break
        }
    }

    // MARK: - Handover

    /// Finishes journals left from an earlier run (crash, killed app).
    func recoverPending() async {
        let (pending, _) = store.pending()
        for var j in pending where j.id != journal?.id {
            let folder = store.folder(for: j.id)
            let files = (try? FileManager.default.contentsOfDirectory(atPath: folder.path)) ?? []
            j.adoptStrayFiles(files)
            // the segment open at the crash: keep it up to its last complete frame
            for piece in j.pieces {
                for seg in piece.segments where seg.closedMs == nil && seg.file.hasSuffix(".aac") {
                    let p = (try? ADTS.trim(fileAt: folder.appendingPathComponent(seg.file)))
                    if let p, p.frames > 0 {
                        j.endOpenSegment(piece: piece.index, file: seg.file, durationMs: p.durationMs)
                    }
                }
            }
            j.recoverAfterCrash()
            save(j)
            if let job = await handOver(j) { await makePreview(job) }
        }
    }

    /// Whether the Live Activity still shows this handed-over recording: a
    /// snippet's ended with its stop, and a newer recording owns it once
    /// it runs.
    private func ownsActivity(_ j: RecordingJournal) -> Bool {
        activity.journal == j.id.uuidString
    }

    /// Assembles the pieces, puts them into the core, queues the
    /// transcription and makes the preview. Each step is saved in the
    /// journal, so an interrupted handover continues where it stopped.
    ///
    /// `isFinishing` ("sichert") is true only for this short handover into
    /// the archive. The preview that may follow is returned, not run here:
    /// it has its own signal and must not keep the screen on "sichert".
    private func handOver(_ start: RecordingJournal) async -> PreviewJob? {
        guard let core = box.core else {
            lastError = String(localized: "Archive not open; the recording stays saved and is taken in on the next start.")
            return nil
        }
        isFinishing = true
        defer { isFinishing = false }
        var j = start
        let folder = store.folder(for: j.id)

        // 1. segments to one file per piece
        for piece in j.piecesToAssemble {
            var readable: [URL] = []
            for seg in piece.segments {
                let url = folder.appendingPathComponent(seg.file)
                if await PieceAssembler.isReadable(url) {
                    readable.append(url)
                } else {
                    j.dropSegment(piece: piece.index, file: seg.file)
                }
            }
            guard !readable.isEmpty else { continue }
            let name = RecordingJournal.assembledFile(piece: piece.index, ext: AudioCapture.assembledExtension)
            do {
                try await PieceAssembler.assemble(readable, into: folder.appendingPathComponent(name))
                if let i = j.pieces.firstIndex(where: { $0.index == piece.index }) { j.pieces[i].assembled = name }
                save(j)
            } catch {
                lastError = String(localized: "Joining failed: \(error.localizedDescription)")
                save(j)
                return nil
            }
        }
        if j.pieces.isEmpty {
            try? store.remove(j.id)
            if ownsActivity(j) { activity.end(state: nil) }
            return nil
        }

        // 2. the recording and its tracks in the core
        var previewInput: [(url: URL, offsetMs: Int64)] = []
        do {
            if j.recording == nil {
                j.recording = try core.createRecording(kind: RecordingKind(j.kind), startedMs: j.startedMs,
                                                       durationMs: j.durationMs(now: nowMs()), source: "ios")
                save(j)
            }
            guard let rec = j.recording else { return nil }
            if zuletzt?.journal == j.id { zuletzt?.recording = rec }
            for piece in j.piecesToHandOver {
                guard let name = piece.assembled else { continue }
                let added = try core.addAudio(recording: rec, path: folder.appendingPathComponent(name).path,
                                              mime: AudioCapture.mime, role: .mic, offsetMs: j.offsetMs(of: piece))
                if let i = j.pieces.firstIndex(where: { $0.index == piece.index }) { j.pieces[i].track = added.track }
                save(j)
                previewInput.append((URL(fileURLWithPath: added.path), j.offsetMs(of: piece)))
            }
            for (i, m) in j.markers.enumerated() where m.stored == nil {
                j.markers[i].stored = try core.addMarker(recording: rec, atMs: m.atMs, label: m.label)
            }
            save(j)
            let secondMic = j.origin == SecondMic.origin
            if !secondMic {
                _ = try core.enqueueTranscription(recording: rec, urgent: j.urgent, language: settings().language)
            }
            j.state = .handedOver
            save(j)
            try? store.remove(j.id)
            if secondMic {
                // transcribed with the PC's recording once it is linked
                if ownsActivity(j) { activity.end(state: nil) }
                onSecondMicTake?(rec, j.startedMs, j.durationMs(now: nowMs()))
                return nil
            }
            if ownsActivity(j) {
                activity.recording = rec
                activity.update(.init(state: "queued", recordedMs: j.recordedMs(now: nowMs()), markers: j.markers.count))
            }
            onQueued?(rec, j.urgent)
        } catch {
            lastError = String(localized: "Taking it into the archive failed: \(userMessage(error))")
            save(j)
            return nil
        }

        // 3. Apple's on-device preview, while the PC is still working
        guard settings().previewTranscript, let rec = j.recording, !previewInput.isEmpty else { return nil }
        return PreviewJob(recording: rec, pieces: previewInput)
    }

    struct PreviewJob {
        let recording: String
        let pieces: [(url: URL, offsetMs: Int64)]
    }

    /// The preview: its signal is lit only while the speech analysis runs,
    /// and it ends the same way on success, error, cancel and when the PC's
    /// transcript was there first (the core then refuses the preview).
    private func makePreview(_ job: PreviewJob) async {
        guard let core = box.core else { return }
        let recording = job.recording
        let pieces = job.pieces
        let language = settings().language
        let outcome = await vorschau.run(recording: recording, transcribe: { analysis in
            try await PreviewTranscriber.transcribe(pieces: pieces, language: language, analysisChanged: analysis)
        }, save: { [vorschau] lines in
            guard !lines.isEmpty else { return false }
            // one atomic call in the core: stored only while no PC text exists
            return try core.addPreviewTranscript(recording: vorschau.current(recording),
                                                 text: lines.map(\.text).joined(separator: " "),
                                                 segments: lines.map(\.segment),
                                                 language: language) != nil
        })
        if outcome == .saved { vorschauStand += 1 }
    }

    enum RecorderError: LocalizedError {
        case microphoneDenied

        var errorDescription: String? {
            String(localized: "NurVoice may not use the microphone. Allow it in Settings → Privacy & Security → Microphone.")
        }
    }
}

/// A background task that ends exactly once: by the normal path or, when the
/// system's time runs out, by its expiration handler (an unended task gets the
/// app terminated).
@MainActor
final class HintergrundAufgabe {
    private var kennung = UIBackgroundTaskIdentifier.invalid

    func beginne(name: String) {
        kennung = UIApplication.shared.beginBackgroundTask(withName: name) { [self] in
            MainActor.assumeIsolated { beende() }
        }
    }

    func beende() {
        guard kennung != .invalid else { return }
        UIApplication.shared.endBackgroundTask(kennung)
        kennung = .invalid
    }
}
