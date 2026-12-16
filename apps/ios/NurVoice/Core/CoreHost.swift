import Foundation
import NurVoiceKit

/// Reads and writes the app settings as a JSON file next to the core's
/// database. Not in UserDefaults: the app is woken while the phone is
/// locked (transfer events, pushes), and a preferences file under the
/// "complete" protection class would read as empty then; saving those
/// defaults back would wipe the real settings.
struct SettingsStore: Sendable {
    let url: URL

    init(url: URL) {
        self.url = url
    }

    /// The stored settings; `nil` when the file exists but cannot be read
    /// (protected or damaged), so callers do not mistake it for "no settings".
    func load() -> AppSettings? {
        guard FileManager.default.fileExists(atPath: url.path) else { return AppSettings() }
        guard let data = try? Data(contentsOf: url) else { return nil }
        return (try? JSONDecoder().decode(AppSettings.self, from: data)) ?? AppSettings()
    }

    func save(_ s: AppSettings) throws {
        let enc = JSONEncoder()
        enc.outputFormatting = [.sortedKeys, .prettyPrinted]
        try FileManager.default.createDirectory(at: url.deletingLastPathComponent(), withIntermediateDirectories: true)
        try enc.encode(s).write(to: url, options: [.atomic])
    }
}

/// Opens the Rust core with the settings and reopens it when a setting
/// changed that only `open` takes (iroh on or off, the bridge).
enum CoreHost {
    static func config(dataDir: URL, settings: AppSettings) -> CoreConfig {
        let o = settings.coreOptions
        return CoreConfig(
            dataDir: dataDir.path,
            source: "ios",
            connectUrl: o.connectURL,
            relayUrls: o.relayURLs,
            irohEnabled: o.irohEnabled,
            bridgeEnabled: o.bridgeEnabled
        )
    }

    /// `secrets`: the keychain in the app (`KeychainSecretStore`).
    static func open(dataDir: URL, settings: AppSettings, secrets: SecretStore) throws -> NurVoiceCore {
        try FileManager.default.createDirectory(at: dataDir, withIntermediateDirectories: true)
        let core = try NurVoiceCore.openWithSecrets(config: config(dataDir: dataDir, settings: settings), secrets: secrets)
        // who the cloud is comes from the build; without values there is none.
        // A key the core refuses leaves the cloud unset rather than the app unopened.
        try? core.setCloudTarget(target: CloudConfig.target)
        return core
    }

    /// The directories the app must reach while the phone is locked (the
    /// core's database and staging files for background transfers, the
    /// recording segments) get the "until first unlock" class; everything
    /// else keeps the app's default "complete" protection. New files take
    /// the class of their directory.
    static func prepareProtectedDirectories(_ dirs: [URL]) {
        for d in dirs {
            try? FileManager.default.createDirectory(at: d, withIntermediateDirectories: true)
            #if os(iOS)
            try? FileManager.default.setAttributes(
                [.protectionKey: FileProtectionType.completeUntilFirstUserAuthentication], ofItemAtPath: d.path)
            #endif
        }
    }

    /// Keeps the core's directory (database, pairings, audio, settings)
    /// out of iCloud and computer backups unless the user turned the backup
    /// on; the device tokens and the iroh key are in the keychain, which
    /// never goes to another phone. A restored copy on another phone would
    /// carry this phone's device id, and its op sequence numbers would
    /// collide with ones the swarm already has: so a restore takes a new
    /// device id (`assignNewDeviceID`).
    ///
    /// On: only the text database (`BackupPolicy`) is in the backup; audio,
    /// staging files and everything else stay out. The mark is per file, so
    /// the app applies this again whenever files may have been replaced (a
    /// start, a return to the foreground, a change of the setting).
    static func applyBackupPolicy(_ dir: URL, databaseInBackup: Bool) {
        #if os(iOS)
        func mark(_ url: URL, excluded: Bool) {
            var u = url
            var values = URLResourceValues()
            values.isExcludedFromBackup = excluded
            try? u.setResourceValues(values)
        }
        guard databaseInBackup else {
            mark(dir, excluded: true)
            return
        }
        mark(dir, excluded: false)
        let items = (try? FileManager.default.contentsOfDirectory(at: dir, includingPropertiesForKeys: nil)) ?? []
        for item in items {
            mark(item, excluded: !BackupPolicy.isDatabaseFile(item.lastPathComponent))
        }
        #endif
    }

    /// Keeps a folder (the group container's recordings, inbox, state) out
    /// of every backup.
    static func excludeFromBackup(_ dir: URL) {
        #if os(iOS)
        var url = dir
        var values = URLResourceValues()
        values.isExcludedFromBackup = true
        try? url.setResourceValues(values)
        #endif
    }

    /// The call after a restore: this archive is a copy that another phone
    /// may still be extending under the same device id, so it must stamp
    /// with a new one. `true` once it did.
    ///
    /// The core has no function for it yet: the replica rotates its id only
    /// when a peer shows it a divergence (`Replica::notice_peer_view`,
    /// private). Needed: `Replica::rotate_device()` (new `DeviceId`, the old
    /// one kept as `retired` with `checked: 0` when it had ops, as
    /// `notice_peer_view` does) and an exported
    /// `NurVoiceCore::rotate_device_id() -> String`. Until then this
    /// returns `false` and the next start asks again.
    static func assignNewDeviceID(_ core: NurVoiceCore) -> Bool {
        false
    }

    /// Whether a settings change needs a new core (the rest is set live).
    static func needsReopen(from old: AppSettings, to new: AppSettings) -> Bool {
        let a = old.coreOptions
        let b = new.coreOptions
        return a.irohEnabled != b.irohEnabled || a.bridgeEnabled != b.bridgeEnabled
    }

    /// Applies what the open core can change live.
    static func applyLive(_ settings: AppSettings, to core: NurVoiceCore) throws {
        let o = settings.coreOptions
        core.setConnectUrl(url: o.connectURL)
        try core.setRelayUrls(urls: o.relayURLs)
    }
}
