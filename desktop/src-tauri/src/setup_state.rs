//! Remembered Local setup marker and its single-writer lock.
//!
//! The marker is deliberately tiny and nonsecret: it records only the
//! supported state version, the selected backend (`local`), the state-schema
//! compatibility number, and the verified runtime manifest SHA-256. It never
//! records a path, URL, environment value, credential, token, or interpreter.
//!
//! Layout, all directly inside the caller-supplied Tauri application config
//! directory:
//!
//! - `local-setup.lock`: empty regular file, mode `0600`, held with a
//!   nonblocking exclusive `flock` for the lifetime of [`SetupStore`].
//! - `local-setup.json`: the marker, mode `0600`, at most
//!   [`MAX_STATE_BYTES`] bytes.
//! - `local-setup.json.tmp`: fixed same-directory temporary name used during
//!   an atomic replacement. A stale entry from an interrupted write is
//!   unlinked (never followed) before the next write.
//!
//! An exclusive nonblocking `flock` on the lock file keeps duplicate stores
//! out. `remember_local` additionally serializes writers within one shared
//! store, so the fixed temporary name cannot be raced by threads.
//!
//! `open` creates missing ancestors and the leaf directory with mode `0700`.
//! Existing ancestors are opened and left untouched, including their modes;
//! existing symlinks in ancestors are followed. Their directories are fsynced
//! only as the parent of a newly created child. The leaf must be a real
//! directory, owned by the effective UID, with mode exactly `0700`; existing
//! leaves with other modes are rejected rather than repaired. Each newly
//! created directory entry is fsynced in its held parent. The leaf is opened
//! with `openat(O_DIRECTORY | O_NOFOLLOW)`, and all later lock, marker, and
//! temporary-file operations are relative to the held leaf descriptor. The
//! caller-supplied path must be absolute and must not contain `..`
//! components. `open` does not verify a runtime; the caller must verify the
//! bundled tree before opening the remembered-setup store.
//!
//! ## Same-UID limitation
//!
//! Every check here is against a cooperating filesystem and cooperating
//! processes running as other UIDs. A process running as the same user can
//! race the directory, replace entries between checks, use ptrace, or read
//! the marker directly. `0600`/`0700`, `O_NOFOLLOW`, `flock`, and the atomic
//! rename protect against accidental concurrent launches, symlink tricks, and
//! partial writes; they are not a confinement boundary against the owning
//! user. The marker is nonsecret, so that limitation does not expose a
//! credential. Ancestors of the config leaf are resolved component by
//! component; existing ancestor symlinks are followed, and only the leaf and
//! its entries remain pinned by held descriptors. Hard links are not rejected:
//! the marker is nonsecret, and replacement uses rename rather than writing
//! through an existing link.
//!
//! ## Decode policy
//!
//! The JSON must be a single object with exactly the four documented keys.
//! Unknown, repeated, or missing keys, non-object roots, trailing data, and
//! malformed digest values are corrupt. A known field with an unsupported
//! version, schema, or backend value is unsupported. Both are errors: a
//! corrupt, unsupported, unreadable, symlinked, or special existing entry is
//! never replaced automatically by [`SetupStore::remember_local`].

#![cfg(all(
    target_os = "linux",
    target_arch = "x86_64",
    any(test, feature = "bundled-runtime")
))]

use std::ffi::CString;
use std::fmt;
use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path};
use std::sync::Mutex;

use serde::de::{self, MapAccess, Visitor};
use serde::{Deserialize, Deserializer};

const STATE_FILE: &str = "local-setup.json";
const TEMP_FILE: &str = "local-setup.json.tmp";
const LOCK_FILE: &str = "local-setup.lock";

/// Hard cap on the marker on disk. The encoded v1 object is under 200 bytes.
const MAX_STATE_BYTES: u64 = 4096;

const STATE_VERSION: u32 = 1;
const STATE_SCHEMA: u32 = 1;
const BACKEND_LOCAL: &str = "local";
const STATE_FIELDS: &[&str] = &["version", "backend", "state_schema", "manifest_sha256"];

