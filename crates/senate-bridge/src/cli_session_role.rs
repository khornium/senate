//! Role selectors belong to session commands, independently of senator names.

use anyhow::Context as _;
use senate_core::{CommitteeId, Locale};

use super::{Paths, binding, daemon_call, runtime};
use crate::ipc::{Request, SessionRole, SessionRoleHolder};

enum Selector {
    Chair(Option<CommitteeId>),
    Secretary(Option<senate_core::SenatePath>),
    Speaker,
}

impl Selector {
    fn parse(written: &str) -> anyhow::Result<Option<Self>> {
        let (scope, role) = written
            .rsplit_once("::")
            .map_or((None, written), |(scope, role)| (Some(scope), role));
        Ok(match role {
            "chair" => Some(Self::Chair(scope.map(CommitteeId::new).transpose()?)),
            "secretary" => Some(Self::Secretary(match scope {
                Some(scope) if scope.contains('/') => Some(scope.parse()?),
                Some(scope) => {
                    CommitteeId::new(scope)?;
                    None
                }
                None => None,
            })),
            "speaker" if scope.is_none() => Some(Self::Speaker),
            _ => None,
        })
    }
}

/// The role `written` names and who holds it: `None` when it names no
/// role. The holder's `session_id` is its session on this machine; with
/// none, the holder may run on another ([`super::machine_route`]).
pub(super) fn resolve(paths: &Paths, written: &str) -> anyhow::Result<Option<SessionRoleHolder>> {
    let Some(selector) = Selector::parse(written)? else {
        return Ok(None);
    };
    runtime(false)?.block_on(async {
        let role = match selector {
            Selector::Chair(committee) => SessionRole::Chair {
                committee: match committee {
                    Some(committee) => committee,
                    None => {
                        let settings = super::Settings::load(&paths.config());
                        let cwd = std::env::current_dir()?;
                        binding::resolve(paths, &cwd, &settings)
                            .await
                            .committee
                            .map(|(committee, _)| committee)
                            .context("this directory has no committee. Use `<committee>::chair`")?
                    }
                },
            },
            Selector::Secretary(senate) => SessionRole::Secretary { senate },
            Selector::Speaker => SessionRole::Speaker,
        };
        Ok(Some(
            daemon_call(paths, &Request::ResolveSessionRole { role }).await?,
        ))
    })
}

/// The role `written`, held by `holder`, has no hosted session to open:
/// none on this machine and, unless only this machine was asked
/// (`local_only`), none on a machine reached from here.
pub(super) fn not_hosted(
    written: &str,
    holder: &SessionRoleHolder,
    local_only: bool,
    locale: Locale,
) -> String {
    let primary = &holder.primary;
    if local_only {
        return locale.pick(
            format!("{written}（{primary}）在本机没有 Senate 托管的会话"),
            format!("{written} ({primary}) has no Senate-owned session on this machine"),
        );
    }
    locale.pick(
        format!(
            "{written}（{primary}）在本机和可到达的机器上都没有 Senate 托管的会话；`senate machines` 可查看哪些机器在线"
        ),
        format!(
            "{written} ({primary}) has no Senate-owned session on this machine or on a machine reached from here; `senate machines` shows which are online"
        ),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_role_without_a_session_says_where_it_was_looked_for() {
        let holder = SessionRoleHolder {
            primary: "agy-9".parse().unwrap(),
            session_id: None,
            candidates: vec!["agy-9".parse().unwrap()],
        };
        // `--local`: this machine alone was asked, and no other is named.
        let local = not_hosted("webway::chair", &holder, true, Locale::En);
        assert_eq!(
            local,
            "webway::chair (agy-9) has no Senate-owned session on this machine"
        );
        let anywhere = not_hosted("webway::chair", &holder, false, Locale::En);
        assert!(
            anywhere.contains("or on a machine reached from here")
                && anywhere.contains("senate machines")
                && !anywhere.contains("--machine"),
            "{anywhere}"
        );
        assert!(not_hosted("webway::chair", &holder, false, Locale::Zh).contains("可到达的机器"));
    }
}
