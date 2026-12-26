use super::*;

use rizzdb_core::ctx::Unmetered;

#[test]
fn the_function_list_is_what_the_dispatch_knows() {
    let rc = Unmetered { micros: 0 };
    assert!(SCALAR_FUNCTIONS.windows(2).all(|w| w[0] < w[1]));
    for name in SCALAR_FUNCTIONS {
        if let Err(Error::InvalidQuery { message }) = eval_scalar(name, &[], &rc) {
            assert!(!message.starts_with("unknown scalar function"), "{name}");
        }
    }
    assert!(matches!(
        eval_scalar("NO_SUCH_FUNCTION", &[], &rc),
        Err(Error::InvalidQuery { message }) if message.starts_with("unknown scalar function")
    ));
}

#[test]
fn left_right_utf8_and_array_funcs_pre_reserve_and_cancel() {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    struct TightRes {
        budget: usize,
        used: AtomicUsize,
        cancelled: AtomicBool,
    }
    impl Resources for TightRes {
        fn check_cancel(&self) -> Result<()> {
            if self.cancelled.load(Ordering::Relaxed) {
                Err(Error::QueryCancelled {
                    reason: "test".into(),
                })
            } else {
                Ok(())
            }
        }
        fn reserve(&self, bytes: usize) -> Result<()> {
            let prev = self.used.fetch_add(bytes, Ordering::Relaxed);
            if prev.saturating_add(bytes) > self.budget {
                self.used.fetch_sub(bytes, Ordering::Relaxed);
                return Err(Error::MemoryBudgetExceeded {
                    used: prev + bytes,
                    budget: self.budget,
                });
            }
            Ok(())
        }
        fn release(&self, bytes: usize) {
            self.used.fetch_sub(bytes, Ordering::Relaxed);
        }
        fn metered(&self) -> bool {
            true
        }
        fn statement_micros(&self) -> i64 {
            0
        }
    }

    let rc = Unmetered { micros: 0 };
    let s = Value::text("héllo🌍!");
    assert_eq!(
        eval_scalar("LEFT", &[s.clone(), Value::Int64(2)], &rc).unwrap(),
        Value::text("hé")
    );
    assert_eq!(
        eval_scalar("LEFT", &[s.clone(), Value::Int64(-2)], &rc).unwrap(),
        Value::text("héllo")
    );
    assert_eq!(
        eval_scalar("LEFT", &[s.clone(), Value::Int64(0)], &rc).unwrap(),
        Value::text("")
    );
    assert_eq!(
        eval_scalar("RIGHT", &[s.clone(), Value::Int64(2)], &rc).unwrap(),
        Value::text("🌍!")
    );
    assert_eq!(
        eval_scalar("RIGHT", &[s.clone(), Value::Int64(-2)], &rc).unwrap(),
        Value::text("llo🌍!")
    );
    assert_eq!(
        eval_scalar("RIGHT", &[s.clone(), Value::Int64(99)], &rc).unwrap(),
        s
    );

    let big_str = Value::text(&"a,".repeat(256));
    let arr_val =
        eval_scalar("STRING_TO_ARRAY", &[big_str.clone(), Value::text(",")], &rc).unwrap();
    let tight = TightRes {
        budget: 128,
        used: AtomicUsize::new(0),
        cancelled: AtomicBool::new(false),
    };
    assert!(matches!(
        eval_scalar("STRING_TO_ARRAY", &[big_str, Value::text(",")], &tight),
        Err(Error::MemoryBudgetExceeded { .. })
    ));
    assert_eq!(tight.used.load(Ordering::Relaxed), 0);
    assert!(matches!(
        eval_scalar(
            "ARRAY_TO_STRING",
            &[arr_val.clone(), Value::text("-")],
            &tight
        ),
        Err(Error::MemoryBudgetExceeded { .. })
    ));
    assert_eq!(tight.used.load(Ordering::Relaxed), 0);
    assert!(matches!(
        eval_scalar("ARRAY_APPEND", &[arr_val.clone(), Value::text("z")], &tight),
        Err(Error::MemoryBudgetExceeded { .. })
    ));
    assert_eq!(tight.used.load(Ordering::Relaxed), 0);
    assert!(matches!(
        eval_scalar(
            "ARRAY_PREPEND",
            &[Value::text("z"), arr_val.clone()],
            &tight
        ),
        Err(Error::MemoryBudgetExceeded { .. })
    ));
    assert_eq!(tight.used.load(Ordering::Relaxed), 0);
    assert!(matches!(
        eval_scalar("ARRAY_CAT", &[arr_val.clone(), arr_val.clone()], &tight),
        Err(Error::MemoryBudgetExceeded { .. })
    ));
    assert_eq!(tight.used.load(Ordering::Relaxed), 0);

    let cancelled = TightRes {
        budget: 1 << 20,
        used: AtomicUsize::new(0),
        cancelled: AtomicBool::new(true),
    };
    assert!(matches!(
        eval_scalar("ARRAY_CAT", &[arr_val.clone(), arr_val], &cancelled),
        Err(Error::QueryCancelled { .. })
    ));
}
