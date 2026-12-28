// Fixture for `wrapper_forwarding`: delegating wrapper omitting a defaulted trait method.

trait SampleSeam {
    fn required_op(&self);
    fn defaulted_hint(&self) {}
    fn extra_default(&self) {}
}

struct GoodWrapper;

impl SampleSeam for GoodWrapper {
    fn required_op(&self) {}
    fn defaulted_hint(&self) {}
    fn extra_default(&self) {}
}

struct BadWrapper;

impl SampleSeam for BadWrapper {
    fn required_op(&self) {}
    // Missing `defaulted_hint` and `extra_default`
}
