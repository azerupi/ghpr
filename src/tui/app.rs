//! UI state and how it reacts to input. No I/O happens here: `update` returns
//! [`Cmd`]s for the event loop to carry out, which keeps it easy to test.

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use jiff::{SignedDuration, Timestamp};
use ratatui::widgets::TableState;

use std::collections::{BTreeMap, BTreeSet};

use super::facets;
use super::input::LineInput;
use crate::columns::Column;
use crate::filter::complete::{self, Completion};
use crate::filter::{self, Filter, toggle_term};
use crate::model::{
    Dep, DepSource, Graph, Lookup, Pr, PrRef, Related, ScoreWeights, Turn, apply_deps,
    mark_priority,
};
use crate::notify::{self, Notice, Notifier};
use crate::progress::Progress;
use crate::sort::SortSpec;
use crate::state::{Flags, LocalState, Snooze, SnoozeMode};
use crate::views::Scope;

/// How long a transient status message stays visible.
const FLASH_FOR: SignedDuration = SignedDuration::from_secs(4);
/// How often an instance that doesn't notify checks whether the one that
/// did has gone. Only a local lock, so it's cheap.
const NOTIFY_LOCK_RETRY: SignedDuration = SignedDuration::from_secs(30);
/// How long a tab must stay on screen before switching to it refreshes it, so
/// tabs skipped over on the way to another don't each start a fetch. Measured
/// from the tick before the switch, so with 250ms ticks the fetch starts 250 to
/// 500ms after landing.
const SETTLE: SignedDuration = SignedDuration::from_millis(300);

/// One-key filter toggles: key, filter term, description.
pub const TOGGLES: &[(char, &str, &str)] = &[
    ('m', "turn:me", "only my turn"),
    ('n', "new", "only new"),
    ('d', "-draft", "hide drafts"),
    ('b', "-bot", "hide bots' PRs"),
    ('c', "-ci:fail", "hide failing CI"),
];

/// How long a snooze lasts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SnoozeFor {
    Duration(SignedDuration),
    /// Until someone acts on the PR.
    Activity,
    /// Until nothing it depends on is open.
    Deps,
}

/// Snooze choices: key, label, how long.
pub const SNOOZES: &[(char, &str, SnoozeFor)] = &[
    (
        'd',
        "1 day",
        SnoozeFor::Duration(SignedDuration::from_hours(24)),
    ),
    (
        '3',
        "3 days",
        SnoozeFor::Duration(SignedDuration::from_hours(3 * 24)),
    ),
    (
        'w',
        "1 week",
        SnoozeFor::Duration(SignedDuration::from_hours(7 * 24)),
    ),
    ('u', "until there's new activity", SnoozeFor::Activity),
    ('p', "until what it waits on merges", SnoozeFor::Deps),
];

/// The snooze Enter picks: demoting is for "not my turn until they act",
/// hiding for "not today".
pub fn default_snooze(mode: SnoozeMode) -> char {
    match mode {
        SnoozeMode::Demote => 'u',
        SnoozeMode::Hide => 'd',
    }
}

/// How the app starts out; mostly from the config and command line.
pub struct Settings {
    pub tabs: Vec<TabSettings>,
    /// Index into `tabs` to start on.
    pub active: usize,
    pub refresh_interval: SignedDuration,
    pub offline: bool,
    pub weights: ScoreWeights,
    pub state: LocalState,
    pub columns: Vec<Column>,
    /// The profile in effect, shown in the header.
    pub profile: Option<String>,
    pub notify: Option<NotifySettings>,
}

/// Which tab's refreshes notify, and about what.
pub struct NotifySettings {
    /// Index into `tabs`. It refreshes in the background even when hidden.
    pub tab: usize,
    pub events: Vec<notify::Event>,
    /// The view's own filter; must be valid.
    pub filter: String,
}

pub struct TabSettings {
    pub view_name: String,
    pub scope: Scope,
    /// Must be valid; it's parsed again here.
    pub filter: String,
    pub sort: SortSpec,
}

/// One view: its data, and how it's filtered, sorted, and scrolled.
pub struct Tab {
    pub view_name: String,
    /// What the view's PRs share; the table leaves that out.
    pub scope: Scope,
    /// Everything fetched, before filtering.
    all: Vec<Pr>,
    /// What's shown: filtered and sorted.
    pub prs: Vec<Pr>,
    pub table: TableState,
    pub filter_text: String,
    /// The view's own filter, which `filter_text` starts as and can leave.
    view_filter: String,
    filter: Filter,
    pub sort: SortSpec,
    /// When the data was fetched from GitHub.
    pub fetched_at: Option<Timestamp>,
    /// The data came from the cache and hasn't been refreshed yet.
    pub from_cache: bool,
    pub refreshing: bool,
    pub truncated: bool,
    /// GitHub's search looked broken on the last refresh, so these are older
    /// results kept in place of an empty view.
    pub search_broken: bool,
    pub error: Option<String>,
    /// PR ids marked with `v`; actions apply to all of them.
    pub marked: BTreeSet<String>,
    /// What the running refresh last reported, and when.
    pub progress: Option<(Progress, Timestamp)>,
    /// When the last refresh started (the running one, while refreshing).
    pub last_attempt: Option<Timestamp>,
}

impl Tab {
    fn new(settings: TabSettings) -> Self {
        Tab {
            filter: Filter::parse(&settings.filter).unwrap_or_default(),
            view_name: settings.view_name,
            scope: settings.scope,
            all: Vec::new(),
            prs: Vec::new(),
            table: TableState::default(),
            view_filter: settings.filter.clone(),
            filter_text: settings.filter,
            sort: settings.sort,
            fetched_at: None,
            from_cache: false,
            refreshing: false,
            truncated: false,
            search_broken: false,
            error: None,
            marked: BTreeSet::new(),
            progress: None,
            last_attempt: None,
        }
    }

    pub fn selected(&self) -> Option<&Pr> {
        self.table.selected().and_then(|i| self.prs.get(i))
    }

    pub fn total(&self) -> usize {
        self.all.len()
    }

    fn select(&mut self, index: usize) {
        if self.prs.is_empty() {
            self.table.select(None);
        } else {
            self.table.select(Some(index.min(self.prs.len() - 1)));
        }
    }

    fn move_by(&mut self, delta: isize) {
        let current = self.table.selected().unwrap_or(0) as isize;
        self.select((current + delta).max(0) as usize);
    }
}

pub struct App {
    pub tabs: Vec<Tab>,
    pub active: usize,
    pub viewer: String,
    pub weights: ScoreWeights,
    pub state: LocalState,
    /// Table columns, in order; the number keys sort by them.
    pub columns: Vec<Column>,
    pub profile: Option<String>,
    pub prompt: Option<Prompt>,
    /// The snooze choices are showing.
    /// The snooze picker is open, for this kind of snooze.
    pub snoozing: Option<SnoozeMode>,
    /// The facets panel is open, with this row selected.
    pub facets: Option<usize>,
    /// The dependency editor (`D`) is open.
    pub deps_editor: Option<DepsEditor>,
    /// Choosing the other end of a new dependency, in the prompt.
    pub linking: Option<Linking>,
    /// What's known about PRs outside the views that dependencies name.
    pub related: BTreeMap<PrRef, Related>,
    /// PRs just linked to, being looked up to make sure they exist.
    checking: BTreeSet<PrRef>,
    pub show_detail: bool,
    pub show_help: bool,
    pub now: Timestamp,
    pub flash: Option<(String, Timestamp)>,
    pub offline: bool,
    /// Rows visible in the table, as of the last render. Used for paging.
    pub page_rows: usize,
    pub quit: bool,
    refresh_interval: SignedDuration,
    /// The notifying tab and what it has announced.
    notifier: Option<(usize, Notifier)>,
    /// What the notifier announces, kept for moving it to another tab.
    notify_events: Vec<notify::Event>,
    /// This instance holds the notify lock: with several ghprs open for a
    /// profile, only one notifies.
    notifying: bool,
    lock_attempt: Option<Timestamp>,
    /// When the active tab was switched to; `None` once it has settled.
    switched_at: Option<Timestamp>,
}

/// An open text prompt at the bottom of the screen.
pub struct Prompt {
    pub kind: PromptKind,
    pub input: LineInput,
    /// Why the current text can't be applied, if it can't.
    pub error: Option<String>,
    /// Suggestions for the word under the cursor.
    pub completion: Option<Completion>,
    /// The highlighted suggestion, while the menu is open (Tab opens it).
    pub menu: Option<usize>,
    /// The value before editing, restored by Esc.
    original: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PromptKind {
    Filter,
    Sort,
    /// The other end of a dependency (see [`Linking`]).
    Link,
}

/// The dependencies of one PR, listed for editing.
pub struct DepsEditor {
    pub pr: PrRef,
    pub selected: usize,
}

/// One line of the dependency editor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DepsRow {
    /// The PR waits on this one.
    DependsOn(Dep),
    /// This one waits on the PR.
    Blocks { pr: PrRef, source: DepSource },
    /// A stacked dependency you hid: `from` waits on `to`.
    Hidden { from: PrRef, to: PrRef },
}

/// Which way a new dependency goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinkDir {
    /// The subjects wait on the PR picked.
    DependsOn,
    /// The PR picked waits on the subject.
    Blocks,
}

/// Picking the other end of a new dependency: move to its row and press
/// Enter, or type its number.
pub struct Linking {
    pub dir: LinkDir,
    pub subjects: Vec<PrRef>,
}

#[derive(Debug)]
pub enum Msg {
    Key(KeyEvent),
    Tick(Timestamp),
    Fetched {
        tab: usize,
        result: Result<FetchedData, String>,
    },
    /// A running refresh moved along.
    Progress {
        tab: usize,
        progress: Progress,
    },
    /// The outcome of a [`Cmd`], shown briefly in the status bar.
    Flash(String),
    /// Whether this instance got the notify lock.
    NotifyLock(bool),
    /// Whether a PR that left the notifying view is `OPEN`, `MERGED`, or
    /// `CLOSED`.
    PrState {
        id: String,
        result: Result<String, String>,
    },
    /// What a [`Cmd::LookupRelated`] found.
    Related {
        lookups: Vec<Lookup>,
        result: Result<Vec<Related>, String>,
    },
}

#[derive(Debug)]
pub struct FetchedData {
    pub prs: Vec<Pr>,
    /// PRs outside the view that its PRs' dependencies name.
    pub related: Vec<Related>,
    pub viewer: String,
    pub truncated: bool,
    /// `prs` are older results kept because search looked broken; `at` is
    /// when they were fetched.
    pub stale: bool,
    pub at: Timestamp,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Cmd {
    /// Refresh the tab with this index.
    Fetch(usize),
    Open(String),
    Copy(String),
    SaveState(LocalState),
    /// Show desktop notifications.
    Notify(Vec<Notice>),
    /// Find out what became of a PR (by node id) that left the notifying view.
    LookupPr(String),
    /// Look up PRs a new dependency names.
    LookupRelated(Vec<Lookup>),
    /// Try to become the instance that notifies.
    TryNotifyLock,
}

impl App {
    pub fn new(settings: Settings, now: Timestamp) -> Self {
        let tabs: Vec<Tab> = settings.tabs.into_iter().map(Tab::new).collect();
        let notify_events = settings
            .notify
            .as_ref()
            .map_or_else(|| notify::DEFAULT_EVENTS.to_vec(), |n| n.events.clone());
        let notifier = settings.notify.filter(|n| n.tab < tabs.len()).map(|n| {
            let filter = Filter::parse(&n.filter).unwrap_or_default();
            (n.tab, Notifier::new(n.events, filter))
        });
        App {
            active: settings.active.min(tabs.len().saturating_sub(1)),
            tabs,
            viewer: String::new(),
            weights: settings.weights,
            state: settings.state,
            columns: settings.columns,
            profile: settings.profile,
            prompt: None,
            snoozing: None,
            facets: None,
            deps_editor: None,
            linking: None,
            related: BTreeMap::new(),
            checking: BTreeSet::new(),
            show_detail: true,
            show_help: false,
            now,
            flash: None,
            offline: settings.offline,
            page_rows: 10,
            quit: false,
            refresh_interval: settings.refresh_interval,
            notifier,
            notify_events,
            notifying: false,
            lock_attempt: None,
            switched_at: None,
        }
    }

    /// Show cached data for a tab until its first fetch completes.
    pub fn with_cache(
        mut self,
        tab: usize,
        prs: Vec<Pr>,
        viewer: String,
        fetched_at: Timestamp,
    ) -> Self {
        if self.viewer.is_empty() {
            self.viewer = viewer;
        }
        let t = &mut self.tabs[tab];
        t.all = prs;
        t.fetched_at = Some(fetched_at);
        t.from_cache = true;
        self.recompute(tab);
        self
    }

