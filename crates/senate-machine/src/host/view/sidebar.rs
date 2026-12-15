//! Navigation uses the same session indices as the terminal mirrors. Group
//! rows point at their first member and never open a separate watch socket.
//!
//! # The working set
//!
//! Committees sit in three bands, one rule for the TUI and the app
//! ([`working_set`]): what waits on the person ([`Band::NeedsYou`]) on top,
//! and only when something does; the committees being worked in
//! ([`Band::Focus`]); every other one folded into one `N quiet` row
//! ([`Band::Quiet`]). Inside a band committees keep their name order, so
//! choosing one never moves a row. Under each committee of the first two
//! bands, its latest checkpoint's line ([`headline`]), marked stale when a
//! question was asked after it that nobody has answered.
use super::*;
use crate::sessions::sidebar_order_key;
use chrono::{DateTime, Utc};
use senate_core::{Brief, SeatStatus, SenatorName, Seq};
use std::collections::BTreeSet;

/// A committee's place in the sidebar's working set, top to bottom.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Band {
    /// Something there waits on the person: a prompt, an approval, a
    /// question or escalation for them.
    NeedsYou,
    /// Pinned, mid-turn, or among the most recently touched.
    Focus,
    /// Everything else, folded into one row.
    Quiet,
}

/// Committees always in Focus by recency, touched or not.
pub const FOCUS_FLOOR: usize = 3;
/// The most committees in Focus by recency (pinned and live ones aside).
pub const FOCUS_MOST: usize = 5;
/// Past [`FOCUS_FLOOR`], recency counts only within this window.
pub const FOCUS_WINDOW: chrono::TimeDelta = chrono::TimeDelta::hours(24);

/// What the working set knows of one committee.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Touch {
    /// Something there waits on the person.
    pub needs_you: bool,
    /// A session there is mid-turn or said something unread.
    pub live: bool,
    /// The person pinned it to Focus.
    pub pinned: bool,
    /// The last time one of its sessions did something.
    pub touched: Option<DateTime<Utc>>,
}

/// Each committee's band, in the order given.
pub fn working_set(touches: &[Touch], now: DateTime<Utc>) -> Vec<Band> {
    let mut bands = vec![Band::Quiet; touches.len()];
    let mut ranked = Vec::new();
    for (i, t) in touches.iter().enumerate() {
        if t.needs_you {
            bands[i] = Band::NeedsYou;
        } else if t.pinned {
            bands[i] = Band::Focus;
        } else {
            ranked.push(i);
        }
    }
    // Most recent first; never touched last; ties keep the given order.
    ranked.sort_by(|&a, &b| touches[b].touched.cmp(&touches[a].touched).then(a.cmp(&b)));
    for (rank, &i) in ranked.iter().enumerate() {
        let t = &touches[i];
        let recent = t.touched.is_some_and(|at| now - at <= FOCUS_WINDOW);
        if t.live || rank < FOCUS_FLOOR || (rank < FOCUS_MOST && recent) {
            bands[i] = Band::Focus;
        }
    }
    bands
}

/// One agent's latest checkpoint, as one line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Headline {
    pub agent: SenatorName,
    pub summary: String,
    pub seq: Seq,
    pub ts: DateTime<Utc>,
    pub branch: Option<String>,
    /// A question was asked after it and is still unanswered: the line may
    /// no longer say where things are.
    pub stale: bool,
}

/// The committee's checkpoints, newest first.
pub fn checkpoint_lines(brief: &Brief) -> Vec<Headline> {
    let mut lines: Vec<_> = brief
        .checkpoints
        .iter()
        .map(|c| Headline {
            agent: c.agent.clone(),
            summary: summary_line(&c.body),
            seq: c.seq,
            ts: c.ts,
            branch: c.branch.clone(),
            stale: brief.open_questions.iter().any(|q| q.seq > c.seq),
        })
        .collect();
    lines.sort_by_key(|line| std::cmp::Reverse(line.seq));
    lines
}

/// The committee's newest checkpoint.
pub fn headline(brief: &Brief) -> Option<Headline> {
    checkpoint_lines(brief).into_iter().next()
}

/// The first line of a checkpoint that says something: a text line before
/// a heading, list markers and emphasis dropped, spaces collapsed.
pub fn summary_line(body: &str) -> String {
    let clean = |line: &str| {
        let line = line.trim_start_matches(['#', '>', ' ', '\t']);
        let line = line
            .strip_prefix("- ")
            .or_else(|| line.strip_prefix("* "))
            .or_else(|| line.strip_prefix("+ "))
            .unwrap_or(line);
        line.replace("**", "")
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
    };
    let lines: Vec<_> = body.lines().filter(|l| !l.trim().is_empty()).collect();
    lines
        .iter()
        .find(|l| !l.trim_start().starts_with('#'))
        .or(lines.first())
        .map(|l| clean(l))
        .unwrap_or_default()
}

const REVEAL: Duration = Duration::from_millis(500);
const SETTLE: Duration = Duration::from_millis(700);
const PEEK: Duration = Duration::from_millis(2500);
const GOLD: &str = "\x1b[0;38;2;245;158;11m";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Item {
    Header(usize),
    ClosedCommittee,
    Session(usize),
    Conference(usize),
    Delegate(usize, usize, Option<usize>),
    Section(&'static str, &'static str),
    /// The folded [`Band::Quiet`] committees, with how many there are.
    Quiet(usize),
    /// The latest checkpoint's line of the committee whose header is this
    /// tile's.
    Subtitle(usize),
    /// What waits on the person, across committees ([`super::brief`]),
    /// in the sidebar's fixed rows under the secretary.
    Inbox,
}

impl Item {
    fn tile(self) -> Option<usize> {
        match self {
            Self::Header(i) | Self::Session(i) | Self::Delegate(_, _, Some(i)) => Some(i),
            _ => None,
        }
    }
}

struct Peek {
    until: Instant,
    committee: String,
    senator: String,
}

pub(super) struct Sidebar {
    pub all: bool,
    pub header: bool,
    pub zoom: bool,
    pub focused: bool,
    pub visible: Option<bool>,
    pub closed_committee: Option<String>,
    collapsed: BTreeSet<String>,
    collapsed_rooms: BTreeSet<ConferenceId>,
    delegate_room: Option<ConferenceId>,
    peek: Option<Peek>,
    new_committees: BTreeMap<String, Instant>,
    new_senators: BTreeMap<String, Instant>,
    /// The quiet committees shown, by the person's choice.
    quiet_open: bool,
    /// Each committee's brief, read in the background: its latest
    /// checkpoint's line under the header, the whole of it in the Brief pane.
    pub(super) briefs: Arc<Mutex<BTreeMap<String, Brief>>>,
    briefs_at: Option<Instant>,
    briefs_task: Option<JoinHandle<()>>,
}

impl Default for Sidebar {
    fn default() -> Self {
        Self {
            all: false,
            header: true,
            zoom: false,
            focused: true,
            visible: None,
            closed_committee: None,
            collapsed: BTreeSet::new(),
            collapsed_rooms: BTreeSet::new(),
            delegate_room: None,
            peek: None,
            new_committees: BTreeMap::new(),
            new_senators: BTreeMap::new(),
            quiet_open: false,
            briefs: Arc::default(),
            briefs_at: None,
            briefs_task: None,
        }
    }
}

/// How often the sidebar reads its committees' checkpoints again.
const BRIEFS_EVERY: Duration = Duration::from_secs(30);

async fn read_brief(source: &TimelineSource, committee: &str) -> anyhow::Result<Brief> {
    let request = crate::ipc::Request::Brief {
        session: crate::ipc::SessionSelector::default(),
        committee: Some(senate_core::CommitteeId::new(committee)?),
    };
    super::brief::call(source, &request).await
}

impl Sidebar {
    pub(super) fn panel_width(cols: u16) -> u16 {
        32.min(cols / 2)
    }

    pub fn width(&self, cols: u16) -> u16 {
        if self.visible.unwrap_or(cols >= 92) {
            Self::panel_width(cols)
        } else {
            0
        }
    }

    pub(super) fn peeking(&self) -> bool {
        self.peek.is_some()
    }

    pub(super) fn note_arrivals(
        &mut self,
        old: &[Tile],
        new: &[Session],
        cols: u16,
        now: Instant,
        conferences: &Conferences,
    ) {
        let committees: BTreeSet<_> = old
            .iter()
            .filter(|t| {
                !t.session.pinned && self.includes(&t.session) && !conferences.ephemeral(&t.session)
            })
            .map(|t| t.session.committee.as_str())
            .collect();
        let senators: BTreeSet<_> = old
            .iter()
            .filter(|t| self.includes(&t.session) && !conferences.ephemeral(&t.session))
            .map(|t| senator_key(&t.session))
            .collect();
        let mut arrival = None;
        for session in new {
            if !self.includes(session) || conferences.ephemeral(session) {
                continue;
            }
            if !session.pinned && !committees.contains(session.committee.as_str()) {
                self.new_committees.insert(session.committee.clone(), now);
                arrival = Some(session);
            }
            if !senators.contains(&senator_key(session)) {
                self.new_senators
                    .insert(senator_key(session).to_owned(), now);
                arrival = Some(session);
            }
        }
        if let Some(session) = arrival
            && self.width(cols) == 0
        {
            self.peek = Some(Peek {
                until: now + PEEK,
                committee: session.committee.clone(),
                senator: senator_key(session).to_owned(),
            });
        }
    }

