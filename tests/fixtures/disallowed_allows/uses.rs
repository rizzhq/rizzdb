// Fixture for `disallowed_allow_attrs`: production #[allow(clippy::disallowed_*)] escape hatches.

#![allow(clippy::disallowed_methods)] // VIOLATION: crate-level disallowed_methods allow

#[allow(clippy::disallowed_methods)] // VIOLATION: item-level disallowed_methods allow
fn bad_method_allow() {}

#[allow(clippy::too_many_arguments, clippy::disallowed_types)] // VIOLATION: disallowed_types allow
fn bad_type_allow() {}

#[allow(clippy::too_many_arguments)]
fn ok_other_allow() {}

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
