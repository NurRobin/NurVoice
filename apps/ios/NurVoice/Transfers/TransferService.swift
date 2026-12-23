import Foundation
import NurVoiceKit
import UIKit

/// Runs the core's transfer plans on a background `URLSession`.
///
/// The core decides what to send (`nextTransfers`) and reads every answer
/// (`transferFinished`); this class only moves bytes. Uploads go from the
/// body files the core wrote; result long polls are download tasks, so an
/// answer that arrives while the app is suspended lands in a file and the
/// system wakes the app for it (`handleEventsForBackgroundURLSession`).
final class TransferService: NSObject, @unchecked Sendable {
    static let sessionIdentifier = (Bundle.main.bundleIdentifier ?? "nurvoice") + ".transfers"

    private let box: CoreBox
    private let network: NetworkWatcher
    private let pins: PinBook
    private let stagingDir: URL
    private let onOutcome: @Sendable (TransferOutcome) -> Void
    private let onFailure: @Sendable (QueueItem?) -> Void
    private let onProgress: @Sendable (TransferID, UInt64, UInt64) -> Void
    /// The last percent reported per task, so a callback per packet does
    /// not reach the UI.
    private var reported: [Int: Int] = [:]

    private let lock = NSLock()
    /// Response bodies of upload tasks, by task identifier.
    private var bodies: [Int: Data] = [:]
    /// Downloaded files, moved out of the system's temporary location.
    private var downloads: [Int: URL] = [:]
    /// Uploads that end because their recording is kept on this phone.
    private var revoked = RevokedTransfers()
    /// Tasks whose server presented the wrong certificate.
    private var pinFailures: Set<Int> = []
    /// Called once the system has delivered every event of a background launch.
    private var backgroundCompletion: (() -> Void)?

    private let delegateQueue: OperationQueue = {
        let q = OperationQueue()
        q.name = "nurvoice.transfers"
        q.maxConcurrentOperationCount = 1
        return q
    }()

    private lazy var session: URLSession = {
        let c = URLSessionConfiguration.background(withIdentifier: Self.sessionIdentifier)
        c.sessionSendsLaunchEvents = true
        // The core already applied the upload rules (Wi-Fi only, cellular
        // limit, Low Power Mode); the session itself may use any network.
        c.isDiscretionary = false
        c.allowsCellularAccess = true
        c.allowsExpensiveNetworkAccess = true
        c.allowsConstrainedNetworkAccess = true
        // A long poll answers within a minute; uploads may take long.
        c.timeoutIntervalForRequest = 90
        c.timeoutIntervalForResource = 3 * 24 * 3600
        c.httpMaximumConnectionsPerHost = 2
        return URLSession(configuration: c, delegate: self, delegateQueue: delegateQueue)
    }()

    init(box: CoreBox, network: NetworkWatcher, pins: PinBook, stagingDir: URL,
         onOutcome: @escaping @Sendable (TransferOutcome) -> Void,
         onFailure: @escaping @Sendable (QueueItem?) -> Void,
         onProgress: @escaping @Sendable (TransferID, UInt64, UInt64) -> Void) {
        self.box = box
        self.network = network
        self.pins = pins
        self.stagingDir = stagingDir
        self.onOutcome = onOutcome
        self.onFailure = onFailure
        self.onProgress = onProgress
        super.init()
    }

    /// Reconnects to the session so events of tasks started before a
    /// relaunch are delivered.
    func activate() {
        _ = session
    }

    /// Stored from `application(_:handleEventsForBackgroundURLSession:completionHandler:)`.
    func setBackgroundCompletion(_ handler: @escaping () -> Void) {
        lock.lock()
        backgroundCompletion = handler
        lock.unlock()
    }

    /// Asks the core what to start and starts it. Safe to call often: tasks
    /// already running are passed in and not started twice.
    func pump(conditions: NetworkConditions, limit: UInt32 = 4) async {
        guard let core = box.core else { return }
        let inFlight = await endRevoked()
        pins.retain(only: Set(inFlight))
        // jobs that wait for a place: ask the PCs how they stand (only then)
        // and send each to the fastest of them or the cloud
        _ = try? await core.placeJobs(lan: [])
        let plans: [TransferRequest]
        do {
            plans = try core.nextTransfers(conditions: conditions, inFlight: inFlight, limit: limit)
        } catch {
            return
        }
        for plan in plans { start(plan) }
    }

