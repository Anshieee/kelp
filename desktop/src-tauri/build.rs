#[cfg(feature = "local-qualification")]
mod qualification_profile {
    //! Build-time envelope checks for the pinned local-qualification profile.
    //!
    //! This helper deliberately validates only the frozen framing: the magic,
    //! four big-endian `u16` record lengths, the exact total, and no trailing
    //! bytes. Semantic validation (CA policy, key shape, TLS use) belongs to the
    //! separately reviewed runtime profile slice; accepting a frame here is not a
    //! TLS or trust proof.
    //!
    //! The module is compiled into `build.rs` only; it has no dependencies and
    //! keeps framing separate from the file, digest, and `OUT_DIR` handling.

    /// Exact build-profile magic.
    pub const MAGIC: [u8; 8] = *b"KELPQP1\0";
    /// Magic followed by four big-endian `u16` record lengths.
    pub const HEADER_BYTES: usize = MAGIC.len() + 4 * 2;
    /// Hard upper bound for the whole profile blob.
    ///
    /// This is `16 KiB` CA DER + `256` byte kid + `1024` byte RSA modulus +
    /// `4` byte RSA exponent + the 16-byte header, matching the reviewed profile
    /// bounds. The build reader reads at most this many bytes plus one sentinel.
    pub const MAX_PROFILE_BYTES: usize = 16 * 1024 + 256 + 1024 + 4 + HEADER_BYTES;

    /// Fixed, payload-free framing refusal.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum ProfileShapeError {
        /// The blob is larger than [`MAX_PROFILE_BYTES`].
        Oversized,
        /// The blob is shorter than the header or does not start with [`MAGIC`].
        InvalidMagic,
        /// The four declared lengths do not account for every input byte.
        InvalidLength,
    }

    impl ProfileShapeError {
        /// Stable, non-secret code suitable for build-script errors.
        pub const fn code(self) -> &'static str {
            match self {
                Self::Oversized => "qualification_profile_oversized",
                Self::InvalidMagic => "qualification_profile_invalid_magic",
                Self::InvalidLength => "qualification_profile_invalid_length",
            }
        }
    }

    /// Validate the envelope only.
    ///
    /// A successful result proves the magic and the declared record boundaries
    /// exactly consume the input. It does not prove any record content is a valid
    /// CA, key, or profile.
    pub fn validate_profile(bytes: &[u8]) -> Result<(), ProfileShapeError> {
        if bytes.len() > MAX_PROFILE_BYTES {
            return Err(ProfileShapeError::Oversized);
        }
        if bytes.len() < HEADER_BYTES || bytes[..MAGIC.len()] != MAGIC {
            return Err(ProfileShapeError::InvalidMagic);
        }

        let mut expected = HEADER_BYTES;
        for index in 0..4 {
            let offset = MAGIC.len() + index * 2;
            let declared = u16::from_be_bytes([bytes[offset], bytes[offset + 1]]);
            expected = expected
                .checked_add(usize::from(declared))
                .ok_or(ProfileShapeError::InvalidLength)?;
        }
        if expected != bytes.len() {
            return Err(ProfileShapeError::InvalidLength);
        }
        Ok(())
    }
}

#[cfg(feature = "local-qualification")]
use std::io::{Read, Write};
#[cfg(feature = "local-qualification")]
use std::path::{Path, PathBuf};

