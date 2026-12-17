//! Local Ed25519 coordinator keypair, KVRPC/1 ticket signing, and short-lived
//! LAN pairing tokens (ADR 0016).
//!
//! Tickets minted here use the exact wire format verified by
//! `crate::device::ticket::verify_ticket` so LAN workers run the unmodified
//! `KVRPC/1` gateway.

use crate::device::ticket::PinnedKey;
use crate::fs_util::hex_encode;
use crate::pool::net::parse_lan_endpoint;
use anyhow::{anyhow, Context, Result};
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use base64::Engine;
use ring::hmac;
use ring::rand::SystemRandom;
use ring::signature::{Ed25519KeyPair, KeyPair};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

const ED25519_SPKI_PREFIX: [u8; 12] = [
    0x30, 0x2a, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x03, 0x21, 0x00,
];

pub const PAIRING_PREFIX: &str = "knaix-pair-1:";
pub const DEFAULT_PAIRING_TTL_SECS: i64 = 600;
pub const DEFAULT_TICKET_TTL_SECS: i64 = 60;

/// Claims carried inside a `KVRPC/1` ticket.
#[derive(Clone, Debug, Serialize)]
pub struct TicketClaims {
    pub v: u8,
    pub kid: String,
    pub dev: String,
    pub pool: String,
    pub coord: String,
    pub peer: String,
    pub ver: i64,
    pub iat: i64,
    pub exp: i64,
}

/// Inputs for minting a `KVRPC/1` ticket.
pub struct TicketInput<'a> {
    pub pool_id: &'a str,
    pub coord_id: &'a str,
    pub device_id: &'a str,
    pub peer_ip: &'a str,
    pub plan_version: i64,
    pub now_unix: i64,
    pub ttl_secs: i64,
}

/// Local coordinator Ed25519 signing identity.
pub struct CoordinatorKey {
    pair: Ed25519KeyPair,
    key_id: String,
    public_pem: String,
}

impl CoordinatorKey {
    /// Generate a fresh Ed25519 keypair and return `(key, pkcs8_der)`.
    pub fn generate() -> Result<(Self, Vec<u8>)> {
        let rng = SystemRandom::new();
        let doc = Ed25519KeyPair::generate_pkcs8(&rng)
            .map_err(|_| anyhow!("Failed to generate Ed25519 coordinator keypair"))?;
        let der = doc.as_ref().to_vec();
        let key = Self::from_pkcs8(&der)?;
        Ok((key, der))
    }

    /// Restore a coordinator keypair from PKCS#8 DER bytes.
    pub fn from_pkcs8(der: &[u8]) -> Result<Self> {
        let pair = Ed25519KeyPair::from_pkcs8(der)
            .map_err(|_| anyhow!("Stored coordinator key is not valid Ed25519 PKCS#8"))?;
        let spki = spki_from_raw(pair.public_key().as_ref());
        let key_id = hex_encode(&Sha256::digest(&spki))[..16].to_string();
        let public_pem = format!(
            "-----BEGIN PUBLIC KEY-----\n{}\n-----END PUBLIC KEY-----\n",
            STANDARD.encode(&spki)
        );
        Ok(Self {
            pair,
            key_id,
            public_pem,
        })
    }

    pub fn key_id(&self) -> &str {
        &self.key_id
    }

    pub fn public_pem(&self) -> &str {
        &self.public_pem
    }

    /// Mint a `KVRPC/1` ticket signed over the ASCII base64url payload bytes.
    pub fn sign_ticket(&self, input: &TicketInput<'_>) -> Result<String> {
        let claims = TicketClaims {
            v: 1,
            kid: self.key_id.clone(),
            dev: input.device_id.to_string(),
            pool: input.pool_id.to_string(),
            coord: input.coord_id.to_string(),
            peer: input.peer_ip.to_string(),
            ver: input.plan_version,
            iat: input.now_unix,
            exp: input.now_unix + input.ttl_secs,
        };
        let json = serde_json::to_vec(&claims).context("Could not serialize ticket claims")?;
        let payload = URL_SAFE_NO_PAD.encode(&json);
        let sig = self.pair.sign(payload.as_bytes());
        let sig_b64 = URL_SAFE_NO_PAD.encode(sig.as_ref());
        Ok(format!("{payload}.{sig_b64}"))
    }
}

