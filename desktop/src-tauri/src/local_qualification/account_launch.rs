//! Descriptor-preserving qualification account-runtime preparation.
//!
//! This module is the filesystem bridge between an authenticated qualification
//! session and the future local supervisor. It accepts only two trusted inputs:
//! the launcher-prepared absolute app-data directory path and an already-parsed
//! [`AccountId`] from the frozen gateway wire. It does not authenticate, does
//! not check entitlement, does not open a database, does not talk to the
//! gateway, and does not start or supervise a process. The caller must have
//! completed authentication and observed `Ready` before calling [`prepare`];
//! nothing returned here is a grant.
//!
//! # What is pinned
//!
//! [`PreparedAccountRuntime::prepare`] validates the app-data path as a clean
//! absolute path (no empty, `.` or `..` components, no leading root-only
//! path), then walks the existing ancestors from `/` with descriptor-relative
//! `openat(O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC)` calls. Ancestors must already
//! exist; only the final app-data leaf is created when absent, with
//! `mkdirat(0700)` relative to the pinned parent. The created or existing leaf
//! must be a real directory owned by the effective UID with an exact `0700`
//! mode, and the directory entry must still name the opened inode (a
//! `fstatat(AT_SYMLINK_NOFOLLOW)` alias check). Nothing is chmodded, repaired,
//! or recursively created, and the process umask is never changed.
//!
//! The held leaf descriptor and the typed account identifier are then passed
//! to the frozen [`crate::account_storage::open_account_runtime_dir`], which
//! creates or opens `accounts/<id>/local-runtime-v1`. This module reopens those
//! fixed subcomponents read-only, verifies each is a real `0700` directory
//! owned by the effective UID, and requires the reopened leaf inode to be the
//! exact descriptor returned by account storage. The returned value keeps the
//! app-data, `accounts`, account and runtime descriptors and the reconstructed
//! path alive for the later supervisor handoff.
//!
//! # Handoff revalidation
//!
//! [`PreparedAccountRuntime::path_for_spawn`] reopens the whole stored path
//! read-only with the same no-follow flags and compares fresh
//! `(st_dev, st_ino, st_uid, st_mode)` values against the retained app-data,
//! `accounts`, account and runtime identities. It never creates, chmods,
//! repairs, or rebinds anything. A removed component stays removed; a renamed
//! and replaced component is refused even when the replacement is also a
//! `0700` directory.
//!
//! This detects an observed substitution or absence before a spawn. It is not
//! a same-UID confinement boundary, not an atomic handoff, and not a defense
//! against a process that mutates the tree after `path_for_spawn` returns. The
//! supervisor must revalidate the path again at the point it uses it.
//!
//! # Out of scope
//!
//! No database, credential, socket, listener, sidecar, supervisor, grant,
//! entitlement, clock, logging, environment read, canonicalization, symlink
//! resolution, or global umask mutation. Errors and `Debug` output are fixed
//! and carry no path, account identifier, inode, or OS error detail.

#![cfg(all(target_os = "linux", target_arch = "x86_64"))]

use std::ffi::{CString, OsStr, OsString};
use std::fmt;
use std::fs::File;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, RawFd};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};

use crate::local_qualification::gateway_wire::AccountId;

/// Fixed first component below the trusted app-data descriptor.
const ACCOUNTS_COMPONENT: &str = "accounts";
/// Fixed last component; the Python local runtime data root, never a database.
const LOCAL_RUNTIME_COMPONENT: &str = "local-runtime-v1";
/// Exact directory mode required for every private component.
const PRIVATE_DIR_MODE: u32 = 0o700;
/// Mask selecting permission and special bits.
const MODE_MASK: u32 = 0o7777;
/// Descriptor-relative open flags: directory, no symlink following, no fd
/// inheritance.
const DIRECTORY_FLAGS: libc::c_int =
    libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;
/// Bounded retries when another process races component creation.
const CREATE_ATTEMPTS: usize = 3;
/// Bounded component count for the trusted app-data path.
const MAX_PATH_COMPONENTS: usize = 64;
/// Bounded single-component byte length (`NAME_MAX` is 255 on Linux).
const MAX_COMPONENT_BYTES: usize = 255;
/// Bounded complete path byte length (`PATH_MAX` is 4096 on Linux).
const MAX_PATH_BYTES: usize = 4096;

/// A fixed account-launch refusal.
///
/// Every variant is payload-free: no path, account identifier, inode, mode or
/// OS error text can reach a caller through `Display` or `Debug`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AccountLaunchError {
    PathNotAbsolute,
    PathNotClean,
    PathTooLong,
    RootRefused,
    AncestorMissing,
    AncestorNotDirectory,
    AncestorOpenFailed,
    AppDataNotDirectory,
    AppDataWrongOwner,
    AppDataWrongMode,
    AppDataReplaced,
    AppDataCreateFailed,
    AppDataOpenFailed,
    StorageRefused,
    ComponentMissing,
    ComponentNotDirectory,
    ComponentWrongOwner,
    ComponentWrongMode,
    ComponentReplaced,
    ComponentOpenFailed,
    InspectFailed,
}

