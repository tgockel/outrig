//! Validated continuation in a fresh session; never a replay of saved executions.

use super::{Checkpoint, Package, Storage, history::Conversation};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::collections::BTreeSet;
use std::sync::Arc;

/// Where the owner obtains a continuation. The checkpoint variant reads the owner's adapter.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum ResumeSource {
    /// An immutable package already held by the owner.
    Package(Package),
    /// A content-addressed checkpoint, read through the supplied storage adapter.
    Checkpoint(Checkpoint),
}
impl From<Package> for ResumeSource {
    fn from(value: Package) -> Self {
        Self::Package(value)
    }
}
impl From<Checkpoint> for ResumeSource {
    fn from(value: Checkpoint) -> Self {
        Self::Checkpoint(value)
    }
}

/// Explicit file replacement and model-request policy for a fresh session.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[non_exhaustive]
pub struct ResumeOptions {
    /// Replace differing designated files. By default newer workspace bytes are kept and named.
    #[serde(default)]
    pub overwrite: bool,
    /// Replace the saved request limit, keeping its spent count. None keeps the saved limit.
    #[serde(default)]
    pub model_request_limit: Option<u32>,
}

/// Authoritative facts supplied again by the owner, not inferred from the saved conversation.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[non_exhaustive]
pub struct Reconciliation {
    /// Facts in the owner's order, each with its source.
    #[serde(default)]
    pub facts: Vec<ReconciliationFact>,
}

/// One newer fact and the authoritative record from which the owner read it.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[non_exhaustive]
pub struct ReconciliationFact {
    /// Source in the owner's records, not an assertion by the old model.
    pub source: String,
    /// What those records establish.
    #[serde(flatten)]
    pub fact: ReconciledFact,
}

impl ReconciliationFact {
    /// Attribute a fact to the owner's authoritative source.
    pub fn new(source: impl Into<String>, fact: ReconciledFact) -> Self {
        Self {
            source: source.into(),
            fact,
        }
    }
}

impl Reconciliation {
    /// Append a sourced fact, preserving the owner's order.
    pub fn with_fact(mut self, source: impl Into<String>, fact: ReconciledFact) -> Self {
        self.facts.push(ReconciliationFact::new(source, fact));
        self
    }
}

/// What the owner knows happened since the checkpoint. Nothing here dispatches an operation.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
#[non_exhaustive]
pub enum ReconciledFact {
    /// An external request already answered; never repost it.
    RequestAnswered {
        /// The channel that held the request.
        channel: String,
        /// Durable request identity.
        request_id: String,
        /// Recorded answer, when the owner has it.
        answer: Option<Value>,
    },
    /// An external item consumed after the save; do not queue it again.
    MessageConsumed {
        /// The item's channel.
        channel: String,
        /// Backend item identity.
        item_id: String,
    },
    /// A designated external operation's known or still-uncertain outcome.
    Effect {
        /// The durable ticket the agent designated.
        ticket: String,
        /// What the owner's records establish.
        outcome: EffectOutcome,
        /// Further explanation, when available.
        detail: Option<String>,
    },
    /// Additional owner context that cannot be represented by another variant.
    Note {
        /// The owner's note.
        text: String,
    },
}

/// Whether the owner can establish an external effect's outcome.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum EffectOutcome {
    /// Known completed.
    Completed,
    /// Known failed, not necessarily without side effects.
    Failed,
    /// Still uncertain: check the ticket rather than repeating the operation.
    Uncertain,
}

/// What a successful fresh-session restore did. The notice is bounded; these lists are not.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct ResumeOutcome {
    /// Manifest identity, including when the owner supplied the package directly.
    pub identity: String,
    /// Checkpoint lineage when known.
    pub checkpoint: Option<Checkpoint>,
    /// Files and data restored by path/name.
    pub restored: Vec<String>,
    /// State not restored, with reasons.
    pub omitted: Vec<String>,
    /// Conflicting workspace paths preserved instead of overwritten.
    pub kept: Vec<String>,
    /// Names not supplied again. All old variables are lost independently of this list.
    pub lost: Vec<String>,
    /// Changed application/service identities.
    pub changed: Vec<String>,
    /// Saved alias member and its replacement when it could not be selected.
    pub alias_fallback: Option<String>,
    /// First round's opening, also a record in the new conversation.
    pub notice: String,
    /// Entries that did not fit the opening; full records remain in the runtime manifest.
    pub notice_omitted: usize,
}

/// Consecutive, non-overlapping intervals from package load through kernel installation.
pub(crate) struct ResumeClock {
    since: std::time::Instant,
    steps: std::collections::BTreeMap<&'static str, std::time::Duration>,
}

impl Default for ResumeClock {
    fn default() -> Self {
        Self {
            since: std::time::Instant::now(),
            steps: Default::default(),
        }
    }
}

impl ResumeClock {
    pub(crate) fn finish_step(&mut self, step: &'static str) {
        let now = std::time::Instant::now();
        self.steps.insert(step, now - self.since);
        self.since = now;
    }

    pub(crate) fn finish_install(
        &mut self,
    ) -> std::collections::BTreeMap<&'static str, std::time::Duration> {
        self.finish_step("install");
        std::mem::take(&mut self.steps)
    }
}