fn spki_from_raw(raw: &[u8]) -> Vec<u8> {
    let mut spki = Vec::with_capacity(ED25519_SPKI_PREFIX.len() + raw.len());
    spki.extend_from_slice(&ED25519_SPKI_PREFIX);
    spki.extend_from_slice(raw);
    spki
}

/// Short-lived pairing token printed by `knaix pool init` / `knaix pool pair`
/// and consumed by `knaix pool join <token>`.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct PairingToken {
    pub v: u8,
    pub coord: String,
    pub key_id: String,
    pub pub_pem: String,
    pub secret: String,
    pub exp: i64,
}

impl PairingToken {
    pub fn encode(&self) -> Result<String> {
        let json = serde_json::to_vec(self).context("Could not encode pairing token")?;
        Ok(format!("{PAIRING_PREFIX}{}", URL_SAFE_NO_PAD.encode(json)))
    }

    /// Decode and validate a pairing token fail-closed: prefix, version,
    /// private LAN coordinator address, valid Ed25519 public key matching
    /// `key_id`, 256-bit hex secret, and non-expired timestamp.
    pub fn decode(raw: &str, now_unix: i64) -> Result<Self> {
        let trimmed = raw.trim();
        let encoded = trimmed
            .strip_prefix(PAIRING_PREFIX)
            .ok_or_else(|| anyhow!("Pairing token must start with '{PAIRING_PREFIX}'"))?;
        let bytes = URL_SAFE_NO_PAD
            .decode(encoded.as_bytes())
            .context("Pairing token is not valid base64url")?;
        let token: Self =
            serde_json::from_slice(&bytes).context("Pairing token payload is not valid JSON")?;

        if token.v != 1 {
            return Err(anyhow!("Unsupported pairing token version {}", token.v));
        }
        parse_lan_endpoint(&token.coord)?;
        let pinned = PinnedKey::from_pem(&token.pub_pem)
            .context("Pairing token carries an invalid Ed25519 public key")?;
        if pinned.key_id != token.key_id {
            return Err(anyhow!(
                "Pairing token key_id '{}' does not match its public key '{}'",
                token.key_id,
                pinned.key_id
            ));
        }
        if token.secret.len() != 64 || !token.secret.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(anyhow!("Pairing token secret must be 64 hex characters"));
        }
        if token.exp < now_unix {
            return Err(anyhow!(
                "Pairing token expired; run 'knaix pool pair' on the coordinator for a fresh one"
            ));
        }
        Ok(token)
    }
}

/// Generate a 256-bit random token formatted as `<prefix><64-hex>`.
pub fn random_token(prefix: &str) -> Result<String> {
    let mut bytes = [0u8; 32];
    getrandom::getrandom(&mut bytes).map_err(|_| anyhow!("OS entropy source unavailable"))?;
    Ok(format!("{prefix}{}", hex_encode(&bytes)))
}

/// Unambiguous 32-character alphabet (digits 2-9 and letters A-Z excluding I and O).
const PAIRING_CODE_ALPHABET: &[u8; 32] = b"23456789ABCDEFGHJKLMNPQRSTUVWXYZ";

/// Generate an 8-character human-typable LAN pairing code formatted as `XXXX-XXXX` (40 bits of entropy).
pub fn random_pairing_code() -> Result<String> {
    let mut bytes = [0u8; 8];
    getrandom::getrandom(&mut bytes).map_err(|_| anyhow!("OS entropy source unavailable"))?;
    let mut out = String::with_capacity(9);
    for (i, b) in bytes.iter().enumerate() {
        if i == 4 {
            out.push('-');
        }
        out.push(PAIRING_CODE_ALPHABET[(b & 0x1f) as usize] as char);
    }
    Ok(out)
}

