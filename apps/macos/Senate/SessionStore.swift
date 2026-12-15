import Foundation
import Observation
import SenateCore

extension CoreStore {
    /// How many items a page reads (the shared paging policy,
    /// `SessionTimeline`'s).
    static var timelinePage: UInt32 { SessionTimeline.page }

    /// The session id whose conversation `place` shows, when any.
    private func timelineSessionId(for place: Place) -> String? {
        switch place {
        case let .session(id), let .past(id): id
        case .secretary:
            secretary?.state == .running && !secretaryStarting ? secretarySession?.sessionId : nil
        default: nil
        }
    }

    /// Read and follow the open session's conversation; let go of one no
    /// longer open. Called whenever the place changes.
    func syncTimeline() {
        let open = closed ? nil : timelineSessionId(for: place)
        guard timeline?.sessionId != open else { return }
        if let old = timeline {
            app.timelines.stop(core: core, sessionId: old.sessionId, owner: self)
            // Still on the window's stack: kept, to come back to as it was
            // (older pages read included), no longer followed meanwhile.
            parked[old.sessionId] = old
        }
        // Only what the stack can go back to.
        let onStack = Set(([root] + path).compactMap(timelineSessionId(for:)))
        parked = parked.filter { onStack.contains($0.key) }
        guard let open else {
            timeline = nil
            return
        }
        if let back = parked.removeValue(forKey: open) {
            timeline = back
            // Followed again from where it was left.
            if back.available { follow(back) } else { Task { await readTail(back) } }
            return
        }
        let t = SessionTimeline(sessionId: open)
        t.committee = session(open)?.committee ?? history.row(open)?.committee
        timeline = t
        Task { await readTail(t) }
    }

    /// Read the session's tail again and follow it from there. False when
    /// the read failed; the error shows unless `quiet` (a retry to come).
    @discardableResult
    func readTail(_ t: SessionTimeline, quiet: Bool = false) async -> Bool {
        guard let core else { return false }
        let sessionId = t.sessionId
        do {
            let available = try await t.readTail({ before in
                try await core.timeline(sessionId: sessionId, before: before, limit: Self.timelinePage)
            }, current: { timeline === t })
            if available == true { follow(t) }
            return true
        } catch {
            guard timeline === t else { return false }
            if !quiet {
                t.loading = false
                t.error = describe(error)
            }
            return false
        }
    }

    /// The waits before each read again of a conversation whose stream
    /// ended (a roam, the daemon restarting): a brief outage heals by
    /// itself instead of leaving it dead until it is opened again.
    static let timelineRetry: [Duration] = [.seconds(1), .seconds(2), .seconds(4), .seconds(8)]

    /// After `t`'s stream ended: read its tail again and follow it, with
    /// [`timelineRetry`]'s waits, while it is still the one open; a wait
    /// while offline is not a try. The error shows after the last try.
    func recoverTimeline(_ t: SessionTimeline) async {
        for (i, wait) in Self.timelineRetry.enumerated() {
            try? await Task.sleep(for: wait)
            guard timeline === t else { return }
            guard state.online else { continue }
            if await readTail(t, quiet: i < Self.timelineRetry.count - 1) { return }
        }
    }

    /// The page before the first item read.
    func loadOlder() async {
        guard let core, let t = timeline else { return }
        let sessionId = t.sessionId
        do {
            try await t.loadOlder({ before in
                try await core.timeline(sessionId: sessionId, before: before, limit: Self.timelinePage)
            }, current: { timeline === t })
        } catch {
            t.error = describe(error)
        }
    }

    /// Pull older timeline pages until `seq` is in the loaded window (or no
    /// older pages remain), used when jumping to an earlier turn from the
    /// right-edge Turn Scrubber.
    func ensureLoaded(seq: UInt64) async {
        guard let t = timeline else { return }
        var pages = 0
        while let first = t.firstSeq, first > seq, t.hasOlder, pages < 50 {
            let before = t.firstSeq
            await loadOlder()
            guard timeline === t, t.firstSeq != before else { break }
            pages += 1
        }
    }