    pub(super) fn next_tick(&self, now: Instant) -> Option<Duration> {
        let animation = self
            .new_committees
            .values()
            .chain(self.new_senators.values())
            .any(|&start| now.saturating_duration_since(start) < SETTLE);
        if animation {
            Some(FRAME)
        } else if !self.new_committees.is_empty() || !self.new_senators.is_empty() {
            Some(Duration::ZERO)
        } else {
            self.peek
                .as_ref()
                .map(|peek| peek.until.saturating_duration_since(now))
        }
    }

    pub(super) fn expire(&mut self, now: Instant) {
        self.new_committees
            .retain(|_, start| now.saturating_duration_since(*start) < SETTLE);
        self.new_senators
            .retain(|_, start| now.saturating_duration_since(*start) < SETTLE);
        if self.peek.as_ref().is_some_and(|peek| peek.until <= now) {
            self.peek = None;
        }
    }

    pub(super) fn includes(&self, s: &Session) -> bool {
        s.pinned || self.all || s.state != State::Stopped
    }

    fn groups<'a>(
        &self,
        tiles: &'a [Tile],
        conferences: &Conferences,
    ) -> BTreeMap<&'a str, Vec<usize>> {
        let mut groups = BTreeMap::<&str, Vec<usize>>::new();
        for (i, t) in tiles.iter().enumerate() {
            if !t.session.pinned && self.includes(&t.session) && !conferences.ephemeral(&t.session)
            {
                groups.entry(&t.session.committee).or_default().push(i);
            }
        }
        for members in groups.values_mut() {
            members.sort_by_key(|&i| {
                let s = &tiles[i].session;
                sidebar_order_key(s.started_at, &s.key)
            });
        }
        groups
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

impl Viewer {
    /// The sidebar's rows as painted.
    pub(super) fn sidebar_rows(&self) -> Vec<Item> {
        self.sidebar_rows_with(false)
    }

    /// The rows; with `open_quiet`, the quiet committees as if shown, so
    /// moving through the list reaches them (and selecting one shows them).
    fn sidebar_rows_with(&self, open_quiet: bool) -> Vec<Item> {
        let mut rows = Vec::new();
        let mut visible = self.conferences.visible(self.sidebar.all).peekable();
        if visible.peek().is_some() {
            rows.push(Item::Section("联席会议", "CONFERENCES"));
        }
        for (room, summary) in visible {
            rows.push(Item::Conference(room));
            if self.sidebar.collapsed_rooms.contains(&summary.id) {
                continue;
            }
            for (index, seat) in summary.seats.iter().enumerate() {
                if conference::is_delegate(seat) {
                    let tile = self
                        .tiles
                        .iter()
                        .position(|t| conference::matches_delegate(seat, &t.session));
                    rows.push(Item::Delegate(room, index, tile));
                }
            }
        }
        let banded = self.banded_committees();
        let briefs = lock(&self.sidebar.briefs);
        let push = |rows: &mut Vec<Item>, name: &str, members: &[usize], subtitle: bool| {
            rows.push(
                members
                    .first()
                    .map_or(Item::ClosedCommittee, |&i| Item::Header(i)),
            );
            if subtitle
                && let Some(&first) = members.first()
                && briefs
                    .get(name)
                    .and_then(headline)
                    .is_some_and(|h| !h.summary.is_empty())
            {
                rows.push(Item::Subtitle(first));
            }
            if !self.sidebar.collapsed.contains(name) {
                rows.extend(members.iter().copied().map(Item::Session));
            }
        };
        let in_band = |band| banded.iter().filter(move |(_, _, b)| *b == band);
        if in_band(Band::NeedsYou).next().is_some() {
            rows.push(Item::Section("等你处理", "NEEDS YOU"));
            for (name, members, _) in in_band(Band::NeedsYou) {
                push(&mut rows, name, members, true);
            }
        }
        rows.push(Item::Section("委员会", "COMMITTEES"));
        for (name, members, _) in in_band(Band::Focus) {
            push(&mut rows, name, members, true);
        }
        let quiet = in_band(Band::Quiet).count();
        if quiet > 0 {
            rows.push(Item::Quiet(quiet));
            if open_quiet || self.quiet_shown(&banded) {
                for (name, members, _) in in_band(Band::Quiet) {
                    push(&mut rows, name, members, false);
                }
            }
        }
        rows
    }

    /// The committees in name order, each with its members and its band.
    fn banded_committees(&self) -> Vec<(String, Vec<usize>, Band)> {
        let mut groups = self.sidebar.groups(&self.tiles, &self.conferences);
        if let Some(committee) = &self.sidebar.closed_committee {
            groups.entry(committee).or_default();
        }
        let touches: Vec<_> = groups
            .values()
            .map(|members| self.committee_touch(members))
            .collect();
        let bands = working_set(&touches, Utc::now());
        groups
            .into_iter()
            .zip(bands)
            .map(|((name, members), band)| (name.to_owned(), members, band))
            .collect()
    }

    fn committee_touch(&self, members: &[usize]) -> Touch {
        use crate::ipc::AttentionTier;
        let sessions = || members.iter().map(|&i| &self.tiles[i].session);
        Touch {
            needs_you: sessions()
                .any(|s| s.approval.is_some() || s.attention_tier == AttentionTier::NeedsYou),
            live: sessions().any(|s| {
                s.state == State::Working
                    || matches!(
                        s.attention_tier,
                        AttentionTier::Working | AttentionTier::DoneUnread
                    )
            }),
            pinned: false,
            touched: sessions()
                .filter_map(|s| s.attention_since)
                .max()
                .and_then(DateTime::<Utc>::from_timestamp_millis),
        }
    }

    /// The quiet committees are shown: chosen open, or one of them is the
    /// one selected.
    fn quiet_shown(&self, banded: &[(String, Vec<usize>, Band)]) -> bool {
        if self.sidebar.quiet_open {
            return true;
        }
        if self.conferences.room.is_some() || self.sidebar.delegate_room.is_some() {
            return false;
        }
        let selected = self.sidebar.closed_committee.as_deref().or_else(|| {
            self.tiles
                .get(self.focus)
                .filter(|t| !t.session.pinned)
                .map(|t| t.session.committee.as_str())
        });
        selected.is_some_and(|name| {
            banded
                .iter()
                .any(|(n, _, band)| n == name && *band == Band::Quiet)
        })
    }

    /// Read the shown committees' briefs again, at most every
    /// [`BRIEFS_EVERY`], one read at a time, for their checkpoint lines.
    pub(super) fn refresh_briefs(&mut self, now: Instant, cols: u16) {
        let Some(source) = self.timeline_source.clone() else {
            return;
        };
        if self
            .sidebar
            .briefs_task
            .as_ref()
            .is_some_and(|task| !task.is_finished())
            || self
                .sidebar
                .briefs_at
                .is_some_and(|at| now.saturating_duration_since(at) < BRIEFS_EVERY)
        {
            return;
        }
        self.sidebar.briefs_at = Some(now);
        // The Brief shown first, read even when its committee is quiet.
        let shown = self.brief_committee(cols);
        let committees: Vec<String> = shown
            .iter()
            .cloned()
            .chain(
                self.banded_committees()
                    .into_iter()
                    .filter(|(name, _, band)| {
                        !name.is_empty() && *band != Band::Quiet && Some(name) != shown.as_ref()
                    })
                    .map(|(name, _, _)| name),
            )
            .collect();
        let briefs = self.sidebar.briefs.clone();
        let changed = self.changed.clone();
        self.sidebar.briefs_task = Some(tokio::spawn(async move {
            for committee in committees {
                // A committee that cannot be read keeps the line it had.
                let Ok(brief) = read_brief(&source, &committee).await else {
                    continue;
                };
                lock(&briefs).insert(committee, brief);
                changed.notify_one();
            }
        }));
    }

    /// Read the shown Brief now when it has never been read.
    pub(super) fn want_brief(&mut self, now: Instant, cols: u16) {
        if let Some(committee) = self.brief_committee(cols)
            && !lock(&self.sidebar.briefs).contains_key(&committee)
            && self
                .sidebar
                .briefs_task
                .as_ref()
                .is_none_or(|task| task.is_finished())
        {
            self.sidebar.briefs_at = None;
            self.refresh_briefs(now, cols);
        }
    }

    pub(super) fn select_session(&mut self, tile: usize) {
        let delegate = self
            .conferences
            .visible(self.sidebar.all)
            .find_map(|(room, summary)| {
                summary
                    .seats
                    .iter()
                    .position(|seat| conference::matches_delegate(seat, &self.tiles[tile].session))
                    .map(|seat| Item::Delegate(room, seat, Some(tile)))
            });
        self.select(delegate.unwrap_or(Item::Session(tile)));
    }

    fn pinned_item(&self) -> Option<Item> {
        self.tiles
            .iter()
            .position(|t| t.session.pinned)
            .map(Item::Session)
    }

    pub(super) fn group_members(&self) -> Vec<usize> {
        let Some(tile) = self.tiles.get(self.focus) else {
            return vec![];
        };
        if tile.session.pinned
            || self.sidebar.delegate_room.is_some()
            || self.conferences.ephemeral(&tile.session)
        {
            return vec![self.focus];
        }
        self.tiles
            .iter()
            .enumerate()
            .filter(|(_, t)| {
                !t.session.pinned
                    && self.sidebar.includes(&t.session)
                    && t.session.committee == tile.session.committee
                    && !self.conferences.ephemeral(&t.session)
            })
            .map(|(i, _)| i)
            .collect()
    }

