//! Explicit recovery selections, not a capture or a promise to restore them.

use std::collections::{BTreeMap, VecDeque};
use std::fs::{File, OpenOptions};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::Advice;
use crate::python::host::Interpreter;

/// The operation for which the agent is preparing selected recovery state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum PreparationKind {
    /// A recovery point; the current interpreter continues running.
    Save,
    /// The interpreter will be replaced in a new session.
    Sleep,
}

/// Preparation only: no files are captured and no interpreter is stopped.
#[derive(Debug, Clone, Copy)]
#[non_exhaustive]
pub struct PrepareOptions {
    /// Whether this prepares a save or a sleep.
    pub kind: PreparationKind,
    /// Ask again for a save. False reuses only an unchanged, successfully reviewed selection.
    /// Defaults to true; ignored for sleep, which always asks.
    pub refresh: bool,
    /// Bound the owner's wait, capped at 60 seconds. A queued or running round runs on.
    pub deadline: Duration,
}

impl Default for PrepareOptions {
    fn default() -> Self {
        Self {
            kind: PreparationKind::Save,
            refresh: true,
            deadline: Duration::from_secs(30),
        }
    }
}

/// One explicitly selected file or directory. No file bytes are held here.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct DesignatedPath {
    /// Normalized absolute path as seen in the container.
    pub path: PathBuf,
    /// Path on the host mount the later cut must read and revalidate.
    pub host_path: PathBuf,
    /// The agent that most recently selected this path.
    pub agent: String,
}

/// A copied value in the serializable subset, not a live object or variable.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct DesignatedDatum {
    /// Session-wide name, not a variable to inject on resume.
    pub name: String,
    /// Descriptive type checked by the interpreter's schema walker.
    pub r#type: String,
    /// The value's JSON form, copied when designated.
    pub value: Value,
    /// The agent that most recently selected this value.
    pub agent: String,
}

/// A datum's identity in diagnostics, without logging its copied value.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct DesignatedDatumSummary {
    /// Session-wide name.
    pub name: String,
    /// Descriptive type checked when it was designated.
    pub r#type: String,
    /// The latest designator.
    pub agent: String,
}

/// The session's standing selection, which ends with the session.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct Designation {
    /// Explicit file/directory selections only; never inferred from workspace or Git status.
    pub paths: Vec<DesignatedPath>,
    /// Monotonic version of the selected entries/data, not of review timestamps.
    #[serde(default)]
    pub revision: u64,
    /// Explicitly copied data.
    pub data: Vec<DesignatedDatum>,
    /// Time of the latest successful mutation or completed model review, in Unix seconds.
    /// `None` means no selection/review has been made; explicitly none has a timestamp.
    pub at: Option<f64>,
    /// Completed review qualifying this selection for reuse, independently of mutation time.
    /// Cleared when entries/data change or a new review starts, until natural completion.
    #[serde(default)]
    pub reviewed_at: Option<f64>,
}

/// A call refused without adding its selections to the standing state.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct DesignationRefusal {
    /// The calling agent.
    pub agent: String,
    /// What the call could not select, and why.
    pub reason: String,
}

/// The result after the preparation rounds have ended, not proof of capture.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct Preparation {
    /// Snapshot at review completion or the reuse decision, identified by its revision.
    /// Later mutations invalidate eligibility; a cut must still match the current revision.
    pub designation: Designation,
    /// Refusals encountered while these rounds were queued or running.
    pub refusals: Vec<DesignationRefusal>,
    /// Additional refused calls whose details exceeded the bounded diagnostic window.
    pub refusals_omitted: u64,
    /// Each agent's reply, or the reason its round failed.
    pub rounds: Vec<Advice>,
    /// False when an owner explicitly reused an unchanged, successfully reviewed selection.
    pub refreshed: bool,
}

#[derive(Default)]
struct State {
    designation: Designation,
    refusals: VecDeque<(u64, DesignationRefusal)>,
    refusal_count: u64,
    review_sequence: u64,
    review: Option<ReviewState>,
    writes: VecDeque<(u64, super::WriteAttempt)>,
    write_count: u64,
}

struct ReviewState {
    id: u64,
    participants: BTreeMap<String, Reviewer>,
}

struct Reviewer {
    after_exec: Option<u64>,
    observed: u64,
    completed: bool,
    pending: Option<(u64, u64, u64)>, // execution, call, returned revision
}

impl State {
    fn pending_observation(
        &mut self,
        agent: &str,
        execution: Option<u64>,
        call: Option<u64>,
        revision: u64,
    ) -> bool {
        let (Some(execution), Some(call)) = (execution, call) else {
            return false;
        };
        let Some(participant) = self
            .review
            .as_mut()
            .and_then(|review| review.participants.get_mut(agent))
        else {
            return false;
        };
        if !participant
            .after_exec
            .is_some_and(|floor| execution > floor)
        {
            return false;
        }
        // One foreground call at a time; replacing an unacknowledged reply bounds interrupted
        // calls without counting a reply the runtime never received as an observation.
        participant.pending = Some((execution, call, revision));
        true
    }

    fn observed(
        &mut self,
        agent: &str,
        execution: Option<u64>,
        call: Option<u64>,
        revision: Option<u64>,
    ) {
        let (Some(execution), Some(call), Some(revision)) = (execution, call, revision) else {
            return;
        };
        let Some(participant) = self
            .review
            .as_mut()
            .and_then(|review| review.participants.get_mut(agent))
        else {
            return;
        };
        if participant
            .after_exec
            .is_some_and(|floor| execution > floor)
            && participant.pending == Some((execution, call, revision))
        {
            participant.observed = revision;
            participant.pending = None;
        }
    }
}

/// One serialized preparation window, including exactly the snapshot its opening summarizes.
pub(crate) struct ReviewWindow {
    state: Arc<Mutex<State>>,
    id: u64,
    pub(crate) initial: Designation,
}

impl ReviewWindow {
    pub(crate) fn round(&self, agent: &str) -> ReviewRound {
        ReviewRound {
            state: Arc::clone(&self.state),
            id: self.id,
            agent: agent.into(),
        }
    }

