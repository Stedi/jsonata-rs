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
fn cli_evaluates_input_file_via_reader() {
    let dir = std::env::temp_dir();
    let path = dir.join(format!("jsonata_cli_test_{}.json", std::process::id()));
    std::fs::write(
        &path,
        r#"{"batches":[{"events":[{"status":500,"duration":12},{"status":200,"duration":5},{"status":503,"duration":30}]}]}"#,
    )
    .expect("write temp input");
    let output = Command::new(env!("CARGO_BIN_EXE_jsonata"))
        .args([
            "-i",
            path.to_str().expect("utf8 path"),
            "$sum(batches.events[status >= 500].duration)",
        ])
        .output()
        .expect("failed to execute jsonata binary");
    let _ = std::fs::remove_file(&path);

    assert!(output.status.success(), "stderr: {:?}", output.stderr);
    assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "42");
}

#[test]
fn cli_reports_unknown_flag_with_context() {
    let output = Command::new(env!("CARGO_BIN_EXE_jsonata"))
        .arg("--unknown-flag")
        .output()
        .expect("failed to execute jsonata binary");

    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("--unknown-flag") && stderr.contains("Usage:"),
        "unexpected stderr: {stderr}"
    );
}

#[test]
fn cli_missing_input_file_writes_stderr_and_exits_nonzero() {
    let output = Command::new(env!("CARGO_BIN_EXE_jsonata"))
        .args(["-i", "/nonexistent/jsonata_missing_cli_test.json", "a"])
        .output()
        .expect("failed to execute jsonata binary");

    assert!(!output.status.success());
    assert!(
        output.stdout.is_empty(),
        "expected empty stdout, got: {:?}",
        String::from_utf8_lossy(&output.stdout)
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("Could not open the JSON input file"),
        "unexpected stderr: {stderr}"
    );
}

#[test]
fn cli_eval_error_on_input_file_writes_stderr_and_exits_nonzero() {
    let dir = std::env::temp_dir();
    let path = dir.join(format!("jsonata_cli_err_{}.json", std::process::id()));
    std::fs::write(&path, r#"{"a":[{"b":2},{"b":"x"}]}"#).expect("write temp input");
    let output = Command::new(env!("CARGO_BIN_EXE_jsonata"))
        .args(["-i", path.to_str().expect("utf8 path"), "$sum(a.b)"])
        .output()
        .expect("failed to execute jsonata binary");
    let _ = std::fs::remove_file(&path);

    assert!(!output.status.success());
    assert!(
        output.stdout.is_empty(),
        "expected empty stdout, got: {:?}",
        String::from_utf8_lossy(&output.stdout)
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("T0412"), "unexpected stderr: {stderr}");
}
