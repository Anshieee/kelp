//! Descriptor-relative private account storage layout for the Linux desktop.
//!
//! This module is deliberately unreachable from Tauri commands, the launcher,
//! and the Python sidecar. It validates an account identifier as syntax only
//! and then walks or creates the fixed leaf
//! `accounts/<canonical-account-id>/local-runtime-v1` below a caller-owned,
//! already-open private app-data directory descriptor. It never accepts a path
//! string for that base, never looks up the current directory, never follows a
//! symlink, and never creates or opens a database.
//!
//! KELP-ACCOUNT-AND-MODEL-ACCESS-DESIGN-2026-11-28.md asks for one canonical
//! server-generated opaque ID representation under protected app data. This
//! module implements the filesystem half only: exact lowercase hyphenated UUID
//! syntax, `0700`, effective UID, and descriptor-relative no-follow access. It
//! does not authenticate the account, bind a session, grant access, or survive
//! a same-UID adversarial rename after a descriptor is returned. It makes no
//! power-loss durability claim and does not hand the descriptor to the
//! launcher.
//!
//! # Umask and partial creation
//!
//! Every component is requested with mode `0700`. `mkdirat` applies the
//! calling process's umask, which can only clear permission bits, so no umask
//! value can produce a component wider than `0700`; a fresh directory is never
//! group- or world-accessible. A umask that clears owner bits (for example
//! `0200`) instead produces a narrower component. This module refuses it
//! without broadening it: `CreatedWrongMode` if it can be opened and inspected,
//! or `OpenFailed` if it cannot be opened. The caller must run under a umask
//! that preserves `0700` (for example `0022` or `0000`).
//!
//! Creation is not transactional. A failing call leaves any components it
//! already created in place, and this module never chmods, unlinks, or
//! otherwise repairs an existing entry, because repair could act on an object
//! replaced by a concurrent process. A rejected entry left in place may
//! require explicit recovery before retrying under a `0700`-preserving umask.
//! A failed call returns no descriptor.

#![cfg(all(target_os = "linux", target_arch = "x86_64"))]

use std::ffi::{CStr, CString};
use std::fmt;
use std::fs::File;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};

/// Fixed first component below the trusted app-data descriptor.
const ACCOUNTS_COMPONENT: &CStr = c"accounts";
/// Fixed last component; the Python local runtime data root, never a database.
const LOCAL_RUNTIME_COMPONENT: &CStr = c"local-runtime-v1";
/// Exact directory mode accepted and requested for every level.
const PRIVATE_DIR_MODE: u32 = 0o700;
/// Permission and special bits compared for an exact private mode.
const MODE_MASK: u32 = 0o7777;
/// Descriptor-relative open flags: no symlink following, no inherited fd, and
/// the entry must itself be a directory.
const DIRECTORY_FLAGS: libc::c_int =
    libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;
/// Bounded retries when another process creates or removes a fixed component
/// between our lookup and creation.
const CREATE_ATTEMPTS: usize = 3;
/// Canonical lowercase hyphenated UUID byte length.
const CANONICAL_ID_LEN: usize = 36;

/// A fixed account-storage refusal.
///
/// Variants carry no path, account identifier, inode, environment value, or
/// I/O detail. `Display` therefore cannot leak a caller path or a rejected ID.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AccountStorageError {
    InvalidAccountId,
    BaseNotDirectory,
    BaseWrongOwner,
    BaseWrongMode,
    NotDirectory,
    WrongOwner,
    WrongMode,
    CreatedWrongMode,
    OpenFailed,
    CreateFailed,
    InspectFailed,
}

