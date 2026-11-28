use super::*;
use std::fs::{self, DirBuilder};
use std::os::unix::fs::{symlink, DirBuilderExt};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};

struct PrivateDir(PathBuf);

impl PrivateDir {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let path = std::env::temp_dir().join(format!(
            "kelp-replay-journal-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed),
        ));
        assert!(DirBuilder::new().mode(0o700).create(&path).is_ok());
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }

    fn journal(&self) -> PathBuf {
        self.0.join("replay.snapshot")
    }
}

impl Drop for PrivateDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn scope() -> Scope<'static> {
    Scope::new("account-1", "launch-1", "request-1").unwrap()
}

fn finished() -> StreamBoundary {
    let mut stream = StreamBoundary::default();
    stream.push_delta("ordinary");
    stream.finish(Terminal::Success);
    stream
}

// Independent v1 fixture builder: no writer/parser helper is used to make
// malformed records pass the checksum and reach structural validation.
fn header(count: u16) -> Vec<u8> {
    let mut bytes = b"KRP\x01\x09account-1\x08launch-1\x09request-1".to_vec();
    bytes.extend(count.to_le_bytes());
    bytes
}

fn with_digest(mut payload: Vec<u8>) -> Vec<u8> {
    let digest = ring::digest::digest(&ring::digest::SHA256, &payload);
    payload.extend_from_slice(digest.as_ref());
    payload
}

fn assert_denied(dir: &PrivateDir, expected: Scope<'_>, cursor: usize, error: JournalError) {
    assert_eq!(replay(dir.path(), expected, cursor).err(), Some(error));
}

#[test]
fn writes_only_filtered_events_and_reopens_exact_cursor_suffix() {
    let dir = PrivateDir::new();
    let mut stream = StreamBoundary::default();
    stream.push_delta("ready\n");
    stream.push_delta(&CANARY[..10]);
    stream.push_delta(&format!("{} done🦀", &CANARY[10..]));
    stream.push_delta(&CANARY[..10]);
    stream.finish(Terminal::Success);
    stream.push_delta("late");
    assert_eq!(store(dir.path(), scope(), &stream), Ok(()));

    // Byte-for-byte schema evidence: just the three scope IDs, two filtered
    // UTF-8 text records, a typed terminal and the checksum; no token fields.
    let mut expected = header(3);
    expected.extend(b"\x01\x06\x00ready\n\x01\x13\x00[filtered] done");
    expected.extend("🦀".as_bytes());
    expected.extend(b"\x02");
    let on_disk = fs::read(dir.journal()).unwrap();
    assert!(on_disk == with_digest(expected));
    assert!(!on_disk
        .windows(CANARY.len())
        .any(|bytes| bytes == CANARY.as_bytes()));

    let replayed = replay(dir.path(), scope(), 1).unwrap();
    let suffix = [
        Event::Text("[filtered] done🦀".into()),
        Event::Terminal(Terminal::Success),
    ];
    assert!(replayed == suffix);
    assert!(replay(dir.path(), scope(), 3).unwrap().is_empty());
}

#[test]
fn terminal_statuses_round_trip_without_text() {
    for status in [Terminal::Success, Terminal::Cancelled, Terminal::Failed] {
        let dir = PrivateDir::new();
        let mut stream = StreamBoundary::default();
        stream.finish(status);
        assert_eq!(store(dir.path(), scope(), &stream), Ok(()));
        assert!(replay(dir.path(), scope(), 0).unwrap() == [Event::Terminal(status)]);
    }
}

#[test]
fn scope_dimensions_and_past_end_cursor_are_denied() {
    let dir = PrivateDir::new();
    assert_eq!(store(dir.path(), scope(), &finished()), Ok(()));
    for (account, launch, request) in [
        ("account-2", "launch-1", "request-1"),
        ("account-1", "launch-2", "request-1"),
        ("account-1", "launch-1", "request-2"),
    ] {
        assert_denied(
            &dir,
            Scope::new(account, launch, request).unwrap(),
            0,
            JournalError::ScopeMismatch,
        );
    }
    for cursor in [3, usize::MAX] {
        assert_denied(&dir, scope(), cursor, JournalError::InvalidCursor);
    }
}

