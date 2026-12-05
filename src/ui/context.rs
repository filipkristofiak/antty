//! `:scope` / `:checkout` picker: checkouts → observed refs → recorded intervals, from evidence.

use std::collections::{HashMap, HashSet};

use crossterm::event::KeyCode;
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, List, ListItem, ListState};

use antty::context::{ContextId, EventContext, HeadState};
use antty::model::Model;
use antty::projection::ActivityScope;
use antty::tui::{HIGHLIGHT_FG, SELECTED_BG};

use super::AppRef;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PickerPurpose {
    /// Choose the activity scope (also sets the target checkout for checkout entries).
    Scope,
    /// Choose only the target checkout for `:scope ref`, `:tree` and later operations.
    Checkout,
}

pub struct ContextPicker {
    pub purpose: PickerPurpose,
    pub selected: usize,
    /// Open checkout groups (by root) and ref groups (by root and label).
    pub expanded: HashSet<(usize, Option<String>)>,
    /// Visible events per recorded context, snapshotted when the picker opened.
    pub counts: HashMap<EventContext, usize>,
}

impl ContextPicker {
    /// A picker with the target checkout open, the applied interval's groups open, and the cursor
    /// on the applied entry.
    pub fn open(model: &Model, purpose: PickerPurpose, scope: &ActivityScope, target: usize) -> Self {
        Self::open_focused(model, purpose, scope, target, None)
    }

    /// Highlight a recorded entry without applying it, opening the groups needed to show it.
    /// If it is not available in this picker, highlight the applied entry instead.
    pub fn open_focused(
        model: &Model,
        purpose: PickerPurpose,
        scope: &ActivityScope,
        target: usize,
        focus: Option<&ContextEntry>,
    ) -> Self {
        let mut expanded = HashSet::new();
        expanded.insert((target, None));
        if let ActivityScope::ObservedRef { checkout, .. } = scope
            && let Some(root) = model.checkout_root(checkout)
        {
            expanded.insert((root, None));
        }
        if let ActivityScope::Context(id) = scope
            && let Some(c) = model.context_history.contexts.get(id)
            && let Some(root) = model.checkout_root(&c.checkout)
        {
            expanded.insert((root, None));
            expanded.insert((root, Some(ref_label(&c.head).unwrap_or_default())));
        }
        if purpose == PickerPurpose::Scope {
            match focus {
                Some(ContextEntry::Checkout(root) | ContextEntry::Ref { root, .. }) => {
                    expanded.insert((*root, None));
                }
                Some(ContextEntry::Interval { root, id }) => {
                    if let Some(context) = model.context_history.contexts.get(id)
                        && model.checkout_root(&context.checkout) == Some(*root)
                    {
                        expanded.insert((*root, None));
                        expanded.insert((*root, Some(ref_label(&context.head).unwrap_or_default())));
                    }
                }
                _ => {}
            }
        }
        let mut picker =
            ContextPicker { purpose, selected: 0, expanded, counts: antty::projection::context_counts(model) };
        let rows = rows(model, &picker, scope);
        picker.selected = focus
            .and_then(|entry| rows.iter().position(|row| row.entry == *entry))
            .or_else(|| rows.iter().position(|row| is_applied(model, purpose, &row.entry, scope, target)))
            .unwrap_or(0);
        picker
    }