    pub(crate) fn finish(self, accepted: bool) -> Designation {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if state
            .review
            .as_ref()
            .is_some_and(|review| review.id == self.id)
        {
            let review = state.review.take().unwrap();
            let covered = accepted
                && !review.participants.is_empty()
                && review.participants.values().all(|agent| agent.completed)
                && review
                    .participants
                    .values()
                    .any(|agent| agent.observed == state.designation.revision);
            if covered {
                let at = now();
                state.designation.at = at;
                state.designation.reviewed_at = at;
            }
        }
        state.designation.clone()
    }
}

#[derive(Clone)]
pub(crate) struct ReviewRound {
    state: Arc<Mutex<State>>,
    id: u64,
    agent: String,
}

impl ReviewRound {
    /// Called under the agent's conversation gate, before this round can submit code. Older
    /// executions/background tasks cannot count as observations in this preparation.
    pub(crate) fn start(self, after_exec: u64) -> ReviewGuard {
        if let Some(participant) = self
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .review
            .as_mut()
            .filter(|review| review.id == self.id)
            .and_then(|review| review.participants.get_mut(&self.agent))
        {
            participant.after_exec = Some(after_exec);
        }
        ReviewGuard {
            round: self,
            finished: false,
        }
    }
}

pub(crate) struct ReviewGuard {
    round: ReviewRound,
    finished: bool,
}

impl ReviewGuard {
    pub(crate) fn finish(mut self, completed: bool) {
        self.close(completed);
        self.finished = true;
    }

    fn close(&self, completed: bool) {
        if let Some(participant) = self
            .round
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .review
            .as_mut()
            .filter(|review| review.id == self.round.id)
            .and_then(|review| review.participants.get_mut(&self.round.agent))
        {
            participant.after_exec = None;
            participant.pending = None;
            participant.completed = completed;
        }
    }
}

impl Drop for ReviewGuard {
    fn drop(&mut self) {
        if !self.finished {
            self.close(false);
        }
    }
}

// Host-enforced bounds apply even to calls made outside preparation and to direct protocol
// requests. Sequence numbers, not vector indexes, keep overflow honest for an active window.
const REFUSALS_MAX: usize = 64;
const REFUSAL_REASON_MAX: usize = 1024;

pub(crate) struct Refusals {
    pub(crate) entries: Vec<DesignationRefusal>,
    pub(crate) omitted: u64,
}

/// Host-authoritative state shared by every kernel. Only the declared user mounts are mapped.
#[derive(Clone)]
pub(crate) struct Selections {
    state: Arc<Mutex<State>>,
    mounts: Arc<Vec<MountedSource>>,
    pub(crate) preparation: Arc<tokio::sync::Mutex<()>>,
}

/// Pin the chosen source before container launch. Holding an O_PATH descriptor prevents inode
/// reuse even if the source is renamed. A later lookup must still name that exact object.
struct MountedSource {
    container: PathBuf,
    host: PathBuf,
    pinned: Result<File, String>,
}

impl MountedSource {
    fn new(container: PathBuf, host: PathBuf) -> Self {
        let pinned = OpenOptions::new()
            .read(true)
            .custom_flags(nix::libc::O_PATH | nix::libc::O_CLOEXEC)
            .open(&host)
            .map_err(|error| error.to_string());
        Self {
            container: crate::config::fold_container_path(&container),
            host,
            pinned,
        }
    }

    fn verify(&self) -> Result<(), String> {
        let changed = |why| {
            format!(
                "mounted source {} no longer has its launch identity: {why}",
                self.host.display()
            )
        };
        let pinned = self.pinned.as_ref().map_err(|why| changed(why.clone()))?;
        let before = pinned
            .metadata()
            .map_err(|error| changed(error.to_string()))?;
        let current = std::fs::metadata(&self.host).map_err(|error| changed(error.to_string()))?;
        if (before.dev(), before.ino()) != (current.dev(), current.ino()) {
            return Err(changed(
                "source directory was replaced or its symlink retargeted".into(),
            ));
        }
        Ok(())
    }

    fn verify_container(&self, identities: &Value) -> Result<(), String> {
        let expected = self
            .pinned
            .as_ref()
            .map_err(|why| why.clone())?
            .metadata()
            .map_err(|error| error.to_string())?;
        let observed = self
            .container
            .to_str()
            .and_then(|path| identities.get(path))
            .ok_or_else(|| {
                format!(
                    "{} has no container mount identity",
                    self.container.display()
                )
            })?;
        if observed["device"].as_u64() != Some(expected.dev())
            || observed["inode"].as_u64() != Some(expected.ino())
        {
            return Err(format!(
                "container mount {} does not match its launch identity",
                self.container.display()
            ));
        }
        Ok(())
    }
}

impl Selections {
    pub(crate) fn new(mounts: Vec<(PathBuf, PathBuf)>) -> Self {
        let mut mounts: Vec<_> = mounts
            .into_iter()
            .map(|(container, host)| MountedSource::new(container, host))
            .collect();
        // A mount nested inside another overrides it, just as it does in the container.
        mounts.sort_by_key(|mount| std::cmp::Reverse(mount.container.components().count()));
        Self {
            state: Arc::default(),
            mounts: Arc::new(mounts),
            preparation: Arc::default(),
        }
    }

    /// Carry forward the explicit selection, remapping only through this session's mounts.
    /// Omitted paths are not selected again; the new model must review the changed world.
    pub(crate) fn restore_designation(&self, saved: &Designation) {
        let mut restored = saved.clone();
        restored.reviewed_at = None;
        restored.paths = saved
            .paths
            .iter()
            .filter_map(|path| {
                let mount = self
                    .mounts
                    .iter()
                    .find(|mount| path.path.starts_with(&mount.container))?;
                let relative = path.path.strip_prefix(&mount.container).ok()?;
                Some(DesignatedPath {
                    path: path.path.clone(),
                    host_path: mount.host.join(relative),
                    agent: path.agent.clone(),
                })
            })
            .collect();
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .designation = restored;
    }

    /// Choose the stream cut while the exact selected revision is held against mutation.
    pub(crate) fn cut_sequence(
        &self,
        expected: &Designation,
        events: &crate::events::Events,
    ) -> Result<u64, String> {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if &state.designation != expected {
            return Err("designation changed during the cut".into());
        }
        Ok(events.tally().last)
    }

    pub(crate) fn snapshot(&self) -> Designation {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .designation
            .clone()
    }

