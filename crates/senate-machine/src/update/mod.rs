//! Updating Senate: the `[update]` policy, the record of what an update
//! did, and (with the `updater` feature) the release engine itself.
//!
//! Always compiled, so every client of the daemon (the native apps'
//! `senate-app-core` among them) shares the wire and policy types without
//! linking archive code:
//!
//! - [`policy`]: `[update]` in `senate.toml` ([`UpdateConfig`]), the policy
//!   a local person last confirmed (kept in `state.db`), and the
//!   [`UpdatePolicyStatus`] in force: never above what the person
//!   confirmed, and clamped to `notify` / `remote = false` on any install
//!   that is not an official Developer ID signed macOS one.
//! - [`record`]: `<home>/update-state.json` ([`UpdateStateRecord`]) and
//!   the replies of `update_status` and `update_apply`.
//!
//! With `updater` (`senate`'s command and `senated`):
//!
//! - the release reader and installer `senate update` has always used
//!   (re-exported here from `release`);
//! - [`engine`]: the one local upgrade transaction behind an unattended,
//!   person-triggered or control-plane-triggered update, under
//!   `<home>/update.lock`.

pub mod policy;
pub mod record;

pub use policy::{
    ClampReason, EffectiveUpdatePolicy, InstallFacts, UpdateConfig, UpdateMode, UpdatePolicyStatus,
};
pub use record::{
    FirstSeen, UpdateApplyReply, UpdatePhase, UpdateStateRecord, UpdateStatusReply, newer_release,
};

#[cfg(any(feature = "updater", test))]
mod release;
#[cfg(any(feature = "updater", test))]
pub use release::*;

#[cfg(any(feature = "updater", test))]
pub mod engine;
