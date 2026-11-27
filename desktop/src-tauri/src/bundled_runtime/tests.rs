//! Focused filesystem tests for bundled runtime verification.
//!
//! Every fixture is a private temporary directory. Tests never read the
//! process environment, never touch an installed package, and never execute
//! the interpreter.

use super::*;

use std::ffi::CString;
use std::fs::Permissions;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};
use sha2::{Digest, Sha256};

const PYTHON_BYTES: &[u8] = b"#!/bin/sh\nexit 0\n";
const OS_PY_BYTES: &[u8] = b"# os module fixture\n";
const EXTRA_BYTES: &[u8] = b"# extra module fixture\n";
const ALLOWED_NAME_BYTES: &[u8] = b"# allowed characters fixture\n";

static TEMP_COUNTER: AtomicUsize = AtomicUsize::new(0);

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "kelp bundled runtime {label} {}-{}-{}",
            std::process::id(),
            TEMP_COUNTER.fetch_add(1, Ordering::Relaxed),
            nanos
        ));
        directory(&path, 0o700);
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn directory(path: &Path, mode: u32) {
    std::fs::create_dir_all(path).expect("create directory");
    std::fs::set_permissions(path, Permissions::from_mode(mode)).expect("directory mode");
}

fn file_mode(path: &Path, mode: u32) {
    std::fs::set_permissions(path, Permissions::from_mode(mode)).expect("file mode");
}

fn path_mode(path: &Path) -> u32 {
    std::fs::symlink_metadata(path)
        .expect("metadata")
        .permissions()
        .mode()
        & 0o7777
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut text = String::with_capacity(64);
    for byte in digest {
        use std::fmt::Write as _;
        write!(text, "{byte:02x}").expect("format digest");
    }
    text
}

#[derive(Clone)]
struct FileSpec {
    path: String,
    bytes: Vec<u8>,
    mode: u32,
}

impl FileSpec {
    fn new(path: impl Into<String>, bytes: impl Into<Vec<u8>>, mode: u32) -> Self {
        Self {
            path: path.into(),
            bytes: bytes.into(),
            mode,
        }
    }
}

fn default_specs() -> Vec<FileSpec> {
    vec![
        FileSpec::new("bin/python3.12", PYTHON_BYTES, 0o755),
        FileSpec::new("lib/python3.12/os.py", OS_PY_BYTES, 0o644),
        FileSpec::new("lib/python3.12/extra.py", EXTRA_BYTES, 0o644),
        FileSpec::new("lib/python3.12/a_b-c+d.txt", ALLOWED_NAME_BYTES, 0o644),
    ]
}

fn runtime_root(resource: &Path) -> PathBuf {
    resource.join("brain").join("linux-x86_64")
}

fn runtime_path(resource: &Path, relative: &str) -> PathBuf {
    runtime_root(resource).join(relative)
}

fn set_tree_dir_modes(root: &Path) {
    fn visit(path: &Path) {
        directory(path, 0o755);
        for entry in std::fs::read_dir(path).expect("read directory") {
            let child = entry.expect("entry").path();
            if std::fs::symlink_metadata(&child)
                .expect("child metadata")
                .is_dir()
            {
                visit(&child);
            }
        }
    }
    visit(root);
}

fn make_tree(resource: &Path, specs: &[FileSpec]) {
    let root = runtime_root(resource);
    std::fs::create_dir_all(&root).expect("runtime root");
    for spec in specs {
        let path = runtime_path(resource, &spec.path);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("parent directory");
        }
        std::fs::write(&path, &spec.bytes).expect("write fixture file");
        file_mode(&path, spec.mode);
    }
    set_tree_dir_modes(&root);
}

fn prepare_runtime(resource: &Path) {
    let root = runtime_root(resource);
    std::fs::create_dir_all(&root).expect("runtime root");
    set_tree_dir_modes(&root);
}

fn record_value(path: &str, bytes: &[u8], mode: u32) -> Value {
    json!({
        "path": path,
        "size": bytes.len() as u64,
        "mode": mode,
        "sha256": sha256_hex(bytes),
    })
}

fn manifest_from_records(files: Vec<Value>) -> Vec<u8> {
    serde_json::to_vec(&json!({
        "version": 1,
        "target": "linux-x86_64",
        "files": files,
    }))
    .expect("serialize manifest")
}