impl fmt::Display for AccountStorageError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::InvalidAccountId => "account identifier is not a canonical lowercase UUID",
            Self::BaseNotDirectory => "trusted app-data descriptor is not a directory",
            Self::BaseWrongOwner => "trusted app-data directory is not owned by this user",
            Self::BaseWrongMode => "trusted app-data directory is not exactly 0700",
            Self::NotDirectory => {
                "account storage component is not a real directory (or would follow a symlink)"
            }
            Self::WrongOwner => "account storage directory is not owned by this user",
            Self::WrongMode => "account storage directory is not exactly 0700",
            Self::CreatedWrongMode => {
                "new account storage directory was created with a mode other than 0700"
            }
            Self::OpenFailed => "account storage directory could not be opened",
            Self::CreateFailed => "account storage directory could not be created",
            Self::InspectFailed => "account storage directory could not be inspected",
        })
    }
}

impl std::error::Error for AccountStorageError {}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DirectoryFault {
    NotDirectory,
    WrongOwner,
    WrongMode,
}

enum ChildOpen {
    Missing,
    NotDirectory,
    Other,
}

/// Open or create the fixed private account runtime directory.
///
/// `app_data_dir` must be a caller-owned descriptor for the trusted private
/// app-data directory. It is borrowed, never resolved through a path. The
/// returned descriptor is the only value produced; the database is not opened.
pub(crate) fn open_account_runtime_dir(
    app_data_dir: &File,
    account_id: &str,
) -> Result<OwnedFd, AccountStorageError> {
    // Syntax is validated before any descriptor inspection or filesystem I/O.
    validate_account_id(account_id)?;
    let account_component =
        CString::new(account_id).map_err(|_| AccountStorageError::InvalidAccountId)?;

    let expected_uid = unsafe { libc::geteuid() };
    let base_stat = fstat(app_data_dir.as_raw_fd())?;
    match inspect_directory(&base_stat, expected_uid) {
        Ok(()) => {}
        Err(DirectoryFault::NotDirectory) => return Err(AccountStorageError::BaseNotDirectory),
        Err(DirectoryFault::WrongOwner) => return Err(AccountStorageError::BaseWrongOwner),
        Err(DirectoryFault::WrongMode) => return Err(AccountStorageError::BaseWrongMode),
    }

    let accounts =
        open_or_create_component(app_data_dir.as_raw_fd(), ACCOUNTS_COMPONENT, expected_uid)?;
    let account = open_or_create_component(
        accounts.as_raw_fd(),
        account_component.as_c_str(),
        expected_uid,
    )?;
    open_or_create_component(account.as_raw_fd(), LOCAL_RUNTIME_COMPONENT, expected_uid)
}

/// Validate one canonical lowercase hyphenated UUID before any descriptor or
/// filesystem operation. This is syntax only and grants no authority.
fn validate_account_id(account_id: &str) -> Result<(), AccountStorageError> {
    let bytes = account_id.as_bytes();
    if bytes.len() != CANONICAL_ID_LEN {
        return Err(AccountStorageError::InvalidAccountId);
    }
    for (position, byte) in bytes.iter().copied().enumerate() {
        let valid = match position {
            8 | 13 | 18 | 23 => byte == b'-',
            _ => matches!(byte, b'0'..=b'9' | b'a'..=b'f'),
        };
        if !valid {
            return Err(AccountStorageError::InvalidAccountId);
        }
    }
    Ok(())
}

/// Check an `fstat` result for the exact directory type, owner, and mode.
fn inspect_directory(stat: &libc::stat, expected_uid: libc::uid_t) -> Result<(), DirectoryFault> {
    if stat.st_mode & libc::S_IFMT != libc::S_IFDIR {
        return Err(DirectoryFault::NotDirectory);
    }
    if stat.st_uid != expected_uid {
        return Err(DirectoryFault::WrongOwner);
    }
    if stat.st_mode & MODE_MASK != PRIVATE_DIR_MODE {
        return Err(DirectoryFault::WrongMode);
    }
    Ok(())
}

