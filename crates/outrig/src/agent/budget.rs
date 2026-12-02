//! What one model call may carry, and a conservative guess at what a message
//! costs.
//!
//! A model's window holds a request and its reply together. So a call's
//! **room** is the window, less a reserve for the reply, less what every call
//! carries whatever the conversation says: the system prompt and the tool
//! definition. What of the conversation a call is sent has to fit in that room,
//! and it has to be decided before the call, since a provider's report of what
//! a request cost arrives only after it has been accepted or refused
//! (`plan/phase/0003-python/history.md`).
//!
//! The window is the candidate's `context-window`; when it names none, the one
//! its provider reported when asked (`window`); and when the provider reported
//! none, [`ASSUMED_CONTEXT_WINDOW`] with a warning that says why. It is never
//! inferred from the model's identifier: a guess that looks like knowledge is
//! the failure this avoids.
//!
//! There is no tokenizer here, and each provider counts differently, so tokens
//! are estimated from the serialized message: a token for every
//! [`BYTES_PER_TOKEN`] ASCII bytes, and one for every other character. That
//! rule is a starting point, not a bound. It over-counts code and prose on some
//! tokenizers and under-counts them on others -- a request to Claude Opus 5 was
//! reported at about 11% more than the rule estimated it -- and text that
//! tokenizes densely, such as hex or base64, costs more again.
//!
//! So a candidate's estimate is scaled by what its own provider has reported
//! ([`Scale`]): the ratio of the input tokens its latest answered call was
//! reported at to what the rule estimated for that call, and never less than
//! the rule. A candidate that has not answered is held to the rule alone, and
//! one candidate's ratio says nothing of another's, since their tokenizers can
//! differ. A scale never refuses a prompt the rule admits: the reply's reserve
//! gives way first ([`Budget::making_room_for`]).
//!
//! A provider's own limit can be below the window all the same -- a gateway
//! in front of a model that caps what it forwards, or a row whose
//! `context-window` is more than the model takes -- and it says so only by
//! rejecting a request. That rejection is the one thing it teaches: the
//! candidate is held from then on to a window below the request it rejected
//! ([`Budget::rejected_at`], [`Calibration::reject`]), and the call is sent
//! again smaller.

use std::io;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};

use rig::completion::message::{Api, AssistantContent, AssistantMessage, Native};
use rig::completion::{Message, Usage};

use super::resolve::{LlmResolveError, ResolvedCandidate, ResolvedProvider};
use crate::config::{ApiStyle, RoleAlternation};
use crate::harness::event::{Omission, WindowSource};

/// The window a model is held to when its row names none and its provider
/// reports none. Below the window of every current hosted model this loop is
/// meant for, so a call is rarely refused for its size; a model with a larger
/// window is sent less than it could take until its provider reports it or its
/// row says so.
pub(crate) const ASSUMED_CONTEXT_WINDOW: u32 = 128_000;

/// The reply's reserve when no output-token ceiling is sent -- an OpenAI-style
/// provider whose model sets no `max-tokens` -- so the provider's own default
/// governs, and nothing here knows it.
pub(crate) const DEFAULT_REPLY_RESERVE: u32 = 8_192;

/// The least room a call can have and still be worth starting a session for.
pub(crate) const MIN_ROOM: u64 = 1_024;

/// The least a reply's ceiling is lowered to, by [`Budget::making_room_for`]: a
/// ceiling of nothing gets an answer of nothing, which a retry repeats.
pub(crate) const MIN_REPLY: u32 = 1_024;

/// How many ASCII bytes are counted as one token. Code and English run nearer
/// four.
const BYTES_PER_TOKEN: u64 = 3;

/// What a provider adds to a request that offers tools, beyond the definitions
/// themselves: Anthropic documents a few hundred tokens of its own system
/// prompt for tool use.
const TOOL_USE_OVERHEAD: u64 = 512;

/// What the rule's estimate of a request is multiplied by to be held against
/// the window, in thousandths: how far a provider's own count of its requests
/// has run over the rule's. 1.0 is the rule as it stands.
///
/// Never below the rule, and never above [`Scale::MAX`]: the rule counts a
/// token per [`BYTES_PER_TOKEN`] ASCII bytes and no tokenizer counts more than a
/// token per byte, so a larger ratio is a report that means something else.
/// Believing one could leave a call no room for its own prompt, and with no call
/// made there would be no report to correct it. [`Budget::making_room_for`]
/// guards a call to a window a smaller scale can still fill the same way.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Scale(u64);

/// The unit of [`Scale`].
const THOUSANDTHS: u64 = 1_000;

impl Scale {
    /// The rule as it stands.
    pub(crate) const RULE: Scale = Scale(THOUSANDTHS);

    const MAX: Scale = Scale(BYTES_PER_TOKEN * THOUSANDTHS);

    /// The scale a request reported at `reported` input tokens, where the rule
    /// estimated `estimate`, calls for.
    pub(crate) fn observed(reported: u64, estimate: u64) -> Scale {
        let thousandths = reported.saturating_mul(THOUSANDTHS).div_ceil(estimate);
        Scale(thousandths.clamp(Self::RULE.0, Self::MAX.0))
    }

    /// The rule's tokens that fit in `provider` tokens of the provider's own.
    fn fits_in(self, provider: u64) -> u64 {
        provider.saturating_mul(THOUSANDTHS) / self.0
    }

    /// The provider's tokens that `rule` tokens of the rule's come to.
    fn of(self, rule: u64) -> u64 {
        rule.saturating_mul(self.0).div_ceil(THOUSANDTHS)
    }

    /// The largest scale at which `rule` tokens of the rule's still fit in
    /// `window` tokens of the provider's own, though not below the rule.
    fn fitting(window: u64, rule: u64) -> Scale {
        Scale((window.saturating_mul(THOUSANDTHS) / rule).max(Self::RULE.0))
    }

    /// As a multiple of the rule's estimate.
    pub(crate) fn ratio(self) -> f64 {
        self.0 as f64 / THOUSANDTHS as f64
    }
}

/// What one candidate's provider has been seen to count, and to take: the
/// [`Scale`] of its latest answered call, and the window it was held to once
/// it rejected a request as over its input limit.
#[derive(Debug)]
pub(crate) struct Calibration {
    scale: AtomicU64,
    /// In the provider's tokens; `u32::MAX`, which no window reaches, until a
    /// request has been rejected.
    limit: AtomicU32,
}

impl Default for Calibration {
    fn default() -> Self {
        Self {
            scale: AtomicU64::new(Scale::RULE.0),
            limit: AtomicU32::new(u32::MAX),
        }
    }
}

