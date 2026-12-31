//! Save coordination, using the parent session's private handles.

use super::*;

fn cut_failure(status: crate::harness::CutStatus, reason: &str) -> crate::harness::SaveOutcome {
    crate::harness::SaveOutcome {
        status,
        identity: None,
        checkpoint: None,
        publication: None,
        staged: false,
        blockers: vec![reason.into()],
        preparation: None,
        effects: None,
    }
}

fn mark_committed(
    last_save: &std::sync::Mutex<Option<serde_json::Value>>,
    committed: &std::sync::Mutex<Option<super::CommittedState>>,
    checkpoint: &crate::harness::Checkpoint,
    package: &crate::harness::Package,
) {
    let mut last = last_save.lock().unwrap_or_else(|e| e.into_inner());
    if last
        .as_ref()
        .and_then(|value| value["checkpoint"]["sequence"].as_u64())
        .is_none_or(|sequence| sequence <= checkpoint.sequence)
    {
        *last = Some(serde_json::json!({
            "identity": format!("{}-{}", checkpoint.session, checkpoint.sequence),
            "checkpoint": checkpoint,
        }));
        *committed.lock().unwrap_or_else(|e| e.into_inner()) = Some(super::CommittedState {
            checkpoint: checkpoint.clone(),
            turns: package
                .histories()
                .iter()
                .map(|(id, history)| (id.clone(), history.turns.len()))
                .collect(),
            files: package.manifest().files.clone(),
            designation: package.manifest().designation.clone(),
        });
    }
}

async fn publish_staged(
    storage: Option<Arc<dyn crate::harness::Storage>>,
    events: crate::events::Events,
    last_save: Arc<std::sync::Mutex<Option<serde_json::Value>>>,
    committed: Arc<std::sync::Mutex<Option<super::CommittedState>>>,
    checkpoint: crate::harness::Checkpoint,
    deadline: Duration,
) -> crate::harness::PublicationOutcome {
    use crate::harness::PublicationOutcome as P;
    let identity = format!("{}-{}", checkpoint.session, checkpoint.sequence);
    if last_save
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .and_then(|value| value["checkpoint"]["sequence"].as_u64())
        .is_some_and(|latest| latest > checkpoint.sequence)
    {
        return P::Failed {
            checkpoint,
            cause: "a newer checkpoint is already committed".into(),
        };
    }
    let Some(storage) = storage else {
        return P::Failed {
            checkpoint,
            cause: "no storage adapter was supplied".into(),
        };
    };
    let end = tokio::time::Instant::now() + deadline;
    let package = match tokio::time::timeout_at(end, storage.read(&identity)).await {
        Ok(result) => result,
        Err(_) => {
            return P::Failed {
                checkpoint,
                cause: "storage read deadline passed".into(),
            };
        }
    };
    let package = match package {
        Ok(Some(package)) => package,
        Ok(None) => {
            return P::Failed {
                checkpoint,
                cause: "staged package is missing".into(),
            };
        }
        Err(cause) => return P::Failed { checkpoint, cause },
    };
    if crate::harness::Checkpoint::for_package(
        checkpoint.session.clone(),
        checkpoint.sequence,
        checkpoint.resumed_from.clone(),
        &package,
    ) != checkpoint
    {
        return P::Failed {
            checkpoint,
            cause: "staged package does not match checkpoint".into(),
        };
    }
    let retained = package.clone();
    let answer = tokio::time::timeout_at(end, storage.publish(&checkpoint, package)).await;
    let outcome = match answer {
        Ok(Ok(crate::harness::PublishAnswer::Acknowledged)) => P::Committed { checkpoint },
        Ok(Ok(crate::harness::PublishAnswer::Refused)) => P::Failed {
            checkpoint,
            cause: "storage refused publication".into(),
        },
        Ok(Ok(crate::harness::PublishAnswer::Failed { cause })) => P::Failed { checkpoint, cause },
        Ok(Err(cause)) => P::Uncertain { checkpoint, cause },
        Err(_) => P::Uncertain {
            checkpoint,
            cause: "publication deadline passed".into(),
        },
    };
    if let P::Committed { checkpoint } = &outcome {
        mark_committed(&last_save, &committed, checkpoint, &retained);
    }
    events.emit(Payload::ContinuationPublished {
        checkpoint: match &outcome {
            P::Committed { checkpoint }
            | P::Failed { checkpoint, .. }
            | P::Uncertain { checkpoint, .. } => checkpoint.clone(),
        },
        acknowledged: matches!(outcome, P::Committed { .. }),
    });
    events.emit(Payload::ContinuationStorage {
        identity,
        method: "publish".into(),
        outcome: format!("{outcome:?}"),
    });
    outcome
}

/// The borrowable part of sleep, for owners who shut down the session themselves.
/// A committed result has closed admission; the owner must call `shutdown` for stop proof.
#[non_exhaustive]
pub enum SleepPreparation {
    /// No package was staged; the session reopened, without undoing preparation.
    NotStaged {
        /// Refusal or cancellation, including preparation effects.
        cut: crate::harness::SaveOutcome,
    },
    /// A package was staged, but the session stays paused until the owner continues or stops.
    Paused {
        /// The staged cut and its preparation effects.
        cut: crate::harness::SaveOutcome,
        /// The adapter's failure, refusal, or unknown answer.
        publication: crate::harness::PublicationOutcome,
    },
    /// The adapter acknowledged the package; admission has closed, but stopping is not proven.
    Committed {
        /// The package acknowledged by storage.
        checkpoint: crate::harness::Checkpoint,
        /// Adapter acknowledgement, not a shutdown report.
        publication: crate::harness::PublicationOutcome,
    },
}

/// A sleep's durability and resource-stop result, or ownership of a session that did not stop.
#[non_exhaustive]
pub enum SleepOutcome {
    /// The cut did not stage; completed preparation effects remain in `cut`.
    NotStaged {
        /// Session, still open for a later attempt.
        session: Box<Session>,
        /// Refusal or cancellation and its effects.
        cut: Box<crate::harness::SaveOutcome>,
    },
    /// The package is staged, but publication did not acknowledge; admission remains paused.
    Paused {
        /// Owner's paused session and all cut holds.
        session: Box<PausedSession>,
        /// The adapter's definite failure, refusal, or uncertain answer.
        publication: crate::harness::PublicationOutcome,
    },
    /// The adapter acknowledged and shutdown produced a separate stop report.
    Stopped {
        /// The acknowledged checkpoint.
        checkpoint: crate::harness::Checkpoint,
        /// Adapter publication outcome, separate from stop proof.
        publication: crate::harness::PublicationOutcome,
        /// Whether resource cleanup and stopping were proven.
        report: Box<crate::harness::ShutdownReport>,
    },
}

/// A failed sleep retains a quiescent session until its owner explicitly continues or stops it.
pub struct PausedSession {
    session: Option<Session>,
    cut: crate::harness::SaveOutcome,
    holds: Option<SaveHolds>,
}

impl PausedSession {
    /// Why capture/staging did or did not succeed, including preparation effects.
    pub fn cut(&self) -> &crate::harness::SaveOutcome {
        &self.cut
    }
    /// The still-paused session (reads and owner decisions are allowed).
    pub fn session(&self) -> &Session {
        self.session.as_ref().unwrap()
    }
    /// Resume admission after releasing the writer holds; effects are not rolled back.
    pub async fn continue_session(mut self) -> (Session, Vec<String>) {
        let failures = self.holds.as_mut().unwrap().release().await;
        self.holds.take();
        let session = self.session.take().unwrap();
        if failures.is_empty() {
            session
                .sleep_unresolved
                .store(false, std::sync::atomic::Ordering::SeqCst);
        }
        (session, failures)
    }
    /// Force a stop even though publication did not acknowledge it.
    pub async fn stop(mut self, deadline: Duration) -> crate::harness::ShutdownReport {
        let session = self.session.take().unwrap();
        session.close_admission();
        let _ = self.holds.as_mut().unwrap().release().await;
        self.holds.take();
        session.shutdown(deadline).await
    }
}

impl Session {
    /// Read an immutable staged package by identity, bounded by the close and sixty seconds.
    pub async fn read_package(
        &self,
        identity: &str,
    ) -> Result<Option<crate::harness::Package>, String> {
        let storage = self
            .storage
            .as_ref()
            .ok_or_else(|| "no storage adapter was supplied".to_string())?;
        let close = self.lifecycle.closing();
        let result = tokio::select! {
            biased;
            _ = close.cancelled() => Err("the session is closing".into()),
            result = tokio::time::timeout(Duration::from_secs(60), storage.read(identity)) =>
                result.unwrap_or_else(|_| Err("the storage read deadline passed".into())),
        };
        self.lifecycle.events().emit(Payload::ContinuationStorage {
            identity: identity.into(),
            method: "read".into(),
            outcome: result
                .as_ref()
                .err()
                .cloned()
                .unwrap_or_else(|| "ok".into()),
        });
        result
    }

    /// Publish a previously staged checkpoint. A lost answer is *not* a refusal:
    /// the owner can resolve it using [`Session::acknowledged_checkpoint`].
    pub async fn publish_checkpoint(
        &self,
        checkpoint: crate::harness::Checkpoint,
        deadline: Duration,
    ) -> crate::harness::PublicationOutcome {
        let _permit = self
            .publish_slots
            .acquire()
            .await
            .expect("session owns publication slot");
        publish_staged(
            self.storage.clone(),
            self.lifecycle.events().clone(),
            Arc::clone(&self.last_save),
            Arc::clone(&self.committed),
            checkpoint,
            deadline,
        )
        .await
    }

    /// Await the result of a staged save's publication by checkpoint identity.
    pub async fn publication(
        &self,
        checkpoint: &crate::harness::Checkpoint,
    ) -> Result<crate::harness::PublicationOutcome, String> {
        let mut handle = self
            .publication_receivers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(checkpoint)
            .cloned()
            .ok_or("unknown checkpoint")?;
        let closing = self.lifecycle.closing();
        tokio::select! {
            biased;
            outcome = handle.outcome() => Ok(outcome),
            _ = closing.cancelled() => Ok(crate::harness::PublicationOutcome::Uncertain {
                checkpoint: checkpoint.clone(),
                cause: "session closed while publication was in flight".into(),
            }),
        }
    }

    /// Resolve an uncertain publication by stable identity, never by an event.
    pub async fn acknowledged_checkpoint(
        &self,
        checkpoint: &crate::harness::Checkpoint,
    ) -> Result<bool, String> {
        let acknowledged = self
            .storage
            .as_ref()
            .ok_or("no storage adapter was supplied")?
            .acknowledged(checkpoint)
            .await?;
        if acknowledged {
            let identity = format!("{}-{}", checkpoint.session, checkpoint.sequence);
            if let Some(package) = self.storage.as_ref().unwrap().read(&identity).await? {
                mark_committed(&self.last_save, &self.committed, checkpoint, &package);
            }
        }
        Ok(acknowledged)
    }

    /// Preserve a cut durably while keeping all writers held, then close and report stopping.
    /// On a missing acknowledgement the owner receives the still-paused session, with explicit
    /// choices to continue (and retry), or force a stop relying on an older save.
    pub async fn sleep(self, options: crate::harness::SaveOptions) -> SleepOutcome {
        match self.prepare_sleep(options).await {
            SleepPreparation::NotStaged { cut } => SleepOutcome::NotStaged {
                session: Box::new(self),
                cut: Box::new(cut),
            },
            SleepPreparation::Paused { cut, publication } => {
                let holds = self
                    .sleep_guard
                    .lock()
                    .await
                    .take()
                    .expect("failed sleep retained its holds");
                SleepOutcome::Paused {
                    session: Box::new(PausedSession {
                        session: Some(self),
                        cut,
                        holds: Some(holds),
                    }),
                    publication,
                }
            }
            SleepPreparation::Committed {
                checkpoint,
                publication,
            } => {
                let report = self.shutdown(crate::harness::DEFAULT_DRAIN).await;
                SleepOutcome::Stopped {
                    checkpoint,
                    publication,
                    report: Box::new(report),
                }
            }
        }
    }

    /// Hold the pause through publication. Unlike `sleep`, this borrowed form leaves
    /// final shutdown to the session owner; a committed result has already closed admission.
    pub async fn prepare_sleep(&self, options: crate::harness::SaveOptions) -> SleepPreparation {
        let end = tokio::time::Instant::now() + options.deadline.min(Duration::from_secs(60));
        let cancellation = options.cancellation.clone();
        let closing = self.lifecycle.closing();
        let permit = tokio::select! {
            biased;
            _ = closing.cancelled() => Err(cut_failure(crate::harness::CutStatus::Failed,
                "the session closed before sleep could stage")),
            _ = cancellation.cancelled() => Err(self.cancelled_before_cut(
                "the owner cancelled sleep before staging")),
            _ = tokio::time::sleep_until(end) => Err(cut_failure(crate::harness::CutStatus::Refused,
                "the sleep deadline passed waiting for staging capacity")),
            permit = Arc::clone(&self.staged_slots).acquire_owned() =>
                Ok(permit.expect("session owns the staged slot")),
        };
        let permit = match permit {
            Ok(permit) => permit,
            Err(cut) => {
                self.lifecycle
                    .events()
                    .emit(Payload::ContinuationCutRefused {
                        blockers: cut.blockers.clone(),
                    });
                return SleepPreparation::NotStaged { cut };
            }
        };
        let (cut, holds) = self.stage_cut(options, permit, true, end).await;
        let Some(mut holds) = holds else {
            return SleepPreparation::NotStaged { cut };
        };
        let checkpoint = cut
            .checkpoint
            .clone()
            .expect("a held sleep has a staged checkpoint");
        let (send, receiver) = tokio::sync::watch::channel(None);
        self.register_publication(
            checkpoint.clone(),
            crate::harness::PublicationHandle {
                receiver,
                checkpoint: checkpoint.clone(),
            },
        );
        let publication = tokio::select! {
            biased;
            _ = closing.cancelled() => {
                self.lifecycle.events().emit(Payload::ContinuationPublished {
                    checkpoint: checkpoint.clone(), acknowledged: false,
                });
                crate::harness::PublicationOutcome::Uncertain {
                    checkpoint: checkpoint.clone(), cause: "owner closed during sleep publication".into(),
                }
            }
            _ = cancellation.cancelled() => {
                self.lifecycle.events().emit(Payload::ContinuationPublished {
                    checkpoint: checkpoint.clone(), acknowledged: false,
                });
                crate::harness::PublicationOutcome::Uncertain {
                    checkpoint: checkpoint.clone(),
                    cause: "owner cancelled sleep after staging; publication may still stand".into(),
                }
            }
            _ = tokio::time::sleep_until(end) => {
                self.lifecycle.events().emit(Payload::ContinuationPublished {
                    checkpoint: checkpoint.clone(), acknowledged: false,
                });
                crate::harness::PublicationOutcome::Uncertain {
                    checkpoint: checkpoint.clone(), cause: "sleep publication deadline passed".into(),
                }
            }
            answer = async {
                let _permit = self.publish_slots.acquire().await
                    .expect("session owns publication slot");
                publish_staged(
                    self.storage.clone(), self.lifecycle.events().clone(),
                    Arc::clone(&self.last_save), Arc::clone(&self.committed),
                    checkpoint.clone(), end.saturating_duration_since(tokio::time::Instant::now()),
                ).await
            } => answer,
        };
        let _ = send.send(Some(publication.clone()));
        if matches!(
            publication,
            crate::harness::PublicationOutcome::Committed { .. }
        ) {
            self.close_admission();
            let _ = holds.release().await;
            SleepPreparation::Committed {
                checkpoint,
                publication,
            }
        } else {
            self.sleep_unresolved
                .store(true, std::sync::atomic::Ordering::SeqCst);
            *self.sleep_guard.lock().await = Some(holds);
            SleepPreparation::Paused { cut, publication }
        }
    }