/// A fixed setup-state failure.
///
/// No variant carries a path, digest, environment value, or I/O detail, so
/// `Display` cannot leak the application config location. Callers map these
/// categories to their bounded UI status.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SetupStateError {
    /// Another store in this or another process holds the launch lock.
    Busy,
    ConfigDirRelative,
    ConfigDirCreate,
    ConfigDirStat,
    ConfigDirNotDirectory,
    ConfigDirSymlink,
    ConfigDirOwner,
    ConfigDirMode,
    /// A newly created config directory entry may be visible, but its
    /// durability is not confirmed.
    ConfigDirSync,
    LockOpen,
    LockSymlink,
    LockNotRegular,
    LockOwner,
    LockMode,
    StateUnreadable,
    StateSymlink,
    StateNotRegular,
    StateOwner,
    StateMode,
    StateTooLarge,
    StateCorrupt,
    StateUnsupported,
    InvalidManifestSha256,
    WriteTemp,
    Write,
    Sync,
    Rename,
    /// The marker directory fsync failed after the rename. The new marker may
    /// already be visible to readers, but its durability is not confirmed.
    DirSync,
}

impl fmt::Display for SetupStateError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Busy => "local setup state is busy",
            Self::ConfigDirRelative => "local setup config directory must be absolute",
            Self::ConfigDirCreate => "local setup config directory could not be created",
            Self::ConfigDirStat => "local setup config directory is unreadable",
            Self::ConfigDirNotDirectory => "local setup config directory is not a directory",
            Self::ConfigDirSymlink => "local setup config directory is a symlink",
            Self::ConfigDirOwner => "local setup config directory is not owned by the current user",
            Self::ConfigDirMode => "local setup config directory permissions are not private",
            Self::ConfigDirSync => "local setup config directory could not be synchronized",
            Self::LockOpen => "local setup lock could not be opened",
            Self::LockSymlink => "local setup lock is a symlink",
            Self::LockNotRegular => "local setup lock is not a regular file",
            Self::LockOwner => "local setup lock is not owned by the current user",
            Self::LockMode => "local setup lock permissions are not private",
            Self::StateUnreadable => "local setup state is unreadable",
            Self::StateSymlink => "local setup state is a symlink",
            Self::StateNotRegular => "local setup state is not a regular file",
            Self::StateOwner => "local setup state is not owned by the current user",
            Self::StateMode => "local setup state permissions are not private",
            Self::StateTooLarge => "local setup state is too large",
            Self::StateCorrupt => "local setup state is corrupt",
            Self::StateUnsupported => "local setup state is unsupported",
            Self::InvalidManifestSha256 => "local setup manifest digest is invalid",
            Self::WriteTemp => "local setup state temporary file could not be written",
            Self::Write => "local setup state could not be written",
            Self::Sync => "local setup state could not be synchronized",
            Self::Rename => "local setup state could not be committed",
            Self::DirSync => "local setup state directory could not be synchronized",
        })
    }
}

impl std::error::Error for SetupStateError {}

/// The decoded, supported v1 marker.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SavedLocal {
    pub(crate) manifest_sha256: String,
}

/// A private config directory, its exclusive launch lock, and the marker.
///
/// The store explicitly releases its advisory `flock` on drop, without waiting
/// for other descriptors that share the same open file description to close.
/// Keeping the directory descriptor also makes all marker operations relative
/// to the validated leaf rather than a path that could be swapped later. The
/// writer mutex serializes concurrent `remember_local` calls on a shared store.
pub(crate) struct SetupStore {
    dir: File,
    _lock: File,
    writer: Mutex<()>,
}

impl Drop for SetupStore {
    fn drop(&mut self) {
        // Unlock the still-owned descriptor before File closes it. Closing it
        // alone would leave the flock held if an alias survived this store.
        loop {
            let result = unsafe { libc::flock(self._lock.as_raw_fd(), libc::LOCK_UN) };
            if result == 0 || std::io::Error::last_os_error().raw_os_error() != Some(libc::EINTR) {
                // Drop cannot report a failure; normal File cleanup still runs.
                break;
            }
        }
    }
}

