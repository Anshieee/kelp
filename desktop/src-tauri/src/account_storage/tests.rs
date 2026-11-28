//! Filesystem tests for the descriptor-relative account storage primitive.
//!
//! Every fixture is a disposable private directory. Tests use only their own
//! temporary tree; the module itself receives an already-open directory
//! descriptor and never takes a path string for the trusted base.

use super::*;

use std::ffi::OsStr;
use std::fs::{File, OpenOptions, Permissions};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{symlink, DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

const ID_A: &str = "123e4567-e89b-12d3-a456-426614174000";
const ID_B: &str = "9f1c1e2a-3b4d-4c5e-8f60-718293a4b5c6";

static TEMP_COUNTER: AtomicUsize = AtomicUsize::new(0);

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "kelp-account-storage-{label}-{}-{}-{}",
            std::process::id(),
            TEMP_COUNTER.fetch_add(1, Ordering::Relaxed),
            nanos
        ));
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&path)
            .expect("create private fixture root");
        std::fs::set_permissions(&path, Permissions::from_mode(0o700))
            .expect("private fixture mode");
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        // Tests deliberately produce modes such as 0500 and 0755. Restore
        // enough access to remove this fixture only; production code never
        // repairs a directory.
        let _ = std::fs::set_permissions(&self.0, Permissions::from_mode(0o700));
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn private_dir(path: &Path) {
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(path)
        .unwrap_or_else(|error| panic!("create {}: {error}", path.display()));
    std::fs::set_permissions(path, Permissions::from_mode(0o700))
        .unwrap_or_else(|error| panic!("mode {}: {error}", path.display()));
}

fn write_file(path: &Path, bytes: &[u8]) {
    std::fs::write(path, bytes).unwrap_or_else(|error| panic!("write {}: {error}", path.display()));
}

fn read_file(path: &Path) -> Vec<u8> {
    std::fs::read(path).unwrap_or_else(|error| panic!("read {}: {error}", path.display()))
}

fn path_mode(path: &Path) -> u32 {
    std::fs::symlink_metadata(path)
        .unwrap_or_else(|error| panic!("stat {}: {error}", path.display()))
        .mode()
        & 0o7777
}

fn base_file(root: &Path) -> File {
    File::open(root).expect("open trusted base directory")
}

fn fd_stat(fd: &std::os::fd::OwnedFd) -> libc::stat {
    let mut stat = unsafe { std::mem::zeroed::<libc::stat>() };
    let result = unsafe { libc::fstat(fd.as_raw_fd(), &mut stat) };
    assert_eq!(result, 0, "fstat owned descriptor");
    stat
}

fn refusal(result: Result<std::os::fd::OwnedFd, AccountStorageError>) -> AccountStorageError {
    match result {
        Ok(_) => panic!("expected a fixed account-storage refusal"),
        Err(error) => error,
    }
}

fn final_path(root: &Path, account_id: &str) -> PathBuf {
    root.join("accounts")
        .join(account_id)
        .join("local-runtime-v1")
}

#[test]
fn canonical_id_creates_fixed_private_layout_and_returns_owned_final_descriptor() {
    let root = TempDir::new("create");
    let base = base_file(root.path());

    let fd = open_account_runtime_dir(&base, ID_A).expect("open account runtime directory");
    let accounts = root.path().join("accounts");
    let account = accounts.join(ID_A);
    let runtime = account.join("local-runtime-v1");

    for path in [&accounts, &account, &runtime] {
        let metadata = std::fs::symlink_metadata(path)
            .unwrap_or_else(|error| panic!("stat {}: {error}", path.display()));
        assert!(metadata.is_dir(), "{} is a directory", path.display());
        assert!(
            !metadata.file_type().is_symlink(),
            "{} is not a symlink",
            path.display()
        );
        assert_eq!(
            metadata.mode() & 0o7777,
            0o700,
            "{} is 0700",
            path.display()
        );
        assert_eq!(metadata.uid(), unsafe { libc::geteuid() });
    }

    let owned = fd_stat(&fd);
    let on_disk = std::fs::metadata(&runtime).expect("final directory metadata");
    assert_eq!(owned.st_dev, on_disk.dev());
    assert_eq!(owned.st_ino, on_disk.ino());
    assert_eq!(
        owned.st_mode & libc::S_IFMT,
        libc::S_IFDIR,
        "returned descriptor is a directory"
    );
    assert_eq!(
        std::fs::read_dir(&runtime)
            .expect("read final directory")
            .count(),
        0,
        "no database or other file is opened or created"
    );
    assert!(!root.path().join("owner-unlimited.db").exists());
}

