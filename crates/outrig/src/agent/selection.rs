//! Which member of an alias an agent's model calls start at.
//!
//! An alias is a preference order over models that serve the same weights.
//! Under its default policy, `head`, every call starts at the first member and
//! moves down the order on a failure, so one rate-limit window does not demote
//! the preferred member for the rest of a session (`failover.rs`). Under
//! `selection = "sticky"` the agent keeps a [`Pin`]: the member its next call
//! starts at. It begins at the head and moves only when a call leaves the
//! member it started at for a failure another member may not share -- an
//! outage, or a rate limit that outlasted the retry budget `strikes` calls in
//! a row -- and another member answers. A refused key, a reply refused for its
//! content, or any other failure ends the call where it is, and a member
//! passed over because the call does not fit its window leaves the pin as it
//! was.
//!
//! The pin is the agent's, as its [`CallSlot`](super::ledger::CallSlot) is:
//! the chain reads and moves it, an export saves it by name
//! ([`ModelSelection`]), an attach restores it by name, and a child launched on
//! the same alias starts where its parent's calls start. It never moves back on
//! its own: when every member after the pin fails, the call goes on from the
//! head, and the pin lands on whichever member answers.

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use serde_json::Map;

use super::resolve::ResolvedAgent;
use crate::config::{Model, Selection};
use crate::harness::FailureClass;
use crate::harness::event::Payload;
use crate::harness::history::ModelSelection;

/// How an alias chooses the member each call starts at: its row's `selection`
/// and `strikes`, settled.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum Policy {
    /// Every call starts at the head.
    #[default]
    Head,
    /// A call starts at the pin, which moves once the member there has had a
    /// rate limit outlast its retry budget `strikes` calls in a row, or failed
    /// in an outage.
    Sticky { strikes: u32 },
}

impl Policy {
    /// The policy alias row `row` sets.
    pub(crate) fn of(row: &Model) -> Self {
        match row.selection.unwrap_or_default() {
            Selection::Sticky => Self::Sticky {
                strikes: row.strikes.unwrap_or(1).max(1),
            },
            _ => Self::Head,
        }
    }

    fn selection(self) -> Selection {
        match self {
            Self::Head => Selection::Head,
            Self::Sticky { .. } => Selection::Sticky,
        }
    }
}

/// Which member an agent's next model call starts at, shared by its chain and
/// everything that reads the agent: see the [module](self). The default, for
/// an agent on no alias, always starts at the first, as every chain of one
/// does.
#[derive(Clone, Default)]
pub(crate) struct Pin(Arc<Inner>);

#[derive(Default)]
struct Inner {
    /// The alias the agent runs on, or `None` for a model named directly.
    alias: Option<String>,
    /// How it chooses among its members: `Head` for a model named directly.
    policy: Policy,
    /// The members, in the alias's order: the chain's candidates.
    members: Vec<String>,
    at: Mutex<At>,
}

/// Where an agent's calls started as a child it launched was admitted: the
/// alias it ran on and that alias's member. A snapshot, so a call of the
/// parent's that moves its pin while the child is still being made does not
/// move where the child starts.
#[derive(Debug, Clone)]
pub(crate) struct Launched {
    alias: String,
    member: String,
}

#[derive(Default)]
struct At {
    /// The member the next call starts at, by its place in the order.
    index: usize,
    /// The calls in a row on which that member's rate limit outlasted the
    /// retry budget.
    strikes: u32,
}

impl Pin {
    /// The pin of an agent resolved as `resolved`. On a sticky alias it starts
    /// at the member `saved` names, when the agent is attached to a
    /// conversation that saved one, or else where its parent's calls started
    /// as its launch was admitted, `parent`, when the parent ran on the same
    /// alias: by name, wherever that member stands in the order, and at the
    /// head when no member has the name. Anywhere else, and on any other
    /// alias, at the head.
    pub(crate) fn new(
        resolved: &ResolvedAgent,
        saved: Option<&ModelSelection>,
        parent: Option<&Launched>,
    ) -> Self {
        Self(Arc::new(Inner {
            alias: resolved.selection.is_some().then(|| resolved.model.clone()),
            policy: resolved.selection.unwrap_or_default(),
            members: resolved
                .candidates
                .iter()
                .map(|candidate| candidate.model_name.clone())
                .collect(),
            at: Mutex::default(),
        }))
        .placed(saved, parent)
    }

