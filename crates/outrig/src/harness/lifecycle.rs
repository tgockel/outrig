//! A session's state, published as each change happens.
//!
//! *Starting* while the container and the interpreter come up, *idle* between
//! rounds, *round running* while the model is called, *executing* while a
//! submission runs, *closing* from the close of admission until the shutdown
//! report exists, and *reported* once it does. Once closing, no state follows
//! but reported, which the shutdown publishes as the stream's last event: a
//! round still running at the close runs on, and its turns change nothing an
//! owner reads from here. A session with no primary agent runs no round, so it
//! is idle from its start until it closes.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use tokio_util::sync::CancellationToken;

use super::ClosedBy;
use super::event::{Payload, SessionState};
use crate::events::Events;
use crate::python::host::{Admission, Gate};

/// The one place a session's state changes. Its lock is taken before the
/// interpreter's, never after.
pub(crate) struct Lifecycle {
    pub(crate) producer: super::Producer,
    state: Mutex<SessionState>,
    rounds: Mutex<BTreeMap<String, usize>>,
    cut_admission: Mutex<()>,
    #[cfg(test)]
    cut_attempts: std::sync::atomic::AtomicU64,
    changed: tokio::sync::Notify,
    events: Events,
    /// The interpreter's admission, once there is an interpreter.
    gate: OnceLock<Gate>,
    /// What hears that admission has closed, each once.
    closers: Mutex<Vec<OnClose>>,
    /// Set once they have heard.
    told: AtomicBool,
    /// A reusable close signal for bounded reads, without one callback per assessment.
    close_signal: CancellationToken,
}

/// What hears that admission has closed, and why.
pub(crate) type OnClose = Arc<dyn Fn(&ClosedBy) + Send + Sync>;

impl Lifecycle {
    /// A session starting: publish its producer first, then its starting state.
    #[cfg(test)]
    pub(crate) fn starting(events: Events) -> Arc<Self> {
        Self::starting_with_task(events, None)
    }

    pub(crate) fn starting_with_task(events: Events, task: Option<String>) -> Arc<Self> {
        let producer = super::Producer::current(task);
        events.emit(Payload::SessionProducer {
            name: producer.name.clone(),
            version: producer.version.clone(),
            schema: producer.schema,
            task: producer.task.clone(),
        });
        events.emit(Payload::SessionState {
            state: SessionState::Starting,
        });
        Arc::new(Self {
            producer,
            state: Mutex::new(SessionState::Starting),
            rounds: Mutex::default(),
            cut_admission: Mutex::new(()),
            #[cfg(test)]
            cut_attempts: std::sync::atomic::AtomicU64::new(0),
            changed: tokio::sync::Notify::new(),
            events,
            gate: OnceLock::new(),
            closers: Mutex::default(),
            told: AtomicBool::new(false),
            close_signal: CancellationToken::new(),
        })
    }

