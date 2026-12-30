// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 AlexanderWagnerDev
//! Secrets: API key generation, hashing and passphrase encryption.
//!
//! Keys never leave the process in clear text except at the moment they are
//! created, and every comparison is constant time. API and stats keys are stored
//! as HMAC-SHA-256 under a server secret ([`KeyHasher`]), so a copy of the
//! database alone is not enough to check a guessed key. Passphrases for SRT streams are
//! stored encrypted with a key file, because the database is a backup target and a
//! stream passphrase is a credential.

use chacha20poly1305::aead::{Aead, KeyInit};
use chacha20poly1305::{ChaCha20Poly1305, Key, Nonce};
use hmac::{Hmac, Mac};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;

/// Length of a generated API or stats key in bytes (128 bits of entropy minimum).
pub const KEY_BYTES: usize = 32;

/// Prefix for stats keys, so an operator can tell them from API keys.
pub const STATS_PREFIX: &str = "sts_";
/// Prefix for publisher keys.
pub const PUBLISHER_PREFIX: &str = "live_";
/// Prefix for player keys.
pub const PLAYER_PREFIX: &str = "play_";
/// Minimum length of a supplied stats key. The stats key is a bearer secret on an
/// unauthenticated route, so a short one is refused.
pub const MIN_STATS_KEY_LEN: usize = 8;
/// Prefix for API keys.
pub const API_PREFIX: &str = "ak_";

/// A generated secret and the values to store alongside it.
#[derive(Debug, Clone)]
pub struct GeneratedKey {
    /// The full key, shown once.
    pub plaintext: String,
    /// HMAC-SHA-256 hex of the key under the server's [`KeyHasher`].
    pub hash_hex: String,
    /// First four characters after the prefix, for display.
    pub hint: String,
}

/// Generate a key with `prefix` and `KEY_BYTES` of CSPRNG entropy, base32-encoded.
///
/// # Errors
/// Returns an error when the OS CSPRNG is unavailable. Callers must treat that as
/// fatal: a predictable key is worse than no key.
pub fn generate_key(hasher: &KeyHasher, prefix: &str) -> Result<GeneratedKey, SecretError> {
    let mut raw = [0u8; KEY_BYTES];
    getrandom::fill(&mut raw).map_err(|_| SecretError::NoEntropy)?;
    let encoded = base32::RFC4648_NOPAD.encode(&raw);
    let plaintext = format!("{prefix}{encoded}");
    Ok(GeneratedKey {
        hash_hex: hasher.hash(&plaintext),
        hint: plaintext.chars().skip(prefix.len()).take(4).collect(),
        plaintext,
    })
}

/// Generate a publisher or player key: a single opaque token, like OpenRTMP and
/// OpenIRL use.
///
/// The key is one URL-safe string with no separator, because the conventions this
/// server follows put one token in the SRT stream id. It never contains a path: a
/// path leaks the layout, and a namespace such as `live` is guessable by walking it.
///
/// # Errors
/// Returns an error when the OS CSPRNG is unavailable.
pub fn generate_stream_key(kind: StreamKeyKind) -> Result<String, SecretError> {
    let mut raw = [0u8; 16];
    getrandom::fill(&mut raw).map_err(|_| SecretError::NoEntropy)?;
    // Lowercase base32, no padding, no separator: 26 characters for 128 bits.
    let encoded = base32::RFC4648_LOWER_NOPAD.encode(&raw);
    Ok(format!("{}{encoded}", kind.prefix()))
}

/// Which kind of stream key to generate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamKeyKind {
    Publisher,
    Player,
}

impl StreamKeyKind {
    /// The prefix of a generated key of this kind: `live_` or `play_`. Keys an
    /// operator supplies need no prefix.
    #[must_use]
    pub const fn prefix(self) -> &'static str {
        match self {
            Self::Publisher => PUBLISHER_PREFIX,
            Self::Player => PLAYER_PREFIX,
        }
    }
}

