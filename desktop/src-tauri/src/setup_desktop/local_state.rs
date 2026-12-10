//! Private supervisor state root for the ordinary bundled Local launch.
//!
//! Tauri and WebKitGTK create the shared application data directory
//! (`$XDG_DATA_HOME/<bundle identifier>`) with the process umask, so on a fresh
//! home with the default `022` that directory is `0755`. It also holds the
//! webview profile. The supervisor refuses any state root that is not a real
//! `0700` directory and never repairs one, so that shared directory can never
//! be the Local state root: handing it over fails the first launch before any
//! child exists.
//!
//! The Local launch therefore uses one dedicated leaf below it, and this module
//! owns that leaf's policy:
//!
//! * A missing leaf is created with modes `0700`. A umask can only clear bits,
//!   so creation never produces a wider directory; the created mode is re-read
//!   rather than assumed.
//! * An existing leaf is inspected with `lstat` and reopened with
//!   `O_DIRECTORY | O_NOFOLLOW`. The descriptor must still name the inode that
//!   was inspected. A symlink, a non-directory, and a directory owned by
//!   another user are fixed refusals.
//! * An existing leaf that is a real directory owned by this user but not
//!   `0700` is narrowed back to `0700` on that descriptor. Only bits are
//!   cleared, never added, and the post-condition is re-read.
//!
//! Narrowing instead of refusing is deliberate. The leaf lives under a parent
//! only this user can write, and a foreign owner is refused outright, so the
//! repair arm is reachable only for a directory this user's own account
//! created (for example an earlier default-umask run, or a restored home
//! directory that lost its modes). Refusing there would reproduce the original
//! first-run dead end - an opaque `start_failed` that needs a manual `chmod` -
//! for a mode this process can narrow by itself. The contents of a `0755` leaf
//! were already exposed before this code ran, and narrowing strictly reduces
//! that exposure. Every failure is the same fixed [`RuntimeError`] and carries
//! no path text.

use std::io;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};

use crate::local_runtime::RuntimeError;

/// The dedicated private leaf under Tauri's application data directory.
const LOCAL_STATE_LEAF: &str = "local-state";

/// The only mode a supervisor state root may have.
const LOCAL_STATE_MODE: u32 = 0o700;

/// The bits compared against [`LOCAL_STATE_MODE`].
const LOCAL_STATE_MODE_MASK: u32 = 0o7777;

/// Derive and prepare the private Local supervisor state root.
///
/// `app_data_dir` is Tauri's application data directory. It is never returned
/// or used as the state root; only the private leaf below it is, and that leaf
/// is created or revalidated before any caller hands it to the supervisor.
///
/// The shape checks below repeat the configuration's own absolute/root/traversal
/// validation *before* any directory is created, so a rejected path has no side
/// effect. `BundledLocalConfig::new` still validates the returned value.
pub(super) fn private_local_state_root(app_data_dir: &Path) -> Result<PathBuf, RuntimeError> {
    let root = app_data_dir.join(LOCAL_STATE_LEAF);
    if !root.is_absolute() || root == Path::new("/") || app_data_dir == Path::new("/") {
        return Err(RuntimeError::InvalidStateDir);
    }
    if root
        .components()
        .any(|component| matches!(component, Component::ParentDir))
    {
        return Err(RuntimeError::InvalidStateDir);
    }
    prepare_private_state_root(&root)?;
    Ok(root)
}

/// Create the leaf when absent, otherwise accept or narrow it.
///
/// Recursive creation mirrors the supervisor's own fallback, so an absent
/// application data directory is still usable. Ancestors are created only when
/// they do not exist, always with `0700`, and nothing that already exists is
/// modified by creation.
fn prepare_private_state_root(root: &Path) -> Result<(), RuntimeError> {
    match std::fs::symlink_metadata(root) {
        Ok(metadata) => inspect_state_root(root, &metadata),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            std::fs::DirBuilder::new()
                .recursive(true)
                .mode(LOCAL_STATE_MODE)
                .create(root)
                .map_err(|_| RuntimeError::InvalidStateDir)?;
            let metadata =
                std::fs::symlink_metadata(root).map_err(|_| RuntimeError::InvalidStateDir)?;
            inspect_state_root(root, &metadata)
        }
        Err(_) => Err(RuntimeError::InvalidStateDir),
    }
}

/// Validate one existing leaf against the private-root policy.
///
/// Every decision after the identity check is made on the reopened descriptor,
/// not on the path, so a swap between `lstat` and the mode decision cannot
/// redirect the inspection or the correction.
fn inspect_state_root(root: &Path, metadata: &std::fs::Metadata) -> Result<(), RuntimeError> {
    // Never follow a final symlink, and never accept a non-directory, even when
    // the path would resolve to a directory.
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Err(RuntimeError::InvalidStateDir);
    }
    // Only this user's own directory may become the state root. Refusing here
    // is also what keeps the correction below from ever chmodding a directory
    // this process does not own.
    if metadata.uid() != effective_uid() {
        return Err(RuntimeError::InvalidStateDir);
    }

    let opened = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(root)
        .map_err(|_| RuntimeError::InvalidStateDir)?;
    let current = opened
        .metadata()
        .map_err(|_| RuntimeError::InvalidStateDir)?;
    if !current.is_dir()
        || current.dev() != metadata.dev()
        || current.ino() != metadata.ino()
        || current.uid() != metadata.uid()
    {
        return Err(RuntimeError::InvalidStateDir);
    }
    if current.mode() & LOCAL_STATE_MODE_MASK == LOCAL_STATE_MODE {
        return Ok(());
    }

    // Narrow only: exactly `0700` is written, so group/other access and any
    // setuid/sticky bit are cleared and nothing is added. A refused or failed
    // correction stays a fixed refusal.
    opened
        .set_permissions(std::fs::Permissions::from_mode(LOCAL_STATE_MODE))
        .map_err(|_| RuntimeError::InvalidStateDir)?;
    let corrected = opened
        .metadata()
        .map_err(|_| RuntimeError::InvalidStateDir)?;
    if corrected.mode() & LOCAL_STATE_MODE_MASK != LOCAL_STATE_MODE {
        return Err(RuntimeError::InvalidStateDir);
    }
    Ok(())
}

fn effective_uid() -> u32 {
    unsafe { libc::geteuid() }
}
