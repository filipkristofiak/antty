use antty::context::{HeadState, Oid};
use antty::git::{ActionRef, ActionRefs};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Pin {
    pub oid: Oid,
    pub label: String,
    pub full_ref: Option<String>,
}

impl Pin {
    pub fn from_ref(reference: &ActionRef) -> Self {
        Self {
            oid: reference.commit.clone(),
            label: reference.display.clone(),
            full_ref: Some(reference.full_ref.clone()),
        }
    }

    pub fn new(oid: Oid, label: String) -> Self {
        Self { oid, label, full_ref: None }
    }

    pub fn display(&self) -> String {
        format!("{} @ {}", self.label, short_oid(&self.oid))
    }
}

fn short_oid(oid: &Oid) -> &str {
    &oid.as_str()[..7]
}

pub(super) fn head_pin(refs: &ActionRefs) -> Option<Pin> {
    let (oid, full_ref) = match &refs.head {
        HeadState::Symbolic { full_ref, commit: Some(oid) } => (oid, Some(full_ref.clone())),
        HeadState::Detached(oid) => (oid, None),
        HeadState::Symbolic { commit: None, .. } | HeadState::NonGit => return None,
    };
    Some(Pin { oid: oid.clone(), label: "selected checkout HEAD".into(), full_ref })
}

