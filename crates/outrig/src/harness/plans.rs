//! Immutable agent plan records, read without consulting the event stream.
use serde::{Deserialize, Serialize};

/// One immutable list record, including archived lists.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PlanList {
    /// The permanent host-assigned id.
    pub id: String,
    /// The declared list title.
    pub title: String,
    /// active or archived.
    pub state: String,
    /// The revision at the last accepted write.
    pub revision: u64,
    /// Items in declared order.
    pub items: Vec<PlanItem>,
    #[serde(skip)]
    pub(crate) next: u64,
}

/// An inert expected output.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PlanExpectedOutput {
    /// Inert description supplied by the agent.
    pub description: String,
    /// Inert location; never opened or checked.
    #[serde(default)]
    pub location: Option<String>,
}

/// An inert reported output.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PlanReportedOutput {
    /// Inert location; never opened or checked.
    pub location: String,
    /// Optional inert note.
    #[serde(default)]
    pub note: Option<String>,
    /// Index into this item's expected outputs, or an unassociated output.
    #[serde(default)]
    pub expected: Option<usize>,
}

/// An agent-declared item; completion is an assertion, not verification.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PlanItem {
    /// The permanent host-assigned id.
    #[serde(default)]
    pub id: String,
    /// The revision at the last accepted write.
    #[serde(default)]
    pub revision: u64,
    /// The declared item text.
    pub text: String,
    /// pending, in_progress, completed, blocked or cancelled.
    #[serde(default = "pending")]
    pub status: String,
    /// Inert description supplied by the agent.
    #[serde(default)]
    pub description: Option<String>,
    /// The agent's reason; required for blocked and cancelled.
    #[serde(default)]
    pub reason: Option<String>,
    /// Inert acceptance criteria.
    #[serde(default)]
    pub criteria: Vec<String>,
    /// Inert expected outputs.
    #[serde(default)]
    pub expected: Vec<PlanExpectedOutput>,
    /// The outputs the agent reports leaving.
    #[serde(default)]
    pub reported: Vec<PlanReportedOutput>,
}

fn pending() -> String {
    "pending".into()
}

/// An agent's declarations and the lifecycle the session observed, kept separate.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[non_exhaustive]
pub struct PlanSnapshot {
    /// The agent id used by events and the roster.
    pub agent: String,
    /// The launch name, retained after release; None for the primary.
    pub name: Option<String>,
    /// The last observed child lifecycle; None for the primary, as in the roster.
    /// A release never rewrites declared item statuses.
    pub lifecycle: Option<String>,
    /// The agent-wide accepted-write counter, not the roster sequence.
    pub revision: u64,
    /// All lists in id order, archived lists included.
    pub lists: Vec<PlanList>,
}

/// The final plan counts of one agent in a shutdown report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[non_exhaustive]
pub struct AgentPlanSummary {
    /// The agent id.
    pub agent: String,
    /// All its lists, including archived lists, in id order.
    pub lists: Vec<PlanSummary>,
}

/// A list's last revision and item counts by declared status.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[non_exhaustive]
pub struct PlanSummary {
    /// The list's permanent id.
    pub id: String,
    /// The last accepted list revision.
    pub revision: u64,
    /// Counts for all five statuses, including zero counts.
    pub counts: std::collections::BTreeMap<String, usize>,
}
