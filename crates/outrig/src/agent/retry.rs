//! Transient-error retry, in two layers.
//!
//! [`RetryingHttpClient`] handles failures the transport can see -- a status
//! code or a dead connection, including a failed response-body read.
//! [`RetryingModel`] handles the one it cannot: a `200 OK` whose complete body
//! carries no usable content, which is a success to the
//! transport and a [`ProviderError::Response`] to rig.
//!
//! Both are safe to retry for the same reason. rig runs tools *between*
//! `completion()` calls, never inside one, so replaying either a single request
//! or a single model call re-executes no container tool call. Retrying the whole
//! `agent.prompt(...)` would -- a turn that fails on a *later* model call has
//! already run the tool calls from the earlier ones -- which is why neither
//! layer is up there.
//!
//! [`RetryingHttpClient`] is a [`rig::http_client::HttpClientExt`] backed by a
//! `reqwest::Client`. Every request it sends retries transient failures --
//! request timeouts, connection errors, and the retry-friendly HTTP statuses
//! (408/425/429/5xx) -- honoring a `Retry-After` header when the server sends
//! one and falling back to jittered exponential backoff when it does not. The
//! whole loop is bounded by a wall-clock budget rather than an attempt count,
//! because what a rate limit asks of a client is a *wait*, not a number of
//! tries.
//!
//! That budget is really two, because "the endpoint answered badly" and "the
//! endpoint never answered at all" are not the same failure. Until some attempt
//! gets bytes back, the much shorter [`CONNECT_BUDGET`] applies: a host that
//! refuses every connection is usually a typo'd `base-url` or a dead address,
//! and neither heals in ten minutes. It is still long enough to ride out a load
//! balancer that is restarting, which is the case the retry exists for. Once
//! the endpoint has produced a response, the full budget applies for the rest
//! of that request -- a `503` followed by a failure to reconnect is a provider
//! having a bad minute, not an address that was never right. The short bound is
//! a fixed constant while the full one is `retry-budget-secs`; a zero budget
//! short-circuits both, so it stays the one "no retries" knob. The loop checks
//! the clock only between attempts, so [`CONNECT_TIMEOUT`] bounds the
//! connection itself -- otherwise a host that drops packets rather than
//! refusing them would sit in one attempt past either budget.
//!
//! Retrying transport failures *there* rather than around a model call is what
//! keeps a failed request one request: by the time a failure has become a
//! [`ProviderError`] rig has classified it for its own retrying, which the
//! round never does, and a chain reads only whether it may clear.
//!
//! [`RetryingModel`] wraps the model itself and covers what is left: a response
//! rig could not turn into a completion, or made one of that no model ended --
//! a reply cut off with nothing in it. A content-policy refusal is an error too,
//! but resending the same request cannot clear it, so it is not retried.
//! It takes the same budget, and an attempt count on top, because an unusable
//! body comes back immediately -- the budget alone would spend itself on dozens
//! of tries instead of the handful a hiccup deserves. Sharing the budget keeps
//! `retry-budget-secs = 0` the one "no retries" knob. It does not retry an empty
//! reply the model ended of its own accord ([`unusable_reply`]).
//!
//! The obvious "just use the ecosystem crate" answer is `reqwest-retry`, which
//! rig itself carries as a dev-dependency. It does not fit: as of 0.9 it does
//! not read `Retry-After` at all, which is the feature this exists for.
//!
//! Copied from `outrig-cli`'s `llm/retry.rs`, which keeps its own. What changed
//! in coming across:
//!
//! - A library does not print. Each retry is a `tracing` warning, and a
//!   `model.retry` event in the agent's log ([`Retries`]).
//! - Each request sent is an attempt of its own, recorded once as a
//!   `model.attempt` event ([`super::ledger`]): this loop records those that
//!   fail, and [`RetryingModel`] those whose `2xx` bodies were read whole,
//!   since only it learns whether the body was usable.
//! - Once the session's token budget is spent, neither layer sends another
//!   request, and what it returns instead ([`BudgetSpent`]) neither retries.
//! - The predicates the CLI's REPL classifies a failed turn with are not here.
//!   A round's failure ends the round whatever it was, so nothing reads them;
//!   [`is_recoverable`] remains: what a loop resends, which a chain's verdict
//!   on whether another round could help starts from.

// rig's `ProviderError` and `http_client::Error` are what its model and
// transport traits hand back by value, and what this module carries between
// them; boxing them in OutRig's own functions would only move the size.
#![allow(clippy::result_large_err)]

use std::fmt;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::Bytes;
use rand::RngExt;
use reqwest::StatusCode;
use rig::DynModel;
use rig::completion::{
    AssistantContent, CompletionRequest, CompletionResponse, FinishReason, PromptError,
    ProviderCapabilities,
};
use rig::error::ProviderError;
use rig::http_client::{
    Error as HttpError, HeaderMap, HttpClientExt, LazyBody, Method, MultipartForm, Request,
    ReqwestClient, Response, StreamingResponse, Uri,
};
use rig::operation::Completion;
use rig::wasm_compat::WasmCompatSend;
use serde::Deserialize;

use super::ledger::{CallSlot, Pending, reported};
use crate::events::Events;
use crate::harness::event::{AttemptId, CallId, Payload, Usage};

/// First backoff delay; doubles each attempt, capped at [`RetryPolicy::max_delay`].
const BASE_DELAY: Duration = Duration::from_secs(1);
/// Ceiling on a single *backoff* delay, before jitter is applied.
const MAX_DELAY: Duration = Duration::from_secs(30);
/// Ceiling on a server-named `Retry-After`. A misconfigured proxy can name an
/// hour; past this we stop believing it. Deliberately not [`MAX_DELAY`], which
/// caps only our own curve -- a real `Retry-After: 60` must be honored in full.
const MAX_RETRY_AFTER: Duration = Duration::from_secs(300);
/// Floor on any delay, so a `Retry-After: 0` cannot become a busy loop.
const MIN_DELAY: Duration = Duration::from_millis(100);
/// Ceiling on the whole retry loop when the endpoint has never answered --
/// every attempt so far failed to connect, so nothing has come back from it.
/// Deliberately not configurable, like the delays above: it describes how long
/// a restarting load balancer takes to come back, not a preference. A config
/// key can be added later additively; the reverse is not true.
///
/// Thirty seconds is a guess, bounded on one side by that restart and on the
/// other by a user's patience, and neither is measured. It is long enough for
/// the backoff curve to spend four or five attempts on a provider that is
/// briefly down, and nowhere near long enough to sit through a typo'd
/// `base-url`. Revisit it with a number rather than an intuition.
const CONNECT_BUDGET: Duration = Duration::from_secs(30);
/// Ceiling on one attempt's *connection* -- DNS, TCP, TLS -- handed to the
/// `reqwest` client that [`RetryingHttpClient`] wraps.
///
/// [`CONNECT_BUDGET`] alone does not bound a host that drops packets rather
/// than refusing them: the loop checks the clock between attempts, so a SYN
/// nobody answers would sit in `send` until `request-timeout-secs` -- ten
/// minutes by default -- and only then find the budget spent. Capping the
/// connection is what makes the short budget a real ceiling on an address that
/// was never right.
///
/// Deliberately *not* a cap on the whole request. A non-streaming completion
/// returns its headers when the model has finished generating, so the wait for
/// a response is indistinguishable from a model thinking hard, and bounding it
/// here would cut off exactly the long reasoning turns
/// `request-timeout-secs` defaults high to protect. This bounds only the phase
/// before there is anything to wait for.
///
/// Small enough that [`CONNECT_BUDGET`] buys more than one try at a gateway
/// that is restarting -- pinned by a test, since the two constants are only
/// useful in proportion to each other.
///
/// It is one flat cap, not a slice of whatever budget is left, and both are
/// deliberate. reqwest sets a connect timeout per *client*, not per request, so
/// a bound that tracked the remaining budget would mean rebuilding the client
/// mid-request and throwing away its connection pool. The consequences are
/// worth naming: a budget smaller than this does not shrink it -- the same rule
/// [`RetryPolicy::budget`] already follows, where an attempt in flight is never
/// cancelled by the clock running out -- so the loop stops *retrying* at its
/// bound and the last attempt can run past it by up to this much. It also
/// applies after `answered` latches, where the full budget is otherwise in
/// force: a reconnect whose handshake takes longer than this fails, though as a
/// connect failure it is transient and simply retried.
pub(crate) const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// Extra attempts [`RetryingModel`] spends on an unusable response, on top of
/// the first, and on top of the budget it shares with the HTTP loop. Small on
/// purpose: each one resends the whole conversation, and a body that is
/// unusable three times running is not a hiccup.
const RESPONSE_RETRY_ATTEMPTS: u32 = 2;

/// A deadline shared by every candidate in one failover chain.
///
/// The chain's problem is that its bound cannot be a per-candidate one. Three
/// candidates at the default `retry-budget-secs = 600` is a thirty-minute turn
/// against a total outage, and most of that is spent retrying endpoints already
/// known to be down -- a worst case worse than no failover at all. Splitting the
/// budget `N` ways instead shrinks it in the case that matters most: candidate
/// one instantly dead, candidate two deserving the whole thing.
///
/// So the bound is one wall-clock instant, armed once per `completion()` call by
/// [`FailoverModel`] and consulted by every candidate's retry loop underneath
/// it. The handle is shared rather than copied because the arming happens above
/// the candidates and has to be visible inside them -- through rig's
/// `HttpClientExt::send`, which has no per-call context channel of its own.
///
/// [`FailoverModel`]: super::failover::FailoverModel
#[derive(Debug, Default)]
pub(crate) struct ChainDeadline {
    /// `None` until a chain arms it. Every agent's model is a chain, of one
    /// model or more, so only a policy outside one -- rig's `Default` and
    /// `make` paths, and tests -- stays unarmed, with the per-attempt budgets
    /// its only bound.
    at: Mutex<Option<tokio::time::Instant>>,
}

impl ChainDeadline {
    /// Start the clock: `budget` from now, for whatever the chain does next.
    ///
    /// Re-armed on every `completion()` call, which is what makes the bound
    /// per-call rather than per-session. A turn is a sequence of calls with tool
    /// calls between them, and each call gets a whole budget to find a working
    /// candidate -- bounding the turn instead would make a long agentic turn's
    /// last model call inherit a budget its first one spent.
    pub(crate) fn arm(&self, budget: Duration) {
        *self.at.lock().expect("chain deadline") = Some(tokio::time::Instant::now() + budget);
    }

    /// How long is left, or `None` when no deadline is armed.
    ///
    /// `Some(Duration::ZERO)` once it has passed; the `Option` distinguishes
    /// armed from unarmed, never expired from live.
    fn remaining(&self) -> Option<Duration> {
        let at = (*self.at.lock().expect("chain deadline"))?;
        Some(at.saturating_duration_since(tokio::time::Instant::now()))
    }
}

/// Knobs for one client's retry loop.
///
/// Not `Copy`: it carries an `Arc` into each `'static` per-request future.
/// That `Arc` is [`chain_deadline`], the bound a failover chain shares across
/// its candidates -- a handle rather than a value precisely because the arming
/// happens outside the candidate that must observe it.
/// Cloning stays cheap (four `Duration`s and a refcount bump), and a clone
/// deliberately *shares* the deadline rather than copying it, which is the
/// whole point of the indirection.
///
/// [`chain_deadline`]: Self::chain_deadline
#[derive(Debug, Clone)]
pub(crate) struct RetryPolicy {
    /// Wall clock from the first attempt's start, including the time each
    /// attempt spends in flight -- not only the time spent sleeping. Zero
    /// disables retries.
    pub(crate) budget: Duration,
    /// The same wall clock, but the ceiling that applies while the endpoint has
    /// never answered -- see [`CONNECT_BUDGET`]. Much shorter than [`budget`]:
    /// a host that refuses every connection is usually misconfigured, not busy.
    ///
    /// A bound in its own right rather than a mode of [`budget`], so a reader
    /// -- or a failover chain picking its next candidate -- can consume it
    /// without knowing which request state produced it. Never exceeds
    /// [`budget`] in effect: the loop applies whichever is smaller, so a budget
    /// of zero still means no retries anywhere.
    ///
    /// [`budget`]: Self::budget
    pub(crate) connect_budget: Duration,
    /// First backoff delay, doubling each attempt.
    pub(crate) base_delay: Duration,
    /// Ceiling on one backoff delay. Does not cap a server's `Retry-After`.
    pub(crate) max_delay: Duration,
    /// The failover chain's shared bound, when this policy belongs to one.
    ///
    /// It costs an uncontended lock and an `Option` check per delay decision --
    /// on a path that then sleeps for at least `MIN_DELAY`. See
    /// [`ChainDeadline`].
    pub(crate) chain_deadline: Arc<ChainDeadline>,
}

impl RetryPolicy {
    /// The ceiling in force for a request in the given state: the full
    /// [`budget`] once the endpoint has answered, and while it has not, the
    /// *smaller* of the two bounds rather than [`connect_budget`] outright -- a
    /// zero `budget` is the documented "no retries" knob, so it has to
    /// short-circuit this path too rather than acquire an exception.
    ///
    /// One method rather than the rule spelled out at each reader, because the
    /// loop both decides against it and prints it, and the two must agree.
    ///
    /// A duration measured from this request's first attempt, which is what
    /// makes it the denominator the retry line prints and the value [`left`]
    /// subtracts elapsed time from. The chain deadline is deliberately *not*
    /// folded in here: it counts down in absolute time and so is already net of
    /// elapsed time, and mixing the two would subtract elapsed twice -- halving
    /// the effective budget and moving off the preferred candidate early.
    ///
    /// [`budget`]: Self::budget
    /// [`connect_budget`]: Self::connect_budget
    /// [`left`]: Self::left
    fn bound(&self, answered: bool) -> Duration {
        if answered {
            self.budget
        } else {
            self.budget.min(self.connect_budget)
        }
    }

