//! Verification of the bundled Linux x86-64 Python runtime.
//!
//! The desktop package carries a relocatable CPython runtime under the Tauri
//! resource root at the fixed child layout `brain/linux-x86_64`. Nothing in
//! this module reads an environment variable or trusts a caller-supplied
//! manifest path: the resource root comes from Tauri's platform discovery and
//! the only manifest considered is `runtime-manifest.json` in that fixed
//! directory.
//!
//! Verification is deliberately a check of an immutable package, not a
//! sandbox and not an atomic snapshot. It proves that, at the moment each
//! entry was inspected, the tree matched the pinned v1 manifest: the manifest
//! bytes matched the compiled SHA-256 pin before parsing, every declared
//! regular file existed with the declared size, mode, and digest, and no
//! undeclared regular file, symlink, or special file was present. A malicious
//! process running as the same user could still change a verified file after
//! it was read or after this function returns. No claim is made about
//! surviving that race; callers must treat the package as immutable.
//!
//! Hard links are not rejected here. A regular file with additional links is
//! still fully content-verified; refusing link counts would reject legitimate
//! package layouts and filesystems. Symlinks are always rejected.
//!
//! The returned path is the verified interpreter. This module never executes
//! it.

#![cfg(all(target_os = "linux", target_arch = "x86_64"))]

use std::fmt;
use std::fs::{File, Metadata, OpenOptions};
use std::io::Read;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use serde::de::{self, MapAccess, Visitor};
use serde::{Deserialize, Deserializer};
use sha2::{Digest, Sha256};

/// Fixed subdirectory below the resource root that holds the runtime.
const RUNTIME_PARTS: [&str; 2] = ["brain", "linux-x86_64"];
/// Manifest file name at the runtime root. It is never listed in the manifest.
const MANIFEST_NAME: &str = "runtime-manifest.json";
/// Required interpreter, relative to the runtime root.
const INTERPRETER_PATH: &str = "bin/python3.12";
/// Required standard-library marker, relative to the runtime root.
const OS_PY_PATH: &str = "lib/python3.12/os.py";

/// Hard cap on the manifest file on disk: 2 MiB.
pub(crate) const MAX_MANIFEST_BYTES: u64 = 2 * 1024 * 1024;
/// Hard cap on directory entries walked below the runtime root.
pub(crate) const MAX_ENTRIES: usize = 20_000;
/// Hard cap on declared and actual regular files.
pub(crate) const MAX_FILES: usize = 20_000;
/// Hard cap on one file: 128 MiB.
pub(crate) const MAX_FILE_BYTES: u64 = 128 * 1024 * 1024;
/// Hard cap on the sum of declared file sizes: 1 GiB.
pub(crate) const MAX_TOTAL_BYTES: u64 = 1024 * 1024 * 1024;
/// Hard cap on a relative path in bytes.
pub(crate) const MAX_PATH_BYTES: usize = 512;
/// Hard cap on path components (directory nesting) in the runtime tree.
pub(crate) const MAX_PATH_DEPTH: usize = 64;

/// Manifest file modes accepted for the manifest itself.
const MANIFEST_MODES: [u32; 2] = [0o644, 0o755];

/// A fixed verification failure.
///
/// Variants carry no path, digest, environment value, or I/O detail. `Display`
/// therefore cannot leak the resource location or the pinned digest.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum VerifyError {
    ResourceDirRelative,
    ResourceDirStat,
    ResourceDirNotDirectory,
    ResourceDirSymlink,
    ResourceDirMode,
    RuntimeRootMissing,
    RuntimeRootNotDirectory,
    RuntimeRootSymlink,
    RuntimeRootMode,
    ManifestMissing,
    ManifestNotRegular,
    ManifestSymlink,
    ManifestMode,
    ManifestTooLarge,
    ManifestRead,
    ManifestChanged,
    ManifestSha256PinMalformed,
    ManifestSha256Mismatch,
    ManifestJson,
    ManifestVersion,
    ManifestTarget,
    ManifestPathInvalid,
    ManifestPathsNotSorted,
    ManifestTooManyFiles,
    ManifestFileTooLarge,
    ManifestTotalTooLarge,
    ManifestFileMode,
    ManifestFileDigestMalformed,
    ManifestMissingInterpreter,
    ManifestMissingOsPy,
    ManifestInterpreterMode,
    ManifestOsPyMode,
    EntryLimit,
    DepthLimit,
    EntryNameInvalid,
    EntryUnsafeType,
    EntryMode,
    EntryMissing,
    EntryOpen,
    EntryRead,
    EntryChanged,
    EntrySize,
    EntryDigest,
    UnexpectedEntry,
}

