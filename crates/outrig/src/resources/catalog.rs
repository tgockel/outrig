//! Pure catalog and lookup rules, independent of a serving backend.
use super::{AdmittedSource, ResourceSpec};
use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::sync::Arc;

/// Session-unique grant ID. Never reused, even after revocation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct SourceId(pub(super) u64);
impl SourceId {
    pub fn get(self) -> u64 {
        self.0
    }
}
/// Inode/handle generation belonging to a grant, never reused in a session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SourceGeneration(u64);
impl SourceGeneration {
    pub fn get(self) -> u64 {
        self.0
    }
}
/// Atomic catalog publication boundary. Directory cursors must retain and check it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CatalogRevision(u64);
impl CatalogRevision {
    pub fn get(self) -> u64 {
        self.0
    }
}

/// Authority assigned by the host-side transport, not a request body.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum RequesterClass {
    Seed,
    Human,
    Agent,
}

/// Revocation is idempotent only for a known grant. Unknown IDs are errors.
/// `Revoked` is the controller boundary, NOT an acknowledgment to the caller:
/// the backend must invalidate all handed-out inodes before acknowledging removal.
/// Reads admitted before the boundary may finish; later reads must be stale.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum RemovalResult {
    Revoked { revision: CatalogRevision },
    AlreadyRevoked,
}

#[derive(Debug)]
struct Grant {
    slot: String,
    generation: SourceGeneration,
    class: RequesterClass,
    source: Option<Arc<AdmittedSource>>,
    identity: (u64, u64),
}

/// Filesystem validation happens before taking the serving state's lock. Publication only
/// reads this proof and cached identities; the retained descriptor pins the admitted object.
pub(super) struct PreparedSource {
    source: Arc<AdmittedSource>,
    identity: (u64, u64),
}
impl PreparedSource {
    pub(super) fn new(source: AdmittedSource) -> io::Result<Self> {
        source.check()?;
        let identity = source.identity()?;
        Ok(Self {
            source: Arc::new(source),
            identity,
        })
    }
}

/// Bounded session catalog. Callers serialize operations and durably audit intent
/// before mutation and outcome before acknowledgment. This is not the controller.
/// At most 4096 grants (including tombstones) can ever be created in one catalog.
/// IDs increase in priority order; seeds are added in configuration order.
#[derive(Debug)]
pub struct SourceCatalog {
    slots: BTreeSet<String>,
    grants: BTreeMap<SourceId, Grant>,
    revision: CatalogRevision,
}

fn refused(message: &str) -> io::Error {
    io::Error::other(message)
}

