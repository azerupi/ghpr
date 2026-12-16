//! Pull requests that wait on others to merge first.
//!
//! A dependency comes from one of two places: a stacked branch (the PR's base
//! is another open PR's head), found automatically, or a link you add
//! yourself, kept in the local state. Both are drawn and filtered the same.
//! A dependency stops a PR from merging, not from being reviewed: an open one
//! turns `merge` into `blocked`, and one closed without merging sends it back
//! to the author.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::str::FromStr;

use jiff::Timestamp;
use serde::{Deserialize, Serialize};

use super::{CiState, Mergeable, Pr, RepoName, Role, Turn};
use crate::github::types::RawRelated;

/// A pull request by repo and number: `acme/api#12`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct PrRef {
    pub repo: RepoName,
    pub number: u64,
}

impl PrRef {
    pub fn of(pr: &Pr) -> Self {
        PrRef {
            repo: pr.repo.clone(),
            number: pr.number,
        }
    }

    /// The same PR, however the owner and repo are capitalized (GitHub
    /// ignores case there).
    pub fn same(&self, other: &PrRef) -> bool {
        self.number == other.number
            && self.repo.owner.eq_ignore_ascii_case(&other.repo.owner)
            && self.repo.name.eq_ignore_ascii_case(&other.repo.name)
    }

    /// `#12` when it's in `from`, `acme/api#12` otherwise.
    pub fn short(&self, from: &RepoName) -> String {
        if self.repo == *from {
            format!("#{}", self.number)
        } else {
            self.to_string()
        }
    }

    /// `#12` or `12` (in `repo`), `acme/api#12`, or a PR's URL.
    pub fn parse_in(text: &str, repo: &RepoName) -> Result<Self, String> {
        let text = text.trim();
        let number = |n: &str| {
            n.parse::<u64>()
                .ok()
                .filter(|n| *n > 0)
                .ok_or_else(|| format!("not a PR number: {n:?}"))
        };
        if let Some(rest) = text
            .strip_prefix("https://github.com/")
            .or_else(|| text.strip_prefix("http://github.com/"))
            .or_else(|| text.strip_prefix("github.com/"))
        {
            let parts: Vec<&str> = rest.split(['/', '#', '?']).collect();
            return match parts.as_slice() {
                [owner, name, "pull", n, ..] => Ok(PrRef {
                    repo: format!("{owner}/{name}").parse()?,
                    number: number(n)?,
                }),
                _ => Err(format!("not a pull request URL: {text}")),
            };
        }
        match text.split_once('#') {
            Some(("", n)) => Ok(PrRef {
                repo: repo.clone(),
                number: number(n)?,
            }),
            Some((name, n)) => Ok(PrRef {
                repo: name.parse()?,
                number: number(n)?,
            }),
            None if !text.is_empty() && text.chars().all(|c| c.is_ascii_digit()) => Ok(PrRef {
                repo: repo.clone(),
                number: number(text)?,
            }),
            None => Err(format!(
                "expected #123, owner/repo#123, or a PR URL, got {text:?}"
            )),
        }
    }
}

impl fmt::Display for PrRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}#{}", self.repo, self.number)
    }
}

impl FromStr for PrRef {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.split_once('#') {
            Some((repo, n)) if !repo.is_empty() => Ok(PrRef {
                repo: repo.parse()?,
                number: n.parse().map_err(|_| format!("not a PR number: {n:?}"))?,
            }),
            _ => Err(format!("expected owner/repo#123, got {s:?}")),
        }
    }
}

impl TryFrom<String> for PrRef {
    type Error = String;

    fn try_from(s: String) -> Result<Self, Self::Error> {
        s.parse()
    }
}

impl From<PrRef> for String {
    fn from(r: PrRef) -> Self {
        r.to_string()
    }
}

/// Where a dependency comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DepSource {
    /// The PR's base branch is the other one's head.
    Stack,
    /// Added with `D`, kept in the local state.
    Manual,
}

