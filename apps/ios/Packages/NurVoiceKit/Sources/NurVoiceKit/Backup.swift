import Foundation

/// What of the core's directory goes into a device backup when the user
/// turns that on: the text database only, never audio and never anything
/// else. SQLite's write-ahead log and shared-memory file belong to it: a
/// database copied without them can miss the last transactions.
public enum BackupPolicy {
    public static let databaseName = "nurvoice.db"

    public static func isDatabaseFile(_ name: String) -> Bool {
        name == databaseName || name == databaseName + "-wal" || name == databaseName + "-shm"
    }
}

/// Whether the phone runs a restored copy of its own archive.
///
/// The keychain marker (this-device-only, so it never comes back with a
/// backup or a restore onto another phone) is written at every start. A
/// database without it that this phone was set to back up was therefore
/// restored. The "was set to back up" half keeps an update from an app
/// version that never backed anything up from looking like a restore: its
/// database has no marker yet, and no backup could have held it.
public enum RestoreCheck {
    public static func isRestored(databaseExists: Bool, markerPresent: Bool, backupWasOn: Bool) -> Bool {
        databaseExists && !markerPresent && backupWasOn
    }
}
