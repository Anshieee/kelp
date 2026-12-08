//! Build-time pinned trust profile for the local qualification preview.
//!
//! This module is inert linkage only: it parses one build-embedded blob into
//! the reviewed [`qualification_token_profile::PinnedSigningKey`] and one
//! dedicated `reqwest` client whose sole TLS root is the CA in that blob. It
//! performs no I/O of its own, opens no listener, launches no browser, starts
//! no callback flow, reads no environment variable, opens no file, issues no
//! discovery request, fetches no JWKS, exchanges no token, sends no gateway
//! call, and contains no release or production trust. The future call site is
//! expected to be exactly
//! `include_bytes!` of a reviewed, non-secret build-profile asset; there is
//! deliberately no constructor that accepts a path, `Path`, `&OsStr`, or
//! runtime configuration.
//!
//! # Frozen blob layout
//!
//! The format is little more than a length-prefixed tuple and is frozen for
//! the next build step:
//!
//! ```text
//! offset  size            field
//! 0       8               magic, exactly b"KELPQP1\0"
//! 8       2               ca_der length, unsigned big-endian u16
//! 10      2               kid length, unsigned big-endian u16
//! 12      2               rsa_n length, unsigned big-endian u16
//! 14      2               rsa_e length, unsigned big-endian u16
//! 16      ca_der length   one DER X.509 CA certificate (ASN.1 SEQUENCE)
//! ...     kid length      key id, canonical printable ASCII protocol value
//! ...     rsa_n length    unsigned big-endian RSA modulus, no leading zero
//! ...     rsa_e length    unsigned big-endian RSA exponent, no leading zero
//! ```
//!
//! The four declared fields are concatenated with no padding, and their
//! lengths plus the 16-byte header must equal the input length exactly: a
//! single trailing byte is refused. The CA field must be one complete DER
//! document whose outer `SEQUENCE` tag and canonical length octets consume the
//! whole field, and `reqwest`/`rustls` must accept it as a trust anchor when
//! the client is built.
//!
//! # Trust and transport posture
//!
//! * Exactly one root: [`reqwest::ClientBuilder::tls_built_in_root_certs`] is
//!   disabled and the blob CA is the only certificate added, so there is no
//!   ambient system, webpki, or proxy trust.
//! * HTTPS only, HTTP/1 only, no redirects, no retries, no proxy, no
//!   decompression, and no key logging. The 3 s connect and 12 s overall
//!   client deadlines are deliberately looser than the gateway's frozen 8 s
//!   sink-stream deadline so the server's typed timeout is observable instead
//!   of being pre-empted by a client abort.
//! * `kelp-issuer.test` and `kelp-gateway.test` resolve only to `127.0.0.1`
//!   on their fixed ports, and the client binds its local socket to loopback,
//!   so ambient DNS can neither retarget nor exfiltrate these requests.
//! * No `Client` or `RequestBuilder` is exported and no send/execute helper
//!   exists. Requests can only be constructed from one [`FixedEndpoint`]
//!   variant, whose method, origin, and path are compile-time constants; the
//!   private client is never returned, so an arbitrary outbound domain,
//!   method, path, query, fragment, or `Host` is unreachable through this
//!   module's API.
//!
//! # Certificate validation boundary
//!
//! At runtime this module checks only that the CA field is one canonical DER
//! `Certificate` frame and that `reqwest`/`rustls` accepts that exact DER as a
//! trust anchor. It is deliberately **not** a CA policy validator: it does not
//! parse X.509 fields, check `basicConstraints`, `keyUsage`, validity,
//! self-signature, or the RSA/SHA-256 shape here, and it links no X.509
//! dependency. The sealed profile generator performs those checks out of band
//! over the same bytes (RSA/SHA-256, CA constraints including `CA:TRUE` and
//! `keyCertSign`, current validity, strict self-signature) before it hashes
//! and embeds the exact DER blob. The runtime therefore takes policy from the
//! build hash and uses rustls only to reject bytes that are not a usable root.

#![forbid(unsafe_code)]

use std::fmt;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::time::Duration;

use qualification_token_profile::{KeyError, PinnedSigningKey};

/// Exact build-profile magic.
const MAGIC: [u8; 8] = *b"KELPQP1\0";
/// Magic followed by four big-endian `u16` field lengths.
const HEADER_BYTES: usize = MAGIC.len() + 4 * 2;

/// Upper bound for the single DER CA document.
const MAX_CA_DER_BYTES: usize = 16 * 1024;
/// Upper bound for the `kid`, matching the reviewed key validator.
const MAX_KID_BYTES: usize = 256;
/// Smallest accepted RSA modulus, matching `ring`'s 2048-bit floor.
const MIN_MODULUS_BYTES: usize = 256;
/// Largest accepted RSA modulus, matching `ring`'s 8192-bit ceiling.
const MAX_MODULUS_BYTES: usize = 1024;
/// Smallest accepted RSA exponent encoding.
const MIN_EXPONENT_BYTES: usize = 1;
/// Largest accepted RSA exponent encoding (`2^32 - 1`).
const MAX_EXPONENT_BYTES: usize = 4;