    /// What was looked up along with the cached views.
    pub fn with_related(mut self, related: Vec<Related>) -> Self {
        self.add_related(related);
        self.recompute_all();
        self
    }

    /// Commands to run at startup.
    pub fn init(&mut self) -> Vec<Cmd> {
        let mut cmds = self.fetch(self.active);
        cmds.extend(self.try_notify_lock());
        cmds
    }

    pub fn tab(&self) -> &Tab {
        &self.tabs[self.active]
    }

    fn tab_mut(&mut self) -> &mut Tab {
        &mut self.tabs[self.active]
    }

    pub fn selected(&self) -> Option<&Pr> {
        self.tab().selected()
    }

    pub fn flags(&self, pr: &Pr) -> Flags {
        self.state.flags(pr, self.now)
    }

    pub fn my_turn_count(&self) -> usize {
        self.tab()
            .prs
            .iter()
            .filter(|pr| pr.turn == Turn::Me && !pr.demoted)
            .count()
    }

    pub fn new_count(&self) -> usize {
        self.tab()
            .prs
            .iter()
            .filter(|pr| self.flags(pr).new)
            .count()
    }

    /// PRs matching the filter but hidden because they're snoozed or muted.
    pub fn hidden_count(&self) -> usize {
        let tab = self.tab();
        let ctx = self.context();
        tab.all
            .iter()
            .filter(|pr| tab.filter.matches(pr, &ctx) && !tab.filter.shows(pr, &ctx))
            .count()
    }

    pub fn update(&mut self, msg: Msg) -> Vec<Cmd> {
        match msg {
            Msg::Key(key) if key.kind == KeyEventKind::Release => Vec::new(),
            Msg::Key(key) if self.prompt.is_some() => self.prompt_key(key),
            Msg::Key(key) if let Some(mode) = self.snoozing => self.snooze_key(key, mode),
            Msg::Key(key) if self.deps_editor.is_some() => self.deps_key(key),
            Msg::Key(key) if self.facets.is_some() => self.facet_key(key),
            Msg::Key(key) => self.key(key),
            Msg::Tick(now) => {
                self.now = now;
                if self
                    .flash
                    .as_ref()
                    .is_some_and(|(_, at)| now.duration_since(*at) > FLASH_FOR)
                {
                    self.flash = None;
                }
                // The tab on screen refreshes in the background, once it has
                // settled, and so does the notifying one.
                if self
                    .switched_at
                    .is_some_and(|at| now.duration_since(at) >= SETTLE)
                {
                    self.switched_at = None;
                }
                let mut cmds = Vec::new();
                if self.switched_at.is_none() && self.is_stale(self.active) {
                    cmds.extend(self.fetch(self.active));
                }
                if let Some(tab) = self.notify_tab()
                    && tab != self.active
                    && self.is_stale(tab)
                {
                    cmds.extend(self.fetch(tab));
                }
                cmds.extend(self.try_notify_lock());
                cmds
            }
            Msg::Progress { tab, progress } => {
                if let Some(t) = self.tabs.get_mut(tab)
                    && t.refreshing
                {
                    t.progress = Some((progress, self.now));
                }
                Vec::new()
            }
            Msg::Fetched { tab, result } => {
                let Some(t) = self.tabs.get_mut(tab) else {
                    return Vec::new();
                };
                t.refreshing = false;
                t.progress = None;
                match result {
                    Ok(data) => {
                        // Stale results say nothing about which PRs are around now.
                        if !data.stale {
                            self.state.touch(&data.prs, data.at);
                        }
                        t.all = data.prs;
                        self.add_related(data.related);
                        let t = &mut self.tabs[tab];
                        t.fetched_at = Some(data.at);
                        t.from_cache = false;
                        t.truncated = data.truncated;
                        t.search_broken = data.stale;
                        t.error = None;
                        self.viewer = data.viewer;
                        // Dependencies reach across views.
                        self.recompute_all();
                        let mut cmds = vec![Cmd::SaveState(self.state.clone())];
                        cmds.extend(self.notify(tab));
                        cmds
                    }
                    Err(error) => {
                        t.error = Some(error);
                        Vec::new()
                    }
                }
            }
            Msg::NotifyLock(acquired) => {
                // Another instance may have announced things meanwhile, so a
                // new holder starts over: its next refresh only records.
                if acquired && !self.notifying {
                    self.notifier = self.notifier.take().map(|(tab, n)| (tab, n.restart()));
                }
                self.notifying = acquired;
                Vec::new()
            }
            Msg::PrState { id, result } => {
                let notice = self
                    .notifier
                    .as_mut()
                    .and_then(|(_, n)| n.resolved(&id, result.as_deref().map_err(String::as_str)));
                match notice {
                    Some(notice) => self.announce(vec![notice]),
                    None => Vec::new(),
                }
            }
            Msg::Related { lookups, result } => self.related_found(lookups, result),
            Msg::Flash(text) => {
                self.flash(text);
                Vec::new()
            }
        }
    }

    fn key(&mut self, key: KeyEvent) -> Vec<Cmd> {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        if self.show_help {
            // Any key closes the help, except that Ctrl-C still quits.
            self.show_help = false;
            self.quit = ctrl && key.code == KeyCode::Char('c');
            return Vec::new();
        }

        let half_page = (self.page_rows / 2).max(1) as isize;
        let page = self.page_rows.max(1) as isize;
        match key.code {
            KeyCode::Char('c') if ctrl => self.quit = true,
            KeyCode::Char('d') if ctrl => self.tab_mut().move_by(half_page),
            KeyCode::Char('u') if ctrl => self.tab_mut().move_by(-half_page),
            KeyCode::Char(c @ '1'..='9') if alt => {
                return self.switch_to(c as usize - '1' as usize);
            }
            KeyCode::Char('q') => self.quit = true,
            KeyCode::Esc if !self.tab().marked.is_empty() => self.tab_mut().marked.clear(),
            KeyCode::Esc if !self.tab().filter_text.is_empty() => self.set_filter(String::new()),
            KeyCode::Char('j') | KeyCode::Down => self.tab_mut().move_by(1),
            KeyCode::Char('k') | KeyCode::Up => self.tab_mut().move_by(-1),
            KeyCode::PageDown => self.tab_mut().move_by(page),
            KeyCode::PageUp => self.tab_mut().move_by(-page),
            KeyCode::Char('g') | KeyCode::Home => self.tab_mut().select(0),
            KeyCode::Char('G') | KeyCode::End => {
                let last = self.tab().prs.len().saturating_sub(1);
                self.tab_mut().select(last);
            }
            KeyCode::Char(']') => {
                return self.switch_to((self.active + 1) % self.tabs.len());
            }
            KeyCode::Char('[') => {
                return self.switch_to((self.active + self.tabs.len() - 1) % self.tabs.len());
            }
            KeyCode::Enter | KeyCode::Tab => self.show_detail = !self.show_detail,
            KeyCode::Char('?') => self.show_help = true,
            KeyCode::Char('/') => self.open_prompt(PromptKind::Filter),
            KeyCode::Char('s') => self.open_prompt(PromptKind::Sort),
            KeyCode::Char('S') => {
                let tab = self.tab_mut();
                tab.sort = tab.sort.reversed();
                self.recompute(self.active);
            }
            KeyCode::Char(c @ '1'..='9') => {
                let column = self.columns.get(c as usize - '1' as usize).copied();
                match column.and_then(Column::sort_key) {
                    Some(key) => {
                        let tab = self.tab_mut();
                        tab.sort = tab.sort.toggled(key);
                        self.recompute(self.active);
                    }
                    None => match column {
                        Some(column) => self.flash(format!("can't sort by {column}")),
                        None => self.flash(format!("there's no column {c}")),
                    },
                }
            }
            KeyCode::Char(c) if TOGGLES.iter().any(|(k, _, _)| *k == c) => {
                let (_, term, _) = TOGGLES.iter().find(|(k, _, _)| *k == c).unwrap();
                self.set_filter(toggle_term(&self.tab().filter_text, term));
            }
            KeyCode::Char('r') => {
                if self.offline {
                    self.flash("offline: not refreshing".to_owned());
                }
                return self.fetch(self.active);
            }
            KeyCode::Char('o') => return self.open(|pr| pr.url.clone()),
            KeyCode::Char('O') => return self.open(|pr| format!("{}/files", pr.url)),
            KeyCode::Char('y') => return self.copy(|pr| pr.url.clone()),
            KeyCode::Char('Y') => return self.copy(|pr| format!("{}#{}", pr.repo, pr.number)),
            KeyCode::Char('v') => self.toggle_mark(),
            KeyCode::Char('V') => self.toggle_mark_all(),
            KeyCode::Char('f') => self.facets = Some(0),
            KeyCode::Char(' ') => return self.toggle_seen(),
            KeyCode::Char('N') => return self.mark_all_seen(),
            KeyCode::Char('z') => return self.start_snooze(SnoozeMode::Demote),
            KeyCode::Char('Z') => return self.start_snooze(SnoozeMode::Hide),
            KeyCode::Char('M') => return self.toggle_mute(),
            KeyCode::Char('p') => return self.toggle_priority(),
            KeyCode::Char('B') => self.notify_from_here(),
            KeyCode::Char('D') => self.start_deps(),
            _ => {}
        }
        Vec::new()
    }

    fn switch_to(&mut self, index: usize) -> Vec<Cmd> {
        if index >= self.tabs.len() || index == self.active {
            return Vec::new();
        }
        self.active = index;
        // Scores and "waiting" depend on the time, so re-sort what's cached.
        self.recompute(index);
        // The next ticks fetch it if it's stale and still on screen.
        self.switched_at = Some(self.now);
        Vec::new()
    }

    fn is_stale(&self, index: usize) -> bool {
        self.tabs[index]
            .last_attempt
            .is_none_or(|at| self.now.duration_since(at) >= self.refresh_interval)
    }

    // --- Local state: seen, snoozed, muted ---
    //
    // These act on the marked PRs (`v`), or the selected one if none are marked.

    /// The marked PRs in table order, or the selected one: what actions apply to.
    pub fn targets(&self) -> Vec<&Pr> {
        let tab = self.tab();
        if tab.marked.is_empty() {
            return tab.selected().into_iter().collect();
        }
        tab.prs
            .iter()
            .filter(|pr| tab.marked.contains(&pr.id))
            .collect()
    }

    /// Short description of the targets for status messages: `#12` or `3 PRs`.
    fn describe(targets: &[&Pr]) -> String {
        match targets {
            [pr] => format!("#{}", pr.number),
            _ => format!("{} PRs", targets.len()),
        }
    }

    fn target_ids(&self) -> Vec<String> {
        self.targets().iter().map(|pr| pr.id.clone()).collect()
    }

    fn open(&mut self, url: impl Fn(&Pr) -> String) -> Vec<Cmd> {
        let targets = self.targets();
        if targets.is_empty() {
            return Vec::new();
        }
        let mut cmds: Vec<Cmd> = targets.iter().map(|pr| Cmd::Open(url(pr))).collect();
        let ids = self.target_ids();
        for id in &ids {
            self.state.mark_seen(id, self.now);
        }
        self.recompute(self.active);
        cmds.push(Cmd::SaveState(self.state.clone()));
        cmds
    }

    fn copy(&self, text: impl Fn(&Pr) -> String) -> Vec<Cmd> {
        let targets = self.targets();
        if targets.is_empty() {
            return Vec::new();
        }
        let lines: Vec<String> = targets.iter().map(|pr| text(pr)).collect();
        vec![Cmd::Copy(lines.join("\n"))]
    }

    fn toggle_seen(&mut self) -> Vec<Cmd> {
        let targets = self.targets();
        if targets.is_empty() {
            return Vec::new();
        }
        // Mixed: mark them all seen. All seen already: make them new again.
        let any_new = targets.iter().any(|pr| self.flags(pr).new);
        for id in self.target_ids() {
            if any_new {
                self.state.mark_seen(&id, self.now);
            } else {
                self.state.mark_unseen(&id);
            }
        }
        self.changed_state()
    }

    fn mark_all_seen(&mut self) -> Vec<Cmd> {
        let ids: Vec<String> = self.tab().prs.iter().map(|pr| pr.id.clone()).collect();
        for id in &ids {
            self.state.mark_seen(id, self.now);
        }
        self.flash(format!("marked {} PRs as seen", ids.len()));
        self.changed_state()
    }

    /// Open the snooze picker, or wake the targets if they're all snoozed.
    fn start_snooze(&mut self, mode: SnoozeMode) -> Vec<Cmd> {
        let targets = self.targets();
        if targets.is_empty() {
            return Vec::new();
        }
        if targets.iter().all(|pr| self.flags(pr).snoozed.is_some()) {
            let label = format!("{} no longer snoozed", Self::describe(&targets));
            for id in self.target_ids() {
                self.state.unsnooze(&id);
            }
            self.flash(label);
            self.tab_mut().marked.clear();
            return self.changed_state();
        }
        self.snoozing = Some(mode);
        Vec::new()
    }