pub(super) fn suggest_base(refs: &ActionRefs, subject: &Pin) -> Option<(Pin, String)> {
    let find_ref = |name: &str| refs.refs.iter().find(|reference| reference.full_ref == name);
    let remote = refs
        .remote_defaults
        .iter()
        .find(|(source, _)| source == "refs/remotes/origin/HEAD")
        .or_else(|| match refs.remote_defaults.as_slice() {
            [sole] => Some(sole),
            _ => None,
        })
        .and_then(|(source, target)| find_ref(target).map(|reference| (reference, source)));
    let (reference, source) = match remote {
        Some((reference, source)) => (reference, Some(source)),
        None => (find_ref("refs/heads/main").or_else(|| find_ref("refs/heads/master"))?, None),
    };
    if subject.full_ref.as_deref() == Some(reference.full_ref.as_str()) {
        return None;
    }
    let reason = match source {
        Some(source) => format!("{} from {source}", reference.full_ref),
        None => format!("{} suggested by name", reference.full_ref),
    };
    Some((Pin::from_ref(reference), reason))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Question {
    Divergence,
    Tips,
    Work,
}

impl Question {
    pub const ALL: [Self; 3] = [Self::Divergence, Self::Tips, Self::Work];

    pub fn label(self) -> &'static str {
        match self {
            Self::Divergence => "Since the branches diverged",
            Self::Tips => "Compare the two tips now",
            Self::Work => "Uncommitted changes in this checkout",
        }
    }

    pub fn disabled(
        self,
        historical: bool,
        head: Option<&Pin>,
        base: Option<&Pin>,
        common_bases: &[Oid],
    ) -> Option<&'static str> {
        match self {
            Self::Work if historical => Some("Working-tree capture is unavailable in recorded history"),
            Self::Work if head.is_none() => Some("The selected checkout has no HEAD commit"),
            Self::Divergence | Self::Tips if base.is_none() => Some("Choose a base revision"),
            Self::Divergence if common_bases.is_empty() => Some("No common base found in available history"),
            Self::Divergence if common_bases.len() > 1 => {
                Some("Multiple best common bases; choose endpoints explicitly")
            }
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Endpoint {
    Commit(Pin),
    Work,
}

impl Endpoint {
    pub fn display(&self) -> String {
        match self {
            Self::Commit(pin) => pin.display(),
            Self::Work => "work (capture when Compare runs)".into(),
        }
    }
}

pub(super) fn resolved_endpoints(
    question: Question,
    historical: bool,
    head: Option<&Pin>,
    subject: &Pin,
    base: Option<&Pin>,
    common_bases: &[Oid],
    overrides: &[Option<Endpoint>; 2],
) -> [Option<Endpoint>; 2] {
    let work_allowed = Question::Work.disabled(historical, head, base, common_bases).is_none();
    if question == Question::Work && !work_allowed {
        return [None, None];
    }
    let [from, to] = overrides
        .each_ref()
        .map(|endpoint| endpoint.as_ref().filter(|endpoint| work_allowed || matches!(endpoint, Endpoint::Commit(_))));
    let from = from.cloned().or_else(|| match question {
        Question::Divergence => match (base, common_bases) {
            (Some(_), [oid]) => Some(Endpoint::Commit(Pin::new(oid.clone(), "common base".into()))),
            _ => None,
        },
        Question::Tips => base.cloned().map(Endpoint::Commit),
        Question::Work => head.cloned().map(Endpoint::Commit),
    });
    let to = to.cloned().or_else(|| {
        Some(match question {
            Question::Work => Endpoint::Work,
            _ => Endpoint::Commit(subject.clone()),
        })
    });
    [from, to]
}

/// Returns the native command line without its leading colon. Short form is display-only.
pub(super) fn compare_text(endpoints: &[Option<Endpoint>; 2], short: bool) -> Option<String> {
    let [Some(from), Some(to)] = endpoints else { return None };
    let mut text = String::from("compare");
    for endpoint in [from, to] {
        match endpoint {
            Endpoint::Commit(pin) => {
                text.push_str(" ref:");
                text.push_str(if short { short_oid(&pin.oid) } else { pin.oid.as_str() });
                if short {
                    text.push('…');
                }
            }
            Endpoint::Work => text.push_str(" work"),
        }
    }
    Some(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn oid(hex: char) -> Oid {
        Oid::parse(&hex.to_string().repeat(40)).unwrap()
    }

    fn reference(name: &str, hex: char) -> ActionRef {
        ActionRef { full_ref: name.into(), display: name.rsplit('/').next().unwrap().into(), commit: oid(hex) }
    }

    #[test]
    fn git_actions_base_default_precedence_and_checkout_ref_identity() {
        let origin = reference("refs/remotes/origin/trunk", 'a');
        let upstream = reference("refs/remotes/upstream/stable", 'b');
        let main = reference("refs/heads/main", 'c');
        let master = reference("refs/heads/master", 'd');
        let feature = Pin::from_ref(&reference("refs/heads/feature", 'a'));
        let mut refs = ActionRefs {
            head: HeadState::Detached(feature.oid.clone()),
            refs: vec![origin.clone(), upstream.clone(), main.clone(), master.clone()],
            remote_defaults: vec![
                ("refs/remotes/upstream/HEAD".into(), upstream.full_ref.clone()),
                ("refs/remotes/origin/HEAD".into(), origin.full_ref.clone()),
            ],
        };
        assert_eq!(
            suggest_base(&refs, &feature),
            Some((Pin::from_ref(&origin), "refs/remotes/origin/trunk from refs/remotes/origin/HEAD".into()))
        );
        assert_eq!(suggest_base(&refs, &Pin::from_ref(&origin)), None);

        refs.remote_defaults.pop();
        assert_eq!(
            suggest_base(&refs, &feature),
            Some((Pin::from_ref(&upstream), "refs/remotes/upstream/stable from refs/remotes/upstream/HEAD".into()))
        );
        refs.remote_defaults.push(("refs/remotes/mirror/HEAD".into(), origin.full_ref.clone()));
        assert_eq!(
            suggest_base(&refs, &feature),
            Some((Pin::from_ref(&main), "refs/heads/main suggested by name".into()))
        );
        assert_eq!(suggest_base(&refs, &Pin::from_ref(&main)), None);
        refs.refs.retain(|reference| reference.full_ref != main.full_ref);
        assert_eq!(
            suggest_base(&refs, &feature),
            Some((Pin::from_ref(&master), "refs/heads/master suggested by name".into()))
        );
    }

    #[test]
    fn git_actions_missing_or_multiple_bases_allow_explicit_endpoints() {
        let subject = Pin::new(oid('a'), "feature".into());
        let base = Pin::new(oid('b'), "main".into());
        let c = oid('c');
        let two = [c.clone(), oid('d')];
        for (bases, reason) in [(&[][..], "No common base"), (&two[..], "Multiple best common bases")] {
            assert!(Question::Divergence.disabled(false, None, Some(&base), bases).unwrap().starts_with(reason));
            let default =
                resolved_endpoints(Question::Divergence, false, None, &subject, Some(&base), bases, &[None, None]);
            assert_eq!(compare_text(&default, false), None);
            let manual =
                [Some(Endpoint::Commit(base.clone())), Some(Endpoint::Commit(Pin::new(c.clone(), "other".into())))];
            assert_eq!(
                resolved_endpoints(Question::Divergence, false, None, &subject, Some(&base), bases, &manual),
                manual
            );
        }
        let one = [c.clone()];
        let from = |question| resolved_endpoints(question, false, None, &subject, Some(&base), &one, &[None, None]);
        assert_eq!(from(Question::Divergence)[0], Some(Endpoint::Commit(Pin::new(c, "common base".into()))));
        assert_eq!(from(Question::Tips)[0], Some(Endpoint::Commit(base.clone())));
    }

    #[test]
    fn git_actions_work_pins_selected_checkout_head_and_never_uses_subject() {
        let branch = reference("refs/heads/checked-out", 'b');
        let snapshot = Oid::parse(&"d".repeat(64)).unwrap();
        let mut refs = ActionRefs {
            head: HeadState::Symbolic { full_ref: branch.full_ref.clone(), commit: Some(snapshot.clone()) },
            refs: vec![branch.clone()],
            remote_defaults: vec![],
        };
        let head = head_pin(&refs).unwrap();
        let subject = Pin::from_ref(&reference("refs/heads/feature", 'a'));
        let work = resolved_endpoints(Question::Work, false, Some(&head), &subject, None, &[], &[None, None]);
        assert_eq!(work, [Some(Endpoint::Commit(head.clone())), Some(Endpoint::Work)]);
        assert_eq!(head.display(), "selected checkout HEAD @ ddddddd");
        assert_eq!(compare_text(&work, false), Some(format!("compare ref:{} work", snapshot.as_str())));
        assert_eq!(compare_text(&work, true).as_deref(), Some("compare ref:ddddddd… work"));

        refs.head = HeadState::Symbolic { full_ref: branch.full_ref, commit: None };
        assert!(head_pin(&refs).is_none());
        for (historical, head) in [(true, Some(&head)), (false, None)] {
            assert!(Question::Work.disabled(historical, head, None, &[]).is_some());
            assert_eq!(resolved_endpoints(Question::Work, historical, head, &subject, None, &[], &work), [None, None]);
            let tips = resolved_endpoints(
                Question::Tips,
                historical,
                head,
                &subject,
                Some(&subject),
                &[],
                &[None, Some(Endpoint::Work)],
            );
            assert_eq!(tips[1], Some(Endpoint::Commit(subject.clone())));
        }
    }

    #[test]
    fn git_actions_compare_command_round_trips_full_sha256_endpoints() {
        use antty::cmdline::Command;
        use antty::compare::EndpointSpec;

        let a = "a".repeat(64);
        let b = "b".repeat(64);
        let endpoints = [
            Some(Endpoint::Commit(Pin::new(Oid::parse(&a).unwrap(), "checkout HEAD".into()))),
            Some(Endpoint::Commit(Pin::new(Oid::parse(&b).unwrap(), "moved branch".into()))),
        ];
        let command = compare_text(&endpoints, false).unwrap();
        let Command::Compare(parsed) = Command::parse(&command).unwrap() else {
            panic!("expected the native compare command");
        };
        assert_eq!(parsed, [EndpointSpec::Ref(a), EndpointSpec::Ref(b)]);
    }
}
