//! XXH64 (Phase 13b spec, "Dependencies": the Bloom filter is a persisted format, so its hash
//! is ours and frozen). Implements the public specification `xxHash/doc/xxhash_spec.md`
//! (XXH64, little-endian lanes); tested against reference values of the C implementation.

const PRIME64_1: u64 = 0x9E37_79B1_85EB_CA87;
const PRIME64_2: u64 = 0xC2B2_AE3D_27D4_EB4F;
const PRIME64_3: u64 = 0x1656_67B1_9E37_79F9;
const PRIME64_4: u64 = 0x85EB_CA77_C2B2_AE63;
const PRIME64_5: u64 = 0x27D4_EB2F_1656_67C5;

fn read_u64(b: &[u8]) -> u64 {
    u64::from_le_bytes(b[..8].try_into().expect("8 bytes"))
}

fn read_u32(b: &[u8]) -> u64 {
    u64::from(u32::from_le_bytes(b[..4].try_into().expect("4 bytes")))
}

fn round(acc: u64, lane: u64) -> u64 {
    acc.wrapping_add(lane.wrapping_mul(PRIME64_2))
        .rotate_left(31)
        .wrapping_mul(PRIME64_1)
}

fn merge(acc: u64, lane_acc: u64) -> u64 {
    (acc ^ round(0, lane_acc))
        .wrapping_mul(PRIME64_1)
        .wrapping_add(PRIME64_4)
}

/// The XXH64 hash of `data` with `seed`.
pub fn xxh64(data: &[u8], seed: u64) -> u64 {
    let len = data.len() as u64;
    let mut rest = data;
    let mut acc = if rest.len() >= 32 {
        let mut v = [
            seed.wrapping_add(PRIME64_1).wrapping_add(PRIME64_2),
            seed.wrapping_add(PRIME64_2),
            seed,
            seed.wrapping_sub(PRIME64_1),
        ];
        while rest.len() >= 32 {
            for (i, lane) in v.iter_mut().enumerate() {
                *lane = round(*lane, read_u64(&rest[i * 8..]));
            }
            rest = &rest[32..];
        }
        let mut acc = v[0]
            .rotate_left(1)
            .wrapping_add(v[1].rotate_left(7))
            .wrapping_add(v[2].rotate_left(12))
            .wrapping_add(v[3].rotate_left(18));
        for lane in v {
            acc = merge(acc, lane);
        }
        acc
    } else {
        seed.wrapping_add(PRIME64_5)
    };
    acc = acc.wrapping_add(len);
    while rest.len() >= 8 {
        acc ^= round(0, read_u64(rest));
        acc = acc
            .rotate_left(27)
            .wrapping_mul(PRIME64_1)
            .wrapping_add(PRIME64_4);
        rest = &rest[8..];
    }
    if rest.len() >= 4 {
        acc ^= read_u32(rest).wrapping_mul(PRIME64_1);
        acc = acc
            .rotate_left(23)
            .wrapping_mul(PRIME64_2)
            .wrapping_add(PRIME64_3);
        rest = &rest[4..];
    }
    for b in rest {
        acc ^= u64::from(*b).wrapping_mul(PRIME64_5);
        acc = acc.rotate_left(11).wrapping_mul(PRIME64_1);
    }
    acc ^= acc >> 33;
    acc = acc.wrapping_mul(PRIME64_2);
    acc ^= acc >> 29;
    acc = acc.wrapping_mul(PRIME64_3);
    acc ^ (acc >> 32)
}

#[cfg(test)]
mod tests {
    use super::*;

    const PRIME32: u64 = 2_654_435_761;
    /// The generator multiplier of `xxhsum`'s sanity buffer (`PRIME64` there).
    const PRIME64: u64 = 11_400_714_785_074_694_797;

    /// The sanity buffer of the reference `xxhsum` self-test: byte `i` is the top byte of a
    /// generator that starts at `PRIME32` and is multiplied by `PRIME64` after each byte.
    fn sanity_buffer(n: usize) -> Vec<u8> {
        let mut byte_gen = PRIME32;
        (0..n)
            .map(|_| {
                let b = (byte_gen >> 56) as u8;
                byte_gen = byte_gen.wrapping_mul(PRIME64);
                b
            })
            .collect()
    }

    /// Reference values: `xxhsum`'s self-test vectors (sanity buffer, seeds 0 and `PRIME32`),
    /// and further values of the C implementation, covering every length path (0, < 4, < 8,
    /// < 32, ≥ 32 with tails) and the accumulator overflow.
    #[test]
    fn reference_vectors() {
        let buf = sanity_buffer(2_367);
        for (len, seed, expected) in [
            (0, 0, 0xEF46_DB37_51D8_E999),
            (0, PRIME32, 0xAC75_FDA2_929B_17EF),
            (1, 0, 0xE934_A84A_DB05_2768),
            (1, PRIME32, 0x5014_6076_43A9_B4C3),
            (4, 0, 0x9136_A0DC_A574_57EE),
            (14, 0, 0x8282_DCC4_994E_35C8),
            (14, PRIME32, 0xC3BD_6BF6_3DEB_6DF0),
            (222, 0, 0xB641_AE8C_B691_C174),
            (222, PRIME32, 0x20CB_8AB7_AE10_C14A),
        ] {
            assert_eq!(
                xxh64(&buf[..len], seed),
                expected,
                "sanity buffer, len {len}, seed {seed}"
            );
        }
        let hundred: Vec<u8> = (0..100u8).collect();
        assert_eq!(xxh64(&[42], 0), 0x0A9E_DECE_BEB0_3AE4);
        assert_eq!(xxh64(b"Hello, world!\0", 0), 0x7B06_C531_EA43_E89F);
        assert_eq!(xxh64(&hundred, 0), 0x6AC1_E580_3216_6597);
        assert_eq!(xxh64(b"", 0xAE05_4331_1B70_2D91), 0x4B6A_04FC_DF7A_4672);
        assert_eq!(
            xxh64(&hundred, 0xAE05_4331_1B70_2D91),
            0x567E_355E_0682_E1F1
        );
        assert_eq!(xxh64(b"x", u64::MAX - PRIME64_5), 0xF953_D52C_12A9_F5FB);
    }
}
