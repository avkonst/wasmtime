//! The backends over the host's filesystem.
//!
//! [`OsFile`] and [`OsDir`] serve a file and a directory that the host
//! has open. Each path is resolved inside the directory, through the
//! sandboxing primitives in `primitives`.

use crate::OpenMode;
use crate::filesystem::primitives::{self, FollowSymlinks, Metadata, OpenOptions};
use crate::filesystem::{
    Advice, DescriptorFlags, DescriptorStat, DescriptorType, DirBackend, DirectoryEntry, ErrorCode,
    FileBackend, Identity, OpenFlags, Opened, PathFlags,
};
use std::io;
use std::path::{Component, Path};
use std::sync::Arc;
use std::time::SystemTime;

/// A file on the host's filesystem.
pub struct OsFile(std::fs::File);

impl OsFile {
    /// A backend that serves `file`.
    pub fn new(file: std::fs::File) -> Self {
        Self(file)
    }

    /// The file it serves.
    pub fn file(&self) -> &std::fs::File {
        &self.0
    }
}

/// A directory on the host's filesystem.
pub struct OsDir(std::fs::File);

impl OsDir {
    /// A backend that serves `dir`, a directory the host has open.
    pub fn new(dir: std::fs::File) -> Self {
        Self(dir)
    }

    /// The directory it serves.
    pub fn dir(&self) -> &std::fs::File {
        &self.0
    }
}

/// How cap-primitives treats a trailing symbolic link under `path_flags`.
fn follow(path_flags: PathFlags) -> FollowSymlinks {
    if path_flags.contains(PathFlags::SYMLINK_FOLLOW) {
        FollowSymlinks::Yes
    } else {
        FollowSymlinks::No
    }
}

/// The directory under `backend`, if `backend` is an [`OsDir`].
fn os_dir(backend: &dyn DirBackend) -> Result<&std::fs::File, ErrorCode> {
    match backend.downcast_ref::<OsDir>() {
        Some(dir) => Ok(&dir.0),
        None => Err(ErrorCode::CrossDevice),
    }
}

/// The result of syncing a file.
///
/// On Windows, `sync_data` and `sync_all` use `FileFlushBuffers`, which
/// fails with `ERROR_ACCESS_DENIED` if the file is not open for writing.
/// This error is ignored, for POSIX compatibility.
fn synced_file(result: io::Result<()>) -> Result<(), ErrorCode> {
    match result {
        Ok(()) => Ok(()),
        #[cfg(windows)]
        Err(err)
            if err.raw_os_error()
                == Some(windows_sys::Win32::Foundation::ERROR_ACCESS_DENIED as _) =>
        {
            Ok(())
        }
        Err(err) => Err(err.into()),
    }
}

/// `dir` opened again, to sync it.
fn reopened(dir: &std::fs::File) -> io::Result<std::fs::File> {
    primitives::open(
        dir,
        Component::CurDir.as_ref(),
        OpenOptions::new().read(true),
    )
}

/// Whether reading a directory should skip an entry that failed with
/// `err`.
///
/// On Windows, files like `C:\DumpStack.log.tmp` give no full metadata.
/// They are left out.
#[cfg(windows)]
fn skipped_entry(err: &io::Error) -> bool {
    use windows_sys::Win32::Foundation::{ERROR_ACCESS_DENIED, ERROR_SHARING_VIOLATION};
    err.raw_os_error() == Some(ERROR_SHARING_VIOLATION as i32)
        || err.raw_os_error() == Some(ERROR_ACCESS_DENIED as i32)
}

impl FileBackend for OsFile {
    fn read_at(&self, buf: &mut [u8], offset: u64) -> Result<usize, ErrorCode> {
        Ok(primitives::read_at_cursor_unspecified(
            &self.0, buf, offset,
        )?)
    }

    fn write_at(&self, buf: &[u8], offset: u64) -> Result<usize, ErrorCode> {
        Ok(primitives::write_at_cursor_unspecified(
            &self.0, buf, offset,
        )?)
    }

    fn append(&self, buf: &[u8]) -> Result<usize, ErrorCode> {
        Ok(primitives::append_cursor_unspecified(&self.0, buf)?)
    }

    fn set_size(&self, size: u64) -> Result<(), ErrorCode> {
        Ok(self.0.set_len(size)?)
    }

    fn advise(&self, offset: u64, len: u64, advice: Advice) -> Result<(), ErrorCode> {
        Ok(primitives::advise(&self.0, offset, len, advice)?)
    }

    fn get_flags(&self) -> Result<DescriptorFlags, ErrorCode> {
        Ok(primitives::status_flags(&self.0)?)
    }

    fn get_type(&self) -> Result<DescriptorType, ErrorCode> {
        Ok(Metadata::from_file(&self.0)?.file_type().into())
    }

    fn stat(&self) -> Result<DescriptorStat, ErrorCode> {
        Ok(DescriptorStat::from_metadata(&Metadata::from_file(
            &self.0,
        )?))
    }

    fn set_times(
        &self,
        atim: Option<SystemTime>,
        mtim: Option<SystemTime>,
    ) -> Result<(), ErrorCode> {
        Ok(primitives::set_times_on_fd(&self.0, atim, mtim)?)
    }

    fn sync_data(&self) -> Result<(), ErrorCode> {
        synced_file(self.0.sync_data())
    }

    fn sync(&self) -> Result<(), ErrorCode> {
        synced_file(self.0.sync_all())
    }

    fn identity(&self) -> Result<Identity, ErrorCode> {
        Ok(Identity::from_metadata(&Metadata::from_file(&self.0)?))
    }
}