impl Calibration {
    /// The scale the candidate's next call is held to.
    pub(crate) fn get(&self) -> Scale {
        Scale(self.scale.load(Ordering::Relaxed))
    }

    /// The window the candidate's next call is held to in place of its own,
    /// once its provider has rejected a request: see [`Budget::limited`].
    pub(crate) fn limit(&self) -> Option<u32> {
        match self.limit.load(Ordering::Relaxed) {
            u32::MAX => None,
            limit => Some(limit),
        }
    }

    /// The provider rejected a request as over its input limit: hold the
    /// candidate to `window` from here, unless it is held lower already. A
    /// limit only lowers; what a provider refused once it refuses again.
    pub(crate) fn reject(&self, window: u32) {
        self.limit.fetch_min(window, Ordering::Relaxed);
    }

    /// An answered call whose request the provider reported at `reported`
    /// input tokens, and the rule estimated at `estimate`. The latest call
    /// replaces the one before: consecutive views are nearly the same text, so
    /// it is the best guide to the next, and a dense turn that leaves the view
    /// stops costing room. A call that reported nothing, or estimated nothing,
    /// says nothing.
    pub(crate) fn learn(&self, reported: u64, estimate: u64) {
        if reported == 0 || estimate == 0 {
            return;
        }
        self.scale
            .store(Scale::observed(reported, estimate).0, Ordering::Relaxed);
    }
}

/// One candidate's allowance: what a model call to it may carry, the
/// output-token ceiling the call carries, and the protocol it is carried in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Budget {
    /// The candidate's `[models.<name>]` row.
    pub(crate) model: String,
    /// The `[providers.<name>]` row that model row names.
    pub(crate) provider: String,
    /// The model identifier its requests name.
    pub(crate) identifier: String,
    /// The whole window, in tokens.
    pub(crate) window: u32,
    /// Where `window` came from.
    pub(crate) window_source: WindowSource,
    /// Tokens held back for the reply.
    pub(crate) reserve: u32,
    /// What every call carries besides the conversation: the system prompt and
    /// the tool definitions, estimated.
    pub(crate) overhead: u64,
    /// What the estimate of a call's whole request is multiplied by to be held
    /// against the window.
    pub(crate) scale: Scale,
    /// The output-token ceiling a call to this candidate carries on the wire:
    /// the configured one, filled in or lowered to what the model publishes, or
    /// `None` when none is sent.
    pub(crate) max_tokens: Option<u32>,
    /// The protocol the candidate's provider speaks, which settles what it can
    /// be sent of replies other providers wrote.
    pub(crate) wire: Wire,
    /// Whether the provider requires the user's and the model's turns to
    /// alternate, which settles what a call to it can be sent of a
    /// conversation cut between turns.
    pub(crate) alternation: RoleAlternation,
    /// Whether calls go through the candidate's model built not to ask
    /// Anthropic's API for `drop_block`, its endpoint having refused that: a
    /// provider of another name to rig ([`UNBOUND`]), which takes back no
    /// thinking written through the model that asks, nor gives that model any.
    pub(crate) unbound: bool,
}

/// Which provider's protocol a candidate speaks, for what a call to it can
/// carry of a conversation other models wrote.
///
/// Reasoning is the part that does not travel ([`Target::judge`]). rig sends a
/// reply's reasoning back as reasoning only to the exact model that wrote it --
/// the same wire format, provider and model identifier, its `origin` -- and to
/// any other as plain text in the model's own turn, which says the model's
/// thinking aloud as if it had said it. So a call is sent the reasoning of the
/// model it goes to, and nothing of any other's. Within that, Anthropic's API
/// takes a thinking block back only with the signature it was signed with --
/// rig keeps it in the block's provider item (`Reasoning::native`) -- and not
/// once a change to what came before made it stale; and a Responses candidate
/// takes a reasoning item only with its `encrypted_content`, which `store:
/// false` needs to replay it, only from the row that wrote it, since the
/// ciphertext is bound to that row's account, and never from a conversation an
/// earlier session wrote, whose account this one cannot verify.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Wire {
    ChatCompletions,
    Responses,
    Messages,
}

/// The wire format whose provider items carry Anthropic's thinking signatures.
const ANTHROPIC_API: Api = Api::from_static("anthropic.messages");

/// The wire format whose reasoning items carry `encrypted_content`.
const RESPONSES_API: Api = Api::from_static("openai.responses");

/// The wire format of Chat Completions.
const CHAT_API: Api = Api::from_static("openai.chat");

/// rig's name for the provider of an Anthropic candidate's model built not to
/// ask for `drop_block`: Anthropic's own, renamed, so rig does not ask.
pub(crate) const UNBOUND: &str = "anthropic-unbound";

/// Which model wrote a reply, as far as judging what of it a call is sent
/// needs: its protocol, its provider as rig names it, its `[models.<name>]`
/// row (empty when it is not known), the identifier its request named, and
/// whether an earlier session wrote it.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Writer<'a> {
    /// `None` for a wire format none of these is.
    pub(crate) wire: Option<Wire>,
    pub(crate) vendor: &'a str,
    pub(crate) model: &'a str,
    pub(crate) identifier: &'a str,
    pub(crate) imported: bool,
}

/// The model a call goes to: its protocol, its `[models.<name>]` row, the
/// identifier its requests name, and whether it goes through the model built
/// not to ask for `drop_block`.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Target<'a> {
    pub(crate) wire: Wire,
    pub(crate) model: &'a str,
    pub(crate) identifier: &'a str,
    pub(crate) unbound: bool,
}