impl DepSource {
    pub fn label(self) -> &'static str {
        match self {
            DepSource::Stack => "stack",
            DepSource::Manual => "you",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DepState {
    Open,
    Merged,
    /// Closed without merging.
    Closed,
    /// Not looked up (yet): treated as open.
    Unknown,
}

impl DepState {
    pub fn label(self) -> &'static str {
        match self {
            DepState::Open => "open",
            DepState::Merged => "merged",
            DepState::Closed => "closed",
            DepState::Unknown => "not known yet",
        }
    }

    /// Still in the way.
    pub fn waiting(self) -> bool {
        matches!(self, DepState::Open | DepState::Unknown)
    }

    fn from_api(state: &str) -> DepState {
        match state {
            "OPEN" => DepState::Open,
            "MERGED" => DepState::Merged,
            "CLOSED" => DepState::Closed,
            _ => DepState::Unknown,
        }
    }
}

/// A PR that another waits on.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Dep {
    pub pr: PrRef,
    pub source: DepSource,
    pub state: DepState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
}

/// A dependency you added, or a stacked one you hid. Stored in the local
/// state, by repo and number so either end can be outside every view.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Link {
    /// The PR that waits.
    pub from: PrRef,
    /// The PR it waits on.
    pub to: PrRef,
    /// Hides a stacked-branch dependency instead of adding one.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub hide: bool,
    pub added: Timestamp,
    /// The last time either end was part of a fetched view.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_present: Option<Timestamp>,
}

/// What's known about a PR that others may depend on: from a view, or
/// looked up because a view's PRs name it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Related {
    pub pr: PrRef,
    pub title: String,
    pub url: String,
    pub state: DepState,
    pub head_ref: String,
    pub base_ref: String,
    /// Its branch is in a fork, so nothing in the repo is stacked on it.
    pub cross_repo: bool,
}

impl Related {
    pub fn of(pr: &Pr) -> Self {
        Related {
            pr: PrRef::of(pr),
            title: pr.title.clone(),
            url: pr.url.clone(),
            // Views only list open PRs.
            state: DepState::Open,
            head_ref: pr.head_ref.clone(),
            base_ref: pr.base_ref.clone(),
            cross_repo: pr.cross_repo,
        }
    }

    pub fn from_raw(raw: RawRelated) -> Option<Self> {
        Some(Related {
            pr: PrRef {
                repo: raw.repository.name_with_owner.parse().ok()?,
                number: raw.number,
            },
            title: raw.title,
            url: raw.url,
            state: DepState::from_api(&raw.state),
            head_ref: raw.head_ref_name,
            base_ref: raw.base_ref_name,
            cross_repo: raw.is_cross_repository,
        })
    }
}

/// Something to ask GitHub so a view's PRs can be linked up.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum Lookup {
    /// A PR a link names.
    Pr(PrRef),
    /// The open PRs whose branch is `branch`: what a PR targeting it is
    /// stacked on.
    Head { repo: RepoName, branch: String },
}

