//! Focused filesystem tests for the remembered Local setup marker.
//!
//! Every fixture is a private temporary directory. Tests never read the
//! process environment, never touch a real application config directory, and
//! never execute a runtime.

use super::*;

use std::collections::BTreeSet;
use std::ffi::CString;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{symlink, FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::Value;

const STATE_NAME: &str = "local-setup.json";
const LOCK_NAME: &str = "local-setup.lock";
const TEMP_NAME: &str = "local-setup.json.tmp";
const DIGEST_A: &str = "0000000000000000000000000000000000000000000000000000000000000000";
const DIGEST_B: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
const DIGEST_UPPER: &str = "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";

static TEMP_COUNTER: AtomicUsize = AtomicUsize::new(0);

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "kelp setup state {label} {}-{}-{}",
            std::process::id(),
            TEMP_COUNTER.fetch_add(1, Ordering::Relaxed),
            nanos
        ));
        fs::create_dir_all(&path).expect("create temp root");
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).expect("temp root mode");
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }

    fn config(&self) -> PathBuf {
        self.0.join("config")
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn private_dir(path: &Path) {
    fs::create_dir_all(path).expect("create directory");
    fs::set_permissions(path, fs::Permissions::from_mode(0o700)).expect("directory mode");
}

fn write_file(path: &Path, bytes: &[u8], mode: u32) {
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(mode)
        .open(path)
        .expect("create file");
    file.write_all(bytes).expect("write file");
    file.sync_all().expect("sync file");
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).expect("file mode");
}

fn write_state(dir: &Path, bytes: &[u8], mode: u32) {
    write_file(&dir.join(STATE_NAME), bytes, mode);
}

fn write_lock(dir: &Path, mode: u32) {
    write_file(&dir.join(LOCK_NAME), b"", mode);
}

fn read_state(dir: &Path) -> Vec<u8> {
    fs::read(dir.join(STATE_NAME)).expect("read state")
}

fn mode(path: &Path) -> u32 {
    fs::symlink_metadata(path)
        .expect("metadata")
        .permissions()
        .mode()
        & 0o7777
}

fn names(dir: &Path) -> BTreeSet<String> {
    fs::read_dir(dir)
        .expect("read directory")
        .map(|entry| {
            entry
                .expect("directory entry")
                .file_name()
                .into_string()
                .expect("utf-8 name")
        })
        .collect()
}

fn absent(path: &Path) -> bool {
    fs::symlink_metadata(path).is_err()
}

fn mkfifo(path: &Path) {
    let c_path = CString::new(path.as_os_str().as_bytes()).expect("path");
    let rc = unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) };
    assert_eq!(rc, 0, "mkfifo failed: {}", std::io::Error::last_os_error());
}

fn state_json(version: u32, backend: &str, schema: u32, digest: &str) -> String {
    format!(
        "{{\"version\":{version},\"backend\":\"{backend}\",\"state_schema\":{schema},\"manifest_sha256\":\"{digest}\"}}"
    )
}

fn valid_json(digest: &str) -> String {
    state_json(1, "local", 1, digest)
}

fn state_json_with_extra_field(digest: &str) -> Vec<u8> {
    format!(
        "{{\"version\":1,\"backend\":\"local\",\"state_schema\":1,\"manifest_sha256\":\"{digest}\",\"path\":\"/tmp/x\"}}"
    )
    .into_bytes()
}

fn open_store(dir: &Path) -> SetupStore {
    SetupStore::open(dir).expect("open setup store")
}

fn load_state_bytes(label: &str, bytes: &[u8]) -> Result<Option<SavedLocal>, SetupStateError> {
    let temp = TempDir::new(label);
    let dir = temp.config();
    private_dir(&dir);
    write_state(&dir, bytes, 0o600);
    let store = open_store(&dir);
    store.load()
}