    pub(crate) fn begin_review(&self, agents: &[String]) -> ReviewWindow {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.designation.reviewed_at = None;
        state.review_sequence = state
            .review_sequence
            .checked_add(1)
            .expect("preparation sequence exhausted");
        let id = state.review_sequence;
        let revision = state.designation.revision;
        state.review = Some(ReviewState {
            id,
            participants: agents
                .iter()
                .map(|agent| {
                    (
                        agent.clone(),
                        Reviewer {
                            after_exec: None,
                            observed: revision,
                            completed: false,
                            pending: None,
                        },
                    )
                })
                .collect(),
        });
        ReviewWindow {
            state: Arc::clone(&self.state),
            id,
            initial: state.designation.clone(),
        }
    }

    pub(crate) fn effect_sequence(&self) -> u64 {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .write_count
    }

    pub(crate) fn write_attempts(&self, after: u64) -> (Vec<super::WriteAttempt>, u64) {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let entries: Vec<_> = state
            .writes
            .iter()
            .filter(|(sequence, _)| *sequence > after)
            .map(|(_, attempt)| attempt.clone())
            .collect();
        let omitted = state
            .write_count
            .saturating_sub(after)
            .saturating_sub(entries.len() as u64);
        (entries, omitted)
    }

    pub(crate) fn begin_refusals(&self) -> u64 {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        // Preparations serialize, so no active window needs details from an earlier review.
        state.refusals.clear();
        state.refusal_count
    }

    pub(crate) fn finish_refusals(&self, start: u64) -> Refusals {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let entries: Vec<_> = state
            .refusals
            .iter()
            .filter(|(sequence, _)| *sequence > start)
            .map(|(_, entry)| entry.clone())
            .collect();
        let omitted = state
            .refusal_count
            .saturating_sub(start)
            .saturating_sub(entries.len() as u64);
        state.refusals.clear();
        Refusals { entries, omitted }
    }

    pub(crate) fn serve(&self, interpreter: &Interpreter) {
        // Dead interpreter/root handles must not keep source descriptors or selection state
        // alive after the session (and any preparation already running) releases them.
        let state = Arc::downgrade(&self.state);
        let mounts = Arc::downgrade(&self.mounts);
        let preparation = Arc::downgrade(&self.preparation);
        interpreter.attach_continuation(Arc::new(move |line| {
            match (state.upgrade(), mounts.upgrade(), preparation.upgrade()) {
                (Some(state), Some(mounts), Some(preparation)) => Self { state, mounts, preparation }.answer(line),
                _ => json!({"t": "continuation", "id": line["id"], "error": {"message": "the selection's session has ended"}}),
            }
        }));
        // Already sorted longest-prefix first, matching the host's mount lookup.
        interpreter.tell(
            json!({"t": "continuation.mounts", "paths": self.mounts.iter()
            .filter_map(|mount| mount.container.to_str()).collect::<Vec<_>>()}),
        );
    }

    pub(crate) fn answer(&self, line: Value) -> Value {
        let agent = line["agent"].as_str().unwrap_or_default();
        if line["operation"] == "write_attempt" && line.get("id").is_none() {
            if let (Some(path), Some(operation)) = (line["path"].as_str(), line["audit"].as_str()) {
                let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
                state.write_count = state.write_count.saturating_add(1);
                let sequence = state.write_count;
                if state.writes.len() >= 1024 {
                    state.writes.pop_front();
                }
                state.writes.push_back((
                    sequence,
                    super::WriteAttempt {
                        agent: agent.into(),
                        path: path.chars().take(1024).collect(),
                        operation: operation.chars().take(64).collect(),
                    },
                ));
            }
            return Value::Null;
        }
        if line["operation"] == "observed" && line.get("id").is_none() {
            self.state
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .observed(
                    agent,
                    line["review_exec"].as_u64(),
                    line["call"].as_u64(),
                    line["revision"].as_u64(),
                );
            return Value::Null;
        }
        let result = line["payload"]
            .as_str()
            .ok_or_else(|| "continuation payload must be JSON text".to_string())
            .and_then(|text| {
                serde_json::from_str::<Value>(text)
                    .map_err(|error| format!("invalid continuation payload: {error}"))
            })
            .and_then(|mut fields| {
                if !fields.is_object() {
                    return Err("continuation payload must be an object".into());
                }
                fields["operation"] = line["operation"].clone();
                self.apply(agent, &fields)
            });
        let mut answer = json!({"t": "continuation", "id": line["id"]});
        match result {
            Ok(value) => {
                if let Some(revision) = value["revision"].as_u64()
                    && self
                        .state
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .pending_observation(
                            agent,
                            line["review_exec"].as_u64(),
                            line["id"].as_u64(),
                            revision,
                        )
                {
                    answer["review_observation"] = json!(true);
                }
                answer["value"] = value;
            }
            Err(reason) => {
                let reason = bounded_reason(&reason);
                let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
                state.refusal_count = state.refusal_count.saturating_add(1);
                let sequence = state.refusal_count;
                if state.refusals.len() == REFUSALS_MAX {
                    state.refusals.pop_front();
                }
                state.refusals.push_back((
                    sequence,
                    DesignationRefusal {
                        agent: agent.into(),
                        reason: reason.clone(),
                    },
                ));
                answer["error"] = json!({"message": reason});
            }
        }
        answer
    }