/// Pinned qualification issuer host.
const ISSUER_HOST: &str = "kelp-issuer.test";
/// Pinned qualification issuer TCP port.
const ISSUER_PORT: u16 = 18_443;
/// Pinned qualification gateway host.
const GATEWAY_HOST: &str = "kelp-gateway.test";
/// Pinned qualification gateway TCP port.
const GATEWAY_PORT: u16 = 19_443;
/// Exact pinned issuer origin (no trailing slash).
const ISSUER_ORIGIN: &str = "https://kelp-issuer.test:18443";
/// Exact pinned gateway origin (no trailing slash).
const GATEWAY_ORIGIN: &str = "https://kelp-gateway.test:19443";

/// OIDC discovery document below the pinned realm.
const ISSUER_DISCOVERY_PATH: &str =
    "/realms/kelp-preview-qualification/.well-known/openid-configuration";
/// Pinned JWKS document below the pinned realm.
const ISSUER_JWKS_PATH: &str = "/realms/kelp-preview-qualification/protocol/openid-connect/certs";
/// Authorization-code token exchange below the pinned realm.
const ISSUER_TOKEN_PATH: &str = "/realms/kelp-preview-qualification/protocol/openid-connect/token";
/// Sole gateway session bootstrap.
const GATEWAY_BOOTSTRAP_PATH: &str = "/desktop/v1/session";
/// Gateway eligibility/status read.
const GATEWAY_ACCESS_PATH: &str = "/desktop/v1/access";
/// Gateway text-consent acceptance.
const GATEWAY_CONSENT_PATH: &str = "/desktop/v1/consent/text";
/// Gateway one-shot inference stream.
const GATEWAY_INFERENCE_PATH: &str = "/desktop/v1/inference/chat";
/// Gateway self-revocation.
const GATEWAY_REVOKE_PATH: &str = "/desktop/v1/session/revoke";

/// Bound for establishing the TCP/TLS connection.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
/// Bound for the whole request including response body streaming.
///
/// This is intentionally 12 s, four seconds above the gateway's frozen 8 s
/// sink-stream deadline. The client must not abort first: the server's bound
/// produces a typed terminal or error the caller can observe, whereas a
/// client-side timeout would discard a response the server still considers
/// live. Do not tighten this to 8 s without changing that contract.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(12);

/// Fixed, payload-free profile refusal.
///
/// No variant carries blob bytes, DER content, key material, identifiers, or
/// URLs, and neither `Display` nor `Debug` renders any.
#[derive(Clone, Copy, PartialEq, Eq)]
// The shared `Invalid` prefix is the point: every code maps one-to-one onto a
// fixed, payload-free refusal class.
#[allow(clippy::enum_variant_names)]
pub(crate) enum ProfileError {
    /// The input does not start with the exact build-profile magic.
    InvalidMagic,
    /// The declared field lengths do not describe the input exactly, or an
    /// encoded length is unusable.
    InvalidLength,
    /// The CA field is not one canonical, complete DER document, or
    /// `reqwest::Certificate::from_der` refused it in a TLS backend that parses
    /// eagerly. Under the pinned rustls backend the DER is copied here and the
    /// root-store parse happens while the client is built, so a
    /// syntactically framed but unusable certificate is reported as
    /// [`ProfileError::InvalidClient`].
    InvalidCertificate,
    /// The `kid` is empty, too long, or not a printable ASCII protocol value.
    InvalidKid,
    /// The modulus is out of range, has a leading zero, or falls below the
    /// reviewed RSA shape checks.
    InvalidModulus,
    /// The exponent is out of range, has a leading zero, or falls below the
    /// reviewed RSA shape checks.
    InvalidExponent,
    /// A compiled fixed endpoint did not assemble into a valid absolute URL.
    /// This cannot occur for the reviewed constants; it is a fixed refusal
    /// rather than a panic.
    InvalidEndpoint,
    /// The dedicated client could not be built. Under rustls this includes a
    /// root-store parse refusal for a framed but unusable DER certificate, as
    /// well as any other client-construction failure.
    InvalidClient,
}

impl ProfileError {
    /// Stable, non-secret code suitable for logs.
    pub(crate) const fn code(self) -> &'static str {
        match self {
            Self::InvalidMagic => "invalid_profile_magic",
            Self::InvalidLength => "invalid_profile_length",
            Self::InvalidCertificate => "invalid_profile_certificate",
            Self::InvalidKid => "invalid_profile_kid",
            Self::InvalidModulus => "invalid_profile_modulus",
            Self::InvalidExponent => "invalid_profile_exponent",
            Self::InvalidEndpoint => "invalid_profile_endpoint",
            Self::InvalidClient => "invalid_profile_client",
        }
    }
}

impl fmt::Display for ProfileError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.code())
    }
}

impl fmt::Debug for ProfileError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "ProfileError({})", self.code())
    }
}

impl std::error::Error for ProfileError {}

/// The two origins a qualification profile may ever contact.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FixedRoute {
    /// The local OIDC issuer.
    Issuer,
    /// The local qualification gateway.
    Gateway,
}

impl FixedRoute {
    const fn origin(self) -> &'static str {
        match self {
            Self::Issuer => ISSUER_ORIGIN,
            Self::Gateway => GATEWAY_ORIGIN,
        }
    }
}