#[test]
fn open_creates_private_directory_lock_and_missing_state_is_none() {
    let temp = TempDir::new("create");
    let dir = temp.config();
    assert!(!dir.exists());

    let store = open_store(&dir);

    let dir_meta = fs::metadata(&dir).expect("config metadata");
    assert!(dir_meta.is_dir());
    assert_eq!(dir_meta.permissions().mode() & 0o7777, 0o700);
    assert_eq!(dir_meta.uid(), unsafe { libc::geteuid() });

    let lock_path = dir.join(LOCK_NAME);
    let lock_meta = fs::metadata(&lock_path).expect("lock metadata");
    assert!(lock_meta.is_file());
    assert_eq!(lock_meta.permissions().mode() & 0o7777, 0o600);
    assert_eq!(lock_meta.uid(), unsafe { libc::geteuid() });

    assert_eq!(store.load().expect("load"), None);
    assert_eq!(names(&dir), BTreeSet::from([LOCK_NAME.to_string()]));
}

#[test]
fn open_rejects_relative_config_directory() {
    assert_eq!(
        SetupStore::open(Path::new("relative")).err(),
        Some(SetupStateError::ConfigDirRelative)
    );
}

#[test]
fn open_rejects_public_existing_directory_without_chmod() {
    let temp = TempDir::new("public dir");
    let dir = temp.config();
    private_dir(&dir);
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).expect("public mode");

    assert_eq!(
        SetupStore::open(&dir).err(),
        Some(SetupStateError::ConfigDirMode)
    );
    assert_eq!(mode(&dir), 0o755);
}

#[test]
fn open_rejects_symlink_leaf() {
    let temp = TempDir::new("symlink dir");
    let real = temp.path().join("real");
    private_dir(&real);
    let link = temp.config();
    symlink(&real, &link).expect("symlink");

    assert_eq!(
        SetupStore::open(&link).err(),
        Some(SetupStateError::ConfigDirSymlink)
    );
    assert!(fs::symlink_metadata(&link)
        .expect("link metadata")
        .file_type()
        .is_symlink());
}

#[test]
fn open_rejects_symlink_leaf_even_with_a_trailing_separator() {
    let temp = TempDir::new("symlink dir slash");
    let real = temp.path().join("real");
    private_dir(&real);
    let link = temp.config();
    symlink(&real, &link).expect("symlink");
    let mut link_with_slash = link.into_os_string();
    link_with_slash.push("/");
    let link_with_slash = PathBuf::from(link_with_slash);

    assert_eq!(
        SetupStore::open(&link_with_slash).err(),
        Some(SetupStateError::ConfigDirSymlink)
    );
}

#[test]
fn open_reuses_an_existing_private_leaf_when_its_parent_is_read_only() {
    let temp = TempDir::new("read only parent");
    let dir = temp.config();
    private_dir(&dir);
    fs::set_permissions(temp.path(), fs::Permissions::from_mode(0o555)).expect("read-only parent");

    let result = SetupStore::open(&dir);

    fs::set_permissions(temp.path(), fs::Permissions::from_mode(0o700)).expect("restore parent");
    let store = result.expect("open existing leaf");
    assert_eq!(mode(&dir.join(LOCK_NAME)), 0o600);
    assert_eq!(store.load().expect("load"), None);
}

#[test]
fn open_rejects_non_directory_leaf() {
    let temp = TempDir::new("file dir");
    let dir = temp.config();
    write_file(&dir, b"not a directory", 0o600);

    assert_eq!(
        SetupStore::open(&dir).err(),
        Some(SetupStateError::ConfigDirNotDirectory)
    );
}

#[test]
fn open_creates_missing_ancestors_with_private_modes() {
    let temp = TempDir::new("missing grandparents");
    let dir = temp.path().join("one").join("two").join("config");

    let store = open_store(&dir);

    assert_eq!(store.load().expect("load"), None);
    for path in [
        temp.path().join("one"),
        temp.path().join("one").join("two"),
        dir.clone(),
    ] {
        let metadata = fs::metadata(&path).expect("ancestor metadata");
        assert!(metadata.is_dir());
        assert_eq!(metadata.permissions().mode() & 0o7777, 0o700);
        assert_eq!(metadata.uid(), unsafe { libc::geteuid() });
    }
    assert_eq!(mode(&dir.join(LOCK_NAME)), 0o600);
}

