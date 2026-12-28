//! Offline CBMC formal verification harnesses (`cargo kani -p rizzdb-query`).
//!
//! Verifies Family 4 (`GucStack` savepoint `begin/set/set_local/rollback/commit` restoration)
//! directly over production [`GucStackEntry`] transition methods against an exact reference
//! transactional GUC shadow oracle across nested savepoints (`BEGIN`, `SET`, `SET LOCAL`,
//! `SAVEPOINT`, `RELEASE SAVEPOINT`, `ROLLBACK TO SAVEPOINT`, `COMMIT`, `ROLLBACK`).

#![allow(
    clippy::indexing_slicing,
    clippy::expect_used,
    clippy::unwrap_used,
    clippy::panic,
    clippy::arithmetic_side_effects
)]

use crate::session::{GucAction, GucStackEntry, GucStackState};

/// Fixed-capacity stack driver calling the exact production [`GucStackEntry`] state-machine
/// transitions (`new`, `update_same_level`, `merge_from_child`, `resolve_terminal`) without
/// heap `Vec` reallocation in CBMC.
struct InlineGucStack {
    slots: [Option<GucStackEntry<u8>>; 3],
    len: usize,
}

impl InlineGucStack {
    fn new() -> Self {
        Self {
            slots: [None; 3],
            len: 0,
        }
    }

    fn push_old(&mut self, nest_level: usize, action: GucAction, cur_val: u8) {
        if nest_level == 0 {
            return;
        }
        if self.len > 0 {
            let top = self.slots[self.len - 1].as_mut().unwrap();
            if top.nest_level >= nest_level {
                assert_eq!(top.nest_level, nest_level);
                top.update_same_level(action, cur_val);
                return;
            }
        }
        self.slots[self.len] = Some(GucStackEntry::new(nest_level, action, cur_val));
        self.len += 1;
    }

    fn unwind_step(&mut self, is_commit: bool, target_level: usize) -> Option<u8> {
        let mut restored: Option<u8> = None;
        while self.len > 0 {
            let top = self.slots[self.len - 1].unwrap();
            if top.nest_level < target_level {
                break;
            }
            self.len -= 1;
            self.slots[self.len] = None;
            if !is_commit || top.state == GucStackState::Save || top.nest_level == 1 {
                if let Some(v) = top.resolve_terminal(is_commit) {
                    restored = Some(v);
                }
            } else {
                let prev_level = if self.len > 0 {
                    self.slots[self.len - 1].unwrap().nest_level
                } else {
                    0
                };
                if prev_level < top.nest_level - 1 {
                    let mut lowered = top;
                    lowered.nest_level -= 1;
                    self.slots[self.len] = Some(lowered);
                    self.len += 1;
                    break;
                }
                let prev = self.slots[self.len - 1].as_mut().unwrap();
                prev.merge_from_child(top);
            }
        }
        restored
    }
}

#[derive(Clone, Copy)]
struct RefFrame {
    active: u8,
    survives_commit: u8,
}

fn apply_op(
    stack: &mut InlineGucStack,
    cur: &mut u8,
    frame: &mut RefFrame,
    level: usize,
    op: u8,
    val: u8,
) {
    match op {
        0 => {}
        1 => {
            stack.push_old(level, GucAction::Set, *cur);
            *cur = val;
            frame.active = val;
            frame.survives_commit = val;
        }
        _ => {
            stack.push_old(level, GucAction::Local, *cur);
            *cur = val;
            frame.active = val;
        }
    }
}

#[kani::proof]
#[kani::unwind(4)]
fn kani_guc_stack_savepoint_begin_set_rollback_commit_restoration() {
    let init: u8 = kani::any();
    let mut stack = InlineGucStack::new();
    let mut cur: u8 = init;

    // Level 1 (`BEGIN`): up to 2 symbolic `SET` / `SET LOCAL` / no-op assignments
    // (covering `Set`, `Local`, and `Set -> SetLocal`).
    let mut f1 = RefFrame {
        active: init,
        survives_commit: init,
    };
    let op1a: u8 = kani::any();
    let op1b: u8 = kani::any();
    kani::assume(op1a < 3 && op1b < 3);
    apply_op(&mut stack, &mut cur, &mut f1, 1, op1a, kani::any());
    apply_op(&mut stack, &mut cur, &mut f1, 1, op1b, kani::any());
    assert_eq!(cur, f1.active);

    // Level 2 (`SAVEPOINT`): up to 2 symbolic assignments at level 2.
    let mut f2 = f1;
    let op2a: u8 = kani::any();
    let op2b: u8 = kani::any();
    kani::assume(op2a < 3 && op2b < 3);
    apply_op(&mut stack, &mut cur, &mut f2, 2, op2a, kani::any());
    apply_op(&mut stack, &mut cur, &mut f2, 2, op2b, kani::any());
    assert_eq!(cur, f2.active);

    // `RELEASE SAVEPOINT` (commit level 2 -> promote/merge into level 1) or `ROLLBACK TO SAVEPOINT`.
    let release_sp: bool = kani::any();
    if let Some(restored) = stack.unwind_step(release_sp, 2) {
        cur = restored;
    }
    if release_sp {
        f1 = f2;
    }
    assert_eq!(cur, f1.active);

    // Final `COMMIT` or `ROLLBACK` of the transaction block (level 1).
    let commit_txn: bool = kani::any();
    if let Some(restored) = stack.unwind_step(commit_txn, 1) {
        cur = restored;
    }
    if commit_txn {
        assert_eq!(cur, f1.survives_commit);
    } else {
        assert_eq!(cur, init);
    }
    assert_eq!(stack.len, 0);
}
