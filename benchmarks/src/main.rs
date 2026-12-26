use std::error::Error;
use std::hint::black_box;
use std::io::{self, Write};
use std::time::Instant;

use jsonata_core::value::JValue;
use serde::Deserialize;
use serde_json::json;

type Result<T> = std::result::Result<T, Box<dyn Error>>;

#[derive(Deserialize)]
struct Workload {
    id: String,
    expr: String,
    input: String,
}

fn measure(min_ns: u128, mut run: impl FnMut() -> Result<String>) -> Result<(u64, u128, String)> {
    let mut iterations = 1;
    let mut calibrated = min_ns == 0;
    loop {
        let start = Instant::now();
        for _ in 1..iterations {
            black_box(run()?);
        }
        let output = run()?;
        let elapsed = start.elapsed().as_nanos();
        if calibrated {
            return Ok((iterations, elapsed, output));
        }
        calibrated = elapsed >= min_ns;
        if !calibrated {
            iterations *= 2;
        }
    }
}

fn main() -> Result<()> {
    let mut args = std::env::args().skip(1);
    let engine = args.next().ok_or("missing engine")?;
    let min_ns = args.next().ok_or("missing sample duration")?.parse()?;
    let workloads: Vec<Workload> = serde_json::from_reader(io::stdin().lock())?;
    let mut stdout = io::stdout().lock();
    for Workload { id, expr, input } in workloads {
        let (iterations, elapsed, output) = match engine.as_str() {
            "jsonata-rs" => {
                let compiled = jsonata_rs::Expression::parse(&expr)?;
                measure(min_ns, || {
                    Ok(compiled
                        .evaluate_json(&input)?
                        .unwrap_or_else(|| "null".into()))
                })?
            }
            "jsonata-core" => {
                let compiled = jsonata_core::Expression::compile(&expr)?;
                measure(min_ns, || {
                    let data = JValue::from_json_str(&input)?;
                    Ok(compiled.evaluate(&data)?.to_json_string()?)
                })?
            }
            _ => return Err("unknown engine".into()),
        };
        writeln!(
            stdout,
            "{}",
            json!({ "id": id, "iterations": iterations, "elapsed": elapsed, "output": output })
        )?;
    }
    Ok(())
}
