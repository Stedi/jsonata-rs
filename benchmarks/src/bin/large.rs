//! Evaluate one file in a fresh process so peak RSS belongs to this sample.
use std::fs;
use std::io::{self, Write};
use std::time::Instant;

use jsonata_rs::Expression;
use nix::sys::resource::{getrusage, UsageWho};
use nix::sys::time::TimeValLike;
use serde_json::json;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args().skip(1);
    let input_path = args.next().ok_or("missing input file")?;
    let expr = Expression::parse(&args.next().ok_or("missing expression")?)?;
    let expected_path = args.next().ok_or("missing expected output file")?;
    let input = fs::read_to_string(input_path)?;

    let before = getrusage(UsageWho::RUSAGE_SELF)?;
    let start = Instant::now();
    let output = expr.evaluate_json(&input)?.ok_or("undefined result")?;
    let elapsed = start.elapsed();
    let after = getrusage(UsageWho::RUSAGE_SELF)?;
    let cpu = after.user_time() + after.system_time() - before.user_time() - before.system_time();

    drop(input);
    if output.as_bytes() != fs::read(expected_path)? {
        return Err("output differs from the generated reference".into());
    }
    let stats = json!({
        "seconds": elapsed.as_secs_f64(),
        "cpu": cpu.num_microseconds() as f64 / 1e6,
        "peak_bytes": after.max_rss() as u64 * if cfg!(target_os = "macos") { 1 } else { 1024 },
    });
    writeln!(io::stdout().lock(), "{stats}")?;
    Ok(())
}