/// Open or create one fixed component relative to an already-open directory
/// descriptor. An existing entry is never repaired: the opened descriptor must
/// already be a directory owned by the effective user with mode `0700`.
///
/// A directory created here is attributed to this call only when `mkdirat`
/// actually created it; the `EEXIST` path reopens the entry and inspects it as
/// pre-existing, so a narrower mode there is `WrongMode` rather than
/// `CreatedWrongMode`. Components created before a later failure are not
/// removed or repaired; see the module documentation.
fn open_or_create_component(
    parent: RawFd,
    name: &CStr,
    expected_uid: libc::uid_t,
) -> Result<OwnedFd, AccountStorageError> {
    for _ in 0..CREATE_ATTEMPTS {
        match open_directory(parent, name) {
            Ok(opened) => {
                verify_open_component(&opened, expected_uid, false)?;
                return Ok(opened);
            }
            Err(ChildOpen::Missing) => {}
            Err(ChildOpen::NotDirectory) => return Err(AccountStorageError::NotDirectory),
            Err(ChildOpen::Other) => return Err(AccountStorageError::OpenFailed),
        }

        let created = create_directory(parent, name)?;
        match open_directory(parent, name) {
            Ok(opened) => {
                verify_open_component(&opened, expected_uid, created)?;
                return Ok(opened);
            }
            // Another process removed the component between our create and
            // open. Retry only within this bounded loop.
            Err(ChildOpen::Missing) => {}
            Err(ChildOpen::NotDirectory) => return Err(AccountStorageError::NotDirectory),
            Err(ChildOpen::Other) => return Err(AccountStorageError::OpenFailed),
        }
    }
    Err(AccountStorageError::OpenFailed)
}

fn open_directory(parent: RawFd, name: &CStr) -> Result<OwnedFd, ChildOpen> {
    let descriptor = unsafe { libc::openat(parent, name.as_ptr(), DIRECTORY_FLAGS) };
    if descriptor >= 0 {
        // `openat` returned a fresh descriptor that is owned from here on.
        return Ok(unsafe { OwnedFd::from_raw_fd(descriptor) });
    }
    let errno = last_errno();
    Err(match errno {
        libc::ENOENT => ChildOpen::Missing,
        libc::ENOTDIR | libc::ELOOP => ChildOpen::NotDirectory,
        _ => ChildOpen::Other,
    })
}

fn create_directory(parent: RawFd, name: &CStr) -> Result<bool, AccountStorageError> {
    let result = unsafe { libc::mkdirat(parent, name.as_ptr(), PRIVATE_DIR_MODE) };
    if result == 0 {
        return Ok(true);
    }
    match last_errno() {
        // A concurrent creator won; reopen and inspect that entry rather than
        // treating it as ours.
        libc::EEXIST => Ok(false),
        _ => Err(AccountStorageError::CreateFailed),
    }
}

fn verify_open_component(
    descriptor: &OwnedFd,
    expected_uid: libc::uid_t,
    created: bool,
) -> Result<(), AccountStorageError> {
    let stat = fstat(descriptor.as_raw_fd())?;
    match inspect_directory(&stat, expected_uid) {
        Ok(()) => Ok(()),
        Err(DirectoryFault::NotDirectory) => Err(AccountStorageError::NotDirectory),
        Err(DirectoryFault::WrongOwner) => Err(AccountStorageError::WrongOwner),
        Err(DirectoryFault::WrongMode) if created => Err(AccountStorageError::CreatedWrongMode),
        Err(DirectoryFault::WrongMode) => Err(AccountStorageError::WrongMode),
    }
}

fn fstat(descriptor: RawFd) -> Result<libc::stat, AccountStorageError> {
    let mut stat = unsafe { std::mem::zeroed::<libc::stat>() };
    let result = unsafe { libc::fstat(descriptor, &mut stat) };
    if result == 0 {
        Ok(stat)
    } else {
        Err(AccountStorageError::InspectFailed)
    }
}

fn last_errno() -> libc::c_int {
    io::Error::last_os_error()
        .raw_os_error()
        .unwrap_or(libc::EIO)
}

#[cfg(test)]
#[path = "account_storage/tests.rs"]
mod tests;