    /// This pin, placed as [`Pin::new`] says from `saved` and `parent`.
    fn placed(self, saved: Option<&ModelSelection>, parent: Option<&Launched>) -> Self {
        if self.sticky() {
            let member = match (saved, parent) {
                (Some(saved), _) => Some(saved.member.as_str()),
                (None, Some(parent)) if self.alias() == Some(parent.alias.as_str()) => {
                    Some(parent.member.as_str())
                }
                _ => None,
            };
            let index = member.and_then(|member| self.place(member)).unwrap_or(0);
            self.at().index = index;
        }
        self
    }

    fn at(&self) -> MutexGuard<'_, At> {
        self.0.at.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn sticky(&self) -> bool {
        matches!(self.0.policy, Policy::Sticky { .. })
    }

    /// The place of the member named `member` in the order, if one is.
    fn place(&self, member: &str) -> Option<usize> {
        self.0.members.iter().position(|own| own == member)
    }

    /// The alias the agent runs on, or `None` for a model named directly.
    pub(crate) fn alias(&self) -> Option<&str> {
        self.0.alias.as_deref()
    }

    /// The place in the alias's order of the member the next call starts at.
    pub(crate) fn start(&self) -> usize {
        self.at().index
    }

    /// The member the next call starts at, for an agent on an alias.
    pub(crate) fn member(&self) -> Option<String> {
        self.alias()?;
        self.0.members.get(self.start()).cloned()
    }

    /// Where the agent's calls start now, for a child it launches to start
    /// from: `None` on a model named directly.
    pub(crate) fn launched(&self) -> Option<Launched> {
        Some(Launched {
            alias: self.0.alias.clone()?,
            member: self.member()?,
        })
    }

    /// A member failed a call with `class`, `first` saying it is the member
    /// the call started at: whether the call moves on from it. Under `head`,
    /// any failure does. Under `sticky`, an outage and a call too large for
    /// the member do; a rate limit is a strike on the first member, and moves
    /// the call once it is the `strikes`-th in a row, and on any later member
    /// moves it; nothing else does.
    pub(crate) fn failed(&self, first: bool, class: FailureClass) -> bool {
        let Policy::Sticky { strikes } = self.0.policy else {
            return true;
        };
        match class {
            FailureClass::Outage | FailureClass::ContextWindow => true,
            FailureClass::RateLimited if !first => true,
            FailureClass::RateLimited => {
                let mut at = self.at();
                at.strikes += 1;
                at.strikes >= strikes
            }
            _ => false,
        }
    }

    /// The member at `index` answered a call that left the member it started
    /// at for `left`, or, with `None`, the member it started at answered it,
    /// which clears that member's strikes. Under `sticky`, when `left` is an
    /// outage or a rate limit the pin moves to `index`: the class it moved
    /// for. A call passed over for its size leaves the pin.
    pub(crate) fn answered(
        &self,
        index: usize,
        left: Option<FailureClass>,
    ) -> Option<FailureClass> {
        let mut at = self.at();
        let Some(left) = left else {
            at.strikes = 0;
            return None;
        };
        if !self.sticky() || !matches!(left, FailureClass::Outage | FailureClass::RateLimited) {
            return None;
        }
        *at = At { index, strikes: 0 };
        Some(left)
    }