fn manifest_with_envelope(version: Value, target: Value, files: Value) -> Vec<u8> {
    serde_json::to_vec(&json!({
        "version": version,
        "target": target,
        "files": files,
    }))
    .expect("serialize manifest")
}

fn sorted(mut specs: Vec<FileSpec>) -> Vec<FileSpec> {
    specs.sort_by(|left, right| left.path.as_bytes().cmp(right.path.as_bytes()));
    specs
}

fn manifest_bytes(specs: &[FileSpec]) -> Vec<u8> {
    let records = sorted(specs.to_vec())
        .iter()
        .map(|spec| record_value(&spec.path, &spec.bytes, spec.mode))
        .collect();
    manifest_from_records(records)
}

fn write_manifest(resource: &Path, bytes: &[u8]) -> String {
    let path = runtime_root(resource).join(MANIFEST_NAME);
    std::fs::write(&path, bytes).expect("write manifest");
    file_mode(&path, 0o644);
    sha256_hex(bytes)
}

fn default_records() -> Vec<Value> {
    sorted(default_specs())
        .iter()
        .map(|spec| record_value(&spec.path, &spec.bytes, spec.mode))
        .collect()
}

fn sort_records(records: &mut [Value]) {
    records.sort_by(|left, right| {
        left["path"]
            .as_str()
            .expect("path")
            .as_bytes()
            .cmp(right["path"].as_str().expect("path").as_bytes())
    });
}

fn record_mut<'a>(records: &'a mut [Value], path: &str) -> &'a mut Value {
    records
        .iter_mut()
        .find(|record| record["path"] == path)
        .expect("matching record")
}

struct Fixture {
    temp: TempDir,
    pin: String,
}

impl Fixture {
    fn new(label: &str) -> Self {
        Self::with_specs(label, &default_specs())
    }

    fn with_specs(label: &str, specs: &[FileSpec]) -> Self {
        let temp = TempDir::new(label);
        make_tree(temp.path(), specs);
        let pin = write_manifest(temp.path(), &manifest_bytes(specs));
        Self { temp, pin }
    }

    fn root(&self) -> &Path {
        self.temp.path()
    }
}

#[test]
fn relative_resource_directory_is_refused() {
    assert_eq!(
        verify_resource_dir(Path::new("relative/resource"), &"0".repeat(64))
            .expect_err("relative resource directory"),
        VerifyError::ResourceDirRelative
    );
}

#[test]
fn good_relocated_space_path_returns_interpreter() {
    let fixture = Fixture::new("good relocated path");
    assert!(
        fixture.root().to_string_lossy().contains(' '),
        "fixture path must exercise a space"
    );

    let interpreter =
        verify_resource_dir(fixture.root(), &fixture.pin).expect("valid bundled runtime");

    assert_eq!(interpreter, runtime_path(fixture.root(), INTERPRETER_PATH));
    assert!(interpreter.is_absolute());
    assert_eq!(path_mode(&interpreter), 0o755);
}

#[test]
fn pin_mismatch_from_sibling_manifest_is_refused_before_parsing() {
    let first = Fixture::new("pin sibling first");

    let mut sibling_specs = default_specs();
    sibling_specs
        .iter_mut()
        .find(|spec| spec.path == "lib/python3.12/extra.py")
        .expect("extra spec")
        .bytes = b"# sibling manifest\n".to_vec();
    let sibling = Fixture::with_specs("pin sibling second", &sibling_specs);
    assert_ne!(first.pin, sibling.pin);

    let error = verify_resource_dir(first.root(), &sibling.pin).expect_err("pin mismatch");
    assert_eq!(error, VerifyError::ManifestSha256Mismatch);

    let text = error.to_string();
    assert!(!text.contains(first.root().to_str().expect("utf8 root")));
    assert!(!text.contains(&sibling.pin));

    // The pin is checked before JSON parsing: a malformed manifest with the
    // sibling's pin still reports the digest mismatch, not a parse error.
    write_manifest(first.root(), b"not json");
    assert_eq!(
        verify_resource_dir(first.root(), &sibling.pin).expect_err("pin mismatch"),
        VerifyError::ManifestSha256Mismatch
    );
}

