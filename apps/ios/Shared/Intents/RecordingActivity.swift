import ActivityKit
import Foundation

/// The Live Activity of one recording. It starts with the recording and
/// stays through upload and transcription until the transcript is there.
struct RecordingActivityAttributes: ActivityAttributes {
    /// Everything optional except `state`: each state carries only what it
    /// shows.
    struct ContentState: Codable, Hashable {
        /// `recording`, `interrupted`, `uploading`, or a job state the node
        /// sends: `queued`, `running`, `done`, `failed`, `cancelled`.
        var state: String
        /// Place in the node's queue (0: next).
        var position: Int?
        /// Start of the running clock while recording; it is shifted by the
        /// pause of an interruption so the clock shows recorded time.
        var since: Date?
        /// Recorded time when the clock stands still (interrupted).
        var recordedMs: UInt64?
        var markers: Int?

        static func recording(since: Date, markers: Int) -> Self {
            Self(state: "recording", since: since, markers: markers)
        }
    }

    /// `memo`, `note`, `meeting`, or ``radioKind`` for the radio microphone.
    var kind: String

    static let radioKind = "radio"
    /// The journal (local recording) id.
    var journal: String
}

extension RecordingActivityAttributes.ContentState {
    var isRecording: Bool { state == "recording" || state == "interrupted" || state == "streaming" }
}
