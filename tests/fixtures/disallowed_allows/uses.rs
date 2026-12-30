// Fixture for `disallowed_allow_attrs`: production allow/expect/cfg_attr escape hatches.

#![allow(clippy::disallowed_methods)] // VIOLATION: crate-level disallowed_methods allow

#[allow(clippy::disallowed_methods)] // VIOLATION: item-level disallowed_methods allow
fn bad_method_allow() {}

#[allow(clippy::too_many_arguments, clippy::disallowed_types)] // VIOLATION: disallowed_types allow
fn bad_type_allow() {}

#[expect(clippy::disallowed_methods, reason = "bypass attempt")] // VIOLATION: expect bypass
fn bad_method_expect() {}

#[cfg_attr(all(), allow(clippy::disallowed_methods))] // VIOLATION: non-test cfg_attr allow bypass
fn bad_cfg_attr_allow() {}

#[cfg_attr(unix, expect(clippy::disallowed_types))] // VIOLATION: non-test cfg_attr expect bypass
fn bad_cfg_attr_expect() {}

#[allow(clippy::too_many_arguments, reason = "mentions disallowed_methods in reason only")]
fn ok_other_allow() {}

#[cfg_attr(test, allow(clippy::disallowed_methods))]
fn ok_test_cfg_attr() {}

#[cfg(test)]
mod tests {
    #[allow(clippy::disallowed_methods)]
    fn test_allow_is_exempt() {}
}

#[cfg(feature = "testing")]
mod testing_only {
    #[allow(clippy::disallowed_types)]
    fn testing_allow_is_exempt() {}
}