impl fmt::Display for VerifyError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::ResourceDirRelative => "bundled runtime resource directory must be absolute",
            Self::ResourceDirStat => "bundled runtime resource directory is unreadable",
            Self::ResourceDirNotDirectory => {
                "bundled runtime resource directory is not a directory"
            }
            Self::ResourceDirSymlink => "bundled runtime resource directory is a symlink",
            Self::ResourceDirMode => "bundled runtime resource directory has unsafe permissions",
            Self::RuntimeRootMissing => "bundled runtime root is missing or unreadable",
            Self::RuntimeRootNotDirectory => "bundled runtime root is not a directory",
            Self::RuntimeRootSymlink => "bundled runtime root is a symlink",
            Self::RuntimeRootMode => "bundled runtime root has unsafe permissions",
            Self::ManifestMissing => "bundled runtime manifest is missing or unreadable",
            Self::ManifestNotRegular => "bundled runtime manifest is not a regular file",
            Self::ManifestSymlink => "bundled runtime manifest is a symlink",
            Self::ManifestMode => "bundled runtime manifest has an invalid mode",
            Self::ManifestTooLarge => "bundled runtime manifest is too large",
            Self::ManifestRead => "bundled runtime manifest could not be read",
            Self::ManifestChanged => "bundled runtime manifest changed during verification",
            Self::ManifestSha256PinMalformed => {
                "compiled bundled runtime manifest pin is malformed"
            }
            Self::ManifestSha256Mismatch => {
                "bundled runtime manifest does not match the compiled SHA-256 pin"
            }
            Self::ManifestJson => "bundled runtime manifest is not valid v1 JSON",
            Self::ManifestVersion => "bundled runtime manifest version is unsupported",
            Self::ManifestTarget => "bundled runtime manifest target is unsupported",
            Self::ManifestPathInvalid => "bundled runtime manifest contains an unsafe file path",
            Self::ManifestPathsNotSorted => {
                "bundled runtime manifest file paths are not strictly sorted"
            }
            Self::ManifestTooManyFiles => "bundled runtime manifest declares too many files",
            Self::ManifestFileTooLarge => "bundled runtime manifest declares an oversized file",
            Self::ManifestTotalTooLarge => "bundled runtime manifest declares an oversized runtime",
            Self::ManifestFileMode => "bundled runtime manifest declares an invalid file mode",
            Self::ManifestFileDigestMalformed => {
                "bundled runtime manifest declares a malformed file digest"
            }
            Self::ManifestMissingInterpreter => {
                "bundled runtime manifest does not declare bin/python3.12"
            }
            Self::ManifestMissingOsPy => {
                "bundled runtime manifest does not declare lib/python3.12/os.py"
            }
            Self::ManifestInterpreterMode => "bundled runtime interpreter is not mode 0755",
            Self::ManifestOsPyMode => "bundled runtime os.py is not mode 0644",
            Self::EntryLimit => "bundled runtime contains too many entries",
            Self::DepthLimit => "bundled runtime directory nesting is too deep",
            Self::EntryNameInvalid => "bundled runtime contains an invalid entry name",
            Self::EntryUnsafeType => "bundled runtime contains a symlink or special file",
            Self::EntryMode => "bundled runtime entry has an unsafe or mismatched mode",
            Self::EntryMissing => "bundled runtime is missing a declared file",
            Self::EntryOpen => "bundled runtime file could not be opened",
            Self::EntryRead => "bundled runtime file could not be read",
            Self::EntryChanged => "bundled runtime file changed during verification",
            Self::EntrySize => "bundled runtime file size does not match the manifest",
            Self::EntryDigest => "bundled runtime file digest does not match the manifest",
            Self::UnexpectedEntry => "bundled runtime contains an undeclared file",
        })
    }
}

