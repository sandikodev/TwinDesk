// TwinDesk v4 — GPL-3.0-only, see LICENSE.
//! Pairing SAS 6-digit verification, commit hash, and constant-time token checks via `ring`.

use ring::digest::{Context, SHA256};

use crate::SAS_LABEL;

/// Constant-time byte-slice equality (avoids deprecated `ring::constant_time`).
pub fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    std::hint::black_box(diff) == 0
}

pub fn norm_fingerprint(fp: &str) -> String {
    fp.chars()
        .filter(|&c| c != ':')
        .flat_map(|c| c.to_lowercase())
        .collect()
}

pub fn hex_decode(s: &str) -> Option<Vec<u8>> {
    if !s.len().is_multiple_of(2) {
        return None;
    }
    let mut out = Vec::with_capacity(s.len() / 2);
    for i in (0..s.len()).step_by(2) {
        out.push(u8::from_str_radix(s.get(i..i + 2)?, 16).ok()?);
    }
    Some(out)
}

pub fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

pub fn sha256_hex(data: &[u8]) -> String {
    let d = ring::digest::digest(&SHA256, data);
    hex_encode(d.as_ref())
}

/// Pairing commit: `sha256(nonce_bytes)` as lowercase hex.
pub fn commit_of(nonce_hex: &str) -> Option<String> {
    let raw = hex_decode(nonce_hex)?;
    Some(sha256_hex(&raw))
}

/// 6-digit SAS code: `sha256(SAS_LABEL || fp || nw || nm)`, first 4 bytes u32 BE mod 1_000_000.
pub fn sas_code(fp: &str, nw_hex: &str, nm_hex: &str) -> Option<String> {
    let fp_bytes = hex_decode(&norm_fingerprint(fp))?;
    let nw = hex_decode(nw_hex)?;
    let nm = hex_decode(nm_hex)?;
    let mut ctx = Context::new(&SHA256);
    ctx.update(SAS_LABEL.as_bytes());
    ctx.update(&fp_bytes);
    ctx.update(&nw);
    ctx.update(&nm);
    let digest = ctx.finish();
    let n = u32::from_be_bytes(digest.as_ref()[..4].try_into().ok()?) % 1_000_000;
    Some(format!("{n:06}"))
}

/// Constant-time verification of a plaintext token against a stored SHA-256 hex hash.
pub fn token_matches(token: &str, expected_hash_hex: &str) -> bool {
    let actual = ring::digest::digest(&SHA256, token.as_bytes());
    let Some(expected) = hex_decode(expected_hash_hex) else {
        return false;
    };
    ct_eq(actual.as_ref(), &expected)
}