    /// How much of [`bound`] is left after `elapsed`, capped by the chain
    /// deadline when one is armed.
    ///
    /// Two quantities that must not be confused. `elapsed` counts against
    /// *this request's* own budget, so it is subtracted from it. The chain
    /// deadline is an absolute instant shared across candidates, so it is
    /// already counting down on its own and must be compared against rather
    /// than reduced by `elapsed`. Whichever remainder is smaller wins, which is
    /// what makes a chain's worst case one budget rather than one per
    /// candidate, and keeps `budget = 0` meaning no retries anywhere -- the
    /// minimum of zero and anything is still zero.
    ///
    /// [`bound`]: Self::bound
    fn left(&self, answered: bool, elapsed: Duration) -> Duration {
        let own_left = self.bound(answered).saturating_sub(elapsed);
        match self.chain_deadline.remaining() {
            Some(deadline_left) => own_left.min(deadline_left),
            None => own_left,
        }
    }
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self {
            budget: Duration::from_secs(crate::config::DEFAULT_RETRY_BUDGET_SECS),
            connect_budget: CONNECT_BUDGET,
            base_delay: BASE_DELAY,
            max_delay: MAX_DELAY,
            chain_deadline: Arc::default(),
        }
    }
}

/// Where one candidate's attempts and retries are recorded: the chain's
/// [`CallSlot`], under the `[models.<name>]` row being retried.
///
/// Both layers hold one. The HTTP loop's future is `'static`, so this is
/// cloned into it, and [`Events::emit`] never waits, so recording from inside
/// a retry loop cannot hold it up. `Default` records nowhere, which is what
/// rig's `Default` and `make` paths get.
#[derive(Clone, Default)]
pub(crate) struct Retries {
    slot: CallSlot,
    model: Arc<str>,
}

impl Retries {
    /// Retries of `model`'s calls, recorded through `slot`.
    pub(crate) fn new(slot: CallSlot, model: &str) -> Self {
        Self {
            slot,
            model: Arc::from(model),
        }
    }

    fn events(&self) -> &Events {
        self.slot.events()
    }

    /// Record that try `attempt`, counted from 1, of `call` -- the request
    /// `attempt_id` -- failed with `error`, and that the next is `delay` away.
    fn record(
        &self,
        attempt: u32,
        delay: Duration,
        error: &str,
        (call_id, attempt_id): (CallId, AttemptId),
    ) {
        self.events().emit(Payload::ModelRetry {
            model: self.model.to_string(),
            attempt,
            delay,
            error: error.to_string(),
            call_id,
            attempt_id,
        });
    }
}

/// By hand, since the log has nothing to show: rig's builder wants `Debug` on
/// the HTTP client.
impl fmt::Debug for Retries {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Retries")
            .field("model", &self.model)
            .field("recorded", &self.events().is_on())
            .finish()
    }
}

/// A `reqwest::Client` that retries transient failures, handed to rig in place
/// of its own transport. See the module doc for why the retry lives at this
/// layer.
///
/// `Default` is for tests: it yields the shipped policy against a default
/// `reqwest::Client`, which notably has *no* request timeout; `build_agent`
/// always supplies a configured client, which sets one.
#[derive(Clone, Debug, Default)]
pub(crate) struct RetryingHttpClient {
    inner: reqwest::Client,
    /// The same client as rig's own transport, for the requests this one does
    /// not retry.
    transport: ReqwestClient,
    policy: RetryPolicy,
    retries: Retries,
}

impl RetryingHttpClient {
    pub(crate) fn new(inner: reqwest::Client, policy: RetryPolicy, retries: Retries) -> Self {
        Self {
            transport: ReqwestClient::from(inner.clone()),
            inner,
            policy,
            retries,
        }
    }
}

impl HttpClientExt for RetryingHttpClient {
    fn send(
        &self,
        req: Request<Bytes>,
    ) -> impl Future<Output = rig::http_client::Result<Response<LazyBody>>> + WasmCompatSend + 'static
    {
        let client = self.inner.clone();
        // Cloned, not copied: the policy carries the chain's shared deadline
        // handle, and the clone shares it rather than duplicating it.
        let policy = self.policy.clone();
        let (parts, body) = req.into_parts();
        // `Bytes::clone` is a refcount bump, so replaying the body costs nothing.
        let retries = self.retries.clone();
        send_with_retry(
            client,
            policy,
            retries,
            parts.method,
            parts.uri,
            parts.headers,
            body,
        )
    }

    fn send_multipart(
        &self,
        req: Request<MultipartForm>,
    ) -> impl Future<Output = rig::http_client::Result<Response<LazyBody>>> + WasmCompatSend + 'static
    {
        // No retry: a multipart form is not cloneable, so there is no body to
        // replay. outrig has no multipart path today; a future one would need
        // the form rebuilt per attempt.
        self.transport.send_multipart(req)
    }

    fn send_streaming(
        &self,
        req: Request<Bytes>,
    ) -> impl Future<Output = rig::http_client::Result<StreamingResponse>> + WasmCompatSend {
        // No retry: outrig never streams -- every turn is a non-streaming
        // completion, so nothing reaches here. A streaming provider would need
        // its own handling -- a failure can land mid-stream, after bytes the
        // caller already saw.
        self.transport.send_streaming(req)
    }
}

/// A model that retries a response rig could not use, which a chain's
/// candidate holds in place of the provider's own model.
///
/// The failure it exists for is a provider answering `200 OK` with nothing a
/// round can go on with: a body rig could not decode, or one it decoded to a
/// reply no model ended -- cut off with nothing in it, or ended by the
/// provider for its content ([`unusable_reply`]). It used to end the session
/// six turns into a conversation. [`RetryingHttpClient`] cannot see it: a
/// `200` is a success down there.
///
/// Every such reply becomes a [`ProviderError::Response`], rig's own class for
/// "the provider's body could not be turned into a completion", which is
/// always the provider's doing and never a local misconfiguration; the loop
/// retries that class except for content-policy refusals. A reply with nothing
/// in it that the provider says the model ended on its own is no defect: rig
/// makes an empty turn of it, which its run loop reads as a turn that finished,
/// and it passes through. A reply with anything in it, a refusal for one, is
/// still an error.
///
/// A model-layer wrapper is what `deedd83` deliberately removed when the
/// transient retry moved down to [`RetryingHttpClient`], and it brings back the
/// per-call `CompletionRequest` clone that commit was glad to lose. It earns it
/// by catching a class that layer cannot see at all, and the clone is skipped
/// entirely when retries are off. Against the JSON serialization of that same
/// request on the very next line, one clone is the cheaper half.
#[derive(Clone, Debug)]
pub(crate) struct RetryingModel {
    inner: DynModel<Completion>,
    policy: RetryPolicy,
    retries: Retries,
}

impl RetryingModel {
    pub(crate) fn new(
        inner: impl Into<DynModel<Completion>>,
        policy: RetryPolicy,
        retries: Retries,
    ) -> Self {
        Self {
            inner: inner.into(),
            policy,
            retries,
        }
    }

    /// What the provider composes, as rig's wire for it reports.
    pub(crate) fn capabilities(&self) -> ProviderCapabilities {
        self.inner.capabilities().completion
    }

    /// One completion, retried while the reply is unusable.
    pub(crate) async fn completion(
        &self,
        request: CompletionRequest,
    ) -> Result<CompletionResponse, ProviderError> {
        // Read off the request before rig consumes it: naming the ceiling that
        // was in force is most of what makes a truncation report actionable,
        // and `None` -- no ceiling sent, provider's default silently in charge
        // -- is the case worth naming loudest.
        let max_tokens = request.max_tokens;
        let outcome = self.completion_retried(request).await.0;
        if let Ok(response) = &outcome {
            report_textless_completion(&self.retries.model, response, max_tokens);
        }
        outcome
    }

    /// One completion from the inner model, and the attempt it settled, once
    /// recorded: with the usage rig gave its completion, or -- when rig could
    /// make none -- the usage the body reported, and why not. A reply rig made
    /// a completion of that no model ended ([`unusable_reply`]) is the error
    /// it comes back as; any body rig rejected has the finish reason it names
    /// put first in that error, since rig's own words say only what it could
    /// not find, and every retry line, event and round error after this one is
    /// made from it. The last value says the provider refused the content, so
    /// the retry loop must not resend the same request.
    async fn attempt(
        &self,
        request: CompletionRequest,
    ) -> (
        Result<CompletionResponse, ProviderError>,
        Option<(CallId, AttemptId)>,
        bool,
    ) {
        let settling = self.retries.slot.awaiting();
        let mut refused = false;
        let outcome = match self.inner.call(request).await {
            Ok(response) => {
                refused = reply_is_content_refusal(&response);
                match unusable_reply(&response) {
                    Some(message) => Err(ProviderError::Response(message)),
                    None => Ok(response),
                }
            }
            Err(error) => match undecodable(error) {
                Ok(message) => {
                    let reason = settling.body().and_then(|body| body_finish_reason(&body));
                    refused = reason.as_deref().is_some_and(is_content_refusal);
                    Err(ProviderError::Response(match reason {
                        Some(reason) => format!("finish reason {reason}: {message}"),
                        None => message,
                    }))
                }
                Err(error) => Err(error),
            },
        };
        let ids = settling.settle(&outcome);
        (outcome, ids, refused)
    }

    /// The retry loop proper. Split out so [`Self::completion`] can inspect
    /// what came back without the reporting having to live inside the loop and
    /// fire once per attempt.
    async fn completion_retried(
        &self,
        request: CompletionRequest,
    ) -> (
        Result<CompletionResponse, ProviderError>,
        Option<(CallId, AttemptId)>,
    ) {
        // rig takes the request by value, so replaying one means holding a copy
        // of the whole conversation for the duration of the call. With retries
        // off there is nothing to replay, so the wrapper costs nothing at all;
        // nor for a request its chain sends once, whose call has had its
        // retries.
        if self.policy.budget.is_zero() || self.retries.slot.once() {
            let (outcome, ids, _) = self.attempt(request).await;
            return (outcome, ids);
        }

        // `tokio::time::Instant` for the same reason `send_with_retry` uses it:
        // the sleeps below advance the clock a `start_paused` test measures
        // against.
        let started = tokio::time::Instant::now();
        let mut attempt = 0u32;
        loop {
            let (message, ids) = match self.attempt(request.clone()).await {
                (Err(ProviderError::Response(message)), ids, false) => (message, ids),
                // A success, or a failure this layer cannot fix: one the HTTP
                // client already retried (including body reads), or a terminal
                // one -- a bad key's `401`, or a content-policy refusal,
                // which resending cannot fix.
                (outcome, ids, _) => return (outcome, ids),
            };

            // Bounded by a count *and* by the budget, unlike the HTTP loop. An
            // unusable response is not a condition that clears with waiting --
            // the provider answered, it just answered with nothing -- so
            // spending ten minutes of budget re-rolling it would only delay
            // telling the user.
            //
            // `answered: true` unconditionally: reaching this layer at all
            // means a `200 OK` came back, so the connect bound cannot apply.
            let delay = (attempt < RESPONSE_RETRY_ATTEMPTS)
                .then(|| {
                    next_delay(
                        &self.policy,
                        attempt,
                        started.elapsed(),
                        true,
                        None,
                        jitter(),
                    )
                })
                .flatten();
            let Some(delay) = delay else {
                return (Err(ProviderError::Response(message)), ids);
            };
            // The re-roll would be a request, which a spent budget refuses,
            // and the usage this attempt's body reported may have spent it.
            // A refusal needs no wait.
            if self.retries.slot.ledger().budget_spent() {
                return (Err(BudgetSpent::error()), ids);
            }

            tracing::warn!(
                "{} returned an unusable response ({message}); retry in {:.1}s (attempt {}/{})",
                self.retries.model,
                delay.as_secs_f64(),
                attempt + 2,
                RESPONSE_RETRY_ATTEMPTS + 1,
            );
            if let Some(ids) = ids {
                self.retries
                    .record(attempt + 1, delay, &unusable(&message), ids);
            }
            tokio::time::sleep(delay).await;
            attempt += 1;
        }
    }
}

/// Why a `200` rig could not make a completion of failed, as an attempt and
/// its retry both record it.
pub(crate) fn unusable(message: &str) -> String {
    format!("unusable response ({message})")
}

/// What either layer returns in place of a request it did not send because
/// the session's token budget is spent. Every request after it would be
/// refused the same, so it is the call's result: no loop retries it, a chain
/// does not move on from it, and the round stops on it as on its own check
/// before a call.
#[derive(Debug)]
pub(crate) struct BudgetSpent;

impl BudgetSpent {
    /// Whether `err` is this refusal.
    pub(crate) fn of(err: &ProviderError) -> bool {
        matches!(err, ProviderError::Http(http)
            if matches!(&**http, HttpError::Transient(inner) | HttpError::Permanent(inner) if inner.is::<Self>()))
    }

    /// This refusal, as the error either layer returns: a transport failure,
    /// since nothing was sent.
    pub(crate) fn error() -> ProviderError {
        ProviderError::Http(Arc::new(HttpError::permanent(Self)))
    }
}

impl fmt::Display for BudgetSpent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("not sent: the session's token-budget is spent")
    }
}

impl std::error::Error for BudgetSpent {}

