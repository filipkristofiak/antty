//! Links between file paths: recorded tool moves, paired watcher renames, and transient Git
//! rename candidates from a comparison. A link is followed one explicit edge at a time; it
//! never merges histories, relabels events or rewrites where activity happened.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::context::{EventContext, Oid};
use crate::model::{EventDetail, FileEvent, Model, ParticipantId, Scope, Ts};
use crate::projection::ActivityProjection;

/// A path together with the tree section (and checkout) it belongs to.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct FileTarget {
    pub scope: Scope,
    pub rel: PathBuf,
}

impl FileTarget {
    pub fn project(root: usize, rel: impl Into<PathBuf>) -> Self {
        Self { scope: Scope::Project(root), rel: rel.into() }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MoveProvenance {
    /// A harness tool call that moved the file.
    Tool { participant: ParticipantId, call_id: String },
    /// One paired filesystem rename notification.
    Watcher { observer: Uuid, seq: u64 },
    /// Git's rename detection between two pinned commits: a candidate, never identity.
    Git { a: Oid, b: Oid, similarity: u8 },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MoveLink {
    pub from: FileTarget,
    pub to: FileTarget,
    pub context: EventContext,
    /// When the move was recorded; for a Git candidate, when the comparison resolved.
    pub at: Ts,
    pub provenance: MoveProvenance,
}

impl MoveLink {
    /// Recorded evidence versus a similarity guess, in words.
    pub fn confidence(&self) -> String {
        match &self.provenance {
            MoveProvenance::Tool { .. } => "recorded move".into(),
            MoveProvenance::Watcher { .. } => "paired rename".into(),
            MoveProvenance::Git { similarity, .. } => format!("Git similarity {similarity}% candidate"),
        }
    }
}

/// A borrow of one recorded move, without cloning paths or tool metadata.
#[derive(Clone, Copy)]
pub struct RecordedMove<'a> {
    pub from: (Scope, &'a Path),
    pub to: (Scope, &'a Path),
    pub at: Ts,
    pub watcher: Option<(Uuid, u64)>,
}

/// Read only this event's independent move evidence. A watcher rename is accepted only on
/// its source event; the destination half and proximity to other events imply no move.
pub fn recorded_event_moves<'a>(model: &Model, event: &'a FileEvent) -> impl Iterator<Item = RecordedMove<'a>> {
    let from = (event.scope, event.rel.as_path());
    let tool = match &event.detail {
        EventDetail::Moved { to } => Some(RecordedMove { from, to: (to.scope, &to.rel), at: event.end, watcher: None }),
        _ => None,
    };
    let watcher = (|| {
        let pair = event.rename.as_ref()?;
        let evidence = event.observation.as_ref()?;
        let from_root = model.checkout_root(&pair.from.checkout)?;
        if from != (Scope::Project(from_root), pair.from.rel.as_path()) {
            return None;
        }
        let to_root = model.checkout_root(&pair.to.checkout)?;
        Some(RecordedMove {
            from,
            to: (Scope::Project(to_root), &pair.to.rel),
            at: event.start,
            watcher: Some((evidence.observer, evidence.seq)),
        })
    })();
    [tool, watcher].into_iter().flatten()
}

/// Links that transcripts and the watcher journal recorded. Each paired watcher rename yields one
/// link, from its source event; unpaired halves yield none.
pub fn recorded_links(model: &Model) -> Vec<MoveLink> {
    let mut links = Vec::new();
    let mut renames = HashSet::new();
    for e in &model.events {
        for movement in recorded_event_moves(model, e) {
            let provenance = match movement.watcher {
                Some((observer, seq)) if renames.insert((observer, seq)) => MoveProvenance::Watcher { observer, seq },
                Some(_) => continue,
                None => {
                    MoveProvenance::Tool { participant: e.who, call_id: e.tool_call_id.clone().unwrap_or_default() }
                }
            };
            links.push(MoveLink {
                from: FileTarget { scope: movement.from.0, rel: movement.from.1.to_path_buf() },
                to: FileTarget { scope: movement.to.0, rel: movement.to.1.to_path_buf() },
                context: e.context,
                at: movement.at,
                provenance,
            });
        }
    }
    links
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    /// The path moved away to the link's destination.
    Out,
    /// The path arrived from the link's source.
    In,
}

/// Links touching `at`, with the direction they leave it in. Self-links are listed once.
pub fn adjacent<'a>(links: &'a [MoveLink], at: &FileTarget) -> Vec<(&'a MoveLink, Direction)> {
    links
        .iter()
        .filter_map(|link| {
            if link.from == *at {
                Some((link, Direction::Out))
            } else if link.to == *at {
                Some((link, Direction::In))
            } else {
                None
            }
        })
        .collect()
}

/// An explicitly chosen chain of edges from a starting path. Only chosen edges are part of it;
/// other reachable paths stay out until the user follows them.
#[derive(Debug, Clone)]
pub struct MoveChain {
    pub start: FileTarget,
    pub edges: Vec<(MoveLink, Direction)>,
}

impl MoveChain {
    pub fn new(start: FileTarget) -> Self {
        Self { start, edges: Vec::new() }
    }

