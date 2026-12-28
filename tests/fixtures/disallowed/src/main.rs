//! Must fail clippy with `disallowed_methods` once for each method and `disallowed_types` once
//! for each type in clippy.toml (ADR-0011).

use rand::SeedableRng;
use rand::rngs::{OsRng, StdRng};

use std::fs::{self, File, OpenOptions};
use std::path::Path;
use std::thread;

fn main() {
    let _ = File::open("x");
    let _ = File::create("x");
    let _ = File::options();
    let _ = OpenOptions::new().open("x");
    let _ = fs::read("x");
    let _ = fs::read_to_string("x");
    let _ = fs::write("x", b"");
    let _ = fs::rename("x", "y");
    let _ = fs::remove_file("x");
    let _ = fs::remove_dir_all("x");
    let _ = fs::create_dir("x");
    let _ = fs::create_dir_all("x");
    let _ = fs::read_dir("x");
    let _ = fs::metadata("x");
    let _ = fs::copy("x", "y");
    let _ = fs::canonicalize("x");
    let _ = Path::new("x").exists();
    let _: u64 = rand::random();
    let _ = rand::rng();
    let _: u64 = rand::random_range(0..10);
    let _ = rand::random_bool(0.5);
    let _ = rand::random_iter::<u64>();
    #[allow(deprecated)]
    let _ = rand::thread_rng();
    let _ = StdRng::from_os_rng();
    let _: OsRng = OsRng;
    let _ = thread::spawn(|| ()).join();
    let _ = thread::Builder::new().spawn(|| ());
    thread::scope(|_| ());
    let _ = std::time::Instant::now();
    let _ = std::time::SystemTime::now();
    let _ = std::collections::hash_map::RandomState::new();
    let _: std::collections::HashMap<u64, u64> = Default::default();
    let _: std::collections::HashSet<u64> = Default::default();
}
