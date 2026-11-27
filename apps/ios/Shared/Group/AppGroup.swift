import Foundation
import NurVoiceKit
import Security

/// Places shared by the app and its extensions. The group id comes from the
/// `NurVoiceAppGroup` Info.plist key, which project.yml fills from the
/// `NURVOICE_APP_GROUP` build setting, so no target hard-codes it.
enum AppGroup {
    static var identifier: String {
        Bundle.main.object(forInfoDictionaryKey: "NurVoiceAppGroup") as? String ?? "group.org.nurvoice"
    }

    /// The group container; falls back to the app's own Application
    /// Support when the entitlement is missing (a build without signing).
    static var container: URL {
        if let url = FileManager.default.containerURL(forSecurityApplicationGroupIdentifier: identifier) {
            return url
        }
        return FileManager.default.urls(for: .applicationSupportDirectory, in: .userDomainMask)[0]
    }

    /// The core's database, audio and staging files. In the app's own
    /// container, not the group's: no extension reads them, and a suspended
    /// app that holds a SQLite lock in a shared container is killed
    /// (0xdead10cc) instead of suspended.
    static var coreDirectory: URL {
        FileManager.default.urls(for: .applicationSupportDirectory, in: .userDomainMask)[0]
            .appendingPathComponent("NurVoice", isDirectory: true)
    }

    /// Where earlier builds kept the core's files.
    private static var legacyCoreDirectory: URL? {
        FileManager.default.containerURL(forSecurityApplicationGroupIdentifier: identifier)?
            .appendingPathComponent("Library/Application Support/NurVoice", isDirectory: true)
    }

    /// Moves the core's files from the group container into the app's own
    /// once (app only, before the core opens).
    static func migrateCoreDirectory() {
        let fm = FileManager.default
        guard let old = legacyCoreDirectory, fm.fileExists(atPath: old.path),
              old.standardizedFileURL != coreDirectory.standardizedFileURL else { return }
        let new = coreDirectory
        try? fm.createDirectory(at: new, withIntermediateDirectories: true)
        guard let items = try? fm.contentsOfDirectory(at: old, includingPropertiesForKeys: nil) else { return }
        for item in items {
            let to = new.appendingPathComponent(item.lastPathComponent)
            if fm.fileExists(atPath: to.path) { continue }
            // another container: a move may have to copy
            if (try? fm.moveItem(at: item, to: to)) == nil, (try? fm.copyItem(at: item, to: to)) != nil {
                try? fm.removeItem(at: item)
            }
        }
        if (try? fm.contentsOfDirectory(atPath: old.path))?.isEmpty == true {
            try? fm.removeItem(at: old)
        }
    }

    /// A random key the app keeps in the group container and the widgets
    /// put into their `nurvoice://record` links: a link with it comes from
    /// a widget, one without it (a web page, another app) only opens the
    /// app. `create`: the app makes it at its first start.
    static func widgetKey(create: Bool) -> String? {
        let url = stateDirectory.appendingPathComponent("widget-key")
        if let k = try? String(contentsOf: url, encoding: .utf8), k.count >= 32 { return k }
        guard create else { return nil }
        var bytes = [UInt8](repeating: 0, count: 24)
        guard SecRandomCopyBytes(kSecRandomDefault, bytes.count, &bytes) == errSecSuccess else { return nil }
        let k = bytes.map { String(format: "%02x", $0) }.joined()
        try? FileManager.default.createDirectory(at: stateDirectory, withIntermediateDirectories: true)
        guard (try? k.write(to: url, atomically: true, encoding: .utf8)) != nil else { return nil }
        return k
    }

    /// The record link of a widget.
    static func recordURL(kind: String) -> URL {
        var c = URLComponents(string: "nurvoice://record")!
        c.queryItems = [URLQueryItem(name: "kind", value: kind)]
        if let k = widgetKey(create: false) { c.queryItems?.append(URLQueryItem(name: "key", value: k)) }
        return c.url!
    }

    /// Recordings in progress (segments and journals).
    static var recordingsDirectory: URL {
        container.appendingPathComponent("Library/Application Support/Recording", isDirectory: true)
    }

    /// Files the share extension and the watch hand over to the app.
    static var inboxDirectory: URL {
        container.appendingPathComponent("Library/Application Support/Inbox", isDirectory: true)
    }

    /// Small state files the app writes for its extensions (widgets,
    /// controls, notification service): recorder status, notice index.
    static var stateDirectory: URL {
        container.appendingPathComponent("Library/Application Support/State", isDirectory: true)
    }

    static var recorderStatusURL: URL {
        stateDirectory.appendingPathComponent(RecorderStatus.fileName)
    }

    static var noticeIndexURL: URL {
        stateDirectory.appendingPathComponent(NoticeIndex.fileName)
    }
}