impl Target<'_> {
    /// Whether a call to this model can be sent `part` of a reply `writer`
    /// wrote, in a turn whose thinking is `stale`: bound to a conversation a
    /// later call changed what came before it in, which Anthropic refuses.
    /// `Err` says why not. Text, tool calls and anything but reasoning and a
    /// provider's own items always go.
    pub(crate) fn judge(
        self,
        part: &AssistantContent,
        writer: Option<Writer<'_>>,
        stale: bool,
    ) -> Result<(), Omission> {
        let native = match part {
            AssistantContent::Reasoning(reasoning) => reasoning.native.as_ref(),
            AssistantContent::Opaque(opaque) if !opaque.replay => {
                return Err(Omission::NotReplayed);
            }
            AssistantContent::Opaque(_) => None,
            _ => return Ok(()),
        };
        let reasoning = matches!(part, AssistantContent::Reasoning(_));
        let writer = writer.ok_or(Omission::UnknownOrigin)?;
        if writer.wire != Some(self.wire) {
            return Err(Omission::OtherProvider);
        }
        if writer.identifier != self.identifier {
            return Err(Omission::OtherModel);
        }
        if writer.vendor != self.vendor() {
            return Err(Omission::OtherVendor);
        }
        let blob = |wire: Wire| native.is_some_and(|native| wire.has_blob(native));
        match self.wire {
            Wire::Messages if reasoning && !blob(Wire::Messages) => Err(Omission::Unsigned),
            Wire::Messages if reasoning && stale => Err(Omission::Stale),
            Wire::Responses if writer.imported => Err(Omission::OtherSession),
            // The ciphertext is bound to the account that wrote it, which rig
            // does not compare: two rows can share a model identifier and
            // answer for different accounts.
            Wire::Responses if writer.model != self.model => Err(Omission::OtherRow),
            Wire::Responses if reasoning && !blob(Wire::Responses) => Err(Omission::Unsigned),
            _ => Ok(()),
        }
    }

    /// The provider, as rig names it, a call to this model goes through, and
    /// which rig compares a reply's `origin` with to replay it as the model's
    /// own.
    fn vendor(self) -> &'static str {
        if self.unbound {
            UNBOUND
        } else {
            self.wire.vendor()
        }
    }
}

impl Wire {
    const ALL: [Wire; 3] = [Wire::ChatCompletions, Wire::Responses, Wire::Messages];

    /// The wire format rig names this protocol's replies by, in their `origin`.
    pub(crate) fn api(self) -> Api {
        match self {
            Wire::ChatCompletions => CHAT_API,
            Wire::Responses => RESPONSES_API,
            Wire::Messages => ANTHROPIC_API,
        }
    }

    /// The protocol of the wire format rig names `api`, if it is one of these.
    pub(crate) fn of_api(api: &Api) -> Option<Wire> {
        Self::ALL.into_iter().find(|wire| &wire.api() == api)
    }

    /// The provider, as rig names it, of the models a candidate of this
    /// protocol is built on -- rig's own Anthropic and OpenAI clients -- which
    /// rig records each reply's `origin` under.
    pub(crate) fn vendor(self) -> &'static str {
        match self {
            Wire::ChatCompletions | Wire::Responses => rig::providers::openai::PROVIDER_NAME,
            Wire::Messages => rig::providers::anthropic::PROVIDER_NAME,
        }
    }

    /// The `style` the configuration spells this protocol as, which an
    /// exported conversation names its models' protocols by.
    pub(crate) fn style(self) -> &'static str {
        match self {
            Wire::ChatCompletions => ApiStyle::ChatCompletions,
            Wire::Responses => ApiStyle::Responses,
            Wire::Messages => ApiStyle::Messages,
        }
        .as_str()
    }

    /// The protocol the configuration spells `style`, if it is one.
    pub(crate) fn of_style(style: &str) -> Option<Wire> {
        Self::ALL.into_iter().find(|wire| wire.style() == style)
    }

    /// Whether the item holds this protocol's reasoning signature. Read the
    /// wire item rather than Rig's `blob_slot`: imported conversations carry
    /// the provider JSON, not Rig's reply-fold metadata.
    fn has_blob(self, native: &Native) -> bool {
        let keys: &[&str] = match self {
            Wire::Messages => &["signature", "data"],
            Wire::Responses => &["encrypted_content"],
            Wire::ChatCompletions => &[],
        };
        keys.iter().any(|key| {
            native
                .item
                .get(key)
                .and_then(serde_json::Value::as_str)
                .is_some_and(|blob| !blob.is_empty())
        })
    }

    /// The protocol whose provider items `native` is one of: Anthropic's,
    /// Responses', or Chat Completions' for an item of neither.
    pub(crate) fn of_native(native: Option<&Native>) -> Wire {
        match native {
            Some(native) if Wire::Messages.has_blob(native) => Wire::Messages,
            Some(native) if Wire::Responses.has_blob(native) => Wire::Responses,
            _ => Wire::ChatCompletions,
        }
    }

    /// The input tokens a call in this protocol was reported to have cost, from
    /// `usage`. rig normalizes every provider's `input_tokens` to the whole
    /// prompt -- for Anthropic, what was read from and written to its cache
    /// included, which the request carried all the same -- so both protocols
    /// read the one counter. `None` is a count nobody gave, and reads as zero,
    /// which [`Calibration`] ignores.
    pub(crate) fn reported_input(self, usage: &Usage) -> u64 {
        let _ = self;
        usage.input_tokens.unwrap_or(0)
    }
}

impl Budget {
    /// The allowance for `candidate`, whose replies are held to `max_tokens` --
    /// the ceiling that reaches the wire, which is not always the one
    /// configured -- on calls that each carry `overhead` besides the
    /// conversation.
    ///
    /// The reserve is the reply's ceiling when there is one. Against a window
    /// the row does not set it is at most a quarter of it: that ceiling was
    /// chosen against the model's whole window, and a window that was assumed,
    /// or that a provider reported as its input limit, can be smaller, which
    /// would leave a call no room for a full-size tool result.
    pub(crate) fn new(
        candidate: &ResolvedCandidate,
        max_tokens: Option<u32>,
        overhead: u64,
    ) -> Result<Budget, LlmResolveError> {
        // Never from `candidate.model_identifier`: see the module header.
        let (window, window_source) = match (candidate.context_window, &candidate.reported_window) {
            (Some(window), _) => (window, WindowSource::Configured),
            (None, Some(Ok(window))) => (*window, WindowSource::Provider),
            (None, _) => (ASSUMED_CONTEXT_WINDOW, WindowSource::Assumed),
        };
        let quarter = window / 4;
        let reserve = match (max_tokens, window_source) {
            (Some(ceiling), WindowSource::Configured) => ceiling,
            (Some(ceiling), _) => ceiling.min(quarter),
            (None, _) => DEFAULT_REPLY_RESERVE.min(quarter),
        };
        let budget = Budget {
            model: candidate.model_name.clone(),
            provider: candidate.provider_name.clone(),
            identifier: candidate.model_identifier.clone(),
            window,
            window_source,
            reserve,
            overhead,
            scale: Scale::RULE,
            max_tokens,
            wire: match candidate.provider {
                ResolvedProvider::ChatCompletions { .. } => Wire::ChatCompletions,
                ResolvedProvider::Responses { .. } => Wire::Responses,
                ResolvedProvider::Messages { .. } => Wire::Messages,
            },
            alternation: candidate.provider.role_alternation(),
            unbound: false,
        };
        if budget.room() < MIN_ROOM {
            return Err(LlmResolveError::WindowTooSmall(budget));
        }
        if window_source == WindowSource::Assumed {
            let unreported = match &candidate.reported_window {
                Some(Err(why)) => format!(", and its provider reported none ({why})"),
                _ => String::new(),
            };
            tracing::warn!(
                "[models.{model}] sets no context-window{unreported}, so each model call is held \
                 to an assumed {window}-token window, {reserve} of it reserved for the reply. Set \
                 [models.{model}].context-window to the model's own window: a larger one lets \
                 each call carry more of the conversation.",
                model = budget.model,
            );
        }
        Ok(budget)
    }

