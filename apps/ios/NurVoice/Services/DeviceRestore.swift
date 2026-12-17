import Foundation
import NurVoiceKit
import UIKit

/// The device backup switch and the check for a restored archive.
///
/// The switch lives in `UserDefaults`, not in the app's settings file: the
/// file is outside the backup, so a restored phone would not know the switch
/// was on, and the preferences are part of every backup, encrypted or not.
/// The marker is a keychain item that never leaves this phone (this-device-
/// only): it is missing on a phone that got the archive from a backup.
///
/// Both are unreadable while the phone has not been unlocked since boot
/// (the app runs for pushes and transfers then); in that case nothing is
/// decided, applied or written.
@MainActor
enum DeviceRestore {
    /// The key of the switch, for `@AppStorage` in the settings page.
    static let switchKey = "geraetebackup"
    private static let markerKey = "archive-marker"
    private static let marker = KeychainSecretStore(service: (Bundle.main.bundleIdentifier ?? "nurvoice") + ".device")

    /// The user's choice, `nil` while preferences cannot be read.
    static var backupOn: Bool? {
        guard UIApplication.shared.isProtectedDataAvailable else { return nil }
        return UserDefaults.standard.bool(forKey: switchKey)
    }

    enum Verdict { case restored, fine, unknown }

    /// Before the core opens: is this archive a restored copy?
    static func check(dataDir: URL) -> Verdict {
        guard let was = backupOn, let present = try? marker.get(key: markerKey) != nil else { return .unknown }
        let db = FileManager.default.fileExists(atPath: dataDir.appendingPathComponent(BackupPolicy.databaseName).path)
        return RestoreCheck.isRestored(databaseExists: db, markerPresent: present, backupWasOn: was) ? .restored : .fine
    }

    /// The archive is this phone's own again (or always was): from now on a
    /// missing marker means a restore.
    static func settle() {
        try? marker.set(key: markerKey, value: Data("1".utf8))
    }
}