const MANIFEST_FIELDS: &[&str] = &["version", "target", "files"];
const MANIFEST_FILE_FIELDS: &[&str] = &["path", "size", "mode", "sha256"];

/// The exact v1 manifest shape. This is map-only: JSON objects are accepted,
/// positional JSON arrays are not. Unknown and repeated keys are refused.
struct Manifest {
    version: u32,
    target: String,
    files: Vec<ManifestFile>,
}

/// One v1 file record. This is map-only for the same reason as `Manifest`.
struct ManifestFile {
    path: String,
    size: u64,
    mode: u32,
    sha256: String,
}

impl<'de> Deserialize<'de> for Manifest {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct ManifestVisitor;

        impl<'de> Visitor<'de> for ManifestVisitor {
            type Value = Manifest;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a v1 runtime manifest JSON object")
            }

            fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
            where
                A: MapAccess<'de>,
            {
                let mut version: Option<u32> = None;
                let mut target: Option<String> = None;
                let mut files: Option<Vec<ManifestFile>> = None;

                while let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
                        "version" => {
                            if version.is_some() {
                                return Err(de::Error::duplicate_field("version"));
                            }
                            version = Some(map.next_value()?);
                        }
                        "target" => {
                            if target.is_some() {
                                return Err(de::Error::duplicate_field("target"));
                            }
                            target = Some(map.next_value()?);
                        }
                        "files" => {
                            if files.is_some() {
                                return Err(de::Error::duplicate_field("files"));
                            }
                            files = Some(map.next_value()?);
                        }
                        _ => return Err(de::Error::unknown_field(&key, MANIFEST_FIELDS)),
                    }
                }

                Ok(Manifest {
                    version: version.ok_or_else(|| de::Error::missing_field("version"))?,
                    target: target.ok_or_else(|| de::Error::missing_field("target"))?,
                    files: files.ok_or_else(|| de::Error::missing_field("files"))?,
                })
            }
        }

        deserializer.deserialize_map(ManifestVisitor)
    }
}

impl<'de> Deserialize<'de> for ManifestFile {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct ManifestFileVisitor;

        impl<'de> Visitor<'de> for ManifestFileVisitor {
            type Value = ManifestFile;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a v1 runtime file record JSON object")
            }

            fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
            where
                A: MapAccess<'de>,
            {
                let mut path: Option<String> = None;
                let mut size: Option<u64> = None;
                let mut mode: Option<u32> = None;
                let mut sha256: Option<String> = None;

                while let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
                        "path" => {
                            if path.is_some() {
                                return Err(de::Error::duplicate_field("path"));
                            }
                            path = Some(map.next_value()?);
                        }
                        "size" => {
                            if size.is_some() {
                                return Err(de::Error::duplicate_field("size"));
                            }
                            size = Some(map.next_value()?);
                        }
                        "mode" => {
                            if mode.is_some() {
                                return Err(de::Error::duplicate_field("mode"));
                            }
                            mode = Some(map.next_value()?);
                        }
                        "sha256" => {
                            if sha256.is_some() {
                                return Err(de::Error::duplicate_field("sha256"));
                            }
                            sha256 = Some(map.next_value()?);
                        }
                        _ => return Err(de::Error::unknown_field(&key, MANIFEST_FILE_FIELDS)),
                    }
                }

                Ok(ManifestFile {
                    path: path.ok_or_else(|| de::Error::missing_field("path"))?,
                    size: size.ok_or_else(|| de::Error::missing_field("size"))?,
                    mode: mode.ok_or_else(|| de::Error::missing_field("mode"))?,
                    sha256: sha256.ok_or_else(|| de::Error::missing_field("sha256"))?,
                })
            }
        }

        deserializer.deserialize_map(ManifestFileVisitor)
    }
}

