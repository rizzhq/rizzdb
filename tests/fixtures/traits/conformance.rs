// Fixture for `trait_conformance`: unregistered `impl` of a regulated contract trait.

struct EnrolledImpl;
struct UnregisteredImpl;
struct TestOnlyMock;

impl RegulatedTrait for EnrolledImpl {}

impl RegulatedTrait for UnregisteredImpl {} // VIOLATION: unregistered impl

#[cfg(test)]
mod tests {
    use super::TestOnlyMock;
    impl RegulatedTrait for TestOnlyMock {}
}
