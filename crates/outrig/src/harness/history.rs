//! An agent's conversation, in a form of OutRig's own: what
//! [`Session::export_history`](super::Session::export_history) returns and an
//! owner attaches to an agent it creates in a later session --
//! [`SessionBuilder::history`](super::SessionBuilder::history) for the primary,
//! [`ConstructSpec::history`](super::ConstructSpec::history) for a root.
//!
//! A [`Conversation`] is one agent's, whole: its turns, in the order they were
//! committed, each under the id it had; the turns the agent promoted; what each
//! of its model calls was sent and what its attempts used; and the
//! continuation metadata a later session restores. No type of the
//! model-provider library OutRig is built on appears in it, so a release of
//! that library cannot change a conversation an owner stored.
//!
//! A turn is one model call and the tool results it asked for, as the event
//! log's `turn.committed` records it. A message is a role and its parts, and a
//! model's reply also names its [`Origin`]: the model that wrote it, and what
//! that model's provider needs to take it back as its own. A part is text, a
//! tool call, a tool result, or an [`Opaque`] part: what a provider gave that
//! only it reads -- signed, redacted or encrypted reasoning, and items with no
//! meaning anywhere else -- typed by the provider style that made it and the
//! kind it is, with its [`Provenance`].
//!
//! Nothing here is promised portable. An agent a conversation is attached to
//! is sent what its model can take: text, tool calls and results always, and
//! an opaque part only by the model that wrote it. What is left out stays in
//! the conversation, and each call that leaves it out says so in its
//! `model.call` event's `left_out`, with the reason.
//!
//! Within one [`VERSION`], a reader keeps every field it does not know, at any
//! level, and writes it back unchanged, so a later OutRig may add fields
//! without a new version.

use std::fmt;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use super::ModelRequests;
use super::event::Usage;
use crate::config::Selection;

/// What a conversation's `format` field says.
pub const FORMAT: &str = "outrig.conversation";

/// The version of the format this OutRig writes and reads.
pub const VERSION: u64 = 1;

/// One agent's conversation, as its session exported it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct Conversation {
    /// [`FORMAT`].
    pub format: String,
    /// [`VERSION`], for a conversation this OutRig wrote.
    pub version: u64,
    /// The session that exported it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<String>,
    /// The id of the latest event the session had published when it exported
    /// it, which lines it up with that session's event log.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sequence: Option<u64>,
    /// The agent it was, as its session knew it: a record, which attaching it
    /// restores nothing of.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<AgentRecord>,
    /// Every turn, oldest first: turn `n` is the `n`th, from 0.
    pub turns: Vec<Turn>,
    /// The turns the agent had promoted, by id.
    #[serde(default)]
    pub promoted: Vec<u64>,
    /// What each of the agent's model calls was sent, oldest first, as its
    /// `model.call` event records it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub calls: Vec<Value>,
    /// What the agent's model requests used, over every session it ran in.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<UsageTotals>,
    /// What a later session restores besides the turns.
    #[serde(default)]
    pub continuation: Continuation,
    /// Fields this OutRig does not know, kept as they were.
    #[serde(flatten)]
    pub other: Map<String, Value>,
}

/// The agent a conversation was, as its session knew it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct AgentRecord {
    /// Its id in that session.
    pub id: String,
    /// Its name, for an agent its owner or its parent launched.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// The class it was an instance of, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub class: Option<String>,
    /// What launched it: another agent's id, or `owner`; none for a primary.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<String>,
    /// How deep in the session's tree it was: 1 for a primary or a root.
    pub depth: u32,
    /// The `[models.<name>]` row, or alias, it ran on.
    pub model: String,
    /// Fields this OutRig does not know, kept as they were.
    #[serde(flatten)]
    pub other: Map<String, Value>,
}

/// What an agent's model requests used, summed over its unique attempts.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct UsageTotals {
    /// How many requests were sent.
    pub attempts: u64,
    /// What they used, as their providers reported it; none when none did.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<Usage>,
    /// Fields this OutRig does not know, kept as they were.
    #[serde(flatten)]
    pub other: Map<String, Value>,
}

/// What a later session restores of an agent besides its turns.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct Continuation {
    /// The agent's count of model requests, against its limit, which the agent
    /// it is attached to continues from.
    #[serde(default)]
    pub model_requests: Option<ModelRequests>,
    /// Which member of an alias the agent's calls started at, for an agent on
    /// an alias whose `selection` is `sticky`, which the agent it is attached
    /// to starts at, found by name. `None` for any other agent, unless the
    /// conversation it was attached from carried one, which is kept.
    #[serde(default)]
    pub selection: Option<ModelSelection>,
    /// Fields this OutRig does not know, kept as they were.
    #[serde(flatten)]
    pub other: Map<String, Value>,
}

