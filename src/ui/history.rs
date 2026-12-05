//! Historical mode: the state behind `:history`, its two-line strip and the checkout-context lane.

use std::borrow::Cow;
use std::sync::Arc;

use antty::branches::{branch_switch, local_branch};
use antty::context::{CheckoutId, ContextId, EventContext, HeadState, Oid};
use antty::git::TreeEntry;
use antty::history::{BaseCoverage, HistoricalProjection, HistoricalSpec, OverlayCoverage};
use antty::model::{Model, Ts};
use antty::projection::TreeSource;
use antty::timeline::Column;
use antty::tree::NodeKey;
use ratatui::style::Color;

use super::AppRef;
use super::compare::safe;

/// The committed tree for the requested instant.
#[derive(Debug, Clone)]
pub enum Base {
    Pending,
    Ready(Arc<Vec<TreeEntry>>),
    /// A verified unborn HEAD: exactly empty.
    Empty,
    Unavailable(String),
}

/// What `:history off` restores.
pub struct Saved {
    pub source: TreeSource,
    pub pinned: Option<Arc<Vec<TreeEntry>>>,
    pub collapse: bool,
    pub selection: Option<NodeKey>,
}

/// A committed tree, or why it could not be loaded.
pub type TreeLoad = Result<Arc<Vec<TreeEntry>>, String>;

pub struct HistoryState {
    /// The projection on screen; it may trail the requested instant while a tree loads.
    pub shown: Option<HistoricalProjection>,
    pub base: Base,
    /// The outstanding tree request: only its reply may change `base`.
    pub pending: Option<(u64, CheckoutId, Oid)>,
    /// Recently loaded committed trees (or their failures) by (checkout, commit), so scrubbing
    /// reuses them and a missing object is not requested again on every step.
    pub trees: Vec<((CheckoutId, Oid), TreeLoad)>,
    pub saved: Saved,
    /// The selection a still-loading shape could not place, and the row it fell back to; once
    /// the requested tree arrives it is restored, unless the user moved off the fallback.
    pub want: Option<(NodeKey, Option<antty::tree::Row>)>,
}

impl HistoryState {
    /// The shown projection is the requested one (a tree may still be loading for a newer
    /// instant or another checkout).
    pub fn current(&self, spec: &HistoricalSpec) -> bool {
        self.shown.as_ref().is_some_and(|p| p.at == spec.at && p.checkout == spec.checkout)
            && !matches!(self.base, Base::Pending)
    }
}

pub fn hms(t: Ts) -> String {
    t.with_timezone(&chrono::Local).format("%H:%M:%S").to_string()
}

pub fn stamp(t: Ts) -> String {
    t.with_timezone(&chrono::Local).format("%Y-%m-%d %H:%M:%S %:z").to_string()
}

pub(super) fn head_suffix(commit: Option<&Oid>) -> Cow<'static, str> {
    match commit {
        Some(c) => Cow::Owned(format!(" · HEAD {}", &c.as_str()[..7])),
        None => Cow::Borrowed(" · unborn HEAD"),
    }
}

fn head_text(model: &Model, context: EventContext) -> String {
    match context {
        EventContext::Observed(id) => match model.context_history.contexts.get(&id).map(|c| &c.head) {
            Some(HeadState::Symbolic { full_ref, commit }) => {
                format!("observed {}{}", display_ref(full_ref), head_suffix(commit.as_ref()))
            }
            Some(HeadState::Detached(c)) => format!("observed detached HEAD {}", &c.as_str()[..7]),
            Some(HeadState::NonGit) => "not a Git checkout".into(),
            None => "context unavailable".into(),
        },
        EventContext::Uncertain => "context uncertain (checkout changing)".into(),
        EventContext::Unknown => "no recorded context".into(),
    }
}

pub(super) fn display_ref(full_ref: &str) -> String {
    safe(full_ref.strip_prefix("refs/heads/").filter(|short| !short.is_empty()).unwrap_or(full_ref))
}

pub(super) fn interval(start: Ts, end: Ts) -> String {
    let (a, b) = (start.with_timezone(&chrono::Local), end.with_timezone(&chrono::Local));
    if a.date_naive() == b.date_naive() {
        format!("{}–{}", a.format("%H:%M:%S"), b.format("%H:%M:%S"))
    } else {
        format!("{}–{}", a.format("%Y-%m-%d %H:%M:%S"), b.format("%Y-%m-%d %H:%M:%S"))
    }
}

