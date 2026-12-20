#![cfg(not(target_arch = "wasm32"))]

use std::process::Command;

#[test]
fn cli_evaluates_expression() {
    let output = Command::new(env!("CARGO_BIN_EXE_jsonata"))
        .arg("1 + 2")
        .output()
        .expect("failed to execute jsonata binary");

    assert!(output.status.success(), "stderr: {:?}", output.stderr);
    assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "3");
}

#[test]
fn cli_evaluates_expression_with_input() {
    let output = Command::new(env!("CARGO_BIN_EXE_jsonata"))
        .args(["a.b", r#"{"a": {"b": 42}}"#])
        .output()
        .expect("failed to execute jsonata binary");

    assert!(output.status.success(), "stderr: {:?}", output.stderr);
    assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "42");
}

#[test]
fn cli_ast_flag_prints_parsed_ast() {
    let output = Command::new(env!("CARGO_BIN_EXE_jsonata"))
        .args(["--ast", "1 + 2"])
        .output()
        .expect("failed to execute jsonata binary");

    assert!(output.status.success(), "stderr: {:?}", output.stderr);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("Add"), "unexpected stdout: {stdout}");
    assert!(stdout.contains("1.0"), "unexpected stdout: {stdout}");
    assert!(stdout.contains("2.0"), "unexpected stdout: {stdout}");
    assert!(
        !stdout.contains("kind: Empty"),
        "unexpected empty AST: {stdout}"
    );
}

#[test]
fn cli_help_and_version_succeed() {
    for flag in ["--help", "-h", "--version", "-V"] {
        let output = Command::new(env!("CARGO_BIN_EXE_jsonata"))
            .arg(flag)
            .output()
            .expect("failed to execute jsonata binary");
        assert!(
            output.status.success(),
            "{flag} stderr: {:?}",
            output.stderr
        );
        assert!(!output.stdout.is_empty(), "{flag} printed empty stdout");
    }
}

#[test]
fn cli_unknown_flag_fails() {
    let output = Command::new(env!("CARGO_BIN_EXE_jsonata"))
        .arg("--bogus")
        .output()
        .expect("failed to execute jsonata binary");

    assert!(!output.status.success());
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("--bogus"),
        "unexpected stderr: {:?}",
        output.stderr
    );
}
