//! Fixture-only snapshot of a closed stream. The caller owns and disposes of
//! the private directory; this is not live logging or crash recovery.
//!
//! V1: `KRP\x01`, three ordered u8-length-prefixed ASCII scope IDs, a u16
//! record count, then records. Tag 1 is u16-length-prefixed UTF-8 text;
//! tags 2/3/4 are Success/Cancelled/Failed and carry no fields. All u16s
//! are little endian. The last record must be the only terminal. A SHA-256
//! digest of those bytes detects accidental corruption, not tampering.

use super::{Event, StreamBoundary, Terminal, CANARY};
use ring::digest::{digest, SHA256};
use std::fs::{self, Metadata, OpenOptions, Permissions};
use std::io::{Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::str;

const BASENAME: &str = "replay.snapshot";
const MAGIC: &[u8] = b"KRP\x01";
const MAX_ID_BYTES: usize = 64;
const MAX_RECORDS: usize = 128; // Includes the terminal.
const MAX_TEXT_BYTES: usize = 4096; // Per text record.
const DIGEST_BYTES: usize = 32;
const MAX_FILE_BYTES: usize = MAGIC.len()
    + 3 * (1 + MAX_ID_BYTES)
    + 2
    + (MAX_RECORDS - 1) * (3 + MAX_TEXT_BYTES)
    + 1
    + DIGEST_BYTES;

/// Fixed errors deliberately carry no path, ID, text, or OS error details.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum JournalError {
    InvalidScope,
    NotFinalized,
    Storage,
    InvalidSnapshot,
    ScopeMismatch,
    InvalidCursor,
}

/// IDs must be supplied from trusted fixture context; shape is not authority.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct Scope<'a>([&'a str; 3]);

impl<'a> Scope<'a> {
    pub(super) fn new(
        account: &'a str,
        launch: &'a str,
        request: &'a str,
    ) -> Result<Self, JournalError> {
        let ids = [account, launch, request];
        if !ids.iter().all(|id| {
            let opaque = |byte: u8| byte.is_ascii_lowercase() || byte.is_ascii_digit();
            id.len() <= MAX_ID_BYTES
                && id.bytes().next().is_some_and(opaque)
                && id
                    .bytes()
                    .all(|byte| opaque(byte) || matches!(byte, b'-' | b'_'))
        }) {
            return Err(JournalError::InvalidScope);
        }
        Ok(Self(ids))
    }
}

pub(super) fn store(
    dir: &Path,
    scope: Scope<'_>,
    stream: &StreamBoundary,
) -> Result<(), JournalError> {
    if !stream.closed {
        return Err(JournalError::NotFinalized);
    }
    let records = stream.replay_from(0);
    check_count(records.len())?;
    let mut bytes = MAGIC.to_vec();
    for id in scope.0 {
        bytes.push(id.len() as u8);
        bytes.extend_from_slice(id.as_bytes());
    }
    bytes.extend_from_slice(&(records.len() as u16).to_le_bytes());

    let mut joined_text = String::new();
    for (index, record) in records.iter().enumerate() {
        let last = index + 1 == records.len();
        match record {
            Event::Text(text) if !last => {
                check_text_size(text.len())?;
                joined_text.push_str(text);
                bytes.push(1);
                bytes.extend_from_slice(&(text.len() as u16).to_le_bytes());
                bytes.extend_from_slice(text.as_bytes());
            }
            Event::Terminal(status) if last => bytes.push(match status {
                Terminal::Success => 2,
                Terminal::Cancelled => 3,
                Terminal::Failed => 4,
            }),
            _ => return Err(JournalError::InvalidSnapshot),
        }
    }
    check_canary(&joined_text)?;
    let checksum = digest(&SHA256, &bytes);
    bytes.extend_from_slice(checksum.as_ref());

    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(snapshot_path(dir)?)
        .map_err(|_| JournalError::Storage)?;
    // Set exact owner permissions even if creation applied a restrictive umask.
    file.set_permissions(Permissions::from_mode(0o600))
        .and_then(|()| file.write_all(&bytes))
        .map_err(|_| JournalError::Storage)
}