    /// The model a call held to this allowance goes to.
    pub(crate) fn target(&self) -> Target<'_> {
        Target {
            wire: self.wire,
            model: &self.model,
            identifier: &self.identifier,
            unbound: self.unbound,
        }
    }

    /// What of the conversation one call may carry, in the rule's tokens: the
    /// whole request, scaled, has to fit in the window less the reply's reserve.
    pub(crate) fn room(&self) -> u64 {
        self.room_at(self.scale)
    }

    fn room_at(&self, scale: Scale) -> u64 {
        let request = u64::from(self.window).saturating_sub(u64::from(self.reserve));
        scale.fits_in(request).saturating_sub(self.overhead)
    }

    /// This allowance for a call whose estimate is multiplied by `scale`.
    pub(crate) fn scaled(&self, scale: Scale) -> Budget {
        Budget {
            scale,
            ..self.clone()
        }
    }

    /// This allowance held to `limit` in place of its window, when that is
    /// less: the window its provider has been held to since it rejected a
    /// request ([`Calibration::reject`]). As with any window the row did not
    /// set, the reserve is at most a quarter of it, since the ceiling was
    /// chosen against the model's whole window. Unlike an assumed window, the
    /// ceiling comes down with the reserve: a provider may count the reply's
    /// ceiling with the request against the limit it enforces -- Anthropic's
    /// "input length and `max_tokens` exceed context limit" -- and a ceiling
    /// left above the reserve would have the same request rejected again.
    pub(crate) fn limited(&self, limit: Option<u32>) -> Budget {
        match limit {
            Some(window) if window < self.window => {
                let reserve = self.reserve.min(window / 4);
                Budget {
                    window,
                    window_source: WindowSource::Rejected,
                    reserve,
                    max_tokens: self.max_tokens.map(|ceiling| ceiling.min(reserve)),
                    ..self.clone()
                }
            }
            _ => self.clone(),
        }
    }

    /// The window to hold this allowance's candidate to, once its provider
    /// rejected a request the rule estimated at `estimate` -- the whole
    /// request, overhead included -- as over its input limit, naming `limit`
    /// in its reply when it did. Of the allowance the request was assembled
    /// at: its scale is what the request's size is read at, and a view may
    /// have sent the call under the candidate's ([`Budget::making_room_for`]).
    ///
    /// Always below the window the call was held to, so a request rejected
    /// again is sent smaller again. The limit the provider named is taken
    /// when it is below that window: a request just over it is then held to
    /// the provider's own limit in one step, rather than to a guess under it.
    /// Otherwise -- no limit named, or one at or above the window, which the
    /// provider counts differently than the rule -- a quarter below the
    /// request: with the reserve a quarter of the window, the next request is
    /// at most nine sixteenths of the one rejected.
    pub(crate) fn rejected_at(&self, estimate: u64, limit: Option<u64>) -> u32 {
        let window = u64::from(self.window);
        let refused = self.scale.of(estimate);
        let below = refused - refused / 4;
        let lowered = match limit {
            Some(limit) if limit < window => limit,
            _ => below,
        };
        // Below the window, which is a `u32`; the request was held to it.
        u32::try_from(lowered.min(window)).expect("at most the window")
    }

    /// This allowance for a call whose prompt, which the call cannot be sent
    /// without, is `prompt` tokens of the rule's: as it stands, unless its scale
    /// would refuse a prompt the rule admits.
    ///
    /// A scale can take all the room a call has: a system prompt its provider
    /// counts at half again the rule's estimate may leave the window less than
    /// the reserve beside it. A call that is not made reports nothing to correct
    /// the scale with, so the reply gives way. The window holds the request as
    /// the provider counts it and the reply together, so the reserve, and the
    /// ceiling sent with it, are lowered to what the request leaves, though not
    /// below [`MIN_REPLY`]. If not even that leaves the room, the scale is cut
    /// back to the one that does: it was learned from some other request, and
    /// this one is the only way to learn it again. What the rule refuses is
    /// still refused.
    pub(crate) fn making_room_for(&self, prompt: u64) -> Budget {
        if self.room() >= prompt || self.room_at(Scale::RULE) < prompt {
            return self.clone();
        }
        let window = u64::from(self.window);
        let reply = self.reserve.min(MIN_REPLY);
        let carried = self.overhead.saturating_add(prompt);
        let scale = self.scale.min(Scale::fitting(
            window.saturating_sub(u64::from(reply)),
            carried,
        ));
        let reserve = u32::try_from(window.saturating_sub(scale.of(carried)))
            .map_or(self.reserve, |left| self.reserve.min(left));
        Budget {
            scale,
            reserve,
            // A ceiling above the reserve, because the window is assumed to be
            // smaller than the model's own, goes down only with the reserve.
            max_tokens: if reserve < self.reserve {
                self.max_tokens.map(|ceiling| ceiling.min(reserve))
            } else {
                self.max_tokens
            },
            ..self.clone()
        }
    }

    /// An allowance with `room` tokens for the conversation, for tests that
    /// size a view by the estimates of the turns in it.
    #[cfg(test)]
    pub(crate) fn with_room(model: &str, room: u64) -> Budget {
        Budget {
            model: model.to_string(),
            provider: "p".to_string(),
            identifier: model.to_string(),
            window: u32::try_from(room).expect("a test's room fits a window"),
            window_source: WindowSource::Configured,
            reserve: 0,
            overhead: 0,
            scale: Scale::RULE,
            max_tokens: None,
            wire: Wire::ChatCompletions,
            alternation: RoleAlternation::Relaxed,
            unbound: false,
        }
    }

    /// This allowance for a model whose requests name `identifier`.
    #[cfg(test)]
    pub(crate) fn identified(self, identifier: &str) -> Budget {
        Budget {
            identifier: identifier.to_string(),
            ..self
        }
    }

    /// This allowance for a provider that requires the user's and the model's
    /// turns to alternate.
    #[cfg(test)]
    pub(crate) fn strict(self) -> Budget {
        Budget {
            alternation: RoleAlternation::Strict,
            ..self
        }
    }
}