/// Why a completion rig made is no reply a round can go on with, when it is
/// none: a reply the provider ended for its content ([`is_content_refusal`]),
/// one the provider itself says failed, or one cut off -- at the output
/// ceiling, or for a reason that is no stop -- with nothing in it. `None` for
/// a reply with anything in it, and for an empty one the model ended on its
/// own, which rig's run loop reads as a turn that finished.
///
/// A reply the provider ended for its content reads as a turn the model
/// finished, whatever came before the cut, and a round that opened a
/// submission and met two of them would be told it ended without completing,
/// though it never chose to stop. So it is an error, as an empty reply is,
/// and the chain sends the call once more without the results it carried.
///
/// The finish reason is the provider's own word for it, read from the reply's
/// document ([`provider_finish_reason`]), so the error names what the provider
/// said; rig's normalized reason stands in when the document has none.
fn unusable_reply(response: &CompletionResponse) -> Option<String> {
    let word = provider_finish_reason(&response.raw);
    let normalized = response.finish_reason();
    let reason = word.or_else(|| normalized.clone().map(finish_word));
    if reply_is_content_refusal(response) {
        let reason = reason.unwrap_or_else(|| "content_filter".to_string());
        return Some(format!(
            "finish reason {reason}: the provider ended the reply for its content"
        ));
    }
    if let Some(error) = &response.error {
        return Some(format!("the provider failed the turn: {error}"));
    }
    let empty = response.choice.iter().all(|part| match part {
        AssistantContent::Text(text) => text.text.trim().is_empty(),
        _ => false,
    });
    // Not `ToolCalls`: with nothing in the reply, it says a call was made and none came.
    let normal = match &normalized {
        None | Some(FinishReason::Stop) => true,
        Some(FinishReason::Other(word)) => is_normal_stop(word),
        _ => false,
    };
    (empty && !normal).then(|| {
        let reason = reason.unwrap_or_else(|| "unknown".to_string());
        format!("finish reason {reason}: the reply holds no text and no tool call")
    })
}

/// Whether either the provider's document or rig's normalized reason names
/// a content-policy refusal. Keep this independent of the error's wording:
/// the error reports the provider's words, not a retry classification.
fn reply_is_content_refusal(response: &CompletionResponse) -> bool {
    provider_finish_reason(&response.raw)
        .as_deref()
        .is_some_and(is_content_refusal)
        || matches!(response.finish_reason(), Some(FinishReason::ContentFilter))
}

/// The wire's spelling of a normalized finish reason, for an error that names
/// one when the reply's document does not.
fn finish_word(reason: FinishReason) -> String {
    match reason {
        FinishReason::Stop => "stop".to_string(),
        FinishReason::Length => "length".to_string(),
        FinishReason::ToolCalls => "tool_calls".to_string(),
        FinishReason::ContentFilter => "content_filter".to_string(),
        FinishReason::Other(word) => word,
        _ => "unknown".to_string(),
    }
}

/// `error` as the message of a `200` rig could make nothing of, when it is
/// one: a body it rejected, one that ended before the provider ended it, or a
/// provider's error envelope under a success status. Any other failure is
/// handed back as it is: the HTTP layer already retried it, or no retry can
/// clear it -- a body that is not JSON among them, which a later round may
/// get past but a resend of the same request will not.
fn undecodable(error: ProviderError) -> Result<String, ProviderError> {
    match error {
        ProviderError::Response(message) => Ok(message),
        ProviderError::Truncated => Ok("the reply ended before the provider ended it".to_string()),
        error
            if error
                .provider_response_status()
                .is_some_and(|status| status.is_success()) =>
        {
            Ok(error.to_string())
        }
        error => Err(error),
    }
}

/// Whether `reason`, a provider's finish reason, says the model chose to stop:
/// OpenAI's `stop`, Anthropic's `end_turn` and a Responses reply's `completed`.
/// Other reasons name a cut-short turn or a content-policy refusal; refusals
/// are errors, but must not be retried with the same request.
pub(crate) fn is_normal_stop(reason: &str) -> bool {
    matches!(reason, "stop" | "end_turn" | "completed")
}

/// The codes a provider refuses a request on content policy with, in a `400`:
/// Azure's, whose word is also a finish reason, and OpenAI's two.
const POLICY_CODES: [&str; 3] = [CONTENT_FILTER, CONTENT_POLICY_VIOLATION, "cyber_policy"];
const CONTENT_FILTER: &str = "content_filter";
const CONTENT_POLICY_VIOLATION: &str = "content_policy_violation";

/// Whether `reason`, a provider's finish reason, says the provider would not
/// answer for what the request or the reply held: OpenAI's `content_filter`
/// and Anthropic's `refusal`, or the code of a `400` that said so instead
/// ([`policy_code`]). A reply ending so is unusable, whatever it holds, and a
/// call a chain sends once more without the latest results it carried
/// ([`FailoverModel`]).
///
/// [`FailoverModel`]: super::failover::FailoverModel
pub(crate) fn is_content_refusal(reason: &str) -> bool {
    reason == "refusal" || POLICY_CODES.contains(&reason)
}

/// The code a provider refused a request on content policy with, when `status`
/// and `body` are such a refusal: one of [`POLICY_CODES`] as the error's own
/// `code`, or beside it where LiteLLM keeps the provider's, whose own is the
/// status. LiteLLM names the class of every such refusal in its message, which
/// is what tells one whose code is not known here.
pub(crate) fn policy_code(status: StatusCode, body: &str) -> Option<&'static str> {
    if status != StatusCode::BAD_REQUEST {
        return None;
    }
    let body: serde_json::Value = serde_json::from_str(body).ok()?;
    let error = body.get("error")?;
    [
        error.get("code"),
        error.pointer("/provider_specific_fields/code"),
    ]
    .into_iter()
    .flatten()
    .filter_map(serde_json::Value::as_str)
    .find_map(|code| POLICY_CODES.into_iter().find(|known| *known == code))
    .or_else(|| {
        error
            .get("message")?
            .as_str()?
            .contains("ContentPolicyViolationError")
            .then_some(CONTENT_POLICY_VIOLATION)
    })
}

/// What a `200`'s body says it used, for a body rig made no completion of and
/// so took no usage from: `None` when it carries no `usage`, or one of neither
/// provider's shape.
///
/// Both dialects are tried, as in [`body_finish_reason`], and each is read as
/// rig normalizes its own, so a count means here what it means for a response
/// rig could use: Anthropic's `input_tokens` includes what was read from and
/// written to its cache, and a total is the input and the output together.
///
/// OpenAI's is tried first. Its usage needs `prompt_tokens`, which no
/// Anthropic usage carries, while a gateway speaking OpenAI's protocol may
/// report `input_tokens` and `output_tokens` as well -- and its body is
/// OpenAI's to read, as rig reads it when it can use it.
///
/// Only the failure path calls it, so the body of a response rig could use is
/// never parsed twice.
pub(crate) fn body_usage(body: &[u8]) -> Option<Usage> {
    reported(body_token_usage(body)?)
}

/// What a `200`'s body says it used, as rig counts it: [`body_usage`], before
/// what the provider did not report is told from zeros.
fn body_token_usage(body: &[u8]) -> Option<rig::completion::Usage> {
    #[derive(Deserialize)]
    struct Envelope {
        usage: Option<serde_json::Value>,
    }
    #[derive(Deserialize)]
    struct OpenAi {
        prompt_tokens: u64,
        #[serde(default)]
        completion_tokens: Option<u64>,
        #[serde(default)]
        total_tokens: Option<u64>,
        #[serde(default)]
        prompt_tokens_details: Option<OpenAiPromptDetails>,
        #[serde(default)]
        completion_tokens_details: Option<OpenAiCompletionDetails>,
    }
    #[derive(Deserialize)]
    struct OpenAiPromptDetails {
        #[serde(default)]
        cached_tokens: Option<u64>,
    }
    #[derive(Deserialize)]
    struct OpenAiCompletionDetails {
        #[serde(default)]
        reasoning_tokens: Option<u64>,
    }
    // Responses counts `input_tokens` as Anthropic does, but carries what
    // Chat Completions does beside them: a total and the two detail objects.
    #[derive(Deserialize)]
    struct Responses {
        input_tokens: u64,
        #[serde(default)]
        output_tokens: Option<u64>,
        #[serde(default)]
        total_tokens: Option<u64>,
        #[serde(default)]
        input_tokens_details: Option<ResponsesInputDetails>,
        #[serde(default)]
        output_tokens_details: Option<ResponsesOutputDetails>,
    }
    #[derive(Deserialize)]
    struct ResponsesInputDetails {
        #[serde(default)]
        cached_tokens: Option<u64>,
    }
    #[derive(Deserialize)]
    struct ResponsesOutputDetails {
        #[serde(default)]
        reasoning_tokens: Option<u64>,
    }
    #[derive(Deserialize)]
    struct Anthropic {
        input_tokens: u64,
        #[serde(default)]
        output_tokens: Option<u64>,
        #[serde(default)]
        cache_read_input_tokens: Option<u64>,
        #[serde(default)]
        cache_creation_input_tokens: Option<u64>,
    }
    let envelope: Envelope = serde_json::from_slice(body).ok()?;
    let usage = envelope.usage?;
    if let Ok(openai) = OpenAi::deserialize(&usage) {
        // Output is the remainder of the total when unreported, as rig reads
        // it; a total left out stays out, for `reported` to fill.
        let output = openai.completion_tokens.or_else(|| {
            openai
                .total_tokens
                .map(|total| total.saturating_sub(openai.prompt_tokens))
        });
        return Some(
            rig::completion::Usage::new()
                .input_tokens(openai.prompt_tokens)
                .output_tokens(output)
                .total_tokens(openai.total_tokens)
                .cached_input_tokens(openai.prompt_tokens_details.and_then(|d| d.cached_tokens))
                .reasoning_tokens(
                    openai
                        .completion_tokens_details
                        .and_then(|d| d.reasoning_tokens),
                ),
        );
    }
    // Anthropic's usage has none of the three keys that mark a Responses one.
    let is_responses = [
        "total_tokens",
        "input_tokens_details",
        "output_tokens_details",
    ]
    .iter()
    .any(|key| usage.get(key).is_some());
    if is_responses && let Ok(responses) = Responses::deserialize(&usage) {
        return Some(
            rig::completion::Usage::new()
                .input_tokens(responses.input_tokens)
                .output_tokens(responses.output_tokens)
                .total_tokens(responses.total_tokens)
                .cached_input_tokens(responses.input_tokens_details.and_then(|d| d.cached_tokens))
                .reasoning_tokens(
                    responses
                        .output_tokens_details
                        .and_then(|d| d.reasoning_tokens),
                ),
        );
    }
    let anthropic = Anthropic::deserialize(&usage).ok()?;
    let read = anthropic.cache_read_input_tokens.unwrap_or(0);
    let written = anthropic.cache_creation_input_tokens.unwrap_or(0);
    let input = anthropic.input_tokens + read + written;
    Some(
        rig::completion::Usage::new()
            .input_tokens(input)
            .output_tokens(anthropic.output_tokens)
            .total_tokens(anthropic.output_tokens.map(|output| input + output))
            .cached_input_tokens(anthropic.cache_read_input_tokens)
            .cache_creation_input_tokens(anthropic.cache_creation_input_tokens),
    )
}

/// Report a completion that came back with nothing to show for itself.
///
/// A response carrying no text and no tool call is a turn the user paid for and
/// cannot see. Rig treats it as an ordinary success -- `output` is the text
/// parts concatenated, so a reasoning-only turn is simply the empty string --
/// and every layer above here has already lost the provider's own account of
/// what happened. This is the last point that still holds it.
///
/// Deliberately keyed on the *decoded* content rather than on the finish
/// reason: that check is free on every turn, and the raw response is only
/// serialized in the rare case that already went wrong.
fn report_textless_completion(model: &str, response: &CompletionResponse, max_tokens: Option<u64>) {
    // An empty text part is not content: it is what an empty provider turn
    // decodes to, so treating it as "the model spoke" is exactly the mistake
    // this function exists to catch.
    let showed_something = response.choice.iter().any(|part| match part {
        AssistantContent::Text(text) => !text.text.trim().is_empty(),
        AssistantContent::ToolCall(_) => true,
        _ => false,
    });
    if showed_something {
        return;
    }

    let ceiling = match max_tokens {
        Some(limit) => format!("the request carried max-tokens = {limit}"),
        None => {
            "the request carried no max-tokens, so the provider's own default applied".to_string()
        }
    };
    match provider_finish_reason(&response.raw) {
        Some(reason) => tracing::warn!(
            "{model} produced no text and no tool call this turn (provider finish reason: \
             {reason:?}); {ceiling}."
        ),
        None => {
            tracing::warn!("{model} produced no text and no tool call this turn; {ceiling}.")
        }
    }
}

/// The provider's own word for why generation stopped, from the completion's
/// document: the provider's reply as rig received it, which it keeps beside
/// the normalized reason. A response rig made nothing of is read from its
/// bytes instead ([`body_finish_reason`]), which is the same reading.
fn provider_finish_reason(raw: &serde_json::Value) -> Option<String> {
    let word = raw
        .get("choices")
        .and_then(|choices| choices.get(0))
        .and_then(|choice| choice.get("finish_reason"))
        .or_else(|| raw.get("stop_reason"))
        .and_then(serde_json::Value::as_str);
    match word {
        Some(word) => Some(word.to_string()),
        None => responses_word(
            raw.get("status").and_then(serde_json::Value::as_str),
            raw.pointer("/incomplete_details/reason")
                .and_then(serde_json::Value::as_str),
        ),
    }
}

/// A Responses reply's word for why generation stopped: its `status`, which is
/// `completed` for a reply that ran its course, and for one `incomplete` the
/// reason it gives, `max_output_tokens` or `content_filter`.
fn responses_word(status: Option<&str>, incomplete_reason: Option<&str>) -> Option<String> {
    match (status?, incomplete_reason) {
        ("incomplete", Some(reason)) => Some(reason.to_string()),
        (status, _) => Some(status.to_string()),
    }
}