    fn snooze_key(&mut self, key: KeyEvent, mode: SnoozeMode) -> Vec<Cmd> {
        self.snoozing = None;
        let c = match key.code {
            KeyCode::Char(c) => c,
            KeyCode::Enter => default_snooze(mode),
            _ => return Vec::new(),
        };
        let Some((_, label, length)) = SNOOZES.iter().find(|(k, _, _)| *k == c) else {
            return Vec::new();
        };
        let snoozes: Vec<(String, Snooze)> = self
            .targets()
            .iter()
            // Waiting on nothing, it would wake straight away.
            .filter(|pr| *length != SnoozeFor::Deps || pr.waits())
            .map(|pr| {
                let snooze = match length {
                    SnoozeFor::Duration(duration) => Snooze::Until(self.now + *duration),
                    SnoozeFor::Activity => Snooze::UntilActivity {
                        after: pr.others_active_at.unwrap_or(pr.created_at),
                    },
                    SnoozeFor::Deps => Snooze::UntilDeps,
                };
                (pr.id.clone(), snooze)
            })
            .collect();
        if snoozes.is_empty() {
            if *length == SnoozeFor::Deps && !self.targets().is_empty() {
                let what = Self::describe(&self.targets());
                self.flash(format!("{what} waits on no open PR (D adds one)"));
            }
            return Vec::new();
        }
        let what = Self::describe(&self.targets());
        for (id, snooze) in snoozes {
            self.state.snooze(&id, snooze, mode);
        }
        self.flash(match mode {
            SnoozeMode::Demote => format!("moved {what} down, {label}"),
            SnoozeMode::Hide => format!("snoozed {what}, {label} (filter `snoozed` shows them)"),
        });
        self.tab_mut().marked.clear();
        self.changed_state()
    }

    fn toggle_mute(&mut self) -> Vec<Cmd> {
        let targets = self.targets();
        if targets.is_empty() {
            return Vec::new();
        }
        let unmute = targets.iter().all(|pr| self.flags(pr).muted);
        let what = Self::describe(&targets);
        for id in self.target_ids() {
            self.state.set_muted(&id, !unmute);
        }
        self.flash(if unmute {
            format!("unmuted {what}")
        } else {
            format!("muted {what} (filter `muted` shows muted PRs)")
        });
        self.tab_mut().marked.clear();
        self.changed_state()
    }

    fn toggle_priority(&mut self) -> Vec<Cmd> {
        let targets = self.targets();
        if targets.is_empty() {
            return Vec::new();
        }
        let unset = targets.iter().all(|pr| self.flags(pr).priority);
        let what = Self::describe(&targets);
        for id in self.target_ids() {
            self.state.set_priority(&id, !unset);
        }
        self.flash(if unset {
            format!("cleared priority on {what}")
        } else {
            format!("marked {what} as a priority; what it waits on moves up too")
        });
        self.tab_mut().marked.clear();
        // What it waits on may be in other views too.
        self.recompute_all();
        vec![Cmd::SaveState(self.state.clone())]
    }

    fn changed_state(&mut self) -> Vec<Cmd> {
        self.recompute(self.active);
        vec![Cmd::SaveState(self.state.clone())]
    }

    // --- Marking rows (v / V) ---

    fn toggle_mark(&mut self) {
        let tab = self.tab_mut();
        let Some(id) = tab.selected().map(|pr| pr.id.clone()) else {
            return;
        };
        if !tab.marked.remove(&id) {
            tab.marked.insert(id);
        }
        tab.move_by(1);
    }

    fn toggle_mark_all(&mut self) {
        let tab = self.tab_mut();
        if tab.marked.is_empty() {
            tab.marked = tab.prs.iter().map(|pr| pr.id.clone()).collect();
        } else {
            tab.marked.clear();
        }
    }

    // --- Facets panel (f) ---

    pub fn facet_groups(&self) -> Vec<facets::Group> {
        let tab = self.tab();
        facets::groups(&tab.all, &tab.prs, &tab.filter_text)
    }

    fn facet_key(&mut self, key: KeyEvent) -> Vec<Cmd> {
        let Some(selected) = self.facets else {
            return Vec::new();
        };
        let groups = self.facet_groups();
        let n = facets::len(&groups);
        match key.code {
            KeyCode::Char('j') | KeyCode::Down => {
                self.facets = Some((selected + 1).min(n.saturating_sub(1)))
            }
            KeyCode::Char('k') | KeyCode::Up => self.facets = Some(selected.saturating_sub(1)),
            KeyCode::Char('g') | KeyCode::Home => self.facets = Some(0),
            KeyCode::Char('G') | KeyCode::End => self.facets = Some(n.saturating_sub(1)),
            KeyCode::Char(' ') | KeyCode::Char('x') => {
                let Some((facet, value)) = facets::nth(&groups, selected) else {
                    return Vec::new();
                };
                let (facet, value) = (facet, value.to_owned());
                let negated = key.code == KeyCode::Char('x');
                self.set_filter(filter::toggle_value(
                    &self.tab().filter_text,
                    facet,
                    &value,
                    negated,
                ));
                // Counts changed, so values may have moved; follow the one just toggled.
                let groups = self.facet_groups();
                let index = (0..facets::len(&groups))
                    .find(|&i| facets::nth(&groups, i) == Some((facet, value.as_str())));
                self.facets = Some(index.unwrap_or(selected));
            }
            KeyCode::Esc | KeyCode::Enter | KeyCode::Char('f') | KeyCode::Char('q') => {
                self.facets = None;
            }
            KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => self.quit = true,
            _ => {}
        }
        Vec::new()
    }

    // --- Prompts ---

    fn open_prompt(&mut self, kind: PromptKind) {
        let original = match kind {
            PromptKind::Filter => self.tab().filter_text.clone(),
            PromptKind::Sort => self.tab().sort.to_text(),
            PromptKind::Link => String::new(),
        };
        self.prompt = Some(Prompt {
            kind,
            input: LineInput::new(&original),
            error: None,
            completion: None,
            menu: None,
            original,
        });
        self.refresh_completion();
    }

    /// Keys while a prompt is open. Picking a dependency also moves through
    /// the table until something is typed, and Enter picks the row.
    fn prompt_key(&mut self, key: KeyEvent) -> Vec<Cmd> {
        let Some(prompt) = self.prompt.as_ref() else {
            return Vec::new();
        };
        if prompt.kind == PromptKind::Link {
            let empty = prompt.input.text().is_empty();
            let half_page = (self.page_rows / 2).max(1) as isize;
            let tab = &mut self.tabs[self.active];
            match (key.code, prompt.menu) {
                (KeyCode::Char('j') | KeyCode::Down, None) if empty => tab.move_by(1),
                (KeyCode::Char('k') | KeyCode::Up, None) if empty => tab.move_by(-1),
                (KeyCode::PageDown, None) => tab.move_by(half_page * 2),
                (KeyCode::PageUp, None) => tab.move_by(-half_page * 2),
                (KeyCode::Char('g') | KeyCode::Home, None) if empty => tab.select(0),
                (KeyCode::Char('G') | KeyCode::End, None) if empty => {
                    tab.select(tab.prs.len().saturating_sub(1));
                }
                (KeyCode::Esc, None) => {
                    self.prompt = None;
                    self.linking = None;
                }
                (KeyCode::Enter, None) => {
                    let text = prompt.input.text().to_owned();
                    return self.finish_link(&text);
                }
                _ => self.edit_prompt(key),
            }
            return Vec::new();
        }
        self.edit_prompt(key);
        Vec::new()
    }

    /// Editing applies live whenever the text is valid; Enter keeps it, Esc undoes it.
    /// Tab completes, opening a menu when there are several choices.
    fn edit_prompt(&mut self, key: KeyEvent) {
        let Some(prompt) = self.prompt.as_mut() else {
            return;
        };
        let kind = prompt.kind;
        let at_end = prompt.input.cursor() == prompt.input.text().chars().count();
        let has_ghost = prompt
            .completion
            .as_ref()
            .and_then(Completion::ghost)
            .is_some();
        match (key.code, prompt.menu) {
            (KeyCode::Tab, _) => self.tab_complete(true),
            (KeyCode::BackTab, _) => self.tab_complete(false),
            (KeyCode::Down, Some(_)) => self.move_menu(true),
            (KeyCode::Up, Some(_)) => self.move_menu(false),
            (KeyCode::Enter, Some(selected)) => self.accept(selected),
            (KeyCode::Esc, Some(_)) => prompt.menu = None,
            (KeyCode::Right, None) if at_end && has_ghost => self.accept(0),
            (KeyCode::Esc, None) => {
                let original = prompt.original.clone();
                self.prompt = None;
                // The original was valid when the prompt opened.
                let _ = self.apply(kind, &original);
            }
            (KeyCode::Enter, None) => {
                let text = prompt.input.text().to_owned();
                match self.apply(kind, &text) {
                    Ok(()) => self.prompt = None,
                    Err(error) => {
                        if let Some(prompt) = self.prompt.as_mut() {
                            prompt.error = Some(error);
                        }
                    }
                }
            }
            _ => {
                let changed = prompt.input.handle(key);
                self.refresh_completion();
                if changed {
                    self.apply_live();
                }
            }
        }
    }

    fn tab_complete(&mut self, forward: bool) {
        let Some(prompt) = self.prompt.as_mut() else {
            return;
        };
        if prompt.menu.is_some() {
            return self.move_menu(forward);
        }
        let Some(completion) = prompt.completion.clone() else {
            return;
        };
        match completion.candidates.len() {
            0 => {}
            1 => self.accept(0),
            n => {
                // Fill in what all the choices share first, like a shell does.
                if let Some(prefix) = completion.common_prefix() {
                    let text = prompt.input.text();
                    let chars: Vec<char> = text.chars().collect();
                    let before: String = chars[..completion.start].iter().collect();
                    let after: String = chars[completion.end..].iter().collect();
                    let cursor = completion.start + prefix.chars().count();
                    prompt
                        .input
                        .set(&format!("{before}{prefix}{after}"), cursor);
                    self.refresh_completion();
                    self.apply_live();
                }
                if let Some(prompt) = self.prompt.as_mut()
                    && prompt
                        .completion
                        .as_ref()
                        .is_some_and(|c| !c.candidates.is_empty())
                {
                    prompt.menu = Some(if forward { 0 } else { n - 1 });
                }
            }
        }
        self.clamp_menu();
    }

    fn move_menu(&mut self, forward: bool) {
        let Some(prompt) = self.prompt.as_mut() else {
            return;
        };
        let n = prompt.completion.as_ref().map_or(0, |c| c.candidates.len());
        if let Some(selected) = prompt.menu.as_mut()
            && n > 0
        {
            *selected = if forward {
                (*selected + 1) % n
            } else {
                (*selected + n - 1) % n
            };
        }
    }

    fn accept(&mut self, index: usize) {
        let Some(prompt) = self.prompt.as_mut() else {
            return;
        };
        let Some(completion) = &prompt.completion else {
            return;
        };
        if index >= completion.candidates.len() {
            return;
        }
        let (text, cursor) = completion.accept(prompt.input.text(), index);
        prompt.input.set(&text, cursor);
        prompt.menu = None;
        self.refresh_completion();
        self.apply_live();
    }

    fn refresh_completion(&mut self) {
        let Some(prompt) = self.prompt.as_ref() else {
            return;
        };
        let (text, cursor) = (prompt.input.text(), prompt.input.cursor());
        let completion = match prompt.kind {
            PromptKind::Filter => complete::filter(
                text,
                cursor,
                &self.tab().all,
                &self.viewer,
                self.now,
                Some(&self.state),
            ),
            PromptKind::Sort => complete::sort(text, cursor),
            PromptKind::Link => complete::refs(text, &self.link_candidates()),
        };
        if let Some(prompt) = self.prompt.as_mut() {
            prompt.completion = completion;
        }
        self.clamp_menu();
    }

    /// Close the menu if nothing's left to choose, or keep the selection in range.
    fn clamp_menu(&mut self) {
        let Some(prompt) = self.prompt.as_mut() else {
            return;
        };
        let n = prompt.completion.as_ref().map_or(0, |c| c.candidates.len());
        prompt.menu = match prompt.menu {
            _ if n == 0 => None,
            Some(selected) => Some(selected.min(n - 1)),
            None => None,
        };
    }

