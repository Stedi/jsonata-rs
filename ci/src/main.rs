//! Run additional Rust and Clippy lints on lines added or modified since a base ref.

use serde::Deserialize;
use std::collections::{BTreeSet, HashMap};
use std::io::{self, Write};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;
type Changes = HashMap<PathBuf, Vec<Range<usize>>>;

fn changed_lines(repo: &git2::Repository, base: &str) -> Result<Changes> {
    let head = repo.head()?.peel_to_commit()?;
    let base = repo.revparse_single(base)?.peel_to_commit()?;
    let common = repo.merge_base(base.id(), head.id())?;
    let tree = repo.find_commit(common)?.tree()?;

    let mut options = git2::DiffOptions::new();
    options.pathspec("*.rs").context_lines(0);
    let mut diff = repo.diff_tree_to_workdir_with_index(Some(&tree), Some(&mut options))?;
    diff.find_similar(Some(git2::DiffFindOptions::new().renames(true)))?;

    let mut changes = Changes::new();
    for (index, delta) in diff.deltas().enumerate() {
        if delta.status() == git2::Delta::Deleted {
            continue;
        }
        let Some(patch) = git2::Patch::from_diff(&diff, index)? else {
            continue;
        };
        let file = delta.new_file();
        let path = file.path().ok_or("Missing file path in Rust diff")?;
        for i in 0..patch.num_hunks() {
            let (hunk, _) = patch.hunk(i)?;
            if hunk.new_lines() > 0 {
                let start = hunk.new_start() as usize;
                changes
                    .entry(path.to_owned())
                    .or_default()
                    .push(start..start + hunk.new_lines() as usize);
            }
        }
    }
    Ok(changes)
}

#[derive(Deserialize)]
#[serde(tag = "reason", rename_all = "kebab-case")]
enum Event {
    CompilerMessage {
        message: Diagnostic,
    },
    BuildFinished {
        success: bool,
    },
    #[serde(other)]
    Other,
}

#[derive(Deserialize)]
struct Diagnostic {
    level: String,
    message: String,
    rendered: String,
    spans: Vec<Span>,
}

#[derive(Deserialize)]
struct Span {
    file_name: PathBuf,
    line_start: usize,
    line_end: usize,
    is_primary: bool,
    expansion: Option<Box<Expansion>>,
}

#[derive(Deserialize)]
struct Expansion {
    span: Span,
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
    for event in serde_json::Deserializer::from_slice(&output.stdout).into_iter::<Event>() {
        match event? {
            Event::BuildFinished { success } => built = success,
            Event::CompilerMessage { message } => {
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
            Event::Other => {}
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
    let changes = changed_lines(&git2::Repository::open(".")?, &base)?;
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
        let repo = git2::Repository::init(dir.path())?;
        let mut index = repo.index()?;
        let old = Path::new("old.rs");
        let new = Path::new("new name.rs");
        let original = "fn existing(value: Option<u8>) {\n    value.unwrap();\n    return;\n}\n";
        std::fs::write(dir.path().join(old), original)?;
        index.add_path(old)?;
        let tree = repo.find_tree(index.write_tree()?)?;
        let author = git2::Signature::now("Test", "test@example.org")?;
        repo.commit(Some("HEAD"), &author, &author, "base", &tree, &[])?;

        std::fs::rename(dir.path().join(old), dir.path().join(new))?;
        index.remove_path(old)?;
        index.add_path(new)?;
        index.write()?;
        assert!(changed_lines(&repo, "HEAD")?.is_empty());

        let shorter = original.replace("    return;\n", "");
        std::fs::write(dir.path().join(new), &shorter)?;
        assert!(changed_lines(&repo, "HEAD")?.is_empty());

        std::fs::write(dir.path().join(new), format!("{shorter}fn extra() {{}}\n"))?;
        let changes = changed_lines(&repo, "HEAD")?;
        let ranges = changes.get(new).ok_or("Missing added line after rename")?;
        assert_eq!(ranges.len(), 1);
        assert_eq!(ranges.first(), Some(&(4..5)));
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
