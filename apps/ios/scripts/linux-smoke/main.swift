// Runs the app's core glue (CoreHost, CoreMapping) against the real Rust
// core on Linux: the generated bindings, linked to the host build of
// nurvoice-mobile. Started by scripts/check-linux.sh; exits non-zero on the
// first failed check.
import Foundation
import NurVoiceKit

var failures = 0
@MainActor func check(_ ok: Bool, _ what: String, line: Int = #line) {
    if ok {
        print("ok   \(what)")
    } else {
        print("FAIL \(what) (line \(line))")
        failures += 1
    }
}

let dir = FileManager.default.temporaryDirectory.appendingPathComponent("nv-smoke-\(UUID().uuidString)")
defer { try? FileManager.default.removeItem(at: dir) }

/// The keychain's stand-in: the core's secrets in memory.
final class MemorySecrets: SecretStore, @unchecked Sendable {
    var items: [String: Data] = [:]
    func get(key: String) throws -> Data? { items[key] }
    func set(key: String, value: Data) throws { items[key] = value }
    func delete(key: String) throws { items[key] = nil }
}

/// A keychain before the first unlock.
final class LockedSecrets: SecretStore, @unchecked Sendable {
    func get(key: String) throws -> Data? { throw SecretError.Unavailable(message: "locked") }
    func set(key: String, value: Data) throws { throw SecretError.Unavailable(message: "locked") }
    func delete(key: String) throws { throw SecretError.Unavailable(message: "locked") }
}

var settings = AppSettings()
settings.relay = .off
let coreDir = dir.appendingPathComponent("core")
// an iroh key file of an earlier version moves into the secret store
try FileManager.default.createDirectory(at: coreDir, withIntermediateDirectories: true)
let keyFile = coreDir.appendingPathComponent("iroh.key")
try Data(repeating: 9, count: 32).write(to: keyFile)
do {
    _ = try CoreHost.open(dataDir: coreDir, settings: settings, secrets: LockedSecrets())
    check(false, "a locked keychain stops the move")
} catch let e as MobileError {
    if case .Secrets = e { check(true, "a locked keychain stops the move: \(e.userMessage)") } else {
        check(false, "a locked keychain stops the move: \(e)")
    }
}
let secrets = MemorySecrets()
let core = try CoreHost.open(dataDir: coreDir, settings: settings, secrets: secrets)
check(secrets.items["iroh-secret-key"] == Data(repeating: 9, count: 32), "iroh key in the secret store")
check(!FileManager.default.fileExists(atPath: keyFile.path), "iroh key file gone")
check(UUID(uuidString: core.deviceId()) != nil, "device id is a UUID")
let quiet = SyncReport(rounds: 1, sentOps: 0, receivedOps: 0, changedRecordings: 0, blobsUploaded: 0,
                       blobsUnavailable: 0, conflicts: 0, rejected: 0, conflicting: 0, clockSkewed: 0, unconfirmedStubs: 0)
check(quiet.troubleText == nil, "a clean sync shows no trouble")
var skewed = quiet
skewed.clockSkewed = 2
check(skewed.troubleText?.contains("2 with a time") == true, "skewed ops are shown")

// a recording as RecordingController hands it over: two pieces after a call
let started = nowMs() - 200_000
let rec = try core.createRecording(kind: RecordingKind(.note), startedMs: started, durationMs: 174_000, source: "ios")
for (i, offset) in [(0, Int64(0)), (1, Int64(164_000))] {
    let f = dir.appendingPathComponent("piece-\(i).m4a")
    try Data((0..<4096).map { UInt8(($0 * (i + 3)) & 0xff) }).write(to: f)
    let added = try core.addAudio(recording: rec, path: f.path, mime: "audio/mp4", role: .mic, offsetMs: offset)
    check(added.hash.count == 64, "piece \(i) stored by hash")
    check(!FileManager.default.fileExists(atPath: f.path), "piece \(i) moved into the core")
}
let marker = try core.addMarker(recording: rec, atMs: 39_000, label: "wichtig")
check(!marker.isEmpty, "marker stored")

let words = [
    TimedWord(startMs: 0, endMs: 400, text: "Angebot"),
    TimedWord(startMs: 400, endMs: 900, text: " schicken."),
    TimedWord(startMs: 1_000, endMs: 1_600, text: " Müller anrufen."),
]
let lines = SentenceBuilder.lines(from: words)
_ = try core.addPreviewTranscript(recording: rec, text: lines.map(\.text).joined(separator: " "),
                                  segments: lines.map(\.segment), language: "de")