#[test]
fn rejects_empty_oversized_or_non_opaque_scope_ids() {
    let too_long = "a".repeat(65);
    for invalid in ["", "../escape", "a b", "résumé", CANARY, &too_long] {
        assert_eq!(
            Scope::new(invalid, "launch-1", "request-1").err(),
            Some(JournalError::InvalidScope)
        );
        assert_eq!(
            Scope::new("account-1", invalid, "request-1").err(),
            Some(JournalError::InvalidScope)
        );
        assert_eq!(
            Scope::new("account-1", "launch-1", invalid).err(),
            Some(JournalError::InvalidScope)
        );
    }
    assert!(Scope::new(&"a".repeat(64), "launch-1", "request-1").is_ok());
}

#[test]
fn writer_rejects_open_or_oversized_streams_before_file_creation() {
    let dir = PrivateDir::new();
    let open = StreamBoundary::default();
    assert_eq!(
        store(dir.path(), scope(), &open),
        Err(JournalError::NotFinalized)
    );
    let mut oversized_text = StreamBoundary::default();
    oversized_text.push_delta(&"λ".repeat(2049));
    oversized_text.finish(Terminal::Success);
    let mut oversized_count = StreamBoundary::default();
    for _ in 0..128 {
        oversized_count.push_delta("x");
    }
    oversized_count.finish(Terminal::Success);
    for stream in [&oversized_text, &oversized_count] {
        assert_eq!(
            store(dir.path(), scope(), stream),
            Err(JournalError::InvalidSnapshot)
        );
    }
    assert!(!dir.journal().exists());

    let mut at_limit = StreamBoundary::default();
    for _ in 0..127 {
        at_limit.push_delta(&"λ".repeat(2048));
    }
    at_limit.finish(Terminal::Success);
    assert_eq!(store(dir.path(), scope(), &at_limit), Ok(()));
    assert!(replay(dir.path(), scope(), 127).unwrap() == [Event::Terminal(Terminal::Success)]);
    assert_eq!(replay(dir.path(), scope(), 0).unwrap().len(), 128);
}

#[test]
fn truncated_or_changed_file_returns_no_text_even_at_end_cursor() {
    let dir = PrivateDir::new();
    assert_eq!(store(dir.path(), scope(), &finished()), Ok(()));
    let mut original = fs::read(dir.journal()).unwrap();
    for len in 0..original.len() {
        assert!(fs::write(dir.journal(), &original[..len]).is_ok());
        assert_denied(&dir, scope(), 0, JournalError::InvalidSnapshot);
    }
    let text_index = original
        .windows(8)
        .position(|part| part == b"ordinary")
        .unwrap();
    original[text_index] = b'O';
    assert!(fs::write(dir.journal(), original).is_ok());
    for cursor in [0, 2] {
        assert_denied(&dir, scope(), cursor, JournalError::InvalidSnapshot);
    }
}

#[test]
fn invalid_framing_or_canary_is_denied_even_with_a_valid_checksum() {
    let dir = PrivateDir::new();
    assert_eq!(store(dir.path(), scope(), &finished()), Ok(()));
    let mut cross_record_canary = b"\x01\x0a\x00".to_vec();
    cross_record_canary.extend(&CANARY.as_bytes()[..10]);
    cross_record_canary.extend(b"\x01\x12\x00");
    cross_record_canary.extend(&CANARY.as_bytes()[10..]);
    cross_record_canary.push(2);
    for (count, records) in [
        (0, &b""[..]),
        (129, &b"\x02"[..]),
        (2, &b"\x01\x01\x00x"[..]),        // missing terminal
        (2, &b"\x02\x01\x01\x00x"[..]),    // text after terminal
        (2, &b"\x02\x03"[..]),             // duplicate terminal
        (1, &b"\x02\x00"[..]),             // trailing payload byte
        (1, &b"\x05"[..]),                 // unknown record tag
        (2, &b"\x01\x00\x00\x02"[..]),     // empty text
        (2, &b"\x01\x01\x00\xff\x02"[..]), // invalid UTF-8
        (2, &b"\x01\x01\x10\x02"[..]),     // oversized text
    ] {
        let mut malformed = header(count);
        malformed.extend(records);
        assert!(fs::write(dir.journal(), with_digest(malformed)).is_ok());
        assert_denied(&dir, scope(), 0, JournalError::InvalidSnapshot);
    }
    let mut malformed = header(3);
    malformed.extend(cross_record_canary);
    assert!(fs::write(dir.journal(), with_digest(malformed)).is_ok());
    for cursor in [0, 1, 3] {
        assert_denied(&dir, scope(), cursor, JournalError::InvalidSnapshot);
    }
    let mut unknown_version = header(1);
    unknown_version[3] = 2;
    unknown_version.push(2);
    assert!(fs::write(dir.journal(), with_digest(unknown_version)).is_ok());
    assert_denied(&dir, scope(), 0, JournalError::InvalidSnapshot);

    let oversized = fs::OpenOptions::new()
        .write(true)
        .open(dir.journal())
        .unwrap();
    assert!(oversized.set_len(1_048_576).is_ok());
    assert_denied(&dir, scope(), 0, JournalError::InvalidSnapshot);
}