/// Why `budget` leaves too little room for a round, and what to change.
pub(crate) fn too_small(budget: &Budget) -> String {
    let Budget {
        model,
        window,
        window_source,
        reserve,
        overhead,
        ..
    } = budget;
    let source = match window_source {
        WindowSource::Configured => "",
        WindowSource::Provider => " (reported by its provider)",
        WindowSource::Assumed => " (assumed)",
        WindowSource::Rejected => " (lowered after its provider rejected a larger request)",
    };
    format!(
        "model {model:?}: a {window}-token context window{source} leaves about {} tokens for the \
         conversation after {reserve} reserved for the reply and about {overhead} for the system \
         prompt and tool definition, and a round needs at least {MIN_ROOM}. Set \
         [models.{model}].context-window to the model's whole window, or lower max-tokens",
        budget.room()
    )
}

/// A candidate on an OpenAI-style provider named `model`, with `context_window`,
/// for tests that build budgets from one.
#[cfg(test)]
pub(crate) fn candidate(model: &str, context_window: Option<u32>) -> ResolvedCandidate {
    use super::resolve::ResolvedProvider;
    ResolvedCandidate {
        model_name: model.into(),
        model_identifier: model.into(),
        provider_name: "p".into(),
        provider: ResolvedProvider::ChatCompletions {
            base_url: "http://127.0.0.1:1".into(),
            api_key: "k".into(),
            request_timeout_secs: None,
            retry_budget_secs: None,
            role_alternation: RoleAlternation::Relaxed,
        },
        max_tokens: None,
        context_window,
        reported_window: None,
    }
}

/// What every call carries besides the conversation: `preamble`, and the tool
/// definitions described by `tools` (each a name, a description, and a
/// parameter schema, as text).
pub(crate) fn overhead<'a>(preamble: &str, tools: impl IntoIterator<Item = &'a str>) -> u64 {
    let tools: u64 = tools.into_iter().map(text_tokens).sum();
    text_tokens(preamble) + tools + TOOL_USE_OVERHEAD
}

/// The estimated tokens of `messages`, as the JSON they serialize to.
///
/// A model's reply is counted without its provider items: rig keeps each
/// block's item beside its text (`native`), and a wire sends one or the other,
/// never both, so counting the message as stored would count a reply twice.
pub(crate) fn tokens<'a>(messages: impl IntoIterator<Item = &'a Message>) -> u64 {
    let mut count = Count::default();
    for message in messages {
        // Streamed rather than rendered: a tool result can be a quarter of a
        // megabyte, and only its length is wanted. Writing to a counter cannot
        // fail, and a message that will not serialize is counted as far as it
        // got.
        match message {
            Message::Assistant(turn) => {
                let canonical = AssistantMessage::new(
                    turn.content
                        .iter()
                        .map(AssistantContent::canonical)
                        .collect(),
                );
                let _ = serde_json::to_writer(&mut count, &canonical);
            }
            message => {
                let _ = serde_json::to_writer(&mut count, message);
            }
        }
    }
    count.tokens()
}

/// The estimated tokens of `text`.
pub(crate) fn text_tokens(text: &str) -> u64 {
    let mut count = Count::default();
    count.add(text.as_bytes());
    count.tokens()
}

/// ASCII bytes and other characters, counted apart: a character outside ASCII
/// is a token or more on every tokenizer, where its two to four bytes would
/// count as one or less.
#[derive(Default)]
struct Count {
    ascii: u64,
    other: u64,
}

impl Count {
    fn add(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            if byte.is_ascii() {
                self.ascii += 1;
            } else if byte >= 0xC0 {
                // A lead byte: one per character. Continuation bytes are
                // 0x80..0xC0 and are not counted.
                self.other += 1;
            }
        }
    }

    fn tokens(&self) -> u64 {
        self.ascii.div_ceil(BYTES_PER_TOKEN) + self.other
    }
}

