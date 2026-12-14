//! The Proposal reader: one open proposal read whole in the main pane of
//! `senate watch`, over the Inbox list, and voted on there.
//!
//! Enter on a `§` row of the Inbox reads the proposal from the daemon
//! (`proposal_get`) and shows it as the command line's `senate proposal
//! show` does ([`super::governance::proposal_markdown`]): `#seq`, the
//! revision and its short id, the author, the effect, the resolution, a
//! standing order's terms with its prompt whole, then the Markdown body.
//!
//! | key | does |
//! | --- | --- |
//! | `↑` `↓`, `k` `j`, wheel | scroll |
//! | PgUp / PgDn | scroll a page |
//! | `a` | approve the revision shown (press again to confirm) |
//! | `x`, `r` | reject the revision shown (press again to confirm) |
//! | Esc, Backspace, `q` | back to the Inbox list (Esc first cancels a confirmation) |
//!
//! A vote always names the revision on screen (`expected_revision`): one
//! made after the first press is refused here, and one made after the
//! person read it is refused by the server (409), whereupon the reader
//! reads the proposal again. `a` on an Inbox row never approves from the
//! list: it opens the reader, asking to confirm only when the proposal was
//! already read whole at that revision.

use std::sync::atomic::{AtomicBool, Ordering};

use super::brief::{NeedsYou, call, call_within, lock, markdown};
use super::*;
use senate_core::api::{ProposalAction, ProposalDetail, ResolveProposalResponse};
use senate_core::{CommitteeId, EventId, ProposalState, Seq};

/// What a press of `a` or `x` is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Verdict {
    Approve,
    Reject,
}

/// What the daemon said of the proposal: `None` while it is being read.
type Slot = Arc<Mutex<Option<Result<ProposalDetail, String>>>>;

/// The reader's state.
pub(super) struct Reader {
    pub committee: String,
    pub root: Seq,
    slot: Slot,
    offset: Cell<usize>,
    max_offset: Cell<usize>,
    /// The first press of `a` or `x`, and the revision it was for.
    pub(super) confirm: Option<(Verdict, EventId)>,
    /// A vote in flight.
    busy: Arc<AtomicBool>,
}

impl Reader {
    fn new(committee: String, root: Seq) -> Self {
        Self {
            committee,
            root,
            slot: Arc::default(),
            offset: Cell::new(0),
            max_offset: Cell::new(0),
            confirm: None,
            busy: Arc::default(),
        }
    }

    /// The proposal as read, once it has been.
    pub(super) fn detail(&self) -> Option<ProposalDetail> {
        match lock(&self.slot).as_ref() {
            Some(Ok(detail)) => Some(detail.clone()),
            _ => None,
        }
    }

    #[cfg(test)]
    pub(super) fn set(&self, detail: ProposalDetail) {
        *lock(&self.slot) = Some(Ok(detail));
    }

    fn scroll(&self, delta: isize) -> bool {
        let before = self.offset.get();
        let after = before
            .saturating_add_signed(delta)
            .min(self.max_offset.get());
        self.offset.set(after);
        before != after
    }

    /// The reader's lines at `width`.
    pub(super) fn lines(&self, locale: Locale, width: usize, widths: Widths) -> Vec<String> {
        let mut lines = Vec::new();
        match lock(&self.slot).as_ref() {
            None => lines.push(format!(
                "\x1b[0;2m{}\x1b[0m",
                locale.pick(
                    format!("正在读取议案 #{}…", self.root),
                    format!("Reading proposal #{}…", self.root)
                )
            )),
            Some(Err(error)) => {
                lines.push(format!(
                    "\x1b[0;33m{}\x1b[0m",
                    locale.pick(
                        format!("读取议案 #{} 失败：", self.root),
                        format!("Could not read proposal #{}:", self.root)
                    )
                ));
                markdown(&mut lines, error, "  ", width, widths);
            }
            Some(Ok(detail)) => {
                let text = super::governance::proposal_markdown(detail, locale, false);
                markdown(&mut lines, &text, "", width, widths);
            }
        }
        lines
    }

    pub(super) fn paint(&self, frame: &mut Frame, body: Rect, locale: Locale, widths: Widths) {
        let width = usize::from(body.cols).saturating_sub(2).max(1);
        let lines = self.lines(locale, width, widths);
        let rows = usize::from(body.rows);
        self.max_offset.set(lines.len().saturating_sub(rows));
        let offset = self.offset.get().min(self.max_offset.get());
        self.offset.set(offset);
        for row in 0..body.rows {
            let out = frame.region(body.row + row, body.col);
            out.push_str("\x1b[0m");
            erase(out, body.cols);
            if let Some(line) = lines.get(offset + usize::from(row)) {
                out.push(' ');
                out.push_str(line);
            }
            out.push_str("\x1b[0m");
        }
    }
}

/// A stale revision, as the server says it (409) or the daemon does.
fn is_stale(error: &anyhow::Error) -> bool {
    let text = format!("{error:#}");
    text.contains("answered 409") || text.contains(crate::ipc::codes::CONFIRMATION_STALE)
}

