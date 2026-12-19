use crate::cases::Case;
use anyhow::{ensure, Result};
use regex::Regex;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;
use std::sync::LazyLock;

pub struct Builtins(pub BTreeMap<String, bool>);

fn registrations(path: &Path, pattern: &str) -> Result<BTreeSet<String>> {
    let source = fs::read_to_string(path)?;
    let names: BTreeSet<_> = Regex::new(pattern)?
        .captures_iter(&source)
        .map(|m| m[1].to_owned())
        .collect();
    ensure!(
        ["sum", "now", "millis"]
            .iter()
            .all(|&name| names.contains(name)),
        "Could not read built-in registrations in {}",
        path.display()
    );
    Ok(names)
}

impl Builtins {
    pub fn read(js: &Path) -> Result<Self> {
        let reference = registrations(
            js,
            r#"(?:staticFrame|environment)\.bind\(\s*['"](\w+)['"]\s*,\s*defineFunction\("#,
        )?;
        let rust = registrations(Path::new("src/lib.rs"), r#"bind_native!\(\s*"(\w+)""#)?;
        Ok(Self(
            reference
                .into_iter()
                .map(|name| {
                    let implemented = rust.contains(&name);
                    (name, implemented)
                })
                .collect(),
        ))
    }

    fn implemented(
        &self,
        case: &Case,
        group: &str,
        expression: Option<&Path>,
    ) -> Result<Option<String>> {
        if let Some(name) = case.text("function") {
            if let Some((name, &implemented)) =
                self.0.get_key_value(name.trim_start_matches(['#', '$']))
            {
                return Ok(implemented.then(|| name.clone()));
            }
        }
        if let Some(name) = group
            .strip_prefix("function-")
            .or_else(|| group.strip_prefix("hof-"))
        {
            if let Some((name, &implemented)) =
                self.0.iter().find(|(k, _)| k.eq_ignore_ascii_case(name))
            {
                return Ok(implemented.then(|| name.clone()));
            }
        }
        #[expect(
            clippy::expect_used,
            reason = "Importer tests compile this fixed call pattern"
        )]
        static CALL: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(r"(?s)^(?:\s|/\*.*?\*/|\()*\$(\w+)\s*\(").expect("valid fixture pattern")
        });
        let file = expression.map(fs::read_to_string).transpose()?;
        let expr = file
            .as_deref()
            .or_else(|| case.text("expr"))
            .unwrap_or_default();
        Ok(CALL
            .captures(expr)
            .filter(|m| self.0.get(&m[1]) == Some(&true))
            .map(|m| m[1].to_owned()))
    }

    pub fn classify(
        &self,
        case: &mut Case,
        group: &str,
        expression: Option<&Path>,
        check: impl FnOnce(&Case) -> Result<Option<String>>,
    ) -> Result<Outcome> {
        if let Some(reason) = case.unsupported() {
            return Ok(Outcome::Skipped(reason));
        }
        case.require_expected_error();
        Ok(match check(case)? {
            None => Outcome::Passed,
            Some(reason) => match self.implemented(case, group, expression)? {
                Some(function) => Outcome::Failed { function, reason },
                None => Outcome::Skipped(reason),
            },
        })
    }
}

#[derive(Debug, PartialEq)]
pub enum Outcome {
    Passed,
    Failed { function: String, reason: String },
    Skipped(String),
}