    /// Continue a paused session after publication did not acknowledge. Completed
    /// preparation and file effects remain; a release failure keeps admission paused.
    pub async fn continue_sleep(&self) -> Vec<String> {
        let Some(mut holds) = self.sleep_guard.lock().await.take() else {
            return Vec::new();
        };
        let failures = holds.release().await;
        if failures.is_empty() {
            self.sleep_unresolved
                .store(false, std::sync::atomic::Ordering::SeqCst);
        }
        failures
    }

    fn cancelled_before_cut(&self, reason: &str) -> crate::harness::SaveOutcome {
        let mut outcome = cut_failure(crate::harness::CutStatus::Cancelled, reason);
        let agents: Vec<_> = self
            .children
            .effect_histories()
            .into_iter()
            .map(|(id, _)| id)
            .collect();
        outcome.effects = Some(crate::harness::PreparationEffects {
            turns: agents.iter().map(|id| (id.clone(), Vec::new())).collect(),
            turns_omitted: agents.into_iter().map(|id| (id, Some(0))).collect(),
            designation: self.selections.snapshot(),
            dispositions: Vec::new(),
            write_attempts: Vec::new(),
            omitted: 0,
            incomplete: true,
        });
        outcome
    }

    /// Stage an immutable cut, then return immediately while publication continues.
    /// Concurrent callers during staging share its outcome and checkpoint; a new save
    /// requested during publication takes its own later cut.
    pub async fn save(&self, options: crate::harness::SaveOptions) -> crate::harness::SaveOutcome {
        let end = tokio::time::Instant::now() + options.deadline.min(Duration::from_secs(60));
        let cancellation = options.cancellation.clone();
        let close = self.lifecycle.closing();
        let (receiver, sender) = {
            let mut slot = self.staging.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(receiver) = slot.as_ref() {
                (receiver.clone(), None)
            } else {
                let (send, receiver) = tokio::sync::watch::channel(None);
                *slot = Some(receiver.clone());
                (receiver, Some(send))
            }
        };
        if let Some(sender) = sender {
            // Clearing on drop also covers a cancelled staging owner; waiters must never
            // mistake that interruption for a staged or committed package.
            struct Owner {
                slot: Arc<
                    std::sync::Mutex<
                        Option<tokio::sync::watch::Receiver<Option<crate::harness::SaveOutcome>>>,
                    >,
                >,
                sender: tokio::sync::watch::Sender<Option<crate::harness::SaveOutcome>>,
            }
            impl Drop for Owner {
                fn drop(&mut self) {
                    self.slot.lock().unwrap_or_else(|e| e.into_inner()).take();
                }
            }
            let owner = Owner {
                slot: Arc::clone(&self.staging),
                sender,
            };
            // A failed sleep's holds are released before a new cut, within this save's
            // deadline and signals. Interrupted, they go back: the session stays paused as
            // the sleep left it, and a thaw under way finishes on its own task for whoever
            // releases them next.
            let mut retained = self.sleep_guard.lock().await.take();
            if let Some(held) = retained.as_mut() {
                let (failures, interrupted) = tokio::select! {
                    biased;
                    _ = close.cancelled() => (Vec::new(), Some(cut_failure(
                        crate::harness::CutStatus::Failed,
                        "the session closed before the failed sleep's holds were released"))),
                    _ = cancellation.cancelled() => (Vec::new(), Some(self.cancelled_before_cut(
                        "the owner cancelled the save before the failed sleep's holds were released"))),
                    _ = tokio::time::sleep_until(end) => (Vec::new(), Some(cut_failure(
                        crate::harness::CutStatus::Refused,
                        "the save deadline passed releasing the failed sleep's holds"))),
                    failures = held.release() => (failures, None),
                };
                if let Some(result) = interrupted {
                    *self.sleep_guard.lock().await = retained;
                    let _ = owner.sender.send(Some(result.clone()));
                    drop(owner);
                    return result;
                }
                if failures.is_empty() {
                    self.sleep_unresolved
                        .store(false, std::sync::atomic::Ordering::SeqCst);
                }
                if !failures.is_empty() {
                    let result = crate::harness::SaveOutcome {
                        status: crate::harness::CutStatus::Failed,
                        identity: None,
                        checkpoint: None,
                        publication: None,
                        staged: false,
                        blockers: failures,
                        preparation: None,
                        effects: None,
                    };
                    let _ = owner.sender.send(Some(result.clone()));
                    drop(owner);
                    return result;
                }
            }
            let permit = tokio::select! {
                biased;
                _ = close.cancelled() => Err(cut_failure(crate::harness::CutStatus::Failed,
                    "the session closed before staging capacity was available")),
                _ = cancellation.cancelled() => Err(self.cancelled_before_cut(
                    "the owner cancelled the save before staging")),
                _ = tokio::time::sleep_until(end) => Err(cut_failure(crate::harness::CutStatus::Refused,
                    "the save deadline passed waiting for staging capacity")),
                permit = Arc::clone(&self.staged_slots).acquire_owned() =>
                    Ok(permit.expect("session owns the staged slot")),
            };
            let result = match permit {
                Ok(permit) => self.stage_cut(options, permit, false, end).await.0,
                Err(result) => {
                    self.lifecycle
                        .events()
                        .emit(Payload::ContinuationCutRefused {
                            blockers: result.blockers.clone(),
                        });
                    result
                }
            };
            let _ = owner.sender.send(Some(result.clone()));
            drop(owner);
            result
        } else {
            let mut receiver = receiver;
            loop {
                if tokio::time::Instant::now() >= end {
                    return cut_failure(
                        crate::harness::CutStatus::Refused,
                        "the save deadline passed waiting for shared staging",
                    );
                }
                if let Some(result) = receiver.borrow_and_update().clone() {
                    return result;
                }
                let changed = tokio::select! {
                    biased;
                    _ = close.cancelled() => return cut_failure(crate::harness::CutStatus::Failed,
                        "the session closed while staging was shared"),
                    _ = cancellation.cancelled() => return self.cancelled_before_cut(
                        "the owner cancelled a shared staging wait"),
                    _ = tokio::time::sleep_until(end) => return cut_failure(crate::harness::CutStatus::Refused,
                        "the save deadline passed waiting for shared staging"),
                    changed = receiver.changed() => changed,
                };
                if changed.is_err() {
                    return cut_failure(
                        crate::harness::CutStatus::Cancelled,
                        "the shared staging operation was abandoned",
                    );
                }
            }
        }
    }

