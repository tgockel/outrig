//! The fixed question contract and an in-memory owner backend.
use super::Positions;
use super::channels::*;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::io;
use std::sync::{Arc, LazyLock, Mutex, PoisonError};
use tokio::sync::mpsc;

/// Reserved outbound channel used by `runtime.ask`.
pub const QUESTION_CHANNEL: &str = "__questions";
/// Maximum open questions per asker, independently of `requests-max`.
pub const QUESTIONS_MAX: usize = 32;
/// Maximum number of choices in a question.
pub const QUESTION_CHOICES_MAX: usize = 32;
/// Maximum encoded question size, in bytes.
pub const QUESTION_BYTES_MAX: usize = 65536;

// Reservations span all live sessions in this process, not just one agent's asks.
// Retain a session's IDs through settlement so a late answer cannot name a new question.
static QUESTION_IDS: LazyLock<Mutex<Reservations>> = LazyLock::new(Default::default);

#[derive(Default)]
struct Reservations {
    ids: HashSet<Arc<str>>,
    names: HashMap<Arc<str>, NameState>,
}

struct NameState {
    next_suffix: u64,
    users: usize,
    #[cfg(test)]
    probes: usize,
}

impl Default for NameState {
    fn default() -> Self {
        Self {
            next_suffix: 2,
            users: 0,
            #[cfg(test)]
            probes: 0,
        }
    }
}

struct Reservation {
    id: Arc<str>,
    // Share long normalized names between reservations instead of copying them per ask.
    name: Option<Arc<str>>,
}

impl Reservations {
    fn reserve(&mut self, name: Option<&str>) -> Reservation {
        if let Some(name) = name.map(str::trim).filter(|name| !name.is_empty()) {
            let name = self
                .names
                .get_key_value(name)
                .map(|(key, _)| Arc::clone(key))
                .unwrap_or_else(|| Arc::from(name));
            let state = self.names.entry(Arc::clone(&name)).or_default();
            let mut candidate = Arc::clone(&name);
            // Always prefer the bare name when it is free, but never rescan suffixes
            // already considered while this normalized name has live reservations.
            let mut suffix = state.next_suffix;
            loop {
                #[cfg(test)]
                {
                    state.probes += 1;
                }
                if self.ids.insert(Arc::clone(&candidate)) {
                    break;
                }
                candidate = Arc::from(format!("{name}-{suffix}"));
                suffix += 1;
                state.next_suffix = suffix;
            }
            state.users += 1;
            return Reservation {
                id: candidate,
                name: Some(name),
            };
        }
        // Normally four base32 characters. Grow rather than exhaust the namespace
        // if a process has an exceptional number of questions in live sessions.
        let mut width = 4;
        while self.ids.len() as u64 >= (1_u64 << (width * 5)) / 2 {
            width += 1;
        }
        loop {
            let mut bits = rand::random::<u64>();
            let mut id = String::from("q-");
            for _ in 0..width {
                id.push(b"0123456789abcdefghjkmnpqrstvwxyz"[(bits & 31) as usize] as char);
                bits >>= 5;
            }
            let id: Arc<str> = Arc::from(id);
            if self.ids.insert(Arc::clone(&id)) {
                return Reservation { id, name: None };
            }
        }
    }

    fn release(&mut self, reservation: &Reservation) {
        self.ids.remove(&reservation.id);
        if let Some(name) = &reservation.name {
            let state = self.names.get_mut(name.as_ref()).expect("reserved name");
            state.users -= 1;
            if state.users == 0 {
                self.names.remove(name.as_ref());
            }
        }
    }
}

#[derive(Default)]
pub(crate) struct QuestionIds(Mutex<HashMap<u64, Reservation>>);

impl QuestionIds {
    pub(crate) fn get(&self, request: u64) -> String {
        self.asked(request, None)
    }

    pub(crate) fn asked(&self, request: u64, name: Option<&str>) -> String {
        let mut ids = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        ids.entry(request)
            .or_insert_with(|| {
                QUESTION_IDS
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .reserve(name)
            })
            .id
            .to_string()
    }
}

impl Drop for QuestionIds {
    fn drop(&mut self) {
        let mut reserved = QUESTION_IDS.lock().unwrap_or_else(PoisonError::into_inner);
        for reservation in self
            .0
            .get_mut()
            .unwrap_or_else(PoisonError::into_inner)
            .values()
        {
            reserved.release(reservation);
        }
    }
}