/// One validated manifest record ready for the filesystem walk.
struct ParsedFile<'a> {
    path: &'a str,
    size: u64,
    mode: u32,
    digest: [u8; 32],
}

/// Verify the bundled runtime below `resource_dir` against the compiled
/// SHA-256 pin and return the absolute interpreter path.
///
/// `resource_dir` must already be the absolute resource root supplied by the
/// platform layer. The runtime is only ever looked up at
/// `<resource_dir>/brain/linux-x86_64`. The function performs no execution and
/// mutates nothing.
pub(crate) fn verify_resource_dir(
    resource_dir: &Path,
    expected_sha256: &str,
) -> Result<PathBuf, VerifyError> {
    if !resource_dir.is_absolute() {
        return Err(VerifyError::ResourceDirRelative);
    }
    let expected_pin =
        parse_sha256(expected_sha256).ok_or(VerifyError::ManifestSha256PinMalformed)?;

    let resource_meta =
        std::fs::symlink_metadata(resource_dir).map_err(|_| VerifyError::ResourceDirStat)?;
    if resource_meta.file_type().is_symlink() {
        return Err(VerifyError::ResourceDirSymlink);
    }
    if !resource_meta.is_dir() {
        return Err(VerifyError::ResourceDirNotDirectory);
    }
    if !safe_directory_mode(&resource_meta) {
        return Err(VerifyError::ResourceDirMode);
    }

    let mut runtime_root = resource_dir.to_path_buf();
    for part in RUNTIME_PARTS {
        runtime_root.push(part);
        let meta = std::fs::symlink_metadata(&runtime_root)
            .map_err(|_| VerifyError::RuntimeRootMissing)?;
        if meta.file_type().is_symlink() {
            return Err(VerifyError::RuntimeRootSymlink);
        }
        if !meta.is_dir() {
            return Err(VerifyError::RuntimeRootNotDirectory);
        }
        if !safe_directory_mode(&meta) {
            return Err(VerifyError::RuntimeRootMode);
        }
    }

    let manifest_path = runtime_root.join(MANIFEST_NAME);
    let manifest_meta =
        std::fs::symlink_metadata(&manifest_path).map_err(|_| VerifyError::ManifestMissing)?;
    if manifest_meta.file_type().is_symlink() {
        return Err(VerifyError::ManifestSymlink);
    }
    if !manifest_meta.is_file() {
        return Err(VerifyError::ManifestNotRegular);
    }
    let manifest_mode = manifest_meta.permissions().mode() & 0o7777;
    if !MANIFEST_MODES.contains(&manifest_mode) {
        return Err(VerifyError::ManifestMode);
    }
    if manifest_meta.len() > MAX_MANIFEST_BYTES {
        return Err(VerifyError::ManifestTooLarge);
    }

    let manifest_bytes = read_manifest(&manifest_path, &manifest_meta)?;
    let actual_pin = Sha256::digest(&manifest_bytes);
    if actual_pin[..] != expected_pin[..] {
        return Err(VerifyError::ManifestSha256Mismatch);
    }

    let manifest: Manifest =
        serde_json::from_slice(&manifest_bytes).map_err(|_| VerifyError::ManifestJson)?;
    let records = validate_manifest(&manifest)?;
    verify_tree(&runtime_root, &manifest_meta, &records)?;

    Ok(runtime_root.join(INTERPRETER_PATH))
}

