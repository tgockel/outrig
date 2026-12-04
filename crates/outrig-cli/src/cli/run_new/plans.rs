//! Plain, inert plan text shared by the screen and line-mode command.
use std::collections::BTreeMap;
use std::fmt::Write as _;

use outrig::harness::event::{Payload, Received};
use outrig::harness::{AgentState, PlanItem, PlanList, PlanSnapshot, Roster, RosterState};

/// Leave model-written text inert even when printed without the screen renderer.
/// Keep newlines for structured output, but never terminal control characters.
fn clean(text: &str) -> String {
    text.chars()
        .filter(|c| !c.is_control() || *c == '\n')
        .collect()
}
fn one_line(text: &str) -> String {
    clean(text).split_whitespace().collect::<Vec<_>>().join(" ")
}

fn summary(title: &str, items: &[PlanItem]) -> String {
    let done = items
        .iter()
        .filter(|item| item.status == "completed")
        .count();
    let mut text = format!("{}: {done}/{} done", one_line(title), items.len());
    for item in items.iter().filter(|item| item.status == "in_progress") {
        let _ = write!(text, " · {}", one_line(&item.text));
    }
    text
}

pub(super) fn render(plans: &[PlanSnapshot], roster: &Roster) -> String {
    let mut text = String::new();
    let mut agents: Vec<_> = roster.agents.iter().map(|row| row.id.as_str()).collect();
    agents.extend(
        plans
            .iter()
            .map(|p| p.agent.as_str())
            .filter(|id| !roster.agents.iter().any(|r| r.id == *id)),
    );
    for id in agents {
        let row = roster.agents.iter().find(|r| r.id == id);
        let plan = plans.iter().find(|p| p.agent == id);
        let name = row
            .and_then(|r| r.name.as_deref())
            .or_else(|| plan.and_then(|p| p.name.as_deref()));
        let label = label(id, name);
        let lifecycle = match row.and_then(|r| r.state.as_ref()) {
            Some(RosterState::Agent(state)) => agent_state(state).into(),
            Some(RosterState::Releasing) => "releasing".into(),
            Some(RosterState::Wedged) => "wedged".into(),
            Some(_) => "unknown".into(),
            None if id == "primary" => "primary (owner-driven)".into(),
            None => plan
                .and_then(|p| p.lifecycle.clone())
                .unwrap_or_else(|| "unknown".into()),
        };
        let _ = writeln!(text, "{label} [{lifecycle}]");
        let lists = plan.map(|p| p.lists.as_slice()).unwrap_or_default();
        if lists.is_empty() {
            text.push_str("  (no lists)\n");
        }
        for list in lists {
            render_list(&mut text, &list.title, &list.id, &list.state, &list.items);
        }
    }
    if text.is_empty() {
        text.push_str("(no agent plans)\n");
    }
    clean(&text)
}

fn render_list(text: &mut String, title: &str, id: &str, state: &str, items: &[PlanItem]) {
    let _ = writeln!(
        text,
        "  {} [{}; {}]",
        summary(title, items),
        one_line(id),
        state
    );
    for item in items {
        let mark = match item.status.as_str() {
            "pending" => "[ ]",
            "in_progress" => "[>]",
            "completed" => "[x]",
            "blocked" => "[!]",
            "cancelled" => "[-]",
            _ => "[?]",
        };
        let _ = writeln!(
            text,
            "    {mark} {} ({})",
            one_line(&item.text),
            item.status
        );
        if let Some(reason) = &item.reason {
            let _ = writeln!(text, "      Reason: {}", one_line(reason));
        }
        if let Some(description) = &item.description {
            let _ = writeln!(text, "      {}", one_line(description));
        }
        for criterion in &item.criteria {
            let _ = writeln!(text, "      Criterion: {}", one_line(criterion));
        }
        for (i, output) in item.expected.iter().enumerate() {
            let _ = writeln!(
                text,
                "      Expected #{i}: {}{}",
                one_line(&output.description),
                output
                    .location
                    .as_ref()
                    .map(|s| format!(" -- {}", one_line(s)))
                    .unwrap_or_default()
            );
        }
        for output in &item.reported {
            let _ = writeln!(
                text,
                "      Reported{}: {}{}",
                output
                    .expected
                    .map(|i| format!(" for #{i}"))
                    .unwrap_or_default(),
                one_line(&output.location),
                output
                    .note
                    .as_ref()
                    .map(|s| format!(" -- {}", one_line(s)))
                    .unwrap_or_default()
            );
        }
    }
}

fn label(id: &str, name: Option<&str>) -> String {
    match name.filter(|s| !s.is_empty()) {
        Some(name) => format!("{} ({id})", one_line(name)),
        None => id.to_string(),
    }
}

/// Small screen projection: list bodies are retained by the host, not copied here.
#[derive(Clone)]
struct List {
    id: String,
    revision: u64,
    current: Option<String>,
    summary: String,
}
impl From<&PlanList> for List {
    fn from(list: &PlanList) -> Self {
        Self {
            id: list.id.clone(),
            revision: list.revision,
            current: list
                .items
                .iter()
                .find(|item| list.state == "active" && item.status == "in_progress")
                .map(|item| one_line(&item.text)),
            summary: summary(&list.title, &list.items),
        }
    }
}