    /// Cancels the uploads of recordings that are kept on this phone now;
    /// their jobs are planned anew once the session has let go of them.
    /// Answers what is still in flight.
    @discardableResult
    func endRevoked() async -> [String] {
        let tasks = await session.allTasks
        let entries = tasks.compactMap { t in
            t.taskDescription.map {
                RevokedTransfers.Entry(task: t.taskIdentifier, transfer: $0, active: t.state == .running || t.state == .suspended)
            }
        }
        let active = entries.filter(\.active).map(\.transfer)
        let named = (try? box.core?.revokedTransfers(inFlight: active)) ?? []
        let (ending, inFlight) = lock.withLock { (revoked.revoke(named, among: entries), revoked.inFlight(entries)) }
        for t in tasks where ending.contains(t.taskIdentifier) { t.cancel() }
        return inFlight
    }

    /// Starts one planned transfer.
    func start(_ plan: TransferRequest) {
        guard let url = URL(string: plan.url) else { return }
        var req = URLRequest(url: url)
        req.httpMethod = plan.method
        for h in plan.headers { req.setValue(h.value, forHTTPHeaderField: h.name) }
        let task: URLSessionTask
        if let body = plan.bodyFile {
            task = session.uploadTask(with: req, fromFile: URL(fileURLWithPath: body))
        } else {
            task = session.downloadTask(with: req)
        }
        task.taskDescription = plan.transferId
        if let nb = plan.notBeforeMs, nb > nowMs() {
            task.earliestBeginDate = Date(timeIntervalSince1970: Double(nb) / 1000)
        }
        // urgent uploads first; long polls and blob pieces after them
        switch plan.purpose {
        case .transcription, .bridgeUpload: task.priority = URLSessionTask.highPriority
        case .blobChunk, .blobDownload: task.priority = URLSessionTask.lowPriority
        default: task.priority = URLSessionTask.defaultPriority
        }
        pins.set(plan.pinnedSha256, for: plan.transferId)
        task.resume()
    }

    /// Cancels the running tasks of a queue item (the user cancelled it).
    func cancel(item: Int64) async {
        for t in await session.allTasks where TransferID(t.taskDescription ?? "")?.item == item {
            t.cancel()
        }
    }

    // MARK: - Completion

    private func finish(task: URLSessionTask, error: Error?) {
        guard let id = task.taskDescription, TransferID(id) != nil, let core = box.core else { return }
        lock.lock()
        let body = bodies.removeValue(forKey: task.taskIdentifier)
        let file = downloads.removeValue(forKey: task.taskIdentifier)
        let pinFailed = pinFailures.remove(task.taskIdentifier) != nil
        let started = reported.removeValue(forKey: task.taskIdentifier) != nil
        let wasRevoked = revoked.ended(task.taskIdentifier)
        lock.unlock()
        if !started, task.countOfBytesSent > 0 { uploadStarted(task) }

        if let http = task.response as? HTTPURLResponse, error == nil || file != nil || body != nil {
            let headers = http.allHeaderFields.compactMap { k, v -> HttpHeader? in
                guard let name = k as? String else { return nil }
                return HttpHeader(name: name, value: "\(v)")
            }
            let response = TransferResponse(status: UInt16(clamping: http.statusCode), headers: headers,
                                            body: file == nil ? (body ?? Data()) : nil,
                                            bodyFile: file?.path)
            do {
                let outcome = try core.transferFinished(transferId: id, response: response)
                for next in outcome.followUp { start(next) }
                onOutcome(outcome)
            } catch {
                let item = try? core.transferFailed(transferId: id, error: userMessage(error), pinMismatch: false)
                onFailure(item ?? nil)
            }
            if let file { try? FileManager.default.removeItem(at: file) }
            return
        }
        if (error as? URLError)?.code == .cancelled && !pinFailed {
            // cancelled by the app (item cancelled) or replaced; nothing to
            // report, but a job whose upload was taken back can go on now
            if wasRevoked {
                let item = TransferID(id)?.item
                onFailure((try? core.queue(includeFinished: false))?.first { $0.id == item })
            }
            return
        }
        let message = error.map { userMessage($0) } ?? String(localized: "No answer")
        let item = try? core.transferFailed(transferId: id, error: message, pinMismatch: pinFailed)
        onFailure(item ?? nil)
    }
}

