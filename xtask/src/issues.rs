use crate::cases::Case;
use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashSet};
use std::env;
use std::fs;
use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

pub type Failures = BTreeMap<String, Vec<Failure>>;

#[derive(Serialize, Deserialize)]
pub struct Failure {
    id: String,
    path: String,
    index: usize,
    reason: String,
    expression: String,
    expected: String,
}

impl Failure {
    pub fn new(
        case: &Case,
        file: Option<&Path>,
        path: String,
        index: usize,
        reason: String,
    ) -> Result<Self> {
        let expression = match file {
            Some(path) => fs::read_to_string(path)?,
            None => case.text("expr").context("Missing expression")?.to_owned(),
        };
        // Match the same case across releases even if its index or description changes.
        // hash-object without -w leaves the checkout untouched.
        let mut child = Command::new("git")
            .args(["hash-object", "--stdin"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()?;
        write!(
            child.stdin.take().unwrap(),
            "{}\n{expression}",
            case.keys().0
        )?;
        let output = child.wait_with_output()?;
        ensure!(output.status.success(), "Could not identify failing case");
        let id = String::from_utf8(output.stdout)?.trim().to_owned();
        Ok(Self {
            id,
            path,
            index,
            reason,
            expression,
            expected: case.expected(),
        })
    }
}

fn code(text: &str) -> String {
    let line = text.lines().map(str::trim).collect::<Vec<_>>().join(" ");
    let mut short: String = line.chars().take(120).collect();
    if short.len() < line.len() {
        short.push('…');
    }
    // Keep upstream text inside the code span even when it contains backticks.
    let width = short.split(|c| c != '`').map(str::len).max().unwrap_or(0);
    let fence = "`".repeat(width + 1);
    format!("{fence} {short} {fence}")
}

fn marker(function: &str) -> String {
    format!("<!-- jsonata-sync:{function} ")
}

fn ids<'a>(item: &'a Value, function: &str) -> Option<&'a str> {
    if item["user"]["login"] != "github-actions[bot]" || item.get("pull_request").is_some() {
        return None;
    }
    item["body"]
        .as_str()?
        .lines()
        .next()?
        .strip_prefix(&marker(function))?
        .strip_suffix(" -->")
}

fn description(function: &str, cases: &[&Failure], tag: &str, run: &str) -> String {
    let example = cases
        .iter()
        .min_by_key(|case| case.expression.len() + case.expected.len())
        .unwrap();
    let keys = cases
        .iter()
        .map(|case| case.id.as_str())
        .collect::<Vec<_>>()
        .join(" ");
    let count = cases.len();
    let plural = if count == 1 { "" } else { "s" };
    let upstream = "https://github.com/jsonata-js/jsonata";
    format!(
        "{}{keys} -->\n[JSONata {tag}]({upstream}/releases/tag/{tag}) · [{count} new failing case{plural}]({run})\n\n\
        [Case {}]({upstream}/blob/{tag}/test/test-suite/groups/{}) {}. Expected {} from {}.",
        marker(function), example.index, example.path, example.reason,
        code(&example.expected), code(&example.expression)
    )
}

fn list(endpoint: &str) -> Result<Vec<Value>> {
    let output = Command::new("gh")
        .args(["api", "--method", "GET", "--paginate", "--slurp", endpoint])
        .stderr(Stdio::inherit())
        .output()?;
    ensure!(output.status.success(), "Could not list {endpoint}");
    let pages: Vec<Vec<Value>> = serde_json::from_slice(&output.stdout)?;
    Ok(pages.into_iter().flatten().collect())
}

fn plan(
    function: &str,
    cases: &[Failure],
    tag: &str,
    run: &str,
    issues: &[Value],
    comments: impl Fn(u64) -> Result<Vec<Value>>,
) -> Result<Option<Value>> {
    let mut seen = HashSet::new();
    let mut open = None;
    for issue in issues {
        let Some(keys) = ids(issue, function) else {
            continue;
        };
        seen.extend(keys.split_whitespace().map(str::to_owned));
        let number = issue["number"]
            .as_u64()
            .context("Missing GitHub issue number")?;
        if issue["state"] == "open" {
            open = Some(number);
        }
        if issue["comments"] != 0 {
            for comment in comments(number)? {
                if let Some(keys) = ids(&comment, function) {
                    seen.extend(keys.split_whitespace().map(str::to_owned));
                }
            }
        }
    }
    let new: Vec<_> = cases
        .iter()
        .filter(|case| seen.insert(case.id.clone()))
        .collect();
    if new.is_empty() {
        return Ok(None);
    }
    let body = description(function, &new, tag, run);
    let update = match open {
        Some(number) => json!({"number": number, "body": body}),
        None => {
            json!({"title": format!("bug: ${function} fails upstream JSONata tests"), "body": body})
        }
    };
    Ok(Some(update))
}

