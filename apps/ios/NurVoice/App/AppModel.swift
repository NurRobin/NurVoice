import Foundation
import NurVoiceDesign
import NurVoiceKit
import Observation
import UIKit

/// The app's state and the glue between core, recorder, transfers and UI.
/// Nothing here runs on a timer: work happens on user actions, on network
/// changes, on finished transfers, on pushes and on system background tasks.
@MainActor
@Observable
final class AppModel {
    static let shared = AppModel()

    // MARK: state shown by the views

    /// Why the archive could not be opened, until the alert is dismissed.
    var openError: String?
    /// The archive did not open; stays set after the alert is gone.
    private(set) var archiveUnavailable = false
    var settings: AppSettings {
        didSet { settingsChanged(from: oldValue) }
    }
    private(set) var recordings: [RecordingSummary] = []
    private(set) var queue: [QueueItem] = [] {
        didSet { fertigGeworden(seit: oldValue) }
    }
    /// The paired PCs of the user, and the ones not asked about yet.
    private(set) var nodes: [PairedNode] = []
    /// Every paired machine, someone else's included.
    private(set) var allNodes: [PairedNode] = []
    /// The user's devices (the list and the paired PCs) with the number
    /// measured for each, and the places a job may go (the cloud among them).
    private(set) var devices: [DeviceInfo] = []
    private(set) var places: [PlaceCandidate] = []
    /// The user's own devices with contact and sharing rules, this one first.
    private(set) var schwarm: [SwarmMember] = []
    /// How the exchange with them went last.
    /// The note being typed on a recording's page.
    @ObservationIgnored var notiz = NoteDraft()
    private(set) var schwarmAbgleich = SwarmSync(running: false, lastOkMs: nil, failures: [])
    /// The device beside the list where the page has two columns
    /// (`zweispaltig`); with one column a device is a page of `settingsPath`.
    var geraetAuswahl: String?
    private(set) var zweispaltig = false
    private(set) var route: RouteInfo?
    private(set) var routeProblem: BlockReason?
    /// A route check (`connect`) is running.
    private(set) var prueft = false
    /// When the last route check ended, with or without a way.
    private(set) var geprueftMs: UInt64?
    /// The ways the last failed check tried (the core's `attempts`).
    private(set) var versuchteWege: [String] = []
    /// A check that failed for another reason than an unreachable PC
    /// (storage, keychain, the pairing), in words.
    private(set) var routeFehler: String?
    /// Bytes of running uploads as the session reports them, by item
    /// (sent, expected); the core only needs the first bytes and the result.
    private(set) var hochgeladen: [Int64: (UInt64, UInt64)] = [:]
    /// Uploads this app runs itself (`uploadNow`, the only way over iroh):
    /// no byte count there, so the cloud pulses from the real start.
    private(set) var vordergrundUploads = ForegroundUploads()
    /// Audio downloads of the background session, by hash (0…1).
    private(set) var audioGeladen: [String: Double] = [:]
    /// The registration for pushes via Connect, as far as known.
    private(set) var pushStand = PushStand.unbekannt
    /// The item just cancelled, shown a moment longer with "rückgängig".
    private(set) var abgebrochen: Int64?
    @ObservationIgnored private var abgebrochenTask: Task<Void, Never>?
    /// The local network permission as the last Bonjour browse saw it.
    private(set) var heimnetz = Heimnetz.unbekannt
    private(set) var conflicts: [NoteConflict] = []
    private(set) var projects: [String] = []
    private(set) var syncing = false
    /// The user's "sync now" is running, the search for the way included.
    private(set) var gleichtAb = false
    /// Recordings whose audio is being fetched so that they can be kept here.
    private(set) var holtAudio: Set<String> = []
    private(set) var lastSync: SyncReport?
    /// The cloud switch and where the cloud stands (see `AppModel+Cloud`).
    private(set) var cloud = CloudSnapshot()
    /// The cloud subscription in StoreKit (see `AppModel+Cloud`).
    let store = SubscriptionStore()
    /// The purchase sheet.
    var showPurchase = false
    /// The processor the user is asked to agree to, once, when the grant
    /// names another than the one agreed to.
    var consentFrage: String?
    /// The gate knows this installation, so it keeps something that can be deleted.
    var cloudAngemeldet = false
    /// Whether this copy came from TestFlight, once the store has said so.
    var ausTestFlight: Bool?
    /// "delete my data on the server" is running.
    var vergisst = false
    /// A short message for the banner at the bottom.
    var toast: String?
    /// The selected tab of the root view. Kept here, not in the view, so a
    /// notification tap or deep link can switch it before any view exists.
    var tab = AppTab.record
    /// The collection tab's navigation stack (recordings, the "stand." page).
    /// Kept here so a recording can be opened even when that tab was never
    /// shown: SwiftUI builds a tab's content only on its first selection.
    var collectionPath: [CollectionRoute] = []
    /// The settings tab's stack (pages 01 … 10, a PC, conflicts).
    var settingsPath: [EinstellungsZiel] = []
    /// The search tab's stack (opened hits).
    var suchPfad: [String] = []
    /// A pairing link opened from outside (camera app), shown for confirmation.
    var pendingPairingCode: String?
    /// The pairing sheet without a code (first run, a fix, settings).
    var showPairing = false
    /// The sheet that asks whose machine each node not answered for is. It
    /// opens once at the start; until then (or until answered) a sync says
    /// "assign pc" instead of "all synced".
    var showOwnership = false
    private var ownershipChecked = false
    /// The short hands-on tour of the recorder, while it runs.
    var einweisung: Einweisung?
    /// Bumped whenever the archive changed, so detail views reload.
    private(set) var revision = 0
    var filter = CollectionFilter.inbox {
        didSet { reloadRecordings() }
    }

    // MARK: parts

    let box: CoreBox
    @ObservationIgnored let settingsStore = SettingsStore(url: AppGroup.coreDirectory.appendingPathComponent("settings.json"))
    /// The core's device tokens and iroh key.
    @ObservationIgnored let secrets = KeychainSecretStore()
    /// False when the settings file exists but could not be read (phone
    /// not unlocked since boot): then nothing is written back over it.
    @ObservationIgnored private var settingsReadable = true
    @ObservationIgnored private(set) var transfers: TransferService!
    @ObservationIgnored private(set) var network: NetworkWatcher!
    let recorder: RecordingController
    let lock = AppLock()
    /// Microphone, notifications and the rest; the settings badge counts
    /// only these.
    let erlaubnisse = Erlaubnisse()
    /// The level track of the running or last recording for the disc. Here,
    /// not in a view, so it goes on while the app is in the background and
    /// stands on the disc again after a restart.
    let pegel = PegelSammler(kapazitaet: LevelTrace.capacity)
    @ObservationIgnored let spurSchreiber = SpurSchreiber(
        url: AppGroup.stateDirectory.appendingPathComponent(LevelTrace.fileName))
    @ObservationIgnored private(set) var push: PushService!
    @ObservationIgnored private var started = false
    /// The pump that is running, and whether another call came meanwhile.
    @ObservationIgnored private var pumpTask: Task<Void, Never>?
    @ObservationIgnored private var pumpAgain = false
    /// The notification prompt was triggered in this run.
    @ObservationIgnored private var askedForNotifications = false
    /// Deep links that arrived while the app was locked.
    @ObservationIgnored private var deferredLinks = DeferredLinks()
    /// The phone as a radio microphone for the PC.
    let radioMic: RadioMicController
    /// Shown as a sheet (deep link, Siri, button on the record screen).
    var showRadioMic = false
    @ObservationIgnored let status = StatusPublisher()
    @ObservationIgnored private(set) var watch: WatchReceiver!
    @ObservationIgnored private(set) var secondMic: SecondMicLinker!