#[test]
fn distinct_accounts_are_independent_siblings_and_do_not_share_inodes() {
    let root = TempDir::new("siblings");
    let base = base_file(root.path());

    let first = open_account_runtime_dir(&base, ID_A).expect("first account");
    let first_stat = fd_stat(&first);
    let second = open_account_runtime_dir(&base, ID_B).expect("second account");
    let second_stat = fd_stat(&second);

    assert!(
        first_stat.st_ino != second_stat.st_ino || first_stat.st_dev != second_stat.st_dev,
        "different accounts must not share a final directory"
    );
    assert_eq!(path_mode(&final_path(root.path(), ID_A)), 0o700);
    assert_eq!(path_mode(&final_path(root.path(), ID_B)), 0o700);
    assert_eq!(
        std::fs::read_dir(final_path(root.path(), ID_A))
            .expect("read first account")
            .count(),
        0,
        "creating a sibling does not put state in the first account"
    );

    let accounts = std::fs::metadata(root.path().join("accounts")).expect("accounts metadata");
    assert!(accounts.is_dir());
    assert_eq!(accounts.mode() & 0o7777, 0o700);
}

#[test]
fn invalid_ids_are_rejected_before_filesystem_access() {
    let root = TempDir::new("invalid-ids");
    // A regular file proves the identifier is validated before the base
    // descriptor is inspected. If base I/O happened first this would return
    // BaseNotDirectory instead.
    let not_a_directory = root.path().join("not-a-directory");
    write_file(&not_a_directory, b"sentinel");
    let base = File::open(&not_a_directory).expect("open regular fixture file");

    let invalid = [
        "",
        "123E4567-e89b-12d3-a456-426614174000",
        "123e4567e89b12d3a456426614174000",
        "123e4567-e89b-12d3-a456-42661417400",
        "123e4567-e89b-12d3-a456-4266141740000",
        "123e4567-e89b-12d3-a456-42661417400g",
        "123e4567-e89b-12d3-a456-42661417400/",
        "../123e4567-e89b-12d3-a456-42661417400",
        "123e4567-e89b-12d3-a456-42661417400\\",
        "123e4567-e89b-12d3-a456-42661417400\0",
        "{123e4567-e89b-12d3-a456-426614174000}",
        "urn:uuid:123e4567-e89b-12d3-a456-426614174000",
        "123e4567-e89b-12d3-a456-42661417400 ",
        " 123e4567-e89b-12d3-a456-426614174000",
        "123e4567-e89b-12d3-a456-42661417400\u{00e9}",
        "123e4567-e89b-12d3-a456-42661417400\u{ff11}",
        "%31%32%33e4567-e89b-12d3-a456-426614174000",
    ];

    for account_id in invalid {
        assert_eq!(
            refusal(open_account_runtime_dir(&base, account_id)),
            AccountStorageError::InvalidAccountId,
            "rejecting {account_id:?}"
        );
    }

    assert_eq!(read_file(&not_a_directory), b"sentinel");
    assert!(
        std::fs::read_dir(root.path())
            .expect("read fixture root")
            .all(|entry| entry.expect("entry").file_name() == OsStr::new("not-a-directory")),
        "invalid identifiers create nothing"
    );
}

#[test]
fn base_descriptor_must_be_private_directory() {
    let root = TempDir::new("base-mode");
    std::fs::set_permissions(root.path(), Permissions::from_mode(0o755)).expect("public base mode");
    let base = base_file(root.path());
    assert_eq!(
        refusal(open_account_runtime_dir(&base, ID_A)),
        AccountStorageError::BaseWrongMode
    );
    assert_eq!(path_mode(root.path()), 0o755, "base mode is not repaired");
    assert!(!root.path().join("accounts").exists());

    let file_root = TempDir::new("base-type");
    let regular = file_root.path().join("regular");
    write_file(&regular, b"sentinel");
    let file_base = File::open(&regular).expect("open regular file");
    assert_eq!(
        refusal(open_account_runtime_dir(&file_base, ID_A)),
        AccountStorageError::BaseNotDirectory
    );
    assert_eq!(read_file(&regular), b"sentinel");
    assert!(!file_root.path().join("accounts").exists());

    let link_root = TempDir::new("base-symlink");
    let target = link_root.path().join("target");
    private_dir(&target);
    let link = link_root.path().join("link");
    symlink(&target, &link).expect("symlink base");
    // O_PATH|O_NOFOLLOW yields a descriptor for the symlink itself. The
    // primitive must reject it as a non-directory instead of following it.
    let link_base = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_PATH | libc::O_NOFOLLOW)
        .open(&link)
        .expect("open symlink descriptor");
    assert_eq!(
        refusal(open_account_runtime_dir(&link_base, ID_A)),
        AccountStorageError::BaseNotDirectory
    );
    assert!(
        std::fs::read_dir(&target)
            .expect("read link target")
            .next()
            .is_none(),
        "the symlink target is never populated"
    );
}