/// Validate a stats key an operator supplies, and return what to store for it.
///
/// A supplied key needs no prefix: the `sts_` prefix marks generated keys only.
/// It follows the same character rules as a stream key (it travels in a URL query
/// string) and must be at least [`MIN_STATS_KEY_LEN`] characters long, because it
/// is a bearer secret on an unauthenticated route.
///
/// # Errors
/// Returns the reason, so the API can answer 400 with something actionable.
pub fn supplied_stats_key(hasher: &KeyHasher, key: &str) -> Result<GeneratedKey, String> {
    validate_stream_key(key).map_err(|e| e.replace("a stream key", "a stats key"))?;
    // The key travels in `/stats?key=`, whose query decoding turns `+` into a
    // space and `%xx` into a byte: such a key would never match what is stored.
    if let Some(c) = key.chars().find(|c| matches!(c, '+' | '%')) {
        return Err(format!(
            "a stats key must not contain `{c}`: it is decoded in the URL query"
        ));
    }
    if key.chars().count() < MIN_STATS_KEY_LEN {
        return Err(format!(
            "a stats key must be at least {MIN_STATS_KEY_LEN} characters long"
        ));
    }
    let shown = key.strip_prefix(STATS_PREFIX).unwrap_or(key);
    Ok(GeneratedKey {
        hash_hex: hasher.hash(key),
        hint: shown.chars().take(4).collect(),
        plaintext: key.to_string(),
    })
}

/// Validate a key an operator supplies.
///
/// A key is one token. Rejected: empty keys, whitespace, over-long keys, paths, and
/// the characters reserved inside an SRT stream id. An operator who pastes an SLS
/// path (`domain/app/stream`) should learn immediately that this server does not
/// accept one, rather than create a stream their panel cannot address.
///
/// # Errors
/// Returns the reason, so the API can answer 400 with something actionable.
pub fn validate_stream_key(key: &str) -> Result<(), String> {
    if key.is_empty() {
        return Err("a stream key must not be empty".into());
    }
    if key.len() > 256 {
        return Err("a stream key must be at most 256 bytes (UTF-8)".into());
    }
    if key.trim() != key {
        return Err("a stream key must not start or end with whitespace".into());
    }
    for c in key.chars() {
        if c.is_whitespace() {
            return Err("a stream key must not contain whitespace".into());
        }
        if c == '/' {
            return Err(
                "a stream key is one token, not a path: remove `/` (OpenRTMP/OpenIRL style)".into(),
            );
        }
        // The SRT access-control prefix uses these, so a key containing them would
        // be ambiguous inside a stream id.
        if matches!(c, ',' | '#' | '?' | '&') {
            return Err(format!(
                "a stream key must not contain `{c}`: it is reserved inside an SRT stream id"
            ));
        }
    }
    Ok(())
}

/// Validate a path-based publisher alias used by legacy SLS senders.
///
/// Aliases are deliberately narrower than URLs or SRT stream IDs: one or more
/// `/`-separated segments of ASCII letters, digits and `-._`. Nothing is
/// decoded, normalised or case-folded. In particular, an encoded path is not an
/// alternate spelling of an alias, and dot segments have no special meaning to
/// resolve because they are refused outright.
///
/// # Errors
/// Returns the reason, so the API can answer 400 with something actionable.
pub fn validate_legacy_publisher_alias(alias: &str) -> Result<(), String> {
    if alias.len() > 256 {
        return Err("a legacy publisher alias must be at most 256 bytes".into());
    }
    if !alias.contains('/') {
        return Err(
            "a legacy publisher alias must contain at least one `/` segment separator".into(),
        );
    }
    for segment in alias.split('/') {
        if segment.is_empty() {
            return Err("a legacy publisher alias must not contain an empty path segment".into());
        }
        if segment.starts_with('.') || segment.ends_with('.') || segment.contains("..") {
            return Err(
                "a legacy publisher alias must not contain dot path segments or consecutive dots"
                    .into(),
            );
        }
        if !segment
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_'))
        {
            return Err(
                "a legacy publisher alias accepts only ASCII letters, digits and `-._` in non-empty path segments"
                    .into(),
            );
        }
    }
    Ok(())
}

/// Non-reversible display hint for a legacy publisher alias.
///
/// Keeps only a masked tail so an operator can distinguish aliases without
/// storing or returning the path.
#[must_use]
pub fn publisher_alias_hint(alias: &str) -> String {
    let chars: Vec<char> = alias.chars().collect();
    if chars.len() <= 4 {
        // Never let a short alias's hint contain the complete credential.
        let shown: String = chars.iter().take(chars.len().saturating_sub(1)).collect();
        return format!("{shown}…");
    }
    let start = chars.len() - 4;
    let tail: String = chars[start..].iter().collect();
    format!("…{tail}")
}

