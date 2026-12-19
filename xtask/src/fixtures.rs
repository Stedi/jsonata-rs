use crate::cases::Case;
use anyhow::{ensure, Context, Result};
use regex::Regex;
use std::collections::{BTreeSet, HashSet};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use walkdir::WalkDir;

pub struct Pending {
    pub case: Case,
    pub upstream_path: String,
    pub index: usize,
    pub destination: PathBuf,
    pub dataset: Option<PathBuf>,
    pub expression: Option<PathBuf>,
}

#[derive(Default)]
pub struct Plan {
    pub pending: Vec<Pending>,
    pub conflicts: BTreeSet<PathBuf>,
}

pub fn checked(path: &Path) -> Result<&Path> {
    ensure!(
        path.canonicalize()
            .with_context(|| path.display().to_string())?
            == path,
        "Unexpected symbolic link in upstream path {}",
        path.display()
    );
    Ok(path)
}

fn asset_name(name: &str) -> Result<&str> {
    #[expect(
        clippy::expect_used,
        reason = "Importer tests compile this fixed asset name pattern"
    )]
    static NAME: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^(?-u:[\w-]+(?:\.[\w-]+)*)$").expect("valid fixture pattern")
    });
    ensure!(NAME.is_match(name), "Unsupported asset name {name:?}");
    Ok(name)
}

fn check_asset(source: &Path, target: &Path) -> Result<()> {
    checked(source)?;
    ensure!(
        !target.try_exists()? || fs::read(source)? == fs::read(target)?,
        "Upstream changed {}. Resolve the difference before importing dependent cases.",
        target.display()
    );
    Ok(())
}

pub fn copy_asset(source: &Path, target: &Path) -> Result<()> {
    if !target.try_exists()? {
        fs::create_dir_all(target.parent().context("Missing asset directory")?)?;
        fs::File::create_new(target)?.write_all(&fs::read(source)?)?;
    }
    Ok(())
}

impl Plan {
    pub fn discover(upstream: &Path, suite: &Path) -> Result<Self> {
        let groups = upstream.join("groups");
        checked(&groups)?;
        let mut paths = Vec::new();
        for entry in WalkDir::new(&groups) {
            let entry = entry?;
            ensure!(
                !entry.path_is_symlink(),
                "Unexpected symlink {}",
                entry.path().display()
            );
            if entry.file_type().is_file()
                && entry.path().extension().is_some_and(|ext| ext == "json")
            {
                paths.push(entry.into_path());
            }
        }
        ensure!(
            !paths.is_empty(),
            "No upstream fixtures in {}",
            groups.display()
        );
        paths.sort();

        let mut plan = Self::default();
        for source in paths {
            let relative = source
                .strip_prefix(&groups)?
                .to_str()
                .context("Non-UTF8 fixture path")?;
            plan.add_file(upstream, suite, &source, relative)
                .with_context(|| format!("Importing {relative}"))?;
        }
        Ok(plan)
    }

    fn add_file(
        &mut self,
        upstream: &Path,
        suite: &Path,
        source: &Path,
        relative: &str,
    ) -> Result<()> {
        // build.rs embeds paths in Rust code and derives the test category from them.
        #[expect(
            clippy::expect_used,
            reason = "Importer tests compile this fixed fixture path pattern"
        )]
        static PATH: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(r"^(?-u:[\w-]+/[\w-]+(?:\.[\w-]+)*\.json)$").expect("valid fixture pattern")
        });
        ensure!(
            PATH.is_match(relative)
                && !relative.starts_with("skip/")
                && !relative.contains("datasets")
                && !relative.contains("customsuite")
                && !relative.ends_with(".upstream.json"),
            "Unsupported upstream fixture path {relative}"
        );
        let upstream_path = relative;
        let relative = relative.strip_prefix("boolean-expresssions/").map_or_else(
            || PathBuf::from(relative),
            |name| Path::new("boolean-expressions").join(name),
        );
        let companion = relative.with_extension("upstream.json");
        let originals = ["groups", "skip"].map(|category| suite.join(category).join(&relative));
        let mut existing = HashSet::new();
        let mut inputs = HashSet::new();
        for original in &originals {
            for path in [original.clone(), original.with_extension("upstream.json")] {
                if path.try_exists()? {
                    for case in Case::read(&path)? {
                        let (key, input) = case.keys()?;
                        existing.insert(key);
                        inputs.insert(input);
                    }
                }
            }
        }
        let destination = if originals.iter().any(|p| p.exists()) {
            &companion
        } else {
            &relative
        };
        for (index, case) in Case::read(source)?.into_iter().enumerate() {
            // Assets can change even if the case still has the same JSON.
            let dataset = if let Some(name) = case.text("dataset") {
                let name = format!("{}.json", asset_name(name)?);
                let path = upstream.join("datasets").join(&name);
                check_asset(&path, &suite.join("datasets").join(name))?;
                Some(path)
            } else {
                None
            };
            let expression = if let Some(name) = case.text("expr-file") {
                ensure!(
                    asset_name(name)?.ends_with(".jsonata"),
                    "Expected a .jsonata expression file"
                );
                let path = source.with_file_name(name);
                for original in &originals {
                    check_asset(&path, &original.with_file_name(name))?;
                }
                Some(path)
            } else {
                None
            };
            let (key, input) = case.keys()?;
            if !existing.insert(key) {
                continue;
            }
            if inputs.contains(&input) {
                self.conflicts.insert(relative.clone());
                continue;
            }
            self.pending.push(Pending {
                case,
                upstream_path: upstream_path.to_owned(),
                index: index + 1,
                destination: destination.clone(),
                dataset,
                expression,
            });
        }
        Ok(())
    }
}