/// The closed set of fixed HTTP operations this profile can construct.
///
/// Variants carry no data: each maps to one compile-time origin, method, and
/// path. There is no variant, constructor, or setter that accepts a caller
/// URL, method, host, path, query, fragment, or header. Dynamic replay
/// (`GET /desktop/v1/inference/chat/{request_id}/events?after=<cursor>`) is
/// intentionally absent until a bounded parameterized operation is reviewed;
/// the fixed operations below carry no path segments from callers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FixedEndpoint {
    /// OIDC discovery document below the pinned realm.
    IssuerDiscovery,
    /// Pinned JWKS document below the pinned realm.
    IssuerJwks,
    /// Authorization-code token exchange below the pinned realm.
    IssuerToken,
    /// Sole gateway session bootstrap.
    GatewayBootstrap,
    /// Gateway eligibility/status read.
    GatewayAccess,
    /// Gateway text-consent acceptance.
    GatewayConsent,
    /// Gateway one-shot inference stream.
    GatewayInference,
    /// Gateway self-revocation.
    GatewayRevoke,
}

impl FixedEndpoint {
    const fn route(self) -> FixedRoute {
        match self {
            Self::IssuerDiscovery | Self::IssuerJwks | Self::IssuerToken => FixedRoute::Issuer,
            Self::GatewayBootstrap
            | Self::GatewayAccess
            | Self::GatewayConsent
            | Self::GatewayInference
            | Self::GatewayRevoke => FixedRoute::Gateway,
        }
    }

    const fn method(self) -> reqwest::Method {
        match self {
            Self::IssuerDiscovery | Self::IssuerJwks | Self::GatewayAccess => reqwest::Method::GET,
            Self::IssuerToken
            | Self::GatewayBootstrap
            | Self::GatewayConsent
            | Self::GatewayInference
            | Self::GatewayRevoke => reqwest::Method::POST,
        }
    }

    const fn path(self) -> &'static str {
        match self {
            Self::IssuerDiscovery => ISSUER_DISCOVERY_PATH,
            Self::IssuerJwks => ISSUER_JWKS_PATH,
            Self::IssuerToken => ISSUER_TOKEN_PATH,
            Self::GatewayBootstrap => GATEWAY_BOOTSTRAP_PATH,
            Self::GatewayAccess => GATEWAY_ACCESS_PATH,
            Self::GatewayConsent => GATEWAY_CONSENT_PATH,
            Self::GatewayInference => GATEWAY_INFERENCE_PATH,
            Self::GatewayRevoke => GATEWAY_REVOKE_PATH,
        }
    }
}

/// Parsed, build-pinned qualification trust profile.
///
/// The client is private, no send helper exists, and request construction
/// accepts only a [`FixedEndpoint`]. This module therefore exposes neither a
/// `Client` nor a `RequestBuilder` nor a caller-supplied URL, method, path, or
/// `Host`.
pub(crate) struct QualificationProfile {
    signing_key: PinnedSigningKey,
    /// Exact canonical public RSA modulus bytes from the parsed blob.
    ///
    /// Retained independently of [`PinnedSigningKey`] (which exposes only the
    /// `kid`) so the typed issuer preflight can compare the one eligible JWKS
    /// key byte-for-byte against this build pin.
    pinned_modulus: Vec<u8>,
    /// Exact canonical public RSA exponent bytes from the parsed blob.
    pinned_exponent: Vec<u8>,
    client: reqwest::Client,
    /// Retained only so tests can prove the CA field was bound byte-exactly.
    #[cfg(test)]
    root_certificate_der: Vec<u8>,
}

impl QualificationProfile {
    /// Parse one build-embedded profile blob.
    ///
    /// This is the only constructor. It accepts reviewed bytes handed in by a
    /// future `include_bytes!` call site; it never reads a file, environment
    /// variable, PEM bundle, symlink, or trust store.
    pub(crate) fn from_bytes(blob: &[u8]) -> Result<Self, ProfileError> {
        if blob.len() < HEADER_BYTES || blob[..MAGIC.len()] != MAGIC {
            return Err(ProfileError::InvalidMagic);
        }

        let mut lengths = [0usize; 4];
        let header = &blob[MAGIC.len()..HEADER_BYTES];
        for (index, slot) in lengths.iter_mut().enumerate() {
            let offset = index * 2;
            *slot = usize::from(u16::from_be_bytes([header[offset], header[offset + 1]]));
        }
        let [ca_len, kid_len, modulus_len, exponent_len] = lengths;

        let expected = HEADER_BYTES
            .checked_add(ca_len)
            .and_then(|total| total.checked_add(kid_len))
            .and_then(|total| total.checked_add(modulus_len))
            .and_then(|total| total.checked_add(exponent_len))
            .ok_or(ProfileError::InvalidLength)?;
        if expected != blob.len() {
            return Err(ProfileError::InvalidLength);
        }

        if ca_len == 0 || ca_len > MAX_CA_DER_BYTES {
            return Err(ProfileError::InvalidCertificate);
        }
        if kid_len == 0 || kid_len > MAX_KID_BYTES {
            return Err(ProfileError::InvalidKid);
        }
        if !(MIN_MODULUS_BYTES..=MAX_MODULUS_BYTES).contains(&modulus_len) {
            return Err(ProfileError::InvalidModulus);
        }
        if !(MIN_EXPONENT_BYTES..=MAX_EXPONENT_BYTES).contains(&exponent_len) {
            return Err(ProfileError::InvalidExponent);
        }

        let mut offset = HEADER_BYTES;
        let ca_der = &blob[offset..offset + ca_len];
        offset += ca_len;
        let kid = &blob[offset..offset + kid_len];
        offset += kid_len;
        let modulus = &blob[offset..offset + modulus_len];
        offset += modulus_len;
        let exponent = &blob[offset..offset + exponent_len];

        validate_ca_der(ca_der)?;

        let kid = std::str::from_utf8(kid).map_err(|_| ProfileError::InvalidKid)?;
        // The reviewed key validator again bounds the kid and rejects non
        // graphic ASCII; these checks only add the canonical/range rules the
        // blob format itself promises but the validator normalises away.
        if modulus[0] == 0 {
            return Err(ProfileError::InvalidModulus);
        }
        if exponent[0] == 0 {
            return Err(ProfileError::InvalidExponent);
        }
        let signing_key =
            PinnedSigningKey::new(kid, modulus, exponent).map_err(|error| match error {
                KeyError::InvalidKid => ProfileError::InvalidKid,
                KeyError::InvalidModulus => ProfileError::InvalidModulus,
                KeyError::InvalidExponent => ProfileError::InvalidExponent,
            })?;

        let client = build_pinned_client(ca_der)?;

        Ok(Self {
            signing_key,
            pinned_modulus: modulus.to_vec(),
            pinned_exponent: exponent.to_vec(),
            client,
            #[cfg(test)]
            root_certificate_der: ca_der.to_vec(),
        })
    }

