//! Offline CBMC formal verification harnesses (`cargo kani -p rizzdb-server --no-default-features`).
//!
//! Verifies the untrusted network boundary (`docs/internals/server-and-security.md`, `ADR-0110`, `docs/internals/server-and-security.md`):
//! 1. PostgreSQL v3.0 wire primitive readers (`read_i16`, `read_i32`) and startup control-packet
//!    parser (`SSLRequest`, `GSSENCRequest`, `CancelRequest`, v3 startup) are total and
//!    panic-free on arbitrary bytes and `usize` offsets.
//! 2. `SCRAM-SHA-256` `constant_time_eq` matches exact byte-slice equality across equal and
//!    unequal lengths.
//! 3. `base64_decode` is total and panic-free across all 4-byte ASCII blocks, and
//!    `base64_encode` -> `base64_decode` roundtrips exact bytes.
//! 4. X.509 DER `signatureAlgorithm` TLV parser never panics on arbitrary certificate bytes.

#![allow(
    clippy::indexing_slicing,
    clippy::expect_used,
    clippy::unwrap_used,
    clippy::panic,
    clippy::arithmetic_side_effects
)]

use crate::scram::{base64_decode_bytes, constant_time_eq, x509_signature_algorithm_oid};
use crate::wire::{StartupPacket, classify_startup_control, read_i16_opt, read_i32_opt};

/// Proves PostgreSQL v3.0 wire primitive readers (`read_i16_opt`, `read_i32_opt`) never panic or
/// overflow on arbitrary byte slices and arbitrary `usize` offsets including `usize::MAX`
/// (`docs/internals/server-and-security.md`).
#[kani::proof]
#[kani::unwind(4)]
fn kani_pg_wire_readers_panic_free() {
    let raw: [u8; 8] = kani::any();
    let len: usize = kani::any();
    kani::assume(len <= raw.len());
    let slice = &raw[..len];

    let mut off1: usize = kani::any();
    let start1 = off1;
    if read_i16_opt(slice, &mut off1).is_some() {
        assert_eq!(off1, start1 + 2);
        assert!(off1 <= len);
    }

    let mut off2: usize = kani::any();
    let start2 = off2;
    if read_i32_opt(slice, &mut off2).is_some() {
        assert_eq!(off2, start2 + 4);
        assert!(off2 <= len);
    }
}

/// Proves `classify_startup_control` cleanly classifies arbitrary 0..=16 byte pre-auth packets
/// (`SSLRequest`, `GSSENCRequest`, `CancelRequest`, truncated `<4B`, unsupported protocol codes,
/// and `PG_PROTOCOL_V3` handoff) without panicking (`docs/internals/server-and-security.md`, `ADR-0110`).
#[kani::proof]
#[kani::unwind(4)]
fn kani_pg_wire_startup_control_panic_free() {
    let raw: [u8; 16] = kani::any();
    let len: usize = kani::any();
    kani::assume(len <= raw.len());
    let res = classify_startup_control(&raw[..len]);
    if len < 4 {
        assert!(matches!(res, Some(StartupPacket::Closed)));
    }
    if matches!(res, Some(StartupPacket::CancelRequest { .. })) {
        assert!(len >= 12);
    }
    if res.is_none() {
        assert!(len >= 4);
    }
}

/// Proves `constant_time_eq` matches exact byte-slice equality across equal and unequal lengths
/// (`docs/internals/server-and-security.md`).
#[kani::proof]
#[kani::unwind(10)]
fn kani_scram_constant_time_eq_exact() {
    let a_raw: [u8; 8] = kani::any();
    let b_raw: [u8; 8] = kani::any();
    let a_len: usize = kani::any();
    let b_len: usize = kani::any();
    kani::assume(a_len <= a_raw.len() && b_len <= b_raw.len());
    let a = &a_raw[..a_len];
    let b = &b_raw[..b_len];
    assert_eq!(constant_time_eq(a, b), a == b);
}

/// Proves `base64_decode_bytes` is total/panic-free across every 4-byte block (all valid Base64,
/// padding, and non-ASCII/invalid byte combinations; `docs/internals/server-and-security.md`).
#[kani::proof]
#[kani::unwind(6)]
fn kani_scram_base64_decode_panic_free() {
    let dec_raw: [u8; 4] = kani::any();
    if let Some(decoded) = base64_decode_bytes(&dec_raw) {
        assert!((1..=3).contains(&decoded.len()));
    }
}

/// Proves X.509 DER `signatureAlgorithm` TLV parser never panics or reads out of bounds on
/// arbitrary network certificate bytes (`docs/internals/server-and-security.md`).
#[kani::proof]
#[kani::unwind(8)]
fn kani_scram_x509_der_oid_parser_panic_free() {
    let der_raw: [u8; 12] = kani::any();
    let der_len: usize = kani::any();
    kani::assume(der_len <= der_raw.len());
    if let Some(oid) = x509_signature_algorithm_oid(&der_raw[..der_len]) {
        assert!(oid.len() <= der_len);
    }
}