    pub(super) fn main_tiles(&self) -> Vec<usize> {
        if self.conferences.room.is_some() {
            return Vec::new();
        }
        if self.sidebar.zoom
            && self
                .tiles
                .get(self.focus)
                .is_some_and(|t| self.sidebar.includes(&t.session))
        {
            vec![self.focus]
        } else {
            self.group_members()
        }
    }

    fn selected_row(&self, item: Item) -> bool {
        if self.gov.inbox {
            return item == Item::Inbox;
        }
        if let Some(room) = &self.conferences.room {
            return matches!(item, Item::Conference(i) if self.conferences.summaries[i].id == room.id);
        }
        if let Some(id) = &self.sidebar.delegate_room {
            return matches!(item, Item::Delegate(i, _, Some(tile))
                if tile == self.focus && &self.conferences.summaries[i].id == id);
        }
        match item {
            Item::ClosedCommittee => self.sidebar.closed_committee.is_some(),
            Item::Header(i) => {
                self.sidebar.header
                    && self.tiles.get(self.focus).is_some_and(|t| {
                        !t.session.pinned && t.session.committee == self.tiles[i].session.committee
                    })
            }
            Item::Session(i) => !self.sidebar.header && self.focus == i,
            _ => false,
        }
    }

    pub(super) fn select(&mut self, item: Item) {
        self.gov.reset_scroll();
        if item == Item::Inbox {
            self.gov.inbox = true;
            self.conferences.room = None;
            return;
        }
        if item.tile().is_some() || matches!(item, Item::Conference(_)) {
            self.gov.inbox = false;
        }
        if let Item::Conference(i) = item {
            self.sidebar.closed_committee = None;
            let id = &self.conferences.summaries[i].id;
            if self
                .conferences
                .room
                .as_ref()
                .is_none_or(|room| &room.id != id)
            {
                self.conferences.room = Some(conference::Room::new(id.clone()));
            }
            return;
        }
        let Some(tile) = item.tile() else { return };
        self.sidebar.closed_committee = None;
        self.conferences.room = None;
        self.sidebar.delegate_room = match item {
            Item::Delegate(room, _, _) => {
                let id = self.conferences.summaries[room].id.clone();
                self.sidebar.collapsed_rooms.remove(&id);
                Some(id)
            }
            _ => None,
        };
        self.focus = tile;
        self.sidebar.header = matches!(item, Item::Header(_));
        self.sidebar.zoom = !self.sidebar.header;
        if !self.sidebar.header {
            self.sidebar
                .collapsed
                .remove(&self.tiles[self.focus].session.committee);
        }
        if matches!(item, Item::Delegate(..)) {
            self.render_mode = RenderMode::Chat;
        }
    }

    pub(super) fn initial(&mut self, preferred: Option<&str>) {
        self.sidebar.closed_committee = None;
        self.conferences.room = None;
        self.sidebar.delegate_room = None;
        let rows = self.sidebar_rows_with(true);
        let first = rows.iter().copied().find(|r| matches!(r, Item::Header(i) if Some(self.tiles[*i].session.committee.as_str()) == preferred));
        if let Some(item) = first.or_else(|| self.pinned_item()).or_else(|| {
            rows.into_iter()
                .find(|item| item.tile().is_some() || matches!(item, Item::Conference(_)))
        }) {
            self.select(item);
        }
    }

    pub(super) fn reconcile_conference_focus(&mut self) {
        if self.sidebar.closed_committee.is_some() || self.gov.inbox {
            return;
        }
        if self.conferences.room.is_some() {
            if self.conferences.selected().is_none_or(|summary| {
                !self.sidebar.all && summary.state == ConferenceState::Adjourned
            }) {
                self.initial(None);
            }
        } else {
            let Some(tile) = self.tiles.get(self.focus) else {
                self.initial(None);
                return;
            };
            let visible_delegate =
                self.conferences
                    .visible(self.sidebar.all)
                    .any(|(_, summary)| {
                        self.sidebar
                            .delegate_room
                            .as_ref()
                            .is_none_or(|id| id == &summary.id)
                            && summary
                                .seats
                                .iter()
                                .any(|seat| conference::matches_delegate(seat, &tile.session))
                    });
            if (self.sidebar.delegate_room.is_some() || self.conferences.ephemeral(&tile.session))
                && !visible_delegate
            {
                self.initial(None);
            } else if self.sidebar.delegate_room.is_none()
                && self.conferences.ephemeral(&tile.session)
            {
                self.select_session(self.focus);
            }
        }
    }

    /// After a session disappears, select its next sibling, or its previous
    /// sibling if it was last. With no visible siblings the header stays selected.
    pub(super) fn keep_committee_focus(&mut self, committee: String, previous: Option<&Session>) {
        let groups = self.sidebar.groups(&self.tiles, &self.conferences);
        if let Some(members) = groups.get(committee.as_str()) {
            let item = if let Some(previous) = previous.filter(|_| !self.sidebar.header) {
                let key = sidebar_order_key(previous.started_at, &previous.key);
                let next = members.partition_point(|&i| {
                    let session = &self.tiles[i].session;
                    sidebar_order_key(session.started_at, &session.key) <= key
                });
                Item::Session(members[next.min(members.len() - 1)])
            } else {
                Item::Header(members[0])
            };
            self.select(item);
        } else {
            self.focus = self.tiles.len();
            self.sidebar.header = true;
            self.sidebar.zoom = false;
            self.sidebar.closed_committee = Some(committee);
        }
    }

    pub(super) fn toggle_group(&mut self) {
        if let Some(t) = self.tiles.get(self.focus) {
            let group = &t.session.committee;
            if !self.sidebar.collapsed.remove(group) {
                self.sidebar.collapsed.insert(group.clone());
            }
        }
    }

    pub(super) fn sidebar_key(
        &mut self,
        key: Key,
        cols: u16,
        count: Option<usize>,
        across: usize,
        page: usize,
    ) {
        let shown = self.sidebar.width(cols) > 0;
        let peeking = self.sidebar.peeking();
        let sidebar_focus = shown && self.sidebar.focused;
        let repeats = count.unwrap_or(1);
        match key {
            Key::Sidebar => {
                self.sidebar.peek = None;
                self.sidebar.visible = Some(!(shown || peeking));
                self.sidebar.focused = !(shown || peeking);
            }
            Key::Pane => {
                self.sidebar.peek = None;
                if !shown {
                    self.sidebar.visible = Some(true);
                    self.sidebar.focused = true;
                } else {
                    self.sidebar.focused = !self.sidebar.focused;
                }
            }
            Key::Secretary => {
                if self.sidebar.peek.take().is_some() {
                    self.sidebar.visible = Some(true);
                }
                self.sidebar.focused = true;
                if let Some(i) = self.tiles.iter().position(|t| t.session.pinned) {
                    self.select(Item::Session(i));
                } else {
                    self.notice = Some(
                        self.locale
                            .pick("本机无托管秘书", "No hosted secretary")
                            .into(),
                    );
                }
            }
            Key::All => {
                self.sidebar.all = !self.sidebar.all;
                self.reconcile_conference_focus();
                if let Some(committee) = self.sidebar.closed_committee.clone() {
                    self.keep_committee_focus(committee, None);
                } else if self.conferences.room.is_none()
                    && self
                        .tiles
                        .get(self.focus)
                        .is_none_or(|t| !self.sidebar.includes(&t.session))
                {
                    if let Some(session) = self.committee_focus().cloned() {
                        self.keep_committee_focus(session.committee.clone(), Some(&session));
                    } else {
                        self.initial(None);
                    }
                }
            }
            Key::G
                if self.last_g.is_none()
                    && self.conferences.room.is_none()
                    && self.sidebar.delegate_room.is_none() =>
            {
                if let Some(tile) = self.tiles.get(self.focus) {
                    self.sidebar.zoom = tile.session.pinned || !self.sidebar.zoom;
                    self.sidebar.header = !self.sidebar.zoom;
                    if self.sidebar.zoom {
                        self.sidebar.collapsed.remove(&tile.session.committee);
                    }
                }
                self.last_g = Some(std::time::Instant::now());
            }
            Key::Right | Key::Left if sidebar_focus => {
                if let Some(summary) = self.conferences.selected() {
                    if key == Key::Left {
                        self.sidebar.collapsed_rooms.insert(summary.id.clone());
                    } else {
                        self.sidebar.collapsed_rooms.remove(&summary.id);
                    }
                } else if let Some(id) = self.sidebar.delegate_room.as_ref()
                    && let Some(i) = self
                        .conferences
                        .summaries
                        .iter()
                        .position(|summary| &summary.id == id)
                {
                    if key == Key::Left {
                        self.sidebar.collapsed_rooms.insert(id.clone());
                        self.select(Item::Conference(i));
                    }
                } else if let Some(t) = self.tiles.get(self.focus)
                    && !t.session.pinned
                {
                    let group = t.session.committee.clone();
                    if key == Key::Left {
                        self.sidebar.collapsed.insert(group);
                        self.sidebar.header = true;
                        self.sidebar.zoom = false;
                    } else {
                        self.sidebar.collapsed.remove(&group);
                    }
                }
            }
            _ => {
                let items = if sidebar_focus {
                    self.pinned_item()
                        .into_iter()
                        .chain([Item::Inbox])
                        .chain(self.sidebar_rows_with(true))
                        .filter(|item| {
                            item.tile().is_some()
                                || matches!(
                                    item,
                                    Item::Conference(_) | Item::ClosedCommittee | Item::Inbox
                                )
                        })
                        .collect::<Vec<_>>()
                } else if self.conferences.room.is_some() {
                    Vec::new()
                } else {
                    self.group_members()
                        .into_iter()
                        .map(Item::Session)
                        .collect()
                };
                if items.is_empty() {
                    return;
                }
                let at = items
                    .iter()
                    .position(|&i| {
                        if sidebar_focus {
                            self.selected_row(i)
                        } else {
                            i.tile() == Some(self.focus)
                        }
                    })
                    .unwrap_or(0);
                let stride = if sidebar_focus { 1 } else { across };
                let last = items.len() - 1;
                let i = match key {
                    Key::G => count.unwrap_or(1).saturating_sub(1),
                    Key::Last => count.map_or(last, |n| n.saturating_sub(1)),
                    Key::Up => at.saturating_sub(stride * repeats),
                    Key::Down => at + stride * repeats,
                    Key::Left => at.saturating_sub(repeats),
                    Key::Right => at + repeats,
                    Key::PageUp => at.saturating_sub(page * repeats),
                    Key::PageDown => at + page * repeats,
                    _ => return,
                }
                .min(last);
                if sidebar_focus {
                    self.select(items[i]);
                } else {
                    let tile = items[i]
                        .tile()
                        .expect("main pane navigation contains only tiles");
                    if key == Key::G {
                        self.sidebar.zoom = self.tiles[tile].session.pinned || !self.sidebar.zoom;
                        self.sidebar.header = !self.sidebar.zoom;
                    }
                    self.focus = tile;
                }
                self.last_g = None;
            }
        }
    }