    /// Apply the prompt's text as it's typed. A word that's still being completed
    /// (`tu` on the way to `turn:`) is left alone rather than searched for or
    /// reported as an error.
    fn apply_live(&mut self) {
        let Some(prompt) = self.prompt.as_ref() else {
            return;
        };
        let incomplete = prompt
            .completion
            .as_ref()
            .is_some_and(Completion::is_incomplete);
        let (kind, text) = (prompt.kind, prompt.input.text().to_owned());
        // A reference only means something once it's chosen.
        if kind == PromptKind::Link {
            return;
        }
        let error = if incomplete {
            None
        } else {
            self.apply(kind, &text).err()
        };
        if let Some(prompt) = self.prompt.as_mut() {
            prompt.error = error;
        }
    }

    /// Apply prompt text, leaving the current filter or sort alone if it's invalid.
    fn apply(&mut self, kind: PromptKind, text: &str) -> Result<(), String> {
        let tab = self.tab_mut();
        match kind {
            PromptKind::Filter => {
                tab.filter = Filter::parse(text)?;
                tab.filter_text = text.trim().to_owned();
            }
            PromptKind::Sort => tab.sort = SortSpec::parse(text)?,
            PromptKind::Link => return Ok(()),
        }
        self.recompute(self.active);
        Ok(())
    }

    fn set_filter(&mut self, text: String) {
        match Filter::parse(&text) {
            Ok(filter) => {
                let tab = self.tab_mut();
                tab.filter = filter;
                tab.filter_text = text;
                self.recompute(self.active);
            }
            Err(e) => self.flash(e),
        }
    }

    // --- Notifications ---

    /// The tab that notifies, if this instance is the one notifying.
    /// Which tab's refreshes notify, if this instance is the one notifying.
    pub fn notify_tab(&self) -> Option<usize> {
        self.notifier
            .as_ref()
            .filter(|_| self.notifying)
            .map(|(tab, _)| *tab)
    }

    /// Make the active tab the one that notifies, for this session. Its own
    /// view filter decides what counts, and the notifier starts over.
    fn notify_from_here(&mut self) {
        if self.offline {
            self.flash("offline: no notifications".to_owned());
            return;
        }
        let tab = self.active;
        if self.notifier.as_ref().is_some_and(|(t, _)| *t == tab) {
            self.flash(format!("{} already notifies", self.tabs[tab].view_name));
            return;
        }
        let filter = Filter::parse(&self.tabs[tab].view_filter).unwrap_or_default();
        self.notifier = Some((tab, Notifier::new(self.notify_events.clone(), filter)));
        self.flash(format!("🔔 notifying from {}", self.tabs[tab].view_name));
    }

    /// Ask for the notify lock, unless it's held or was asked for recently.
    fn try_notify_lock(&mut self) -> Vec<Cmd> {
        let due = self
            .lock_attempt
            .is_none_or(|at| self.now.duration_since(at) >= NOTIFY_LOCK_RETRY);
        if self.notifier.is_none() || self.notifying || !due {
            return Vec::new();
        }
        self.lock_attempt = Some(self.now);
        vec![Cmd::TryNotifyLock]
    }

    /// After `tab` refreshed: what to announce, and which gone PRs to look up.
    fn notify(&mut self, tab: usize) -> Vec<Cmd> {
        let Some((notify_tab, notifier)) = &mut self.notifier else {
            return Vec::new();
        };
        if *notify_tab != tab || !self.notifying {
            return Vec::new();
        }
        let ctx = filter::Context {
            viewer: &self.viewer,
            now: self.now,
            local: Some(&self.state),
        };
        let (notices, lookups) = notifier.refresh(&self.tabs[tab].all, &ctx);
        let mut cmds: Vec<Cmd> = lookups.into_iter().map(|l| Cmd::LookupPr(l.id)).collect();
        cmds.extend(self.announce(notices));
        cmds
    }

    fn announce(&mut self, notices: Vec<Notice>) -> Vec<Cmd> {
        let Some(first) = notices.first() else {
            return Vec::new();
        };
        self.flash(format!("🔔 {}", first.title));
        vec![Cmd::Notify(notices)]
    }

    // --- Dependencies (D) ---

    /// Every PR the views hold, and what's known about the PRs they depend on.
    pub fn graph(&self) -> Graph {
        Graph::new(
            self.tabs.iter().flat_map(|t| t.all.iter()),
            self.related.values(),
            self.state.links(),
        )
    }

    /// The PR with this number in any view, with everything fetched about it.
    pub fn find_pr(&self, r: &PrRef) -> Option<&Pr> {
        self.tabs
            .iter()
            .flat_map(|t| t.all.iter())
            .find(|pr| pr.number == r.number && pr.repo == r.repo)
    }

    fn add_related(&mut self, related: Vec<Related>) {
        for r in related {
            self.related.insert(r.pr.clone(), r);
        }
    }

    /// With rows marked, pick what they wait on. Otherwise list the selected
    /// PR's dependencies, or pick one straight away if it has none.
    fn start_deps(&mut self) {
        let targets: Vec<PrRef> = self.targets().into_iter().map(PrRef::of).collect();
        let [one] = targets.as_slice() else {
            if !targets.is_empty() {
                self.start_linking(LinkDir::DependsOn, targets);
            }
            return;
        };
        self.deps_editor = Some(DepsEditor {
            pr: one.clone(),
            selected: 0,
        });
        if self.deps_rows().is_empty() {
            self.deps_editor = None;
            self.start_linking(LinkDir::DependsOn, targets);
        }
    }

    /// The editor's lines: what the PR waits on, what waits on it, and
    /// stacked dependencies you hid.
    pub fn deps_rows(&self) -> Vec<DepsRow> {
        let Some(editor) = &self.deps_editor else {
            return Vec::new();
        };
        let graph = self.graph();
        let mut rows: Vec<DepsRow> = graph
            .depends_on(&editor.pr)
            .into_iter()
            .map(DepsRow::DependsOn)
            .collect();
        rows.extend(
            graph
                .dependents(&editor.pr)
                .into_iter()
                .map(|(pr, source)| DepsRow::Blocks { pr, source }),
        );
        rows.extend(
            graph
                .hidden(&editor.pr)
                .into_iter()
                .map(|(from, to)| DepsRow::Hidden { from, to }),
        );
        rows
    }

    fn deps_key(&mut self, key: KeyEvent) -> Vec<Cmd> {
        let Some(editor) = self.deps_editor.as_ref() else {
            return Vec::new();
        };
        let (pr, selected) = (editor.pr.clone(), editor.selected);
        let rows = self.deps_rows();
        let last = rows.len().saturating_sub(1);
        let selected = selected.min(last);
        let select = |app: &mut App, i: usize| {
            if let Some(editor) = app.deps_editor.as_mut() {
                editor.selected = i;
            }
        };
        match key.code {
            KeyCode::Char('j') | KeyCode::Down => select(self, (selected + 1).min(last)),
            KeyCode::Char('k') | KeyCode::Up => select(self, selected.saturating_sub(1)),
            KeyCode::Char('a') => self.start_linking(LinkDir::DependsOn, vec![pr]),
            KeyCode::Char('b') => self.start_linking(LinkDir::Blocks, vec![pr]),
            KeyCode::Char('o') => {
                if let Some(row) = rows.get(selected) {
                    let other = match row {
                        DepsRow::DependsOn(dep) => &dep.pr,
                        DepsRow::Blocks { pr, .. } => pr,
                        DepsRow::Hidden { from, to } => {
                            if *from == pr {
                                to
                            } else {
                                from
                            }
                        }
                    };
                    let url = self.related.get(other).map_or_else(
                        || format!("https://github.com/{}/pull/{}", other.repo, other.number),
                        |r| r.url.clone(),
                    );
                    return vec![Cmd::Open(url)];
                }
            }
            KeyCode::Char('x') | KeyCode::Char('d') | KeyCode::Delete => {
                let Some(row) = rows.get(selected) else {
                    return Vec::new();
                };
                let now = self.now;
                let short = |r: &PrRef| r.short(&pr.repo);
                let text = match row {
                    DepsRow::DependsOn(dep) => {
                        self.remove_link(&pr, &dep.pr, dep.source, now);
                        format!("{} no longer waits on {}", short(&pr), short(&dep.pr))
                    }
                    DepsRow::Blocks { pr: from, source } => {
                        self.remove_link(from, &pr, *source, now);
                        format!("{} no longer waits on {}", short(from), short(&pr))
                    }
                    DepsRow::Hidden { from, to } => {
                        self.state.hide_link(from, to, false, now);
                        format!("{} waits on {} again (stack)", short(from), short(to))
                    }
                };
                self.flash(text);
                let cmds = self.changed_links();
                let n = self.deps_rows().len();
                if let Some(editor) = self.deps_editor.as_mut() {
                    editor.selected = selected.min(n.saturating_sub(1));
                }
                return cmds;
            }
            KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => self.quit = true,
            KeyCode::Esc | KeyCode::Enter | KeyCode::Char('q') | KeyCode::Char('D') => {
                self.deps_editor = None;
            }
            _ => {}
        }
        Vec::new()
    }

    /// Links you added go; stacked dependencies are hidden (and can be shown
    /// again from the editor).
    fn remove_link(&mut self, from: &PrRef, to: &PrRef, source: DepSource, now: Timestamp) {
        match source {
            DepSource::Manual => self.state.unlink(from, to),
            DepSource::Stack => self.state.hide_link(from, to, true, now),
        }
    }

    fn start_linking(&mut self, dir: LinkDir, subjects: Vec<PrRef>) {
        self.linking = Some(Linking { dir, subjects });
        self.open_prompt(PromptKind::Link);
    }

    /// PRs to suggest in the link prompt: every one known, but the subjects.
    fn link_candidates(&self) -> Vec<(String, String)> {
        let Some(linking) = &self.linking else {
            return Vec::new();
        };
        let Some(home) = linking.subjects.first().map(|s| &s.repo) else {
            return Vec::new();
        };
        let graph = self.graph();
        let mut known: Vec<&Related> = self
            .tabs
            .iter()
            .flat_map(|t| t.all.iter())
            .filter_map(|pr| graph.info(&PrRef::of(pr)))
            .chain(self.related.values())
            .filter(|r| r.state.waiting() && !linking.subjects.contains(&r.pr))
            .collect();
        // Same repo first, then by number.
        known.sort_by(|a, b| {
            (
                a.pr.repo != *home,
                &a.pr.repo,
                std::cmp::Reverse(a.pr.number),
            )
                .cmp(&(
                    b.pr.repo != *home,
                    &b.pr.repo,
                    std::cmp::Reverse(b.pr.number),
                ))
        });
        known.dedup_by(|a, b| a.pr == b.pr);
        known
            .into_iter()
            .map(|r| (r.pr.short(home), r.title.clone()))
            .collect()
    }

    /// Link the subjects to the PR typed, or the selected row's if nothing
    /// was typed. Errors stay in the prompt.
    fn finish_link(&mut self, text: &str) -> Vec<Cmd> {
        match self.link(text) {
            Ok(cmds) => cmds,
            Err(error) => {
                if let Some(prompt) = self.prompt.as_mut() {
                    prompt.error = Some(error);
                }
                Vec::new()
            }
        }
    }

    fn link(&mut self, text: &str) -> Result<Vec<Cmd>, String> {
        let Some(linking) = &self.linking else {
            return Ok(Vec::new());
        };
        let (dir, subjects) = (linking.dir, linking.subjects.clone());
        let home = subjects[0].repo.clone();
        let graph = self.graph();
        let other = if text.trim().is_empty() {
            PrRef::of(self.selected().ok_or("no PR selected")?)
        } else {
            let typed = PrRef::parse_in(text, &home)?;
            // As GitHub spells it, when it's known; lookups fix the rest.
            graph.canonical(&typed).cloned().unwrap_or(typed)
        };
        let mut pairs = Vec::new();
        for subject in subjects.iter().filter(|s| **s != other) {
            let (from, to) = match dir {
                LinkDir::DependsOn => (subject, &other),
                LinkDir::Blocks => (&other, subject),
            };
            if graph.linked(from, to).is_some() {
                continue;
            }
            if graph.would_cycle(from, to) {
                return Err(format!(
                    "{} already waits on {}",
                    to.short(&home),
                    from.short(&home)
                ));
            }
            pairs.push((from.clone(), to.clone()));
        }
        if pairs.is_empty() {
            return Err(if subjects == [other.clone()] {
                "a PR can't wait on itself; pick another row".to_owned()
            } else {
                "already linked".to_owned()
            });
        }
        for (from, to) in &pairs {
            self.state.link(from, to, self.now);
        }
        let subject = match subjects.as_slice() {
            [one] => one.short(&home),
            many => format!("{} PRs", many.len()),
        };
        let other_short = other.short(&home);
        self.flash(match dir {
            LinkDir::DependsOn if pairs.len() > 1 => format!("{subject} now wait on {other_short}"),
            LinkDir::DependsOn => format!("{subject} now waits on {other_short}"),
            LinkDir::Blocks => format!("{other_short} now waits on {subject}"),
        });
        self.prompt = None;
        self.linking = None;
        self.tab_mut().marked.clear();

        let mut cmds = self.changed_links();
        if graph.info(&other).is_none() {
            self.checking.insert(other.clone());
            cmds.push(Cmd::LookupRelated(vec![Lookup::Pr(other)]));
        }
        Ok(cmds)
    }

