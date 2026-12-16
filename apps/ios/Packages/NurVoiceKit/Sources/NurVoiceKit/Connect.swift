import Foundation
#if canImport(FoundationNetworking)
import FoundationNetworking
#endif

/// The NurVoice Connect push gateway as the app talks to it: register the
/// APNs token, get an anonymous handle back. The JSON follows
/// `nurvoice_proto::connect`; no account, no content.
public enum Connect {
    public static let registerPath = "/connect/v1/push/register"

    public enum Platform: String, Codable, Sendable {
        case apns
        case apnsSandbox = "apns_sandbox"
    }

    public enum Channel: String, Codable, Sendable {
        /// Normal and background pushes to the app.
        case device
        /// Updates of a Live Activity (its own push token).
        case liveActivity = "live_activity"
    }

    public struct Register: Codable, Sendable, Equatable {
        public var platform: Platform
        public var channel: Channel
        /// APNs token as lower-case hex.
        public var token: String
        /// The app's bundle id.
        public var topic: String
        /// The old handle when the token changed, so the handle stays.
        public var previous: String?
        /// Standard base64 of the App Attest CBOR object for this token and topic.
        public var attestation: String?

        public init(platform: Platform, channel: Channel, token: String, topic: String,
                    previous: String? = nil, attestation: String? = nil) {
            self.platform = platform
            self.channel = channel
            self.token = token
            self.topic = topic
            self.previous = previous
            self.attestation = attestation
        }
    }

    public struct Registered: Codable, Sendable, Equatable {
        public var handle: String
        public var limitPerHour: UInt32

        enum CodingKeys: String, CodingKey {
            case handle
            case limitPerHour = "limit_per_hour"
        }
    }

    /// `POST /connect/v1/push/register`.
    public static func registerRequest(base: URL, body: Register) throws -> URLRequest {
        var r = URLRequest(url: endpoint(base, registerPath))
        r.httpMethod = "POST"
        r.setValue("application/json", forHTTPHeaderField: "Content-Type")
        let enc = JSONEncoder()
        enc.outputFormatting = [.sortedKeys]
        r.httpBody = try enc.encode(body)
        return r
    }

    /// Bind only at the gateway that issued this device's handle.
    public static func activityRequest(settings: AppSettings, token: Data, jobs: [String]) -> URLRequest? {
        guard settings.pushActive, let handle = settings.currentPushHandle,
              let gateway = settings.pushGateway, let base = URL(string: gateway),
              let device = settings.pushToken, !token.isEmpty, !jobs.isEmpty else { return nil }
        var r = URLRequest(url: endpoint(base, "/connect/v1/push/activity"), timeoutInterval: 8)
        r.httpMethod = "POST"
        r.setValue("application/json", forHTTPHeaderField: "Content-Type")
        r.httpBody = try? JSONSerialization.data(withJSONObject: [
            "handle": handle, "device_token": device, "activity_token": hexString(token), "jobs": jobs,
        ], options: .sortedKeys)
        return r
    }

    /// `DELETE /connect/v1/push/register` with the handle as bearer.
    public static func unregisterRequest(base: URL, handle: String) -> URLRequest {
        var r = URLRequest(url: endpoint(base, registerPath))
        r.httpMethod = "DELETE"
        r.setValue("Bearer \(handle)", forHTTPHeaderField: "Authorization")
        return r
    }

    static func endpoint(_ base: URL, _ path: String) -> URL {
        var s = base.absoluteString
        while s.hasSuffix("/") { s.removeLast() }
        return URL(string: s + path)!
    }
}

/// The error body every NurVoice server sends with a non-2xx answer.
public struct APIErrorBody: Codable, Sendable, Equatable {
    public struct Inner: Codable, Sendable, Equatable {
        public var message: String
        public var type: String?
        public var code: String?
        public var param: String?
        public var retryAfterS: UInt32?

        enum CodingKeys: String, CodingKey {
            case message, type, code, param
            case retryAfterS = "retry_after_s"
        }
    }

    public var error: Inner

    public static func parse(_ data: Data) -> Inner? {
        (try? JSONDecoder().decode(APIErrorBody.self, from: data))?.error
    }
}

/// APNs device token as the gateway wants it.
public func hexString<D: Sequence>(_ bytes: D) -> String where D.Element == UInt8 {
    let digits = Array("0123456789abcdef")
    var s = ""
    for b in bytes {
        s.append(digits[Int(b >> 4)])
        s.append(digits[Int(b & 0x0f)])
    }
    return s
}

/// Only the optional remote end depends on gateway support. Local completion
/// is driven by the queue even if the gateway cannot bind an activity.
public struct ActivityBinding: Sendable {
    public enum Result: Equatable, Sendable {
        case bound, unsupported, retry(TimeInterval)
    }

    private var unsupported: Set<URL> = []
    public init() {}

    public func supports(_ endpoint: URL) -> Bool { !unsupported.contains(endpoint) }

    public mutating func response(endpoint: URL, status: Int?, unknownHandle: Bool = false,
                                  retryAfter: String?, attempt: Int, now: Date = .now) -> Result {
        if let status, (200..<300).contains(status) { return .bound }
        if status == 404 && !unknownHandle {
            unsupported.insert(endpoint)
            return .unsupported
        }
        let delay = min(60.0, pow(2.0, Double(min(attempt, 5) + 1)))
        if let seconds = retryAfterSeconds(retryAfter) { return .retry(max(delay, Double(seconds))) }
        if let retryAfter {
            let formatter = DateFormatter()
            formatter.locale = Locale(identifier: "en_US_POSIX")
            formatter.timeZone = TimeZone(secondsFromGMT: 0)
            formatter.dateFormat = "EEE, dd MMM yyyy HH:mm:ss zzz"
            if let date = formatter.date(from: retryAfter) { return .retry(max(delay, date.timeIntervalSince(now))) }
        }
        return .retry(delay)
    }

    public enum Action: Equatable, Sendable { case wait, bind, done, failed, dismiss }

    public static func action(stages: [StageKey]) -> Action {
        if stages.isEmpty { return .wait }
        if stages.contains(.failed) { return .failed }
        if stages.contains(where: \.isOpen) { return .bind }
        return stages.allSatisfy { $0 == .cancelled } ? .dismiss : .done
    }
}