    private func follow(_ t: SessionTimeline) {
        guard let core else { return }
        let (stream, continuation) = AsyncStream.makeStream(of: TimelineEvent.self)
        do {
            // Shared with any other window showing this session.
            try app.timelines.watch(core: core, sessionId: t.sessionId, after: t.lastSeq ?? 0, owner: self,
                                    listener: TimelineEvents(continuation))
        } catch {
            t.error = describe(error)
            return
        }
        Task { [weak self] in
            for await event in stream {
                guard let self, self.timeline === t else { return }
                switch event {
                case let .delta(delta):
                    if delta.reset {
                        await self.readTail(t)
                        return
                    }
                    let start = ContinuousClock.now
                    t.merge(delta, person: self.state.person)
                    Perf.Probe.updates += 1
                    Perf.Probe.updateTime += ContinuousClock.now - start
                case let .end(error):
                    // The daemon let go (it restarted, or the session ended):
                    // read again in a moment and follow anew.
                    if let error { Log.app.notice("timeline \(t.sessionId, privacy: .public): \(error, privacy: .public)") }
                    await self.recoverTimeline(t)
                }
            }
        }
    }

    // MARK: The sidebar's tree

    /// The committees the sidebar lists: active ones (or all, with *Show
    /// inactive*), each with its sessions shown under the same rule and
    /// narrowed by the search.
    var shownGroups: [SessionGroup] {
        let q = query
        return state.groups.compactMap { group in
            guard group.committee != nil else { return nil }
            var g = group
            g.sessions = group.sessions.filter { s in
                (showInactive || s.active)
                    && (q.isEmpty || [s.displayName, s.title ?? "", s.runtime, s.dir, s.branch ?? "", group.title]
                        .contains { $0.localizedStandardContains(q) })
            }
            let matches = q.isEmpty || group.title.localizedStandardContains(q)
            if !q.isEmpty { return g.sessions.isEmpty && !matches ? nil : g }
            // A committee with nothing here and nothing waiting is not shown
            // unless inactive ones are.
            if !showInactive && !group.active && g.sessions.isEmpty { return nil }
            if g.sessions.isEmpty && group.committee == nil { return nil }
            return g
        }
    }

    /// Every session the sidebar shows, top to bottom (⌘⌥↑ and ⌘⌥↓).
    var shownSessions: [SessionLine] {
        shownGroups.flatMap(\.sessions)
    }

    /// The session above (`-1`) or below (`+1`) the open one in the sidebar;
    /// from anywhere else, the first or the last.
    func moveSession(_ step: Int) {
        let all = shownSessions
        guard !all.isEmpty else { return }
        if case let .session(id) = place, let i = all.firstIndex(where: { $0.sessionId == id }) {
            let j = min(max(i + step, 0), all.count - 1)
            place = .session(all[j].sessionId)
        } else {
            place = .session((step > 0 ? all.first : all.last)!.sessionId)
        }
        if let key = all.first(where: { if case let .session(id) = place { $0.sessionId == id } else { false } })?.committee {
            folded.remove(key)
        }
    }

    /// The hosted session behind a prompt, as the sidebar knows it.
    func line(for hosted: HostedSession) -> SessionLine? {
        session(hosted.sessionId)
    }
}

extension SessionGroup: @retroactive Identifiable {
    /// The committee, or "" for the sessions of no committee.
    public var id: String { committee ?? "" }
}

extension SessionLine: @retroactive Identifiable {
    public var id: String { sessionId }
}

extension TimelineEntry: @retroactive Identifiable {
    public var id: UInt64 { seq }
}

extension CoreStore {
    /// Open the session a search found, scrolled to the item that matched
    /// with the words highlighted: a live session on its page, an ended one
    /// in History. Older pages are read until the item is there.
    func open(_ hit: SearchHit, query: String) {
        reveal = Reveal(sessionId: hit.sessionId, seq: hit.seq, query: query)
        place = hit.live && session(hit.sessionId) != nil ? .session(hit.sessionId) : .past(hit.sessionId)
        Task { await revealWhenRead() }
    }

    private func revealWhenRead() async {
        guard let r = reveal else { return }
        defer { if reveal == r { reveal = nil } }
        if history.row(r.sessionId) == nil, case .past = place { await history.find(r.sessionId) }
        // Its timeline, read.
        for _ in 0..<200 {
            if let t = timeline, t.sessionId == r.sessionId, !t.loading { break }
            try? await Task.sleep(for: .milliseconds(25))
        }
        guard let t = timeline, t.sessionId == r.sessionId, reveal == r else { return }
        // Older pages until the item is among them.
        var pages = 0
        while let first = t.firstSeq, first > r.seq, t.hasOlder, pages < 200, reveal == r {
            await loadOlder()
            pages += 1
        }
        // Its row: its own, a command's inside a group, or (for reasoning,
        // which has none) the row it folded into.
        let row = ConversationRows.rowId(for: r.seq, in: t.rows) ?? r.seq
        await page.reveal(row: row, query: r.query)
    }
}