    var core: NurVoiceCore? { box.core }

    func applyCloud(_ snapshot: CloudSnapshot) {
        if cloud != snapshot { cloud = snapshot }
    }

    private init() {
        AppGroup.migrateCoreDirectory()
        _ = AppGroup.widgetKey(create: true)
        CoreHost.prepareProtectedDirectories([AppGroup.coreDirectory, AppGroup.recordingsDirectory,
                                              AppGroup.inboxDirectory, AppGroup.stateDirectory])
        // also what waits in the group container: segments of a running
        // recording, shared files, recording titles for the notices
        for dir in [AppGroup.recordingsDirectory, AppGroup.inboxDirectory, AppGroup.stateDirectory] {
            CoreHost.excludeFromBackup(dir)
        }
        if let on = DeviceRestore.backupOn {
            CoreHost.applyBackupPolicy(AppGroup.coreDirectory, databaseInBackup: on)
        }
        // once per process, before this run can start an activity of its own
        LiveActivityController.endOrphans()
        settings = AppSettings().mitStandardServer()
        let box = CoreBox()
        self.box = box
        recorder = RecordingController(store: JournalStore(root: AppGroup.recordingsDirectory), box: box,
                                       ergebnisDatei: AppGroup.stateDirectory.appendingPathComponent(LastResult.fileName))
        radioMic = RadioMicController(box: box)
        secondMic = SecondMicLinker(box: box,
                                    url: AppGroup.stateDirectory.appendingPathComponent(SecondMic.Pending.fileName))
        watch = WatchReceiver(inbox: AppGroup.inboxDirectory,
                              received: AppGroup.stateDirectory.appendingPathComponent(ReceivedTakes.fileName))
        if let s = settingsStore.load() {
            settings = s.mitStandardServer()
            Clock.style = settings.clock
        } else {
            settingsReadable = false
        }
        let network = NetworkWatcher { _ in Task { @MainActor in await AppModel.shared.networkChanged() } }
        self.network = network
        transfers = TransferService(
            box: box, network: network,
            pins: PinBook(url: AppGroup.coreDirectory.appendingPathComponent("transfer-pins.json")),
            stagingDir: AppGroup.coreDirectory.appendingPathComponent("staging"),
            onOutcome: { outcome in Task { @MainActor in AppModel.shared.handle(outcome) } },
            onFailure: { item in Task { @MainActor in AppModel.shared.transferFailed(item) } },
            onProgress: { id, sent, expected in
                Task { @MainActor in AppModel.shared.fortschritt(id, sent, expected) }
            }
        )
        push = PushService(settings: { AppModel.shared.settings }, update: { AppModel.shared.settings = $0 })
        push.toNode = { handle, gateway in
            await AppModel.shared.pushZumPC(handle: handle, gateway: gateway)
        }
        push.onStand = { AppModel.shared.pushStand = $0 }
        push.activeNode = { AppModel.shared.nodes.first(where: \.active)?.device }
        push.pairedGateways = { AppModel.shared.nodes.compactMap(\.connectUrl) }
        recorder.settings = { AppModel.shared.settings }
        recorder.onQueued = { rec, urgent in AppModel.shared.recordingQueued(rec, urgent: urgent) }
        lock.enabled = { AppModel.shared.settings.appLock }
        lock.onUnlock = { AppModel.shared.runDeferredLinks() }
        // closed from launch on, so a deep link that opens the app waits;
        // `lock.enabled` would reach for `AppModel.shared`, which is still
        // being initialised here
        if settings.appLock { lock.close() }
        recorder.onSecondMicTake = { rec, started, duration in AppModel.shared.secondMicTake(rec, started, duration) }
        radioMic.connect = { await AppModel.shared.connect() }
        radioMic.language = { AppModel.shared.settings.language }
        radioMic.recorderBusy = { AppModel.shared.recorder.isRecording }
        status.onChange = { s in AppModel.shared.watch.send(s) }
        watch.onFile = { Task { @MainActor in AppModel.shared.importShared() } }
        watch.onCommand = { cmd in await AppModel.shared.watchCommand(cmd) }
        // the track of the last recording stands on the disc from the first frame
        recorder.onStopped = { j, ms in await AppModel.shared.spurAbschliessen(j, recordedMs: ms) }
        if let t = LevelTrace.load(from: spurSchreiber.url) {
            pegel.stelleHer(werte: t.levels, herkunft: t.journal, laengeMs: t.lengthMs, marken: t.marks)
        }
    }

    // MARK: level track of the disc

    /// The recording stopped: its track is completed from the segments if the
    /// collection missed time (the stop came from the background, from a
    /// Live Activity, the watch or a shortcut), stands on the disc and is kept
    /// on disk. Runs before the handover, which removes the segment folder.
    /// A stop without a result card (second microphone) keeps nothing.
    func spurAbschliessen(_ j: RecordingJournal, recordedMs ms: UInt64) async {
        guard recorder.zuletzt?.journal == j.id else { return spurVerwerfen() }
        if pegel.herkunft != j.id {
            // the recording began without the app on screen (CarPlay, a shortcut): nothing was collected
            pegel.beginne(herkunft: j.id)
            pegel.fuelleLeereBis(laengeMs: ms, binMs: LevelTrace.binMs)
        }
        if pegel.luecke || LevelTrace.hasGap(collectedMs: pegel.laengeMs, recordedMs: ms) {
            await spurNachrechnen(j, recordedMs: ms, nurLaufend: false)
        }
        guard pegel.herkunft == j.id else { return }
        pegel.schliesse(laengeMs: ms)
        spurSichern()
    }

    /// Rebuilds the track of a recording from its segment files, off the main
    /// thread, and completes it with what was collected live (per bin the
    /// louder; what cannot be read changes nothing). `nurLaufend`: a rebuild
    /// that comes in after the recording was closed is dropped.
    func spurNachrechnen(_ j: RecordingJournal, recordedMs ms: UInt64, nurLaufend: Bool = true) async {
        let marke = pegel.gesamt
        let vorher = pegel.werte
        let ordner = recorder.segmentFolder(for: j.id)
        let alt = await Task.detached(priority: .utility) {
            PegelRechner.spur(journal: j, folder: ordner, recordedMs: ms)
        }.value
        // gone, closed or another recording meanwhile
        guard pegel.herkunft == j.id, !nurLaufend || pegel.laeuft, let alt else { return }
        pegel.ersetze(durch: LevelTrace.merged(recomputed: alt, live: vorher,
                                               newer: pegel.neueste(pegel.gesamt - marke)))
    }

    /// Writes the track so far (about 1.2 KB), in the order it was asked for.
    func spurSichern() {
        guard let id = pegel.herkunft, !pegel.werte.isEmpty else { return }
        spurSchreiber.sichere(LevelTrace(journal: id, lengthMs: pegel.laengeMs, levels: pegel.werte, marks: pegel.marken))
    }

    func spurVerwerfen() {
        pegel.leeren()
        spurSchreiber.loesche()
    }