impl SetupStore {
    /// Validate or create the application config leaf, creating any missing
    /// ancestors with mode `0700` and syncing each new entry in its parent.
    /// Existing ancestors are left untouched. Then open the lock and acquire
    /// the nonblocking exclusive launch lock. A failure to sync a newly
    /// created entry is [`SetupStateError::ConfigDirSync`].
    ///
    /// [`SetupStateError::ConfigDirSync`]: SetupStateError::ConfigDirSync
    pub(crate) fn open(app_config_dir: &Path) -> Result<Self, SetupStateError> {
        let dir = open_config_dir(app_config_dir)?;
        let lock = open_lock(&dir)?;
        lock_exclusive(&lock)?;
        Ok(Self {
            dir,
            _lock: lock,
            writer: Mutex::new(()),
        })
    }

    /// Read the marker. A missing marker is the only `None` case; every other
    /// unreadable, invalid, unsupported, symlinked, or special entry is an
    /// error.
    pub(crate) fn load(&self) -> Result<Option<SavedLocal>, SetupStateError> {
        let name = static_name(STATE_FILE);
        let fd = unsafe {
            libc::openat(
                self.dir.as_raw_fd(),
                name.as_ptr(),
                libc::O_RDONLY
                    | libc::O_NOFOLLOW
                    | libc::O_NONBLOCK
                    | libc::O_NOCTTY
                    | libc::O_CLOEXEC,
            )
        };
        if fd < 0 {
            let error = std::io::Error::last_os_error();
            return match error.raw_os_error() {
                Some(libc::ENOENT) => Ok(None),
                Some(libc::ELOOP) => Err(SetupStateError::StateSymlink),
                _ => Err(SetupStateError::StateUnreadable),
            };
        }

        let file = unsafe { File::from_raw_fd(fd) };
        let metadata = file
            .metadata()
            .map_err(|_| SetupStateError::StateUnreadable)?;
        if !metadata.is_file() {
            return Err(SetupStateError::StateNotRegular);
        }
        if metadata.uid() != unsafe { libc::geteuid() } {
            return Err(SetupStateError::StateOwner);
        }
        if metadata.mode() & 0o7777 != 0o600 {
            return Err(SetupStateError::StateMode);
        }
        if metadata.len() > MAX_STATE_BYTES {
            return Err(SetupStateError::StateTooLarge);
        }

        let mut bytes = Vec::with_capacity(metadata.len() as usize);
        let mut reader = (&file).take(MAX_STATE_BYTES + 1);
        reader
            .read_to_end(&mut bytes)
            .map_err(|_| SetupStateError::StateUnreadable)?;
        if bytes.len() as u64 > MAX_STATE_BYTES {
            return Err(SetupStateError::StateTooLarge);
        }
        parse_state(&bytes).map(Some)
    }

    /// Atomically persist the supported v1 marker for `manifest_sha256`.
    ///
    /// An existing entry is first decoded through [`Self::load`]. If that
    /// fails for any reason, this method refuses to write and leaves the
    /// entry untouched. A valid entry is replaced through a same-directory
    /// temporary file: write, `fsync` file, `rename`, then `fsync` the held
    /// parent directory.
    ///
    /// If the final directory fsync fails after the rename, [`DirSync`] is
    /// returned: the new marker may already be visible to readers, but its
    /// durability is not confirmed.
    ///
    /// [`DirSync`]: SetupStateError::DirSync
    pub(crate) fn remember_local(&self, manifest_sha256: &str) -> Result<(), SetupStateError> {
        if !is_lowercase_sha256(manifest_sha256) {
            return Err(SetupStateError::InvalidManifestSha256);
        }

        // Serialize writers within one store. The process-level flock keeps
        // duplicate stores out, but `&self` allows callers to share one store
        // across threads, and the fixed temp name must not be raced.
        let _guard = self
            .writer
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());

        // Never replace state that does not decode as the supported marker.
        // The `?` preserves the specific corrupt/unsupported/unreadable/
        // symlink/special category for the caller.
        let _ = self.load()?;

