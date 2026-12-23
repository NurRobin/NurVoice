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
        case .cloudNeedsGrant: .cloudNeedsGrant
        case .cloudWaiting: .cloudWaiting
        case .cloudRefused: .cloudRefused
        case .cloudNeedsConsent: .cloudNeedsConsent
        }
    }
}

extension WaitReason {
    var key: WaitKey {
        switch self {
        case .trialUsed: .trialUsed
        case .monthlyLimit: .monthlyLimit
        case .dailyLimit: .dailyLimit
        case .budget: .budget
        case .processorBusy: .processorBusy
        }
    }
}

extension CloudState {
    var key: CloudStateKey {
        switch self {
        case .off: .off
        case .notConfigured: .notConfigured
        case .noGrant: .noGrant
        case .needsConsent(let processor): .needsConsent(processor: processor)
        case .valid(let at, _): .valid(expiresAt: at)
        case .expiresSoon(let at, _): .expiresSoon(expiresAt: at)
        case .refused(let reason, _, let retryAt): .refused(reason.key, retryAtMs: retryAt)
        }
    }
}

extension CloudRefusal {
    var key: CloudRefusalKey {
        switch self {
        case .reattest: .reattest
        case .blocked: .blocked
        case .later: .later
        case .other: .other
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
        case .InvalidInput(let m): tr("Invalid input: %@", m)
        case .NotFound: tr("Not found.")
        case .NotPaired: BlockKey.notPaired.hint
        case .Unreachable(let reason, _, _): "\(reason.key.title). \(reason.key.hint)"
        case .Network(let m): tr("Network error: %@", m)
        case .Http(let status, let m): status == 401 ? BlockKey.tokenInvalid.hint : tr("The PC answered %lld: %@", Int(status), m)
        case .Storage(let m): tr("Storage error: %@", m)
        case .Crypto(let m): tr("Encryption error: %@", m)
        case .Forbidden: tr("Only the device itself can change that.")
        case .Unavailable: tr("Not available yet.")
        case .Secrets(let m): tr("The keychain cannot be read (%@). Unlock the iPhone and try again.", m)
        case .CodeRejected(let renew):
            renew ? tr("Code expired, already used, or this device was removed there.") : tr("Code expired or already used.")
        }
    }
}

extension SyncReport {
    /// What the last sync could not take in as it came, or `nil` if all went in.
    var troubleText: String? {
        var parts: [String] = []
        if rejected > 0 { parts.append(tr("%lld invalid", Int(rejected))) }
        if conflicting > 0 { parts.append(tr("%lld contradictory", Int(conflicting))) }
        if clockSkewed > 0 { parts.append(tr("%lld with a time far in the future", Int(clockSkewed))) }
        if unconfirmedStubs > 0 { parts.append(tr("%lld deleted without confirmation", Int(unconfirmedStubs))) }
        guard !parts.isEmpty else { return nil }
        return tr("Changes not taken in: %@.", parts.joined(separator: ", "))
    }
}

extension NoteDraft {
    mutating func save(of recording: String, in core: NurVoiceCore) throws {
        try save(of: recording) { try core.setNotes(recording: recording, notes: $0) }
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

extension DeviceInfo {
    /// The row on the devices page.
    var line: DeviceLine {
        DeviceLine(name: name, computeOnly: role == .computeOnly, paired: paired, reachable: reachable,
                   measuring: measuring, minuteSeconds: minuteS, ownership: ownership, enabled: enabled)
    }

    /// Whose it is, as the user said (a device only on the list is the user's).
    var ownership: Ownership { Ownership(own: own) }
}

extension SwarmDevice {
    var member: SwarmMember {
        SwarmMember(id: id, name: name, local: local, kind: kind, profile: profile, tasks: tasks, reachable: reachable,
                    lastSeenMs: lastSeenMs, shareNew: shareNew, receive: receive,
                    sharePending: shareNewStatus.map { !$0.effective } ?? false,
                    receivePending: receiveStatus.map { !$0.effective } ?? false, editable: editable)
    }
}

extension SwarmMember {
    /// The own devices for the page: the core's list, then own PCs the phone
    /// is paired with that are not on it (an older version keeps no list).
    static func all(listed: [SwarmDevice], devices: [DeviceInfo], nodes: [PairedNode], route: Bool) -> [SwarmMember] {
        let known = Set(listed.map(\.id))
        return listed.map(\.member) + devices.filter { $0.ownership == .mine && !known.contains($0.id) }.map { d in
            let roles = nodes.first { $0.device == d.id }?.roles ?? []
            var tasks: [String] = []
            if roles.contains(.compute) { tasks.append("compute") }
            if roles.contains(.router) { tasks.append("router") }
            if roles.contains(.collection) { tasks.append("collection") }
            return SwarmMember(id: d.id, name: d.name, tasks: tasks, reachable: d.active && route ? true : nil)
        }
    }
}

extension SwarmSyncFailure {
    /// The device has no pairing for this one any more: it was removed or
    /// unpaired there, and no further try gets through.
    var unpaired: Bool { block == .tokenInvalid }

    /// Who the exchange failed with, and why.
    var line: String {
        if unpaired { return tr("%@ no longer knows this device", name) }
        if let block { return "\(name): \(block.key.title)" }
        if reason == "unreachable" { return tr("%@ not reachable", name) }
        if let status, status >= 400 { return tr("%@ answered with error %lld", name, Int(status)) }
        return "\(name): \(message)"
    }
}

extension PairedNode {
    /// The PC only computes: no archive to sync with (shown before the
    /// pairing is confirmed).
    var computeOnly: Bool { !roles.contains(.collection) && roles.contains(.compute) }
}
