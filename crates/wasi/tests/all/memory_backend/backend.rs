//! A filesystem held in memory, as a [`DirBackend`] and a [`FileBackend`].
//!
//! It is a tree of files and directories behind one lock. It has no
//! symbolic or hard links. Each path is resolved within the directory it
//! starts from, as cap-std resolves it: a path that leaves that directory,
//! through `..` or from the root, is not permitted. It returns the error
//! codes that POSIX names for the cases the guest programs check.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};
use std::time::SystemTime;
use wasmtime_wasi::OpenMode;
use wasmtime_wasi::clocks::Datetime;
use wasmtime_wasi::filesystem::{
    DescriptorStat, DescriptorType, DirBackend, DirectoryEntry, ErrorCode, FileBackend, Identity,
    OpenFlags, Opened, PathFlags,
};

/// The largest size a file may have, so that a guest cannot exhaust the
/// host's memory.
const MAX_FILE_SIZE: u64 = 1 << 30;

/// A directory in a tree held in memory.
pub struct MemoryDir {
    tree: Arc<Mutex<Tree>>,
    id: u64,
}

/// A file in a tree held in memory, open in `mode`.
pub struct MemoryFile {
    tree: Arc<Mutex<Tree>>,
    id: u64,
    mode: OpenMode,
}

impl MemoryFile {
    /// Refuses a read unless the file was opened for reading.
    fn check_read(&self) -> Result<(), ErrorCode> {
        if self.mode.contains(OpenMode::READ) {
            Ok(())
        } else {
            Err(ErrorCode::BadDescriptor)
        }
    }

    /// Refuses a write unless the file was opened for writing.
    fn check_write(&self) -> Result<(), ErrorCode> {
        if self.mode.contains(OpenMode::WRITE) {
            Ok(())
        } else {
            Err(ErrorCode::BadDescriptor)
        }
    }
}

impl MemoryDir {
    /// The root of a new tree, an empty directory.
    pub fn new() -> Self {
        let mut tree = Tree::default();
        let id = tree.add(Kind::Dir {
            entries: BTreeMap::new(),
            removed: false,
        });
        Self {
            tree: Arc::new(Mutex::new(tree)),
            id,
        }
    }

    /// Creates the file `name` in this directory, holding `contents`. A test
    /// prepares its fixtures with it.
    pub fn write_file(&self, name: &str, contents: &[u8]) {
        let mut tree = self.tree.lock().unwrap();
        let file = tree.add(Kind::File(contents.to_vec()));
        tree.entries_mut(self.id)
            .unwrap()
            .insert(name.to_string(), file);
    }
}

/// The files and directories of a tree, by their ids.
#[derive(Default)]
struct Tree {
    nodes: HashMap<u64, Node>,
    next_id: u64,
}

/// A file or a directory.
///
/// A node stays when its name is removed, so that a descriptor that has it
/// open can still use it.
struct Node {
    kind: Kind,
    accessed: SystemTime,
    modified: SystemTime,
    changed: SystemTime,
}

enum Kind {
    /// A file's contents.
    File(Vec<u8>),
    /// A directory's entries, by name. `removed` is set once the directory
    /// has no name, so that nothing can be created in it.
    Dir {
        entries: BTreeMap<String, u64>,
        removed: bool,
    },
}

/// Where a path leads.
enum Located<'p> {
    /// To the entry `name` in the directory `parent`, which may not exist.
    /// `dir_only` is set when the path ends with a slash, so that the entry
    /// must be a directory.
    Entry {
        parent: u64,
        name: &'p str,
        dir_only: bool,
    },
    /// To the directory `id` itself, through a last component of `.`, or of
    /// `..` when `dot_dot` is set.
    Dir { id: u64, dot_dot: bool },
}