    fn apply(&self, agent: &str, line: &Value) -> Result<Value, String> {
        match line["operation"].as_str() {
            Some("refused") => {
                return Err(line["reason"]
                    .as_str()
                    .unwrap_or("invalid designation")
                    .into());
            }
            Some("designated") => {
                return Ok(json!(self.snapshot()));
            }
            Some("designate" | "withdraw") => (),
            _ => return Err("unknown continuation operation".into()),
        }
        let paths: Vec<PathBuf> = serde_json::from_value(line["paths"].clone())
            .map_err(|e| format!("paths must name absolute container paths: {e}"))?;
        let withdrawing = line["operation"] == "withdraw";
        let mut selected = Vec::new();
        for path in &paths {
            // Withdrawal must work after a selected file has been removed.
            // The requested spelling must be under a mount too: an unmounted symlink
            // pointing into a mount does not make the requested path eligible.
            let requested_host = self.host_path(path, !withdrawing)?;
            let target = if withdrawing {
                path.as_path()
            } else {
                line["resolved"]
                    .get(path.to_string_lossy().as_ref())
                    .and_then(Value::as_str)
                    .map(Path::new)
                    .unwrap_or(path)
            };
            let host = if target == path {
                requested_host
            } else {
                self.host_path(target, true)?
            };
            if !withdrawing {
                let requested_mount = self
                    .mounts
                    .iter()
                    .find(|mount| path.starts_with(&mount.container))
                    .unwrap();
                let target_mount = self
                    .mounts
                    .iter()
                    .find(|mount| target.starts_with(&mount.container))
                    .unwrap();
                requested_mount.verify_container(&line["identities"])?;
                target_mount.verify_container(&line["identities"])?;
                let metadata = std::fs::metadata(&host).map_err(|e| {
                    format!(
                        "{} is not a readable file or directory: {e}",
                        path.display()
                    )
                })?;
                if !metadata.is_file() && !metadata.is_dir() {
                    return Err(format!(
                        "{} is neither a regular file nor a directory",
                        path.display()
                    ));
                }
                let identity = line["identities"]
                    .get(path.to_string_lossy().as_ref())
                    .ok_or_else(|| format!("{} has no container file identity", path.display()))?;
                if identity["device"].as_u64() != Some(metadata.dev())
                    || identity["inode"].as_u64() != Some(metadata.ino())
                {
                    return Err(format!(
                        "{} does not match the container's file identity",
                        path.display()
                    ));
                }
                let resolved = std::fs::canonicalize(&host).map_err(|e| e.to_string())?;
                let mount = self
                    .mounts
                    .iter()
                    .find(|mount| target.starts_with(&mount.container))
                    .unwrap();
                let root = std::fs::canonicalize(&mount.host).map_err(|e| e.to_string())?;
                if !resolved.starts_with(root) {
                    return Err(format!(
                        "{} resolves outside its mounted directory",
                        path.display()
                    ));
                }
                mount.verify()?;
                if target != path {
                    self.host_path(path, true)?;
                }
            }
            selected.push(DesignatedPath {
                path: path.clone(),
                host_path: host,
                agent: agent.into(),
            });
        }
        // Validate the complete call before changing anything, including data.
        let mut data: Vec<DesignatedDatum> = if withdrawing {
            Vec::new()
        } else {
            serde_json::from_value(line["data"].clone())
                .map_err(|e| format!("invalid data: {e}"))?
        };
        for datum in &mut data {
            if datum.name.is_empty() {
                return Err("data names must be non-empty strings".into());
            }
            datum.agent = agent.into();
        }
        let names: Vec<String> = if withdrawing {
            serde_json::from_value(line["data"].clone())
                .map_err(|e| format!("invalid data names: {e}"))?
        } else {
            data.iter().map(|d| d.name.clone()).collect()
        };
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let mut next = state.designation.clone();
        next.paths.retain(|p| !paths.contains(&p.path));
        next.data.retain(|d| !names.contains(&d.name));
        if !withdrawing {
            next.paths.extend(selected);
            next.data.extend(data);
        }
        next.paths.sort_by(|a, b| a.path.cmp(&b.path));
        next.data.sort_by(|a, b| a.name.cmp(&b.name));
        if next.paths != state.designation.paths || next.data != state.designation.data {
            next.reviewed_at = None;
            next.revision = state
                .designation
                .revision
                .checked_add(1)
                .ok_or_else(|| "selection revision exhausted".to_string())?;
        }
        next.at = now();
        let encoded = json!(next);
        if encoded.to_string().len() > 1024 * 1024 {
            return Err("the standing selection exceeds 1 MiB; select less data".into());
        }
        state.designation = next;
        Ok(encoded)
    }

    /// Route from the launch mappings only. A live path may be temporarily absent until
    /// its writer is held; planning must not open it or observe its current identity.
    pub(crate) fn selected_mount(
        &self,
        selected: &DesignatedPath,
    ) -> Result<(PathBuf, PathBuf), String> {
        let mount = self.selected_source(selected)?;
        Ok((mount.container.clone(), mount.host.clone()))
    }

    fn selected_source(&self, selected: &DesignatedPath) -> Result<&MountedSource, String> {
        if self.mounts.iter().any(|mount| {
            mount.container != selected.path && mount.container.starts_with(&selected.path)
        }) {
            return Err(format!(
                "selected path {} spans a nested container mount; designate mount-local paths separately",
                selected.path.display()
            ));
        }
        if self.host_path(&selected.path, false)? != selected.host_path {
            return Err("selected host mapping changed".into());
        }
        self.mounts
            .iter()
            .find(|mount| selected.path.starts_with(&mount.container))
            .ok_or_else(|| "selected path is outside every mount".to_string())
    }

    /// Revalidate the pinned mount and resolve beneath it without following any symlink.
    pub(crate) fn open_selected(&self, selected: &DesignatedPath) -> Result<File, String> {
        let mount = self.selected_source(selected)?;
        mount.verify()?;
        let root = mount.pinned.as_ref().map_err(Clone::clone)?;
        let relative = selected
            .path
            .strip_prefix(&mount.container)
            .map_err(|e| e.to_string())?;
        super::cut::open_beneath(root, relative)
    }

    /// A completed snapshot no longer depends on its live selected roots. Check the mounted
    /// source and container mount instead, against their launch identity and the original view.
    pub(crate) fn verify_capture_mount(
        &self,
        container: &Path,
        view: &crate::python::process_view::VerifiedView,
    ) -> Result<(), String> {
        let mount = self
            .mounts
            .iter()
            .find(|mount| mount.container == container)
            .ok_or("capture mount is no longer declared")?;
        mount.verify()?;
        let pinned = mount.pinned.as_ref().map_err(Clone::clone)?;
        view.check(container, &pinned.metadata().map_err(|e| e.to_string())?)?;
        view.verify()
    }

    fn host_path(&self, path: &Path, verify: bool) -> Result<PathBuf, String> {
        if !path.is_absolute()
            || path
                .components()
                .any(|c| matches!(c, std::path::Component::ParentDir))
        {
            return Err(format!(
                "{} is not a normalized absolute container path",
                path.display()
            ));
        }
        let mount = self
            .mounts
            .iter()
            .find(|mount| path.starts_with(&mount.container))
            .ok_or_else(|| format!("{} is outside every mounted directory", path.display()))?;
        if verify {
            mount.verify()?;
        }
        Ok(mount
            .host
            .join(path.strip_prefix(&mount.container).unwrap()))
    }
}