#[test]
fn malformed_manifest_pins_are_refused() {
    let fixture = Fixture::new("pin shape");
    let cases = [
        String::new(),
        fixture.pin[..63].to_string(),
        format!("{}0", fixture.pin),
        fixture.pin.to_ascii_uppercase(),
        "g".repeat(64),
    ];

    for pin in cases {
        assert_eq!(
            verify_resource_dir(fixture.root(), &pin).expect_err("malformed pin"),
            VerifyError::ManifestSha256PinMalformed,
            "pin {pin:?}"
        );
    }
}

#[test]
fn malformed_manifest_documents_are_refused() {
    let fixture = Fixture::new("malformed documents");
    let cases = vec![
        b"{not json".to_vec(),
        br#"{"version":1,"target":"linux-x86_64","files":[],"extra":true}"#.to_vec(),
        br#"{"version":1,"target":"linux-x86_64","version":1,"files":[]}"#.to_vec(),
        br#"{"version":1,"target":"linux-x86_64","files":[{"path":"bin/python3.12","size":0,"mode":"0755","sha256":"0000000000000000000000000000000000000000000000000000000000000000"}]}"#.to_vec(),
        br#"{"version":1,"target":"linux-x86_64","files":[{"path":"bin/python3.12","path":"bin/python3.12","size":0,"mode":493,"sha256":"0000000000000000000000000000000000000000000000000000000000000000"}]}"#.to_vec(),
        br#"{"version":1,"target":"linux-x86_64","files":[{"path":"bin/python3.12","size":0,"mode":493,"sha256":"0000000000000000000000000000000000000000000000000000000000000000","extra":true}]}"#.to_vec(),
    ];

    for bytes in cases {
        let pin = write_manifest(fixture.root(), &bytes);
        assert_eq!(
            verify_resource_dir(fixture.root(), &pin).expect_err("malformed manifest"),
            VerifyError::ManifestJson,
            "manifest {:?}",
            String::from_utf8_lossy(&bytes)
        );
    }
}

#[test]
fn manifest_top_level_array_is_refused() {
    let fixture = Fixture::new("manifest top-level array");
    let bytes = serde_json::to_vec(&json!(
        [1, "linux-x86_64", Value::Array(default_records()),]
    ))
    .expect("serialize array manifest");
    let pin = write_manifest(fixture.root(), &bytes);

    assert_eq!(
        verify_resource_dir(fixture.root(), &pin).expect_err("top-level array"),
        VerifyError::ManifestJson
    );
}

#[test]
fn manifest_file_record_array_is_refused() {
    let fixture = Fixture::new("file record array");
    let mut records = default_records();
    let index = records
        .iter()
        .position(|record| record["path"] == INTERPRETER_PATH)
        .expect("interpreter record");
    let record = &records[index];
    records[index] = json!([
        record["path"].clone(),
        record["size"].clone(),
        record["mode"].clone(),
        record["sha256"].clone(),
    ]);
    let bytes = manifest_from_records(records);
    let pin = write_manifest(fixture.root(), &bytes);

    assert_eq!(
        verify_resource_dir(fixture.root(), &pin).expect_err("record array"),
        VerifyError::ManifestJson
    );
}

#[test]
fn manifest_version_and_target_are_pinned() {
    let fixture = Fixture::new("version target");
    let records = Value::Array(default_records());

    let wrong_version = manifest_with_envelope(json!(2), json!("linux-x86_64"), records.clone());
    let pin = write_manifest(fixture.root(), &wrong_version);
    assert_eq!(
        verify_resource_dir(fixture.root(), &pin).expect_err("version"),
        VerifyError::ManifestVersion
    );

    let wrong_target = manifest_with_envelope(json!(1), json!("linux-aarch64"), records);
    let pin = write_manifest(fixture.root(), &wrong_target);
    assert_eq!(
        verify_resource_dir(fixture.root(), &pin).expect_err("target"),
        VerifyError::ManifestTarget
    );
}

#[test]
fn oversized_manifest_is_refused_before_reading() {
    let fixture = Fixture::new("oversized manifest");
    let bytes = vec![b' '; MAX_MANIFEST_BYTES as usize + 1];
    write_manifest(fixture.root(), &bytes);

    assert_eq!(
        verify_resource_dir(fixture.root(), &"a".repeat(64)).expect_err("oversized manifest"),
        VerifyError::ManifestTooLarge
    );
}

