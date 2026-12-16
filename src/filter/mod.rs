//! Client-side filtering of pull requests.
//!
//! Terms side by side are ANDed, `OR` (or `|`) means either side, and
//! parentheses group: `turn:me (repo:acme/api OR label:urgent)`. AND binds
//! tighter, so `a b OR c` is `(a b) OR c`. `-` negates a term or a group, and
//! `key:a,b` means either value.

pub mod complete;
mod parse;

use jiff::Timestamp;
use jiff::tz::TimeZone;

use crate::glob::Glob;
use crate::model::{
    CiState, DepSource, DepState, Pr, PrRef, RepoName, ReviewDecision, ReviewState, Reviewer, Role,
    Turn,
};
use crate::state::{Flags, LocalState, SnoozeMode};

#[derive(Debug, Clone, Default)]
pub struct Filter {
    expr: Expr,
}

#[derive(Debug, Clone)]
enum Expr {
    Term(Term),
    /// `-( ... )`.
    Not(Box<Expr>),
    /// Empty matches everything.
    And(Vec<Expr>),
    Or(Vec<Expr>),
}

impl Default for Expr {
    fn default() -> Self {
        Expr::And(Vec::new())
    }
}

impl Expr {
    fn matches(&self, pr: &Pr, ctx: &Context) -> bool {
        match self {
            Expr::Term(term) => term.pred.matches(pr, ctx) != term.negated,
            Expr::Not(inner) => !inner.matches(pr, ctx),
            Expr::And(exprs) => exprs.iter().all(|e| e.matches(pr, ctx)),
            Expr::Or(exprs) => exprs.iter().any(|e| e.matches(pr, ctx)),
        }
    }

    /// Whether any term, however deeply nested, satisfies `p`.
    fn mentions(&self, p: fn(&Pred) -> bool) -> bool {
        match self {
            Expr::Term(term) => p(&term.pred),
            Expr::Not(inner) => inner.mentions(p),
            Expr::And(exprs) | Expr::Or(exprs) => exprs.iter().any(|e| e.mentions(p)),
        }
    }
}

#[derive(Debug, Clone)]
struct Term {
    negated: bool,
    pred: Pred,
}

#[derive(Debug, Clone)]
enum Pred {
    Repo(Vec<Glob>),
    Org(Vec<Glob>),
    Author(Vec<User>),
    Reviewer(Vec<User>),
    Team(Vec<Glob>),
    Label(Vec<Glob>),
    Base(Vec<Glob>),
    Head(Vec<Glob>),
    Turn(Vec<Turn>),
    Last(Vec<LastRole>),
    Ci(Vec<CiState>),
    Review(Vec<Option<ReviewDecision>>),
    Mine(Vec<MineState>),
    /// Any of these statuses applies (not just the most pressing one).
    Status(Vec<&'static str>),
    Merge(Vec<MergeCond>),
    Age(Vec<TimeCond>),
    Updated(Vec<TimeCond>),
    Waiting(Vec<TimeCond>),
    Size(Vec<Cmp<u32>>),
    Files(Vec<Cmp<u32>>),
    Threads(Vec<Cmp<u32>>),
    Deps(Vec<DepCond>),
    Blocks(Vec<BlocksCond>),
    Draft,
    Conflict,
    Bot,
    Mentioned,
    New,
    /// Any snooze if empty.
    Snoozed(Vec<SnoozeMode>),
    Muted,
    /// Marked a priority, or waited on by one.
    Priority,
    /// Bare words: matched against title, branch, repo, and author; `123` or `#123` matches the number.
    Text(String),
}

#[derive(Debug, Clone)]
enum User {
    Me,
    Login(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LastRole {
    Me,
    Author,
    Reviewer,
    None,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MineState {
    Unreviewed,
    /// Reviewed, with commits since.
    Stale,
    Approved,
    Changes,
    Commented,
}

/// A `deps:` value.
#[derive(Debug, Clone, PartialEq, Eq)]
enum DepCond {
    Open,
    Closed,
    Merged,
    Stack,
    Manual,
    /// Nothing open or closed in the way.
    None,
    Ref(RefPat),
}

/// A `blocks:` value: how many open PRs wait on it, or which.
#[derive(Debug, Clone)]
enum BlocksCond {
    Count(Cmp<u32>),
    Ref(RefPat),
}

/// `#123` (in the PR's own repo) or `owner/repo#123`.
#[derive(Debug, Clone, PartialEq, Eq)]
struct RefPat {
    repo: Option<RepoName>,
    number: u64,
}

impl RefPat {
    fn matches(&self, r: &PrRef, own: &RepoName) -> bool {
        r.same(&PrRef {
            repo: self.repo.clone().unwrap_or_else(|| own.clone()),
            number: self.number,
        })
    }
}

/// A `merge:` value: in the merge queue, or a merge state outside it.
#[derive(Debug, Clone, Copy)]
enum MergeCond {
    Queued,
    State(crate::model::MergeState),
}

#[derive(Debug, Clone, Copy)]
enum SizeClass {
    Xs,
    S,
    M,
    L,
    Xl,
}

impl SizeClass {
    fn range(self) -> Cmp<u32> {
        match self {
            SizeClass::Xs => Cmp::Lt(10),
            SizeClass::S => Cmp::Range(10, 99),
            SizeClass::M => Cmp::Range(100, 399),
            SizeClass::L => Cmp::Range(400, 999),
            SizeClass::Xl => Cmp::Ge(1000),
        }
    }
}

#[derive(Debug, Clone, Copy)]
enum Cmp<T> {
    Eq(T),
    Gt(T),
    Ge(T),
    Lt(T),
    Le(T),
    /// Inclusive on both ends.
    Range(T, T),
}

impl<T: PartialOrd> Cmp<T> {
    fn matches(&self, v: T) -> bool {
        match self {
            Cmp::Eq(x) => v == *x,
            Cmp::Gt(x) => v > *x,
            Cmp::Ge(x) => v >= *x,
            Cmp::Lt(x) => v < *x,
            Cmp::Le(x) => v <= *x,
            Cmp::Range(lo, hi) => v >= *lo && v <= *hi,
        }
    }
}

#[derive(Debug, Clone, Copy)]
enum TimeCond {
    /// Compared against how many seconds ago the timestamp was.
    Ago(Cmp<i64>),
    Between {
        from: Option<Timestamp>,
        until: Option<Timestamp>,
    },
}

impl TimeCond {
    fn matches(&self, at: Timestamp, now: Timestamp) -> bool {
        match self {
            TimeCond::Ago(cmp) => cmp.matches(now.as_second() - at.as_second()),
            TimeCond::Between { from, until } => {
                from.is_none_or(|f| at >= f) && until.is_none_or(|u| at < u)
            }
        }
    }
}

/// What filter evaluation needs beyond the PR itself.
pub struct Context<'a> {
    /// Resolves `@me`.
    pub viewer: &'a str,
    pub now: Timestamp,
    /// Seen, snoozed, and muted; without it nothing is any of those.
    pub local: Option<&'a LocalState>,
}

impl Context<'_> {
    pub fn flags(&self, pr: &Pr) -> Flags {
        self.local
            .map_or_else(Flags::default, |s| s.flags(pr, self.now))
    }
}

impl Filter {
    pub fn parse(text: &str) -> Result<Self, String> {
        parse::parse(text, &TimeZone::system())
    }

