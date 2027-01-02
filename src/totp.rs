// SPDX-License-Identifier: MPL-2.0
//
// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

#![forbid(unsafe_code)]

//! Pure-Rust RFC 6238 TOTP (Time-Based One-Time Password) generator with
//! RFC 4648 Base32 decoding and RFC 2104 HMAC over SHA-1, SHA-256, and SHA-512.
//!
//! Zero unsafe code and zero additional crate dependencies beyond the existing
//! `sha1` crate and our internal FIPS 180-4 [`Sha256`] implementation.

use std::fmt;
use std::hint::black_box;
use std::time::{SystemTime, UNIX_EPOCH};

use sha1::{Digest as _, Sha1};

use crate::automation_perception::Sha256;

/// Maximum raw Base32 secret length accepted (prevents oversized allocations).
const MAX_SECRET_INPUT_BYTES: usize = 4096;

/// Minimum and maximum allowed TOTP period in seconds.
pub const MIN_TOTP_PERIOD: u64 = 1;
pub const MAX_TOTP_PERIOD: u64 = 3600;
pub const DEFAULT_TOTP_PERIOD: u64 = 30;
pub const DEFAULT_TOTP_DIGITS: u32 = 6;

/// Supported RFC 6238 HMAC hash algorithms.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TotpAlgorithm {
    #[default]
    Sha1,
    Sha256,
    Sha512,
}

impl TotpAlgorithm {
    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "" | "sha1" | "sha-1" => Ok(Self::Sha1),
            "sha256" | "sha-256" => Ok(Self::Sha256),
            "sha512" | "sha-512" => Ok(Self::Sha512),
            other => Err(format!(
                "invalid algorithm {other:?} (expected sha1, sha256, or sha512)"
            )),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Sha1 => "sha1",
            Self::Sha256 => "sha256",
            Self::Sha512 => "sha512",
        }
    }
}

impl fmt::Display for TotpAlgorithm {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Generated TOTP code and remaining validity window.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TotpCode {
    pub code: String,
    pub remaining_seconds: u64,
}

/// Best-effort zeroization of sensitive key buffers without `unsafe`.
#[inline(never)]
fn wipe_bytes(buf: &mut [u8]) {
    buf.fill(0);
    black_box(buf);
}

/// Decodes an RFC 4648 Base32 secret string (case-insensitive, ignoring ASCII
/// spaces, tabs, newlines, and `-` separators, with optional trailing `=` padding).
///
/// Error messages intentionally never echo the input secret.
pub fn decode_base32_secret(input: &str) -> Result<Vec<u8>, String> {
    if input.len() > MAX_SECRET_INPUT_BYTES {
        return Err("TOTP secret exceeds maximum length".to_string());
    }

    let mut clean: Vec<u8> = Vec::with_capacity(input.len());
    let mut saw_pad = false;
    let mut pad_count = 0usize;

    for b in input.bytes() {
        if b.is_ascii_whitespace() || b == b'-' {
            continue;
        }
        if b == b'=' {
            saw_pad = true;
            pad_count += 1;
            continue;
        }
        if saw_pad {
            return Err("invalid base32 secret: unexpected character after padding".to_string());
        }
        let val = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a',
            b'2'..=b'7' => (b - b'2') + 26,
            _ => {
                return Err(
                    "invalid base32 secret: must contain only A-Z, 2-7, and optional '=' padding"
                        .to_string(),
                );
            }
        };
        clean.push(val);
    }

    if clean.is_empty() {
        return Err("invalid base32 secret: secret must be non-empty".to_string());
    }

    // RFC 4648: unpadded lengths mod 8 cannot be 1, 3, or 6 (not enough bits for a byte).
    let rem = clean.len() % 8;
    if matches!(rem, 1 | 3 | 6) {
        return Err("invalid base32 secret: invalid length".to_string());
    }
    if saw_pad {
        let total = clean.len() + pad_count;
        let valid_pad = match rem {
            0 => pad_count == 0,
            2 => pad_count == 6,
            4 => pad_count == 4,
            5 => pad_count == 3,
            7 => pad_count == 1,
            _ => false,
        };
        if !valid_pad || !total.is_multiple_of(8) {
            return Err("invalid base32 secret: malformed '=' padding".to_string());
        }
    }

    let mut out = Vec::with_capacity((clean.len() * 5) / 8);
    let mut acc: u32 = 0;
    let mut bits: u32 = 0;
    for sym in clean {
        acc = (acc << 5) | u32::from(sym);
        bits += 5;
        while bits >= 8 {
            bits -= 8;
            out.push(((acc >> bits) & 0xFF) as u8);
        }
    }