    /// Establish a reversible cut, capture only explicitly selected state, and stage it.
    /// This is not publication. One deadline bounds preparation, drain, barrier and storage.
    /// Dropping the future releases its holds; cancellation never rolls back completed work.
    async fn stage_cut(
        &self,
        options: crate::harness::SaveOptions,
        permit: tokio::sync::OwnedSemaphorePermit,
        sleep: bool,
        end: tokio::time::Instant,
    ) -> (crate::harness::SaveOutcome, Option<SaveHolds>) {
        use crate::harness::cut::{CutStatus, SaveOutcome};
        let close = self.lifecycle.closing();
        let mut stage_permit = Some(permit);
        let mut sleep_holds = None;
        let mut outcome = SaveOutcome {
            status: CutStatus::Refused,
            identity: None,
            checkpoint: None,
            publication: None,
            staged: false,
            blockers: Vec::new(),
            preparation: None,
            effects: None,
        };
        let _observation = WriteObservation::new(&self.interpreter);
        let effects_start = self.selections.effect_sequence();
        let history_starts: std::collections::BTreeMap<_, _> = self
            .children
            .effect_histories()
            .into_iter()
            .map(|(id, history)| (id, history.try_len()))
            .collect();
        let mut cut_effects = Vec::new();
        let operation = async {
            // A constructor may still be waiting on application code. Do not wait for its
            // rounds or run preparation before reporting that its required history is pending.
            {
                let _admission = self.lifecycle.cut_admission();
                if let Some(reason) = self.pending_resume_cut_blocker() {
                    return Err(vec![reason]);
                }
            }
            let serial = Arc::new(Arc::clone(&self.saves).lock_owned().await);
            if self.storage.is_none() {
                return Err(vec!["no storage adapter was supplied".into()]);
            }
            if let Some(mut preparation) = options.preparation {
                preparation.kind = if sleep {
                    crate::harness::PreparationKind::Sleep
                } else {
                    crate::harness::PreparationKind::Save
                };
                preparation.deadline = end.saturating_duration_since(tokio::time::Instant::now());
                match self.prepare(preparation).await {
                    Fact::Present(prepared) => {
                        let failures: Vec<_> = prepared
                            .rounds
                            .iter()
                            .filter_map(|round| match &round.text {
                                Fact::Present(_) => None,
                                missing => {
                                    Some(format!("preparation round {}: {missing:?}", round.agent))
                                }
                            })
                            .collect();
                        outcome.preparation = Some(prepared);
                        if !failures.is_empty() {
                            return Err(failures);
                        }
                    }
                    missing => {
                        return Err(vec![format!("preparation did not complete: {missing:?}")]);
                    }
                }
            }
            let pause = self.lifecycle.pause().map_err(|why| vec![why])?;
            self.lifecycle.rounds_ended().await;
            let relays = self.bindings.pause();
            let mut holds = SaveHolds {
                relays,
                cuts: Vec::new(),
                loops: Vec::new(),
                execution: None,
                pause: Some(pause),
                serial: Some(serial),
            };
            for (relay, sequence) in &holds.relays {
                relay.pause_acknowledged(*sequence).await;
            }
            // Reserve time for the barrier and capture. Running external calls are never
            // optimistically cancelled: if still running at this boundary they are named.
            let reserve = options
                .barrier
                .clamp(Duration::from_millis(10), Duration::from_secs(1))
                + Duration::from_millis(150);
            let drain_end = end
                .checked_sub(reserve)
                .unwrap_or_else(tokio::time::Instant::now);
            let drain = async {
                futures_util::future::join_all(
                    holds
                        .relays
                        .iter()
                        .map(|(relay, sequence)| relay.drained_for_cut(*sequence)),
                )
                .await;
                while !self.interpreter.occupied_slots().is_empty()
                    || !self.services.in_flight().is_empty()
                {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            };
            let drained = tokio::time::timeout_at(drain_end, drain).await.is_ok();
            let mut uncontrolled = Vec::new();
            if !drained {
                uncontrolled.extend(self.cut_deadline_blockers().into_iter().skip(1));
                if !options.allow_degraded
                    || (!sleep && !self.interpreter.occupied_slots().is_empty())
                {
                    return Err(uncontrolled);
                }
            }
            let designation = self.selections.snapshot();
            let capture_plan = {
                let selections = self.selections.clone();
                let designation = designation.clone();
                let registrations = self.mount_captures.clone();
                capture_worker(
                    Arc::clone(holds.serial.as_ref().expect("save owns serialization")),
                    move |_| {
                        crate::harness::mount_capture::CapturePlan::new(
                            &selections,
                            &designation,
                            &registrations,
                            options.max_bytes,
                            end.into_std(),
                        )
                    },
                )
                .await?
            };
            use crate::harness::SnapshotWriter;
            let primary_covered = capture_plan.covers(&SnapshotWriter::Primary);
            let mut quiesced = Vec::new();
            let mut primary_commands = Vec::new();
            if !designation.paths.is_empty() {
                let mcp_names: std::collections::BTreeSet<_> = self
                    .mcp
                    .outcomes()
                    .into_iter()
                    .map(|(name, _)| name)
                    .collect();
                uncontrolled.extend(
                    self.services
                        .briefs()
                        .into_iter()
                        .filter(|brief| {
                            !mcp_names.contains(&brief.name)
                                && !capture_plan
                                    .covers(&SnapshotWriter::Service(brief.name.clone()))
                        })
                        .map(|brief| {
                            format!("service {}: background writers unproven", brief.name)
                        }),
                );
                for writer in self.mcp.writers() {
                    use crate::harness::mcp::{McpWrites, QuiesceOutcome};
                    let overlaps = match &writer.writes {
                        McpWrites::Nothing => false,
                        McpWrites::PrimaryFilesystem => true,
                        // Without pinned placement-source identities, different host names
                        // cannot disprove overlap (symlinks, bind mounts, or hard links).
                        // Conservatively quiesce every placement with writable host mounts.
                        McpWrites::Paths(paths) => !paths.is_empty(),
                    };
                    if !overlaps
                        || capture_plan.covers(&SnapshotWriter::McpService(writer.service.clone()))
                    {
                        continue;
                    }
                    if holds.cuts.iter().any(|cut| cut.covers(&writer.service)) {
                        continue;
                    }
                    let remaining = end.saturating_duration_since(tokio::time::Instant::now());
                    match self
                        .mcp
                        .quiesce_cut(&writer.service, end.into_std(), remaining, |lease| {
                            holds.cuts.push(lease)
                        })
                        .await
                    {
                        QuiesceOutcome::Quiesced { services, .. } => quiesced.extend(
                            services
                                .into_iter()
                                .map(|service| format!("MCP service {service}")),
                        ),
                        result => {
                            let why = format!("MCP service {}: {result:?}", writer.service);
                            let independent_primary = writer.placement
                                == crate::harness::McpPlacementKind::Command
                                && matches!(&result, QuiesceOutcome::Uncontrolled { why }
                                    if why == &format!("service {:?}: {}", writer.service, crate::harness::mcp_placement::SHARES_THE_PRIMARY));
                            if independent_primary {
                                primary_commands.push((writer.service, why));
                            } else {
                                uncontrolled.push(why);
                            }
                        }
                    }
                }
                if let Some(pid) = self.bindings.pid()
                    && !capture_plan.covers(&SnapshotWriter::Bindings)
                {
                    // Holding RPC dispatch does not quiesce a library's background threads or
                    // subprocesses. The process itself therefore remains an unproven writer.
                    uncontrolled.push(format!(
                        "bindings process {pid} (RPC held, background work unproven)"
                    ));
                    let members = tokio::task::spawn_blocking(move || {
                        crate::python::supervisor::group_members(pid)
                    })
                    .await
                    .map_err(|e| vec![e.to_string()])?;
                    uncontrolled.extend(
                        members
                            .into_iter()
                            .filter(|member| member.pid != pid)
                            .map(|member| format!("bindings subprocess {member}")),
                    );
                }
                // A live object shares its owner's process. Holding its dispatch does not
                // prove that other owner threads cannot write the selected mount.
                uncontrolled.extend(
                    self.bindings
                        .live_objects()
                        .into_iter()
                        .filter(|name| {
                            !capture_plan.covers(&SnapshotWriter::LiveObject(name.clone()))
                        })
                        .map(|name| {
                            format!("live object {name}: owner background writers unproven")
                        }),
                );
            }
            let mut blockers = {
                let _admission = self.lifecycle.cut_admission();
                self.open_cut_work_guarded(false)
            };
            if !blockers.is_empty() {
                return Err(blockers);
            }
            if !options.allow_degraded {
                let mut uncertain = self.bindings.cut_uncertainty();
                uncertain.extend(self.services.cut_uncertainty());
                if !uncertain.is_empty() {
                    return Err(uncertain
                        .iter()
                        .map(|call| format!("uncertain call: {call}"))
                        .collect());
                }
            }
            // Keep the roster before releases: the package retains every child's history as a record.
            let cut_agents: Vec<_> = self
                .children
                .effect_histories()
                .into_iter()
                .map(|(id, _)| id)
                .collect();
            let live_roots: Vec<_> = self
                .roster()
                .agents
                .into_iter()
                .filter(|row| row.depth == 1)
                .map(|row| row.id)
                .collect();
            let selected_root = (live_roots.len() == 1).then(|| live_roots[0].clone());
            let mut dispositions = Vec::new();
            if sleep {
                cut_effects.push(
                    serde_json::json!({"kind":"sleep", "disposition":"effects_started",
                    "reason":"suspension and release may persist even if this cut fails"}),
                );
            }
            let mut channel_cut = self
                .channels
                .cut_positions(sleep)
                .await
                .map_err(|why| vec![why])?;
            if sleep {
                let suspended = self
                    .children
                    .suspend_roots_for_cut()
                    .await
                    .map_err(|why| vec![why])?;
                cut_effects.extend(suspended.clone());
                dispositions.extend(suspended);
            }
            let mut writer_names = self
                .cut_loop_writers(&designation, &mut holds.loops)
                .await?;
            let snapshot = self
                .interpreter
                .cut_snapshot()
                .await
                .map_err(|why| vec![why.to_string()])?
                .map_err(|why| vec![why])?;
            let (positions, position_records) = self.channels.cut_position_snapshot(sleep);
            channel_cut["positions"] = serde_json::json!(positions);
            dispositions.extend(self.children.cut_records(sleep));
            dispositions.extend(
                channel_cut["dispositions"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter(|record| record.get("position").is_none())
                    .cloned(),
            );
            for record in position_records {
                if !dispositions
                    .iter()
                    .any(|ended| ended["kind"] == record["kind"] && ended["id"] == record["id"])
                {
                    dispositions.push(record);
                }
            }
            channel_cut["accepted_results"] =
                serde_json::json!(self.channels.current_cut_results());
            let mut accepted = snapshot["accepted_results"]
                .as_array()
                .cloned()
                .unwrap_or_default();
            for result in channel_cut["accepted_results"]
                .as_array()
                .into_iter()
                .flatten()
            {
                if !accepted.iter().any(|saved| saved["id"] == result["id"]) {
                    let mut result = result.clone();
                    if result.get("value").is_none() {
                        result["value"] = serde_json::json!({"outcome":result["outcome"], "error":result["error"]});
                    }
                    accepted.push(result);
                }
            }
            for result in &accepted {
                let result_id = result["id"].to_string();
                if designation.data.iter().any(|datum| datum.name == result_id) {
                    return Err(vec![format!(
                        "accepted result {} collides with a designated datum",
                        result["id"]
                    )]);
                }
                dispositions.push(serde_json::json!({"kind":"result", "id":result["id"],
                    "disposition":"accepted_uncollected", "agent":result["agent"]}));
            }
            for message in snapshot["user_messages"].as_array().into_iter().flatten() {
                dispositions.push(
                    serde_json::json!({"kind":"user_message", "id":message["id"],
                    "disposition":"redeliver"}),
                );
            }
            for (agent, id) in self.interpreter.occupied_slots() {
                dispositions.push(
                    serde_json::json!({"kind":"execution", "id":id.public().get(),
                    "agent":agent, "disposition":"unknown"}),
                );
            }
            let mut uncertainty = self.bindings.cut_uncertainty();
            uncertainty.extend(self.services.cut_uncertainty());
            if !uncertainty.is_empty() && !options.allow_degraded {
                return Err(uncertainty
                    .iter()
                    .map(|call| format!("uncertain call: {call}"))
                    .collect());
            }
            if sleep {
                // Child teardown needs its loop. The primary stays held; no child can open
                // another round under the pause. Preserve uncollected results before teardown.
                holds.loops.retain(|hold| hold.agent() == PRIMARY);
                self.children
                    .release_for_cut()
                    .await
                    .map_err(|why| vec![why])?;
                cut_effects.extend(
                    dispositions
                        .iter()
                        .filter(|record| record["kind"] == "child")
                        .cloned(),
                );
            }
            for call in &mut uncertainty {
                call["session"] = serde_json::json!(self.id);
                uncontrolled.push(format!("uncertain call: {call}"));
            }
            #[cfg(test)]
            if let Some(hook) = &options.before_execution {
                (hook.0)();
            }
            let mut primary_frozen = false;
            // A covered interpreter can still share its cgroup with an uncovered MCP command.
            // That command's hold obligation remains, just like siblings in a shared sidecar.
            if !designation.paths.is_empty() && (!primary_covered || !primary_commands.is_empty()) {
                use crate::harness::execution_hold::ExecutionHold;
                if let Some(container) = &self.container {
                    let control = container
                        .primary()
                        .freezer_control()
                        .map_err(|e| primary_hold_error(e.to_string(), &primary_commands))?;
                    ExecutionHold::container(control, |hold| holds.execution = Some(hold))
                        .await
                        .map_err(|why| primary_hold_error(why, &primary_commands))?;
                    primary_frozen = true;
                    quiesced.push("primary container cgroup frozen, descendants included".into());
                } else {
                    if !self.interpreter.children_blocked() {
                        uncontrolled.push("descendant absence cannot be proven for an uncontained host-mode interpreter".into());
                    }
                    let process = self.interpreter.process_view().ok_or_else(|| {
                        vec!["cannot verify interpreter execution outside Python".to_string()]
                    })?;
                    ExecutionHold::host(process, end, |hold| holds.execution = Some(hold))
                        .await
                        .map_err(|why| vec![why])?;
                    quiesced.push(
                        "host interpreter native threads held; process policy recorded separately"
                            .into(),
                    );
                }
            }
            account_primary_commands(
                primary_commands,
                primary_frozen,
                &mut quiesced,
                &mut uncontrolled,
            );
            if !designation.paths.is_empty() && !primary_covered {
                if let Some(process) = self.interpreter.process_view() {
                    match tokio::task::spawn_blocking(move || process.native_writers()).await {
                        Ok(Ok(native)) => writer_names.extend(native),
                        result => writer_names.push(format!(
                            "stopped native thread inventory could not be verified: {result:?}"
                        )),
                    }
                } else {
                    writer_names.push("stopped native thread inventory unavailable".into());
                }
            }
            if primary_covered {
                // The loop is still held for bookkeeping; filesystem writer observations are
                // covered by every selected mount's guarantee, not reported as stopped.
                writer_names.clear();
            }
            self.lifecycle.held();
            let mut adapted = self
                .capture_mounts(
                    &capture_plan,
                    &designation,
                    options.max_bytes,
                    Arc::clone(holds.serial.as_ref().expect("save owns serialization")),
                    end.into_std(),
                )
                .await?;
            let remaining = options.max_bytes
                - adapted
                    .files
                    .values()
                    .map(|bytes| bytes.len() as u64)
                    .sum::<u64>();
            let before = self
                .capture_selected(
                    capture_plan.direct.clone(),
                    remaining,
                    Arc::clone(holds.serial.as_ref().expect("save owns serialization")),
                    end.into_std(),
                )
                .await?
                .entries;
            tokio::time::sleep(
                options
                    .barrier
                    .clamp(Duration::from_millis(10), Duration::from_secs(1)),
            )
            .await;
            let mut captured = self
                .capture_selected(
                    capture_plan.direct.clone(),
                    remaining,
                    Arc::clone(holds.serial.as_ref().expect("save owns serialization")),
                    end.into_std(),
                )
                .await?;
            uncontrolled.extend(changed_entries(&before, &captured.entries));
            if captured.entries.len() + adapted.entries.len() > 10_000 {
                return Err(vec!["selected set exceeds capture entry bound".into()]);
            }
            captured.entries.append(&mut adapted.entries);
            captured.entries.sort_by(|a, b| a.path.cmp(&b.path));
            captured.files.append(&mut adapted.files);
            uncontrolled.extend(writer_names);
            uncontrolled.sort();
            uncontrolled.dedup();
            if self.selections.snapshot() != designation {
                return Err(vec!["designation changed during the cut".into()]);
            }
            if !uncontrolled.is_empty() && !options.allow_degraded {
                return Err(uncontrolled);
            }
            let (sequence, histories) = {
                let _admission = self.lifecycle.cut_admission();
                blockers = self.open_cut_work_guarded(sleep && selected_root.is_some());
                if !blockers.is_empty() {
                    return Err(blockers);
                }
                let hosted: Vec<_> = holds
                    .relays
                    .iter()
                    .flat_map(|(relay, sequence)| relay.cut_blockers(*sequence))
                    .collect();
                if !hosted.is_empty() {
                    if !options.allow_degraded {
                        return Err(hosted);
                    }
                    uncontrolled.extend(hosted);
                    uncontrolled.sort();
                    uncontrolled.dedup();
                }
                let calls = self.services.in_flight();
                if !calls.is_empty() {
                    let running: Vec<_> = calls
                        .into_iter()
                        .map(|call| {
                            format!(
                                "unfinished service call {}.{} ({})",
                                call.service,
                                call.method,
                                call.id.get()
                            )
                        })
                        .collect();
                    if !options.allow_degraded {
                        return Err(running);
                    }
                    uncontrolled.extend(running);
                    uncontrolled.sort();
                    uncontrolled.dedup();
                }
                // Reconcile registrations admitted since the initial writer inventory
                // while holding the same fence as injection and sequence selection.
                if !designation.paths.is_empty() {
                    let live: Vec<_> = self
                        .bindings
                        .live_objects()
                        .into_iter()
                        .filter(|name| {
                            !capture_plan.covers(&SnapshotWriter::LiveObject(name.clone()))
                        })
                        .map(|name| {
                            format!("live object {name}: owner background writers unproven")
                        })
                        .filter(|name| !uncontrolled.contains(name))
                        .collect();
                    if !live.is_empty() {
                        if !options.allow_degraded {
                            return Err(live);
                        }
                        uncontrolled.extend(live);
                        uncontrolled.sort();
                        uncontrolled.dedup();
                    }
                }
                let mut current_uncertainty = self.bindings.cut_uncertainty();
                current_uncertainty.extend(self.services.cut_uncertainty());
                for mut call in current_uncertainty {
                    call["session"] = serde_json::json!(self.id);
                    if let Some(prior) = uncertainty
                        .iter_mut()
                        .find(|prior| prior["kind"] == call["kind"] && prior["id"] == call["id"])
                    {
                        *prior = call;
                    } else {
                        uncertainty.push(call);
                    }
                }
                if !uncertainty.is_empty() && !options.allow_degraded {
                    return Err(uncertainty
                        .iter()
                        .map(|call| format!("uncertain call: {call}"))
                        .collect());
                }
                for record in dispositions.iter().chain(&uncertainty) {
                    if record["kind"]
                        .as_str()
                        .is_some_and(|kind| kind.starts_with("external_") || kind == "request")
                        && record["disposition"] == "suspended"
                    {
                        continue; // terminal mutation already emitted this, including failed cuts
                    }
                    self.lifecycle
                        .events()
                        .emit(Payload::ContinuationDisposition {
                            kind: record["kind"].as_str().unwrap_or("work").into(),
                            id: record["id"]
                                .as_str()
                                .map(str::to_owned)
                                .unwrap_or_else(|| record["id"].to_string()),
                            disposition: record["disposition"]
                                .as_str()
                                .unwrap_or("uncertain")
                                .into(),
                        });
                }
                let sequence = self
                    .selections
                    .cut_sequence(&designation, self.interpreter.events())
                    .map_err(|why| vec![why])?;
                let limits: std::collections::BTreeMap<_, _> = cut_agents
                    .iter()
                    .map(|row| {
                        let limit = self.model_requests(row);
                        (row.clone(), limit)
                    })
                    .collect();
                // Promotion/demotion and limit mutation take this fence through both their
                // event and their state write. Keep it until the exports have copied the
                // conversation, not merely until their sequence has been chosen.
                let mut histories = std::collections::BTreeMap::new();
                for row in &cut_agents {
                    let mut history = self
                        .export_history_at_cut(row, sleep && options.allow_degraded)
                        .map_err(|e| vec![e.to_string()])?;
                    history.sequence = Some(sequence);
                    history.continuation.model_requests = limits.get(row).cloned().flatten();
                    histories.insert(row.clone(), history);
                }
                (sequence, histories)
            };
            let number = self
                .save_sequence
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
                + 1;
            let identity = format!("{}-{number}", self.id);
            let resumed_from = self
                .resumed
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .as_ref()
                .and_then(|outcome| outcome.checkpoint.clone());
            let mut obligations = self.resume_obligations();
            obligations["root_id"] = serde_json::json!(selected_root);
            obligations["positions"] = channel_cut["positions"].clone();
            obligations["user_messages"] = snapshot["user_messages"].clone();
            obligations["accepted_results"] = serde_json::json!(accepted);
            obligations["resumed_from"] = serde_json::json!(resumed_from);
            obligations["saved_at"] = serde_json::json!(
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .ok()
                    .map(|time| time.as_secs_f64())
            );
            let (carried_dispositions, carried_uncertainty) =
                if let Some(resume) = &self.resume_context {
                    obligations["reconciliation"] = serde_json::json!(resume.reconciliation);
                    obligations["historical_writer_observations"] =
                        serde_json::json!(resume.historical_writer_observations());
                    let saved = resume.package.manifest();
                    (
                        resume.unresolved(&saved.dispositions),
                        resume.carried_uncertainty(),
                    )
                } else {
                    (Vec::new(), Vec::new())
                };
            dispositions.extend(carried_dispositions);
            for call in &uncertainty {
                let diagnostic = format!("uncertain call: {call}");
                if !uncontrolled.contains(&diagnostic) {
                    uncontrolled.push(diagnostic);
                }
            }
            uncertainty.extend(carried_uncertainty);
            let manifest = crate::harness::Manifest {
                version: 1,
                identity: identity.clone(),
                sequence,
                designation: designation.clone(),
                files: captured.entries,
                unsupported: Vec::new(),
                quiesced,
                mount_captures: capture_plan
                    .adapted
                    .iter()
                    .map(|(registration, _)| crate::harness::MountCaptureRecord {
                        mount: registration.mount.clone(),
                        guarantee: registration.guarantee.clone(),
                    })
                    .collect(),
                uncontrolled: uncontrolled.clone(),
                obligations,
                dispositions,
                uncertainty,
            };
            let package = crate::harness::Package::new(manifest, histories, captured.files);
            outcome.checkpoint = Some(crate::harness::Checkpoint::for_package(
                self.id.clone(),
                number,
                resumed_from.map(Box::new),
                &package,
            ));
            outcome.identity = Some(identity.clone());
            // The allocation has no mutable accessor, shared file or writable staging path.
            let stored = self
                .storage
                .as_ref()
                .unwrap()
                .stage(&identity, package)
                .await;
            self.lifecycle.events().emit(Payload::ContinuationStorage {
                identity: identity.clone(),
                method: "stage".into(),
                outcome: stored
                    .as_ref()
                    .err()
                    .cloned()
                    .unwrap_or_else(|| "ok".into()),
            });
            stored.map_err(|why| vec![format!("storage stage failed: {why}")])?;
            outcome.staged = true;
            self.lifecycle
                .events()
                .emit(Payload::ContinuationCutStaged {
                    identity,
                    data: designation
                        .data
                        .iter()
                        .map(|datum| crate::harness::DesignatedDatumSummary {
                            name: datum.name.clone(),
                            r#type: datum.r#type.clone(),
                            agent: datum.agent.clone(),
                        })
                        .collect(),
                    paths: designation.paths,
                    writers: uncontrolled.clone(),
                });
            if !uncontrolled.is_empty() {
                self.lifecycle
                    .events()
                    .emit(Payload::ContinuationCutDegraded {
                        writers: uncontrolled.clone(),
                    });
            }
            if sleep {
                sleep_holds = Some(holds);
            } else {
                let release_failures = holds.release().await;
                if !release_failures.is_empty() {
                    return Err(release_failures);
                }
            }
            Ok(uncontrolled)
        };
        let result = tokio::select! {
            biased;
            _ = close.cancelled() => { outcome.status = CutStatus::Failed; Err(vec!["the session closed during the save".into()]) },
            _ = options.cancellation.cancelled() => { outcome.status = CutStatus::Cancelled; Err(vec!["the owner cancelled the save; preparation effects were not rolled back".into()]) },
            result = tokio::time::timeout_at(end, operation) => match result {
                Ok(result) => result,
                Err(_) => Err(self.cut_deadline_blockers()),
            },
        };
        match result {
            Ok(writers) => {
                outcome.status = if writers.is_empty() {
                    CutStatus::Staged
                } else {
                    CutStatus::Degraded
                };
                outcome.blockers = writers;
            }
            Err(blockers) => {
                if outcome.identity.is_some() && outcome.status == CutStatus::Refused {
                    outcome.status = CutStatus::Failed;
                }
                outcome.blockers = blockers;
                if !outcome.staged {
                    self.lifecycle
                        .events()
                        .emit(Payload::ContinuationCutRefused {
                            blockers: outcome.blockers.clone(),
                        });
                }
            }
        }
        if sleep {
            cut_effects.extend(self.children.cut_effects());
            cut_effects.extend(self.channels.cut_effects());
            cut_effects = cut_effects
                .into_iter()
                .map(|record| {
                    (
                        (record["kind"].to_string(), record["id"].to_string()),
                        record,
                    )
                })
                .collect::<std::collections::BTreeMap<_, _>>()
                .into_values()
                .collect();
        }
        if outcome.status == CutStatus::Cancelled || !cut_effects.is_empty() {
            let mut turns = std::collections::BTreeMap::new();
            let mut turns_omitted = std::collections::BTreeMap::new();
            let (mut turn_budget, mut byte_budget) = (16, 64 << 10);
            for (id, history) in self.children.effect_histories() {
                let (observed, omitted) = match history_starts.get(&id) {
                    Some(None) => (Vec::new(), None),
                    start => history.effect_turns(
                        &self.id,
                        start.and_then(|start| *start).unwrap_or(0),
                        &mut turn_budget,
                        &mut byte_budget,
                    ),
                };
                turns.insert(id.clone(), observed);
                turns_omitted.insert(id, omitted);
            }
            let (write_attempts, omitted) = self.selections.write_attempts(effects_start);
            outcome.effects = Some(crate::harness::PreparationEffects {
                turns,
                turns_omitted,
                dispositions: cut_effects,
                designation: self.selections.snapshot(),
                write_attempts,
                omitted,
                incomplete: true,
            });
        }
        if options.cadence {
            *self.cadence_last.lock().unwrap_or_else(|e| e.into_inner()) =
                Some(serde_json::json!({
                    "checkpoint": outcome.checkpoint,
                    "status": outcome.status,
                    "blockers": outcome.blockers,
                    "delayed": false,
                }));
        }
        if !sleep
            && matches!(outcome.status, CutStatus::Staged | CutStatus::Degraded)
            && let Some(checkpoint) = outcome.checkpoint.clone()
        {
            let (send, receiver) = tokio::sync::watch::channel(None);
            outcome.publication = Some(crate::harness::PublicationHandle {
                receiver,
                checkpoint: checkpoint.clone(),
            });
            self.register_publication(
                checkpoint.clone(),
                outcome.publication.as_ref().unwrap().clone(),
            );
            let storage = self.storage.clone();
            let events = self.lifecycle.events().clone();
            let last_save = Arc::clone(&self.last_save);
            let committed = Arc::clone(&self.committed);
            let cadence = options.cadence.then(|| Arc::clone(&self.cadence_last));
            let slots = Arc::clone(&self.publish_slots);
            let held = stage_permit.take().expect("staged package owns its slot");
            let task = tokio::spawn(async move {
                let _held = held;
                let result = match tokio::time::timeout_at(end, slots.acquire_owned()).await {
                    Ok(Ok(permit)) => {
                        let remaining = end.saturating_duration_since(tokio::time::Instant::now());
                        let answer = publish_staged(
                            storage, events, last_save, committed, checkpoint, remaining,
                        )
                        .await;
                        drop(permit);
                        answer
                    }
                    _ => crate::harness::PublicationOutcome::Failed {
                        checkpoint,
                        cause: "publication capacity deadline passed".into(),
                    },
                };
                if let Some(last) = cadence {
                    let mut last = last.lock().unwrap_or_else(|e| e.into_inner());
                    if let Some(last) = last.as_mut() {
                        let identity = match &result {
                            crate::harness::PublicationOutcome::Committed { checkpoint }
                            | crate::harness::PublicationOutcome::Failed { checkpoint, .. }
                            | crate::harness::PublicationOutcome::Uncertain {
                                checkpoint, ..
                            } => checkpoint,
                        };
                        if last["checkpoint"]["digest"] == identity.digest {
                            last["publication"] = serde_json::json!(&result);
                        }
                    }
                }
                let _ = send.send(Some(result));
            });
            let mut pending = self.publications.lock().unwrap_or_else(|e| e.into_inner());
            pending.retain(|task| !task.is_finished());
            pending.push(task);
        }
        (outcome, sleep_holds)
    }

    async fn capture_mounts(
        &self,
        plan: &crate::harness::mount_capture::CapturePlan,
        designation: &crate::harness::Designation,
        max_bytes: u64,
        serial: Arc<tokio::sync::OwnedMutexGuard<()>>,
        end: std::time::Instant,
    ) -> Result<crate::harness::cut::Capture, Vec<String>> {
        let mut captured = crate::harness::cut::Capture::default();
        let mut remaining = max_bytes;
        for (registration, request) in &plan.adapted {
            let mut request = request.clone();
            request.max_bytes = remaining;
            let roots: std::collections::BTreeSet<_> = request.paths.iter().collect();
            let selected = designation
                .paths
                .iter()
                .filter(|path| roots.contains(&path.path))
                .cloned()
                .collect();
            let view = self
                .prepare_capture_mount(request.mount.clone(), selected, Arc::clone(&serial), end)
                .await?;
            let snapshot = registration
                .adapter
                .capture(request.clone())
                .await
                .map_err(|why| {
                    vec![format!(
                        "capture adapter for {}: {why}",
                        request.mount.display()
                    )]
                })?;
            let selections = self.selections.clone();
            let mut mount = capture_worker(Arc::clone(&serial), move |cancelled| {
                if cancelled.load(std::sync::atomic::Ordering::Acquire)
                    || std::time::Instant::now() >= end
                {
                    return Err("capture cancelled or deadline expired".into());
                }
                // The writer may have removed or replaced selected roots after the snapshot.
                // Retain the pre-capture view and check the mount, never those live roots.
                selections.verify_capture_mount(&request.mount, &view)?;
                crate::harness::mount_capture::validate_snapshot(&request, snapshot, &|| {
                    cancelled.load(std::sync::atomic::Ordering::Acquire)
                })
                .map_err(|why| format!("capture adapter for {}: {why}", request.mount.display()))
            })
            .await?;
            remaining -= mount
                .files
                .values()
                .map(|bytes| bytes.len() as u64)
                .sum::<u64>();
            if captured.entries.len() + mount.entries.len() > 10_000 {
                return Err(vec!["selected set exceeds capture entry bound".into()]);
            }
            captured.entries.append(&mut mount.entries);
            captured.files.append(&mut mount.files);
        }
        Ok(captured)
    }

    /// A trusted adapter changes where bytes come from, not what the agent designated or
    /// which mounted source it selected. Keep launch identity and kernel-view checks intact.
    async fn prepare_capture_mount(
        &self,
        mount: PathBuf,
        selected_paths: Vec<crate::harness::DesignatedPath>,
        serial: Arc<tokio::sync::OwnedMutexGuard<()>>,
        end: std::time::Instant,
    ) -> Result<crate::python::process_view::VerifiedView, Vec<String>> {
        let selections = self.selections.clone();
        let process = self.interpreter.process_view().ok_or_else(|| {
            vec!["cannot verify the interpreter process outside Python".to_string()]
        })?;
        capture_worker(serial, move |cancelled| {
            let view = crate::python::process_view::VerifiedView::read(process.process.clone())?;
            selections.verify_capture_mount(&mount, &view)?;
            for selected in selected_paths {
                if cancelled.load(std::sync::atomic::Ordering::Acquire)
                    || std::time::Instant::now() >= end
                {
                    return Err("capture cancelled or deadline expired".into());
                }
                if view
                    .mounts
                    .iter()
                    .any(|mount| mount != &selected.path && mount.starts_with(&selected.path))
                {
                    return Err(format!(
                        "selected path {} spans a nested container mount",
                        selected.path.display()
                    ));
                }
                let file = selections.open_selected(&selected)?;
                let metadata = file.metadata().map_err(|e| e.to_string())?;
                if !metadata.is_file() && !metadata.is_dir() {
                    return Err(format!(
                        "{} is not a regular file or directory",
                        selected.path.display()
                    ));
                }
                view.check(&selected.path, &metadata)?;
            }
            view.verify()?;
            Ok(view)
        })
        .await
    }

    async fn capture_selected(
        &self,
        designation: crate::harness::Designation,
        max_bytes: u64,
        serial: Arc<tokio::sync::OwnedMutexGuard<()>>,
        end: std::time::Instant,
    ) -> Result<crate::harness::cut::Capture, Vec<String>> {
        if designation.paths.is_empty() {
            return Ok(crate::harness::cut::Capture::default());
        }
        let selections = self.selections.clone();
        let process = self.interpreter.process_view().ok_or_else(|| {
            vec!["cannot verify the interpreter process outside Python".to_string()]
        })?;
        capture_worker(serial, move |cancelled| {
            let view = crate::python::process_view::VerifiedView::read(process.process.clone())?;
            crate::harness::cut::capture_verified(
                &selections,
                &designation,
                max_bytes,
                &view,
                &|| {
                    cancelled.load(std::sync::atomic::Ordering::Acquire)
                        || std::time::Instant::now() >= end
                },
            )
        })
        .await
    }

    async fn cut_loop_writers(
        &self,
        designation: &crate::harness::Designation,
        held: &mut Vec<crate::python::host::TaskHold>,
    ) -> Result<Vec<String>, Vec<String>> {
        let mut writers = Vec::new();
        for agent in self.interpreter.loop_agents() {
            match self
                .interpreter
                .for_agent(&agent)
                .hold_tasks(|hold| held.push(hold))
                .await
            {
                Ok(tasks) => {
                    writers.extend(
                        tasks
                            .names
                            .into_iter()
                            .map(|name| format!("{} loop task {name}", agent)),
                    );
                    if tasks.more > 0 {
                        writers.push(format!("{} has additional unnamed tasks", agent));
                    }
                }
                Err(error) => return Err(vec![format!("{} loop hold failed: {error}", agent)]),
            }
        }
        if designation.paths.is_empty() {
            return Ok(Vec::new());
        }
        match self.interpreter.writers().await {
            Ok(inventory) => {
                writers.extend(inventory.writers);
                if inventory.writers_more > 0 {
                    writers.push("additional session writers omitted".into());
                }
            }
            Err(error) => writers.push(format!("session writers unknown: {error}")),
        }
        match self.interpreter.process_view() {
            Some(process) => {
                match tokio::task::spawn_blocking(move || process.native_writers()).await {
                    Ok(Ok(native)) => writers.extend(native),
                    result => writers.push(format!(
                        "native thread inventory could not be verified: {result:?}"
                    )),
                }
            }
            None => writers.push("native threads could not be verified outside Python".into()),
        }
        Ok(writers)
    }

    pub(crate) fn open_cut_work(&self) -> Vec<String> {
        let _admission = self.lifecycle.cut_admission();
        self.open_cut_work_guarded(false)
    }

    fn open_cut_work_guarded(&self, root_captured: bool) -> Vec<String> {
        // A sleep has deliberately released its captured root. Its retained history is
        // exported below; only an absent root at initial admission prevents the cut.
        if !root_captured && let Some(reason) = self.pending_resume_cut_blocker() {
            return vec![reason];
        }
        let mut blockers = self.children.cut_blockers();
        blockers.extend(self.channels.cut_blockers());
        blockers
    }

    pub(super) fn cut_deadline_blockers(&self) -> Vec<String> {
        let mut blockers = vec!["the save deadline passed".into()];
        blockers.extend(
            self.lifecycle
                .running_rounds()
                .into_iter()
                .map(|agent| format!("round {agent}")),
        );
        blockers.extend(
            self.interpreter
                .occupied_slots()
                .into_iter()
                .map(|(agent, id)| format!("execution {agent} execid {}", id.public().get())),
        );
        blockers.extend(self.bindings.open_calls().into_iter().map(|call| {
            format!(
                "hosted call {}.{}",
                call.binding,
                call.member
                    .or(call.target)
                    .unwrap_or_else(|| "<unknown member>".into())
            )
        }));
        blockers.extend(
            self.services
                .in_flight()
                .into_iter()
                .map(|call| format!("service call {}.{}", call.service, call.method)),
        );
        blockers.extend(self.open_cut_work());
        blockers
    }
}

/// Holds release on all exits, including a dropped future. MCP resumes may need I/O, which is
/// owned by a cleanup task; abandoning a cut releases rounds without cancelling external control.
pub(super) struct SaveHolds {
    relays: Vec<(Relay, u64)>,
    cuts: Vec<crate::harness::mcp::CutLease>,
    loops: Vec<crate::python::host::TaskHold>,
    execution: Option<crate::harness::execution_hold::ExecutionHold>,
    pause: Option<crate::harness::lifecycle::PauseGuard>,
    serial: Option<Arc<tokio::sync::OwnedMutexGuard<()>>>,
}
impl SaveHolds {
    fn release_relays(&mut self) -> bool {
        self.loops.clear();
        let relays = std::mem::take(&mut self.relays);
        self.pause.take().is_some_and(|pause| {
            pause.release_with(|| {
                for (relay, _) in relays {
                    relay.release();
                }
            })
        })
    }

    pub(super) async fn release(&mut self) -> Vec<String> {
        let mut failures = Vec::new();
        // Leave the name registered until its resume finishes. Dropping this future while a
        // control step runs must not lose the remaining services or their cleanup obligation.
        while let Some(cut) = self.cuts.last() {
            if let Err(why) = cut.release().await {
                if let Some(pause) = self.pause.as_mut() {
                    pause.prevent_release();
                }
                failures.push(format!("MCP cut could not release: {why}"));
            }
            self.cuts.pop();
        }
        if let Some(execution) = self.execution.as_ref()
            && let Err(why) = execution.release().await
        {
            failures.push(why);
        }
        self.execution.take();
        if !failures.is_empty() {
            if let Some(pause) = self.pause.as_mut() {
                pause.prevent_release();
            }
            return failures;
        }
        if !self.release_relays() {
            failures.push("the session closed before the save released its pause".into());
        }
        self.serial.take();
        failures
    }
}
impl Drop for SaveHolds {
    fn drop(&mut self) {
        let cuts = std::mem::take(&mut self.cuts);
        if cuts.is_empty() && self.execution.is_none() {
            self.release_relays();
            return;
        }
        let execution = self.execution.take();
        let loops = std::mem::take(&mut self.loops);
        let relays = std::mem::take(&mut self.relays);
        let pause = self.pause.take();
        let serial = self.serial.take();
        tokio::spawn(async move {
            let mut failures = Vec::new();
            for cut in cuts {
                if let Err(why) = cut.release().await {
                    failures.push(why);
                }
            }
            if let Some(execution) = execution
                && let Err(why) = execution.release().await
            {
                failures.push(why);
            }
            let mut pause = pause;
            if !failures.is_empty() {
                tracing::warn!(
                    "cut cleanup could not prove release; admission stays paused: {}",
                    failures.join("; ")
                );
                if let Some(pause) = pause.as_mut() {
                    pause.prevent_release();
                }
            }
            drop(loops); // reader releases are queued ahead of any newly admitted execution
            // No deadline-based reopening: a pending pause could otherwise freeze new work.
            release_gate(Some((relays, pause)));
            drop(serial);
        });
    }
}

type SaveGate = (
    Vec<(Relay, u64)>,
    Option<crate::harness::lifecycle::PauseGuard>,
);

fn release_gate(gate: Option<SaveGate>) {
    if let Some((relays, Some(pause))) = gate {
        pause.release_with(|| {
            for (relay, _) in relays {
                relay.release();
            }
        });
    }
}

/// Cancellation stops subsequent reads, but an in-progress filesystem call cannot be aborted.
/// The worker, not the awaiting future, owns the resource guard until that call exits.
async fn capture_worker<T: Send + 'static>(
    serial: Arc<tokio::sync::OwnedMutexGuard<()>>,
    work: impl FnOnce(Arc<std::sync::atomic::AtomicBool>) -> Result<T, String> + Send + 'static,
) -> Result<T, Vec<String>> {
    struct CancelOnDrop(Arc<std::sync::atomic::AtomicBool>);
    impl Drop for CancelOnDrop {
        fn drop(&mut self) {
            self.0.store(true, std::sync::atomic::Ordering::Release);
        }
    }
    let cancelled = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let _cancel = CancelOnDrop(Arc::clone(&cancelled));
    tokio::task::spawn_blocking(move || {
        let _serial = serial;
        work(cancelled)
    })
    .await
    .map_err(|error| vec![error.to_string()])?
    .map_err(|why| vec![why])
}

/// Only active owner saves need write-intent telemetry. Reference-counted by identity in the
/// interpreter so overlapping queued saves cannot disable each other's observation window.
struct WriteObservation {
    interpreter: Interpreter,
    id: u64,
}
impl WriteObservation {
    fn new(interpreter: &Interpreter) -> Self {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let id = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
        interpreter.tell(
            serde_json::json!({"t": "continuation.observe", "observation": id, "enabled": true}),
        );
        Self {
            interpreter: interpreter.clone(),
            id,
        }
    }
}
impl Drop for WriteObservation {
    fn drop(&mut self) {
        self.interpreter.tell(serde_json::json!({"t": "continuation.observe", "observation": self.id, "enabled": false}));
    }
}

/// Digest and size alone do not distinguish an empty file from an empty directory.
/// Compare the entire entry so type and host mapping are part of the barrier as well.
fn changed_entries(
    before: &[crate::harness::CapturedFile],
    after: &[crate::harness::CapturedFile],
) -> Vec<String> {
    let mut remaining: std::collections::BTreeMap<_, _> =
        before.iter().map(|entry| (&entry.path, entry)).collect();
    let mut changed = Vec::new();
    for entry in after {
        if remaining.remove(&entry.path) != Some(entry) {
            changed.push(format!("uncontrolled writer at {}", entry.path.display()));
        }
    }
    changed.extend(
        remaining
            .keys()
            .map(|path| format!("uncontrolled writer removed {}", path.display())),
    );
    changed
}

#[cfg(test)]
mod publication_tests {
    use super::*;
    use crate::harness::{CutStatus, DEFAULT_DRAIN, PublicationOutcome, SaveOptions, Storage};
    use crate::python::testing::within;

