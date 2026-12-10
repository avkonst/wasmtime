//! The traits a filesystem implements to serve `wasi:filesystem`.
//!
//! A [`Descriptor`](super::Descriptor) holds a [`FileBackend`] or a
//! [`DirBackend`]. wasmtime-wasi checks each call against the permissions
//! of the preopen the descriptor came from, and then calls the backend. So
//! a backend sees no change under a read-only preopen.
//! [`OsFile`](super::OsFile) and [`OsDir`](super::OsDir) are the backends
//! over the host's filesystem.
//!
//! A backend enforces the mode it opened a file in, as an operating system
//! does: a file opened only for reading refuses writes, and one opened only
//! for writing refuses reads.
//!
//! A backend gives the [`Identity`] of each file and directory it serves.
//! wasmtime-wasi compares identities, together with the backends' types, to
//! say whether two descriptors are the same object. It hashes them for
//! `metadata-hash`.
//!
//! The methods block. wasmtime-wasi calls them on the current thread when
//! [`allow_blocking_current_thread`] is set, and on a thread of tokio's
//! blocking pool otherwise.
//!
//! [`allow_blocking_current_thread`]: crate::WasiCtxBuilder::allow_blocking_current_thread

use crate::OpenMode;
use crate::filesystem::{
    Advice, DescriptorFlags, DescriptorStat, DescriptorType, DirectoryEntry, ErrorCode, Identity,
    OpenFlags, PathFlags,
};
use std::any::Any;
use std::sync::Arc;
use std::time::SystemTime;

/// A file that a descriptor has open.
///
/// [`Any`] lets [`downcast_ref`](#method.downcast_ref) recover the
/// backend's type. Every type that holds no borrowed references has it.
pub trait FileBackend: Any + Send + Sync {
    /// Reads into `buf` from `offset`, and returns how many bytes it read.
    /// It returns 0 at the end of the file, and
    /// [`ErrorCode::BadDescriptor`] if the file was not opened for reading.
    fn read_at(&self, buf: &mut [u8], offset: u64) -> Result<usize, ErrorCode>;

    /// Writes from `buf` at `offset`, and returns how many bytes it wrote.
    /// Writing nothing past the end leaves the file's size as it is. It
    /// returns [`ErrorCode::BadDescriptor`] if the file was not opened for
    /// writing, even for an empty `buf`.
    fn write_at(&self, buf: &[u8], offset: u64) -> Result<usize, ErrorCode>;

    /// Writes from `buf` at the end of the file, and returns how many bytes
    /// it wrote. It refuses as [`write_at`](Self::write_at) does.
    fn append(&self, buf: &[u8]) -> Result<usize, ErrorCode>;

    /// Sets the file's size. A larger size fills the new bytes with zeros.
    /// It returns [`ErrorCode::Invalid`] if the file was not opened for
    /// writing, as POSIX's `ftruncate` does.
    fn set_size(&self, size: u64) -> Result<(), ErrorCode>;

    /// Takes advice on how the file will be used. The default ignores it.
    fn advise(&self, offset: u64, len: u64, advice: Advice) -> Result<(), ErrorCode> {
        let _ = (offset, len, advice);
        Ok(())
    }

    /// The file's synchronization flags. wasmtime-wasi adds `READ` and
    /// `WRITE` from the descriptor's open mode. The default has none.
    fn get_flags(&self) -> Result<DescriptorFlags, ErrorCode> {
        Ok(DescriptorFlags::empty())
    }

    /// The file's type. The default takes it from [`stat`](Self::stat).
    fn get_type(&self) -> Result<DescriptorType, ErrorCode> {
        Ok(self.stat()?.type_)
    }

    /// The file's attributes.
    fn stat(&self) -> Result<DescriptorStat, ErrorCode>;

    /// Sets the file's access and modification times. `None` leaves a time
    /// as it is.
    fn set_times(
        &self,
        atim: Option<SystemTime>,
        mtim: Option<SystemTime>,
    ) -> Result<(), ErrorCode>;

    /// Makes the file's data durable.
    fn sync_data(&self) -> Result<(), ErrorCode>;

    /// Makes the file's data and attributes durable.
    fn sync(&self) -> Result<(), ErrorCode>;

    /// The file's identity, the same for every descriptor of it.
    fn identity(&self) -> Result<Identity, ErrorCode>;
}