impl io::Write for Count {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.add(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use tracing::Level;

    use super::*;
    use crate::process::process_tests::with_captured_tracing_at;

    #[test]
    fn the_reserve_is_the_ceiling_on_the_wire_or_a_quarter_of_a_guess() {
        let configured = Budget::new(&candidate("m", Some(200_000)), Some(64_000), 100).unwrap();
        assert_eq!(
            (
                configured.window,
                configured.window_source,
                configured.reserve
            ),
            (200_000, WindowSource::Configured, 64_000)
        );
        assert_eq!(configured.room(), 200_000 - 64_000 - 100);

        let assumed = Budget::new(&candidate("m", None), Some(64_000), 100).unwrap();
        assert_eq!(
            (assumed.window, assumed.window_source, assumed.reserve),
            (
                ASSUMED_CONTEXT_WINDOW,
                WindowSource::Assumed,
                ASSUMED_CONTEXT_WINDOW / 4
            )
        );
        let small_ceiling = Budget::new(&candidate("m", None), Some(4_096), 100).unwrap();
        assert_eq!(small_ceiling.reserve, 4_096);

        let unsent = Budget::new(&candidate("m", Some(16_000)), None, 100).unwrap();
        assert_eq!(unsent.reserve, 4_000, "a quarter of a small window");
        let unsent = Budget::new(&candidate("m", None), None, 100).unwrap();
        assert_eq!(unsent.reserve, DEFAULT_REPLY_RESERVE);
    }

    /// What a provider reported is the window when the row sets none, and only
    /// then; a report that is not a number leaves the assumption.
    #[test]
    fn a_reported_window_is_the_window_only_when_the_row_sets_none() {
        let mut reported = candidate("m", None);
        reported.reported_window = Some(Ok(1_000_000));
        let budget = Budget::new(&reported, Some(128_000), 100).unwrap();
        assert_eq!(
            (budget.window, budget.window_source, budget.reserve),
            (1_000_000, WindowSource::Provider, 128_000)
        );
        assert_eq!(budget.room(), 1_000_000 - 128_000 - 100);

        // The reserve is held to a quarter of a window the row did not set,
        // whoever set it.
        let budget = Budget::new(&reported, Some(900_000), 100).unwrap();
        assert_eq!(budget.reserve, 250_000);

        let mut set = candidate("m", Some(200_000));
        set.reported_window = Some(Ok(1_000_000));
        let budget = Budget::new(&set, Some(64_000), 100).unwrap();
        assert_eq!(
            (budget.window, budget.window_source),
            (200_000, WindowSource::Configured),
            "the row's own window wins"
        );

        let mut unreported = candidate("m", None);
        unreported.reported_window = Some(Err("HTTP 404".to_string()));
        let budget = Budget::new(&unreported, Some(64_000), 100).unwrap();
        assert_eq!(
            (budget.window, budget.window_source),
            (ASSUMED_CONTEXT_WINDOW, WindowSource::Assumed)
        );
    }

    /// The warning for a window nothing set says whether the provider was
    /// asked and why it gave none; a window the provider reported warns of
    /// nothing, and one too small for a round says whose it is.
    #[test]
    fn what_is_said_of_a_window_names_where_it_came_from() {
        let warned = |reported: Option<Result<u32, String>>| {
            let mut candidate = candidate("m", None);
            candidate.reported_window = reported;
            with_captured_tracing_at(Level::WARN, async {
                Budget::new(&candidate, Some(4_096), 100).expect("room for a round")
            })
            .1
        };
        let logged = warned(Some(Err("HTTP 404".to_string())));
        assert!(
            logged.contains(
                "[models.m] sets no context-window, and its provider reported none (HTTP 404), \
                 so each model call is held to an assumed 128000-token window"
            ),
            "{logged}"
        );
        let logged = warned(None);
        assert!(
            logged.contains("[models.m] sets no context-window, so each model call is held to"),
            "{logged}"
        );
        assert!(!logged.contains("reported none"), "{logged}");
        assert_eq!(
            warned(Some(Ok(1_000_000))),
            "",
            "a reported window warns of nothing"
        );

        let mut reported = candidate("m", None);
        reported.reported_window = Some(Ok(1_500));
        let text = Budget::new(&reported, Some(1_000), 1_000)
            .unwrap_err()
            .to_string();
        assert!(
            text.contains("a 1500-token context window (reported by its provider) leaves"),
            "{text}"
        );
        assert!(text.contains("[models.m].context-window"), "{text}");
    }

    #[test]
    fn a_window_with_no_room_left_is_refused() {
        let err = Budget::new(&candidate("m", Some(10_000)), Some(8_000), 1_500).unwrap_err();
        let text = err.to_string();
        assert!(matches!(&err, LlmResolveError::WindowTooSmall(budget) if budget.room() == 500));
        assert!(text.contains("[models.m].context-window"), "{text}");
        assert!(text.contains("8000 reserved for the reply"), "{text}");
    }

    #[test]
    fn the_scale_is_what_was_reported_over_what_was_estimated_within_bounds() {
        // The issue's call 76: 95,863 estimated, 107,869 reported. Rounded up.
        let observed = Scale::observed(107_869, 95_863);
        assert_eq!(observed, Scale(1_126));
        assert_eq!(observed.ratio(), 1.126);
        // Never below the rule: the first call there over-counted.
        assert_eq!(Scale::observed(1_454, 1_724), Scale::RULE);
        // Never above what no tokenizer could count.
        assert_eq!(Scale::observed(900_000, 1_000), Scale::MAX);
    }

    #[test]
    fn the_room_is_what_fits_once_the_estimate_is_scaled() {
        let rule = Budget::new(&candidate("m", Some(200_000)), Some(64_000), 1_000).unwrap();
        assert_eq!(rule.room(), 136_000 - 1_000);

        // The whole request is scaled, the overhead with it.
        let scaled = rule.scaled(Scale(1_250));
        assert_eq!(scaled.scale, Scale(1_250));
        assert_eq!(scaled.room(), 136_000 * 4 / 5 - 1_000);
        assert_eq!(rule.scaled(Scale::RULE), rule);
    }

    /// A system prompt the provider counts at half again the rule's estimate
    /// leaves the window less than the reserve beside it. A prompt the scale
    /// would refuse is carried all the same, by lowering the reply: the reserve
    /// and the ceiling that goes out are what the request leaves.
    #[test]
    fn a_prompt_the_scale_would_refuse_takes_the_room_from_the_reply() {
        let rule = Budget::new(&candidate("m", Some(200_000)), Some(64_000), 100_000).unwrap();
        assert_eq!(rule.room(), 36_000);
        let scaled = rule.scaled(Scale(1_500));
        assert_eq!(scaled.room(), 0);

        // 102_000 of the rule's tokens are 153_000 of the provider's.
        let made = scaled.making_room_for(2_000);
        assert_eq!(made.scale, Scale(1_500), "the report is believed");
        assert_eq!(made.reserve, 200_000 - 153_000);
        assert_eq!(made.max_tokens, Some(made.reserve));
        assert_eq!(made.room(), 2_000);
        assert_eq!(made.window, rule.window);

        // A prompt that fits is held to the allowance as it stands.
        assert_eq!(scaled.making_room_for(0), scaled);
        let roomy = Budget::new(&candidate("m", Some(200_000)), Some(64_000), 1_000).unwrap();
        let roomy = roomy.scaled(Scale(1_250));
        assert_eq!(roomy.making_room_for(100_000), roomy);
        // And one the rule itself refuses is refused.
        assert_eq!(scaled.making_room_for(36_001), scaled);
    }

    /// A ceiling of nothing gets an answer of nothing, so the reply is lowered
    /// no further than [`MIN_REPLY`], and the scale is cut back instead.
    #[test]
    fn the_reply_is_never_lowered_to_nothing() {
        let rule = Budget::new(&candidate("m", Some(200_000)), Some(64_000), 98_976).unwrap();
        let scaled = rule.scaled(Scale(2_000));

        let made = scaled.making_room_for(1_000);
        assert!(made.reserve >= MIN_REPLY, "reserve {}", made.reserve);
        assert_eq!(made.max_tokens, Some(made.reserve));
        assert!(Scale::RULE < made.scale && made.scale < scaled.scale);
        assert!(made.room() >= 1_000, "room {}", made.room());
    }

    /// An assumed window is smaller than the model's own, so the ceiling it is
    /// sent is above the reserve; that goes down with the reserve and not
    /// before.
    #[test]
    fn a_ceiling_above_an_assumed_reserve_is_kept_while_the_reserve_fits() {
        let rule = Budget::new(&candidate("m", None), Some(64_000), 1_000).unwrap();
        assert_eq!((rule.reserve, rule.max_tokens), (32_000, Some(64_000)));

        let scaled = rule.scaled(Scale(1_250));
        assert_eq!(scaled.making_room_for(2_000), scaled);
    }

    /// A model whose row sets no ceiling is sent none, however far the reserve
    /// held back for its default is lowered.
    #[test]
    fn a_lowered_reserve_leaves_a_missing_ceiling_missing() {
        let rule = Budget::new(&candidate("m", Some(40_000)), None, 25_000).unwrap();
        assert_eq!(
            (rule.reserve, rule.max_tokens),
            (DEFAULT_REPLY_RESERVE, None)
        );

        let made = rule.scaled(Scale(1_500)).making_room_for(2_000);
        assert!(made.reserve < rule.reserve);
        assert_eq!(made.max_tokens, None);
        assert!(made.room() >= 2_000, "room {}", made.room());
    }

    #[test]
    fn a_providers_input_is_the_whole_prompt_rig_normalized() {
        let usage = Usage::new()
            .input_tokens(100)
            .cached_input_tokens(50)
            .cache_creation_input_tokens(5);
        // Both counters already include what was cached: rig folds Anthropic's
        // cache reads and writes into `input_tokens` as OpenAI's are.
        assert_eq!(Wire::ChatCompletions.reported_input(&usage), 100);
        assert_eq!(Wire::Responses.reported_input(&usage), 100);
        assert_eq!(Wire::Messages.reported_input(&usage), 100);
        // A count nobody gave reads as zero.
        assert_eq!(Wire::Messages.reported_input(&Usage::new()), 0);
    }

    #[test]
    fn reasoning_blobs_are_recognized_without_rigs_reply_fold_metadata() {
        use rig::completion::message::Reasoning;
        use serde_json::json;

        for (wire, item) in [
            (
                Wire::Messages,
                json!({"type": "thinking", "signature": "sig"}),
            ),
            (
                Wire::Messages,
                json!({"type": "redacted_thinking", "data": "sealed"}),
            ),
            (
                Wire::Responses,
                json!({"type": "reasoning", "encrypted_content": "sealed"}),
            ),
        ] {
            let part = AssistantContent::Reasoning(Reasoning::new("hm")).with_native(item);
            let AssistantContent::Reasoning(reasoning) = &part else {
                unreachable!()
            };
            let native = reasoning.native.as_ref().unwrap();
            assert!(native.blob_slot.is_none(), "as in an imported conversation");
            assert_eq!(Wire::of_native(Some(native)), wire);
            assert!(wire.has_blob(native));
            assert!(!Wire::ChatCompletions.has_blob(native));
        }
        for item in [json!({"signature": ""}), json!({"data": 1}), json!({})] {
            let part = AssistantContent::Reasoning(Reasoning::new("hm")).with_native(item);
            let AssistantContent::Reasoning(reasoning) = &part else {
                unreachable!()
            };
            assert_eq!(
                Wire::of_native(reasoning.native.as_ref()),
                Wire::ChatCompletions
            );
        }
    }

    /// A call takes reasoning, and a provider's own items, only from the model
    /// it goes to, and then only in the form that model's wire reads: each
    /// pairing names why not.
    #[test]
    fn a_call_takes_reasoning_only_from_its_own_model_in_a_form_its_wire_reads() {
        use rig::completion::message::{Opaque, Reasoning};
        use serde_json::{Value, json};

        let reasoning = |native: Option<Value>| {
            let part = AssistantContent::Reasoning(Reasoning::new("hm"));
            native.map_or(part.clone(), |native| part.with_native(native))
        };
        let plain = reasoning(None);
        let sealed = reasoning(Some(
            json!({"type": "reasoning", "id": "rs_1", "encrypted_content": "c2ln"}),
        ));
        let signed = reasoning(Some(json!({"type": "thinking", "signature": "sig"})));
        let item = |replay| {
            AssistantContent::Opaque(Opaque {
                item: json!({"type": "web_search_call"}),
                replay,
            })
        };
        let to = |wire| Target {
            wire,
            model: "row",
            identifier: "id",
            unbound: false,
        };
        let from = |wire: Wire, model, identifier, imported| {
            Some(Writer {
                wire: Some(wire),
                vendor: wire.vendor(),
                model,
                identifier,
                imported,
            })
        };
        use Omission::*;
        use Wire::*;
        let cases = [
            (
                Messages,
                &signed,
                from(Messages, "row", "id", false),
                false,
                Ok(()),
            ),
            (
                Messages,
                &signed,
                from(Messages, "other", "id", false),
                false,
                Ok(()),
            ),
            (
                Messages,
                &signed,
                from(Messages, "row", "id", true),
                false,
                Ok(()),
            ),
            (
                Messages,
                &signed,
                from(Messages, "row", "id", false),
                true,
                Err(Stale),
            ),
            (
                Messages,
                &signed,
                from(Messages, "row", "other", false),
                false,
                Err(OtherModel),
            ),
            (
                Messages,
                &plain,
                from(Messages, "row", "id", false),
                false,
                Err(Unsigned),
            ),
            (
                Messages,
                &plain,
                from(ChatCompletions, "row", "id", false),
                false,
                Err(OtherProvider),
            ),
            (
                Messages,
                &sealed,
                from(Responses, "row", "id", false),
                false,
                Err(OtherProvider),
            ),
            (
                ChatCompletions,
                &plain,
                from(ChatCompletions, "row", "id", false),
                false,
                Ok(()),
            ),
            (
                ChatCompletions,
                &plain,
                from(ChatCompletions, "x", "other", false),
                false,
                Err(OtherModel),
            ),
            (
                ChatCompletions,
                &signed,
                from(Messages, "row", "id", false),
                false,
                Err(OtherProvider),
            ),
            (
                ChatCompletions,
                &sealed,
                from(Responses, "row", "id", false),
                false,
                Err(OtherProvider),
            ),
            (
                Responses,
                &sealed,
                from(Responses, "row", "id", false),
                false,
                Ok(()),
            ),
            (
                Responses,
                &sealed,
                from(Responses, "other", "id", false),
                false,
                Err(OtherRow),
            ),
            (
                Responses,
                &sealed,
                from(Responses, "row", "id", true),
                false,
                Err(OtherSession),
            ),
            (
                Responses,
                &plain,
                from(Responses, "row", "id", false),
                false,
                Err(Unsigned),
            ),
            (
                Responses,
                &signed,
                from(Messages, "row", "id", false),
                false,
                Err(OtherProvider),
            ),
            (
                Responses,
                &item(true),
                from(Responses, "row", "id", false),
                false,
                Ok(()),
            ),
            (
                Responses,
                &item(true),
                from(Responses, "row", "id", true),
                false,
                Err(OtherSession),
            ),
            (
                Responses,
                &item(false),
                from(Responses, "row", "id", false),
                false,
                Err(NotReplayed),
            ),
            (Messages, &signed, None, false, Err(UnknownOrigin)),
        ];
        for (n, (wire, part, writer, stale, judged)) in cases.into_iter().enumerate() {
            assert_eq!(to(wire).judge(part, writer, stale), judged, "case {n}");
        }
        // Through Anthropic's model built not to ask for `drop_block`, which rig names another
        // provider: thinking written through the one goes back only through it.
        let unbound = Target {
            unbound: true,
            ..to(Messages)
        };
        let asked = from(Messages, "row", "id", false);
        let unasked = asked.map(|writer| Writer {
            vendor: UNBOUND,
            ..writer
        });
        assert_eq!(unbound.judge(&signed, asked, false), Err(OtherVendor));
        assert_eq!(unbound.judge(&signed, unasked, false), Ok(()));
        assert_eq!(
            to(Messages).judge(&signed, unasked, false),
            Err(OtherVendor)
        );
        // A wire format none of these is: rig would not take it back as its own.
        let foreign = Some(Writer {
            wire: None,
            vendor: "mock",
            model: "row",
            identifier: "id",
            imported: false,
        });
        assert_eq!(
            to(Messages).judge(&signed, foreign, false),
            Err(OtherProvider)
        );
        // Anything but reasoning and a provider's items always goes.
        for wire in [Messages, ChatCompletions, Responses] {
            assert_eq!(
                to(wire).judge(&AssistantContent::text("hi"), None, true),
                Ok(())
            );
        }
    }

    #[test]
    fn a_calibration_follows_the_latest_call_and_ignores_one_that_said_nothing() {
        let calibration = Calibration::default();
        assert_eq!(calibration.get(), Scale::RULE);

        calibration.learn(1_200, 1_000);
        assert_eq!(calibration.get(), Scale(1_200));
        calibration.learn(1_050, 1_000);
        assert_eq!(calibration.get(), Scale(1_050));
        // The latest, so one that ran under the rule puts it back.
        calibration.learn(900, 1_000);
        assert_eq!(calibration.get(), Scale::RULE);

        calibration.learn(1_200, 1_000);
        calibration.learn(0, 1_000);
        calibration.learn(1_000, 0);
        assert_eq!(calibration.get(), Scale(1_200));
    }

    /// A rejection holds the candidate to a window below the request rejected:
    /// the limit the provider named when it is usable, capped at what the
    /// request came to, and otherwise a quarter below the request.
    #[test]
    fn a_rejected_request_lowers_the_window_below_itself() {
        let budget = Budget::new(&candidate("m", Some(1_000_000)), Some(128_000), 1_000).unwrap();
        // The issue's call: a limit well under the request, which is taken.
        assert_eq!(budget.rejected_at(271_335, Some(200_000)), 200_000);
        // A limit above the request is still the limit: the provider counted
        // the reply's ceiling with the request, and that comes down with the
        // window.
        assert_eq!(budget.rejected_at(150_000, Some(200_000)), 200_000);
        // No limit named: a quarter below the request.
        assert_eq!(budget.rejected_at(200_000, None), 150_000);
        // Scaled first: the provider counted the request, not the rule.
        let scaled = budget.scaled(Scale(1_500));
        assert_eq!(scaled.rejected_at(200_000, None), 225_000);
        assert_eq!(scaled.rejected_at(200_000, Some(250_000)), 250_000);

        // A limit at or above the window the call was held to is no use: the
        // window still goes down, and strictly.
        let held = budget.limited(Some(200_000));
        assert_eq!(held.rejected_at(200_000, Some(200_000)), 150_000);
        assert_eq!(held.rejected_at(200_000, Some(1_000_000)), 150_000);
        assert!(held.rejected_at(199_999, Some(199_999)) < 200_000);
    }

    /// A limit below the window is the window, with the reserve held to a
    /// quarter of it as any window the row did not set is, and the ceiling
    /// brought down to the reserve; one at or above the window changes
    /// nothing.
    #[test]
    fn a_limit_below_the_window_is_the_window_and_the_source_says_so() {
        let budget = Budget::new(&candidate("m", Some(1_000_000)), Some(128_000), 1_000).unwrap();
        let limited = budget.limited(Some(200_000));
        assert_eq!(
            (
                limited.window,
                limited.window_source,
                limited.reserve,
                limited.max_tokens
            ),
            (200_000, WindowSource::Rejected, 50_000, Some(50_000))
        );
        assert_eq!(limited.room(), 150_000 - 1_000);
        // Lowered again, the quarter is of the new window.
        assert_eq!(limited.limited(Some(100_000)).reserve, 25_000);
        // A reserve already under the quarter stays, and its ceiling with it;
        // a row that sends no ceiling still sends none.
        let small = Budget::new(&candidate("m", Some(1_000_000)), Some(4_096), 1_000).unwrap();
        let small = small.limited(Some(200_000));
        assert_eq!((small.reserve, small.max_tokens), (4_096, Some(4_096)));
        let unsent = Budget::new(&candidate("m", Some(1_000_000)), None, 1_000).unwrap();
        assert_eq!(unsent.limited(Some(200_000)).max_tokens, None);

        assert_eq!(budget.limited(None), budget);
        assert_eq!(budget.limited(Some(1_000_000)), budget);
        assert_eq!(budget.limited(Some(2_000_000)), budget);

        let text = too_small(&limited);
        assert!(
            text.contains("200000-token context window (lowered after its provider rejected"),
            "{text}"
        );
    }

    #[test]
    fn a_calibrations_limit_only_lowers() {
        let calibration = Calibration::default();
        assert_eq!(calibration.limit(), None);
        calibration.reject(200_000);
        assert_eq!(calibration.limit(), Some(200_000));
        calibration.reject(300_000);
        assert_eq!(calibration.limit(), Some(200_000));
        calibration.reject(150_000);
        assert_eq!(calibration.limit(), Some(150_000));
        // The scale is learned apart from it.
        calibration.learn(1_200, 1_000);
        assert_eq!(
            (calibration.get(), calibration.limit()),
            (Scale(1_200), Some(150_000))
        );
    }

    #[test]
    fn a_turns_estimate_is_conservative() {
        // Plain text: a token per three bytes, rounded up.
        assert_eq!(text_tokens("abcdefg"), 3);
        // A character outside ASCII is a token of its own, not a third of its
        // three bytes.
        assert_eq!(text_tokens("日本語"), 3);
        // A message costs its JSON, so more than its text alone.
        let text = "x".repeat(3_000);
        let message = Message::user(text.as_str());
        assert!(tokens([&message]) > text_tokens(&text));
        assert!(tokens([&message]) < text_tokens(&text) + 50);
    }
}
