//! Phase 15's shared column codec parts that run format 2 keeps (Phase 25a item A4): bit
//! packing and zone maps. The format-1 block tests went with the format (its blocks are refused,
//! G0); the encodings are tested in `crate::encoding`, the row groups in `tests/run_format.rs`.

use std::ops::Bound;
use std::sync::Arc;

use rizzdb_core::{ColumnId, Value, ValueRange};

use super::*;

fn text(s: &str) -> Value {
    Value::Text(Arc::from(s))
}

/// A Text maximum longer than 16 bytes: the stored bound is the rounded-up prefix, so a range
/// starting just above the prefix still matches (must-fail: an unrounded prefix max would
/// exclude the value).
#[test]
fn a_long_text_maximum_is_rounded_up() {
    let long = text("abcdefghijklmnopZ");
    let zone = Zone::of(&[&text("a"), &long], 0);
    assert!(zone.rounded);
    assert_eq!(
        zone.max,
        Some(ZoneValue::Bytes(b"abcdefghijklmnoq".to_vec().into()))
    );
    let r = ValueRange {
        column: ColumnId::ZERO,
        lower: Bound::Included(text("abcdefghijklmnopA")),
        upper: Bound::Unbounded,
    };
    assert!(zone.may_match(&r));
    let unrounded = Zone {
        max: Some(ZoneValue::Bytes(b"abcdefghijklmnop".to_vec().into())),
        rounded: false,
        ..zone.clone()
    };
    assert!(
        !unrounded.may_match(&r),
        "the must-fail variant excludes the matching row"
    );
    let ff = text(&"\u{ff}".repeat(20)); // bytes C3 BF ...: rounded at a byte below 0xFF
    assert!(Zone::of(&[&ff], 0).max.is_some());
    assert_eq!(Zone::rounded_up(&[0xFF; 16]), None);
    assert_eq!(Zone::rounded_up(&[1, 0xFF]), Some(vec![2]));
}

#[test]
fn packing_round_trips_at_every_width() {
    for width in 0..=64u8 {
        let max = if width == 64 {
            u64::MAX
        } else {
            (1u64 << width).wrapping_sub(1)
        };
        let values: Vec<u64> = (0..37)
            .map(|i| if width == 0 { 0 } else { max / 37 * i })
            .collect();
        let mut out = Vec::new();
        pack(values.iter().copied(), width, &mut out);
        assert_eq!(out.len(), packed_len(values.len(), width));
        for (i, v) in values.iter().enumerate() {
            assert_eq!(unpack_one(&out, width, i), *v, "width {width}, value {i}");
        }
    }
}
