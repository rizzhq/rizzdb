// Fixture for `result_string_errors` (ADR-0124): every marked line must be flagged and no others.

struct MyErr;
struct LruIndex<K, V>(K, V);
type CrateResult<T> = std::result::Result<T, MyErr>;

type BadAlias<T> = Result<T, String>; // VIOLATION: Result<_, String> type alias

fn bad_return() -> Result<u32, String> { // VIOLATION: bare Result<_, String>
    Ok(1)
}

fn bad_std_result() -> std::result::Result<(), String> { // VIOLATION: std::result::Result<_, String>
    Ok(())
}

fn bad_core_and_std_string() -> core::result::Result<usize, std::string::String> { // VIOLATION: core::result::Result<_, std::string::String>
    Ok(0)
}

fn bad_nested() -> Option<Result<u64, String>> { // VIOLATION: nested Result<_, String>
    None
}

struct BadHolder {
    parser: fn(&[u8]) -> Result<(), alloc::string::String>, // VIOLATION: field fn returning Result<_, alloc::string::String>
}

fn bad_turbofish() {
    let _ = Result::<u32, String>::Ok(7); // VIOLATION: turbofish Result::<_, String>
}

fn ok_typed() -> Result<u32, MyErr> {
    Ok(1)
}

fn ok_value_is_string() -> Result<String, MyErr> {
    Ok(String::new())
}

fn ok_nested_value_is_string() -> Result<Vec<String>, MyErr> {
    Ok(Vec::new())
}

fn ok_single_arg_alias() -> CrateResult<String> {
    Ok(String::new())
}

fn ok_single_arg_result() -> Result<String> {
    Ok(String::new())
}

fn ok_other_generic() -> LruIndex<u64, String> {
    LruIndex(0, String::new())
}

#[cfg(test)]
mod tests {
    fn ok_in_unit_test() -> Result<(), String> {
        Ok(())
    }
}

#[cfg(feature = "testing")]
fn ok_in_testing_feature() -> Result<(), String> {
    Ok(())
}

#[cfg(kani)]
fn ok_in_kani_proof() -> Result<(), String> {
    Ok(())
}