    /// Opens the core and connects everything. Called once at launch,
    /// also for background launches (transfer events, pushes, BG tasks).
    func start() {
        guard !started else { return }
        #if DEBUG
        if let sample = SampleData.active { openSample(sample) }
        #endif
        if !settingsReadable, let s = settingsStore.load() {
            settingsReadable = true
            settings = s.mitStandardServer()
        }
        let verdict = DeviceRestore.check(dataDir: AppGroup.coreDirectory)
        do {
            box.set(try CoreHost.open(dataDir: AppGroup.coreDirectory, settings: settings, secrets: secrets))
        } catch {
            // e.g. woken before the first unlock; the next activation retries
            openError = userMessage(error)
            archiveUnavailable = true
            return
        }
        beobachteSchwarm()
        // a restored archive takes a new device id before anything syncs;
        // the marker is only set once it has one, so a start that could not
        // do it asks again
        switch verdict {
        case .fine: DeviceRestore.settle()
        case .restored: if let core, CoreHost.assignNewDeviceID(core) { DeviceRestore.settle() }
        case .unknown: break
        }
        // files the core made while opening (transfer-pins.json, ...) carry no mark yet
        applyBackupPolicy()
        started = true
        openError = nil
        archiveUnavailable = false
        RecordingCommands.handler = recorder
        RadioMicCommands.handler = radioMic
        transfers.activate()
        network.start()
        watch.activate()
        lock.lockIfEnabled()
        // the result card of the last run, if its recording is still there
        if let core { recorder.stelleErgebnisWiederHer { Self.recordingIsValid($0, in: core) } }
        reloadAll()
        startStore()
        if settingsReadable { Task { await push.resume() } }
        observeRecorder()
        Task {
            await recorder.recoverPending()
            importShared()
            await pump()
        }
    }

    // MARK: - App lifecycle

    func didBecomeActive() {
        start()
        importShared()
        reloadAll()
        applyBackupPolicy()
        Task {
            if store.offered, store.terms.isEmpty { await store.load() }
            await renewCloudGrantIfNeeded()
            await connect()
            await pump()
            if route != nil { await syncNow(quiet: true) }
        }
        push.registerIfWanted()
    }

    func didEnterBackground() {
        lock.lockIfEnabled()
        // a backup runs while the app sleeps: whatever the core wrote since the last mark is out of it
        defer { applyBackupPolicy() }
        if !recorder.isRecording {
            // no iroh endpoint or route kept open while the app sleeps;
            // finished before iOS suspends the app
            let task = UIApplication.shared.beginBackgroundTask(withName: "suspend")
            Task {
                await core?.suspend()
                applyBackupPolicy()
                UIApplication.shared.endBackgroundTask(task)
            }
        }
        BackgroundScheduler.schedule(needsWork: queue.contains { $0.stage.key.isOpen },
                                     awaitsResult: queue.contains { $0.stage == .waiting || $0.stage == .transcribing })
    }

    // MARK: - Loading

    func reloadAll() {
        #if DEBUG
        if let sample = SampleData.active {
            showSample(sample)
            revision += 1
            return
        }
        #endif
        reloadRecordings()
        reloadQueue()
        guard let core else { return }
        // trash, deletion or a tombstone from the sync took the shown recording
        recorder.pruefeErgebnis { Self.recordingIsValid($0, in: core) }
        route = core.route()
        ladeGeraete()
        adoptConnectServer()
        conflicts = (try? core.conflicts()) ?? []
        projects = (try? core.projects()) ?? []
        reloadCloud()
        if !ownershipChecked {
            ownershipChecked = true
            showOwnership = !unaskedNodes.isEmpty
        }
        revision += 1
    }

    /// The devices as the core has them now. No network.
    func ladeGeraete() {
        #if DEBUG
        if SampleData.active != nil { return }
        #endif
        guard let core else { return }
        allNodes = (try? core.pairedNodes()) ?? []
        // someone else's machine is a place like the cloud, not a PC of the user
        nodes = allNodes.filter { $0.own != false }
        devices = (try? core.devices()) ?? []
        places = (try? core.placement()) ?? []
        schwarm = SwarmMember.all(listed: (try? core.swarmDevices()) ?? [], devices: devices, nodes: nodes,
                                  route: route != nil)
        schwarmAbgleich = core.swarmSync()
    }

    /// Tells the core what this device is, and listens for its devices.
    private func beobachteSchwarm() {
        guard let core else { return }
        if UIDevice.current.userInterfaceIdiom == .pad {
            try? core.setDeviceKind(kind: "ipad")
            // the core's name for a device the app has not named
            if core.deviceName() == "iphone" { try? core.setDeviceName(name: "ipad") }
        } else {
            try? core.setDeviceKind(kind: "iphone")
        }
        core.setSwarmObserver(observer: SchwarmBeobachter())
    }

    /// Paired nodes the user has not said anything about (pairings from
    /// before the question).
    var unaskedNodes: [DeviceInfo] {
        DeviceSections(devices) { $0.ownership }.unasked
    }

    /// The active PC's Connect server is the one in use while none is
    /// entered: its bridge mailbox, relay and push gateway are there. Only
    /// as the fallback, never stored: an address from a ticket goes when
    /// its PC is unpaired or another becomes active.
    private func adoptConnectServer() {
        let c = AppSettings.normalizedURL(nodes.first(where: \.active)?.connectUrl) ?? BuildConfig.connectURL
        if c != settings.fallbackConnectURL { settings.fallbackConnectURL = c }
    }

    /// Whether a recording is in the archive and not in the trash. A read
    /// that fails for another reason does not count as gone.
    private static func recordingIsValid(_ id: String, in core: NurVoiceCore) -> Bool {
        do {
            guard let d = try core.recording(id: id) else { return false }
            return !d.summary.deleted
        } catch MobileError.NotFound {
            return false
        } catch {
            return true
        }
    }

    func reloadRecordings() {
        #if DEBUG
        if let sample = SampleData.active { return showSample(sample) }
        #endif
        guard let core else { return }
        recordings = (try? core.recordings(filter: filter.listFilter)) ?? []
    }

    func reloadQueue() {
        #if DEBUG
        if let sample = SampleData.active { return showSample(sample) }
        #endif
        guard let core else { return }
        // stores the current cause (rules, route) on every open item
        _ = try? core.evaluateQueue(conditions: network.conditions)
        queue = mitFortschritt((try? core.queue(includeFinished: true)) ?? [])
        syncActivity()
        status.publish(recorder: recorder, queue: queue, recordings: recordings, pc: pcStand)
    }

    /// An item reached the PC's transcript or summary: the archive has new
    /// text, so the list, the open detail and the result card load again,
    /// also when the news came with a queue reload and not a transfer
    /// outcome or a sync.
    private func fertigGeworden(seit alt: [QueueItem]) {
        func fertig(_ q: [QueueItem]) -> Set<String> {
            Set(q.filter { $0.stage == .transcribed || $0.stage == .summarized }.map { "\($0.id)·\($0.stage)" })
        }
        guard !fertig(queue).isSubset(of: fertig(alt)) else { return }
        reloadRecordings()
        revision += 1
    }

    /// The active PC for the widgets: its name and whether it answered.
    var pcStand: (name: String, erreichbar: Bool)? {
        nodes.isEmpty ? nil : (routeName, route != nil)
    }

    func detail(_ id: String) -> RecordingDetail? {
        #if DEBUG
        if let d = SampleData.active?.detail(id) { return d }
        #endif
        return try? core?.recording(id: id)
    }

    func search(_ text: String) -> [SearchHit] {
        guard let core, !text.trimmingCharacters(in: .whitespaces).isEmpty else { return [] }
        return (try? core.search(query: text, limit: 50, includeTrash: filter == .trash)) ?? []
    }

    // MARK: - Edits (each reloads what it touched)

    /// False when it failed; the reason is shown.
    @discardableResult
    func perform(_ action: (NurVoiceCore) throws -> Void) -> Bool {
        guard let core else { return false }
        do {
            try action(core)
            reloadAll()
            return true
        } catch {
            toast = userMessage(error)
            return false
        }
    }

