import AVFoundation
import Foundation
import NurVoiceKit
import UniformTypeIdentifiers

/// Streams a recording's audio from the node while it plays, for PC
/// recordings heard on the go. AVPlayer asks for byte ranges through a
/// custom URL scheme; this loader fetches them with `Range` requests over
/// a session that pins the node's certificate (`GET /v1/blobs/<hash>`
/// answers ranges).
final class BlobStreamLoader: NSObject, AVAssetResourceLoaderDelegate, URLSessionDelegate, @unchecked Sendable {
    static let scheme = "nurvoice-blob"
    static let maxChunk: UInt64 = 2 << 20

    private let request: TransferRequest
    private let mime: String
    private let size: UInt64
    private let queue = DispatchQueue(label: "nurvoice.stream")
    private lazy var session = URLSession(configuration: .ephemeral, delegate: self, delegateQueue: nil)
    private let lock = NSLock()
    private var tasks: [ObjectIdentifier: URLSessionDataTask] = [:]

    /// `request` is the core's `audioDownload(hash:)` plan (URL, auth headers, pin).
    init(request: TransferRequest, mime: String, size: UInt64) {
        self.request = request
        self.mime = mime
        self.size = size
    }

    /// An asset that plays through this loader. Keep the loader alive as
    /// long as the asset is used (the resource loader holds it weakly).
    func makeAsset(hash: String) -> AVURLAsset {
        let asset = AVURLAsset(url: URL(string: "\(Self.scheme)://\(hash)")!)
        asset.resourceLoader.setDelegate(self, queue: queue)
        return asset
    }

    func resourceLoader(_ resourceLoader: AVAssetResourceLoader,
                        shouldWaitForLoadingOfRequestedResource loadingRequest: AVAssetResourceLoadingRequest) -> Bool {
        if let info = loadingRequest.contentInformationRequest {
            info.contentType = UTType(mimeType: mime)?.identifier ?? UTType.mpeg4Audio.identifier
            info.contentLength = Int64(size)
            info.isByteRangeAccessSupported = true
        }
        guard let dataRequest = loadingRequest.dataRequest else {
            loadingRequest.finishLoading()
            return true
        }
        let start = UInt64(max(0, dataRequest.currentOffset != 0 ? dataRequest.currentOffset : dataRequest.requestedOffset))
        let wanted: UInt64 = dataRequest.requestsAllDataToEndOfResource || size == 0
            ? max(size, 1) - 1
            : min(size - 1, start + UInt64(max(1, dataRequest.requestedLength)) - 1)
        // At most 2 MiB per request: playback starts quickly and AVPlayer
        // asks again for the rest.
        let end = min(wanted, start + Self.maxChunk - 1)
        guard let url = URL(string: request.url) else {
            loadingRequest.finishLoading(with: URLError(.badURL))
            return true
        }
        var req = URLRequest(url: url)
        for h in request.headers { req.setValue(h.value, forHTTPHeaderField: h.name) }
        req.setValue("bytes=\(start)-\(end)", forHTTPHeaderField: "Range")
        let box = LoadingRequestBox(loadingRequest)
        let task = session.dataTask(with: req) { [weak self] data, response, error in
            self?.queue.async {
                let lr = box.request
                if let error {
                    lr.finishLoading(with: error)
                } else if let http = response as? HTTPURLResponse, http.statusCode == 206 || http.statusCode == 200,
                          let data {
                    lr.dataRequest?.respond(with: data)
                    lr.finishLoading()
                } else {
                    lr.finishLoading(with: URLError(.badServerResponse))
                }
                self?.forget(lr)
            }
        }
        lock.lock()
        tasks[ObjectIdentifier(loadingRequest)] = task
        lock.unlock()
        task.resume()
        return true
    }

    func resourceLoader(_ resourceLoader: AVAssetResourceLoader, didCancel loadingRequest: AVAssetResourceLoadingRequest) {
        lock.lock()
        let t = tasks.removeValue(forKey: ObjectIdentifier(loadingRequest))
        lock.unlock()
        t?.cancel()
    }

    private func forget(_ lr: AVAssetResourceLoadingRequest) {
        lock.lock()
        tasks.removeValue(forKey: ObjectIdentifier(lr))
        lock.unlock()
    }

    func urlSession(_ session: URLSession, didReceive challenge: URLAuthenticationChallenge,
                    completionHandler: @escaping @Sendable (URLSession.AuthChallengeDisposition, URLCredential?) -> Void) {
        switch PinnedTrust.evaluate(challenge, pin: request.pinnedSha256, node: true) {
        case .defaultHandling: completionHandler(.performDefaultHandling, nil)
        case .trusted(let c): completionHandler(.useCredential, c)
        case .mismatch, .missingPin: completionHandler(.cancelAuthenticationChallenge, nil)
        }
    }

    /// The loading request crosses from the loader queue to URLSession's
    /// callback and back to the loader queue; it is only touched there.
    private struct LoadingRequestBox: @unchecked Sendable {
        let request: AVAssetResourceLoadingRequest
        init(_ r: AVAssetResourceLoadingRequest) { request = r }
    }
}
