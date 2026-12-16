//! A single number for "how much does this PR need my attention?".

use std::collections::BTreeMap;

use jiff::Timestamp;
use serde::Deserialize;

use super::{CiState, Mergeable, Pr, Role, Turn};

/// Points added or subtracted per property. Set in the config's `[score]` table.
#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ScoreWeights {
    pub turn_me: i32,
    pub turn_team: i32,
    pub turn_merge: i32,
    pub mentioned: i32,
    /// Waiting on the author, and you acted last.
    pub author_after_me: i32,
    pub waiting_per_day: i32,
    pub cap_waiting_days: i32,
    pub tiny_pr_bonus: i32,
    /// PRs with fewer review lines ([`Pr::review_lines`]) than this get
    /// `tiny_pr_bonus`.
    pub tiny_pr_lines: u32,
    pub small_pr_bonus: i32,
    /// PRs with fewer review lines than this, but not tiny, get `small_pr_bonus`.
    pub small_pr_lines: u32,
    pub ci_failing: i32,
    pub draft: i32,
    pub conflict: i32,
    /// For waiting on another PR that's still open.
    pub depends: i32,
    /// For each open PR waiting on this one.
    pub blocks: i32,
    /// For being marked a priority (`p`).
    pub priority: i32,
    /// For being waited on, directly or through others, by a priority PR.
    pub priority_blocker: i32,
    /// Per label name (case-insensitive).
    pub label: BTreeMap<String, i32>,
    /// Per `owner/repo`.
    pub repo: BTreeMap<String, i32>,
}

impl Default for ScoreWeights {
    fn default() -> Self {
        ScoreWeights {
            turn_me: 100,
            turn_team: 60,
            turn_merge: 40,
            mentioned: 30,
            author_after_me: -40,
            waiting_per_day: 5,
            cap_waiting_days: 10,
            tiny_pr_bonus: 30,
            tiny_pr_lines: 10,
            small_pr_bonus: 15,
            small_pr_lines: 100,
            ci_failing: -40,
            draft: -80,
            conflict: -30,
            depends: -20,
            blocks: 15,
            priority: 200,
            priority_blocker: 200,
            label: BTreeMap::new(),
            repo: BTreeMap::new(),
        }
    }
}

