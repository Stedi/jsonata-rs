//! Evaluate one file in a fresh process so peak RSS belongs to this sample.
use std::fs;
use std::io::{self, Write};
use std::time::Instant;

use jsonata_core::value::JValue;
use nix::sys::resource::{getrusage, UsageWho};
use nix::sys::time::TimeValLike;
use serde_json::json;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

fn measure(run: impl FnOnce() -> Result<String>) -> Result<(String, serde_json::Value)> {
    let before = getrusage(UsageWho::RUSAGE_SELF)?;
    let start = Instant::now();
    let output = run()?;
    let elapsed = start.elapsed();
    let after = getrusage(UsageWho::RUSAGE_SELF)?;
    let cpu = after.user_time() + after.system_time() - before.user_time() - before.system_time();

    let stats = json!({
        "seconds": elapsed.as_secs_f64(),
        "cpu": cpu.num_microseconds() as f64 / 1e6,
        "peak_bytes": after.max_rss() as u64 * if cfg!(target_os = "macos") { 1 } else { 1024 },
    });
    Ok((output, stats))
}

fn main() -> Result<()> {
    let mut args = std::env::args().skip(1);
    let engine = args.next().ok_or("missing engine")?;
    let input_path = args.next().ok_or("missing input file")?;
    let expr = args.next().ok_or("missing expression")?;
    let expected_path = args.next().ok_or("missing expected output file")?;
    let input = fs::read_to_string(input_path)?;
    let (output, stats) = match engine.as_str() {
        "jsonata-rs" => {
            let compiled = jsonata_rs::Expression::parse(&expr)?;
            measure(|| Ok(compiled.evaluate_json(&input)?.ok_or("undefined result")?))?
        }
        "jsonata-core" => {
            let compiled = jsonata_core::Expression::compile(&expr)?;
            measure(|| {
                let data = JValue::from_json_str(&input)?;
                Ok(compiled.evaluate(&data)?.to_json_string()?)
            })?
        }
        _ => return Err("unknown engine".into()),
    };

    drop(input);
    if output.as_bytes() != fs::read(expected_path)? {
        return Err("output differs from the generated reference".into());
    }
    writeln!(io::stdout().lock(), "{stats}")?;
    Ok(())
}
