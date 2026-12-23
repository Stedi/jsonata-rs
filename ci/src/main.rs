//! Run additional Rust and Clippy lints on lines added or modified since a base ref.

use serde_json::Value;
use std::collections::{BTreeSet, HashMap};
use std::io::{self, Write};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;
type Changes = HashMap<PathBuf, Vec<Range<usize>>>;

fn run_git(repo_dir: &Path, args: &[&str]) -> Result<String> {
    let output = Command::new("git")
        .current_dir(repo_dir)
        .args(args)
        .output()?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!("git {} failed: {}", args.join(" "), stderr.trim()).into());
    }
    Ok(String::from_utf8(output.stdout)?)
}

fn parse_hunk_new_range(line: &str) -> Option<Range<usize>> {
    let rest = line.strip_prefix("@@ ")?;
    let header = rest.split(" @@").next()?;
    let plus = header.split_whitespace().nth(1)?.strip_prefix('+')?;
    let (start_str, count_str) = match plus.split_once(',') {
        Some((s, c)) => (s, c),
        None => (plus, "1"),
    };
    let start: usize = start_str.parse().ok()?;
    let count: usize = count_str.parse().ok()?;
    (count > 0).then_some(start..start + count)
}

fn unquote_git_path(raw: &str) -> Result<String> {
    let trimmed = raw.trim_end_matches('\t');
    let Some(inner) = trimmed.strip_prefix('"').and_then(|s| s.strip_suffix('"')) else {
        return Ok(trimmed.to_owned());
    };
    let mut bytes = Vec::with_capacity(inner.len());
    let mut chars = inner.bytes().peekable();
    while let Some(b) = chars.next() {
        if b != b'\\' {
            bytes.push(b);
            continue;
        }
        let Some(esc) = chars.next() else {
            return Err("Truncated escape in git diff path".into());
        };
        match esc {
            b'"' | b'\\' => bytes.push(esc),
            b'a' => bytes.push(0x07),
            b'b' => bytes.push(0x08),
            b'f' => bytes.push(0x0c),
            b'n' => bytes.push(b'\n'),
            b'r' => bytes.push(b'\r'),
            b't' => bytes.push(b'\t'),
            b'v' => bytes.push(0x0b),
            b'0'..=b'7' => {
                let Some(d2) = chars.next() else {
                    return Err("Truncated octal escape in git diff path".into());
                };
                let Some(d3) = chars.next() else {
                    return Err("Truncated octal escape in git diff path".into());
                };
                let val = ((esc - b'0') << 6) | ((d2 - b'0') << 3) | (d3 - b'0');
                bytes.push(val);
            }
            other => bytes.push(other),
        }
    }
    Ok(String::from_utf8(bytes)?)
}

fn changed_lines(repo_dir: &Path, base: &str) -> Result<Changes> {
    let common = run_git(repo_dir, &["merge-base", base, "HEAD"])?;
    let common = common.trim();

    let diff = run_git(
        repo_dir,
        &[
            "-c",
            "core.quotepath=false",
            "diff",
            "--unified=0",
            "--find-renames",
            "--no-color",
            "--no-ext-diff",
            "--src-prefix=a/",
            "--dst-prefix=b/",
            common,
            "--",
            "*.rs",
        ],
    )?;

    let mut changes = Changes::new();
    let mut current_path: Option<PathBuf> = None;
    let mut in_header = false;

    for line in diff.lines() {
        if line.starts_with("diff --git ") {
            current_path = None;
            in_header = true;
        } else if in_header {
            if let Some(rest) = line.strip_prefix("+++ ") {
                let unquoted = unquote_git_path(rest)?;
                current_path = unquoted.strip_prefix("b/").map(PathBuf::from);
            } else if line.starts_with("@@ ") {
                in_header = false;
                if let (Some(path), Some(range)) = (&current_path, parse_hunk_new_range(line)) {
                    changes.entry(path.clone()).or_default().push(range);
                }
            }
        } else if line.starts_with("@@ ") {
            if let (Some(path), Some(range)) = (&current_path, parse_hunk_new_range(line)) {
                changes.entry(path.clone()).or_default().push(range);
            }
        }
    }

    Ok(changes)
}

struct Diagnostic {
    level: String,
    message: String,
    rendered: String,
    spans: Vec<Span>,
}

struct Span {
    file_name: PathBuf,
    line_start: usize,
    line_end: usize,
    is_primary: bool,
    expansion: Option<Box<Expansion>>,
}

struct Expansion {
    span: Span,
}