fn main() {
    const BUNDLE_PIN: &str = "KELP_BUNDLED_RUNTIME_MANIFEST_SHA256";
    const PROFILE_FILE: &str = "KELP_QUALIFICATION_PROFILE_FILE";
    const PROFILE_SHA256: &str = "KELP_QUALIFICATION_PROFILE_SHA256";
    #[cfg(feature = "local-qualification")]
    const PROFILE_ARTIFACT: &str = "kelp-qualification-profile.bin";

    println!("cargo:rerun-if-env-changed={BUNDLE_PIN}");
    println!("cargo:rerun-if-env-changed={PROFILE_FILE}");
    println!("cargo:rerun-if-env-changed={PROFILE_SHA256}");

    let bundled_runtime = std::env::var_os("CARGO_FEATURE_BUNDLED_RUNTIME").is_some();
    let local_qualification = std::env::var_os("CARGO_FEATURE_LOCAL_QUALIFICATION").is_some();
    if local_qualification {
        assert!(
            std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("linux")
                && std::env::var("CARGO_CFG_TARGET_ARCH").as_deref() == Ok("x86_64"),
            "local-qualification requires Linux x86-64"
        );
        assert!(
            bundled_runtime,
            "local-qualification requires the explicit bundled-runtime feature"
        );
    }
    if bundled_runtime {
        assert!(
            std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("linux")
                && std::env::var("CARGO_CFG_TARGET_ARCH").as_deref() == Ok("x86_64"),
            "bundled-runtime requires Linux x86-64"
        );
        assert!(
            std::env::var_os("CARGO_FEATURE_LOCAL_DEV").is_none(),
            "bundled-runtime and local-dev are mutually exclusive"
        );
        let pin = std::env::var(BUNDLE_PIN).unwrap_or_default();
        assert!(
            pin.len() == 64
                && pin
                    .bytes()
                    .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)),
            "{BUNDLE_PIN} must be a lowercase SHA-256 digest at build time"
        );
        println!("cargo:rustc-env={BUNDLE_PIN}={pin}");
    }
    #[cfg(feature = "local-qualification")]
    if local_qualification {
        inject_qualification_profile(PROFILE_FILE, PROFILE_SHA256, PROFILE_ARTIFACT);
        link_qualification_profile_sources();
    }
    tauri_build::build();
}

/// Refuse with a fixed message that never contains a path, digest, or blob.
#[cfg(feature = "local-qualification")]
fn refuse(message: &'static str) -> ! {
    panic!("{message}");
}

/// Authenticate one caller-supplied public profile file and publish exactly
/// those bytes into Cargo's `OUT_DIR`.
///
/// This runs only for the private `local-qualification` feature. It emits no
/// `rustc-env` runtime path and there is no fallback or runtime environment
/// trust: the only product-visible result is the bounded `OUT_DIR` artifact
/// that the gated module embeds with `include_bytes!`.
#[cfg(feature = "local-qualification")]
fn inject_qualification_profile(
    file_env: &'static str,
    sha256_env: &'static str,
    artifact_name: &'static str,
) {
    let Some(file_value) = std::env::var_os(file_env) else {
        refuse("KELP_QUALIFICATION_PROFILE_FILE and KELP_QUALIFICATION_PROFILE_SHA256 must both be set for local-qualification");
    };
    let Some(sha256_value) = std::env::var_os(sha256_env) else {
        refuse("KELP_QUALIFICATION_PROFILE_FILE and KELP_QUALIFICATION_PROFILE_SHA256 must both be set for local-qualification");
    };
    let file_text = file_value
        .into_string()
        .unwrap_or_else(|_| refuse("qualification profile path must be UTF-8"));
    let sha256_text = sha256_value
        .into_string()
        .unwrap_or_else(|_| refuse("qualification profile SHA-256 pin must be UTF-8"));

    // A Cargo `rerun-if-changed` value is the rest of a stdout line. A control
    // character (including a newline) could splice in another directive, so
    // refuse such paths instead of echoing them.
    if file_text.is_empty() || file_text.bytes().any(|byte| byte < 0x20 || byte == 0x7f) {
        refuse("qualification profile path must be a non-empty path without control characters");
    }
    let path = PathBuf::from(&file_text);
    if !path.is_absolute() {
        refuse("qualification profile path must be absolute");
    }

    let expected = parse_sha256_pin(&sha256_text);

    // Safe: the path is absolute UTF-8 without ASCII control characters, so
    // this cannot inject a second Cargo directive.
    println!("cargo:rerun-if-changed={file_text}");

    let bytes = read_bounded_regular_file(&path);
    let actual = ring::digest::digest(&ring::digest::SHA256, &bytes);
    if actual.as_ref() != expected.as_slice() {
        refuse("qualification profile bytes do not match KELP_QUALIFICATION_PROFILE_SHA256");
    }
    qualification_profile::validate_profile(&bytes).unwrap_or_else(|error| refuse(error.code()));
    publish_profile(artifact_name, &bytes);
}

