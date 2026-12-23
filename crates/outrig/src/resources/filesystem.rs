//! Bounded union state. Disk I/O and invalidations never run with `State` locked.
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{OsStr, OsString};
use std::fs::{File, Metadata};
use std::io;
use std::os::unix::fs::{FileExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicUsize, Ordering},
};
use std::time::{Duration, SystemTime};

use fuser::*;
use nix::libc;

use super::{
    AdmittedSource, CatalogRevision, RequesterClass, ResourceSpec, SourceCatalog, SourceGeneration,
    SourceId,
};

const MAX_INODES: usize = 16_384;
const MAX_HANDLES: usize = 4096;
const MAX_NODE_LAYERS: usize = 65_536;
const MAX_DIRECTORY_ENTRIES: usize = 8192;
const MAX_DIRECTORY_BYTES: usize = 1024 * 1024;
const MAX_BUFFERED_BYTES: usize = 16 * 1024 * 1024;
const MAX_READ: usize = 1024 * 1024;

type Layer = (SourceId, SourceGeneration, Arc<AdmittedSource>);
type Entries = Vec<(u64, OsString, FileType)>;
type RevokedSource = (Vec<(String, u64)>, Option<Arc<AdmittedSource>>);

struct LayerCharge {
    used: Arc<AtomicUsize>,
    count: usize,
}
impl Drop for LayerCharge {
    fn drop(&mut self) {
        self.used.fetch_sub(self.count, Ordering::Relaxed);
    }
}

struct DirectoryIdentity {
    dev: u64,
    ino: u64,
    // Keep every layer pinned, including lower directories, to prevent inode reuse.
    pin: File,
}

pub(super) struct Node {
    ino: u64,
    slot: String,
    path: PathBuf,
    layers: Vec<Layer>,
    file: File,
    directory: bool,
    directory_identities: Vec<DirectoryIdentity>,
    #[cfg(test)]
    _drop_probe: Option<tests::DropProbe>,
    #[cfg(test)]
    traversal_hook: Option<tests::TraversalHook>,
    revision: CatalogRevision,
    // Keep descriptor accounting charged until even a slow final backing close completes.
    layer_charge: Option<LayerCharge>,
}

struct Parents {
    path: PathBuf,
    layers: Vec<Layer>,
    revision: CatalogRevision,
    node: Option<Arc<Node>>,
}

impl Parents {
    fn anchor(&self, index: usize) -> &File {
        match &self.node {
            Some(node) => &node.directory_identities[index].pin,
            None => self.layers[index].2.descriptor(),
        }
    }
}

struct Directory {
    revision: CatalogRevision,
    entries: Entries,
    bytes: usize,
}
enum Handle {
    File(Arc<Node>),
    Directory(Option<Arc<Node>>, Directory),
}

pub(super) struct State {
    pub(super) catalog: SourceCatalog,
    nodes: BTreeMap<u64, Arc<Node>>,
    handles: BTreeMap<u64, Handle>,
    next_inode: u64,
    next_handle: u64,
    buffered_bytes: usize,
    node_layers: Arc<AtomicUsize>,
    connected: bool,
}

