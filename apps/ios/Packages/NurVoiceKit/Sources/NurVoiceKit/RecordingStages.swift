import Foundation

public enum RecordingFailureOrigin: Equatable, Sendable {
    case transport
    case nodeJob
}

/// The evidence for a single track, independent of the transport's queue type.
public struct RecordingStageTrack: Equatable, Sendable {
    public var trackID: String?
    public var attemptID: Int64
    public var stage: StageKey
    public var size: UInt64
    /// Bytes reported by a running transfer; nil means its progress is unknown.
    public var sent: UInt64?
    /// A mailbox acknowledgement alone is not confirmation from the PC.
    public var pcConfirmed: Bool
    public var mailboxDelivered: Bool
    public var failureOrigin: RecordingFailureOrigin?

    public init(trackID: String? = nil, attemptID: Int64 = 0, stage: StageKey, size: UInt64, sent: UInt64? = nil,
                pcConfirmed: Bool = false, mailboxDelivered: Bool = false,
                failureOrigin: RecordingFailureOrigin? = nil) {
        self.trackID = trackID
        self.attemptID = attemptID
        self.stage = stage
        self.size = size
        self.sent = sent
        self.pcConfirmed = pcConfirmed
        self.mailboxDelivered = mailboxDelivered
        self.failureOrigin = failureOrigin
    }
}

public enum RecordingStageLight: Equatable, Sendable {
    case off
    case active
    case progress(Double)
    case done
    case error
}

public struct RecordingStages: Equatable, Sendable {
    public var microphone: RecordingStageLight
    public var phone: RecordingStageLight
    public var cloud: RecordingStageLight
    public var pc: RecordingStageLight
    public var uploadProgress: Double?
    /// A track really is uploading but reports no bytes: the way to the PC is open, how far it got is
    /// unknown. False for a mailbox delivery (nothing moves any more), a failure, and a known percentage.
    public var uploadIndeterminate: Bool

    public init(journal: RecordingJournal.State?, hasRecording: Bool, previewRunning: Bool,
                previewFinished: Bool, tracks attempts: [RecordingStageTrack], expectedTracks: Set<String>? = nil,
                recordingError: Bool = false, previewError: Bool = false) {
        var latest: [String: RecordingStageTrack] = [:]
        var unidentified: [RecordingStageTrack] = []
        for attempt in attempts {
            guard let id = attempt.trackID else { unidentified.append(attempt); continue }
            guard expectedTracks == nil || expectedTracks!.contains(id) else { continue }
            if latest[id] == nil || attempt.attemptID > latest[id]!.attemptID { latest[id] = attempt }
        }
        let tracks = Array(latest.values) + (expectedTracks == nil ? unidentified : [])
        let completeTracks = expectedTracks.map { !$0.isEmpty && $0 == Set(latest.keys) }
            ?? !tracks.isEmpty
        let allDone = completeTracks && tracks.allSatisfy { $0.stage == .transcribed || $0.stage == .summarized }
        let isRecording = journal == .recording
        microphone = recordingError ? .error : isRecording ? .active : hasRecording ? .done : .off
        phone = previewRunning ? .active : allDone ? .done : previewError ? .error : previewFinished ? .done : .off
        uploadProgress = nil
        uploadIndeterminate = false
        if allDone {
            cloud = .done
            pc = tracks.allSatisfy(\.pcConfirmed) ? .done : .off
        } else {
            let uploading = tracks.filter { $0.stage == .uploading }
            let unsent = tracks.contains { $0.stage == .recorded }
            let mailbox = tracks.contains { $0.mailboxDelivered && !$0.pcConfirmed }
            let pcFailed = tracks.contains { $0.stage == .failed && $0.pcConfirmed && $0.failureOrigin == .nodeJob }
            let cloudFailed = tracks.contains {
                ($0.stage == .failed || $0.stage == .cancelled) && $0.failureOrigin != .nodeJob
            }
            if cloudFailed, !uploading.isEmpty,
               uploading.allSatisfy({ $0.size > 0 && $0.sent != nil }) {
                let size = uploading.reduce(0.0) { $0 + Double($1.size) }
                let sent = uploading.reduce(0.0) { $0 + Double(min($1.sent!, $1.size)) }
                uploadProgress = sent / size
            }
            if cloudFailed {
                cloud = .error
            } else if !uploading.isEmpty {
                let known = completeTracks && tracks.allSatisfy { track in
                    track.size > 0 && (track.stage != .uploading || track.sent != nil)
                }
                if known {
                    let total = tracks.reduce(0.0) { $0 + Double($1.size) }
                    let sent = tracks.reduce(0.0) { sum, track in
                        let bytes: UInt64
                        switch track.stage {
                        case .uploading: bytes = min(track.sent ?? 0, track.size)
                        case .recorded: bytes = 0
                        default: bytes = track.size
                        }
                        return sum + Double(bytes)
                    }
                    let value = min(1, max(0, sent / total))
                    uploadProgress = value
                    cloud = .progress(value)
                } else {
                    cloud = .active
                    uploadIndeterminate = true
                }
            } else if mailbox {
                cloud = .active
            } else if completeTracks && !unsent {
                cloud = .done
            } else {
                cloud = .off
            }
            if pcFailed {
                pc = .error
            } else if tracks.contains(where: { $0.pcConfirmed && ($0.stage == .waiting || $0.stage == .transcribing) }) {
                pc = .active
            } else if completeTracks && tracks.allSatisfy({ $0.stage == .transcribed || $0.stage == .summarized }) {
                pc = .done
            } else {
                pc = .off
            }
        }
    }
}
