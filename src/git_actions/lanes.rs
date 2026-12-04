use std::collections::HashMap;
use std::fmt::Write;

use antty::context::Oid;
use antty::git::{ActionCommit, ActionRangePage};

#[derive(Default)]
pub(super) struct Range {
    pub rows: Vec<CommitRow>,
    pub summaries: Vec<ActionCommit>,
    pub common_bases: Vec<Oid>,
    pub next_skip: Option<usize>,
    pending: Vec<Oid>,
}

impl Range {
    pub fn append(&mut self, page: &ActionRangePage) {
        if self.summaries.is_empty() {
            self.summaries.clone_from(&page.summaries);
            self.common_bases.clone_from(&page.common_bases);
        }
        self.rows.reserve(page.commits.len());
        for commit in &page.commits {
            let node = self.pending.iter().position(|oid| *oid == commit.oid).unwrap_or(self.pending.len());
            let incoming = self.pending.len().max(node + 1);
            // A shallow commit's header can name parents Git did not walk.
            let parents = if commit.shallow { &[][..] } else { commit.parents.as_slice() };
            let wires = match parents {
                [] if node + 1 == incoming => {
                    if node < self.pending.len() {
                        self.pending.pop();
                    }
                    Vec::new()
                }
                [parent] if !self.pending.contains(parent) => {
                    if node == self.pending.len() {
                        self.pending.push(parent.clone());
                    } else {
                        self.pending[node] = parent.clone();
                    }
                    Vec::new()
                }
                _ => self.rewire(node, parents),
            };
            self.rows.push(CommitRow { commit: commit.clone(), incoming, outgoing: self.pending.len(), node, wires });
        }
        self.next_skip = page.next_skip;
    }

    fn rewire(&mut self, node: usize, parents: &[Oid]) -> Vec<Wire> {
        let (left, tail) = self.pending.split_at(node);
        let right = tail.get(1..).unwrap_or_default();
        let mut next = Vec::with_capacity(left.len() + parents.len() + right.len());
        let mut positions = HashMap::with_capacity(next.capacity());
        let steps = left
            .iter()
            .enumerate()
            .chain(parents.iter().map(|oid| (node, oid)))
            .chain(right.iter().enumerate().map(|(i, oid)| (node + 1 + i, oid)));
        let wires = steps
            .map(|(from, oid)| {
                // Substitute parents in header order and keep the first slot for each OID.
                let to = *positions.entry(oid).or_insert_with(|| {
                    let slot = next.len();
                    next.push(oid.clone());
                    slot
                });
                Wire { from, to }
            })
            .collect();
        self.pending = next;
        wires
    }

    pub fn cut(&self) -> Option<String> {
        if self.next_skip.is_some() {
            Some("Page boundary · more commits".into())
        } else if !self.common_bases.is_empty() {
            Some("Shared history excluded".into())
        } else {
            None
        }
    }
}

pub(super) struct CommitRow {
    pub commit: ActionCommit,
    incoming: usize,
    outgoing: usize,
    node: usize,
    wires: Vec<Wire>,
}

impl CommitRow {
    pub fn rail(&self, max_lanes: usize) -> String {
        let shown = self.incoming.min(max_lanes);
        let mut rail = String::with_capacity(shown * 4);
        for i in 0..shown {
            if i != 0 {
                rail.push(' ');
            }
            rail.push(if i == self.node { '●' } else { '│' });
        }
        if shown < self.incoming {
            if shown != 0 {
                rail.push(' ');
            }
            if self.node >= shown {
                rail.push_str("● ");
            }
            let _ = write!(rail, "+{} lanes", self.incoming - shown);
        }
        rail
    }

    pub fn has_connector(&self, max_lanes: usize) -> bool {
        self.commit.shallow || self.wires.iter().any(|wire| wire.from.min(wire.to) < max_lanes)
    }

    pub fn connector(&self, max_lanes: usize) -> Option<String> {
        if !self.has_connector(max_lanes) {
            return None;
        }
        let width = self.incoming.max(self.outgoing);
        let shown = width.min(max_lanes);
        let columns = (shown * 2).saturating_sub(usize::from(shown == width));
        let mut cells = vec![Cell::default(); columns];
        for &wire in &self.wires {
            let (start, end) = (2 * wire.from, 2 * wire.to);
            let (left, right) = (start.min(end), start.max(end));
            if left >= columns {
                continue;
            }
            for (i, cell) in cells[left..=right.min(columns - 1)].iter_mut().enumerate() {
                let x = left + i;
                let arms = (if x == start { UP } else { 0 })
                    | (if x == end { DOWN } else { 0 })
                    | (if x > left { LEFT } else { 0 })
                    | (if x < right { RIGHT } else { 0 });
                cell.add(wire, arms);
            }
        }
        if self.commit.shallow && self.node < shown {
            let cell = &mut cells[2 * self.node];
            cell.crossing |= cell.arms != 0;
            cell.arms |= UP;
        }
        let mut line = String::new();
        if let Some(last) = cells.iter().rposition(|cell| cell.arms != 0) {
            line.extend(cells[..=last].iter().map(Cell::glyph));
        }
        if self.commit.shallow {
            if !line.is_empty() {
                line.push_str(" · ");
            }
            line.push_str("Shallow boundary");
        }
        (!line.is_empty()).then_some(line)
    }
}