    /// Writes the note being typed on `recording`, if one waits. False when
    /// that failed.
    @discardableResult
    func sichereNotiz(_ recording: String) -> Bool {
        guard notiz.waits(for: recording) else { return true }
        return perform { try notiz.save(of: recording, in: $0) }
    }

    // MARK: - Network and queue

    /// Finds the way to the active node (home network first) and keeps it.
    func connect() async {
        #if DEBUG
        if let sample = SampleData.active { return showSample(sample) }
        #endif
        // only the user's own PC is talked to: someone else's machine is no
        // place to sync with or to hand pushes to
        guard let core, nodes.contains(where: { $0.active && $0.own == true }) else { route = nil; return }
        prueft = true
        defer {
            prueft = false
            geprueftMs = nowMs()
        }
        let found = await BonjourBrowser.discover()
        heimnetz = found.gesperrt ? .gesperrt : .erlaubt
        do {
            route = try await core.connect(lan: found.services)
            routeProblem = nil
            routeFehler = nil
            versuchteWege = []
            await push.handOverToNode()
        } catch MobileError.Unreachable(let reason, _, let attempts) {
            route = nil
            routeProblem = reason
            routeFehler = nil
            versuchteWege = attempts
        } catch {
            route = nil
            routeProblem = nil
            versuchteWege = []
            routeFehler = userMessage(error)
        }
        reloadQueue()
        if route != nil { await refreshJobs() }
    }

    /// Asks the PC how the items it holds stand and takes the answers in:
    /// results that came while nobody polled (suspended app, iroh only)
    /// close their items, a job the PC forgot is sent again.
    func refreshJobs() async {
        guard let core else { return }
        let outcomes = (try? await core.refreshJobs()) ?? []
        for outcome in outcomes {
            if let notice = outcome.notice {
                await Notifier.show(notice, job: outcome.item?.job, expectsPush: settings.currentPushHandle != nil)
            }
        }
        reloadAll()
        if outcomes.contains(where: { $0.item?.stage == .recorded }) { await pump() }
    }

    /// Starts whatever the queue allows on the background session. Calls
    /// that arrive while one runs make it plan once more and wait for it,
    /// so a burst (six imports, several transfers ending) costs a pump or
    /// two and nothing asked for is skipped.
    func pump() async {
        if let running = pumpTask {
            pumpAgain = true
            await running.value
            return
        }
        let task = Task { @MainActor in
            repeat {
                pumpAgain = false
                await transfers.pump(conditions: network.conditions)
            } while pumpAgain
            // no suspension between the last check and this
            pumpTask = nil
        }
        pumpTask = task
        await task.value
        reloadQueue()
    }

    private func networkChanged() async {
        reloadQueue()
        guard network.conditions.network != .none else { return }
        // also off iroh or a VPN address when Wi-Fi comes: the home network
        // lets the background session send
        let besser = route == nil || route?.path != .homeNetwork && network.conditions.network == .wifi
        if UIApplication.shared.applicationState == .active, besser { await connect() }
        await pump()
    }

    private func handle(_ outcome: TransferOutcome) {
        if let notice = outcome.notice {
            Task { await Notifier.show(notice, job: outcome.item?.job, expectsPush: settings.currentPushHandle != nil) }
        }
        if let item = outcome.item {
            updateActivity(for: item)
            hochgeladen[item.id] = nil
            if outcome.followUp.isEmpty, item.stage == .waiting || item.stage == .transcribing {
                abholenNachNeustart()
            }
        }
        reloadAll()
        if outcome.syncSuggested, UIApplication.shared.applicationState == .active {
            Task { await syncNow(quiet: true) }
        }
        // a transfer ended: its slot is free for items the last plan left
        // out (`limit`), e.g. the fifth of six imports
        Task { await pump() }
    }

    private func transferFailed(_ item: QueueItem?) {
        if let item { hochgeladen[item.id] = nil }
        reloadQueue()
        Task { await pump() }
    }

    /// An upload ended at the PC but no result poll followed: the system
    /// relaunched the app for the session's events, and a fresh process
    /// knows no way to the PC yet. Finds one and starts the poll within
    /// the background time iOS grants, then lets go of it again.
    private func abholenNachNeustart() {
        guard let core, core.route() == nil, !nodes.isEmpty else { return }
        Task {
            let task = UIApplication.shared.beginBackgroundTask(withName: "result") {}
            defer { UIApplication.shared.endBackgroundTask(task) }
            await connect()
            await pump()
            if UIApplication.shared.applicationState != .active, !recorder.isRecording {
                await core.suspend()
                route = nil
            }
        }
    }

    /// Bytes of a running transfer (upload of an item, or audio download).
    private func fortschritt(_ id: TransferID, _ sent: UInt64, _ expected: UInt64) {
        switch id {
        case .upload(let item), .bridgeUpload(let item):
            hochgeladen[item] = (sent, expected)
            queue = mitFortschritt(queue)
        case .download(let hash):
            audioGeladen[hash] = expected > 0 ? min(1, Double(sent) / Double(expected)) : nil
            if sent >= expected { audioGeladen[hash] = nil }
        default: break
        }
    }

    /// The core's items with the bytes the session reported for uploads
    /// that are running: an item planned for later stays "recorded" in the
    /// core until its task runs, so a moving one shows as uploading.
    private func mitFortschritt(_ items: [QueueItem]) -> [QueueItem] {
        hochgeladen = hochgeladen.filter { id, _ in
            items.contains { $0.id == id && $0.stage.key.isOpen && $0.stage.key <= .uploading }
        }
        vordergrundUploads.keepOnly(waiting: items.map { ($0.id, $0.stage.key) })
        guard !hochgeladen.isEmpty || !vordergrundUploads.ids.isEmpty else { return items }
        return items.map { item in
            var i = item
            if vordergrundUploads.shownStage(of: item.id, item.stage.key) != item.stage.key {
                // the core has it as uploading only once its call runs; the
                // app knows the run from the start, and has no bytes
                i.stage = .uploading
                i.retryAtMs = nil
            }
            if let (sent, expected) = hochgeladen[item.id], expected > 0, sent > 0 {
                i.stage = .uploading
                i.retryAtMs = nil
                i.sent = UInt64(Double(i.size) * min(1, Double(sent) / Double(expected)))
            }
            return i
        }
    }

    /// `core.uploadNow` with the run visible from its real start and gone
    /// on end, error and cancel alike.
    private func uploadImVordergrund(_ item: Int64, core: NurVoiceCore) async throws {
        vordergrundUploads.begin(item)
        reloadQueue()
        defer {
            vordergrundUploads.end(item)
            reloadQueue()
        }
        _ = try await core.uploadNow(item: item)
    }

    /// Sync and foreground polling can finish without a transfer callback.
    private func syncActivity() {
        let activity = recorder.activity
        guard let recording = activity.recording else { return }
        let items = queue.filter { $0.recording == recording }
        switch ActivityBinding.action(stages: items.map(\.stage.key)) {
        case .wait: break
        case .failed: activity.end(state: .init(state: "failed"))
        case .bind:
            activity.bind(jobs: items.filter { $0.stage.key.isOpen }.map(\.job).sorted(), settings: settings)
        case .done: activity.end(state: .init(state: "done"))
        case .dismiss: activity.end(state: nil)
        }
    }