        self.write_atomic(&encode_state(manifest_sha256))
    }

    fn write_atomic(&self, bytes: &[u8]) -> Result<(), SetupStateError> {
        let temp_name = static_name(TEMP_FILE);
        let state_name = static_name(STATE_FILE);

        // Recover from an interrupted earlier write. `unlinkat` removes a
        // symlink itself and never follows it; a directory at this name is
        // refused rather than recursively removed. There is no automatic
        // overwrite of the marker here: only this private temp name moves.
        let unlink_result = unsafe { libc::unlinkat(self.dir.as_raw_fd(), temp_name.as_ptr(), 0) };
        if unlink_result != 0 {
            let error = std::io::Error::last_os_error();
            if error.raw_os_error() != Some(libc::ENOENT) {
                return Err(SetupStateError::WriteTemp);
            }
        }

        let fd = unsafe {
            libc::openat(
                self.dir.as_raw_fd(),
                temp_name.as_ptr(),
                libc::O_WRONLY
                    | libc::O_CREAT
                    | libc::O_EXCL
                    | libc::O_NOFOLLOW
                    | libc::O_NOCTTY
                    | libc::O_CLOEXEC,
                0o600 as libc::mode_t,
            )
        };
        if fd < 0 {
            return Err(SetupStateError::WriteTemp);
        }
        let mut file = unsafe { File::from_raw_fd(fd) };

        let result = (|| {
            let chmod_result = unsafe { libc::fchmod(file.as_raw_fd(), 0o600) };
            if chmod_result != 0 {
                return Err(SetupStateError::WriteTemp);
            }
            let metadata = file.metadata().map_err(|_| SetupStateError::WriteTemp)?;
            if !metadata.is_file()
                || metadata.uid() != unsafe { libc::geteuid() }
                || metadata.mode() & 0o7777 != 0o600
            {
                return Err(SetupStateError::WriteTemp);
            }

            file.write_all(bytes).map_err(|_| SetupStateError::Write)?;
            file.sync_all().map_err(|_| SetupStateError::Sync)?;

            let rename_result = unsafe {
                libc::renameat(
                    self.dir.as_raw_fd(),
                    temp_name.as_ptr(),
                    self.dir.as_raw_fd(),
                    state_name.as_ptr(),
                )
            };
            if rename_result != 0 {
                return Err(SetupStateError::Rename);
            }

            // The rename has already made the new marker visible. If this
            // directory fsync fails, visibility is not durability.
            sync_directory(&self.dir).map_err(|_| SetupStateError::DirSync)?;
            Ok(())
        })();

        drop(file);
        if result.is_err() {
            // Best-effort cleanup. A cleanup failure leaves the stale temp
            // for the next writer and must not mask the original error.
            unsafe {
                libc::unlinkat(self.dir.as_raw_fd(), temp_name.as_ptr(), 0);
            }
        }
        result
    }
}

fn open_config_dir(path: &Path) -> Result<File, SetupStateError> {
    if !path.is_absolute() {
        return Err(SetupStateError::ConfigDirRelative);
    }

    let names = absolute_component_names(path)?;
    let (leaf, ancestors) = names.split_last().ok_or(SetupStateError::ConfigDirStat)?;
    let mut parent = open_root_dir()?;
    for ancestor in ancestors {
        parent = open_or_create_ancestor(&parent, ancestor)?;
    }

    // Check for an existing leaf without following it. Only create the leaf
    // when it is absent; this keeps an existing valid leaf usable even when
    // its parent is read-only (where `mkdirat` could otherwise report EACCES
    // before EEXIST).
    let created = match leaf_status(&parent, leaf)? {
        Some(_) => false,
        None => {
            let mkdir_result = unsafe { libc::mkdirat(parent.as_raw_fd(), leaf.as_ptr(), 0o700) };
            if mkdir_result == 0 {
                true
            } else {
                let error = std::io::Error::last_os_error();
                if error.raw_os_error() != Some(libc::EEXIST) {
                    return Err(SetupStateError::ConfigDirCreate);
                }
                false
            }
        }
    };

    let dir = open_leaf_no_follow(&parent, leaf)?;
    if created {
        // `mkdirat` is subject to the process umask. Make a newly created
        // leaf exactly private; an existing leaf is never repaired.
        let result = unsafe { libc::fchmod(dir.as_raw_fd(), 0o700) };
        if result != 0 {
            return Err(SetupStateError::ConfigDirMode);
        }
    }

    let metadata = dir.metadata().map_err(|_| SetupStateError::ConfigDirStat)?;
    if !metadata.is_dir() {
        return Err(SetupStateError::ConfigDirNotDirectory);
    }
    if metadata.uid() != unsafe { libc::geteuid() } {
        return Err(SetupStateError::ConfigDirOwner);
    }
    if metadata.mode() & 0o7777 != 0o700 {
        return Err(SetupStateError::ConfigDirMode);
    }

    if created {
        // The leaf's directory entry is now valid; persist it in its parent.
        sync_directory(&parent).map_err(|_| SetupStateError::ConfigDirSync)?;
    }
    Ok(dir)
}

