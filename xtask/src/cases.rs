use anyhow::{ensure, Context, Result};
use indexmap::IndexMap;
use serde::Serialize;
use serde_json::{ser::PrettyFormatter, value::RawValue, Serializer, Value};
use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

const METADATA: &[&str] = &[
    "category",
    "comment",
    "description",
    "function",
    "strictExpectedError",
];
const OUTCOMES: &[&str] = &["code", "error", "result", "result_re", "undefinedResult"];
const INPUTS: &[&str] = &[
    "expr",
    "expr-file",
    "data",
    "dataset",
    "bindings",
    "depth",
    "timelimit",
    "unordered",
];

// JSONata tests include lone UTF-16 surrogates (e.g. "\ud800"). Rust strings
// cannot represent them, so keep those field values as their original JSON.
#[derive(Serialize)]
#[serde(untagged)]
enum Field {
    Json(Value),
    Raw(Box<RawValue>),
}

#[derive(Serialize)]
pub struct Case(IndexMap<String, Field>);

impl Case {
    pub fn parse(text: &str) -> Result<Vec<Self>> {
        type Fields = IndexMap<String, Box<RawValue>>;
        let objects: Vec<Fields> = if text.trim_start().starts_with('[') {
            serde_json::from_str(text)?
        } else {
            vec![serde_json::from_str(text)?]
        };
        let mut cases = Vec::new();
        for object in objects {
            ensure!(
                OUTCOMES.iter().filter(|&&k| object.contains_key(k)).count() == 1,
                "expected one outcome per case"
            );
            let mut fields = IndexMap::new();
            for (name, raw) in object {
                let value = match serde_json::from_str(raw.get()) {
                    Ok(value) => Field::Json(value),
                    Err(_) if raw.get().contains(r"\ud") || raw.get().contains(r"\uD") => {
                        Field::Raw(raw)
                    }
                    Err(err) => return Err(err.into()),
                };
                fields.insert(name, value);
            }
            let case = Self(fields);
            if case.0.contains_key("expr-file") {
                ensure!(case.text("expr-file").is_some(), "invalid expression file");
            } else {
                ensure!(case.text("expr").is_some(), "missing expression");
            }
            cases.push(case);
        }
        Ok(cases)
    }

    pub fn read(path: &Path) -> Result<Vec<Self>> {
        Self::parse(&fs::read_to_string(path).with_context(|| path.display().to_string())?)
            .with_context(|| format!("Invalid fixture {}", path.display()))
    }

    pub fn text(&self, key: &str) -> Option<&str> {
        match self.0.get(key)? {
            Field::Json(value) => value.as_str(),
            Field::Raw(raw) => raw.get().strip_prefix('"')?.strip_suffix('"'),
        }
    }

    // Sort only the top-level fields. The order of keys inside data can be observable.
    pub fn keys(&self) -> Result<(String, String)> {
        let mut fields: BTreeMap<_, _> = self
            .0
            .iter()
            .filter(|(key, _)| !METADATA.contains(&key.as_str()))
            .collect();
        let full = serde_json::to_string(&fields)?;
        fields.retain(|key, _| {
            !OUTCOMES.contains(&key.as_str()) && !matches!(key.as_str(), "token" | "unordered")
        });
        let inputs = serde_json::to_string(&fields)?;
        Ok((full, inputs))
    }

    pub fn expected(&self) -> Result<String> {
        let (key, outcome) = OUTCOMES
            .iter()
            .find_map(|&key| self.0.get(key).map(|value| (key, value)))
            .context("Missing expected outcome")?;
        let value = serde_json::to_string(outcome)?;
        Ok(match key {
            "undefinedResult" => "undefined".into(),
            "code" | "error" => format!("error {value}"),
            "result_re" => format!("match {value}"),
            _ => value,
        })
    }

    pub fn unsupported(&self) -> Option<String> {
        let unknown: Vec<_> = self
            .0
            .keys()
            .map(String::as_str)
            .filter(|k| !METADATA.contains(k) && !INPUTS.contains(k) && !OUTCOMES.contains(k))
            .collect();
        if !unknown.is_empty() {
            return Some(format!(
                "the Rust harness does not check {}",
                unknown.join(", ")
            ));
        }
        if let Some(error) = self.0.get("error") {
            if !matches!(error, Field::Json(Value::Object(e)) if e.len() == 1 && e.contains_key("code"))
            {
                return Some("the Rust harness only checks error codes".into());
            }
        }
        None
    }

    pub fn require_expected_error(&mut self) {
        if self.0.contains_key("code") || self.0.contains_key("error") {
            self.0
                .insert("strictExpectedError".into(), Field::Json(Value::Bool(true)));
        }
    }
}

pub fn write_cases(path: &Path, cases: &[Case]) -> Result<()> {
    fs::create_dir_all(path.parent().context("Missing fixture directory")?)?;
    let mut bytes = Vec::new();
    let mut serializer =
        Serializer::with_formatter(&mut bytes, PrettyFormatter::with_indent(b"    "));
    match cases {
        [case] => case.serialize(&mut serializer)?,
        _ => cases.serialize(&mut serializer)?,
    }
    bytes.push(b'\n');
    fs::write(path, bytes)?;
    Ok(())
}