impl Tree {
    /// Adds a node holding `kind`, and returns its id.
    fn add(&mut self, kind: Kind) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        let now = SystemTime::now();
        self.nodes.insert(
            id,
            Node {
                kind,
                accessed: now,
                modified: now,
                changed: now,
            },
        );
        id
    }

    fn node(&self, id: u64) -> &Node {
        &self.nodes[&id]
    }

    fn node_mut(&mut self, id: u64) -> &mut Node {
        self.nodes.get_mut(&id).unwrap()
    }

    fn is_dir(&self, id: u64) -> bool {
        matches!(self.node(id).kind, Kind::Dir { .. })
    }

    fn entries(&self, id: u64) -> Result<&BTreeMap<String, u64>, ErrorCode> {
        match &self.node(id).kind {
            Kind::Dir { entries, .. } => Ok(entries),
            Kind::File(_) => Err(ErrorCode::NotDirectory),
        }
    }

    fn entries_mut(&mut self, id: u64) -> Result<&mut BTreeMap<String, u64>, ErrorCode> {
        match &mut self.node_mut(id).kind {
            Kind::Dir { entries, .. } => Ok(entries),
            Kind::File(_) => Err(ErrorCode::NotDirectory),
        }
    }

    fn removed(&self, id: u64) -> bool {
        matches!(self.node(id).kind, Kind::Dir { removed: true, .. })
    }

    fn set_removed(&mut self, id: u64) {
        if let Kind::Dir { removed, .. } = &mut self.node_mut(id).kind {
            *removed = true;
        }
    }

    fn data(&self, id: u64) -> &Vec<u8> {
        match &self.node(id).kind {
            Kind::File(data) => data,
            Kind::Dir { .. } => panic!("node {id} is a directory"),
        }
    }

    fn data_mut(&mut self, id: u64) -> &mut Vec<u8> {
        match &mut self.node_mut(id).kind {
            Kind::File(data) => data,
            Kind::Dir { .. } => panic!("node {id} is a directory"),
        }
    }

    fn type_of(&self, id: u64) -> DescriptorType {
        if self.is_dir(id) {
            DescriptorType::Directory
        } else {
            DescriptorType::RegularFile
        }
    }

    /// Records that the contents of `id` changed now.
    fn touch(&mut self, id: u64) {
        let now = SystemTime::now();
        let node = self.node_mut(id);
        node.modified = now;
        node.changed = now;
    }

    fn set_times(&mut self, id: u64, atim: Option<SystemTime>, mtim: Option<SystemTime>) {
        let node = self.node_mut(id);
        if let Some(atim) = atim {
            node.accessed = atim;
        }
        if let Some(mtim) = mtim {
            node.modified = mtim;
        }
        node.changed = SystemTime::now();
    }

    fn stat(&self, id: u64) -> DescriptorStat {
        let node = self.node(id);
        DescriptorStat {
            type_: self.type_of(id),
            link_count: 1,
            size: match &node.kind {
                Kind::File(data) => data.len() as u64,
                Kind::Dir { .. } => 0,
            },
            data_access_timestamp: Datetime::try_from(node.accessed).ok(),
            data_modification_timestamp: Datetime::try_from(node.modified).ok(),
            status_change_timestamp: Datetime::try_from(node.changed).ok(),
        }
    }

    /// Whether `id` is `ancestor` or is within it.
    fn contains(&self, ancestor: u64, id: u64) -> bool {
        ancestor == id
            || match &self.node(ancestor).kind {
                Kind::Dir { entries, .. } => {
                    entries.values().any(|&child| self.contains(child, id))
                }
                Kind::File(_) => false,
            }
    }

    /// Where `path` leads from the directory `start`.
    fn locate<'p>(&self, start: u64, path: &'p str) -> Result<Located<'p>, ErrorCode> {
        if path.is_empty() {
            return Err(ErrorCode::NoEntry);
        }
        if path.starts_with('/') {
            return Err(ErrorCode::NotPermitted);
        }
        let dir_only = path.ends_with('/');
        let parts: Vec<&str> = path.split('/').filter(|part| !part.is_empty()).collect();
        let mut stack = vec![start];
        for (i, &part) in parts.iter().enumerate() {
            let last = i + 1 == parts.len();
            let top = *stack.last().unwrap();
            match part {
                "." if last => {
                    return Ok(Located::Dir {
                        id: top,
                        dot_dot: false,
                    });
                }
                "." => {}
                ".." => {
                    if stack.len() == 1 {
                        return Err(ErrorCode::NotPermitted);
                    }
                    stack.pop();
                    if last {
                        return Ok(Located::Dir {
                            id: *stack.last().unwrap(),
                            dot_dot: true,
                        });
                    }
                }
                name if last => {
                    return Ok(Located::Entry {
                        parent: top,
                        name,
                        dir_only,
                    });
                }
                name => {
                    let child = *self.entries(top)?.get(name).ok_or(ErrorCode::NoEntry)?;
                    if !self.is_dir(child) {
                        return Err(ErrorCode::NotDirectory);
                    }
                    stack.push(child);
                }
            }
        }
        // A path that is neither empty nor absolute has a last component.
        unreachable!("path {path:?} has no last component")
    }

    /// The node `path` names from the directory `start`.
    fn lookup(&self, start: u64, path: &str) -> Result<u64, ErrorCode> {
        match self.locate(start, path)? {
            Located::Dir { id, .. } => Ok(id),
            Located::Entry {
                parent,
                name,
                dir_only,
            } => {
                let id = *self.entries(parent)?.get(name).ok_or(ErrorCode::NoEntry)?;
                if dir_only && !self.is_dir(id) {
                    return Err(ErrorCode::NotDirectory);
                }
                Ok(id)
            }
        }
    }
}