/// The contributions that make up a PR's score, largest first.
pub fn breakdown(pr: &Pr, weights: &ScoreWeights, now: Timestamp) -> Vec<(String, i32)> {
    let mut parts = Vec::new();
    let mut add = |label: String, points: i32| {
        if points != 0 {
            parts.push((label, points));
        }
    };

    // What makes it urgent for you; a demoting snooze takes all of it back.
    let mut urgency = 0;
    let mut add_urgent = |label: String, points: i32| {
        urgency += points;
        add(label, points);
    };
    let on_me = match pr.turn {
        Turn::Me => {
            add_urgent("your turn".into(), weights.turn_me);
            true
        }
        Turn::Team => {
            add_urgent("team's turn".into(), weights.turn_team);
            true
        }
        Turn::Merge => {
            add_urgent("ready to merge".into(), weights.turn_merge);
            true
        }
        Turn::Queued | Turn::Author | Turn::Reviewers | Turn::Blocked => false,
    };
    if pr.mentions_me {
        add_urgent("mentioned".into(), weights.mentioned);
    }
    // Time spent waiting on someone else doesn't make it any more urgent for you.
    if on_me {
        let days = (now.as_second() - pr.waiting_since.as_second()).max(0) / 86_400;
        let days = days.min(weights.cap_waiting_days.max(0) as i64) as i32;
        add_urgent(format!("waiting {days}d"), days * weights.waiting_per_day);
    }
    if pr.demoted {
        add("snoozed".into(), -urgency);
    }
    // Waiting on the author to answer you: nothing to do until they do. When
    // another reviewer spoke last, your own review may still be expected.
    let you_last = pr
        .last_activity
        .as_ref()
        .is_some_and(|a| a.role == Role::Me);
    if pr.turn == Turn::Author && you_last {
        add("you acted last".into(), weights.author_after_me);
    }
    // Small PRs are quick to review, and tiny ones barely need a look.
    let lines = pr.review_lines();
    if lines < weights.tiny_pr_lines {
        add("tiny".into(), weights.tiny_pr_bonus);
    } else if lines < weights.small_pr_lines {
        add("small".into(), weights.small_pr_bonus);
    }
    if pr.ci == CiState::Fail {
        add("CI failing".into(), weights.ci_failing);
    }
    if pr.is_draft {
        add("draft".into(), weights.draft);
    }
    if pr.mergeable == Mergeable::Conflicting {
        add("conflicts".into(), weights.conflict);
    }
    let waiting_on: Vec<String> = pr
        .depends_on
        .iter()
        .filter(|d| d.state.waiting())
        .map(|d| d.pr.short(&pr.repo))
        .collect();
    let waiting = !waiting_on.is_empty();
    if waiting {
        add(
            format!("waits on {}", waiting_on.join(", ")),
            weights.depends,
        );
    }
    // Merging it brings those waiting on it closer; not while it waits itself.
    if !pr.blocks.is_empty() && !waiting {
        let n = pr.blocks.len();
        let s = if n == 1 { "" } else { "s" };
        add(format!("blocks {n} PR{s}"), n as i32 * weights.blocks);
    }
    // Your own judgment; a snooze doesn't take it back. Counted once, even for
    // a priority that another priority waits on.
    if pr.priority {
        add("priority".into(), weights.priority);
    } else if !pr.blocks_priority.is_empty() {
        let names: Vec<String> = pr
            .blocks_priority
            .iter()
            .map(|p| p.short(&pr.repo))
            .collect();
        add(
            format!("blocks priority {}", names.join(", ")),
            weights.priority_blocker,
        );
    }
    for label in &pr.labels {
        if let Some((name, points)) = weights
            .label
            .iter()
            .find(|(l, _)| l.eq_ignore_ascii_case(label))
        {
            add(format!("label {name}"), *points);
        }
    }
    let repo = pr.repo.to_string();
    if let Some((name, points)) = weights
        .repo
        .iter()
        .find(|(r, _)| r.eq_ignore_ascii_case(&repo))
    {
        add(format!("repo {name}"), *points);
    }

    parts.sort_by_key(|(_, points)| -points.abs());
    parts
}