#[test]
fn open_leaves_existing_ancestor_modes_untouched() {
    let temp = TempDir::new("existing ancestor");
    let existing = temp.path().join("existing");
    private_dir(&existing);
    fs::set_permissions(&existing, fs::Permissions::from_mode(0o755)).expect("existing mode");
    write_file(&existing.join("sentinel"), b"keep", 0o600);
    let dir = existing.join("new").join("config");

    let store = open_store(&dir);

    assert_eq!(store.load().expect("load"), None);
    assert_eq!(mode(&existing), 0o755);
    assert_eq!(
        fs::read(existing.join("sentinel")).expect("sentinel"),
        b"keep"
    );
    assert_eq!(mode(&existing.join("new")), 0o700);
    assert_eq!(mode(&dir), 0o700);
}

#[test]
fn open_follows_existing_ancestor_symlinks() {
    let temp = TempDir::new("ancestor symlink");
    let real = temp.path().join("real");
    private_dir(&real);
    let link = temp.path().join("link");
    symlink(&real, &link).expect("ancestor symlink");
    let dir = link.join("missing").join("config");

    let store = open_store(&dir);

    assert_eq!(store.load().expect("load"), None);
    assert_eq!(mode(&real.join("missing")), 0o700);
    assert_eq!(mode(&real.join("missing").join("config")), 0o700);
    assert!(fs::symlink_metadata(&link)
        .expect("link metadata")
        .file_type()
        .is_symlink());
}

#[test]
fn open_rejects_parent_directory_components() {
    let temp = TempDir::new("parent component");
    private_dir(&temp.path().join("a"));
    let dir = temp.path().join("a").join("..").join("config");

    assert_eq!(
        SetupStore::open(&dir).err(),
        Some(SetupStateError::ConfigDirStat)
    );
    assert!(absent(&temp.path().join("config")));
}

#[test]
fn second_open_is_busy_until_the_first_store_drops() {
    let temp = TempDir::new("busy");
    let dir = temp.config();

    let store = open_store(&dir);
    assert_eq!(SetupStore::open(&dir).err(), Some(SetupStateError::Busy));
    drop(store);

    let store = open_store(&dir);
    assert_eq!(store.load().expect("load"), None);
}

#[test]
fn dropping_store_releases_lock_even_with_an_open_descriptor_alias() {
    let temp = TempDir::new("lock alias");
    let dir = temp.config();

    let store = open_store(&dir);
    let alias = store._lock.try_clone().expect("clone lock descriptor");
    assert_eq!(SetupStore::open(&dir).err(), Some(SetupStateError::Busy));
    drop(store);

    let next_store = SetupStore::open(&dir).expect("owner drop must release the lock");
    drop(alias);
    assert_eq!(SetupStore::open(&dir).err(), Some(SetupStateError::Busy));
    drop(next_store);
}

#[test]
fn lock_file_symlink_is_rejected() {
    let temp = TempDir::new("lock symlink");
    let dir = temp.config();
    private_dir(&dir);
    let target = temp.path().join("lock-target");
    write_file(&target, b"", 0o600);
    symlink(&target, dir.join(LOCK_NAME)).expect("lock symlink");

    assert_eq!(
        SetupStore::open(&dir).err(),
        Some(SetupStateError::LockSymlink)
    );
    assert!(fs::symlink_metadata(dir.join(LOCK_NAME))
        .expect("lock metadata")
        .file_type()
        .is_symlink());
}

#[test]
fn lock_file_wrong_mode_is_rejected_without_chmod() {
    let temp = TempDir::new("lock mode");
    let dir = temp.config();
    private_dir(&dir);
    write_lock(&dir, 0o644);

    assert_eq!(
        SetupStore::open(&dir).err(),
        Some(SetupStateError::LockMode)
    );
    assert_eq!(mode(&dir.join(LOCK_NAME)), 0o644);
}