#[derive(Clone, Copy)]
struct Wire {
    from: usize,
    to: usize,
}

const UP: u8 = 8;
const DOWN: u8 = 4;
const LEFT: u8 = 2;
const RIGHT: u8 = 1;

#[derive(Clone, Copy, Default)]
struct Cell {
    arms: u8,
    first: Option<Wire>,
    crossing: bool,
}

impl Cell {
    fn add(&mut self, wire: Wire, arms: u8) {
        let first = self.first.get_or_insert(wire);
        // Independent edges may cross on the transition line but must not look merged.
        self.crossing |= first.from != wire.from && first.to != wire.to;
        self.arms |= arms;
    }

    fn glyph(&self) -> char {
        const JOINS: [char; 16] = [' ', '╶', '╴', '─', '╷', '╭', '╮', '┬', '╵', '╰', '╯', '┴', '│', '├', '┤', '┼'];
        if self.crossing { '╳' } else { JOINS[usize::from(self.arms)] }
    }
}

#[cfg(test)]
mod tests {
    use antty::git::ActionSide;

    use super::*;

    fn oid(n: usize) -> Oid {
        Oid::parse(&format!("{n:040x}")).unwrap()
    }

    fn commit(n: usize, parents: &[usize]) -> ActionCommit {
        ActionCommit {
            oid: oid(n),
            parents: parents.iter().copied().map(oid).collect(),
            subject: n.to_string(),
            committed: None,
            side: ActionSide::Ancestry,
            shallow: false,
        }
    }

    #[test]
    fn git_actions_lanes_follow_merge_parents_across_pages() {
        let mut range = Range::default();
        range.append(&ActionRangePage {
            tip: oid(4),
            base: Some(oid(5)),
            summaries: vec![commit(4, &[3, 2]), commit(5, &[0]), commit(0, &[])],
            common_bases: vec![oid(0)],
            commits: vec![commit(4, &[3, 2]), commit(3, &[1])],
            next_skip: Some(2),
        });
        assert_eq!(range.rows[0].connector(4).as_deref(), Some("├─╮"));
        assert_eq!(range.rows[1].rail(4), "● │");
        assert!(range.cut().unwrap().contains("Page boundary"));

        range.append(&ActionRangePage {
            tip: oid(4),
            base: Some(oid(5)),
            summaries: Vec::new(),
            common_bases: Vec::new(),
            commits: vec![commit(2, &[1]), commit(1, &[0]), commit(5, &[0])],
            next_skip: None,
        });
        assert_eq!(range.rows[2].rail(4), "│ ●");
        assert_eq!(range.rows[2].connector(4).as_deref(), Some("├─╯"));
        assert_eq!(range.rows[3].rail(4), "●");
        assert_eq!(
            range.rows.iter().map(|r| &r.commit.oid).collect::<Vec<_>>(),
            [&oid(4), &oid(3), &oid(2), &oid(1), &oid(5)]
        );
        assert_eq!(range.summaries[2].oid, oid(0));
        assert!(range.cut().unwrap().contains("Shared history excluded"));
    }

    #[test]
    fn git_actions_lanes_show_hidden_nodes_and_shallow_cuts() {
        let mut shallow = commit(2, &[1]);
        shallow.shallow = true;
        let mut range = Range::default();
        range.append(&ActionRangePage {
            tip: oid(4),
            base: None,
            summaries: vec![commit(4, &[3, 2, 1])],
            common_bases: Vec::new(),
            commits: vec![commit(4, &[3, 2, 1]), shallow, commit(3, &[]), commit(1, &[])],
            next_skip: None,
        });
        assert_eq!(range.rows[1].rail(1), "│ ● +2 lanes");
        let cut = range.rows[1].connector(4).unwrap();
        assert!(cut.ends_with("Shallow boundary"));
        assert_eq!(range.rows[2].rail(4), "● │");
        assert_eq!(range.rows[3].rail(4), "●");
        assert!(range.cut().is_none());
    }
}