    /// The immutable pinned RS256 verification key.
    pub(crate) fn signing_key(&self) -> &PinnedSigningKey {
        &self.signing_key
    }

    /// The exact canonical public RSA modulus bytes from the build profile.
    pub(crate) fn pinned_modulus(&self) -> &[u8] {
        &self.pinned_modulus
    }

    /// The exact canonical public RSA exponent bytes from the build profile.
    pub(crate) fn pinned_exponent(&self) -> &[u8] {
        &self.pinned_exponent
    }

    /// Build the one request for a fixed endpoint.
    ///
    /// Method, origin, and path come only from `endpoint`; no caller string or
    /// `Method` enters the URL. Nothing is sent here. `Client::request` creates
    /// a builder whose internal client clone is dropped by `build()`; only the
    /// owned `Request` survives, so the private client is never returned and
    /// the builder cannot be recovered. A future issuer or gateway layer adds a
    /// typed send operation in this module rather than exposing this helper or
    /// executing a caller-made `Request`.
    fn build_request(&self, endpoint: FixedEndpoint) -> Result<reqwest::Request, ProfileError> {
        let url = format!("{}{}", endpoint.route().origin(), endpoint.path());
        let url = reqwest::Url::parse(&url).map_err(|_| ProfileError::InvalidEndpoint)?;
        self.client
            .request(endpoint.method(), url)
            .build()
            .map_err(|_| ProfileError::InvalidClient)
    }
}

// The typed issuer transport is a private child module so it can use the
// private fixed request builder and pinned client above. It exposes only its
// typed preflight, prepared typestate, one-shot exchange, and verified-session
// value; no client, builder, method, URL, or request escapes it.
#[path = "profile_issuer.rs"]
mod profile_issuer;

// The parent integration link site consumes this typed surface; until then the
// re-export is intentionally present for the next reviewed wiring step.
#[allow(unused_imports)]
pub(crate) use profile_issuer::{
    prepare_issuer, IssuerTransportError, PreparedIssuer, VerifiedIssuerSession,
};

/// Accept exactly one DER `Certificate` and nothing else.
///
/// A certificate is `SEQUENCE { tbsCertificate SEQUENCE, ... }`, so the outer
/// tag must be `0x30`, its length octets must be definite and minimal, its
/// content must consume the whole input, and the first content byte must be
/// the `tbsCertificate` `0x30` tag. Anything larger than [`MAX_CA_DER_BYTES`]
/// was already refused before this point.
fn validate_ca_der(der: &[u8]) -> Result<(), ProfileError> {
    if der.len() < 2 || der[0] != 0x30 {
        return Err(ProfileError::InvalidCertificate);
    }

    let first = der[1];
    let (content_start, content_len) = if first < 0x80 {
        (2usize, usize::from(first))
    } else {
        if first == 0x80 {
            // Indefinite length is not valid DER.
            return Err(ProfileError::InvalidCertificate);
        }
        let count = usize::from(first & 0x7f);
        // A certificate bounded to 16 KiB can never need more than two
        // content-length octets.
        if count == 0 || count > 2 || der.len() < 2 + count {
            return Err(ProfileError::InvalidCertificate);
        }
        let mut value = 0usize;
        for &byte in &der[2..2 + count] {
            value = (value << 8) | usize::from(byte);
        }
        // Reject the long form where the short form is canonical, and reject
        // leading zero length octets.
        if value < 0x80 || der[2] == 0 {
            return Err(ProfileError::InvalidCertificate);
        }
        (2 + count, value)
    };

    if content_len == 0 || content_start.checked_add(content_len) != Some(der.len()) {
        return Err(ProfileError::InvalidCertificate);
    }
    if der[content_start] != 0x30 {
        return Err(ProfileError::InvalidCertificate);
    }
    Ok(())
}