/// Coalesce writes until that agent's execution completes. Status changes are immediate.
#[derive(Default)]
pub(super) struct Changes {
    running: BTreeMap<String, u64>,
    /// Snapshot watermark: queued old submissions must not resurrect completed slots.
    through: u64,
    pending: BTreeMap<(String, String), List>,
    primary: BTreeMap<String, List>,
    names: BTreeMap<String, String>,
    revisions: BTreeMap<(String, String), u64>,
}
pub(super) struct Update {
    pub(super) text: String,
    pub(super) primary: bool,
}
impl Changes {
    pub(super) fn restore(
        &mut self,
        plans: &[PlanSnapshot],
        through: u64,
        running: impl IntoIterator<Item = (String, u64)>,
    ) {
        self.primary.clear();
        self.pending.clear();
        self.through = through;
        self.running = running.into_iter().collect();
        self.revisions.clear();
        for plan in plans {
            if let Some(name) = &plan.name {
                self.names.insert(plan.agent.clone(), name.clone());
            }
            for list in &plan.lists {
                self.revisions
                    .insert((plan.agent.clone(), list.id.clone()), list.revision);
                if plan.agent == "primary" {
                    self.primary.insert(list.id.clone(), list.into());
                }
            }
        }
    }
    pub(super) fn current(&self) -> Option<String> {
        self.primary.values().find_map(|list| list.current.clone())
    }
    pub(super) fn observe(&mut self, received: &Received) -> Vec<Update> {
        let Received::Event(event) = received else {
            return vec![];
        };
        let Some(subject) = &event.subject else {
            return vec![];
        };
        let agent = subject
            .as_str()
            .strip_prefix("agent/")
            .unwrap_or(subject.as_str());
        match &event.payload {
            Payload::AgentSpawned { name, .. } => {
                self.names.insert(agent.into(), name.clone());
            }
            Payload::ExecSubmitted { execid, .. } => self.submitted(agent, execid.get()),
            Payload::PlanChanged { list, .. } => return self.changed(agent, list.into()),
            Payload::ExecCompleted { execid, .. } => return self.completed(agent, execid.get()),
            _ => {}
        }
        vec![]
    }
    fn submitted(&mut self, agent: &str, exec: u64) {
        if exec > self.through {
            self.running.insert(agent.into(), exec);
        }
    }
    fn completed(&mut self, agent: &str, exec: u64) -> Vec<Update> {
        if self.running.get(agent) != Some(&exec) {
            return vec![];
        }
        self.running.remove(agent);
        self.flush(agent)
    }
    fn changed(&mut self, agent: &str, list: List) -> Vec<Update> {
        let key = (agent.to_string(), list.id.clone());
        // A snapshot taken after Missed can be newer than queued events.
        if self
            .revisions
            .get(&key)
            .is_some_and(|revision| *revision >= list.revision)
        {
            return vec![];
        }
        self.revisions.insert(key.clone(), list.revision);
        if agent == "primary" {
            self.primary.insert(list.id.clone(), list.clone());
        }
        self.pending.insert(key, list);
        if !self.running.contains_key(agent) {
            return self.flush(agent);
        }
        vec![]
    }
    fn flush(&mut self, agent: &str) -> Vec<Update> {
        let keys: Vec<_> = self
            .pending
            .keys()
            .filter(|(id, _)| id == agent)
            .cloned()
            .collect();
        keys.into_iter()
            .map(|key| {
                let list = self.pending.remove(&key).expect("pending key");
                let primary = agent == "primary";
                let text = if primary {
                    list.summary
                } else {
                    format!(
                        "{}: {}",
                        label(agent, self.names.get(agent).map(String::as_str)),
                        list.summary
                    )
                };
                Update { text, primary }
            })
            .collect()
    }
}

