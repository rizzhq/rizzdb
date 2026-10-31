//! Must fail clippy with `disallowed_methods` (ADR 0011).

fn main() {
    let _ = std::fs::read_to_string("x");
    let _ = std::thread::spawn(|| ()).join();
}
