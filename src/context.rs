//! Evidence about a checkout, independent of where it appears in the tree.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::model::Ts;
use crate::watch::RawFs;

#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct CheckoutId(pub PathBuf);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct ContextId {
    pub observer: Uuid,
    pub sequence: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "String")]
pub struct Oid(Arc<str>);

impl Oid {
    pub fn parse(value: &str) -> Option<Self> {
        (matches!(value.len(), 40 | 64) && value.bytes().all(|b| b.is_ascii_hexdigit())).then(|| {
            if value.bytes().any(|b| b.is_ascii_uppercase()) {
                Self(value.to_ascii_lowercase().into())
            } else {
                Self(value.into())
            }
        })
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for Oid {
    type Error = &'static str;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::parse(&value).ok_or("expected a full hexadecimal Git object ID")
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum HeadState {
    Symbolic { full_ref: String, commit: Option<Oid> },
    Detached(Oid),
    NonGit,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum EventContext {
    #[default]
    Unknown,
    Observed(ContextId),
    Uncertain,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum TimeEvidence {
    Recorded,
    #[default]
    Fallback,
}

impl TimeEvidence {
    pub fn and(self, other: Self) -> Self {
        if self == Self::Recorded { other } else { Self::Fallback }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContentFacts {
    pub before: Option<ContentState>,
    pub after: ContentState,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ContentState {
    Text(Arc<str>),
    Absent,
    Unavailable(ContentUnavailable),
}

impl ContentState {
    /// A side of a text patch. Verified absence is a valid empty side; a failed capture isn't.
    pub fn patch_text(&self) -> Option<&str> {
        match self {
            Self::Text(text) => Some(text),
            Self::Absent => Some(""),
            Self::Unavailable(_) => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ContentUnavailable {
    Binary,
    TooLarge,
    Unreadable,
    Unstable,
    NotRegular,
    NotCaptured,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum AttributionEvidence {
    WindowMatched,
    Unattributed,
    TransitionUncertain,
    PossibleDuplicate,
    AuthorUnavailable,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ObservationEvidence {
    pub observer: Uuid,
    pub seq: u64,
    pub received_at: Ts,
    pub captured_at: Option<Ts>,
    pub attribution: AttributionEvidence,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckoutContext {
    pub id: ContextId,
    pub checkout: CheckoutId,
    pub head: HeadState,
    pub first_observed: Ts,
    pub last_observed: Ts,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CoverageGap {
    pub checkout: CheckoutId,
    pub start: Ts,
    pub end: Option<Ts>,
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckoutTransition {
    pub checkout: CheckoutId,
    pub from: Option<ContextId>,
    pub to: Option<ContextId>,
    pub earliest: Ts,
    pub latest: Ts,
    pub reason: TransitionReason,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum TransitionReason {
    HeadChanged,
    IndexChanged,
    ObservationLost,
    RecordingStarted,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub enum PathKind {
    Directory,
    Regular,
    Symlink,
    Gitlink,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PathPresence {
    Present { kind: PathKind, mode: u32 },
    Absent,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct SampleId {
    pub observer: Uuid,
    pub seq: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PathSample {
    pub id: SampleId,
    pub checkout: CheckoutId,
    pub rel: PathBuf,
    pub at: Ts,
    pub context: EventContext,
    pub presence: PathPresence,
    pub content: ContentState,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RenameEndpoint {
    pub checkout: CheckoutId,
    pub rel: PathBuf,
    pub before: Option<SampleId>,
    pub after: Option<SampleId>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RenamePair {
    pub from: RenameEndpoint,
    pub to: RenameEndpoint,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ObservedFs {
    pub raw: RawFs,
    pub context: EventContext,
    pub before: Option<SampleId>,
    pub after: Option<SampleId>,
    pub evidence: ObservationEvidence,
    pub rename: Option<RenamePair>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ObservationBatch {
    pub checkout: CheckoutId,
    pub generation: u64,
    pub watermark: Option<Ts>,
    pub contexts: Vec<CheckoutContext>,
    pub gaps: Vec<CoverageGap>,
    pub transitions: Vec<CheckoutTransition>,
    pub samples: Vec<PathSample>,
    pub observed: Vec<ObservedFs>,
}

impl ObservationBatch {
    pub fn new(checkout: CheckoutId, generation: u64) -> Self {
        Self {
            checkout,
            generation,
            watermark: None,
            contexts: Vec::new(),
            gaps: Vec::new(),
            transitions: Vec::new(),
            samples: Vec::new(),
            observed: Vec::new(),
        }
    }
}

#[derive(Default)]
pub struct ContextHistory {
    pub contexts: HashMap<ContextId, CheckoutContext>,
    pub gaps: Vec<CoverageGap>,
    pub transitions: Vec<CheckoutTransition>,
    pub samples: HashMap<SampleId, PathSample>,
}

impl ContextHistory {
    pub(crate) fn resolve(
        &self,
        checkout: impl Fn(&CheckoutId) -> bool,
        start: Ts,
        end: Ts,
        evidence: TimeEvidence,
    ) -> EventContext {
        if evidence != TimeEvidence::Recorded || end < start {
            return EventContext::Unknown;
        }
        // An endpoint may itself be a stable observation, but the interior of a
        // gap is not. For a nonzero operation, touching both sides crosses it.
        let in_gap = |first: Ts, last: Option<Ts>| {
            end > first && last.is_none_or(|last| start < last && last > first)
        };
        if self.gaps.iter().any(|g| checkout(&g.checkout) && in_gap(g.start, g.end))
            || self.transitions.iter().any(|t| {
                checkout(&t.checkout) && in_gap(t.earliest, Some(t.latest))
            })
        {
            return EventContext::Uncertain;
        }
        let mut overlapping = self.contexts.values().filter(|c| {
            checkout(&c.checkout) && c.first_observed <= end && c.last_observed >= start
        });
        let Some(first) = overlapping.next() else { return EventContext::Unknown };
        if overlapping.next().is_some() {
            return EventContext::Uncertain;
        }
        if first.first_observed <= start && end <= first.last_observed {
            EventContext::Observed(first.id)
        } else {
            EventContext::Unknown
        }
    }
}