/// A directory mode may not carry setuid/setgid/sticky bits, group/other
/// write permission, or lack owner read+execute. The owner read+execute rule
/// matches the stager's extracted directory mode.
fn safe_directory_mode(meta: &Metadata) -> bool {
    let mode = meta.permissions().mode() & 0o7777;
    mode & 0o7000 == 0 && mode & 0o022 == 0 && mode & 0o500 == 0o500
}

/// Parse exactly 64 lowercase hexadecimal characters without allocating.
fn parse_sha256(value: &str) -> Option<[u8; 32]> {
    let bytes = value.as_bytes();
    if bytes.len() != 64 {
        return None;
    }
    let mut digest = [0u8; 32];
    for (index, slot) in digest.iter_mut().enumerate() {
        *slot = (lower_hex(bytes[index * 2])? << 4) | lower_hex(bytes[index * 2 + 1])?;
    }
    Some(digest)
}

fn lower_hex(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        _ => None,
    }
}

/// A path is relative, ASCII, at most 512 bytes, at most 64 components, uses
/// only `[A-Za-z0-9_.+-]` per component, and contains no empty, `.`, or `..`
/// component.
fn valid_relative_path(path: &str) -> bool {
    if path.is_empty() || path.len() > MAX_PATH_BYTES || !path.is_ascii() {
        return false;
    }
    let mut depth = 0usize;
    for component in path.split('/') {
        if component.is_empty() {
            return false;
        }
        depth += 1;
        if depth > MAX_PATH_DEPTH {
            return false;
        }
        if component == "." || component == ".." {
            return false;
        }
        if !component.bytes().all(valid_component_byte) {
            return false;
        }
    }
    true
}

fn valid_component_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'+' | b'-')
}

/// The same component rules for a single on-disk directory entry name.
fn valid_entry_name(name: &str) -> bool {
    !name.is_empty() && name != "." && name != ".." && name.bytes().all(valid_component_byte)
}

fn validate_manifest(manifest: &Manifest) -> Result<Vec<ParsedFile<'_>>, VerifyError> {
    if manifest.version != 1 {
        return Err(VerifyError::ManifestVersion);
    }
    if manifest.target != "linux-x86_64" {
        return Err(VerifyError::ManifestTarget);
    }
    if manifest.files.len() > MAX_FILES {
        return Err(VerifyError::ManifestTooManyFiles);
    }

    let mut records = Vec::with_capacity(manifest.files.len());
    let mut previous: Option<&str> = None;
    let mut total: u64 = 0;
    let mut has_interpreter = false;
    let mut has_os_py = false;

    for file in &manifest.files {
        if !valid_relative_path(&file.path) || file.path == MANIFEST_NAME {
            return Err(VerifyError::ManifestPathInvalid);
        }
        if let Some(previous) = previous {
            if previous.as_bytes() >= file.path.as_bytes() {
                return Err(VerifyError::ManifestPathsNotSorted);
            }
        }
        previous = Some(file.path.as_str());

        if file.size > MAX_FILE_BYTES {
            return Err(VerifyError::ManifestFileTooLarge);
        }
        total = total
            .checked_add(file.size)
            .ok_or(VerifyError::ManifestTotalTooLarge)?;
        if total > MAX_TOTAL_BYTES {
            return Err(VerifyError::ManifestTotalTooLarge);
        }
        if file.mode != 0o644 && file.mode != 0o755 {
            return Err(VerifyError::ManifestFileMode);
        }
        let digest = parse_sha256(&file.sha256).ok_or(VerifyError::ManifestFileDigestMalformed)?;

        if file.path == INTERPRETER_PATH {
            if file.mode != 0o755 {
                return Err(VerifyError::ManifestInterpreterMode);
            }
            has_interpreter = true;
        }
        if file.path == OS_PY_PATH {
            if file.mode != 0o644 {
                return Err(VerifyError::ManifestOsPyMode);
            }
            has_os_py = true;
        }

        records.push(ParsedFile {
            path: file.path.as_str(),
            size: file.size,
            mode: file.mode,
            digest,
        });
    }

    if !has_interpreter {
        return Err(VerifyError::ManifestMissingInterpreter);
    }
    if !has_os_py {
        return Err(VerifyError::ManifestMissingOsPy);
    }
    Ok(records)
}