/// Hashes API and stats keys: HMAC-SHA-256 under a 32-byte server secret.
///
/// A plain hash would let anyone with a copy of the database test guessed keys
/// offline. With a keyed hash they also need the secret, which lives in its own
/// file next to the database (`streams.hashkey`, mode `0600`). The keys are
/// 256-bit random tokens, so a deliberately slow password hash would add
/// nothing but CPU cost on every request.
///
/// Deliberately not derived `Debug`, like [`SecretBox`].
#[derive(Clone)]
pub struct KeyHasher {
    /// The HMAC state after the secret went in; every hash starts from a copy.
    keyed: Hmac<Sha256>,
}

/// HMAC-SHA-256 of a key under the server's secret, as raw bytes.
pub type KeyDigest = [u8; 32];

/// The bytes of a stored lowercase-hex hash; `None` for any other form.
#[must_use]
pub fn parse_digest(hash_hex: &str) -> Option<KeyDigest> {
    let nibble = |c: u8| match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        _ => None,
    };
    let (pairs, rest) = hash_hex.as_bytes().as_chunks::<2>();
    let mut digest = KeyDigest::default();
    if !rest.is_empty() || pairs.len() != digest.len() {
        return None;
    }
    for (byte, [high, low]) in digest.iter_mut().zip(pairs) {
        *byte = nibble(*high)? << 4 | nibble(*low)?;
    }
    Some(digest)
}

impl std::fmt::Debug for KeyHasher {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("KeyHasher(<redacted>)")
    }
}

impl KeyHasher {
    /// Load the secret from `path`, creating it with `0600` when `create` is
    /// set and the file is missing. Returns the hasher and whether the file was
    /// created now.
    ///
    /// # Errors
    /// Fails when the file is missing and `create` is off, cannot be read or
    /// written, or does not hold exactly 32 bytes. A short file is never padded:
    /// that would hide a truncated secret and silently invalidate every key.
    pub fn from_key_file(path: &std::path::Path, create: bool) -> std::io::Result<(Self, bool)> {
        match std::fs::read(path) {
            Ok(bytes) => {
                let key: [u8; 32] = bytes.as_slice().try_into().map_err(|_| {
                    std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        format!(
                            "{}: the key-hashing secret must be exactly 32 bytes",
                            path.display()
                        ),
                    )
                })?;
                Ok((Self::new(&key), false))
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound && create => {
                let mut key = [0u8; 32];
                getrandom::fill(&mut key).map_err(|_| std::io::Error::other("no CSPRNG"))?;
                write_private(path, &key)?;
                Ok((Self::new(&key), true))
            }
            Err(e) => Err(e),
        }
    }

    /// A hasher with a fresh random secret, for tests and in-memory snapshots
    /// that are never persisted.
    ///
    /// # Panics
    /// When the OS CSPRNG is unavailable, which a test cannot recover from.
    #[must_use]
    pub fn ephemeral() -> Self {
        let mut key = [0u8; 32];
        getrandom::fill(&mut key).expect("the OS CSPRNG is available");
        Self::new(&key)
    }

    fn new(key: &[u8; 32]) -> Self {
        Self {
            keyed: Hmac::new_from_slice(key).expect("HMAC takes a key of any length"),
        }
    }

    /// HMAC-SHA-256 of `key` under the secret.
    #[must_use]
    pub fn digest(&self, key: &str) -> KeyDigest {
        let mut mac = self.keyed.clone();
        mac.update(key.as_bytes());
        mac.finalize().into_bytes().into()
    }

    /// HMAC-SHA-256 of `key` under the secret, lowercase hex.
    #[must_use]
    pub fn hash(&self, key: &str) -> String {
        let mut out = String::with_capacity(64);
        for byte in self.digest(key) {
            use std::fmt::Write;
            let _ = write!(out, "{byte:02x}");
        }
        out
    }

    /// Constant-time comparison of a presented key against a stored hash.
    ///
    /// Both sides have a fixed length after hashing, so a timing observer cannot
    /// learn the prefix length of a stored hash.
    #[must_use]
    pub fn verify(&self, presented: &str, stored_hash_hex: &str) -> bool {
        let presented = self.hash(presented);
        if presented.is_empty() {
            return false;
        }
        constant_time_eq(&presented, stored_hash_hex)
    }
}

/// Marks an API-key hash imported from an SLS/OpenIRL database: plain SHA-256
/// hex, the format SLS stores. Such a hash is accepted once and replaced by the
/// [`KeyHasher`] hash on the key's first successful use.
pub const LEGACY_SLS_PREFIX: &str = "sls-sha256:";

