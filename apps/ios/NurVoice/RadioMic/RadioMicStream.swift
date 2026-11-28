import AVFoundation
import Foundation
import NurVoiceKit

/// Microphone → 16 kHz mono PCM → one chunked multipart request to the
/// node. The request starts with the microphone, so the audio is on the PC
/// when the speaker stops and only the transcription is left to wait for.
///
/// Threads: the audio tap converts and hands bytes to `writer`, a serial
/// queue that blocks on the bound stream when URLSession reads slower than
/// the microphone delivers; the audio thread never blocks.
final class RadioMicStream: NSObject, URLSessionTaskDelegate, URLSessionDataDelegate, @unchecked Sendable {
    struct Answer: Sendable {
        var status: Int
        var body: Data
    }

    private let request: TransferRequest
    private let multipart = MultipartStream()
    private let engine = AVAudioEngine()
    private let writer = DispatchQueue(label: "nurvoice.radiomic.writer")
    private var input: InputStream?
    private var output: OutputStream?
    private var session: URLSession?
    private var response = Data()
    private var status = 0
    private var finished: CheckedContinuation<Answer, Error>?
    /// The task ended before ``finish()`` asked (the node or the network
    /// broke off); kept for that call.
    private var early: Result<Answer, Error>?
    /// Called on URLSession's queue when the request ends before ``finish()``.
    var onEarlyEnd: (@Sendable (Error?) -> Void)?
    private let lock = NSLock()
    private var _level: Float = 0
    private var _sentBytes = 0

    /// Input level 0...1 for the meter.
    var level: Float {
        lock.lock()
        defer { lock.unlock() }
        return _level
    }

    /// Audio bytes handed to the stream so far.
    var sentBytes: Int {
        lock.lock()
        defer { lock.unlock() }
        return _sentBytes
    }

    init(request: TransferRequest) {
        self.request = request
    }

    /// Opens the request and the microphone. The audio session must be
    /// active (category record).
    func start(language: String?, toClipboard: Bool) throws {
        var i: InputStream?
        var o: OutputStream?
        Stream.getBoundStreams(withBufferSize: 64 * 1024, inputStream: &i, outputStream: &o)
        guard let i, let o, let url = URL(string: request.url) else { throw RadioMicError.badRequest }
        input = i
        output = o
        o.open()

        var req = URLRequest(url: url)
        req.httpMethod = request.method
        for h in request.headers { req.setValue(h.value, forHTTPHeaderField: h.name) }
        req.setValue(multipart.contentType, forHTTPHeaderField: "Content-Type")
        req.timeoutInterval = 120
        let config = URLSessionConfiguration.ephemeral
        config.waitsForConnectivity = false
        let s = URLSession(configuration: config, delegate: self, delegateQueue: nil)
        session = s

        let head = multipart.head(fields: RadioMic.fields(language: language, toClipboard: toClipboard),
                                  fileName: "radio-mic.wav", mime: RadioMic.mime)
            + StreamingWAV.header(sampleRate: RadioMic.sampleRate)
        write(head)
        s.uploadTask(withStreamedRequest: req).resume()
        try startMicrophone()
    }

    /// Ends the audio, closes the body and waits for the node's answer.
    func finish() async throws -> Answer {
        engine.inputNode.removeTap(onBus: 0)
        engine.stop()
        write(multipart.tail)
        writer.async { [output] in output?.close() }
        return try await withCheckedThrowingContinuation { c in
            lock.lock()
            if let e = early {
                lock.unlock()
                c.resume(with: e)
                return
            }
            finished = c
            lock.unlock()
        }
    }

    /// Stops everything without waiting for an answer.
    func cancel() {
        engine.inputNode.removeTap(onBus: 0)
        engine.stop()
        session?.invalidateAndCancel()
        writer.async { [output] in output?.close() }
    }

    // MARK: - Microphone

    private func startMicrophone() throws {
        let node = engine.inputNode
        let inFormat = node.outputFormat(forBus: 0)
        guard let outFormat = AVAudioFormat(commonFormat: .pcmFormatFloat32, sampleRate: Double(RadioMic.sampleRate),
                                            channels: 1, interleaved: false),
              let converter = AVAudioConverter(from: inFormat, to: outFormat) else {
            throw RadioMicError.audioFormat
        }
        node.installTap(onBus: 0, bufferSize: 4096, format: inFormat) { [weak self] buffer, _ in
            self?.convertAndSend(buffer, converter: converter, outFormat: outFormat)
        }
        engine.prepare()
        try engine.start()
    }