/// One offered choice, identified by its label.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Choice {
    /// The label returned in an answer.
    pub label: String,
    /// Optional explanatory text.
    #[serde(default)]
    pub description: String,
}
/// An inert file reference supplied as background, never opened by OutRig.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct QuestionReference {
    /// File path as the asker sees it.
    pub path: String,
    /// One-based starting line, if any.
    pub line: Option<u64>,
    /// Inclusive ending line; requires a start.
    pub end_line: Option<u64>,
    /// Why the file matters, as plain text.
    #[serde(default)]
    pub description: String,
}
/// Longer context for a question: background prose, file references, or both.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct QuestionContext {
    /// Background as untrusted plain text.
    #[serde(default)]
    pub description: String,
    /// Related files. OutRig does not read their contents.
    #[serde(default)]
    pub references: Vec<QuestionReference>,
}
/// A free-form, single-choice, or multi-select question.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Question {
    /// The question itself.
    pub text: String,
    /// Choices in display order; empty means free-form.
    pub choices: Vec<Choice>,
    /// Whether more than one choice may be selected.
    pub multiple: bool,
    /// Whether text is accepted alongside offered choices.
    pub other: bool,
    /// Optional longer background and file references, within the question-size bound.
    #[serde(default)]
    pub context: Option<QuestionContext>,
    /// Preferred display id. Short kebab-case names are recommended, not required.
    #[serde(default)]
    pub name: Option<String>,
}
/// An explicit answer, with choices in the question's order.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Answer {
    /// Selected choice labels.
    pub choices: Vec<String>,
    /// Additional text, or the free-form answer.
    pub text: Option<String>,
    /// Who answered, for example `user` or `application`.
    pub by: String,
    /// Attribution path, reserved for escalation.
    pub chain: Vec<String>,
}
impl Question {
    pub(crate) fn validate(&self, bytes: usize) -> Result<(), String> {
        if bytes > QUESTION_BYTES_MAX {
            return Err(format!(
                "question exceeds size limit {QUESTION_BYTES_MAX} bytes"
            ));
        }
        if self
            .name
            .as_ref()
            .is_some_and(|name| name.chars().any(char::is_control))
        {
            return Err("question name must not contain control characters".into());
        }
        if self.text.trim().is_empty() {
            return Err("question text must not be empty".into());
        }
        if self.choices.len() > QUESTION_CHOICES_MAX {
            return Err(format!(
                "question exceeds choices limit {QUESTION_CHOICES_MAX}"
            ));
        }
        let mut labels = HashSet::new();
        for choice in &self.choices {
            if choice.label.trim().is_empty() || !labels.insert(&choice.label) {
                return Err("choice labels must be nonempty and unique".into());
            }
        }
        if let Some(context) = &self.context {
            for reference in &context.references {
                if reference.path.trim().is_empty() {
                    return Err("a question reference needs a nonempty path".into());
                }
                if reference.line == Some(0)
                    || reference
                        .end_line
                        .is_some_and(|end| reference.line.is_none_or(|start| end < start))
                {
                    return Err("question reference lines must be one-based and an end must follow its start".into());
                }
            }
        }
        Ok(())
    }
    pub(crate) fn answer(&self, value: &serde_json::Value) -> Result<serde_json::Value, String> {
        if value.to_string().len() > crate::python::host::MESSAGE_MAX {
            return Err("answer exceeds channel message size limit".into());
        }
        let mut answer: Answer =
            serde_json::from_value(value.clone()).map_err(|e| e.to_string())?;
        let mut labels = HashSet::new();
        for label in &answer.choices {
            if !self.choices.iter().any(|c| &c.label == label) || !labels.insert(label.clone()) {
                return Err(format!("unknown or duplicate choice {label:?}"));
            }
        }
        if !self.multiple && answer.choices.len() > 1 {
            return Err("a single-choice question takes at most one choice".into());
        }
        if !self.choices.is_empty() && !self.other && answer.text.is_some() {
            return Err("this question does not accept free text (other=False)".into());
        }
        if (!self.multiple || self.choices.is_empty())
            && answer.choices.is_empty()
            && answer.text.as_deref().is_none_or(|s| s.trim().is_empty())
        {
            return Err("an answer needs a choice or text".into());
        }
        answer.choices = self
            .choices
            .iter()
            .filter(|c| labels.contains(&c.label))
            .map(|c| c.label.clone())
            .collect();
        serde_json::to_value(answer).map_err(|e| e.to_string())
    }
}