/// The stored form of an imported SLS API-key hash, for checking a presented
/// key against it. Only for that migration path; new keys never use it.
#[must_use]
pub fn legacy_sls_hash(key: &str) -> String {
    let digest = Sha256::digest(key.as_bytes());
    let mut out = String::with_capacity(LEGACY_SLS_PREFIX.len() + 64);
    out.push_str(LEGACY_SLS_PREFIX);
    for byte in digest {
        use std::fmt::Write;
        let _ = write!(out, "{byte:02x}");
    }
    out
}

/// Secret-handling failures.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum SecretError {
    #[error("the operating system CSPRNG is unavailable")]
    NoEntropy,
    #[error("the encryption key must be 32 bytes")]
    BadKey,
    #[error("ciphertext is malformed")]
    BadCiphertext,
    #[error("decryption failed: wrong key or tampered ciphertext")]
    Decrypt,
}

/// Loads and holds the symmetric key used for passphrase encryption.
///
/// Deliberately not derived `Debug`: a derived implementation on a cipher would
/// print key material if the type is ever logged.
#[derive(Clone)]
pub struct SecretBox {
    cipher: ChaCha20Poly1305,
    key: [u8; 32],
}

impl std::fmt::Debug for SecretBox {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SecretBox(<redacted>)")
    }
}

impl SecretBox {
    /// Build from a 32-byte key file, creating it with `0600` when missing.
    ///
    /// # Errors
    /// Fails when the file cannot be read or written, or its length is wrong. A
    /// short key file is never padded: that would hide a truncated secret.
    pub fn from_key_file(path: &std::path::Path) -> Result<Self, std::io::Error> {
        let bytes = match std::fs::read(path) {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                let mut key = [0u8; 32];
                getrandom::fill(&mut key).map_err(|_| std::io::Error::other("no CSPRNG"))?;
                if let Some(parent) = path.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                write_private(path, &key)?;
                key.to_vec()
            }
            Err(e) => return Err(e),
        };
        Self::from_existing_bytes(&bytes)
    }

    /// Load an existing key, leaving a missing file absent.
    ///
    /// A missing file is `None` (no passphrase has been stored yet); a present
    /// file with the wrong length or unreadable is an error, never a new secret.
    ///
    /// # Errors
    /// Fails when an existing file cannot be read or is not exactly 32 bytes.
    pub fn open_if_exists(path: &std::path::Path) -> Result<Option<Self>, std::io::Error> {
        match std::fs::read(path) {
            Ok(bytes) => Self::from_existing_bytes(&bytes).map(Some),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }

    fn from_existing_bytes(bytes: &[u8]) -> Result<Self, std::io::Error> {
        if bytes.len() != 32 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "encryption key file must contain exactly 32 bytes",
            ));
        }
        let key: [u8; 32] = bytes.try_into().map_err(|_| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "encryption key file must contain exactly 32 bytes",
            )
        })?;
        let cipher_key = Key::from(key);
        let cipher = ChaCha20Poly1305::new(&cipher_key);
        Ok(Self { cipher, key })
    }

    /// Build from raw key material, for tests.
    ///
    /// # Errors
    /// Fails when the key is not 32 bytes.
    pub fn from_bytes(bytes: &[u8; 32]) -> Self {
        let cipher_key = Key::from(*bytes);
        Self {
            cipher: ChaCha20Poly1305::new(&cipher_key),
            key: *bytes,
        }
    }

    /// Whether two boxes hold the exact same key material.
    pub(crate) fn same_key(&self, other: &Self) -> bool {
        bool::from(self.key.ct_eq(&other.key))
    }

    /// Encrypt a passphrase. Output is `nonce || ciphertext`.
    ///
    /// # Errors
    /// Fails only when the cipher rejects the input, which should not happen for
    /// the sizes involved.
    pub fn seal(&self, plaintext: &str) -> Result<Vec<u8>, SecretError> {
        let mut nonce = [0u8; 12];
        getrandom::fill(&mut nonce).map_err(|_| SecretError::NoEntropy)?;
        let ciphertext = self
            .cipher
            .encrypt(&Nonce::from(nonce), plaintext.as_bytes())
            .map_err(|_| SecretError::BadCiphertext)?;
        let mut out = Vec::with_capacity(12 + ciphertext.len());
        out.extend_from_slice(&nonce);
        out.extend_from_slice(&ciphertext);
        Ok(out)
    }

    /// Decrypt a value produced by [`SecretBox::seal`].
    ///
    /// # Errors
    /// Fails for a wrong key, a truncated value, or tampering.
    pub fn open(&self, sealed: &[u8]) -> Result<String, SecretError> {
        if sealed.len() < 13 {
            return Err(SecretError::BadCiphertext);
        }
        let (nonce, ciphertext) = sealed.split_at(12);
        let nonce = Nonce::try_from(nonce).map_err(|_| SecretError::BadCiphertext)?;
        let plaintext = self
            .cipher
            .decrypt(&nonce, ciphertext)
            .map_err(|_| SecretError::Decrypt)?;
        String::from_utf8(plaintext).map_err(|_| SecretError::BadCiphertext)
    }
}

