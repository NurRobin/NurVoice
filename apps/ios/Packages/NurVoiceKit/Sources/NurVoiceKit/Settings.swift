import Foundation

/// Which iroh relay the app uses when a node can only be reached that way.
public enum RelayChoice: String, Codable, Sendable, CaseIterable, Identifiable {
    /// The NurVoice Connect relay (the Connect URL), n0's public relays as fallback.
    case connect
    /// A relay the user runs; n0's relays as fallback.
    case custom
    /// Only n0's public relays.
    case n0
    /// No relay and no iroh: home network and entered URLs only.
    case off

    public var id: String { rawValue }

    public var title: String {
        switch self {
        case .connect: "NurVoice Connect"
        case .custom: tr("Own relay")
        case .n0: tr("Public n0 relays")
        case .off: tr("None (home network and URL only)")
        }
    }
}

/// What the core is opened with, derived from the settings.
public struct CoreOptions: Equatable, Sendable {
    public var connectURL: String?
    public var relayURLs: [String]
    public var irohEnabled: Bool
    public var bridgeEnabled: Bool
}

/// The app's settings, stored as `settings.json` in the core's directory
/// (the app's own container; the extensions do not read them). The push
/// handle and its token are kept in the keychain instead, see `PushSecrets`.
public struct AppSettings: Codable, Sendable, Equatable {
    /// Base URL of a NurVoice Connect server the user entered; `nil` uses
    /// `fallbackConnectURL`.
    public var connectURL: String?
    /// The Connect server used while none is entered: the paired PC's (its
    /// ticket names it), else the build's default (`NURVOICE_CONNECT_URL`).
    /// Set by the app on every start; not stored.
    public var fallbackConnectURL: String?
    /// Use Connect for push wake-ups (the node sends "wake handle X").
    public var pushViaConnect: Bool
    public var relay: RelayChoice
    /// Relay URL for `.custom`.
    public var customRelayURL: String?
    /// Upload over the Connect bridge when no direct way works (sealed for
    /// the PC like everything else). On unless turned off; it only works
    /// for a PC whose ticket carries a bridge key.
    public var bridgeEnabled: Bool
    /// Ask Face ID / the passcode when the app comes to the front.
    public var appLock: Bool
    /// Make an on-device preview transcript right after recording.
    public var previewTranscript: Bool
    /// Language of the preview and the node's transcription.
    public var language: String
    /// Days a transcribed recording keeps its audio on the phone.
    public var keepAudioDays: UInt32
    /// Haptic feedback of keys, switches and recording (the desktop's sounds).
    public var haptics: Bool
    /// 12 or 24 hours for clock times; `.automatic` follows the system.
    public var clock: ClockStyle
    /// The push handle from Connect, and the token it was issued for. Not
    /// written to the settings file (it wakes this phone and removes its
    /// registration); read from an older file once and moved to the keychain.
    public var pushHandle: String?
    public var pushToken: String?
    public var pushGateway: String?

    /// A handle is a bearer credential. Never send it to a different gateway.
    public var currentPushHandle: String? {
        guard let pushGateway, pushGateway == effectiveConnectURL else { return nil }
        return pushHandle
    }

    enum CodingKeys: String, CodingKey {
        case connectURL, pushViaConnect, relay, customRelayURL
        // a new key: the old `bridgeEnabled` was `false` in every stored file
        // because that was the default, not because anyone turned it off
        case bridgeEnabled = "bridge"
        case appLock, previewTranscript, language, keepAudioDays, haptics, clock, pushHandle, pushToken
    }

    public init() {
        connectURL = nil
        fallbackConnectURL = nil
        pushViaConnect = true
        relay = .connect
        customRelayURL = nil
        bridgeEnabled = true
        appLock = false
        previewTranscript = true
        language = "de"
        keepAudioDays = 30
        haptics = true
        clock = .automatic
        pushHandle = nil
        pushToken = nil
    }

