//! Smoke check for the standalone `plak-gateway` executable.
//!
//! Having an integration test target also causes `cargo test --no-run` to
//! build the `plak-gateway` binary artifact for the repository gate.

use std::process::Command;

#[test]
fn help_exits_cleanly() {
    let output = Command::new(env!("CARGO_BIN_EXE_plak-gateway"))
        .arg("--help")
        .output();
    let Ok(output) = output else {
        panic!("plak-gateway --help failed to spawn");
    };
    assert!(
        output.status.success(),
        "plak-gateway --help failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("plak-gateway"),
        "unexpected help output: {stdout}"
    );
}