/// The provider's own word for why generation stopped, from a `200`'s body:
/// `None` when it names none, or is of neither provider's shape.
///
/// Every dialect is checked because all are reachable:
/// `choices[0].finish_reason` is the Chat Completions shape, `stop_reason` the
/// Anthropic one and `status` the Responses one. It is read for every attempt that is answered, so it names
/// only the two fields and builds nothing of the reply.
pub(crate) fn body_finish_reason(body: &[u8]) -> Option<String> {
    #[derive(Deserialize)]
    struct Choice {
        finish_reason: Option<String>,
    }
    #[derive(Deserialize)]
    struct Incomplete {
        reason: Option<String>,
    }
    #[derive(Deserialize)]
    struct Envelope {
        choices: Option<Vec<Choice>>,
        stop_reason: Option<String>,
        status: Option<String>,
        incomplete_details: Option<Incomplete>,
    }
    let envelope: Envelope = serde_json::from_slice(body).ok()?;
    envelope
        .choices
        .and_then(|choices| choices.into_iter().next())
        .and_then(|choice| choice.finish_reason)
        .or(envelope.stop_reason)
        .or_else(|| {
            responses_word(
                envelope.status.as_deref(),
                envelope
                    .incomplete_details
                    .as_ref()
                    .and_then(|details| details.reason.as_deref()),
            )
        })
}

/// The retry loop. A free function rather than a method because the future
/// `send` returns is `'static` and so may not borrow `&self`. Each retry is
/// recorded in `retries`.
async fn send_with_retry(
    client: reqwest::Client,
    policy: RetryPolicy,
    retries: Retries,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> rig::http_client::Result<Response<LazyBody>> {
    let url = uri.to_string();
    // `tokio::time::Instant`, not `std`, so `start_paused` tests see the
    // sleeps below advance the same clock this is measured against.
    let started = tokio::time::Instant::now();
    let mut attempt = 0u32;
    // Whether any attempt has got bytes back from the endpoint. Latches on and
    // never clears: once the endpoint has answered, a later failure to
    // reconnect is a provider having a bad minute rather than an address that
    // was never right, so the full budget applies for the rest of the request.
    let mut answered = false;
    loop {
        // A place among the session's requests in flight, held from here until
        // the attempt has been recorded -- a `2xx`'s by the model layer, with
        // its usage -- or has failed, and never through a backoff. Taken
        // before the attempt is named, so a request still waiting its turn is
        // no attempt yet, and one dropped while it waits leaves the queue
        // having held nothing.
        let place = retries.slot.ledger().place().await;
        // Checked once the place is held, so the budget is as the attempt that
        // held it last left it. A refused request is no attempt: nothing was
        // sent.
        if retries.slot.ledger().budget_spent() {
            return Err(HttpError::permanent(BudgetSpent));
        }
        // An attempt from here: one that is dropped in flight -- its round
        // dropped -- records itself as cancelled.
        let pending = retries.slot.sending();
        let sent = client
            .request(method.clone(), url.clone())
            .headers(headers.clone())
            .body(body.clone())
            .send()
            .await;

        let (err, retry_after) = match sent {
            Ok(response) if response.status().is_success() => {
                answered = true;
                let status = response.status();
                let headers = response.headers().clone();
                let retry_after = headers
                    .get(reqwest::header::RETRY_AFTER)
                    .and_then(|value| value.to_str().ok())
                    .and_then(|value| parse_retry_after(value, jiff::Timestamp::now()));
                match response.bytes().await {
                    Ok(bytes) => {
                        // Only a complete body moves to the model layer, which
                        // records its usage and whether rig could use it.
                        // Outside a call nothing holds the place past here.
                        if let Some(answered) = pending.map(|pending| pending.answered(place)) {
                            answered.arrived(&bytes);
                        }
                        return into_lazy_response(status, headers, bytes);
                    }
                    Err(error) => (HttpError::transient(error), retry_after),
                }
            }
            Ok(response) => {
                answered = true;
                let status = response.status();
                // Read before `text()` consumes the response.
                let retry_after = response
                    .headers()
                    .get(reqwest::header::RETRY_AFTER)
                    .and_then(|value| value.to_str().ok())
                    .and_then(|value| parse_retry_after(value, jiff::Timestamp::now()));
                // Mirrors rig-reqwest's own `non_success_status_error`, so a
                // failure that escapes this loop is shaped exactly as it would
                // have been without the wrapper -- status, headers and body --
                // which is what keeps rig's `provider_response_*` readers
                // working.
                //
                // Reading the body to completion also matters on the *retry*
                // path, where the message is dropped unused: abandoning a
                // partially-read body makes hyper drop the connection instead
                // of returning it to the pool, so the retry would pay a fresh
                // TCP and TLS handshake to save a few KiB of read.
                let response_headers = response.headers().clone();
                let message = response
                    .text()
                    .await
                    .unwrap_or_else(|error| format!("failed to read error response body: {error}"));
                let refused = policy_code(status, &message);
                let err = HttpError::non_success_with_details(status, response_headers, message);
                if !is_retryable_status(status) {
                    settle_failed(pending, &err, refused);
                    return Err(err);
                }
                (err, retry_after)
            }
            // A request that cannot succeed as sent fails the same way however
            // often it is sent, so it is final at once rather than spending the
            // budget -- and with it a failover chain's -- on replays.
            Err(error) if is_permanent(&error) => {
                let err = HttpError::permanent(error);
                settle_failed(pending, &err, None);
                return Err(err);
            }
            // Read timeouts, connection resets, and the like -- all
            // retry-worthy, and none of them carry a `Retry-After`.
            Err(error) => {
                // Read here because the box below erases the concrete type, so
                // this is the only place a connect failure is still knowable.
                answered |= !error.is_connect();
                (HttpError::transient(error), None)
            }
        };

        // The attempt is over, its error body read: the wait before the next
        // holds no place.
        drop(place);
        let label = failure_label(&err);
        let ids = pending.map(|pending| pending.failed(label.clone(), None));
        let elapsed = started.elapsed();
        let Some(delay) = next_delay(&policy, attempt, elapsed, answered, retry_after, jitter())
        else {
            return Err(err);
        };
        // The budget shown is the one actually being spent against, so a
        // connect failure does not count down against a ten-minute bound it
        // will never reach.
        tracing::warn!(
            "LLM call to {} failed ({label}); retry in {:.1}s ({}; {}s/{}s spent)",
            retries.model,
            delay.as_secs_f64(),
            if retry_after.is_some() {
                "Retry-After"
            } else {
                "backoff"
            },
            elapsed.as_secs(),
            policy.bound(answered).as_secs(),
        );
        if let Some(ids) = ids {
            retries.record(attempt + 1, delay, &label, ids);
        }
        tokio::time::sleep(delay).await;
        attempt += 1;
    }
}

/// Record the attempt `pending` as failed with `err`, when it is one, and as
/// `refused` on content policy, when its body gave such a code.
fn settle_failed(
    pending: Option<Pending>,
    err: &HttpError,
    refused: Option<&str>,
) -> Option<(CallId, AttemptId)> {
    pending.map(|pending| pending.failed(failure_label(err), refused))
}

/// Repackage a successful response whose body was read inside the retry loop.
/// rig expects a lazy body, but awaiting it performs no more I/O: transport
/// failures have already been retried, and the usage hook has seen the whole
/// body even if rig cannot turn it into a completion.
fn into_lazy_response(
    status: StatusCode,
    headers: HeaderMap,
    bytes: Bytes,
) -> rig::http_client::Result<Response<LazyBody>> {
    let mut res = Response::builder().status(status);
    if let Some(hs) = res.headers_mut() {
        *hs = headers;
    }
    let body: LazyBody = Box::pin(async move { Ok(bytes) });
    res.body(body).map_err(HttpError::Protocol)
}

/// The status a provider answered `err` with, whichever shape rig hands it on
/// in: its own report of the response, or the HTTP client's.
pub(crate) fn status_of(err: &ProviderError) -> Option<StatusCode> {
    match err {
        ProviderError::Http(http) => match &**http {
            HttpError::InvalidStatusCodeWithDetails { status, .. } => Some(*status),
            _ => None,
        },
        other => other.provider_response_status(),
    }
}

/// The retry-worthy statuses: request timeouts, "too early", rate limits, and
/// the server-side 5xx family. Everything else -- other 4xx especially -- is
/// terminal, because replaying it would fail the same way.
///
/// The 5xx family is taken whole because providers put nonstandard codes in
/// it -- Anthropic's `529` overloaded, Cloudflare's `520`-`527` -- that an
/// explicit list of the standard ones misses.
fn is_retryable_status(status: StatusCode) -> bool {
    status.is_server_error() || matches!(status.as_u16(), 408 | 425 | 429)
}

/// A transport error that no replay of the same request can clear: one reqwest
/// could not build, or a redirect its policy refused to follow -- a loop that
/// reached its limit, say. Every other transport error is a timeout, a dropped
/// connection, or the like, which can.
fn is_permanent(error: &reqwest::Error) -> bool {
    error.is_builder() || error.is_redirect()
}

/// Pre-jitter backoff in seconds: `base_delay * 2^attempt`, capped at
/// `max_delay`. Factored out so the (deterministic) schedule is testable.
fn backoff_secs(policy: &RetryPolicy, attempt: u32) -> f64 {
    let factor = 2f64.powi(attempt.min(16) as i32);
    (policy.base_delay.as_secs_f64() * factor).min(policy.max_delay.as_secs_f64())
}

/// Equal jitter: a random factor in `[0.5, 1.0]`, so a fleet of clients that
/// tripped the same limit does not retry in lockstep.
fn jitter() -> f64 {
    rand::rng().random_range(0.5..=1.0)
}

/// Parse a `Retry-After` value, which RFC 9110 gives in either of two forms:
/// delta-seconds (`"120"`) or an HTTP-date (`"Wed, 21 Oct 2015 07:28:00 GMT"`).
/// A date already in the past yields [`Duration::ZERO`]; anything unparseable
/// yields `None`, which sends the caller back to its backoff curve.
///
/// Only the IMF-fixdate form of an HTTP-date is read, which is what RFC 9110
/// requires a sender to emit. The two obsolete forms it still permits a
/// *recipient* to accept -- RFC 850 and asctime -- fall to `None` and so to the
/// backoff curve, which is a fine outcome for a header nobody sends that way.
///
/// `now` is a parameter rather than read here so the date branch is testable
/// without freezing the clock.
fn parse_retry_after(value: &str, now: jiff::Timestamp) -> Option<Duration> {
    let value = value.trim();
    if let Ok(secs) = value.parse::<u64>() {
        return Some(Duration::from_secs(secs));
    }
    let deadline = jiff::fmt::rfc2822::parse(value).ok()?.timestamp();
    // A negative span means the date has passed: retry now, not never.
    Some(Duration::try_from(now.duration_until(deadline)).unwrap_or(Duration::ZERO))
}

/// How long to wait before the next attempt, or `None` to give up.
///
/// `jitter` is injected so the whole decision -- including the budget
/// arithmetic -- is unit-testable with no RNG and no sleeping. `answered` says
/// whether any attempt has produced a response, which picks the bound:
/// see [`RetryPolicy::bound`].
fn next_delay(
    policy: &RetryPolicy,
    attempt: u32,
    elapsed: Duration,
    answered: bool,
    retry_after: Option<Duration>,
    jitter: f64,
) -> Option<Duration> {
    let remaining = policy.left(answered, elapsed);
    let delay = match retry_after {
        // No jitter on a server-named delay: the server told us when to come
        // back, and jittering *down* means hammering it early.
        Some(after) => after.min(MAX_RETRY_AFTER),
        None => Duration::from_secs_f64(backoff_secs(policy, attempt) * jitter),
    };
    let delay = delay.max(MIN_DELAY);
    // The remaining budget is a stop, not a truncation. Sleeping less than the
    // server asked burns the delay and retries too early, and there would be no
    // budget left for the attempt to finish anyway.
    (delay < remaining).then_some(delay)
}

/// A short label for a failure: the status line, or the transport error. Never
/// the provider's error body -- a rate-limited gateway's body runs to kilobytes
/// of nested JSON.
///
/// A code with no standard reason phrase is shown bare: `StatusCode`'s own
/// `Display` would print `529 <unknown status code>`, which says nothing more
/// and runs the line long.
fn failure_label(err: &HttpError) -> String {
    match err {
        HttpError::InvalidStatusCodeWithDetails { status: code, .. } => {
            match code.canonical_reason() {
                Some(_) => format!("HTTP {code}"),
                None => format!("HTTP {}", code.as_u16()),
            }
        }
        HttpError::Transient(inner) | HttpError::Permanent(inner) => {
            format!("connection error: {}", with_innermost_cause(inner.as_ref()))
        }
        other => other.to_string(),
    }
}

/// The innermost link of `err`'s `source()` chain: `err` itself when it has no
/// source.
pub(super) fn innermost_cause<'a>(
    err: &'a (dyn std::error::Error + 'static),
) -> &'a (dyn std::error::Error + 'static) {
    let mut cause = err;
    while let Some(next) = cause.source() {
        cause = next;
    }
    cause
}