/// Read the proposal into `slot`, and remember it as read at its revision.
fn load(
    source: TimelineSource,
    committee: String,
    root: Seq,
    slot: Slot,
    read: Arc<Mutex<BTreeMap<(String, Seq), ProposalDetail>>>,
    changed: Arc<Notify>,
) {
    tokio::spawn(async move {
        let result = match CommitteeId::new(&committee) {
            Ok(id) => call::<ProposalDetail>(
                &source,
                &crate::ipc::Request::ProposalGet {
                    session: crate::ipc::SessionSelector::default(),
                    committee: Some(id),
                    root_seq: root,
                },
            )
            .await
            .map_err(|e| format!("{e:#}")),
            Err(e) => Err(e.to_string()),
        };
        if let Ok(detail) = &result {
            lock(&read).insert((committee, root), detail.clone());
        }
        *lock(&slot) = Some(result);
        changed.notify_one();
    });
}

impl Viewer {
    /// Open the reader on an Inbox proposal: shown at once when it was read
    /// whole at its current revision, and read again either way.
    pub(super) fn open_reader(&mut self, item: &NeedsYou) {
        let Some(root) = item.root else {
            return;
        };
        let reader = Reader::new(item.committee.clone(), root);
        let current = item.proposal.as_ref().map(|p| &p.revision);
        if let Some(detail) = lock(&self.gov.read)
            .get(&(item.committee.clone(), root))
            .filter(|d| Some(&d.revision) == current)
        {
            *lock(&reader.slot) = Some(Ok(detail.clone()));
        }
        match self.timeline_source.clone() {
            Some(source) => load(
                source,
                item.committee.clone(),
                root,
                reader.slot.clone(),
                self.gov.read.clone(),
                self.changed.clone(),
            ),
            None if lock(&reader.slot).is_none() => {
                *lock(&reader.slot) = Some(Err(self
                    .locale
                    .pick("无法连接守护进程", "No daemon to ask")
                    .into()));
            }
            None => {}
        }
        self.sidebar.focused = false;
        self.gov.reader = Some(reader);
    }

    /// `a` on an Inbox proposal row: into the reader, asking to confirm
    /// only when it was read whole at its current revision.
    pub(super) fn approve_from_row(&mut self, item: &NeedsYou) {
        self.open_reader(item);
        let shown = self.gov.reader.as_ref().and_then(Reader::detail);
        if shown.is_some() {
            self.verdict(Verdict::Approve);
        } else {
            self.notice = Some(
                self.locale
                    .pick(
                        "先读完议案：在阅读视图中按 a 批准",
                        "Read the proposal first: press a in the reader to approve",
                    )
                    .into(),
            );
        }
    }

    pub(super) fn close_reader(&mut self) {
        self.gov.reader = None;
        self.notice = None;
    }

    /// Esc (or Backspace) in the reader: cancel a confirmation, else leave.
    pub(super) fn reader_escape(&mut self) {
        let Some(reader) = self.gov.reader.as_mut() else {
            return;
        };
        if reader.confirm.take().is_some() {
            self.notice = Some(self.locale.pick("已取消", "Cancelled").into());
        } else {
            self.close_reader();
        }
    }

    /// A key while the reader is open: `Some(dirty)` when it was its own.
    pub(super) fn reader_key(&mut self, key: Key, page: usize) -> Option<bool> {
        let reader = self.gov.reader.as_mut()?;
        let page = isize::try_from(page).unwrap_or(1);
        let pending = reader.confirm.is_some();
        // Any key but the second press of the same verdict lets a
        // confirmation go.
        if !matches!(key, Key::Approve | Key::Stop | Key::Restore) {
            reader.confirm = None;
        }
        self.notice = None;
        self.gov.clear_flash();
        let reader = self.gov.reader.as_ref()?;
        let dirty = match key {
            Key::Up => reader.scroll(-1),
            Key::Down => reader.scroll(1),
            Key::Scroll(rows) => reader.scroll(-rows),
            Key::PageUp => reader.scroll(-page),
            Key::PageDown => reader.scroll(page),
            Key::G => reader.scroll(isize::MIN),
            Key::Last => reader.scroll(isize::MAX),
            Key::Quit => {
                self.close_reader();
                true
            }
            Key::Approve => {
                self.verdict(Verdict::Approve);
                true
            }
            Key::Stop | Key::Restore => {
                self.verdict(Verdict::Reject);
                true
            }
            Key::Open(Trigger::Enter | Trigger::KittyEnter) => pending,
            _ => return None,
        };
        Some(dirty || pending)
    }