/// Owner notifications. A withdrawal removes a question from a user interface.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub enum QuestionNotice {
    /// A new question, with request id, asker, and JSON body.
    Asked(Outbound),
    /// A question was withdrawn or the session closed.
    Withdrawn(Withdrawal),
    /// The runtime ended a question without an owner answer.
    Settled(Settled),
}
/// An in-memory backend for applications that handle questions on their own event loop.
/// Settle requests through `session.channel(QUESTION_CHANNEL).unwrap().settle(...)`.
/// Receipts and withdrawals do not wait for a person to answer.
pub struct QuestionBackend {
    notices: mpsc::UnboundedSender<QuestionNotice>,
}
impl QuestionBackend {
    /// Make a backend and its notification stream. Give the backend to
    /// `SessionBuilder::question_backend` before starting the session.
    pub fn new() -> (Arc<Self>, mpsc::UnboundedReceiver<QuestionNotice>) {
        let (notices, receiver) = mpsc::unbounded_channel();
        (Arc::new(Self { notices }), receiver)
    }
}
impl ChannelBackend for QuestionBackend {
    fn send(&self, item: Outbound) -> BackendFuture<'_, SendAnswer> {
        let sent = self.notices.send(QuestionNotice::Asked(item));
        Box::pin(async move {
            if sent.is_ok() {
                SendAnswer::Accepted { reference: None }
            } else {
                SendAnswer::NotAccepted {
                    reason: "this application does not take questions".into(),
                }
            }
        })
    }
    fn consumed(&self, _: Consumed) -> BackendFuture<'_, io::Result<()>> {
        Box::pin(async { Ok(()) })
    }
    fn settled(&self, notice: Settled) -> BackendFuture<'_, io::Result<()>> {
        let _ = self.notices.send(QuestionNotice::Settled(notice));
        Box::pin(async { Ok(()) })
    }
    fn withdrawn(&self, notice: Withdrawal) -> BackendFuture<'_, io::Result<WithdrawAnswer>> {
        let _ = self.notices.send(QuestionNotice::Withdrawn(notice));
        Box::pin(async { Ok(WithdrawAnswer::Withdrawn) })
    }
    fn resolve_send(&self, _: Query) -> BackendFuture<'_, SendAnswer> {
        Box::pin(async { SendAnswer::Accepted { reference: None } })
    }
    fn resolve_withdrawal(&self, _: Query) -> BackendFuture<'_, io::Result<WithdrawAnswer>> {
        Box::pin(async { Ok(WithdrawAnswer::Withdrawn) })
    }
    fn positions(&self, _: Positions) -> BackendFuture<'_, io::Result<()>> {
        Box::pin(async { Ok(()) })
    }
}

pub(crate) fn definition() -> ChannelDefinition {
    ChannelDefinition::new(QUESTION_CHANNEL)
        .kind(ChannelKind::Request(Direction::Outbound))
        .sends(Contract::Typed("outrig:Question".into()))
        .receives(Contract::Typed("outrig:Answer".into()))
        .bound(QUESTIONS_MAX)
        .description(
            "Questions to the session owner; prefer runtime.ask(question). No answer timeout.",
        )
}

#[cfg(test)]
mod id_tests {
    use super::*;

    #[test]
    fn preferred_names_are_advisory_unique_and_stable() {
        let first = QuestionIds::default();
        let second = QuestionIds::default();
        let base = "Named Question / registry test 🦀";
        assert_eq!(first.asked(1, Some(base)), base);
        assert_eq!(second.asked(1, Some(base)), format!("{base}-2"));
        assert_eq!(
            first.asked(2, Some(&format!("{base}-3"))),
            format!("{base}-3")
        );
        assert_eq!(second.asked(2, Some(base)), format!("{base}-4"));
        assert_eq!(first.get(1), base);
        assert_eq!(first.asked(1, Some("different")), base);
        assert_eq!(
            first.asked(3, Some(" trimmed-name-test ")),
            "trimmed-name-test"
        );
        assert!(first.asked(4, Some("   ")).starts_with("q-"));
        assert!(second.asked(3, None).starts_with("q-"));
    }