    pub fn key(&mut self, key: KeyCode, rows: &[PickerRow]) -> Option<ContextEntry> {
        let last = rows.len().saturating_sub(1);
        let selected = self.selected.min(last);
        match key {
            KeyCode::Char('j') | KeyCode::Down => self.selected = (selected + 1).min(last),
            KeyCode::Char('k') | KeyCode::Up => self.selected = selected.saturating_sub(1),
            KeyCode::Char('g') | KeyCode::Home => self.selected = 0,
            KeyCode::Char('G') | KeyCode::End => self.selected = last,
            KeyCode::Char(' ') => {
                if let Some(group) = rows.get(selected).and_then(|row| row.group.as_ref())
                    && !self.expanded.remove(group)
                {
                    self.expanded.insert(group.clone());
                }
            }
            KeyCode::Enter => return rows.get(selected).map(|row| row.entry.clone()),
            _ => {}
        }
        None
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ContextEntry {
    All,
    Checkout(usize),
    /// `None`: detached or non-Git intervals, which have no ref to scope by.
    Ref {
        root: usize,
        full_ref: Option<String>,
    },
    Interval {
        root: usize,
        id: ContextId,
    },
    Outside,
    Unknown,
}

pub struct PickerRow {
    pub depth: usize,
    pub entry: ContextEntry,
    pub label: String,
    pub count: Option<usize>,
    pub group: Option<(usize, Option<String>)>,
}

fn ref_label(head: &HeadState) -> Option<String> {
    match head {
        HeadState::Symbolic { full_ref, .. } => Some(full_ref.clone()),
        HeadState::Detached(_) | HeadState::NonGit => None,
    }
}

fn hm(t: antty::model::Ts) -> String {
    t.with_timezone(&chrono::Local).format("%m-%d %H:%M").to_string()
}

/// The rows the picker shows for the current expansion; render and keys share this.
pub fn rows(model: &Model, picker: &ContextPicker, current: &ActivityScope) -> Vec<PickerRow> {
    let count = |id: &ContextId| picker.counts.get(&EventContext::Observed(*id)).copied().unwrap_or(0);
    let mut rows = Vec::new();
    if picker.purpose == PickerPurpose::Scope {
        let total = picker.counts.values().sum();
        rows.push(PickerRow {
            depth: 0,
            entry: ContextEntry::All,
            label: "All activity".into(),
            count: Some(total),
            group: None,
        });
    }
    for (root, checkout) in model.roots.iter().enumerate() {
        let mut contexts: Vec<_> = model
            .context_history
            .contexts
            .values()
            .filter(|c| model.checkout_root(&c.checkout) == Some(root))
            .collect();
        contexts.sort_by_key(|c| (c.first_observed, c.id));
        let group = (root, None);
        let open = picker.purpose == PickerPurpose::Scope && picker.expanded.contains(&group);
        let total = contexts.iter().map(|c| count(&c.id)).sum();
        let label = if contexts.is_empty() {
            format!("{} (no recorded contexts)", checkout.label)
        } else {
            checkout.label.clone()
        };
        let expandable = picker.purpose == PickerPurpose::Scope && !contexts.is_empty();
        rows.push(PickerRow {
            depth: 0,
            entry: ContextEntry::Checkout(root),
            label: format!(
                "{}{label}",
                if !expandable {
                    "  "
                } else if open {
                    "▾ "
                } else {
                    "▸ "
                }
            ),
            count: (picker.purpose == PickerPurpose::Scope).then_some(total),
            group: expandable.then_some(group),
        });
        if !open {
            continue;
        }
        let mut refs: Vec<Option<String>> = Vec::new();
        for c in &contexts {
            let label = ref_label(&c.head);
            if !refs.contains(&label) {
                refs.push(label);
            }
        }
        for full_ref in refs {
            let members: Vec<_> = contexts.iter().filter(|c| ref_label(&c.head) == full_ref).collect();
            let group = (root, Some(full_ref.clone().unwrap_or_default()));
            let open = picker.expanded.contains(&group);
            rows.push(PickerRow {
                depth: 1,
                entry: ContextEntry::Ref { root, full_ref: full_ref.clone() },
                label: format!(
                    "{}{}",
                    if open { "▾ " } else { "▸ " },
                    full_ref.as_deref().map_or_else(|| "detached or non-Git HEAD".into(), super::history::display_ref)
                ),
                count: Some(members.iter().map(|c| count(&c.id)).sum()),
                group: Some(group),
            });
            if open {
                for c in members {
                    rows.push(PickerRow {
                        depth: 2,
                        entry: ContextEntry::Interval { root, id: c.id },
                        label: format!("  {} – {}  #{}", hm(c.first_observed), hm(c.last_observed), c.id.sequence),
                        count: Some(count(&c.id)),
                        group: None,
                    });
                }
            }
        }
    }
    if picker.purpose == PickerPurpose::Scope {
        if !matches!(current, ActivityScope::All | ActivityScope::Unknown) {
            let base = match current {
                ActivityScope::Outside(base) => base,
                scope => scope,
            };
            let outside = model
                .context_history
                .contexts
                .keys()
                .filter(|id| !base.admits(model, EventContext::Observed(**id)))
                .map(count)
                .sum();
            rows.push(PickerRow {
                depth: 0,
                entry: ContextEntry::Outside,
                label: "Outside selection".into(),
                count: Some(outside),
                group: None,
            });
        }
        let unknown = picker.counts.get(&EventContext::Unknown).copied().unwrap_or(0)
            + picker.counts.get(&EventContext::Uncertain).copied().unwrap_or(0);
        rows.push(PickerRow {
            depth: 0,
            entry: ContextEntry::Unknown,
            label: "Unknown / uncertain".into(),
            count: Some(unknown),
            group: None,
        });
    }
    rows
}

/// Whether `entry` is what the picker would leave unchanged: the applied scope, or the current
/// target checkout when choosing a checkout.
pub fn is_applied(
    model: &Model,
    purpose: PickerPurpose,
    entry: &ContextEntry,
    scope: &ActivityScope,
    target: usize,
) -> bool {
    match (purpose, entry, scope) {
        (PickerPurpose::Checkout, ContextEntry::Checkout(root), _) => *root == target,
        (PickerPurpose::Checkout, ..) => false,
        (_, ContextEntry::All, ActivityScope::All) => true,
        (_, ContextEntry::Checkout(root), ActivityScope::Checkout(id)) => model.checkout_root(id) == Some(*root),
        (_, ContextEntry::Ref { root, full_ref: Some(r) }, ActivityScope::ObservedRef { checkout, full_ref }) => {
            r == full_ref && model.checkout_root(checkout) == Some(*root)
        }
        (_, ContextEntry::Interval { id, .. }, ActivityScope::Context(applied)) => id == applied,
        (_, ContextEntry::Outside, ActivityScope::Outside(_)) => true,
        (_, ContextEntry::Unknown, ActivityScope::Unknown) => true,
        _ => false,
    }
}

/// The first footer that fits `width`, dropping optional text before the essential keys.
fn footer(purpose: PickerPurpose, width: u16) -> &'static str {
    let options: &[&'static str] = match purpose {
        PickerPurpose::Scope => &[
            " Enter apply · Space expand · q cancel · :scope all reset ",
            " Enter apply · Space expand · q cancel ",
            " ⏎ apply · ␣ expand · q cancel ",
        ],
        PickerPurpose::Checkout => &[" Enter choose · q cancel ", " ⏎ choose · q cancel "],
    };
    let room = usize::from(width.saturating_sub(2));
    options.iter().copied().find(|hint| hint.chars().count() <= room).unwrap_or(options[options.len() - 1])
}

/// A row's indented label; a branch row draws its name in the branch's lane colour.
pub(crate) fn label_spans(app: &AppRef, row: &PickerRow) -> Vec<Span<'static>> {
    let indent = Span::raw("  ".repeat(row.depth));
    let hue = match &row.entry {
        ContextEntry::Ref { root, full_ref: Some(full_ref) } => super::gantt_pane::ref_color(app, *root, full_ref),
        _ => None,
    };
    // Ref labels start with a two-column `▸ `/`▾ ` expander; the name follows it.
    match hue.zip(row.label.char_indices().nth(2)) {
        Some((hue, (split, _))) => vec![
            indent,
            Span::raw(row.label[..split].to_owned()),
            Span::styled(row.label[split..].to_owned(), Style::default().fg(hue)),
        ],
        None => vec![indent, Span::raw(row.label.clone())],
    }
}