/// Parse exactly one lowercase 64-character SHA-256 digest.
#[cfg(feature = "local-qualification")]
fn parse_sha256_pin(text: &str) -> [u8; 32] {
    parse_literal_digest(
        text,
        "KELP_QUALIFICATION_PROFILE_SHA256 must be a lowercase SHA-256 digest",
    )
}

/// Parse one literal 64-character lowercase SHA-256 digest, refusing with a
/// fixed caller-supplied message.
#[cfg(feature = "local-qualification")]
fn parse_literal_digest(text: &str, message: &'static str) -> [u8; 32] {
    if text.len() != 64
        || !text
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    {
        refuse(message);
    }
    let mut digest = [0u8; 32];
    for (index, slot) in digest.iter_mut().enumerate() {
        let high = hex_nibble(text.as_bytes()[index * 2], message);
        let low = hex_nibble(text.as_bytes()[index * 2 + 1], message);
        *slot = (high << 4) | low;
    }
    digest
}

#[cfg(feature = "local-qualification")]
fn hex_nibble(byte: u8, message: &'static str) -> u8 {
    match byte {
        b'0'..=b'9' => byte - b'0',
        b'a'..=b'f' => byte - b'a' + 10,
        _ => refuse(message),
    }
}

/// Read one regular file under [`qualification_profile::MAX_PROFILE_BYTES`],
/// plus one sentinel byte, so an oversized file never causes an unbounded
/// allocation or read.
#[cfg(feature = "local-qualification")]
fn read_bounded_regular_file(path: &Path) -> Vec<u8> {
    let metadata = std::fs::symlink_metadata(path)
        .unwrap_or_else(|_| refuse("qualification profile path is not a readable regular file"));
    if !metadata.file_type().is_file() {
        refuse("qualification profile path must be a regular file, not a symlink or special file");
    }
    if metadata.len() > qualification_profile::MAX_PROFILE_BYTES as u64 {
        refuse("qualification profile file exceeds the 17684-byte limit");
    }

    let file = std::fs::File::open(path)
        .unwrap_or_else(|_| refuse("qualification profile path is not a readable regular file"));
    let limit = (qualification_profile::MAX_PROFILE_BYTES + 1) as u64;
    let mut bytes = Vec::with_capacity(qualification_profile::MAX_PROFILE_BYTES + 1);
    file.take(limit)
        .read_to_end(&mut bytes)
        .unwrap_or_else(|_| refuse("qualification profile file could not be read"));
    if bytes.len() > qualification_profile::MAX_PROFILE_BYTES {
        refuse("qualification profile file exceeds the 17684-byte limit");
    }
    bytes
}

