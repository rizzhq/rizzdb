#![no_main]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let _ = rizzdb_demo_shop::http_server::fuzz_http_bytes(data);
});
