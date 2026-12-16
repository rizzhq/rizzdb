// Fixture of `cargo xtask check-disallowed` (thread-locals): the execution and storage crates
// pass the statement explicitly (ADR-0080); a `thread_local!` outside test and `testing` code
// needs a `// thread-local: <why it holds no per-statement state>` marker.
// The linter expects exactly the lines that end with a VIOLATION comment to be reported.
// This file is never compiled.

thread_local! { // VIOLATION: per-statement state
    static BUDGET: Cell<usize> = const { Cell::new(0) };
}

std::thread_local! { // VIOLATION: a path to the macro
    static CANCEL: Cell<bool> = const { Cell::new(false) };
}

fn nested() {
    thread_local! { static SEEN: Cell<u32> = const { Cell::new(0) }; } // VIOLATION: in a fn
}

// thread-local: a compiled-pattern cache keyed by the pattern text.
thread_local! {
    static CACHE: RefCell<Vec<Regex>> = const { RefCell::new(Vec::new()) };
}

loom::thread_local! { // thread-local: the lock-order checker's held set.
    static HELD: RefCell<Vec<usize>> = RefCell::new(Vec::new());
}

// A comment naming thread_local! is ignored, and so is "thread_local!".
const NAME: &str = "thread_local!";

#[cfg(feature = "testing")]
thread_local! {
    static HOOK: Cell<bool> = const { Cell::new(false) };
}

#[cfg(test)]
mod tests {
    thread_local! {
        static T: Cell<u8> = const { Cell::new(0) };
    }
}