    private func updateActivity(for item: QueueItem) {
        guard recorder.activity.recording == item.recording else { return }
        switch item.stage {
        case .waiting: recorder.activity.update(.init(state: "queued", position: item.position.map(Int.init)))
        case .transcribing: recorder.activity.update(.init(state: "running"))
        case .failed: recorder.activity.end(state: .init(state: "failed"))
        default: break
        }
    }

    /// A finished recording was queued. In the foreground the background
    /// session takes it. In the background a fresh background-session
    /// upload would wait at the system's discretion, so the upload is first
    /// tried directly within the background time iOS grants.
    private func recordingQueued(_ recording: String, urgent: Bool) {
        reloadAll()
        guard UIApplication.shared.applicationState != .active, let core else {
            // phones paired before the app asked after pairing get asked here,
            // when a recording first goes to the PC
            if !nodes.isEmpty { askForNotifications() }
            Task { await pump() }
            return
        }
        let items = queue.filter { $0.recording == recording && $0.stage == .recorded }
        Task {
            let task = UIApplication.shared.beginBackgroundTask(withName: "upload") {}
            defer { UIApplication.shared.endBackgroundTask(task) }
            for item in items {
                // a failure leaves the item for the background session below
                try? await uploadImVordergrund(item.id, core: core)
            }
            // uploads that failed, and the result long polls of those that worked
            await pump()
            reloadAll()
        }
    }

    func setUrgent(_ item: QueueItem, _ urgent: Bool) {
        perform { _ = try $0.setUrgent(item: item.id, urgent: urgent) }
        Task { await pump() }
    }

    func retry(_ item: QueueItem) {
        if abgebrochen == item.id { abgebrochen = nil }
        perform { _ = try $0.retry(item: item.id) }
        Task {
            // a try waiting on the session for its start time goes now
            await transfers.cancel(item: item.id)
            await connect()
            await pump()
        }
    }

    func cancel(_ item: QueueItem) {
        perform { _ = try $0.cancel(item: item.id) }
        Task { await transfers.cancel(item: item.id) }
        hochgeladen[item.id] = nil
        vordergrundUploads.end(item.id)
        abgebrochen = item.id
        abgebrochenTask?.cancel()
        abgebrochenTask = Task {
            try? await Task.sleep(for: .seconds(6))
            guard !Task.isCancelled else { return }
            abgebrochen = nil
        }
    }

    /// "rückgängig" after a cancel: the item goes on its way again.
    func rueckgaengig(_ item: QueueItem) {
        abgebrochenTask?.cancel()
        abgebrochen = nil
        retry(item)
    }

    /// Pull to refresh in the collection and on "stand.": find the way,
    /// start what waits, sync.
    func aktualisieren() async {
        await connect()
        await pump()
        await syncNow()
    }

    /// Pushes via Connect are on (and a server is known).
    var pushAn: Bool {
        #if DEBUG
        if SampleData.active == .erweitert { return true }
        #endif
        return settings.pushActive
    }

    /// Hands the push handle to the active PC and keeps how it answered.
    private func pushZumPC(handle: String?, gateway: String?) async -> Bool {
        guard let core else { return false }
        func stillActive() -> Bool {
            handle != nil && settings.pushActive && settings.currentPushHandle == handle
        }
        do {
            try await core.setPushHandle(handle: handle, gateway: gateway)
            if stillActive() { pushStand = .angemeldet }
            return true
        } catch MobileError.Http(let status, let message) where (400..<500).contains(status) && status != 401 {
            if stillActive() { pushStand = .abgelehnt(message) }
        } catch {
            if stillActive() { pushStand = .pcOffen }
        }
        return false
    }

    func transcribe(_ recording: String, urgent: Bool) {
        perform { _ = try $0.enqueueTranscription(recording: recording, urgent: urgent, language: settings.language) }
        Task { await pump() }
    }

    /// Uploads and waits for the result in the foreground, any route
    /// (also iroh, which the background session cannot use).
    func uploadNow(_ item: QueueItem) async {
        guard let core else { return }
        do {
            try await uploadImVordergrund(item.id, core: core)
            let outcome = try await core.pollResult(item: item.id, waitS: 55)
            handle(outcome)
        } catch {
            toast = userMessage(error)
            reloadQueue()
        }
    }

    /// False when it failed or another one is running.
    @discardableResult
    func syncNow(quiet: Bool = false) async -> Bool {
        guard let core, !syncing else { return false }
        syncing = true
        defer { syncing = false }
        do {
            lastSync = try await core.syncNow()
            // the device list goes level with every PC, and the phone's
            // token binds to its device where a PC has listed it
            _ = try? await core.syncDevices()
            // a machine removed elsewhere gets no upload that still waits for it
            await transfers.endRevoked()
            if secondMic.link() > 0 {
                toast = String(localized: "Second microphone added to the PC's conversation.")
                // the new tracks go to the PC with the next round
                _ = try? await core.syncNow()
            }
            reloadAll()
            if !quiet, let s = lastSync {
                switch SyncNotice(unasked: unaskedNodes.count, received: Int(s.receivedOps), sent: Int(s.sentOps)) {
                case .assignPc: toast = String(localized: "assign pc")
                case .allSynced: toast = String(localized: "All synced.")
                case .synced: toast = String(localized: "Synced: \(s.receivedOps) received, \(s.sentOps) sent.")
                }
            }
            return true
        } catch {
            if !quiet { toast = userMessage(error) }
            return false
        }
    }

    // MARK: - PC clipboard

    /// The PCs a text can go to: every paired node that is a PC (not only
    /// a router), the active one first.
    var zwischenablagePCs: [PairedNode] {
        nodes.filter { $0.own == true && ($0.roles.contains(.collection) || $0.roles.contains(.compute)) }
            .sorted { $0.active && !$1.active }
    }

    /// Puts `text` on the clipboard of `node` (default: the active PC).
    /// Another PC becomes the active one first, as when it is chosen on
    /// its page, so the route goes there.
    func inZwischenablage(_ text: String, auf node: PairedNode? = nil) async throws {
        #if DEBUG
        if SampleData.active != nil { return }
        #endif
        guard let core else { throw MobileError.NotPaired }
        if let node, !node.active {
            try core.setActiveNode(device: node.device)
            reloadAll()
            route = nil
        }
        if route == nil { await connect() }
        try await core.sendToClipboard(text: text)
    }

    // MARK: - Devices

    func geraet(_ id: String) -> SwarmMember? { schwarm.first { $0.id == id } }

    /// Opens a device from the devices page: beside the list where there is
    /// room, else as a page of its own.
    func oeffne(geraet id: String) {
        if zweispaltig {
            geraetAuswahl = geraetAuswahl == id ? nil : id
        } else {
            settingsPath.append(.geraet(id))
        }
    }

    /// Takes a device's page away (removed, here or elsewhere).
    func schliesse(geraet id: String) {
        settingsPath.removeAll { $0 == .geraet(id) || $0 == .verbindung(id) }
        if geraetAuswahl == id { geraetAuswahl = nil }
    }

    /// The window got wide enough for two columns, or too narrow: the opened
    /// device moves between its page and the second column.
    func setzeZweispaltig(_ an: Bool) {
        guard an != zweispaltig else { return }
        zweispaltig = an
        guard settingsPath.first == .seite(.geraete) else {
            geraetAuswahl = nil
            return
        }
        if an, settingsPath.count > 1, case .geraet(let id) = settingsPath[1], geraet(id) != nil {
            settingsPath.remove(at: 1)
            geraetAuswahl = id
        } else if !an, let id = geraetAuswahl {
            geraetAuswahl = nil
            settingsPath.insert(.geraet(id), at: 1)
        }
    }