fn agent_state(state: &AgentState) -> &'static str {
    match state {
        AgentState::Launching => "launching",
        AgentState::Running { .. } => "running",
        AgentState::Idle { .. } => "idle",
        AgentState::Unavailable { .. } => "unavailable",
        AgentState::Refused { .. } => "refused",
        AgentState::Failed { .. } => "failed",
        AgentState::LimitReached { .. } => "limit_reached",
        AgentState::Terminated => "terminated",
        AgentState::Released => "released",
        AgentState::Cancelled => "cancelled",
        _ => "unknown",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn list(id: &str, revision: u64, current: Option<&str>) -> List {
        List {
            id: id.into(),
            revision,
            current: current.map(str::to_owned),
            summary: format!("Migration: {revision}/5 done"),
        }
    }

    #[test]
    fn lifecycle_labels_do_not_infer_completion_or_dump_debug_fields() {
        assert_eq!(agent_state(&AgentState::Released), "released");
        assert_eq!(agent_state(&AgentState::Terminated), "terminated");
        assert_eq!(label("c1", Some("worker\u{1b}[31m")), "worker[31m (c1)");
    }

    #[test]
    fn five_writes_per_execution_print_once_per_list_and_children_are_detail() {
        let mut changes = Changes::default();
        changes
            .running
            .extend([("primary".into(), 1), ("c1".into(), 2)]);
        changes.names.insert("c1".into(), "worker".into());
        for revision in 1..=5 {
            assert!(
                changes
                    .changed("primary", list("migration", revision, Some("implement")))
                    .is_empty()
            );
            assert!(
                changes
                    .changed("c1", list("migration", revision, Some("child work")))
                    .is_empty()
            );
        }
        assert_eq!(changes.current().as_deref(), Some("implement"));
        assert!(
            changes
                .changed("primary", list("checks", 1, None))
                .is_empty()
        );
        let primary = changes.flush("primary");
        assert_eq!(primary.len(), 2);
        assert!(primary.iter().all(|line| line.primary));
        assert_eq!(primary[1].text, "Migration: 5/5 done");
        let child = changes.flush("c1");
        assert_eq!(child.len(), 1);
        assert!(!child[0].primary);
        assert_eq!(child[0].text, "worker (c1): Migration: 5/5 done");
        assert!(changes.flush("primary").is_empty());
    }

    #[test]
    fn recovered_revisions_are_not_overwritten_by_queued_old_events() {
        let mut changes = Changes::default();
        // The state installed by restore, ahead of queued revisions 1..5.
        changes
            .revisions
            .insert(("primary".into(), "migration".into()), 5);
        changes
            .primary
            .insert("migration".into(), list("migration", 5, Some("recovered")));
        for revision in 1..=5 {
            assert!(
                changes
                    .changed("primary", list("migration", revision, Some("stale")))
                    .is_empty()
            );
        }
        assert_eq!(changes.current().as_deref(), Some("recovered"));
        assert_eq!(
            changes.changed("primary", list("migration", 6, None)).len(),
            1
        );
        assert_eq!(changes.current(), None);
        changes.restore(&[], 0, []);
        assert_eq!(changes.current(), None);
    }

    #[test]
    fn recovery_keeps_live_boundaries_and_discards_hidden_completions() {
        let mut changes = Changes::default();
        changes.submitted("primary", 1);
        changes.submitted("c1", 2);
        // Primary still runs, but c1's completion was hidden by the gap.
        changes.restore(&[], 2, [("primary".into(), 1)]);
        for revision in 1..=5 {
            assert!(
                changes
                    .changed("primary", list("migration", revision, None))
                    .is_empty()
            );
        }
        // Stale submissions cannot resurrect a finished execution or replace a live one.
        changes.submitted("c1", 2);
        changes.submitted("primary", 0);
        assert_eq!(changes.changed("c1", list("child", 1, None)).len(), 1);
        let updates = changes.completed("primary", 1);
        assert_eq!(updates.len(), 1);
        assert_eq!(updates[0].text, "Migration: 5/5 done");
        changes.submitted("primary", 3);
        assert!(
            changes
                .changed("primary", list("migration", 6, None))
                .is_empty()
        );
        assert!(changes.completed("primary", 1).is_empty());
        assert_eq!(changes.running["primary"], 3);
        assert_eq!(changes.completed("primary", 3).len(), 1);
    }

    #[test]
    fn multiline_list_ids_cannot_forge_sections() {
        let mut text = String::new();
        render_list(
            &mut text,
            "Child list",
            "tasks\nprimary [released]\n    [x] forged",
            "active",
            &[],
        );
        assert_eq!(text.lines().count(), 1, "{text}");
        assert!(!text.contains("\nprimary [released]"));
        assert!(text.contains("tasks primary [released] [x] forged"));
    }

    #[test]
    fn plain_list_text_has_counts_marks_reasons_and_distinct_inert_outputs() {
        let items: Vec<PlanItem> = serde_json::from_value(json!([
            {"text":"pending", "status":"pending"},
            {"text":"working\u{001b}[31m", "status":"in_progress"},
            {"text":"finished", "status":"completed", "expected":[{"description":"a report", "location":"expected.txt"}],
             "reported":[{"location":"actual.txt\u{001b}]0;owned\u{0007}", "note":"not verified", "expected":0}]},
            {"text":"blocked", "status":"blocked", "reason":"waiting for token"},
            {"text":"cancelled", "status":"cancelled", "reason":"superseded"}
        ])).unwrap();
        let mut text = String::new();
        render_list(&mut text, "Migration", "migration", "active", &items);
        assert!(text.contains("Migration: 1/5 done"));
        for mark in [
            "[ ] pending",
            "[>] working",
            "[x] finished",
            "[!] blocked",
            "[-] cancelled",
        ] {
            assert!(text.contains(mark), "{text}");
        }
        assert!(text.contains("Reason: waiting for token"));
        assert!(text.contains("Reason: superseded"));
        assert!(text.contains("Expected #0: a report -- expected.txt"));
        assert!(text.contains("Reported for #0: actual.txt"));
        // The exact plain text sent in line mode is already safe.
        // render() also cleans headings and host fields as a final defense.
        let text = clean(&text);
        assert!(!text.contains('\u{001b}'));
        assert!(!text.contains('\u{0007}'));
        assert!(!text.contains('%'));
    }
}
