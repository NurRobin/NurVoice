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
                var result: [String] = []
                switch route {
                case .lan: result.append("LAN")
                case .relay: result.append(tr("Relay"))
                case .bridge: result.append(tr("Bridge"))
                case .direct: result.append(tr("Direct"))
                case .unknown: break
                }
                switch network {
                case .wifi: result.append(tr("Wi-Fi"))
                case .cellular: result.append(tr("Cellular"))
                case .wired: result.append(tr("Ethernet"))
                case .other: break
                }
                if expensive { result.append(tr("Metered")) }
                if constrained { result.append(tr("Low Data Mode")) }
                return result
            }
        }
        let reason: Reason
        let at_ms: UInt64
        let gpu_pct: UInt8?
        let window_s: UInt32?
        let transfer: Transfer?
        let pc_clock_reliable: Bool?

        public var date: Date { Date(timeIntervalSince1970: Double(at_ms) / 1000) }
        public var title: String {
            switch reason {
            case .recording, .held, .latched, .conversation: tr("Recording started")
            case .stopped: StageKey.recorded.title
            case .saved: tr("Saved")
            case .recovered: tr("Recovered")
            case .preview: tr("On-device preview")
            case .previewDone: tr("Preview ready")
            case .previewFailed: tr("Preview failed")
            case .previewSkipped: tr("Preview skipped")
            case .previewCancelled: tr("Preview cancelled")
            case .upload: StageKey.uploading.title
            case .uploaded: tr("Uploaded")
            case .arrived: tr("Received by PC")
            case .queued: tr("Queued")
            case .waitingGPU: tr("Waiting for GPU")
            case .loading: tr("Loading model")
            case .transcribing: StageKey.transcribing.title
            case .done: StageKey.transcribed.title
            case .failed: StageKey.failed.title
            case .cancelled: StageKey.cancelled.title
            case .retry: tr("Retry")
            case .delivered: tr("Result received")
            case .unknown: "–"
            }
        }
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
                ["+\(item.at_ms - start) ms", item.title, item.details].filter { !$0.isEmpty }.joined(separator: " · ")
            }.joined(separator: "\n")
        }
    }
}