extension TransferService: URLSessionDataDelegate, URLSessionDownloadDelegate {
    func urlSession(_ session: URLSession, task: URLSessionTask,
                    didReceive challenge: URLAuthenticationChallenge,
                    completionHandler: @escaping @Sendable (URLSession.AuthChallengeDisposition, URLCredential?) -> Void) {
        let id = task.taskDescription
        let pin = id.flatMap { pins.pin(for: $0) }
        // only the bridge (Connect, a public certificate) goes without a pin
        var node = true
        if let kind = id.flatMap(TransferID.init) {
            switch kind {
            case .bridgeUpload, .bridgeResult: node = false
            default: break
            }
        }
        switch PinnedTrust.evaluate(challenge, pin: pin, node: node) {
        case .defaultHandling:
            completionHandler(.performDefaultHandling, nil)
        case .missingPin:
            // cancelled without a report: the next pump plans it anew, with its pin
            completionHandler(.cancelAuthenticationChallenge, nil)
        case .trusted(let credential):
            completionHandler(.useCredential, credential)
        case .mismatch:
            lock.lock()
            pinFailures.insert(task.taskIdentifier)
            lock.unlock()
            completionHandler(.cancelAuthenticationChallenge, nil)
        }
    }

    func urlSession(_ session: URLSession, task: URLSessionTask, didSendBodyData bytesSent: Int64,
                    totalBytesSent: Int64, totalBytesExpectedToSend: Int64) {
        report(task, totalBytesSent, totalBytesExpectedToSend)
    }

    func urlSession(_ session: URLSession, downloadTask: URLSessionDownloadTask, didWriteData bytesWritten: Int64,
                    totalBytesWritten: Int64, totalBytesExpectedToWrite: Int64) {
        report(downloadTask, totalBytesWritten, totalBytesExpectedToWrite)
    }

    private func uploadStarted(_ task: URLSessionTask) {
        guard let id = task.taskDescription.flatMap(TransferID.init) else { return }
        switch id {
        case .upload(let item), .bridgeUpload(let item):
            box.core?.uploadStarted(item: item, conditions: network.conditions)
        default: break
        }
    }

    /// Passes the bytes of uploads and audio downloads on, once per percent.
    private func report(_ task: URLSessionTask, _ done: Int64, _ expected: Int64) {
        guard expected > 0, let id = task.taskDescription.flatMap(TransferID.init) else { return }
        switch id {
        case .upload, .bridgeUpload, .download: break
        default: return
        }
        let percent = Int(done * 100 / expected)
        lock.lock()
        let first = reported[task.taskIdentifier] == nil
        let fresh = reported[task.taskIdentifier] != percent
        reported[task.taskIdentifier] = percent
        lock.unlock()
        if first { uploadStarted(task) }
        if fresh { onProgress(id, UInt64(done), UInt64(expected)) }
    }

    func urlSession(_ session: URLSession, dataTask: URLSessionDataTask, didReceive data: Data) {
        lock.lock()
        bodies[dataTask.taskIdentifier, default: Data()].append(data)
        lock.unlock()
    }

    func urlSession(_ session: URLSession, downloadTask: URLSessionDownloadTask, didFinishDownloadingTo location: URL) {
        // The file is gone when this method returns: move it now.
        let dest = stagingDir.appendingPathComponent("dl-\(UUID().uuidString).part")
        do {
            try FileManager.default.createDirectory(at: stagingDir, withIntermediateDirectories: true)
            try FileManager.default.moveItem(at: location, to: dest)
            lock.lock()
            downloads[downloadTask.taskIdentifier] = dest
            lock.unlock()
        } catch {
            // reported as a failure in didCompleteWithError (no file)
        }
    }

    func urlSession(_ session: URLSession, task: URLSessionTask, didCompleteWithError error: Error?) {
        finish(task: task, error: error)
    }

    func urlSessionDidFinishEvents(forBackgroundURLSession session: URLSession) {
        lock.lock()
        let done = backgroundCompletion
        backgroundCompletion = nil
        lock.unlock()
        if let done {
            DispatchQueue.main.async { done() }
        }
    }
}