fn parse_span(value: &Value) -> Result<Span> {
    let file_name = value
        .get("file_name")
        .and_then(Value::as_str)
        .ok_or("Missing span.file_name")?;
    let line_start = value
        .get("line_start")
        .and_then(Value::as_u64)
        .and_then(|n| usize::try_from(n).ok())
        .ok_or("Missing span.line_start")?;
    let line_end = value
        .get("line_end")
        .and_then(Value::as_u64)
        .and_then(|n| usize::try_from(n).ok())
        .ok_or("Missing span.line_end")?;
    let is_primary = value
        .get("is_primary")
        .and_then(Value::as_bool)
        .ok_or("Missing span.is_primary")?;
    let expansion = match value.get("expansion") {
        Some(Value::Null) | None => None,
        Some(exp) => {
            let span_val = exp.get("span").ok_or("Missing expansion.span")?;
            Some(Box::new(Expansion {
                span: parse_span(span_val)?,
            }))
        }
    };
    Ok(Span {
        file_name: PathBuf::from(file_name),
        line_start,
        line_end,
        is_primary,
        expansion,
    })
}

fn parse_diagnostic(value: &Value) -> Result<Diagnostic> {
    let raw_spans = value
        .get("spans")
        .and_then(Value::as_array)
        .ok_or("Missing diagnostic.spans")?;
    let mut spans = Vec::with_capacity(raw_spans.len());
    for raw_span in raw_spans {
        spans.push(parse_span(raw_span)?);
    }
    Ok(Diagnostic {
        level: value
            .get("level")
            .and_then(Value::as_str)
            .ok_or("Missing diagnostic.level")?
            .to_owned(),
        message: value
            .get("message")
            .and_then(Value::as_str)
            .ok_or("Missing diagnostic.message")?
            .to_owned(),
        rendered: value
            .get("rendered")
            .and_then(Value::as_str)
            .ok_or("Missing diagnostic.rendered")?
            .to_owned(),
        spans,
    })
}

impl Span {
    fn anchor(&self, root: &Path, changes: &Changes) -> Option<(PathBuf, usize)> {
        let mut source = self;
        // Attribute diagnostics from macros to the call in the source.
        while let Some(expansion) = &source.expansion {
            source = &expansion.span;
        }
        let path = root.join(&source.file_name);
        let range = changes
            .get(&path)?
            .iter()
            .find(|range| source.line_start < range.end && source.line_end >= range.start)?;
        Some((path, source.line_start.max(range.start)))
    }
}

fn escape(value: &str) -> String {
    value
        .replace('%', "%25")
        .replace('\r', "%0D")
        .replace('\n', "%0A")
}

fn annotation(path: &Path, line: usize, message: &str) -> String {
    let file = escape(&path.to_string_lossy())
        .replace(':', "%3A")
        .replace(',', "%2C");
    format!(
        "::error file={file},line={line},title=Clippy::{}",
        escape(message)
    )
}

fn check(root: &Path, changes: &Changes) -> Result<()> {
    writeln!(
        io::stderr(),
        "Checking {}",
        root.join("Cargo.toml").display()
    )?;
    // Collect warnings before filtering so existing findings don't stop compilation.
    let output = Command::new("cargo")
        .current_dir(std::env::current_dir()?.join(root))
        .env("CLIPPY_CONF_DIR", env!("CARGO_MANIFEST_DIR"))
        .args([
            "clippy",
            "--all-targets",
            "--all-features",
            "--locked",
            "--message-format=json",
            "--",
            "-Dunknown_lints",
            "-Drenamed_and_removed_lints",
        ])
        .args(
            include_str!("../lints.txt")
                .lines()
                .map(|name| format!("-W{name}")),
        )
        .stderr(Stdio::inherit())
        .output()?;
    let mut built = false;
    let mut findings = BTreeSet::new();
    let mut annotations = BTreeSet::new();
    for event in serde_json::Deserializer::from_slice(&output.stdout).into_iter::<Value>() {
        let event = event?;
        match event.get("reason").and_then(Value::as_str) {
            Some("build-finished") => {
                built = event
                    .get("success")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
            }
            Some("compiler-message") => {
                let raw_message = event
                    .get("message")
                    .ok_or("Missing compiler-message.message")?;
                let message = parse_diagnostic(raw_message)?;
                let location = message
                    .spans
                    .iter()
                    .filter(|s| s.is_primary)
                    .find_map(|s| s.anchor(root, changes));
                if message.level == "error" || (message.level == "warning" && location.is_some()) {
                    if let Some((path, line)) = location {
                        annotations.insert(annotation(&path, line, &message.message));
                    }
                    findings.insert(message.rendered);
                }
            }
            _ => {}
        }
    }
    if std::env::var_os("GITHUB_ACTIONS").is_some() {
        for command in annotations {
            writeln!(io::stdout(), "{command}")?;
        }
    }
    for finding in &findings {
        writeln!(io::stderr(), "{finding}")?;
    }
    if !output.status.success() || !built {
        return Err("Clippy failed to complete".into());
    }
    if !findings.is_empty() {
        return Err("Rust lint findings on changed lines".into());
    }
    Ok(())
}