    #[derive(Default)]
    struct RefusingStorage(crate::harness::cut::MemoryStorage);
    impl Storage for RefusingStorage {
        fn stage<'a>(
            &'a self,
            id: &'a str,
            package: crate::harness::Package,
        ) -> crate::harness::StorageFuture<'a, ()> {
            self.0.stage(id, package)
        }
        fn read<'a>(
            &'a self,
            id: &'a str,
        ) -> crate::harness::StorageFuture<'a, Option<crate::harness::Package>> {
            self.0.read(id)
        }
        fn publish<'a>(
            &'a self,
            _checkpoint: &'a crate::harness::Checkpoint,
            _package: crate::harness::Package,
        ) -> crate::harness::StorageFuture<'a, crate::harness::PublishAnswer> {
            Box::pin(async { Ok(crate::harness::PublishAnswer::Refused) })
        }
    }

    #[tokio::test]
    async fn adapter_refusal_is_a_failed_save_with_the_staged_package_retained() {
        let storage = Arc::new(RefusingStorage::default());
        let session = within(
            SessionBuilder::new(Config::default(), None, None)
                .no_primary()
                .storage(storage.clone())
                .start_on_host(),
        )
        .await
        .unwrap();
        let cut = session
            .save(SaveOptions {
                preparation: None,
                ..Default::default()
            })
            .await;
        assert!(cut.staged);
        let identity = cut.identity.unwrap();
        let mut publication = cut.publication.unwrap();
        assert!(matches!(publication.outcome().await,
            PublicationOutcome::Failed { cause, .. } if cause.contains("storage refused")));
        assert!(storage.read(&identity).await.unwrap().is_some());
        assert!(session.last_save.lock().unwrap().is_none());
        within(session.shutdown(DEFAULT_DRAIN)).await;
    }

    struct FaultStorage {
        inner: crate::harness::cut::MemoryStorage,
        lose_ack: bool,
        fixed: std::sync::atomic::AtomicBool,
    }
    impl crate::harness::Storage for FaultStorage {
        fn stage<'a>(
            &'a self,
            id: &'a str,
            package: crate::harness::Package,
        ) -> crate::harness::StorageFuture<'a, ()> {
            self.inner.stage(id, package)
        }
        fn read<'a>(
            &'a self,
            id: &'a str,
        ) -> crate::harness::StorageFuture<'a, Option<crate::harness::Package>> {
            self.inner.read(id)
        }
        fn publish<'a>(
            &'a self,
            checkpoint: &'a crate::harness::Checkpoint,
            package: crate::harness::Package,
        ) -> crate::harness::StorageFuture<'a, crate::harness::PublishAnswer> {
            Box::pin(async move {
                if self.fixed.load(std::sync::atomic::Ordering::SeqCst) {
                    self.inner.publish(checkpoint, package).await
                } else if self.lose_ack {
                    self.inner.publish(checkpoint, package).await?;
                    Err("the acknowledgement was lost".into())
                } else {
                    Ok(crate::harness::PublishAnswer::Failed {
                        cause: "adapter refused the write".into(),
                    })
                }
            })
        }
        fn acknowledged<'a>(
            &'a self,
            checkpoint: &'a crate::harness::Checkpoint,
        ) -> crate::harness::StorageFuture<'a, bool> {
            self.inner.acknowledged(checkpoint)
        }
    }

    struct WaitingStorage {
        inner: crate::harness::cut::MemoryStorage,
        started: tokio::sync::Semaphore,
        release: tokio::sync::Semaphore,
    }
    impl Storage for WaitingStorage {
        fn stage<'a>(
            &'a self,
            id: &'a str,
            package: crate::harness::Package,
        ) -> crate::harness::StorageFuture<'a, ()> {
            self.inner.stage(id, package)
        }
        fn read<'a>(
            &'a self,
            id: &'a str,
        ) -> crate::harness::StorageFuture<'a, Option<crate::harness::Package>> {
            self.inner.read(id)
        }
        fn publish<'a>(
            &'a self,
            checkpoint: &'a crate::harness::Checkpoint,
            package: crate::harness::Package,
        ) -> crate::harness::StorageFuture<'a, crate::harness::PublishAnswer> {
            Box::pin(async move {
                self.started.add_permits(1);
                self.release
                    .acquire()
                    .await
                    .map_err(|e| e.to_string())?
                    .forget();
                self.inner.publish(checkpoint, package).await
            })
        }
        fn acknowledged<'a>(
            &'a self,
            checkpoint: &'a crate::harness::Checkpoint,
        ) -> crate::harness::StorageFuture<'a, bool> {
            self.inner.acknowledged(checkpoint)
        }
    }
    impl WaitingStorage {
        fn new() -> Self {
            Self {
                inner: Default::default(),
                started: tokio::sync::Semaphore::new(0),
                release: tokio::sync::Semaphore::new(0),
            }
        }
        async fn wait_started(&self) {
            self.started.acquire().await.unwrap().forget();
        }
    }

    struct LostAnswerStorage {
        inner: Arc<crate::harness::cut::MemoryStorage>,
        started: Arc<tokio::sync::Semaphore>,
        release: Arc<tokio::sync::Semaphore>,
    }
    impl Storage for LostAnswerStorage {
        fn stage<'a>(
            &'a self,
            id: &'a str,
            package: crate::harness::Package,
        ) -> crate::harness::StorageFuture<'a, ()> {
            self.inner.stage(id, package)
        }
        fn read<'a>(
            &'a self,
            id: &'a str,
        ) -> crate::harness::StorageFuture<'a, Option<crate::harness::Package>> {
            self.inner.read(id)
        }
        fn publish<'a>(
            &'a self,
            checkpoint: &'a crate::harness::Checkpoint,
            package: crate::harness::Package,
        ) -> crate::harness::StorageFuture<'a, crate::harness::PublishAnswer> {
            let inner = Arc::clone(&self.inner);
            let release = Arc::clone(&self.release);
            let started = Arc::clone(&self.started);
            let checkpoint = checkpoint.clone();
            Box::pin(async move {
                tokio::spawn(async move {
                    started.add_permits(1);
                    release.acquire().await.unwrap().forget();
                    let _ = inner.publish(&checkpoint, package).await;
                });
                std::future::pending().await
            })
        }
        fn acknowledged<'a>(
            &'a self,
            checkpoint: &'a crate::harness::Checkpoint,
        ) -> crate::harness::StorageFuture<'a, bool> {
            self.inner.acknowledged(checkpoint)
        }
    }

    #[tokio::test]
    async fn a_timed_out_publication_is_uncertain_until_the_backend_acknowledges_by_identity() {
        let storage = Arc::new(LostAnswerStorage {
            inner: Arc::new(Default::default()),
            started: Arc::new(tokio::sync::Semaphore::new(0)),
            release: Arc::new(tokio::sync::Semaphore::new(0)),
        });
        let session = within(
            SessionBuilder::new(Config::default(), None, None)
                .no_primary()
                .storage(storage.clone())
                .start_on_host(),
        )
        .await
        .unwrap();
        let options = SaveOptions {
            preparation: None,
            deadline: Duration::from_secs(1),
            barrier: Duration::from_millis(10),
            ..SaveOptions::default()
        };
        let saved = session.save(options).await;
        let checkpoint = saved.checkpoint.unwrap();
        let mut publication = saved.publication.unwrap();
        within(storage.started.acquire()).await.unwrap().forget();
        assert!(matches!(
            within(publication.outcome()).await,
            PublicationOutcome::Uncertain { .. }
        ));
        assert!(!session.acknowledged_checkpoint(&checkpoint).await.unwrap());
        storage.release.add_permits(1);
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        loop {
            if session.acknowledged_checkpoint(&checkpoint).await.unwrap() {
                break;
            }
            assert!(tokio::time::Instant::now() < deadline);
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(
            session.last_save.lock().unwrap().as_ref().unwrap()["checkpoint"]["digest"],
            checkpoint.digest
        );
        within(session.shutdown(DEFAULT_DRAIN)).await;
    }

    #[tokio::test]
    async fn a_publication_that_times_out_after_close_remains_in_the_report() {
        let storage = Arc::new(LostAnswerStorage {
            inner: Arc::new(Default::default()),
            started: Arc::new(tokio::sync::Semaphore::new(0)),
            release: Arc::new(tokio::sync::Semaphore::new(0)),
        });
        let session = within(
            SessionBuilder::new(Config::default(), None, None)
                .no_primary()
                .storage(storage.clone())
                .start_on_host(),
        )
        .await
        .unwrap();
        let saved = session
            .save(SaveOptions {
                preparation: None,
                deadline: Duration::from_secs(1),
                barrier: Duration::from_millis(10),
                ..Default::default()
            })
            .await;
        let checkpoint = saved.checkpoint.unwrap();
        let mut publication = saved.publication.unwrap();
        within(storage.started.acquire()).await.unwrap().forget();
        session.close_admission();
        assert!(matches!(
            publication.outcome().await,
            PublicationOutcome::Uncertain { .. }
        ));
        let report = within(session.shutdown(DEFAULT_DRAIN)).await;
        assert!(matches!(report.publications.as_slice(),
            [PublicationOutcome::Uncertain { checkpoint: id, .. }] if id == &checkpoint));
        assert_eq!(
            report.verdict(),
            crate::harness::Verdict::StoppedWithUnknown
        );
        assert!(
            storage
                .read(&format!("{}-{}", checkpoint.session, checkpoint.sequence))
                .await
                .unwrap()
                .is_some()
        );
    }

    #[tokio::test]
    async fn close_reports_a_pending_publication_uncertain_and_keeps_the_package() {
        let storage = Arc::new(LostAnswerStorage {
            inner: Arc::new(Default::default()),
            started: Arc::new(tokio::sync::Semaphore::new(0)),
            release: Arc::new(tokio::sync::Semaphore::new(0)),
        });
        let mut builder = SessionBuilder::new(Config::default(), None, None)
            .no_primary()
            .storage(storage.clone());
        let mut events = builder.subscribe();
        let session = within(builder.start_on_host()).await.unwrap();
        let saved = session
            .save(SaveOptions {
                preparation: None,
                deadline: Duration::from_secs(30),
                barrier: Duration::from_millis(10),
                ..Default::default()
            })
            .await;
        let checkpoint = saved.checkpoint.unwrap();
        let mut publication = saved.publication.unwrap();
        within(storage.started.acquire()).await.unwrap().forget();
        let report = within(session.shutdown(Duration::from_millis(50))).await;
        assert!(matches!(report.publications.as_slice(),
            [PublicationOutcome::Uncertain { checkpoint: id, .. }] if id == &checkpoint));
        assert!(matches!(publication.outcome().await,
            PublicationOutcome::Uncertain { checkpoint: id, .. } if id == checkpoint));
        assert!(
            storage
                .read(&format!("{}-{}", checkpoint.session, checkpoint.sequence))
                .await
                .unwrap()
                .is_some()
        );
        assert!(report.continuation.is_none());
        assert_eq!(
            report.verdict(),
            crate::harness::Verdict::StoppedWithUnknown
        );
        let mut reported = None;
        while let Ok(crate::harness::event::Received::Event(event)) = events.try_recv() {
            if let Payload::SessionReport { publications, .. } = &event.payload {
                reported = Some(serde_json::to_value(publications).unwrap());
            }
        }
        assert_eq!(
            reported.unwrap(),
            serde_json::to_value(&report.publications).unwrap()
        );
    }

    #[tokio::test]
    async fn sleep_keeps_admission_paused_until_the_adapter_acknowledges() {
        let storage = Arc::new(WaitingStorage::new());
        let session = within(
            SessionBuilder::new(Config::default(), None, None)
                .no_primary()
                .storage(storage.clone())
                .start_on_host(),
        )
        .await
        .unwrap();
        let lifecycle = Arc::clone(&session.lifecycle);
        let interpreter = session.interpreter.clone();
        let sleeping = tokio::spawn(async move {
            session
                .sleep(SaveOptions {
                    preparation: None,
                    ..SaveOptions::default()
                })
                .await
        });
        within(storage.wait_started()).await;
        assert!(lifecycle.paused());
        assert!(lifecycle.closed().is_none());
        assert!(matches!(
            lifecycle.open_round("primary"),
            Err(crate::agent::AgentError::Paused)
        ));
        let mut queued = interpreter
            .submit("print('must not run while sleeping')")
            .unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(50), queued.outcome())
                .await
                .is_err(),
            "submission ran while sleep was paused"
        );
        storage.release.add_permits(1);
        let result = within(sleeping).await.unwrap();
        let super::SleepOutcome::Stopped { report, .. } = result else {
            panic!("sleep did not stop after acknowledgement");
        };
        assert!(matches!(report.stopped, crate::harness::Stopped::Proven));
    }

    #[tokio::test]
    async fn sleep_waits_for_a_publishing_save_and_takes_a_later_cut() {
        let storage = Arc::new(WaitingStorage::new());
        let session = within(
            SessionBuilder::new(Config::default(), None, None)
                .no_primary()
                .storage(storage.clone())
                .start_on_host(),
        )
        .await
        .unwrap();
        let options = SaveOptions {
            preparation: None,
            ..SaveOptions::default()
        };
        let first = session.save(options.clone()).await;
        storage.wait_started().await;
        let lifecycle = Arc::clone(&session.lifecycle);
        let sleeping = tokio::spawn(async move { session.sleep(options).await });
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        while !lifecycle.paused() {
            assert!(tokio::time::Instant::now() < deadline);
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(
            !sleeping.is_finished(),
            "sleep stopped before the earlier save answered"
        );
        storage.release.add_permits(1);
        let _ = first.publication.unwrap().outcome().await;
        storage.wait_started().await;
        storage.release.add_permits(1);
        let result = within(sleeping).await.unwrap();
        let super::SleepOutcome::Stopped {
            checkpoint, report, ..
        } = result
        else {
            panic!("later sleep was not committed");
        };
        assert_eq!(checkpoint.sequence, 2);
        assert_eq!(report.continuation.as_ref().unwrap().checkpoint, checkpoint);
    }

    #[tokio::test]
    async fn capacity_wait_obeys_the_third_saves_deadline_and_cancellation() {
        let storage = Arc::new(WaitingStorage::new());
        let session = Arc::new(
            within(
                SessionBuilder::new(Config::default(), None, None)
                    .no_primary()
                    .storage(storage.clone())
                    .start_on_host(),
            )
            .await
            .unwrap(),
        );
        let options = SaveOptions {
            preparation: None,
            ..Default::default()
        };
        let first = session.save(options.clone()).await;
        storage.wait_started().await;
        let second = session.save(options.clone()).await;
        let timed = session.save(SaveOptions {
            preparation: None,
            deadline: Duration::from_millis(50),
            ..Default::default()
        });
        let timed = within(timed).await;
        assert_eq!(
            timed.status,
            crate::harness::CutStatus::Refused,
            "{timed:?}"
        );
        assert!(
            timed
                .blockers
                .iter()
                .any(|why| why.contains("staging capacity"))
        );
        let sleep = session
            .prepare_sleep(SaveOptions {
                preparation: None,
                deadline: Duration::from_millis(50),
                ..Default::default()
            })
            .await;
        let super::SleepPreparation::NotStaged { cut } = sleep else {
            panic!("sleep must honor capacity deadline before staging");
        };
        assert_eq!(cut.status, crate::harness::CutStatus::Refused, "{cut:?}");
        assert!(!session.lifecycle.paused());
        let cancelled = SaveOptions {
            preparation: None,
            ..Default::default()
        };
        let token = cancelled.cancellation.clone();
        let running = {
            let session = Arc::clone(&session);
            tokio::spawn(async move { session.save(cancelled).await })
        };
        tokio::time::sleep(Duration::from_millis(15)).await;
        token.cancel();
        let cancelled = within(running).await.unwrap();
        assert_eq!(cancelled.status, crate::harness::CutStatus::Cancelled);
        assert_eq!(
            session
                .save_sequence
                .load(std::sync::atomic::Ordering::SeqCst),
            2
        );
        storage.release.add_permits(2);
        let mut a = first.publication.unwrap();
        let mut b = second.publication.unwrap();
        let _ = within(a.outcome()).await;
        let _ = within(b.outcome()).await;
        let session = Arc::try_unwrap(session).ok().unwrap();
        within(session.shutdown(DEFAULT_DRAIN)).await;
    }

    #[tokio::test]
    async fn cancelled_sleep_after_staging_keeps_the_session_paused_and_the_package() {
        let storage = Arc::new(WaitingStorage::new());
        let session = within(
            SessionBuilder::new(Config::default(), None, None)
                .no_primary()
                .storage(storage.clone())
                .start_on_host(),
        )
        .await
        .unwrap();
        let options = SaveOptions {
            preparation: None,
            ..Default::default()
        };
        let token = options.cancellation.clone();
        let sleeping = tokio::spawn(async move { session.sleep(options).await });
        storage.wait_started().await;
        token.cancel();
        let result = within(sleeping).await.unwrap();
        let super::SleepOutcome::Paused {
            session,
            publication,
        } = result
        else {
            panic!("cancelling after staging must not close admission");
        };
        assert!(
            matches!(publication, PublicationOutcome::Uncertain { cause, .. }
            if cause.contains("cancelled"))
        );
        assert!(session.session().lifecycle.paused());
        let checkpoint = session.cut().checkpoint.as_ref().unwrap();
        assert!(
            storage
                .read(&format!("{}-{}", checkpoint.session, checkpoint.sequence))
                .await
                .unwrap()
                .is_some()
        );
        storage.release.add_permits(1);
        let (session, failures) = (*session).continue_session().await;
        assert!(failures.is_empty());
        within(session.shutdown(DEFAULT_DRAIN)).await;
    }

    #[tokio::test]
    async fn a_second_save_stages_during_publication_but_a_third_waits_for_capacity() {
        let storage = Arc::new(WaitingStorage::new());
        let session = Arc::new(
            within(
                SessionBuilder::new(Config::default(), None, None)
                    .no_primary()
                    .storage(storage.clone())
                    .start_on_host(),
            )
            .await
            .unwrap(),
        );
        let options = SaveOptions {
            preparation: None,
            ..SaveOptions::default()
        };
        let first = session.save(options.clone()).await;
        storage.wait_started().await;
        let (second, other) =
            tokio::join!(session.save(options.clone()), session.save(options.clone()));
        assert_eq!(second.checkpoint, other.checkpoint);
        assert_ne!(first.checkpoint, second.checkpoint);
        let more = Arc::clone(&session);
        let third = tokio::spawn(async move { more.save(options).await });
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert_eq!(
            session
                .save_sequence
                .load(std::sync::atomic::Ordering::SeqCst),
            2
        );
        storage.release.add_permits(1);
        assert!(matches!(
            first.publication.unwrap().outcome().await,
            PublicationOutcome::Committed { .. }
        ));
        let third = within(third).await.unwrap();
        assert_eq!(third.checkpoint.as_ref().unwrap().sequence, 3);
        storage.release.add_permits(2);
        let mut second_pub = second.publication.unwrap();
        let mut third_pub = third.publication.unwrap();
        let _ = within(second_pub.outcome()).await;
        let _ = within(third_pub.outcome()).await;
        let session = Arc::try_unwrap(session).ok().unwrap();
        within(session.shutdown(DEFAULT_DRAIN)).await;
    }

    #[tokio::test]
    async fn definite_failure_keeps_the_staged_package_and_lost_ack_is_resolvable() {
        for lose_ack in [false, true] {
            let storage = Arc::new(FaultStorage {
                inner: crate::harness::cut::MemoryStorage::default(),
                lose_ack,
                fixed: std::sync::atomic::AtomicBool::new(false),
            });
            let session = within(
                SessionBuilder::new(Config::default(), None, None)
                    .no_primary()
                    .storage(storage.clone())
                    .start_on_host(),
            )
            .await
            .unwrap();
            let cut = within(session.save(SaveOptions {
                preparation: None,
                ..SaveOptions::default()
            }))
            .await;
            let checkpoint = cut.checkpoint.unwrap();
            let mut publication = cut.publication.unwrap();
            if lose_ack {
                assert!(matches!(
                    publication.outcome().await,
                    PublicationOutcome::Uncertain { .. }
                ));
                assert!(session.acknowledged_checkpoint(&checkpoint).await.unwrap());
            } else {
                assert!(matches!(publication.outcome().await,
                    PublicationOutcome::Failed { cause, .. } if cause.contains("refused")));
                assert!(!session.acknowledged_checkpoint(&checkpoint).await.unwrap());
                assert!(session.last_save.lock().unwrap().is_none());
            }
            assert!(
                storage
                    .read(&format!("{}-{}", checkpoint.session, checkpoint.sequence))
                    .await
                    .unwrap()
                    .is_some()
            );
            within(session.shutdown(DEFAULT_DRAIN)).await;
        }
    }

    #[tokio::test]
    async fn cancelled_sleep_reopens_without_claiming_a_rollback() {
        let storage = Arc::new(crate::harness::cut::MemoryStorage::default());
        let session = within(
            SessionBuilder::new(Config::default(), None, None)
                .no_primary()
                .storage(storage)
                .start_on_host(),
        )
        .await
        .unwrap();
        let options = SaveOptions {
            preparation: None,
            ..SaveOptions::default()
        };
        options.cancellation.cancel();
        let result = within(session.sleep(options)).await;
        let super::SleepOutcome::NotStaged { session, cut } = result else {
            panic!("cancelled sleep must return its session");
        };
        assert_eq!(cut.status, CutStatus::Cancelled, "{cut:?}");
        assert!(
            cut.effects.is_some(),
            "cancellation must explain observed effects"
        );
        assert!(!session.lifecycle.paused());
        within((*session).shutdown(DEFAULT_DRAIN)).await;
    }

    #[tokio::test]
    async fn sleep_only_stops_after_acknowledged_publication() {
        let storage = Arc::new(crate::harness::cut::MemoryStorage::default());
        let session = within(
            SessionBuilder::new(Config::default(), None, None)
                .no_primary()
                .storage(storage)
                .start_on_host(),
        )
        .await
        .unwrap();
        let result = within(session.sleep(SaveOptions {
            preparation: None,
            ..SaveOptions::default()
        }))
        .await;
        let super::SleepOutcome::Stopped {
            checkpoint,
            publication,
            report,
        } = result
        else {
            panic!("sleep did not stop after an acknowledged save");
        };
        assert!(matches!(publication, PublicationOutcome::Committed { .. }));
        assert!(matches!(report.stopped, crate::harness::Stopped::Proven));
        assert_eq!(report.continuation.unwrap().checkpoint, checkpoint);
    }

    #[tokio::test]
    async fn forcing_a_stop_after_failed_sleep_names_the_older_save() {
        let storage = Arc::new(FaultStorage {
            inner: crate::harness::cut::MemoryStorage::default(),
            lose_ack: false,
            fixed: std::sync::atomic::AtomicBool::new(true),
        });
        let session = within(
            SessionBuilder::new(Config::default(), None, None)
                .no_primary()
                .storage(storage.clone())
                .start_on_host(),
        )
        .await
        .unwrap();
        let options = SaveOptions {
            preparation: None,
            ..SaveOptions::default()
        };
        let first = session.save(options.clone()).await;
        let previous = first.checkpoint.unwrap();
        let mut publication = first.publication.unwrap();
        assert!(matches!(
            publication.outcome().await,
            PublicationOutcome::Committed { .. }
        ));
        storage
            .fixed
            .store(false, std::sync::atomic::Ordering::SeqCst);
        let failed = within(session.sleep(options)).await;
        let super::SleepOutcome::Paused {
            session,
            publication,
        } = failed
        else {
            panic!("sleep must wait for publication before stopping");
        };
        assert!(matches!(publication, PublicationOutcome::Failed { .. }));
        let report = within((*session).stop(DEFAULT_DRAIN)).await;
        assert_eq!(report.continuation.as_ref().unwrap().checkpoint, previous);
        assert!(
            report
                .continuation
                .as_ref()
                .unwrap()
                .open_work
                .iter()
                .any(|work| work.contains("sleep publication unacknowledged"))
        );
        assert!(matches!(report.stopped, crate::harness::Stopped::Proven));
    }

    #[tokio::test]
    async fn failed_sleep_keeps_the_pause_until_the_owner_continues() {
        let storage = Arc::new(FaultStorage {
            inner: crate::harness::cut::MemoryStorage::default(),
            lose_ack: false,
            fixed: std::sync::atomic::AtomicBool::new(false),
        });
        let session = within(
            SessionBuilder::new(Config::default(), None, None)
                .no_primary()
                .storage(storage.clone())
                .start_on_host(),
        )
        .await
        .unwrap();
        let result = within(session.sleep(SaveOptions {
            preparation: None,
            ..SaveOptions::default()
        }))
        .await;
        let super::SleepOutcome::Paused {
            session,
            publication,
        } = result
        else {
            panic!("a failed publication must leave a paused session");
        };
        assert!(matches!(publication, PublicationOutcome::Failed { .. }));
        assert!(session.session().lifecycle.paused());
        storage
            .fixed
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let (session, failures) = (*session).continue_session().await;
        assert!(failures.is_empty(), "{failures:?}");
        assert!(!session.lifecycle.paused());
        let second = session
            .save(SaveOptions {
                preparation: None,
                ..SaveOptions::default()
            })
            .await;
        let mut publication = second.publication.unwrap();
        assert!(matches!(
            publication.outcome().await,
            PublicationOutcome::Committed { .. }
        ));
        within(session.shutdown(DEFAULT_DRAIN)).await;
    }

    /// A save retried after a failed sleep releases the sleep's holds within its own
    /// signals and deadline. Cancelled before the release began, or out of time while a thaw
    /// runs, it answers at once and the session stays paused with the holds kept; a later
    /// retry finishes the release and saves.
    #[tokio::test]
    async fn a_retry_after_a_failed_sleep_bounds_the_release_of_its_holds() {
        use crate::harness::execution_hold::{Controlled, ExecutionHold};
        let storage = Arc::new(FaultStorage {
            inner: crate::harness::cut::MemoryStorage::default(),
            lose_ack: false,
            fixed: std::sync::atomic::AtomicBool::new(false),
        });
        let session = within(
            SessionBuilder::new(Config::default(), None, None)
                .no_primary()
                .storage(storage.clone())
                .start_on_host(),
        )
        .await
        .unwrap();
        let options = SaveOptions {
            preparation: None,
            ..SaveOptions::default()
        };
        let super::SleepPreparation::Paused { .. } =
            within(session.prepare_sleep(options.clone())).await
        else {
            panic!("a failed publication must leave the sleep paused");
        };
        // The sleep's holds gain an execution hold whose thaw waits for the test.
        let control = Arc::new(Controlled::default());
        control.pause.notify_one();
        {
            let mut guard = session.sleep_guard.lock().await;
            let holds = guard.as_mut().expect("the failed sleep kept its holds");
            within(ExecutionHold::controlled(control.clone(), |hold| {
                holds.execution = Some(hold)
            }))
            .await
            .unwrap();
        }
        let cancelled = SaveOptions {
            preparation: None,
            ..SaveOptions::default()
        };
        cancelled.cancellation.cancel();
        let outcome = within(session.save(cancelled)).await;
        assert_eq!(outcome.status, CutStatus::Cancelled, "{outcome:?}");
        assert!(session.lifecycle.paused(), "a cancelled retry reopened");
        let outcome = within(session.save(SaveOptions {
            preparation: None,
            deadline: Duration::from_millis(50),
            ..SaveOptions::default()
        }))
        .await;
        assert_eq!(outcome.status, CutStatus::Refused, "{outcome:?}");
        within(control.thawing.notified()).await;
        assert!(session.lifecycle.paused(), "a timed-out retry reopened");
        assert!(
            session.sleep_guard.lock().await.is_some(),
            "an interrupted retry dropped the sleep's holds"
        );
        control.thaw.notify_one();
        storage
            .fixed
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let saved = within(session.save(options)).await;
        assert!(saved.staged, "{saved:?}");
        assert!(matches!(
            within(saved.publication.unwrap().outcome()).await,
            PublicationOutcome::Committed { .. }
        ));
        within(session.shutdown(DEFAULT_DRAIN)).await;
    }

    /// The close's closers run before its signal wakes anything, so a publication only the
    /// close settles -- a sleep waiting for its answer -- is still unsettled when the session
    /// records what was publishing at the close.
    #[tokio::test]
    async fn closers_record_the_close_before_its_signal_wakes_anything() {
        let session = within(
            SessionBuilder::new(Config::default(), None, None)
                .no_primary()
                .start_on_host(),
        )
        .await
        .unwrap();
        let signal = session.lifecycle.closing();
        let seen = Arc::new(std::sync::Mutex::new(None));
        let record = Arc::clone(&seen);
        session.lifecycle.on_close(Arc::new(move |_| {
            *record.lock().unwrap() = Some(signal.is_cancelled());
        }));
        session.close_admission();
        assert_eq!(
            *seen.lock().unwrap(),
            Some(false),
            "the close signal fired before the closers ran"
        );
        assert!(session.lifecycle.closing().is_cancelled());
        within(session.shutdown(DEFAULT_DRAIN)).await;
    }

    /// A save left publishing with no answer, staged and unanswered through the close.
    async fn unanswered_publication() -> (Session, Arc<WaitingStorage>, crate::harness::Checkpoint)
    {
        let storage = Arc::new(WaitingStorage::new());
        let session = within(
            SessionBuilder::new(Config::default(), None, None)
                .no_primary()
                .storage(storage.clone())
                .start_on_host(),
        )
        .await
        .unwrap();
        let saved = session
            .save(SaveOptions {
                preparation: None,
                ..SaveOptions::default()
            })
            .await;
        within(storage.wait_started()).await;
        (session, storage, saved.checkpoint.unwrap())
    }

    /// A `Closer` on another thread wins the close and is still telling its closers -- the
    /// one recording what was publishing is held up -- when shutdown reaches its own close.
    /// Shutdown waits for that record: the unanswered publication is reported uncertain,
    /// and the stop is not clean.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn shutdown_waits_for_a_concurrent_close_to_record_what_was_publishing() {
        let (session, _storage, checkpoint) = unanswered_publication().await;
        let registry = Arc::clone(&session.publication_receivers);
        let (locked, held) = std::sync::mpsc::channel();
        let (release, released) = std::sync::mpsc::channel::<()>();
        let holder = std::thread::spawn(move || {
            let _held = registry.lock().unwrap();
            locked.send(()).unwrap();
            let _ = released.recv();
        });
        held.recv().unwrap();
        let closer = session.closer();
        let closing = tokio::task::spawn_blocking(move || closer.close_admission());
        within(async {
            while session.lifecycle.closed().is_none() {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await;
        let stopping = tokio::spawn(session.shutdown(Duration::from_millis(300)));
        tokio::time::sleep(Duration::from_millis(100)).await;
        release.send(()).unwrap();
        holder.join().unwrap();
        within(closing).await.unwrap();
        let report = within(stopping).await.unwrap();
        assert!(
            matches!(&report.publications[..], [PublicationOutcome::Uncertain { checkpoint: c, .. }]
                if *c == checkpoint),
            "{:?}",
            report.publications
        );
        assert_eq!(
            report.verdict(),
            crate::harness::Verdict::StoppedWithUnknown
        );
    }

    /// A close whose closers are never all told within the drain's time does not hold up
    /// shutdown, and what it reports errs toward uncertainty: every publication not known
    /// committed.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn shutdown_reports_conservatively_when_a_concurrent_close_never_finishes() {
        let (session, _storage, checkpoint) = unanswered_publication().await;
        let (release, released) = std::sync::mpsc::channel::<()>();
        let released = std::sync::Mutex::new(released);
        session.lifecycle.on_close(Arc::new(move |_| {
            let _ = released.lock().unwrap().recv();
        }));
        let closer = session.closer();
        let closing = tokio::task::spawn_blocking(move || closer.close_admission());
        within(async {
            while session.lifecycle.closed().is_none() {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await;
        let report = within(session.shutdown(Duration::from_millis(300))).await;
        release.send(()).unwrap();
        within(closing).await.unwrap();
        assert!(
            matches!(&report.publications[..], [PublicationOutcome::Uncertain { checkpoint: c, .. }]
                if *c == checkpoint),
            "{:?}",
            report.publications
        );
    }

    #[tokio::test]
    async fn concurrent_saves_coalesce_the_staging_and_share_publication() {
        let storage = Arc::new(crate::harness::cut::MemoryStorage::default());
        let session = within(
            SessionBuilder::new(Config::default(), None, None)
                .no_primary()
                .storage(storage)
                .start_on_host(),
        )
        .await
        .unwrap();
        let options = SaveOptions {
            preparation: None,
            ..SaveOptions::default()
        };
        let (first, second, third) = tokio::join!(
            session.save(options.clone()),
            session.save(options.clone()),
            session.save(options)
        );
        assert_eq!(first.status, CutStatus::Staged, "{first:?}");
        assert_eq!(first.checkpoint, second.checkpoint);
        assert_eq!(second.checkpoint, third.checkpoint);
        let mut publication = third.publication.unwrap();
        assert!(matches!(
            publication.outcome().await,
            PublicationOutcome::Committed { .. }
        ));
        within(session.shutdown(DEFAULT_DRAIN)).await;
    }

    #[tokio::test]
    async fn the_shutdown_report_and_event_name_the_last_acknowledged_checkpoint() {
        let storage = Arc::new(crate::harness::cut::MemoryStorage::default());
        let mut builder = SessionBuilder::new(Config::default(), None, None)
            .no_primary()
            .storage(storage);
        let mut events = builder.subscribe();
        let session = within(builder.start_on_host()).await.unwrap();
        let cut = within(session.save(SaveOptions {
            preparation: None,
            ..SaveOptions::default()
        }))
        .await;
        let checkpoint = cut.checkpoint.unwrap();
        let mut publication = cut.publication.unwrap();
        assert!(matches!(
            publication.outcome().await,
            PublicationOutcome::Committed { .. }
        ));
        let report = within(session.shutdown(DEFAULT_DRAIN)).await;
        let reliance = report.continuation.as_ref().unwrap();
        assert_eq!(reliance.checkpoint, checkpoint);
        assert_eq!(reliance.turns_since, 0);
        assert!(reliance.changed_paths.is_empty());
        let mut reported = None;
        let mut acknowledged = false;
        while let Ok(event) = events.try_recv() {
            if let crate::harness::event::Received::Event(event) = event {
                match &event.payload {
                    Payload::SessionReport { continuation, .. } => reported = continuation.clone(),
                    Payload::ContinuationPublished {
                        checkpoint: identity,
                        acknowledged: true,
                    } if identity == &checkpoint => acknowledged = true,
                    _ => {}
                }
            }
        }
        assert!(
            acknowledged,
            "publication event must name the acknowledged checkpoint"
        );
        assert_eq!(reported.as_deref(), report.continuation.as_ref());
    }

    #[tokio::test]
    async fn a_staged_cut_is_not_a_committed_save_until_the_adapter_acknowledges() {
        let storage = Arc::new(crate::harness::cut::MemoryStorage::default());
        let session = within(
            SessionBuilder::new(Config::default(), None, None)
                .no_primary()
                .storage(storage)
                .start_on_host(),
        )
        .await
        .unwrap();
        let cut = within(session.save(SaveOptions {
            preparation: None,
            ..SaveOptions::default()
        }))
        .await;
        assert_eq!(cut.status, CutStatus::Staged, "{cut:?}");
        let checkpoint = cut.checkpoint.unwrap();
        let mut publication = cut.publication.expect("publication starts after staging");
        assert!(matches!(
            publication.outcome().await,
            PublicationOutcome::Committed { .. }
        ));
        assert!(session.acknowledged_checkpoint(&checkpoint).await.unwrap());
        assert_eq!(
            session.last_save.lock().unwrap().as_ref().unwrap()["checkpoint"]["digest"],
            checkpoint.digest
        );
        within(session.shutdown(DEFAULT_DRAIN)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::changed_entries;
    use crate::harness::continuation::Selections;
    use crate::harness::{DesignatedPath, Designation};

    #[test]
    fn barrier_detects_empty_file_directory_swaps_with_identical_digests() {
        let workspace = tempfile::tempdir().unwrap();
        let path = workspace.path().join("selected");
        std::fs::write(&path, b"").unwrap();
        let selections = Selections::new(vec![(workspace.path().into(), workspace.path().into())]);
        let designation = Designation {
            paths: vec![DesignatedPath {
                path: path.clone(),
                host_path: path.clone(),
                agent: "primary".into(),
            }],
            ..Default::default()
        };
        let file = crate::harness::cut::capture(&selections, &designation, 0).unwrap();
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();
        let directory = crate::harness::cut::capture(&selections, &designation, 0).unwrap();
        assert_eq!(file.entries[0].digest, directory.entries[0].digest);
        assert_eq!(file.entries[0].size, directory.entries[0].size);
        assert_ne!(file.entries[0].directory, directory.entries[0].directory);
        let blocker = vec![format!("uncontrolled writer at {}", path.display())];
        assert_eq!(changed_entries(&file.entries, &directory.entries), blocker);
        assert_eq!(changed_entries(&directory.entries, &file.entries), blocker);
        assert!(changed_entries(&file.entries, &file.entries).is_empty());
        assert!(changed_entries(&directory.entries, &directory.entries).is_empty());
    }
}

#[cfg(test)]
mod writer_inventory_tests {
    use crate::harness::SessionBuilder;
    use crate::python::testing::within;

    #[tokio::test]
    async fn writer_ancestry_survives_the_last_agents_kernel_ending() {
        let session = within(
            SessionBuilder::new(crate::config::Config::default(), None, None)
                .no_primary()
                .start_on_host(),
        )
        .await
        .unwrap();
        let worker = session.interpreter().for_agent("retired");
        within(worker.open("retired")).await.unwrap();
        let mut execution = worker.submit("import subprocess\np = subprocess.Popen(['true'], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)\np.wait()").unwrap();
        assert!(matches!(
            within(execution.outcome()).await,
            crate::python::host::Outcome::Ok(_)
        ));
        assert!(within(worker.end("retired", std::time::Duration::from_secs(2))).await);
        assert!(session.roster().agents.is_empty());
        let inventory = within(session.interpreter().writers()).await.unwrap();
        assert!(
            inventory
                .writers
                .iter()
                .any(|writer| writer.contains("retired")
                    && writer.contains("descendant absence unproven")),
            "{inventory:?}"
        );
        within(session.shutdown(crate::harness::DEFAULT_DRAIN)).await;
    }
}

#[cfg(test)]
mod capture_resource_tests {
    use super::*;

    #[tokio::test]
    async fn cancelled_mount_capture_validation_releases_serialization_for_the_next_cut() {
        use crate::harness::{MountCaptureRequest, SnapshotEntry};
        use std::sync::atomic::{AtomicBool, Ordering};
        let mutex = Arc::new(tokio::sync::Mutex::new(()));
        let serial = Arc::new(Arc::clone(&mutex).lock_owned().await);
        let started = Arc::new(tokio::sync::Notify::new());
        let ready = started.clone();
        let observed = Arc::new(AtomicBool::new(false));
        let checked = observed.clone();
        let task = tokio::spawn(capture_worker(serial, move |cancelled| {
            let request = MountCaptureRequest {
                mount: "/mnt".into(),
                host: "/host".into(),
                paths: vec!["/mnt/file".into()],
                max_bytes: 4 << 20,
                deadline: std::time::Instant::now() + Duration::from_secs(10),
            };
            let snapshot = std::collections::BTreeMap::from([(
                PathBuf::from("/mnt/file"),
                SnapshotEntry::File(vec![255; 4 << 20]),
            )]);
            let checks = std::cell::Cell::new(0);
            let result =
                crate::harness::mount_capture::validate_snapshot(&request, snapshot, &|| {
                    checks.set(checks.get() + 1);
                    if checks.get() == 16 {
                        // Pause at a hash checkpoint so the caller can abandon this worker.
                        started.notify_one();
                        while !cancelled.load(Ordering::Acquire)
                            && std::time::Instant::now() < request.deadline
                        {
                            std::thread::sleep(Duration::from_millis(1));
                        }
                    }
                    cancelled.load(Ordering::Acquire)
                });
            checked.store(
                result.as_ref().is_err_and(|why| why.contains("cancelled")),
                Ordering::Release,
            );
            result
        }));
        tokio::time::timeout(Duration::from_secs(2), ready.notified())
            .await
            .unwrap();
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        let _next_cut = tokio::time::timeout(Duration::from_secs(2), mutex.lock())
            .await
            .unwrap();
        assert!(observed.load(Ordering::Acquire));
    }

    #[tokio::test]
    async fn abandoned_capture_keeps_serialization_until_the_worker_exits() {
        let mutex = Arc::new(tokio::sync::Mutex::new(()));
        let serial = Arc::new(Arc::clone(&mutex).lock_owned().await);
        let (started, ready) = tokio::sync::oneshot::channel();
        let (release, wait) = std::sync::mpsc::channel();
        let observed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let checked = observed.clone();
        let task = tokio::spawn(capture_worker(serial, move |cancelled| {
            let _ = started.send(());
            wait.recv().unwrap(); // simulate an uninterruptible filesystem operation
            checked.store(
                cancelled.load(std::sync::atomic::Ordering::Acquire),
                std::sync::atomic::Ordering::Release,
            );
            Ok(())
        }));
        tokio::time::timeout(Duration::from_secs(2), ready)
            .await
            .unwrap()
            .unwrap();
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        assert!(
            Arc::clone(&mutex).try_lock_owned().is_err(),
            "a second capture could overlap the abandoned worker"
        );
        release.send(()).unwrap();
        let _serial = tokio::time::timeout(Duration::from_secs(2), mutex.lock())
            .await
            .unwrap();
        assert!(observed.load(std::sync::atomic::Ordering::Acquire));
    }
}

#[cfg(test)]
mod admission_tests {
    use super::*;
    use crate::python::testing::within;

    #[tokio::test]
    async fn an_unannounced_owner_request_refuses_a_history_only_cut() {
        let session = within(
            SessionBuilder::new(Config::default(), None, None)
                .no_primary()
                .storage(Arc::new(crate::harness::cut::MemoryStorage::default()))
                .start_on_host(),
        )
        .await
        .unwrap();
        let process = session.interpreter.process_view().unwrap();
        let mut stopped = process.freeze().unwrap();
        within(stopped.stopped(tokio::time::Instant::now() + Duration::from_secs(1)))
            .await
            .unwrap();
        session.children.owner_line(serde_json::json!({"t": "ask", "agent": "pending-child", "ask": 17, "channel": "work", "body": "1"}));
        assert!(
            session.children.request_positions().is_empty(),
            "the interpreter is still stopped"
        );
        let outcome = within(session.save(crate::harness::SaveOptions {
            preparation: None,
            ..Default::default()
        }))
        .await;
        assert_eq!(
            outcome.status,
            crate::harness::CutStatus::Refused,
            "{outcome:?}"
        );
        assert!(
            outcome
                .blockers
                .iter()
                .any(|why| why.contains("owner request 17")),
            "{outcome:?}"
        );
        stopped.resume().unwrap();
        within(session.shutdown(crate::harness::DEFAULT_DRAIN)).await;
    }
}

#[cfg(test)]
mod late_control_tests {
    use super::*;
    use crate::python::testing::within;
    #[tokio::test]
    async fn late_pause_keeps_admission_held_until_release_and_failure_never_reopens() {
        use crate::harness::execution_hold::{Controlled, ExecutionHold};
        for fail in [false, true] {
            let session = within(
                SessionBuilder::new(Config::default(), None, None)
                    .no_primary()
                    .start_on_host(),
            )
            .await
            .unwrap();
            let lifecycle = session.lifecycle.clone();
            let serial = session.saves.clone();
            let control = Arc::new(Controlled::default());
            control
                .fail_thaw
                .store(fail, std::sync::atomic::Ordering::SeqCst);
            let task = tokio::spawn({
                let lifecycle = lifecycle.clone();
                let serial = serial.clone();
                let control = control.clone();
                async move {
                    let mut holds = SaveHolds {
                        relays: Vec::new(),
                        cuts: Vec::new(),
                        loops: Vec::new(),
                        execution: None,
                        pause: Some(lifecycle.pause().unwrap()),
                        serial: Some(Arc::new(serial.lock_owned().await)),
                    };
                    ExecutionHold::controlled(control, |hold| holds.execution = Some(hold))
                        .await
                        .unwrap();
                    let _ = holds.release().await;
                }
            });
            within(control.entered.notified()).await;
            task.abort();
            assert!(task.await.unwrap_err().is_cancelled());
            tokio::time::sleep(Duration::from_millis(40)).await; // beyond the abandoned operation budget
            assert!(lifecycle.paused(), "a pending pause reopened admission");
            control.pause.notify_one();
            within(control.thawing.notified()).await;
            assert!(lifecycle.paused(), "a pending unpause reopened admission");
            control.thaw.notify_one();
            let _done = within(serial.lock()).await;
            assert_eq!(lifecycle.paused(), fail);
            drop(_done);
            within(session.shutdown(crate::harness::DEFAULT_DRAIN)).await;
        }
    }
}

/// Only the same primary container's proven cgroup hold covers these command writers.
fn account_primary_commands(
    pending: Vec<(String, String)>,
    primary_frozen: bool,
    quiesced: &mut Vec<String>,
    uncontrolled: &mut Vec<String>,
) {
    for (service, why) in pending {
        if primary_frozen {
            quiesced.push(format!(
                "MCP service {service}: primary container cgroup frozen"
            ));
        } else {
            uncontrolled.push(why);
        }
    }
}

fn primary_hold_error(why: String, pending: &[(String, String)]) -> Vec<String> {
    std::iter::once(why)
        .chain(pending.iter().map(|(_, why)| why.clone()))
        .collect()
}

#[cfg(test)]
mod primary_command_accounting_tests {
    #[test]
    fn only_a_proven_primary_container_hold_supersedes_command_uncertainty() {
        for frozen in [false, true] {
            let mut quiesced = vec!["sidecar".to_string()];
            let mut uncontrolled = vec!["unrelated writer".to_string()];
            super::account_primary_commands(
                vec![(
                    "command".into(),
                    "command cannot freeze independently".into(),
                )],
                frozen,
                &mut quiesced,
                &mut uncontrolled,
            );
            assert!(uncontrolled.contains(&"unrelated writer".into()));
            assert_eq!(
                uncontrolled.iter().any(|why| why.contains("independently")),
                !frozen
            );
            assert_eq!(
                quiesced
                    .iter()
                    .any(|why| why.contains("MCP service command")),
                frozen
            );
        }
        assert_eq!(
            super::primary_hold_error(
                "freeze failed".into(),
                &[("command".into(), "MCP command remains unproven".into())]
            ),
            ["freeze failed", "MCP command remains unproven"]
        );
    }
}

#[cfg(test)]
mod hosted_pause_cut_tests {
    use crate::harness::{CutStatus, DEFAULT_DRAIN, SaveOptions, SessionBuilder};
    use crate::python::testing::within;
    use serde_json::json;
    use std::sync::Arc;
    use std::time::Duration;

    #[tokio::test]
    async fn history_only_cut_refuses_pre_pause_unsent_calls_but_defers_new_calls() {
        for pre_pause in [true, false] {
            let session = within(
                SessionBuilder::new(crate::config::Config::default(), None, None)
                    .no_primary()
                    .program(None)
                    .storage(Arc::new(crate::harness::cut::MemoryStorage::default()))
                    .start_on_host(),
            )
            .await
            .unwrap();
            let relay = session.live().unwrap();
            relay.add("notes");
            relay.opened("probe");
            let request = || {
                serde_json::from_value(json!({"binding":"notes", "id":1, "request":77,
                "op":"getattr", "member":"value", "size":1, "data":"eA==", "more":false}))
                .unwrap()
            };
            if pre_pause {
                relay.rpc("probe", request());
            }
            let peer = relay.clone();
            let acknowledgement = tokio::spawn(async move {
                loop {
                    let pause = peer
                        .queued()
                        .0
                        .iter()
                        .find_map(|line| line["pause"].as_u64());
                    if let Some(sequence) = pause {
                        if !pre_pause {
                            peer.rpc("probe", serde_json::from_value(json!({"binding":"notes", "id":1, "request":77,
                            "op":"getattr", "member":"value", "size":1, "data":"eA==", "more":false})).unwrap());
                        }
                        peer.wrote(json!({"t":"event", "kind":"paused", "sequence":sequence}));
                        return;
                    }
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
            });
            let outcome = within(session.save(SaveOptions {
                preparation: None,
                deadline: Duration::from_millis(400),
                barrier: Duration::from_millis(10),
                ..Default::default()
            }))
            .await;
            within(acknowledgement).await.unwrap();
            assert_eq!(
                outcome.status,
                if pre_pause {
                    CutStatus::Refused
                } else {
                    CutStatus::Staged
                },
                "pre_pause={pre_pause}: {outcome:?}"
            );
            assert_eq!(outcome.staged, !pre_pause);
            if pre_pause {
                assert!(
                    outcome
                        .blockers
                        .iter()
                        .any(|why| why.contains("notes.value")),
                    "{outcome:?}"
                );
            }
            assert_eq!(
                relay.forwarded(),
                0,
                "fixture sends no boundary frame before release is read"
            );
            within(session.shutdown(DEFAULT_DRAIN)).await;
        }
    }

    #[tokio::test]
    async fn history_only_cut_holds_a_call_to_an_object_injected_during_the_pause() {
        let session = within(
            SessionBuilder::new(crate::config::Config::default(), None, None)
                .no_primary()
                .program(None)
                .storage(Arc::new(crate::harness::cut::MemoryStorage::default()))
                .start_on_host(),
        )
        .await
        .unwrap();
        let relay = session.live().unwrap();
        assert!(relay.bindings().is_empty(), "nothing is injected yet");
        // What the host program is sent, acknowledging each pause and answering each call as its
        // serving module does.
        let mut program = relay.attach_program();
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let (peer, record) = (relay.clone(), Arc::clone(&seen));
        tokio::spawn(async move {
            while let Some(line) = program.recv().await {
                if let Some(sequence) = line["pause"].as_u64() {
                    peer.wrote(json!({"t":"event", "kind":"paused", "sequence":sequence}));
                }
                if line.get("data").is_some() {
                    peer.wrote(json!({"t":"event", "kind":"ended", "agent":line["agent"],
                    "binding":line["binding"], "conn":line["id"], "seq":line["request"],
                    "outcome":"returned"}));
                }
                record.lock().unwrap().push(line);
            }
        });
        // The owner injects its first object after the save chose the relays it pauses, and a
        // loop task calls it at once.
        let late = relay.clone();
        let inject = crate::harness::cut::BeforeExecution(Arc::new(move || {
            late.add("late");
            late.opened("probe");
            late.rpc(
                "probe",
                serde_json::from_value(json!({"binding":"late", "id":1, "request":77,
                "op":"getattr", "member":"value", "size":1, "data":"eA==", "more":false}))
                .unwrap(),
            );
        }));
        let outcome = within(session.save(SaveOptions {
            preparation: None,
            deadline: Duration::from_millis(400),
            barrier: Duration::from_millis(10),
            before_execution: Some(inject),
            ..Default::default()
        }))
        .await;
        assert_eq!(outcome.status, CutStatus::Staged, "{outcome:?}");
        let position = |lines: &[serde_json::Value], key: &str| {
            lines.iter().position(|line| line.get(key).is_some())
        };
        within(async {
            while position(&seen.lock().unwrap(), "data").is_none() {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await;
        let lines = seen.lock().unwrap().clone();
        assert_eq!(
            position(&lines, "pause"),
            Some(0),
            "the empty live relay was paused before the call reached the program: {lines:?}"
        );
        within(async {
            while position(&seen.lock().unwrap(), "release").is_none() {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await;
        let lines = seen.lock().unwrap().clone();
        assert!(
            position(&lines, "data") < position(&lines, "release"),
            "the held call is forwarded on release, behind the pause: {lines:?}"
        );
        within(session.shutdown(DEFAULT_DRAIN)).await;
    }
}