#[test]
fn directory_stat_checks_owner_mode_and_type_exactly() {
    let euid = unsafe { libc::geteuid() };
    let mut stat = unsafe { std::mem::zeroed::<libc::stat>() };
    stat.st_mode = libc::S_IFDIR | 0o700;
    stat.st_uid = euid;
    assert_eq!(inspect_directory(&stat, euid), Ok(()));

    stat.st_mode = libc::S_IFDIR | 0o750;
    assert_eq!(
        inspect_directory(&stat, euid),
        Err(DirectoryFault::WrongMode)
    );
    stat.st_mode = libc::S_IFDIR | 0o1700;
    assert_eq!(
        inspect_directory(&stat, euid),
        Err(DirectoryFault::WrongMode),
        "special bits make the mode non-exact"
    );

    stat.st_mode = libc::S_IFDIR | 0o700;
    stat.st_uid = euid.wrapping_add(1);
    assert_eq!(
        inspect_directory(&stat, euid),
        Err(DirectoryFault::WrongOwner),
        "a foreign owner is rejected without a privileged fixture"
    );
    stat.st_mode = libc::S_IFREG | 0o700;
    stat.st_uid = euid;
    assert_eq!(
        inspect_directory(&stat, euid),
        Err(DirectoryFault::NotDirectory)
    );
}

#[test]
fn existing_private_layout_reopens_without_touching_legacy_or_siblings() {
    let root = TempDir::new("reopen");
    let accounts = root.path().join("accounts");
    let account = accounts.join(ID_A);
    let runtime = account.join("local-runtime-v1");
    private_dir(&accounts);
    private_dir(&account);
    private_dir(&runtime);
    write_file(&runtime.join("kelp.db"), b"existing private state");

    let sibling = accounts.join(ID_B);
    private_dir(&sibling);
    write_file(&sibling.join("marker"), b"sibling sentinel");

    let legacy = root.path().join("owner-unlimited.db");
    write_file(&legacy, b"legacy sentinel");
    let legacy_meta = std::fs::metadata(&legacy).expect("legacy metadata");

    let base = base_file(root.path());
    let fd = open_account_runtime_dir(&base, ID_A).expect("reopen existing private layout");
    let owned = fd_stat(&fd);
    let on_disk = std::fs::metadata(&runtime).expect("runtime metadata");
    assert_eq!(owned.st_dev, on_disk.dev());
    assert_eq!(owned.st_ino, on_disk.ino());

    assert_eq!(
        read_file(&runtime.join("kelp.db")),
        b"existing private state"
    );
    assert_eq!(read_file(&sibling.join("marker")), b"sibling sentinel");
    assert_eq!(read_file(&legacy), b"legacy sentinel");
    let after = std::fs::metadata(&legacy).expect("legacy metadata after");
    assert_eq!(after.dev(), legacy_meta.dev());
    assert_eq!(after.ino(), legacy_meta.ino());
    assert_eq!(after.mode(), legacy_meta.mode());
    assert_eq!(path_mode(&root.path().join("accounts")), 0o700);

    let names: Vec<_> = std::fs::read_dir(&runtime)
        .expect("read runtime")
        .map(|entry| entry.expect("entry").file_name())
        .collect();
    assert_eq!(names, vec![OsStr::new("kelp.db")]);
}