fn main() -> Result<()> {
    let base = std::env::args().nth(1).ok_or("Expected a base ref")?;
    let changes = changed_lines(Path::new("."), &base)?;
    let mut roots = BTreeSet::from([Path::new("")]);
    for path in changes.keys() {
        let root = path
            .ancestors()
            .find(|dir| dir.join("Cargo.toml").is_file())
            .ok_or("No Cargo.toml for changed Rust source")?;
        roots.insert(root);
    }
    for root in roots {
        check(root, &changes)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_new_lines_in_renamed_files_are_checked() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        run_git(root, &["init"])?;
        run_git(root, &["config", "user.name", "Test"])?;
        run_git(root, &["config", "user.email", "test@example.org"])?;

        let old = Path::new("old.rs");
        let new = Path::new("new name.rs");
        let original = "fn existing(value: Option<u8>) {\n    value.unwrap();\n    return;\n}\n";
        std::fs::write(root.join(old), original)?;
        run_git(root, &["add", "old.rs"])?;
        run_git(root, &["commit", "-m", "base"])?;

        std::fs::rename(root.join(old), root.join(new))?;
        run_git(root, &["rm", "--cached", "old.rs"])?;
        run_git(root, &["add", "new name.rs"])?;
        assert!(changed_lines(root, "HEAD")?.is_empty());

        let shorter = original.replace("    return;\n", "");
        std::fs::write(root.join(new), &shorter)?;
        assert!(changed_lines(root, "HEAD")?.is_empty());

        std::fs::write(root.join(new), format!("{shorter}fn extra() {{}}\n"))?;
        let changes = changed_lines(root, "HEAD")?;
        let ranges = changes.get(new).ok_or("Missing added line after rename")?;
        assert_eq!(ranges.len(), 1);
        assert_eq!(ranges.first(), Some(&(4..5)));
        Ok(())
    }

    #[test]
    fn added_lines_starting_with_double_plus_do_not_corrupt_diff_header() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        run_git(root, &["init"])?;
        run_git(root, &["config", "user.name", "Test"])?;
        run_git(root, &["config", "user.email", "test@example.org"])?;

        let file = Path::new("lib.rs");
        let base = "fn a() {}\nfn b() {}\nfn c() {}\n";
        std::fs::write(root.join(file), base)?;
        run_git(root, &["add", "lib.rs"])?;
        run_git(root, &["commit", "-m", "base"])?;

        let updated =
            "const S: &str = \"\n++ fake\n\";\nfn a() {}\nfn b() {}\nfn c() {}\nfn d() {}\n";
        std::fs::write(root.join(file), updated)?;
        let changes = changed_lines(root, "HEAD")?;
        let ranges = changes
            .get(file)
            .ok_or("Missing ranges after hunk with +++ line")?;
        assert!(ranges.iter().any(|r| r.contains(&7)));
        Ok(())
    }

    #[test]
    fn annotations_escape_workflow_commands() {
        assert_eq!(
            annotation(Path::new("a,b:c%.rs"), 8, "100%\r\n::warning::test"),
            "::error file=a%2Cb%3Ac%25.rs,line=8,title=Clippy::100%25%0D%0A::warning::test"
        );
    }

    #[test]
    fn macro_invocations_use_the_call_site_in_their_crate() {
        let span = Span {
            file_name: "macro.rs".into(),
            line_start: 1,
            line_end: 1,
            is_primary: true,
            expansion: Some(Box::new(Expansion {
                span: Span {
                    file_name: "src/main.rs".into(),
                    line_start: 8,
                    line_end: 10,
                    is_primary: false,
                    expansion: None,
                },
            })),
        };
        let changes = Changes::from([(PathBuf::from("ci/src/main.rs"), vec![10..11, 17..19])]);
        assert_eq!(
            span.anchor(Path::new("ci"), &changes),
            Some((PathBuf::from("ci/src/main.rs"), 10))
        );
        assert_eq!(span.anchor(Path::new(""), &changes), None);
    }
}
