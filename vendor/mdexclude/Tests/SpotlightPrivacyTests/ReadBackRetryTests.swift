// SPDX-License-Identifier: AGPL-3.0-only
// BoldOS's tests of its change to SearchPrivacy (VENDOR.md): the bounded read-back and the one resend.

import Testing

@testable import SpotlightPrivacy

/// A store whose change shows only after some reads, and that can drop the first request.
final class SlowExclusionStore: ExclusionStore {
    var entries: [String]
    /// Reads that still give the old list after a change was made.
    var lag: Int
    /// Requests that are dropped before one is kept.
    var drops: Int
    private(set) var sends = 0
    private var pending: (path: String, excluded: Bool)?

    init(_ entries: [String], lag: Int = 0, drops: Int = 0) {
        self.entries = entries
        self.lag = lag
        self.drops = drops
    }

    func exclusions() throws(SpotlightPrivacyError) -> [String] {
        if let p = pending {
            if lag > 0 {
                lag -= 1
                return entries
            }
            if p.excluded {
                entries.append(p.path)
            } else {
                entries.removeAll { $0 == p.path }
            }
            pending = nil
        }
        return entries
    }

    func setExclusion(_ path: String, excluded: Bool) throws(SpotlightPrivacyError) {
        sends += 1
        if drops > 0 {
            drops -= 1
            return
        }
        pending = (path, excluded)
    }
}

@Suite struct ReadBackRetryTests {
    let delays: [Double] = [0, 0.5, 1, 2]

    func privacy(_ store: SlowExclusionStore, slept: Recorder) -> SearchPrivacy {
        SearchPrivacy(store: store, readBackDelays: delays, resends: 1, sleep: { slept.waits.append($0) })
    }

    @Test func aSlowListIsReadAgainUntilTheChangeShows() throws {
        let store = SlowExclusionStore(["/a"], lag: 2)
        let slept = Recorder()
        #expect(try privacy(store, slept: slept).add("/x") == .changed)
        #expect(store.sends == 1)
        #expect(slept.waits == [0, 0.5, 1])
        #expect(store.entries == ["/a", "/x"])
    }

    @Test func aDroppedRequestIsSentOnceMore() throws {
        let store = SlowExclusionStore(["/x"], drops: 1)
        let slept = Recorder()
        #expect(try privacy(store, slept: slept).remove("/x") == .changed)
        #expect(store.sends == 2)
        #expect(slept.waits == delays + [0])
    }

    @Test func theRetryIsBounded() {
        let store = SlowExclusionStore([], drops: 5)
        let slept = Recorder()
        #expect(throws: SpotlightPrivacyError.notApplied(path: "/x", excluded: true)) {
            try privacy(store, slept: slept).add("/x")
        }
        // Negative control for the bound: two sends, each with every wait, and no more.
        #expect(store.sends == 2)
        #expect(slept.waits == delays + delays)
    }

    @Test func theDefaultIsUpstreamsSingleRead() {
        let store = SlowExclusionStore([], lag: 1)
        #expect(throws: SpotlightPrivacyError.notApplied(path: "/x", excluded: true)) {
            try SearchPrivacy(store: store).add("/x")
        }
        #expect(store.sends == 1)
    }
}

final class Recorder {
    var waits: [Double] = []
}