pub(crate) struct Prepared {
    pub(crate) clock: ResumeClock,
    pub(crate) package: Package,
    pub(crate) checkpoint: Option<Checkpoint>,
    pub(crate) history: Conversation,
    root_id: String,
    pub(crate) reconciliation: Reconciliation,
    pub(crate) positions: Vec<Value>,
    pub(crate) files: super::restore_files::RestoredFiles,
}

pub(crate) async fn load(
    source: ResumeSource,
    storage: Option<&Arc<dyn Storage>>,
    mut reconciliation: Reconciliation,
    options: &ResumeOptions,
    primary: bool,
) -> Result<Prepared, String> {
    let mut clock = ResumeClock::default();
    let (package, checkpoint) = match source {
        ResumeSource::Package(package) => {
            let checkpoint =
                package
                    .manifest()
                    .identity
                    .rsplit_once('-')
                    .and_then(|(session, number)| {
                        let sequence = number.parse::<u64>().ok()?;
                        let parent = package
                            .manifest()
                            .obligations
                            .get("resumed_from")
                            .filter(|value| !value.is_null())
                            .and_then(|value| {
                                serde_json::from_value::<Checkpoint>(value.clone()).ok()
                            })
                            .map(Box::new);
                        Some(Checkpoint::for_package(
                            session.into(),
                            sequence,
                            parent,
                            &package,
                        ))
                    });
            (package, checkpoint)
        }
        ResumeSource::Checkpoint(checkpoint) => {
            let identity = format!("{}-{}", checkpoint.session, checkpoint.sequence);
            let adapter = storage.ok_or("resume by checkpoint requires a storage adapter")?;
            let package = adapter
                .read(&identity)
                .await
                .map_err(|e| format!("reading checkpoint {identity}: {e}"))?
                .ok_or_else(|| format!("checkpoint {identity} is missing"))?;
            if let Some(saved_parent) = package.manifest().obligations.get("resumed_from") {
                let saved_parent: Option<Checkpoint> = serde_json::from_value(saved_parent.clone())
                    .map_err(|error| format!("checkpoint {identity}: invalid lineage: {error}"))?;
                if saved_parent.as_ref() != checkpoint.resumed_from.as_deref() {
                    return Err(format!("checkpoint {identity}: lineage mismatch"));
                }
            }
            let actual = Checkpoint::for_package(
                checkpoint.session.clone(),
                checkpoint.sequence,
                checkpoint.resumed_from.clone(),
                &package,
            );
            if actual != checkpoint || package.manifest().identity != identity {
                return Err(format!(
                    "checkpoint {identity}: identity or digest mismatch"
                ));
            }
            (package, Some(checkpoint))
        }
    };
    validate(&package)?;
    if let Some(saved) = package.manifest().obligations.get("reconciliation") {
        let mut inherited: Reconciliation = serde_json::from_value(saved.clone())
            .map_err(|e| format!("saved reconciliation: {e}"))?;
        inherited.facts.append(&mut reconciliation.facts);
        reconciliation = inherited;
    }
    if options.model_request_limit == Some(0) {
        return Err("resume model-request limit must be positive".into());
    }
    for fact in &reconciliation.facts {
        if fact.source.trim().is_empty() {
            return Err("reconciliation fact has no source".into());
        }
    }
    let mut positions = package.manifest().obligations["positions"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    super::channels::Channels::reconcile_positions(&mut positions, &reconciliation.facts)?;
    // The one mapping must not silently replace designated data with a request settlement.
    let datum_names: BTreeSet<_> = package
        .manifest()
        .designation
        .data
        .iter()
        .map(|d| d.name.as_str())
        .collect();

    {
        for request in positions
            .iter()
            .filter_map(|p| p["outstanding"].as_array())
            .flatten()
        {
            let id = request["request"]
                .as_str()
                .map(str::to_owned)
                .unwrap_or_else(|| request["request"].to_string());
            if datum_names.contains(id.as_str()) {
                return Err(format!(
                    "restored datum {id:?} collides with an outstanding request"
                ));
            }
        }
    }
    let selected_root = package.manifest().obligations["root_id"].as_str();
    let mut candidates = package.histories().iter().filter(|(id, h)| {
        if selected_root.is_some_and(|selected| selected != id.as_str()) {
            return false;
        }
        if primary {
            id.as_str() == "primary"
        } else {
            h.agent
                .as_ref()
                .is_some_and(|a| a.depth == 1 && a.parent.as_deref() == Some("owner"))
        }
    });
    let (root_id, history) = candidates
        .next()
        .ok_or("checkpoint is missing required root history part")?;
    if candidates.next().is_some() {
        return Err(
            "checkpoint contains multiple owner roots; choose a single-root package".into(),
        );
    }
    let mut history = history.clone();
    if let Some(limit) = options.model_request_limit {
        let requests = history
            .continuation
            .model_requests
            .get_or_insert(super::ModelRequests {
                spent: 0,
                limit: None,
                warnings: vec![],
                warned: vec![],
            });
        requests.limit = Some(limit);
        requests.warned.clear();
    }
    let mut result_ids = BTreeSet::new();
    for result in package.manifest().obligations["accepted_results"]
        .as_array()
        .into_iter()
        .flatten()
    {
        let id = result["id"]
            .as_u64()
            .filter(|id| *id > 0 && *id <= i64::MAX as u64)
            .ok_or("invalid accepted result request id")?;
        let agent = result["agent"]
            .as_str()
            .ok_or("accepted result has no holder")?;
        if !package.histories().contains_key(agent)
            || result.get("value").is_none()
            || !result_ids.insert(id)
            || datum_names.contains(id.to_string().as_str())
        {
            return Err("invalid, duplicate, or colliding accepted result".into());
        }
    }
    let root_id = root_id.clone();
    clock.finish_step("load");
    Ok(Prepared {
        clock,
        package,
        checkpoint,
        history,
        root_id,
        reconciliation,
        positions,
        files: super::restore_files::RestoredFiles::default(),
    })
}

pub(crate) fn validate(package: &Package) -> Result<(), String> {
    let manifest = package.manifest();
    if let Some(messages) = manifest
        .obligations
        .get("user_messages")
        .filter(|value| !value.is_null())
    {
        let messages = messages
            .as_array()
            .ok_or("saved user messages are not an array")?;
        let mut ids = BTreeSet::new();
        for message in messages {
            let id = message["id"]
                .as_u64()
                .filter(|id| *id > 0 && *id <= i64::MAX as u64)
                .ok_or("invalid saved user delivery id")?;
            if !ids.insert(id)
                || !message["body"].is_string()
                || message["sender"] != "user"
                || !(message["skill"].is_null() || message["skill"].is_string())
                || message["received_at"]
                    .as_str()
                    .is_none_or(|time| time.parse::<jiff::Timestamp>().is_err())
            {
                return Err("invalid or duplicate saved user delivery".into());
            }
        }
    }
    if manifest.version != 1 {
        return Err(format!(
            "unsupported continuation manifest version {}",
            manifest.version
        ));
    }
    if manifest.identity.is_empty()
        || manifest.identity.len() > 256
        || manifest.identity.chars().any(char::is_control)
    {
        return Err("checkpoint manifest identity must be nonempty, at most 256 bytes and contain no controls".into());
    }
    if !manifest.obligations.is_object() {
        return Err("checkpoint obligations must be an object".into());
    }
    for kind in ["facilities", "bindings", "channels", "mcp"] {
        if let Some(value) = manifest.obligations.get(kind) {
            let names = value
                .as_array()
                .ok_or_else(|| format!("checkpoint obligations.{kind} must be a list"))?;
            let mut unique = BTreeSet::new();
            for name in names {
                let name = name
                    .as_str()
                    .filter(|name| !name.is_empty())
                    .ok_or_else(|| {
                        format!("checkpoint obligations.{kind} contains an invalid name")
                    })?;
                if !unique.insert(name) {
                    return Err(format!("checkpoint obligations.{kind} repeats {name:?}"));
                }
            }
        }
    }
    if let Some(positions) = manifest.obligations.get("positions") {
        let mut positions = positions
            .as_array()
            .cloned()
            .ok_or("checkpoint channel positions must be a list")?;
        super::channels::Channels::reconcile_positions(&mut positions, &[])?;
    }
    if package.histories().is_empty() {
        return Err("checkpoint is missing required history part".into());
    }
    for (id, history) in package.histories() {
        crate::agent::History::prepare(history).map_err(|e| format!("history part {id}: {e}"))?;
    }
    let mut names = BTreeSet::new();
    for datum in &manifest.designation.data {
        if datum.name.is_empty() || !names.insert(&datum.name) {
            return Err(format!(
                "invalid or duplicate restored datum name {:?}",
                datum.name
            ));
        }
    }
    if let Some(records) = manifest.obligations.get("historical_writer_observations")
        && !records.is_array()
    {
        return Err("checkpoint historical_writer_observations must be a list".into());
    }
    if let Some(saved) = manifest.obligations.get("reconciliation") {
        let reconciliation: Reconciliation = serde_json::from_value(saved.clone())
            .map_err(|e| format!("saved reconciliation: {e}"))?;
        if reconciliation
            .facts
            .iter()
            .any(|fact| fact.source.trim().is_empty())
        {
            return Err("saved reconciliation fact has no source".into());
        }
    }
    if let Some(parent) = manifest
        .obligations
        .get("resumed_from")
        .filter(|v| !v.is_null())
    {
        serde_json::from_value::<Checkpoint>(parent.clone())
            .map_err(|e| format!("invalid checkpoint lineage: {e}"))?;
    }
    for selected in &manifest.designation.paths {
        if !manifest
            .files
            .iter()
            .any(|entry| entry.path == selected.path)
        {
            return Err(format!(
                "checkpoint is missing designated file part {}",
                selected.path.display()
            ));
        }
        if !selected.path.is_absolute()
            || selected
                .path
                .components()
                .any(|part| matches!(part, std::path::Component::ParentDir))
        {
            return Err(format!(
                "invalid designated path {}",
                selected.path.display()
            ));
        }
    }
    for entry in &manifest.files {
        if !manifest
            .designation
            .paths
            .iter()
            .any(|selected| entry.path.starts_with(&selected.path))
        {
            return Err(format!(
                "captured path {} is outside the designated set",
                entry.path.display()
            ));
        }
    }
    super::restore_files::validate_files(package)
}

impl Prepared {
    pub(crate) fn data(&self) -> Map<String, Value> {
        // Answers supplied as reconciliation remain sourced facts in the notice/manifest.
        // They are not extra designated data: backend ids may be equal on different channels.
        let mut data: Map<String, Value> = self
            .package
            .manifest()
            .designation
            .data
            .iter()
            .map(|datum| (datum.name.clone(), datum.value.clone()))
            .collect();
        for result in self.package.manifest().obligations["accepted_results"]
            .as_array()
            .into_iter()
            .flatten()
        {
            if result["agent"].as_str() == Some(self.root_id.as_str()) {
                data.insert(result["id"].to_string(), result["value"].clone());
            }
        }
        data
    }

    pub(crate) fn outcome(
        &self,
        current: &Value,
        resolved: Option<&crate::agent::ResolvedAgent>,
    ) -> ResumeOutcome {
        let manifest = self.package.manifest();
        let mut outcome = ResumeOutcome {
            identity: manifest.identity.clone(),
            checkpoint: self.checkpoint.clone(),
            restored: self.files.restored.clone(),
            kept: self.files.kept.clone(),
            omitted: self.files.omitted.clone(),
            lost: vec![],
            changed: vec![],
            alias_fallback: None,
            notice: String::new(),
            notice_omitted: 0,
        };
        outcome.restored.extend(
            manifest
                .designation
                .data
                .iter()
                .map(|d| format!("datum {:?}", d.name)),
        );
        for result in manifest.obligations["accepted_results"]
            .as_array()
            .into_iter()
            .flatten()
        {
            if result["agent"].as_str() == Some(self.root_id.as_str()) {
                outcome.restored.push(format!(
                    "accepted result {} in runtime.continuation.restored",
                    result["id"]
                ));
            } else {
                outcome.omitted.push(format!(
                    "result {} belongs to a child retained only as a record",
                    result["id"]
                ));
            }
        }
        if let Some(messages) = manifest.obligations["user_messages"].as_array() {
            outcome.restored.extend(
                messages
                    .iter()
                    .map(|message| format!("unread user message {}", message["id"])),
            );
        }
        outcome.omitted.extend(manifest.unsupported.clone());
        for (id, _) in self
            .package
            .histories()
            .iter()
            .filter(|(id, _)| *id != &self.root_id)
        {
            outcome.omitted.push(format!(
                "agent {id}: history retained as a record; live agent not restored"
            ));
        }
        for kind in ["facilities", "bindings", "channels", "mcp"] {
            if let Some(names) = manifest.obligations[kind].as_array() {
                for name in names {
                    if !current[kind]
                        .as_array()
                        .is_some_and(|values| values.contains(name))
                    {
                        outcome
                            .lost
                            .push(format!("{kind} {name}: not supplied again"));
                    }
                }
            }
        }
        let saved_app = &manifest.obligations["application"];
        if saved_app["digest"] != current["application"]["digest"]
            || saved_app["requires"] != current["application"]["requires"]
        {
            outcome.changed.push(format!(
                "application code: saved {saved_app}; current {}",
                current["application"]
            ));
        }
        if manifest.obligations.get("service_identities").is_none()
            && manifest.obligations["facilities"]
                .as_array()
                .is_some_and(|names| !names.is_empty())
        {
            outcome.omitted.push(
                "saved service identities unavailable; only their names can be compared".into(),
            );
        }
        if let Some(identities) = manifest.obligations["service_identities"].as_object() {
            for (name, old) in identities {
                if let Some(new) = current["service_identities"].get(name)
                    && old != new
                {
                    outcome
                        .changed
                        .push(format!("service {name}: saved {old}; current {new}"));
                }
            }
        }
        let mut metadata = vec![];
        if let Some(requests) = &self.history.continuation.model_requests {
            metadata.push(format!(
                "Model requests: {} spent of {}.",
                requests.spent,
                requests
                    .limit
                    .map(|n| n.to_string())
                    .unwrap_or_else(|| "unlimited".into())
            ));
        }
        if let Some(saved) = &self.history.continuation.selection {
            if let Some(resolved) = resolved {
                let pin = crate::agent::Pin::new(resolved, Some(saved), None);
                let selected = pin.member().unwrap_or_else(|| resolved.model.clone());
                if selected != saved.member {
                    outcome.alias_fallback = Some(format!(
                        "saved member {:?}; selected head {:?}",
                        saved.member, selected
                    ));
                }
                metadata.push(format!(
                    "Alias selection: saved {:?}; selected {:?}{}.",
                    saved.member,
                    selected,
                    if outcome.alias_fallback.is_some() {
                        " (fallback)"
                    } else {
                        " (restored by name)"
                    }
                ));
            } else {
                metadata.push(format!(
                    "Saved alias member {:?}; resolved by name when the owner constructs the root.",
                    saved.member
                ));
            }
        }
        let mut entries = vec![format!(
            "[outrig] You are continuing in a new interpreter from checkpoint {:?} (save time: {}). Nothing you ran before has been run again; every variable and live handle you held is gone.",
            manifest.identity,
            manifest
                .obligations
                .get("saved_at")
                .filter(|v| !v.is_null())
                .map(Value::to_string)
                .unwrap_or_else(|| "not recorded".into())
        )];
        entries.extend(outcome.restored.iter().map(|v| format!("Restored: {v:?}.")));
        entries.extend(outcome.kept.iter().map(|v| {
            format!("Kept current workspace bytes: {v:?}; checkpoint bytes were not written.")
        }));
        entries.extend(outcome.omitted.iter().map(|v| format!("Omitted: {v:?}.")));
        entries.push("Undesignated state was never promised. Restored data is in runtime.continuation.restored.".into());
        entries.extend(outcome.lost.iter().map(|v| format!("Lost name: {v:?}.")));
        entries.extend(outcome.changed.iter().map(|v| format!("Changed: {v:?}.")));
        entries.extend(
            manifest
                .dispositions
                .iter()
                .map(|v| format!("Outstanding disposition at the save: {v}.")),
        );
        entries.extend(self.carried_uncertainty().iter().map(|v| {
            format!("Uncertain operation recorded at a checkpoint: {v}; do not replay it without checking.")
        }));
        entries.extend(self.historical_writer_observations().iter().map(|v| {
            format!("Historical writer observation: {v}; this is not a current writer inventory.")
        }));
        entries.extend(
            self.positions
                .iter()
                .map(|v| format!("Reconciled channel positions / awaiting redelivery: {v}")),
        );
        if self.positions.iter().any(|position| {
            position["released_results"]
                .as_array()
                .is_some_and(|records| !records.is_empty())
        }) {
            entries.push("Restored results released with their holders were explicitly discarded locally. This does not mean their remote effects were undone; check the recorded backend references instead of resending requests.".into());
        }
        for fact in &self.reconciliation.facts {
            entries.push(format!("Authoritative newer fact from {:?}: {}. Do not repost answered requests or replay effects.",fact.source,serde_json::to_value(&fact.fact).expect("fact JSON")));
        }
        entries.extend(metadata);
        let (notice, omitted) = bounded_notice(&entries);
        outcome.notice = notice;
        outcome.notice_omitted = omitted;
        outcome
    }

    /// Legacy degraded cuts recorded live calls only as diagnostic strings. Promote those
    /// records to historical uncertainty before a fresh inventory can forget them. A string
    /// alone does not establish an agent-designated ticket, so never invent one for resolution.
    pub(crate) fn carried_uncertainty(&self) -> Vec<Value> {
        let manifest = self.package.manifest();
        let mut records = manifest.uncertainty.clone();
        for description in manifest
            .uncontrolled
            .iter()
            .filter(|text| unfinished_call(text))
        {
            let record = json!({"kind":"historical_uncontrolled_call",
                "checkpoint":manifest.identity,"description":description});
            if !records.contains(&record) {
                records.push(record);
            }
        }
        self.unresolved(&records)
    }

    /// Historical writer observations are not live writers in this new interpreter. Preserve
    /// their provenance separately instead of either dropping them or degrading every later cut.
    pub(crate) fn historical_writer_observations(&self) -> Vec<Value> {
        let manifest = self.package.manifest();
        let mut records = manifest.obligations["historical_writer_observations"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        for description in manifest
            .uncontrolled
            .iter()
            .filter(|text| !unfinished_call(text))
        {
            let record = json!({"checkpoint":manifest.identity,"description":description});
            if !records.contains(&record) {
                records.push(record);
            }
        }
        records
    }

    pub(crate) fn unresolved(&self, records: &[Value]) -> Vec<Value> {
        records
            .iter()
            .filter(|record| {
                // Current owner facts follow inherited records. A correction must not be
                // overridden by an older assertion that the same ticket was complete.
                let resolved =
                    self.reconciliation
                        .facts
                        .iter()
                        .rev()
                        .find_map(|fact| match &fact.fact {
                            ReconciledFact::Effect {
                                ticket, outcome, ..
                            } if record["ticket"].as_str() == Some(ticket.as_str()) => Some(
                                matches!(outcome, EffectOutcome::Completed | EffectOutcome::Failed),
                            ),
                            ReconciledFact::RequestAnswered {
                                request_id,
                                channel,
                                ..
                            } => {
                                let id = record.get("request_id").or_else(|| record.get("request"));
                                (record["channel"].as_str() == Some(channel.as_str())
                                    && id.is_some_and(|id| {
                                        id.as_str()
                                            .map(str::to_owned)
                                            .unwrap_or_else(|| id.to_string())
                                            == *request_id
                                    }))
                                .then_some(true)
                            }
                            _ => None,
                        });
                !resolved.unwrap_or(false)
            })
            .cloned()
            .collect()
    }

    pub(crate) fn runtime_manifest(&self, outcome: &ResumeOutcome) -> Value {
        json!({"saved":self.package.manifest(),"positions":self.positions,"reconciliation":self.reconciliation,"resume":outcome,"root_id":self.root_id})
    }
}

fn unfinished_call(description: &str) -> bool {
    description.starts_with("unfinished service call ")
        || description.starts_with("unfinished pre-pause hosted call ")
}

fn bounded_notice(entries: &[String]) -> (String, usize) {
    const BOUND: usize = 16 * 1024;
    const TAIL: usize = 1024;
    let mut notice = String::new();
    let mut omitted = 0;
    for entry in entries {
        if notice.len() + entry.len() < BOUND - TAIL {
            notice.push_str(entry);
            notice.push('\n');
        } else {
            omitted += 1;
        }
    }
    if omitted > 0 {
        notice.push_str(&format!("{omitted} entries omitted from this bounded notice; runtime.continuation.manifest holds the full records.\n"));
    }
    (notice, omitted)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::harness::{Designation, Manifest};
    fn package() -> Package {
        let history: Conversation = serde_json::from_value(json!({
            "format":"outrig.conversation", "version":1, "turns":[], "promoted":[],
            "continuation":{"model_requests":{"spent":7,"limit":20,"warnings":[],"warned":[]}}
        }))
        .unwrap();
        Package::new(
            Manifest {
                version: 1,
                identity: "old-1".into(),
                sequence: 0,
                designation: Designation::default(),
                files: vec![],
                unsupported: vec![],
                quiesced: vec![],
                mount_captures: Vec::new(),
                uncontrolled: vec![],
                obligations: json!({}),
                dispositions: vec![],
                uncertainty: vec![],
            },
            [("primary".into(), history)].into(),
            Default::default(),
        )
    }
    #[tokio::test]
    async fn owner_root_history_selection_allows_retained_released_roots() {
        let base = package();
        let histories = ["released", "replacement"].map(|id| {
            let mut history = base.histories()["primary"].clone();
            history.agent = Some(
                serde_json::from_value(json!({
                    "id": id, "parent": "owner", "depth": 1, "model": "fast"
                }))
                .unwrap(),
            );
            (id.to_string(), history)
        });
        for selected in [None, Some("replacement"), Some("missing")] {
            let mut manifest = base.manifest().clone();
            manifest.obligations["root_id"] = json!(selected);
            let package = Package::new(manifest, histories.clone().into(), Default::default());
            let restored = load(
                package.into(),
                None,
                Reconciliation::default(),
                &ResumeOptions::default(),
                false,
            )
            .await;
            match selected {
                Some("replacement") => {
                    let restored = restored.unwrap();
                    assert_eq!(restored.root_id, "replacement");
                    assert_eq!(restored.history.agent.as_ref().unwrap().id, "replacement");
                    assert!(restored.package.histories().contains_key("released"));
                }
                expected => {
                    let Err(error) = restored else {
                        panic!("unexpected success for {expected:?}");
                    };
                    assert!(error.contains(if expected.is_none() {
                        "multiple owner roots"
                    } else {
                        "missing required root history"
                    }));
                }
            }
        }
    }

    #[test]
    fn validates_preserved_user_deliveries_before_starting_an_interpreter() {
        let package = package();
        let message = json!({"id":42,"body":"hello","sender":"user","skill":null,
            "received_at":"2026-06-10T12:00:00+00:00"});
        let mut manifest = package.manifest().clone();
        manifest.obligations["user_messages"] = json!([message]);
        let build =
            |manifest| Package::new(manifest, package.histories().clone(), Default::default());
        assert!(validate(&build(manifest.clone())).is_ok());
        for (field, value) in [
            ("id", json!(0)),
            ("body", json!({})),
            ("sender", json!("backend")),
            ("skill", json!(42)),
            ("received_at", json!("bad")),
        ] {
            let mut invalid = manifest.clone();
            invalid.obligations["user_messages"][0][field] = value;
            assert!(validate(&build(invalid)).is_err(), "{field}");
        }
        manifest.obligations["user_messages"] = json!([message, message]);
        assert!(
            validate(&build(manifest))
                .unwrap_err()
                .contains("duplicate")
        );
    }

    #[tokio::test]
    async fn accepted_result_ids_are_bounded_before_reserving_fresh_ids() {
        for id in [0, u64::MAX] {
            let original = package();
            let mut manifest = original.manifest().clone();
            manifest.obligations["accepted_results"] = json!([
                {"id":id, "agent":"primary", "value":"reply"}
            ]);
            let invalid = Package::new(manifest, original.histories().clone(), Default::default());
            let result = load(
                invalid.into(),
                None,
                Reconciliation::default(),
                &ResumeOptions::default(),
                true,
            )
            .await;
            assert!(
                matches!(result, Err(ref reason) if reason.contains("invalid accepted result request id"))
            );
        }
    }

    #[tokio::test]
    async fn validation_refuses_unknown_versions_and_missing_history_before_start() {
        let package = package();
        let mut manifest = package.manifest().clone();
        manifest.version = 77;
        let invalid = Package::new(
            manifest.clone(),
            package.histories().clone(),
            Default::default(),
        );
        assert!(validate(&invalid).unwrap_err().contains("version 77"));
        manifest.version = 1;
        let invalid = Package::new(manifest, Default::default(), Default::default());
        assert!(validate(&invalid).unwrap_err().contains("history part"));
    }
    #[tokio::test]
    async fn supplied_limit_keeps_the_spent_count_and_changes_notice() {
        let prepared = load(
            package().into(),
            None,
            Reconciliation::default(),
            &ResumeOptions {
                model_request_limit: Some(50),
                ..Default::default()
            },
            true,
        )
        .await
        .unwrap();
        assert_eq!(
            prepared
                .history
                .continuation
                .model_requests
                .as_ref()
                .unwrap()
                .spent,
            7
        );
        assert!(
            prepared
                .outcome(&json!({}), None)
                .notice
                .contains("7 spent of 50")
        );
        let prepared = load(
            package().into(),
            None,
            Reconciliation::default(),
            &ResumeOptions::default(),
            true,
        )
        .await
        .unwrap();
        assert!(
            prepared
                .outcome(&json!({}), None)
                .notice
                .contains("7 spent of 20")
        );
    }
    #[tokio::test]
    async fn checkpoint_identity_and_digest_are_verified_before_restore() {
        let package = package();
        let storage: Arc<dyn Storage> = Arc::new(crate::harness::cut::MemoryStorage::default());
        storage.stage("old-1", package.clone()).await.unwrap();
        let mut checkpoint = Checkpoint::for_package("old".into(), 1, None, &package);
        assert!(
            load(
                checkpoint.clone().into(),
                Some(&storage),
                Default::default(),
                &Default::default(),
                true
            )
            .await
            .is_ok()
        );
        checkpoint.digest = "wrong".into();
        assert!(
            load(
                checkpoint.into(),
                Some(&storage),
                Default::default(),
                &Default::default(),
                true
            )
            .await
            .err()
            .unwrap()
            .contains("digest mismatch")
        );
    }
    #[tokio::test]
    async fn ordered_notice_names_loss_changed_code_uncertainty_and_authoritative_answer() {
        let original = package();
        let mut manifest = original.manifest().clone();
        manifest
            .unsupported
            .push("scratch/ (not under a mount)".into());
        manifest.obligations = json!({"bindings":["repo"],"application":{"digest":"old"},
            "service_identities":{"uploads":"v1"}});
        manifest
            .uncertainty
            .push(json!({"operation":"upload","ticket":"u-42","state":"uncertain"}));
        let package = Package::new(manifest, original.histories().clone(), Default::default());
        let facts = Reconciliation {
            facts: vec![ReconciliationFact {
                source: "owner database".into(),
                fact: ReconciledFact::RequestAnswered {
                    channel: "questions".into(),
                    request_id: "42".into(),
                    answer: Some(json!("yes")),
                },
            }],
        };
        let mut prepared = load(package.into(), None, facts, &Default::default(), true)
            .await
            .unwrap();
        prepared.files.restored.push("index.json".into());
        let result = prepared.outcome(
            &json!({"application":{"digest":"new"},"service_identities":{"uploads":"v2"}}),
            None,
        );
        let positions: Vec<_> = [
            "Restored: \"index.json",
            "Omitted: \"scratch/",
            "Lost name:",
            "Changed:",
            "Uncertain operation",
            "Authoritative newer fact",
        ]
        .into_iter()
        .map(|needle| result.notice.find(needle).unwrap())
        .collect();
        assert!(positions.windows(2).all(|pair| pair[0] < pair[1]));
        assert!(result.notice.contains("u-42"));
        assert!(result.notice.contains("yes"));
        assert!(
            result
                .changed
                .iter()
                .any(|change| change.contains("old") && change.contains("new"))
        );
        assert!(
            result
                .changed
                .iter()
                .any(|change| change.contains("uploads"))
        );
    }
    #[test]
    fn notice_is_bounded_and_counts_whole_omitted_entries() {
        let entries = vec![
            "opening".into(),
            "x".repeat(20_000),
            "still included".into(),
        ];
        let (notice, omitted) = bounded_notice(&entries);
        assert_eq!(omitted, 1);
        assert!(notice.len() <= 16 * 1024);
        assert!(notice.contains("1 entries omitted"));
        assert!(notice.contains("runtime.continuation.manifest"));
    }
    #[test]
    fn a_designated_file_cannot_silently_disappear_from_the_package() {
        let original = package();
        let mut manifest = original.manifest().clone();
        manifest
            .designation
            .paths
            .push(crate::harness::DesignatedPath {
                path: "/workspace/required".into(),
                host_path: "/old/required".into(),
                agent: "primary".into(),
            });
        let incomplete = Package::new(manifest, original.histories().clone(), Default::default());
        assert!(
            validate(&incomplete)
                .unwrap_err()
                .contains("missing designated file part /workspace/required")
        );
    }
    #[tokio::test]
    async fn sourced_answers_do_not_overwrite_designated_data_with_the_same_name() {
        let original = package();
        let mut manifest = original.manifest().clone();
        manifest
            .designation
            .data
            .push(crate::harness::DesignatedDatum {
                name: "42".into(),
                r#type: "str".into(),
                value: json!("designated"),
                agent: "primary".into(),
            });
        let package = Package::new(manifest, original.histories().clone(), Default::default());
        let facts = Reconciliation::default().with_fact(
            "owner",
            ReconciledFact::RequestAnswered {
                channel: "questions".into(),
                request_id: "42".into(),
                answer: Some(json!("yes")),
            },
        );
        let prepared = load(package.into(), None, facts, &Default::default(), true)
            .await
            .unwrap();
        assert_eq!(prepared.data()["42"], json!("designated"));
        assert!(prepared.outcome(&json!({}), None).notice.contains("yes"));
    }
    #[tokio::test]
    async fn a_newer_uncertain_fact_supersedes_an_older_completion_claim() {
        let facts = [EffectOutcome::Completed, EffectOutcome::Uncertain]
            .into_iter()
            .fold(Reconciliation::default(), |facts, outcome| {
                facts.with_fact(
                    "ledger",
                    ReconciledFact::Effect {
                        ticket: "u-42".into(),
                        outcome,
                        detail: None,
                    },
                )
            });
        let prepared = load(package().into(), None, facts, &Default::default(), true)
            .await
            .unwrap();
        let records = vec![json!({"ticket":"u-42","operation":"upload"})];
        assert_eq!(prepared.unresolved(&records), records);
    }
    #[tokio::test]
    async fn legacy_calls_and_writer_observations_keep_their_origin_across_generations() {
        let original = package();
        let mut manifest = original.manifest().clone();
        manifest.uncontrolled = vec![
            "unfinished service call svc.upload (7)".into(),
            "unfinished pre-pause hosted call repo.push (9)".into(),
            "bindings process 123 (RPC held, background work unproven)".into(),
        ];
        let original = Package::new(manifest, original.histories().clone(), Default::default());
        let prepared = load(
            original.into(),
            None,
            Reconciliation::default(),
            &Default::default(),
            true,
        )
        .await
        .unwrap();
        let calls = prepared.carried_uncertainty();
        assert_eq!(calls.len(), 2);
        assert!(
            calls
                .iter()
                .all(|record| record["checkpoint"] == "old-1" && record.get("ticket").is_none())
        );
        let writers = prepared.historical_writer_observations();
        assert_eq!(writers.len(), 1);
        assert!(
            writers[0]["description"]
                .as_str()
                .unwrap()
                .contains("bindings process 123")
        );
        let mut next = prepared.package.manifest().clone();
        next.identity = "new-1".into();
        next.uncontrolled.clear();
        next.uncertainty = calls.clone();
        next.obligations["historical_writer_observations"] = json!(writers);
        let next = Package::new(
            next,
            prepared.package.histories().clone(),
            Default::default(),
        );
        let next = load(
            next.into(),
            None,
            Reconciliation::default(),
            &Default::default(),
            true,
        )
        .await
        .unwrap();
        assert_eq!(next.carried_uncertainty(), calls);
        assert_eq!(next.historical_writer_observations(), writers);
        let notice = next.outcome(&json!({}), None).notice;
        assert!(
            notice.contains("svc.upload")
                && notice.contains("repo.push")
                && notice.contains("old-1")
        );
        assert!(
            notice.contains("Historical writer observation")
                && notice.contains("not a current writer inventory")
        );
    }
    #[tokio::test]
    async fn legacy_nested_parent_is_compared_logically_without_rewriting_package_digest() {
        fn legacy(checkpoint: &Checkpoint) -> Value {
            json!({"session":checkpoint.session,"sequence":checkpoint.sequence,"since":checkpoint.since,
                "digest":checkpoint.digest,"resumed_from":checkpoint.resumed_from.as_deref().map(legacy)})
        }
        let original = package();
        let grand = Checkpoint::for_package("grand".into(), 1, None, &original);
        let parent = Checkpoint::for_package("parent".into(), 1, Some(Box::new(grand)), &original);
        let mut manifest = original.manifest().clone();
        manifest.identity = "next-1".into();
        manifest.obligations["resumed_from"] = legacy(&parent);
        let original = Package::new(manifest, original.histories().clone(), Default::default());
        let bytes = serde_json::to_vec(&original).unwrap();
        let checkpoint =
            Checkpoint::for_package("next".into(), 1, Some(Box::new(parent)), &original);
        let checkpoint: Checkpoint =
            serde_json::from_slice(&serde_json::to_vec(&legacy(&checkpoint)).unwrap()).unwrap();
        let adapter: Arc<dyn Storage> = Arc::new(crate::harness::cut::MemoryStorage::default());
        adapter
            .stage("next-1", serde_json::from_slice(&bytes).unwrap())
            .await
            .unwrap();
        let loaded = load(
            checkpoint.clone().into(),
            Some(&adapter),
            Reconciliation::default(),
            &Default::default(),
            true,
        )
        .await
        .unwrap();
        assert_eq!(loaded.checkpoint, Some(checkpoint));
        assert_eq!(serde_json::to_vec(&loaded.package).unwrap(), bytes);
        assert!(loaded.package.manifest().obligations["resumed_from"]["resumed_from"].is_object());
    }
}
