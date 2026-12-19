use crate::cases::Case;
use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha1_smol::Sha1;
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
        // Keep existing issue markers compatible with Git's blob IDs.
        let content = format!("{}\n{expression}", case.keys()?.0);
        let mut hash = Sha1::new();
        hash.update(format!("blob {}\0", content.len()).as_bytes());
        hash.update(content.as_bytes());
        Ok(Self {
            id: hash.digest().to_string(),
            path,
            index,
            reason,
            expression,
            expected: case.expected()?,
        })
    }
}

pub fn write_summary(mut out: impl Write, failures: &Failures, sha: &str) -> Result<()> {
    if failures.is_empty() {
        return Ok(());
    }
    writeln!(out, "\n## Failing cases added to the active suite")?;
    let groups = format!("https://github.com/jsonata-js/jsonata/blob/{sha}/test/test-suite/groups");
    for (function, cases) in failures {
        writeln!(out, "\n### `${function}` ({})\n", cases.len())?;
        for case in cases {
            writeln!(
                out,
                "- [`{}` case {}]({groups}/{}) {}",
                case.path, case.index, case.path, case.reason
            )?;
        }
    }
    Ok(())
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
    if item.pointer("/user/login")?.as_str()? != "github-actions[bot]"
        || item.get("pull_request").is_some()
    {
        return None;
    }
    item.get("body")?
        .as_str()?
        .lines()
        .next()?
        .strip_prefix(&marker(function))?
        .strip_suffix(" -->")
}

fn description(function: &str, cases: &[&Failure], tag: &str, run: &str) -> Option<String> {
    let example = cases
        .iter()
        .min_by_key(|case| case.expression.len() + case.expected.len())?;
    let keys = cases
        .iter()
        .map(|case| case.id.as_str())
        .collect::<Vec<_>>()
        .join(" ");
    let count = cases.len();
    let plural = if count == 1 { "" } else { "s" };
    let upstream = "https://github.com/jsonata-js/jsonata";
    Some(format!(
        "{}{keys} -->\n[JSONata {tag}]({upstream}/releases/tag/{tag}) · [{count} new failing case{plural}]({run})\n\n\
        [Case {}]({upstream}/blob/{tag}/test/test-suite/groups/{}) {}. Expected {} from {}.",
        marker(function), example.index, example.path, example.reason,
        code(&example.expected), code(&example.expression)
    ))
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
    let Some(body) = description(function, &new, tag, run) else {
        return Ok(None);
    };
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
            writeln!(std::io::stdout(), "{update}")?;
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
    fn summary_and_issue_use_the_same_upstream_case() -> Result<()> {
        let fixture = Case::parse(r#"{"expr":"$contains(\"Hello World\", nothing)","dataset":null,"bindings":{},"undefinedResult":true}"#)?.remove(0);
        let case = Failure::new(
            &fixture,
            None,
            "function-contains/case007.json".into(),
            1,
            "failed on native Rust".into(),
        )?;
        // Recorded by the former git hash-object implementation for v2.3.3.
        assert_eq!(case.id, "f9e35b2ffa84b5a1fcf07cc1a32f9171fb041071");
        let failures = Failures::from([("contains".into(), vec![case])]);
        let mut output = Vec::new();
        write_summary(&mut output, &failures, "revision")?;
        let summary = String::from_utf8(output)?;
        assert!(summary.contains("`$contains` (1)"));
        assert!(
            summary.contains("blob/revision/test/test-suite/groups/function-contains/case007.json")
        );
        let issue = plan(
            "contains",
            &failures["contains"],
            "v2.3.3",
            "run",
            &[],
            |_| unreachable!(),
        )?
        .unwrap();
        assert_eq!(
            ids(&bot_issue(&issue["body"]), "contains"),
            Some(failures["contains"][0].id.as_str())
        );
        Ok(())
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