#[test]
fn unsafe_manifest_paths_are_refused() {
    let temp = TempDir::new("unsafe manifest paths");
    prepare_runtime(temp.path());

    let deep = (0..=MAX_PATH_DEPTH)
        .map(|index| format!("d{index}"))
        .collect::<Vec<_>>()
        .join("/");
    let cases = [
        String::new(),
        "/absolute".to_string(),
        "a//b".to_string(),
        "a/".to_string(),
        "a/./b".to_string(),
        "a/../b".to_string(),
        ".".to_string(),
        "..".to_string(),
        "a\\b".to_string(),
        "a b".to_string(),
        "a:b".to_string(),
        "é".to_string(),
        "a".repeat(MAX_PATH_BYTES + 1),
        deep,
        MANIFEST_NAME.to_string(),
    ];

    for bad_path in cases {
        let mut records = vec![
            record_value(INTERPRETER_PATH, PYTHON_BYTES, 0o755),
            record_value(OS_PY_PATH, OS_PY_BYTES, 0o644),
            record_value(&bad_path, b"", 0o644),
        ];
        sort_records(&mut records);
        let pin = write_manifest(temp.path(), &manifest_from_records(records));
        assert_eq!(
            verify_resource_dir(temp.path(), &pin).expect_err("unsafe path"),
            VerifyError::ManifestPathInvalid,
            "path {bad_path:?}"
        );
    }
}

#[test]
fn unsorted_and_duplicate_manifest_paths_are_refused() {
    let fixture = Fixture::new("manifest ordering");

    let mut unsorted = default_records();
    unsorted.swap(0, 1);
    let pin = write_manifest(fixture.root(), &manifest_from_records(unsorted));
    assert_eq!(
        verify_resource_dir(fixture.root(), &pin).expect_err("unsorted"),
        VerifyError::ManifestPathsNotSorted
    );

    let mut duplicate = default_records();
    duplicate.insert(1, duplicate[0].clone());
    let pin = write_manifest(fixture.root(), &manifest_from_records(duplicate));
    assert_eq!(
        verify_resource_dir(fixture.root(), &pin).expect_err("duplicate"),
        VerifyError::ManifestPathsNotSorted
    );
}

#[test]
fn malformed_file_digests_are_refused() {
    let fixture = Fixture::new("file digest shape");
    let mut records = default_records();
    let record = record_mut(&mut records, "bin/python3.12");
    record["sha256"] = json!(record["sha256"]
        .as_str()
        .expect("digest")
        .to_ascii_uppercase());

    let pin = write_manifest(fixture.root(), &manifest_from_records(records));
    assert_eq!(
        verify_resource_dir(fixture.root(), &pin).expect_err("digest shape"),
        VerifyError::ManifestFileDigestMalformed
    );
}

#[test]
fn declared_size_and_total_bounds_are_enforced() {
    let fixture = Fixture::new("manifest size bounds");

    let mut oversized = default_records();
    record_mut(&mut oversized, "bin/python3.12")["size"] = json!(MAX_FILE_BYTES + 1);
    let pin = write_manifest(fixture.root(), &manifest_from_records(oversized));
    assert_eq!(
        verify_resource_dir(fixture.root(), &pin).expect_err("per-file bound"),
        VerifyError::ManifestFileTooLarge
    );

    let mut too_large = default_records();
    for index in 0..9 {
        let path = format!("huge/{index}");
        let mut record = record_value(&path, b"", 0o644);
        record["size"] = json!(MAX_FILE_BYTES);
        too_large.push(record);
    }
    sort_records(&mut too_large);
    let pin = write_manifest(fixture.root(), &manifest_from_records(too_large));
    assert_eq!(
        verify_resource_dir(fixture.root(), &pin).expect_err("total bound"),
        VerifyError::ManifestTotalTooLarge
    );
}