fn bounded_reason(reason: &str) -> String {
    if reason.len() <= REFUSAL_REASON_MAX {
        return reason.to_owned();
    }
    let mut head = (REFUSAL_REASON_MAX - 3) / 2;
    let mut tail = reason.len() - (REFUSAL_REASON_MAX - 3 - head);
    while !reason.is_char_boundary(head) {
        head -= 1;
    }
    while !reason.is_char_boundary(tail) {
        tail += 1;
    }
    // Copy, rather than truncate a large allocation and retain its original capacity.
    // Preserve the cause at the end as well as context at the start of a long path/name.
    let mut bounded = String::with_capacity(REFUSAL_REASON_MAX);
    bounded.push_str(&reason[..head]);
    bounded.push_str("...");
    bounded.push_str(&reason[tail..]);
    bounded
}

fn now() -> Option<f64> {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .ok()
        .map(|d| d.as_secs_f64())
}

const SUMMARY_BYTES_MAX: usize = 512;
const SUMMARY_ENTRIES_MAX: usize = 3;

fn selection_summary(designation: &Designation) -> String {
    let total = designation
        .paths
        .len()
        .saturating_add(designation.data.len());
    if total == 0 {
        return format!("nothing (revision {})", designation.revision);
    }
    let mut summary = format!(
        "revision {}: {} paths and {} data values",
        designation.revision,
        designation.paths.len(),
        designation.data.len()
    );
    let names = designation
        .paths
        .iter()
        .map(|entry| ("path", entry.path.to_string_lossy()))
        .chain(
            designation
                .data
                .iter()
                .map(|entry| ("datum", std::borrow::Cow::Borrowed(entry.name.as_str()))),
        );
    let mut shown = 0;
    for (kind, name) in names.take(SUMMARY_ENTRIES_MAX) {
        let label = format!(", {kind} {}", name_preview(&name));
        // Reserve space for the omitted count and complete-list API instruction.
        if summary.len() + label.len() > SUMMARY_BYTES_MAX - 160 {
            break;
        }
        summary.push_str(&label);
        shown += 1;
    }
    if shown < total {
        summary.push_str(&format!(
            "; {} entries omitted -- read runtime.continuation.designated() for the full selection",
            total - shown
        ));
    }
    debug_assert!(summary.len() <= SUMMARY_BYTES_MAX);
    summary
}

fn name_preview(name: &str) -> String {
    let mut preview = String::from("\"");
    for ch in name.chars() {
        let escaped = ch.escape_debug().to_string();
        if preview.len() + escaped.len() + 4 > 64 {
            preview.push_str("...");
            break;
        }
        preview.push_str(&escaped);
    }
    preview.push('"');
    preview
}