    pub(super) fn paint_sidebar(&self, frame: &mut Frame, height: u16, width: u16) {
        if width == 0 {
            return;
        }
        let content_width = width - 1;
        let now = Instant::now();
        let cw = usize::from(content_width);
        let pinned = self.pinned_item();
        let groups_map = self.sidebar.groups(&self.tiles, &self.conferences);
        let rows = self.sidebar_rows();
        let groups = self.visible_sidebar_rows(&rows, height);
        let visible_sessions = self
            .tiles
            .iter()
            .filter(|t| {
                self.sidebar.includes(&t.session) && !self.conferences.ephemeral(&t.session)
            })
            .count();

        for row in 0..height {
            let out = frame.region(row, 0);
            match row {
                0 => {
                    let bar_style = if self.sidebar.focused && !self.sidebar.peeking() {
                        "\x1b[0;1;7m"
                    } else {
                        "\x1b[0;2m"
                    };
                    let right = if self.sidebar.all {
                        format!("{} {visible_sessions}", self.locale.pick("全部", "all"))
                    } else {
                        visible_sessions.to_string()
                    };
                    out.push_str(bar_style);
                    erase(out, content_width);
                    paint_lr(out, " Senate", &right, cw, self.widths);
                    out.push_str("\x1b[0m");
                }
                1 => {
                    out.push_str("\x1b[0;2m");
                    erase(out, content_width);
                    out.push_str(&fit_with(
                        self.locale.pick(" 秘书", " SECRETARY"),
                        cw,
                        self.widths,
                    ));
                    out.push_str("\x1b[0m");
                }
                2 => {
                    if let Some(item) = pinned {
                        self.paint_session_row(out, item, 2, content_width, now);
                    } else {
                        out.push_str("\x1b[0;2m");
                        erase(out, content_width);
                        out.push_str(&fit_with(
                            self.locale.pick("   无托管会话", "   No hosted session"),
                            cw,
                            self.widths,
                        ));
                        out.push_str("\x1b[0m");
                    }
                }
                3 => self.paint_inbox_row(out, content_width),
                _ => match groups.get(usize::from(row - 4)).copied() {
                    Some(item @ Item::Header(i)) => {
                        let committee = &self.tiles[i].session.committee;
                        let count = groups_map.get(committee.as_str()).map_or(0, Vec::len);
                        self.paint_header_row(
                            out,
                            committee,
                            count,
                            content_width,
                            now,
                            self.selected_row(item),
                        );
                    }
                    Some(Item::ClosedCommittee) => {
                        let committee = self
                            .sidebar
                            .closed_committee
                            .as_deref()
                            .expect("closed header has a name");
                        self.paint_header_row(out, committee, 0, content_width, now, true);
                    }
                    Some(item @ Item::Session(_)) => {
                        self.paint_session_row(out, item, 3, content_width, now);
                    }
                    Some(Item::Section(zh, en)) => {
                        // Amber only while something waits on the person.
                        out.push_str(if en == "NEEDS YOU" {
                            "\x1b[0;33m"
                        } else {
                            "\x1b[0;2m"
                        });
                        erase(out, content_width);
                        out.push_str(&fit_with(
                            &format!(" {}", self.locale.pick(zh, en)),
                            cw,
                            self.widths,
                        ));
                        out.push_str("\x1b[0m");
                    }
                    Some(Item::Quiet(count)) => {
                        let open = self.quiet_shown(&self.banded_committees());
                        self.paint_quiet_row(out, count, open, content_width);
                    }
                    Some(Item::Subtitle(i)) => {
                        self.paint_subtitle_row(
                            out,
                            &self.tiles[i].session.committee,
                            content_width,
                        );
                    }
                    Some(item) => self.paint_conference_row(out, item, content_width),
                    None => {
                        out.push_str("\x1b[0m");
                        erase(out, content_width);
                    }
                },
            }
            let border = frame.region(row, content_width);
            border.push_str("\x1b[0;2m│\x1b[0m");
        }
    }