#[test]
fn lock_file_special_type_is_rejected() {
    let temp = TempDir::new("lock fifo");
    let dir = temp.config();
    private_dir(&dir);
    mkfifo(&dir.join(LOCK_NAME));

    assert_eq!(
        SetupStore::open(&dir).err(),
        Some(SetupStateError::LockNotRegular)
    );
    assert!(fs::symlink_metadata(dir.join(LOCK_NAME))
        .expect("lock metadata")
        .file_type()
        .is_fifo());
}

#[test]
fn normal_roundtrip_persists_only_the_versioned_marker() {
    let temp = TempDir::new("roundtrip");
    let dir = temp.config();
    let store = open_store(&dir);
    assert_eq!(store.load().expect("load"), None);

    store.remember_local(DIGEST_A).expect("remember");
    let expected = Some(SavedLocal {
        manifest_sha256: DIGEST_A.to_string(),
    });
    assert_eq!(store.load().expect("load"), expected);

    let state_path = dir.join(STATE_NAME);
    let state = read_state(&dir);
    let value: Value = serde_json::from_slice(&state).expect("state json");
    let object = value.as_object().expect("state object");
    assert_eq!(object.len(), 4);
    let keys: BTreeSet<&str> = object.keys().map(String::as_str).collect();
    assert_eq!(
        keys,
        BTreeSet::from(["backend", "manifest_sha256", "state_schema", "version"])
    );
    assert_eq!(object["version"].as_u64(), Some(1));
    assert_eq!(object["backend"].as_str(), Some("local"));
    assert_eq!(object["state_schema"].as_u64(), Some(1));
    assert_eq!(object["manifest_sha256"].as_str(), Some(DIGEST_A));

    let state_meta = fs::metadata(&state_path).expect("state metadata");
    assert!(state_meta.is_file());
    assert_eq!(state_meta.permissions().mode() & 0o7777, 0o600);
    assert_eq!(state_meta.uid(), unsafe { libc::geteuid() });
    assert_eq!(
        names(&dir),
        BTreeSet::from([LOCK_NAME.to_string(), STATE_NAME.to_string()])
    );

    drop(store);
    let store = open_store(&dir);
    assert_eq!(store.load().expect("load"), expected);
}

#[test]
fn remember_replaces_state_through_rename() {
    let temp = TempDir::new("rename");
    let dir = temp.config();
    let store = open_store(&dir);

    store.remember_local(DIGEST_A).expect("remember A");
    let first = fs::metadata(dir.join(STATE_NAME))
        .expect("first metadata")
        .ino();
    store.remember_local(DIGEST_B).expect("remember B");
    let second = fs::metadata(dir.join(STATE_NAME))
        .expect("second metadata")
        .ino();

    assert_ne!(
        first, second,
        "state must be replaced, not rewritten in place"
    );
    assert_eq!(
        store.load().expect("load"),
        Some(SavedLocal {
            manifest_sha256: DIGEST_B.to_string()
        })
    );
    assert!(absent(&dir.join(TEMP_NAME)));
}

#[test]
fn concurrent_remember_local_calls_are_serialized() {
    use std::sync::{Arc, Barrier};
    use std::thread;

    let temp = TempDir::new("concurrent");
    let dir = temp.config();
    let store = Arc::new(open_store(&dir));
    let barrier = Arc::new(Barrier::new(8));
    let mut handles = Vec::new();

    for index in 0..8 {
        let store = Arc::clone(&store);
        let barrier = Arc::clone(&barrier);
        handles.push(thread::spawn(move || {
            barrier.wait();
            for _ in 0..20 {
                let digest = if index % 2 == 0 { DIGEST_A } else { DIGEST_B };
                store.remember_local(digest).expect("concurrent remember");
                let loaded = store.load().expect("concurrent load");
                assert!(loaded.is_some(), "marker must be readable during writes");
            }
        }));
    }

    for handle in handles {
        handle.join().expect("thread");
    }

    let loaded = store.load().expect("final load").expect("final marker");
    assert!(
        loaded.manifest_sha256.as_str() == DIGEST_A || loaded.manifest_sha256.as_str() == DIGEST_B,
        "unexpected final digest"
    );
    assert!(absent(&dir.join(TEMP_NAME)));
}