pub struct HistoryStrip {
    pub pill: [String; 3],
    pub second: String,
}

/// The two strip lines shown while history is active.
pub fn strip_lines(app: &AppRef) -> Option<HistoryStrip> {
    let (spec, state) = (app.spec.history.as_ref()?, app.history?);
    let label = app.model.checkout_root(&spec.checkout).map_or("checkout", |i| app.model.roots[i].label.as_str());
    let context = app.model.checkout_root(&spec.checkout).map_or(EventContext::Unknown, |root| {
        app.model.resolve_context(root, spec.at, spec.at, antty::context::TimeEvidence::Recorded)
    });
    let time = hms(spec.at);
    let full = format!("{label} @ {} · read-only · {}", stamp(spec.at), head_text(app.model, context));
    // Drop the date and ref name before the HEAD cue; keep read-only and coverage in every tier.
    let (short_head, cue) = match context {
        EventContext::Observed(id) => match app.model.context_history.contexts.get(&id).map(|c| &c.head) {
            Some(HeadState::Symbolic { commit, .. }) => (head_suffix(commit.as_ref()), ""),
            Some(HeadState::Detached(c)) => (head_suffix(Some(c)), ""),
            Some(HeadState::NonGit) => (Cow::Borrowed(" · not a Git checkout"), " · not Git"),
            None => (Cow::Borrowed(" · context unavailable"), " · no context"),
        },
        EventContext::Uncertain => (Cow::Borrowed(" · checkout changing"), " · uncertain"),
        EventContext::Unknown => (Cow::Borrowed(" · no recorded context"), " · no context"),
    };
    let short = format!("{label} @ {time} · read-only{short_head}");
    // The compact form names the checkout only when it is not the target one.
    let compact = if app.model.checkout_root(&spec.checkout) != Some(app.target) {
        format!("{label} @ {time} · read-only{cue}")
    } else {
        format!("{time} · read-only{cue}")
    };
    let pill = [full, short, compact];
    let second = match (&state.base, &state.shown) {
        (Base::Pending, Some(shown)) if shown.at != spec.at => {
            format!(":history off · Loading tree at {}; showing {}", hms(spec.at), hms(shown.at))
        }
        (Base::Pending, _) => format!(":history off · Loading tree at {}", hms(spec.at)),
        (_, Some(shown)) => {
            let committed = match shown.committed {
                BaseCoverage::Exact => "Committed tree exact",
                BaseCoverage::Unavailable => "Committed tree unavailable",
            };
            let overlay = match shown.overlay {
                OverlayCoverage::Partial => "Uncommitted overlay partial",
                OverlayCoverage::Unknown => "Uncommitted overlay unknown",
            };
            // Both coverage labels come first so a narrow terminal keeps them; the reason follows.
            let why = match (&state.base, shown.committed) {
                (Base::Unavailable(why), BaseCoverage::Unavailable) if !why.is_empty() => format!(" · {why}"),
                _ => String::new(),
            };
            format!(":history off · {committed} | {overlay}{why} · linear in history")
        }
        (_, None) => ":history off · Committed tree unavailable | Uncommitted overlay unknown".into(),
    };
    Some(HistoryStrip { pill, second })
}

/// A recorded interval, transition or gap: when, a short list label, and its full description.
pub struct CoverageItem {
    pub start: Ts,
    pub end: Ts,
    /// The context for a recorded interval; absent for a transition or gap.
    pub observed_context: Option<ContextId>,
    pub short: String,
    pub long: String,
    pub transition: Option<usize>,
}