impl State {
    pub(super) fn new(specs: &[ResourceSpec]) -> io::Result<Self> {
        Ok(Self {
            catalog: SourceCatalog::new(specs)?,
            nodes: BTreeMap::new(),
            handles: BTreeMap::new(),
            next_inode: 2,
            next_handle: 1,
            buffered_bytes: 0,
            node_layers: Arc::new(AtomicUsize::new(0)),
            connected: true,
        })
    }
    fn live(&self) -> io::Result<()> {
        if self.connected {
            Ok(())
        } else {
            Err(error(libc::ESTALE))
        }
    }
    pub(super) fn disconnect(&mut self) {
        self.connected = false;
    }
    fn check(&self, node: &Node) -> io::Result<()> {
        self.live()?;
        for (id, generation, _) in &node.layers {
            self.catalog.pinned_source(*id, *generation)?;
        }
        if node.directory {
            self.catalog.check_revision(node.revision)?;
        }
        Ok(())
    }
    fn node(&self, ino: u64) -> io::Result<Arc<Node>> {
        self.live()?;
        let node = self.nodes.get(&ino).ok_or_else(|| error(libc::ESTALE))?;
        self.check(node)?;
        Ok(node.clone())
    }
    /// Called by CONTROL. The caller unlocks before dropping the retired source or notifying.
    pub(super) fn revoke(&mut self, id: SourceId) -> io::Result<RevokedSource> {
        let (_, retired) = self.catalog.retire_source(id, RequesterClass::Human)?;
        let mut inodes = BTreeSet::new();
        let mut collect = |node: &Node| {
            if node.layers.iter().any(|(source, _, _)| *source == id) {
                inodes.insert((node.slot.clone(), node.ino));
            }
        };
        for node in self.nodes.values() {
            collect(node);
        }
        for handle in self.handles.values() {
            match handle {
                Handle::File(node) | Handle::Directory(Some(node), _) => collect(node),
                Handle::Directory(None, _) => {}
            }
        }
        // Inode numbers are session-global, while a notifier belongs to one slot.
        // The daemon retains the source's slot to select the correct notifier.
        Ok((inodes.into_iter().collect(), retired))
    }
    fn handle(&mut self, handle: Handle) -> io::Result<u64> {
        if self.handles.len() >= MAX_HANDLES {
            return Err(error(libc::EMFILE));
        }
        let bytes = match &handle {
            Handle::Directory(_, d) => d.bytes,
            _ => 0,
        };
        if bytes > MAX_BUFFERED_BYTES - self.buffered_bytes {
            return Err(error(libc::ENOMEM));
        }
        let id = self.next_handle;
        self.next_handle = id.checked_add(1).ok_or_else(|| error(libc::EOVERFLOW))?;
        self.buffered_bytes += bytes;
        self.handles.insert(id, handle);
        Ok(id)
    }
    /// Extract only: closing backing descriptors must happen after unlocking State.
    fn release(&mut self, handle: u64) -> Option<Handle> {
        let retired = self.handles.remove(&handle);
        if let Some(Handle::Directory(_, d)) = &retired {
            self.buffered_bytes -= d.bytes;
        }
        retired
    }
}

fn error(errno: i32) -> io::Error {
    io::Error::from_raw_os_error(errno)
}
fn errno(e: io::Error) -> Errno {
    Errno::from_i32(e.raw_os_error().unwrap_or(libc::EIO))
}
fn unsupported(e: &io::Error) -> bool {
    matches!(e.raw_os_error(), Some(libc::ELOOP | libc::EOPNOTSUPP))
}

pub(super) struct ResourceFs {
    pub(super) slot: String,
    pub(super) state: Arc<Mutex<State>>,
    pub(super) uid: u32,
    pub(super) gid: u32,
    #[cfg(test)]
    pub(super) read_gate: Option<Arc<tests::ReadGate>>,
}

impl ResourceFs {
    fn forget_node(&self, ino: u64) {
        let retired = { self.state.lock().unwrap().nodes.remove(&ino) };
        drop(retired);
    }

    fn release_handle(&self, handle: u64) {
        let retired = { self.state.lock().unwrap().release(handle) };
        drop(retired);
    }

    /// A saved nonroot path must still name every directory that contributed to it.
    /// This performs backing I/O and must never be called with State locked.
    fn validate_directory(&self, node: &Node) -> io::Result<()> {
        for ((_, _, source), expected) in node.layers.iter().zip(&node.directory_identities) {
            let current = source.inspect_relative(&node.path).map_err(|e| {
                if matches!(
                    e.raw_os_error(),
                    Some(libc::ENOENT | libc::ENOTDIR | libc::ELOOP | libc::EOPNOTSUPP)
                ) {
                    error(libc::ESTALE)
                } else {
                    e
                }
            })?;
            let metadata = current.metadata()?;
            if !metadata.is_dir()
                || (metadata.dev(), metadata.ino()) != (expected.dev, expected.ino)
            {
                return Err(error(libc::ESTALE));
            }
        }
        Ok(())
    }

    fn parents(&self, ino: u64) -> io::Result<Parents> {
        let (path, layers, revision, node) = {
            let state = self.state.lock().unwrap();
            state.live()?;
            let revision = state.catalog.revision();
            if ino == 1 {
                let layers = state
                    .catalog
                    .sources(&self.slot)?
                    .into_iter()
                    .map(|(id, generation)| {
                        Ok((id, generation, state.catalog.pinned_source(id, generation)?))
                    })
                    .collect::<io::Result<_>>()?;
                (PathBuf::new(), layers, revision, None)
            } else {
                let node = state.node(ino)?;
                if !node.directory {
                    return Err(error(libc::ENOTDIR));
                }
                (node.path.clone(), node.layers.clone(), revision, Some(node))
            }
        };
        if let Some(node) = &node {
            self.validate_directory(node)?;
            #[cfg(test)]
            if let Some(hook) = &node.traversal_hook {
                (hook.0)(true);
            }
        }
        Ok(Parents {
            path,
            layers,
            revision,
            node,
        })
    }