/// Reopen and validate the whole snapshot before returning any suffix. The
/// cursor is a number of consumed records; end-of-snapshot is valid and empty.
pub(super) fn replay(
    dir: &Path,
    scope: Scope<'_>,
    cursor: usize,
) -> Result<Vec<Event>, JournalError> {
    let path = snapshot_path(dir)?;
    check_file(&fs::symlink_metadata(&path).map_err(|_| JournalError::Storage)?)?;
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .map_err(|_| JournalError::Storage)?;
    let metadata = file.metadata().map_err(|_| JournalError::Storage)?;
    check_file(&metadata)?;
    if metadata.len() > MAX_FILE_BYTES as u64 {
        return Err(JournalError::InvalidSnapshot);
    }
    let mut bytes = Vec::new();
    file.take((MAX_FILE_BYTES + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(|_| JournalError::Storage)?;
    let mut records = decode(&bytes, scope)?;
    if cursor > records.len() {
        return Err(JournalError::InvalidCursor);
    }
    Ok(records.split_off(cursor))
}

fn snapshot_path(dir: &Path) -> Result<PathBuf, JournalError> {
    // No directory traversal defense is claimed: the path and its ancestors
    // come from the trusted caller, not from the scope IDs or file contents.
    let metadata = fs::symlink_metadata(dir).map_err(|_| JournalError::Storage)?;
    if !metadata.is_dir() || metadata.mode() & 0o7777 != 0o700 {
        return Err(JournalError::Storage);
    }
    Ok(dir.join(BASENAME))
}

fn check_file(metadata: &Metadata) -> Result<(), JournalError> {
    if !metadata.is_file() || metadata.mode() & 0o7777 != 0o600 || metadata.nlink() != 1 {
        return Err(JournalError::Storage);
    }
    Ok(())
}

fn decode(bytes: &[u8], expected: Scope<'_>) -> Result<Vec<Event>, JournalError> {
    if !(DIGEST_BYTES..=MAX_FILE_BYTES).contains(&bytes.len()) {
        return Err(JournalError::InvalidSnapshot);
    }
    let (payload, checksum) = bytes.split_at(bytes.len() - DIGEST_BYTES);
    if digest(&SHA256, payload).as_ref() != checksum {
        return Err(JournalError::InvalidSnapshot);
    }
    let mut tail = payload
        .strip_prefix(MAGIC)
        .ok_or(JournalError::InvalidSnapshot)?;
    let [account, launch, request] = [
        read_id(&mut tail)?,
        read_id(&mut tail)?,
        read_id(&mut tail)?,
    ];
    let scope = Scope::new(account, launch, request).map_err(|_| JournalError::InvalidSnapshot)?;
    if scope != expected {
        return Err(JournalError::ScopeMismatch);
    }

    let count = read_u16(&mut tail)?;
    check_count(count)?;
    let mut records = Vec::with_capacity(count);
    let mut joined_text = String::new();
    for index in 0..count {
        let last = index + 1 == count;
        let event = match (take(&mut tail, 1)?[0], last) {
            (1, false) => {
                let size = read_u16(&mut tail)?;
                check_text_size(size)?;
                let text = str::from_utf8(take(&mut tail, size)?)
                    .map_err(|_| JournalError::InvalidSnapshot)?;
                joined_text.push_str(text);
                Event::Text(text.to_owned())
            }
            (2, true) => Event::Terminal(Terminal::Success),
            (3, true) => Event::Terminal(Terminal::Cancelled),
            (4, true) => Event::Terminal(Terminal::Failed),
            _ => return Err(JournalError::InvalidSnapshot),
        };
        records.push(event);
    }
    if !tail.is_empty() {
        return Err(JournalError::InvalidSnapshot);
    }
    check_canary(&joined_text)?;
    Ok(records)
}

fn take<'a>(tail: &mut &'a [u8], size: usize) -> Result<&'a [u8], JournalError> {
    let (part, remaining) = tail
        .split_at_checked(size)
        .ok_or(JournalError::InvalidSnapshot)?;
    *tail = remaining;
    Ok(part)
}

fn read_id<'a>(tail: &mut &'a [u8]) -> Result<&'a str, JournalError> {
    let size = usize::from(take(tail, 1)?[0]);
    if size > MAX_ID_BYTES {
        return Err(JournalError::InvalidSnapshot);
    }
    str::from_utf8(take(tail, size)?).map_err(|_| JournalError::InvalidSnapshot)
}

fn read_u16(tail: &mut &[u8]) -> Result<usize, JournalError> {
    let bytes = take(tail, 2)?;
    Ok(usize::from(u16::from_le_bytes([bytes[0], bytes[1]])))
}

fn check_count(count: usize) -> Result<(), JournalError> {
    if !(1..=MAX_RECORDS).contains(&count) {
        return Err(JournalError::InvalidSnapshot);
    }
    Ok(())
}

fn check_text_size(size: usize) -> Result<(), JournalError> {
    if !(1..=MAX_TEXT_BYTES).contains(&size) {
        return Err(JournalError::InvalidSnapshot);
    }
    Ok(())
}

fn check_canary(joined_text: &str) -> Result<(), JournalError> {
    if joined_text.contains(CANARY) {
        return Err(JournalError::InvalidSnapshot);
    }
    Ok(())
}

mod tests;