/// Normalize and validate a user-entered LAN pairing code (`XXXX-XXXX` or `XXXXXXXX`).
pub fn normalize_pairing_code(raw: &str) -> Result<String> {
    let cleaned: String = raw
        .trim()
        .chars()
        .filter(|c| !matches!(c, '-' | ' ' | '\t'))
        .map(|c| c.to_ascii_uppercase())
        .collect();
    if cleaned.len() != 8 || !cleaned.bytes().all(|b| PAIRING_CODE_ALPHABET.contains(&b)) {
        return Err(anyhow!(
            "Pairing code must be 8 characters formatted like XXXX-XXXX (letters and digits 2-9, excluding 0, 1, I, O)"
        ));
    }
    Ok(format!("{}-{}", &cleaned[..4], &cleaned[4..]))
}

/// SHA-256 hex digest of bytes (used for storing device tokens hashed at rest).
pub fn sha256_hex(bytes: &[u8]) -> String {
    hex_encode(&Sha256::digest(bytes))
}

/// HMAC-SHA256 hex signature over `body` keyed by a hex-encoded secret.
pub fn hmac_sign(secret_hex: &str, body: &[u8]) -> String {
    let key = hmac::Key::new(hmac::HMAC_SHA256, secret_hex.as_bytes());
    let tag = hmac::sign(&key, body);
    hex_encode(tag.as_ref())
}

/// Constant-time HMAC-SHA256 verification.
pub fn hmac_verify(secret_hex: &str, body: &[u8], sig_hex: &str) -> bool {
    let Some(expected) = hex_decode(sig_hex.trim()) else {
        return false;
    };
    let key = hmac::Key::new(hmac::HMAC_SHA256, secret_hex.as_bytes());
    hmac::verify(&key, body, &expected).is_ok()
}