    #[test]
    fn repeated_long_names_across_sessions_take_linear_reservation_probes() {
        let sessions: Vec<_> = (0..4).map(|_| QuestionIds::default()).collect();
        let name = format!("shared-cursor-test-{}", "x".repeat(60 * 1024));
        let padded = format!(" {name} ");
        let requests = 128;
        for request in 0..requests {
            let session = &sessions[request as usize % sessions.len()];
            let assigned = session.asked(
                request,
                Some(if request % 2 == 0 { &name } else { &padded }),
            );
            if request == 0 {
                assert!(assigned == name);
            } else {
                assert!(assigned.ends_with(&format!("-{}", request + 1)));
            }
        }
        let probes = QUESTION_IDS
            .lock()
            .unwrap()
            .names
            .get(name.as_str())
            .map(|state| state.probes);
        // One bare-name attempt per ask, and one suffix attempt per duplicate.
        assert_eq!(probes, Some((2 * requests - 1) as usize));
    }

    #[test]
    fn shared_cursors_still_skip_exact_explicit_suffix_collisions() {
        let first = QuestionIds::default();
        let second = QuestionIds::default();
        let explicit = QuestionIds::default();
        let name = "explicit-collision-cursor-test";
        assert_eq!(first.asked(1, Some(name)), name);
        for suffix in [2, 4] {
            let named = format!("{name}-{suffix}");
            assert_eq!(explicit.asked(suffix, Some(&named)), named);
        }
        assert_eq!(second.asked(1, Some(name)), format!("{name}-3"));
        assert_eq!(first.asked(2, Some(name)), format!("{name}-5"));
        assert_eq!(second.asked(2, Some(name)), format!("{name}-6"));
        drop(explicit);
        // Holes do not make us rescan the suffix range the shared cursor has passed.
        assert_eq!(second.asked(3, Some(name)), format!("{name}-7"));
        let probes = QUESTION_IDS
            .lock()
            .unwrap()
            .names
            .get(name)
            .map(|state| state.probes);
        assert_eq!(probes, Some(11));
    }

    #[test]
    fn suffix_cursors_live_until_the_last_reservation_not_the_first_session_ends() {
        let first = QuestionIds::default();
        let second = QuestionIds::default();
        let name = "cursor-lifetime-test";
        assert_eq!(first.asked(1, Some(name)), name);
        assert_eq!(second.asked(1, Some(name)), format!("{name}-2"));
        assert_eq!(first.asked(2, Some(name)), format!("{name}-3"));
        drop(first);
        let users = QUESTION_IDS
            .lock()
            .unwrap()
            .names
            .get(name)
            .map(|state| state.users);
        assert_eq!(users, Some(1));
        // The freed bare name is usable, while the suffix cursor remains shared.
        assert_eq!(second.asked(2, Some(name)), name);
        assert_eq!(second.asked(3, Some(name)), format!("{name}-4"));
        drop(second);
        let has_cursor = QUESTION_IDS.lock().unwrap().names.contains_key(name);
        assert!(!has_cursor, "unused normalized names must not accumulate");
        let next = QuestionIds::default();
        assert_eq!(next.asked(1, Some(name)), name);
        assert_eq!(next.asked(2, Some(name)), format!("{name}-2"));
    }

    #[test]
    fn concurrent_sessions_reserve_distinct_stable_nonsequential_ids() {
        let sessions: Vec<_> = (0..4).map(|_| Arc::new(QuestionIds::default())).collect();
        let workers: Vec<_> = sessions
            .iter()
            .map(|session| {
                let session = Arc::clone(session);
                std::thread::spawn(move || {
                    (0..2048)
                        .map(|request| {
                            let id = session.get(request);
                            assert_eq!(id, session.get(request));
                            assert_eq!(id.len(), 6);
                            assert!(id.starts_with("q-"));
                            assert!(
                                id[2..]
                                    .bytes()
                                    .all(|b| b"0123456789abcdefghjkmnpqrstvwxyz".contains(&b))
                            );
                            id
                        })
                        .collect::<Vec<_>>()
                })
            })
            .collect();
        let ids: Vec<_> = workers
            .into_iter()
            .flat_map(|worker| worker.join().unwrap())
            .collect();
        assert_eq!(ids.iter().collect::<HashSet<_>>().len(), ids.len());
    }
}