try core.setTitle(recording: rec, title: "Planung")

let detail = try core.recording(id: rec)
check(detail?.tracks.count == 2, "two tracks")
check(detail?.tracks.map(\.offsetMs) == [0, 164_000] || detail?.tracks.map(\.offsetMs) == [164_000, 0], "offsets kept")
check(detail?.transcript?.preview == true, "preview transcript shown")
check(detail?.transcript?.lines.count == 2, "preview has sentence lines")
check(detail?.markers.first?.label == "wichtig", "marker visible")
check(detail?.summary.displayTitle == "Planung", "title")
check(detail?.summary.kind?.key == .note, "kind maps back")
check(detail?.summary.hasOnlyPreview == true, "only the preview so far")

// offline search, accents folded
let hits = try core.search(query: "mull", limit: 10, includeTrash: false)
check(hits.first?.recording.id == rec, "search finds the preview text")
check(Snippet(marked: hits.first?.snippet ?? "").runs.contains { $0.hit }, "snippet has a hit")

// the queue: without a pairing every item waits for one
let items = try core.enqueueTranscription(recording: rec, urgent: false, language: "de")
check(items.count == 2, "one job per piece")
let cond = NetworkConditions(network: .wifi, expensive: false, constrained: false, lowPower: false)
let evaluated = try core.evaluateQueue(conditions: cond)
check(evaluated.allSatisfy { $0.blocked?.key == .notPaired }, "blocked: not paired")
check(evaluated.first.map { $0.stage.key == .recorded } == true, "stage recorded")
check(try core.nextTransfers(conditions: cond, inFlight: [], limit: 4).isEmpty, "nothing to transfer unpaired")

// inbox and trash
check(try core.recordings(filter: ListFilter(inboxOnly: true, project: nil, tag: nil, kind: nil, trash: false, limit: 50, offset: 0)).count == 1, "in the inbox")
try core.setProject(recording: rec, project: "Kunde A")
check(try core.recordings(filter: ListFilter(inboxOnly: true, project: nil, tag: nil, kind: nil, trash: false, limit: 50, offset: 0)).isEmpty, "sorted out of the inbox")
check(try core.projects() == ["Kunde A"], "project listed")
try core.deleteRecording(recording: rec)
check(try core.recordings(filter: ListFilter(inboxOnly: false, project: nil, tag: nil, kind: nil, trash: true, limit: 50, offset: 0)).count == 1, "in the trash")
try core.restoreRecording(recording: rec)

let storage = try core.storageOverview()
check(storage.audioFiles == 2 && storage.onlyHereBytes == 8192, "storage overview: audio only here")
check(try core.freeSpace(policy: RetentionPolicy(keepDays: 0, targetBytes: 0)).files == 0, "nothing freed before the node has it")

// pairing errors reach the user as text
do {
    _ = try previewPairing(code: "NV1AAAA")
    check(false, "bad code rejected")
} catch {
    check(!userMessage(error).isEmpty, "bad code rejected: \(userMessage(error))")
}

// the share extension's inbox: a WhatsApp voice message with its JSON
let inbox = dir.appendingPathComponent("inbox")
try FileManager.default.createDirectory(at: inbox, withIntermediateDirectories: true)
try Data(repeating: 7, count: 2048).write(to: inbox.appendingPathComponent("a.opus"))
try JSONEncoder().encode(InboxEntry(file: "a.opus", mime: MediaType.mime(forExtension: "opus")!, title: "Sprachnachricht",
                                    durationMs: 12_000, startedMs: started, source: "share"))
    .write(to: inbox.appendingPathComponent("a.json"))
// a file still being copied (no JSON yet) stays
try Data(repeating: 1, count: 10).write(to: inbox.appendingPathComponent("b.m4a"))
let imported = ShareInbox.drain(into: core, directory: inbox)
check(imported.count == 1, "shared file imported")
check(try core.recording(id: imported[0])?.summary.title == "Sprachnachricht", "shared title kept")
check(try core.recording(id: imported[0])?.summary.kind?.key == .memo, "voice message is a memo")
// a recording from the watch: kind and markers travel with it
try Data("vom handgelenk".utf8).write(to: inbox.appendingPathComponent("w.m4a"))
try JSONEncoder().encode(InboxEntry(file: "w.m4a", mime: "audio/mp4", title: nil, durationMs: 90_000,
                                    startedMs: started, source: "watch", kind: "note", markers: [1_000, 2_000]))
    .write(to: inbox.appendingPathComponent("w.json"))
