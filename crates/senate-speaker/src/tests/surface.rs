//! A [`ChatSurface`] that records posts, mints refs, and honours
//! `operation_id` idempotency the way a gateway does: a replay of the same
//! post is a duplicate, the same key with other content is a conflict.
//! Platform-neutral: its platform is `chat`, its refs are opaque.
//!
//! By default it can only post, like the plainest gateway: mentions, cards,
//! pins and group management are [`SurfaceError::Unsupported`]. [`Caps`]
//! turns each on.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard};

use async_trait::async_trait;
use senate_core::{
    AnnouncementSection, Card, ChatSurface, NewGroup, PostTarget, Posted, SurfaceError,
};

/// The platform this surface reports, in mirrors, sources and accounts.
pub(crate) const PLATFORM: &str = "chat";

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Post {
    pub(crate) target: PostTarget,
    pub(crate) markdown: String,
    pub(crate) operation_id: String,
    pub(crate) message_ref: String,
    pub(crate) thread_ref: Option<String>,
    /// The platform user natively mentioned, for `post_mentioning` and
    /// `post_bot_mention`.
    pub(crate) mention: Option<String>,
    /// Posted by `post_bot_mention`: a sub-question to an external bot,
    /// which closes no reply progress.
    pub(crate) bot_mention: bool,
}

/// A private post to one platform user, as the surface received it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DirectPost {
    pub(crate) user: String,
    pub(crate) markdown: String,
    pub(crate) operation_id: String,
    pub(crate) message_ref: String,
}

/// A card as posted, and as it stands after its updates.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CardPost {
    pub(crate) target: PostTarget,
    pub(crate) message_ref: String,
    pub(crate) operation_id: String,
    pub(crate) first: Card,
    pub(crate) now: Card,
    /// Updates applied (replays excluded).
    pub(crate) updates: usize,
}

/// What the surface can do beyond plain posts. By default nothing but
/// announcements: the tests of a surface that only posts are about its
/// posts, and a surface without announcements says so in every people
/// group once, which has tests of its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Caps {
    pub(crate) mentions: bool,
    pub(crate) cards: bool,
    pub(crate) pins: bool,
    /// Create, invite, rename.
    pub(crate) groups: bool,
    /// Add members when creating a group (an app may create chats but not
    /// add people to them).
    pub(crate) members: bool,
    /// Set the Speaker's section of a group's announcement.
    pub(crate) announcements: bool,
    /// Show progress under a message the Speaker is working on.
    pub(crate) progress: bool,
}

/// One reply-progress call, as the surface received it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ProgressCall {
    Start {
        message_ref: String,
        label: String,
        operation_id: String,
    },
    Update {
        message_ref: String,
        label: String,
        step_id: Option<String>,
        operation_id: String,
    },
    Finish {
        message_ref: String,
        text: String,
        completed: bool,
        operation_id: String,
    },
}

impl ProgressCall {
    pub(crate) fn operation_id(&self) -> &str {
        match self {
            Self::Start { operation_id, .. }
            | Self::Update { operation_id, .. }
            | Self::Finish { operation_id, .. } => operation_id,
        }
    }
}

impl Default for Caps {
    fn default() -> Self {
        Self {
            mentions: false,
            cards: false,
            pins: false,
            groups: false,
            members: false,
            announcements: true,
            progress: false,
        }
    }
}

impl Caps {
    pub(crate) const ALL: Self = Self {
        mentions: true,
        cards: true,
        pins: true,
        groups: true,
        members: true,
        announcements: true,
        progress: true,
    };

    /// Everything but group management: an Agent group is adopted.
    pub(crate) const ADOPTED: Self = Self {
        groups: false,
        ..Self::ALL
    };
}

enum Fault {
    Fail(SurfaceError),
    /// Accept the call and never answer.
    Hang,
    /// A bug in the surface, as far as the caller can tell.
    Panic,
}