/// Publish exactly the authenticated bytes into Cargo's private `OUT_DIR`.
///
/// `OUT_DIR` is a Cargo-owned per-build directory, not runtime input. The
/// bytes are staged in a temporary file and renamed into place so a reader
/// can never observe a partial artifact.
#[cfg(feature = "local-qualification")]
fn publish_profile(artifact_name: &'static str, bytes: &[u8]) {
    let out_dir = std::env::var_os("OUT_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| refuse("Cargo OUT_DIR is unavailable"));
    let artifact_path = out_dir.join(artifact_name);
    let staging_path = out_dir.join(format!(".{artifact_name}.{}.tmp", std::process::id()));

    let mut staging = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(&staging_path)
        .unwrap_or_else(|_| refuse("qualification profile staging file could not be created"));
    staging
        .write_all(bytes)
        .unwrap_or_else(|_| refuse("qualification profile staging file could not be written"));
    staging
        .sync_all()
        .unwrap_or_else(|_| refuse("qualification profile staging file could not be synced"));
    drop(staging);
    std::fs::rename(&staging_path, &artifact_path)
        .unwrap_or_else(|_| refuse("qualification profile artifact could not be published"));
}

// ---------------------------------------------------------------------------
// Deterministic local-qualification source composition
// ---------------------------------------------------------------------------
//
// The frozen `profile.rs` keeps its pinned client, request builder, and
// `GATEWAY_ORIGIN` private. The frozen `gateway_client.rs` was reviewed against
// exactly that surface: it imports `super::{GATEWAY_ORIGIN, ...}` and reaches
// `QualificationProfile::build_request` and the private `profile.client` field,
// so it is only compilable as a lexical child of `profile`. Because the
// product `profile.rs` is byte-frozen, this opt-in build composes the reviewed
// bytes in Cargo's private `OUT_DIR` instead of editing any product source:
//
// * `profile.rs`             = frozen `profile.rs` bytes + the exact reviewed
//                              Gate 2 private-child tail (one pinned total);
// * `profile_issuer.rs`      = byte-identical copy of the frozen child;
// * `gateway_client.rs`      = byte-identical copy of the frozen child;
// * `../kelp-qualification-link.rs` = one `#[path] mod profile;` declaration
//                              whose target is this private absolute
//                              `OUT_DIR` directory.
//
// `src/local_qualification/mod.rs` pulls the declaration in with `include!`,
// so the module stays lexically `crate::local_qualification::profile` with the
// same private fields and no widened builder/client visibility. Nothing is
// generated for any other feature combination, no runtime path or environment
// value is published, and every input plus the composed result is checked
// against a literal reviewed digest. A mismatch is a fixed build refusal; the
// build never falls back to the product sources or a partial artifact.

/// Exact reviewed Gate 2 tail appended below the frozen `profile.rs` bytes.
///
/// This is the same byte sequence the sealed composed-launcher proof appends to
/// its scratch-only copy. The frozen prefix plus this tail must hash to
/// [`COMPOSED_PROFILE_SHA256`].
#[cfg(feature = "local-qualification")]
const GATEWAY_CLIENT_TAIL: &str = concat!(
    "\n#[path = \"gateway_client.rs\"]\n",
    "mod gateway_client;\n",
    "pub(crate) use self::gateway_client::{\n",
    "    bootstrap, prepare_gateway_issuer, ChatStreamItem, GatewayChatBody, GatewayChatStream,\n",
    "    GatewayClientError, GatewaySession, InferenceRequestId,\n",
    "};\n",
);

/// Literal reviewed SHA-256 of the frozen `profile.rs` bytes.
#[cfg(feature = "local-qualification")]
const PROFILE_SOURCE_SHA256: &str =
    "c1609ae3da9302032623ea42b383b74fd76e93998106e3ef527f423302dffcb8";
/// Literal reviewed SHA-256 of the frozen `profile_issuer.rs` child.
#[cfg(feature = "local-qualification")]
const PROFILE_ISSUER_SOURCE_SHA256: &str =
    "2f539e8d51ed29dfaae27df92e26ac5a8fdce8392fdaee48c4f983a15b04293d";
/// Literal reviewed SHA-256 of the frozen `gateway_client.rs` child.
#[cfg(feature = "local-qualification")]
const GATEWAY_CLIENT_SOURCE_SHA256: &str =
    "b92643c1672f1bd36c2be7d9b20d0372778b03283d6c1e2dfaf3ea3caee58107";
/// Literal reviewed SHA-256 of the composed `profile.rs` (prefix + tail).
#[cfg(feature = "local-qualification")]
const COMPOSED_PROFILE_SHA256: &str =
    "23b75bf8a1ea4304a306fcb161731c2faa175ebaec4cab54d68e8741cfd55f59";

/// Fixed package-relative path of the frozen profile source.
#[cfg(feature = "local-qualification")]
const PROFILE_SOURCE: &str = "src/local_qualification/profile.rs";
/// Fixed package-relative path of the frozen profile child.
#[cfg(feature = "local-qualification")]
const PROFILE_ISSUER_SOURCE: &str = "src/local_qualification/profile_issuer.rs";
/// Fixed package-relative path of the frozen gateway client child.
#[cfg(feature = "local-qualification")]
const GATEWAY_CLIENT_SOURCE: &str = "src/local_qualification/gateway_client.rs";

/// Private directory inside `OUT_DIR` holding the composed module sources.
#[cfg(feature = "local-qualification")]
const LINK_DIRECTORY: &str = "kelp-qualification-link";
/// Generated module declaration imported by `local_qualification/mod.rs`.
#[cfg(feature = "local-qualification")]
const LINK_DECLARATION: &str = "kelp-qualification-link.rs";
/// Upper bound for one composed qualification source file.
///
/// The largest frozen source is well below this; the bound exists so a
/// corrupted or swapped file can never cause an unbounded read or allocation.
#[cfg(feature = "local-qualification")]
const MAX_QUALIFICATION_SOURCE_BYTES: usize = 2 * 1024 * 1024;

/// Compose the reviewed sources into `OUT_DIR` and authenticate every byte.
#[cfg(feature = "local-qualification")]
fn link_qualification_profile_sources() {
    let profile = authenticate_qualification_source(PROFILE_SOURCE, PROFILE_SOURCE_SHA256);
    let profile_issuer =
        authenticate_qualification_source(PROFILE_ISSUER_SOURCE, PROFILE_ISSUER_SOURCE_SHA256);
    let gateway_client =
        authenticate_qualification_source(GATEWAY_CLIENT_SOURCE, GATEWAY_CLIENT_SOURCE_SHA256);

    // The composed source must be exactly the frozen prefix plus the reviewed
    // Gate 2 tail. Checking the total digest refuses any prefix or tail drift,
    // including an accidental product edit to `profile.rs`.
    let mut composed = profile;
    composed.extend_from_slice(GATEWAY_CLIENT_TAIL.as_bytes());
    let composed_expected = parse_literal_digest(
        COMPOSED_PROFILE_SHA256,
        "composed qualification profile pin must be a lowercase SHA-256 digest",
    );
    if ring::digest::digest(&ring::digest::SHA256, &composed).as_ref()
        != composed_expected.as_slice()
    {
        refuse("composed qualification profile bytes do not match the reviewed Gate 2 digest");
    }

    let out_dir = std::env::var_os("OUT_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| refuse("Cargo OUT_DIR is unavailable"));
    if !out_dir.is_absolute() {
        refuse("Cargo OUT_DIR must be an absolute private build path");
    }
    let link_dir = out_dir.join(LINK_DIRECTORY);
    let profile_path = link_dir.join("profile.rs");
    let profile_path_text = profile_path
        .to_str()
        .unwrap_or_else(|| refuse("Cargo OUT_DIR must be a UTF-8 path"));

    // `Debug` for `str` renders one valid Rust string literal and escapes
    // quotes, backslashes, and control characters, so the absolute private
    // `OUT_DIR` path cannot escape the `#[path = ...]` attribute it feeds.
    let path_literal = format!("{profile_path_text:?}");
    let declaration = format!(
        "// Generated by build.rs for the private local-qualification opt-in. Do not edit.\n\
         //\n\
         // `profile` is the frozen reviewed `profile.rs` bytes plus the exact reviewed\n\
         // Gate 2 private-child tail, so `profile::gateway_client` is a lexical child\n\
         // with access to the pinned client and `GATEWAY_ORIGIN`. No runtime path or\n\
         // environment value is added.\n\
         #[allow(dead_code)]\n\
         #[path = {path_literal}]\n\
         mod profile;\n"
    );

    publish_generated_file(&profile_path, &composed);
    publish_generated_file(&link_dir.join("profile_issuer.rs"), &profile_issuer);
    publish_generated_file(&link_dir.join("gateway_client.rs"), &gateway_client);
    // The declaration is published last so a reader can never observe it
    // pointing at sources that were not fully written.
    publish_generated_file(&out_dir.join(LINK_DECLARATION), declaration.as_bytes());
}

/// Authenticate one frozen product source against its literal reviewed digest.
///
/// The path is a fixed package-relative literal, never caller input, and the
/// matching `rerun-if-changed` keeps Cargo's normal change tracking in charge
/// of rebuilds.
#[cfg(feature = "local-qualification")]
fn authenticate_qualification_source(relative: &'static str, sha256: &'static str) -> Vec<u8> {
    println!("cargo:rerun-if-changed={relative}");
    let manifest = std::env::var_os("CARGO_MANIFEST_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| refuse("Cargo manifest directory is unavailable"));
    let bytes = read_bounded_qualification_source(&manifest.join(relative));
    let expected = parse_literal_digest(
        sha256,
        "qualification source pin must be a lowercase SHA-256 digest",
    );
    if ring::digest::digest(&ring::digest::SHA256, &bytes).as_ref() != expected.as_slice() {
        refuse("qualification source bytes do not match the reviewed literal SHA-256 pin");
    }
    bytes
}

/// Read one regular file under [`MAX_QUALIFICATION_SOURCE_BYTES`], plus one
/// sentinel byte, refusing symlinks and special files.
#[cfg(feature = "local-qualification")]
fn read_bounded_qualification_source(path: &Path) -> Vec<u8> {
    let metadata = std::fs::symlink_metadata(path)
        .unwrap_or_else(|_| refuse("qualification source path is not a readable regular file"));
    if !metadata.file_type().is_file() {
        refuse("qualification source path must be a regular file, not a symlink or special file");
    }
    if metadata.len() > MAX_QUALIFICATION_SOURCE_BYTES as u64 {
        refuse("qualification source exceeds the 2097152-byte limit");
    }

    let file = std::fs::File::open(path)
        .unwrap_or_else(|_| refuse("qualification source path is not a readable regular file"));
    let mut bytes = Vec::with_capacity(metadata.len() as usize);
    file.take((MAX_QUALIFICATION_SOURCE_BYTES + 1) as u64)
        .read_to_end(&mut bytes)
        .unwrap_or_else(|_| refuse("qualification source file could not be read"));
    if bytes.len() > MAX_QUALIFICATION_SOURCE_BYTES {
        refuse("qualification source exceeds the 2097152-byte limit");
    }
    bytes
}

/// Write one generated source through a same-directory staging file and an
/// atomic rename, so a partial file is never observable and a failed write
/// leaves no declaration behind.
#[cfg(feature = "local-qualification")]
fn publish_generated_file(path: &Path, bytes: &[u8]) {
    let directory = path
        .parent()
        .unwrap_or_else(|| refuse("generated qualification path has no parent directory"));
    std::fs::create_dir_all(directory)
        .unwrap_or_else(|_| refuse("qualification link directory could not be created"));
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_else(|| refuse("generated qualification file name must be UTF-8"));
    let staging_path = directory.join(format!(".{name}.{}.tmp", std::process::id()));

    let mut staging = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(&staging_path)
        .unwrap_or_else(|_| refuse("qualification source staging file could not be created"));
    staging
        .write_all(bytes)
        .unwrap_or_else(|_| refuse("qualification source staging file could not be written"));
    staging
        .sync_all()
        .unwrap_or_else(|_| refuse("qualification source staging file could not be synced"));
    drop(staging);
    std::fs::rename(&staging_path, path)
        .unwrap_or_else(|_| refuse("qualification source artifact could not be published"));
}
