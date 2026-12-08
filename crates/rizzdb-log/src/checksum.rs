//! Hardware-accelerated CRC-32C (Castagnoli / iSCSI) checksums shared across storage crates.
//!
//! Backed by `crc-fast` (with its `std` feature enabled so runtime CPU feature detection
//! selects AVX-512 VPCLMULQDQ, PCLMULQDQ, SSE4.2, or ARM PMULL/CRC32 automatically).

/// Computes the CRC-32C (Castagnoli) checksum of `bytes`.
#[inline]
pub fn crc32c(bytes: &[u8]) -> u32 {
    crc_fast::crc32_iscsi(bytes)
}

/// Extends an existing CRC-32C checksum `crc` with `bytes`.
///
/// `crc32c_append(crc32c(a), b) == crc32c(a ‖ b)`, and `crc32c_append(0, a) == crc32c(a)`.
#[inline]
pub fn crc32c_append(crc: u32, bytes: &[u8]) -> u32 {
    let mut digest =
        crc_fast::Digest::new_with_init_state(crc_fast::CrcAlgorithm::Crc32Iscsi, u64::from(!crc));
    digest.update(bytes);
    digest.finalize() as u32
}

#[cfg(test)]
mod tests {
    use super::{crc32c, crc32c_append};

    /// Bitwise reference CRC-32C (Castagnoli, reflected polynomial `0x82F6_3B78`).
    fn reference_crc32c(bytes: &[u8]) -> u32 {
        let mut crc = 0xFFFF_FFFF_u32;
        for &b in bytes {
            crc ^= u32::from(b);
            for _ in 0..8 {
                let mask = (crc & 1).wrapping_neg();
                crc = (crc >> 1) ^ (0x82F6_3B78 & mask);
            }
        }
        !crc
    }

    #[test]
    fn matches_standard_vector_and_reference_across_simd_boundaries() {
        assert_eq!(crc32c(b""), 0);
        assert_eq!(crc32c(b"123456789"), 0xE306_9283);
        assert_eq!(crc32c_append(0, b"123456789"), 0xE306_9283);
        assert_eq!(crc32c_append(crc32c(b"1234"), b"56789"), 0xE306_9283);
        assert_eq!(crc32c_append(crc32c(b"123456789"), b""), 0xE306_9283);

        let mut x = 0x9E37_79B9_7F4A_7C15_u64;
        let bytes: Vec<u8> = (0..70_000)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                x.to_le_bytes()[3]
            })
            .collect();

        // Check reference agreement on lengths around every SIMD width transition and alignment.
        let short_lengths = (0..=300).chain([511, 512, 513, 1023, 1024, 1025, 4096]);
        for n in short_lengths {
            for from in [0, 1, 7] {
                let part = &bytes[from.min(n)..n];
                assert_eq!(crc32c(part), reference_crc32c(part), "{from}..{n}");
            }
        }

        // Check large buffers (64 KiB+ AVX-512/VPCLMULQDQ folding paths) and incremental append.
        for n in [4095, 4096, 4097, 65_535, 65_536, 65_537, 70_000] {
            let full = crc32c(&bytes[..n]);
            assert_eq!(full, reference_crc32c(&bytes[..n]), "full {n}");
            for split in [0, 1, 13, 128, n / 2, n - 1, n] {
                let a = crc32c(&bytes[..split]);
                let combined = crc32c_append(a, &bytes[split..n]);
                assert_eq!(combined, full, "split {split}/{n}");
            }
        }
    }
}