/// Which member of an alias an agent's model calls started at as its
/// conversation was exported: the `selection` field of its continuation
/// metadata. An agent attached to it on a sticky alias starts at the member of
/// that name, wherever it stands in the alias's order then, or at the alias's
/// head when the alias no longer has one so named.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct ModelSelection {
    /// The `[models.<name>]` alias the agent ran on.
    pub alias: String,
    /// The member its next call would have started at.
    pub member: String,
    /// The alias's members as the agent ran on them, in order.
    pub order: Vec<String>,
    /// How the alias chose among them.
    pub policy: Selection,
    /// Fields this OutRig does not know, kept as they were.
    #[serde(flatten)]
    pub other: Map<String, Value>,
}

/// One model call and the tool results it asked for.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct Turn {
    /// Its id: its place in the conversation, from 0.
    pub id: u64,
    /// The round it belongs to, from 1.
    pub round: u32,
    /// Whether its round ended while its calls ran, so OutRig's note saying so
    /// stands in for each result that did not come back.
    #[serde(default)]
    pub incomplete: bool,
    /// Its messages: a round's first turn begins with the round's opening.
    pub messages: Vec<Message>,
    /// Fields this OutRig does not know, kept as they were.
    #[serde(flatten)]
    pub other: Map<String, Value>,
}

/// One message: whose it is, and what it holds.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct Message {
    /// Whose side it is on.
    pub role: Role,
    /// What it holds, in order.
    pub parts: Vec<Part>,
    /// For a model's reply, which model wrote it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<Origin>,
    /// For a model's reply, how it ended, when that was recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop: Option<Stop>,
    /// Fields this OutRig does not know, kept as they were.
    #[serde(flatten)]
    pub other: Map<String, Value>,
}

/// Whose side of the conversation a message is on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
#[non_exhaustive]
pub enum Role {
    /// The system prompt's side.
    System,
    /// The user's side, which carries tool results too.
    User,
    /// The model's side.
    Assistant,
}

/// The model a reply came from, and what its provider needs to take the reply
/// back as its own.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct Origin {
    /// The style its model was called with: `messages`, `chat-completions` or
    /// `responses`.
    pub provider: String,
    /// Which model, row and call.
    #[serde(flatten)]
    pub provenance: Provenance,
    /// The wire format the reply was read in, as the provider library names it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api: Option<String>,
    /// The provider, as the provider library names it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vendor: Option<String>,
    /// The model the provider said answered, when it said.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub response_model: Option<String>,
    /// The provider's id for the response, when it gave one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub response_id: Option<String>,
    /// A fingerprint of the system prompt and tools the reply was made under,
    /// which a provider that binds its items to them compares.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context: Option<String>,
}

/// Which model wrote a part, through which rows, on which call.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct Provenance {
    /// The model identifier the request named.
    pub identifier: String,
    /// The `[models.<name>]` row the call went to, when it is known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// The `[providers.<name>]` row that model row names, when it is known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_row: Option<String>,
    /// The model call, as that session's events name it, when it is known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub call_id: Option<u64>,
    /// The session the call was made in, when it is known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<String>,
    /// Fields this OutRig does not know, kept as they were.
    #[serde(flatten)]
    pub other: Map<String, Value>,
}

/// How a reply ended.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum Stop {
    /// The model finished.
    Stop,
    /// The reply's token ceiling cut it.
    Length,
    /// The model stopped to call its tools.
    ToolUse,
    /// The provider failed the reply, or refused it, saying why.
    Error(String),
    /// The reply was cancelled, for why.
    Aborted(String),
}

/// One part of a message.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
#[non_exhaustive]
pub enum Part {
    /// Text.
    Text(Text),
    /// A tool call the model made.
    ToolCall(ToolCall),
    /// What a tool call returned.
    ToolResult(ToolResult),
    /// What a provider gave that only it reads.
    Opaque(Opaque),
    /// Content OutRig never writes to a conversation -- an image, audio, a
    /// document -- named and not carried. Never sent.
    Unsupported(Unsupported),
}