#[test]
fn symlinks_are_refused_at_every_fixed_suffix_without_writing_through() {
    // accounts is a symlink.
    let root = TempDir::new("symlink-accounts");
    let outside = root.path().join("outside");
    private_dir(&outside);
    symlink(&outside, root.path().join("accounts")).expect("symlink accounts");
    let base = base_file(root.path());
    assert_eq!(
        refusal(open_account_runtime_dir(&base, ID_A)),
        AccountStorageError::NotDirectory
    );
    assert_eq!(
        std::fs::read_dir(&outside).expect("read outside").count(),
        0,
        "no account directory is created through the accounts symlink"
    );

    // The UUID component is a symlink.
    let root = TempDir::new("symlink-id");
    let outside = root.path().join("outside");
    private_dir(&outside);
    let accounts = root.path().join("accounts");
    private_dir(&accounts);
    symlink(&outside, accounts.join(ID_A)).expect("symlink account id");
    let base = base_file(root.path());
    assert_eq!(
        refusal(open_account_runtime_dir(&base, ID_A)),
        AccountStorageError::NotDirectory
    );
    assert_eq!(
        std::fs::read_dir(&outside).expect("read outside").count(),
        0,
        "no runtime directory is created through the account symlink"
    );

    // local-runtime-v1 is a symlink.
    let root = TempDir::new("symlink-runtime");
    let outside = root.path().join("outside");
    private_dir(&outside);
    let accounts = root.path().join("accounts");
    private_dir(&accounts);
    let account = accounts.join(ID_A);
    private_dir(&account);
    symlink(&outside, account.join("local-runtime-v1")).expect("symlink runtime");
    let base = base_file(root.path());
    assert_eq!(
        refusal(open_account_runtime_dir(&base, ID_A)),
        AccountStorageError::NotDirectory
    );
    assert_eq!(
        std::fs::read_dir(&outside).expect("read outside").count(),
        0,
        "no state is written through the runtime symlink"
    );
}

#[test]
fn existing_wrong_modes_and_types_are_rejected_without_repair() {
    // Existing accounts directory with the wrong mode.
    let root = TempDir::new("account-mode");
    let accounts = root.path().join("accounts");
    private_dir(&accounts);
    std::fs::set_permissions(&accounts, Permissions::from_mode(0o755))
        .expect("public accounts mode");
    let base = base_file(root.path());
    assert_eq!(
        refusal(open_account_runtime_dir(&base, ID_A)),
        AccountStorageError::WrongMode
    );
    assert_eq!(path_mode(&accounts), 0o755, "mode is not repaired");
    assert!(!accounts.join(ID_A).exists());

    // Existing accounts entry is a regular file.
    let root = TempDir::new("accounts-file");
    let accounts = root.path().join("accounts");
    write_file(&accounts, b"not a directory");
    let base = base_file(root.path());
    assert_eq!(
        refusal(open_account_runtime_dir(&base, ID_A)),
        AccountStorageError::NotDirectory
    );
    assert_eq!(read_file(&accounts), b"not a directory");

    // Existing UUID directory with the wrong mode.
    let root = TempDir::new("id-mode");
    let accounts = root.path().join("accounts");
    private_dir(&accounts);
    let account = accounts.join(ID_A);
    private_dir(&account);
    std::fs::set_permissions(&account, Permissions::from_mode(0o701))
        .expect("unexpected account mode");
    let base = base_file(root.path());
    assert_eq!(
        refusal(open_account_runtime_dir(&base, ID_A)),
        AccountStorageError::WrongMode
    );
    assert_eq!(path_mode(&account), 0o701, "mode is not repaired");
    assert!(!account.join("local-runtime-v1").exists());

    // Existing local-runtime-v1 entry is a regular file.
    let root = TempDir::new("runtime-file");
    let accounts = root.path().join("accounts");
    private_dir(&accounts);
    let account = accounts.join(ID_A);
    private_dir(&account);
    let runtime = account.join("local-runtime-v1");
    write_file(&runtime, b"not a directory");
    let base = base_file(root.path());
    assert_eq!(
        refusal(open_account_runtime_dir(&base, ID_A)),
        AccountStorageError::NotDirectory
    );
    assert_eq!(read_file(&runtime), b"not a directory");
}