    fn visible_sidebar_rows<'a>(&self, rows: &'a [Item], height: u16) -> &'a [Item] {
        let room = usize::from(height.saturating_sub(4));
        let selected = rows.iter().position(|&r| self.selected_row(r)).unwrap_or(0);
        let anchor = self
            .sidebar
            .peek
            .as_ref()
            .and_then(|peek| {
                rows.iter().rposition(|&item| {
                    let Some(i) = item.tile() else { return false };
                    let session = &self.tiles[i].session;
                    match item {
                        Item::Header(_) => session.committee == peek.committee,
                        Item::Session(_) => senator_key(session) == peek.senator,
                        _ => false,
                    }
                })
            })
            .unwrap_or(selected);
        &rows[(anchor + 1).saturating_sub(room).min(rows.len())..]
    }

    pub(super) fn visible_sidebar_width(&self, cols: u16) -> u16 {
        if self.mode == Mode::Grid && self.sidebar.peeking() {
            Sidebar::panel_width(cols)
        } else {
            self.sidebar_width(cols)
        }
    }

    pub(super) fn click_pane(&mut self, row: u16, col: u16, rows: u16, cols: u16) -> Option<Left> {
        if row >= rows.saturating_sub(1) {
            return None;
        }
        if col >= self.visible_sidebar_width(cols) {
            self.sidebar.focused = false;
            let (index, action) = self.clicked_tile((row, col), rows, cols)?;
            self.focus = index;
            self.sidebar.header = false;
            let key = action?;
            let session = &self.tiles[index].session;
            let approval = session.approval.as_ref().filter(|_| !session.state.dim())?;
            if let Key::Open(trigger) = key {
                return self.attach(session.clone(), trigger);
            }
            if approval.is_answerable() {
                return Some(Left::Control(
                    session.clone(),
                    Action::Approve(control::decision(key)?),
                ));
            }
            return None;
        }
        self.sidebar.focused = true;
        let items = self.sidebar_rows();
        let item = match row {
            2 => self.pinned_item(),
            3 => Some(Item::Inbox),
            4.. => self
                .visible_sidebar_rows(&items, rows - 1)
                .get(usize::from(row - 4))
                .copied(),
            _ => None,
        };
        match item {
            Some(Item::Quiet(_)) => self.sidebar.quiet_open = !self.sidebar.quiet_open,
            Some(Item::Subtitle(i)) => self.select(Item::Header(i)),
            Some(item) => self.select(item),
            None => {}
        }
        None
    }

    /// ` Inbox     3`: what waits on the person. The count is shown, in
    /// amber, only when something does: dark otherwise.
    fn paint_inbox_row(&self, out: &mut String, width: u16) {
        let count = self.needs_you().len();
        let selected = self.selected_row(Item::Inbox);
        let sidebar_active = self.sidebar.focused && !self.sidebar.peeking();
        let style = match (selected, sidebar_active) {
            (true, true) => "\x1b[0;1;7m",
            (true, false) | (false, true) => "\x1b[0m",
            (false, false) => "\x1b[0;2m",
        };
        out.push_str(style);
        erase(out, width);
        let cw = usize::from(width);
        let lead = if selected && !sidebar_active {
            "▎"
        } else {
            " "
        };
        let label = format!("{lead}{}", self.locale.pick("收件箱", "Inbox"));
        if count == 0 {
            out.push_str(&fit_with(&label, cw, self.widths));
        } else {
            let badge = format!("{count} ");
            let badge_cols = self.widths.of(&badge);
            if badge_cols + 2 >= cw {
                out.push_str(&fit_with(&label, cw, self.widths));
            } else {
                out.push_str(&fit_with(&label, cw - badge_cols, self.widths));
                if !(selected && sidebar_active) {
                    out.push_str("\x1b[0;33m");
                }
                out.push_str(&badge);
            }
        }
        out.push_str("\x1b[0m");
    }

    /// `▸ 4 quiet`: the folded committees, dim.
    fn paint_quiet_row(&self, out: &mut String, count: usize, open: bool, width: u16) {
        out.push_str("\x1b[0;2m");
        erase(out, width);
        let chevron = if open { "▾" } else { "▸" };
        let label = match self.locale {
            Locale::Zh => format!(" {chevron} {count} 个静默"),
            Locale::En => format!(" {chevron} {count} quiet"),
        };
        out.push_str(&fit_with(&label, usize::from(width), self.widths));
        out.push_str("\x1b[0m");
    }

    /// `   ↳ wired the bands`: the committee's latest checkpoint, dim; `↻`
    /// in amber when a question came after it unanswered.
    fn paint_subtitle_row(&self, out: &mut String, committee: &str, width: u16) {
        out.push_str("\x1b[0;2m");
        erase(out, width);
        let cw = usize::from(width);
        let briefs = lock(&self.sidebar.briefs);
        let Some(line) = briefs.get(committee).and_then(headline) else {
            out.push_str("\x1b[0m");
            return;
        };
        let lead = "   ";
        let mark = if line.stale { "↻" } else { "↳" };
        let used = self.widths.of(lead) + self.widths.of(mark) + 1;
        if used + 1 < cw {
            out.push_str(lead);
            if line.stale {
                out.push_str("\x1b[0;33m");
            }
            out.push_str(mark);
            out.push_str("\x1b[0;2m ");
            out.push_str(&truncate_ellipsis(
                &line.summary,
                cw - used - 1,
                self.widths,
            ));
        }
        out.push_str("\x1b[0m");
    }

    fn paint_conference_row(&self, out: &mut String, item: Item, width: u16) {
        let selected = self.selected_row(item);
        let sidebar_active = self.sidebar.focused && !self.sidebar.peeking();
        let style = match (selected, sidebar_active) {
            (true, true) => "\x1b[0;1;7m",
            (true, false) => "\x1b[0m",
            (false, true) => "\x1b[0m",
            (false, false) => "\x1b[0;2m",
        };
        out.push_str(style);
        erase(out, width);
        let cw = usize::from(width);
        match item {
            Item::Conference(i) => {
                let summary = &self.conferences.summaries[i];
                let arrow = if self.sidebar.collapsed_rooms.contains(&summary.id) {
                    "▸"
                } else {
                    "▾"
                };
                let seated = summary
                    .seats
                    .iter()
                    .filter(|s| matches!(s.status, SeatStatus::Seated { .. }))
                    .count();
                if !selected && sidebar_active {
                    out.push_str("\x1b[1m");
                }
                paint_lr(
                    out,
                    &format!(" {arrow} {}", summary.topic),
                    &format!("{seated}/{}", summary.seats.len()),
                    cw,
                    self.widths,
                );
            }
            Item::Delegate(room, seat, tile) => {
                let summary = &self.conferences.summaries[room];
                let seat = &summary.seats[seat];
                let width = self.widths.of("   ↳");
                if width < cw {
                    out.push_str("   ");
                    if !selected && sidebar_active {
                        out.push_str(
                            tile.map_or("\x1b[0;2m", |i| session_glyph(&self.tiles[i].session).1),
                        );
                    }
                    out.push('↳');
                    out.push_str(style);
                    paint_lr(
                        out,
                        &format!(" {}", conference::seat_name(seat)),
                        conference::stance(summary, seat),
                        cw - width,
                        self.widths,
                    );
                }
            }
            _ => unreachable!("conference painter receives room and delegate rows"),
        }
        out.push_str("\x1b[0m");
    }

    fn paint_header_row(
        &self,
        out: &mut String,
        committee: &str,
        count: usize,
        content_width: u16,
        now: Instant,
        selected: bool,
    ) {
        let cw = usize::from(content_width);
        let collapsed = count == 0 || self.sidebar.collapsed.contains(committee);
        let chevron = if collapsed { "▸" } else { "▾" };
        let label = if committee.is_empty() {
            self.locale.pick("未绑定", "Unbound")
        } else {
            committee
        };
        let count_str = count.to_string();

        let right_w = self.widths.of(&count_str);
        // Layout: " " + chevron(1) + " " + label + gap(>=1) + count + " "
        let prefix = format!(" {chevron} ");
        let prefix_w = self.widths.of(&prefix);
        if prefix_w > cw {
            out.push_str(&fit_with(&prefix, cw, self.widths));
            return;
        }
        let suffix_total = if cw > prefix_w + right_w + 3 {
            right_w + 2 // gap(1) + count + right margin(1)
        } else {
            0
        };
        let name_budget = cw.saturating_sub(prefix_w + suffix_total);
        let arrival = self.sidebar.new_committees.get(committee);
        let name = reveal_name(
            label,
            name_budget,
            self.widths,
            arrival.map(|&start| now.saturating_duration_since(start)),
        );
        let gap = if suffix_total > 0 {
            cw.saturating_sub(prefix_w + name.width + right_w + 1)
        } else {
            cw.saturating_sub(prefix_w + name.width)
        };

        let sidebar_active = self.sidebar.focused && !self.sidebar.peeking();
        if selected && sidebar_active {
            let style = "\x1b[0;1;7m";
            out.push_str(style);
            erase(out, content_width);
            out.push_str(&prefix);
            name.paint(out, style);
            out.extend(std::iter::repeat_n(' ', gap));
            if suffix_total > 0 {
                out.push_str(&count_str);
                out.push(' ');
            }
            out.push_str("\x1b[0m");
        } else if selected {
            // Unfocused sidebar: quiet non-reverse anchor instead of muddy dim-reverse.
            out.push_str("\x1b[0m");
            erase(out, content_width);
            out.push_str("\x1b[0;2m");
            if let Some(rest) = prefix.strip_prefix(' ') {
                out.push('▎');
                out.push_str(rest);
            } else {
                out.push_str(&prefix);
            }
            out.push_str("\x1b[0m");
            name.paint(out, "\x1b[0m");
            out.push_str("\x1b[0;2m");
            out.extend(std::iter::repeat_n(' ', gap));
            if suffix_total > 0 {
                out.push_str(&count_str);
                out.push(' ');
            }
            out.push_str("\x1b[0m");
        } else if !sidebar_active {
            // Unfocused sidebar: uniform grayscale dim so the focused pane stands out.
            out.push_str("\x1b[0;2m");
            erase(out, content_width);
            out.push_str(&prefix);
            name.paint(out, "\x1b[0;2m");
            out.extend(std::iter::repeat_n(' ', gap));
            if suffix_total > 0 {
                out.push_str(&count_str);
                out.push(' ');
            }
            out.push_str("\x1b[0m");
        } else {
            out.push_str("\x1b[0m");
            erase(out, content_width);
            out.push_str("\x1b[0;2m");
            out.push_str(&prefix);
            out.push_str("\x1b[0;1m");
            name.paint(out, "\x1b[0;1m");
            out.push_str("\x1b[0;2m");
            out.extend(std::iter::repeat_n(' ', gap));
            if suffix_total > 0 {
                out.push_str(&count_str);
                out.push(' ');
            }
            out.push_str("\x1b[0m");
        }
    }

    fn paint_session_row(
        &self,
        out: &mut String,
        item: Item,
        indent: usize,
        content_width: u16,
        now: Instant,
    ) {
        let cw = usize::from(content_width);
        let idx = item.tile().expect("session row has a tile");
        let s = &self.tiles[idx].session;
        let selected = self.selected_row(item);
        let active = self.focus == idx;
        let approval = s.approval.is_some();

        let (glyph, glyph_color) = session_glyph(s);
        let raw_name = s.alias.rsplit("::").next().unwrap_or(&s.alias);
        let tag = session_tag(s, self.locale);

        // Layout: indent + glyph(1) + " " + name + gap(>=1) + tag + " "
        let glyph_w = self.widths.of(glyph);
        let prefix_w = indent + glyph_w + 1;
        if prefix_w > cw {
            out.push_str(&fit_with(
                &format!("{}{glyph} ", " ".repeat(indent)),
                cw,
                self.widths,
            ));
            return;
        }
        let tag_w = self.widths.of(tag);
        let show_tag = !tag.is_empty() && cw > prefix_w + tag_w + 4;
        let right_reserve = if show_tag { tag_w + 2 } else { 1 };
        let name_budget = cw.saturating_sub(prefix_w + right_reserve);
        let arrival = self.sidebar.new_senators.get(senator_key(s));
        let name = reveal_name(
            raw_name,
            name_budget,
            self.widths,
            arrival.map(|&start| now.saturating_duration_since(start)),
        );
        let gap = if show_tag {
            cw.saturating_sub(prefix_w + name.width + tag_w + 1)
        } else {
            cw.saturating_sub(prefix_w + name.width)
        };

        let sidebar_active = self.sidebar.focused && !self.sidebar.peeking();
        if selected && sidebar_active {
            let style = if approval {
                "\x1b[0;1;7;33m"
            } else {
                "\x1b[0;1;7m"
            };
            out.push_str(style);
            erase(out, content_width);
            out.extend(std::iter::repeat_n(' ', indent));
            out.push_str(glyph);
            out.push(' ');
            name.paint(out, style);
            out.extend(std::iter::repeat_n(' ', gap));
            if show_tag {
                out.push_str(tag);
                out.push(' ');
            }
            out.push_str("\x1b[0m");
        } else if selected {
            // Unfocused sidebar: quiet left marker + non-reverse text so focus
            // stays unmistakably on the main pane without muddy dim-reverse.
            out.push_str("\x1b[0m");
            erase(out, content_width);
            if indent > 0 {
                out.push_str("\x1b[0;2m▎");
                out.extend(std::iter::repeat_n(' ', indent - 1));
            }
            let style = if approval { "\x1b[0;33m" } else { "\x1b[0m" };
            out.push_str(style);
            out.push_str(glyph);
            out.push(' ');
            name.paint(out, style);
            out.push_str("\x1b[0;2m");
            out.extend(std::iter::repeat_n(' ', gap));
            if show_tag {
                out.push_str(tag);
                out.push(' ');
            }
            out.push_str("\x1b[0m");
        } else if !sidebar_active {
            // Unfocused sidebar: grayscale dim for all non-selected rows.
            let style = if approval {
                "\x1b[0;2;33m"
            } else {
                "\x1b[0;2m"
            };
            out.push_str(style);
            erase(out, content_width);
            out.extend(std::iter::repeat_n(' ', indent));
            out.push_str(glyph);
            out.push(' ');
            name.paint(out, style);
            out.extend(std::iter::repeat_n(' ', gap));
            if show_tag {
                out.push_str(tag);
                out.push(' ');
            }
            out.push_str("\x1b[0m");
        } else {
            out.push_str("\x1b[0m");
            erase(out, content_width);
            out.extend(std::iter::repeat_n(' ', indent));
            out.push_str(glyph_color);
            out.push_str(glyph);
            let name_style = if approval {
                "\x1b[0;1;33m"
            } else if active {
                "\x1b[0;1m"
            } else if s.state.dim() {
                "\x1b[0;2m"
            } else {
                "\x1b[0m"
            };
            out.push_str(name_style);
            out.push(' ');
            name.paint(out, name_style);
            if show_tag {
                out.push_str("\x1b[0;2m");
                out.extend(std::iter::repeat_n(' ', gap));
                if tag == "♛" {
                    out.push_str(GOLD);
                }
                out.push_str(tag);
                out.push(' ');
            } else {
                out.push_str("\x1b[0m");
                out.extend(std::iter::repeat_n(' ', gap));
            }
            out.push_str("\x1b[0m");
        }
    }
}