#[test]
fn disposable_state_is_private_and_snapshot_cannot_be_replaced() {
    let dir = PrivateDir::new();
    assert_eq!(store(dir.path(), scope(), &finished()), Ok(()));
    assert_eq!(
        fs::metadata(dir.path()).unwrap().permissions().mode() & 0o7777,
        0o700
    );
    assert_eq!(
        fs::metadata(dir.journal()).unwrap().permissions().mode() & 0o7777,
        0o600
    );
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);

    let mut second = StreamBoundary::default();
    second.finish(Terminal::Failed);
    assert_eq!(
        store(dir.path(), scope(), &second),
        Err(JournalError::Storage)
    );
    assert!(replay(dir.path(), scope(), 1).unwrap() == [Event::Terminal(Terminal::Success)]);

    assert!(fs::set_permissions(dir.journal(), fs::Permissions::from_mode(0o640)).is_ok());
    assert_denied(&dir, scope(), 0, JournalError::Storage);
    assert!(fs::set_permissions(dir.journal(), fs::Permissions::from_mode(0o600)).is_ok());
    assert!(fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o750)).is_ok());
    assert_denied(&dir, scope(), 0, JournalError::Storage);

    let fresh = PrivateDir::new();
    assert!(fs::set_permissions(fresh.path(), fs::Permissions::from_mode(0o750)).is_ok());
    assert_eq!(
        store(fresh.path(), scope(), &second),
        Err(JournalError::Storage)
    );
    assert!(!fresh.journal().exists());
}

#[test]
fn rejects_symlink_and_non_regular_snapshot_paths() {
    let source = PrivateDir::new();
    let link = PrivateDir::new();
    assert_eq!(store(source.path(), scope(), &finished()), Ok(()));
    assert!(symlink(source.journal(), link.journal()).is_ok());
    assert_denied(&link, scope(), 0, JournalError::Storage);
    assert_eq!(
        store(link.path(), scope(), &finished()),
        Err(JournalError::Storage)
    );
    assert!(replay(source.path(), scope(), 1).unwrap() == [Event::Terminal(Terminal::Success)]);

    let alias = PrivateDir::new();
    assert!(symlink(source.path(), alias.path().join("alias")).is_ok());
    assert_eq!(
        replay(&alias.path().join("alias"), scope(), 0).err(),
        Some(JournalError::Storage)
    );

    let non_regular = PrivateDir::new();
    assert!(fs::create_dir(non_regular.journal()).is_ok());
    assert_denied(&non_regular, scope(), 0, JournalError::Storage);
}

#[test]
fn rejects_hard_linked_snapshot_under_both_names() {
    let source = PrivateDir::new();
    let alias = PrivateDir::new();
    assert_eq!(store(source.path(), scope(), &finished()), Ok(()));
    assert!(fs::hard_link(source.journal(), alias.journal()).is_ok());
    assert_denied(&source, scope(), 0, JournalError::Storage);
    assert_denied(&alias, scope(), 0, JournalError::Storage);
    assert!(fs::remove_file(alias.journal()).is_ok());
    assert!(replay(source.path(), scope(), 1).unwrap() == [Event::Terminal(Terminal::Success)]);
}