    /// What a lookup of linked PRs found. A PR just linked to that doesn't
    /// exist is unlinked again.
    fn related_found(
        &mut self,
        lookups: Vec<Lookup>,
        result: Result<Vec<Related>, String>,
    ) -> Vec<Cmd> {
        let asked: Vec<PrRef> = lookups
            .into_iter()
            .filter_map(|l| match l {
                Lookup::Pr(r) => Some(r),
                Lookup::Head { .. } => None,
            })
            .collect();
        let found = match result {
            Ok(found) => found,
            Err(error) => {
                for r in &asked {
                    self.checking.remove(r);
                }
                self.flash(format!("couldn't look up {}: {error}", list(&asked)));
                return Vec::new();
            }
        };
        let mut missing = Vec::new();
        for r in asked {
            if !self.checking.remove(&r) {
                continue;
            }
            match found.iter().find(|f| f.pr.same(&r)) {
                // Typed in another case than GitHub's: keep GitHub's.
                Some(f) if f.pr != r => self.state.rename_in_links(&r, &f.pr),
                Some(_) => {}
                None => missing.push(r),
            }
        }
        self.add_related(found);
        for r in &missing {
            let links: Vec<(PrRef, PrRef)> = self
                .state
                .links()
                .iter()
                .filter(|l| !l.hide && (l.from == *r || l.to == *r))
                .map(|l| (l.from.clone(), l.to.clone()))
                .collect();
            for (from, to) in links {
                self.state.unlink(&from, &to);
            }
        }
        if !missing.is_empty() {
            self.flash(format!(
                "no pull request {}; dependency removed",
                list(&missing)
            ));
        }
        self.changed_links()
    }

    /// Links changed: every view may look different.
    fn changed_links(&mut self) -> Vec<Cmd> {
        self.recompute_all();
        vec![Cmd::SaveState(self.state.clone())]
    }

    // --- Helpers ---

    fn fetch(&mut self, index: usize) -> Vec<Cmd> {
        let now = self.now;
        let tab = &mut self.tabs[index];
        if self.offline || tab.refreshing {
            return Vec::new();
        }
        tab.refreshing = true;
        tab.last_attempt = Some(now);
        tab.progress = None;
        vec![Cmd::Fetch(index)]
    }

    fn flash(&mut self, text: String) {
        self.flash = Some((text, self.now));
    }

    fn context(&self) -> filter::Context<'_> {
        filter::Context {
            viewer: &self.viewer,
            now: self.now,
            local: Some(&self.state),
        }
    }

    fn recompute_all(&mut self) {
        for index in 0..self.tabs.len() {
            self.recompute(index);
        }
    }

    /// Re-filter and re-sort a tab, keeping the same PR selected if it's still shown.
    fn recompute(&mut self, index: usize) {
        let graph = self.graph();
        let ctx = filter::Context {
            viewer: &self.viewer,
            now: self.now,
            local: Some(&self.state),
        };
        // Priority PRs in any view lift what they wait on in this one.
        let priority: Vec<PrRef> = self
            .tabs
            .iter()
            .flat_map(|t| t.all.iter())
            .filter(|pr| self.state.is_priority(&pr.id))
            .map(PrRef::of)
            .collect();
        let tab = &mut self.tabs[index];
        // Before the snoozes: one can last until the dependencies merge.
        apply_deps(&mut tab.all, &graph, &self.viewer);
        mark_priority(&mut tab.all, &graph, &priority);
        self.state.mark_demoted(&mut tab.all, self.now);
        let selected_id = tab.selected().map(|pr| pr.id.clone());
        let old_index = tab.table.selected().unwrap_or(0);

        let mut prs: Vec<Pr> = tab
            .all
            .iter()
            .filter(|pr| tab.filter.shows(pr, &ctx))
            .cloned()
            .collect();
        tab.sort.sort(&mut prs, &self.weights, self.now);
        tab.prs = prs;

        let index = selected_id
            .and_then(|id| tab.prs.iter().position(|pr| pr.id == id))
            .unwrap_or(old_index);
        tab.select(index);
        // Marks for PRs that are gone from the view entirely go too.
        let present: BTreeSet<&str> = tab.all.iter().map(|pr| pr.id.as_str()).collect();
        tab.marked.retain(|id| present.contains(id.as_str()));
    }
}

