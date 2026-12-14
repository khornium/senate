//! How people are shown a mention: a name, not an id. `[senator::claude-…]`
//! with the alias `senate-chair` on its committee is `senate-chair`,
//! `[senator::alice]` is `alice`, `[speaker::copilot]` is `copilot
//! (Speaker)`, a seat in a child Senate is `refund-dev（carol-desk）`.
//! The same rules as the Speaker's own rendering (`senate-speaker`'s
//! `SeatNames`): an alias on the committee where it is shown, the alias a
//! child declares for its seat, else the id's name.
//!
//! What it knows comes from the daemon: the people and child Senates with
//! each `status`, the aliases from `aliases`. It is kept here, process-wide,
//! for [`crate::ffi::split_mentions`], which the app calls for every text it
//! draws; [`version`] changes whenever any of it does, so the app can keep
//! its split texts until then.

use std::sync::RwLock;
use std::sync::atomic::{AtomicU64, Ordering};

use senate_core::alias::KnownAliases;
use senate_core::{ChildSenate, CommitteeId, Locale, Locator, Mention, Name, People, SenatorName};

/// What the daemon last said about names.
#[derive(Debug, Clone, Default)]
pub struct Names {
    pub people: People,
    pub aliases: Option<KnownAliases>,
    pub children: Vec<ChildSenate>,
    /// The Senates this daemon connects to directly (e.g. `dark-conclave`):
    /// a fully-qualified locator naming one of them is a local committee seat
    /// whose alias lives in [`Self::aliases`], not a child Senate.
    pub senates: Vec<Name>,
    pub locale: Locale,
}

static NAMES: RwLock<Option<Names>> = RwLock::new(None);
static VERSION: AtomicU64 = AtomicU64::new(0);

/// Change what is known; bumps [`version`] only when something changed.
pub(crate) fn update(edit: impl FnOnce(&mut Names)) {
    let Ok(mut guard) = NAMES.write() else { return };
    let names = guard.get_or_insert_with(Names::default);
    let before = format!("{names:?}");
    edit(names);
    if format!("{names:?}") != before {
        VERSION.fetch_add(1, Ordering::Relaxed);
    }
}

/// A snapshot of what is known.
pub(crate) fn current() -> Names {
    NAMES
        .read()
        .ok()
        .and_then(|n| n.clone())
        .unwrap_or_default()
}

/// Changes whenever the names do.
pub fn version() -> u64 {
    VERSION.load(Ordering::Relaxed)
}

impl Names {
    /// How `mention` is shown on `committee` (`None`: no committee in
    /// view, so an alias counts when the agent has only one).
    pub fn display(&self, mention: &Mention, committee: Option<&CommitteeId>) -> String {
        match mention {
            // A seat in a child Senate: the alias it declares, which only
            // the app knows.
            Mention::Locator(loc) if loc.senate().is_some() => self.locator(loc),
            // Everything else as the daemon's notifications name it too.
            _ => senate_machine::person::shown(
                mention,
                committee,
                self.aliases.as_ref(),
                self.locale,
            ),
        }
    }

    /// `text` with every mention in it as people are shown it on
    /// `committee`: what a notification, which shows plain text, says.
    pub fn plain(&self, text: &str, committee: Option<&CommitteeId>) -> String {
        senate_machine::person::plain(text, |m| self.display(m, committee))
    }

    /// A local desk destination uses the seat's name on its own committee.
    pub(crate) fn desk_destination(&self, raw: &str, locale: Locale) -> String {
        let Ok(locator) = raw.parse::<Locator>() else {
            return raw.to_owned();
        };
        let Some(senator) = locator.address().as_senator() else {
            return raw.to_owned();
        };
        let name = self.senator(senator, locator.committee());
        match locator.committee() {
            Some(committee) => locale.pick(
                format!("{committee} 的 {name}"),
                format!("{name} in {committee}"),
            ),
            None => name,
        }
    }

    /// A desk item's origin (`<locator> #<seq>`) rendered with the seat's
    /// committee alias or short name instead of a raw internal locator UUID.
    pub(crate) fn desk_origin(&self, raw: &str, locale: Locale) -> String {
        let (head, seq) = match raw.rsplit_once(" #") {
            Some((head, seq)) if !seq.is_empty() && seq.chars().all(|c| c.is_ascii_digit()) => {
                (head, Some(seq))
            }
            _ => (raw, None),
        };
        let Ok(locator) = head.parse::<Locator>() else {
            return raw.to_owned();
        };
        let shown = self.locator_in_locale(&locator, locale);
        match seq {
            Some(seq) => format!("{shown} #{seq}"),
            None => shown,
        }
    }