    if out.is_empty() {
        return Err("invalid base32 secret: decoded key is empty".to_string());
    }
    Ok(out)
}

/// Validates TOTP `digits` (`6`, `7`, or `8`) and `period` (`1..=3600`).
pub fn validate_totp_params(digits: u32, period: u64) -> Result<(), String> {
    if !matches!(digits, 6..=8) {
        return Err("digits must be 6, 7, or 8".to_string());
    }
    if !(MIN_TOTP_PERIOD..=MAX_TOTP_PERIOD).contains(&period) {
        return Err(format!(
            "period must be between {MIN_TOTP_PERIOD} and {MAX_TOTP_PERIOD} seconds"
        ));
    }
    Ok(())
}

/// Computes an RFC 6238 TOTP code for raw key bytes at `unix_time_secs`.
pub fn generate_totp_at_raw(
    secret: &[u8],
    unix_time_secs: u64,
    digits: u32,
    period: u64,
    algorithm: TotpAlgorithm,
) -> Result<TotpCode, String> {
    if secret.is_empty() {
        return Err("TOTP secret must be non-empty".to_string());
    }
    validate_totp_params(digits, period)?;

    let counter = unix_time_secs / period;
    let counter_bytes = counter.to_be_bytes();

    let code_num = match algorithm {
        TotpAlgorithm::Sha1 => {
            let mut mac = hmac_sha1(secret, &counter_bytes);
            let n = dynamic_truncate(&mac);
            wipe_bytes(&mut mac);
            n
        }
        TotpAlgorithm::Sha256 => {
            let mut mac = hmac_sha256(secret, &counter_bytes);
            let n = dynamic_truncate(&mac);
            wipe_bytes(&mut mac);
            n
        }
        TotpAlgorithm::Sha512 => {
            let mut mac = hmac_sha512(secret, &counter_bytes);
            let n = dynamic_truncate(&mac);
            wipe_bytes(&mut mac);
            n
        }
    };

    let modulo = 10u32.pow(digits);
    let otp = code_num % modulo;
    let width = digits as usize;
    let code = format!("{otp:0width$}");
    let remaining_seconds = period - (unix_time_secs % period);

    Ok(TotpCode {
        code,
        remaining_seconds,
    })
}

/// Computes an RFC 6238 TOTP code from a Base32-encoded secret at `unix_time_secs`.
pub fn generate_totp_at(
    secret_base32: &str,
    unix_time_secs: u64,
    digits: u32,
    period: u64,
    algorithm: TotpAlgorithm,
) -> Result<TotpCode, String> {
    validate_totp_params(digits, period)?;
    let mut key = decode_base32_secret(secret_base32)?;
    let res = generate_totp_at_raw(&key, unix_time_secs, digits, period, algorithm);
    wipe_bytes(&mut key);
    res
}

/// Computes an RFC 6238 TOTP code from a Base32-encoded secret at the current
/// system UTC time.
pub fn generate_totp_now(
    secret_base32: &str,
    digits: u32,
    period: u64,
    algorithm: TotpAlgorithm,
) -> Result<TotpCode, String> {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|_| "system clock is before UNIX_EPOCH".to_string())?
        .as_secs();
    generate_totp_at(secret_base32, now, digits, period, algorithm)
}

#[inline]
fn dynamic_truncate(mac: &[u8]) -> u32 {
    let offset = (mac[mac.len() - 1] & 0x0f) as usize;
    ((u32::from(mac[offset]) & 0x7f) << 24)
        | (u32::from(mac[offset + 1]) << 16)
        | (u32::from(mac[offset + 2]) << 8)
        | u32::from(mac[offset + 3])
}

// ---------------------------------------------------------------------------
// RFC 2104 HMAC (SHA-1, SHA-256, SHA-512)
// ---------------------------------------------------------------------------