impl SourceCatalog {
    pub fn new(slots: &[ResourceSpec]) -> io::Result<Self> {
        let names: BTreeSet<_> = slots.iter().map(|s| s.name().to_owned()).collect();
        if names.len() != slots.len() {
            return Err(refused("duplicate resource name"));
        }
        Ok(Self {
            slots: names,
            grants: BTreeMap::new(),
            revision: CatalogRevision::default(),
        })
    }
    pub fn revision(&self) -> CatalogRevision {
        self.revision
    }
    /// Refuse a directory iteration spanning catalog revisions; reopen it instead.
    pub fn check_revision(&self, revision: CatalogRevision) -> io::Result<()> {
        if self.revision != revision {
            return Err(io::Error::from_raw_os_error(nix::libc::ESTALE));
        }
        Ok(())
    }
    pub fn add(
        &mut self,
        slot: &str,
        source: AdmittedSource,
    ) -> io::Result<(SourceId, SourceGeneration)> {
        let prepared = PreparedSource::new(source)?;
        self.publish_prepared(slot, &prepared)
    }
    /// No filesystem I/O or descriptor destruction. Borrow the proof so even rejection leaves
    /// its final descriptor drop to the caller, after the serving lock has been released.
    pub(super) fn publish_prepared(
        &mut self,
        slot: &str,
        prepared: &PreparedSource,
    ) -> io::Result<(SourceId, SourceGeneration)> {
        self.validate_identity(slot, prepared.identity)?;
        let id = self.next_id();
        let generation = SourceGeneration(id.0);
        self.grants.insert(
            id,
            Grant {
                slot: slot.into(),
                generation,
                class: prepared.source.requester_class(),
                source: Some(prepared.source.clone()),
                identity: prepared.identity,
            },
        );
        self.revision.0 += 1;
        Ok((id, generation))
    }
    pub(super) fn validate_add(&self, slot: &str, source: &AdmittedSource) -> io::Result<()> {
        source.check()?;
        self.validate_identity(slot, source.identity()?)
    }
    fn validate_identity(&self, slot: &str, identity: (u64, u64)) -> io::Result<()> {
        if !self.slots.contains(slot) {
            return Err(refused("unknown resource slot"));
        }
        if self.grants.len() >= 4096 {
            return Err(refused("resource grant limit (4096) reached"));
        }
        if self
            .grants
            .values()
            .any(|g| g.slot == slot && g.source.is_some() && g.identity == identity)
        {
            return Err(refused("source already granted to this resource"));
        }
        Ok(())
    }
    pub(super) fn next_id(&self) -> SourceId {
        SourceId(self.grants.len() as u64 + 1)
    }
    pub(super) fn validate_remove(
        &self,
        id: SourceId,
        requester: RequesterClass,
    ) -> io::Result<()> {
        let grant = self
            .grants
            .get(&id)
            .ok_or_else(|| refused("unknown resource source ID"))?;
        if requester == RequesterClass::Seed
            || requester == RequesterClass::Agent && grant.class != RequesterClass::Agent
        {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "agents may remove only agent-added grants, session-wide",
            ));
        }
        Ok(())
    }
    /// Host-derived requester class. Every agent in the session may revoke any
    /// agent grant; none may revoke seeds or human grants, even already-revoked ones.
    pub fn remove(&mut self, id: SourceId, requester: RequesterClass) -> io::Result<RemovalResult> {
        let (result, _retired) = self.retire_source(id, requester)?;
        Ok(result)
    }
    /// Extract authority without closing its descriptor. Serving state must drop it only
    /// after releasing its mutex, just as it does for final inode and handle destruction.
    pub(super) fn retire_source(
        &mut self,
        id: SourceId,
        requester: RequesterClass,
    ) -> io::Result<(RemovalResult, Option<Arc<AdmittedSource>>)> {
        self.validate_remove(id, requester)?;
        let grant = self.grants.get_mut(&id).expect("validated grant");
        let retired = grant.source.take();
        if retired.is_none() {
            return Ok((RemovalResult::AlreadyRevoked, None));
        }
        self.revision.0 += 1;
        Ok((
            RemovalResult::Revoked {
                revision: self.revision,
            },
            retired,
        ))
    }
    /// Check this on EVERY new read admission, including reads from open handles.
    pub fn source(
        &self,
        id: SourceId,
        generation: SourceGeneration,
    ) -> io::Result<&AdmittedSource> {
        let source = self
            .grants
            .get(&id)
            .filter(|g| g.generation == generation)
            .and_then(|g| g.source.as_ref())
            .ok_or_else(|| io::Error::from_raw_os_error(nix::libc::ESTALE))?;
        source.check()?;
        Ok(source)
    }
    /// Clone authority under the catalog lock, then do filesystem I/O without that lock.
    pub(super) fn pinned_source(
        &self,
        id: SourceId,
        generation: SourceGeneration,
    ) -> io::Result<Arc<AdmittedSource>> {
        self.grants
            .get(&id)
            .filter(|g| g.generation == generation)
            .and_then(|g| g.source.clone())
            .ok_or_else(|| io::Error::from_raw_os_error(nix::libc::ESTALE))
    }

    /// Highest priority first. Revoked IDs do not reappear after re-addition.
    pub fn sources(&self, slot: &str) -> io::Result<Vec<(SourceId, SourceGeneration)>> {
        if !self.slots.contains(slot) {
            return Err(refused("unknown resource slot"));
        }
        Ok(self
            .grants
            .iter()
            .rev()
            .filter(|(_, g)| g.slot == slot && g.source.is_some())
            .map(|(id, g)| (*id, g.generation))
            .collect())
    }
}

/// Unsupported includes symlinks and special files: never expose a lower entry
/// merely because the winner cannot be served.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum EntryKind {
    File,
    Directory,
    Unsupported,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LayerEntry {
    pub source: SourceId,
    pub kind: EntryKind,
}
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum UnionEntry {
    Missing,
    File(SourceId),
    Directories(Vec<SourceId>),
    Refused,
}

/// Select one name from highest-priority to lowest-priority entries. A winning
/// directory merges lower directories only until a non-directory cuts them off.
/// The backend enumerates each name once in bytewise order, with a bounded buffer;
/// unsupported winners are omitted from listings and refused on direct lookup.
pub fn select_entry(entries: &[LayerEntry]) -> UnionEntry {
    match entries.first() {
        None => UnionEntry::Missing,
        Some(LayerEntry {
            kind: EntryKind::Unsupported,
            ..
        }) => UnionEntry::Refused,
        Some(LayerEntry {
            source,
            kind: EntryKind::File,
        }) => UnionEntry::File(*source),
        Some(LayerEntry {
            kind: EntryKind::Directory,
            ..
        }) => UnionEntry::Directories(
            entries
                .iter()
                .take_while(|e| e.kind == EntryKind::Directory)
                .map(|e| e.source)
                .collect(),
        ),
    }
}

#[cfg(test)]
mod tests;