#[test]
fn manifest_file_count_bound_is_enforced() {
    let files = (0..=MAX_FILES)
        .map(|index| ManifestFile {
            path: format!("f{index:05}"),
            size: 0,
            mode: 0o644,
            sha256: "0".repeat(64),
        })
        .collect();
    let manifest = Manifest {
        version: 1,
        target: "linux-x86_64".to_string(),
        files,
    };

    assert!(matches!(
        validate_manifest(&manifest),
        Err(VerifyError::ManifestTooManyFiles)
    ));
}

#[test]
fn manifest_and_required_file_modes_are_exact() {
    let fixture = Fixture::new("manifest modes");

    // The manifest itself must be 0644 or 0755.
    let manifest = runtime_root(fixture.root()).join(MANIFEST_NAME);
    file_mode(&manifest, 0o600);
    assert_eq!(
        verify_resource_dir(fixture.root(), &fixture.pin).expect_err("manifest mode"),
        VerifyError::ManifestMode
    );
    file_mode(&manifest, 0o644);

    // A declared mode outside {0644, 0755} is refused.
    let mut invalid_mode = default_records();
    record_mut(&mut invalid_mode, "lib/python3.12/extra.py")["mode"] = json!(0o600);
    let pin = write_manifest(fixture.root(), &manifest_from_records(invalid_mode));
    assert_eq!(
        verify_resource_dir(fixture.root(), &pin).expect_err("file mode"),
        VerifyError::ManifestFileMode
    );

    // The interpreter must be 0755 in the manifest.
    let mut interpreter_mode = default_records();
    record_mut(&mut interpreter_mode, INTERPRETER_PATH)["mode"] = json!(0o644);
    let pin = write_manifest(fixture.root(), &manifest_from_records(interpreter_mode));
    assert_eq!(
        verify_resource_dir(fixture.root(), &pin).expect_err("interpreter mode"),
        VerifyError::ManifestInterpreterMode
    );

    // os.py must be 0644 in the manifest.
    let mut os_py_mode = default_records();
    record_mut(&mut os_py_mode, OS_PY_PATH)["mode"] = json!(0o755);
    let pin = write_manifest(fixture.root(), &manifest_from_records(os_py_mode));
    assert_eq!(
        verify_resource_dir(fixture.root(), &pin).expect_err("os.py mode"),
        VerifyError::ManifestOsPyMode
    );

    // On-disk mode mismatch is caught while walking.
    let fixture = Fixture::new("on-disk mode");
    file_mode(
        &runtime_path(fixture.root(), "lib/python3.12/extra.py"),
        0o600,
    );
    assert_eq!(
        verify_resource_dir(fixture.root(), &fixture.pin).expect_err("on-disk mode"),
        VerifyError::EntryMode
    );
}

#[test]
fn unsafe_directory_modes_are_refused() {
    // A group-writable directory below the runtime root.
    let fixture = Fixture::new("unsafe child directory mode");
    directory(&runtime_path(fixture.root(), "lib/python3.12"), 0o775);
    assert_eq!(
        verify_resource_dir(fixture.root(), &fixture.pin).expect_err("child directory mode"),
        VerifyError::EntryMode
    );

    // A special bit on a runtime root directory.
    let fixture = Fixture::new("unsafe runtime root mode");
    directory(&runtime_root(fixture.root()), 0o2755);
    assert_eq!(
        verify_resource_dir(fixture.root(), &fixture.pin).expect_err("runtime root mode"),
        VerifyError::RuntimeRootMode
    );

    // The resource directory itself.
    let fixture = Fixture::new("unsafe resource directory mode");
    directory(fixture.root(), 0o777);
    assert_eq!(
        verify_resource_dir(fixture.root(), &fixture.pin).expect_err("resource directory mode"),
        VerifyError::ResourceDirMode
    );
}

#[test]
fn directory_without_owner_read_execute_is_refused() {
    for mode in [0o300, 0o600] {
        let fixture = Fixture::new("directory owner read execute");
        let directory_path = runtime_path(fixture.root(), "lib/python3.12");
        directory(&directory_path, mode);

        let error = verify_resource_dir(fixture.root(), &fixture.pin)
            .expect_err("directory owner read/execute");
        directory(&directory_path, 0o755);
        assert_eq!(error, VerifyError::EntryMode, "mode {mode:o}");
    }
}