pub(crate) fn opening(kind: PreparationKind, designation: &Designation) -> String {
    let operation = match kind {
        PreparationKind::Sleep => {
            "this session will be put to sleep: the interpreter will restart in a new session, every variable you hold will be gone, and your conversation will be restored"
        }
        PreparationKind::Save => {
            "a save is being taken: a later session may continue from it, while this interpreter runs on afterwards"
        }
    };
    let selected = selection_summary(designation);
    format!(
        "{operation}. Designate the files and data that must survive -- or none -- with `runtime.continuation.designate(...)`; so far you have designated {selected}. Read the complete standing selection with `runtime.continuation.designated()` and remove entries with `.withdraw(...)`. Prepare them now: write what is in memory that matters to a file and designate it, or designate it as data. Finish or stop your own tasks, threads and subprocesses still writing to what you designate before this round ends. If background work changes the selection, read `runtime.continuation.designated()` again in your foreground code before finishing. Files you do not designate are not promised to survive; nothing is inferred from the workspace. OutRig carries your facilities, bindings, channels, services and application code without designation"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn complete_review(selections: &Selections) {
        let window = selections.begin_review(&["primary".into()]);
        let guard = window.round("primary").start(0);
        guard.finish(true);
        assert!(window.finish(true).reviewed_at.is_some());
    }

    fn request(selections: &Selections, fields: Value) -> Value {
        request_in_exec(selections, fields, None)
    }

    fn request_in_exec(
        selections: &Selections,
        mut fields: Value,
        execution: Option<u64>,
    ) -> Value {
        if fields["operation"] == "designate" {
            let paths: Vec<PathBuf> =
                serde_json::from_value(fields["paths"].clone()).unwrap_or_default();
            let mut identities = fields["identities"]
                .as_object()
                .cloned()
                .unwrap_or_default();
            for mount in selections.mounts.iter() {
                if let (Some(path), Ok(pinned)) = (mount.container.to_str(), &mount.pinned)
                    && let Ok(metadata) = pinned.metadata()
                {
                    identities.entry(path.to_string()).or_insert_with(
                        || json!({"device": metadata.dev(), "inode": metadata.ino()}),
                    );
                }
            }
            for path in paths {
                let key = path.to_string_lossy();
                let target = fields["resolved"]
                    .get(key.as_ref())
                    .and_then(Value::as_str)
                    .map(Path::new)
                    .unwrap_or(&path);
                if let Ok(metadata) = selections
                    .host_path(target, false)
                    .and_then(|host| std::fs::metadata(host).map_err(|error| error.to_string()))
                {
                    identities.entry(key.into_owned()).or_insert_with(
                        || json!({"device": metadata.dev(), "inode": metadata.ino()}),
                    );
                }
            }
            fields["identities"] = json!(identities);
        }
        request_reply(selections, fields, execution, true)
    }

    fn request_reply(
        selections: &Selections,
        fields: Value,
        execution: Option<u64>,
        acknowledge: bool,
    ) -> Value {
        let answer = selections.answer(
            json!({"agent": fields["agent"], "operation": fields["operation"],
            "id": 123, "payload": fields.to_string(), "review_exec": execution}),
        );
        if acknowledge && answer["review_observation"] == true {
            selections.answer(
                json!({"agent": fields["agent"], "operation": "observed", "review_exec": execution,
                "call": 123, "revision": answer["value"]["revision"]}),
            );
        }
        answer
    }

    #[test]
    fn designation_maps_only_declared_mounts_and_rejects_escapes_atomically() {
        let workspace = tempfile::tempdir().unwrap();
        let nested = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(nested.path().join("index.json"), "selected").unwrap();
        std::fs::write(outside.path().join("secret"), "not selected").unwrap();
        std::os::unix::fs::symlink(outside.path(), workspace.path().join("escape")).unwrap();
        let selections = Selections::new(vec![
            ("/workspace".into(), workspace.path().into()),
            ("/workspace/mount".into(), nested.path().into()),
        ]);
        let answer = request(
            &selections,
            json!({"agent": "c1", "operation": "designate",
            "paths": ["/workspace/mount/index.json"], "data": []}),
        );
        assert!(answer.get("error").is_none(), "{answer}");
        let alias = request(
            &selections,
            json!({"agent": "c1", "operation": "designate",
            "paths": ["/workspace/alias"],
            "resolved": {"/workspace/alias": "/workspace/mount/index.json"}, "data": []}),
        );
        assert!(alias.get("error").is_none(), "{alias}");
        assert_eq!(
            selections.snapshot().paths[0].host_path,
            nested.path().join("index.json")
        );
        let selected = selections.snapshot();
        assert_eq!(
            selected.paths[0].host_path,
            nested.path().join("index.json")
        );
        for path in [
            "/workspace/escape/secret",
            "/workspace/../secret",
            "/workspace-other/secret",
            "/workspace/missing",
        ] {
            let answer = request(
                &selections,
                json!({"agent": "primary", "operation": "designate",
                "paths": [path], "data": [{"name": "also_not_selected", "type": "int", "value": 1, "agent": "primary"}]}),
            );
            assert!(answer.get("error").is_some(), "{path}: {answer}");
            assert_eq!(selections.snapshot(), selected);
        }
        let answer = request(
            &selections,
            json!({"agent": "primary", "operation": "designate",
            "paths": ["/workspace/mount"], "data": []}),
        );
        assert!(answer.get("error").is_none(), "{answer}");
        assert_eq!(selections.snapshot().paths.len(), 3);
    }

    #[test]
    fn designation_is_bounded_across_calls_and_failed_updates_keep_the_old_value() {
        let selections = Selections::new(Vec::new());
        let call = |name: &str| {
            json!({"agent": "primary", "operation": "designate", "paths": [],
            "data": [{"name": name, "type": "str", "value": "x".repeat(600_000), "agent": "primary"}]})
        };
        assert!(request(&selections, call("a")).get("error").is_none());
        let previous = selections.snapshot();
        let answer = request(&selections, call("b"));
        assert!(
            answer["error"]["message"]
                .as_str()
                .unwrap()
                .contains("1 MiB")
        );
        assert_eq!(selections.snapshot(), previous);
    }
    #[test]
    fn refusal_retention_is_bounded_and_sequence_windows_survive_eviction() {
        let selections = Selections::new(Vec::new());
        let refuse = || {
            request(
                &selections,
                json!({"agent": "primary", "operation": "refused", "reason": "€".repeat(8000)}),
            )
        };
        for _ in 0..200 {
            refuse();
        }
        {
            let state = selections.state.lock().unwrap();
            assert_eq!(state.refusal_count, 200);
            assert_eq!(state.refusals.len(), REFUSALS_MAX);
            assert!(
                state
                    .refusals
                    .iter()
                    .all(|(_, entry)| entry.reason.len() <= REFUSAL_REASON_MAX
                        && entry.reason.capacity() <= REFUSAL_REASON_MAX)
            );
        }
        let start = selections.begin_refusals();
        assert!(selections.state.lock().unwrap().refusals.is_empty());
        for _ in 0..100 {
            refuse();
        }
        let report = selections.finish_refusals(start);
        assert_eq!(report.entries.len(), 64);
        assert_eq!(report.omitted, 36);
        assert!(selections.state.lock().unwrap().refusals.is_empty());
        let next = selections.begin_refusals();
        refuse();
        let report = selections.finish_refusals(next);
        assert_eq!(report.entries.len(), 1);
        assert_eq!(report.omitted, 0);
    }
    #[test]
    fn preparation_summary_bounds_paths_and_escaped_long_names() {
        let mut selected = Designation::default();
        selected.data.push(DesignatedDatum {
            name: "\"\\\n恢复𝄞".repeat(50_000),
            r#type: "str".into(),
            value: json!("value"),
            agent: "primary".into(),
        });
        for kind in [PreparationKind::Save, PreparationKind::Sleep] {
            let text = opening(kind, &selected);
            assert!(text.len() <= 2048, "{} bytes", text.len());
            assert!(text.contains("..."));
            assert!(text.contains("runtime.continuation.designated()"));
        }
        selected.paths = (0..10_000)
            .map(|n| DesignatedPath {
                path: PathBuf::from(format!("/workspace/{n}/{}", "long-path".repeat(100))),
                host_path: PathBuf::from("/host"),
                agent: "primary".into(),
            })
            .collect();
        let summary = selection_summary(&selected);
        assert!(summary.len() <= SUMMARY_BYTES_MAX);
        assert!(summary.contains("9998 entries omitted"), "{summary}");
        assert!(opening(PreparationKind::Save, &selected).len() <= 2048);
    }

    #[test]
    fn replaced_mount_sources_are_refused_without_changing_the_standing_selection() {
        let tmp = tempfile::tempdir().unwrap();
        let source = tmp.path().join("source");
        let moved = tmp.path().join("moved");
        std::fs::create_dir(&source).unwrap();
        std::fs::write(source.join("file"), "original bound file").unwrap();
        let selections = Selections::new(vec![("/workspace".into(), source.clone())]);
        let choose = || {
            request(
                &selections,
                json!({"agent": "primary", "operation": "designate", "paths": ["/workspace/file"], "data": []}),
            )
        };
        assert!(choose().get("error").is_none());
        let original = selections.snapshot();
        std::fs::rename(&source, &moved).unwrap();
        assert!(
            choose()["error"]["message"]
                .as_str()
                .unwrap()
                .contains("launch identity")
        );
        std::fs::create_dir(&source).unwrap();
        std::fs::write(source.join("file"), "wrong replacement file").unwrap();
        assert!(
            choose()["error"]["message"]
                .as_str()
                .unwrap()
                .contains("launch identity")
        );
        assert_eq!(selections.snapshot(), original);
        // Withdrawal is curation, not a claim that a stale mapping still works.
        let removed = request(
            &selections,
            json!({"agent": "primary", "operation": "withdraw", "paths": ["/workspace/file"], "data": []}),
        );
        assert!(removed.get("error").is_none(), "{removed}");
        assert!(selections.snapshot().paths.is_empty());
    }

    #[test]
    fn retargeted_mount_source_symlinks_are_not_recaptured_as_new_bindings() {
        let tmp = tempfile::tempdir().unwrap();
        let first = tmp.path().join("first");
        let second = tmp.path().join("second");
        let alias = tmp.path().join("alias");
        for dir in [&first, &second] {
            std::fs::create_dir(dir).unwrap();
        }
        std::fs::write(first.join("file"), "bound").unwrap();
        std::fs::write(second.join("file"), "wrong").unwrap();
        std::os::unix::fs::symlink(&first, &alias).unwrap();
        let selections = Selections::new(vec![("/workspace".into(), alias.clone())]);
        std::fs::remove_file(&alias).unwrap();
        std::os::unix::fs::symlink(&second, &alias).unwrap();
        let refused = request(
            &selections,
            json!({"agent": "primary", "operation": "designate", "paths": ["/workspace/file"], "data": []}),
        );
        assert!(
            refused["error"]["message"]
                .as_str()
                .unwrap()
                .contains("launch identity")
        );
        assert!(selections.snapshot().paths.is_empty());
    }

    #[test]
    fn container_root_and_file_observations_must_match_the_pinned_host_mapping() {
        let first = tempfile::tempdir().unwrap();
        let second = tempfile::tempdir().unwrap();
        std::fs::write(first.path().join("file"), "same hard-linked file").unwrap();
        std::fs::hard_link(first.path().join("file"), second.path().join("file")).unwrap();
        let selections = Selections::new(vec![("/workspace".into(), first.path().into())]);
        let wrong_root = std::fs::metadata(second.path()).unwrap();
        let refused = request(
            &selections,
            json!({"agent": "primary", "operation": "designate", "paths": ["/workspace/file"], "data": [],
            "identities": {"/workspace": {"device": wrong_root.dev(), "inode": wrong_root.ino()}}}),
        );
        assert!(
            refused["error"]["message"]
                .as_str()
                .unwrap()
                .contains("container mount"),
            "{refused}"
        );
        std::fs::write(second.path().join("other"), "different file").unwrap();
        let wrong_file = std::fs::metadata(second.path().join("other")).unwrap();
        let refused = request(
            &selections,
            json!({"agent": "primary", "operation": "designate", "paths": ["/workspace/file"], "data": [],
            "identities": {"/workspace/file": {"device": wrong_file.dev(), "inode": wrong_file.ino()}}}),
        );
        assert!(
            refused["error"]["message"]
                .as_str()
                .unwrap()
                .contains("container's file identity"),
            "{refused}"
        );
        assert!(selections.snapshot().paths.is_empty());
    }
    #[tokio::test]
    async fn interpreter_callbacks_do_not_retain_source_pins_after_the_session_ends() {
        let source = tempfile::tempdir().unwrap();
        let interpreter = crate::python::testing::start_on_host().await;
        let selections = Selections::new(vec![("/workspace".into(), source.path().into())]);
        let mounts = Arc::downgrade(&selections.mounts);
        selections.serve(&interpreter);
        assert!(mounts.upgrade().is_some());
        drop(selections);
        assert!(
            mounts.upgrade().is_none(),
            "a dead interpreter handle retained mounted-source descriptors"
        );
        drop(interpreter);
    }
    #[test]
    fn only_a_completed_review_of_the_current_selection_permits_reuse() {
        let selections = Selections::new(Vec::new());
        request(
            &selections,
            json!({"agent": "primary", "operation": "designate", "paths": [], "data": []}),
        );
        assert!(selections.snapshot().at.is_some());
        assert!(selections.snapshot().reviewed_at.is_none());
        complete_review(&selections);
        let at = selections.snapshot().reviewed_at.unwrap();
        // Harmless no-ops do not create a changed selection or require another paid review.
        request(
            &selections,
            json!({"agent": "primary", "operation": "withdraw", "paths": [], "data": ["absent"]}),
        );
        assert_eq!(selections.snapshot().reviewed_at, Some(at));
        let data = json!([{"name": "ticket", "type": "str", "value": "new", "agent": "primary"}]);
        request(
            &selections,
            json!({"agent": "primary", "operation": "designate", "paths": [], "data": data}),
        );
        assert!(selections.snapshot().reviewed_at.is_none());
        complete_review(&selections);
        let at = selections.snapshot().reviewed_at.unwrap();
        request(
            &selections,
            json!({"agent": "primary", "operation": "designate", "paths": [], "data": data}),
        );
        assert_eq!(selections.snapshot().reviewed_at, Some(at));
        request(
            &selections,
            json!({"agent": "primary", "operation": "withdraw", "paths": [], "data": ["ticket"]}),
        );
        assert!(selections.snapshot().reviewed_at.is_none());
    }
    fn choose_datum(selections: &Selections, agent: &str, value: &str, execution: Option<u64>) {
        let answer = request_in_exec(
            selections,
            json!({"agent": agent, "operation": "designate", "paths": [],
            "data": [{"agent": agent, "name": "ticket", "type": "str", "value": value}]}),
            execution,
        );
        assert!(answer.get("error").is_none(), "{answer}");
    }

    #[test]
    fn review_coverage_requires_a_completed_participants_current_revision() {
        for acknowledge in [false, true] {
            let selections = Selections::new(Vec::new());
            choose_datum(&selections, "child", "old", None);
            let review = selections.begin_review(&["primary".into()]);
            let guard = review.round("primary").start(10);
            request_in_exec(
                &selections,
                json!({"agent": "primary", "operation": "designated"}),
                Some(11),
            );
            choose_datum(&selections, "child", "new", Some(12));
            if acknowledge {
                request_in_exec(
                    &selections,
                    json!({"agent": "primary", "operation": "designated"}),
                    Some(11),
                );
            }
            guard.finish(true);
            let result = review.finish(true);
            assert_eq!(result.revision, 2);
            assert_eq!(result.reviewed_at.is_some(), acknowledge);
        }
    }

    #[test]
    fn queued_old_and_finished_round_executions_cannot_acknowledge_new_state() {
        let selections = Selections::new(Vec::new());
        let review = selections.begin_review(&["r1".into(), "r2".into()]);
        // An observation while still queued is not part of either preparation round.
        choose_datum(&selections, "child", "one", None);
        request_in_exec(
            &selections,
            json!({"agent": "r1", "operation": "designated"}),
            Some(9),
        );
        let first = review.round("r1").start(10);
        let second = review.round("r2").start(10);
        // A foreground execution left over from before the round is not a review read.
        request_in_exec(
            &selections,
            json!({"agent": "r2", "operation": "designated"}),
            Some(9),
        );
        first.finish(true);
        choose_datum(&selections, "child", "two", None);
        // A new ordinary round of r1 may start while r2 is still reviewing. Its reads do not
        // retroactively extend r1's already-ended review.
        request_in_exec(
            &selections,
            json!({"agent": "r1", "operation": "designated"}),
            Some(12),
        );
        second.finish(true);
        assert!(review.finish(true).reviewed_at.is_none());
    }

    #[test]
    fn any_participating_root_can_cover_the_latest_revision_before_natural_completion() {
        let selections = Selections::new(Vec::new());
        let review = selections.begin_review(&["r1".into(), "r2".into()]);
        let first = review.round("r1").start(10);
        let second = review.round("r2").start(10);
        choose_datum(&selections, "r1", "one", Some(11));
        first.finish(true);
        choose_datum(&selections, "child", "two", None);
        request_in_exec(
            &selections,
            json!({"agent": "r2", "operation": "designated"}),
            Some(12),
        );
        second.finish(true);
        let completed = review.finish(true);
        assert_eq!(completed.revision, 2);
        assert!(completed.reviewed_at.is_some());
        choose_datum(&selections, "child", "three", None);
        assert_eq!(selections.snapshot().revision, 3);
        assert!(selections.snapshot().reviewed_at.is_none());
    }

    #[test]
    fn stopped_or_dropped_reviewers_cannot_certify_their_observations() {
        for drop_round in [false, true] {
            let selections = Selections::new(Vec::new());
            let review = selections.begin_review(&["primary".into()]);
            let guard = review.round("primary").start(10);
            choose_datum(&selections, "primary", "new", Some(11));
            if drop_round {
                drop(guard);
            } else {
                guard.finish(false);
            }
            assert!(review.finish(true).reviewed_at.is_none());
        }
    }
    #[test]
    fn an_acknowledgment_covers_the_returned_revision_not_a_later_mutation() {
        let selections = Selections::new(Vec::new());
        choose_datum(&selections, "child", "old", None);
        let review = selections.begin_review(&["primary".into()]);
        let guard = review.round("primary").start(10);
        let answer = request_reply(
            &selections,
            json!({"agent": "primary", "operation": "designated"}),
            Some(11),
            false,
        );
        assert_eq!(answer["value"]["revision"], 1);
        choose_datum(&selections, "child", "new", None);
        selections.answer(
            json!({"agent": "primary", "operation": "observed", "review_exec": 11,
            "call": 123, "revision": answer["value"]["revision"]}),
        );
        guard.finish(true);
        let result = review.finish(true);
        assert_eq!(result.revision, 2);
        assert!(result.reviewed_at.is_none());
    }

    #[test]
    fn missing_or_mismatched_reply_acknowledgments_do_not_certify_a_review() {
        for wrong in [
            None,
            Some((11, 999, 2)),
            Some((12, 123, 2)),
            Some((11, 123, 3)),
        ] {
            let selections = Selections::new(Vec::new());
            choose_datum(&selections, "child", "old", None);
            let review = selections.begin_review(&["primary".into()]);
            let guard = review.round("primary").start(10);
            choose_datum(&selections, "child", "new", None);
            let answer = request_reply(
                &selections,
                json!({"agent": "primary", "operation": "designated"}),
                Some(11),
                false,
            );
            assert_eq!(answer["value"]["revision"], 2);
            if let Some((execution, call, revision)) = wrong {
                selections.answer(
                    json!({"agent": "primary", "operation": "observed", "review_exec": execution,
                    "call": call, "revision": revision}),
                );
            }
            guard.finish(true);
            assert!(review.finish(true).reviewed_at.is_none());
        }
    }

    #[test]
    fn an_old_review_guard_cannot_change_a_new_preparation_window() {
        let selections = Selections::new(Vec::new());
        let old = selections.begin_review(&["primary".into()]);
        let old_guard = old.round("primary").start(10);
        choose_datum(&selections, "child", "new", None);
        let new = selections.begin_review(&["primary".into()]);
        let new_guard = new.round("primary").start(20);
        drop(old_guard);
        assert!(old.finish(true).reviewed_at.is_none());
        new_guard.finish(true);
        assert!(new.finish(true).reviewed_at.is_some());
    }
    #[test]
    fn observation_controls_with_request_ids_are_refused_not_left_waiting() {
        let selections = Selections::new(Vec::new());
        let answer = selections
            .answer(json!({"agent": "primary", "operation": "observed", "id": 7, "payload": "{}"}));
        assert_eq!(answer["id"], 7);
        assert!(
            answer["error"]["message"]
                .as_str()
                .unwrap()
                .contains("unknown continuation operation")
        );
    }
}

#[cfg(test)]
mod effect_tests {
    use super::*;
    #[test]
    fn write_attempt_observations_are_bounded_and_never_designate_the_paths() {
        let selections = Selections::new(Vec::new());
        let start = selections.effect_sequence();
        for index in 0..1100 {
            assert_eq!(
                selections.answer(json!({"operation": "write_attempt", "agent": "primary",
                "path": format!("/unselected/{index}"), "audit": "open"})),
                Value::Null
            );
        }
        let (attempts, omitted) = selections.write_attempts(start);
        assert_eq!(attempts.len(), 1024);
        assert_eq!(omitted, 76);
        assert!(selections.snapshot().paths.is_empty());
        assert_eq!(attempts[0].path, "/unselected/76");
        let current = selections.snapshot();
        assert!(
            selections
                .cut_sequence(&current, &crate::events::Events::off())
                .is_ok()
        );
        let mut stale = current;
        stale.revision += 1;
        assert!(
            selections
                .cut_sequence(&stale, &crate::events::Events::off())
                .is_err()
        );
    }
}