/// Recorded intervals, transitions and gaps of the historical checkout, oldest first.
pub fn coverage(model: &Model, checkout: &CheckoutId) -> Vec<CoverageItem> {
    let root = model.checkout_root(checkout);
    let here = |c: &CheckoutId| root.is_some() && model.checkout_root(c) == root;
    let mut items: Vec<CoverageItem> = model
        .context_history
        .contexts
        .values()
        .filter(|c| here(&c.checkout))
        .map(|c| {
            let head = head_text(model, EventContext::Observed(c.id));
            CoverageItem {
                start: c.first_observed,
                end: c.last_observed,
                observed_context: Some(c.id),
                short: head.strip_prefix("observed ").unwrap_or(&head).to_owned(),
                long: format!("{head} · observed {}–{}", hms(c.first_observed), hms(c.last_observed)),
                transition: None,
            }
        })
        .collect();
    items.extend(
        model
            .context_history
            .transitions
            .iter()
            .enumerate()
            .filter(|(_, t)| here(&t.checkout) && t.earliest < t.latest)
            .map(|(index, t)| CoverageItem {
                start: t.earliest,
                end: t.latest,
                observed_context: None,
                short: "checkout changing".into(),
                long: if branch_switch(model, t).is_some() {
                    let (a, b) = if t.earliest.with_timezone(&chrono::Local).date_naive()
                        == t.latest.with_timezone(&chrono::Local).date_naive()
                    {
                        (hms(t.earliest), hms(t.latest))
                    } else {
                        (stamp(t.earliest), stamp(t.latest))
                    };
                    format!("checkout changing · switch happened between {a} and {b} (bounds, not an exact time)")
                } else {
                    format!(
                        "checkout-state transition · {} (bounds, not an exact time)",
                        interval(t.earliest, t.latest)
                    )
                },
                transition: Some(index),
            }),
    );
    items.extend(model.context_history.gaps.iter().filter(|g| here(&g.checkout)).map(|g| CoverageItem {
        start: g.start,
        end: g.end.unwrap_or(g.start),
        observed_context: None,
        short: "coverage gap".into(),
        long: format!("coverage gap from {} · {}", hms(g.start), g.reason),
        transition: None,
    }));
    items.sort_by_key(|i| (i.start, i.end));
    items
}

/// Project intervals onto the time columns once. Observed keys are compared by
/// raw name, not hue; gap and transition overlays have explicit precedence.
pub(super) fn lane_cells(app: &AppRef, checkout: &CheckoutId, columns: &[Column]) -> Vec<(char, Option<Color>)> {
    let mut marks = vec![(' ', None); columns.len()];
    let Some(root) = app.model.checkout_root(checkout) else { return marks };
    let history = &app.model.context_history;
    let here = |c: &CheckoutId| app.model.checkout_root(c) == Some(root);
    let times: Vec<_> = columns
        .iter()
        .enumerate()
        .filter_map(|(col, column)| match *column {
            Column::Time { start, end } => Some((col, start, end)),
            _ => None,
        })
        .collect();
    let hits = |first, last: Option<Ts>, inclusive| {
        let from = times.partition_point(|&(_, _, end)| end <= first);
        let to = times
            .partition_point(|&(_, start, _)| last.is_none_or(|last| start < last || (inclusive && start == last)));
        times[from..from.max(to)].iter().map(|&(col, _, _)| col)
    };
    let root_key = (app.ui.files_view == antty::tree::FilesView::Separate).then_some(root);
    let mut keys = vec![None; columns.len()];
    for c in history.contexts.values().filter(|c| here(&c.checkout) && c.first_observed <= c.last_observed) {
        let name = local_branch(c);
        let hue = name.map(|name| super::gantt_pane::branch_color(app, name, root_key));
        for col in hits(c.first_observed, Some(c.last_observed), true) {
            if marks[col].0 == ' ' {
                keys[col] = name;
                marks[col] = ('━', hue.or(Some(Color::DarkGray)));
            } else if keys[col] != name {
                marks[col] = ('≋', Some(Color::DarkGray));
            }
        }
    }
    for t in history.transitions.iter().filter(|t| here(&t.checkout) && t.earliest < t.latest) {
        if !antty::branches::valid_transition(app.model, t) {
            continue;
        }
        for col in hits(t.earliest, Some(t.latest), false) {
            marks[col] = ('░', Some(Color::DarkGray));
        }
    }
    for g in history.gaps.iter().filter(|g| here(&g.checkout) && g.end.is_none_or(|end| g.start < end)) {
        for col in hits(g.start, g.end, false) {
            marks[col] = ('▒', Some(Color::DarkGray));
        }
    }
    marks
}