/// Text.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct Text {
    /// The text.
    pub text: String,
    /// In a model's reply, the provider's own item for it, which only that
    /// provider reads.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub item: Option<Value>,
    /// Fields this OutRig does not know, kept as they were.
    #[serde(flatten)]
    pub other: Map<String, Value>,
}

/// A tool call a model made.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct ToolCall {
    /// Its id, which its result names.
    pub id: String,
    /// Whether OutRig's provider library issued the id, because the provider
    /// sent none.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub issued: bool,
    /// The tool it calls.
    pub name: String,
    /// Its arguments.
    pub arguments: Map<String, Value>,
    /// The arguments as the model sent them, when they were not a JSON object.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub invalid_arguments: Option<String>,
    /// The provider's own item for it, which only that provider reads.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub item: Option<Value>,
    /// Fields this OutRig does not know, kept as they were.
    #[serde(flatten)]
    pub other: Map<String, Value>,
}

/// What a tool call returned.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct ToolResult {
    /// The id of the call it answers.
    pub call: String,
    /// Whether that id was issued, as [`ToolCall::issued`] says.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub issued: bool,
    /// The tool that ran.
    pub name: String,
    /// Whether the call failed, was refused, or never ran: its content says
    /// why.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub error: bool,
    /// What it returned, in order.
    pub content: Vec<ResultContent>,
    /// Fields this OutRig does not know, kept as they were.
    #[serde(flatten)]
    pub other: Map<String, Value>,
}

/// One item of what a tool call returned.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
#[non_exhaustive]
pub enum ResultContent {
    /// Text.
    Text {
        /// The text.
        text: String,
        /// Fields this OutRig does not know, kept as they were.
        #[serde(flatten)]
        other: Map<String, Value>,
    },
    /// JSON.
    Json {
        /// The value.
        value: Value,
        /// Fields this OutRig does not know, kept as they were.
        #[serde(flatten)]
        other: Map<String, Value>,
    },
    /// Content OutRig never writes to a tool result, named and not carried.
    Unsupported {
        /// What it was.
        what: String,
        /// Fields this OutRig does not know, kept as they were.
        #[serde(flatten)]
        other: Map<String, Value>,
    },
}

/// What a provider gave that only it reads, typed by who made it and what
/// kind it is.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct Opaque {
    /// The style of the model that made it: `messages`, `chat-completions` or
    /// `responses`.
    pub provider: String,
    /// What it is: `signed-reasoning`, `redacted-reasoning`, `reasoning`
    /// (unsigned), `encrypted-reasoning`, or `provider-item`, an item with no
    /// meaning to any other provider. A kind this OutRig does not know is
    /// kept and never sent.
    pub kind: String,
    /// The reasoning's text, where the provider showed it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    /// The provider's own item, as it gave it.
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub data: Value,
    /// For a `provider-item`, whether its provider takes it back.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replay: Option<bool>,
    /// Which model made it.
    pub provenance: Provenance,
    /// Fields this OutRig does not know, kept as they were.
    #[serde(flatten)]
    pub other: Map<String, Value>,
}

/// Content OutRig never writes to a conversation.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct Unsupported {
    /// What it was: `image`, `audio`, `video`, `document`.
    pub what: String,
    /// Fields this OutRig does not know, kept as they were.
    #[serde(flatten)]
    pub other: Map<String, Value>,
}

/// The opaque kinds this OutRig knows.
pub(crate) mod kind {
    pub(crate) const SIGNED: &str = "signed-reasoning";
    pub(crate) const REDACTED: &str = "redacted-reasoning";
    pub(crate) const UNSIGNED: &str = "reasoning";
    pub(crate) const ENCRYPTED: &str = "encrypted-reasoning";
    pub(crate) const PROVIDER_ITEM: &str = "provider-item";
}

/// Why a conversation could not be attached. Nothing was started.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum ImportError {
    /// It is not in this format.
    #[error("the document is not a conversation: its format is {found:?}, not {FORMAT:?}")]
    Format {
        /// What its `format` said, if anything.
        found: String,
    },
    /// It is in a version of the format this OutRig does not read.
    #[error(
        "conversation format version {found} is not one this OutRig reads: it reads version \
         {VERSION}"
    )]
    Version {
        /// The version it named.
        found: u64,
    },
    /// A turn is not one this OutRig can hold.
    #[error("turn {turn}: {field}: {why}")]
    Turn {
        /// The turn, by its place in `turns`.
        turn: u64,
        /// Where in it, as a path such as `messages[1].parts[0].id`.
        field: String,
        /// What is wrong there.
        why: String,
    },
    /// The session has no primary agent to attach it to: a session started
    /// with [`SessionBuilder::no_primary`](super::SessionBuilder::no_primary)
    /// attaches a conversation to the root its owner constructs, through
    /// [`ConstructSpec::history`](super::ConstructSpec::history).
    #[error(
        "the session has no primary agent to attach it to: attach it to the root its owner \
         constructs, through ConstructSpec::history"
    )]
    NoPrimary,
    /// Some other field is not as the format says.
    #[error("{field}: {why}")]
    Field {
        /// The field, such as `promoted[2]`.
        field: String,
        /// What is wrong there.
        why: String,
    },
}