    public init(from decoder: Decoder) throws {
        // Every field optional, so older stored settings keep working.
        let c = try decoder.container(keyedBy: CodingKeys.self)
        let d = AppSettings()
        connectURL = try c.decodeIfPresent(String.self, forKey: .connectURL)
        fallbackConnectURL = nil
        pushViaConnect = try c.decodeIfPresent(Bool.self, forKey: .pushViaConnect) ?? d.pushViaConnect
        relay = (try? c.decodeIfPresent(RelayChoice.self, forKey: .relay)) ?? d.relay
        customRelayURL = try c.decodeIfPresent(String.self, forKey: .customRelayURL)
        bridgeEnabled = try c.decodeIfPresent(Bool.self, forKey: .bridgeEnabled) ?? d.bridgeEnabled
        appLock = try c.decodeIfPresent(Bool.self, forKey: .appLock) ?? d.appLock
        previewTranscript = try c.decodeIfPresent(Bool.self, forKey: .previewTranscript) ?? d.previewTranscript
        language = try c.decodeIfPresent(String.self, forKey: .language) ?? d.language
        keepAudioDays = try c.decodeIfPresent(UInt32.self, forKey: .keepAudioDays) ?? d.keepAudioDays
        haptics = try c.decodeIfPresent(Bool.self, forKey: .haptics) ?? d.haptics
        clock = (try? c.decodeIfPresent(ClockStyle.self, forKey: .clock)) ?? d.clock
        pushHandle = try c.decodeIfPresent(String.self, forKey: .pushHandle)
        pushToken = try c.decodeIfPresent(String.self, forKey: .pushToken)
    }

    public func encode(to encoder: Encoder) throws {
        var c = encoder.container(keyedBy: CodingKeys.self)
        try c.encodeIfPresent(connectURL, forKey: .connectURL)
        try c.encode(pushViaConnect, forKey: .pushViaConnect)
        try c.encode(relay, forKey: .relay)
        try c.encodeIfPresent(customRelayURL, forKey: .customRelayURL)
        try c.encode(bridgeEnabled, forKey: .bridgeEnabled)
        try c.encode(appLock, forKey: .appLock)
        try c.encode(previewTranscript, forKey: .previewTranscript)
        try c.encode(language, forKey: .language)
        try c.encode(keepAudioDays, forKey: .keepAudioDays)
        try c.encode(haptics, forKey: .haptics)
        try c.encode(clock, forKey: .clock)
        // pushHandle and pushToken: keychain only
    }

    /// A usable `https://` URL, trimmed, without trailing slash. A debug
    /// build also takes `http://` (a gateway on the developer's machine).
    public static func normalizedURL(_ raw: String?) -> String? {
        normalizedURL(raw, allowPlainHTTP: plainHTTPAllowed)
    }

    static func normalizedURL(_ raw: String?, allowPlainHTTP: Bool) -> String? {
        guard var s = raw?.trimmingCharacters(in: .whitespacesAndNewlines), !s.isEmpty else { return nil }
        while s.hasSuffix("/") { s.removeLast() }
        guard let u = URL(string: s), let scheme = u.scheme?.lowercased(),
              scheme == "https" || (allowPlainHTTP && scheme == "http"), u.host != nil else { return nil }
        return s
    }

    static var plainHTTPAllowed: Bool {
        #if DEBUG
        true
        #else
        false
        #endif
    }

    /// The Connect server in use: the one entered, else the fallback.
    public var effectiveConnectURL: String? {
        Self.normalizedURL(connectURL) ?? Self.normalizedURL(fallbackConnectURL)
    }

    /// Push wake-ups through Connect actually work (switched on and a server known).
    public var pushActive: Bool { pushViaConnect && effectiveConnectURL != nil }

    /// The bridge actually works (switched on and a server known).
    public var bridgeActive: Bool { bridgeEnabled && effectiveConnectURL != nil }

