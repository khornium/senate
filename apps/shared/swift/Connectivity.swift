import Foundation
import Network

/// The newest of a run of values handed from the core's threads to the
/// main actor: a value put while an earlier one still waits replaces it,
/// so a main actor busy drawing a frame reads the latest snapshot next,
/// not a backlog of stale ones one by one.
nonisolated final class Latest<Value: Sendable>: @unchecked Sendable {
    private let lock = NSLock()
    private var value: Value?

    /// Keep `value`. True when nothing was waiting: the reader must be told
    /// (else it will find this one when it takes the one it was told of).
    func put(_ value: Value) -> Bool {
        lock.withLock {
            let first = self.value == nil
            self.value = value
            return first
        }
    }

    /// The newest value put since the last take, if any.
    func take() -> Value? {
        lock.withLock {
            defer { value = nil }
            return value
        }
    }
}

/// Tells the app when the device's network path changes (Wi‑Fi ↔
/// cellular, another Wi‑Fi, a VPN up or down): a connection made over the
/// old path may be dead without a word, so the app makes it again at once
/// rather than waiting out keepalives. The first report (the path as it
/// is at start) is not a change; reports within `debounce` of each other
/// are one change; a path with no network is not reported (nothing to
/// reconnect over yet; the next usable path is).
final class NetworkWatch {
    /// What about a path makes a connection over it another one.
    nonisolated struct Signature: Equatable, Sendable {
        var satisfied: Bool
        var interfaces: [String]
        var expensive: Bool
        var constrained: Bool

        init(_ path: NWPath) {
            satisfied = path.status == .satisfied
            interfaces = path.availableInterfaces.map { "\($0.name):\($0.type)" }
            expensive = path.isExpensive
            constrained = path.isConstrained
        }
    }

    private let debounce: Duration
    private var monitor: NWPathMonitor?
    private var last: Signature?
    private var pending: Task<Void, Never>?
    private var changed: (() -> Void)?

    init(debounce: Duration = .milliseconds(300)) {
        self.debounce = debounce
    }

    /// Watch from now on; `changed` is called on the main actor.
    func start(_ changed: @escaping () -> Void) {
        stop()
        self.changed = changed
        let monitor = NWPathMonitor()
        monitor.pathUpdateHandler = { [weak self] path in
            let signature = Signature(path)
            Task { @MainActor in self?.update(signature) }
        }
        monitor.start(queue: DispatchQueue(label: "senate.network-watch", qos: .utility))
        self.monitor = monitor
    }

    func stop() {
        monitor?.cancel()
        monitor = nil
        pending?.cancel()
        pending = nil
        last = nil
    }

    private func update(_ signature: Signature) {
        guard let last else {
            // The path as it is at start.
            self.last = signature
            return
        }
        guard signature != last else { return }
        self.last = signature
        pending?.cancel()
        guard signature.satisfied else { return }
        pending = Task { [weak self, debounce] in
            try? await Task.sleep(for: debounce)
            guard !Task.isCancelled else { return }
            self?.changed?()
        }
    }
}