impl fmt::Display for AccountLaunchError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::PathNotAbsolute => "app-data path is not absolute",
            Self::PathNotClean => "app-data path has an empty, `.` or `..` component",
            Self::PathTooLong => "app-data path exceeds the bounded length",
            Self::RootRefused => "app-data path may not be the filesystem root",
            Self::AncestorMissing => "an existing app-data ancestor directory is missing",
            Self::AncestorNotDirectory => {
                "an app-data ancestor is not a real directory (or would follow a symlink)"
            }
            Self::AncestorOpenFailed => "an app-data ancestor directory could not be opened",
            Self::AppDataNotDirectory => {
                "app-data leaf is not a real directory (or would follow a symlink)"
            }
            Self::AppDataWrongOwner => "app-data leaf is not owned by this user",
            Self::AppDataWrongMode => "app-data leaf is not exactly 0700",
            Self::AppDataReplaced => "app-data leaf entry no longer names the opened directory",
            Self::AppDataCreateFailed => "app-data leaf directory could not be created",
            Self::AppDataOpenFailed => "app-data leaf directory could not be opened",
            Self::StorageRefused => "account runtime storage refused the fixed leaf layout",
            Self::ComponentMissing => "a fixed account runtime component is missing",
            Self::ComponentNotDirectory => {
                "a fixed account runtime component is not a real directory"
            }
            Self::ComponentWrongOwner => {
                "a fixed account runtime component is not owned by this user"
            }
            Self::ComponentWrongMode => "a fixed account runtime component is not exactly 0700",
            Self::ComponentReplaced => {
                "a fixed account runtime component no longer names the retained directory"
            }
            Self::ComponentOpenFailed => "a fixed account runtime component could not be opened",
            Self::InspectFailed => "a fixed account runtime component could not be inspected",
        })
    }
}

impl std::error::Error for AccountLaunchError {}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct DirectoryIdentity {
    device: u64,
    inode: u64,
    uid: u32,
    mode: u32,
}

impl DirectoryIdentity {
    fn is_directory(self) -> bool {
        self.mode & libc::S_IFMT == libc::S_IFDIR
    }

    fn is_private(self) -> bool {
        self.mode & MODE_MASK == PRIVATE_DIR_MODE
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DirectoryOpenFault {
    Missing,
    NotDirectory,
    Other,
}

/// A prepared, descriptor-pinned account runtime directory.
///
/// The four descriptors and the reconstructed path must stay alive until the
/// supervisor has handed the path to the runtime. Dropping this value closes
/// the descriptors but does not delete or repair anything on disk.
pub(crate) struct PreparedAccountRuntime {
    components: Vec<OsString>,
    account_component: OsString,
    app_data: File,
    app_data_identity: DirectoryIdentity,
    accounts: File,
    accounts_identity: DirectoryIdentity,
    account: File,
    account_identity: DirectoryIdentity,
    runtime: File,
    runtime_identity: DirectoryIdentity,
    path: PathBuf,
}

impl fmt::Debug for PreparedAccountRuntime {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("PreparedAccountRuntime(..)")
    }
}

impl PreparedAccountRuntime {
    /// Prepare the fixed account runtime leaf for one typed account.
    ///
    /// `app_data` is the trusted absolute app-data directory path prepared by
    /// the qualification launcher. Its existing ancestors are opened
    /// descriptor-relatively; only the final leaf is created when absent.
    /// `account` must be the exact typed identifier from a completed
    /// authentication and `Ready` observation. This function performs no
    /// authentication, entitlement check, database access, or process work.
    pub(crate) fn prepare(
        app_data: &Path,
        account: &AccountId,
    ) -> Result<Self, AccountLaunchError> {
        let components = validate_app_data_path(app_data)?;
        let expected_uid = unsafe { libc::geteuid() };

        let root = open_root()?;
        let mut parent = root;
        for component in &components[..components.len() - 1] {
            parent =
                open_directory_at(parent.as_raw_fd(), component).map_err(|fault| match fault {
                    DirectoryOpenFault::Missing => AccountLaunchError::AncestorMissing,
                    DirectoryOpenFault::NotDirectory => AccountLaunchError::AncestorNotDirectory,
                    DirectoryOpenFault::Other => AccountLaunchError::AncestorOpenFailed,
                })?;
        }

        let leaf_name = components
            .last()
            .expect("validated app-data path has at least one component");
        let (app_data_file, app_data_identity) =
            open_or_create_app_data(parent.as_raw_fd(), leaf_name, expected_uid)?;

        // The frozen product module owns the fixed `accounts/<uuid>/
        // local-runtime-v1` layout. It receives the held descriptor and the
        // exact typed identifier spelling, never a caller-supplied path.
        let runtime_fd =
            crate::account_storage::open_account_runtime_dir(&app_data_file, account.as_str())
                .map_err(|_| AccountLaunchError::StorageRefused)?;
        let runtime = File::from(runtime_fd);

        // Reopen the fixed subcomponents read-only so this value pins the
        // exact directories the path will name, and refuse a tree that was
        // substituted between account storage's return and this walk.
        let accounts =
            open_required_component(app_data_file.as_raw_fd(), OsStr::new(ACCOUNTS_COMPONENT))?;
        let accounts_identity = inspect_private(&accounts, expected_uid)?;
        let account_file =
            open_required_component(accounts.as_raw_fd(), OsStr::new(account.as_str()))?;
        let account_identity = inspect_private(&account_file, expected_uid)?;
        let reopened_runtime = open_required_component(
            account_file.as_raw_fd(),
            OsStr::new(LOCAL_RUNTIME_COMPONENT),
        )?;
        let reopened_identity = inspect_private(&reopened_runtime, expected_uid)?;
        let runtime_identity = inspect_private(&runtime, expected_uid)?;
        if runtime_identity != reopened_identity {
            return Err(AccountLaunchError::ComponentReplaced);
        }

        let path = build_path(&components, account.as_str());
        if path.as_os_str().as_bytes().len() > MAX_PATH_BYTES {
            return Err(AccountLaunchError::PathTooLong);
        }

        let prepared = Self {
            components,
            account_component: OsString::from(account.as_str()),
            app_data: app_data_file,
            app_data_identity,
            accounts,
            accounts_identity,
            account: account_file,
            account_identity,
            runtime,
            runtime_identity,
            path,
        };

        // Refuse to return a handle whose reconstructed path does not already
        // name the retained descriptors, for example because an ancestor was
        // renamed while account storage was creating the leaf. This is a
        // read-only walk and creates nothing.
        prepared.path_for_spawn()?;
        Ok(prepared)
    }