fn hmac_sha1(key: &[u8], msg: &[u8]) -> [u8; 20] {
    const BLOCK: usize = 64;
    let mut k_block = [0u8; BLOCK];
    if key.len() > BLOCK {
        let digest = Sha1::digest(key);
        k_block[..20].copy_from_slice(&digest);
    } else {
        k_block[..key.len()].copy_from_slice(key);
    }

    let mut ipad = [0x36u8; BLOCK];
    let mut opad = [0x5cu8; BLOCK];
    for i in 0..BLOCK {
        ipad[i] ^= k_block[i];
        opad[i] ^= k_block[i];
    }

    let mut inner = Sha1::new();
    inner.update(ipad);
    inner.update(msg);
    let mut inner_hash = inner.finalize();

    let mut outer = Sha1::new();
    outer.update(opad);
    outer.update(inner_hash);
    let digest = outer.finalize();

    wipe_bytes(&mut k_block);
    wipe_bytes(&mut ipad);
    wipe_bytes(&mut opad);
    wipe_bytes(&mut inner_hash);

    let mut out = [0u8; 20];
    out.copy_from_slice(&digest);
    out
}

fn hmac_sha256(key: &[u8], msg: &[u8]) -> [u8; 32] {
    const BLOCK: usize = 64;
    let mut k_block = [0u8; BLOCK];
    if key.len() > BLOCK {
        let mut h = Sha256::new();
        h.update(key);
        let digest = h.finalize_bytes();
        k_block[..32].copy_from_slice(&digest);
    } else {
        k_block[..key.len()].copy_from_slice(key);
    }

    let mut ipad = [0x36u8; BLOCK];
    let mut opad = [0x5cu8; BLOCK];
    for i in 0..BLOCK {
        ipad[i] ^= k_block[i];
        opad[i] ^= k_block[i];
    }

    let mut inner = Sha256::new();
    inner.update(&ipad);
    inner.update(msg);
    let mut inner_hash = inner.finalize_bytes();

    let mut outer = Sha256::new();
    outer.update(&opad);
    outer.update(&inner_hash);
    let out = outer.finalize_bytes();

    wipe_bytes(&mut k_block);
    wipe_bytes(&mut ipad);
    wipe_bytes(&mut opad);
    wipe_bytes(&mut inner_hash);
    out
}

fn hmac_sha512(key: &[u8], msg: &[u8]) -> [u8; 64] {
    const BLOCK: usize = 128;
    let mut k_block = [0u8; BLOCK];
    if key.len() > BLOCK {
        let mut h = Sha512::new();
        h.update(key);
        let digest = h.finalize_bytes();
        k_block[..64].copy_from_slice(&digest);
    } else {
        k_block[..key.len()].copy_from_slice(key);
    }

    let mut ipad = [0x36u8; BLOCK];
    let mut opad = [0x5cu8; BLOCK];
    for i in 0..BLOCK {
        ipad[i] ^= k_block[i];
        opad[i] ^= k_block[i];
    }

    let mut inner = Sha512::new();
    inner.update(&ipad);
    inner.update(msg);
    let mut inner_hash = inner.finalize_bytes();

    let mut outer = Sha512::new();
    outer.update(&opad);
    outer.update(&inner_hash);
    let out = outer.finalize_bytes();

    wipe_bytes(&mut k_block);
    wipe_bytes(&mut ipad);
    wipe_bytes(&mut opad);
    wipe_bytes(&mut inner_hash);
    out
}

// ---------------------------------------------------------------------------
// Pure-Rust FIPS 180-4 SHA-512 (zero heap allocation, zero unsafe)
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct Sha512 {
    state: [u64; 8],
    block: [u8; 128],
    block_len: usize,
    total_bytes: u128,
}