#[derive(Default)]
struct State {
    caps: Caps,
    posts: Vec<Post>,
    /// operation id → (what was posted, where, the answer).
    operations: HashMap<String, (PostTarget, String, Posted)>,
    /// message ref → the thread it is in (or opened by replying in thread).
    threads: HashMap<String, String>,
    duplicates: usize,
    conflicts: usize,
    next: u64,
    faults: VecDeque<Fault>,
    invite_faults: VecDeque<SurfaceError>,
    invite_attempts: Vec<String>,
    cards: Vec<CardPost>,
    card_operations: HashMap<String, (PostTarget, Card, Posted)>,
    /// operation id → (the card ref, the card it carried). A reused id
    /// with another payload is refused, as the gateway does.
    update_operations: HashMap<String, (String, Card)>,
    /// operation id → (group, section), held to the same rule.
    announcement_operations: HashMap<String, (String, AnnouncementSection)>,
    pins: Vec<String>,
    /// operation id → (the group asked for, its id).
    groups: Vec<(String, NewGroup, String)>,
    invites: Vec<(String, Vec<String>)>,
    invite_operations: HashSet<String>,
    renames: Vec<(String, String)>,
    /// Every set_announcement call: (group, section, operation id), the
    /// unsupported ones too.
    announcements: Vec<(String, AnnouncementSection, String)>,
    /// Optional platform user ids per group for `group_members`.
    group_members: HashMap<String, Vec<String>>,
    /// Every progress call that landed (replays excluded).
    progress: Vec<ProgressCall>,
    progress_operations: HashSet<String>,
    /// Calls on a message, in the order they reached the surface:
    /// `start`, `update`, `finish`, `reply` for a post replying to it, and
    /// `bot_mention` for a bot's sub-question replying to it.
    timeline: Vec<(String, String)>,
    /// Whether `post_direct` works (off by default, like a plain gateway).
    direct: bool,
    /// Every `post_direct` call, answered or not.
    direct_attempts: usize,
    direct_faults: VecDeque<SurfaceError>,
    /// Every distinct direct post (replays excluded).
    directs: Vec<DirectPost>,
    /// operation id → (user, markdown, the answer).
    direct_operations: HashMap<String, (String, String, Posted)>,
    card_post_faults: VecDeque<SurfaceError>,
    card_update_faults: VecDeque<SurfaceError>,
    /// Every `post_card` and `update_card` call, answered or not:
    /// `post:<operation id>` / `update:<operation id>`.
    card_calls: Vec<String>,
}

#[derive(Default)]
pub(crate) struct FakeSurface {
    state: Mutex<State>,
}

fn unsupported<T>(what: &str) -> Result<T, SurfaceError> {
    Err(SurfaceError::Unsupported(format!(
        "fake surface: no {what}"
    )))
}

impl FakeSurface {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    pub(crate) fn with(caps: Caps) -> Arc<Self> {
        let surface = Self::default();
        surface.lock().caps = caps;
        Arc::new(surface)
    }

