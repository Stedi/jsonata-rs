use crate::cases::{write_cases, Case};
use anyhow::{bail, ensure, Context, Result};
use serde_json::Value;
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;
use tempfile::TempDir;
use wait_timeout::ChildExt;

fn test_binary(args: &[&str]) -> Result<PathBuf> {
    let output = Command::new("cargo")
        .args([
            "test",
            "--locked",
            "--test",
            "testsuite",
            "--no-run",
            "--message-format=json-render-diagnostics",
        ])
        .args(args)
        .stderr(Stdio::inherit())
        .output()?;
    ensure!(
        output.status.success(),
        "could not build testsuite for {args:?}"
    );
    for line in std::str::from_utf8(&output.stdout)?.lines() {
        let message: Value = serde_json::from_str(line)?;
        if message["reason"] == "compiler-artifact"
            && message["target"]["name"] == "testsuite"
            && message["target"]["kind"][0] == "test"
        {
            return Ok(message["executable"]
                .as_str()
                .context("missing executable")?
                .into());
        }
    }
    bail!("Cargo did not produce a testsuite executable")
}

// build.rs generates one test for this path. Replace its contents between
// invocations so every case runs in isolation without rebuilding the suite.
pub struct Probe {
    scratch: TempDir,
    runners: [(&'static str, Command); 2],
}

impl Probe {
    pub fn build(suite: &Path) -> Result<Self> {
        let scratch = tempfile::Builder::new()
            .prefix("upstream-sync-")
            .tempdir_in(suite.join("groups"))?;
        fs::write(
            scratch.path().join("case.json"),
            r#"{"expr":"1","result":1}"#,
        )?;
        let suffix = scratch
            .path()
            .file_name()
            .unwrap()
            .to_str()
            .unwrap()
            .replace('-', "_")
            .to_ascii_lowercase();
        let test = format!("test_tests_testsuite_groups_{suffix}_case_json");

        let mut native = Command::new(test_binary(&["--all-features"])?);
        native.args(["--exact", &test]);
        let wasm = test_binary(&["--target", "wasm32-wasip1"])?;
        let compiled = scratch.path().join("testsuite.cwasm");
        let status = Command::new("wasmtime")
            .args(["compile", "-C", "cache=n"])
            .arg(wasm)
            .arg("-o")
            .arg(&compiled)
            .status()?;
        ensure!(status.success(), "Wasmtime compilation failed");
        let mut wasi = Command::new("wasmtime");
        wasi.args(["run", "-C", "cache=n", "--allow-precompiled", "--dir=."])
            .arg(compiled)
            .args(["--exact", &test]);
        let mut probe = Self {
            scratch,
            runners: [("native Rust", native), ("WASI", wasi)],
        };
        if let Some(reason) = probe.run()? {
            bail!("Fixture runner smoke test {reason}");
        }
        Ok(probe)
    }

    pub fn check(&mut self, case: &Case, expression: Option<&Path>) -> Result<Option<String>> {
        if let Some(path) = expression {
            fs::copy(path, self.scratch.path().join(path.file_name().unwrap()))?;
        }
        write_cases(
            &self.scratch.path().join("case.json"),
            std::slice::from_ref(case),
        )?;
        self.run()
    }

    fn run(&mut self) -> Result<Option<String>> {
        let log = self.scratch.path().join("runner.log");
        for (name, command) in &mut self.runners {
            // A failing test can fill a pipe before wait_timeout returns.
            let output = File::create(&log)?;
            let mut child = command.stdout(output.try_clone()?).stderr(output).spawn()?;
            let Some(status) = child.wait_timeout(Duration::from_secs(10))? else {
                child.kill()?;
                child.wait()?;
                return Ok(Some(format!("{name} timed out")));
            };
            let output = fs::read_to_string(&log)?;
            ensure!(
                output.lines().any(|s| s == "running 1 test"),
                "{name} fixture did not start:\n{output}"
            );
            if !status.success() {
                return Ok(Some(format!("failed on {name}")));
            }
            ensure!(
                output.contains("1 passed"),
                "Expected one passing test:\n{output}"
            );
        }
        Ok(None)
    }
}