fn open_no_follow(path: &Path) -> std::io::Result<File> {
    OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(path)
}

/// Read the manifest through a no-follow, nonblocking descriptor and require
/// the opened inode and size to match the `lstat` result.
fn read_manifest(path: &Path, expected: &Metadata) -> Result<Vec<u8>, VerifyError> {
    let file = open_no_follow(path).map_err(|_| VerifyError::ManifestRead)?;
    let opened = file.metadata().map_err(|_| VerifyError::ManifestRead)?;
    if !opened.file_type().is_file() {
        return Err(VerifyError::ManifestNotRegular);
    }
    if opened.dev() != expected.dev() || opened.ino() != expected.ino() {
        return Err(VerifyError::ManifestChanged);
    }
    let mode = opened.permissions().mode() & 0o7777;
    if !MANIFEST_MODES.contains(&mode) {
        return Err(VerifyError::ManifestMode);
    }
    if opened.len() > MAX_MANIFEST_BYTES {
        return Err(VerifyError::ManifestTooLarge);
    }
    if opened.len() != expected.len() {
        return Err(VerifyError::ManifestChanged);
    }

    let mut bytes = Vec::with_capacity(opened.len() as usize);
    let mut reader = (&file).take(MAX_MANIFEST_BYTES + 1);
    reader
        .read_to_end(&mut bytes)
        .map_err(|_| VerifyError::ManifestRead)?;
    if bytes.len() as u64 != opened.len() || bytes.len() as u64 > MAX_MANIFEST_BYTES {
        return Err(VerifyError::ManifestChanged);
    }
    Ok(bytes)
}