#[test]
fn interrupted_temp_file_is_ignored_then_cleaned_by_the_next_write() {
    let temp = TempDir::new("interrupted");
    let dir = temp.config();
    let store = open_store(&dir);
    store.remember_local(DIGEST_A).expect("remember A");

    write_file(&dir.join(TEMP_NAME), b"partial write", 0o600);
    assert_eq!(
        store.load().expect("load"),
        Some(SavedLocal {
            manifest_sha256: DIGEST_A.to_string()
        })
    );

    store.remember_local(DIGEST_B).expect("remember B");
    assert_eq!(
        store.load().expect("load"),
        Some(SavedLocal {
            manifest_sha256: DIGEST_B.to_string()
        })
    );
    assert!(absent(&dir.join(TEMP_NAME)));
}

#[test]
fn interrupted_temp_file_alone_is_not_a_saved_marker() {
    let temp = TempDir::new("temp only");
    let dir = temp.config();
    private_dir(&dir);
    write_file(&dir.join(TEMP_NAME), b"partial write", 0o600);

    let store = open_store(&dir);
    assert_eq!(store.load().expect("load"), None);
    store.remember_local(DIGEST_A).expect("remember");
    assert!(absent(&dir.join(TEMP_NAME)));
}

#[test]
fn stale_temp_symlink_is_unlinked_without_following_it() {
    let temp = TempDir::new("temp symlink");
    let dir = temp.config();
    let store = open_store(&dir);
    let target = temp.path().join("temp-target");
    write_file(&target, b"do not touch", 0o600);
    symlink(&target, dir.join(TEMP_NAME)).expect("temp symlink");

    store.remember_local(DIGEST_A).expect("remember");

    assert!(absent(&dir.join(TEMP_NAME)));
    assert_eq!(fs::read(&target).expect("target"), b"do not touch");
}

#[test]
fn stale_temp_directory_is_refused_and_state_is_not_written() {
    let temp = TempDir::new("temp dir");
    let dir = temp.config();
    let store = open_store(&dir);
    fs::create_dir(dir.join(TEMP_NAME)).expect("temp directory");

    assert_eq!(
        store.remember_local(DIGEST_A),
        Err(SetupStateError::WriteTemp)
    );
    assert!(absent(&dir.join(STATE_NAME)));
    assert!(dir.join(TEMP_NAME).is_dir());
}

fn assert_remember_refuses<S, C>(label: &str, setup: S, expected: SetupStateError, check: C)
where
    S: FnOnce(&Path, &Path),
    C: FnOnce(&Path, &Path),
{
    let temp = TempDir::new(label);
    let dir = temp.config();
    private_dir(&dir);
    setup(&dir, temp.path());

    let store = open_store(&dir);
    assert_eq!(
        store.remember_local(DIGEST_B),
        Err(expected),
        "remember must refuse {label}"
    );
    check(&dir, temp.path());
    assert!(
        absent(&dir.join(TEMP_NAME)),
        "refused remember must not leave a temp file"
    );
}

#[test]
fn remember_refuses_corrupt_existing_state() {
    assert_remember_refuses(
        "corrupt",
        |dir, _| write_state(dir, b"{", 0o600),
        SetupStateError::StateCorrupt,
        |dir, _| assert_eq!(read_state(dir).as_slice(), b"{"),
    );
}

#[test]
fn remember_refuses_unsupported_existing_state() {
    assert_remember_refuses(
        "unsupported",
        |dir, _| write_state(dir, state_json(2, "local", 1, DIGEST_A).as_bytes(), 0o600),
        SetupStateError::StateUnsupported,
        |dir, _| {
            assert_eq!(
                read_state(dir).as_slice(),
                state_json(2, "local", 1, DIGEST_A).as_bytes()
            )
        },
    );
}

