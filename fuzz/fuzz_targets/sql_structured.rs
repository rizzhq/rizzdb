#![no_main]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    rizzdb::testing::fuzz_sql_structured_bytes(data);
});