/// `#12, acme/web#3`
fn list(refs: &[PrRef]) -> String {
    refs.iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(", ")
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::test_support::{now, pr};

    fn key(code: KeyCode) -> Msg {
        Msg::Key(KeyEvent::new(code, KeyModifiers::NONE))
    }

    fn char(c: char) -> Msg {
        key(KeyCode::Char(c))
    }

    fn ctrl(c: char) -> Msg {
        Msg::Key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL))
    }

    fn typing(app: &mut App, text: &str) {
        for c in text.chars() {
            app.update(char(c));
        }
    }

    fn tab_settings(view: &str) -> TabSettings {
        TabSettings {
            view_name: view.into(),
            scope: Scope::default(),
            filter: String::new(),
            sort: SortSpec::parse("number").unwrap(),
        }
    }

    /// One tab per view name. The local state predates the sample PRs' activity,
    /// so they all start out as new.
    pub fn settings_with(views: &[&str], offline: bool) -> Settings {
        Settings {
            tabs: views.iter().map(|v| tab_settings(v)).collect(),
            active: 0,
            refresh_interval: SignedDuration::from_mins(5),
            offline,
            weights: ScoreWeights::default(),
            state: LocalState::new("2026-09-01T00:00:00Z".parse().unwrap()),
            columns: crate::columns::DEFAULT.to_vec(),
            profile: None,
            notify: None,
        }
    }

    pub fn settings(view: &str, offline: bool) -> Settings {
        settings_with(&[view], offline)
    }

    fn app_with(n: u64) -> App {
        let mut app = App::new(settings("for-me", false), now()).with_cache(
            0,
            (1..=n).map(pr).collect(),
            "me".into(),
            now(),
        );
        app.page_rows = 4;
        app
    }

    fn fetched_for(tab: usize, prs: Vec<Pr>) -> Msg {
        Msg::Fetched {
            tab,
            result: Ok(FetchedData {
                prs,
                related: Vec::new(),
                viewer: "me".into(),
                truncated: false,
                stale: false,
                at: now(),
            }),
        }
    }

    fn fetched(prs: Vec<Pr>) -> Msg {
        fetched_for(0, prs)
    }

    fn selected_number(app: &App) -> Option<u64> {
        app.selected().map(|pr| pr.number)
    }

    fn shown(app: &App) -> Vec<u64> {
        app.tab().prs.iter().map(|pr| pr.number).collect()
    }

    fn saves_state(cmds: &[Cmd]) -> bool {
        cmds.iter().any(|c| matches!(c, Cmd::SaveState(_)))
    }

    #[test]
    fn navigation_stays_in_bounds() {
        let mut app = app_with(10);
        assert_eq!(selected_number(&app), Some(1));
        app.update(key(KeyCode::Up));
        assert_eq!(selected_number(&app), Some(1));
        app.update(char('j'));
        assert_eq!(selected_number(&app), Some(2));
        app.update(ctrl('d'));
        assert_eq!(selected_number(&app), Some(4));
        app.update(key(KeyCode::PageDown));
        assert_eq!(selected_number(&app), Some(8));
        app.update(char('G'));
        assert_eq!(selected_number(&app), Some(10));
        app.update(key(KeyCode::Down));
        assert_eq!(selected_number(&app), Some(10));
        app.update(char('g'));
        assert_eq!(selected_number(&app), Some(1));
    }

    #[test]
    fn empty_list_has_no_selection_and_actions_do_nothing() {
        let mut app = App::new(settings("for-me", false), now());
        app.update(key(KeyCode::Down));
        assert!(app.selected().is_none());
        assert!(app.update(char('o')).is_empty());
        assert!(app.update(char(' ')).is_empty());
        assert!(app.update(char('z')).is_empty());
        assert!(app.snoozing.is_none());
    }

    #[test]
    fn open_and_copy_act_on_the_selection() {
        let mut app = app_with(3);
        app.update(key(KeyCode::Down));
        let url = "https://github.com/acme/api/pull/2";
        let cmds = app.update(char('o'));
        assert_eq!(cmds[0], Cmd::Open(url.into()));
        assert!(saves_state(&cmds), "opening marks it seen");
        assert_eq!(app.update(char('O'))[0], Cmd::Open(format!("{url}/files")));
        assert_eq!(app.update(char('y')), [Cmd::Copy(url.into())]);
        assert_eq!(app.update(char('Y')), [Cmd::Copy("acme/api#2".into())]);
    }

    #[test]
    fn refresh_keeps_the_selected_pr() {
        let mut app = app_with(5);
        app.update(char('j'));
        app.update(char('j'));
        assert_eq!(selected_number(&app), Some(3));

        // PR 1 disappeared, so PR 3 moved up a row; the selection follows it.
        let cmds = app.update(fetched([3, 2, 4].into_iter().map(pr).collect()));
        assert_eq!(selected_number(&app), Some(3));
        assert_eq!(app.tab().table.selected(), Some(1));
        assert!(!app.tab().from_cache);
        assert!(saves_state(&cmds), "records which PRs are still around");
    }

    #[test]
    fn selection_stays_in_place_when_the_pr_disappears() {
        let mut app = app_with(5);
        app.update(char('G'));
        app.update(fetched([1, 2].into_iter().map(pr).collect()));
        assert_eq!(selected_number(&app), Some(2), "clamped to the new end");
    }

    #[test]
    fn fetches_at_start_then_on_the_interval() {
        let mut app = app_with(1);
        assert_eq!(app.init(), [Cmd::Fetch(0)]);
        assert!(app.update(char('r')).is_empty(), "already refreshing");

        app.update(fetched(vec![]));
        let later = |mins| Msg::Tick(now() + SignedDuration::from_mins(mins));
        assert!(app.update(later(4)).is_empty());
        assert_eq!(app.update(later(5)), [Cmd::Fetch(0)]);
    }

    #[test]
    fn failed_fetch_keeps_data_and_shows_error() {
        let mut app = app_with(2);
        app.init();
        app.update(Msg::Fetched {
            tab: 0,
            result: Err("network down".into()),
        });
        assert_eq!(app.tab().prs.len(), 2);
        assert_eq!(app.tab().error.as_deref(), Some("network down"));
        assert!(app.tab().from_cache);
        assert_eq!(app.update(char('r')), [Cmd::Fetch(0)], "manual retry");
    }

    #[test]
    fn stale_fetch_is_marked_until_a_good_one() {
        let mut app = app_with(0);
        app.init();
        let earlier = now() - SignedDuration::from_hours(2);
        app.update(Msg::Fetched {
            tab: 0,
            result: Ok(FetchedData {
                prs: [1, 2].into_iter().map(pr).collect(),
                related: Vec::new(),
                viewer: "me".into(),
                truncated: false,
                stale: true,
                at: earlier,
            }),
        });
        assert_eq!(app.tab().prs.len(), 2);
        assert!(app.tab().search_broken);
        assert_eq!(app.tab().fetched_at, Some(earlier), "shows the real age");

        app.update(fetched(vec![]));
        assert!(
            app.tab().prs.is_empty(),
            "a believed empty result empties the view"
        );
        assert!(!app.tab().search_broken);
    }

    #[test]
    fn offline_never_fetches() {
        let mut app = App::new(settings("for-me", true), now());
        assert!(app.init().is_empty());
        assert!(app.update(char('r')).is_empty());
        assert!(app.flash.is_some());
        assert!(
            app.update(Msg::Tick(now() + SignedDuration::from_hours(1)))
                .is_empty()
        );
    }

    #[test]
    fn flash_messages_expire() {
        let mut app = app_with(1);
        app.update(Msg::Flash("copied".into()));
        app.update(Msg::Tick(now() + SignedDuration::from_secs(2)));
        assert!(app.flash.is_some());
        app.update(Msg::Tick(now() + SignedDuration::from_secs(5)));
        assert!(app.flash.is_none());
    }

    #[test]
    fn help_closes_on_any_key_and_quit_keys_work() {
        let mut app = app_with(1);
        app.update(char('?'));
        assert!(app.show_help);
        app.update(char('q'));
        assert!(!app.show_help);
        assert!(!app.quit, "q closes help first");
        app.update(char('q'));
        assert!(app.quit);

        let mut app = app_with(1);
        app.update(ctrl('c'));
        assert!(app.quit);
    }

    #[test]
    fn esc_clears_the_filter_but_does_not_quit() {
        let mut app = app_with(3);
        app.update(key(KeyCode::Esc));
        assert!(!app.quit);
        app.update(char('/'));
        typing(&mut app, "#2");
        app.update(key(KeyCode::Enter));
        assert_eq!(shown(&app), [2]);
        app.update(key(KeyCode::Esc));
        assert_eq!(shown(&app), [1, 2, 3]);
        assert_eq!(app.tab().filter_text, "");
    }

    #[test]
    fn enter_toggles_detail() {
        let mut app = app_with(1);
        assert!(app.show_detail);
        app.update(key(KeyCode::Enter));
        assert!(!app.show_detail);
    }

    #[test]
    fn filter_prompt_applies_live_and_keeps_the_last_valid_filter() {
        let mut app = app_with(3);
        app.update(char('/'));
        assert!(app.prompt.is_some());
        typing(&mut app, "#3");
        assert_eq!(shown(&app), [3], "applied while typing");

        typing(&mut app, " turn:yo");
        // `turn` and `turn:` were incomplete words, so nothing was applied on the way.
        assert_eq!(
            app.tab().filter_text,
            "#3",
            "invalid text keeps the last valid filter"
        );
        assert!(app.prompt.as_ref().unwrap().error.is_some());
        app.update(key(KeyCode::Enter));
        assert!(app.prompt.is_some(), "Enter doesn't accept invalid text");

        app.update(key(KeyCode::Backspace));
        app.update(key(KeyCode::Backspace));
        typing(&mut app, "me");
        assert!(app.prompt.as_ref().unwrap().error.is_none());
        app.update(key(KeyCode::Enter));
        assert!(app.prompt.is_none());
        assert_eq!(app.tab().filter_text, "#3 turn:me");
    }

    #[test]
    fn keys_in_the_prompt_are_text_not_commands() {
        let mut app = app_with(3);
        app.update(char('/'));
        typing(&mut app, "q");
        assert!(!app.quit);
        assert_eq!(app.prompt.as_ref().unwrap().input.text(), "q");
    }

    #[test]
    fn esc_in_the_prompt_restores_the_previous_value() {
        let mut app = app_with(3);
        app.update(char('/'));
        typing(&mut app, "#1");
        assert_eq!(shown(&app), [1]);
        app.update(key(KeyCode::Esc));
        assert!(app.prompt.is_none());
        assert_eq!(shown(&app), [1, 2, 3]);
    }

    #[test]
    fn sort_prompt_and_keys() {
        let mut app = app_with(3);
        app.update(char('s'));
        assert_eq!(app.prompt.as_ref().unwrap().input.text(), "number");
        app.update(ctrl('u'));
        typing(&mut app, "-number");
        app.update(key(KeyCode::Enter));
        assert_eq!(shown(&app), [3, 2, 1]);

        app.update(char('S'));
        assert_eq!(shown(&app), [1, 2, 3], "S reverses");

        app.update(char('4')); // the # column, already primary: flips
        assert_eq!(app.tab().sort.to_text(), "-number");
        app.update(char('1'));
        assert_eq!(app.tab().sort.to_text(), "turn");
        app.update(char('2'));
        assert_eq!(app.tab().sort.to_text(), "status");
        app.update(char('0'));
        app.update(char('8')); // the waiting column
        assert_eq!(app.tab().sort.to_text(), "waiting");
        app.update(char('/'));
        app.update(key(KeyCode::Esc));
        app.columns = vec![Column::Last];
        app.update(char('1'));
        assert_eq!(app.tab().sort.to_text(), "waiting", "can't sort by last");
        assert!(app.flash.as_ref().unwrap().0.contains("can't sort"));
        app.update(char('2'));
        assert!(app.flash.as_ref().unwrap().0.contains("no column 2"));
    }

    #[test]
    fn toggles_add_and_remove_terms() {
        let mut app = app_with(3);
        let mut draft = pr(4);
        draft.is_draft = true;
        app.update(fetched(vec![pr(1), draft]));
        app.update(char('d'));
        assert_eq!(app.tab().filter_text, "-draft");
        assert_eq!(shown(&app), [1]);
        app.update(char('m'));
        assert_eq!(app.tab().filter_text, "-draft turn:me");
        app.update(char('d'));
        assert_eq!(app.tab().filter_text, "turn:me");
        assert_eq!(shown(&app), [1, 4]);
    }

    fn tab() -> Msg {
        key(KeyCode::Tab)
    }

    fn prompt(app: &App) -> &Prompt {
        app.prompt.as_ref().unwrap()
    }

    #[test]
    fn incomplete_keys_are_not_applied_while_typing() {
        let mut app = app_with(3);
        app.update(char('/'));
        typing(&mut app, "fi");
        assert_eq!(shown(&app), [1, 2, 3], "`fi` could still become `files:`");
        assert!(prompt(&app).error.is_none());
        assert_eq!(
            prompt(&app).completion.as_ref().unwrap().ghost(),
            Some("les:")
        );
        typing(&mut app, "x");
        assert_eq!(
            app.tab().filter_text,
            "fix",
            "a finished word is searched for"
        );
    }

    #[test]
    fn tab_accepts_a_single_match_then_offers_values() {
        let mut app = app_with(3);
        app.update(char('/'));
        typing(&mut app, "tur");
        app.update(tab());
        assert_eq!(prompt(&app).input.text(), "turn:");
        assert!(prompt(&app).menu.is_none());
        assert_eq!(
            prompt(&app).completion.as_ref().unwrap().ghost(),
            Some("me")
        );
        assert!(
            prompt(&app).error.is_none(),
            "an empty value isn't an error yet"
        );

        app.update(key(KeyCode::Right));
        assert_eq!(prompt(&app).input.text(), "turn:me ");
        assert_eq!(app.tab().filter_text, "turn:me");
    }

    #[test]
    fn tab_opens_a_menu_to_cycle_and_pick_from() {
        let mut app = app_with(3);
        app.update(char('/'));
        typing(&mut app, "turn:");
        app.update(tab());
        assert_eq!(prompt(&app).menu, Some(0));
        app.update(tab());
        app.update(key(KeyCode::Down));
        assert_eq!(prompt(&app).menu, Some(2));
        app.update(key(KeyCode::BackTab));
        assert_eq!(prompt(&app).menu, Some(1));
        app.update(key(KeyCode::Up));
        app.update(key(KeyCode::Up));
        let last = prompt(&app).completion.as_ref().unwrap().candidates.len() - 1;
        assert_eq!(prompt(&app).menu, Some(last), "wraps around");

        app.update(key(KeyCode::Esc));
        assert!(prompt(&app).menu.is_none(), "Esc closes only the menu");
        assert!(app.prompt.is_some());

        app.update(tab());
        app.update(key(KeyCode::Down));
        let second = prompt(&app).completion.as_ref().unwrap().candidates[1]
            .replacement
            .clone();
        app.update(key(KeyCode::Enter));
        assert!(
            app.prompt.is_some(),
            "Enter picks from the menu, not the prompt"
        );
        assert_eq!(prompt(&app).input.text(), format!("turn:{second} "));
        assert_eq!(app.tab().filter_text, format!("turn:{second}"));
    }

    #[test]
    fn tab_fills_in_the_shared_prefix_first() {
        let mut app = app_with(3);
        app.update(char('/'));
        typing(&mut app, "revi");
        app.update(tab());
        assert_eq!(prompt(&app).input.text(), "review");
        assert_eq!(prompt(&app).menu, Some(0), "and shows the choices");
    }

    #[test]
    fn typing_narrows_an_open_menu_and_closes_it_when_empty() {
        let mut app = app_with(3);
        app.update(char('/'));
        typing(&mut app, "ci:");
        app.update(tab());
        let before = prompt(&app).completion.as_ref().unwrap().candidates.len();
        typing(&mut app, "p");
        let after = prompt(&app).completion.as_ref().unwrap().candidates.len();
        assert!(after < before);
        assert!(prompt(&app).menu.is_some());
        typing(&mut app, "zz");
        assert!(prompt(&app).menu.is_none());
    }

    #[test]
    fn enter_applies_a_complete_filter_even_if_it_was_deferred() {
        let mut app = app_with(3);
        app.update(char('/'));
        typing(&mut app, "draf");
        assert_eq!(app.tab().filter_text, "");
        app.update(key(KeyCode::Enter));
        // `draf` isn't a flag, so it's a word search that matches nothing.
        assert!(app.prompt.is_none());
        assert_eq!(app.tab().filter_text, "draf");
    }

    #[test]
    fn sort_prompt_completes_keys() {
        let mut app = app_with(3);
        app.update(char('s'));
        app.update(ctrl('u'));
        typing(&mut app, "-num");
        app.update(tab());
        assert_eq!(prompt(&app).input.text(), "-number");
        assert_eq!(app.tab().sort.to_text(), "-number");
    }

    #[test]
    fn filter_uses_the_viewer_for_at_me() {
        let mut app = app_with(2);
        let mut mine = pr(3);
        mine.author = Some("me".into());
        app.update(fetched(vec![pr(1), mine]));
        app.update(char('/'));
        typing(&mut app, "author:@me");
        assert_eq!(shown(&app), [3]);
    }

    // --- Tabs ---

    fn tabbed() -> App {
        App::new(settings_with(&["for-me", "mine", "repo"], false), now()).with_cache(
            0,
            vec![pr(1), pr(2)],
            "me".into(),
            now(),
        )
    }

    #[test]
    fn switching_tabs_fetches_ones_not_loaded_yet() {
        let mut app = tabbed();
        let tick = |ms| Msg::Tick(now() + SignedDuration::from_millis(ms));
        assert_eq!(app.init(), [Cmd::Fetch(0)]);
        assert!(app.update(char(']')).is_empty(), "not until it settles");
        assert_eq!(app.active, 1);
        assert!(app.tab().prs.is_empty());
        assert!(app.update(tick(250)).is_empty());
        assert_eq!(app.update(tick(500)), [Cmd::Fetch(1)]);

        app.update(char(']'));
        assert_eq!(app.update(tick(1000)), [Cmd::Fetch(2)]);
        app.update(char(']'));
        assert!(
            app.update(tick(1500)).is_empty(),
            "back to 0, fetched just now"
        );
        assert_eq!(app.active, 0);
        app.update(char('['));
        assert!(app.update(tick(2000)).is_empty(), "2 is still refreshing");
        assert_eq!(app.active, 2);

        let alt = |c| Msg::Key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::ALT));
        app.update(alt('2'));
        assert_eq!(app.active, 1);
        app.update(alt('9'));
        assert_eq!(app.active, 1, "no such tab");
    }

    #[test]
    fn tabs_passed_through_are_not_fetched() {
        let mut app = tabbed();
        app.init();
        let tick = |ms| Msg::Tick(now() + SignedDuration::from_millis(ms));
        app.update(char(']'));
        assert!(app.update(tick(250)).is_empty());
        app.update(char(']'));
        assert!(
            app.update(tick(500)).is_empty(),
            "1 was left before settling"
        );
        assert_eq!(app.update(tick(750)), [Cmd::Fetch(2)]);
        assert!(!app.tabs[1].refreshing);
    }

    #[test]
    fn tabs_keep_their_own_filter_and_data() {
        let mut app = tabbed();
        app.update(char('d'));
        assert_eq!(app.tab().filter_text, "-draft");
        app.update(char(']'));
        assert_eq!(app.tab().filter_text, "");

        // A background tab's fetch doesn't disturb the one on screen.
        app.update(fetched_for(0, vec![pr(7)]));
        assert!(app.tab().prs.is_empty());
        app.update(char('['));
        assert_eq!(shown(&app), [7]);
        assert_eq!(app.tab().filter_text, "-draft");
    }

    #[test]
    fn only_the_visible_tab_refreshes_in_the_background() {
        let mut app = tabbed();
        app.init();
        app.update(fetched_for(0, vec![pr(1)]));
        let later = Msg::Tick(now() + SignedDuration::from_mins(10));
        assert_eq!(app.update(later), [Cmd::Fetch(0)]);
    }

    #[test]
    fn visited_tabs_do_not_refresh_while_hidden() {
        let mut app = tabbed();
        let tick = |ms| Msg::Tick(now() + SignedDuration::from_millis(ms));
        app.init();
        app.update(fetched_for(0, vec![pr(1)]));
        app.update(char(']'));
        assert_eq!(app.update(tick(500)), [Cmd::Fetch(1)]);
        app.update(fetched_for(1, vec![pr(1)]));
        app.update(char('['));
        app.update(tick(1000));
        // Long past the interval, sitting on tab 0: only it refreshes.
        let later = Msg::Tick(now() + SignedDuration::from_mins(10));
        assert_eq!(app.update(later), [Cmd::Fetch(0)]);
    }

    // --- Seen, snoozed, muted ---

    #[test]
    fn space_toggles_seen_and_n_shows_only_new() {
        let mut app = app_with(3);
        assert_eq!(app.new_count(), 3);
        assert!(saves_state(&app.update(char(' '))));
        assert_eq!(app.new_count(), 2);
        app.update(char('n'));
        assert_eq!(shown(&app), [2, 3]);
        app.update(char('n'));
        app.update(char('g'));
        app.update(char(' '));
        assert_eq!(app.new_count(), 3, "space again marks it unseen");
        app.update(char('N'));
        assert_eq!(app.new_count(), 0);
    }

    #[test]
    fn snoozing_hides_until_unsnoozed() {
        let mut app = app_with(3);
        app.update(char('j'));
        assert!(app.update(char('Z')).is_empty());
        assert_eq!(app.snoozing, Some(SnoozeMode::Hide));
        assert!(saves_state(&app.update(char('w'))));
        assert!(app.snoozing.is_none());
        assert_eq!(shown(&app), [1, 3]);
        assert_eq!(
            selected_number(&app),
            Some(3),
            "selection moves to the next row"
        );
        assert_eq!(app.hidden_count(), 1);

        app.update(char('/'));
        typing(&mut app, "snoozed");
        app.update(key(KeyCode::Enter));
        assert_eq!(shown(&app), [2]);
        app.update(char('z'));
        assert!(app.snoozing.is_none(), "z on a snoozed PR unsnoozes it");
        app.update(key(KeyCode::Esc));
        assert_eq!(shown(&app), [1, 2, 3]);
    }

    #[test]
    fn demoting_keeps_it_listed_but_lower_until_someone_acts() {
        let mut app = app_with(2);
        app.tabs[0].sort = SortSpec::parse("score").unwrap();
        let mut mentioned = pr(1);
        mentioned.mentions_me = true;
        app.update(fetched(vec![mentioned.clone(), pr(2)]));
        assert_eq!(shown(&app), [1, 2]);
        assert_eq!(app.my_turn_count(), 2);

        app.update(char('z'));
        assert_eq!(app.snoozing, Some(SnoozeMode::Demote));
        app.update(key(KeyCode::Enter));
        assert_eq!(shown(&app), [2, 1], "still listed, below");
        assert_eq!(app.my_turn_count(), 1);
        assert_eq!(app.hidden_count(), 0);

        mentioned.others_active_at = Some(now());
        app.update(fetched(vec![mentioned, pr(2)]));
        assert_eq!(shown(&app), [1, 2], "back on top once they act");
        assert_eq!(app.my_turn_count(), 2);
    }

    #[test]
    fn snooze_until_activity_wakes_up() {
        let mut app = app_with(2);
        app.update(char('Z'));
        app.update(char('u'));
        assert_eq!(shown(&app), [2]);
        let mut active = pr(1);
        active.others_active_at = Some(now());
        app.update(fetched(vec![active, pr(2)]));
        assert_eq!(shown(&app), [1, 2]);
    }

    #[test]
    fn other_keys_cancel_snoozing() {
        let mut app = app_with(2);
        app.update(char('z'));
        assert!(app.update(key(KeyCode::Esc)).is_empty());
        assert!(app.snoozing.is_none());
        assert_eq!(shown(&app), [1, 2]);
        assert!(!app.quit);
    }

    // --- Marking and bulk actions ---

    #[test]
    fn marked_rows_are_what_actions_apply_to() {
        let mut app = app_with(4);
        app.update(char('v'));
        assert_eq!(selected_number(&app), Some(2), "v moves down");
        app.update(char('j'));
        app.update(char('v'));
        let targets: Vec<u64> = app.targets().iter().map(|pr| pr.number).collect();
        assert_eq!(targets, [1, 3]);

        let cmds = app.update(char('o'));
        let opened: Vec<&Cmd> = cmds.iter().filter(|c| matches!(c, Cmd::Open(_))).collect();
        assert_eq!(opened.len(), 2);
        assert_eq!(app.new_count(), 2, "both marked as seen");

        let url = |n| format!("https://github.com/acme/api/pull/{n}");
        assert_eq!(
            app.update(char('y')),
            [Cmd::Copy(format!("{}\n{}", url(1), url(3)))]
        );

        app.update(char('Z'));
        app.update(char('d'));
        assert_eq!(shown(&app), [2, 4], "both snoozed");
        assert!(
            app.tab().marked.is_empty(),
            "marks go once they're acted on"
        );
    }

    #[test]
    fn mark_all_and_clear() {
        let mut app = app_with(3);
        app.update(char('V'));
        assert_eq!(app.targets().len(), 3);
        app.update(char('M'));
        assert!(shown(&app).is_empty(), "all muted");
        app.update(char('/'));
        typing(&mut app, "muted");
        app.update(key(KeyCode::Enter));
        app.update(char('V'));
        app.update(char('M'));
        assert!(shown(&app).is_empty(), "all unmuted, so none match `muted`");

        let mut app = app_with(3);
        app.update(char('V'));
        app.update(key(KeyCode::Esc));
        assert!(app.tab().marked.is_empty());
        assert_eq!(app.targets().len(), 1, "back to the selected row");
        app.update(char('V'));
        app.update(char('V'));
        assert!(app.tab().marked.is_empty(), "V again clears");
    }

    #[test]
    fn marks_survive_filtering_but_only_shown_ones_are_targets() {
        let mut app = app_with(3);
        app.update(char('V'));
        app.update(char('/'));
        typing(&mut app, "#2");
        app.update(key(KeyCode::Enter));
        let targets: Vec<u64> = app.targets().iter().map(|pr| pr.number).collect();
        assert_eq!(targets, [2]);
        assert_eq!(app.tab().marked.len(), 3);
        app.update(fetched(vec![pr(2)]));
        assert_eq!(app.tab().marked.len(), 1, "gone from the view: unmarked");
    }

    // --- Facets ---

    fn facet_rows(app: &App) -> Vec<(&'static str, String)> {
        let groups = app.facet_groups();
        (0..facets::len(&groups))
            .map(|i| {
                let (k, v) = facets::nth(&groups, i).unwrap();
                (k, v.to_owned())
            })
            .collect()
    }

    #[test]
    fn facets_include_and_exclude_values() {
        let mut app = app_with(1);
        let mut web = pr(2);
        web.repo = "acme/web".parse().unwrap();
        app.update(fetched(vec![pr(1), web, pr(3)]));
        app.update(char('f'));
        assert_eq!(app.facets, Some(0));
        let rows = facet_rows(&app);
        let web_row = rows
            .iter()
            .position(|r| *r == ("repo", "acme/web".to_owned()))
            .unwrap();
        for _ in 0..web_row {
            app.update(char('j'));
        }
        app.update(char(' '));
        assert_eq!(app.tab().filter_text, "repo:acme/web");
        assert_eq!(shown(&app), [2]);
        assert_eq!(
            facets::nth(&app.facet_groups(), app.facets.unwrap()),
            Some(("repo", "acme/web")),
            "the selection follows the value as counts reorder the list"
        );

        app.update(char('x'));
        assert_eq!(app.tab().filter_text, "-repo:acme/web");
        assert_eq!(shown(&app), [1, 3]);

        app.update(char('q'));
        assert!(app.facets.is_none(), "q closes the panel");
        assert!(!app.quit);
    }

    #[test]
    fn facet_navigation_stays_in_bounds() {
        let mut app = app_with(2);
        app.update(char('f'));
        app.update(char('k'));
        assert_eq!(app.facets, Some(0));
        app.update(char('G'));
        let last = facets::len(&app.facet_groups()) - 1;
        assert_eq!(app.facets, Some(last));
        app.update(char('j'));
        assert_eq!(app.facets, Some(last));
    }

    #[test]
    fn muting_hides_until_the_filter_asks_for_muted() {
        let mut app = app_with(2);
        assert!(saves_state(&app.update(char('M'))));
        assert_eq!(shown(&app), [2]);
        app.update(char('/'));
        typing(&mut app, "muted");
        app.update(key(KeyCode::Enter));
        assert_eq!(shown(&app), [1]);
        app.update(char('M'));
        assert!(
            shown(&app).is_empty(),
            "unmuted, so no longer matches `muted`"
        );
    }

    /// Notifying from tab 0, without the notify lock yet.
    fn standby(views: &[&str], active: usize) -> App {
        let mut settings = settings_with(views, false);
        settings.active = active;
        settings.notify = Some(NotifySettings {
            tab: 0,
            events: crate::notify::DEFAULT_EVENTS.to_vec(),
            filter: String::new(),
        });
        App::new(settings, now())
    }

    /// Notifying from tab 0, holding the notify lock.
    fn notifying(views: &[&str], active: usize) -> App {
        let mut app = standby(views, active);
        app.update(Msg::NotifyLock(true));
        app
    }

    fn notices(cmds: &[Cmd]) -> Vec<&str> {
        cmds.iter()
            .filter_map(|c| match c {
                Cmd::Notify(n) => Some(n),
                _ => None,
            })
            .flatten()
            .map(|n| n.title.as_str())
            .collect()
    }

    #[test]
    fn only_the_lock_holder_notifies() {
        let mut app = standby(&["for-me", "mine"], 1);
        assert_eq!(app.init(), [Cmd::Fetch(1), Cmd::TryNotifyLock]);
        app.update(Msg::NotifyLock(false));
        assert!(
            app.update(Msg::Tick(now())).is_empty(),
            "no background refresh of for-me, and no retry yet"
        );
        let mut quiet = pr(1);
        quiet.turn = Turn::Reviewers;
        app.update(fetched_for(0, vec![quiet.clone()]));
        assert!(notices(&app.update(fetched_for(0, vec![pr(1)]))).is_empty());

        // The other instance quit: this one takes over on the next try.
        let later = now() + SignedDuration::from_secs(30);
        assert_eq!(app.update(Msg::Tick(later)), [Cmd::TryNotifyLock]);
        app.update(Msg::NotifyLock(true));
        let much_later = Msg::Tick(now() + SignedDuration::from_mins(6));
        assert!(
            !app.update(much_later).contains(&Cmd::TryNotifyLock),
            "held now"
        );
        // It starts over: the first refresh only records, the next notifies.
        assert!(notices(&app.update(fetched_for(0, vec![quiet]))).is_empty());
        assert_eq!(
            notices(&app.update(fetched_for(0, vec![pr(1)]))),
            ["Your turn · acme/api#1"]
        );
    }

    #[test]
    fn the_notifying_tab_refreshes_while_hidden() {
        let mut app = notifying(&["for-me", "mine"], 1);
        assert_eq!(app.init(), [Cmd::Fetch(1)], "the lock is held already");
        assert_eq!(
            app.update(Msg::Tick(now())),
            [Cmd::Fetch(0)],
            "for-me, behind mine"
        );
        app.update(fetched_for(0, vec![]));
        app.update(fetched_for(1, vec![]));
        let later = Msg::Tick(now() + SignedDuration::from_mins(5));
        assert_eq!(app.update(later), [Cmd::Fetch(1), Cmd::Fetch(0)]);
    }

    #[test]
    fn b_moves_notifications_to_the_active_tab() {
        let mut app = notifying(&["for-me", "mine"], 1);
        assert_eq!(app.notify_tab(), Some(0));
        app.update(fetched_for(0, vec![]));
        app.update(fetched_for(1, vec![]));
        app.update(char('B'));
        assert_eq!(app.notify_tab(), Some(1));
        app.update(char('['));
        let later = Msg::Tick(now() + SignedDuration::from_mins(5));
        assert_eq!(
            app.update(later),
            [Cmd::Fetch(0), Cmd::Fetch(1)],
            "mine refreshes while hidden now"
        );
    }

    #[test]
    fn b_turns_notifications_on_when_there_were_none() {
        let mut app = App::new(settings_with(&["for-me", "mine"], false), now());
        assert_eq!(app.notify_tab(), None);
        app.update(char('B'));
        assert!(app.update(Msg::Tick(now())).contains(&Cmd::TryNotifyLock));
        app.update(Msg::NotifyLock(true));
        assert_eq!(app.notify_tab(), Some(0));
    }

    #[test]
    fn refreshes_announce_what_became_your_turn() {
        let mut quiet = pr(1);
        quiet.turn = Turn::Reviewers;
        let mut app = notifying(&["for-me"], 0).with_cache(0, vec![pr(2)], "me".into(), now());
        let cmds = app.update(fetched(vec![quiet.clone(), pr(2)]));
        assert!(
            !cmds.iter().any(|c| matches!(c, Cmd::Notify(_))),
            "the first refresh after the cache only records"
        );
        let cmds = app.update(fetched(vec![pr(1), pr(2)]));
        let notices: Vec<&Notice> = cmds
            .iter()
            .filter_map(|c| match c {
                Cmd::Notify(n) => Some(n),
                _ => None,
            })
            .flatten()
            .collect();
        assert_eq!(notices.len(), 1);
        assert_eq!(notices[0].title, "Your turn · acme/api#1");
        assert_eq!(
            app.flash.as_ref().map(|(t, _)| t.as_str()),
            Some("🔔 Your turn · acme/api#1")
        );
    }

    #[test]
    fn gone_prs_are_looked_up_and_announced() {
        let mut settings = settings("for-me", false);
        settings.notify = Some(NotifySettings {
            tab: 0,
            events: vec![crate::notify::Event::Merged],
            filter: String::new(),
        });
        let mut app = App::new(settings, now());
        app.update(Msg::NotifyLock(true));
        let mut mine = pr(1);
        mine.author = Some("me".into());
        app.update(fetched(vec![mine]));
        let cmds = app.update(fetched(vec![]));
        assert!(cmds.contains(&Cmd::LookupPr("PR_1".into())), "{cmds:?}");
        let cmds = app.update(Msg::PrState {
            id: "PR_1".into(),
            result: Ok("MERGED".into()),
        });
        assert!(matches!(&cmds[..], [Cmd::Notify(n)] if n[0].title == "Merged · acme/api#1"));
    }

    #[test]
    fn no_notifier_no_notices() {
        let mut app = app_with(2);
        app.update(fetched(vec![pr(1)]));
        let cmds = app.update(fetched(vec![pr(1), pr(3)]));
        assert!(
            !cmds
                .iter()
                .any(|c| matches!(c, Cmd::Notify(_) | Cmd::LookupPr(_)))
        );
    }

    // --- Dependencies ---

    fn r(s: &str) -> PrRef {
        s.parse().unwrap()
    }

    fn deps_of(app: &App, n: u64) -> Vec<(String, crate::model::DepState)> {
        let pr = app.find_pr(&r(&format!("acme/api#{n}"))).unwrap();
        pr.depends_on
            .iter()
            .map(|d| (d.pr.to_string(), d.state))
            .collect()
    }

    fn prompt_error(app: &App) -> Option<String> {
        app.prompt.as_ref().and_then(|p| p.error.clone())
    }

    #[test]
    fn d_picks_what_the_pr_waits_on_by_moving_to_it() {
        let mut app = app_with(3);
        let mut ready = pr(1);
        ready.turn = Turn::Merge;
        app.update(fetched(vec![ready, pr(2), pr(3)]));
        app.update(char('D'));
        assert_eq!(
            prompt(&app).kind,
            PromptKind::Link,
            "nothing to list: pick straight away"
        );
        app.update(char('j'));
        app.update(char('j'));
        assert_eq!(selected_number(&app), Some(3), "j moves through the table");
        let cmds = app.update(key(KeyCode::Enter));
        assert!(app.prompt.is_none());
        assert!(saves_state(&cmds));
        assert!(
            !cmds.iter().any(|c| matches!(c, Cmd::LookupRelated(_))),
            "already known: {cmds:?}"
        );
        assert_eq!(
            deps_of(&app, 1),
            [("acme/api#3".to_owned(), crate::model::DepState::Open)]
        );
        let one = app.find_pr(&r("acme/api#1")).unwrap();
        assert_eq!(one.turn, Turn::Blocked, "can't merge before #3");
        let three = app.find_pr(&r("acme/api#3")).unwrap();
        assert_eq!(three.blocks, [r("acme/api#1")]);
        assert_eq!(app.flash.as_ref().unwrap().0, "#1 now waits on #3");
    }

    #[test]
    fn typed_references_are_looked_up_and_dropped_if_missing() {
        let mut app = app_with(2);
        app.update(char('D'));
        typing(&mut app, "acme/web#9");
        let cmds = app.update(key(KeyCode::Enter));
        let lookup = vec![Lookup::Pr(r("acme/web#9"))];
        assert!(
            cmds.contains(&Cmd::LookupRelated(lookup.clone())),
            "{cmds:?}"
        );
        assert_eq!(
            deps_of(&app, 1),
            [("acme/web#9".to_owned(), crate::model::DepState::Unknown)]
        );

        let cmds = app.update(Msg::Related {
            lookups: lookup,
            result: Ok(Vec::new()),
        });
        assert!(saves_state(&cmds));
        assert!(deps_of(&app, 1).is_empty(), "no such PR");
        assert!(
            app.flash
                .as_ref()
                .unwrap()
                .0
                .contains("no pull request acme/web#9")
        );

        // One that exists takes the state it was found in.
        app.update(char('D'));
        typing(&mut app, "#7");
        let lookups = match app.update(key(KeyCode::Enter)).pop() {
            Some(Cmd::LookupRelated(l)) => l,
            other => panic!("{other:?}"),
        };
        let mut found = crate::model::Related::of(&pr(7));
        found.state = crate::model::DepState::Merged;
        app.update(Msg::Related {
            lookups,
            result: Ok(vec![found]),
        });
        assert_eq!(
            deps_of(&app, 1),
            [("acme/api#7".to_owned(), crate::model::DepState::Merged)]
        );
    }

    #[test]
    fn references_take_githubs_spelling() {
        let mut app = app_with(3);
        app.update(char('D'));
        typing(&mut app, "ACME/Api#3");
        let cmds = app.update(key(KeyCode::Enter));
        assert!(!cmds.iter().any(|c| matches!(c, Cmd::LookupRelated(_))));
        assert_eq!(deps_of(&app, 1)[0].0, "acme/api#3");

        app.update(char('j'));
        app.update(char('D'));
        typing(&mut app, "ACME/Web#9");
        let lookups = match app.update(key(KeyCode::Enter)).pop() {
            Some(Cmd::LookupRelated(l)) => l,
            other => panic!("{other:?}"),
        };
        let mut found = crate::model::Related::of(&pr(9));
        found.pr = r("acme/web#9");
        app.update(Msg::Related {
            lookups,
            result: Ok(vec![found]),
        });
        assert_eq!(
            deps_of(&app, 2),
            [("acme/web#9".to_owned(), crate::model::DepState::Open)],
            "kept, and spelled like GitHub does"
        );
        assert_eq!(app.state.links()[1].to, r("acme/web#9"));
    }

    #[test]
    fn bad_links_are_refused_in_the_prompt() {
        let mut app = app_with(2);
        app.update(char('D'));
        app.update(key(KeyCode::Enter));
        assert_eq!(
            prompt_error(&app).as_deref(),
            Some("a PR can't wait on itself; pick another row")
        );
        typing(&mut app, "nonsense");
        app.update(key(KeyCode::Enter));
        assert!(prompt_error(&app).unwrap().starts_with("expected #123"));
        app.update(key(KeyCode::Esc));
        assert!(app.prompt.is_none() && app.linking.is_none());

        // 1 waits on 2, so 2 can't wait on 1.
        app.update(char('D'));
        typing(&mut app, "#2");
        app.update(key(KeyCode::Enter));
        app.update(char('j'));
        app.update(char('D'));
        app.update(char('a'));
        typing(&mut app, "#1");
        app.update(key(KeyCode::Enter));
        assert_eq!(
            prompt_error(&app).as_deref(),
            Some("#1 already waits on #2")
        );
    }

    #[test]
    fn marked_rows_all_wait_on_the_one_picked() {
        let mut app = app_with(4);
        app.update(char('v'));
        app.update(char('v'));
        app.update(char('D'));
        assert_eq!(app.linking.as_ref().unwrap().subjects.len(), 2);
        app.update(char('j'));
        assert_eq!(selected_number(&app), Some(4));
        app.update(key(KeyCode::Enter));
        for n in [1, 2] {
            assert_eq!(deps_of(&app, n).len(), 1, "#{n}");
        }
        assert!(app.tab().marked.is_empty());
        assert_eq!(app.find_pr(&r("acme/api#4")).unwrap().blocks.len(), 2);
    }

    /// #2 is stacked on #1.
    fn stack() -> App {
        let mut app = app_with(0);
        let mut one = pr(1);
        one.head_ref = "one".into();
        let mut two = pr(2);
        two.base_ref = "one".into();
        app.update(fetched(vec![one, two, pr(3)]));
        app
    }

    #[test]
    fn p_makes_a_priority_and_lifts_what_it_waits_on() {
        let mut app = stack(); // 2 is stacked on 1
        while app.tab().selected().unwrap().number != 2 {
            app.update(char('j'));
        }
        assert!(saves_state(&app.update(char('p'))));
        let two = app.find_pr(&r("acme/api#2")).unwrap();
        assert!(two.priority);
        let one = app.find_pr(&r("acme/api#1")).unwrap();
        assert_eq!(one.blocks_priority, [r("acme/api#2")]);
        assert!(!app.find_pr(&r("acme/api#3")).unwrap().priority);
        assert_eq!(shown(&app)[..2], [1, 2], "both move to the top");

        let row = app.tab().prs.iter().position(|pr| pr.number == 2).unwrap();
        app.tab_mut().select(row);
        app.update(char('p'));
        assert!(!app.find_pr(&r("acme/api#2")).unwrap().priority);
        assert!(
            app.find_pr(&r("acme/api#1"))
                .unwrap()
                .blocks_priority
                .is_empty()
        );
    }

    #[test]
    fn the_editor_removes_links_and_hides_stacks() {
        let mut app = stack();
        assert_eq!(deps_of(&app, 2).len(), 1, "found from the branches");
        app.update(char('j'));
        app.update(char('D'));
        assert!(app.deps_editor.is_some(), "has something to list");
        assert!(matches!(
            &app.deps_rows()[..],
            [DepsRow::DependsOn(d)] if d.source == DepSource::Stack
        ));

        // Add one by hand: 3 waits on 2.
        app.update(char('b'));
        typing(&mut app, "#3");
        app.update(key(KeyCode::Enter));
        assert!(app.deps_editor.is_some(), "back to the list");
        assert_eq!(app.deps_rows().len(), 2);

        // x hides the stack, which stays listed so it can come back.
        let cmds = app.update(char('x'));
        assert!(saves_state(&cmds));
        assert!(deps_of(&app, 2).is_empty());
        assert!(matches!(
            &app.deps_rows()[..],
            [DepsRow::Blocks { .. }, DepsRow::Hidden { .. }]
        ));
        app.update(char('j'));
        app.update(char('x'));
        assert_eq!(deps_of(&app, 2).len(), 1, "shown again");

        // The manual one goes for good.
        assert!(matches!(
            app.deps_rows()[app.deps_editor.as_ref().unwrap().selected],
            DepsRow::Blocks { .. }
        ));
        app.update(char('x'));
        assert!(deps_of(&app, 3).is_empty());
        assert_eq!(app.deps_rows().len(), 1);
        app.update(key(KeyCode::Esc));
        assert!(app.deps_editor.is_none());
    }

    #[test]
    fn snoozing_until_what_it_waits_on_merges() {
        let mut app = stack();
        app.update(char('z'));
        app.update(char('p'));
        assert!(
            app.flash
                .as_ref()
                .unwrap()
                .0
                .contains("waits on no open PR")
        );
        app.update(char('j'));
        app.update(char('z'));
        app.update(char('p'));
        assert!(app.find_pr(&r("acme/api#2")).unwrap().demoted);
        // #1 merged: it leaves the view and #2 is retargeted.
        let mut two = pr(2);
        two.base_ref = "main".into();
        app.update(fetched(vec![two, pr(3)]));
        assert!(!app.find_pr(&r("acme/api#2")).unwrap().demoted, "woken");
    }

    #[test]
    fn unblocking_notifies() {
        let mut settings = settings("for-me", false);
        settings.notify = Some(NotifySettings {
            tab: 0,
            events: vec![crate::notify::Event::Unblocked],
            filter: String::new(),
        });
        let mut app = App::new(settings, now());
        app.update(Msg::NotifyLock(true));
        let mut one = pr(1);
        one.head_ref = "one".into();
        let mut two = pr(2);
        two.base_ref = "one".into();
        two.turn = Turn::Merge;
        app.update(fetched(vec![one, two.clone()]));
        assert_eq!(app.find_pr(&r("acme/api#2")).unwrap().turn, Turn::Blocked);

        two.base_ref = "main".into();
        let cmds = app.update(fetched(vec![two]));
        assert_eq!(app.find_pr(&r("acme/api#2")).unwrap().turn, Turn::Merge);
        assert!(
            matches!(&cmds[..], [_, Cmd::Notify(n)] if n[0].title == "Unblocked · acme/api#2"
                && n[0].body.ends_with("#1 is out of the way; now targets main")),
            "{cmds:?}"
        );
    }
}
