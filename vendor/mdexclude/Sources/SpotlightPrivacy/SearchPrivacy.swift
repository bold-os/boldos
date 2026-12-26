import Foundation  // BoldOS: for usleep

/// The result of an `add` or `remove` request.
public enum ChangeResult: Equatable, Sendable {
    /// The list changed and the readback confirmed the change.
    case changed
    /// The list already had the requested state, so nothing was called.
    case unchanged
}

/// Changes the Spotlight Search Privacy list and verifies each change
/// by reading the list back.
public struct SearchPrivacy {
    public let store: any ExclusionStore
    /// BoldOS: the waits, in seconds, before each read-back of one change. The default is upstream's single read.
    public let readBackDelays: [Double]
    /// BoldOS: how many more times the change is sent when no read-back shows it (mds can drop a request while it
    /// is busy). Each send gets all of `readBackDelays`. The default is upstream's none.
    public let resends: Int
    private let sleep: (Double) -> Void

    public init(
        store: any ExclusionStore,
        readBackDelays: [Double] = [0],
        resends: Int = 0,
        sleep: @escaping (Double) -> Void = { seconds in
            if seconds > 0 { usleep(useconds_t(seconds * 1_000_000)) }
        }
    ) {
        self.store = store
        self.readBackDelays = readBackDelays.isEmpty ? [0] : readBackDelays
        self.resends = max(0, resends)
        self.sleep = sleep
    }

    public func list() throws(SpotlightPrivacyError) -> [String] {
        try store.exclusions()
    }

    /// Adds `path`, which must already be canonical.
    public func add(_ path: String) throws(SpotlightPrivacyError) -> ChangeResult {
        let before = try store.exclusions()
        if before.contains(path) {
            return .unchanged
        }
        guard let after = try change(path, excluded: true) else {
            throw .notApplied(path: path, excluded: true)
        }
        try checkPreserved(before, in: after, changing: path)
        return .changed
    }

    /// Removes `path`, which must already be canonical.
    public func remove(_ path: String) throws(SpotlightPrivacyError) -> ChangeResult {
        let before = try store.exclusions()
        guard before.contains(path) else {
            return .unchanged
        }
        guard let after = try change(path, excluded: false) else {
            throw .notApplied(path: path, excluded: false)
        }
        try checkPreserved(before.filter { $0 != path }, in: after, changing: path)
        return .changed
    }

    /// BoldOS: sends the change, then reads the list back after each wait until it shows the change. With no
    /// read-back showing it, sends it again, `resends` times. Returns the list that shows the change, or nil.
    private func change(_ path: String, excluded: Bool) throws(SpotlightPrivacyError) -> [String]? {
        for _ in 0...resends {
            try store.setExclusion(path, excluded: excluded)
            for delay in readBackDelays {
                sleep(delay)
                let list = try store.exclusions()
                if list.contains(path) == excluded {
                    return list
                }
            }
        }
        return nil
    }

    private func checkPreserved(
        _ expected: [String],
        in after: [String],
        changing path: String
    ) throws(SpotlightPrivacyError) {
        let remaining = Set(after)
        let dropped = expected.filter { !remaining.contains($0) }
        if !dropped.isEmpty {
            throw .unrelatedEntriesRemoved(path: path, entries: dropped)
        }
    }
}