    /// A press of `a` or `x`: the first asks, the second votes on the
    /// revision the first was for.
    pub(super) fn verdict(&mut self, verdict: Verdict) {
        let l = self.locale;
        let Some(reader) = self.gov.reader.as_mut() else {
            return;
        };
        if reader.busy.load(Ordering::SeqCst) {
            self.notice = Some(l.pick("正在等待确认…", "Waiting for confirmation…").into());
            return;
        }
        let Some(detail) = reader.detail() else {
            self.notice = Some(
                l.pick("议案还在读取中", "Still reading the proposal")
                    .into(),
            );
            return;
        };
        if detail.legacy || detail.state != ProposalState::Open {
            reader.confirm = None;
            self.notice = Some(l.pick(
                format!(
                    "议案 #{} 已{}，不能在此表决",
                    detail.root_seq,
                    super::governance::state_label(detail.state, l)
                ),
                format!(
                    "Proposal #{} is {}; nothing to vote on here",
                    detail.root_seq,
                    super::governance::state_label(detail.state, l)
                ),
            ));
            return;
        }
        let rev = super::governance::short_revision(&detail.revision);
        match reader.confirm.take() {
            Some((asked, revision)) if asked == verdict && revision == detail.revision => {
                self.send(verdict, detail);
            }
            Some((_, revision)) if revision != detail.revision => {
                self.notice = Some(l.pick(
                    format!("议案 #{} 已修订（修订 {rev}），请重新阅读", detail.root_seq),
                    format!(
                        "Proposal #{} changed (rev {rev}); read it again",
                        detail.root_seq
                    ),
                ));
            }
            _ => {
                reader.confirm = Some((verdict, detail.revision.clone()));
                let seq = detail.root_seq;
                self.notice = Some(match verdict {
                    Verdict::Approve => l.pick(
                        format!("批准议案 #{seq}（修订 {rev}）？再按 a 确认 · Esc 取消"),
                        format!(
                            "Approve proposal #{seq} (rev {rev})? a again to approve · Esc cancel"
                        ),
                    ),
                    Verdict::Reject => l.pick(
                        format!("否决议案 #{seq}（修订 {rev}）？再按 x 确认 · Esc 取消"),
                        format!(
                            "Reject proposal #{seq} (rev {rev})? x again to reject · Esc cancel"
                        ),
                    ),
                });
            }
        }
    }

    /// Vote on `detail.revision` as the person: the daemon asks them to
    /// confirm in person, so the call waits for them.
    fn send(&mut self, verdict: Verdict, detail: ProposalDetail) {
        let l = self.locale;
        let Some(source) = self.timeline_source.clone() else {
            self.notice = Some(l.pick("无法连接守护进程", "No daemon to ask").into());
            return;
        };
        let Some(reader) = self.gov.reader.as_ref() else {
            return;
        };
        let Ok(committee) = CommitteeId::new(&reader.committee) else {
            return;
        };
        reader.busy.store(true, Ordering::SeqCst);
        self.notice = Some(
            l.pick(
                "正在提交，请在宿主 Mac 上确认…",
                "Sending; confirm on the hosting Mac…",
            )
            .into(),
        );
        let busy = reader.busy.clone();
        let slot = reader.slot.clone();
        let key = (reader.committee.clone(), reader.root);
        let resolved = self.gov.resolved.clone();
        let read = self.gov.read.clone();
        let flash = self.gov.flash.clone();
        let changed = self.changed.clone();
        let root = detail.root_seq;
        let rev = super::governance::short_revision(&detail.revision);
        let request = crate::ipc::Request::ProposalResolve {
            committee,
            root_seq: root,
            action: match verdict {
                Verdict::Approve => ProposalAction::Approve,
                Verdict::Reject => ProposalAction::Reject { reason: None },
            },
            expected_revision: detail.revision,
        };
        tokio::spawn(async move {
            let wait = crate::app_confirmation::LIFETIME + Duration::from_secs(5);
            let said = match call_within::<ResolveProposalResponse>(&source, &request, wait).await {
                Ok(reply) => {
                    lock(&resolved).insert(key.clone());
                    lock(&read).remove(&key);
                    *lock(&slot) = Some(Ok(reply.proposal));
                    match verdict {
                        Verdict::Approve => l.pick(
                            format!("已批准议案 #{root}（修订 {rev}）"),
                            format!("Approved proposal #{root} (rev {rev})"),
                        ),
                        Verdict::Reject => l.pick(
                            format!("已否决议案 #{root}（修订 {rev}）"),
                            format!("Rejected proposal #{root} (rev {rev})"),
                        ),
                    }
                }
                Err(error) if is_stale(&error) => {
                    // Show the revision there is now; the person reads it
                    // and votes again.
                    *lock(&slot) = None;
                    load(source, key.0, key.1, slot, read, changed.clone());
                    l.pick(
                        format!("议案 #{root} 在你阅读后被修订，未表决；已重新读取，请再读一遍"),
                        format!(
                            "Proposal #{root} was revised after you read it; nothing was decided. Reloaded: read it again"
                        ),
                    )
                }
                Err(error) => format!("{error:#}"),
            };
            busy.store(false, Ordering::SeqCst);
            *lock(&flash) = Some(said);
            changed.notify_one();
        });
    }
}