    /// Changes one rule of a device. The core decides whether it may; what
    /// went wrong comes back in words.
    func setzeRegel(_ rule: SwarmMember.Rule, _ an: Bool, geraet id: String) -> String? {
        #if DEBUG
        if SampleData.active != nil { return nil }
        #endif
        guard let core else { return Self.archivZu }
        defer { ladeGeraete() }
        do {
            _ = try core.setDeviceRules(device: id, shareNew: rule == .shareNew ? an : nil,
                                        receive: rule == .receive ? an : nil)
        } catch {
            return userMessage(error)
        }
        // the others hear of it now, also when the app is left right after
        let zeit = HintergrundAufgabe()
        zeit.beginne(name: "rules")
        Task {
            _ = try? await core.refreshSwarmDevices()
            await transfers.endRevoked()
            ladeGeraete()
            zeit.beende()
        }
        return nil
    }

    private static var archivZu: String { String(localized: "Couldn’t open the archive") }

    /// Finds the way and brings recordings and device list level. One at a time.
    func gleicheAb() async {
        #if DEBUG
        if SampleData.active != nil { return }
        #endif
        guard !gleichtAb, !prueft, !syncing else { return }
        gleichtAb = true
        defer { gleichtAb = false }
        if route == nil { await connect() }
        // without the active PC the others still exchange the device list
        if await !syncNow(quiet: true) { await frageGeraete() }
    }

    /// Reads the contacts anew from the paired devices, for the page that shows them.
    func frageGeraete() async {
        #if DEBUG
        if SampleData.active != nil { return }
        #endif
        guard let core, !syncing else { return }
        _ = try? await core.refreshSwarmDevices()
        await transfers.endRevoked()
        ladeGeraete()
    }

    /// Where a recording is, with the present name of the device it came from.
    func freigabe(_ share: RecordingShare) -> ShareMark? {
        ShareMark(shared: share.shared, madeHere: share.madeHere,
                  originName: share.origin.flatMap { geraet($0)?.name } ?? share.originName)
    }

    /// Shares a recording of this device or keeps it here. It may get a new
    /// id with that; pages that show it go on with the new one.
    func teile(_ recording: String, _ shared: Bool) {
        #if DEBUG
        if SampleData.active != nil { return }
        #endif
        guard let core, !holtAudio.contains(recording) else { return }
        do {
            try stelleUm(recording, shared, core)
        } catch MobileError.Unavailable where !shared {
            // the other copies go with it: the audio has to be here first
            holtAudio.insert(recording)
            Task {
                do {
                    try await holeAudio(recording, core)
                    try stelleUm(recording, shared, core)
                } catch {
                    toast = String(localized: "The audio could not be loaded from the PC: \(userMessage(error))")
                }
                holtAudio.remove(recording)
            }
        } catch {
            toast = userMessage(error)
        }
    }

    private func stelleUm(_ recording: String, _ shared: Bool, _ core: NurVoiceCore) throws {
        // the id from before takes no more changes
        try notiz.save(of: recording, in: core)
        let neu = try core.setRecordingShare(recording: recording, shared: shared).recording
        if neu != recording {
            for item in queue where item.recording == recording { hochgeladen[item.id] = nil }
            collectionPath = collectionPath.map { $0 == .recording(recording) ? .recording(neu) : $0 }
            suchPfad = suchPfad.map { $0 == recording ? neu : $0 }
            recorder.ersetze(recording, durch: neu)
            secondMic.replace(recording: recording, with: neu)
        }
        reloadAll()
        // also when the app is left right after: an upload in the background
        // session goes on without the app
        let zeit = HintergrundAufgabe()
        zeit.beginne(name: "share")
        Task {
            await transfers.endRevoked()
            await pump()
            // the others get it, or lose their copy, with the next exchange
            if route != nil { await syncNow(quiet: true) }
            zeit.beende()
        }
    }

    /// Brings the audio of a recording onto this device.
    private func holeAudio(_ recording: String, _ core: NurVoiceCore) async throws {
        if core.route() == nil { await connect() }
        for t in try core.recording(id: recording)?.tracks ?? [] where t.localPath == nil {
            let file = try await core.fetchAudio(hash: t.hash, dir: PlayerModel.cacheDirectory.path, progress: nil)
            _ = try core.adoptAudio(hash: t.hash, path: file)
        }
    }

    /// Gives this device a new identity, so that it can join again after it
    /// was removed. Its own pairings end; the recordings stay.
    func erneuereGeraet() async -> String? {
        guard let core else { return Self.archivZu }
        guard !recorder.isRecording else { return String(localized: "A recording is running. Stop it first.") }
        do {
            _ = try await core.renewDevice(confirm: true)
        } catch {
            return userMessage(error)
        }
        lastSync = nil
        routeProblem = nil
        reloadAll()
        return nil
    }

    /// Removes a device of the user for all of them: the removal is signed
    /// here and handed to the PCs, which end the device's pairing. What went
    /// wrong comes back in words; the device is still there then.
    func removeDevice(_ id: String) async -> String? {
        #if DEBUG
        if SampleData.active != nil { return nil }
        #endif
        guard let core else { return Self.archivZu }
        do {
            let report = try await core.removeDevice(device: id)
            // the removal is signed and kept here, but no other PC took it yet:
            // it reaches them with the next exchange, and until then the device
            // still works there
            if report.told == 0 { toast = String(localized: "No PC reached.") }
        } catch {
            return userMessage(error)
        }
        await transfers.endRevoked()
        schliesse(geraet: id)
        reloadAll()
        Task { await connect() }
        return nil
    }

    /// Forgets a machine and its token; uploads of kept recordings that still
    /// wait for it end.
    func unpair(_ device: String) {
        guard perform({ try $0.unpair(device: device) }) else { return }
        Task { await transfers.endRevoked() }
    }

    // MARK: - Pairing

    /// Redeems the ticket's one-time code at the PC (home network first,
    /// then the ticket's addresses and iroh) and keeps the node. Nothing
    /// flows to it before the user said whose it is ([`setOwnership`]); the
    /// node's own word (`claimsOwn`) is only the suggestion for that question.
    /// `askNotifications` false: the caller asks itself (the pairing sheet's
    /// last step explains why before the system prompt).
    func pair(code: String, askNotifications: Bool = true) async -> Result<PairedNode, Error> {
        // a sheet left open (or opened) under the lock must not pair
        guard !lock.isLocked else { return .failure(AppLockedError()) }
        guard let core else { return .failure(MobileError.NotPaired) }
        do {
            let found = await BonjourBrowser.discover()
            heimnetz = found.gesperrt ? .gesperrt : .erlaubt
            let node = try await core.pair(code: code, lan: found.services)
            reloadAll()
            if askNotifications { askForNotifications() }
            return .success(node)
        } catch {
            return .failure(error)
        }
    }

    /// The answer to "my pc or someone else's machine". Only the user's own
    /// PC syncs, joins the device list and is linked with the others; someone
    /// else's machine takes jobs only while its row is on. `introduce`: right
    /// after pairing, the new PC is linked with the others of the list, without
    /// a step of the user's.
    func setOwnership(_ device: String, _ ownership: Ownership, introduce: Bool = false) async {
        guard let own = ownership.own else { return }
        #if DEBUG
        if SampleData.active != nil { return }
        #endif
        guard let core else { return }
        do {
            try core.setNodeOwn(device: device, own: own)
        } catch {
            toast = userMessage(error)
            return
        }
        reloadAll()
        guard own else {
            await transfers.endRevoked()
            route = nil
            await connect()
            await pump()
            return
        }
        await connect()
        await pump()
        await syncNow(quiet: true)
        if introduce { _ = try? await core.introduceNew(device: device) }
        reloadAll()
    }

