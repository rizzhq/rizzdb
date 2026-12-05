//! The checksum of the run files' blocks, chunks and directories: CRC-32C (Castagnoli), the
//! value the `crc32c` crate gives, computed by carry-less multiplication where the processor
//! has it. A scan of a table larger than the cache checks every block it reads, so the sum's
//! speed is a part of every such scan's cost a byte.

/// The CRC-32C of `bytes`.
#[inline]
pub(crate) fn crc32c(bytes: &[u8]) -> u32 {
    let sum = crc_fast::checksum(crc_fast::CrcAlgorithm::Crc32Iscsi, bytes);
    u32::try_from(sum).expect("a 32-bit sum")
}

#[cfg(test)]
mod tests {
    /// The sum is the `crc32c` crate's for every length around the widths the fast paths
    /// switch at, and for the standard check value.
    #[test]
    fn the_sum_is_crc32c() {
        assert_eq!(super::crc32c(b"123456789"), 0xE306_9283);
        let mut x = 0x9E37_79B9_7F4A_7C15_u64;
        let bytes: Vec<u8> = (0..70_000)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                x.to_le_bytes()[3]
            })
            .collect();
        let lengths = (0..=1100).chain([4095, 4096, 4097, 5000, 65_535, 65_536, 65_537, 70_000]);
        for n in lengths {
            for from in [0, 1, 7] {
                let part = &bytes[from.min(n)..n];
                assert_eq!(super::crc32c(part), crc32c::crc32c(part), "{from}..{n}");
            }
        }
    }
}
