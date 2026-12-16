import Foundation
import NurVoiceKit

/// The cloud of this build: the gate's public key and the cloud node's
/// bridge key (`NURVOICE_CLOUD_GATE_KEY` and `NURVOICE_CLOUD_BRIDGE_KEY` in
/// project.yml, through Info.plist, 64 hex digits each). While either is
/// empty or malformed the build has no cloud: no key on the first screen,
/// no row on the devices page. A later step replaces this with a signed
/// cloud address (see `CloudTarget` in the core); only `target` changes.
enum CloudConfig {
    static var gateKey: String? {
        CloudKeys.normalized(Bundle.main.object(forInfoDictionaryKey: "NVCloudGateKey") as? String)
    }

    static var bridgeKey: String? {
        CloudKeys.normalized(Bundle.main.object(forInfoDictionaryKey: "NVCloudBridgeKey") as? String)
    }

    static var target: CloudTarget? {
        guard let gate = gateKey, let bridge = bridgeKey else { return nil }
        return CloudTarget(bridgeKey: bridge, gateKey: gate)
    }

    /// This build can use the cloud at all (before the device is asked).
    static var isOffered: Bool { target != nil }
}
