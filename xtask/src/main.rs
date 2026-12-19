mod cases;
mod classify;
mod fixtures;
mod issues;
mod probe;
#[cfg(test)]
mod tests;

use anyhow::{ensure, Context, Result};
use cases::{write_cases, Case};
use classify::{Builtins, Outcome};
use fixtures::{checked, copy_asset, Pending, Plan};
use issues::Failures;
use probe::Probe;
use std::collections::{BTreeMap, BTreeSet};
use std::env;
use std::fmt::Write as _;
use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::Command;

#[derive(Default)]
struct Summary {
    passing: usize,
    skipped: usize,
    failures: Failures,
}

fn import(suite: &Path, builtins: &Builtins, pending: Vec<Pending>) -> Result<Summary> {
    let mut summary = Summary::default();
    if pending.is_empty() {
        return Ok(summary);
    }
    let mut probe = Probe::build()?;
    let mut additions: BTreeMap<PathBuf, Vec<Case>> = BTreeMap::new();
    let mut expressions = BTreeMap::new();
    for Pending {
        mut case,
        upstream_path,
        index,
        destination,
        dataset,
        expression,
    } in pending
    {
        if let Some(dataset) = dataset {
            copy_asset(
                &dataset,
                &suite
                    .join("datasets")
                    .join(dataset.file_name().context("Missing dataset filename")?),
            )?;
        }
        let group = destination
            .parent()
            .and_then(Path::to_str)
            .context("Invalid fixture group")?;
        let outcome = builtins.classify(&mut case, group, expression.as_deref(), |case| {
            probe.check(case, expression.as_deref())
        })?;
        let category = if matches!(outcome, Outcome::Skipped(_)) {
            "skip"
        } else {
            "groups"
        };
        let path = suite.join(category).join(destination);
        if let Outcome::Failed { reason, .. } | Outcome::Skipped(reason) = &outcome {
            writeln!(
                std::io::stdout(),
                "{} (upstream case {index}): {reason}",
                path.display()
            )?;
        }
        match outcome {
            Outcome::Passed => summary.passing += 1,
            Outcome::Failed { function, reason } => {
                summary
                    .failures
                    .entry(function)
                    .or_default()
                    .push(issues::Failure::new(
                        &case,
                        expression.as_deref(),
                        upstream_path,
                        index,
                        reason,
                    )?);
            }
            Outcome::Skipped(_) => summary.skipped += 1,
        }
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

fn report(
    tag: &str,
    sha: &str,
    builtins: &Builtins,
    conflicts: &BTreeSet<PathBuf>,
) -> Result<String> {
    let mut text = format!("# Upstream JSONata\n\nRelease [{tag}](https://github.com/jsonata-js/jsonata/releases/tag/{tag}) (`{sha}`).\n\n## Built-in functions\n\n");
    for (name, implemented) in &builtins.0 {
        let status = if *implemented {
            "registered"
        } else {
            "missing"
        };
        writeln!(text, "- `${name}` ({status} in Rust)")?;
    }
    if !conflicts.is_empty() {
        text.push_str("\n## Changed expectations for existing cases\n\n");
        for path in conflicts {
            writeln!(text, "- `{}`", path.display())?;
        }
    }
    Ok(text)
}

fn main() -> Result<()> {
    let args: Vec<_> = env::args().collect();
    let usage = "Usage: cargo xtask sync-jsonata <upstream-checkout> <release-tag>";
    if matches!(args.last().map(String::as_str), Some("--help" | "-h")) {
        writeln!(std::io::stdout(), "{usage}")?;
        return Ok(());
    }
    let [_, command, path, tag] = args.as_slice() else {
        anyhow::bail!("{usage}");
    };
    if command == "report-failures" {
        return issues::report(Path::new(path), tag);
    }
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
    let builtins = Builtins::read(checked(&checkout.join("src/jsonata.js"))?)?;
    let plan = Plan::discover(&checkout.join("test/test-suite"), suite)?;
    let summary = import(suite, &builtins, plan.pending)?;
    if let Some(path) = env::var_os("JSONATA_FAILURES") {
        fs::write(path, serde_json::to_vec(&summary.failures)?)?;
    }
    let text = report(tag, &sha, &builtins, &plan.conflicts)?;
    fs::write(suite.join("UPSTREAM.md"), &text)?;
    let counts = format!(
        "Imported {} passing, {} failing, and {} skipped cases.",
        summary.passing,
        summary.failures.values().map(Vec::len).sum::<usize>(),
        summary.skipped
    );
    writeln!(std::io::stdout(), "{counts}")?;
    if let Some(path) = env::var_os("GITHUB_STEP_SUMMARY") {
        let mut file = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)?;
        writeln!(file, "{counts}\n")?;
        if !plan.conflicts.is_empty() {
            writeln!(file, "> [!WARNING]\n> Upstream changed expectations in {} files. The importer kept the existing cases.\n", plan.conflicts.len())?;
        }
        issues::write_summary(&mut file, &summary.failures, &sha)?;
        write!(file, "\n{text}")?;
    }
    Ok(())
}