    /// Linearize new request admission with the final open-work read and cut sequence.
    pub(crate) fn cut_admission(&self) -> MutexGuard<'_, ()> {
        #[cfg(test)]
        self.cut_attempts.fetch_add(1, Ordering::Relaxed);
        lock(&self.cut_admission)
    }

    #[cfg(test)]
    pub(crate) fn cut_attempts(&self) -> u64 {
        self.cut_attempts.load(Ordering::Relaxed)
    }

    /// Where the session publishes.
    pub(crate) fn events(&self) -> &Events {
        &self.events
    }

    /// The interpreter is up: its admission is the session's.
    pub(crate) fn attach(&self, gate: Gate) {
        let _ = self.gate.set(gate);
    }

    fn state(&self) -> MutexGuard<'_, SessionState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn publish(&self, state: &mut SessionState, next: SessionState) {
        if *state != next {
            *state = next;
            self.events.emit(Payload::SessionState { state: next });
        }
    }

    fn admission(&self) -> Admission {
        self.gate.get().map_or(Admission::Open, Gate::admission)
    }

    /// What closed admission, or is closing it, once something has.
    pub(crate) fn closed(&self) -> Option<ClosedBy> {
        self.gate.get().and_then(Gate::closed)
    }

    /// Move to `next`, unless the session is closing: then it stays closing,
    /// and says so if it had not yet -- the interpreter's exit closes
    /// admission without passing through here. While the exit waits for its
    /// cause nothing is published, so closing follows the exit's event.
    pub(crate) fn set(&self, next: SessionState) {
        let mut state = self.state();
        if matches!(*state, SessionState::Closing | SessionState::Reported) {
            return;
        }
        match self.admission() {
            Admission::Open if !matches!(*state, SessionState::Pausing | SessionState::Paused) => {
                self.publish(&mut state, next)
            }
            Admission::Open => {}
            Admission::Closed(_) => self.publish(&mut state, SessionState::Closing),
            Admission::Exiting(_) => {}
        }
    }

    /// A round opens, if admission is open: round running until the guard is
    /// dropped, then idle.
    pub(crate) fn open_round(
        self: &Arc<Self>,
        agent: &str,
    ) -> Result<RoundGuard, crate::agent::AgentError> {
        let mut state = self.state();
        match self.admission() {
            Admission::Open => {
                if matches!(*state, SessionState::Pausing | SessionState::Paused) {
                    return Err(crate::agent::AgentError::Paused);
                }
                *lock(&self.rounds).entry(agent.into()).or_default() += 1;
                if agent == crate::python::host::PRIMARY {
                    self.publish(&mut state, SessionState::RoundRunning);
                }
                Ok(RoundGuard(Arc::clone(self), agent.into()))
            }
            Admission::Closed(by) => {
                self.publish(&mut state, SessionState::Closing);
                Err(crate::agent::AgentError::Closed(by.into()))
            }
            Admission::Exiting(by) => Err(crate::agent::AgentError::Closed(by.into())),
        }
    }

    /// Child rounds wait without consuming work or changing their summary baseline.
    pub(crate) async fn wait_round(
        self: &Arc<Self>,
        agent: &str,
    ) -> Result<RoundGuard, crate::agent::AgentError> {
        loop {
            let changed = self.changed.notified();
            match self.open_round(agent) {
                Err(crate::agent::AgentError::Paused) => changed.await,
                result => return result,
            }
        }
    }

    pub(crate) async fn launch(
        self: &Arc<Self>,
        parent: &str,
    ) -> Result<RoundGuard, crate::agent::AgentError> {
        loop {
            let changed = self.changed.notified();
            let allowed = {
                let state = self.state();
                let mut rounds = lock(&self.rounds);
                if let Some(by) = self.closed() {
                    return Err(crate::agent::AgentError::Closed(by.into()));
                }
                if !matches!(*state, SessionState::Pausing | SessionState::Paused)
                    || rounds.contains_key(parent)
                {
                    let name = format!("launch by {parent}");
                    *rounds.entry(name.clone()).or_default() += 1;
                    Some(RoundGuard(Arc::clone(self), name))
                } else {
                    None
                }
            };
            if let Some(guard) = allowed {
                return Ok(guard);
            }
            changed.await;
        }
    }

    pub(crate) fn paused(&self) -> bool {
        matches!(*self.state(), SessionState::Pausing | SessionState::Paused)
    }

    pub(crate) fn pause(self: &Arc<Self>) -> Result<PauseGuard, String> {
        let _admission = self.cut_admission();
        let mut state = self.state();
        if !matches!(self.admission(), Admission::Open) {
            return Err("the session is closing".into());
        }
        if matches!(*state, SessionState::Pausing | SessionState::Paused) {
            return Err("a save is already in progress".into());
        }
        self.publish(&mut state, SessionState::Pausing);
        Ok(PauseGuard(Arc::clone(self), true))
    }

    pub(crate) fn running_rounds(&self) -> Vec<String> {
        lock(&self.rounds).keys().cloned().collect()
    }

    pub(crate) async fn rounds_ended(&self) {
        loop {
            let changed = self.changed.notified();
            if lock(&self.rounds).is_empty() {
                return;
            }
            changed.await;
        }
    }

    pub(crate) fn held(&self) {
        let mut state = self.state();
        if *state == SessionState::Pausing && matches!(self.admission(), Admission::Open) {
            self.publish(&mut state, SessionState::Paused);
        }
    }

    /// Close admission, `by` what closed it, and publish closing. Returns at
    /// once. When this was not the close, whatever was publishes closing:
    /// an exit already seen does as its hook runs, after its event.
    pub(crate) fn close(&self, by: ClosedBy) {
        let closed = {
            let mut state = self.state();
            let closed = self.gate.get().is_some_and(|gate| gate.close(by));
            if closed {
                self.publish(&mut state, SessionState::Closing);
            }
            closed
        };
        if closed {
            self.tell_closers();
        }
    }

    /// The interpreter has exited, which closed admission: publish closing.
    pub(crate) fn exited(&self) {
        self.set(SessionState::Closing);
        self.tell_closers();
    }

    /// A reusable notification of admission closing, for reads that must stop at the close.
    /// It fires once every closer has been told, whichever thread's close told them.
    pub(crate) fn closing(&self) -> CancellationToken {
        self.close_signal.clone()
    }

    /// Have `closer` hear that admission has closed, once: when it does, or
    /// at once if it has.
    pub(crate) fn on_close(&self, closer: OnClose) {
        lock(&self.closers).push(Arc::clone(&closer));
        if self.told.load(Ordering::SeqCst)
            && let Some(by) = self.closed()
        {
            closer(&by);
        }
    }

    /// Tell each closer why admission closed, the first time it has, and only
    /// then wake what waits on the close: a closer records the session as
    /// admission closed, before anything the close wakes -- a sleep's
    /// publication, which the close settles -- has changed it. Outside the
    /// state's lock: a closer takes locks of its own.
    fn tell_closers(&self) {
        let Some(by) = self.closed() else {
            return;
        };
        if self.told.swap(true, Ordering::SeqCst) {
            return;
        }
        let closers = lock(&self.closers).clone();
        for closer in closers {
            closer(&by);
        }
        self.close_signal.cancel();
        self.changed.notify_waiters();
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A round in progress. Dropped -- the round returned, or its future was --
/// the session is idle again, unless it is closing.
pub(crate) struct RoundGuard(Arc<Lifecycle>, String);

impl Drop for RoundGuard {
    fn drop(&mut self) {
        {
            let mut state = self.0.state();
            let mut rounds = lock(&self.0.rounds);
            if let Some(count) = rounds.get_mut(&self.1) {
                *count -= 1;
                if *count == 0 {
                    rounds.remove(&self.1);
                }
            }
            if self.1 == crate::python::host::PRIMARY
                && matches!(self.0.admission(), Admission::Open)
                && !matches!(
                    *state,
                    SessionState::Pausing
                        | SessionState::Paused
                        | SessionState::Closing
                        | SessionState::Reported
                )
            {
                self.0.publish(&mut state, SessionState::Idle);
            }
        }
        self.0.changed.notify_waiters();
    }
}

/// Releasing a save never reopens the one-way close, even on cancellation.
pub(crate) struct PauseGuard(Arc<Lifecycle>, bool);

impl PauseGuard {
    pub(crate) fn prevent_release(&mut self) {
        self.1 = false;
    }
    /// The close and release share the lifecycle lock. In particular a close already published
    /// must not race its relay callback with a releasing control line.
    pub(crate) fn release_with(&self, release: impl FnOnce()) -> bool {
        if !self.1 {
            return false;
        }
        let mut released = false;
        {
            let mut state = self.0.state();
            if matches!(*state, SessionState::Pausing | SessionState::Paused)
                && matches!(self.0.admission(), Admission::Open)
            {
                release();
                released = true;
                if matches!(self.0.admission(), Admission::Open) {
                    let next = if lock(&self.0.rounds).contains_key(crate::python::host::PRIMARY) {
                        SessionState::RoundRunning
                    } else {
                        SessionState::Idle
                    };
                    self.0.publish(&mut state, next);
                }
            }
        }
        self.0.changed.notify_waiters();
        released
    }
}

impl Drop for PauseGuard {
    fn drop(&mut self) {
        self.release_with(|| {});
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::AgentError;

    #[tokio::test]
    async fn pause_keeps_existing_rounds_and_releases_waiting_children() {
        let lifecycle = Lifecycle::starting(Events::off());
        lifecycle.set(SessionState::Idle);
        let running = lifecycle.open_round("primary").unwrap();
        let pause = lifecycle.pause().unwrap();
        assert!(matches!(
            lifecycle.open_round("primary"),
            Err(AgentError::Paused)
        ));
        lifecycle.set(SessionState::Executing);
        assert_eq!(*lifecycle.state(), SessionState::Pausing);
        assert_eq!(lifecycle.running_rounds(), ["primary"]);
        assert!(
            tokio::time::timeout(
                std::time::Duration::from_millis(5),
                lifecycle.rounds_ended()
            )
            .await
            .is_err()
        );
        drop(running);
        lifecycle.rounds_ended().await;
        lifecycle.held();
        assert_eq!(*lifecycle.state(), SessionState::Paused);
        let waiting = {
            let lifecycle = Arc::clone(&lifecycle);
            tokio::spawn(async move { lifecycle.wait_round("child").await })
        };
        tokio::task::yield_now().await;
        assert!(!waiting.is_finished());
        drop(pause);
        let child = waiting.await.unwrap().unwrap();
        assert!(!lifecycle.paused());
        assert_eq!(lifecycle.running_rounds(), ["child"]);
        drop(child);
        assert!(lifecycle.running_rounds().is_empty());
    }
}