let fromWatch = ShareInbox.drain(into: core, directory: inbox)
check(fromWatch.count == 1, "watch file imported")
check(try core.recording(id: fromWatch[0])?.summary.kind?.key == .note, "watch kind kept")
check(try core.recording(id: fromWatch[0])?.markers.count == 2, "watch markers kept")
check(try core.recording(id: fromWatch[0])?.source == "watch", "watch source kept")
check(try core.liveDictation() == nil, "no radio microphone without a direct route")
check(try core.queue(includeFinished: false).contains { $0.recording == imported[0] }, "shared file queued")
check(try FileManager.default.contentsOfDirectory(atPath: inbox.path) == ["b.m4a"], "inbox emptied, partial file left")

// second microphone: the phone's take goes onto the PC's conversation
let box = CoreBox()
box.set(core)
let linker = SecondMicLinker(box: box, url: dir.appendingPathComponent("state/second-mic.json"))
let pcStart = started + 50_000
let pcRec = try core.createRecording(kind: .meeting, startedMs: pcStart, durationMs: 120_000, source: "nurvoiced")
let take = try core.createRecording(kind: .meeting, startedMs: pcStart + 1_500, durationMs: 110_000, source: "ios")
let takeFile = dir.appendingPathComponent("take.m4a")
try Data("handy am tisch".utf8).write(to: takeFile)
_ = try core.addAudio(recording: take, path: takeFile.path, mime: "audio/mp4", role: .mic, offsetMs: 0)
_ = try core.addMarker(recording: take, atMs: 4_000, label: "wichtig")
linker.remember(recording: take, startedMs: pcStart + 1_500, durationMs: 110_000)
check(linker.pendingCount == 1, "take waits for the PC recording")
// kept on the phone by the user, it joins nothing; shared again it does
let keptTake = try core.setRecordingShare(recording: take, shared: false).recording
linker.replace(recording: take, with: keptTake)
check(linker.link() == 0 && linker.pendingCount == 1, "a take kept on the phone is not handed to the PC")
let sharedTake = try core.setRecordingShare(recording: keptTake, shared: true).recording
linker.replace(recording: keptTake, with: sharedTake)
check(linker.link() == 1, "take linked")
check(linker.pendingCount == 0, "nothing left waiting")
let linked = try core.recording(id: pcRec)
check(linked?.tracks.count == 1 && linked?.tracks.first?.role == .phone, "phone track on the PC recording")
check(linked?.tracks.first?.offsetMs == 1_500, "offset from the two start times")
check(linked?.tracks.first?.localPath.map { FileManager.default.fileExists(atPath: $0) } == true, "audio kept")
check(linked?.markers.first?.atMs == 5_500, "marker moved by the offset")
// a take made while new content stays here has no mark of its own and joins nothing either
let ownId = try core.swarmDevices()[0].id
_ = try core.setDeviceRules(device: ownId, shareNew: false, receive: nil)
let localTake = try core.createRecording(kind: .meeting, startedMs: pcStart + 2_000, durationMs: 100_000, source: "ios")
let localFile = dir.appendingPathComponent("local-take.m4a")
try Data("bleibt am handy".utf8).write(to: localFile)
_ = try core.addAudio(recording: localTake, path: localFile.path, mime: "audio/mp4", role: .mic, offsetMs: 0)
let localShare = try core.recordingShare(recording: localTake)
check(localShare.shared == false && localShare.overrideShared == nil, "kept by the rule, without a mark")
linker.remember(recording: localTake, startedMs: pcStart + 2_000, durationMs: 100_000)
check(linker.link() == 0 && linker.pendingCount == 1, "a take the rule keeps here is not handed to the PC")
check(try core.recording(id: pcRec)?.tracks.count == 1, "the PC recording is as before")
let freedTake = try core.setRecordingShare(recording: localTake, shared: true).recording
linker.replace(recording: localTake, with: freedTake)
check(linker.link() == 1 && linker.pendingCount == 0, "released by hand it is")
_ = try core.setDeviceRules(device: ownId, shareNew: true, receive: nil)
check(try core.recording(id: sharedTake) == nil || core.recording(id: sharedTake)?.summary.deleted == true, "take purged")