/// The identity of the node `id` in `tree`. The tree's address tells it
/// from the nodes of other trees.
fn identity(tree: &Arc<Mutex<Tree>>, id: u64) -> Identity {
    Identity {
        device: Arc::as_ptr(tree) as usize as u64,
        node: id,
    }
}

impl FileBackend for MemoryFile {
    fn read_at(&self, buf: &mut [u8], offset: u64) -> Result<usize, ErrorCode> {
        self.check_read()?;
        let tree = self.tree.lock().unwrap();
        let data = tree.data(self.id);
        let start = usize::try_from(offset)
            .unwrap_or(usize::MAX)
            .min(data.len());
        let len = buf.len().min(data.len() - start);
        buf[..len].copy_from_slice(&data[start..start + len]);
        Ok(len)
    }

    fn write_at(&self, buf: &[u8], offset: u64) -> Result<usize, ErrorCode> {
        self.check_write()?;
        if buf.is_empty() {
            return Ok(0);
        }
        let end = offset
            .checked_add(buf.len() as u64)
            .filter(|&end| end <= MAX_FILE_SIZE)
            .ok_or(ErrorCode::FileTooLarge)?;
        let (start, end) = (offset as usize, end as usize);
        let mut tree = self.tree.lock().unwrap();
        let data = tree.data_mut(self.id);
        if data.len() < end {
            data.resize(end, 0);
        }
        data[start..end].copy_from_slice(buf);
        tree.touch(self.id);
        Ok(buf.len())
    }

    fn append(&self, buf: &[u8]) -> Result<usize, ErrorCode> {
        self.check_write()?;
        let mut tree = self.tree.lock().unwrap();
        let data = tree.data_mut(self.id);
        if data.len() as u64 + buf.len() as u64 > MAX_FILE_SIZE {
            return Err(ErrorCode::FileTooLarge);
        }
        data.extend_from_slice(buf);
        tree.touch(self.id);
        Ok(buf.len())
    }

    fn set_size(&self, size: u64) -> Result<(), ErrorCode> {
        if self.check_write().is_err() {
            return Err(ErrorCode::Invalid);
        }
        if size > MAX_FILE_SIZE {
            return Err(ErrorCode::FileTooLarge);
        }
        let mut tree = self.tree.lock().unwrap();
        tree.data_mut(self.id).resize(size as usize, 0);
        tree.touch(self.id);
        Ok(())
    }

    fn stat(&self) -> Result<DescriptorStat, ErrorCode> {
        Ok(self.tree.lock().unwrap().stat(self.id))
    }

    fn set_times(
        &self,
        atim: Option<SystemTime>,
        mtim: Option<SystemTime>,
    ) -> Result<(), ErrorCode> {
        self.tree.lock().unwrap().set_times(self.id, atim, mtim);
        Ok(())
    }

    fn sync_data(&self) -> Result<(), ErrorCode> {
        Ok(())
    }

    fn sync(&self) -> Result<(), ErrorCode> {
        Ok(())
    }

    fn identity(&self) -> Result<Identity, ErrorCode> {
        Ok(identity(&self.tree, self.id))
    }
}