/// What to look up for `prs`: the other end of links that touch them, and the
/// PR each one off its repo's default branch may be stacked on. Whatever
/// `prs` already include is left out.
pub fn lookups(prs: &[Pr], links: &[Link]) -> Vec<Lookup> {
    let loaded: BTreeSet<PrRef> = prs.iter().map(PrRef::of).collect();
    let heads: BTreeSet<(&RepoName, &str)> = prs
        .iter()
        .filter(|pr| !pr.cross_repo)
        .map(|pr| (&pr.repo, pr.head_ref.as_str()))
        .collect();
    let mut out = BTreeSet::new();
    for link in links {
        if loaded.contains(&link.from) || loaded.contains(&link.to) {
            for end in [&link.from, &link.to] {
                if !loaded.contains(end) {
                    out.insert(Lookup::Pr(end.clone()));
                }
            }
        }
    }
    for pr in prs {
        if pr.off_default && !heads.contains(&(&pr.repo, pr.base_ref.as_str())) {
            out.insert(Lookup::Head {
                repo: pr.repo.clone(),
                branch: pr.base_ref.clone(),
            });
        }
    }
    out.into_iter().collect()
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Edge {
    from: PrRef,
    to: PrRef,
    source: DepSource,
}

/// Who waits on whom, among every PR ghpr knows about.
#[derive(Debug, Clone, Default)]
pub struct Graph {
    known: BTreeMap<PrRef, Related>,
    edges: Vec<Edge>,
    /// Stacked dependencies the links hide, for listing them so they can be
    /// shown again.
    hidden: Vec<Edge>,
}

impl Graph {
    /// `prs` are what the views hold; `related`, what was looked up. A PR in
    /// a view is open, unless a lookup found it merged or closed since.
    pub fn new<'a>(
        prs: impl IntoIterator<Item = &'a Pr>,
        related: impl IntoIterator<Item = &'a Related>,
        links: &[Link],
    ) -> Self {
        let mut known: BTreeMap<PrRef, Related> = related
            .into_iter()
            .map(|r| (r.pr.clone(), r.clone()))
            .collect();
        for pr in prs {
            let r = PrRef::of(pr);
            if known.get(&r).is_none_or(|k| k.state.waiting()) {
                known.insert(r, Related::of(pr));
            }
        }

        let mut heads: BTreeMap<(&RepoName, &str), Vec<&PrRef>> = BTreeMap::new();
        for info in known.values() {
            if info.state == DepState::Open && !info.cross_repo {
                heads
                    .entry((&info.pr.repo, info.head_ref.as_str()))
                    .or_default()
                    .push(&info.pr);
            }
        }
        let hides: BTreeSet<(&PrRef, &PrRef)> = links
            .iter()
            .filter(|l| l.hide)
            .map(|l| (&l.from, &l.to))
            .collect();
        let mut edges = Vec::new();
        let mut hidden = Vec::new();
        for info in known.values().filter(|i| i.state == DepState::Open) {
            for parent in heads
                .get(&(&info.pr.repo, info.base_ref.as_str()))
                .into_iter()
                .flatten()
            {
                if **parent == info.pr {
                    continue;
                }
                let edge = Edge {
                    from: info.pr.clone(),
                    to: (*parent).clone(),
                    source: DepSource::Stack,
                };
                if hides.contains(&(&edge.from, &edge.to)) {
                    hidden.push(edge);
                } else {
                    edges.push(edge);
                }
            }
        }
        for link in links.iter().filter(|l| !l.hide) {
            if !edges.iter().any(|e| e.from == link.from && e.to == link.to) {
                edges.push(Edge {
                    from: link.from.clone(),
                    to: link.to.clone(),
                    source: DepSource::Manual,
                });
            }
        }
        Graph {
            known,
            edges,
            hidden,
        }
    }

    pub fn info(&self, pr: &PrRef) -> Option<&Related> {
        self.known.get(pr)
    }

    /// The PR as GitHub spells it, if it's known, however `pr` is capitalized.
    pub fn canonical(&self, pr: &PrRef) -> Option<&PrRef> {
        self.known
            .get_key_value(pr)
            .map(|(k, _)| k)
            .or_else(|| self.known.keys().find(|k| k.same(pr)))
    }

    fn state(&self, pr: &PrRef) -> DepState {
        self.known.get(pr).map_or(DepState::Unknown, |i| i.state)
    }

    /// What `pr` waits on (or waited on, for merged ones).
    pub fn depends_on(&self, pr: &PrRef) -> Vec<Dep> {
        self.edges
            .iter()
            .filter(|e| e.from == *pr)
            .map(|e| Dep {
                pr: e.to.clone(),
                source: e.source,
                state: self.state(&e.to),
                title: self.known.get(&e.to).map(|i| i.title.clone()),
            })
            .collect()
    }

    /// The open PRs that wait on `pr`.
    pub fn blocks(&self, pr: &PrRef) -> Vec<PrRef> {
        let mut out: Vec<PrRef> = self
            .edges
            .iter()
            .filter(|e| e.to == *pr && self.state(&e.from) == DepState::Open)
            .map(|e| e.from.clone())
            .collect();
        out.dedup();
        out
    }

    /// Every PR that waits on `pr`, open or not, and why.
    pub fn dependents(&self, pr: &PrRef) -> Vec<(PrRef, DepSource)> {
        self.edges
            .iter()
            .filter(|e| e.to == *pr)
            .map(|e| (e.from.clone(), e.source))
            .collect()
    }

    /// Stacked dependencies of `pr`, either way, that a link hides.
    pub fn hidden(&self, pr: &PrRef) -> Vec<(PrRef, PrRef)> {
        self.hidden
            .iter()
            .filter(|e| e.from == *pr || e.to == *pr)
            .map(|e| (e.from.clone(), e.to.clone()))
            .collect()
    }

    /// Whether `from` waits on `to`, from either source.
    pub fn linked(&self, from: &PrRef, to: &PrRef) -> Option<DepSource> {
        self.edges
            .iter()
            .find(|e| e.from == *from && e.to == *to)
            .map(|e| e.source)
    }

    /// Whether making `from` wait on `to` would close a loop: `to` already
    /// waits on `from`, directly or through others.
    pub fn would_cycle(&self, from: &PrRef, to: &PrRef) -> bool {
        let mut stack = vec![to];
        let mut seen = BTreeSet::new();
        while let Some(at) = stack.pop() {
            if at == from {
                return true;
            }
            if seen.insert(at) {
                stack.extend(self.edges.iter().filter(|e| e.from == *at).map(|e| &e.to));
            }
        }
        false
    }
}