    fn senator(&self, p: &SenatorName, committee: Option<&CommitteeId>) -> String {
        senate_core::alias::display_name(self.aliases.as_ref(), committee, p)
    }

    fn locator(&self, loc: &Locator) -> String {
        self.locator_in_locale(loc, self.locale)
    }

    fn locator_in_locale(&self, loc: &Locator, l: Locale) -> String {
        let committee = loc.committee();
        let inner = match Mention::of(loc.address()) {
            Some(Mention::Senator(p)) => p,
            Some(other) => {
                let shown = self.display(&other, committee);
                return match committee {
                    Some(c) => role(l, &shown, c.as_str()),
                    None => shown,
                };
            }
            None => return loc.to_string(),
        };
        match loc.senate() {
            // A seat in a connected Senate itself (e.g. `/senate/dark-conclave::commons::senator::...`):
            // resolve its alias on that committee from `self.aliases` and name it with its committee.
            Some(senate) if self.senates.contains(senate.name()) => {
                let name = self.senator(&inner, committee);
                match committee {
                    Some(c) => role(l, &name, c.as_str()),
                    None => name,
                }
            }
            // A seat in a child Senate: the alias it declares, with the
            // child's name. If it isn't a known child but its committee alias
            // exists locally in `self.aliases`, prefer that alias + committee.
            Some(senate) => {
                let child = senate.name();
                let child_entry = self.children.iter().find(|c| c.name == *child);
                if let Some(c) = child_entry {
                    let declared = c
                        .seats
                        .iter()
                        .find(|s| Some(&s.committee) == committee && s.senator == inner)
                        .and_then(|s| s.alias.clone());
                    return role(
                        l,
                        &declared.as_ref().map_or_else(
                            || senate_core::alias::short_name(&inner),
                            ToString::to_string,
                        ),
                        child.as_str(),
                    );
                }
                if let Some(c) = committee {
                    let resolved = self.senator(&inner, Some(c));
                    if resolved != senate_core::alias::short_name(&inner)
                        && resolved != inner.as_str()
                    {
                        return role(l, &resolved, c.as_str());
                    }
                }
                role(l, &senate_core::alias::short_name(&inner), child.as_str())
            }
            // A seat here, named with its committee.
            None => {
                let name = self.senator(&inner, committee);
                match committee {
                    Some(c) => role(l, &name, c.as_str()),
                    None => name,
                }
            }
        }
    }
}

/// A seat in a child Senate as people are shown it: `refund-dev
/// (carol-desk)` / `refund-dev（carol-desk）`.
pub fn seat_name(l: Locale, name: &str, child: &str) -> String {
    role(l, name, child)
}

/// `name (what)` / `name（what）`.
fn role(l: Locale, name: &str, what: &str) -> String {
    match l {
        Locale::Zh => format!("{name}（{what}）"),
        Locale::En => format!("{name} ({what})"),
    }
}

