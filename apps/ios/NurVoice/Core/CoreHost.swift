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
        return try NurVoiceCore.openWithSecrets(config: config(dataDir: dataDir, settings: settings), secrets: secrets)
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
    /// out of iCloud and computer backups; the device tokens and the iroh
    /// key are in the keychain, which never goes to another phone. A
    /// restored copy on another phone would carry this phone's device id,
    /// and its op sequence numbers would collide with ones the swarm
    /// already has. After a restore the phone is paired anew and gets the
    /// archive back by sync.
    static func excludeFromBackup(_ dir: URL) {
        #if os(iOS)
        var url = dir
        var values = URLResourceValues()
        values.isExcludedFromBackup = true
        try? url.setResourceValues(values)
        #endif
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