pub fn render(f: &mut Frame, area: Rect, app: &AppRef) {
    let Some(picker) = &app.ui.context_picker else { return };
    let rows = rows(app.model, picker, &app.spec.activity);
    let title = match picker.purpose {
        PickerPurpose::Scope => " Activity scope ",
        PickerPurpose::Checkout => " Target checkout ",
    };
    let marker = match picker.purpose {
        PickerPurpose::Scope => " · applied",
        PickerPurpose::Checkout => " · current target",
    };
    let block = Block::default().borders(Borders::ALL).title(title).title_bottom(footer(picker.purpose, area.width));
    let inner = block.inner(area);
    f.render_widget(Clear, area);
    f.render_widget(block, area);
    let width = usize::from(inner.width);
    let items: Vec<ListItem> = rows
        .iter()
        .map(|row| {
            let applied = is_applied(app.model, picker.purpose, &row.entry, &app.spec.activity, app.target);
            let mut spans = label_spans(app, row);
            if applied {
                spans.push(Span::raw(marker));
            }
            let used: usize = spans.iter().map(|span| span.content.chars().count()).sum();
            let count = row.count.map_or(String::new(), |n| format!("{n} {}", if n == 1 { "event" } else { "events" }));
            let pad = width.saturating_sub(used + count.chars().count()).max(1);
            spans.push(Span::raw(format!("{}{count}", " ".repeat(pad))));
            let line = Line::from(spans);
            ListItem::new(if applied { line.style(Style::default().add_modifier(Modifier::BOLD)) } else { line })
        })
        .collect();
    let mut state = ListState::default();
    state.select((!rows.is_empty()).then(|| picker.selected.min(rows.len() - 1)));
    let list = List::new(items)
        .highlight_style(Style::default().bg(SELECTED_BG).fg(HIGHLIGHT_FG).add_modifier(Modifier::BOLD));
    f.render_stateful_widget(list, inner, &mut state);
}