#[test]
fn eexist_branch_inspects_existing_entry_instead_of_claiming_creation() {
    let euid = unsafe { libc::geteuid() };

    // A pre-existing private directory deterministically drives mkdirat to
    // EEXIST. This exercises the real helper branch; it does not claim to have
    // observed a concurrent creator.
    let root = TempDir::new("eexist-private");
    let base = base_file(root.path());
    let accounts = root.path().join("accounts");
    private_dir(&accounts);
    assert_eq!(
        create_directory(base.as_raw_fd(), ACCOUNTS_COMPONENT),
        Ok(false),
        "EEXIST is reported as an existing entry, not a creation"
    );
    let opened = match open_directory(base.as_raw_fd(), ACCOUNTS_COMPONENT) {
        Ok(opened) => opened,
        Err(_) => panic!("reopen pre-existing private entry"),
    };
    assert_eq!(
        verify_open_component(&opened, euid, false),
        Ok(()),
        "the existing private entry reopens as an existing directory"
    );

    // The same branch must not repair an existing narrower mode, and because
    // `created` is false the fault is `WrongMode`, never `CreatedWrongMode`.
    let root = TempDir::new("eexist-wrong-mode");
    let base = base_file(root.path());
    let accounts = root.path().join("accounts");
    private_dir(&accounts);
    std::fs::set_permissions(&accounts, Permissions::from_mode(0o755))
        .expect("public existing entry");
    assert_eq!(
        create_directory(base.as_raw_fd(), ACCOUNTS_COMPONENT),
        Ok(false)
    );
    let opened = match open_directory(base.as_raw_fd(), ACCOUNTS_COMPONENT) {
        Ok(opened) => opened,
        Err(_) => panic!("open pre-existing public entry"),
    };
    assert_eq!(
        verify_open_component(&opened, euid, false),
        Err(AccountStorageError::WrongMode),
        "an existing entry is inspected, not chmodded"
    );
    assert_eq!(path_mode(&accounts), 0o755, "existing mode is untouched");

    // EEXIST also covers a non-directory entry: reopening classifies it as a
    // non-directory rather than an open or create failure.
    let root = TempDir::new("eexist-file");
    let base = base_file(root.path());
    let accounts = root.path().join("accounts");
    write_file(&accounts, b"not a directory");
    assert_eq!(
        create_directory(base.as_raw_fd(), ACCOUNTS_COMPONENT),
        Ok(false)
    );
    assert!(
        matches!(
            open_directory(base.as_raw_fd(), ACCOUNTS_COMPONENT),
            Err(ChildOpen::NotDirectory)
        ),
        "an existing regular file is classified as not-a-directory"
    );
    assert_eq!(read_file(&accounts), b"not a directory");
}

#[test]
fn umask_masked_creation_is_rejected() {
    // The child process changes only its own umask. Rust tests run in one
    // process, so changing it here would race unrelated fixture creation.
    let executable = std::env::current_exe().expect("current test executable");
    let status = Command::new(executable)
        .args([
            "--exact",
            "account_storage::tests::umask_child_probe",
            "--ignored",
            "--test-threads=1",
        ])
        .status()
        .expect("spawn umask child probe");
    assert!(status.success(), "umask child probe failed");
}

#[test]
#[ignore = "spawned by umask_masked_creation_is_rejected in its own process"]
fn umask_child_probe() {
    let root = TempDir::new("umask");
    let base = base_file(root.path());
    let accounts = root.path().join("accounts");

    let previous = unsafe { libc::umask(0o200) };
    let result = open_account_runtime_dir(&base, ID_A);
    unsafe { libc::umask(previous) };

    assert_eq!(refusal(result), AccountStorageError::CreatedWrongMode);
    assert_eq!(
        path_mode(&accounts),
        0o500,
        "mkdirat applied 0700 and the caller's mask, without touching the global umask"
    );
    assert!(!accounts.join(ID_A).exists());

    // Restoring the umask does not repair the narrower component. A second
    // call observes the same rejected `accounts` inode and classifies it as a
    // pre-existing wrong mode; it neither chmods nor creates the account level.
    let before = std::fs::symlink_metadata(&accounts).expect("accounts metadata before retry");
    let retry = open_account_runtime_dir(&base, ID_A);
    assert_eq!(refusal(retry), AccountStorageError::WrongMode);
    let after = std::fs::symlink_metadata(&accounts).expect("accounts metadata after retry");
    assert_eq!(before.ino(), after.ino(), "same rejected component");
    assert_eq!(
        path_mode(&accounts),
        0o500,
        "a later call does not widen the existing mode"
    );
    assert!(
        !accounts.join(ID_A).exists(),
        "no account directory was created after restoring the umask"
    );
}
