//! What differs between two states of a repository's refs.

use crate::git::RefState;
use serde::{Deserialize, Serialize};

/// Names listed per kind of ref and operation; the counts are always complete.
const MAX_NAMES: usize = 50;
/// Names shown per kind of ref and operation in text output.
const SHOWN_NAMES: usize = 5;

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
pub struct Changes {
    /// Set instead of the other fields when there was no previous backup to compare with.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub new_repository: Option<RefCounts>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_branch: Option<DefaultBranch>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub branches: Option<KindChanges>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tags: Option<KindChanges>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pull_requests: Option<KindChanges>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub other_refs: Option<KindChanges>,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
pub struct RefCounts {
    pub branches: usize,
    pub tags: usize,
    pub pull_requests: usize,
    pub other_refs: usize,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct DefaultBranch {
    pub from: Option<String>,
    pub to: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(default)]
pub struct KindChanges {
    #[serde(skip_serializing_if = "Names::is_empty")]
    pub added: Names,
    #[serde(skip_serializing_if = "Names::is_empty")]
    pub updated: Names,
    #[serde(skip_serializing_if = "Names::is_empty")]
    pub deleted: Names,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
pub struct Names {
    pub count: usize,
    /// Short names, at most [`MAX_NAMES`] of them.
    pub names: Vec<String>,
}

impl Names {
    fn is_empty(&self) -> bool {
        self.count == 0
    }

    fn push(&mut self, name: &str) {
        self.count += 1;
        if self.names.len() < MAX_NAMES {
            self.names.push(name.to_owned());
        }
    }
}

#[derive(Clone, Copy)]
enum Kind {
    Branch,
    Tag,
    PullRequest,
    Other,
}

/// The kind of a ref and the name to show for it.
fn classify(name: &str) -> (Kind, &str) {
    for (prefix, kind) in [
        ("refs/heads/", Kind::Branch),
        ("refs/tags/", Kind::Tag),
        ("refs/pull/", Kind::PullRequest),
    ] {
        if let Some(short) = name.strip_prefix(prefix) {
            return (kind, short);
        }
    }
    (Kind::Other, name)
}

impl Changes {
    /// `None` if nothing differs. Without a `previous` state the repository is new.
    pub fn between(previous: Option<&RefState>, current: &RefState) -> Option<Self> {
        let mut changes = Self::default();
        let Some(previous) = previous else {
            let mut counts = RefCounts::default();
            for name in current.refs.keys() {
                *match classify(name).0 {
                    Kind::Branch => &mut counts.branches,
                    Kind::Tag => &mut counts.tags,
                    Kind::PullRequest => &mut counts.pull_requests,
                    Kind::Other => &mut counts.other_refs,
                } += 1;
            }
            changes.new_repository = Some(counts);
            return Some(changes);
        };
        for (name, oid) in &current.refs {
            match previous.refs.get(name) {
                None => changes.record(name, |kind| &mut kind.added),
                Some(old) if old != oid => changes.record(name, |kind| &mut kind.updated),
                Some(_) => {}
            }
        }
        for name in previous.refs.keys() {
            if !current.refs.contains_key(name) {
                changes.record(name, |kind| &mut kind.deleted);
            }
        }
        if previous.head != current.head {
            let short = |head: &Option<String>| head.as_deref().map(|h| classify(h).1.to_owned());
            changes.default_branch = Some(DefaultBranch {
                from: short(&previous.head),
                to: short(&current.head),
            });
        }
        (changes != Self::default()).then_some(changes)
    }

    fn record(&mut self, name: &str, operation: fn(&mut KindChanges) -> &mut Names) {
        let (kind, short) = classify(name);
        let changes = match kind {
            Kind::Branch => &mut self.branches,
            Kind::Tag => &mut self.tags,
            Kind::PullRequest => &mut self.pull_requests,
            Kind::Other => &mut self.other_refs,
        };
        operation(changes.get_or_insert_default()).push(short);
    }

