import Foundation
import Network
import dnssd

/// Looks for NurVoice nodes in the home network (`_nurvoice._tcp`) for a
/// short moment when the app needs a route, then stops. Needs the
/// local-network permission (`NSLocalNetworkUsageDescription`,
/// `NSBonjourServices` in Info.plist); the first browse makes iOS ask.
enum BonjourBrowser {
    static let serviceType = "_nurvoice._tcp"

    /// What a browse found, and whether iOS refused it.
    struct Ergebnis: Sendable {
        var services: [LanService]
        /// The local network permission is refused (or not answered yet):
        /// no Bonjour and no connection to an address in the home network.
        var gesperrt: Bool
    }

    /// Browses for up to `seconds` (less once results came and settled),
    /// resolves every service to its `ip:port` addresses, IPv4 and IPv6
    /// side by side, and returns what the core's route selection takes.
    /// The core probes all addresses and pins the certificate, so a record
    /// of another host or a container address is harmless.
    static func discover(seconds: Double = 2.5) async -> Ergebnis {
        let (found, denied) = await browse(seconds: seconds)
        var out: [LanService] = []
        for (endpoint, txt) in found {
            guard let id = txt["id"], case let .service(name, _, _, _) = endpoint else { continue }
            async let v4 = resolve(endpoint, version: .v4)
            async let v6 = resolve(endpoint, version: .v6)
            let addrs = Array(Set(await v4 + v6)).sorted()
            guard !addrs.isEmpty else { continue }
            out.append(LanService(
                device: id,
                fingerprintShort: txt["fp"],
                addrs: addrs,
                roles: txt["roles"] ?? "",
                proto: UInt32(txt["proto"] ?? "") ?? 1,
                instance: name
            ))
        }
        return Ergebnis(services: out, gesperrt: denied && out.isEmpty)
    }

    private static func browse(seconds: Double) async -> ([(NWEndpoint, [String: String])], Bool) {
        let browser = NWBrowser(for: .bonjourWithTXTRecord(type: serviceType, domain: nil), using: .tcp)
        let results = Results()
        browser.browseResultsChangedHandler = { all, _ in
            results.set(all.map { r in
                var txt: [String: String] = [:]
                if case let .bonjour(record) = r.metadata { txt = record.dictionary }
                return (r.endpoint, txt)
            })
        }
        browser.stateUpdateHandler = { state in
            switch state {
            case .waiting(let error), .failed(let error):
                if case let .dns(code) = error, code == DNSServiceErrorType(kDNSServiceErr_PolicyDenied) {
                    results.deny()
                }
            default:
                break
            }
        }
        browser.start(queue: .global(qos: .userInitiated))
        // a record that came stays a moment for its TXT and siblings, then
        // the browse ends early; otherwise it runs the full time
        let deadline = Date().addingTimeInterval(seconds)
        var firstSeen: Date?
        while Date() < deadline {
            try? await Task.sleep(for: .milliseconds(150))
            if !results.get().isEmpty {
                if firstSeen == nil { firstSeen = Date() }
                if let f = firstSeen, Date().timeIntervalSince(f) > 0.4 { break }
            }
        }
        browser.cancel()
        return (results.get(), results.denied)
    }

    /// Resolves a service endpoint to an address of one IP version by
    /// connecting once (Network.framework races the addresses of that
    /// version and keeps the first that answers).
    private static func resolve(_ endpoint: NWEndpoint, version: NWProtocolIP.Options.Version) async -> [String] {
        await withCheckedContinuation { (cont: CheckedContinuation<[String], Never>) in
            let params = NWParameters.tcp
            if let ip = params.defaultProtocolStack.internetProtocol as? NWProtocolIP.Options {
                ip.version = version
            }
            let conn = NWConnection(to: endpoint, using: params)
            let once = Once()
            conn.stateUpdateHandler = { state in
                switch state {
                case .ready:
                    var addrs: [String] = []
                    if case let .hostPort(host, port) = conn.currentPath?.remoteEndpoint,
                       let a = format(host: host, port: port) {
                        addrs.append(a)
                    }
                    conn.cancel()
                    if once.claim() { cont.resume(returning: addrs) }
                case .failed, .cancelled:
                    if once.claim() { cont.resume(returning: []) }
                default:
                    break
                }
            }
            conn.start(queue: .global(qos: .userInitiated))
            DispatchQueue.global().asyncAfter(deadline: .now() + 2) {
                conn.cancel()
                if once.claim() { cont.resume(returning: []) }
            }
        }
    }

    /// `ip:port` as the core takes it, or nil for an address it cannot use.
    /// A link-local IPv6 address (fe80::/10) only works with its zone
    /// ("%en0"), and the zone cannot travel: the core puts the address into
    /// `https://[addr]:port` URLs, which URLSession and the URL standard
    /// reject with a zone and which go nowhere without one.
    private static func format(host: NWEndpoint.Host, port: NWEndpoint.Port) -> String? {
        switch host {
        case .ipv6(let a):
            if let v4 = a.asIPv4 { return "\(v4):\(port.rawValue)" }
            guard !a.isLinkLocal else { return nil }
            // other addresses carry no zone; strip one defensively
            let text = "\(a)".split(separator: "%").first.map(String.init) ?? "\(a)"
            return "[\(text)]:\(port.rawValue)"
        case .ipv4(let a):
            guard !a.isLinkLocal else { return nil }
            return "\(a):\(port.rawValue)"
        case .name(let n, _):
            return "\(n):\(port.rawValue)"
        @unknown default:
            return "\(host):\(port.rawValue)"
        }
    }

    private final class Results: @unchecked Sendable {
        private let lock = NSLock()
        private var value: [(NWEndpoint, [String: String])] = []
        private var refused = false
        func set(_ v: [(NWEndpoint, [String: String])]) { lock.lock(); value = v; lock.unlock() }
        func get() -> [(NWEndpoint, [String: String])] { lock.lock(); defer { lock.unlock() }; return value }
        func deny() { lock.lock(); refused = true; lock.unlock() }
        var denied: Bool { lock.lock(); defer { lock.unlock() }; return refused }
    }

    private final class Once: @unchecked Sendable {
        private let lock = NSLock()
        private var done = false
        func claim() -> Bool {
            lock.lock()
            defer { lock.unlock() }
            if done { return false }
            done = true
            return true
        }
    }
}