    pub(crate) fn set_caps(&self, caps: Caps) {
        self.lock().caps = caps;
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Every distinct post (replays excluded).
    pub(crate) fn set_group_members(&self, group_id: &str, members: &[&str]) {
        self.lock().group_members.insert(
            group_id.to_owned(),
            members.iter().map(|s| (*s).to_owned()).collect(),
        );
    }

    pub(crate) fn posts(&self) -> Vec<Post> {
        self.lock().posts.clone()
    }

    pub(crate) fn texts(&self) -> Vec<String> {
        self.posts().into_iter().map(|p| p.markdown).collect()
    }

    /// Replays the surface answered with `duplicate: true`.
    pub(crate) fn duplicates(&self) -> usize {
        self.lock().duplicates
    }

    /// Posts refused because their key was already used for other content.
    pub(crate) fn conflicts(&self) -> usize {
        self.lock().conflicts
    }

    /// Every card posted, as it stands now.
    pub(crate) fn cards(&self) -> Vec<CardPost> {
        self.lock().cards.clone()
    }

    /// The card titled `title`, as it stands now.
    pub(crate) fn card(&self, title: &str) -> Option<CardPost> {
        self.cards()
            .into_iter()
            .find(|c| c.first.title == title || c.now.title == title)
    }

    /// Every card call that reached the surface, replays and failures
    /// included: `post:<operation id>` / `update:<operation id>`.
    pub(crate) fn card_calls(&self) -> Vec<String> {
        self.lock().card_calls.clone()
    }

    /// Someone deleted the card `message_ref` in the group: an update of it
    /// is refused from now on.
    pub(crate) fn delete_card(&self, message_ref: &str) {
        self.lock().cards.retain(|c| c.message_ref != message_ref);
    }

    pub(crate) fn fail_next_card_post(&self, error: SurfaceError) {
        self.lock().card_post_faults.push_back(error);
    }

    pub(crate) fn fail_next_card_update(&self, error: SurfaceError) {
        self.lock().card_update_faults.push_back(error);
    }

    pub(crate) fn pins(&self) -> Vec<String> {
        self.lock().pins.clone()
    }

    /// Groups created: (the request, its id).
    pub(crate) fn groups(&self) -> Vec<(NewGroup, String)> {
        self.lock()
            .groups
            .iter()
            .map(|(_, g, id)| (g.clone(), id.clone()))
            .collect()
    }

    pub(crate) fn invites(&self) -> Vec<(String, Vec<String>)> {
        self.lock().invites.clone()
    }

    /// Every announcement section asked for, supported or not: (group,
    /// section, operation id).
    pub(crate) fn announcements(&self) -> Vec<(String, AnnouncementSection, String)> {
        self.lock().announcements.clone()
    }

    pub(crate) fn renames(&self) -> Vec<(String, String)> {
        self.lock().renames.clone()
    }

    pub(crate) fn fail_next_invite(&self, error: SurfaceError) {
        self.lock().invite_faults.push_back(error);
    }

    pub(crate) fn invite_attempts(&self) -> Vec<String> {
        self.lock().invite_attempts.clone()
    }

    /// Every progress call that landed, in order.
    pub(crate) fn progress(&self) -> Vec<ProgressCall> {
        self.lock().progress.clone()
    }

    /// What reached the surface for `message_ref`, in order: `start`,
    /// `update`, `finish`, `reply`, `bot_mention`.
    pub(crate) fn timeline(&self, message_ref: &str) -> Vec<String> {
        self.lock()
            .timeline
            .iter()
            .filter(|(r, _)| r == message_ref)
            .map(|(_, what)| what.clone())
            .collect()
    }

    fn progress_call(&self, call: ProgressCall) -> Result<(), SurfaceError> {
        let mut state = self.lock();
        if !state.caps.progress {
            return unsupported("reply progress");
        }
        if !state
            .progress_operations
            .insert(call.operation_id().to_owned())
        {
            state.duplicates += 1;
            return Ok(());
        }
        let (message_ref, what) = match &call {
            ProgressCall::Start { message_ref, .. } => (message_ref, "start"),
            ProgressCall::Update { message_ref, .. } => (message_ref, "update"),
            ProgressCall::Finish { message_ref, .. } => (message_ref, "finish"),
        };
        let entry = (message_ref.clone(), what.to_owned());
        state.timeline.push(entry);
        state.progress.push(call);
        Ok(())
    }

    /// Let `post_direct` reach people (or not).
    pub(crate) fn set_direct(&self, on: bool) {
        self.lock().direct = on;
    }

    /// Every distinct direct post, in order.
    pub(crate) fn directs(&self) -> Vec<DirectPost> {
        self.lock().directs.clone()
    }

    /// Every `post_direct` call, the unsupported and failed ones too.
    pub(crate) fn direct_attempts(&self) -> usize {
        self.lock().direct_attempts
    }

    pub(crate) fn fail_next_direct(&self, error: SurfaceError) {
        self.lock().direct_faults.push_back(error);
    }

    pub(crate) fn fail_next(&self, error: SurfaceError) {
        self.lock().faults.push_back(Fault::Fail(error));
    }

    pub(crate) fn hang_next(&self) {
        self.lock().faults.push_back(Fault::Hang);
    }

    pub(crate) fn panic_next(&self) {
        self.lock().faults.push_back(Fault::Panic);
    }

    fn mint(state: &mut State, target: &PostTarget) -> Posted {
        state.next += 1;
        let message_ref = format!("m_s{}", state.next);
        let thread_ref = match target {
            PostTarget::NewRoot { .. } => None,
            PostTarget::Reply {
                message_ref: parent,
                in_thread: true,
            } => {
                let thread = state
                    .threads
                    .get(parent)
                    .cloned()
                    .unwrap_or_else(|| format!("t_{parent}"));
                state.threads.insert(parent.clone(), thread.clone());
                Some(thread)
            }
            PostTarget::Reply { .. } => None,
        };
        if let Some(thread) = &thread_ref {
            state.threads.insert(message_ref.clone(), thread.clone());
        }
        Posted {
            message_ref,
            thread_ref,
            duplicate: false,
        }
    }

    async fn post_inner(
        &self,
        target: PostTarget,
        markdown: &str,
        operation_id: &str,
        mention: Option<&str>,
        bot_mention: bool,
    ) -> Result<Posted, SurfaceError> {
        let fault = self.lock().faults.pop_front();
        match fault {
            Some(Fault::Fail(error)) => return Err(error),
            Some(Fault::Hang) => std::future::pending::<()>().await,
            Some(Fault::Panic) => panic!("fake surface: post panics on request"),
            None => {}
        }
        let mut state = self.lock();
        let content = match mention {
            Some(user) => format!("@{user} {markdown}"),
            None => markdown.to_owned(),
        };
        if let Some((first_target, first_content, first)) =
            state.operations.get(operation_id).cloned()
        {
            if first_target != target || first_content != content {
                state.conflicts += 1;
                return Err(SurfaceError::Rejected(format!(
                    "operation_conflict: {operation_id}"
                )));
            }
            state.duplicates += 1;
            return Ok(Posted {
                duplicate: true,
                ..first
            });
        }
        let posted = Self::mint(&mut state, &target);
        if let PostTarget::Reply { message_ref, .. } = &target {
            let what = if bot_mention { "bot_mention" } else { "reply" };
            let entry = (message_ref.clone(), what.to_owned());
            state.timeline.push(entry);
        }
        state.operations.insert(
            operation_id.to_owned(),
            (target.clone(), content, posted.clone()),
        );
        state.posts.push(Post {
            target,
            markdown: markdown.to_owned(),
            operation_id: operation_id.to_owned(),
            message_ref: posted.message_ref.clone(),
            thread_ref: posted.thread_ref.clone(),
            mention: mention.map(str::to_owned),
            bot_mention,
        });
        Ok(posted)
    }
}

#[async_trait]
impl ChatSurface for FakeSurface {
    fn platform(&self) -> &str {
        PLATFORM
    }