    pub fn matches(&self, pr: &Pr, ctx: &Context) -> bool {
        self.expr.matches(pr, ctx)
    }

    /// Whether the PR is shown: it matches, and it isn't snoozed or muted unless
    /// the filter asks about those (`snoozed`, `-muted`, ...).
    pub fn shows(&self, pr: &Pr, ctx: &Context) -> bool {
        let mentions = |p| self.expr.mentions(p);
        let flags = ctx.flags(pr);
        self.matches(pr, ctx)
            && (flags.snoozed.is_none()
                || flags.demoted
                || mentions(|p| matches!(p, Pred::Snoozed(_))))
            && (!flags.muted || mentions(|p| matches!(p, Pred::Muted)))
    }
}

impl Pred {
    fn matches(&self, pr: &Pr, ctx: &Context) -> bool {
        let is_user = |user: &User, login: &str| match user {
            User::Me => login.eq_ignore_ascii_case(ctx.viewer),
            User::Login(l) => login.eq_ignore_ascii_case(l),
        };
        let requested_users = || {
            pr.requested_reviewers.iter().filter_map(|r| match r {
                Reviewer::User(login) => Some(login.as_str()),
                Reviewer::Team(_) => None,
            })
        };
        match self {
            Pred::Repo(globs) => globs.iter().any(|g| g.matches(&pr.repo.to_string())),
            Pred::Org(globs) => globs.iter().any(|g| g.matches(&pr.repo.owner)),
            Pred::Author(users) => {
                let author = pr.author.as_deref().unwrap_or("ghost");
                users.iter().any(|u| is_user(u, author))
            }
            Pred::Reviewer(users) => users.iter().any(|u| {
                requested_users().any(|login| is_user(u, login))
                    || (matches!(u, User::Me) && pr.my_review.is_some())
            }),
            Pred::Team(globs) => pr.requested_reviewers.iter().any(|r| match r {
                Reviewer::Team(team) => globs.iter().any(|g| {
                    g.matches(team)
                        || team
                            .split_once('/')
                            .is_some_and(|(_, slug)| g.matches(slug))
                }),
                Reviewer::User(_) => false,
            }),
            Pred::Label(globs) => pr.labels.iter().any(|l| globs.iter().any(|g| g.matches(l))),
            Pred::Base(globs) => globs.iter().any(|g| g.matches(&pr.base_ref)),
            Pred::Head(globs) => globs.iter().any(|g| g.matches(&pr.head_ref)),
            // Moved down as not your turn: not `turn:me` (or team, merge) either.
            Pred::Turn(turns) => {
                turns.contains(&pr.turn)
                    && !(matches!(pr.turn, Turn::Me | Turn::Team | Turn::Merge)
                        && ctx.flags(pr).demoted)
            }
            Pred::Last(roles) => {
                let role = match pr.last_activity.as_ref().map(|a| a.role) {
                    Some(Role::Me) => LastRole::Me,
                    Some(Role::Author) => LastRole::Author,
                    Some(Role::Reviewer) => LastRole::Reviewer,
                    Some(Role::Bot) | None => LastRole::None,
                };
                roles.contains(&role)
            }
            Pred::Ci(states) => states.contains(&pr.ci),
            Pred::Merge(conds) => conds.iter().any(|cond| match cond {
                MergeCond::Queued => pr.queue.is_some(),
                MergeCond::State(state) => pr.queue.is_none() && pr.merge_state == *state,
            }),
            Pred::Review(decisions) => decisions.contains(&pr.review_decision),
            Pred::Mine(states) => states.iter().any(|state| {
                let mine = pr.my_review.map(|r| r.state);
                match state {
                    MineState::Unreviewed => mine.is_none(),
                    MineState::Stale => mine.is_some() && pr.commits_since_my_review > 0,
                    MineState::Approved => mine == Some(ReviewState::Approved),
                    MineState::Changes => mine == Some(ReviewState::ChangesRequested),
                    MineState::Commented => mine == Some(ReviewState::Commented),
                }
            }),
            Pred::Age(conds) => conds.iter().any(|c| c.matches(pr.created_at, ctx.now)),
            Pred::Updated(conds) => conds.iter().any(|c| c.matches(pr.updated_at, ctx.now)),
            Pred::Waiting(conds) => conds.iter().any(|c| c.matches(pr.waiting_since, ctx.now)),
            Pred::Size(cmps) => cmps.iter().any(|c| c.matches(pr.review_lines())),
            Pred::Files(cmps) => cmps.iter().any(|c| c.matches(pr.changed_files)),
            Pred::Threads(cmps) => cmps.iter().any(|c| c.matches(pr.unresolved_threads)),
            Pred::Deps(conds) => conds.iter().any(|cond| {
                let any = |p: &dyn Fn(&crate::model::Dep) -> bool| pr.depends_on.iter().any(p);
                match cond {
                    DepCond::Open => any(&|d| d.state.waiting()),
                    DepCond::Closed => any(&|d| d.state == DepState::Closed),
                    DepCond::Merged => any(&|d| d.state == DepState::Merged),
                    DepCond::Stack => any(&|d| d.source == DepSource::Stack),
                    DepCond::Manual => any(&|d| d.source == DepSource::Manual),
                    DepCond::None => !any(&|d| d.state != DepState::Merged),
                    DepCond::Ref(pat) => any(&|d| pat.matches(&d.pr, &pr.repo)),
                }
            }),
            Pred::Blocks(conds) => conds.iter().any(|cond| match cond {
                BlocksCond::Count(cmp) => cmp.matches(pr.blocks.len() as u32),
                BlocksCond::Ref(pat) => pr.blocks.iter().any(|b| pat.matches(b, &pr.repo)),
            }),
            Pred::Draft => pr.is_draft,
            Pred::Conflict => pr.mergeable == crate::model::Mergeable::Conflicting,
            Pred::Bot => pr.author_is_bot,
            Pred::Mentioned => pr.mentions_me,
            Pred::New => ctx.flags(pr).new,
            Pred::Status(names) => crate::model::statuses(pr)
                .iter()
                .any(|s| names.contains(&s.name())),
            Pred::Snoozed(modes) => {
                let flags = ctx.flags(pr);
                let mode = if flags.demoted {
                    SnoozeMode::Demote
                } else {
                    SnoozeMode::Hide
                };
                flags.snoozed.is_some() && (modes.is_empty() || modes.contains(&mode))
            }
            Pred::Muted => ctx.flags(pr).muted,
            Pred::Priority => pr.priority || !pr.blocks_priority.is_empty(),
            Pred::Text(word) => text_matches(pr, word),
        }
    }
}

/// Whether one bare word matches: `#123` the number only; `12` any number
/// containing those digits, or the text; other words the text, fuzzily.
fn text_matches(pr: &Pr, word: &str) -> bool {
    if let Some(n) = word.strip_prefix('#').and_then(|n| n.parse::<u64>().ok()) {
        return pr.number == n;
    }
    if !word.is_empty()
        && word.chars().all(|c| c.is_ascii_digit())
        && pr.number.to_string().contains(word)
    {
        return true;
    }
    [
        pr.title.to_lowercase(),
        pr.head_ref.to_lowercase(),
        pr.repo.to_string().to_lowercase(),
        pr.author.as_deref().unwrap_or("").to_lowercase(),
    ]
    .iter()
    .any(|field| field.contains(word) || fuzzy_in_word(field, word))
}

/// Whether `word`'s letters appear in order within one word of `field`,
/// starting at its first letter: `lgn` finds "login", `rfctr` "refactor".
/// Anchoring at the start keeps short searches from matching everything.
fn fuzzy_in_word(field: &str, word: &str) -> bool {
    let mut letters = word.chars();
    let Some(first) = letters.next() else {
        return false;
    };
    if !word.chars().all(char::is_alphanumeric) {
        return false;
    }
    field
        .split(|c: char| !c.is_alphanumeric())
        .filter_map(|w| w.strip_prefix(first))
        .any(|rest| {
            let mut rest = rest.chars();
            letters.clone().all(|l| rest.any(|r| r == l))
        })
}

/// Whether a value is part of the filter text, as `key:value` or `-key:value`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mark {
    None,
    Included,
    Excluded,
}

/// How `key:value` appears among the filter text's top-level terms. A term
/// inside parentheses or beside `OR` doesn't decide what's shown on its own,
/// so it isn't marked.
pub fn mark(text: &str, key: &str, value: &str) -> Mark {
    if is_disjunction(text) {
        return Mark::None;
    }
    let tokens = raw_tokens(text);
    let has = |negated| {
        tokens.iter().any(|t| {
            key_values(t, key, negated).is_some_and(|vs| vs.iter().any(|v| same_value(v, value)))
        })
    };
    if has(false) {
        Mark::Included
    } else if has(true) {
        Mark::Excluded
    } else {
        Mark::None
    }
}

/// Add `value` to the `key:` term (or the `-key:` term when `negated`), or take
/// it out if it's already there. Values of one key are joined with commas, so
/// including two repos means either of them. Including a value removes it from
/// the excluded ones, and the other way round.
pub fn toggle_value(text: &str, key: &str, value: &str, negated: bool) -> String {
    let mut tokens = raw_tokens(&grouped(text));
    let quoted = if value.contains(' ') {
        format!("\"{value}\"")
    } else {
        value.to_owned()
    };
    let prefix = format!("{}{key}:", if negated { "-" } else { "" });

    // Out of the opposite term first.
    edit_values(&mut tokens, key, !negated, |values| {
        values.retain(|v| !same_value(v, value))
    });

    let exists = tokens.iter().any(|t| key_values(t, key, negated).is_some());
    if exists {
        edit_values(&mut tokens, key, negated, |values| {
            if values.iter().any(|v| same_value(v, value)) {
                values.retain(|v| !same_value(v, value));
            } else {
                values.push(quoted.clone());
            }
        });
    } else {
        tokens.push(format!("{prefix}{quoted}"));
    }
    tokens.join(" ")
}

/// Apply `edit` to the values of the first `key:` (or `-key:`) term, dropping
/// the term if no values are left.
fn edit_values(
    tokens: &mut Vec<String>,
    key: &str,
    negated: bool,
    edit: impl FnOnce(&mut Vec<String>),
) {
    let Some(i) = tokens
        .iter()
        .position(|t| key_values(t, key, negated).is_some())
    else {
        return;
    };
    let mut values = key_values(&tokens[i], key, negated).unwrap();
    edit(&mut values);
    if values.is_empty() {
        tokens.remove(i);
    } else {
        tokens[i] = format!(
            "{}{key}:{}",
            if negated { "-" } else { "" },
            values.join(",")
        );
    }
}

/// The comma-separated values of a `key:` (or `-key:`) token, quotes kept.
fn key_values(token: &str, key: &str, negated: bool) -> Option<Vec<String>> {
    let body = match token.strip_prefix('-') {
        Some(rest) if negated => rest,
        Some(_) => return None,
        None if negated => return None,
        None => token,
    };
    let (k, values) = body.split_once(':')?;
    k.eq_ignore_ascii_case(key).then(|| {
        values
            .split(',')
            .filter(|v| !v.is_empty())
            .map(str::to_owned)
            .collect()
    })
}

fn same_value(raw: &str, value: &str) -> bool {
    raw.trim_matches('"').eq_ignore_ascii_case(value)
}

/// Whether the filter's top level is `a OR b`, so a term added beside it
/// would bind to `b` alone.
fn is_disjunction(text: &str) -> bool {
    parse::parse(text, &TimeZone::UTC).is_ok_and(|f| matches!(f.expr, Expr::Or(_)))
}

/// The filter text, in parentheses if a term added after it would otherwise
/// join its last alternative: `a OR b` becomes `(a OR b)`.
fn grouped(text: &str) -> String {
    if is_disjunction(text) {
        format!("({})", text.trim())
    } else {
        text.to_owned()
    }
}

/// Whitespace-separated words, keeping quoted sections (and their quotes) and
/// parenthesized groups together.
fn raw_tokens(text: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut in_quotes = false;
    let mut depth = 0usize;
    for c in text.chars() {
        match c {
            '"' => in_quotes = !in_quotes,
            '(' if !in_quotes => depth += 1,
            ')' if !in_quotes => depth = depth.saturating_sub(1),
            _ => {}
        }
        if c.is_whitespace() && !in_quotes && depth == 0 {
            if !current.is_empty() {
                tokens.push(std::mem::take(&mut current));
            }
        } else {
            current.push(c);
        }
    }
    if !current.is_empty() {
        tokens.push(current);
    }
    tokens
}

/// Add `term` to the filter text, or remove it if it's already a top-level term.
/// Used by the one-key toggles.
pub fn toggle_term(text: &str, term: &str) -> String {
    let mut words = raw_tokens(&grouped(text));
    if let Some(i) = words.iter().position(|w| w == term) {
        words.remove(i);
    } else {
        words.push(term.to_owned());
    }
    words.join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Mergeable, MyReview};
    use crate::test_support::{now, pr};