/// Fill in each PR's dependencies and what it blocks, and hold back the turn
/// of those waiting on another PR: `merge` becomes `blocked` while one is
/// open, and the author's (yours, on your own PRs) when one was closed
/// without merging. A turn that's only the author's because of failing CI or
/// conflicts is `blocked` too while one is open: the rebase onto it, once it
/// merges, is when to fix them. Safe to run again whenever the links or data
/// change.
pub fn apply(prs: &mut [Pr], graph: &Graph, viewer: &str) {
    for pr in prs {
        if let Some(turn) = pr.turn_without_deps.take() {
            pr.turn = turn;
        }
        let r = PrRef::of(pr);
        pr.depends_on = graph.depends_on(&r);
        pr.blocks = graph.blocks(&r);
        let mine = pr
            .author
            .as_deref()
            .is_some_and(|a| a.eq_ignore_ascii_case(viewer));
        let held = if pr.turn == Turn::Merge {
            if pr.depends_on.iter().any(|d| d.state == DepState::Closed) {
                Some(if mine { Turn::Me } else { Turn::Author })
            } else if pr.waits() {
                Some(Turn::Blocked)
            } else {
                None
            }
        } else if pr.waits() && only_broken(pr, mine) {
            Some(Turn::Blocked)
        } else {
            None
        };
        if let Some(turn) = held {
            pr.turn_without_deps = Some(pr.turn);
            pr.turn = turn;
        }
    }
}

/// Whether the PR is its author's turn only because CI fails or it conflicts:
/// nobody's feedback is waiting for an answer, and it isn't leaving a merge queue.
fn only_broken(pr: &Pr, mine: bool) -> bool {
    let authors_turn = if mine {
        pr.turn == Turn::Me
    } else {
        pr.turn == Turn::Author
    };
    let broken = pr.ci == CiState::Fail || pr.mergeable == Mergeable::Conflicting;
    // The author acted last; a reviewer's word (yours, on someone else's PR) is
    // still to be answered.
    let authors_word = pr
        .last_activity
        .as_ref()
        .is_none_or(|a| a.role == if mine { Role::Me } else { Role::Author });
    authors_turn && broken && authors_word && pr.queue.is_none()
}

