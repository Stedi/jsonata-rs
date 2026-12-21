mod cases;
mod fixtures;
#[cfg(test)]
mod tests;

use anyhow::{ensure, Context, Result};
use cases::{write_cases, Case};
use fixtures::{copy_asset, Pending, Plan};
use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::Command;

#[derive(Default)]
struct Summary {
    active: usize,
    skipped: usize,
}

fn import(suite: &Path, plan: Plan) -> Result<Summary> {
    ensure!(
        plan.conflicts.is_empty(),
        "Upstream expectations changed in {:?}. Resolve the differences before advancing the release.",
        plan.conflicts
    );
    let mut summary = Summary::default();
    let mut additions: BTreeMap<PathBuf, Vec<Case>> = BTreeMap::new();
    let mut expressions = BTreeMap::new();
    for Pending {
        mut case,
        destination,
        dataset,
        expression,
    } in plan.pending
    {
        if let Some(dataset) = dataset {
            copy_asset(
                &dataset,
                &suite
                    .join("datasets")
                    .join(dataset.file_name().context("Missing dataset filename")?),
            )?;
        }
        let category = if let Some(reason) = case.unsupported() {
            case.record_skip(reason);
            summary.skipped += 1;
            "skip"
        } else {
            summary.active += 1;
            "groups"
        };
        let path = suite.join(category).join(destination);
        if let Some(source) = expression {
            let asset =
                path.with_file_name(source.file_name().context("Missing expression filename")?);
            if let Some(other) = expressions.insert(asset.clone(), source.clone()) {
                ensure!(
                    source == other,
                    "Multiple upstream expressions map to {}",
                    asset.display()
                );
            }
        }
        additions.entry(path).or_default().push(case);
    }
    for (asset, source) in expressions {
        copy_asset(&source, &asset)?;
    }
    for (path, new_cases) in additions {
        let mut cases = if path.try_exists()? {
            Case::read(&path)?
        } else {
            Vec::new()
        };
        cases.extend(new_cases);
        write_cases(&path, &cases)?;
    }
    Ok(summary)
}

fn revision(checkout: &Path, reference: &str) -> Result<String> {
    let output = Command::new("git")
        .current_dir(checkout)
        .args(["rev-parse", "--verify", reference])
        .output()?;
    ensure!(
        output.status.success(),
        "Could not resolve {reference} in {}",
        checkout.display()
    );
    Ok(String::from_utf8(output.stdout)?.trim().to_string())
}

fn main() -> Result<()> {
    let args: Vec<_> = env::args().collect();
    let usage = "Usage: cargo xtask sync-jsonata <upstream-checkout> <release-tag>";
    if matches!(args.last().map(String::as_str), Some("--help" | "-h")) {
        writeln!(io::stdout(), "{usage}")?;
        return Ok(());
    }
    let [_, command, path, tag] = args.as_slice() else {
        anyhow::bail!("{usage}");
    };
    ensure!(command == "sync-jsonata", "{usage}");
    let checkout = Path::new(path)
        .canonicalize()
        .context("Missing upstream checkout")?;
    let sha = revision(&checkout, "HEAD")?;
    ensure!(
        sha == revision(&checkout, &format!("refs/tags/{tag}^{{commit}}"))?,
        "The upstream checkout is not at {tag}"
    );
    let suite = Path::new("tests/testsuite");
    let plan = Plan::discover(&checkout.join("test/test-suite"), suite)?;
    let summary = import(suite, plan)?;
    fs::write(suite.join("UPSTREAM"), format!("{tag} {sha}\n"))?;

    writeln!(
        io::stdout(),
        "Updates the test suite to [JSONata {tag}](https://github.com/jsonata-js/jsonata/tree/{sha}/test/test-suite).\n\n\
         Adds {} active cases and {} skipped cases with assertions the harness cannot check.",
        summary.active,
        summary.skipped,
    )?;
    Ok(())
}