#[test]
fn manifest_mode_0755_is_accepted() {
    let fixture = Fixture::new("manifest 0755");
    let manifest = runtime_root(fixture.root()).join(MANIFEST_NAME);
    file_mode(&manifest, 0o755);
    assert_eq!(
        verify_resource_dir(fixture.root(), &fixture.pin).expect("0755 manifest"),
        runtime_path(fixture.root(), INTERPRETER_PATH)
    );
}

#[test]
fn interpreter_and_os_py_must_be_declared() {
    let mut missing_interpreter = default_specs();
    missing_interpreter.retain(|spec| spec.path != INTERPRETER_PATH);
    let fixture = Fixture::with_specs("missing interpreter", &missing_interpreter);
    assert_eq!(
        verify_resource_dir(fixture.root(), &fixture.pin).expect_err("interpreter"),
        VerifyError::ManifestMissingInterpreter
    );

    let mut missing_os_py = default_specs();
    missing_os_py.retain(|spec| spec.path != OS_PY_PATH);
    let fixture = Fixture::with_specs("missing os.py", &missing_os_py);
    assert_eq!(
        verify_resource_dir(fixture.root(), &fixture.pin).expect_err("os.py"),
        VerifyError::ManifestMissingOsPy
    );
}

#[test]
fn altered_missing_and_extra_regular_files_are_refused() {
    let altered = Fixture::new("altered file");
    let mut altered_bytes = EXTRA_BYTES.to_vec();
    altered_bytes[0] = b'!';
    std::fs::write(
        runtime_path(altered.root(), "lib/python3.12/extra.py"),
        altered_bytes,
    )
    .expect("alter file");
    assert_eq!(
        verify_resource_dir(altered.root(), &altered.pin).expect_err("altered"),
        VerifyError::EntryDigest
    );

    let missing = Fixture::new("missing file");
    std::fs::remove_file(runtime_path(missing.root(), "lib/python3.12/extra.py"))
        .expect("remove file");
    assert_eq!(
        verify_resource_dir(missing.root(), &missing.pin).expect_err("missing"),
        VerifyError::EntryMissing
    );

    let extra = Fixture::new("extra file");
    std::fs::write(
        runtime_path(extra.root(), "lib/python3.12/undeclared.py"),
        b"# undeclared\n",
    )
    .expect("extra file");
    file_mode(
        &runtime_path(extra.root(), "lib/python3.12/undeclared.py"),
        0o644,
    );
    assert_eq!(
        verify_resource_dir(extra.root(), &extra.pin).expect_err("extra"),
        VerifyError::UnexpectedEntry
    );
}

#[test]
fn symlinks_at_resource_root_manifest_and_children_are_refused() {
    // A symlinked file below the runtime root.
    let fixture = Fixture::new("child symlink");
    let os_py = runtime_path(fixture.root(), OS_PY_PATH);
    let extra = runtime_path(fixture.root(), "lib/python3.12/extra.py");
    std::fs::remove_file(&os_py).expect("remove os.py");
    std::os::unix::fs::symlink(&extra, &os_py).expect("symlink os.py");
    assert_eq!(
        verify_resource_dir(fixture.root(), &fixture.pin).expect_err("child symlink"),
        VerifyError::EntryUnsafeType
    );

    // A symlinked directory below the runtime root.
    let fixture = Fixture::new("directory symlink");
    let library = runtime_path(fixture.root(), "lib/python3.12");
    let real_library = runtime_path(fixture.root(), "lib/python3.12-real");
    std::fs::rename(&library, &real_library).expect("rename library");
    std::os::unix::fs::symlink(&real_library, &library).expect("symlink library");
    assert_eq!(
        verify_resource_dir(fixture.root(), &fixture.pin).expect_err("directory symlink"),
        VerifyError::EntryUnsafeType
    );

    // The manifest file itself is a symlink.
    let fixture = Fixture::new("manifest symlink");
    let manifest = runtime_root(fixture.root()).join(MANIFEST_NAME);
    let copy = runtime_root(fixture.root()).join("manifest-copy");
    std::fs::write(&copy, manifest_bytes(&default_specs())).expect("manifest copy");
    file_mode(&copy, 0o644);
    std::fs::remove_file(&manifest).expect("remove manifest");
    std::os::unix::fs::symlink(&copy, &manifest).expect("symlink manifest");
    assert_eq!(
        verify_resource_dir(fixture.root(), &fixture.pin).expect_err("manifest symlink"),
        VerifyError::ManifestSymlink
    );

    // The resource directory itself is a symlink.
    let fixture = Fixture::new("resource symlink");
    let holder = TempDir::new("resource symlink holder");
    let link = holder.path().join("resource-link");
    std::os::unix::fs::symlink(fixture.root(), &link).expect("symlink resource");
    assert_eq!(
        verify_resource_dir(&link, &fixture.pin).expect_err("resource symlink"),
        VerifyError::ResourceDirSymlink
    );

    // A fixed runtime root component is a symlink.
    let fixture = Fixture::new("runtime root symlink");
    let runtime = runtime_root(fixture.root());
    let real_runtime = fixture.root().join("brain").join("linux-real");
    std::fs::rename(&runtime, &real_runtime).expect("rename runtime");
    std::os::unix::fs::symlink(&real_runtime, &runtime).expect("symlink runtime");
    assert_eq!(
        verify_resource_dir(fixture.root(), &fixture.pin).expect_err("runtime symlink"),
        VerifyError::RuntimeRootSymlink
    );
}