// the own devices: an observer written in Swift, the rules and the share of one recording
final class SwarmWatcher: SwarmObserver, @unchecked Sendable {
    let changed = DispatchSemaphore(value: 0)
    func swarmChanged() { changed.signal() }
}
let watcher = SwarmWatcher()
core.setSwarmObserver(observer: watcher)
try core.setDeviceKind(kind: "iphone")
check(watcher.changed.wait(timeout: .now() + 5) == .success, "the observer hears of a change")
let me = try core.swarmDevices()[0]
check(me.local && me.kind == "iphone" && me.shareNew == true && me.receive == true && me.editable, "this phone shares and receives")
check(me.member.presence == .online && me.member.summary == "iPhone · records" && me.member.canChange(.shareNew),
      "the row of this phone")
check(SwarmMember.all(listed: [me], devices: try core.devices(), nodes: [], route: false).map(\.id) == [me.id],
      "a device is one row")
func failed(_ reason: String, _ block: BlockReason? = nil, _ status: UInt16? = nil) -> SwarmSyncFailure {
    SwarmSyncFailure(device: "a", name: "Atelier", reason: reason, block: block, status: status, message: "storage error: full", atMs: 0)
}
check(failed("unreachable").line == "Atelier not reachable", "a failed exchange names the device")
check(failed("failed", .tokenInvalid).line == "Atelier no longer knows this device" && failed("failed", .tokenInvalid).unpaired,
      "a removed device hears of it")
check(failed("failed", .fingerprintMismatch).line == "Atelier: Wrong certificate", "another certificate")
check(failed("failed", nil, 500).line == "Atelier answered with error 500", "an error of the PC")
check(failed("failed", nil, 200).line == "Atelier: storage error: full", "anything else in the core's words")
check(MobileError.CodeRejected(renew: true).userMessage == "Code expired, already used, or this device was removed there."
      && MobileError.CodeRejected(renew: false).userMessage == "Code expired or already used.", "a code turned down, in the app's words")
check(core.swarmSync().failures.isEmpty && core.swarmSync().lastOkMs == nil, "never synced is no failure")
let rules = try core.setDeviceRules(device: me.id, shareNew: false, receive: nil)
check(!rules.shareNew && rules.receive && rules.shareNewStatus?.effective == true, "its own rule holds at once")
let kept = try core.createRecording(kind: .memo, startedMs: 1, durationMs: 1, source: nil)
check(try core.recordingShare(recording: kept).shared == false, "a new recording stays here")
var note = NoteDraft()
note.type("vor dem Teilen", saved: "", recording: kept)
let keptAudio = dir.appendingPathComponent("kept.m4a")
try Data("bleibt hier".utf8).write(to: keptAudio)
_ = try core.addAudio(recording: kept, path: keptAudio.path, mime: "audio/mp4", role: .mic, offsetMs: 0)
let job = try core.enqueueTranscription(recording: kept, urgent: false, language: nil)[0].job
try note.save(of: kept, in: core)
let released = try core.setRecordingShare(recording: kept, shared: true)
check(try core.recording(id: released.recording)?.notes == "vor dem Teilen", "a note typed just before moves along")
check(try core.queue(includeFinished: true).first { $0.job == job }?.recording == released.recording,
      "a notice's job leads to the new id")
check(released.shared == true && released.recording != kept, "released under a new id")
check(try core.recording(id: kept) == nil && core.recording(id: released.recording) != nil, "the old id is gone")
do {
    _ = try core.setDeviceRules(device: "00000000-0000-4000-8000-000000000001", shareNew: false, receive: nil)
    check(false, "an unknown device has no rules")
} catch MobileError.NotFound {
    check(true, "an unknown device has no rules")
}
_ = try core.setDeviceRules(device: me.id, shareNew: true, receive: nil)
check(try core.revokedTransfers(inFlight: ["up:1"]).isEmpty, "nothing to cancel")
check(linked?.summary.share.recording == pcRec && linked?.summary.share.madeHere == true, "a row says where it comes from")
core.setSwarmObserver(observer: nil)

// settings file
let store = SettingsStore(url: dir.appendingPathComponent("settings.json"))
check(store.load() == AppSettings(), "no file: defaults")
var changed = AppSettings()
changed.appLock = true
try store.save(changed)
check(store.load()?.appLock == true, "settings saved")

// settings that need a new core
var withBridge = settings
withBridge.connectURL = "https://connect.example"
withBridge.bridgeEnabled = true
check(CoreHost.needsReopen(from: settings, to: withBridge), "bridge needs a reopen")
check(CoreHost.config(dataDir: dir, settings: withBridge).bridgeEnabled, "bridge in config")

print(failures == 0 ? "smoke: all checks passed" : "smoke: \(failures) failed")
exit(failures == 0 ? 0 : 1)