impl Sha512 {
    const K: [u64; 80] = [
        0x428a_2f98_d728_ae22,
        0x7137_4491_23ef_65cd,
        0xb5c0_fbcf_ec4d_3b2f,
        0xe9b5_dba5_8189_dbbc,
        0x3956_c25b_f348_b538,
        0x59f1_11f1_b605_d019,
        0x923f_82a4_af19_4f9b,
        0xab1c_5ed5_da6d_8118,
        0xd807_aa98_a303_0242,
        0x1283_5b01_4570_6fbe,
        0x2431_85be_4ee4_b28c,
        0x550c_7dc3_d5ff_b4e2,
        0x72be_5d74_f27b_896f,
        0x80de_b1fe_3b16_96b1,
        0x9bdc_06a7_25c7_1235,
        0xc19b_f174_cf69_2694,
        0xe49b_69c1_9ef1_4ad2,
        0xefbe_4786_384f_25e3,
        0x0fc1_9dc6_8b8c_d5b5,
        0x240c_a1cc_77ac_9c65,
        0x2de9_2c6f_592b_0275,
        0x4a74_84aa_6ea6_e483,
        0x5cb0_a9dc_bd41_fbd4,
        0x76f9_88da_8311_53b5,
        0x983e_5152_ee66_dfab,
        0xa831_c66d_2db4_3210,
        0xb003_27c8_98fb_213f,
        0xbf59_7fc7_beef_0ee4,
        0xc6e0_0bf3_3da8_8fc2,
        0xd5a7_9147_930a_a725,
        0x06ca_6351_e003_826f,
        0x1429_2967_0a0e_6e70,
        0x27b7_0a85_46d2_2ffc,
        0x2e1b_2138_5c26_c926,
        0x4d2c_6dfc_5ac4_2aed,
        0x5338_0d13_9d95_b3df,
        0x650a_7354_8baf_63de,
        0x766a_0abb_3c77_b2a8,
        0x81c2_c92e_47ed_aee6,
        0x9272_2c85_1482_353b,
        0xa2bf_e8a1_4cf1_0364,
        0xa81a_664b_bc42_3001,
        0xc24b_8b70_d0f8_9791,
        0xc76c_51a3_0654_be30,
        0xd192_e819_d6ef_5218,
        0xd699_0624_5565_a910,
        0xf40e_3585_5771_202a,
        0x106a_a070_32bb_d1b8,
        0x19a4_c116_b8d2_d0c8,
        0x1e37_6c08_5141_ab53,
        0x2748_774c_df8e_eb99,
        0x34b0_bcb5_e19b_48a8,
        0x391c_0cb3_c5c9_5a63,
        0x4ed8_aa4a_e341_8acb,
        0x5b9c_ca4f_7763_e373,
        0x682e_6ff3_d6b2_b8a3,
        0x748f_82ee_5def_b2fc,
        0x78a5_636f_4317_2f60,
        0x84c8_7814_a1f0_ab72,
        0x8cc7_0208_1a64_39ec,
        0x90be_fffa_2363_1e28,
        0xa450_6ceb_de82_bde9,
        0xbef9_a3f7_b2c6_7915,
        0xc671_78f2_e372_532b,
        0xca27_3ece_ea26_619c,
        0xd186_b8c7_21c0_c207,
        0xeada_7dd6_cde0_eb1e,
        0xf57d_4f7f_ee6e_d178,
        0x06f0_67aa_7217_6fba,
        0x0a63_7dc5_a2c8_98a6,
        0x113f_9804_bef9_0dae,
        0x1b71_0b35_131c_471b,
        0x28db_77f5_2304_7d84,
        0x32ca_ab7b_40c7_2493,
        0x3c9e_be0a_15c9_bebc,
        0x431d_67c4_9c10_0d4c,
        0x4cc5_d4be_cb3e_42b6,
        0x597f_299c_fc65_7e2a,
        0x5fcb_6fab_3ad6_faec,
        0x6c44_198c_4a47_5817,
    ];

    fn new() -> Self {
        Self {
            state: [
                0x6a09_e667_f3bc_c908,
                0xbb67_ae85_84ca_a73b,
                0x3c6e_f372_fe94_f82b,
                0xa54f_f53a_5f1d_36f1,
                0x510e_527f_ade6_82d1,
                0x9b05_688c_2b3e_6c1f,
                0x1f83_d9ab_fb41_bd6b,
                0x5be0_cd19_137e_2179,
            ],
            block: [0u8; 128],
            block_len: 0,
            total_bytes: 0,
        }
    }

    #[inline]
    fn compress_block(state: &mut [u64; 8], chunk: &[u8; 128]) {
        let mut w = [0u64; 80];
        for (slot, word_bytes) in w[..16].iter_mut().zip(chunk.as_chunks::<8>().0) {
            *slot = u64::from_be_bytes(*word_bytes);
        }
        for i in 16..80 {
            let s0 = w[i - 15].rotate_right(1) ^ w[i - 15].rotate_right(8) ^ (w[i - 15] >> 7);
            let s1 = w[i - 2].rotate_right(19) ^ w[i - 2].rotate_right(61) ^ (w[i - 2] >> 6);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }

        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = *state;
        for (&k_r, &w_r) in Self::K.iter().zip(w.iter()) {
            let s1 = e.rotate_right(14) ^ e.rotate_right(18) ^ e.rotate_right(41);
            let ch = (e & f) ^ ((!e) & g);
            let t1 = h
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(k_r)
                .wrapping_add(w_r);
            let s0 = a.rotate_right(28) ^ a.rotate_right(34) ^ a.rotate_right(39);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);

            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }

