//! The checksum of the run files' blocks, chunks and directories: CRC-32C (Castagnoli),
//! shared with `rizzdb-log` and computed by carry-less multiplication where the processor
//! has it. A scan of a table larger than the cache checks every block it reads, so the sum's
//! speed is a part of every such scan's cost a byte.

/// The CRC-32C of `bytes`.
#[inline]
pub(crate) fn crc32c(bytes: &[u8]) -> u32 {
    rizzdb_log::crc32c(bytes)
}