fn absolute_component_names(path: &Path) -> Result<Vec<CString>, SetupStateError> {
    let mut components = path.components();
    match components.next() {
        Some(Component::RootDir) => {}
        _ => return Err(SetupStateError::ConfigDirRelative),
    }

    let mut names = Vec::new();
    for component in components {
        match component {
            Component::Normal(name) => {
                names.push(
                    CString::new(name.as_bytes()).map_err(|_| SetupStateError::ConfigDirStat)?,
                );
            }
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(SetupStateError::ConfigDirStat);
            }
        }
    }
    Ok(names)
}

fn open_root_dir() -> Result<File, SetupStateError> {
    let root = static_name("/");
    let fd = unsafe {
        libc::open(
            root.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(SetupStateError::ConfigDirStat);
    }
    Ok(unsafe { File::from_raw_fd(fd) })
}

fn open_existing_ancestor(parent: &File, name: &CString) -> Result<Option<File>, SetupStateError> {
    // Existing ancestor symlinks are followed, matching the previous
    // path-based parent semantics. Only the leaf is no-follow.
    let fd = unsafe {
        libc::openat(
            parent.as_raw_fd(),
            name.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
        )
    };
    if fd >= 0 {
        return Ok(Some(unsafe { File::from_raw_fd(fd) }));
    }
    let error = std::io::Error::last_os_error();
    match error.raw_os_error() {
        Some(libc::ENOENT) => Ok(None),
        Some(libc::ENOTDIR) => Err(SetupStateError::ConfigDirNotDirectory),
        _ => Err(SetupStateError::ConfigDirStat),
    }
}

fn open_created_dir(parent: &File, name: &CString) -> Result<File, SetupStateError> {
    let fd = unsafe {
        libc::openat(
            parent.as_raw_fd(),
            name.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(SetupStateError::ConfigDirStat);
    }
    Ok(unsafe { File::from_raw_fd(fd) })
}

fn open_or_create_ancestor(parent: &File, name: &CString) -> Result<File, SetupStateError> {
    if let Some(dir) = open_existing_ancestor(parent, name)? {
        return Ok(dir);
    }

    let mkdir_result = unsafe { libc::mkdirat(parent.as_raw_fd(), name.as_ptr(), 0o700) };
    if mkdir_result != 0 {
        let error = std::io::Error::last_os_error();
        if error.raw_os_error() != Some(libc::EEXIST) {
            return Err(SetupStateError::ConfigDirCreate);
        }
        // A racing process or a dangling symlink. Re-open; a still-missing
        // entry is not created through the symlink.
        return open_existing_ancestor(parent, name)?.ok_or(SetupStateError::ConfigDirStat);
    }

    let dir = open_created_dir(parent, name)?;
    let chmod_result = unsafe { libc::fchmod(dir.as_raw_fd(), 0o700) };
    if chmod_result != 0 {
        return Err(SetupStateError::ConfigDirMode);
    }
    sync_directory(parent).map_err(|_| SetupStateError::ConfigDirSync)?;
    Ok(dir)
}

fn sync_directory(dir: &File) -> std::io::Result<()> {
    let result = unsafe { libc::fsync(dir.as_raw_fd()) };
    if result == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

fn open_leaf_no_follow(parent: &File, leaf: &CString) -> Result<File, SetupStateError> {
    let fd = unsafe {
        libc::openat(
            parent.as_raw_fd(),
            leaf.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        let error = std::io::Error::last_os_error();
        return Err(match error.raw_os_error() {
            Some(libc::ELOOP) => SetupStateError::ConfigDirSymlink,
            // Linux reports ENOTDIR rather than ELOOP when O_DIRECTORY and
            // O_NOFOLLOW meet a final symlink. Distinguish that from a real
            // non-directory entry without following it.
            Some(libc::ENOTDIR) => {
                if leaf_is_symlink(parent, leaf) {
                    SetupStateError::ConfigDirSymlink
                } else {
                    SetupStateError::ConfigDirNotDirectory
                }
            }
            _ => SetupStateError::ConfigDirStat,
        });
    }
    Ok(unsafe { File::from_raw_fd(fd) })
}

fn leaf_status(parent: &File, leaf: &CString) -> Result<Option<libc::stat>, SetupStateError> {
    let mut stat: libc::stat = unsafe { std::mem::zeroed() };
    let result = unsafe {
        libc::fstatat(
            parent.as_raw_fd(),
            leaf.as_ptr(),
            &mut stat,
            libc::AT_SYMLINK_NOFOLLOW,
        )
    };
    if result == 0 {
        Ok(Some(stat))
    } else {
        let error = std::io::Error::last_os_error();
        if error.raw_os_error() == Some(libc::ENOENT) {
            Ok(None)
        } else {
            Err(SetupStateError::ConfigDirStat)
        }
    }
}

fn leaf_is_symlink(parent: &File, leaf: &CString) -> bool {
    let Ok(Some(stat)) = leaf_status(parent, leaf) else {
        return false;
    };
    (stat.st_mode & libc::S_IFMT) == libc::S_IFLNK
}

fn open_lock(dir: &File) -> Result<File, SetupStateError> {
    let name = static_name(LOCK_FILE);
    let mut created = false;
    let mut fd = unsafe {
        libc::openat(
            dir.as_raw_fd(),
            name.as_ptr(),
            libc::O_RDWR
                | libc::O_CREAT
                | libc::O_EXCL
                | libc::O_NOFOLLOW
                | libc::O_NONBLOCK
                | libc::O_NOCTTY
                | libc::O_CLOEXEC,
            0o600 as libc::mode_t,
        )
    };
    if fd < 0 {
        let error = std::io::Error::last_os_error();
        if error.raw_os_error() != Some(libc::EEXIST) {
            return Err(lock_open_error(&error));
        }
        fd = unsafe {
            libc::openat(
                dir.as_raw_fd(),
                name.as_ptr(),
                libc::O_RDWR
                    | libc::O_NOFOLLOW
                    | libc::O_NONBLOCK
                    | libc::O_NOCTTY
                    | libc::O_CLOEXEC,
            )
        };
        if fd < 0 {
            let error = std::io::Error::last_os_error();
            return Err(lock_open_error(&error));
        }
    } else {
        created = true;
    }

    let file = unsafe { File::from_raw_fd(fd) };
    if created {
        // `open` is subject to the process umask; make the new lock exactly
        // private. An existing lock is never repaired.
        let result = unsafe { libc::fchmod(file.as_raw_fd(), 0o600) };
        if result != 0 {
            return Err(SetupStateError::LockMode);
        }
    }

    let metadata = file.metadata().map_err(|_| SetupStateError::LockOpen)?;
    if !metadata.is_file() {
        return Err(SetupStateError::LockNotRegular);
    }
    if metadata.uid() != unsafe { libc::geteuid() } {
        return Err(SetupStateError::LockOwner);
    }
    if metadata.mode() & 0o7777 != 0o600 {
        return Err(SetupStateError::LockMode);
    }
    Ok(file)
}

fn lock_open_error(error: &std::io::Error) -> SetupStateError {
    match error.raw_os_error() {
        Some(libc::ELOOP) => SetupStateError::LockSymlink,
        Some(libc::EISDIR) => SetupStateError::LockNotRegular,
        _ => SetupStateError::LockOpen,
    }
}

fn lock_exclusive(file: &File) -> Result<(), SetupStateError> {
    loop {
        let result = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if result == 0 {
            return Ok(());
        }
        let error = std::io::Error::last_os_error();
        match error.raw_os_error() {
            Some(libc::EINTR) => continue,
            Some(libc::EWOULDBLOCK) => return Err(SetupStateError::Busy),
            _ => return Err(SetupStateError::LockOpen),
        }
    }
}

fn static_name(name: &str) -> CString {
    CString::new(name).expect("fixed setup file name")
}

fn encode_state(manifest_sha256: &str) -> Vec<u8> {
    let bytes = format!(
        "{{\"version\":{STATE_VERSION},\"backend\":\"{BACKEND_LOCAL}\",\"state_schema\":{STATE_SCHEMA},\"manifest_sha256\":\"{manifest_sha256}\"}}\n"
    )
    .into_bytes();
    debug_assert!(bytes.len() as u64 <= MAX_STATE_BYTES);
    bytes
}

fn is_lowercase_sha256(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn parse_state(bytes: &[u8]) -> Result<SavedLocal, SetupStateError> {
    let raw: RawState = serde_json::from_slice(bytes).map_err(|_| SetupStateError::StateCorrupt)?;
    if raw.version != STATE_VERSION || raw.state_schema != STATE_SCHEMA {
        return Err(SetupStateError::StateUnsupported);
    }
    if raw.backend != BACKEND_LOCAL {
        return Err(SetupStateError::StateUnsupported);
    }
    if !is_lowercase_sha256(&raw.manifest_sha256) {
        return Err(SetupStateError::StateCorrupt);
    }
    Ok(SavedLocal {
        manifest_sha256: raw.manifest_sha256,
    })
}

struct RawState {
    version: u32,
    backend: String,
    state_schema: u32,
    manifest_sha256: String,
}

impl<'de> Deserialize<'de> for RawState {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct RawStateVisitor;

        impl<'de> Visitor<'de> for RawStateVisitor {
            type Value = RawState;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a v1 local setup state JSON object")
            }

            fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
            where
                A: MapAccess<'de>,
            {
                let mut version: Option<u32> = None;
                let mut backend: Option<String> = None;
                let mut state_schema: Option<u32> = None;
                let mut manifest_sha256: Option<String> = None;

                while let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
                        "version" => {
                            if version.is_some() {
                                return Err(de::Error::duplicate_field("version"));
                            }
                            version = Some(map.next_value()?);
                        }
                        "backend" => {
                            if backend.is_some() {
                                return Err(de::Error::duplicate_field("backend"));
                            }
                            backend = Some(map.next_value()?);
                        }
                        "state_schema" => {
                            if state_schema.is_some() {
                                return Err(de::Error::duplicate_field("state_schema"));
                            }
                            state_schema = Some(map.next_value()?);
                        }
                        "manifest_sha256" => {
                            if manifest_sha256.is_some() {
                                return Err(de::Error::duplicate_field("manifest_sha256"));
                            }
                            manifest_sha256 = Some(map.next_value()?);
                        }
                        _ => return Err(de::Error::unknown_field(&key, STATE_FIELDS)),
                    }
                }

                Ok(RawState {
                    version: version.ok_or_else(|| de::Error::missing_field("version"))?,
                    backend: backend.ok_or_else(|| de::Error::missing_field("backend"))?,
                    state_schema: state_schema
                        .ok_or_else(|| de::Error::missing_field("state_schema"))?,
                    manifest_sha256: manifest_sha256
                        .ok_or_else(|| de::Error::missing_field("manifest_sha256"))?,
                })
            }
        }

        deserializer.deserialize_map(RawStateVisitor)
    }
}

#[cfg(test)]
mod tests;
