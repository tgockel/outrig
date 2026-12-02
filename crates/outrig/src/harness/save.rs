//! Save coordination, using the parent session's private handles.

use super::*;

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

    /// Establish a reversible cut, capture only explicitly selected state, and stage it.
    /// This is not publication. One deadline bounds preparation, drain, barrier and storage.
    /// Dropping the future releases its holds; cancellation never rolls back completed work.
    pub async fn save(&self, options: crate::harness::SaveOptions) -> crate::harness::SaveOutcome {
        use crate::harness::cut::{CutStatus, SaveOutcome};
        let end = tokio::time::Instant::now() + options.deadline.min(Duration::from_secs(60));
        let close = self.lifecycle.closing();
        let mut outcome = SaveOutcome {
            status: CutStatus::Refused,
            identity: None,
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
        let operation = async {
            let serial = Arc::new(Arc::clone(&self.saves).lock_owned().await);
            if self.storage.is_none() {
                return Err(vec!["no storage adapter was supplied".into()]);
            }
            if let Some(mut preparation) = options.preparation {
                preparation.kind = crate::harness::PreparationKind::Save;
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
                + Duration::from_millis(50);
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
                if !options.allow_degraded || !self.interpreter.occupied_slots().is_empty() {
                    return Err(uncontrolled);
                }
            }
            let designation = self.selections.snapshot();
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
                        .filter(|brief| !mcp_names.contains(&brief.name))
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
                    if !overlaps {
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
                if let Some(pid) = self.bindings.pid() {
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
                    self.bindings.live_objects().into_iter().map(|name| {
                        format!("live object {name}: owner background writers unproven")
                    }),
                );
            }
            let mut blockers = self.open_cut_work();
            if !blockers.is_empty() {
                return Err(blockers);
            }
            let mut writer_names = self.cut_loop_writers(&designation, &mut holds.loops).await;
            #[cfg(test)]
            if let Some(hook) = &options.before_execution {
                (hook.0)();
            }
            let mut primary_frozen = false;
            if !designation.paths.is_empty() {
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
            if !designation.paths.is_empty() {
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
            self.lifecycle.held();
            let before = self
                .capture_selected(
                    designation.clone(),
                    options.max_bytes,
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
            let captured = self
                .capture_selected(
                    designation.clone(),
                    options.max_bytes,
                    Arc::clone(holds.serial.as_ref().expect("save owns serialization")),
                    end.into_std(),
                )
                .await?;
            uncontrolled.extend(changed_entries(&before, &captured.entries));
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
                blockers = self.open_cut_work_guarded();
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
                let sequence = self
                    .selections
                    .cut_sequence(&designation, self.interpreter.events())
                    .map_err(|why| vec![why])?;
                let limits: std::collections::BTreeMap<_, _> = self
                    .roster()
                    .agents
                    .into_iter()
                    .map(|row| {
                        let limit = self.model_requests(&row.id);
                        (row.id, limit)
                    })
                    .collect();
                // Promotion/demotion and limit mutation take this fence through both their
                // event and their state write. Keep it until the exports have copied the
                // conversation, not merely until their sequence has been chosen.
                let mut histories = std::collections::BTreeMap::new();
                for row in self.roster().agents {
                    let mut history = self
                        .export_history(&row.id)
                        .map_err(|e| vec![e.to_string()])?;
                    history.sequence = Some(sequence);
                    history.continuation.model_requests = limits.get(&row.id).cloned().flatten();
                    histories.insert(row.id, history);
                }
                (sequence, histories)
            };
            let number = self
                .save_sequence
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
                + 1;
            let identity = format!("{}-{number}", self.id);
            let manifest = crate::harness::Manifest {
                version: 1,
                identity: identity.clone(),
                sequence,
                designation: designation.clone(),
                files: captured.entries,
                unsupported: Vec::new(),
                quiesced,
                uncontrolled: uncontrolled.clone(),
                obligations: serde_json::json!({
                    "application": self.application.as_ref().map(|app| serde_json::json!({"digest": app.digest, "label": app.label, "requires": app.requires})),
                    "facilities": self.services.briefs().into_iter().map(|brief| brief.name).collect::<Vec<_>>(),
                    "bindings": self.bindings.briefs().into_iter().map(|brief| brief.name).collect::<Vec<_>>(),
                    "channels": self.channels.names(),
                    "mcp": self.mcp.outcomes().into_iter().map(|(name, _)| name).collect::<Vec<_>>(),
                }),
                dispositions: Vec::new(),
                uncertainty: Vec::new(),
            };
            let package = crate::harness::Package::new(manifest, histories, captured.files);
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
            *self.last_save.lock().unwrap_or_else(|e| e.into_inner()) = Some(serde_json::json!({
                "identity": identity, "sequence": sequence, "degraded": !uncontrolled.is_empty()
            }));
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
            let release_failures = holds.release().await;
            if !release_failures.is_empty() {
                return Err(release_failures);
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
        if outcome.status == CutStatus::Cancelled {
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
                designation: self.selections.snapshot(),
                write_attempts,
                omitted,
                incomplete: true,
            });
        }
        outcome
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
    ) -> Vec<String> {
        if designation.paths.is_empty() {
            return Vec::new();
        }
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
                Err(error) => writers.push(format!("{} writers unknown: {error}", agent)),
            }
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
        writers
    }

    fn open_cut_work(&self) -> Vec<String> {
        let _admission = self.lifecycle.cut_admission();
        self.open_cut_work_guarded()
    }

    fn open_cut_work_guarded(&self) -> Vec<String> {
        let mut blockers: Vec<_> = self
            .children
            .request_positions()
            .into_iter()
            .map(|request| {
                format!(
                    "child {} request {} ({})",
                    request.agent, request.id, request.position
                )
            })
            .collect();
        for row in self.roster().agents {
            if row.id != PRIMARY
                && !matches!(
                    row.state,
                    Some(crate::harness::roster::RosterState::Agent(
                        crate::harness::stop::AgentState::Idle { .. }
                    ))
                )
            {
                blockers.push(format!("child {} is not idle: {:?}", row.id, row.state));
            }
        }
        blockers.extend(self.children.pending_owner_requests());
        blockers.extend(self.channels.cut_blockers());
        blockers
    }

    fn cut_deadline_blockers(&self) -> Vec<String> {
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
struct SaveHolds {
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

    async fn release(&mut self) -> Vec<String> {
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