impl DirBackend for MemoryDir {
    fn open_at(
        &self,
        _path_flags: PathFlags,
        path: &str,
        oflags: OpenFlags,
        mode: OpenMode,
    ) -> Result<Opened, ErrorCode> {
        let exclusive = oflags.contains(OpenFlags::CREATE | OpenFlags::EXCLUSIVE);
        let mut tree = self.tree.lock().unwrap();
        let id = match tree.locate(self.id, path)? {
            Located::Dir { .. } if exclusive => return Err(ErrorCode::Exist),
            Located::Dir { id, .. } => id,
            Located::Entry {
                parent,
                name,
                dir_only,
            } => match tree.entries(parent)?.get(name) {
                Some(_) if exclusive => return Err(ErrorCode::Exist),
                Some(&id) if dir_only && !tree.is_dir(id) => {
                    return Err(ErrorCode::NotDirectory);
                }
                Some(&id) => id,
                None if !oflags.contains(OpenFlags::CREATE) => return Err(ErrorCode::NoEntry),
                None if dir_only => return Err(ErrorCode::IsDirectory),
                None if tree.removed(parent) => return Err(ErrorCode::NoEntry),
                None => {
                    let id = tree.add(Kind::File(Vec::new()));
                    tree.entries_mut(parent)?.insert(name.to_string(), id);
                    tree.touch(parent);
                    id
                }
            },
        };
        if tree.is_dir(id) {
            if mode.contains(OpenMode::WRITE) {
                return Err(ErrorCode::IsDirectory);
            }
            return Ok(Opened::Dir(Arc::new(MemoryDir {
                tree: self.tree.clone(),
                id,
            })));
        }
        if oflags.contains(OpenFlags::DIRECTORY) {
            return Err(ErrorCode::NotDirectory);
        }
        if oflags.contains(OpenFlags::TRUNCATE) {
            tree.data_mut(id).clear();
            tree.touch(id);
        }
        Ok(Opened::File(Arc::new(MemoryFile {
            tree: self.tree.clone(),
            id,
            mode,
        })))
    }

    fn read_dir(
        &self,
    ) -> Result<Box<dyn Iterator<Item = Result<DirectoryEntry, ErrorCode>> + Send>, ErrorCode> {
        let tree = self.tree.lock().unwrap();
        let entries: Vec<_> = tree
            .entries(self.id)?
            .iter()
            .map(|(name, &id)| {
                Ok(DirectoryEntry {
                    type_: tree.type_of(id),
                    name: name.clone(),
                })
            })
            .collect();
        Ok(Box::new(entries.into_iter()))
    }

    fn create_directory_at(&self, path: &str) -> Result<(), ErrorCode> {
        let mut tree = self.tree.lock().unwrap();
        match tree.locate(self.id, path)? {
            Located::Dir { .. } => Err(ErrorCode::Exist),
            Located::Entry { parent, name, .. } => {
                if tree.entries(parent)?.contains_key(name) {
                    return Err(ErrorCode::Exist);
                }
                if tree.removed(parent) {
                    return Err(ErrorCode::NoEntry);
                }
                let id = tree.add(Kind::Dir {
                    entries: BTreeMap::new(),
                    removed: false,
                });
                tree.entries_mut(parent)?.insert(name.to_string(), id);
                tree.touch(parent);
                Ok(())
            }
        }
    }

    fn remove_directory_at(&self, path: &str) -> Result<(), ErrorCode> {
        let mut tree = self.tree.lock().unwrap();
        match tree.locate(self.id, path)? {
            Located::Dir { dot_dot: false, .. } => Err(ErrorCode::Invalid),
            Located::Dir { dot_dot: true, .. } => Err(ErrorCode::NotEmpty),
            Located::Entry { parent, name, .. } => {
                let id = *tree.entries(parent)?.get(name).ok_or(ErrorCode::NoEntry)?;
                if !tree.entries(id)?.is_empty() {
                    return Err(ErrorCode::NotEmpty);
                }
                tree.entries_mut(parent)?.remove(name);
                tree.set_removed(id);
                tree.touch(parent);
                Ok(())
            }
        }
    }

    fn unlink_file_at(&self, path: &str) -> Result<(), ErrorCode> {
        let mut tree = self.tree.lock().unwrap();
        match tree.locate(self.id, path)? {
            Located::Dir { .. } => Err(ErrorCode::IsDirectory),
            Located::Entry {
                parent,
                name,
                dir_only,
            } => {
                let id = *tree.entries(parent)?.get(name).ok_or(ErrorCode::NoEntry)?;
                if tree.is_dir(id) {
                    return Err(ErrorCode::IsDirectory);
                }
                if dir_only {
                    return Err(ErrorCode::NotDirectory);
                }
                tree.entries_mut(parent)?.remove(name);
                tree.touch(parent);
                Ok(())
            }
        }
    }

