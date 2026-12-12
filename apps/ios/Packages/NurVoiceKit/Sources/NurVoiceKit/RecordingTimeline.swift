import Foundation

extension RecordingStages {
    /// A timestamped observation behind the same four lights as the recorder.
    public struct Station: Decodable, Sendable {
        enum Reason: String, Decodable, Sendable {
            case recording, held, latched, conversation, stopped, saved, recovered, preview
            case previewDone = "preview_done", previewFailed = "preview_failed"
            case previewSkipped = "preview_skipped", previewCancelled = "preview_cancelled"
            case upload, uploaded, arrived, queued, waitingGPU = "waiting_gpu", loading
            case transcribing, done, failed, cancelled, retry, delivered, unknown
        }
        struct Transfer: Decodable, Sendable {
            enum Route: String, Decodable, Sendable { case lan, relay, bridge, direct, unknown }
            enum Network: String, Decodable, Sendable { case wifi, cellular, wired, other }
            let route: Route
            let network: Network
            let expensive: Bool
            let constrained: Bool

            var labels: [String] {
                var result = [route.rawValue.uppercased(), network.rawValue]
                if expensive { result.append("expensive") }
                if constrained { result.append("constrained") }
                return result
            }
        }
        let reason: Reason
        let at_ms: UInt64
        let gpu_pct: UInt8?
        let window_s: UInt32?
        let transfer: Transfer?
        let pc_clock_reliable: Bool?

        public var details: String {
            var labels = transfer?.labels ?? []
            if let gpu_pct { labels.append("\(gpu_pct) %") }
            if let window_s { labels.append("\(window_s) s") }
            return labels.joined(separator: " · ")
        }
    }

    public struct History: Sendable {
        public let events: [Station]
        public init(_ json: String?) {
            let list = try? JSONDecoder().decode([Station].self, from: Data((json ?? "[]").utf8))
            events = Array((list ?? []).suffix(64)).sorted { $0.at_ms < $1.at_ms }
        }

        /// The preview runs in parallel to the upload and to work on the PC.
        public func durationMs(at index: Int) -> UInt64? {
            guard events.indices.contains(index) else { return nil }
            let event = events[index]
            let next = events.dropFirst(index + 1).first { later in
                switch event.reason {
                case .preview: [.previewDone, .previewFailed, .previewSkipped, .previewCancelled].contains(later.reason)
                case .upload: [.uploaded, .failed, .cancelled, .retry].contains(later.reason)
                case .previewDone, .previewFailed, .previewCancelled, .previewSkipped, .delivered, .failed, .cancelled: false
                default:
                    ![.preview, .previewDone, .previewFailed, .previewSkipped, .previewCancelled].contains(later.reason)
                        && !(event.pc_clock_reliable != nil && later.reason == .uploaded)
                }
            }
            guard let next else { return nil }
            if (event.pc_clock_reliable == nil) != (next.pc_clock_reliable == nil),
               (event.pc_clock_reliable ?? next.pc_clock_reliable) != true { return nil }
            return next.at_ms - event.at_ms
        }

        /// The exact preview copied at the user's request. Relative times only.
        public var feedback: String {
            guard let start = events.first?.at_ms else { return "" }
            return events.map { item in
                ["+\(item.at_ms - start) ms", item.reason.rawValue, item.details].filter { !$0.isEmpty }.joined(separator: " · ")
            }.joined(separator: "\n")
        }
    }
}
