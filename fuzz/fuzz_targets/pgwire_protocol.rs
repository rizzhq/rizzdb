#![no_main]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let _ = rizzdb_server::fuzz_pgwire_standalone(data);
});