#[test]
fn remember_refuses_symlink_existing_state() {
    assert_remember_refuses(
        "state symlink",
        |dir, root| {
            let target = root.join("state-target");
            write_file(&target, valid_json(DIGEST_A).as_bytes(), 0o600);
            symlink(&target, dir.join(STATE_NAME)).expect("state symlink");
        },
        SetupStateError::StateSymlink,
        |dir, root| {
            assert_eq!(
                fs::read_link(dir.join(STATE_NAME)).expect("read link"),
                root.join("state-target")
            );
        },
    );
}

#[test]
fn remember_refuses_public_existing_state() {
    assert_remember_refuses(
        "state mode",
        |dir, _| write_state(dir, valid_json(DIGEST_A).as_bytes(), 0o644),
        SetupStateError::StateMode,
        |dir, _| {
            assert_eq!(mode(&dir.join(STATE_NAME)), 0o644);
            assert_eq!(read_state(dir).as_slice(), valid_json(DIGEST_A).as_bytes());
        },
    );
}

#[test]
fn remember_refuses_directory_at_the_state_path() {
    assert_remember_refuses(
        "state directory",
        |dir, _| fs::create_dir(dir.join(STATE_NAME)).expect("state directory"),
        SetupStateError::StateNotRegular,
        |dir, _| assert!(dir.join(STATE_NAME).is_dir()),
    );
}

#[test]
fn remember_refuses_fifo_at_the_state_path() {
    assert_remember_refuses(
        "state fifo",
        |dir, _| mkfifo(&dir.join(STATE_NAME)),
        SetupStateError::StateNotRegular,
        |dir, _| {
            assert!(fs::symlink_metadata(dir.join(STATE_NAME))
                .expect("state metadata")
                .file_type()
                .is_fifo())
        },
    );
}

#[test]
fn unreadable_existing_state_is_an_error_and_remember_refuses() {
    let temp = TempDir::new("unreadable");
    let dir = temp.config();
    private_dir(&dir);
    write_state(&dir, valid_json(DIGEST_A).as_bytes(), 0o600);
    fs::set_permissions(dir.join(STATE_NAME), fs::Permissions::from_mode(0o000))
        .expect("unreadable mode");

    let store = open_store(&dir);
    let load_error = store.load().expect_err("load error");
    assert!(
        matches!(
            load_error,
            SetupStateError::StateUnreadable | SetupStateError::StateMode
        ),
        "unexpected load error: {load_error:?}"
    );
    let remember_error = store.remember_local(DIGEST_B).expect_err("remember error");
    assert!(
        matches!(
            remember_error,
            SetupStateError::StateUnreadable | SetupStateError::StateMode
        ),
        "unexpected remember error: {remember_error:?}"
    );

    fs::set_permissions(dir.join(STATE_NAME), fs::Permissions::from_mode(0o600))
        .expect("restore mode");
    assert_eq!(read_state(&dir).as_slice(), valid_json(DIGEST_A).as_bytes());
}

#[test]
fn remember_rejects_malformed_manifest_digest_without_touching_state() {
    let temp = TempDir::new("bad digest");
    let dir = temp.config();
    let store = open_store(&dir);
    store.remember_local(DIGEST_A).expect("remember A");

    let non_hex = "g".repeat(64);
    for digest in ["", "abc", DIGEST_UPPER, non_hex.as_str()] {
        assert_eq!(
            store.remember_local(digest),
            Err(SetupStateError::InvalidManifestSha256),
            "digest {digest:?}"
        );
    }
    assert_eq!(
        store.load().expect("load"),
        Some(SavedLocal {
            manifest_sha256: DIGEST_A.to_string()
        })
    );
    assert!(absent(&dir.join(TEMP_NAME)));
}

