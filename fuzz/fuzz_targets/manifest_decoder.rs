#![no_main]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    rizzdb_txn::testing::fuzz_manifest_bytes(data);
});