    fn finish_traversal(&self, parents: &Parents) -> io::Result<()> {
        if let Some(node) = &parents.node {
            #[cfg(test)]
            if let Some(hook) = &node.traversal_hook {
                (hook.0)(false);
            }
            self.validate_directory(node)?;
        }
        Ok(())
    }

    fn resolve(&self, parents: &Parents, name: &OsStr, open_contents: bool) -> io::Result<Node> {
        let mut selected = Vec::new();
        let mut file = None;
        let mut directory = false;
        let mut directory_identities = Vec::new();
        for (index, (id, generation, source)) in parents.layers.iter().enumerate() {
            // Inspect before opening for I/O: a lower regular file stops a directory
            // union even when its contents cannot be read. It is not a winning file.
            let opened = match source.inspect_beneath(parents.anchor(index), Path::new(name)) {
                Ok(file) => file,
                Err(e) if e.raw_os_error() == Some(libc::ENOENT) => continue,
                Err(e) if unsupported(&e) && file.is_some() => break,
                Err(e) => return Err(e),
            };
            let metadata = opened.metadata()?;
            let is_dir = metadata.is_dir();
            if file.is_some() && !is_dir {
                break;
            }
            selected.push((*id, *generation, source.clone()));
            if file.is_none() {
                directory = is_dir;
                // Reopen only this inspected descriptor, never the source pathname.
                file = Some(if open_contents {
                    source.open_inspected(&opened)?
                } else {
                    opened.try_clone()?
                });
            }
            if is_dir {
                directory_identities.push(DirectoryIdentity {
                    dev: metadata.dev(),
                    ino: metadata.ino(),
                    pin: opened,
                });
            }
            if !is_dir {
                break;
            }
        }
        Ok(Node {
            ino: 0,
            slot: self.slot.clone(),
            path: parents.path.join(name),
            layers: selected,
            file: file.ok_or_else(|| error(libc::ENOENT))?,
            directory,
            directory_identities,
            #[cfg(test)]
            _drop_probe: None,
            #[cfg(test)]
            traversal_hook: None,
            revision: parents.revision,
            layer_charge: None,
        })
    }

    fn lookup_node(&self, parent: u64, name: &OsStr) -> io::Result<Arc<Node>> {
        if name.is_empty()
            || Path::new(name).components().count() != 1
            || name == "."
            || name == ".."
            || Path::new(name).is_absolute()
        {
            return Err(error(libc::EINVAL));
        }
        let parents = self.parents(parent)?;
        let resolved = self.resolve(&parents, name, true);
        // Persistent replacement is stale; a rename/restore cannot redirect traversal
        // because resolve uses each retained directory descriptor, not parents.path.
        self.finish_traversal(&parents)?;
        let mut node = resolved?;
        let mut state = self.state.lock().unwrap();
        state.check(&node)?;
        state.catalog.check_revision(parents.revision)?;
        if state.nodes.len() >= MAX_INODES {
            return Err(error(libc::ENOSPC));
        }
        if state.node_layers.load(Ordering::Relaxed) + node.layers.len() > MAX_NODE_LAYERS {
            return Err(error(libc::ENOMEM));
        }
        state
            .node_layers
            .fetch_add(node.layers.len(), Ordering::Relaxed);
        node.layer_charge = Some(LayerCharge {
            used: state.node_layers.clone(),
            count: node.layers.len(),
        });
        node.ino = state.next_inode;
        state.next_inode = node
            .ino
            .checked_add(1)
            .ok_or_else(|| error(libc::EOVERFLOW))?;
        let node = Arc::new(node);
        state.nodes.insert(node.ino, node.clone());
        Ok(node)
    }

    fn listing(&self, ino: u64) -> io::Result<Directory> {
        let parents = self.parents(ino)?;
        let listing = self.collect_listing(ino, &parents);
        self.finish_traversal(&parents)?;
        self.state
            .lock()
            .unwrap()
            .catalog
            .check_revision(parents.revision)?;
        listing
    }