// Only plan changes here. The workflow publishes these after creating the verified branch.
pub fn report(path: &Path, tag: &str) -> Result<()> {
    let failures: Failures = serde_json::from_slice(&fs::read(path)?)?;
    if failures.is_empty() {
        return Ok(());
    }
    let repo = env::var("GITHUB_REPOSITORY")?;
    let run = format!(
        "https://github.com/{repo}/actions/runs/{}",
        env::var("GITHUB_RUN_ID")?
    );
    let endpoint = format!("repos/{repo}/issues");
    let issues = list(&format!(
        "{endpoint}?state=all&creator=github-actions%5Bbot%5D&per_page=100"
    ))?;
    for (function, cases) in failures {
        if let Some(update) = plan(&function, &cases, tag, &run, &issues, |number| {
            list(&format!("{endpoint}/{number}/comments?per_page=100"))
        })? {
            println!("{update}");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn failure(expr: &str, index: usize) -> Result<Failure> {
        let input = json!({"expr": expr, "result": 1});
        let case = Case::parse(&input.to_string())?.remove(0);
        Failure::new(
            &case,
            None,
            "function-sum/example.json".into(),
            index,
            "failed on WASI".into(),
        )
    }

    fn bot_issue(body: &Value) -> Value {
        json!({"user":{"login":"github-actions[bot]"},"number":42,"state":"open","body":body,"comments":0})
    }

    #[test]
    fn one_concise_example_per_function() -> Result<()> {
        let cases = [failure("$sum([1,2])", 1)?, failure("$sum([])", 2)?];
        let update = plan("sum", &cases, "v1.0.0", "run", &[], |_| unreachable!())?.unwrap();
        assert!(update["title"].as_str().unwrap().contains("$sum"));
        let body = update["body"].as_str().unwrap();
        assert!(body.contains("[2 new failing cases](run)"));
        assert!(body.contains("[Case 2](https://github.com/jsonata-js/jsonata/blob/v1.0.0/test/test-suite/groups/function-sum/example.json)"));
        assert!(body.contains("Expected ` 1 ` from ` $sum([]) `"));
        assert!(!body.contains("$sum([1,2])"));
        Ok(())
    }

    #[test]
    fn later_releases_report_only_unseen_cases_once() -> Result<()> {
        let first = failure("$sum([])", 1)?;
        let mut issue = bot_issue(&json!(description("sum", &[&first], "v1", "run")));
        let cases = [failure("$sum([])", 2)?, failure("$sum([1,2])", 3)?];
        let update = plan(
            "sum",
            &cases,
            "v2",
            "run",
            std::slice::from_ref(&issue),
            |_| unreachable!(),
        )?
        .unwrap();
        assert_eq!(update["number"], 42);
        assert!(update.get("title").is_none());
        let body = update["body"].as_str().unwrap();
        assert!(body.contains("1 new failing case]"));
        assert!(!body.contains("$sum([])"));

        issue["comments"] = json!(1);
        for state in ["open", "closed"] {
            issue["state"] = json!(state);
            let retry = plan(
                "sum",
                &cases,
                "v3",
                "run",
                std::slice::from_ref(&issue),
                |number| {
                    assert_eq!(number, 42);
                    Ok(vec![bot_issue(&update["body"])])
                },
            )?;
            assert!(retry.is_none());
        }
        Ok(())
    }

    #[test]
    fn ignore_unrelated_issues_and_pull_requests() -> Result<()> {
        let case = failure("$sum([])", 1)?;
        let report = json!(description("sum", &[&case], "v1", "run"));
        let mut other = bot_issue(&report);
        other["user"]["login"] = json!("contributor");
        let mut pr = bot_issue(&report);
        pr["pull_request"] = json!({});
        let unrelated = bot_issue(&json!(description("sumExtra", &[&case], "v1", "run")));
        let update = plan(
            "sum",
            &[case],
            "v1",
            "run",
            &[other, pr, unrelated],
            |_| unreachable!(),
        )?
        .unwrap();
        assert!(update.get("title").is_some());
        Ok(())
    }

    #[test]
    fn upstream_content_stays_in_a_short_code_span() {
        let text = format!("foo `bar`\n\n@team {}", "😀".repeat(200));
        let rendered = code(&text);
        assert!(!rendered.contains('\n'));
        assert!(rendered.starts_with("`` foo `bar`"));
        assert!(rendered.ends_with("… ``"));
    }
}