    async fn post(
        &self,
        target: PostTarget,
        markdown: &str,
        operation_id: &str,
    ) -> Result<Posted, SurfaceError> {
        self.post_inner(target, markdown, operation_id, None, false)
            .await
    }

    async fn post_direct(
        &self,
        user: &str,
        markdown: &str,
        operation_id: &str,
    ) -> Result<Posted, SurfaceError> {
        let mut state = self.lock();
        state.direct_attempts += 1;
        if !state.direct {
            return unsupported("direct");
        }
        if let Some(error) = state.direct_faults.pop_front() {
            return Err(error);
        }
        if let Some((first_user, first_markdown, first)) =
            state.direct_operations.get(operation_id).cloned()
        {
            if first_user != user || first_markdown != markdown {
                state.conflicts += 1;
                return Err(SurfaceError::Rejected(format!(
                    "operation_conflict: {operation_id}"
                )));
            }
            state.duplicates += 1;
            return Ok(Posted {
                duplicate: true,
                ..first
            });
        }
        state.next += 1;
        let posted = Posted {
            message_ref: format!("dm-{}", state.next),
            thread_ref: None,
            duplicate: false,
        };
        state.direct_operations.insert(
            operation_id.to_owned(),
            (user.to_owned(), markdown.to_owned(), posted.clone()),
        );
        state.directs.push(DirectPost {
            user: user.to_owned(),
            markdown: markdown.to_owned(),
            operation_id: operation_id.to_owned(),
            message_ref: posted.message_ref.clone(),
        });
        Ok(posted)
    }

