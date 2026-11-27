import Foundation
import NurVoiceKit

// Bridges between the generated core types and NurVoiceKit's
// platform-free mirrors. Foundation only, so scripts/check-linux.sh can
// type-check it against the bindings.

extension RecordingKind {
    init(_ key: RecordingKindKey) {
        switch key {
        case .memo: self = .memo
        case .note: self = .note
        case .meeting: self = .meeting
        }
    }

    var key: RecordingKindKey {
        switch self {
        case .memo: .memo
        case .note: .note
        case .meeting: .meeting
        }
    }
}

extension QueueStage {
    var key: StageKey {
        switch self {
        case .recorded: .recorded
        case .uploading: .uploading
        case .waiting: .waiting
        case .transcribing: .transcribing
        case .transcribed: .transcribed
        case .summarized: .summarized
        case .failed: .failed
        case .cancelled: .cancelled
        }
    }
}

extension BlockReason {
    var key: BlockKey {
        switch self {
        case .notPaired: .notPaired
        case .noNetwork: .noNetwork
        case .waitingForWifi: .waitingForWifi
        case .cellularLimit: .cellularLimit
        case .lowPowerMode: .lowPowerMode
        case .nodeOffline: .nodeOffline
        case .nodeBusy: .nodeBusy
        case .tokenInvalid: .tokenInvalid
        case .fingerprintMismatch: .fingerprintMismatch
        case .wrongNode: .wrongNode
        case .relayUnreachable: .relayUnreachable
        case .foregroundOnly: .foregroundOnly
        }
    }
}

extension TranscriptView {
    var lines: [TimedLine] {
        segments.map { TimedLine(startMs: $0.startMs, endMs: $0.endMs, text: $0.text, speaker: $0.speaker) }
    }
}

extension RecordingSummary {
    var displayTitle: String {
        if let t = title, !t.isEmpty { return t }
        if let e = excerpt, !e.isEmpty { return String(e.prefix(60)) }
        return (kind?.key ?? .memo).title
    }

    var startedAt: Date { Date(timeIntervalSince1970: Double(startedMs) / 1000) }

    /// Only the phone's own preview is there; the PC's transcript is still to come.
    var hasOnlyPreview: Bool { transcriptModel == "ios-speech" }
}

extension TimedLine {
    var segment: TimedSegment {
        TimedSegment(startMs: startMs, endMs: endMs, text: text, speaker: speaker)
    }
}

extension MobileError {
    /// The message the app shows.
    var userMessage: String {
        switch self {
        case .InvalidInput(let m): "Ungültige Eingabe: \(m)"
        case .NotFound: "Nicht gefunden."
        case .NotPaired: BlockKey.notPaired.hint
        case .Unreachable(let reason, _, _): "\(reason.key.title). \(reason.key.hint)"
        case .Network(let m): "Netzwerkfehler: \(m)"
        case .Http(let status, let m): status == 401 ? BlockKey.tokenInvalid.hint : "Der PC antwortete mit \(status): \(m)"
        case .Storage(let m): "Speicherfehler: \(m)"
        case .Crypto(let m): "Verschlüsselungsfehler: \(m)"
        case .Secrets(let m): "Der Schlüsselbund ist nicht lesbar (\(m)). Entsperre das iPhone und versuche es erneut."
        }
    }
}

extension SyncReport {
    /// What the last sync could not take in as it came, or `nil` if all went in.
    var troubleText: String? {
        var parts: [String] = []
        if rejected > 0 { parts.append("\(rejected) ungültig") }
        if conflicting > 0 { parts.append("\(conflicting) widersprüchlich") }
        if clockSkewed > 0 { parts.append("\(clockSkewed) mit Uhrzeit weit in der Zukunft") }
        if unconfirmedStubs > 0 { parts.append("\(unconfirmedStubs) gelöschte ohne Bestätigung") }
        guard !parts.isEmpty else { return nil }
        return "Nicht übernommene Änderungen: " + parts.joined(separator: ", ") + "."
    }
}

func userMessage(_ error: Error) -> String {
    if let m = error as? MobileError { return m.userMessage }
    return error.localizedDescription
}

/// Unix milliseconds, the core's time unit.
func nowMs() -> UInt64 {
    UInt64((Date().timeIntervalSince1970 * 1000).rounded())
}

extension Date {
    var unixMs: UInt64 { UInt64((timeIntervalSince1970 * 1000).rounded()) }
}
