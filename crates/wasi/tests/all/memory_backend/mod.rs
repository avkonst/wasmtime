//! The guest programs that use files, run against directories that a
//! backend of the embedder's serves, rather than the host's filesystem.
//!
//! [`backend::MemoryDir`] holds a tree of files and directories in memory.
//! Each test runs an existing guest program, as `p2/async_.rs` and
//! `p3/mod.rs` do, with the preopened directory `.` served by a new tree.
//! The backend has no symbolic or hard links, so the programs that make
//! links are left out.

mod backend;

use crate::store::{Ctx, MyWasiCtx};
use backend::MemoryDir;
use std::path::Path;
use std::sync::Arc;
use test_programs_artifacts::*;
use wasmtime::component::{Component, Linker};
use wasmtime::{Result, format_err};
use wasmtime_wasi::{FsPerms, WasiCtxBuilder};

/// The file that the read-only fixtures hold for the `*_readonly` and
/// `*_across_perms` programs, and its contents.
const READONLY_FILE: (&str, &[u8]) = ("test.txt", b"read only test file\n");

/// Preopens `.`, an empty tree in memory.
fn preopen_memory(builder: &mut WasiCtxBuilder) -> Result<()> {
    builder.preopened_dir_backend(Arc::new(MemoryDir::new()), ".", FsPerms::ReadWrite);
    Ok(())
}

/// Preopens `readonly`, a tree in memory that holds the file `name` with
/// `contents`, which the guest may only read.
fn preopen_readonly(builder: &mut WasiCtxBuilder, (name, contents): (&str, &[u8])) {
    let dir = MemoryDir::new();
    dir.write_file(name, contents);
    builder.preopened_dir_backend(Arc::new(dir), "readonly", FsPerms::ReadOnly);
}

/// Runs the WASI 0.2 command at `path`, a p1 program adapted to a
/// component or a p2 program.
async fn run_p2(path: &str, configure: impl FnOnce(&mut WasiCtxBuilder)) -> Result<()> {
    let path = Path::new(path);
    let name = path.file_stem().unwrap().to_str().unwrap();
    let engine = test_programs_artifacts::engine(|_config| {});
    let mut linker = Linker::new(&engine);
    wasmtime_wasi::p2::add_to_linker_async(&mut linker)?;

    let mut store = Ctx::new_with_preopen(&engine, name, preopen_memory, |builder| {
        configure(builder);
        MyWasiCtx::new(builder.build())
    })?;
    let component = Component::from_file(&engine, path)?;
    let command =
        wasmtime_wasi::p2::bindings::Command::instantiate_async(&mut store, &component, &linker)
            .await?;
    command
        .wasi_cli_run()
        .call_run(&mut store)
        .await?
        .map_err(|()| format_err!("run returned a failure"))
}

/// Runs the WASI 0.3 command at `path`.
#[cfg(feature = "p3")]
async fn run_p3(
    path: &str,
    allow_blocking_current_thread: bool,
    configure: impl FnOnce(&mut WasiCtxBuilder),
) -> Result<()> {
    let path = Path::new(path);
    let name = path.file_stem().unwrap().to_str().unwrap();
    let engine = test_programs_artifacts::engine(|config| {
        config.wasm_component_model_async(true);
    });
    let mut linker = Linker::new(&engine);
    // The test components are built for `wasm32-wasip1`, so they import
    // WASI 0.2 as well.
    wasmtime_wasi::p2::add_to_linker_async(&mut linker)?;
    wasmtime_wasi::p3::add_to_linker(&mut linker)?;

    let mut store = Ctx::new_with_preopen(&engine, name, preopen_memory, |builder| {
        configure(builder);
        MyWasiCtx::new(
            builder
                .allow_blocking_current_thread(allow_blocking_current_thread)
                .build(),
        )
    })?;
    let component = Component::from_file(&engine, path)?;
    let command =
        wasmtime_wasi::p3::bindings::Command::instantiate_async(&mut store, &component, &linker)
            .await?;
    store
        .run_concurrent(async move |store| command.wasi_cli_run().call_run(store).await)
        .await??
        .map_err(|()| format_err!("run returned a failure"))
}

/// Declares a test for each WASI 0.2 command, run with an empty tree.
macro_rules! p2_tests {
    ($($name:ident: $component:ident,)*) => {$(
        #[test_log::test(tokio::test(flavor = "multi_thread"))]
        async fn $name() -> Result<()> {
            run_p2($component, |_| {}).await
        }
    )*};
}

/// Declares a test for each WASI 0.2 command, run with an empty tree and the
/// read-only fixture.
macro_rules! p2_readonly_tests {
    ($($name:ident: $component:ident,)*) => {$(
        #[test_log::test(tokio::test(flavor = "multi_thread"))]
        async fn $name() -> Result<()> {
            run_p2($component, |b| preopen_readonly(b, READONLY_FILE)).await
        }
    )*};
}

/// Declares a test for each WASI 0.3 command, run with an empty tree.
#[cfg(feature = "p3")]
macro_rules! p3_tests {
    ($($name:ident: $component:ident,)*) => {$(
        #[test_log::test(tokio::test(flavor = "multi_thread"))]
        async fn $name() -> Result<()> {
            run_p3($component, false, |_| {}).await
        }
    )*};
}

/// Declares a test for each WASI 0.3 command, run with an empty tree, that
/// blocks the current thread for file calls.
#[cfg(feature = "p3")]
macro_rules! p3_blocking_tests {
    ($($name:ident: $component:ident,)*) => {$(
        #[test_log::test(tokio::test(flavor = "multi_thread"))]
        async fn $name() -> Result<()> {
            run_p3($component, true, |_| {}).await
        }
    )*};
}