        state[0] = state[0].wrapping_add(a);
        state[1] = state[1].wrapping_add(b);
        state[2] = state[2].wrapping_add(c);
        state[3] = state[3].wrapping_add(d);
        state[4] = state[4].wrapping_add(e);
        state[5] = state[5].wrapping_add(f);
        state[6] = state[6].wrapping_add(g);
        state[7] = state[7].wrapping_add(h);
    }

    fn update(&mut self, mut data: &[u8]) {
        self.total_bytes = self.total_bytes.wrapping_add(data.len() as u128);
        if self.block_len > 0 {
            let need = 128 - self.block_len;
            if data.len() < need {
                self.block[self.block_len..self.block_len + data.len()].copy_from_slice(data);
                self.block_len += data.len();
                return;
            }
            self.block[self.block_len..128].copy_from_slice(&data[..need]);
            let blk = self.block;
            Self::compress_block(&mut self.state, &blk);
            self.block_len = 0;
            data = &data[need..];
        }
        let (chunks, rem) = data.as_chunks::<128>();
        for chunk in chunks {
            Self::compress_block(&mut self.state, chunk);
        }
        if !rem.is_empty() {
            self.block[..rem.len()].copy_from_slice(rem);
            self.block_len = rem.len();
        }
    }

    fn finalize_bytes(mut self) -> [u8; 64] {
        let bit_len = self.total_bytes.wrapping_mul(8);
        self.block[self.block_len] = 0x80;
        self.block_len += 1;
        if self.block_len > 112 {
            self.block[self.block_len..128].fill(0);
            let blk = self.block;
            Self::compress_block(&mut self.state, &blk);
            self.block_len = 0;
        }
        self.block[self.block_len..112].fill(0);
        self.block[112..128].copy_from_slice(&bit_len.to_be_bytes());
        let blk = self.block;
        Self::compress_block(&mut self.state, &blk);

        let mut out = [0u8; 64];
        for (chunk, word) in out.chunks_exact_mut(8).zip(self.state) {
            chunk.copy_from_slice(&word.to_be_bytes());
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex_lower(bytes: &[u8]) -> String {
        use std::fmt::Write as _;
        let mut s = String::with_capacity(bytes.len() * 2);
        for b in bytes {
            let _ = write!(&mut s, "{b:02x}");
        }
        s
    }

    #[test]
    fn sha512_matches_fips_180_4_vectors() {
        let mut h_empty = Sha512::new();
        h_empty.update(b"");
        assert_eq!(
            hex_lower(&h_empty.finalize_bytes()),
            "cf83e1357eefb8bdf1542850d66d8007d620e4050b5715dc83f4a921d36ce9ce47d0d13c5d85f2b0ff8318d2877eec2f63b931bd47417a81a538327af927da3e"
        );

        let mut h_abc = Sha512::new();
        h_abc.update(b"abc");
        assert_eq!(
            hex_lower(&h_abc.finalize_bytes()),
            "ddaf35a193617abacc417349ae20413112e6fa4e89a97ea20a9eeee64b55d39a2192992a274fc1a836ba3c23a3feebbd454d4423643ce80e2a9ac94fa54ca49f"
        );

        let mut h_multi = Sha512::new();
        h_multi.update(b"abcdefghbcdefghicdefghijdefghijkefghijklfghijklmghijklmnhijklmno");
        h_multi.update(b"ijklmnopjklmnopqklmnopqrlmnopqrsmnopqrstnopqrstu");
        assert_eq!(
            hex_lower(&h_multi.finalize_bytes()),
            "8e959b75dae313da8cf4f72814fc143f8f7779c6eb9f7fa17299aeadb6889018501d289e4900f7e4331b99dec4b5433ac7d329eeb6dd26545e96e55b874be909"
        );
    }

    #[test]
    fn base32_decoder_handles_rfc4648_formatting_and_rejects_invalid() {
        assert_eq!(decode_base32_secret("MY======").unwrap(), b"f");
        assert_eq!(decode_base32_secret("MZXQ====").unwrap(), b"fo");
        assert_eq!(decode_base32_secret("MZXW6===").unwrap(), b"foo");
        assert_eq!(decode_base32_secret("MZXW6YQ=").unwrap(), b"foob");
        assert_eq!(decode_base32_secret("MZXW6YTB").unwrap(), b"fooba");
        assert_eq!(decode_base32_secret("MZXW6YTBOI======").unwrap(), b"foobar");
        // Lowercase, spaces, hyphens, and unpadded secrets are accepted.
        assert_eq!(decode_base32_secret("mzxw-6ytb oi").unwrap(), b"foobar");
        // Official RFC 6238 20-byte ASCII secret "12345678901234567890".
        assert_eq!(
            decode_base32_secret("GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ").unwrap(),
            b"12345678901234567890"
        );

        // Reject invalid characters, empty input, bad lengths, and malformed padding.
        for bad in [
            "",
            "   ",
            "0189INVALID",
            "MZXW6YT!",
            "A",
            "ABC",
            "ABCDEF",
            "MZXW6=YQ",
            "MZXW6====",
        ] {
            let err = decode_base32_secret(bad).unwrap_err();
            if !bad.trim().is_empty() {
                assert!(
                    !err.contains(bad),
                    "error message must never echo secret input: {err}"
                );
            }
        }
    }

    #[test]
    fn rfc6238_official_test_vectors_sha1_sha256_sha512() {
        // RFC 6238 Appendix B test secrets (Base32-encoded ASCII).
        let secret_sha1 = "GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ";
        let secret_sha256 = "GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQGEZA====";
        let secret_sha512 = "GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQGEZDGNA=";

        assert_eq!(
            decode_base32_secret(secret_sha1).unwrap(),
            b"12345678901234567890"
        );
        assert_eq!(
            decode_base32_secret(secret_sha256).unwrap(),
            b"12345678901234567890123456789012"
        );
        assert_eq!(
            decode_base32_secret(secret_sha512).unwrap(),
            b"1234567890123456789012345678901234567890123456789012345678901234"
        );

        let vectors: &[(u64, &str, &str, &str, u64)] = &[
            (59, "94287082", "46119246", "90693936", 1),
            (1_111_111_109, "07081804", "68084774", "25091201", 1),
            (1_111_111_111, "14050471", "67062674", "99943326", 29),
            (1_234_567_890, "89005924", "91819424", "93441116", 30),
            (2_000_000_000, "69279037", "90698825", "38618901", 10),
            (20_000_000_000, "65353130", "77737706", "47863826", 10),
        ];

        for &(ts, want_sha1, want_sha256, want_sha512, want_rem) in vectors {
            let r1 = generate_totp_at(secret_sha1, ts, 8, 30, TotpAlgorithm::Sha1).unwrap();
            assert_eq!(r1.code, want_sha1, "SHA1 mismatch at t={ts}");
            assert_eq!(
                r1.remaining_seconds, want_rem,
                "remaining mismatch at t={ts}"
            );

            let r256 = generate_totp_at(secret_sha256, ts, 8, 30, TotpAlgorithm::Sha256).unwrap();
            assert_eq!(r256.code, want_sha256, "SHA256 mismatch at t={ts}");
            assert_eq!(r256.remaining_seconds, want_rem);

            let r512 = generate_totp_at(secret_sha512, ts, 8, 30, TotpAlgorithm::Sha512).unwrap();
            assert_eq!(r512.code, want_sha512, "SHA512 mismatch at t={ts}");
            assert_eq!(r512.remaining_seconds, want_rem);
        }

        // Also check 6-digit and 7-digit truncation + leading-zero preservation.
        let r6 = generate_totp_at(secret_sha1, 1_111_111_109, 6, 30, TotpAlgorithm::Sha1).unwrap();
        assert_eq!(r6.code, "081804");
        let r7 = generate_totp_at(secret_sha1, 1_111_111_109, 7, 30, TotpAlgorithm::Sha1).unwrap();
        assert_eq!(r7.code, "7081804");
    }

    #[test]
    fn totp_validates_digits_period_and_algorithm() {
        assert!(TotpAlgorithm::parse("sha1").unwrap() == TotpAlgorithm::Sha1);
        assert!(TotpAlgorithm::parse("SHA-256").unwrap() == TotpAlgorithm::Sha256);
        assert!(TotpAlgorithm::parse("sha512").unwrap() == TotpAlgorithm::Sha512);
        assert!(TotpAlgorithm::parse("md5").is_err());

        let s = "GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ";
        assert!(generate_totp_at(s, 59, 5, 30, TotpAlgorithm::Sha1).is_err());
        assert!(generate_totp_at(s, 59, 9, 30, TotpAlgorithm::Sha1).is_err());
        assert!(generate_totp_at(s, 59, 6, 0, TotpAlgorithm::Sha1).is_err());
        assert!(generate_totp_at(s, 59, 6, 3601, TotpAlgorithm::Sha1).is_err());
    }
}