    /// The answers of the start sheet: every answer is written first, in one
    /// go without waiting (a PC answered in the settings meanwhile keeps that
    /// answer), then the connecting and syncing happens once.
    func setOwnerships(_ answers: OwnershipAnswers) async {
        #if DEBUG
        if SampleData.active != nil { return }
        #endif
        guard let core else { return }
        let writes = answers.writes(stillUnasked: Set(unaskedNodes.map(\.id)))
        var own = false, foreign = false
        for w in writes {
            do { try core.setNodeOwn(device: w.device, own: w.own) } catch {
                toast = userMessage(error)
                continue
            }
            if w.own { own = true } else { foreign = true }
        }
        guard own || foreign else { return }
        reloadAll()
        if foreign {
            await transfers.endRevoked()
            route = nil
        }
        await connect()
        await pump()
        if own { await syncNow(quiet: true) }
        reloadAll()
    }

    /// The switch of a machine that is not the user's own.
    func setNodeEnabled(_ device: String, _ enabled: Bool) async {
        #if DEBUG
        if SampleData.active != nil { return }
        #endif
        guard let core else { return }
        perform { try $0.setNodeEnabled(device: device, enabled: enabled) }
        if enabled { await pump() }
        _ = core
    }

    /// Asks for notification permission once a PC is paired, the moment
    /// "Transkript fertig" starts to mean something; never cold at launch.
    /// With permission, the device token for pushes via Connect follows.
    private func askForNotifications() {
        guard !askedForNotifications else { return }
        Task { await requestNotifications() }
    }

    /// Asks for the notification permission now (once per run) and, with
    /// it, registers for pushes via Connect. True when it was granted.
    @discardableResult
    func requestNotifications() async -> Bool {
        askedForNotifications = true
        guard await Notifier.requestPermission() else { return false }
        push.registerIfWanted()
        return true
    }

    // MARK: - Deep links

    /// Shows a recording in the collection tab, from a notification tap,
    /// the queue or any other screen, whether or not that tab was shown yet.
    /// `job`: what the notice was about. A recording whose sharing changed
    /// since has a new id, and its job knows it.
    func showRecording(_ id: String, job: String? = nil) {
        var id = id
        if let job, detail(id) == nil,
           let item = try? core?.queue(includeFinished: true).first(where: { $0.job == job }) {
            id = item.recording
        }
        tab = .collection
        if collectionPath != [.recording(id)] { collectionPath = [.recording(id)] }
    }

    /// Shows "stand." (what is on its way to the PC), which replaced the
    /// queue tab: the status widget and the record screen's PC line go here.
    func showStand() {
        tab = .collection
        if collectionPath != [.stand] { collectionPath = [.stand] }
    }

    /// Runs a deep link, or keeps it until the lock opens.
    func open(_ link: DeepLink) {
        guard let link = deferredLinks.admit(link, locked: lock.isLocked) else { return }
        run(link)
    }

    private func runDeferredLinks() {
        for link in deferredLinks.release() { run(link) }
    }

    private func run(_ link: DeepLink) {
        switch link {
        case .record(let kind, let key):
            // only the app's own widgets start the microphone; any other
            // opener of the link just brings the app up
            guard let key, let mine = AppGroup.widgetKey(create: false), key == mine else { return }
            Task {
                do {
                    try await recorder.start(kind: kind, origin: "widget")
                } catch {
                    toast = userMessage(error)
                }
            }
        case .pair(let code):
            pendingPairingCode = code
        case .queue:
            showStand()
        case .radioMic:
            showRadioMic = true
        }
    }

    // MARK: - Outside the app: widgets, watch, second microphone

    /// Publishes the status on every recorder change (start, stop,
    /// interruption, marker), event-driven like the rest.
    private func observeRecorder() {
        withObservationTracking {
            _ = recorder.journal
            _ = recorder.isFinishing
        } onChange: {
            Task { @MainActor in
                let m = AppModel.shared
                m.status.publish(recorder: m.recorder, queue: m.queue, recordings: m.recordings, pc: m.pcStand)
                m.observeRecorder()
            }
        }
    }

    private func secondMicTake(_ recording: String, _ startedMs: UInt64, _ durationMs: UInt64) {
        secondMic.remember(recording: recording, startedMs: startedMs, durationMs: durationMs)
        reloadAll()
        toast = String(localized: "Recorded. The track joins the PC's conversation once it is synced.")
        Task { await syncNow(quiet: true) }
    }

    /// Start, stop or marker from the watch. Starting needs the app in the
    /// foreground (iOS refuses the microphone otherwise); false then.
    func watchCommand(_ cmd: WatchCommand) async -> Bool {
        do {
            switch cmd {
            case .startOnPhone:
                guard UIApplication.shared.applicationState == .active else { return false }
                try await recorder.start(kind: .note, origin: "watch")
            case .stopOnPhone:
                try await recorder.stop()
            case .markerOnPhone:
                recorder.marker(label: nil)
            }
            return true
        } catch {
            return false
        }
    }

    // MARK: - Share extension

    func importShared() {
        guard let core else { return }
        let ids = ShareInbox.drain(into: core, directory: AppGroup.inboxDirectory)
        if !ids.isEmpty {
            toast = ids.count == 1 ? String(localized: "1 shared file taken in.") : String(localized: "\(ids.count) shared files taken in.")
            reloadAll()
            Task { await pump() }
        }
    }

    // MARK: - Background work (BGTask, silent push, transfer events)

    /// What a background wake-up does: find a route (the one from before
    /// was dropped by `suspend()` when the app left the foreground), start
    /// pending transfers on it, sync, and start what the sync asked for.
    /// Without the route the plans could only take the bridge, and direct
    /// uploads would wait for the next time the app is opened.
    func backgroundWork() async -> Bool {
        start()
        guard let core else { return false }
        importShared()
        await renewCloudGrantIfNeeded()
        if core.route() == nil { await connect() }
        await pump()
        if route != nil { await syncNow(quiet: true) }
        await pump()
        reloadAll()
        // like didEnterBackground: no route or iroh endpoint kept while asleep;
        // the started background-session tasks carry their own URLs
        if UIApplication.shared.applicationState != .active, !recorder.isRecording {
            await core.suspend()
            route = nil
        }
        return true
    }

    // MARK: - Settings

    private func settingsChanged(from old: AppSettings) {
        Clock.style = settings.clock
        // Keep a legacy settings file intact until PushSecrets has durably
        // moved its unscoped handle into the keychain for cleanup.
        if settingsReadable && (settings.pushHandle == nil || settings.pushGateway != nil) {
            do {
                try settingsStore.save(settings)
                // an atomic write is a new file, without the backup mark
                if DeviceRestore.backupOn == true { applyBackupPolicy() }
            } catch {
                toast = String(localized: "Settings could not be saved.")
            }
        }
        guard started, let core else { return }
        syncActivity()
        if CoreHost.needsReopen(from: old, to: settings) {
            Task {
                await core.suspend()
                do {
                    box.set(try CoreHost.open(dataDir: AppGroup.coreDirectory, settings: settings, secrets: secrets))
                    beobachteSchwarm()
                    openError = nil
                    archiveUnavailable = false
                } catch {
                    openError = userMessage(error)
                    archiveUnavailable = true
                }
                reloadAll()
            }
        } else {
            try? CoreHost.applyLive(settings, to: core)
        }
        if old.pushViaConnect != settings.pushViaConnect || old.effectiveConnectURL != settings.effectiveConnectURL {
            if settings.pushActive {
                // Connect's alerts need the permission; silent pushes do not
                Task {
                    await Notifier.requestPermission()
                    push.registerIfWanted()
                }
            } else {
                Task { await push.unregister() }
            }
        }
    }
}

