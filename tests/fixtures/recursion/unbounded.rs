// Fixture for `cargo xtask check-disallowed` recursion-budget lint.
// Every marked violation line below must be reported, and none of the budgeted/iterative/marked lines.

struct DepthBudget;
impl DepthBudget {
    fn try_enter(self) -> Option<Self> {
        Some(self)
    }
}

struct Parser {
    depth: DepthBudget,
}
impl Parser {
    fn with_depth<T>(&mut self, f: impl FnOnce(&mut Self) -> T) -> T {
        f(self)
    }

    fn parse_good(&mut self) {
        self.with_depth(Self::parse_good);
    }

    fn parse_bad(&mut self) { // VIOLATION: direct recursion without DepthBudget
        self.parse_bad();
    }
}

fn direct_good(n: usize, budget: DepthBudget) -> usize {
    let Some(next) = budget.try_enter() else {
        return n;
    };
    direct_good(n, next)
}

fn direct_bad(n: usize) -> usize { // VIOLATION: direct recursion without DepthBudget
    if n == 0 { 0 } else { direct_bad(n - 1) }
}

fn mutual_a(n: usize) -> usize { // VIOLATION: mutual recursion without DepthBudget
    if n == 0 { 0 } else { mutual_b(n - 1) }
}

fn mutual_b(n: usize) -> usize { // VIOLATION: mutual recursion without DepthBudget
    mutual_a(n)
}

fn iterative_ok(mut n: usize) -> usize {
    let mut acc = 0;
    while n > 0 {
        acc += n;
        n -= 1;
    }
    acc
}

// recursion-bounded: input tree height is capped by parser Limit::TreeDepth
fn marked_ok(n: usize) -> usize {
    if n == 0 { 0 } else { marked_ok(n - 1) }
}

fn non_recursive_wrapper(n: usize) -> usize {
    direct_good(n, DepthBudget)
}

#[cfg(test)]
mod tests {
    fn recursive_in_test(n: usize) -> usize {
        if n == 0 { 0 } else { recursive_in_test(n - 1) }
    }
}