    async fn post_mentioning(
        &self,
        target: PostTarget,
        markdown: &str,
        user: &str,
        operation_id: &str,
    ) -> Result<Posted, SurfaceError> {
        if !self.lock().caps.mentions {
            return unsupported("mentions");
        }
        self.post_inner(target, markdown, operation_id, Some(user), false)
            .await
    }

    async fn post_bot_mention(
        &self,
        target: PostTarget,
        markdown: &str,
        bot_user: &str,
        operation_id: &str,
    ) -> Result<Posted, SurfaceError> {
        if !self.lock().caps.mentions {
            return unsupported("mentions");
        }
        self.post_inner(target, markdown, operation_id, Some(bot_user), true)
            .await
    }

    async fn post_card(
        &self,
        target: PostTarget,
        card: &Card,
        operation_id: &str,
    ) -> Result<Posted, SurfaceError> {
        let mut state = self.lock();
        state.card_calls.push(format!("post:{operation_id}"));
        if !state.caps.cards {
            return unsupported("cards");
        }
        if let Some(error) = state.card_post_faults.pop_front() {
            return Err(error);
        }
        if let Some((first_target, first_card, first)) =
            state.card_operations.get(operation_id).cloned()
        {
            if first_target != target || first_card != *card {
                state.conflicts += 1;
                return Err(SurfaceError::Rejected(format!(
                    "operation_conflict: {operation_id}"
                )));
            }
            state.duplicates += 1;
            return Ok(Posted {
                duplicate: true,
                ..first
            });
        }
        let posted = Self::mint(&mut state, &target);
        state.card_operations.insert(
            operation_id.to_owned(),
            (target.clone(), card.clone(), posted.clone()),
        );
        state.cards.push(CardPost {
            target,
            message_ref: posted.message_ref.clone(),
            operation_id: operation_id.to_owned(),
            first: card.clone(),
            now: card.clone(),
            updates: 0,
        });
        Ok(posted)
    }

    async fn update_card(
        &self,
        message_ref: &str,
        card: &Card,
        operation_id: &str,
    ) -> Result<(), SurfaceError> {
        let mut state = self.lock();
        state.card_calls.push(format!("update:{operation_id}"));
        if !state.caps.cards {
            return unsupported("card updates");
        }
        if let Some(error) = state.card_update_faults.pop_front() {
            return Err(error);
        }
        let payload = (message_ref.to_owned(), card.clone());
        if let Some(first) = state.update_operations.get(operation_id) {
            if *first != payload {
                state.conflicts += 1;
                return Err(SurfaceError::Rejected(format!(
                    "operation_conflict: {operation_id}"
                )));
            }
            state.duplicates += 1;
            return Ok(());
        }
        state
            .update_operations
            .insert(operation_id.to_owned(), payload);
        let Some(posted) = state
            .cards
            .iter_mut()
            .find(|c| c.message_ref == message_ref)
        else {
            return Err(SurfaceError::Rejected(format!("no card {message_ref}")));
        };
        posted.now = card.clone();
        posted.updates += 1;
        Ok(())
    }

    async fn pin(&self, message_ref: &str, _operation_id: &str) -> Result<(), SurfaceError> {
        let mut state = self.lock();
        if !state.caps.pins {
            return unsupported("pins");
        }
        if !state.pins.iter().any(|p| p == message_ref) {
            state.pins.push(message_ref.to_owned());
        }
        Ok(())
    }