impl DirBackend for OsDir {
    fn open_at(
        &self,
        path_flags: PathFlags,
        path: &str,
        oflags: OpenFlags,
        mode: OpenMode,
    ) -> Result<Opened, ErrorCode> {
        let mut opts = OpenOptions::new();
        opts.maybe_dir(true);
        if oflags.contains(OpenFlags::CREATE) {
            if oflags.contains(OpenFlags::EXCLUSIVE) {
                opts.create_new(true);
            } else {
                opts.create(true);
            }
        }
        if oflags.contains(OpenFlags::TRUNCATE) {
            opts.truncate(true);
        }
        opts.read(mode.contains(OpenMode::READ));
        opts.write(mode.contains(OpenMode::WRITE));
        opts.follow(follow(path_flags));

        let opened = primitives::open(&self.0, Path::new(path), &opts)?;
        if Metadata::from_file(&opened)?.is_dir() {
            Ok(Opened::Dir(Arc::new(OsDir(opened))))
        } else if oflags.contains(OpenFlags::DIRECTORY) {
            Err(ErrorCode::NotDirectory)
        } else {
            Ok(Opened::File(Arc::new(OsFile(opened))))
        }
    }

    fn read_dir(
        &self,
    ) -> Result<Box<dyn Iterator<Item = Result<DirectoryEntry, ErrorCode>> + Send>, ErrorCode> {
        let entries = primitives::read_dir(&self.0)?;
        Ok(Box::new(entries.filter_map(|entry| match entry {
            Ok((name, type_)) => Some(match name.into_string() {
                Ok(name) => Ok(DirectoryEntry {
                    type_: type_.into(),
                    name,
                }),
                Err(_) => Err(ErrorCode::IllegalByteSequence),
            }),
            #[cfg(windows)]
            Err(err) if skipped_entry(&err) => None,
            Err(err) => Some(Err(err.into())),
        })))
    }

    fn create_directory_at(&self, path: &str) -> Result<(), ErrorCode> {
        Ok(primitives::create_dir(&self.0, Path::new(path))?)
    }

    fn remove_directory_at(&self, path: &str) -> Result<(), ErrorCode> {
        Ok(primitives::remove_dir(&self.0, Path::new(path))?)
    }

    fn unlink_file_at(&self, path: &str) -> Result<(), ErrorCode> {
        Ok(primitives::remove_file_or_symlink(
            &self.0,
            Path::new(path),
        )?)
    }

    fn rename_at(
        &self,
        old_path: &str,
        new_dir: &dyn DirBackend,
        new_path: &str,
    ) -> Result<(), ErrorCode> {
        let new_dir = os_dir(new_dir)?;
        Ok(primitives::rename(
            &self.0,
            Path::new(old_path),
            new_dir,
            Path::new(new_path),
        )?)
    }

    fn link_at(
        &self,
        old_path: &str,
        new_dir: &dyn DirBackend,
        new_path: &str,
    ) -> Result<(), ErrorCode> {
        let new_dir = os_dir(new_dir)?;
        Ok(primitives::hard_link(
            &self.0,
            Path::new(old_path),
            new_dir,
            Path::new(new_path),
        )?)
    }

    fn symlink_at(&self, old_path: &str, new_path: &str) -> Result<(), ErrorCode> {
        Ok(primitives::symlink(
            Path::new(old_path),
            &self.0,
            Path::new(new_path),
        )?)
    }

    fn readlink_at(&self, path: &str) -> Result<String, ErrorCode> {
        primitives::read_link(&self.0, Path::new(path))?
            .into_os_string()
            .into_string()
            .or(Err(ErrorCode::IllegalByteSequence))
    }

    fn stat_at(&self, path_flags: PathFlags, path: &str) -> Result<DescriptorStat, ErrorCode> {
        let meta = primitives::stat(&self.0, Path::new(path), follow(path_flags))?;
        Ok(DescriptorStat::from_metadata(&meta))
    }

    fn set_times_at(
        &self,
        path_flags: PathFlags,
        path: &str,
        atim: Option<SystemTime>,
        mtim: Option<SystemTime>,
    ) -> Result<(), ErrorCode> {
        if path_flags.contains(PathFlags::SYMLINK_FOLLOW) {
            primitives::set_times(&self.0, Path::new(path), atim, mtim)?;
        } else {
            primitives::set_times_nofollow(&self.0, Path::new(path), atim, mtim)?;
        }
        Ok(())
    }

    fn identity_at(&self, path_flags: PathFlags, path: &str) -> Result<Identity, ErrorCode> {
        let meta = primitives::stat(&self.0, Path::new(path), follow(path_flags))?;
        Ok(Identity::from_metadata(&meta))
    }

    fn get_flags(&self) -> Result<DescriptorFlags, ErrorCode> {
        Ok(primitives::status_flags(&self.0)?)
    }

    fn stat(&self) -> Result<DescriptorStat, ErrorCode> {
        Ok(DescriptorStat::from_metadata(&Metadata::from_file(
            &self.0,
        )?))
    }

    fn set_times(
        &self,
        atim: Option<SystemTime>,
        mtim: Option<SystemTime>,
    ) -> Result<(), ErrorCode> {
        Ok(primitives::set_times_on_fd(&self.0, atim, mtim)?)
    }

    fn sync_data(&self) -> Result<(), ErrorCode> {
        Ok(reopened(&self.0)?.sync_data()?)
    }

    fn sync(&self) -> Result<(), ErrorCode> {
        Ok(reopened(&self.0)?.sync_all()?)
    }

    fn identity(&self) -> Result<Identity, ErrorCode> {
        Ok(Identity::from_metadata(&Metadata::from_file(&self.0)?))
    }
}