fn senator_key(session: &Session) -> &str {
    if session.primary.is_empty() {
        &session.key
    } else {
        &session.primary
    }
}

struct RevealedName {
    text: String,
    width: usize,
    widths: Widths,
    age: Option<Duration>,
}

fn reveal_name(text: &str, budget: usize, widths: Widths, age: Option<Duration>) -> RevealedName {
    let age = age.filter(|&age| age < SETTLE);
    let star = widths.of(" ✦");
    let reserve = if age.is_some() && budget > star {
        star
    } else {
        0
    };
    let text = truncate_ellipsis(text, budget - reserve, widths);
    let width = widths.of(&text) + reserve;
    RevealedName {
        text,
        width,
        widths,
        age,
    }
}

impl RevealedName {
    fn paint(&self, out: &mut String, style: &str) {
        let Some(age) = self.age else {
            out.push_str(&self.text);
            return;
        };
        let (visible, gradient_from) = if age < REVEAL {
            (
                (self.width * age.as_millis() as usize).div_ceil(REVEAL.as_millis() as usize),
                0,
            )
        } else {
            let settled = self.width * (age - REVEAL).as_millis() as usize
                / (SETTLE - REVEAL).as_millis() as usize;
            (self.width, settled)
        };
        let mut cols = 0;
        for ch in self.text.chars() {
            let w = self.widths.of(ch.encode_utf8(&mut [0; 4]));
            if cols + w > visible {
                break;
            }
            if cols >= gradient_from {
                let (r, g, b) = reveal_color(cols, self.widths.of(&self.text));
                let _ = write!(out, "\x1b[27;38;2;{r};{g};{b}m");
            }
            out.push(ch);
            cols += w;
        }
        let room = self.width.saturating_sub(cols);
        if age >= REVEAL && room >= self.widths.of(" ✦") {
            out.push_str(GOLD);
            out.push_str(" ✦");
            out.push_str(style);
            out.extend(std::iter::repeat_n(' ', room - self.widths.of(" ✦")));
        } else {
            out.push_str(style);
            out.extend(std::iter::repeat_n(' ', room));
        }
    }
}

fn reveal_color(col: usize, width: usize) -> (u8, u8, u8) {
    let stops = [[56, 189, 248], [168, 85, 247], [245, 158, 11]];
    let span = width.saturating_sub(1).max(1);
    let position = (col * 2).min(span * 2);
    let segment = usize::from(position >= span);
    let mix = position - segment * span;
    let [r, g, b] = std::array::from_fn(|i| {
        ((stops[segment][i] * (span - mix) + stops[segment + 1][i] * mix) / span) as u8
    });
    (r, g, b)
}

fn session_glyph(s: &Session) -> (&'static str, &'static str) {
    if s.approval.is_some() || s.attention_tier == crate::ipc::AttentionTier::NeedsYou {
        return ("!", "\x1b[0;1;33m");
    }
    if s.attention_tier == crate::ipc::AttentionTier::DoneUnread {
        return ("●", "\x1b[0;1;36m");
    }
    match s.state {
        State::Working => ("●", "\x1b[0;32m"),
        State::Running => ("●", "\x1b[0;34m"),
        State::Idle => ("○", "\x1b[0;2m"),
        State::Sleep(_) | State::Paused => ("◌", "\x1b[0;2m"),
        State::Stopped => ("·", "\x1b[0;2m"),
    }
}

fn session_tag(s: &Session, locale: Locale) -> &'static str {
    match s.state {
        State::Sleep(_) | State::Stopped | State::Paused => s.state.label(locale),
        _ if s.chair => "♛",
        _ if s.secretary && !s.pinned => locale.pick("秘书", "sec"),
        _ => "",
    }
}