impl Conversation {
    /// Read a conversation from `value`, as [`Session::export_history`]
    /// returned it serialized: its format and version are checked first, by
    /// name, and each turn on its own, so what is wrong is named by where it
    /// is. The turns are not yet checked against each other; attaching does
    /// that.
    ///
    /// [`Session::export_history`]: super::Session::export_history
    pub fn from_json(value: Value) -> Result<Self, ImportError> {
        let Value::Object(fields) = value else {
            return Err(ImportError::Format {
                found: String::new(),
            });
        };
        let format = fields.get("format").and_then(Value::as_str).unwrap_or("");
        if format != FORMAT {
            return Err(ImportError::Format {
                found: format.to_string(),
            });
        }
        match fields.get("version").and_then(Value::as_u64) {
            Some(VERSION) => {}
            Some(found) => return Err(ImportError::Version { found }),
            None => {
                return Err(field("version", "is not a whole number"));
            }
        }
        with_list(
            fields,
            "turns",
            |at, turn| parse_turn(at as u64, turn),
            |path, why| {
                field(
                    if path.is_empty() {
                        "conversation"
                    } else {
                        path
                    },
                    &why,
                )
            },
            |conversation: &mut Conversation, turns| conversation.turns = turns,
        )
    }

    /// Check that this conversation is one an agent can hold: the right format
    /// and version, turn ids from 0 with no gap, rounds from 1 that never go
    /// back, each round opening on the user's side, every tool call answered
    /// in its turn and every result answering one, each part one its role can
    /// hold, and every promotion a turn of it.
    pub(crate) fn check(&self) -> Result<(), ImportError> {
        if self.format != FORMAT {
            return Err(ImportError::Format {
                found: self.format.clone(),
            });
        }
        if self.version != VERSION {
            return Err(ImportError::Version {
                found: self.version,
            });
        }
        let mut round = 0;
        for (at, turn) in self.turns.iter().enumerate() {
            check_turn(at as u64, turn, &mut round)?;
        }
        let held = self.turns.len() as u64;
        if let Some((at, id)) = self
            .promoted
            .iter()
            .enumerate()
            .find(|&(_, &id)| id >= held)
        {
            return Err(field(
                &format!("promoted[{at}]"),
                &format!("turn {id} is not in the conversation, which has {held}"),
            ));
        }
        Ok(())
    }
}

fn field(field: &str, why: &str) -> ImportError {
    ImportError::Field {
        field: field.to_string(),
        why: why.to_string(),
    }
}

fn turn_error(turn: u64, field: impl fmt::Display, why: impl fmt::Display) -> ImportError {
    ImportError::Turn {
        turn,
        field: field.to_string(),
        why: why.to_string(),
    }
}

/// `fields` read as a `T`, its list `key` read item by item with `item`, each
/// by its place, and handed to `set`: so what is wrong is named where it is,
/// by `error` given its path within `fields` -- empty for `fields` itself --
/// and why.
fn with_list<T: serde::de::DeserializeOwned, I>(
    mut fields: Map<String, Value>,
    key: &str,
    item: impl Fn(usize, Value) -> Result<I, ImportError>,
    error: impl Fn(&str, String) -> ImportError,
    set: impl FnOnce(&mut T, Vec<I>),
) -> Result<T, ImportError> {
    let items = match fields.remove(key) {
        Some(Value::Array(items)) => items,
        Some(_) => return Err(error(key, "is not a list".to_string())),
        None => return Err(error(key, "is missing".to_string())),
    };
    let items = items
        .into_iter()
        .enumerate()
        .map(|(at, value)| item(at, value))
        .collect::<Result<Vec<_>, _>>()?;
    fields.insert(key.to_string(), Value::Array(Vec::new()));
    let mut parent: T =
        serde_json::from_value(Value::Object(fields)).map_err(|err| error("", err.to_string()))?;
    set(&mut parent, items);
    Ok(parent)
}