/// Declares a test for each WASI 0.3 command, run with an empty tree and the
/// read-only fixture.
#[cfg(feature = "p3")]
macro_rules! p3_readonly_tests {
    ($($name:ident: $component:ident,)*) => {$(
        #[test_log::test(tokio::test(flavor = "multi_thread"))]
        async fn $name() -> Result<()> {
            run_p3($component, false, |b| preopen_readonly(b, READONLY_FILE)).await
        }
    )*};
}

p2_tests! {
    p1_fd_filestat_get: P1_FD_FILESTAT_GET_COMPONENT,
    p1_fd_flags_set: P1_FD_FLAGS_SET_COMPONENT,
    p1_fd_readdir: P1_FD_READDIR_COMPONENT,
    p1_file_pread_pwrite: P1_FILE_PREAD_PWRITE_COMPONENT,
    p1_file_read_write: P1_FILE_READ_WRITE_COMPONENT,
    p1_file_seek_tell: P1_FILE_SEEK_TELL_COMPONENT,
    p1_file_truncation: P1_FILE_TRUNCATION_COMPONENT,
    p1_file_unbuffered_write: P1_FILE_UNBUFFERED_WRITE_COMPONENT,
    p1_file_write: P1_FILE_WRITE_COMPONENT,
    p1_path_open_lots: P1_PATH_OPEN_LOTS_COMPONENT,
    p1_renumber: P1_RENUMBER_COMPONENT,
    p2_close_preopen: P2_CLOSE_PREOPEN_COMPONENT,
    p2_dangling_fd: P2_DANGLING_FD_COMPONENT,
    p2_dir_fd_op_failures: P2_DIR_FD_OP_FAILURES_COMPONENT,
    p2_empty_write: P2_EMPTY_WRITE_COMPONENT,
    p2_fd_advise: P2_FD_ADVISE_COMPONENT,
    p2_fd_filestat_set: P2_FD_FILESTAT_SET_COMPONENT,
    p2_file_read_write: P2_FILE_READ_WRITE_COMPONENT,
    p2_file_settime_overflow: P2_FILE_SETTIME_OVERFLOW_COMPONENT,
    p2_path_filestat: P2_PATH_FILESTAT_COMPONENT,
    p2_path_open_create_existing: P2_PATH_OPEN_CREATE_EXISTING_COMPONENT,
    p2_path_open_dirfd_not_dir: P2_PATH_OPEN_DIRFD_NOT_DIR_COMPONENT,
    p2_path_open_missing: P2_PATH_OPEN_MISSING_COMPONENT,
    p2_path_open_preopen: P2_PATH_OPEN_PREOPEN_COMPONENT,
    p2_path_open_read_write: P2_PATH_OPEN_READ_WRITE_COMPONENT,
    p2_path_rename: P2_PATH_RENAME_COMPONENT,
    p2_remove_directory: P2_REMOVE_DIRECTORY_COMPONENT,
    p2_remove_nonempty_directory: P2_REMOVE_NONEMPTY_DIRECTORY_COMPONENT,
    p2_unlink_file_trailing_slashes: P2_UNLINK_FILE_TRAILING_SLASHES_COMPONENT,
}

p2_readonly_tests! {
    p1_file_truncation_readonly: P1_FILE_TRUNCATION_READONLY_COMPONENT,
    p1_file_rename_across_perms: P1_FILE_RENAME_ACROSS_PERMS_COMPONENT,
    p2_file_truncation_readonly: P2_FILE_TRUNCATION_READONLY_COMPONENT,
    p2_file_rename_across_perms: P2_FILE_RENAME_ACROSS_PERMS_COMPONENT,
}

#[test_log::test(tokio::test(flavor = "multi_thread"))]
async fn p2_file_stream_not_permitted() -> Result<()> {
    run_p2(P2_FILE_STREAM_NOT_PERMITTED_COMPONENT, |b| {
        preopen_readonly(b, ("stream-perms.txt", b"stream permission test\n"))
    })
    .await
}

#[test_log::test(tokio::test(flavor = "multi_thread"))]
async fn p2_write_too_much() {
    // The guest writes more than the stream allows, which traps.
    let e = run_p2(P2_WRITE_TOO_MUCH_COMPONENT, |_| {})
        .await
        .unwrap_err();
    assert_eq!(
        format!("{}", e.source().expect("trap source")),
        "write exceeded budget"
    )
}

#[cfg(feature = "p3")]
p3_tests! {
    p3_filesystem_file_read_write: P3_FILESYSTEM_FILE_READ_WRITE_COMPONENT,
    p3_readdir: P3_READDIR_COMPONENT,
    p3_file_write: P3_FILE_WRITE_COMPONENT,
    p3_file_write_chunked: P3_FILE_WRITE_CHUNKED_COMPONENT,
    p3_file_settime_overflow: P3_FILE_SETTIME_OVERFLOW_COMPONENT,
}

// The programs that `p3/mod.rs` also runs blocking the current thread.
#[cfg(feature = "p3")]
p3_blocking_tests! {
    p3_filesystem_file_read_write_blocking: P3_FILESYSTEM_FILE_READ_WRITE_COMPONENT,
    p3_readdir_blocking: P3_READDIR_COMPONENT,
    p3_file_write_blocking: P3_FILE_WRITE_COMPONENT,
}

#[cfg(feature = "p3")]
p3_readonly_tests! {
    p3_file_truncation_readonly: P3_FILE_TRUNCATION_READONLY_COMPONENT,
    p3_file_rename_across_perms: P3_FILE_RENAME_ACROSS_PERMS_COMPONENT,
}