fn paint_lr(out: &mut String, left: &str, right: &str, width: usize, widths: Widths) {
    let rw = widths.of(right);
    if width > rw + 3 {
        let left_fit = truncate_ellipsis(left, width - rw - 2, widths);
        let lw = widths.of(&left_fit);
        let gap = width.saturating_sub(lw + rw + 1);
        out.push_str(&left_fit);
        out.extend(std::iter::repeat_n(' ', gap));
        out.push_str(right);
        out.push(' ');
    } else {
        out.push_str(&fit_with(left, width, widths));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::approvals::Decision;

    fn row(name: &str, committee: &str, state: State) -> Session {
        Session {
            key: name.into(),
            primary: name.into(),
            alias: name.into(),
            title: name.into(),
            committee: committee.into(),
            attention_tier: match state {
                State::Sleep(_) | State::Stopped | State::Paused => {
                    crate::ipc::AttentionTier::Inactive
                }
                State::Working => crate::ipc::AttentionTier::Working,
                _ => crate::ipc::AttentionTier::Idle,
            },
            state,
            tty: PathBuf::from(format!("/no-host/{name}/tty")),
            ..Session::default()
        }
    }

    fn viewer() -> Viewer {
        let mut v = Viewer::new(Mode::Grid, None);
        v.list(vec![
            Session {
                pinned: true,
                secretary: true,
                ..row("desk", "office", State::Stopped)
            },
            Session {
                started_at: chrono::DateTime::from_timestamp(10, 0),
                ..row("first", "build", State::Idle)
            },
            Session {
                started_at: chrono::DateTime::from_timestamp(20, 0),
                ..row("second", "build", State::Paused)
            },
            Session {
                started_at: chrono::DateTime::from_timestamp(30, 0),
                ..row("archived", "build", State::Stopped)
            },
            Session {
                attached: true,
                ..row("peer", "review", State::Working)
            },
        ]);
        v.initial(Some("build"));
        v
    }
    #[tokio::test]
    async fn sidebar_orders_by_spawn_time_across_status_changes() {
        let mut v = Viewer::new(Mode::Grid, None);
        let timed = |id, seconds| Session {
            started_at: chrono::DateTime::from_timestamp(seconds, 0),
            ..row(id, "build", State::Idle)
        };
        let mut sessions = vec![
            row("missing", "build", State::Idle),
            timed("a-newer", 20),
            timed("z-oldest", 10),
            timed("b-newer", 20),
        ];
        sessions[1].chair = true;
        v.list(sessions.clone());
        let order = |v: &Viewer| {
            v.sidebar.groups(&v.tiles, &v.conferences)["build"]
                .iter()
                .map(|&i| v.tiles[i].session.key.clone())
                .collect::<Vec<_>>()
        };
        assert_eq!(order(&v), ["z-oldest", "a-newer", "b-newer", "missing"]);

        sessions[3].state = State::Working;
        sessions[3].attention_tier = crate::ipc::AttentionTier::NeedsYou;
        sessions[3].attention_since = Some(30);
        sessions[2].state = State::Paused;
        sessions.push(timed("just-spawned", 30));
        sessions.reverse();
        v.list(sessions);
        assert_eq!(
            order(&v),
            ["z-oldest", "a-newer", "b-newer", "just-spawned", "missing"]
        );
    }

    #[tokio::test]
    async fn closing_sessions_keeps_focus_inside_their_committee() {
        let mut v = viewer();
        v.select(Item::Session(1));
        let mut sessions: Vec<_> = v.tiles.iter().map(|t| t.session.clone()).collect();
        sessions[1].state = State::Stopped;
        v.list(sessions.clone());
        assert_eq!(v.tiles[v.focus].session.key, "second");

        sessions.retain(|s| s.key != "second");
        v.list(sessions.clone());
        assert!(v.selected_row(Item::ClosedCommittee));
        assert!(v.selected_session_index().is_none());
        assert!(v.main_tiles().is_empty());
        assert!(v.paint(30, 120).contains("All sessions in build closed"));
        v.locale = Locale::Zh;
        assert!(v.paint(30, 120).contains("build 的会话已全部关闭"));

        v.list(sessions.clone());
        assert!(v.selected_row(Item::ClosedCommittee));
        sessions.push(row("fresh", "build", State::Running));
        v.list(sessions);
        assert_eq!(v.tiles[v.focus].session.key, "fresh");
        assert!(v.sidebar.header);
        assert!(v.sidebar.closed_committee.is_none());
    }

    fn key(v: &mut Viewer, bytes: &[u8]) -> Option<Left> {
        v.input(&mut bytes.to_vec(), 30, 120).1
    }

    #[tokio::test]
    async fn pin_group_zoom_filter_and_sidebar_change_independently() {
        let mut v = viewer();
        v.render_mode = RenderMode::Terminal;
        assert_eq!(v.main_tiles(), [1, 2]);
        let grid = v.paint(30, 120);
        assert!(grid.contains("SECRETARY") && grid.contains("desk") && grid.contains("stopped"));
        assert!(grid.contains("peer") && grid.contains("●"));
        assert!(!grid.contains("attached"));
        assert!(!grid.contains("archived"));
        assert!(!grid.contains("peer working"));
        // The committee's header shows its Brief, not its tiles.
        assert!(grid.contains("· Brief"));
        assert_eq!(*v.tiles[1].fit.as_ref().unwrap().borrow(), None);
        key(&mut v, b"j");
        v.paint(30, 120);
        assert_eq!(v.main_tiles(), [1]);
        assert_eq!(*v.tiles[1].fit.as_ref().unwrap().borrow(), Some((28, 88)));
        key(&mut v, b"g");
        assert_eq!(v.main_tiles(), [1, 2]);
        key(&mut v, b"A");
        assert_eq!(v.main_tiles(), [1, 2, 3]);
        key(&mut v, b"A");
        assert_eq!(v.main_tiles(), [1, 2]);
        key(&mut v, b"h");
        assert!(v.sidebar.header);
        assert!(
            !v.sidebar_rows()
                .iter()
                .any(|r| matches!(r, Item::Session(1)))
        );
        key(&mut v, b"l");
        assert!(
            v.sidebar_rows()
                .iter()
                .any(|r| matches!(r, Item::Session(1)))
        );
        key(&mut v, b"b");
        assert!(!v.paint(30, 120).contains("SECRETARY"));
        assert_eq!(*v.tiles[1].fit.as_ref().unwrap().borrow(), Some((28, 59)));
        assert_eq!(Sidebar::default().width(70), 0);
        assert_eq!(Sidebar::default().width(120), 32);
        key(&mut v, b"s");
        assert_eq!(v.main_tiles(), [0]);
        assert!(
            matches!(key(&mut v,b"\r"),Some(Left::Attach(s,_)) if s.pinned && s.state==State::Stopped)
        );
        assert!(matches!(key(&mut v,b"r"),Some(Left::Control(s,Action::Restore)) if s.pinned));
    }

    #[tokio::test]
    async fn sidebar_layout_aligns_hierarchy_glyphs_and_right_tags() {
        let mut v = Viewer::new(Mode::Grid, None);
        v.list(vec![
            Session {
                pinned: true,
                secretary: true,
                chair: true,
                ..row("secretary", "office", State::Running)
            },
            Session {
                chair: true,
                ..row(
                    "commons-knowledge",
                    "commons-remote-knowledge",
                    State::Running,
                )
            },
            Session {
                chair: true,
                ..row("release-maintainer", "ludo-ios-release", State::Idle)
            },
            Session {
                chair: true,
                ..row("main", "mobile-e2e", State::Working)
            },
            Session {
                chair: true,
                ..row("senate-main", "senate", State::Idle)
            },
        ]);
        v.sidebar.collapsed.insert("senate".into());
        v.initial(Some("mobile-e2e"));

        let mut parser = vt100::Parser::new(
            std::num::NonZeroU16::new(16).unwrap(),
            std::num::NonZeroU16::new(120).unwrap(),
            0,
        );
        let painted = v.paint(16, 120);
        assert!(painted.contains(&format!("{GOLD}♛")));
        parser.process(painted.as_bytes());
        let screen = parser.screen();
        let side = |r: u16| -> String {
            (0..32)
                .map(|c| {
                    let s = screen.cell(r, c).map_or("", |cell| cell.contents());
                    if s.is_empty() { " " } else { s }
                })
                .collect::<String>()
        };
        assert_eq!(side(0), " Senate                      5 │");
        assert_eq!(side(1), " SECRETARY                     │");
        assert_eq!(side(2), "  ● secretary               ♛  │");
        assert_eq!(side(3), " Inbox                         │");
        assert_eq!(side(4), " COMMITTEES                    │");
        assert_eq!(side(5), " ▾ commons-remote-knowledge  1 │");
        assert_eq!(side(6), "   ● commons-knowledge      ♛  │");
        assert_eq!(side(7), " ▾ ludo-ios-release          1 │");
        assert_eq!(side(8), "   ○ release-maintainer     ♛  │");
        assert_eq!(side(9), " ▾ mobile-e2e                1 │");
        assert_eq!(side(10), "   ● main                   ♛  │");
        // Three committees by recency (none touched yet): the fourth is quiet.
        assert_eq!(side(11), " ▸ 1 quiet                     │");
    }

    #[test]
    fn the_working_set_puts_what_waits_on_top_and_folds_the_rest() {
        let now = Utc::now();
        let ago = |hours| Some(now - chrono::TimeDelta::hours(hours));
        let touch = |touched| Touch {
            touched,
            ..Touch::default()
        };
        let touches = [
            Touch {
                needs_you: true,
                ..touch(ago(400))
            },
            touch(ago(1)),
            touch(ago(2)),
            touch(ago(3)),
            touch(ago(4)),
            touch(ago(5)),
            touch(ago(100)),
            Touch {
                pinned: true,
                ..touch(None)
            },
            Touch {
                live: true,
                ..touch(ago(300))
            },
            touch(None),
        ];
        assert_eq!(
            working_set(&touches, now),
            [
                Band::NeedsYou,
                Band::Focus,
                Band::Focus,
                Band::Focus,
                Band::Focus,
                // The fifth most recent, within a day.
                Band::Focus,
                // Sixth, and days old.
                Band::Quiet,
                Band::Focus,
                Band::Focus,
                Band::Quiet,
            ]
        );
        // Days away: the three most recent still make the working set.
        let away = [
            touch(ago(50)),
            touch(ago(60)),
            touch(ago(70)),
            touch(ago(80)),
        ];
        assert_eq!(
            working_set(&away, now),
            [Band::Focus, Band::Focus, Band::Focus, Band::Quiet]
        );
    }

    #[test]
    fn a_checkpoint_line_is_its_first_words_and_stale_under_a_newer_question() {
        assert_eq!(
            summary_line("# Progress\n\n- **wired** the   bands\n- more"),
            "wired the bands"
        );
        assert_eq!(summary_line("## Only a heading"), "Only a heading");
        assert_eq!(summary_line("plain line\nsecond"), "plain line");
        assert_eq!(summary_line("  \n"), "");

        let brief: Brief = serde_json::from_value(serde_json::json!({
            "committee": "build",
            "head": 9,
            "checkpoints": [
                {"seq": 3, "ts": "2026-01-01T00:00:00Z", "agent": "old", "body": "first pass"},
                {"seq": 7, "ts": "2026-01-02T00:00:00Z", "agent": "new", "body": "# P\nbands wired",
                 "branch": "feat/x"}
            ],
            "open_questions": [
                {"seq": 5, "ts": "2026-01-01T12:00:00Z", "from": "person::wendell", "body": "why?"}
            ]
        }))
        .unwrap();
        let lines = checkpoint_lines(&brief);
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0].summary, "bands wired");
        assert_eq!(lines[0].branch.as_deref(), Some("feat/x"));
        assert!(!lines[0].stale, "the question came before it");
        assert!(lines[1].stale, "an unanswered question came after it");
        assert_eq!(headline(&brief).unwrap().seq, Seq(7));
    }

    #[tokio::test]
    async fn the_sidebar_bands_committees_and_shows_quiet_ones_when_one_is_chosen() {
        let mut v = Viewer::new(Mode::Grid, None);
        let now = Utc::now().timestamp_millis();
        let at = |name: &str, committee: &str, hours_ago: i64| Session {
            attention_since: Some(now - hours_ago * 3_600_000),
            ..row(name, committee, State::Idle)
        };
        v.list(vec![
            at("a", "alpha", 100),
            at("b", "beta", 1),
            at("c", "gamma", 2),
            at("d", "delta", 3),
            Session {
                attention_tier: crate::ipc::AttentionTier::NeedsYou,
                ..at("e", "omega", 200)
            },
        ]);
        v.initial(Some("beta"));
        let mut brief = Brief::from_events(
            senate_core::CommitteeId::new("beta").unwrap(),
            std::iter::empty::<&senate_core::Event>(),
        );
        brief.checkpoints.push(senate_core::brief::BriefCheckpoint {
            seq: Seq(4),
            ts: Utc::now(),
            agent: "b".parse().unwrap(),
            body: "wired the bands".into(),
            refs: None,
            branch: None,
            commit: None,
            pushed: None,
            trigger: None,
        });
        brief
            .open_questions
            .push(senate_core::brief::BriefQuestion {
                seq: Seq(5),
                ts: Utc::now(),
                from: "senator::wendell".parse().unwrap(),
                to: vec![],
                intended: None,
                body: "still wired?".into(),
            });
        lock(&v.sidebar.briefs).insert("beta".into(), brief);
        let names = |v: &Viewer| {
            v.sidebar_rows()
                .into_iter()
                .map(|item| match item {
                    Item::Header(i) => format!("[{}]", v.tiles[i].session.committee),
                    Item::Session(i) => v.tiles[i].session.key.clone(),
                    Item::Section(_, en) => en.to_owned(),
                    Item::Quiet(n) => format!("{n} quiet"),
                    Item::Subtitle(_) => "↳".to_owned(),
                    _ => "?".to_owned(),
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(
            names(&v),
            [
                "NEEDS YOU",
                "[omega]",
                "e",
                "COMMITTEES",
                "[beta]",
                "↳",
                "b",
                "[delta]",
                "d",
                "[gamma]",
                "c",
                "1 quiet"
            ]
        );
        let painted = v.paint(30, 120);
        assert!(painted.contains("wired the bands") && painted.contains("↻"));
        assert!(painted.contains("1 quiet"));

        // Moving down from the last Focus committee reaches the quiet one,
        // and choosing it shows the quiet band; leaving folds it again.
        let alpha = v
            .tiles
            .iter()
            .position(|t| t.session.committee == "alpha")
            .unwrap();
        v.select(Item::Header(alpha));
        assert!(names(&v).ends_with(&["1 quiet".to_owned(), "[alpha]".into(), "a".into()]));
        let beta = v
            .tiles
            .iter()
            .position(|t| t.session.committee == "beta")
            .unwrap();
        v.select(Item::Header(beta));
        assert_eq!(names(&v).last().map(String::as_str), Some("1 quiet"));
        v.sidebar.quiet_open = true;
        assert_eq!(names(&v).last().map(String::as_str), Some("a"));
    }

    #[tokio::test]
    async fn secretary_peek_reveals_arrivals_and_respects_focus_and_expiry() {
        let mut v = Viewer::new(Mode::Grid, None);
        v.sidebar.visible = Some(false);
        v.sidebar.focused = false;
        let existing = row("existing", "alpha", State::Running);
        let newcomer = row("worker", "beta", State::Running);
        v.list(vec![existing.clone()]);
        let now = Instant::now();

        // Default-off, and merely opening the composer does not start work.
        v.sync(vec![existing.clone(), newcomer.clone()], 100, now);
        assert!(!v.sidebar.peeking());
        v.secretary_peek = true;
        v.open_secretary();
        v.sync(vec![existing.clone()], 100, now);
        v.sync(vec![existing.clone(), newcomer.clone()], 100, now);
        assert!(!v.sidebar.peeking());

        struct PendingSecretary;
        impl SecretaryBridge for PendingSecretary {
            fn ask(
                &self,
                _prompt: SecretaryPrompt,
                _updates: tokio::sync::mpsc::UnboundedSender<SecretaryUpdate>,
            ) -> SecretaryCall<'_> {
                Box::pin(std::future::pending())
            }

            fn open_session(&self) -> SecretaryCall<'_> {
                Box::pin(async { Ok(()) })
            }
        }
        v.list(vec![existing.clone()]);
        v.configure_secretary(SecretaryOptions {
            bridge: Some(Arc::new(PendingSecretary)),
            initial_secretary_prompt: Some("Set up a project".into()),
            secretary_peek: false,
        });
        v.sync(vec![existing.clone(), newcomer.clone()], 100, now);
        assert!(
            !v.sidebar.peeking(),
            "an active Secretary respects the opt-in"
        );

        v.secretary_peek = true;
        v.list(vec![existing.clone()]);
        v.sync(vec![existing, newcomer.clone()], 100, now);
        assert!(v.sidebar.peeking());
        assert!(!v.sidebar.focused);
        assert_eq!(
            v.sidebar.width(100),
            0,
            "a peek does not change tile geometry"
        );
        assert_eq!(v.sidebar.next_tick(now), Some(FRAME));
        assert!(v.sidebar.new_committees.contains_key("beta"));
        assert!(v.sidebar.new_senators.contains_key(senator_key(&newcomer)));
        let another = row("another", "beta", State::Running);
        v.sidebar.note_arrivals(
            &v.tiles,
            &[another],
            100,
            now + Duration::from_secs(1),
            &v.conferences,
        );
        v.sidebar.expire(now + PEEK);
        assert!(v.sidebar.peeking(), "the most recent arrival extended it");
        v.sidebar.expire(now + PEEK + Duration::from_secs(1));
        assert!(!v.sidebar.peeking());
        assert_eq!(
            v.sidebar.next_tick(now + PEEK + Duration::from_secs(1)),
            None
        );
        v.sidebar
            .note_arrivals(&v.tiles[..1], &[newcomer], 100, now, &v.conferences);
        v.sidebar_key(Key::Pane, 100, None, 1, 1);
        assert!(v.sidebar.focused);
        v.sidebar.expire(now + PEEK);
        assert_eq!(v.sidebar.width(100), 32, "focusing pins the sidebar");
    }

    #[test]
    fn arrival_reveal_progresses_by_display_columns_and_settles() {
        let widths = Widths::measured([1, 1, 1]);
        let draw = |age| {
            let name = reveal_name("新senator", 20, widths, Some(Duration::from_millis(age)));
            let mut out = String::new();
            name.paint(&mut out, "\x1b[0m");
            out
        };
        assert!(!draw(0).contains('新'));
        assert!(draw(250).contains("\x1b[27;38;2;56;189;248m新"));
        assert!(!draw(250).contains('r'));
        let settled = draw(500);
        assert!(settled.contains("\x1b[27;38;2;245;158;11mr"));
        assert!(settled.contains(" ✦"));
        assert_eq!(draw(700), "新senator");
        assert_eq!(reveal_color(4, 9), (168, 85, 247));
    }

    #[tokio::test]
    async fn prompts_hold_their_session_and_request_when_the_inventory_moves() {
        let mut v = viewer();
        v.tiles[1].session.approval = Some(Approval::Request {
            id: "42".into(),
            summary: "cargo fmt".into(),
        });
        key(&mut v, b"j");
        key(&mut v, b"x");
        assert!(v.paint(30, 120).contains("Stop first (checkpoint first)?"));
        assert!(key(&mut v, b"\r").is_none());
        assert!(v.prompt.is_none());
        assert!(matches!(key(&mut v,b"xy"),Some(Left::Control(s,Action::Stop)) if s.key=="first"));
        for (bytes, decision) in [
            (b"1", Decision::Allow),
            (b"2", Decision::AllowForSession),
            (b"d", Decision::Deny),
        ] {
            key(&mut v, b"a");
            assert!(v.paint(30, 120).contains("cargo fmt"));
            v.focus = 2;
            assert!(
                matches!(key(&mut v,bytes),Some(Left::Control(s,Action::Approve(d))) if s.key=="first" && d==decision)
            );
            v.focus = 1;
        }
        key(&mut v, b"a");
        assert!(key(&mut v, b"\x1b").is_none());
        assert!(v.prompt.is_none());
        key(&mut v, b"j");
        assert!(
            matches!(key(&mut v,b"r"),Some(Left::Control(s,Action::Restore)) if s.state==State::Paused)
        );
    }

    #[tokio::test]
    async fn finder_reveals_hidden_rows_and_groups_and_main_navigation_stays_in_group() {
        let mut v = viewer();
        key(&mut v, b"/archived\t");
        assert!(v.sidebar.all);
        assert_eq!(v.main_tiles(), [3]);
        key(&mut v, b"/review\r");
        assert!(v.sidebar.header);
        assert_eq!(v.main_tiles(), [4]);
        key(&mut v, b"gg");
        assert_eq!(v.focus, 0);
        v.initial(Some("build"));
        key(&mut v, b"\tl");
        assert_eq!(v.focus, 2);
        assert!(!v.sidebar.focused);
        key(&mut v, b"G");
        assert_eq!(v.focus, 3);
        key(&mut v, b"gg");
        assert_eq!(v.focus, 1);
        key(&mut v, b"\tG");
        assert_eq!(v.focus, 4);
        v.locale = Locale::Zh;
        key(&mut v, b"?");
        assert!(v.paint(30, 120).contains("折叠或展开"));
    }
}