extension AppModel {
    /// Opens one settings page, as if reached from the first settings page.
    func openSettings(_ seite: Seite) {
        tab = .settings
        settingsPath = [.seite(seite)]
        geraetAuswahl = nil
    }
}

/// Passes on that the core's devices or their sync changed.
private final class SchwarmBeobachter: SwarmObserver {
    func swarmChanged() {
        Task { @MainActor in AppModel.shared.ladeGeraete() }
    }
}

#if DEBUG
extension AppModel {
    /// Shows a screenshot scene (`-nvSample`) instead of the core's data.
    func showSample(_ sample: SampleData) {
        allNodes = sample.nodes
        nodes = allNodes.filter { $0.own != false }
        devices = sample.devices
        places = sample.places
        schwarm = sample.schwarm
        schwarmAbgleich = sample.schwarmAbgleich
        ausTestFlight = sample.ausTestFlight
        cloudAngemeldet = sample.cloud.enabled
        applyCloud(sample.cloud)
        if sample == .cloudabo || sample == .cloudprobe { store.showSample([SampleData.abo], entitled: false) }
        route = sample.route
        routeProblem = sample == .standweg ? .nodeOffline : nil
        versuchteWege = sample == .standweg ? SampleData.versuchteWege : []
        geprueftMs = sample == .standweg ? nowMs() - 90_000 : nil
        if sample.mitWeg { abgebrochen = 7 }
        prueft = sample == .standprueft
        if sample == .schwarmLaden { holtAudio = ["s-woche"] }
        if sample == .unterwegs { hochgeladen[1] = (4_300_000, 12_000_000) }
        if sample == .erweitert {
            pushStand = .abgelehnt("push gateway https://push.example.org is not allowed")
        }
        let all = sample.recordings
        recordings = filter == .trash ? [] : all
        queue = mitFortschritt(sample.queue)
        conflicts = []
        projects = []
        if let j = sample.journal, recorder.journal == nil { recorder.showSample(j) }
        if let z = sample.zuletzt, recorder.zuletzt == nil { recorder.showSample(zuletzt: z) }
    }

    /// The scene `stadiumAblauf`: steps through `SampleData.film` after a
    /// short wait, so a video that starts with the launch catches every step.
    private func spieleFilm() {
        Task {
            try? await Task.sleep(for: .seconds(2))
            for (i, stufe) in SampleData.film.enumerated() {
                SampleData.filmSchritt = i
                if i == 1 {
                    recorder.stopSample()
                    pegel.schliesse(laengeMs: recorder.zuletzt?.recordedMs ?? 0)
                }
                reloadAll()
                try? await Task.sleep(for: .seconds(stufe.sekunden))
            }
        }
    }

    /// Selects the tab, path and sheet of a scene once at launch.
    func openSample(_ sample: SampleData) {
        // read by scripts/shots.sh
        try? "\(UIApplication.shared.supportsMultipleScenes)"
            .write(to: FileManager.default.temporaryDirectory.appendingPathComponent("several-windows"), atomically: true, encoding: .utf8)
        showSample(sample)
        switch sample {
        case .sammlung, .unterwegs, .offline: tab = .collection
        case .stand, .standweg, .standprueft:
            tab = .collection
            collectionPath = [.stand]
        case .koppeln, .koppelnEntfernt, .gekoppelt, .zuordnung, .scannen: showPairing = true
        case .zuordnungBlatt: showOwnership = true
        case .detail, .jog, .scheibezu, .detailvorab, .detailwartet, .export:
            tab = .collection
            collectionPath = [.recording("r-einkauf")]
        case .geraet:
            tab = .collection
            collectionPath = [.stand, .geraet(SampleData.node.device)]
        case .einweisung:
            tab = .record
            einweisung = Einweisung()
        case .datenschutz:
            tab = .record
            einweisung = Einweisung(schritt: .datenschutz)
        case .einstellungen: tab = .settings
        case .cloudwartet, .cloudprobe: tab = .collection
        case .cloudgeraete, .cloudabo, .geraete, .verteilung, .schwarm, .schwarmEinzeln, .schwarmFehler, .schwarmEntfernt, .schwarmUnten,
             .schwarmAlt:
            tab = .settings
            settingsPath = [.seite(.geraete)]
        case .schwarmFern, .schwarmEigen, .schwarmServer, .schwarmEntfernen, .schwarmAusstehend, .schwarmErneuern:
            tab = .settings
            settingsPath = [.seite(.geraete), .geraet(sample.offenesGeraet)]
        case .schwarmListe: tab = .collection
        case .schwarmAufnahme, .schwarmEmpfangen, .schwarmLaden:
            tab = .collection
            collectionPath = [.recording(sample == .schwarmAufnahme ? "s-licht" : sample == .schwarmLaden ? "s-woche" : "s-aufbau")]
        case .aufnahmeseite:
            tab = .settings
            settingsPath = [.seite(.aufnahme)]
        case .uebertragung:
            tab = .settings
            settingsPath = [.seite(.uebertragung)]
        case .erweitert:
            tab = .settings
            settingsPath = [.seite(.erweitert)]
        default: tab = .record
        }
        if sample == .stadiumAblauf { spieleFilm() }
        if sample == .pcfertig || sample == .detailvorab {
            // the PC's transcript "arrives" while the screen is open
            Task {
                try? await Task.sleep(for: .seconds(1.2))
                SampleData.pcDa = true
                reloadAll()
            }
        }
    }
}
#endif

/// What the collection tab's navigation stack can show.
enum CollectionRoute: Hashable {
    case recording(String)
    /// "stand.": devices, what is on its way, what finished today.
    case stand
    /// A paired PC's page (make active, unpair), by device id.
    case geraet(String)
}

/// The lists of the collection screen.
enum CollectionFilter: Hashable {
    case inbox
    case all
    case project(String)
    case tag(String)
    case trash

    var listFilter: ListFilter {
        var f = ListFilter(inboxOnly: false, project: nil, tag: nil, kind: nil, trash: false, limit: 500, offset: 0)
        switch self {
        case .inbox: f.inboxOnly = true
        case .all: break
        case .project(let p): f.project = p
        case .tag(let t): f.tag = t
        case .trash: f.trash = true
        }
        return f
    }

    var title: String {
        switch self {
        case .inbox: String(localized: "Inbox")
        case .all: String(localized: "All")
        case .project(let p): p
        case .tag(let t): "#\(t)"
        case .trash: String(localized: "Trash")
        }
    }
}

/// The local network permission, as far as a Bonjour browse tells it.
enum Heimnetz {
    /// Not browsed yet.
    case unbekannt
    case erlaubt
    /// Refused (or not answered yet): no home network, only iroh, a VPN
    /// address or the bridge.
    case gesperrt
}

/// Settings of this build (Info.plist, filled from project.yml).
enum BuildConfig {
    /// The Connect server of the build (`NURVOICE_CONNECT_URL`), if any.
    static var connectURL: String? {
        AppSettings.normalizedURL(Bundle.main.object(forInfoDictionaryKey: "NurVoiceConnectURL") as? String)
    }
}

extension AppSettings {
    /// These settings with the build's Connect server as the fallback.
    func mitStandardServer() -> AppSettings {
        var s = self
        s.fallbackConnectURL = BuildConfig.connectURL
        return s
    }
}