/// An error's `Display` followed by the innermost link of its `source()` chain.
///
/// reqwest's own text is the kind of failure and the URL; whether the connect
/// was refused, the lookup failed, or TLS did not match is only in the chain.
/// One link rather than all of them, since this is a status line. Left alone
/// when there is no source or the outer text already says it.
fn with_innermost_cause(err: &(dyn std::error::Error + 'static)) -> String {
    let outer = err.to_string();
    let cause = innermost_cause(err).to_string();
    if outer.contains(&cause) {
        outer
    } else {
        format!("{outer}: {cause}")
    }
}

/// [`failure_label`] for a transport failure, which is the one kind of failure
/// it words better than rig's `Display` does: that wraps the same outer text
/// behind `Http client error:` and drops the cause. `None` for anything else.
fn transport_label(err: &ProviderError) -> Option<String> {
    match err {
        ProviderError::Http(http)
            if matches!(&**http, HttpError::Transient(_) | HttpError::Permanent(_)) =>
        {
            Some(failure_label(http))
        }
        _ => None,
    }
}

/// The label for a failed candidate in a failover chain's move line and
/// `tried` rows: a transport failure reads as it does on a retry line, and
/// anything else keeps rig's own text.
pub(crate) fn candidate_failure_label(err: &ProviderError) -> String {
    transport_label(err).unwrap_or_else(|| err.to_string())
}

/// A failed round's cause, as its error words it: a transport failure reads as
/// it does on a retry line, and anything else keeps rig's own text.
///
/// For a lone candidate, whose error reaches the round unwrapped; a chain's is
/// worded row by row with [`candidate_failure_label`].
pub(crate) fn prompt_failure_text(err: &PromptError) -> String {
    match err {
        PromptError::Provider(failed) => transport_label(failed),
        _ => None,
    }
    .unwrap_or_else(|| err.to_string())
}

/// Classify an HTTP failure as transient -- the same predicate the retry loop
/// applies, so what a chain calls recoverable is exactly what was retried.
fn is_transient(err: &HttpError) -> bool {
    match err {
        HttpError::InvalidStatusCodeWithDetails { status, .. } => is_retryable_status(*status),
        HttpError::Transient(_) => true,
        _ => false,
    }
}

/// Could this failure clear without a change to the config?
///
/// A transient transport failure, or a status the HTTP loop retried until its
/// budget stopped it -- which rig hands on as the provider's response, its
/// status kept -- and an unusable reply. [`RetryingModel`] re-rolls the latter
/// until its attempts run out, except for content-policy refusals: those need
/// a different request, which the chain assembles, not an identical retry.
/// Everything else -- a `401`, a model that does not exist, a provider-reported
/// fault -- is terminal: no number of resends satisfies it.
///
/// Defined here, beside the loops whose classes it unions, so it cannot drift
/// from what was retried. It answers for the *same* request only: a failover
/// chain's `may_clear` starts from it and adds what the next round, which sends
/// a different request, can get past.
///
/// A wrong `base-url` fails with a connection error, which is transient by
/// this predicate. The wait before it is bounded by [`CONNECT_BUDGET`], so a
/// typo costs seconds rather than minutes.
pub(crate) fn is_recoverable(err: &ProviderError) -> bool {
    match err {
        ProviderError::Http(http) => is_transient(http),
        ProviderError::Response(_) | ProviderError::Truncated => true,
        other => status_of(other).is_some_and(is_retryable_status),
    }
}

#[cfg(test)]
mod tests {
    use rig::completion::message::Origin;
    use rig::driver::{Exchange, Model, Opened, Opening, Transport};
    use rig::test_utils::{MOCK_API, MOCK_PROVIDER, MockFrame, MockScript};

    use super::*;
    use crate::agent::budget::Budget;
    use crate::agent::mock_http::{Link, REFUSED_PORT, refused_cause, transport_failure};

    /// A non-success status as the HTTP loop hands it back once its retries
    /// are spent.
    fn http_error(code: u16) -> HttpError {
        HttpError::non_success_with_details(
            StatusCode::from_u16(code).unwrap(),
            HeaderMap::new(),
            "boom".to_string(),
        )
    }

    /// [`http_error`], as rig's driver classifies it: the provider's response,
    /// its status kept.
    fn http_status(code: u16) -> ProviderError {
        ProviderError::from_transport_error(http_error(code))
    }

    fn at(text: &str) -> jiff::Timestamp {
        text.parse().expect("fixed timestamp")
    }

    /// The only 4xx statuses that retry; the tables below split 4xx on it.
    const RETRYABLE_4XX: [u16; 3] = [408, 425, 429];

    #[test]
    fn transport_retry_class_is_preserved_without_downcasting() {
        for (permanent, recoverable) in [(false, true), (true, false)] {
            let source = std::io::Error::other("transport refused");
            let http = if permanent {
                HttpError::permanent(source)
            } else {
                HttpError::transient(source)
            };
            let err = ProviderError::Http(Arc::new(http));
            assert_eq!(is_recoverable(&err), recoverable);
            assert_eq!(
                candidate_failure_label(&err),
                "connection error: transport refused"
            );
        }
    }

    #[test]
    fn retryable_status_codes_are_transient() {
        for code in RETRYABLE_4XX.into_iter().chain(500..=599) {
            let status = StatusCode::from_u16(code).unwrap();
            assert!(is_retryable_status(status), "{code} should retry");
            assert!(
                is_recoverable(&http_status(code)),
                "{code} should be recoverable to a chain too",
            );
        }
    }

    #[test]
    fn client_errors_are_terminal() {
        for code in (400..=499).filter(|code| !RETRYABLE_4XX.contains(code)) {
            let status = StatusCode::from_u16(code).unwrap();
            assert!(!is_retryable_status(status), "{code} should not retry");
            assert!(
                !is_recoverable(&http_status(code)),
                "{code} should stay terminal to a chain",
            );
        }
    }

    #[test]
    fn a_nonstandard_status_is_labeled_by_its_code() {
        let label_of = |code| failure_label(&http_error(code));
        assert_eq!(label_of(529), "HTTP 529");
        assert_eq!(label_of(503), "HTTP 503 Service Unavailable");
    }

    #[test]
    fn transport_errors_are_transient() {
        let io = std::io::Error::new(std::io::ErrorKind::TimedOut, "read timed out");
        let err = ProviderError::Http(Arc::new(HttpError::transient(io)));
        assert!(is_recoverable(&err));
    }

    /// What either loop retried is recoverable, and nothing else is: a
    /// provider-reported fault may well be a misconfiguration no retry and no
    /// resend can fix. A response that did not decode is not retried either,
    /// though a later round may get past it (`failover::may_clear`).
    #[test]
    fn only_what_a_loop_retries_is_recoverable() {
        assert!(is_recoverable(&ProviderError::Response("empty".into())));
        assert!(is_recoverable(&http_status(503)));
        assert!(!is_recoverable(&ProviderError::Provider("nope".into())));
        assert!(!is_recoverable(&ProviderError::Json(Arc::new(
            serde_json::from_str::<()>("{").unwrap_err()
        ))));
    }

    /// A reply is unusable when the provider ended it for its content, said
    /// the turn failed, or cut it off with nothing in it; an empty reply the
    /// model ended on its own, and any reply with something in it, is not.
    #[test]
    fn a_reply_no_model_ended_is_unusable_and_names_the_providers_reason() {
        let reply = |choice: Vec<AssistantContent>, finish: Option<FinishReason>, raw| {
            CompletionResponse::new(
                choice,
                rig::completion::Usage::new(),
                Origin::new("openai.chat", "openai", "m"),
                raw,
            )
            .with_optional_finish_reason(finish)
        };
        let empty = Vec::new();
        let text = vec![AssistantContent::text("hi")];
        let raw = |word: &str| serde_json::json!({ "choices": [{ "finish_reason": word }] });

        assert_eq!(
            unusable_reply(&reply(empty.clone(), None, serde_json::Value::Null)),
            None
        );
        assert_eq!(
            unusable_reply(&reply(empty.clone(), Some(FinishReason::Stop), raw("stop"))),
            None
        );
        assert_eq!(
            unusable_reply(&reply(
                text.clone(),
                Some(FinishReason::Length),
                raw("length")
            )),
            None
        );
        assert_eq!(
            unusable_reply(&reply(
                empty.clone(),
                Some(FinishReason::Length),
                raw("length")
            )),
            Some("finish reason length: the reply holds no text and no tool call".into())
        );
        // A tool-call reason says the model called a tool, and an empty reply
        // holds no call: the reply is defective, not a model that stopped.
        assert_eq!(
            unusable_reply(&reply(
                empty.clone(),
                Some(FinishReason::ToolCalls),
                serde_json::json!({ "stop_reason": "tool_use" })
            )),
            Some("finish reason tool_use: the reply holds no text and no tool call".into())
        );
        assert_eq!(
            unusable_reply(&reply(
                empty.clone(),
                Some(FinishReason::ToolCalls),
                raw("tool_calls")
            )),
            Some("finish reason tool_calls: the reply holds no text and no tool call".into())
        );
        assert_eq!(
            unusable_reply(&reply(
                empty.clone(),
                Some(FinishReason::Length),
                serde_json::Value::Null
            )),
            Some("finish reason length: the reply holds no text and no tool call".into()),
            "rig's own reason stands in when the document names none"
        );
        // The provider's own word, as its document spells it, even with text.
        assert_eq!(
            unusable_reply(&reply(
                text.clone(),
                Some(FinishReason::ContentFilter),
                raw("refusal")
            )),
            Some("finish reason refusal: the provider ended the reply for its content".into())
        );
        let mut failed = reply(text, Some(FinishReason::Stop), raw("stop"));
        failed.error = Some("overloaded".into());
        assert_eq!(
            unusable_reply(&failed),
            Some("the provider failed the turn: overloaded".into())
        );
    }

    /// A model that answers every request `200` with a reply nothing can be
    /// made of -- cut off at its ceiling with nothing in it -- and counts
    /// them. It stands in for the HTTP layer too: each request it answers is
    /// one `slot` names.
    #[derive(Clone)]
    struct AlwaysUnusable(std::sync::Arc<std::sync::atomic::AtomicUsize>, CallSlot);

    impl Transport<MockScript> for AlwaysUnusable {
        fn send(&self, _request: CompletionRequest, _exchange: Exchange) -> Opening<MockFrame> {
            self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if let Some(sent) = self.1.sending() {
                sent.answered(None);
            }
            let empty = CompletionResponse::new(
                Vec::new(),
                rig::completion::Usage::new(),
                Origin::new(MOCK_API, MOCK_PROVIDER, ""),
                serde_json::Value::Null,
            )
            .with_optional_finish_reason(Some(FinishReason::Length));
            Opening::ready(Opened::new(futures_util::stream::iter([Ok(
                MockFrame::Response(Box::new(empty)),
            )])))
        }
    }

    /// [`AlwaysUnusable`] as the model a [`RetryingModel`] wraps.
    fn always_unusable(
        calls: &std::sync::Arc<std::sync::atomic::AtomicUsize>,
        slot: CallSlot,
    ) -> DynModel<Completion> {
        Model::new(
            MockScript::default(),
            AlwaysUnusable(std::sync::Arc::clone(calls), slot),
        )
        .erase()
    }

    /// What [`AlwaysUnusable`]'s reply fails as.
    const UNUSABLE: &str = "finish reason length: the reply holds no text and no tool call";

    /// A provider refusal, either decoded or rejected by rig. Like the real
    /// HTTP layer, it reports the body before the model layer settles it.
    #[derive(Clone)]
    struct Refusing {
        calls: Arc<std::sync::atomic::AtomicUsize>,
        slot: CallSlot,
        raw: serde_json::Value,
        finish: Option<FinishReason>,
        text: bool,
        undecodable: bool,
    }

    impl Transport<MockScript> for Refusing {
        fn send(&self, _request: CompletionRequest, _exchange: Exchange) -> Opening<MockFrame> {
            self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if let Some(sent) = self.slot.sending() {
                sent.answered(None)
                    .arrived(&Bytes::from(serde_json::to_vec(&self.raw).unwrap()));
            }
            let frame = if self.undecodable {
                Err(ProviderError::Response("no completion".into()))
            } else {
                let choice = if self.text {
                    vec![AssistantContent::text("partial reply")]
                } else {
                    Vec::new()
                };
                Ok(MockFrame::Response(Box::new(
                    CompletionResponse::new(
                        choice,
                        rig::completion::Usage::new(),
                        Origin::new(MOCK_API, MOCK_PROVIDER, ""),
                        self.raw.clone(),
                    )
                    .with_optional_finish_reason(self.finish.clone()),
                )))
            };
            Opening::ready(Opened::new(futures_util::stream::iter([frame])))
        }
    }

    /// Refusals stay errors and are recorded, but never spend an identical
    /// request on a re-roll. Neither rig decoding the reply nor finding some
    /// text in it changes that; rig's normalized reason also suffices alone.
    #[tokio::test]
    async fn content_refusals_end_the_reroll_without_hiding_the_failure() {
        let reasons = [
            (
                serde_json::json!({"choices": [{"finish_reason": "content_filter"}]}),
                None,
            ),
            (serde_json::json!({"stop_reason": "refusal"}), None),
            (
                serde_json::json!({
                    "status": "incomplete",
                    "incomplete_details": {"reason": "content_filter"}
                }),
                None,
            ),
            (serde_json::Value::Null, Some(FinishReason::ContentFilter)),
        ];
        for (raw, finish) in reasons {
            for (text, undecodable) in [(false, false), (true, false), (false, true)] {
                // A body rig rejected has no normalized reason to read.
                if undecodable && raw.is_null() {
                    continue;
                }
                let dir = tempfile::tempdir().unwrap();
                let events = crate::events::opened(dir.path()).await;
                let slot = CallSlot::new(
                    crate::agent::ledger::Ledger::new(events.clone(), None, None),
                    events.clone(),
                    None,
                );
                slot.begin_call();
                slot.candidate(&Budget::with_room("m", 100_000).identified("m"), None);
                let calls = Arc::default();
                let model = RetryingModel::new(
                    Model::new(
                        MockScript::default(),
                        Refusing {
                            calls: Arc::clone(&calls),
                            slot: slot.clone(),
                            raw: raw.clone(),
                            finish: finish.clone(),
                            text,
                            undecodable,
                        },
                    )
                    .erase(),
                    RetryPolicy::default(),
                    Retries::new(slot.clone(), "m"),
                );
                let error = model
                    .completion(CompletionRequest::new("hi"))
                    .await
                    .unwrap_err();
                assert!(matches!(error, ProviderError::Response(_)), "{error}");
                assert_eq!(
                    calls.load(std::sync::atomic::Ordering::SeqCst),
                    1,
                    "raw={raw}, text={text}, undecodable={undecodable}"
                );
                events.close().await.unwrap();
                let records = crate::events::recorded(dir.path());
                assert!(crate::events::of_kind(&records, "model.retry").is_empty());
                let attempts = crate::events::of_kind(&records, "model.attempt");
                assert_eq!(attempts.len(), 1);
                assert!(
                    attempts[0]["error"]
                        .as_str()
                        .unwrap()
                        .contains("finish reason")
                );
                if let Some(reason) = provider_finish_reason(&raw) {
                    assert_eq!(attempts[0]["finish_reason"], reason);
                    assert_eq!(slot.filtered().as_deref(), Some(reason.as_str()));
                }
            }
        }
    }

    /// The count is what has to stop a provider answering empty forever: an
    /// unusable response comes back in milliseconds, so on the default
    /// ten-minute budget the backoff curve alone would keep re-rolling for the
    /// whole of it with the user watching. `start_paused` means the waits cost
    /// this test no wall clock.
    #[tokio::test(start_paused = true)]
    async fn an_endlessly_unusable_response_gives_up_after_a_bounded_number_of_tries() {
        let calls: std::sync::Arc<std::sync::atomic::AtomicUsize> = std::sync::Arc::default();
        let model = RetryingModel::new(
            always_unusable(&calls, CallSlot::default()),
            RetryPolicy::default(),
            Retries::default(),
        );

        let err = model
            .completion(CompletionRequest::new("hi"))
            .await
            .expect_err("a model that only ever answers empty never recovers");

        assert!(
            matches!(&err, ProviderError::Response(message) if message == UNUSABLE),
            "{err}"
        );
        assert_eq!(
            calls.load(std::sync::atomic::Ordering::SeqCst),
            1 + RESPONSE_RETRY_ATTEMPTS as usize,
            "the first try plus the bounded re-rolls, and not one more",
        );
    }

    /// With retries off the wrapper is a pass-through: one call, no clone of
    /// the request, no wait.
    #[tokio::test]
    async fn a_zero_budget_makes_the_first_unusable_response_final() {
        let calls: std::sync::Arc<std::sync::atomic::AtomicUsize> = std::sync::Arc::default();
        let model = RetryingModel::new(
            always_unusable(&calls, CallSlot::default()),
            RetryPolicy {
                budget: Duration::ZERO,
                ..RetryPolicy::default()
            },
            Retries::default(),
        );

        model
            .completion(CompletionRequest::new("hi"))
            .await
            .expect_err("the first failure is final");

        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    /// Each re-roll is recorded as the model's, with the attempt that failed,
    /// the wait before the next, and why -- not only announced. On the real
    /// clock: the log's writer is a task doing file I/O, which a paused clock
    /// would race. The floor on a delay keeps it to a fifth of a second.
    #[tokio::test]
    async fn each_retry_is_recorded() {
        let dir = tempfile::tempdir().expect("a log dir");
        let events = crate::events::opened(dir.path()).await;
        let slot = CallSlot::new(
            crate::agent::ledger::Ledger::new(events.clone(), None, None),
            events.clone(),
            None,
        );
        slot.begin_call();
        slot.candidate(
            &Budget::with_room("sonnet", 100_000).identified("claude-sonnet-4-6"),
            Some(4096),
        );
        let model = RetryingModel::new(
            always_unusable(&std::sync::Arc::default(), slot.clone()),
            RetryPolicy {
                base_delay: Duration::from_millis(1),
                ..RetryPolicy::default()
            },
            Retries::new(slot, "sonnet"),
        );

        model
            .completion(CompletionRequest::new("hi"))
            .await
            .expect_err("a model that only ever answers empty never recovers");
        events.close().await.expect("the log is finished");

        let records = crate::events::recorded(dir.path());
        let retries = crate::events::of_kind(&records, "model.retry");
        let floor = MIN_DELAY.as_secs_f64();
        let expected: Vec<serde_json::Value> = (1..=RESPONSE_RETRY_ATTEMPTS)
            .map(|attempt| {
                serde_json::json!({
                    "model": "sonnet",
                    "attempt": attempt,
                    "delay": floor,
                    "error": unusable(UNUSABLE),
                    "call_id": 1,
                    "attempt_id": attempt,
                })
            })
            .collect();
        assert_eq!(retries, expected.iter().collect::<Vec<_>>());
        // Each try was a request of its own, of the one call, and none reported
        // what it used.
        let attempts = crate::events::of_kind(&records, "model.attempt");
        assert_eq!(attempts.len(), 1 + RESPONSE_RETRY_ATTEMPTS as usize);
        for (n, attempt) in attempts.iter().enumerate() {
            assert_eq!(attempt["call_id"], 1);
            assert_eq!(attempt["attempt_id"], n + 1);
            assert_eq!(attempt["model"], "sonnet");
            assert_eq!(attempt["identifier"], "claude-sonnet-4-6");
            assert_eq!(attempt["max_tokens"], 4096);
            assert_eq!(attempt["usage"], serde_json::Value::Null);
        }
    }

    fn usage_in(body: serde_json::Value) -> Option<Usage> {
        body_usage(&serde_json::to_vec(&body).expect("serializes"))
    }

    #[test]
    fn a_finish_reason_is_read_from_either_dialect_and_named_normal_or_a_refusal() {
        let reason = |body: serde_json::Value| {
            body_finish_reason(&serde_json::to_vec(&body).expect("serializes"))
        };
        assert_eq!(
            reason(serde_json::json!({ "choices": [{ "finish_reason": "stop" }] })),
            Some("stop".to_string())
        );
        assert_eq!(
            reason(serde_json::json!({ "content": [], "stop_reason": "end_turn" })),
            Some("end_turn".to_string())
        );
        for none in [
            serde_json::json!({ "choices": [{ "finish_reason": null }] }),
            serde_json::json!({ "choices": [] }),
            serde_json::json!({ "stop_reason": null }),
            serde_json::json!({ "not": "a message" }),
        ] {
            assert_eq!(reason(none.clone()), None, "{none}");
        }
        assert_eq!(body_finish_reason(b"<html>bad gateway</html>"), None);
        assert_eq!(body_finish_reason(b""), None);

        for normal in ["stop", "end_turn"] {
            assert!(is_normal_stop(normal), "{normal}");
        }
        for cut_short in ["length", "max_tokens", "tool_calls", ""] {
            assert!(!is_normal_stop(cut_short), "{cut_short}");
        }
        for refused in ["refusal"].into_iter().chain(POLICY_CODES) {
            assert!(is_content_refusal(refused), "{refused}");
        }
        for answered in ["stop", "end_turn", "length", "max_tokens", "tool_calls", ""] {
            assert!(!is_content_refusal(answered), "{answered}");
        }
    }

    /// A `400` that refuses on content policy is told from any other by the
    /// code in its body, wherever a provider or a gateway puts it.
    #[test]
    fn a_policy_refusal_is_read_from_a_400s_code() {
        let of = |error: serde_json::Value| {
            let body = serde_json::json!({ "error": error }).to_string();
            policy_code(StatusCode::BAD_REQUEST, &body)
        };
        for code in POLICY_CODES {
            assert_eq!(of(serde_json::json!({ "code": code })), Some(code));
            let wrapped = serde_json::json!({
                "code": "400",
                "provider_specific_fields": { "code": code },
            });
            assert_eq!(of(wrapped.clone()), Some(code));
            let body = serde_json::json!({ "error": wrapped }).to_string();
            for status in [StatusCode::UNAUTHORIZED, StatusCode::TOO_MANY_REQUESTS] {
                assert_eq!(policy_code(status, &body), None, "{status}");
            }
        }
        assert_eq!(
            of(serde_json::json!({
                "code": "400",
                "message": "litellm.ContentPolicyViolationError: refused",
                "provider_specific_fields": { "code": "a_policy_not_known_here" },
            })),
            Some(CONTENT_POLICY_VIOLATION)
        );
        for other in [
            serde_json::json!({ "code": "context_length_exceeded", "message": "too long" }),
            serde_json::json!({ "code": 400, "message": "messages: roles must alternate" }),
            serde_json::json!({ "code": null }),
            serde_json::json!("cyber_policy"),
        ] {
            assert_eq!(of(other.clone()), None, "{other}");
        }
        for body in ["", "<html>content_filter</html>", "{}"] {
            assert_eq!(policy_code(StatusCode::BAD_REQUEST, body), None, "{body}");
        }
    }

    #[test]
    fn a_body_without_a_usage_it_can_read_reports_none() {
        for body in [
            serde_json::json!({ "content": [] }),
            serde_json::json!({ "usage": null }),
            serde_json::json!({ "usage": "a lot" }),
            serde_json::json!({ "usage": { "tokens": 5 } }),
            serde_json::json!({ "usage": { "input_tokens": 0, "output_tokens": 0 } }),
        ] {
            assert_eq!(usage_in(body.clone()), None, "{body}");
        }
        assert_eq!(body_usage(b"<html>bad gateway</html>"), None);
        assert_eq!(body_usage(b""), None);
    }

    /// A gateway speaking OpenAI's protocol that also reports Anthropic's
    /// names is read as OpenAI, which is how rig reads its usable replies.
    #[test]
    fn a_usage_in_both_providers_names_is_openais() {
        let both = serde_json::json!({
            "usage": {
                "input_tokens": 1,
                "output_tokens": 1,
                "prompt_tokens": 10,
                "completion_tokens": 4,
                "total_tokens": 14,
            },
        });
        assert_eq!(
            usage_in(both).map(|usage| (usage.input_tokens, usage.total_tokens)),
            Some((10, 14))
        );
    }

    /// A body is read the way rig reads a response it can use: were the two to
    /// disagree, an attempt's usage would depend on whether its reply happened
    /// to be usable.
    #[test]
    fn a_body_reads_as_rig_reads_a_response_it_can_use() {
        use crate::agent::mock_http::Style;

        let fixtures = [
            (
                Style::Messages,
                serde_json::json!({
                    "input_tokens": 12,
                    "output_tokens": 7,
                    "cache_read_input_tokens": 5,
                    "cache_creation_input_tokens": 3,
                }),
            ),
            (
                Style::ChatCompletions,
                serde_json::json!({
                    "prompt_tokens": 12,
                    "completion_tokens": 7,
                    "total_tokens": 19,
                    "prompt_tokens_details": { "cached_tokens": 4 },
                    "completion_tokens_details": { "reasoning_tokens": 2 },
                }),
            ),
            (
                Style::Responses,
                serde_json::json!({
                    "input_tokens": 12,
                    "output_tokens": 7,
                    "total_tokens": 19,
                    "input_tokens_details": { "cached_tokens": 4 },
                    "output_tokens_details": { "reasoning_tokens": 2 },
                }),
            ),
            // A gateway that reports the total but not the output: the output
            // is the remainder.
            (
                Style::ChatCompletions,
                serde_json::json!({ "prompt_tokens": 120, "total_tokens": 200 }),
            ),
            // One that reports no total: the total is the sum.
            (
                Style::ChatCompletions,
                serde_json::json!({ "prompt_tokens": 12, "completion_tokens": 7 }),
            ),
            // Anthropic with no output count, as a reply cut off before any
            // leaves it.
            (Style::Messages, serde_json::json!({ "input_tokens": 12 })),
        ];
        for (style, usage) in fixtures {
            use rig::wire::{Mode, WireFrame, decode_reply};
            let body = style.text("hi").usage(usage).body().clone();
            let bytes = serde_json::to_vec(&body).expect("serializes");
            let request = CompletionRequest::new("hi");
            let rigs = match style {
                Style::Messages => {
                    let wire = rig::providers::anthropic::wire::AnthropicConfig::new("k")
                        .completion(crate::agent::mock_http::MODEL);
                    decode_reply(&wire, &request, Mode::Unary, [WireFrame::Bytes(bytes)])
                }
                Style::ChatCompletions => {
                    let wire = rig::providers::openai::OpenAIConfig::new("k")
                        .chat(crate::agent::mock_http::MODEL);
                    decode_reply(&wire, &request, Mode::Unary, [WireFrame::Bytes(bytes)])
                }
                Style::Responses => {
                    let wire = rig::providers::openai::responses_api::wire::Responses::new(
                        rig::providers::openai::OpenAIConfig::new("k"),
                        crate::agent::mock_http::MODEL,
                    );
                    decode_reply(&wire, &request, Mode::Unary, [WireFrame::Bytes(bytes)])
                }
            }
            .expect("rig decodes it")
            .usage;
            assert!(reported(rigs).is_some(), "{style:?}");
            assert_eq!(usage_in(body), reported(rigs), "{style:?}");
        }
    }

    #[test]
    fn backoff_schedule_grows_then_saturates() {
        // 1, 2, 4, 8, 16, then capped at the policy's max_delay (30).
        let policy = RetryPolicy::default();
        assert_eq!(backoff_secs(&policy, 0), 1.0);
        assert_eq!(backoff_secs(&policy, 1), 2.0);
        assert_eq!(backoff_secs(&policy, 2), 4.0);
        let max = policy.max_delay.as_secs_f64();
        assert_eq!(backoff_secs(&policy, 5), max);
        assert_eq!(backoff_secs(&policy, 50), max);
        // Monotonic non-decreasing.
        for a in 0..20 {
            assert!(backoff_secs(&policy, a) <= backoff_secs(&policy, a + 1));
        }
    }

    #[test]
    fn backoff_jitter_stays_within_bounds() {
        let policy = RetryPolicy::default();
        for attempt in 0..=5 {
            let cap = backoff_secs(&policy, attempt);
            for _ in 0..100 {
                let d = next_delay(&policy, attempt, Duration::ZERO, true, None, jitter())
                    .expect("a fresh budget always allows the first backoff")
                    .as_secs_f64();
                assert!(d >= cap * 0.5 - f64::EPSILON, "{d} < {}", cap * 0.5);
                assert!(d <= cap + f64::EPSILON, "{d} > {cap}");
            }
        }
    }

    #[test]
    fn parse_retry_after_reads_delta_seconds() {
        let now = at("2015-10-21T07:28:00Z");
        assert_eq!(
            parse_retry_after("120", now),
            Some(Duration::from_secs(120))
        );
        assert_eq!(
            parse_retry_after(" 21 ", now),
            Some(Duration::from_secs(21))
        );
        assert_eq!(parse_retry_after("0", now), Some(Duration::ZERO));
        // Clamping is `next_delay`'s job, so an absurd delta still parses.
        assert_eq!(
            parse_retry_after("99999", now),
            Some(Duration::from_secs(99999))
        );
    }

    #[test]
    fn parse_retry_after_reads_http_dates() {
        let now = at("2015-10-21T07:28:00Z");
        assert_eq!(
            parse_retry_after("Wed, 21 Oct 2015 07:29:00 GMT", now),
            Some(Duration::from_secs(60)),
        );
        // Already past: retry now, not never.
        assert_eq!(
            parse_retry_after("Wed, 21 Oct 2015 07:00:00 GMT", now),
            Some(Duration::ZERO),
        );
    }

    #[test]
    fn parse_retry_after_rejects_garbage() {
        let now = at("2015-10-21T07:28:00Z");
        assert_eq!(parse_retry_after("soon", now), None);
        assert_eq!(parse_retry_after("", now), None);
        assert_eq!(parse_retry_after("-5", now), None);
    }

    #[test]
    fn next_delay_prefers_retry_after_over_the_curve() {
        let policy = RetryPolicy::default();
        let delay = next_delay(
            &policy,
            0,
            Duration::ZERO,
            true,
            Some(Duration::from_secs(45)),
            0.5,
        );
        // 45s, unjittered and un-capped by max_delay (30s) -- the server's
        // instruction outranks our curve.
        assert_eq!(delay, Some(Duration::from_secs(45)));
    }

    #[test]
    fn next_delay_clamps_an_absurd_retry_after() {
        let policy = RetryPolicy {
            budget: Duration::from_secs(3600),
            ..RetryPolicy::default()
        };
        let delay = next_delay(
            &policy,
            0,
            Duration::ZERO,
            true,
            Some(Duration::from_secs(7200)),
            1.0,
        );
        assert_eq!(delay, Some(MAX_RETRY_AFTER));
    }

    #[test]
    fn next_delay_floors_a_zero_delay() {
        let policy = RetryPolicy::default();
        let delay = next_delay(&policy, 0, Duration::ZERO, true, Some(Duration::ZERO), 1.0);
        assert_eq!(delay, Some(MIN_DELAY));
    }

    #[test]
    fn next_delay_stops_once_the_budget_is_spent() {
        let policy = RetryPolicy::default();
        assert_eq!(
            next_delay(&policy, 0, policy.budget, true, None, 1.0),
            None,
            "an exactly-spent budget stops",
        );
        assert_eq!(
            next_delay(
                &policy,
                0,
                policy.budget + Duration::from_secs(1),
                true,
                None,
                1.0
            ),
            None,
            "an overspent budget stops",
        );
    }

    #[test]
    fn next_delay_stops_when_the_wait_would_not_fit() {
        let policy = RetryPolicy::default();
        // 9s left, and the server asked for 30: giving up beats sleeping 9s
        // and retrying into a window that has not reopened.
        let elapsed = policy.budget - Duration::from_secs(9);
        assert_eq!(
            next_delay(
                &policy,
                0,
                elapsed,
                true,
                Some(Duration::from_secs(30)),
                1.0
            ),
            None,
        );
    }

    #[test]
    fn a_zero_budget_disables_retries() {
        let policy = RetryPolicy {
            budget: Duration::ZERO,
            ..RetryPolicy::default()
        };
        assert_eq!(
            next_delay(&policy, 0, Duration::ZERO, true, None, 1.0),
            None
        );
    }

    /// The point of the whole task: an endpoint that has never answered is
    /// bounded by the short budget, so a typo'd `base-url` gives up in seconds.
    #[test]
    fn an_unanswered_endpoint_gives_up_on_the_connect_budget() {
        let policy = RetryPolicy::default();
        // Comfortably inside the full budget (600s) and past the short one.
        let elapsed = policy.connect_budget + Duration::from_secs(1);
        assert!(
            elapsed < policy.budget,
            "fixture must sit between the two bounds"
        );
        assert_eq!(next_delay(&policy, 0, elapsed, false, None, 1.0), None);
        // The same elapsed time, once the endpoint has answered, keeps going.
        assert!(next_delay(&policy, 0, elapsed, true, None, 1.0).is_some());
    }

    /// A read timeout is not a connect failure: the acceptance criterion that
    /// distinguishes this from "every transport error is short-bounded".
    #[test]
    fn an_answered_endpoint_keeps_the_full_budget() {
        let policy = RetryPolicy::default();
        for elapsed in [
            policy.connect_budget,
            policy.connect_budget * 2,
            // Not `budget - 1s`: a wait that does not fit in what is left is
            // refused rather than truncated, which is the rule
            // `next_delay_stops_when_the_wait_would_not_fit` pins.
            policy.budget - policy.max_delay - Duration::from_secs(1),
        ] {
            assert!(
                next_delay(&policy, 0, elapsed, true, None, 1.0).is_some(),
                "{elapsed:?} is inside the full budget and must still retry"
            );
        }
    }

    /// A connect failure *before* the short bound is spent still retries --
    /// the restarting-load-balancer case the short bound is sized for.
    #[test]
    fn an_unanswered_endpoint_still_retries_inside_the_connect_budget() {
        let policy = RetryPolicy::default();
        assert!(next_delay(&policy, 0, Duration::ZERO, false, None, 1.0).is_some());
    }

    /// `retry-budget-secs = 0` is the one "no retries" knob, so it has to
    /// short-circuit the connect path too rather than acquire an exception.
    #[test]
    fn a_zero_budget_disables_retries_on_the_connect_path_too() {
        let policy = RetryPolicy {
            budget: Duration::ZERO,
            ..RetryPolicy::default()
        };
        assert!(
            !policy.connect_budget.is_zero(),
            "the short bound is non-zero, so this proves the budget wins"
        );
        assert_eq!(
            next_delay(&policy, 0, Duration::ZERO, false, None, 1.0),
            None
        );
    }

    /// A budget shorter than the connect bound is not widened by it: the loop
    /// applies whichever is smaller, in both directions.
    #[test]
    fn a_budget_below_the_connect_bound_still_wins() {
        let policy = RetryPolicy {
            budget: Duration::from_secs(5),
            ..RetryPolicy::default()
        };
        let elapsed = Duration::from_secs(6);
        assert!(elapsed < policy.connect_budget);
        assert_eq!(next_delay(&policy, 0, elapsed, false, None, 1.0), None);
    }

    /// A policy no chain armed is bounded by its own two budgets alone.
    ///
    /// Sync rather than a `tokio::test` on purpose -- `remaining` returns
    /// through `?` before it reads the clock, so an unarmed deadline needs no
    /// runtime. That is what keeps every other `bound` test above sync.
    #[test]
    fn an_unarmed_chain_deadline_changes_nothing() {
        let policy = RetryPolicy::default();
        assert_eq!(policy.left(true, Duration::ZERO), policy.budget);
        assert_eq!(policy.left(false, Duration::ZERO), policy.connect_budget);
    }

    /// The chain's bound is the third input to the same minimum the two own
    /// bounds already take, so an armed deadline caps both of them.
    #[tokio::test(start_paused = true)]
    async fn an_armed_chain_deadline_caps_the_bound() {
        let policy = RetryPolicy::default();
        // Shorter than either own bound, so the deadline is unambiguously what
        // wins rather than coinciding with something else.
        let left = Duration::from_secs(5);
        assert!(left < policy.connect_budget);
        policy.chain_deadline.arm(left);
        assert_eq!(policy.left(true, Duration::ZERO), left);
        assert_eq!(policy.left(false, Duration::ZERO), left);

        // It is a deadline, not an allowance: spending part of it leaves the
        // rest, which is what makes the *chain* the thing being bounded.
        tokio::time::advance(Duration::from_secs(3)).await;
        assert_eq!(policy.left(true, Duration::ZERO), Duration::from_secs(2));
    }

    /// The acceptance criterion the deadline exists for: once the chain's one
    /// budget is gone it is gone for every candidate, so candidate N gets no
    /// retries rather than a fresh `retry-budget-secs` of its own.
    #[tokio::test(start_paused = true)]
    async fn a_spent_chain_deadline_leaves_no_retries_for_the_next_candidate() {
        let policy = RetryPolicy::default();
        policy.chain_deadline.arm(Duration::from_secs(5));
        tokio::time::advance(Duration::from_secs(5)).await;
        assert_eq!(policy.left(true, Duration::ZERO), Duration::ZERO);
        assert_eq!(
            next_delay(&policy, 0, Duration::ZERO, true, None, 1.0),
            None,
            "a candidate reached after the chain's budget is spent must not retry",
        );
    }

    /// Arming happens on the `FailoverModel`, above the candidates, and has to
    /// be visible in the retry loops underneath it. That is the whole reason
    /// the handle is an `Arc` and why `RetryPolicy` gave up `Copy` -- a clone
    /// that copied the deadline would leave every candidate unbounded.
    #[tokio::test(start_paused = true)]
    async fn a_cloned_policy_shares_the_deadline_rather_than_copying_it() {
        let policy = RetryPolicy::default();
        let candidate = policy.clone();
        policy.chain_deadline.arm(Duration::from_secs(5));
        assert_eq!(
            candidate.left(true, Duration::ZERO),
            Duration::from_secs(5),
            "arming above a candidate must be visible inside it",
        );
    }

    /// A deadline caps the own bounds; it never widens them. A chain does not
    /// buy a candidate more time than its provider was configured for.
    #[tokio::test(start_paused = true)]
    async fn a_chain_deadline_never_widens_a_candidates_own_bound() {
        let policy = RetryPolicy::default();
        policy.chain_deadline.arm(policy.budget * 2);
        assert_eq!(policy.left(true, Duration::ZERO), policy.budget);
        assert_eq!(policy.left(false, Duration::ZERO), policy.connect_budget);
    }

    /// Elapsed time counts once, not twice.
    ///
    /// `elapsed` is measured against this request's own budget; the chain
    /// deadline is an absolute instant already counting down on its own. Folding
    /// the deadline into `bound` and *then* subtracting `elapsed` charged the
    /// same seconds to both, so a chain gave up after roughly half its budget
    /// and moved off the preferred candidate early.
    #[tokio::test(start_paused = true)]
    async fn elapsed_is_not_charged_against_the_deadline_as_well() {
        let policy = RetryPolicy::default();
        policy.chain_deadline.arm(policy.budget);

        // Half the budget gone, by the clock and by the loop's own reckoning:
        // both describe the same seconds.
        let half = policy.budget / 2;
        tokio::time::advance(half).await;

        assert_eq!(
            policy.left(true, half),
            half,
            "half the budget spent must leave the other half, not nothing",
        );
        assert!(
            next_delay(&policy, 0, half, true, None, 1.0).is_some(),
            "a retry at the halfway point is still inside the budget",
        );
    }

    /// The deadline still bites when it is genuinely the shorter bound -- the
    /// property the double-subtraction fix must not undo.
    #[tokio::test(start_paused = true)]
    async fn the_deadline_still_caps_a_candidate_that_started_late() {
        let policy = RetryPolicy::default();
        policy.chain_deadline.arm(Duration::from_secs(10));
        // The chain has burned nine of its ten seconds on an earlier candidate.
        // This one has spent nothing of its own budget, but inherits what is
        // left of the chain's.
        tokio::time::advance(Duration::from_secs(9)).await;

        assert_eq!(
            policy.left(true, Duration::ZERO),
            Duration::from_secs(1),
            "a fresh candidate gets what the chain has left, not a whole budget",
        );
    }

    /// `retry-budget-secs = 0` is the one "no retries" knob, and a chain does
    /// not give it an exception either: the minimum of zero and anything is
    /// still zero, anywhere in the chain.
    #[tokio::test(start_paused = true)]
    async fn a_zero_budget_stays_zero_under_an_armed_deadline() {
        let policy = RetryPolicy {
            budget: Duration::ZERO,
            ..RetryPolicy::default()
        };
        policy.chain_deadline.arm(Duration::from_secs(600));
        assert_eq!(policy.left(true, Duration::ZERO), Duration::ZERO);
        assert_eq!(policy.left(false, Duration::ZERO), Duration::ZERO);
        assert_eq!(
            next_delay(&policy, 0, Duration::ZERO, true, None, 1.0),
            None
        );
    }

    /// The two bounds are distinct fields, not one field that means different
    /// things depending on state -- 0002-36 reads the short one directly.
    #[test]
    fn the_two_bounds_are_separately_named_and_differently_sized() {
        let policy = RetryPolicy::default();
        assert_eq!(policy.connect_budget, CONNECT_BUDGET);
        assert!(
            policy.connect_budget < policy.budget,
            "the connect bound must be the shorter of the two"
        );
    }

    /// The two connect constants are only useful in proportion: a connection
    /// cap at or above the budget would leave a black-holed address one try
    /// and no retry, and the "ride out a restarting gateway" case is the whole
    /// reason the budget is not zero.
    #[test]
    fn the_connect_timeout_leaves_room_for_more_than_one_try() {
        assert!(
            CONNECT_TIMEOUT * 2 <= CONNECT_BUDGET,
            "{CONNECT_TIMEOUT:?} must fit inside {CONNECT_BUDGET:?} at least twice",
        );
    }

    /// The classification the whole split rests on: a failure to get connected
    /// has to reach the loop as a *connect* failure, or `answered` latches on
    /// and buys the full budget. reqwest owns that verdict, so it is pinned
    /// rather than assumed.
    ///
    /// Refusal is the half that can be produced locally and deterministically.
    /// The other half -- a connect that times out -- has no local recipe: a
    /// stalled handshake needs SYNs to go unanswered, and the usual trick of
    /// filling a listener's accept queue does not do it, because the kernel
    /// completes the handshake from the SYN queue and the client sees a
    /// connection that is established and then silent. That is a different
    /// failure, and deliberately not this one.
    #[tokio::test]
    async fn a_refused_connection_is_a_connect_failure() {
        let error = test_client()
            .post(format!(
                "http://127.0.0.1:{REFUSED_PORT}/v1/chat/completions"
            ))
            .send()
            .await
            .expect_err("nothing listens on the discard port");
        assert!(
            error.is_connect(),
            "the loop reads `is_connect()` to mean the endpoint never answered: {error}",
        );
    }

    /// The client the socket tests drive the loop with.
    ///
    /// `no_proxy` for the same reason `remote_http_client` sets it under
    /// `cfg(test)`: reqwest reads `HTTP_PROXY` / `ALL_PROXY` automatically and
    /// exempts no address, so on a machine behind a proxy a loopback request
    /// would go to the proxy instead of being refused -- which is the one thing
    /// these tests need to happen.
    ///
    /// No `connect_timeout`, unlike the shipped client: these tests run on a
    /// paused clock, and a timer pending during real socket I/O is one the
    /// runtime may fire by auto-advancing while the connect is still in flight.
    /// Nothing here needs one -- refusal is immediate.
    fn test_client() -> reqwest::Client {
        reqwest::Client::builder()
            .no_proxy()
            .build()
            .expect("a bare client builds")
    }

    /// A policy sized for the loop tests below: the two bounds far enough apart
    /// that which one is in force is unmistakable in the elapsed time, and a
    /// backoff curve that reaches either in a handful of attempts.
    fn loop_policy() -> RetryPolicy {
        RetryPolicy {
            budget: Duration::from_secs(120),
            connect_budget: Duration::from_secs(4),
            base_delay: Duration::from_secs(1),
            max_delay: Duration::from_secs(8),
            chain_deadline: Arc::default(),
        }
    }

    /// Drive the retry loop against `port` and report how long it spent before
    /// giving up, and what it gave up on. Time is [`tokio::time::Instant`] as
    /// the loop measures it, so under `start_paused` this is the sum of the
    /// backoffs and costs no wall clock.
    ///
    /// The label comes back because elapsed time alone cannot tell a refused
    /// connection from any other prompt failure -- the callers assert on the
    /// failure *class*, which is what makes them tests of the connect path
    /// rather than of the clock.
    async fn spend_the_budget(port: u16) -> (Duration, String) {
        let started = tokio::time::Instant::now();
        let result = send_with_retry(
            test_client(),
            loop_policy(),
            Retries::default(),
            Method::POST,
            format!("http://127.0.0.1:{port}/v1/chat/completions")
                .parse()
                .expect("a loopback URI parses"),
            HeaderMap::new(),
            Bytes::from_static(b"{}"),
        )
        .await;
        let err = result.err().expect("the endpoint never succeeds");
        (started.elapsed(), failure_label(&err))
    }

    /// Headers and partial bytes buy the full budget, even when every body
    /// stalls until the request timeout. Use real time: paused time can race
    /// socket I/O and fire a timeout before the headers arrive.
    #[tokio::test]
    async fn a_stalled_body_spends_the_full_retry_budget() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let requests = Arc::new(AtomicUsize::new(0));
        let seen = requests.clone();
        let server = tokio::spawn(async move {
            let mut connections = tokio::task::JoinSet::new();
            loop {
                let (mut socket, _) = listener.accept().await.unwrap();
                let seen = seen.clone();
                connections.spawn(async move {
                    let mut buf = [0; 1];
                    socket.read_exact(&mut buf).await.unwrap();
                    seen.fetch_add(1, Ordering::SeqCst);
                    socket
                        .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 4096\r\n\r\n{\"partial\":")
                        .await
                        .unwrap();
                    // Keep the body open until the test drops this connection.
                    std::future::pending::<()>().await;
                });
            }
        });
        let policy = RetryPolicy {
            budget: Duration::from_millis(650),
            connect_budget: Duration::from_millis(1),
            base_delay: Duration::from_millis(1),
            max_delay: Duration::from_millis(1),
            chain_deadline: Arc::default(),
        };
        let started = tokio::time::Instant::now();
        let result = send_with_retry(
            reqwest::Client::builder()
                .no_proxy()
                .timeout(Duration::from_millis(100))
                .build()
                .unwrap(),
            policy.clone(),
            Retries::default(),
            Method::POST,
            format!("http://{addr}/v1/messages").parse().unwrap(),
            HeaderMap::new(),
            Bytes::from_static(b"{}"),
        )
        .await;
        let elapsed = started.elapsed();
        server.abort();
        let label = failure_label(&result.err().expect("the body never completes"));
        assert!(label.contains("timed out"), "{label}");
        assert!(
            requests.load(Ordering::SeqCst) >= 2,
            "body failures must retry"
        );
        assert!(
            elapsed >= policy.budget - MIN_DELAY,
            "full budget, not {elapsed:?}"
        );
        assert!(elapsed < Duration::from_secs(2), "bounded, not {elapsed:?}");
    }

    /// Confirm nothing answers on [`REFUSED_PORT`], so a test that reads a
    /// failure as "connect refused" is reading the truth.
    ///
    /// The first draft of this fixture took a port by binding to `:0` and
    /// dropping the listener. That hands the port back to the ephemeral pool,
    /// where any other test in this binary can take it before the request goes
    /// out -- and a stolen port answering `404` would satisfy a timing
    /// assertion while exercising nothing. A probe narrows that window without
    /// closing it. A port *below* the ephemeral range is never handed out by
    /// the kernel and cannot be bound without privileges, so the race is gone
    /// rather than made unlikely; the probe is left as the check that this
    /// machine is not the exception.
    async fn expect_nothing_listening() {
        assert!(
            tokio::net::TcpStream::connect(("127.0.0.1", REFUSED_PORT))
                .await
                .is_err(),
            "something answers on 127.0.0.1:{REFUSED_PORT}, which these tests need closed",
        );
    }

    /// The visible bug in one test: an endpoint that refuses every connection
    /// gives up on the short bound, so a typo'd `base-url` costs seconds.
    #[tokio::test(start_paused = true)]
    async fn a_refused_endpoint_gives_up_on_the_connect_budget() {
        expect_nothing_listening().await;
        let policy = loop_policy();
        let (elapsed, label) = spend_the_budget(REFUSED_PORT).await;
        assert!(
            label.starts_with("connection error"),
            "the loop must have failed connecting, not on {label}",
        );
        assert!(
            label.ends_with(&refused_cause().await),
            "the label must carry the connect failure's own cause: {label}",
        );
        assert!(
            elapsed <= policy.connect_budget,
            "a refused endpoint must give up on the connect budget, not after {elapsed:?}",
        );
    }

    /// The latch, which is the half of the split `next_delay` alone cannot
    /// show: the endpoint answers once with a `503`, then stops accepting, and
    /// every later attempt is a refused connect. Those attempts must ride the
    /// *full* budget -- a provider having a bad minute, not an address that was
    /// never right -- which is only true if `answered` stayed on.
    ///
    /// This one cannot use [`REFUSED_PORT`]: it needs a port that answers once
    /// and then refuses, which means a real listener and so an ephemeral port
    /// that goes back in the pool when it is dropped. The failure-class
    /// assertion below is what keeps a stolen port from passing as a refused
    /// connect.
    #[tokio::test(start_paused = true)]
    async fn a_503_then_a_refused_reconnect_keeps_the_full_budget() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind a one-shot 503 server");
        let port = listener.local_addr().expect("loopback address").port();
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.expect("one connection arrives");
            // Enough of the request to let the client finish writing; the
            // answer does not depend on it.
            let mut buffer = [0u8; 1024];
            let _ = socket.read(&mut buffer).await;
            socket
                .write_all(
                    b"HTTP/1.1 503 Service Unavailable\r\n\
                      content-length: 0\r\nconnection: close\r\n\r\n",
                )
                .await
                .expect("the 503 is written");
            let _ = socket.shutdown().await;
            // Dropped before the first retry, so every later connect is
            // refused rather than queued in the accept backlog.
            drop(listener);
        });

        let policy = loop_policy();
        let (elapsed, label) = spend_the_budget(port).await;
        // The last attempt is a refused connect, so the loop rode the full
        // budget on connect failures rather than on the one `503`.
        assert!(
            label.starts_with("connection error"),
            "the retries after the 503 must have failed connecting, not on {label}",
        );
        assert!(
            elapsed > policy.connect_budget,
            "the 503 must latch the full budget on, but the loop stopped at {elapsed:?}",
        );
        assert!(
            elapsed >= policy.budget - policy.max_delay,
            "the full budget must be spent, not {elapsed:?} of it",
        );
    }

    /// A redirect loop reqwest gives up on fails the same way on every replay,
    /// so the loop returns it at once, with its budget unspent, and calls it
    /// what it is: not something a wait could clear. On the real clock: the
    /// mock is real sockets, and a paused clock would fire the budget's timers
    /// while they wait.
    #[tokio::test]
    async fn a_redirect_loop_is_final_at_once() {
        let (addr, mut requests) = super::super::mock_http::start(vec![
            super::super::mock_http::failure(307).header("Location", "/v1/messages"),
        ])
        .await;
        let policy = loop_policy();
        let started = tokio::time::Instant::now();
        let err = tokio::time::timeout(
            Duration::from_secs(10),
            send_with_retry(
                test_client(),
                policy.clone(),
                Retries::default(),
                Method::POST,
                format!("http://{addr}/v1/messages")
                    .parse()
                    .expect("a loopback URI parses"),
                HeaderMap::new(),
                Bytes::from_static(b"{}"),
            ),
        )
        .await
        .expect("a redirect loop is not retried for the whole budget")
        .err()
        .expect("a redirect loop never succeeds");

        assert!(started.elapsed() < policy.base_delay, "no wait was taken");
        let HttpError::Permanent(inner) = &err else {
            panic!("a transport error: {err}")
        };
        assert!(
            inner
                .downcast_ref::<reqwest::Error>()
                .is_some_and(reqwest::Error::is_redirect),
            "{err}"
        );
        assert!(!is_recoverable(&ProviderError::Http(Arc::new(err))));
        let followed = super::super::mock_http::drain(&mut requests).len();
        assert!(
            (2..=11).contains(&followed),
            "one request and the redirects reqwest follows, once: {followed}"
        );
    }

    /// What a retry is recorded and announced as names the status, never the
    /// provider's body.
    #[test]
    fn the_failure_label_names_the_status_without_the_body() {
        let label = failure_label(&http_error(429));
        assert!(label.contains("429"), "{label}");
        assert!(!label.contains("boom"), "the body must not leak: {label}");
    }

    #[test]
    fn the_innermost_cause_is_appended_once() {
        let err = Link(
            "outer",
            Some(Box::new(Link("middle", Some(Box::new(Link("root", None)))))),
        );
        assert_eq!(with_innermost_cause(&err), "outer: root");
    }

    #[test]
    fn a_cause_the_outer_message_already_has_is_not_repeated() {
        let err = Link("failed: root", Some(Box::new(Link("root", None))));
        assert_eq!(with_innermost_cause(&err), "failed: root");
    }

    #[test]
    fn an_error_with_no_source_renders_as_it_always_did() {
        assert_eq!(with_innermost_cause(&Link("alone", None)), "alone");
    }

    /// The transport failure as the retry line words it, with the cause its
    /// outer text lacks and none of rig's `Http client error:` wrapper.
    #[test]
    fn a_candidate_transport_failure_carries_the_cause_without_rigs_prefix() {
        assert_eq!(
            candidate_failure_label(&transport_failure()),
            "connection error: error sending request: Connection refused"
        );
        let status = http_status(503);
        assert_eq!(candidate_failure_label(&status), status.to_string());
    }

    /// A lone candidate's failed round says the same, and everything that is
    /// not a transport failure keeps rig's text to the byte.
    #[test]
    fn a_failed_rounds_transport_cause_is_named_and_nothing_else_changes() {
        assert_eq!(
            prompt_failure_text(&PromptError::Provider(transport_failure())),
            "connection error: error sending request: Connection refused"
        );
        for other in [
            PromptError::Provider(http_status(401)),
            PromptError::Provider(ProviderError::Provider("nope".into())),
            PromptError::MaxTurns {
                max_turns: 3,
                chat_history: Vec::new(),
                prompt: "hi".into(),
            },
        ] {
            assert_eq!(prompt_failure_text(&other), other.to_string());
        }
    }
}
