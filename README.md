# ghpr

Find the GitHub pull requests that need your attention, and decide which to
handle first.

`ghpr` opens an interactive table of pull requests. For each one it works out
**whose turn it is** — yours, the author's, or other reviewers' — and how long
it has been waiting, then ranks them so the ones waiting on you come first.

```
 ghpr   for-me  mine  backend                                  [ ] views · ? help
 21 of 23 PRs · 7 your turn · 2 new · 2 snoozed/muted hidden · sort: score
  TURN      STAT  REPO        #  TITLE                      AUTHOR  WAIT
★ me        ✓✓✎✓  acme/api  1234  Fix token refresh race     alice   3d
  me        ✓✗✓≠  acme/web   889  Migrate settings page      bob     1d
  reviewers ✓✓?✓  acme/api  1201  Add tracing to job runner  me      5h
```

It only reads from GitHub. Reviewing, approving, and checking out branches
happen in the browser or with `gh`; `o` and `y` get you there quickly.

## Install

```sh
cargo install --path .
```

`ghpr` uses your GitHub CLI login (`gh auth login`), or a token in `GH_TOKEN` /
`GITHUB_TOKEN`. Only github.com is supported. For separate work and personal
accounts, see [Setup](#setup) and [Profiles](#profiles).

## Setup

The first time you run `ghpr` without a config file, it offers a short guided
setup. It lists the accounts gh is logged in to and makes a profile for each,
then asks where each profile applies (directories, a repo's git `user.email`),
whose team review requests to include, which view to open with, and which
accounts are bots. Every question previews its effect: where each profile
would apply, your teams with how many PRs wait on each, a live sample of the
highlighted view. Nothing is written until you confirm; *Skip* writes a short
starter config instead.

`ghpr config init` runs setup again any time (`--config` picks another file).
It starts from your current values, changes only the keys it asks about
(comments, views, and everything else stay as they are), and backs the file up
first, next to it (`config.toml.bak-<time>`). Seen/snoozed/muted state moves
along when a profile is added or renamed.

When an update adds new setup questions, `ghpr` offers setup again and lists
what's new; *Don't ask again* waits for the next update. Setup only ever comes
up in a terminal: `list`, `count`, `paths`, `--config`, and `--offline` never
prompt.

## Whose turn is it?

The turn comes from the PR's latest activity by a person (bots are ignored):

| Turn | Meaning |
|---|---|
| `me` | You're requested and haven't reviewed; or you reviewed and the author responded; or someone @mentioned you since you last acted. On your own PRs: a reviewer responded (other than approving one that can merge), CI fails, there are conflicts, it's approved but behind its base, or it's about to be removed from the merge queue. |
| `team` | Requested from one of your configured teams, not you directly. |
| `merge` | Approved, green, and mergeable: nothing branch protection requires is missing. |
| `queued` | In the merge queue; nothing to do but wait. |
| `reviewers` | The author acted last; waiting on someone other than you. |
| `author` | A reviewer acted last, required CI fails, there are conflicts, or it's approved but behind its base; waiting on the author. Ranked lower still when you acted last: your review is done until they answer. |
| `blocked` | A draft, or a `wip` / `blocked` / `do-not-merge` label: nobody is expected to act. Also a PR waiting on an open PR that is otherwise ready to merge, or only needs its CI or conflicts fixed (see [Dependencies](#dependencies)). |

Whether it's mergeable comes from GitHub's merge state, which knows about
branch protection: approved PRs that still need a second approval or a
required check aren't shown as `merge` (they take the turn their latest
activity gives), and ones that must be brought up to date go back to the
author. In repos with a merge queue, the queue tests the
merged result, so there only approval, CI, and conflicts count. The detail
pane spells out the merge state, or the PR's place in the queue and GitHub's
estimate of the time left.

Only **required** checks count as failing CI, in repos that require some: a
failing check that isn't required shows as a yellow `✓` in STAT (`ci:optional`)
and doesn't block. In repos that require none, every check counts.

## What's holding it up?

The STAT column has one symbol each for the PR's state, CI, review, and
mergeability. A green `✓` means that part is fine, so `✓✓✓✓` is ready to merge.

| Slot | Otherwise |
|---|---|
| state | `◌` draft or `wip`-style label, `⇡` waits on another PR (see [Dependencies](#dependencies)), `⧗` in the merge queue, `⏏` leaving it |
| CI | `✗` a required check failed, `◷` running, yellow `✓` only optional checks failed |
| review | `✎` changes requested, `?` needs (more) approvals |
| merge | `≠` conflicts, `↓` behind its base, `⊘` blocked by a rule GitHub doesn't name (code owners, say) |

`·` means not known yet, or no checks or reviews. The detail pane repeats the
selected PR's symbols in the same order, each with what it means (`✗ CI
failing: lint, test   ≠ conflicts with main`), and `?` shows the legend.

Filter with `status:` (`ejecting`, `queued`, `draft`, `label`, `deps`, `conflicts`,
`ci`, `changes`, `pending`, `behind`, `review`, `rules`, `approved`, `ready`,
`optional`, `threads`); it matches any that applies. In templates, `{status}`
gives them as words (`CI approved 2💬`).

GitHub removes you from the requested reviewers once you review, so the
`for-me` view also searches PRs you've reviewed and mentions of you, keeping
those only when it's your turn again.

## Dependencies

Some PRs have to wait for others to merge first. ghpr shows that, and lets
you say so where it can't tell.

- **Stacks are found automatically:** a PR whose base branch is another open
  PR's branch waits on it, even when that PR isn't in the view.
- **`D` adds your own:** on a PR with nothing listed, it asks what the PR
  waits on: move to that row with `j`/`k` and press Enter, or type `#123`,
  `owner/repo#123`, or paste a URL (Tab completes). With rows marked (`v`),
  all of them wait on the one you pick. Links you add are kept locally,
  like snoozes, never on GitHub.
- **`D` on a PR that has some** lists what it waits on and what waits on it:
  `a` adds one it waits on, `b` one that waits on it, `x` removes a link
  (a stack can't be removed, so `x` hides it; it stays listed, and `x` shows
  it again), `o` opens it.

A dependency stops a PR from merging, not from being reviewed (reviewing the
second PR of a stack is fine):

- While what it waits on is open, `merge` becomes `blocked`, and so does an
  author's turn that's only about failing CI or conflicts: the rebase onto it,
  once it merges, is when to fix them. Review turns, and feedback still to
  answer, stay as they are, with a small score penalty (`waits on #12`).
- What other PRs wait on gets points for each of them, unless it waits on an
  open PR itself, so stacks rise from the bottom up.
- Once it merges, the PR gets its turn back, and an `unblocked` notification
  says so (for your own PRs and ones that are your turn). One closed without
  merging is flagged in red, and a PR that would otherwise be ready to merge
  goes back to its author.
- A PR you can't do anything about until then can be moved down until what
  it waits on merges: `z`, then `p`.

In the table, a PR right below the one it waits on is indented under it
(`└`), like a tree; otherwise its title ends in a dimmed `⇡#12`. STAT shows
`⇡`, and the detail pane lists each dependency with its turn and STAT, so
you can see what's holding the chain up. Filter with `deps:` (`open`,
`closed`, `merged`, `stack`, `manual`, `none`, or `#12`) and `blocks:` (`>0`,
or `#12`).

## Views

| View | Shows |
|---|---|
| `for-me` (default) | Review requests for you (and your teams), your own PRs, and PRs you reviewed or were mentioned in when it's your turn. Sorted by score. |
| `mine` | Your open PRs. |
| `repo` | Open PRs in the current checkout's GitHub repo, or the ones given with `-R`. In a fork, also its upstream (see below). |
| `org` | Open PRs in every repo of the current checkout's organization (in a fork, the upstream's), or of the owners of the repos given with `-R`. |

In a fork, PRs mostly go to the upstream repo, so `repo` searches it along
with the fork. The upstream is found the way `gh` finds it: the remote
`gh repo set-default` marked, else a remote named `upstream` (`gh repo fork`
sets both up), then `github`, then `origin`. If your fork's checkout has
neither, `git remote add upstream <url>` or `gh repo set-default` fixes it.

Add your own in the config. Each view is a tab: `[` / `]` or Alt-1..9 switch.

## Filtering

Press `/` and type; the table updates as you go. **Tab** completes keys and
values (with how many PRs each would match); Enter keeps the filter, Esc undoes it.

```
turn:me -draft waiting:>2d repo:acme/* label:"needs review" ci:fail,pending
```

- Terms are ANDed, `OR` (or `|`) means either side, and parentheses group:
  `turn:me (repo:acme/api OR label:urgent)`. AND binds tighter, so `a b OR c`
  is `(a b) OR c`. `-` negates a term or a group (`-(bot OR draft)`), and
  `key:a,b` means either value. Quote a word to search for a literal `OR` or `(`.
- Keys: `turn`, `repo`, `org`, `author`, `reviewer`, `team`, `label`, `ci`,
  `merge` (`clean`, `unstable`, `behind`, `blocked`, `conflict`, `unknown`, `queued`),
  `review`, `mine` (`unreviewed`, `stale`, `approved`, `changes`, `commented`),
  `last`, `status` (see above), `snoozed` (`hidden`, `demoted`), `waiting`,
  `updated`, `age`, `size`, `files`, `threads`, `base`, `head`, `deps`,
  `blocks` (see [Dependencies](#dependencies)).
- Flags: `draft`, `conflict`, `bot`, `mentioned`, `new`, `snoozed`, `muted`,
  `priority` (marked, or waited on by one).
- Times: `>2d`, `<3h`, `1d..1w`, or dates like `2026-09-01..2026-09-20`.
- Sizes: `<100`, `100..400`, or `xs` (under 10), `s` (10–99), `m` (100–399),
  `l` (400–999), `xl`. They count review lines: added lines plus a quarter of
  the deleted ones, so a changed line counts about once and removed code
  barely. The size sort uses them too; the SIZE column shows the raw `+a -d`.
- Plain words search titles, branches, repos, and authors, fuzzily within a word
  (`lgn` finds "login"). Digits find any PR number containing them (`74` finds
  #746); `#746` finds exactly that one. `#752 OR #753` finds either.
- `@me` is you.

One-key toggles: `m` my turn, `n` new, `d` hide drafts, `b` hide bots, `c` hide
failing CI. `f` opens a **facets** panel with counts per turn,
repo, author, label, CI, and review: Space includes a value, `x` excludes it.

## Sorting and the score

`s` opens the sort prompt (`turn,waiting,-size`); `S` reverses; `1`–`9` sort by
that column. Each key sorts in its natural direction (`score`: highest first,
`waiting`: longest first, `size`: smallest first, ...) and `-` reverses it.

The default `score` adds up weights like "your turn +100", "waiting +5 per day"
(capped), "tiny PR +30" or "small PR +15", "failing CI −40", "draft −80". The
detail pane shows the breakdown; all weights are configurable.

## Keeping track

- **New** (★): someone other than you acted since you last looked. Opening a
  PR (`o`) or Space marks it seen; `N` marks everything shown as seen.
- **Snooze** for a day, 3 days, a week, until there's new activity, or until
  what it waits on merges (Enter picks the usual one). Either key again
  wakes it.
  - `z` moves it down, for "I know it's not my turn": it stays listed (dimmed,
    `↓`) but loses its turn, mention, and waiting points, and doesn't count,
    filter (`turn:me`), or notify as your turn. Enter: until someone else acts.
  - `Z` hides it. Enter: for a day.
- **Mute** (`M`): hide until unmuted.
- **Priority** (`p`): your own call that a PR matters most. It gets `priority`
  points (200) and a red `!` before its title. Every open PR it waits on,
  directly or through others, gets the same points and a red `↑`, so the
  stack beneath it comes up too. A snooze doesn't take the points back. `p`
  again clears it; the `priority` filter shows both kinds.
- Hidden snoozed and muted PRs stay hidden unless the filter mentions `snoozed`
  or `muted`.
- `v` marks rows and `V` marks all; opening, copying, seen, snooze, mute, and
  priority then apply to every marked row.

This, and the dependencies you add, is stored locally in
`$XDG_STATE_HOME/ghpr/state.json`, never on GitHub.

## Notifications

While the UI is open, ghpr shows a desktop notification (`notify-send` on
Linux, Notification Center on macOS) when a refresh brings news: by default,
a PR became your turn (a review request, a reply to your review, a mention,
CI breaking on your PR, ...), one of your PRs left the merge queue, merged
or removed, or what a PR waited on merged. The default view (`for-me`) does
the notifying, and keeps refreshing in the background while you look at
other tabs (quietly: no spinner). It's marked with a 🔔 in the tab bar. `B` moves the notifying to the
active tab, until you quit; it uses that view's own filter and starts afresh.

Each thing is announced once: a turn that flickers, or a PR that drops out
of a search and comes back, doesn't notify again, but a new request or reply
does. Snoozed and muted PRs never notify (moved-down ones still do for
conflicts and the merge queue), nothing is announced for what was
already there when ghpr started, and more than three at once become one
summary. Notifications also flash in the status bar.

With several ghpr windows open for the same profile, only one notifies (it
holds `notify.lock` in the profile's state directory). If it closes, another
takes over within half a minute, starting afresh: what changes during the
handover isn't announced. News arrives with the next refresh of the
notifying view, so within `refresh_interval` (5 minutes by default).

```toml
[notify]
enabled = true                  # false turns them off
view = "for-me"                 # the view that notifies (default: default_view)
events = ["my_turn", "queue", "unblocked"]   # also: team, ready_to_merge, conflict, merged, opened
```

`team`: a review was requested from one of your teams. `ready_to_merge`,
`conflict`, `merged`: about your own PRs. `unblocked`: the last open PR one
of yours (or one that's your turn) waited on merged. `opened`: any PR new to the view.

## Keys

| Key | Action |
|---|---|
| `j`/`k`, arrows, `g`/`G`, Ctrl-d/u, PgUp/PgDn | move |
| `o` / `O` | open in browser / the Files tab |
| `y` / `Y` | copy URL / `owner/repo#123` |
| Enter, Tab | toggle the detail pane |
| `/`, `s`, `S`, `1`–`9` | filter, sort |
| `f` | facets |
| Space, `N`, `M`, `v`, `V` | seen, all seen, mute, mark, mark all |
| `z` / `Z` | snooze: move down / hide |
| `p` | priority (again: clear) |
| `D` | dependencies: what it waits on, what waits on it |
| `B` | notify from this tab (this session) |
| `[`, `]`, Alt-1..9 | switch views |
| `r` | refresh now |
| Esc | clear marks, then the filter |
| `?` | help |
| `q` | quit |

## Scripting

```sh
ghpr list                                   # table of the default view
ghpr list mine --json                       # everything, as JSON
ghpr list -q 'turn:me' --format '{repo}#{number} {title} ({waiting})'
ghpr count -q 'turn:me'                     # a number, for status bars
```

`count` reuses the cache while it's younger than `refresh_interval`, so it's
cheap to run often. `--offline` never contacts GitHub; `--no-cache` always does.

Template fields: `repo`, `number`, `title`, `author`, `url`, `draft`, `ci`,
`review`, `additions`, `deletions`, `files`, `base`, `head`, `labels`,
`created`, `updated`, `turn`, `status`, `merge`, `waiting`, `last`, `mine`, `threads`,
`mentioned`, `score`, `deps`, `blocks`. `--json` includes `depends_on` and
`blocks` when there are any. `{{` and `}}` are literal braces.

## Shell completion

Completes views, filters (keys and values from your cached PRs), and sort keys:

```sh
echo 'source <(COMPLETE=bash ghpr)' >> ~/.bashrc                        # bash
echo 'source <(COMPLETE=zsh ghpr)' >> ~/.zshrc                          # zsh
echo 'COMPLETE=fish ghpr | source' > ~/.config/fish/completions/ghpr.fish  # fish
```

## Configuration

`ghpr config path` shows where the file lives (usually
`~/.config/ghpr/config.toml`); `ghpr config check` validates it and shows the
profile in effect; `ghpr config init` runs the [guided setup](#setup).
Everything is optional:

```toml
default_view = "for-me"
refresh_interval = "5m"
bots = ["some-ci-user"]      # GitHub App bots are detected automatically
columns = ["turn", "status", "repo", "number", "title", "author", "size", "waiting", "last"]
# also available: ci, review, updated, age, score, threads, files, labels

[team_reviews]
teams = ["acme/platform"]    # team review requests to include in for-me
count_as_mine = false        # false: shown as turn "team", below "me"

[team_reviews.repos]         # per repo; the most specific pattern wins
"acme/platform-*" = true     # counts as your turn
"acme/monorepo" = false      # shown as "team"
"acme/legacy" = "ignore"     # team-only requests aren't shown

[score]                      # weights; unset ones keep their defaults
turn_me = 100
turn_team = 60
turn_merge = 40
mentioned = 30
author_after_me = -40        # waiting on the author, and you acted last
waiting_per_day = 5
cap_waiting_days = 10
tiny_pr_bonus = 30           # under tiny_pr_lines review lines (see Sizes)
tiny_pr_lines = 10
small_pr_bonus = 15          # under small_pr_lines, but not tiny
small_pr_lines = 100
ci_failing = -40
draft = -80
conflict = -30
depends = -20                # waits on an open PR
blocks = 15                  # per open PR waiting on this one
priority = 200               # marked a priority with p
priority_blocker = 200       # a priority waits on it, directly or not
label.urgent = 50
repo."acme/core" = 20

[notify]                     # desktop notifications, see Notifications
events = ["my_turn", "queue"]

[views.backend]              # a custom view (becomes a tab)
query = "is:open org:acme label:backend"   # GitHub search syntax
filter = "-draft"                          # optional initial filter
sort = "turn,waiting"                      # optional initial sort
```

On narrow terminals the lowest-priority columns are dropped first; the title
always stays.

## Profiles

Profiles keep separate accounts apart, say work and personal: each has its own
token, settings, cache, and seen/snoozed/muted state, so switching between them
never overwrites the other's. [Setup](#setup) writes them for you; this is what
it writes.

```toml
[profiles.work]
dirs = ["~/work"]              # used when run under these directories
email = "me@work.example"      # or in a repo whose git user.email matches
gh_user = "me-work"            # token from `gh auth token --user me-work`
# token_env = "WORK_TOKEN"     # or from an environment variable
default_view = "mine"          # any setting can be overridden per profile
[profiles.work.team_reviews]
teams = ["acme/robotics"]
[profiles.work.views.robots]
query = "is:open org:acme"

[profiles.personal]
gh_user = "me"
default = true                 # when no other profile applies
```

The first match wins: `--profile NAME` or `GHPR_PROFILE`; then
`git config ghpr.profile` (handy with git's `includeIf`); then `dirs` (the
longest match); then `email`; then the profile with `default = true`. Tables in
a profile merge into the top-level ones (so a profile can add a view); other
values replace them.

Log in to each account with `gh auth login` once; gh keeps them side by side.
`ghpr paths` shows which profile applies where you are, and why.

## Logs

Each run logs to `$XDG_STATE_HOME/ghpr/logs/` (usually
`~/.local/state/ghpr/logs/`), one file per day, a week kept: startup and profile,
every request with its duration, status, retries, and remaining rate limit,
fetch summaries, cache and state writes, UI actions, errors, and panics. Tokens
are never logged. `GHPR_LOG=debug` (or `trace`, or any `tracing` filter like
`ghpr::github=debug`) logs more.

`ghpr paths` prints where the config, cache, state, and logs are.

## Development

```sh
cargo test      # unit tests, including snapshot tests of the UI (insta)
cargo clippy --all-targets
```

`docs/PLAN.md` describes the design and how it evolved.