    /// The path at the end of the chain: where the next edge must touch.
    pub fn end(&self) -> &FileTarget {
        self.edges.last().map_or(&self.start, |(link, direction)| match direction {
            Direction::Out => &link.to,
            Direction::In => &link.from,
        })
    }

    pub fn targets(&self) -> Vec<&FileTarget> {
        std::iter::once(&self.start)
            .chain(self.edges.iter().map(|(link, direction)| match direction {
                Direction::Out => &link.to,
                Direction::In => &link.from,
            }))
            .collect()
    }

    /// Append `link` if it touches the chain's end and does not return to a path already on it.
    pub fn follow(&mut self, link: &MoveLink) -> Result<(), String> {
        let end = self.end().clone();
        let (next, direction) = if link.from == end {
            (&link.to, Direction::Out)
        } else if link.to == end {
            (&link.from, Direction::In)
        } else {
            return Err("that link does not touch the current path".into());
        };
        if self.targets().contains(&next) {
            return Err(format!("cycle: {} is already on this chain", next.rel.display()));
        }
        self.edges.push((link.clone(), direction));
        Ok(())
    }

    /// Drop the last followed edge; false at the start.
    pub fn back(&mut self) -> bool {
        self.edges.pop().is_some()
    }
}

/// Visible events on the chain's paths, oldest first. Only the chosen edges contribute paths.
pub fn chain_events(model: &Model, projection: &ActivityProjection, chain: &MoveChain) -> Vec<usize> {
    let targets = chain.targets();
    let mut events: Vec<usize> = (0..model.events.len())
        .filter(|&i| {
            let e = &model.events[i];
            targets.iter().any(|t| t.scope == e.scope && t.rel == e.rel) && projection.visible(model, i)
        })
        .collect();
    events.sort_by_key(|&i| (model.events[i].start, i));
    events
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context::{CheckoutId, ObservationEvidence, RenameEndpoint, RenamePair, TimeEvidence};
    use crate::model::{FileEvent, FsChange, TouchKind, TouchSource};

    fn at(seconds: i64) -> Ts {
        chrono::DateTime::from_timestamp(1_767_261_600 + seconds, 0).unwrap()
    }

    fn event(scope: Scope, rel: &str, start: i64, detail: EventDetail) -> FileEvent {
        FileEvent {
            who: Model::YOU,
            rel: rel.into(),
            scope,
            kind: TouchKind::Write,
            source: TouchSource::Tool("edit".into()),
            start: at(start),
            end: at(start + 1),
            tool_call_id: Some(format!("call-{start}")),
            detail,
            context: EventContext::Unknown,
            time_evidence: TimeEvidence::Recorded,
            content: None,
            observation: None,
            rename: None,
            unavailable_author: None,
        }
    }

    fn model() -> Model {
        Model::new(vec!["/a".into(), "/b".into()])
    }

    #[test]
    fn tool_moves_keep_the_destination_checkout() {
        let mut model = model();
        let to = FileTarget::project(1, "lib/auth.rs");
        model.push_event(event(Scope::Project(0), "src/auth.rs", 0, EventDetail::Moved { to: to.clone() }));
        let links = recorded_links(&model);
        assert_eq!(links.len(), 1);
        assert_eq!(links[0].from, FileTarget::project(0, "src/auth.rs"));
        assert_eq!(links[0].to, to, "a cross-root move never reuses the source checkout");
        assert!(matches!(&links[0].provenance, MoveProvenance::Tool { call_id, .. } if call_id == "call-0"));
    }

    #[test]
    fn a_paired_rename_is_one_link_and_unpaired_halves_are_none() {
        let mut model = model();
        let pair = RenamePair {
            from: RenameEndpoint { checkout: CheckoutId("/a".into()), rel: "a.txt".into(), before: None, after: None },
            to: RenameEndpoint { checkout: CheckoutId("/a".into()), rel: "b.txt".into(), before: None, after: None },
        };
        let evidence = ObservationEvidence {
            observer: Uuid::from_u128(9),
            seq: 4,
            received_at: at(0),
            captured_at: None,
            attribution: crate::context::AttributionEvidence::Unattributed,
        };
        for (rel, change) in [("a.txt", FsChange::Removed), ("b.txt", FsChange::Created)] {
            let mut e = event(Scope::Project(0), rel, 0, EventDetail::Fs { change, diff: None });
            e.rename = Some(pair.clone());
            e.observation = Some(evidence.clone());
            model.push_event(e);
        }
        // Unrelated removal and creation close in time: never paired by proximity.
        model.push_event(event(
            Scope::Project(0),
            "c.txt",
            1,
            EventDetail::Fs { change: FsChange::Removed, diff: None },
        ));
        model.push_event(event(
            Scope::Project(0),
            "d.txt",
            1,
            EventDetail::Fs { change: FsChange::Created, diff: None },
        ));
        let links = recorded_links(&model);
        assert_eq!(links.len(), 1);
        assert_eq!((links[0].from.rel.to_str(), links[0].to.rel.to_str()), (Some("a.txt"), Some("b.txt")));
        assert_eq!(links[0].provenance, MoveProvenance::Watcher { observer: Uuid::from_u128(9), seq: 4 });
    }

    #[test]
    fn following_takes_only_chosen_edges_and_refuses_cycles() {
        let mut model = model();
        let (a, b, c) = (FileTarget::project(0, "a"), FileTarget::project(0, "b"), FileTarget::project(0, "c"));
        model.push_event(event(Scope::Project(0), "a", 0, EventDetail::Moved { to: b.clone() }));
        model.push_event(event(Scope::Project(0), "a", 2, EventDetail::Moved { to: c.clone() }));
        model.push_event(event(Scope::Project(0), "b", 4, EventDetail::Moved { to: a.clone() }));
        model.push_event(event(Scope::Project(0), "b", 6, EventDetail::Written { content: "x".into() }));
        model.push_event(event(Scope::Project(0), "c", 8, EventDetail::Written { content: "y".into() }));
        let links = recorded_links(&model);
        let mut chain = MoveChain::new(a.clone());
        assert_eq!(adjacent(&links, &a).len(), 3, "a divergent path offers each edge, none is chosen for the user");
        chain.follow(&links[0]).unwrap();
        assert_eq!(chain.end(), &b);
        assert!(chain.follow(&links[2]).unwrap_err().starts_with("cycle:"), "b → a returns to the start");
        assert!(chain.follow(&links[1]).is_err(), "a → c does not touch b");
        let projection = ActivityProjection::unrestricted(&model);
        let history: Vec<&str> =
            chain_events(&model, &projection, &chain).iter().map(|&i| model.events[i].rel.to_str().unwrap()).collect();
        assert_eq!(history, ["a", "a", "b", "b"], "c is reachable but was not chosen");
        assert!(chain.back());
        assert_eq!(chain.end(), &a);
        assert!(!chain.back());
    }
}