    /// What an attach made of `saved`, the member a conversation saved, as the
    /// event that says it. Read before the agent's first call, which is when
    /// the pin is still where [`Pin::new`] put it.
    pub(crate) fn restored(&self, saved: &ModelSelection) -> Payload {
        let sticky = self.sticky();
        Payload::ModelSelectionRestored {
            alias: self.0.alias.clone(),
            member: sticky.then(|| self.member()).flatten(),
            requested: saved.member.clone(),
            order: self.0.members.clone(),
            fallback: sticky && self.place(&saved.member).is_none(),
            policy: self.0.alias.as_ref().map(|_| self.0.policy.selection()),
        }
    }

    /// The pin, as an export saves it: for an agent on a sticky alias only.
    pub(crate) fn read(&self) -> Option<ModelSelection> {
        if !self.sticky() {
            return None;
        }
        Some(ModelSelection {
            alias: self.0.alias.clone()?,
            member: self.member()?,
            order: self.0.members.clone(),
            policy: Selection::Sticky,
            other: Map::new(),
        })
    }

    /// This pin, at the member named `member`, for a test whose calls start
    /// there.
    #[cfg(test)]
    pub(crate) fn starting_at(self, member: &str) -> Self {
        self.at().index = self.place(member).expect("a member of that name");
        self
    }

    /// A pin over `members` on alias `alias` under `policy`, for a test that
    /// builds a chain without resolving one.
    #[cfg(test)]
    pub(crate) fn over(alias: &str, policy: Policy, members: &[&str]) -> Self {
        Self(Arc::new(Inner {
            alias: Some(alias.to_string()),
            policy,
            members: members.iter().map(|member| member.to_string()).collect(),
            at: Mutex::default(),
        }))
    }
}

#[cfg(test)]
mod tests {
    use serde_json::Map;

    use super::{Pin, Policy};
    use crate::config::{Model, Selection};
    use crate::harness::FailureClass;
    use crate::harness::history::ModelSelection;

    /// A child on its parent's sticky alias starts where the parent's calls
    /// started as the launch was admitted, though a call of the parent's moves
    /// them on before the child is made; a conversation the child is attached
    /// to says where it starts over that, and a child on another alias starts
    /// at its head.
    #[test]
    fn a_child_starts_where_its_parents_calls_started_as_it_launched() {
        let sticky = Policy::Sticky { strikes: 1 };
        let members = ["a", "b", "c"];
        let parent = Pin::over("smart", sticky, &members).starting_at("b");
        let launched = parent.launched().expect("on an alias");
        assert_eq!(
            parent.answered(2, Some(FailureClass::Outage)),
            Some(FailureClass::Outage)
        );
        assert_eq!(parent.member().as_deref(), Some("c"), "the parent moved on");

        let child = || Pin::over("smart", sticky, &members);
        let started = child().placed(None, Some(&launched));
        assert_eq!(started.member().as_deref(), Some("b"));
        let saved = ModelSelection {
            alias: "smart".to_string(),
            member: "a".to_string(),
            order: Vec::new(),
            policy: Selection::Sticky,
            other: Map::new(),
        };
        let attached = child().placed(Some(&saved), Some(&launched));
        assert_eq!(attached.member().as_deref(), Some("a"));
        let other = Pin::over("other", sticky, &members).placed(None, Some(&launched));
        assert_eq!(other.member().as_deref(), Some("a"));
    }

    /// An alias row's `selection` and `strikes`, settled: unset or `head` is
    /// `Head`, and `sticky` takes `strikes`, 1 unless set.
    #[test]
    fn an_alias_rows_policy_is_settled_from_its_keys() {
        let row = |selection, strikes| {
            let mut row = Model::alias(["a", "b"]);
            row.selection = selection;
            row.strikes = strikes;
            Policy::of(&row)
        };
        assert_eq!(row(None, None), Policy::Head);
        assert_eq!(row(Some(Selection::Head), None), Policy::Head);
        assert_eq!(
            row(Some(Selection::Sticky), None),
            Policy::Sticky { strikes: 1 }
        );
        assert_eq!(
            row(Some(Selection::Sticky), Some(3)),
            Policy::Sticky { strikes: 3 }
        );
    }
}