    fn parse(text: &str) -> Filter {
        parse::parse(text, &TimeZone::UTC).unwrap()
    }

    fn error(text: &str) -> String {
        parse::parse(text, &TimeZone::UTC).unwrap_err()
    }

    fn ctx() -> Context<'static> {
        Context {
            viewer: "me",
            now: now(),
            local: None,
        }
    }

    fn matches(text: &str, pr: &Pr) -> bool {
        parse(text).matches(pr, &ctx())
    }

    #[test]
    fn merge_state_and_queue() {
        use crate::model::{MergeState, QueueEntry, QueueState};
        let mut p = pr(1);
        p.merge_state = MergeState::Behind;
        assert!(matches("merge:behind", &p));
        assert!(matches("merge:clean,behind", &p));
        assert!(!matches("merge:queued", &p));
        p.queue = Some(QueueEntry {
            position: 1,
            state: QueueState::Queued,
            enqueued_at: now(),
            eta_secs: None,
        });
        assert!(matches("merge:queued", &p));
        assert!(!matches("merge:behind", &p), "the queue place comes first");
        assert!(error("merge:soon").contains("queued"));
    }

    #[test]
    fn empty_filter_matches_everything() {
        assert!(matches("", &pr(1)));
        assert!(matches("   ", &pr(1)));
    }

    #[test]
    fn repo_and_org_globs() {
        let p = pr(1); // acme/api
        assert!(matches("repo:acme/api", &p));
        assert!(matches("repo:ACME/*", &p));
        assert!(matches("repo:*/a?i", &p));
        assert!(!matches("repo:acme/web", &p));
        assert!(matches("repo:acme/web,acme/api", &p), "comma means or");
        assert!(matches("org:acme", &p));
        assert!(!matches("-org:acme", &p));
    }

    #[test]
    fn author_and_reviewer_resolve_me() {
        let mut p = pr(1); // by alice
        assert!(matches("author:alice", &p));
        assert!(matches("author:@Alice", &p));
        assert!(!matches("author:@me", &p));
        p.author = Some("me".into());
        assert!(matches("author:@me", &p));

        let mut p = pr(2);
        p.requested_reviewers = vec![
            Reviewer::User("bob".into()),
            Reviewer::Team("acme/platform".into()),
        ];
        assert!(matches("reviewer:bob", &p));
        assert!(!matches("reviewer:@me", &p));
        assert!(matches("team:platform", &p));
        assert!(matches("team:acme/*", &p));
        p.my_review = Some(MyReview {
            state: ReviewState::Approved,
            at: now(),
        });
        assert!(matches("reviewer:@me", &p), "reviewing counts too");
    }

    #[test]
    fn enums_and_flags() {
        let mut p = pr(1); // turn me, ci pass, approved
        assert!(matches("turn:me", &p));
        assert!(matches("turn:author,me", &p));
        assert!(matches("-turn:blocked", &p));
        assert!(matches("ci:pass review:approved last:author", &p));
        assert!(!matches("ci:fail", &p));
        assert!(!matches("draft", &p));
        assert!(matches("-draft -conflict -bot -mentioned", &p));
        p.is_draft = true;
        p.mergeable = Mergeable::Conflicting;
        p.author_is_bot = true;
        p.review_decision = None;
        p.last_activity = None;
        assert!(matches("draft conflict bot review:none last:none", &p));
    }

    #[test]
    fn my_review_states() {
        let mut p = pr(1);
        assert!(matches("mine:unreviewed", &p));
        p.my_review = Some(MyReview {
            state: ReviewState::ChangesRequested,
            at: now(),
        });
        assert!(matches("mine:changes", &p));
        assert!(!matches("mine:stale", &p));
        p.commits_since_my_review = 2;
        assert!(matches("mine:stale", &p));
    }

    #[test]
    fn numbers_and_sizes() {
        let mut p = pr(1); // +42 -8 = 44 review lines, 3 files
        assert!(matches("size:<100", &p));
        assert!(matches("size:44", &p));
        assert!(matches("size:40..60", &p));
        assert!(!matches("size:>44", &p));
        assert!(matches("size:>=44", &p));
        assert!(matches("size:s", &p));
        assert!(!matches("size:xs,m", &p));
        // Deletions count a quarter: removing 300 lines is a small review.
        let mut removal = pr(2);
        (removal.additions, removal.deletions) = (5, 300);
        assert!(matches("size:s", &removal));
        (removal.additions, removal.deletions) = (5, 16);
        assert!(matches("size:xs", &removal), "5 + 16/4 = 9");
        assert!(matches("files:3 threads:0", &p));
        p.unresolved_threads = 2;
        assert!(matches("threads:>0", &p));
    }

    #[test]
    fn durations_ago() {
        let p = pr(1); // created 8d ago, updated 27h ago, waiting 2d
        assert!(matches("age:>7d", &p));
        assert!(matches("updated:<2d", &p));
        assert!(matches("updated:>1d", &p));
        assert!(matches("waiting:>=2d", &p));
        assert!(!matches("waiting:>3d", &p));
        assert!(matches("waiting:1d..3d", &p));
        assert!(matches("age:<2w", &p));
    }

    #[test]
    fn dates_cover_whole_days() {
        let p = pr(1); // updated 2026-09-27T09:00Z
        assert!(matches("updated:2026-09-27", &p));
        assert!(!matches("updated:2026-09-26", &p));
        assert!(matches("updated:>2026-09-26", &p));
        assert!(!matches("updated:>2026-09-27", &p));
        assert!(matches("updated:<=2026-09-27", &p));
        assert!(!matches("updated:<2026-09-27", &p));
        assert!(matches("updated:2026-09-01..2026-09-27", &p));
    }

    #[test]
    fn text_matches_title_branch_repo_author_and_number() {
        let p = pr(1234); // "Change number 1234", head "fix", acme/api, alice
        assert!(matches("change", &p));
        assert!(matches("CHANGE NUMBER", &p), "words are ANDed");
        assert!(matches("fix", &p));
        assert!(matches("alice", &p));
        assert!(matches("#1234", &p));
        assert!(!matches("#12", &p));
        assert!(!matches("unrelated", &p));
        assert!(matches("-unrelated", &p));
        assert!(matches("\"number 1234\"", &p), "quoted phrase");
    }

    #[test]
    fn fuzzy_text() {
        let mut p = pr(1);
        p.title = "Refactor login handling".into();
        p.head_ref = "feature/retry-backoff".into();
        assert!(matches("lgn", &p));
        assert!(matches("rfctr", &p));
        assert!(matches("rtry", &p), "branch words");
        assert!(matches("LGN hndl", &p));
        assert!(!matches("gn", &p), "starts at a word's first letter");
        assert!(!matches("lgnx", &p));
        assert!(!matches("lh", &p), "within one word, not across words");
        assert!(!matches("\"lgn hndl\"", &p), "phrases match exactly");
    }

    #[test]
    fn priority_flag() {
        let mut p = pr(1);
        assert!(!matches("priority", &p));
        p.blocks_priority = vec!["acme/api#9".parse().unwrap()];
        assert!(matches("priority", &p), "what a priority waits on");
        p.blocks_priority.clear();
        p.priority = true;
        assert!(matches("priority", &p));
        assert!(!matches("-priority", &p));
    }

    #[test]
    fn bare_number_matches_number() {
        let mut p = pr(752);
        p.title = "Fix login".into();
        assert!(matches("752", &p));
        assert!(matches("75", &p), "part of the number");
        assert!(matches("52", &p));
        assert!(!matches("753", &p));
        assert!(!matches("#75", &p), "# is exact");
        p.title = "Bump to 1.753".into();
        assert!(matches("753", &p), "still searches text");
    }

    #[test]
    fn or_and_groups() {
        let mut p = pr(752);
        p.title = "Fix login".into();
        p.is_draft = true;
        assert!(matches("752 OR 753", &p));
        assert!(matches("#753 | #752", &p));
        assert!(matches("753|752", &p), "| needs no spaces");
        assert!(!matches("751 OR 753", &p));
        assert!(matches("(752 OR 753) draft", &p));
        assert!(!matches("(752 OR 753) -draft", &p));
        assert!(matches("draft 753 OR login", &p), "AND binds tighter");
        assert!(!matches("draft (753 OR signup)", &p));
        assert!(
            matches("draft ((753 OR signup) OR (fix login))", &p),
            "nesting"
        );
        assert!(!matches("-(752 OR 753)", &p));
        assert!(matches("-(751 OR 753)", &p));
        assert!(matches("-(fix signup)", &p), "negates the whole group");
    }

    #[test]
    fn or_and_parens_in_quotes_or_lowercase_are_text() {
        let mut p = pr(1);
        p.title = "Read (or write) files".into();
        assert!(matches("\"(or write)\"", &p));
        assert!(matches("\"OR\" read", &p), "a quoted OR is a word");
        assert!(matches("or", &p), "lowercase or is a word");
        assert!(!matches("\"(and write)\"", &p));
    }

    #[test]
    fn group_errors() {
        assert!(error("(752 OR 753").contains("unclosed ("));
        assert!(error("752)").contains("unexpected )"));
        assert!(error("()").contains("empty ()"));
        assert!(error("752 OR").contains("OR needs a term"));
        assert!(error("OR 752").contains("OR needs a term"));
        assert!(error("(752 OR )").contains("OR needs a term"));
        assert!(error("752 | | 753").contains("OR needs a term"));
        assert!(error("(repo:)").contains("needs a value"));
    }

    #[test]
    fn nested_snoozed_and_muted_still_reveal() {
        let p = pr(1);
        let mut local = LocalState::new("2026-09-01T00:00:00Z".parse().unwrap());
        local.set_muted(&p.id, true);
        let ctx = Context {
            viewer: "me",
            now: now(),
            local: Some(&local),
        };
        assert!(!parse("repo:acme/*").shows(&p, &ctx));
        assert!(parse("(muted OR draft) repo:acme/*").shows(&p, &ctx));
    }

    #[test]
    fn toggles_keep_or_whole() {
        assert_eq!(toggle_term("752 OR 753", "-draft"), "(752 OR 753) -draft");
        assert_eq!(toggle_term("(752 OR 753) -draft", "-draft"), "(752 OR 753)");
        assert_eq!(
            toggle_term("(a -draft)", "-draft"),
            "(a -draft) -draft",
            "only top-level terms"
        );
        assert_eq!(
            toggle_value("repo:a/b OR draft", "ci", "fail", false),
            "(repo:a/b OR draft) ci:fail"
        );
        assert_eq!(mark("repo:a/b OR draft", "repo", "a/b"), Mark::None);
        assert_eq!(
            mark("(repo:a/b OR draft) ci:fail", "repo", "a/b"),
            Mark::None
        );
        assert_eq!(
            mark("(repo:a/b OR draft) ci:fail", "ci", "fail"),
            Mark::Included
        );
        assert_eq!(
            toggle_value("(repo:a/b OR draft) ci:fail", "repo", "c/d", false),
            "(repo:a/b OR draft) ci:fail repo:c/d"
        );
    }

    #[test]
    fn quoted_values() {
        let mut p = pr(1);
        p.labels = vec!["needs review".into()];
        assert!(matches("label:\"needs review\"", &p));
        assert!(matches("label:needs*", &p));
    }

    #[test]
    fn helpful_errors() {
        assert!(error("colour:red").contains("unknown filter \"colour\""));
        assert!(error("turn:you").contains("expected me, team"));
        assert!(error("size:big").contains("size"));
        assert!(error("waiting:2d").contains("use >, <"));
        assert!(error("waiting:>2x").contains("waiting"));
        assert!(error("repo:").contains("needs a value"));
        assert!(error("label:\"oops").contains("unclosed quote"));
        assert!(error("updated:2026-13-01").contains("updated"));
    }

    #[test]
    fn lone_dash_is_text() {
        assert!(!matches("-", &pr(1)));
    }

    #[test]
    fn local_state_flags_and_default_hiding() {
        use crate::state::{Snooze, SnoozeMode};
        let mut state = LocalState::new("2026-09-01T00:00:00Z".parse().unwrap());
        let (a, b, c) = (pr(1), pr(2), pr(3));
        state.mark_seen(&a.id, now());
        state.snooze(
            &b.id,
            Snooze::Until("2026-10-01T00:00:00Z".parse().unwrap()),
            SnoozeMode::Hide,
        );
        state.set_muted(&c.id, true);
        let ctx = Context {
            viewer: "me",
            now: now(),
            local: Some(&state),
        };
        let shown = |text: &str| -> Vec<u64> {
            [&a, &b, &c]
                .into_iter()
                .filter(|p| parse(text).shows(p, &ctx))
                .map(|p| p.number)
                .collect()
        };
        assert_eq!(shown(""), [1], "snoozed and muted are hidden");
        assert_eq!(shown("snoozed"), [2]);
        assert_eq!(shown("muted"), [3]);
        assert_eq!(shown("-muted"), [1], "b is still hidden as snoozed");
        assert_eq!(
            shown("new"),
            Vec::<u64>::new(),
            "b and c are new but hidden"
        );
        assert_eq!(shown("new snoozed"), [2]);
        assert_eq!(shown("snoozed:hidden"), [2]);
        assert_eq!(shown("snoozed:demoted"), Vec::<u64>::new());

        state.snooze(
            &b.id,
            Snooze::Until("2026-10-01T00:00:00Z".parse().unwrap()),
            SnoozeMode::Demote,
        );
        let ctx = Context {
            viewer: "me",
            now: now(),
            local: Some(&state),
        };
        let shown = |text: &str| -> Vec<u64> {
            [&a, &b, &c]
                .into_iter()
                .filter(|p| parse(text).shows(p, &ctx))
                .map(|p| p.number)
                .collect()
        };
        assert_eq!(shown(""), [1, 2], "demoted stays listed");
        assert_eq!(shown("snoozed:demoted"), [2]);
        assert_eq!(shown("snoozed"), [2]);
        assert_eq!(shown("turn:me"), [1], "demoted isn't your turn");
        assert_eq!(shown("-turn:me"), [2]);
    }

    #[test]
    fn status_matches_any_that_applies() {
        let mut p = pr(1);
        p.is_draft = true;
        p.unresolved_threads = 1;
        assert!(matches("status:draft", &p));
        assert!(matches("status:threads", &p), "not only the first");
        assert!(!matches("status:conflicts,ci", &p));
        assert!(error("status:nope").contains("status"));
    }

    #[test]
    fn toggling_values_merges_alternatives() {
        let t = toggle_value("", "repo", "a/b", false);
        assert_eq!(t, "repo:a/b");
        let t = toggle_value(&t, "repo", "c/d", false);
        assert_eq!(t, "repo:a/b,c/d");
        assert!(!parse(&t).matches(&pr(1), &ctx()), "acme/api is neither");
        let t = toggle_value(&t, "repo", "A/B", false);
        assert_eq!(
            t, "repo:c/d",
            "case-insensitive; taking the last out removes the term"
        );
        let t = toggle_value(&t, "repo", "c/d", false);
        assert_eq!(t, "");
    }

    #[test]
    fn including_and_excluding_move_values_between_terms() {
        let t = toggle_value("turn:me ci:pass", "ci", "pass", true);
        assert_eq!(t, "turn:me -ci:pass");
        assert_eq!(mark(&t, "ci", "pass"), Mark::Excluded);
        let t = toggle_value(&t, "ci", "pass", false);
        assert_eq!(t, "turn:me ci:pass");
        assert_eq!(mark(&t, "ci", "pass"), Mark::Included);
        assert_eq!(mark(&t, "ci", "fail"), Mark::None);
        assert_eq!(mark(&t, "turn", "me"), Mark::Included);
    }

    #[test]
    fn quoted_values_round_trip() {
        let t = toggle_value("-draft", "label", "needs review", false);
        assert_eq!(t, "-draft label:\"needs review\"");
        assert_eq!(mark(&t, "label", "needs review"), Mark::Included);
        parse(&t);
        assert_eq!(toggle_value(&t, "label", "needs review", false), "-draft");
    }

    #[test]
    fn toggling_terms() {
        assert_eq!(toggle_term("", "-draft"), "-draft");
        assert_eq!(toggle_term("repo:a/b", "-draft"), "repo:a/b -draft");
        assert_eq!(
            toggle_term("repo:a/b  -draft turn:me", "-draft"),
            "repo:a/b turn:me"
        );
    }

    #[test]
    fn dependencies() {
        use crate::model::Dep;
        let dep = |r: &str, state, source| Dep {
            pr: r.parse().unwrap(),
            source,
            state,
            title: None,
        };
        let mut p = pr(1);
        assert!(matches("deps:none blocks:0", &p));
        assert!(!matches("deps:open", &p));
        p.depends_on = vec![
            dep("acme/api#7", DepState::Open, DepSource::Stack),
            dep("acme/web#3", DepState::Merged, DepSource::Manual),
        ];
        p.blocks = vec!["acme/api#9".parse().unwrap()];
        for yes in [
            "deps:open",
            "deps:merged",
            "deps:stack,closed",
            "deps:manual",
            "deps:#7",
            "deps:acme/web#3",
            "deps:ACME/Web#3",
            "-deps:none",
            "-deps:closed",
            "blocks:>0",
            "blocks:#9",
            "blocks:acme/api#9",
            "status:deps",
        ] {
            assert!(matches(yes, &p), "{yes}");
        }
        for no in [
            "deps:#3",
            "deps:acme/web#7",
            "blocks:#7",
            "blocks:>1",
            "deps:none",
        ] {
            assert!(!matches(no, &p), "{no}");
        }
        p.depends_on[0].state = DepState::Merged;
        assert!(
            matches("deps:none -status:deps", &p),
            "merged ones are out of the way"
        );
        assert!(error("deps:soon").contains("expected open, closed, merged"));
        assert!(error("blocks:many").contains("blocks: can't understand"));
    }
}