    fn collect_listing(&self, ino: u64, parents: &Parents) -> io::Result<Directory> {
        let mut names = BTreeSet::new();
        let mut bytes = 256;
        for (index, (_, _, source)) in parents.layers.iter().enumerate() {
            // Enumerate the same retained object used for child resolution. Reopening
            // its descriptor gives this listing an independent directory cursor.
            let directory = source.open_inspected(parents.anchor(index))?;
            let mut directory =
                nix::dir::Dir::from_fd(directory.into()).map_err(io::Error::from)?;
            for entry in directory.iter() {
                let entry = entry.map_err(io::Error::from)?;
                use std::os::unix::ffi::OsStrExt;
                let name = OsStr::from_bytes(entry.file_name().to_bytes());
                if name == "." || name == ".." || names.contains(name) {
                    continue;
                }
                // Include allocation overhead and the name before inserting, not after collecting.
                let cost = name.len() + 128;
                if names.len() >= MAX_DIRECTORY_ENTRIES || bytes + cost > MAX_DIRECTORY_BYTES {
                    return Err(error(libc::EOVERFLOW));
                }
                bytes += cost;
                names.insert(name.to_owned());
            }
        }
        let mut entries = vec![
            (ino, OsString::from("."), FileType::Directory),
            (1, OsString::from(".."), FileType::Directory),
        ];
        for name in names {
            match self.resolve(parents, &name, false) {
                Ok(node) => entries.push((
                    0,
                    name,
                    if node.directory {
                        FileType::Directory
                    } else {
                        FileType::RegularFile
                    },
                )),
                Err(e) if unsupported(&e) || e.raw_os_error() == Some(libc::ENOENT) => {}
                Err(e) => return Err(e),
            }
        }
        Ok(Directory {
            revision: parents.revision,
            entries,
            bytes,
        })
    }

    fn attributes(&self, ino: u64, metadata: Option<Metadata>) -> FileAttr {
        let dir = metadata.as_ref().is_none_or(Metadata::is_dir);
        FileAttr {
            ino: INodeNo(ino),
            size: metadata.as_ref().map_or(0, Metadata::len),
            blocks: metadata.as_ref().map_or(0, MetadataExt::blocks),
            atime: metadata
                .as_ref()
                .and_then(|m| m.accessed().ok())
                .unwrap_or(SystemTime::UNIX_EPOCH),
            mtime: metadata
                .as_ref()
                .and_then(|m| m.modified().ok())
                .unwrap_or(SystemTime::UNIX_EPOCH),
            ctime: SystemTime::UNIX_EPOCH,
            crtime: SystemTime::UNIX_EPOCH,
            kind: if dir {
                FileType::Directory
            } else {
                FileType::RegularFile
            },
            perm: if dir { 0o555 } else { 0o444 },
            nlink: 1,
            uid: self.uid,
            gid: self.gid,
            rdev: 0,
            blksize: 4096,
            flags: 0,
        }
    }
}