#[test]
fn root_manifest_must_be_observed_during_walk() {
    let fixture = Fixture::new("manifest not observed");
    let manifest_path = runtime_root(fixture.root()).join(MANIFEST_NAME);
    let bytes = std::fs::read(&manifest_path).expect("read manifest");
    let manifest: Manifest = serde_json::from_slice(&bytes).expect("parse manifest");
    let records = validate_manifest(&manifest).expect("validate manifest");
    let manifest_meta = std::fs::symlink_metadata(&manifest_path).expect("manifest metadata");

    std::fs::remove_file(&manifest_path).expect("remove manifest");

    assert_eq!(
        verify_tree(&runtime_root(fixture.root()), &manifest_meta, &records)
            .expect_err("unobserved manifest"),
        VerifyError::ManifestChanged
    );
}

#[test]
fn fifo_is_refused_without_blocking() {
    let fixture = Fixture::new("fifo");
    let path = runtime_path(fixture.root(), "lib/python3.12/extra.py");
    std::fs::remove_file(&path).expect("remove regular file");
    let c_path = CString::new(path.as_os_str().as_bytes()).expect("c path");
    let result = unsafe { libc::mkfifo(c_path.as_ptr(), 0o644) };
    assert_eq!(result, 0, "mkfifo");

    let started = Instant::now();
    assert_eq!(
        verify_resource_dir(fixture.root(), &fixture.pin).expect_err("fifo"),
        VerifyError::EntryUnsafeType
    );
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "verification must not block on a FIFO"
    );
}

#[test]
fn oversized_actual_file_is_refused_before_content_read() {
    let fixture = Fixture::new("oversized actual file");
    let path = runtime_path(fixture.root(), "lib/python3.12/extra.py");
    let file = std::fs::OpenOptions::new()
        .write(true)
        .open(&path)
        .expect("open fixture file");
    file.set_len(MAX_FILE_BYTES + 1)
        .expect("sparse file length");
    drop(file);
    file_mode(&path, 0o644);

    assert_eq!(
        verify_resource_dir(fixture.root(), &fixture.pin).expect_err("oversized actual file"),
        VerifyError::EntrySize
    );
}

#[test]
fn deep_directory_nesting_is_refused() {
    let fixture = Fixture::new("deep directory");
    let mut directory_path = runtime_root(fixture.root()).join("overflow");
    directory(&directory_path, 0o755);
    for index in 0..MAX_PATH_DEPTH {
        directory_path.push(format!("d{index}"));
        directory(&directory_path, 0o755);
    }

    assert_eq!(
        verify_resource_dir(fixture.root(), &fixture.pin).expect_err("depth"),
        VerifyError::DepthLimit
    );
}

#[test]
fn error_display_is_fixed_and_path_free() {
    let fixture = Fixture::new("display text");
    let error = verify_resource_dir(fixture.root(), &"0".repeat(64)).expect_err("pin mismatch");
    assert_eq!(
        error.to_string(),
        "bundled runtime manifest does not match the compiled SHA-256 pin"
    );
    assert!(!error
        .to_string()
        .contains(fixture.root().to_str().expect("utf8")));
}