    /// Revalidate the retained path read-only and return it for a spawn.
    ///
    /// The whole path is reopened with `O_NOFOLLOW` and every component's
    /// fresh `(st_dev, st_ino, st_uid, st_mode)` is compared against the
    /// retained identity. Missing components are errors and are never
    /// recreated. This is a pre-spawn observation, not a confinement or
    /// atomic-handoff guarantee; the supervisor must revalidate again.
    pub(crate) fn path_for_spawn(&self) -> Result<&Path, AccountLaunchError> {
        let expected_uid = unsafe { libc::geteuid() };

        let app_data = reopen_app_data_path(&self.components)?;
        let app_data_identity = inspect_private(&app_data, expected_uid)?;
        if app_data_identity != self.app_data_identity {
            return Err(AccountLaunchError::AppDataReplaced);
        }

        let accounts =
            open_required_component(app_data.as_raw_fd(), OsStr::new(ACCOUNTS_COMPONENT))?;
        let accounts_identity = inspect_private(&accounts, expected_uid)?;
        if accounts_identity != self.accounts_identity {
            return Err(AccountLaunchError::ComponentReplaced);
        }

        let account = open_required_component(accounts.as_raw_fd(), &self.account_component)?;
        let account_identity = inspect_private(&account, expected_uid)?;
        if account_identity != self.account_identity {
            return Err(AccountLaunchError::ComponentReplaced);
        }

        let runtime =
            open_required_component(account.as_raw_fd(), OsStr::new(LOCAL_RUNTIME_COMPONENT))?;
        let runtime_identity = inspect_private(&runtime, expected_uid)?;
        if runtime_identity != self.runtime_identity {
            return Err(AccountLaunchError::ComponentReplaced);
        }

        // Touch the retained descriptors so they stay live through the
        // handoff even when the caller only holds the returned path.
        let _ = (&self.app_data, &self.accounts, &self.account, &self.runtime);

        Ok(&self.path)
    }
}

/// Validate the trusted app-data path without touching the filesystem.
///
/// The path must be absolute, at most [`MAX_PATH_BYTES`] bytes, contain only
/// non-empty normal components with no `.` or `..`, and have a non-root final
/// component. A single trailing slash is accepted; repeated separators are
/// not. No canonicalization or symlink resolution is performed.
fn validate_app_data_path(path: &Path) -> Result<Vec<OsString>, AccountLaunchError> {
    let raw = path.as_os_str().as_bytes();
    if raw.is_empty() || raw.first() != Some(&b'/') {
        return Err(AccountLaunchError::PathNotAbsolute);
    }
    if raw.len() > MAX_PATH_BYTES {
        return Err(AccountLaunchError::PathTooLong);
    }
    if raw.contains(&0) {
        return Err(AccountLaunchError::PathNotClean);
    }

    let mut parts = raw.split(|byte| *byte == b'/').skip(1).collect::<Vec<_>>();
    if parts.last() == Some(&&b""[..]) {
        parts.pop();
    }
    if parts.is_empty() {
        return Err(AccountLaunchError::RootRefused);
    }
    if parts.len() > MAX_PATH_COMPONENTS {
        return Err(AccountLaunchError::PathTooLong);
    }

    let mut components = Vec::with_capacity(parts.len());
    for part in parts {
        if part.is_empty() || part == b"." || part == b".." {
            return Err(AccountLaunchError::PathNotClean);
        }
        if part.len() > MAX_COMPONENT_BYTES {
            return Err(AccountLaunchError::PathTooLong);
        }
        components.push(OsString::from_vec(part.to_vec()));
    }
    Ok(components)
}

fn open_root() -> Result<File, AccountLaunchError> {
    let descriptor = unsafe { libc::open(c"/".as_ptr(), DIRECTORY_FLAGS) };
    if descriptor >= 0 {
        Ok(unsafe { File::from_raw_fd(descriptor) })
    } else {
        Err(AccountLaunchError::AncestorOpenFailed)
    }
}

fn open_directory_at(parent: RawFd, name: &OsStr) -> Result<File, DirectoryOpenFault> {
    let raw = name.as_bytes();
    if raw.is_empty() || raw.contains(&0) {
        return Err(DirectoryOpenFault::Other);
    }
    let name = CString::new(raw).map_err(|_| DirectoryOpenFault::Other)?;
    let descriptor = unsafe { libc::openat(parent, name.as_ptr(), DIRECTORY_FLAGS) };
    if descriptor >= 0 {
        return Ok(unsafe { File::from_raw_fd(descriptor) });
    }
    Err(match last_errno() {
        libc::ENOENT => DirectoryOpenFault::Missing,
        libc::ENOTDIR | libc::ELOOP => DirectoryOpenFault::NotDirectory,
        _ => DirectoryOpenFault::Other,
    })
}

fn open_required_component(parent: RawFd, name: &OsStr) -> Result<File, AccountLaunchError> {
    open_directory_at(parent, name).map_err(|fault| match fault {
        DirectoryOpenFault::Missing => AccountLaunchError::ComponentMissing,
        DirectoryOpenFault::NotDirectory => AccountLaunchError::ComponentNotDirectory,
        DirectoryOpenFault::Other => AccountLaunchError::ComponentOpenFailed,
    })
}

fn open_or_create_app_data(
    parent: RawFd,
    name: &OsStr,
    expected_uid: u32,
) -> Result<(File, DirectoryIdentity), AccountLaunchError> {
    for _ in 0..CREATE_ATTEMPTS {
        match open_directory_at(parent, name) {
            Ok(file) => {
                let identity = inspect_app_data(&file, expected_uid)?;
                verify_app_data_entry(parent, name, identity)?;
                return Ok((file, identity));
            }
            Err(DirectoryOpenFault::Missing) => {}
            Err(DirectoryOpenFault::NotDirectory) => {
                return Err(AccountLaunchError::AppDataNotDirectory)
            }
            Err(DirectoryOpenFault::Other) => return Err(AccountLaunchError::AppDataOpenFailed),
        }

        create_app_data_leaf(parent, name)?;
    }
    Err(AccountLaunchError::AppDataOpenFailed)
}

fn create_app_data_leaf(parent: RawFd, name: &OsStr) -> Result<(), AccountLaunchError> {
    let name =
        CString::new(name.as_bytes()).map_err(|_| AccountLaunchError::AppDataCreateFailed)?;
    let result = unsafe { libc::mkdirat(parent, name.as_ptr(), PRIVATE_DIR_MODE) };
    if result == 0 {
        return Ok(());
    }
    match last_errno() {
        // A concurrent creator won; the bounded loop reopens and inspects it
        // as pre-existing rather than claiming it as ours.
        libc::EEXIST => Ok(()),
        _ => Err(AccountLaunchError::AppDataCreateFailed),
    }
}

fn inspect_app_data(
    file: &File,
    expected_uid: u32,
) -> Result<DirectoryIdentity, AccountLaunchError> {
    let identity = identity_from_file(file)?;
    if !identity.is_directory() {
        return Err(AccountLaunchError::AppDataNotDirectory);
    }
    if identity.uid != expected_uid {
        return Err(AccountLaunchError::AppDataWrongOwner);
    }
    if !identity.is_private() {
        return Err(AccountLaunchError::AppDataWrongMode);
    }
    Ok(identity)
}

fn inspect_private(
    file: &File,
    expected_uid: u32,
) -> Result<DirectoryIdentity, AccountLaunchError> {
    let identity = identity_from_file(file)?;
    if !identity.is_directory() {
        return Err(AccountLaunchError::ComponentNotDirectory);
    }
    if identity.uid != expected_uid {
        return Err(AccountLaunchError::ComponentWrongOwner);
    }
    if !identity.is_private() {
        return Err(AccountLaunchError::ComponentWrongMode);
    }
    Ok(identity)
}

/// Confirm the directory entry still names the inode just opened, without
/// following a symlink. This is the "no aliases" check for the app-data leaf.
fn verify_app_data_entry(
    parent: RawFd,
    name: &OsStr,
    identity: DirectoryIdentity,
) -> Result<(), AccountLaunchError> {
    let name = CString::new(name.as_bytes()).map_err(|_| AccountLaunchError::AppDataOpenFailed)?;
    let mut stat = unsafe { std::mem::zeroed::<libc::stat>() };
    let result =
        unsafe { libc::fstatat(parent, name.as_ptr(), &mut stat, libc::AT_SYMLINK_NOFOLLOW) };
    if result != 0 {
        return Err(AccountLaunchError::AppDataOpenFailed);
    }
    let entry_device = stat.st_dev as u64;
    let entry_inode = stat.st_ino as u64;
    if entry_device != identity.device || entry_inode != identity.inode {
        return Err(AccountLaunchError::AppDataReplaced);
    }
    Ok(())
}

fn identity_from_file(file: &File) -> Result<DirectoryIdentity, AccountLaunchError> {
    let mut stat = unsafe { std::mem::zeroed::<libc::stat>() };
    if unsafe { libc::fstat(file.as_raw_fd(), &mut stat) } != 0 {
        return Err(AccountLaunchError::InspectFailed);
    }
    Ok(DirectoryIdentity {
        device: stat.st_dev as u64,
        inode: stat.st_ino as u64,
        uid: stat.st_uid,
        mode: stat.st_mode as u32,
    })
}

/// Reopen the stored app-data path from `/` with no symlink following.
///
/// Ancestors and the final leaf must all exist; nothing is created.
fn reopen_app_data_path(components: &[OsString]) -> Result<File, AccountLaunchError> {
    let mut current = open_root()?;
    for (index, component) in components.iter().enumerate() {
        current = match open_directory_at(current.as_raw_fd(), component) {
            Ok(file) => file,
            Err(DirectoryOpenFault::Missing) => {
                return Err(if index + 1 == components.len() {
                    AccountLaunchError::ComponentMissing
                } else {
                    AccountLaunchError::AncestorMissing
                })
            }
            Err(DirectoryOpenFault::NotDirectory) => {
                return Err(if index + 1 == components.len() {
                    AccountLaunchError::ComponentNotDirectory
                } else {
                    AccountLaunchError::AncestorNotDirectory
                })
            }
            Err(DirectoryOpenFault::Other) => return Err(AccountLaunchError::ComponentOpenFailed),
        };
    }
    Ok(current)
}

fn build_path(components: &[OsString], account: &str) -> PathBuf {
    let mut path = PathBuf::from("/");
    for component in components {
        path.push(component);
    }
    path.push(ACCOUNTS_COMPONENT);
    path.push(account);
    path.push(LOCAL_RUNTIME_COMPONENT);
    path
}

fn last_errno() -> libc::c_int {
    io::Error::last_os_error()
        .raw_os_error()
        .unwrap_or(libc::EIO)
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::fs::{self, DirBuilder, File};
    use std::os::unix::fs::{symlink, DirBuilderExt, MetadataExt, PermissionsExt};
    use std::process;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    const ACCOUNT_A: &str = "84a0fe28-a0f3-47d8-b220-11ad5cabaf95";
    const ACCOUNT_B: &str = "3f6c2b90-5d1e-4a7c-9e02-6b8d4f1a2c35";

    static TEMP_COUNTER: AtomicUsize = AtomicUsize::new(0);

    struct Fixture {
        root: PathBuf,
    }

    impl Fixture {
        fn new(label: &str) -> Self {
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .expect("clock")
                .as_nanos();
            let root = std::env::temp_dir().join(format!(
                "kelp-account-launch-{label}-{}-{}-{}",
                process::id(),
                TEMP_COUNTER.fetch_add(1, Ordering::Relaxed),
                nanos
            ));
            DirBuilder::new()
                .mode(0o700)
                .create(&root)
                .expect("create fixture root");
            Self { root }
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    fn account(raw: &str) -> AccountId {
        AccountId::parse(raw).expect("canonical lowercase UUIDv4")
    }

    fn private_dir(path: &Path) {
        DirBuilder::new()
            .mode(0o700)
            .create(path)
            .expect("create private directory");
    }

    fn mode_of(path: &Path) -> u32 {
        fs::symlink_metadata(path)
            .expect("stat path")
            .permissions()
            .mode()
            & MODE_MASK
    }

    fn uid_of(path: &Path) -> u32 {
        fs::symlink_metadata(path).expect("stat path").uid()
    }

    fn runtime_path(app_data: &Path, id: &str) -> PathBuf {
        app_data
            .join(ACCOUNTS_COMPONENT)
            .join(id)
            .join(LOCAL_RUNTIME_COMPONENT)
    }

    #[test]
    fn prepares_two_separate_account_leaves_under_one_app_data_leaf() {
        let fixture = Fixture::new("two-leaves");
        let app_data = fixture.root.join("kelp-app-data");

        let first =
            PreparedAccountRuntime::prepare(&app_data, &account(ACCOUNT_A)).expect("first account");
        let second = PreparedAccountRuntime::prepare(&app_data, &account(ACCOUNT_B))
            .expect("second account");

        let first_path = first.path_for_spawn().expect("first path").to_path_buf();
        let second_path = second.path_for_spawn().expect("second path").to_path_buf();

        assert_eq!(first_path, runtime_path(&app_data, ACCOUNT_A));
        assert_eq!(second_path, runtime_path(&app_data, ACCOUNT_B));
        assert_ne!(first_path, second_path);
        assert!(first_path.is_dir());
        assert!(second_path.is_dir());
        assert!(app_data.join(ACCOUNTS_COMPONENT).join(ACCOUNT_A).is_dir());
        assert!(app_data.join(ACCOUNTS_COMPONENT).join(ACCOUNT_B).is_dir());
    }

    #[test]
    fn creates_every_component_with_exact_private_mode_and_owner() {
        let fixture = Fixture::new("exact-mode");
        let app_data = fixture.root.join("kelp-app-data");
        let prepared =
            PreparedAccountRuntime::prepare(&app_data, &account(ACCOUNT_A)).expect("prepare");

        let expected_uid = unsafe { libc::geteuid() };
        let accounts = app_data.join(ACCOUNTS_COMPONENT);
        let account_dir = accounts.join(ACCOUNT_A);
        let runtime = runtime_path(&app_data, ACCOUNT_A);

        for path in [&app_data, &accounts, &account_dir, &runtime] {
            assert_eq!(mode_of(path), PRIVATE_DIR_MODE, "{path:?}");
            assert_eq!(uid_of(path), expected_uid, "{path:?}");
        }

        assert_eq!(prepared.path_for_spawn().expect("revalidates"), runtime);
    }

    #[test]
    fn existing_private_app_data_leaf_is_reused_without_repair() {
        let fixture = Fixture::new("reuse-leaf");
        let app_data = fixture.root.join("kelp-app-data");
        private_dir(&app_data);
        let sentinel = app_data.join("keep.txt");
        File::create(&sentinel).expect("sentinel");

        let prepared =
            PreparedAccountRuntime::prepare(&app_data, &account(ACCOUNT_A)).expect("prepare");

        assert!(sentinel.is_file());
        assert_eq!(mode_of(&app_data), PRIVATE_DIR_MODE);
        assert!(prepared.path_for_spawn().is_ok());
    }

    #[test]
    fn refuses_symlinked_ancestor_without_touching_the_target() {
        let fixture = Fixture::new("symlink-ancestor");
        let real = fixture.root.join("real");
        private_dir(&real);
        let link = fixture.root.join("link");
        symlink(&real, &link).expect("ancestor symlink");

        let app_data = link.join("leaf");
        assert_eq!(
            PreparedAccountRuntime::prepare(&app_data, &account(ACCOUNT_A)).unwrap_err(),
            AccountLaunchError::AncestorNotDirectory
        );
        assert!(!real.join("leaf").exists());
    }

    #[test]
    fn refuses_symlinked_app_data_leaf() {
        let fixture = Fixture::new("symlink-leaf");
        let real = fixture.root.join("real");
        private_dir(&real);
        let link = fixture.root.join("leaf");
        symlink(&real, &link).expect("leaf symlink");

        assert_eq!(
            PreparedAccountRuntime::prepare(&link, &account(ACCOUNT_A)).unwrap_err(),
            AccountLaunchError::AppDataNotDirectory
        );
        assert!(!real.join(ACCOUNTS_COMPONENT).exists());
    }

    #[test]
    fn refuses_regular_file_app_data_leaf() {
        let fixture = Fixture::new("file-leaf");
        let leaf = fixture.root.join("leaf");
        File::create(&leaf).expect("regular file");

        assert_eq!(
            PreparedAccountRuntime::prepare(&leaf, &account(ACCOUNT_A)).unwrap_err(),
            AccountLaunchError::AppDataNotDirectory
        );
    }

    #[test]
    fn refuses_non_private_existing_app_data_leaf_without_repairing_it() {
        let fixture = Fixture::new("wrong-mode");
        let leaf = fixture.root.join("leaf");
        fs::create_dir(&leaf).expect("leaf");
        fs::set_permissions(&leaf, fs::Permissions::from_mode(0o755)).expect("chmod fixture");

        assert_eq!(
            PreparedAccountRuntime::prepare(&leaf, &account(ACCOUNT_A)).unwrap_err(),
            AccountLaunchError::AppDataWrongMode
        );
        assert_eq!(mode_of(&leaf), 0o755);
        assert!(!leaf.join(ACCOUNTS_COMPONENT).exists());
    }

    #[test]
    fn refuses_symlinked_account_component_before_linking() {
        let fixture = Fixture::new("symlink-account");
        let app_data = fixture.root.join("kelp-app-data");
        private_dir(&app_data);
        let accounts = app_data.join(ACCOUNTS_COMPONENT);
        private_dir(&accounts);
        let elsewhere = fixture.root.join("elsewhere");
        private_dir(&elsewhere);
        symlink(&elsewhere, accounts.join(ACCOUNT_A)).expect("account symlink");

        assert_eq!(
            PreparedAccountRuntime::prepare(&app_data, &account(ACCOUNT_A)).unwrap_err(),
            AccountLaunchError::StorageRefused
        );
        assert!(!elsewhere.join(LOCAL_RUNTIME_COMPONENT).exists());
    }

    #[test]
    fn replacement_rename_before_handoff_is_refused_without_rebinding() {
        let fixture = Fixture::new("replacement");
        let app_data = fixture.root.join("kelp-app-data");
        let prepared =
            PreparedAccountRuntime::prepare(&app_data, &account(ACCOUNT_A)).expect("prepare");
        let runtime = runtime_path(&app_data, ACCOUNT_A);
        let moved = fixture.root.join("moved-runtime");
        fs::rename(&runtime, &moved).expect("rename runtime aside");
        private_dir(&runtime);

        assert_eq!(
            prepared.path_for_spawn().unwrap_err(),
            AccountLaunchError::ComponentReplaced
        );
        assert_eq!(
            prepared.path_for_spawn().unwrap_err(),
            AccountLaunchError::ComponentReplaced
        );
        assert!(runtime.is_dir());
        assert_eq!(mode_of(&runtime), PRIVATE_DIR_MODE);

        // Restoring the retained inode makes the same value valid again: the
        // check is identity-based, not path-string or existence-based.
        fs::remove_dir(&runtime).expect("remove replacement");
        fs::rename(&moved, &runtime).expect("restore runtime");
        assert_eq!(
            prepared.path_for_spawn().expect("restored runtime"),
            runtime.as_path()
        );
    }

    #[test]
    fn absence_during_revalidation_is_never_recreated() {
        let fixture = Fixture::new("absence");
        let app_data = fixture.root.join("kelp-app-data");
        let prepared =
            PreparedAccountRuntime::prepare(&app_data, &account(ACCOUNT_A)).expect("prepare");
        let runtime = runtime_path(&app_data, ACCOUNT_A);
        fs::remove_dir(&runtime).expect("remove runtime");

        assert_eq!(
            prepared.path_for_spawn().unwrap_err(),
            AccountLaunchError::ComponentMissing
        );
        assert!(!runtime.exists());

        fs::remove_dir_all(app_data.join(ACCOUNTS_COMPONENT)).expect("remove accounts");
        assert_eq!(
            prepared.path_for_spawn().unwrap_err(),
            AccountLaunchError::ComponentMissing
        );
        assert!(!app_data.join(ACCOUNTS_COMPONENT).exists());
    }

    #[test]
    fn revalidation_checks_private_mode_of_each_subcomponent() {
        let fixture = Fixture::new("subcomponent-mode");
        let app_data = fixture.root.join("kelp-app-data");
        let prepared =
            PreparedAccountRuntime::prepare(&app_data, &account(ACCOUNT_A)).expect("prepare");
        let runtime = runtime_path(&app_data, ACCOUNT_A);
        fs::set_permissions(&runtime, fs::Permissions::from_mode(0o755)).expect("chmod runtime");
        assert_eq!(
            prepared.path_for_spawn().unwrap_err(),
            AccountLaunchError::ComponentWrongMode
        );
        fs::set_permissions(&runtime, fs::Permissions::from_mode(0o700)).expect("restore runtime");

        let accounts = app_data.join(ACCOUNTS_COMPONENT);
        fs::set_permissions(&accounts, fs::Permissions::from_mode(0o750)).expect("chmod accounts");
        assert_eq!(
            prepared.path_for_spawn().unwrap_err(),
            AccountLaunchError::ComponentWrongMode
        );
        fs::set_permissions(&accounts, fs::Permissions::from_mode(0o700))
            .expect("restore accounts");
        assert_eq!(
            prepared.path_for_spawn().expect("restored"),
            runtime.as_path()
        );
    }

    #[test]
    fn revalidation_leaves_an_ordinary_tree_untouched() {
        let fixture = Fixture::new("untouched");
        let app_data = fixture.root.join("kelp-app-data");
        private_dir(&app_data);
        File::create(app_data.join("keep.txt")).expect("sentinel");
        let prepared =
            PreparedAccountRuntime::prepare(&app_data, &account(ACCOUNT_A)).expect("prepare");

        let before = directory_names(&app_data);
        assert_eq!(
            prepared.path_for_spawn().expect("first"),
            prepared.path.as_path()
        );
        let after = directory_names(&app_data);
        assert_eq!(before, after);
        assert!(app_data.join("keep.txt").is_file());
    }

    fn directory_names(path: &Path) -> Vec<OsString> {
        let mut names = fs::read_dir(path)
            .expect("read directory")
            .map(|entry| entry.expect("directory entry").file_name())
            .collect::<Vec<_>>();
        names.sort();
        names
    }

    #[test]
    fn rejects_relative_unclean_root_and_nul_paths() {
        for path in [
            Path::new(""),
            Path::new("relative/path"),
            Path::new("/"),
            Path::new("/a/../b"),
            Path::new("/a/./b"),
            Path::new("//a/b"),
        ] {
            assert!(
                matches!(
                    validate_app_data_path(path),
                    Err(AccountLaunchError::PathNotAbsolute)
                        | Err(AccountLaunchError::PathNotClean)
                        | Err(AccountLaunchError::RootRefused)
                ),
                "{path:?}"
            );
        }

        let nul = OsString::from_vec(b"/a/\0b".to_vec());
        assert_eq!(
            validate_app_data_path(Path::new(&nul)).unwrap_err(),
            AccountLaunchError::PathNotClean
        );
    }

    #[test]
    fn rejects_bounded_path_and_component_lengths() {
        let component = "a".repeat(MAX_COMPONENT_BYTES + 1);
        let too_long_component = PathBuf::from("/").join(component);
        assert_eq!(
            validate_app_data_path(&too_long_component).unwrap_err(),
            AccountLaunchError::PathTooLong
        );

        let deep = PathBuf::from("/").join(vec!["a"; MAX_PATH_COMPONENTS + 1].join("/"));
        assert_eq!(
            validate_app_data_path(&deep).unwrap_err(),
            AccountLaunchError::PathTooLong
        );

        let long = PathBuf::from("/").join("a".repeat(MAX_PATH_BYTES));
        assert_eq!(
            validate_app_data_path(&long).unwrap_err(),
            AccountLaunchError::PathTooLong
        );
    }

    #[test]
    fn trailing_slash_is_accepted_and_path_reconstructed_cleanly() {
        let fixture = Fixture::new("trailing");
        let app_data = fixture.root.join("kelp-app-data");
        let mut raw_with_slash = app_data.as_os_str().to_os_string();
        raw_with_slash.push("/");
        let with_slash = PathBuf::from(raw_with_slash);
        let prepared =
            PreparedAccountRuntime::prepare(&with_slash, &account(ACCOUNT_A)).expect("prepare");
        let path = prepared.path_for_spawn().expect("path");
        assert_eq!(path, runtime_path(&app_data, ACCOUNT_A));
        assert!(!path.to_string_lossy().contains("//"));
    }

    #[test]
    fn debug_and_display_do_not_leak_paths_or_identifiers() {
        let fixture = Fixture::new("no-leak");
        let app_data = fixture.root.join("kelp-app-data");
        let prepared =
            PreparedAccountRuntime::prepare(&app_data, &account(ACCOUNT_A)).expect("prepare");
        let debug = format!("{prepared:?}");
        assert_eq!(debug, "PreparedAccountRuntime(..)");

        let error = validate_app_data_path(Path::new("/a/../b")).unwrap_err();
        let text = format!("{error} {error:?}");
        assert!(!text.contains("/a"));
        assert!(!text.contains(ACCOUNT_A));
    }

    #[test]
    fn opens_nothing_extra_on_a_plain_existing_path() {
        // A caller-supplied app-data leaf that already exists keeps its
        // permissions and inode; prepare only adds the fixed account layout.
        let fixture = Fixture::new("inode");
        let app_data = fixture.root.join("kelp-app-data");
        private_dir(&app_data);
        let before = fs::metadata(&app_data).expect("metadata").ino();
        let _prepared =
            PreparedAccountRuntime::prepare(&app_data, &account(ACCOUNT_A)).expect("prepare");
        let after = fs::metadata(&app_data).expect("metadata").ino();
        assert_eq!(before, after);
        assert_eq!(mode_of(&app_data), PRIVATE_DIR_MODE);
    }
}