fn write_private(path: &std::path::Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    Ok(())
}

/// Whether a key has the form this server generates: a known prefix and at least
/// 128 bits of base32. Such a key cannot be found by guessing.
#[must_use]
pub fn has_generated_form(key: &str) -> bool {
    const MIN_ENCODED: usize = 26;
    let Some(encoded) = [STATS_PREFIX, PUBLISHER_PREFIX, PLAYER_PREFIX, API_PREFIX]
        .iter()
        .find_map(|prefix| key.strip_prefix(prefix))
    else {
        return false;
    };
    let all = |letters: std::ops::RangeInclusive<u8>| {
        encoded
            .bytes()
            .all(|b| letters.contains(&b) || (b'2'..=b'7').contains(&b))
    };
    encoded.len() >= MIN_ENCODED && (all(b'a'..=b'z') || all(b'A'..=b'Z'))
}

/// Mask a secret for logs: prefix plus a four-character hint only.
///
/// `?key=...` in a URL, `Authorization` headers and SRT passphrases must never
/// reach a log line (SRV-024).
#[must_use]
pub fn redact(secret: &str) -> String {
    const PREFIXES: [&str; 4] = ["sts_", "live_", "play_", "ak_"];
    let prefix = PREFIXES
        .iter()
        .find(|prefix| secret.starts_with(**prefix))
        .copied()
        .unwrap_or("");
    let rest = &secret[prefix.len()..];
    // Never show the whole credential, even when a supplied or imported key is
    // shorter than the four-character hint.
    let keep = rest.chars().count().saturating_sub(1).min(4);
    let visible: String = rest.chars().take(keep).collect();
    format!("{prefix}{visible}…")
}

/// Validate a per-stream passphrase before any encryption key is created.
///
/// The listen hook sets it on the publisher's connection, so it must be one
/// libsrt accepts (10..79 bytes): a stream with another length could never
/// connect.
///
/// # Errors
/// Returns the reason as a user-facing message.
pub fn validate_passphrase(passphrase: &str) -> Result<(), String> {
    if (10..=79).contains(&passphrase.len()) {
        Ok(())
    } else {
        Err("passphrase must be 10..79 bytes (libsrt's limit)".into())
    }
}

/// Redact the query string and any stats path credentials, keeping the route.
///
/// `/stats?key=sts_abc` and `/stats/srt-handy/live_123456` both become `/stats`.
/// Used by every log line and access-log row that could carry a stats key,
/// player/publisher key or legacy alias in the URL.
#[must_use]
pub fn redacted_url(url: &str) -> &str {
    let path = match url.find('?') {
        Some(i) => &url[..i],
        None => url,
    };
    if path.starts_with("/stats/") {
        "/stats"
    } else {
        path
    }
}