impl Filesystem for ResourceFs {
    fn init(&mut self, _: &Request, config: &mut KernelConfig) -> io::Result<()> {
        config.remove_capabilities(InitFlags::FUSE_DIRECT_IO_ALLOW_MMAP);
        Ok(())
    }
    fn lookup(&self, _: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEntry) {
        let result = self.lookup_node(parent.0, name).and_then(|node| {
            Ok((
                self.attributes(node.ino, Some(node.file.metadata()?)),
                node.layers[0].1.get(),
            ))
        });
        match result {
            Ok((attr, generation)) => reply.entry(&Duration::ZERO, &attr, Generation(generation)),
            Err(e) => reply.error(errno(e)),
        }
    }
    fn forget(&self, _: &Request, ino: INodeNo, _: u64) {
        self.forget_node(ino.0);
    }
    fn getattr(&self, _: &Request, ino: INodeNo, fh: Option<FileHandle>, reply: ReplyAttr) {
        let result = (|| {
            let state = self.state.lock().unwrap();
            state.live()?;
            if ino == INodeNo::ROOT {
                return Ok(self.attributes(1, None));
            }
            let node = match fh.and_then(|fh| state.handles.get(&fh.0)) {
                Some(Handle::File(node) | Handle::Directory(Some(node), _)) => {
                    state.check(node)?;
                    node.clone()
                }
                _ => state.node(ino.0)?,
            };
            drop(state);
            self.validate_directory(&node)?;
            Ok(self.attributes(ino.0, Some(node.file.metadata()?)))
        })();
        match result {
            Ok(attr) => reply.attr(&Duration::ZERO, &attr),
            Err(e) => reply.error(errno(e)),
        }
    }
    fn open(&self, _: &Request, ino: INodeNo, flags: OpenFlags, _: bool, reply: ReplyOpen) {
        let result = (|| {
            if flags.0 & (libc::O_ACCMODE | libc::O_TRUNC | libc::O_APPEND) != libc::O_RDONLY {
                return Err(error(libc::EROFS));
            }
            let mut state = self.state.lock().unwrap();
            let node = state.node(ino.0)?;
            if node.directory {
                return Err(error(libc::EISDIR));
            }
            state.handle(Handle::File(node))
        })();
        match result {
            Ok(fh) => reply.opened(FileHandle(fh), FopenFlags::FOPEN_DIRECT_IO),
            Err(e) => reply.error(errno(e)),
        }
    }
    fn read(
        &self,
        _: &Request,
        _: INodeNo,
        fh: FileHandle,
        offset: u64,
        size: u32,
        _: OpenFlags,
        _: Option<LockOwner>,
        reply: ReplyData,
    ) {
        let result = (|| {
            if size as usize > MAX_READ {
                return Err(error(libc::EOVERFLOW));
            }
            let state = self.state.lock().unwrap();
            let Some(Handle::File(node)) = state.handles.get(&fh.0) else {
                return Err(error(libc::EBADF));
            };
            state.check(node)?; // The read admission boundary, before dropping the lock.
            let node = node.clone();
            drop(state); // A stalled backing read cannot deadlock revocation invalidations.
            for (_, _, source) in &node.layers {
                source.check()?;
            }
            #[cfg(test)]
            if let Some(gate) = &self.read_gate {
                let _ = gate.entered.send(());
                let _ = gate.resume.lock().unwrap().recv();
            }
            let mut bytes = vec![0; size as usize];
            let n = node.file.read_at(&mut bytes, offset)?;
            bytes.truncate(n);
            Ok(bytes)
        })();
        match result {
            Ok(bytes) => reply.data(&bytes),
            Err(e) => reply.error(errno(e)),
        }
    }
    fn release(
        &self,
        _: &Request,
        _: INodeNo,
        fh: FileHandle,
        _: OpenFlags,
        _: Option<LockOwner>,
        _: bool,
        reply: ReplyEmpty,
    ) {
        self.release_handle(fh.0);
        reply.ok();
    }
    fn opendir(&self, _: &Request, ino: INodeNo, flags: OpenFlags, reply: ReplyOpen) {
        let result = (|| {
            if flags.0 & libc::O_ACCMODE != libc::O_RDONLY {
                return Err(error(libc::EROFS));
            }
            let mut listing = self.listing(ino.0)?;
            let mut state = self.state.lock().unwrap();
            state.live()?;
            state.catalog.check_revision(listing.revision)?;
            for (hint, _, _) in listing.entries.iter_mut().skip(2) {
                *hint = state.next_inode;
                state.next_inode = state
                    .next_inode
                    .checked_add(1)
                    .ok_or_else(|| error(libc::EOVERFLOW))?;
            }
            let node = if ino == INodeNo::ROOT {
                None
            } else {
                Some(state.node(ino.0)?)
            };
            state.handle(Handle::Directory(node, listing))
        })();
        match result {
            Ok(fh) => reply.opened(FileHandle(fh), FopenFlags::empty()),
            Err(e) => reply.error(errno(e)),
        }
    }
    fn readdir(
        &self,
        _: &Request,
        _: INodeNo,
        fh: FileHandle,
        offset: u64,
        mut reply: ReplyDirectory,
    ) {
        let node = {
            let state = self.state.lock().unwrap();
            let Some(Handle::Directory(node, _)) = state.handles.get(&fh.0) else {
                reply.error(Errno::EBADF);
                return;
            };
            node.clone()
        };
        if let Some(node) = &node
            && let Err(e) = self.validate_directory(node)
        {
            reply.error(errno(e));
            return;
        }
        let state = self.state.lock().unwrap();
        let Some(Handle::Directory(node, listing)) = state.handles.get(&fh.0) else {
            reply.error(Errno::EBADF);
            return;
        };
        let check = state
            .live()
            .and_then(|_| state.catalog.check_revision(listing.revision))
            .and_then(|_| node.as_ref().map_or(Ok(()), |n| state.check(n)));
        if let Err(e) = check {
            reply.error(errno(e));
            return;
        }
        for (i, (hint, name, kind)) in listing
            .entries
            .iter()
            .enumerate()
            .skip(usize::try_from(offset).unwrap_or(usize::MAX))
        {
            if reply.add(INodeNo(*hint), (i + 1) as u64, *kind, name) {
                break;
            }
        }
        reply.ok();
    }
    fn releasedir(&self, _: &Request, _: INodeNo, fh: FileHandle, _: OpenFlags, reply: ReplyEmpty) {
        self.release_handle(fh.0);
        reply.ok();
    }
    fn setattr(
        &self,
        _: &Request,
        _: INodeNo,
        _: SetAttr,
        _: Option<FileHandle>,
        _: bool,
        reply: ReplyAttr,
    ) {
        reply.error(Errno::EROFS);
    }
}

#[cfg(test)]
mod tests;