    /// The core options these settings stand for.
    public var coreOptions: CoreOptions {
        let connect = effectiveConnectURL
        var relays: [String] = []
        var iroh = true
        switch relay {
        case .connect:
            // The Connect server runs the relay on the same host. Without a
            // Connect URL this falls back to n0's relays (empty list).
            if let c = connect { relays = [c] }
        case .custom:
            if let r = Self.normalizedURL(customRelayURL) { relays = [r] }
        case .n0:
            relays = []
        case .off:
            iroh = false
        }
        return CoreOptions(
            connectURL: connect,
            relayURLs: relays,
            irohEnabled: iroh,
            bridgeEnabled: bridgeEnabled && connect != nil
        )
    }
}

/// Cheap check of a scanned or pasted text before it goes to the core:
/// `NV1…` or `nurvoice://pair/NV1…`, any case, spaces and dashes allowed.
public enum PairingCode {
    public static func looksLikeTicket(_ raw: String) -> Bool {
        let s = raw.filter { !$0.isWhitespace && $0 != "-" }.uppercased()
        let body: Substring
        if s.hasPrefix("NURVOICE://PAIR/") {
            body = s.dropFirst("NURVOICE://PAIR/".count)
        } else {
            body = Substring(s)
        }
        guard body.hasPrefix("NV1"), body.count > 3 + 16 else { return false }
        return body.dropFirst(3).allSatisfy { alphabet.contains($0) }
    }

    private static let alphabet = Array("ABCDEFGHIJKLMNOPQRSTUVWXYZ234567")

    /// Whether the ticket carries a ready device token (tag 4, not empty)
    /// instead of a one-time code. Such a ticket pairs without the PC
    /// taking part, so one that arrives as a link from outside is turned
    /// down. Only this one question is answered here; the core parses and
    /// checks the ticket. Unreadable input counts as "no token": the core
    /// refuses it anyway.
    public static func carriesToken(_ raw: String) -> Bool {
        let s = raw.filter { !$0.isWhitespace && $0 != "-" }.uppercased()
        let body = s.hasPrefix("NURVOICE://PAIR/") ? s.dropFirst("NURVOICE://PAIR/".count) : Substring(s)
        guard body.hasPrefix("NV1"), let bytes = base32(body.dropFirst(3)), bytes.count >= 4 else { return false }
        // fields `tag, LEB128 length, bytes`, then a CRC-32
        let end = bytes.count - 4
        var i = 0
        while i < end {
            let tag = bytes[i]
            i += 1
            var len = 0
            var shift = 0
            var done = false
            while i < end, shift < 28 {
                let b = bytes[i]
                i += 1
                len |= Int(b & 0x7f) << shift
                shift += 7
                if b & 0x80 == 0 {
                    done = true
                    break
                }
            }
            guard done, len <= end - i else { return false }
            if tag == 4, len > 0 { return true }
            i += len
        }
        return false
    }

    /// RFC 4648 base32 without padding.
    private static func base32(_ text: Substring) -> [UInt8]? {
        var out: [UInt8] = []
        out.reserveCapacity(text.count * 5 / 8)
        var acc: UInt32 = 0
        var bits = 0
        for ch in text {
            guard let v = alphabet.firstIndex(of: ch) else { return nil }
            acc = (acc << 5 | UInt32(v)) & 0xfff
            bits += 5
            if bits >= 8 {
                bits -= 8
                out.append(UInt8(truncatingIfNeeded: acc >> UInt32(bits)))
            }
        }
        return out
    }
}

/// Certificate fingerprints as 64 lower-case hex digits.
public enum Fingerprint {
    public static func normalize(_ s: String) -> String? {
        let hex = s.lowercased().filter { $0 != ":" && !$0.isWhitespace }
        guard hex.count == 64, hex.allSatisfy(\.isHexDigit) else { return nil }
        return hex
    }

    /// Compares without stopping at the first difference.
    public static func matches(_ a: String, _ b: String) -> Bool {
        guard let x = normalize(a), let y = normalize(b) else { return false }
        var diff: UInt8 = 0
        for (p, q) in zip(x.utf8, y.utf8) { diff |= p ^ q }
        return diff == 0
    }

    /// The short form shown next to a node (first 8 digits, as Bonjour's `fp`).
    public static func short(_ s: String) -> String {
        String((normalize(s) ?? s).prefix(8))
    }
}