/// Compare two already-computed SHA-256 hex strings in constant time.
///
/// [`KeyHasher::verify`] re-hashes its first argument, so it must not be used to
/// compare two hashes: doing so hashes the hash and never matches.
#[must_use]
pub fn constant_time_eq(a: &str, b: &str) -> bool {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    if a.len() != b.len() {
        return false;
    }
    a.ct_eq(b).into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generated_keys_are_unique_and_long_enough() {
        let a = generate_key(hasher(), API_PREFIX).unwrap();
        let b = generate_key(hasher(), API_PREFIX).unwrap();
        assert_ne!(a.plaintext, b.plaintext);
        assert!(a.plaintext.starts_with(API_PREFIX));
        assert!(a.plaintext.len() >= 40, "{}", a.plaintext.len());
        assert_eq!(a.hash_hex.len(), 64);
        assert_eq!(a.hint.len(), 4);
    }

    /// One random secret for the whole test binary: tests that hash and then
    /// verify need the same one, and no key material is written into the code.
    fn hasher() -> &'static KeyHasher {
        static HASHER: std::sync::OnceLock<KeyHasher> = std::sync::OnceLock::new();
        HASHER.get_or_init(KeyHasher::ephemeral)
    }

    #[test]
    fn hashes_are_lowercase_hex_and_stable() {
        let hasher = hasher();
        let h = hasher.hash("ak_example");
        assert_eq!(h.len(), 64);
        assert!(
            h.chars()
                .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
        );
        assert_eq!(h, hasher.hash("ak_example"));
    }

    #[test]
    fn a_key_hash_is_plain_hmac_sha256_under_the_secret() {
        // Stored hashes must stay valid, so the value is pinned:
        // printf %s sts_example | openssl dgst -sha256 -mac HMAC -macopt hexkey:0707…07
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("streams.hashkey");
        std::fs::write(&path, [7; 32]).unwrap();
        let (hasher, _) = KeyHasher::from_key_file(&path, false).unwrap();
        let hex = "278931fffcb93063b21920b97cbb8020c74c7c4cd06845d6281dab9494558603";
        assert_eq!(hasher.hash("sts_example"), hex);
        assert_eq!(parse_digest(hex), Some(hasher.digest("sts_example")));
    }

    #[test]
    fn only_64_lowercase_hex_digits_are_a_digest() {
        assert_eq!(parse_digest(&"0f".repeat(32)), Some([0x0f; 32]));
        for wrong in [
            "",
            "0f",
            &"0f".repeat(33),
            &"0F".repeat(32),
            &"0g".repeat(32),
        ] {
            assert_eq!(parse_digest(wrong), None, "{wrong}");
        }
        assert_eq!(parse_digest(&"0f".repeat(32)[1..]), None, "odd length");
    }

    #[test]
    fn a_key_hash_depends_on_the_server_secret() {
        let a = KeyHasher::ephemeral().hash("ak_example");
        let b = KeyHasher::ephemeral().hash("ak_example");
        assert_ne!(a, b, "without the secret a copied hash cannot be checked");
        assert_ne!(a, legacy_sls_hash("ak_example"));
    }

    #[test]
    fn the_hashing_secret_file_is_created_once_and_must_be_32_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("streams.hashkey");
        assert!(
            KeyHasher::from_key_file(&path, false).is_err(),
            "no file, no create"
        );
        let (first, created) = KeyHasher::from_key_file(&path, true).unwrap();
        assert!(created);
        let (second, created) = KeyHasher::from_key_file(&path, true).unwrap();
        assert!(!created, "an existing secret is reused");
        assert_eq!(first.hash("k"), second.hash("k"));
        std::fs::write(&path, [0u8; 16]).unwrap();
        assert!(
            KeyHasher::from_key_file(&path, true).is_err(),
            "a short secret is refused"
        );
    }

    #[test]
    fn a_legacy_sls_hash_is_prefixed_sha256_hex() {
        let h = legacy_sls_hash("ak_example");
        let hex = h.strip_prefix(LEGACY_SLS_PREFIX).unwrap();
        assert_eq!(hex.len(), 64);
    }

    #[test]
    fn verification_accepts_only_the_exact_key() {
        let k = generate_key(hasher(), STATS_PREFIX).unwrap();
        assert!(hasher().verify(&k.plaintext, &k.hash_hex));
        assert!(!hasher().verify("sts_wrong", &k.hash_hex));
        assert!(!hasher().verify(&k.plaintext[..k.plaintext.len() - 1], &k.hash_hex));
    }

    #[test]
    fn a_truncated_stored_hash_never_matches() {
        let k = generate_key(hasher(), API_PREFIX).unwrap();
        assert!(!hasher().verify(&k.plaintext, &k.hash_hex[..32]));
    }

    #[test]
    fn passphrases_roundtrip_and_are_not_plaintext() {
        let box_ = SecretBox::from_bytes(&[7u8; 32]);
        let sealed = box_.seal("correct horse battery").unwrap();
        assert_ne!(&sealed[12..], b"correct horse battery");
        assert_eq!(box_.open(&sealed).unwrap(), "correct horse battery");
    }

    #[test]
    fn a_different_key_cannot_open_the_ciphertext() {
        let a = SecretBox::from_bytes(&[1u8; 32]);
        let b = SecretBox::from_bytes(&[2u8; 32]);
        let sealed = a.seal("secret").unwrap();
        assert_eq!(b.open(&sealed), Err(SecretError::Decrypt));
    }

    #[test]
    fn tampered_ciphertext_is_rejected() {
        let box_ = SecretBox::from_bytes(&[3u8; 32]);
        let mut sealed = box_.seal("secret").unwrap();
        let last = sealed.len() - 1;
        sealed[last] ^= 1;
        assert!(box_.open(&sealed).is_err());
    }

    #[test]
    fn a_truncated_ciphertext_is_rejected() {
        let box_ = SecretBox::from_bytes(&[3u8; 32]);
        assert_eq!(box_.open(&[0u8; 5]), Err(SecretError::BadCiphertext));
    }

    #[test]
    fn the_key_file_is_created_once_with_32_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("secret.key");
        let a = SecretBox::from_key_file(&path).unwrap();
        let sealed = a.seal("x").unwrap();
        let bytes = std::fs::read(&path).unwrap();
        assert_eq!(bytes.len(), 32);
        let b = SecretBox::from_key_file(&path).unwrap();
        assert_eq!(b.open(&sealed).unwrap(), "x");
    }

    #[test]
    fn a_key_file_of_the_wrong_length_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("short.key");
        std::fs::write(&path, b"too short").unwrap();
        assert!(SecretBox::from_key_file(&path).is_err());
        assert!(SecretBox::open_if_exists(&path).is_err());
    }

    #[test]
    fn opening_a_missing_key_file_does_not_create_one() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("new.key");
        assert!(SecretBox::open_if_exists(&path).unwrap().is_none());
        assert!(
            !path.exists(),
            "reading an absent key must not mint a new one"
        );
    }

    #[test]
    fn urls_are_redacted_before_logging() {
        assert_eq!(redacted_url("/stats?key=sts_abcdef"), "/stats");
        assert_eq!(redacted_url("/stats/feed1?key=sts_abcdef"), "/stats");
        assert_eq!(redacted_url("/stats/srt-handy/live_123456"), "/stats");
        assert_eq!(
            redacted_url("/stats/srt-handy/live_123456?legacy=1"),
            "/stats"
        );
        assert_eq!(redacted_url("/healthz"), "/healthz");
    }

    #[test]
    fn a_generated_stream_key_is_one_token() {
        for kind in [StreamKeyKind::Publisher, StreamKeyKind::Player] {
            let key = generate_stream_key(kind).unwrap();
            assert!(!key.contains('/'), "{key}");
            assert!(!key.contains('_') || key.matches('_').count() == 1, "{key}");
            let prefix = kind.prefix();
            assert!(key.starts_with(prefix), "{key}");
            assert!(key.len() > prefix.len() + 20, "too short: {key}");
            assert!(key.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'));
            // Two generated keys must never collide.
            assert_ne!(key, generate_stream_key(kind).unwrap());
        }
    }

    #[test]
    fn the_validator_accepts_a_token() {
        assert!(validate_stream_key("live_hsgif789").is_ok());
        assert!(validate_stream_key("play_feed-1.low").is_ok());
    }

    #[test]
    fn the_validator_rejects_keys_that_break_a_stream_id() {
        assert!(validate_stream_key("").is_err());
        assert!(validate_stream_key(" has space").is_err());
        assert!(validate_stream_key("has space").is_err());
        assert!(validate_stream_key("trailing ").is_err());
        // These are reserved inside an SRT stream id (`#!::r=…,m=publish`).
        assert!(validate_stream_key("a,b").is_err());
        assert!(validate_stream_key("a#b").is_err());
        assert!(validate_stream_key("a?b").is_err());
        assert!(validate_stream_key("a&b").is_err());
        assert!(validate_stream_key(&"x".repeat(300)).is_err());
    }

    #[test]
    fn the_validator_rejects_a_path() {
        // Keys are one token (OpenRTMP/OpenIRL). A pasted SLS path must fail loudly.
        let err = validate_stream_key("publish/live/feed1").unwrap_err();
        assert!(err.contains("token"), "{err}");
        assert!(validate_stream_key("live.sls.com/live/feed-1").is_err());
    }

    #[test]
    fn a_generated_key_passes_its_own_validator() {
        let key = generate_stream_key(StreamKeyKind::Publisher).unwrap();
        validate_stream_key(&key).expect("a generated key must be valid");
    }

    #[test]
    fn legacy_publisher_aliases_accept_only_exact_safe_paths() {
        for valid in [
            "live/stream1",
            "srt-handy/live_123456",
            "domain/app/stream",
            "example.com/feed/low-latency_1.ts",
            "Case/Sensitive",
        ] {
            validate_legacy_publisher_alias(valid).unwrap_or_else(|e| panic!("{valid}: {e}"));
        }
        for invalid in [
            "",
            "single-token",
            "/leading",
            "trailing/",
            "double//slash",
            "./feed",
            "live/.",
            "live/..",
            "live/foo.",
            "live/.hidden",
            "live/a..b",
            "../feed",
            "back\\slash",
            "white space/feed",
            "tab\t/feed",
            "control\0/feed",
            "percent%2f/feed",
            "query?/feed",
            "fragment#/feed",
            "parameter&/feed",
            "comma,/feed",
            "wild*/feed",
            "regex[0-9]/feed",
            "utf8/feed-ä",
            "example.com:8080/feed",
            "live/feed~1",
            "live/feed:1",
            "live/feed+1",
        ] {
            assert!(
                validate_legacy_publisher_alias(invalid).is_err(),
                "accepted {invalid:?}"
            );
        }
        assert!(validate_legacy_publisher_alias(&format!("live/{}", "x".repeat(251))).is_ok());
        assert!(validate_legacy_publisher_alias(&format!("live/{}", "x".repeat(252))).is_err());
        assert_eq!(publisher_alias_hint("srt-handy/live_123456"), "…3456");
        assert_eq!(publisher_alias_hint("a/b"), "a/…");
        assert!(!publisher_alias_hint("a/b").contains("a/b"));
    }

    #[test]
    fn key_prefixes_are_live_play_and_sts() {
        assert_eq!(StreamKeyKind::Publisher.prefix(), "live_");
        assert_eq!(StreamKeyKind::Player.prefix(), "play_");
        assert_eq!(STATS_PREFIX, "sts_");
        assert!(
            generate_key(hasher(), STATS_PREFIX)
                .unwrap()
                .plaintext
                .starts_with("sts_")
        );
    }

    #[test]
    fn a_supplied_stats_key_needs_no_prefix_but_a_minimum_length() {
        let k = supplied_stats_key(hasher(), "sts_myownstats1").unwrap();
        assert_eq!(k.hint, "myow");
        assert!(hasher().verify("sts_myownstats1", &k.hash_hex));
        let k = supplied_stats_key(hasher(), "myownstats").unwrap();
        assert_eq!(k.plaintext, "myownstats");
        assert_eq!(k.hint, "myow");
        assert!(
            supplied_stats_key(hasher(), "short")
                .unwrap_err()
                .contains("at least")
        );
        assert!(supplied_stats_key(hasher(), "has space1").is_err());
        assert!(supplied_stats_key(hasher(), "with&amp1").is_err());
        assert!(supplied_stats_key(hasher(), "a/path/key").is_err());
        assert!(
            supplied_stats_key(hasher(), "plus+sign1")
                .unwrap_err()
                .contains("decoded")
        );
        assert!(
            supplied_stats_key(hasher(), "percent%201")
                .unwrap_err()
                .contains("decoded")
        );
    }

    #[test]
    fn every_generated_key_is_recognised_and_own_keys_are_not() {
        for kind in [StreamKeyKind::Publisher, StreamKeyKind::Player] {
            assert!(has_generated_form(&generate_stream_key(kind).unwrap()));
        }
        for prefix in [STATS_PREFIX, API_PREFIX] {
            let key = generate_key(hasher(), prefix).unwrap();
            assert!(has_generated_form(&key.plaintext));
        }
        for own in [
            "",
            "live_",
            "live_feed",
            "myfeed",
            "live_my-stream-with-a-long-name",
        ] {
            assert!(!has_generated_form(own), "{own}");
        }
    }

    #[test]
    fn secrets_are_masked() {
        let masked = redact("sts_ABCDEFGHIJKLMNOP");
        assert!(masked.starts_with("sts_ABC"));
        assert!(!masked.contains("IJKLMNOP"));
        let masked = redact("watch");
        assert!(
            !masked.contains("watch"),
            "a short unprefixed credential must not be logged whole: {masked}"
        );
    }
}