/// Walk the runtime root without following symlinks, enforce the declared
/// exact regular-file set, and hash each file through a no-follow descriptor.
fn verify_tree(
    runtime_root: &Path,
    manifest_meta: &Metadata,
    records: &[ParsedFile<'_>],
) -> Result<(), VerifyError> {
    let mut matched = vec![false; records.len()];
    let mut manifest_seen = false;
    let mut entry_count = 0usize;
    let mut file_count = 0usize;
    let mut stack = vec![(runtime_root.to_path_buf(), 0usize, String::new())];

    while let Some((directory, depth, prefix)) = stack.pop() {
        let entries = std::fs::read_dir(&directory).map_err(|_| VerifyError::EntryRead)?;
        for entry in entries {
            let entry = entry.map_err(|_| VerifyError::EntryRead)?;
            entry_count = entry_count.saturating_add(1);
            if entry_count > MAX_ENTRIES {
                return Err(VerifyError::EntryLimit);
            }

            let name = entry
                .file_name()
                .to_str()
                .ok_or(VerifyError::EntryNameInvalid)?
                .to_string();
            if !valid_entry_name(&name) {
                return Err(VerifyError::EntryNameInvalid);
            }
            let relative = if prefix.is_empty() {
                name
            } else {
                format!("{prefix}/{name}")
            };
            if relative.len() > MAX_PATH_BYTES {
                return Err(VerifyError::EntryNameInvalid);
            }

            let child_depth = depth + 1;
            if child_depth > MAX_PATH_DEPTH {
                return Err(VerifyError::DepthLimit);
            }

            let path = entry.path();
            let meta = std::fs::symlink_metadata(&path).map_err(|_| VerifyError::EntryRead)?;
            let file_type = meta.file_type();
            if file_type.is_symlink() {
                return Err(VerifyError::EntryUnsafeType);
            }

            if file_type.is_dir() {
                if !safe_directory_mode(&meta) {
                    return Err(VerifyError::EntryMode);
                }
                stack.push((path, child_depth, relative));
                continue;
            }
            if !file_type.is_file() {
                return Err(VerifyError::EntryUnsafeType);
            }

            if relative == MANIFEST_NAME {
                // The manifest is a directory entry only and is never part of
                // the declared file set. It must still be the same inode that
                // was read and pinned above.
                if depth != 0 {
                    return Err(VerifyError::UnexpectedEntry);
                }
                if manifest_seen {
                    return Err(VerifyError::ManifestChanged);
                }
                if meta.dev() != manifest_meta.dev() || meta.ino() != manifest_meta.ino() {
                    return Err(VerifyError::EntryChanged);
                }
                manifest_seen = true;
                continue;
            }

            file_count = file_count.saturating_add(1);
            if file_count > MAX_FILES {
                return Err(VerifyError::EntryLimit);
            }
            if meta.len() > MAX_FILE_BYTES {
                return Err(VerifyError::EntrySize);
            }

            let index = records
                .binary_search_by(|record| record.path.as_bytes().cmp(relative.as_bytes()))
                .map_err(|_| VerifyError::UnexpectedEntry)?;
            if matched[index] {
                return Err(VerifyError::EntryChanged);
            }
            matched[index] = true;

            let record = &records[index];
            if meta.permissions().mode() & 0o7777 != record.mode {
                return Err(VerifyError::EntryMode);
            }
            if meta.len() != record.size {
                return Err(VerifyError::EntrySize);
            }
            verify_regular_file(&path, &meta, record)?;
        }
    }

    // Observation, not a lock: the manifest was read and pinned before the
    // walk, but the walk must still observe that same root inode once. A
    // same-UID change after this check remains outside the immutable-package
    // assumption.
    if !manifest_seen {
        return Err(VerifyError::ManifestChanged);
    }
    if matched.iter().any(|seen| !seen) {
        return Err(VerifyError::EntryMissing);
    }
    Ok(())
}

/// Hash exactly the declared number of bytes through a no-follow, nonblocking
/// descriptor and compare the opened inode, mode, size, and digest.
fn verify_regular_file(
    path: &Path,
    expected: &Metadata,
    record: &ParsedFile<'_>,
) -> Result<(), VerifyError> {
    let file = open_no_follow(path).map_err(|_| VerifyError::EntryOpen)?;
    let opened = file.metadata().map_err(|_| VerifyError::EntryOpen)?;
    if !opened.file_type().is_file() {
        return Err(VerifyError::EntryUnsafeType);
    }
    if opened.dev() != expected.dev() || opened.ino() != expected.ino() {
        return Err(VerifyError::EntryChanged);
    }
    if opened.permissions().mode() & 0o7777 != record.mode {
        return Err(VerifyError::EntryMode);
    }
    if opened.len() != record.size {
        return Err(VerifyError::EntrySize);
    }
    if opened.len() > MAX_FILE_BYTES {
        return Err(VerifyError::EntrySize);
    }

    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    let mut remaining = record.size;
    let mut reader = &file;
    while remaining > 0 {
        let take = std::cmp::min(remaining, buffer.len() as u64) as usize;
        let read = reader
            .read(&mut buffer[..take])
            .map_err(|_| VerifyError::EntryRead)?;
        if read == 0 {
            return Err(VerifyError::EntrySize);
        }
        hasher.update(&buffer[..read]);
        remaining -= read as u64;
    }

    // A same-inode append after the declared size is visible here. A same
    // inode rewrite within the declared size can still race; the package is
    // assumed immutable.
    let mut extra = [0u8; 1];
    match reader.read(&mut extra) {
        Ok(0) => {}
        Ok(_) => return Err(VerifyError::EntryChanged),
        Err(_) => return Err(VerifyError::EntryRead),
    }

    let digest = hasher.finalize();
    if digest[..] != record.digest[..] {
        return Err(VerifyError::EntryDigest);
    }
    Ok(())
}

#[cfg(test)]
mod tests;
