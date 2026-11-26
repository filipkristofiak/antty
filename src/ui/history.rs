//! Historical mode: the state behind `:history`, its two-line strip and the checkout-context lane.

use std::sync::Arc;

use antty::context::{CheckoutId, EventContext, HeadState, Oid};
use antty::git::TreeEntry;
use antty::history::{BaseCoverage, HistoricalProjection, HistoricalSpec, OverlayCoverage};
use antty::model::{Model, Ts};
use antty::projection::TreeSource;
use antty::tree::NodeKey;
use ratatui::style::Color;

use super::AppRef;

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

pub struct HistoryState {
    /// The projection on screen; it may trail the requested instant while a tree loads.
    pub shown: Option<HistoricalProjection>,
    pub base: Base,
    /// The outstanding tree request: only its reply may change `base`.
    pub pending: Option<(u64, CheckoutId, Oid)>,
    /// Recently loaded committed trees (or their failures) by (checkout, commit), so scrubbing
    /// reuses them and a missing object is not requested again on every step.
    pub trees: Vec<((CheckoutId, Oid), Result<Arc<Vec<TreeEntry>>, String>)>,
    pub saved: Saved,
    /// The selection a still-loading shape could not place, and the row it fell back to; once
    /// the requested tree arrives it is restored, unless the user moved off the fallback.
    pub want: Option<(NodeKey, Option<antty::tree::Row>)>,
}

impl HistoryState {
    /// The shown projection is the requested one (a tree may still be loading for a newer
    /// instant or another checkout).
    pub fn current(&self, spec: &HistoricalSpec) -> bool {
        self.shown.as_ref().is_some_and(|p| p.at == spec.at && p.checkout == spec.checkout) && !matches!(self.base, Base::Pending)
    }
}

pub fn hms(t: Ts) -> String {
    t.with_timezone(&chrono::Local).format("%H:%M:%S").to_string()
}

pub fn stamp(t: Ts) -> String {
    t.with_timezone(&chrono::Local).format("%Y-%m-%d %H:%M:%S %:z").to_string()
}

fn head_text(model: &Model, context: EventContext) -> String {
    match context {
        EventContext::Observed(id) => match model.context_history.contexts.get(&id).map(|c| &c.head) {
            Some(HeadState::Symbolic { full_ref, commit: Some(c) }) => {
                format!("observed {} · HEAD {}", full_ref.strip_prefix("refs/heads/").unwrap_or(full_ref), &c.as_str()[..7])
            }
            Some(HeadState::Symbolic { full_ref, commit: None }) => format!("observed {full_ref} · unborn HEAD"),
            Some(HeadState::Detached(c)) => format!("observed detached HEAD {}", &c.as_str()[..7]),
            Some(HeadState::NonGit) => "not a Git checkout".into(),
            None => "context unavailable".into(),
        },
        EventContext::Uncertain => "context uncertain (checkout changing)".into(),
        EventContext::Unknown => "no recorded context".into(),
    }
}

/// The two strip lines shown while history is active.
pub fn strip_lines(app: &AppRef) -> Option<[String; 2]> {
    let (spec, state) = (app.spec.history.as_ref()?, app.history?);
    let label = app.model.checkout_root(&spec.checkout).map_or("checkout", |i| app.model.roots[i].label.as_str());
    let context = app.model.checkout_root(&spec.checkout)
        .map_or(EventContext::Unknown, |root| app.model.resolve_context(root, spec.at, spec.at, antty::context::TimeEvidence::Recorded));
    let first = format!("{label} @ {} · read-only · {}", stamp(spec.at), head_text(app.model, context));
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
    Some([first, second])
}

/// A recorded interval, transition or gap: when, a short list label, and its full description.
pub struct CoverageItem {
    pub start: Ts,
    pub end: Ts,
    /// A recorded interval rather than a transition or gap.
    pub observed: bool,
    pub short: String,
    pub long: String,
    pub transition: Option<usize>,
}

/// Recorded intervals, transitions and gaps of the historical checkout, oldest first.
pub fn coverage(model: &Model, checkout: &CheckoutId) -> Vec<CoverageItem> {
    let here = |c: &CheckoutId| model.checkout_root(c) == model.checkout_root(checkout);
    let mut items: Vec<CoverageItem> = model.context_history.contexts.values().filter(|c| here(&c.checkout))
        .map(|c| {
            let head = head_text(model, EventContext::Observed(c.id));
            CoverageItem {
                start: c.first_observed,
                end: c.last_observed,
                observed: true,
                short: head.strip_prefix("observed ").unwrap_or(&head).to_owned(),
                long: format!("{head} · observed {}–{}", hms(c.first_observed), hms(c.last_observed)),
                transition: None,
            }
        })
        .collect();
    items.extend(model.context_history.transitions.iter().enumerate().filter(|(_, t)| here(&t.checkout) && t.earliest < t.latest)
        .map(|(index, t)| CoverageItem {
            start: t.earliest,
            end: t.latest,
            observed: false,
            short: "checkout changing".into(),
            long: format!("checkout changing · switch happened between {} and {} (bounds, not an exact time)",
                hms(t.earliest), hms(t.latest)),
            transition: Some(index),
        }));
    items.extend(model.context_history.gaps.iter().filter(|g| here(&g.checkout))
        .map(|g| CoverageItem {
            start: g.start,
            end: g.end.unwrap_or(g.start),
            observed: false,
            short: "coverage gap".into(),
            long: format!("coverage gap from {} · {}", hms(g.start), g.reason),
            transition: None,
        }));
    items.sort_by_key(|i| (i.start, i.end));
    items
}

/// One context-lane cell: observed intervals as `━` (one hue per interval), transitions and
/// gaps as `░`, nothing where no observation was recorded. Monochrome keeps the glyphs.
pub fn lane_glyph(app: &AppRef, bs: Ts, be: Ts) -> (char, Option<Color>) {
    let Some(spec) = app.spec.history.as_ref() else { return (' ', None) };
    let history = &app.model.context_history;
    let here = |c: &CheckoutId| app.model.checkout_root(c) == app.model.checkout_root(&spec.checkout);
    if history.transitions.iter().any(|t| here(&t.checkout) && t.earliest < be && t.latest > bs)
        || history.gaps.iter().any(|g| here(&g.checkout) && g.start < be && g.end.is_none_or(|e| e > bs))
    {
        return ('░', Some(Color::DarkGray));
    }
    history.contexts.values()
        .find(|c| here(&c.checkout) && c.first_observed < be && c.last_observed >= bs)
        .map_or((' ', None), |c| ('━', Some(super::palette_color(c.id.sequence as usize))))
}