/// Build the dedicated qualification client around one root certificate.
fn build_pinned_client(ca_der: &[u8]) -> Result<reqwest::Client, ProfileError> {
    let root =
        reqwest::Certificate::from_der(ca_der).map_err(|_| ProfileError::InvalidCertificate)?;
    let loopback = IpAddr::V4(Ipv4Addr::LOCALHOST);

    reqwest::Client::builder()
        // Pin the reviewed rustls backend even if another crate later unifies
        // reqwest's native-TLS feature.
        .use_rustls_tls()
        // No ambient trust: the blob CA is the only root.
        .tls_built_in_root_certs(false)
        .add_root_certificate(root)
        // Fixed local wire shape.
        .https_only(true)
        .http1_only()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .no_gzip()
        .no_brotli()
        .no_zstd()
        .no_deflate()
        .connect_timeout(CONNECT_TIMEOUT)
        .timeout(REQUEST_TIMEOUT)
        // Force the connection to originate and terminate on loopback.
        .local_address(loopback)
        .resolve(ISSUER_HOST, SocketAddr::new(loopback, ISSUER_PORT))
        .resolve(GATEWAY_HOST, SocketAddr::new(loopback, GATEWAY_PORT))
        .build()
        .map_err(|_| ProfileError::InvalidClient)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    use std::path::PathBuf;
    use std::process::{Command, Stdio};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::OnceLock;
    use std::time::{SystemTime, UNIX_EPOCH};

    const KID: &[u8] = b"kelp-qualification-test-signing-key";

    /// A fresh 2048-bit self-signed CA, generated only inside a private
    /// temporary directory. The private key is deleted with the directory and
    /// never enters the blob.
    fn synthetic_ca_der() -> &'static [u8] {
        static CA: OnceLock<Vec<u8>> = OnceLock::new();
        CA.get_or_init(|| {
            let dir = private_temp_dir();
            let key = dir.join("ca.key");
            let der = dir.join("ca.der");
            let status = Command::new("openssl")
                .args([
                    "req",
                    "-x509",
                    "-newkey",
                    "rsa:2048",
                    "-nodes",
                    "-sha256",
                    "-days",
                    "1",
                    "-subj",
                    "/CN=kelp-qualification-profile-test-ca",
                    "-addext",
                    "basicConstraints=critical,CA:TRUE",
                    "-addext",
                    "keyUsage=critical,keyCertSign,cRLSign",
                    "-keyout",
                ])
                .arg(&key)
                .arg("-outform")
                .arg("DER")
                .arg("-out")
                .arg(&der)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .expect("openssl must be available for the profile fixture");
            assert!(status.success(), "openssl failed to generate the test CA");

            let key_mode = fs::metadata(&key)
                .expect("key metadata")
                .permissions()
                .mode();
            assert_eq!(key_mode & 0o077, 0, "generated private key is not private");

            let bytes = fs::read(&der).expect("read generated CA DER");
            fs::remove_dir_all(&dir).expect("remove private fixture directory");
            bytes
        })
    }

    fn private_temp_dir() -> PathBuf {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let counter = COUNTER.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system clock after epoch")
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "kelp-profile-{}-{nanos}-{counter}",
            std::process::id()
        ));
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&path)
            .expect("create private fixture directory");
        path
    }

    fn blob(ca: &[u8], kid: &[u8], modulus: &[u8], exponent: &[u8]) -> Vec<u8> {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&MAGIC);
        for length in [ca.len(), kid.len(), modulus.len(), exponent.len()] {
            bytes.extend_from_slice(&(length as u16).to_be_bytes());
        }
        bytes.extend_from_slice(ca);
        bytes.extend_from_slice(kid);
        bytes.extend_from_slice(modulus);
        bytes.extend_from_slice(exponent);
        bytes
    }

    /// Canonical 2048-bit-ish odd modulus with a nonzero leading octet.
    fn modulus(len: usize) -> Vec<u8> {
        assert!(len >= MIN_MODULUS_BYTES);
        let mut bytes = vec![0xA5u8; len];
        bytes[0] = 0xC1;
        bytes[len - 1] = 0x01;
        bytes
    }

    fn exponent() -> Vec<u8> {
        vec![0x01, 0x00, 0x01]
    }

    fn valid_blob() -> Vec<u8> {
        blob(synthetic_ca_der(), KID, &modulus(256), &exponent())
    }

    fn error_for(ca: &[u8], kid: &[u8], n: &[u8], e: &[u8]) -> ProfileError {
        parse_error(&blob(ca, kid, n, e))
    }

    fn parse_error(bytes: &[u8]) -> ProfileError {
        QualificationProfile::from_bytes(bytes)
            .err()
            .expect("blob must be refused")
    }

    #[test]
    fn accepts_generated_ca_and_binds_exact_fields() {
        let ca = synthetic_ca_der();
        let key_bytes = modulus(256);
        let exponent_bytes = exponent();
        let blob = blob(ca, KID, &key_bytes, &exponent_bytes);

        let profile = QualificationProfile::from_bytes(&blob).expect("profile parses");
        assert_eq!(
            profile.signing_key().kid(),
            std::str::from_utf8(KID).unwrap()
        );
        // The independent issuer pin keeps the exact public components.
        assert_eq!(profile.pinned_modulus(), key_bytes.as_slice());
        assert_eq!(profile.pinned_exponent(), exponent_bytes.as_slice());
        assert_eq!(profile.root_certificate_der, ca);
        assert_eq!(
            profile.root_certificate_der,
            &blob[HEADER_BYTES..][..ca.len()]
        );

        // The header is exactly the magic followed by big-endian lengths.
        assert_eq!(&blob[..MAGIC.len()], b"KELPQP1\0");
        let declared: Vec<usize> = (0..4)
            .map(|index| {
                let offset = MAGIC.len() + index * 2;
                usize::from(u16::from_be_bytes([blob[offset], blob[offset + 1]]))
            })
            .collect();
        assert_eq!(
            declared,
            [ca.len(), KID.len(), key_bytes.len(), exponent_bytes.len()]
        );
    }

    #[test]
    fn accepts_boundary_key_lengths() {
        let ca = synthetic_ca_der();
        let cases: [(Vec<u8>, Vec<u8>); 4] = [
            (modulus(256), vec![0x03]),
            (modulus(256), vec![0x01, 0x00, 0x01]),
            (modulus(1024), vec![0x01, 0x00, 0x00, 0x01]),
            (modulus(1024), vec![0x03]),
        ];
        for (n, e) in cases {
            let blob = blob(ca, KID, &n, &e);
            QualificationProfile::from_bytes(&blob)
                .unwrap_or_else(|error| panic!("rejected {}-byte key: {error}", n.len()));
        }
    }

    #[test]
    fn binds_kid_field() {
        let ca = synthetic_ca_der();
        let first =
            QualificationProfile::from_bytes(&blob(ca, b"kid-one", &modulus(256), &exponent()))
                .expect("first profile");
        let second =
            QualificationProfile::from_bytes(&blob(ca, b"kid-two", &modulus(256), &exponent()))
                .expect("second profile");
        assert_eq!(first.signing_key().kid(), "kid-one");
        assert_eq!(second.signing_key().kid(), "kid-two");
    }

    #[test]
    fn rejects_bad_magic() {
        let mut good = valid_blob();
        for index in 0..MAGIC.len() {
            let mut mutated = good.clone();
            mutated[index] ^= 0x01;
            assert_eq!(
                parse_error(&mutated),
                ProfileError::InvalidMagic,
                "magic byte {index}"
            );
        }
        good.truncate(MAGIC.len() - 1);
        assert_eq!(parse_error(&good), ProfileError::InvalidMagic);
    }

    #[test]
    fn rejects_every_truncated_prefix() {
        let good = valid_blob();
        for end in 0..good.len() {
            let error = QualificationProfile::from_bytes(&good[..end])
                .err()
                .expect("prefix must be refused");
            assert!(
                matches!(
                    error,
                    ProfileError::InvalidMagic
                        | ProfileError::InvalidLength
                        | ProfileError::InvalidCertificate
                        | ProfileError::InvalidKid
                        | ProfileError::InvalidModulus
                        | ProfileError::InvalidExponent
                ),
                "unexpected error at prefix {end}: {error:?}"
            );
        }
        assert!(QualificationProfile::from_bytes(&good).is_ok());
    }

    #[test]
    fn rejects_trailing_bytes() {
        for suffix in [&b"X"[..], &b"\0"[..], &b"\n"[..]] {
            let mut blob = valid_blob();
            blob.extend_from_slice(suffix);
            assert_eq!(parse_error(&blob), ProfileError::InvalidLength);
        }
    }

    #[test]
    fn rejects_length_field_mutations() {
        let good = valid_blob();
        for field in 0..4 {
            for delta in [-1i32, 1i32] {
                let mut mutated = good.clone();
                let offset = MAGIC.len() + field * 2;
                let declared = u16::from_be_bytes([mutated[offset], mutated[offset + 1]]);
                let changed = i32::from(declared) + delta;
                if !(0..=i32::from(u16::MAX)).contains(&changed) {
                    continue;
                }
                let changed = u16::try_from(changed).unwrap();
                mutated[offset..offset + 2].copy_from_slice(&changed.to_be_bytes());
                assert_eq!(
                    parse_error(&mutated),
                    ProfileError::InvalidLength,
                    "length field {field} delta {delta}"
                );
            }
        }
    }

    #[test]
    fn rejects_swapped_length_endianness() {
        let mut good = valid_blob();
        for field in 0..4 {
            let offset = MAGIC.len() + field * 2;
            good.swap(offset, offset + 1);
        }
        assert_eq!(parse_error(&good), ProfileError::InvalidLength);
    }

    #[test]
    fn rejects_out_of_range_field_lengths() {
        assert_eq!(
            error_for(
                &vec![0u8; MAX_CA_DER_BYTES + 1],
                KID,
                &modulus(256),
                &exponent()
            ),
            ProfileError::InvalidCertificate
        );
        assert_eq!(
            error_for(
                synthetic_ca_der(),
                &vec![b'k'; MAX_KID_BYTES + 1],
                &modulus(256),
                &exponent()
            ),
            ProfileError::InvalidKid
        );
        assert_eq!(
            error_for(
                synthetic_ca_der(),
                KID,
                &vec![0xA5u8; MIN_MODULUS_BYTES - 1],
                &exponent()
            ),
            ProfileError::InvalidModulus
        );
        assert_eq!(
            error_for(
                synthetic_ca_der(),
                KID,
                &modulus(MAX_MODULUS_BYTES + 1),
                &exponent()
            ),
            ProfileError::InvalidModulus
        );
        assert_eq!(
            error_for(synthetic_ca_der(), KID, &modulus(256), &[]),
            ProfileError::InvalidExponent
        );
        assert_eq!(
            error_for(
                synthetic_ca_der(),
                KID,
                &modulus(256),
                &[0x01, 0x00, 0x00, 0x01, 0x01]
            ),
            ProfileError::InvalidExponent
        );
        assert_eq!(
            error_for(synthetic_ca_der(), b"", &modulus(256), &exponent()),
            ProfileError::InvalidKid
        );
    }

    #[test]
    fn rejects_invalid_kid_values() {
        for kid in [
            &b"kid\x7f"[..],
            &b"kid\x80"[..],
            &b"kid with space"[..],
            &b"kid\n"[..],
            &b"kid\x00"[..],
        ] {
            assert_eq!(
                error_for(synthetic_ca_der(), kid, &modulus(256), &exponent()),
                ProfileError::InvalidKid,
                "kid {kid:?}"
            );
        }
        let max = vec![b'k'; MAX_KID_BYTES];
        assert!(QualificationProfile::from_bytes(&blob(
            synthetic_ca_der(),
            &max,
            &modulus(256),
            &exponent()
        ))
        .is_ok());
    }

    #[test]
    fn rejects_non_canonical_or_invalid_key_material() {
        let ca = synthetic_ca_der();

        let mut leading_zero_modulus = modulus(256);
        leading_zero_modulus[0] = 0;
        assert_eq!(
            error_for(ca, KID, &leading_zero_modulus, &exponent()),
            ProfileError::InvalidModulus
        );

        let mut even_modulus = modulus(256);
        even_modulus[255] = 0x02;
        assert_eq!(
            error_for(ca, KID, &even_modulus, &exponent()),
            ProfileError::InvalidModulus
        );

        // 255 * 8 + 1 = 2041 bits, below the reviewed 2048-bit floor.
        let mut short_modulus = modulus(256);
        short_modulus[0] = 0x01;
        assert_eq!(
            error_for(ca, KID, &short_modulus, &exponent()),
            ProfileError::InvalidModulus
        );

        for bad in [&[0x00, 0x03][..], &[0x02][..], &[0x01][..], &[0x00][..]] {
            assert_eq!(
                error_for(ca, KID, &modulus(256), bad),
                ProfileError::InvalidExponent,
                "exponent {bad:?}"
            );
        }
    }

    #[test]
    fn rejects_malformed_ca_der() {
        let cases: [&[u8]; 8] = [
            &[],
            &[0x31, 0x00],
            &[0x30],
            &[0x30, 0x80],
            &[0x30, 0x81, 0x05, 0x30, 0x00, 0x00, 0x00, 0x00],
            &[0x30, 0x82, 0x00, 0x05, 0x30, 0x00, 0x00, 0x00, 0x00],
            &[0x30, 0x00],
            &[0x30, 0x02, 0x04, 0x00],
        ];
        for ca in cases {
            assert_eq!(
                error_for(ca, KID, &modulus(256), &exponent()),
                ProfileError::InvalidCertificate,
                "ca {ca:?}"
            );
        }
    }

    #[test]
    fn rejects_der_that_rustls_refuses_while_building_the_client() {
        // Canonically framed outer SEQUENCE, but the TBS body is not an X.509
        // certificate. Under rustls `Certificate::from_der` only copies the
        // DER; the root-store parse rejects it during client construction, so
        // the fixed refusal is `InvalidClient`, not the framing error.
        let framed_but_invalid: &[u8] = &[0x30, 0x03, 0x30, 0x01, 0x00];
        assert_eq!(
            error_for(framed_but_invalid, KID, &modulus(256), &exponent()),
            ProfileError::InvalidClient
        );
    }

    #[test]
    fn rejects_truncated_ca_and_ca_with_trailing_byte() {
        let ca = synthetic_ca_der();
        assert_eq!(
            error_for(&ca[..ca.len() - 1], KID, &modulus(256), &exponent()),
            ProfileError::InvalidCertificate
        );
        let mut with_trailing = ca.to_vec();
        with_trailing.push(0);
        assert_eq!(
            error_for(&with_trailing, KID, &modulus(256), &exponent()),
            ProfileError::InvalidCertificate
        );
    }

    #[test]
    fn pins_exact_origins_and_deadlines() {
        assert_eq!(ISSUER_HOST, "kelp-issuer.test");
        assert_eq!(ISSUER_PORT, 18_443);
        assert_eq!(GATEWAY_HOST, "kelp-gateway.test");
        assert_eq!(GATEWAY_PORT, 19_443);
        assert_eq!(ISSUER_ORIGIN, "https://kelp-issuer.test:18443");
        assert_eq!(GATEWAY_ORIGIN, "https://kelp-gateway.test:19443");
        assert_eq!(CONNECT_TIMEOUT, Duration::from_secs(3));
        // 12 s client > 8 s server sink deadline: the server must time out
        // first so its typed terminal/error remains observable.
        assert_eq!(REQUEST_TIMEOUT, Duration::from_secs(12));
    }

    /// All reviewed fixed operations, in the order the table asserts. Keeping
    /// the exhaustive `match` below free of a wildcard means adding a variant
    /// fails to compile until it is added here and in the URL table.
    const REVIEWED_ENDPOINTS: [FixedEndpoint; 8] = [
        FixedEndpoint::IssuerDiscovery,
        FixedEndpoint::IssuerJwks,
        FixedEndpoint::IssuerToken,
        FixedEndpoint::GatewayBootstrap,
        FixedEndpoint::GatewayAccess,
        FixedEndpoint::GatewayConsent,
        FixedEndpoint::GatewayInference,
        FixedEndpoint::GatewayRevoke,
    ];

    #[test]
    fn fixed_endpoint_set_is_closed_and_exhaustive() {
        for endpoint in REVIEWED_ENDPOINTS {
            match endpoint {
                FixedEndpoint::IssuerDiscovery
                | FixedEndpoint::IssuerJwks
                | FixedEndpoint::IssuerToken
                | FixedEndpoint::GatewayBootstrap
                | FixedEndpoint::GatewayAccess
                | FixedEndpoint::GatewayConsent
                | FixedEndpoint::GatewayInference
                | FixedEndpoint::GatewayRevoke => {}
            }
        }
        for (index, first) in REVIEWED_ENDPOINTS.iter().enumerate() {
            for second in &REVIEWED_ENDPOINTS[index + 1..] {
                assert_ne!(first, second, "duplicate fixed endpoint");
            }
        }
    }

    #[test]
    fn fixed_endpoints_map_to_exact_method_and_url() {
        let profile = QualificationProfile::from_bytes(&valid_blob()).expect("profile parses");
        let cases: [(FixedEndpoint, reqwest::Method, &str); 8] = [
            (
                FixedEndpoint::IssuerDiscovery,
                reqwest::Method::GET,
                "https://kelp-issuer.test:18443/realms/kelp-preview-qualification/.well-known/openid-configuration",
            ),
            (
                FixedEndpoint::IssuerJwks,
                reqwest::Method::GET,
                "https://kelp-issuer.test:18443/realms/kelp-preview-qualification/protocol/openid-connect/certs",
            ),
            (
                FixedEndpoint::IssuerToken,
                reqwest::Method::POST,
                "https://kelp-issuer.test:18443/realms/kelp-preview-qualification/protocol/openid-connect/token",
            ),
            (
                FixedEndpoint::GatewayBootstrap,
                reqwest::Method::POST,
                "https://kelp-gateway.test:19443/desktop/v1/session",
            ),
            (
                FixedEndpoint::GatewayAccess,
                reqwest::Method::GET,
                "https://kelp-gateway.test:19443/desktop/v1/access",
            ),
            (
                FixedEndpoint::GatewayConsent,
                reqwest::Method::POST,
                "https://kelp-gateway.test:19443/desktop/v1/consent/text",
            ),
            (
                FixedEndpoint::GatewayInference,
                reqwest::Method::POST,
                "https://kelp-gateway.test:19443/desktop/v1/inference/chat",
            ),
            (
                FixedEndpoint::GatewayRevoke,
                reqwest::Method::POST,
                "https://kelp-gateway.test:19443/desktop/v1/session/revoke",
            ),
        ];

        // The table above must cover exactly the reviewed set.
        assert_eq!(cases.len(), REVIEWED_ENDPOINTS.len());
        for endpoint in REVIEWED_ENDPOINTS {
            assert!(
                cases.iter().any(|(listed, _, _)| *listed == endpoint),
                "{endpoint:?} is not covered by the URL table"
            );
        }

        for (endpoint, method, expected_url) in cases {
            let request = profile
                .build_request(endpoint)
                .expect("fixed endpoint builds");
            assert_eq!(request.method(), method, "{endpoint:?}");
            assert_eq!(request.url().as_str(), expected_url, "{endpoint:?}");
            assert_eq!(request.url().scheme(), "https", "{endpoint:?}");
            assert!(request.url().query().is_none(), "{endpoint:?}");
            assert!(request.url().fragment().is_none(), "{endpoint:?}");
            // Endpoint construction adds no body; each typed layer must attach
            // only its own reviewed body before sending.
            assert!(request.body().is_none(), "{endpoint:?}");
        }
    }

    #[test]
    fn request_construction_accepts_only_a_fixed_endpoint() {
        // Typed signature probe. The only request constructor takes exactly one
        // closed endpoint value and returns an owned `Request`, never a
        // `Client` or `RequestBuilder`; it is also not generic over route,
        // method, path, or URL. Rust has no method overloads, so the former
        // `(FixedRoute, Method, &str)` selector cannot coexist or compile.
        let _: fn(&QualificationProfile, FixedEndpoint) -> Result<reqwest::Request, ProfileError> =
            QualificationProfile::build_request;
    }

    #[test]
    fn error_text_is_fixed_and_payload_free() {
        let error = parse_error(b"KELPQP1\0SECRETSECRET");
        assert_eq!(error.code(), "invalid_profile_length");
        assert_eq!(format!("{error}"), "invalid_profile_length");
        assert_eq!(format!("{error:?}"), "ProfileError(invalid_profile_length)");
        assert!(!format!("{error:?}").contains("SECRET"));

        assert_eq!(ProfileError::InvalidMagic.code(), "invalid_profile_magic");
        assert_eq!(
            ProfileError::InvalidCertificate.code(),
            "invalid_profile_certificate"
        );
        assert_eq!(ProfileError::InvalidKid.code(), "invalid_profile_kid");
        assert_eq!(
            ProfileError::InvalidModulus.code(),
            "invalid_profile_modulus"
        );
        assert_eq!(
            ProfileError::InvalidExponent.code(),
            "invalid_profile_exponent"
        );
        assert_eq!(
            ProfileError::InvalidEndpoint.code(),
            "invalid_profile_endpoint"
        );
        assert_eq!(ProfileError::InvalidClient.code(), "invalid_profile_client");
        assert_eq!(
            format!("{}", ProfileError::InvalidClient),
            "invalid_profile_client"
        );
        assert_eq!(
            format!("{:?}", ProfileError::InvalidClient),
            "ProfileError(invalid_profile_client)"
        );
    }
}