    private func convertAndSend(_ buffer: AVAudioPCMBuffer, converter: AVAudioConverter, outFormat: AVAudioFormat) {
        let ratio = outFormat.sampleRate / buffer.format.sampleRate
        let capacity = AVAudioFrameCount(Double(buffer.frameLength) * ratio) + 32
        guard let out = AVAudioPCMBuffer(pcmFormat: outFormat, frameCapacity: capacity) else { return }
        var fed = false
        var error: NSError?
        converter.convert(to: out, error: &error) { _, status in
            if fed {
                status.pointee = .noDataNow
                return nil
            }
            fed = true
            status.pointee = .haveData
            return buffer
        }
        guard error == nil, let ch = out.floatChannelData?[0], out.frameLength > 0 else { return }
        let samples = UnsafeBufferPointer(start: ch, count: Int(out.frameLength))
        var peak: Float = 0
        for s in samples { peak = max(peak, abs(s)) }
        let pcm = StreamingWAV.pcm16(samples)
        lock.lock()
        _level = peak
        _sentBytes += pcm.count
        lock.unlock()
        write(pcm)
    }

    private func write(_ data: Data) {
        writer.async { [output] in
            guard let output else { return }
            data.withUnsafeBytes { raw in
                guard var p = raw.bindMemory(to: UInt8.self).baseAddress else { return }
                var left = data.count
                while left > 0 {
                    let n = output.write(p, maxLength: left)
                    if n <= 0 { return } // stream closed or failed; the task reports it
                    p += n
                    left -= n
                }
            }
        }
    }

    // MARK: - URLSession

    func urlSession(_ session: URLSession, task: URLSessionTask,
                    needNewBodyStream completionHandler: @escaping @Sendable (InputStream?) -> Void) {
        // A streamed body cannot be replayed (redirect, auth retry).
        lock.lock()
        let i = input
        input = nil
        lock.unlock()
        completionHandler(i)
    }

    func urlSession(_ session: URLSession, didReceive challenge: URLAuthenticationChallenge,
                    completionHandler: @escaping @Sendable (URLSession.AuthChallengeDisposition, URLCredential?) -> Void) {
        switch PinnedTrust.evaluate(challenge, pin: request.pinnedSha256, node: true) {
        case .defaultHandling: completionHandler(.performDefaultHandling, nil)
        case .trusted(let c): completionHandler(.useCredential, c)
        case .mismatch, .missingPin: completionHandler(.cancelAuthenticationChallenge, nil)
        }
    }

    func urlSession(_ session: URLSession, dataTask: URLSessionDataTask, didReceive response: URLResponse,
                    completionHandler: @escaping @Sendable (URLSession.ResponseDisposition) -> Void) {
        lock.lock()
        status = (response as? HTTPURLResponse)?.statusCode ?? 0
        lock.unlock()
        completionHandler(.allow)
    }

    func urlSession(_ session: URLSession, dataTask: URLSessionDataTask, didReceive data: Data) {
        lock.lock()
        response.append(data)
        lock.unlock()
    }

    func urlSession(_ session: URLSession, task: URLSessionTask, didCompleteWithError error: Error?) {
        let result: Result<Answer, Error>
        lock.lock()
        let c = finished
        finished = nil
        result = error.map { .failure($0) } ?? .success(Answer(status: status, body: response))
        if c == nil { early = result }
        lock.unlock()
        session.finishTasksAndInvalidate()
        if let c {
            c.resume(with: result)
        } else {
            onEarlyEnd?(error)
        }
    }
}

enum RadioMicError: LocalizedError {
    case badRequest
    case audioFormat
    case noRoute
    case recorderRunning

    var errorDescription: String? {
        switch self {
        case .recorderRunning: String(localized: "A recording is running. Stop it first.")
        case .badRequest: String(localized: "The PC's address is invalid.")
        case .audioFormat: String(localized: "The microphone delivers a format that cannot be converted.")
        case .noRoute: String(localized: "The PC cannot be reached directly right now (home network or entered address). The radio mic does not work over iroh.")
        }
    }
}