    async fn create_group(
        &self,
        group: &NewGroup,
        operation_id: &str,
    ) -> Result<senate_core::CreatedGroup, SurfaceError> {
        let mut state = self.lock();
        if !state.caps.groups {
            return unsupported("group creation");
        }
        let not_added = if state.caps.members {
            Vec::new()
        } else {
            group.invite.clone()
        };
        if let Some((_, _, id)) = state.groups.iter().find(|(op, _, _)| op == operation_id) {
            return Ok(senate_core::CreatedGroup {
                group_id: id.clone(),
                not_added,
            });
        }
        let id = format!("g_agents_{}", state.groups.len() + 1);
        state
            .groups
            .push((operation_id.to_owned(), group.clone(), id.clone()));
        Ok(senate_core::CreatedGroup {
            group_id: id,
            not_added,
        })
    }

    async fn invite(
        &self,
        group_id: &str,
        users: &[String],
        operation_id: &str,
    ) -> Result<(), SurfaceError> {
        let mut state = self.lock();
        state.invite_attempts.push(operation_id.to_owned());
        if let Some(error) = state.invite_faults.pop_front() {
            return Err(error);
        }
        if !state.caps.groups {
            return unsupported("invites");
        }
        if state.invite_operations.insert(operation_id.to_owned()) {
            state.invites.push((group_id.to_owned(), users.to_vec()));
        }
        Ok(())
    }

    async fn rename_group(
        &self,
        group_id: &str,
        name: &str,
        _operation_id: &str,
    ) -> Result<(), SurfaceError> {
        let mut state = self.lock();
        if !state.caps.groups {
            return unsupported("renames");
        }
        state.renames.push((group_id.to_owned(), name.to_owned()));
        Ok(())
    }

    async fn set_announcement(
        &self,
        group_id: &str,
        section: &AnnouncementSection,
        operation_id: &str,
    ) -> Result<(), SurfaceError> {
        let mut state = self.lock();
        state.announcements.push((
            group_id.to_owned(),
            section.clone(),
            operation_id.to_owned(),
        ));
        if !state.caps.announcements {
            return unsupported("announcements");
        }
        let payload = (group_id.to_owned(), section.clone());
        if let Some(first) = state.announcement_operations.get(operation_id) {
            if *first != payload {
                state.conflicts += 1;
                return Err(SurfaceError::Rejected(format!(
                    "operation_conflict: {operation_id}"
                )));
            }
            state.duplicates += 1;
            return Ok(());
        }
        state
            .announcement_operations
            .insert(operation_id.to_owned(), payload);
        Ok(())
    }

    async fn group_members(&self, group_id: &str) -> Result<Vec<String>, SurfaceError> {
        let state = self.lock();
        match state.group_members.get(group_id) {
            Some(members) => Ok(members.clone()),
            None => unsupported("group members"),
        }
    }

    async fn start_reply_progress(
        &self,
        message_ref: &str,
        label: &str,
        operation_id: &str,
    ) -> Result<(), SurfaceError> {
        self.progress_call(ProgressCall::Start {
            message_ref: message_ref.to_owned(),
            label: label.to_owned(),
            operation_id: operation_id.to_owned(),
        })
    }

    async fn update_reply_progress(
        &self,
        message_ref: &str,
        label: &str,
        step_id: Option<&str>,
        operation_id: &str,
    ) -> Result<(), SurfaceError> {
        self.progress_call(ProgressCall::Update {
            message_ref: message_ref.to_owned(),
            label: label.to_owned(),
            step_id: step_id.map(str::to_owned),
            operation_id: operation_id.to_owned(),
        })
    }

    async fn finish_reply_progress(
        &self,
        message_ref: &str,
        text: &str,
        completed: bool,
        operation_id: &str,
    ) -> Result<(), SurfaceError> {
        self.progress_call(ProgressCall::Finish {
            message_ref: message_ref.to_owned(),
            text: text.to_owned(),
            completed,
            operation_id: operation_id.to_owned(),
        })
    }
}
