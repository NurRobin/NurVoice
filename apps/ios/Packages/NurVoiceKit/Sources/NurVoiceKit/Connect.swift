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
        /// App Attest attestation, base64. The app sends none so far; a
        /// gateway with `attest.mode = "required"` turns this app away.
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
        public var retryAfterS: UInt32?

        enum CodingKeys: String, CodingKey {
            case message, type, code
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