    fn rename_at(
        &self,
        old_path: &str,
        new_dir: &dyn DirBackend,
        new_path: &str,
    ) -> Result<(), ErrorCode> {
        let new_dir = new_dir
            .downcast_ref::<MemoryDir>()
            .filter(|dir| Arc::ptr_eq(&dir.tree, &self.tree))
            .ok_or(ErrorCode::CrossDevice)?;
        let mut tree = self.tree.lock().unwrap();
        let Located::Entry {
            parent: old_parent,
            name: old_name,
            dir_only: old_dir_only,
        } = tree.locate(self.id, old_path)?
        else {
            return Err(ErrorCode::Busy);
        };
        let id = *tree
            .entries(old_parent)?
            .get(old_name)
            .ok_or(ErrorCode::NoEntry)?;
        let Located::Entry {
            parent: new_parent,
            name: new_name,
            dir_only: new_dir_only,
        } = tree.locate(new_dir.id, new_path)?
        else {
            return Err(ErrorCode::Busy);
        };
        let is_dir = tree.is_dir(id);
        if !is_dir && (old_dir_only || new_dir_only) {
            return Err(ErrorCode::NotDirectory);
        }
        if tree.removed(new_parent) {
            return Err(ErrorCode::NoEntry);
        }
        if is_dir && tree.contains(id, new_parent) {
            return Err(ErrorCode::Invalid);
        }
        if let Some(&target) = tree.entries(new_parent)?.get(new_name) {
            if target == id {
                return Ok(());
            }
            match (is_dir, tree.is_dir(target)) {
                (true, false) => return Err(ErrorCode::NotDirectory),
                (false, true) => return Err(ErrorCode::IsDirectory),
                (true, true) if !tree.entries(target)?.is_empty() => {
                    return Err(ErrorCode::NotEmpty);
                }
                (true, true) => tree.set_removed(target),
                (false, false) => {}
            }
        }
        tree.entries_mut(old_parent)?.remove(old_name);
        tree.entries_mut(new_parent)?
            .insert(new_name.to_string(), id);
        tree.touch(old_parent);
        tree.touch(new_parent);
        Ok(())
    }

    fn link_at(
        &self,
        _old_path: &str,
        _new_dir: &dyn DirBackend,
        _new_path: &str,
    ) -> Result<(), ErrorCode> {
        Err(ErrorCode::Unsupported)
    }

    fn symlink_at(&self, _old_path: &str, _new_path: &str) -> Result<(), ErrorCode> {
        Err(ErrorCode::Unsupported)
    }

    fn readlink_at(&self, path: &str) -> Result<String, ErrorCode> {
        // Nothing here is a symbolic link.
        self.tree.lock().unwrap().lookup(self.id, path)?;
        Err(ErrorCode::Invalid)
    }

    fn stat_at(&self, _path_flags: PathFlags, path: &str) -> Result<DescriptorStat, ErrorCode> {
        let tree = self.tree.lock().unwrap();
        let id = tree.lookup(self.id, path)?;
        Ok(tree.stat(id))
    }

    fn set_times_at(
        &self,
        _path_flags: PathFlags,
        path: &str,
        atim: Option<SystemTime>,
        mtim: Option<SystemTime>,
    ) -> Result<(), ErrorCode> {
        let mut tree = self.tree.lock().unwrap();
        let id = tree.lookup(self.id, path)?;
        tree.set_times(id, atim, mtim);
        Ok(())
    }

    fn identity_at(&self, _path_flags: PathFlags, path: &str) -> Result<Identity, ErrorCode> {
        let id = self.tree.lock().unwrap().lookup(self.id, path)?;
        Ok(identity(&self.tree, id))
    }

    fn stat(&self) -> Result<DescriptorStat, ErrorCode> {
        Ok(self.tree.lock().unwrap().stat(self.id))
    }

    fn set_times(
        &self,
        atim: Option<SystemTime>,
        mtim: Option<SystemTime>,
    ) -> Result<(), ErrorCode> {
        self.tree.lock().unwrap().set_times(self.id, atim, mtim);
        Ok(())
    }

    fn sync_data(&self) -> Result<(), ErrorCode> {
        Ok(())
    }

    fn sync(&self) -> Result<(), ErrorCode> {
        Ok(())
    }

    fn identity(&self) -> Result<Identity, ErrorCode> {
        Ok(identity(&self.tree, self.id))
    }
}