/// A directory that a descriptor has open.
///
/// Each `path` is relative to this directory. A backend must not resolve a
/// path to an object outside the directory, through `..` or a symbolic
/// link.
///
/// [`Any`] lets [`downcast_ref`](#method.downcast_ref) recover the
/// backend's type. Every type that holds no borrowed references has it.
pub trait DirBackend: Any + Send + Sync {
    /// Opens `path`.
    ///
    /// `mode` says whether to open for reading, for writing, or both.
    /// wasmtime-wasi derives it from the guest's flags, and adds writing for
    /// `CREATE` and `TRUNCATE`. It has already refused flags that conflict,
    /// and opening for writing in a read-only directory. A file opened here
    /// refuses the reads and writes that `mode` does not allow. The backend
    /// returns [`ErrorCode::NotDirectory`] when `oflags` has `DIRECTORY` and
    /// `path` is not a directory.
    fn open_at(
        &self,
        path_flags: PathFlags,
        path: &str,
        oflags: OpenFlags,
        mode: OpenMode,
    ) -> Result<Opened, ErrorCode>;

    /// Lists the directory's entries, without `.` and `..`.
    fn read_dir(
        &self,
    ) -> Result<Box<dyn Iterator<Item = Result<DirectoryEntry, ErrorCode>> + Send>, ErrorCode>;

    /// Creates the directory `path`.
    fn create_directory_at(&self, path: &str) -> Result<(), ErrorCode>;

    /// Removes the empty directory `path`.
    fn remove_directory_at(&self, path: &str) -> Result<(), ErrorCode>;

    /// Removes the file or the symbolic link `path`.
    fn unlink_file_at(&self, path: &str) -> Result<(), ErrorCode>;

    /// Moves `old_path` to `new_path` in `new_dir`. `new_dir` may be this
    /// directory. A backend gets its own type with
    /// [`downcast_ref`](#method.downcast_ref), and returns
    /// [`ErrorCode::CrossDevice`] for a directory of another backend.
    fn rename_at(
        &self,
        old_path: &str,
        new_dir: &dyn DirBackend,
        new_path: &str,
    ) -> Result<(), ErrorCode>;

    /// Makes `new_path` in `new_dir` a hard link to `old_path`, as
    /// [`rename_at`](Self::rename_at) names them. wasmtime-wasi has already
    /// refused to follow a symbolic link at `old_path`.
    fn link_at(
        &self,
        old_path: &str,
        new_dir: &dyn DirBackend,
        new_path: &str,
    ) -> Result<(), ErrorCode>;

    /// Creates the symbolic link `new_path`, which points to `old_path`.
    fn symlink_at(&self, old_path: &str, new_path: &str) -> Result<(), ErrorCode>;

    /// The target of the symbolic link `path`.
    fn readlink_at(&self, path: &str) -> Result<String, ErrorCode>;

    /// The attributes of `path`.
    fn stat_at(&self, path_flags: PathFlags, path: &str) -> Result<DescriptorStat, ErrorCode>;

    /// Sets the access and modification times of `path`. `None` leaves a
    /// time as it is.
    fn set_times_at(
        &self,
        path_flags: PathFlags,
        path: &str,
        atim: Option<SystemTime>,
        mtim: Option<SystemTime>,
    ) -> Result<(), ErrorCode>;

    /// The identity of `path`, as [`identity`](Self::identity) and
    /// [`FileBackend::identity`] give it.
    fn identity_at(&self, path_flags: PathFlags, path: &str) -> Result<Identity, ErrorCode>;

    /// The directory's synchronization flags. wasmtime-wasi adds `READ` and
    /// `MUTATE_DIRECTORY` from the descriptor's open mode. The default has
    /// none.
    fn get_flags(&self) -> Result<DescriptorFlags, ErrorCode> {
        Ok(DescriptorFlags::empty())
    }

    /// The directory's attributes.
    fn stat(&self) -> Result<DescriptorStat, ErrorCode>;

    /// Sets the directory's access and modification times. `None` leaves a
    /// time as it is.
    fn set_times(
        &self,
        atim: Option<SystemTime>,
        mtim: Option<SystemTime>,
    ) -> Result<(), ErrorCode>;

    /// Makes the directory's entries durable.
    fn sync_data(&self) -> Result<(), ErrorCode>;

    /// Makes the directory's entries and attributes durable.
    fn sync(&self) -> Result<(), ErrorCode>;

    /// The directory's identity, the same for every descriptor of it.
    fn identity(&self) -> Result<Identity, ErrorCode>;
}

impl dyn FileBackend {
    /// This backend as a `T`, if it is one.
    pub fn downcast_ref<T: FileBackend>(&self) -> Option<&T> {
        let any: &dyn Any = self;
        any.downcast_ref()
    }
}

impl dyn DirBackend {
    /// This backend as a `T`, if it is one.
    pub fn downcast_ref<T: DirBackend>(&self) -> Option<&T> {
        let any: &dyn Any = self;
        any.downcast_ref()
    }
}

/// What [`DirBackend::open_at`] opened.
pub enum Opened {
    /// A file.
    File(Arc<dyn FileBackend>),
    /// A directory.
    Dir(Arc<dyn DirBackend>),
}
