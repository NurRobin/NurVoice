import CryptoKit
import Foundation
import NurVoiceKit
import Security

/// Certificate pinning for the node's self-signed TLS certificate: the
/// SHA-256 of the leaf certificate's DER must equal the fingerprint from
/// the pairing. No CA and no host name check; the pin is the trust.
enum PinnedTrust {
    enum Verdict {
        /// Use normal CA trust (a request to Connect: bridge, push).
        case defaultHandling
        case trusted(URLCredential)
        case mismatch
        /// A request to a node without a pin to check: not sent. Never
        /// answered with CA trust, which any certificate for the name
        /// would pass.
        case missingPin
    }

    /// `node`: the request goes to a paired node (everything but the
    /// bridge), whose certificate only the pin can vouch for.
    static func evaluate(_ challenge: URLAuthenticationChallenge, pin: String?, node: Bool) -> Verdict {
        guard challenge.protectionSpace.authenticationMethod == NSURLAuthenticationMethodServerTrust,
              let trust = challenge.protectionSpace.serverTrust else {
            return .defaultHandling
        }
        guard let pin else { return node ? .missingPin : .defaultHandling }
        guard let leaf = leafSHA256(trust), Fingerprint.matches(leaf, pin) else { return .mismatch }
        return .trusted(URLCredential(trust: trust))
    }

    static func leafSHA256(_ trust: SecTrust) -> String? {
        guard let chain = SecTrustCopyCertificateChain(trust) as? [SecCertificate],
              let leaf = chain.first else { return nil }
        let der = SecCertificateCopyData(leaf) as Data
        return hexString(SHA256.hash(data: der))
    }
}

/// Remembers which pin belongs to which background task. Tasks outlive
/// the process, and the TLS challenge of a resumed task can arrive after a
/// relaunch while the phone is locked, so the map is a small file in the
/// core's directory (readable after the first unlock).
final class PinBook: @unchecked Sendable {
    private let lock = NSLock()
    private let url: URL
    private var pins: [String: String] = [:]
    /// The file was read (or does not exist). Before the first unlock it
    /// cannot be read; until then nothing is written over it.
    private var loaded = false
    /// When an entry was set in this run: a task started a moment ago may
    /// not be in the list of running tasks yet.
    private var setAt: [String: Date] = [:]
    private static let grace: TimeInterval = 120

    init(url: URL) {
        self.url = url
        lock.lock()
        load()
        lock.unlock()
    }

    /// Reads the file once it can be read; what was set meanwhile wins.
    private func load() {
        guard !loaded else { return }
        guard FileManager.default.fileExists(atPath: url.path) else {
            loaded = true
            return
        }
        guard let data = try? Data(contentsOf: url) else { return }
        let stored = (try? JSONDecoder().decode([String: String].self, from: data)) ?? [:]
        let fresh = !pins.isEmpty
        pins = stored.merging(pins) { _, new in new }
        loaded = true
        if fresh { persist() }
    }

    /// The pin of a transfer that starts now. An entry is never removed
    /// here: a finished task and its successor share the id, and the
    /// successor may already run. `retain` clears what is over.
    func set(_ pin: String?, for transfer: String) {
        lock.lock()
        defer { lock.unlock() }
        load()
        setAt[transfer] = Date()
        guard pins[transfer] != pin else { return }
        pins[transfer] = pin
        persist()
    }

    private func persist() {
        guard loaded else { return }
        try? JSONEncoder().encode(pins).write(to: url, options: [.atomic])
    }

    func pin(for transfer: String) -> String? {
        lock.lock()
        defer { lock.unlock() }
        load()
        return pins[transfer]
    }

    /// Drops entries of transfers that no longer run.
    func retain(only running: Set<String>) {
        lock.lock()
        defer { lock.unlock() }
        load()
        guard loaded else { return }
        let now = Date()
        setAt = setAt.filter { now.timeIntervalSince($0.value) < Self.grace }
        let kept = pins.filter { running.contains($0.key) || setAt[$0.key] != nil }
        guard kept.count != pins.count else { return }
        pins = kept
        persist()
    }
}