#[test]
fn strict_decode_rejects_corrupt_and_unsupported_state() {
    let non_hex = "g".repeat(64);
    let mut trailing = valid_json(DIGEST_A).into_bytes();
    trailing.push(b'x');

    let cases: Vec<(&str, Vec<u8>, SetupStateError)> = vec![
        ("empty", Vec::new(), SetupStateError::StateCorrupt),
        ("not json", b"not json".to_vec(), SetupStateError::StateCorrupt),
        ("array", b"[]".to_vec(), SetupStateError::StateCorrupt),
        ("null", b"null".to_vec(), SetupStateError::StateCorrupt),
        (
            "string",
            b"\"local\"".to_vec(),
            SetupStateError::StateCorrupt,
        ),
        (
            "truncated",
            b"{\"version\":1".to_vec(),
            SetupStateError::StateCorrupt,
        ),
        ("trailing", trailing, SetupStateError::StateCorrupt),
        (
            "unknown field",
            state_json_with_extra_field(DIGEST_A),
            SetupStateError::StateCorrupt,
        ),
        (
            "duplicate version",
            format!(
                "{{\"version\":1,\"version\":1,\"backend\":\"local\",\"state_schema\":1,\"manifest_sha256\":\"{DIGEST_A}\"}}"
            )
            .into_bytes(),
            SetupStateError::StateCorrupt,
        ),
        (
            "missing digest",
            b"{\"version\":1,\"backend\":\"local\",\"state_schema\":1}".to_vec(),
            SetupStateError::StateCorrupt,
        ),
        (
            "version type",
            format!(
                "{{\"version\":\"1\",\"backend\":\"local\",\"state_schema\":1,\"manifest_sha256\":\"{DIGEST_A}\"}}"
            )
            .into_bytes(),
            SetupStateError::StateCorrupt,
        ),
        (
            "version 2",
            state_json(2, "local", 1, DIGEST_A).into_bytes(),
            SetupStateError::StateUnsupported,
        ),
        (
            "schema 2",
            state_json(1, "local", 2, DIGEST_A).into_bytes(),
            SetupStateError::StateUnsupported,
        ),
        (
            "backend hosted",
            state_json(1, "hosted", 1, DIGEST_A).into_bytes(),
            SetupStateError::StateUnsupported,
        ),
        (
            "uppercase digest",
            state_json(1, "local", 1, DIGEST_UPPER).into_bytes(),
            SetupStateError::StateCorrupt,
        ),
        (
            "short digest",
            state_json(1, "local", 1, "abc").into_bytes(),
            SetupStateError::StateCorrupt,
        ),
        (
            "non-hex digest",
            state_json(1, "local", 1, non_hex.as_str()).into_bytes(),
            SetupStateError::StateCorrupt,
        ),
    ];

    for (label, bytes, expected) in cases {
        assert_eq!(
            load_state_bytes(label, &bytes),
            Err(expected),
            "case {label}"
        );
    }
}

#[test]
fn strict_decode_accepts_whitespace_and_reordered_fields() {
    let bytes = format!(
        " \n{{ \"manifest_sha256\" : \"{DIGEST_B}\", \"state_schema\": 1, \"backend\": \"local\", \"version\": 1 }}\n"
    );
    assert_eq!(
        load_state_bytes("reordered", bytes.as_bytes()),
        Ok(Some(SavedLocal {
            manifest_sha256: DIGEST_B.to_string()
        }))
    );
}

#[test]
fn oversized_state_is_rejected_before_decoding() {
    let temp = TempDir::new("oversized");
    let dir = temp.config();
    private_dir(&dir);
    write_state(&dir, &vec![b' '; 4097], 0o600);

    let store = open_store(&dir);
    assert_eq!(store.load(), Err(SetupStateError::StateTooLarge));
}

#[test]
fn state_file_mode_must_be_exactly_0600() {
    let temp = TempDir::new("state mode load");
    let dir = temp.config();
    private_dir(&dir);
    write_state(&dir, valid_json(DIGEST_A).as_bytes(), 0o640);

    let store = open_store(&dir);
    assert_eq!(store.load(), Err(SetupStateError::StateMode));
}

#[test]
fn error_display_does_not_include_the_config_path() {
    let temp = TempDir::new("display");
    let dir = temp.config();
    private_dir(&dir);
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).expect("public mode");
    let err = SetupStore::open(&dir).err().expect("error");
    let text = err.to_string();
    assert!(!text.contains(dir.to_string_lossy().as_ref()));
    assert!(!text.contains('/'));
}
