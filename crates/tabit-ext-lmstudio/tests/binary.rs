//! Keep the standalone relay executable in Cargo's test build graph:
//! tabit-core's provider-relay tests stage this binary as a real
//! extension package, and a binary-only package without integration
//! tests would otherwise produce only its unit-test harness.

#[test]
fn relay_binary_is_built_for_cross_process_tests() {
    assert!(std::path::Path::new(env!("CARGO_BIN_EXE_lmstudio-ext")).is_file());
}
