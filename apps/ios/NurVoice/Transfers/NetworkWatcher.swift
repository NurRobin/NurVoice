import Foundation
import Network

/// The phone's network and power state as the core's upload rules need
/// it. `NWPathMonitor` calls back only on changes; nothing polls.
final class NetworkWatcher: @unchecked Sendable {
    private let monitor = NWPathMonitor()
    private let queue = DispatchQueue(label: "nurvoice.network")
    private let lock = NSLock()
    private var path: NWPath?
    private var powerObserver: NSObjectProtocol?
    private let onChange: @Sendable (NetworkConditions) -> Void

    init(onChange: @escaping @Sendable (NetworkConditions) -> Void) {
        self.onChange = onChange
    }

    func start() {
        monitor.pathUpdateHandler = { [weak self] path in
            guard let self else { return }
            self.lock.lock()
            self.path = path
            self.lock.unlock()
            self.onChange(self.conditions)
        }
        monitor.start(queue: queue)
        powerObserver = NotificationCenter.default.addObserver(
            forName: .NSProcessInfoPowerStateDidChange, object: nil, queue: nil
        ) { [weak self] _ in
            guard let self else { return }
            self.onChange(self.conditions)
        }
    }

    var conditions: NetworkConditions {
        lock.lock()
        let p = path
        lock.unlock()
        return Self.conditions(for: p, lowPower: ProcessInfo.processInfo.isLowPowerModeEnabled)
    }

    static func conditions(for path: NWPath?, lowPower: Bool) -> NetworkConditions {
        guard let path, path.status == .satisfied else {
            return NetworkConditions(network: .none, expensive: false, constrained: false, lowPower: lowPower)
        }
        let kind: NetworkKind
        if path.usesInterfaceType(.wifi) {
            kind = .wifi
        } else if path.usesInterfaceType(.cellular) {
            kind = .cellular
        } else if path.usesInterfaceType(.wiredEthernet) {
            kind = .wired
        } else {
            kind = .other
        }
        return NetworkConditions(network: kind, expensive: path.isExpensive,
                                 constrained: path.isConstrained, lowPower: lowPower)
    }
}