    /// One line, such as `default branch main -> dev; branches: +dev -old`.
    pub fn describe(&self) -> String {
        if let Some(counts) = &self.new_repository {
            let parts = [
                (counts.branches, "branch", "branches"),
                (counts.tags, "tag", "tags"),
                (
                    counts.pull_requests,
                    "pull request ref",
                    "pull request refs",
                ),
                (counts.other_refs, "other ref", "other refs"),
            ]
            .into_iter()
            .filter(|(count, ..)| *count > 0)
            .map(|(count, one, many)| format!("{count} {}", if count == 1 { one } else { many }))
            .collect::<Vec<_>>();
            return format!("new repository: {}", parts.join(", "));
        }
        let mut parts = Vec::new();
        if let Some(head) = &self.default_branch {
            let show = |name: &Option<String>| name.clone().unwrap_or_else(|| "(none)".into());
            parts.push(format!(
                "default branch {} -> {}",
                show(&head.from),
                show(&head.to)
            ));
        }
        for (label, kind) in [
            ("branches", &self.branches),
            ("tags", &self.tags),
            ("pull requests", &self.pull_requests),
            ("other refs", &self.other_refs),
        ] {
            let Some(kind) = kind else { continue };
            let mut words = Vec::new();
            for (sign, verb, names) in [
                ('+', "added", &kind.added),
                ('~', "updated", &kind.updated),
                ('-', "deleted", &kind.deleted),
            ] {
                let shown = names.names.len().min(SHOWN_NAMES);
                words.extend(
                    names.names[..shown]
                        .iter()
                        .map(|name| format!("{sign}{name}")),
                );
                if names.count > shown {
                    words.push(format!("({shown} of {} {verb} shown)", names.count));
                }
            }
            parts.push(format!("{label}: {}", words.join(" ")));
        }
        parts.join("; ")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state(head: Option<&str>, refs: &[(&str, &str)]) -> RefState {
        RefState {
            head: head.map(str::to_owned),
            refs: refs
                .iter()
                .map(|(name, oid)| (name.to_string(), oid.to_string()))
                .collect(),
        }
    }

    #[test]
    fn compares_states_by_kind_of_ref() {
        let before = state(
            Some("refs/heads/main"),
            &[
                ("refs/heads/main", "1"),
                ("refs/heads/old", "1"),
                ("refs/tags/v1", "1"),
            ],
        );
        let after = state(
            Some("refs/heads/dev"),
            &[
                ("refs/heads/dev", "2"),
                ("refs/heads/main", "2"),
                ("refs/tags/v1", "1"),
                ("refs/pull/7/head", "2"),
                ("refs/notes/commits", "2"),
            ],
        );
        let changes = Changes::between(Some(&before), &after).unwrap();
        assert_eq!(
            changes.describe(),
            "default branch main -> dev; branches: +dev ~main -old; \
             pull requests: +7/head; other refs: +refs/notes/commits"
        );
        assert_eq!(changes.tags, None);
        assert_eq!(Changes::between(Some(&after), &after), None);
        assert_eq!(
            Changes::between(None, &after).unwrap().describe(),
            "new repository: 2 branches, 1 tag, 1 pull request ref, 1 other ref"
        );
    }

    #[test]
    fn bounds_the_listed_names_but_not_the_counts() {
        let mut after = RefState::default();
        for number in 0..MAX_NAMES + 10 {
            after
                .refs
                .insert(format!("refs/tags/v{number:03}"), "1".into());
        }
        let changes = Changes::between(Some(&RefState::default()), &after).unwrap();
        let added = &changes.tags.as_ref().unwrap().added;
        assert_eq!((added.count, added.names.len()), (60, MAX_NAMES));
        assert_eq!(
            changes.describe(),
            "tags: +v000 +v001 +v002 +v003 +v004 (5 of 60 added shown)"
        );
    }
}