pub fn score(pr: &Pr, weights: &ScoreWeights, now: Timestamp) -> i32 {
    breakdown(pr, weights, now).iter().map(|(_, p)| p).sum()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{now, pr};

    #[test]
    fn my_turn_small_pr_waiting_two_days() {
        let p = pr(1); // turn me, 50 lines, waiting 2d
        let parts = breakdown(&p, &ScoreWeights::default(), now());
        assert_eq!(
            parts,
            [
                ("your turn".into(), 100),
                ("small".into(), 15),
                ("waiting 2d".into(), 10)
            ]
        );
        assert_eq!(score(&p, &ScoreWeights::default(), now()), 125);
    }

    #[test]
    fn penalties_labels_and_repos() {
        let mut p = pr(1);
        p.turn = Turn::Blocked;
        p.is_draft = true;
        p.ci = CiState::Fail;
        p.mergeable = Mergeable::Conflicting;
        p.additions = 500;
        p.labels = vec!["Urgent".into()];
        let mut weights = ScoreWeights::default();
        weights.label.insert("urgent".into(), 50);
        weights.repo.insert("acme/api".into(), 20);
        assert_eq!(score(&p, &weights, now()), -80 - 40 - 30 + 50 + 20);
    }

    #[test]
    fn priority_counts_once_and_beats_your_turn() {
        let weights = ScoreWeights::default();
        let mut p = pr(1);
        p.turn = Turn::Author;
        let base = score(&p, &weights, now());
        p.priority = true;
        p.blocks_priority = vec!["acme/api#9".parse().unwrap()];
        let parts = breakdown(&p, &weights, now());
        assert_eq!(parts[0], ("priority".into(), 200));
        assert!(!parts.iter().any(|(l, _)| l.starts_with("blocks priority")));
        p.priority = false;
        let parts = breakdown(&p, &weights, now());
        assert_eq!(parts[0], ("blocks priority #9".into(), 200));
        assert!(score(&p, &weights, now()) > score(&pr(1), &weights, now()));
        assert_eq!(score(&p, &weights, now()), base + 200);

        // A demoting snooze takes back urgency, not your priority.
        p.turn = Turn::Me;
        p.demoted = true;
        assert!(breakdown(&p, &weights, now()).contains(&("blocks priority #9".into(), 200)));
    }

    #[test]
    fn waiting_only_counts_when_its_on_you() {
        let mut p = pr(1);
        p.waiting_since = "2026-01-01T00:00:00Z".parse().unwrap();
        for turn in [Turn::Author, Turn::Reviewers, Turn::Blocked, Turn::Queued] {
            p.turn = turn;
            let parts = breakdown(&p, &ScoreWeights::default(), now());
            assert!(
                !parts.iter().any(|(l, _)| l.starts_with("waiting")),
                "{turn:?}: {parts:?}"
            );
        }
    }

    #[test]
    fn demoting_snooze_takes_back_what_makes_it_urgent() {
        let mut p = pr(1); // turn me, 50 lines, waiting 2d
        p.mentions_me = true;
        p.demoted = true;
        let parts = breakdown(&p, &ScoreWeights::default(), now());
        assert!(parts.contains(&("snoozed".into(), -140)), "{parts:?}");
        assert_eq!(score(&p, &ScoreWeights::default(), now()), 15, "only small");
    }

    #[test]
    fn waiting_on_a_pr_costs_and_blocking_others_counts() {
        use crate::model::{Dep, DepSource, DepState};
        let mut p = pr(1);
        p.additions = 500;
        p.turn = Turn::Reviewers;
        p.depends_on = vec![Dep {
            pr: "acme/web#7".parse().unwrap(),
            source: DepSource::Manual,
            state: DepState::Open,
            title: None,
        }];
        p.blocks = vec!["acme/api#2".parse().unwrap(), "acme/api#3".parse().unwrap()];
        // Waiting itself, it can't bring the others closer yet.
        let parts = breakdown(&p, &ScoreWeights::default(), now());
        assert_eq!(parts, [("waits on acme/web#7".into(), -20)]);
        p.depends_on[0].state = DepState::Merged;
        let parts = breakdown(&p, &ScoreWeights::default(), now());
        assert_eq!(parts, [("blocks 2 PRs".into(), 30)]);
    }

    #[test]
    fn tiny_prs_get_more_than_small_ones() {
        let weights = ScoreWeights::default();
        let size = |additions, deletions| {
            let mut p = pr(1);
            p.turn = Turn::Reviewers;
            (p.additions, p.deletions) = (additions, deletions);
            breakdown(&p, &weights, now())
        };
        assert_eq!(size(9, 0), [("tiny".into(), 30)]);
        assert_eq!(size(9, 3), [("tiny".into(), 30)], "9 + 3/4 rounds down");
        assert_eq!(size(10, 0), [("small".into(), 15)]);
        assert_eq!(size(60, 60), [("small".into(), 15)], "75, not 120");
        assert_eq!(
            size(20, 300),
            [("small".into(), 15)],
            "removed code barely counts"
        );
        assert!(size(100, 0).is_empty());
    }

    #[test]
    fn waiting_on_the_author_after_you_is_not_for_you() {
        use crate::model::{Activity, ActivityKind, ReviewState};
        let weights = ScoreWeights::default();
        let mut p = pr(1);
        p.turn = Turn::Author;
        p.additions = 200;
        let mut acted = |role| {
            p.last_activity = Some(Activity {
                who: "someone".into(),
                role,
                kind: ActivityKind::Review(ReviewState::ChangesRequested),
                at: now(),
            });
            breakdown(&p, &weights, now())
        };
        assert_eq!(acted(Role::Me), [("you acted last".into(), -40)]);
        assert!(
            acted(Role::Reviewer).is_empty(),
            "another reviewer: yours may still be expected"
        );
    }

    #[test]
    fn waiting_is_capped() {
        let mut p = pr(1);
        p.waiting_since = "2026-01-01T00:00:00Z".parse().unwrap();
        let parts = breakdown(&p, &ScoreWeights::default(), now());
        assert!(parts.contains(&("waiting 10d".into(), 50)), "{parts:?}");
    }
}