/// Mark the PRs in `priority` as such, and every open PR one of them waits
/// on, directly or through others, as blocking it: getting those merged is what
/// the priority needs. Run after [`apply`]; the priority PRs needn't be in `prs`.
pub fn mark_priority(prs: &mut [Pr], graph: &Graph, priority: &[PrRef]) {
    let mut blocking: BTreeMap<PrRef, Vec<PrRef>> = BTreeMap::new();
    // A PR in several views is named once per view.
    let roots: BTreeSet<&PrRef> = priority.iter().collect();
    for root in roots {
        let mut seen = BTreeSet::from([root.clone()]);
        let mut stack = vec![root.clone()];
        while let Some(at) = stack.pop() {
            for dep in graph.depends_on(&at) {
                if dep.state.waiting() && seen.insert(dep.pr.clone()) {
                    blocking
                        .entry(dep.pr.clone())
                        .or_default()
                        .push(root.clone());
                    stack.push(dep.pr);
                }
            }
        }
    }
    for pr in prs {
        let r = PrRef::of(pr);
        pr.priority = priority.contains(&r);
        pr.blocks_priority = blocking.remove(&r).unwrap_or_default();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Activity, ActivityKind};
    use crate::test_support::{now, pr};

    fn r(s: &str) -> PrRef {
        s.parse().unwrap()
    }

    fn link(from: &str, to: &str) -> Link {
        Link {
            from: r(from),
            to: r(to),
            hide: false,
            added: now(),
            last_present: None,
        }
    }

    /// `child` (in acme/api) targets `parent`'s branch.
    fn stacked(parent: u64, child: u64) -> (Pr, Pr) {
        let mut a = pr(parent);
        a.head_ref = format!("feature-{parent}");
        let mut b = pr(child);
        b.head_ref = format!("feature-{child}");
        b.base_ref = a.head_ref.clone();
        b.off_default = true;
        (a, b)
    }

    #[test]
    fn parses_references() {
        let api: RepoName = "acme/api".parse().unwrap();
        for (text, want) in [
            ("#12", "acme/api#12"),
            ("12", "acme/api#12"),
            ("acme/web#3", "acme/web#3"),
            ("https://github.com/acme/web/pull/3", "acme/web#3"),
            ("https://github.com/acme/web/pull/3/files", "acme/web#3"),
            ("github.com/acme/web/pull/3#discussion", "acme/web#3"),
        ] {
            assert_eq!(PrRef::parse_in(text, &api), Ok(r(want)), "{text}");
        }
        assert!(r("Acme/API#3").same(&r("acme/api#3")));
        assert!(!r("acme/api#4").same(&r("acme/api#3")));
        for bad in ["", "#", "#0", "abc", "https://github.com/acme/web/issues/3"] {
            assert!(PrRef::parse_in(bad, &api).is_err(), "{bad}");
        }
        assert_eq!(r("acme/web#3").short(&api), "acme/web#3");
        assert_eq!(r("acme/api#3").short(&api), "#3");
    }

    #[test]
    fn stacked_branches_depend_on_their_parent() {
        let (a, b) = stacked(1, 2);
        let graph = Graph::new([&a, &b], [], &[]);
        assert_eq!(graph.canonical(&r("ACME/Api#1")), Some(&PrRef::of(&a)));
        let deps = graph.depends_on(&PrRef::of(&b));
        assert_eq!(deps.len(), 1);
        assert_eq!(deps[0].pr, PrRef::of(&a));
        assert_eq!(deps[0].source, DepSource::Stack);
        assert_eq!(deps[0].state, DepState::Open);
        assert_eq!(graph.blocks(&PrRef::of(&a)), [PrRef::of(&b)]);
        assert!(graph.depends_on(&PrRef::of(&a)).is_empty());
    }

    #[test]
    fn forks_and_other_repos_are_not_stacks() {
        let (mut a, b) = stacked(1, 2);
        a.cross_repo = true;
        assert!(
            Graph::new([&a, &b], [], &[])
                .depends_on(&PrRef::of(&b))
                .is_empty()
        );
        let (mut a, b) = stacked(1, 2);
        a.repo = "acme/web".parse().unwrap();
        assert!(
            Graph::new([&a, &b], [], &[])
                .depends_on(&PrRef::of(&b))
                .is_empty()
        );
    }

    #[test]
    fn looked_up_parents_count_and_hidden_links_hide_them() {
        let (a, b) = stacked(1, 2);
        let graph = Graph::new([&b], [&Related::of(&a)], &[]);
        assert_eq!(graph.depends_on(&PrRef::of(&b)).len(), 1);

        let mut hide = link("acme/api#2", "acme/api#1");
        hide.hide = true;
        let graph = Graph::new([&a, &b], [], &[hide]);
        assert!(graph.depends_on(&PrRef::of(&b)).is_empty());
        assert_eq!(
            graph.hidden(&PrRef::of(&a)),
            [(r("acme/api#2"), r("acme/api#1"))]
        );
    }

    #[test]
    fn manual_links_take_the_state_of_what_they_name() {
        let b = pr(2);
        let mut merged = Related::of(&pr(9));
        merged.pr = r("acme/web#9");
        merged.state = DepState::Merged;
        let links = [
            link("acme/api#2", "acme/web#9"),
            link("acme/api#2", "acme/web#10"),
        ];
        let graph = Graph::new([&b], [&merged], &links);
        let deps = graph.depends_on(&PrRef::of(&b));
        assert_eq!(
            deps.iter().map(|d| (d.state, d.source)).collect::<Vec<_>>(),
            [
                (DepState::Merged, DepSource::Manual),
                (DepState::Unknown, DepSource::Manual)
            ]
        );
        // A merged dependent doesn't count as blocked.
        assert_eq!(graph.blocks(&r("acme/web#10")), [PrRef::of(&b)]);
        let links = [link("acme/web#9", "acme/api#2")];
        assert!(
            Graph::new([&b], [&merged], &links)
                .blocks(&PrRef::of(&b))
                .is_empty()
        );
    }

    #[test]
    fn priority_lifts_what_it_waits_on() {
        // 3 waits on 2, which waits on 1 (merged) and on web#9 (open).
        let (a, b, c) = (pr(1), pr(2), pr(3));
        let mut merged = Related::of(&a);
        merged.state = DepState::Merged;
        let mut web = Related::of(&pr(9));
        web.pr = r("acme/web#9");
        let links = [
            link("acme/api#3", "acme/api#2"),
            link("acme/api#2", "acme/api#1"),
            link("acme/api#2", "acme/web#9"),
        ];
        let graph = Graph::new([&b, &c], [&merged, &web], &links);
        let mut prs = vec![a, b, c];
        mark_priority(&mut prs, &graph, &[r("acme/api#3")]);
        let lifted = |pr: &Pr| pr.blocks_priority.clone();
        assert!(prs[2].priority);
        assert!(lifted(&prs[2]).is_empty(), "nothing waits on 3");
        assert_eq!(lifted(&prs[1]), [r("acme/api#3")], "what 3 waits on");
        assert!(lifted(&prs[0]).is_empty(), "merged: nothing to lift");
        assert!(!prs[1].priority && !prs[0].priority);

        // The other way round lifts nothing: 1 and 2 don't wait on 3.
        mark_priority(&mut prs, &graph, &[r("acme/api#2")]);
        assert!(lifted(&prs[2]).is_empty());
        assert!(prs[1].priority && !prs[2].priority);
    }

    #[test]
    fn priority_needs_no_row_and_survives_cycles() {
        let (a, b) = (pr(1), pr(2));
        let links = [
            link("acme/api#1", "acme/api#2"),
            link("acme/api#2", "acme/api#1"),
            link("acme/api#7", "acme/api#2"),
        ];
        let graph = Graph::new([&a, &b], [], &links);
        // #7 isn't among the PRs (filtered out, or in another view); #1 is
        // named twice, as it is when it's in two views.
        let mut prs = vec![a, b];
        let priority = [r("acme/api#7"), r("acme/api#1"), r("acme/api#1")];
        mark_priority(&mut prs, &graph, &priority);
        assert!(prs[0].priority);
        assert_eq!(prs[0].blocks_priority, [r("acme/api#7")], "via #2");
        assert_eq!(
            prs[1].blocks_priority,
            [r("acme/api#1"), r("acme/api#7")],
            "each once"
        );
    }

    #[test]
    fn cycles_are_found() {
        let links = [
            link("acme/api#2", "acme/api#1"),
            link("acme/api#3", "acme/api#2"),
        ];
        let graph = Graph::new([], [], &links);
        assert!(graph.would_cycle(&r("acme/api#1"), &r("acme/api#3")));
        assert!(graph.would_cycle(&r("acme/api#1"), &r("acme/api#1")));
        assert!(!graph.would_cycle(&r("acme/api#3"), &r("acme/api#1")));
    }

    #[test]
    fn an_open_dependency_holds_back_merging_but_not_reviewing() {
        let (a, mut b) = stacked(1, 2);
        b.turn = Turn::Merge;
        let mut reviewing = b.clone();
        reviewing.turn = Turn::Me;
        let graph = Graph::new([&a, &b], [], &[]);
        let mut prs = [b, reviewing];
        apply(&mut prs, &graph, "me");
        assert_eq!(prs[0].turn, Turn::Blocked);
        assert_eq!(prs[1].turn, Turn::Me);

        // Once the parent is gone (merged), the turn comes back.
        let graph = Graph::new([&prs[0]], [], &[]);
        apply(&mut prs, &graph, "me");
        assert_eq!(prs[0].turn, Turn::Merge);
        assert!(prs[0].depends_on.is_empty());
    }

    #[test]
    fn red_ci_or_conflicts_wait_for_the_rebase_onto_an_open_dependency() {
        let (a, mut b) = stacked(1, 2);
        b.ci = CiState::Fail;
        b.turn = Turn::Author;
        b.last_activity = Some(Activity {
            who: "alice".into(),
            role: Role::Author,
            kind: ActivityKind::Commit,
            at: now(),
        });
        let mut mine = b.clone();
        mine.author = Some("me".into());
        mine.turn = Turn::Me;
        mine.last_activity.as_mut().unwrap().role = Role::Me;
        let mut feedback = mine.clone();
        feedback.last_activity.as_mut().unwrap().role = Role::Reviewer;
        let mut conflict = b.clone();
        conflict.ci = CiState::Pass;
        conflict.mergeable = Mergeable::Conflicting;
        let graph = Graph::new([&a, &b], [], &[]);
        let mut prs = [b, mine, feedback, conflict];
        apply(&mut prs, &graph, "me");
        let turns: Vec<Turn> = prs.iter().map(|p| p.turn).collect();
        assert_eq!(
            turns,
            [Turn::Blocked, Turn::Blocked, Turn::Me, Turn::Blocked],
            "a reviewer's feedback is still to answer"
        );

        // Once the parent merges, fixing them is the author's turn again.
        let graph = Graph::new([&prs[0]], [], &[]);
        apply(&mut prs, &graph, "me");
        let turns: Vec<Turn> = prs.iter().map(|p| p.turn).collect();
        assert_eq!(turns, [Turn::Author, Turn::Me, Turn::Me, Turn::Author]);
    }

    #[test]
    fn a_closed_dependency_goes_back_to_the_author() {
        let mut b = pr(2);
        b.turn = Turn::Merge;
        let mut closed = Related::of(&pr(1));
        closed.state = DepState::Closed;
        let graph = Graph::new([&b], [&closed], &[link("acme/api#2", "acme/api#1")]);
        let mut prs = [b.clone(), b];
        prs[1].author = Some("me".into());
        apply(&mut prs, &graph, "me");
        assert_eq!(prs[0].turn, Turn::Author);
        assert_eq!(prs[1].turn, Turn::Me);
    }

    #[test]
    fn lookups_cover_link_ends_and_stack_parents_not_loaded() {
        let (a, b) = stacked(1, 2);
        let links = [
            link("acme/api#2", "acme/web#5"),
            link("acme/web#7", "acme/api#1"),
            link("acme/web#8", "acme/web#9"),
        ];
        assert_eq!(
            lookups(&[a.clone(), b.clone()], &links),
            [Lookup::Pr(r("acme/web#5")), Lookup::Pr(r("acme/web#7"))]
        );
        assert_eq!(
            lookups(&[b], &[]),
            [Lookup::Head {
                repo: "acme/api".parse().unwrap(),
                branch: "feature-1".into()
            }]
        );
    }
}