/// Turn `at`, read on its own, and each of its parts on its own, so an error
/// names where it is.
fn parse_turn(at: u64, value: Value) -> Result<Turn, ImportError> {
    let Value::Object(fields) = value else {
        return Err(turn_error(at, "", "is not an object"));
    };
    with_list(
        fields,
        "messages",
        |m, message| parse_message(at, m, message),
        |path, why| turn_error(at, path, why),
        |turn: &mut Turn, messages| turn.messages = messages,
    )
}

fn parse_message(at: u64, m: usize, value: Value) -> Result<Message, ImportError> {
    let here = format!("messages[{m}]");
    let Value::Object(fields) = value else {
        return Err(turn_error(at, &here, "is not an object"));
    };
    with_list(
        fields,
        "parts",
        |p, part| {
            serde_json::from_value::<Part>(part)
                .map_err(|err| turn_error(at, format!("{here}.parts[{p}]"), err))
        },
        |path, why| {
            let path = if path.is_empty() {
                here.clone()
            } else {
                format!("{here}.{path}")
            };
            turn_error(at, path, why)
        },
        |message: &mut Message, parts| message.parts = parts,
    )
}

/// Check turn `at`, the turn before it ending round `round`, which this moves
/// on to `turn`'s.
fn check_turn(at: u64, turn: &Turn, round: &mut u32) -> Result<(), ImportError> {
    if turn.id != at {
        return Err(turn_error(
            at,
            "id",
            format!("is {}, where the turn at {at} must be {at}", turn.id),
        ));
    }
    if turn.round == 0 || turn.round < *round {
        return Err(turn_error(
            at,
            "round",
            format!(
                "is {}, where rounds count from 1 and the turn before it was in round {round}",
                turn.round
            ),
        ));
    }
    let opens = turn.round != *round;
    *round = turn.round;
    let Some(first) = turn.messages.first() else {
        return Err(turn_error(at, "messages", "is empty"));
    };
    match (opens, first.role) {
        (true, Role::User) | (false, Role::Assistant) => {}
        (true, _) => {
            return Err(turn_error(
                at,
                "messages[0].role",
                "a round's first turn begins with the round's opening, on the user's side",
            ));
        }
        (false, _) => {
            return Err(turn_error(
                at,
                "messages[0].role",
                "a turn after a round's first begins with the model's reply",
            ));
        }
    }
    let mut calls: Vec<(&str, bool)> = Vec::new();
    let mut answered: Vec<(&str, bool)> = Vec::new();
    for (m, message) in turn.messages.iter().enumerate() {
        for (p, part) in message.parts.iter().enumerate() {
            let at_part = || format!("messages[{m}].parts[{p}]");
            let holds = matches!(
                (message.role, part),
                (_, Part::Text(_) | Part::Unsupported(_))
                    | (Role::Assistant, Part::ToolCall(_) | Part::Opaque(_))
                    | (Role::User, Part::ToolResult(_))
            );
            if !holds {
                return Err(turn_error(
                    at,
                    at_part(),
                    format!("a {:?} message holds no part of this type", message.role),
                ));
            }
            match part {
                Part::ToolCall(call) => {
                    if call.id.is_empty() {
                        return Err(turn_error(at, format!("{}.id", at_part()), "is empty"));
                    }
                    if call.name.is_empty() {
                        return Err(turn_error(at, format!("{}.name", at_part()), "is empty"));
                    }
                    calls.push((&call.id, call.issued));
                }
                Part::ToolResult(result) => {
                    if !calls.contains(&(result.call.as_str(), result.issued)) {
                        return Err(turn_error(
                            at,
                            format!("{}.call", at_part()),
                            format!(
                                "answers {:?}, which no call before it in the turn made",
                                result.call
                            ),
                        ));
                    }
                    if result.name.is_empty() {
                        return Err(turn_error(at, format!("{}.name", at_part()), "is empty"));
                    }
                    answered.push((&result.call, result.issued));
                }
                _ => {}
            }
        }
    }
    if let Some((id, _)) = calls.iter().find(|call| !answered.contains(call)) {
        return Err(turn_error(
            at,
            "messages",
            format!("tool call {id:?} has no result in its turn"),
        ));
    }
    Ok(())
}

#[cfg(test)]
#[path = "history_tests.rs"]
mod history_tests;