/// The id a mention stands for, as written without brackets.
pub fn id_of(mention_text: &str) -> String {
    mention_text
        .trim_start_matches('[')
        .trim_end_matches(']')
        .to_string()
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use senate_core::alias::CommitteeAliases;
    use senate_core::{ChildSeat, Name, PresenceState};

    fn committee(c: &str) -> CommitteeId {
        CommitteeId::new(c).unwrap()
    }

    fn names(locale: Locale) -> Names {
        let mut table = CommitteeAliases::new();
        table
            .set(
                &committee("senate"),
                "senate-chair".parse().unwrap(),
                "claude-a956".parse().unwrap(),
            )
            .unwrap();
        table
            .set(
                &committee("other"),
                "chair2".parse().unwrap(),
                "claude-a956".parse().unwrap(),
            )
            .unwrap();
        table
            .set(
                &committee("senate"),
                "windows".parse().unwrap(),
                "claude-b111".parse().unwrap(),
            )
            .unwrap();
        Names {
            people: People::new([Name::new("alice").unwrap()]),
            aliases: Some(KnownAliases::Scoped(table)),
            senates: Vec::new(),
            children: vec![ChildSenate {
                seats: vec![ChildSeat {
                    dir: None,
                    branch: None,
                    committee: committee("senate"),
                    senator: "claude-c222".parse().unwrap(),
                    alias: Some("refund-dev".parse().unwrap()),
                    duty: None,
                    presence: PresenceState::Online,
                    paused: false,
                }],
                ..ChildSenate::new(
                    Name::new("carol-desk").unwrap(),
                    "claude-d333".parse().unwrap(),
                )
            }],
            locale,
        }
    }

    fn shown(n: &Names, text: &str, c: Option<&str>) -> String {
        let found = Mention::scan(text).into_iter().next().unwrap();
        n.display(&found.mention, c.map(committee).as_ref())
    }

    #[test]
    fn desk_destinations_use_the_alias_on_the_destination_committee() {
        let names = names(Locale::En);
        let address = "senate::senator::claude-a956";
        assert_eq!(
            names.desk_destination(address, Locale::En),
            "senate-chair in senate"
        );
        assert_eq!(
            names.desk_destination(address, Locale::Zh),
            "senate 的 senate-chair"
        );
    }

    #[test]
    fn a_mention_is_shown_by_its_alias_on_the_committee_in_view() {
        let n = names(Locale::En);
        assert_eq!(
            shown(&n, "[senator::claude-a956]", Some("senate")),
            "senate-chair"
        );
        assert_eq!(shown(&n, "[senator::claude-a956]", Some("other")), "chair2");
        assert_eq!(
            shown(&n, "[senator::claude-a956]", Some("third")),
            "claude-a956"
        );
        // No committee in view: only an agent's one alias counts.
        assert_eq!(shown(&n, "[senator::claude-a956]", None), "claude-a956");
        assert_eq!(shown(&n, "[senator::claude-b111]", None), "windows");
        assert_eq!(shown(&n, "[senator::alice]", None), "alice");
    }

    #[test]
    fn roles_and_child_seats_read_as_names() {
        let n = names(Locale::En);
        assert_eq!(
            shown(&n, "[speaker::claude-b111]", Some("senate")),
            "windows (Speaker)"
        );
        assert_eq!(shown(&n, "[speaker]", None), "Speaker");
        assert_eq!(shown(&n, "[senator::*]", None), "any agent");
        assert_eq!(
            shown(&n, "[/carol-desk::senate::senator::claude-c222]", None),
            "refund-dev (carol-desk)"
        );
        let zh = names(Locale::Zh);
        assert_eq!(
            shown(&zh, "[/carol-desk::senate::senator::claude-c222]", None),
            "refund-dev（carol-desk）"
        );
        assert_eq!(
            shown(&zh, "[speaker::claude-b111]", Some("senate")),
            "windows（Speaker）"
        );
    }

    #[test]
    fn without_aliases_a_mention_is_its_name() {
        let n = Names::default();
        assert_eq!(
            shown(&n, "[senator::claude-a956]", Some("senate")),
            "claude-a956"
        );
        assert_eq!(id_of("[senator::claude-a956]"), "senator::claude-a956");
    }

    #[test]
    fn qualified_locator_on_another_committee_of_this_senate_uses_its_committee_alias() {
        let mut table = CommitteeAliases::new();
        table
            .set(
                &committee("commons"),
                "main".parse().unwrap(),
                "agy-442df79f-a565-400b-a774-dbeece66f1e6".parse().unwrap(),
            )
            .unwrap();
        let n = Names {
            aliases: Some(KnownAliases::Scoped(table)),
            senates: vec![Name::new("dark-conclave").unwrap()],
            locale: Locale::En,
            ..Default::default()
        };
        assert_eq!(
            shown(
                &n,
                "[/senate/dark-conclave::commons::senator::agy-442df79f-a565-400b-a774-dbeece66f1e6]",
                Some("senate"),
            ),
            "main (commons)"
        );
        assert_eq!(
            n.desk_origin(
                "/senate/dark-conclave::commons::senator::agy-442df79f-a565-400b-a774-dbeece66f1e6 #1095",
                Locale::En,
            ),
            "main (commons) #1095"
        );
        assert_eq!(
            n.desk_origin(
                "/senate/dark-conclave::commons::senator::agy-442df79f-a565-400b-a774-dbeece66f1e6 #1095",
                Locale::Zh,
            ),
            "main（commons） #1095"
        );
    }
}