fn hex_decode(raw: &str) -> Option<Vec<u8>> {
    if !raw.len().is_multiple_of(2) {
        return None;
    }
    let mut out = Vec::with_capacity(raw.len() / 2);
    let bytes = raw.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let hi = hex_nibble(bytes[i])?;
        let lo = hex_nibble(bytes[i + 1])?;
        out.push((hi << 4) | lo);
        i += 2;
    }
    Some(out)
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::device::ticket::{verify_ticket, Refusal};

    #[test]
    fn coordinator_key_round_trips_and_mints_verifiable_kvrpc1_tickets() {
        let (key, der) = CoordinatorKey::generate().unwrap();
        let restored = CoordinatorKey::from_pkcs8(&der).unwrap();
        assert_eq!(key.key_id(), restored.key_id());
        assert_eq!(key.public_pem(), restored.public_pem());

        let pinned = PinnedKey::from_pem(key.public_pem()).unwrap();
        assert_eq!(pinned.key_id, key.key_id());

        let now = 1_760_000_000;
        let ticket = key
            .sign_ticket(&TicketInput {
                pool_id: "pool-1",
                coord_id: "coord-1",
                device_id: "dev-1",
                peer_ip: "192.168.1.5",
                plan_version: 3,
                now_unix: now,
                ttl_secs: 60,
            })
            .unwrap();
        let accepted = verify_ticket(&ticket, &pinned, "dev-1", "192.168.1.5", now).unwrap();
        assert_eq!(accepted.pool, "pool-1");
        assert_eq!(accepted.coord, "coord-1");
        assert_eq!(accepted.plan_version, Some(3));

        // Wrong peer IP is refused by the existing verifier.
        assert_eq!(
            verify_ticket(&ticket, &pinned, "dev-1", "192.168.1.99", now).unwrap_err(),
            Refusal::WrongPeer
        );
        // Corrupt DER is rejected.
        assert!(CoordinatorKey::from_pkcs8(b"not-der").is_err());
    }

    #[test]
    fn pairing_token_encodes_decodes_and_fails_closed_on_tampering_or_public_ip() {
        let (key, _) = CoordinatorKey::generate().unwrap();
        let secret = random_token("").unwrap();
        let now = 1_760_000_000;
        let tok = PairingToken {
            v: 1,
            coord: "192.168.1.10:50055".into(),
            key_id: key.key_id().into(),
            pub_pem: key.public_pem().into(),
            secret: secret.clone(),
            exp: now + 600,
        };
        let encoded = tok.encode().unwrap();
        let decoded = PairingToken::decode(&encoded, now).unwrap();
        assert_eq!(decoded, tok);

        // Bad prefix / base64 / JSON.
        assert!(PairingToken::decode("wrong:abc", now).is_err());
        assert!(PairingToken::decode("knaix-pair-1:!!!", now).is_err());
        assert!(PairingToken::decode(
            &format!("{PAIRING_PREFIX}{}", URL_SAFE_NO_PAD.encode(b"{}")),
            now
        )
        .is_err());

        // Expired.
        assert!(PairingToken::decode(&encoded, now + 601).is_err());

        // Unsupported version.
        let bad_ver = PairingToken {
            v: 2,
            ..tok.clone()
        }
        .encode()
        .unwrap();
        assert!(PairingToken::decode(&bad_ver, now).is_err());

        // Public IP refused fail-closed.
        let public = PairingToken {
            coord: "8.8.8.8:50055".into(),
            ..tok.clone()
        }
        .encode()
        .unwrap();
        assert!(PairingToken::decode(&public, now).is_err());

        // Key id mismatch refused.
        let bad_kid = PairingToken {
            key_id: "0000000000000000".into(),
            ..tok.clone()
        }
        .encode()
        .unwrap();
        assert!(PairingToken::decode(&bad_kid, now).is_err());

        // Invalid PEM refused.
        let bad_pem = PairingToken {
            pub_pem: "nope".into(),
            ..tok.clone()
        }
        .encode()
        .unwrap();
        assert!(PairingToken::decode(&bad_pem, now).is_err());

        // Bad secret length / non-hex refused.
        let bad_secret = PairingToken {
            secret: "short".into(),
            ..tok.clone()
        }
        .encode()
        .unwrap();
        assert!(PairingToken::decode(&bad_secret, now).is_err());
        let non_hex = PairingToken {
            secret: "z".repeat(64),
            ..tok
        }
        .encode()
        .unwrap();
        assert!(PairingToken::decode(&non_hex, now).is_err());
    }

    #[test]
    fn hmac_and_token_helpers_verify_cleanly() {
        let tok = random_token("kvl_").unwrap();
        assert!(tok.starts_with("kvl_"));
        assert_eq!(tok.len(), 4 + 64);
        assert_eq!(sha256_hex(b"hello").len(), 64);

        let sig = hmac_sign("deadbeef", b"payload");
        assert!(hmac_verify("deadbeef", b"payload", &sig));
        assert!(hmac_verify("deadbeef", b"payload", &sig.to_uppercase()));
        assert!(!hmac_verify("deadbeef", b"tampered", &sig));
        assert!(!hmac_verify("deadbeef", b"payload", "odd"));
        assert!(!hmac_verify("deadbeef", b"payload", "zzzz"));
    }

    #[test]
    fn pairing_code_generates_and_normalizes_unambiguous_codes() {
        let code = random_pairing_code().unwrap();
        assert_eq!(code.len(), 9);
        assert_eq!(&code[4..5], "-");
        assert_eq!(normalize_pairing_code(&code).unwrap(), code);
        assert_eq!(
            normalize_pairing_code(&format!(" {} ", code.replace('-', "").to_lowercase())).unwrap(),
            code
        );
        // Ambiguous characters (0, 1, I, O) and wrong lengths must fail.
        for bad in ["0000-0000", "1111-1111", "IIII-OOOO", "ABCD-EFG", ""] {
            assert!(
                normalize_pairing_code(bad).is_err(),
                "expected {bad} to fail"
            );
        }
    }
}
