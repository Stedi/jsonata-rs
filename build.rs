use std::env;
use std::ffi::OsStr;
use std::fmt::Write as _;
use std::fs;
use std::io::{self, Write as _};
use std::path::Path;

fn main() -> io::Result<()> {
    let mut stdout = io::stdout().lock();
    writeln!(stdout, "cargo:rerun-if-changed=build.rs")?;

    let mut resources = Vec::new();
    collect_test_resources(Path::new("tests/testsuite"), &mut resources, &mut stdout)?;
    collect_test_resources(Path::new("tests/customsuite"), &mut resources, &mut stdout)?;

    let out_dir = env::var_os("OUT_DIR")
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "OUT_DIR is not set"))?;
    let dest_path = Path::new(&out_dir).join("generated_tests.rs");

    let mut generated = String::with_capacity(resources.len() * 140);
    for resource in resources {
        let ignored = if resource.contains("/skip/") {
            "#[ignore]\n"
        } else {
            ""
        };
        let _ = write!(
            generated,
            "#[test]\n{ignored}fn test_{}() {{\n    test_case(r\"{resource}\");\n}}\n",
            sanitize_filename(&resource),
        );
    }

    if fs::read_to_string(&dest_path).ok().as_deref() != Some(generated.as_str()) {
        fs::write(&dest_path, generated)?;
    }

    Ok(())
}

fn collect_test_resources(
    root: &Path,
    resources: &mut Vec<String>,
    stdout: &mut impl io::Write,
) -> io::Result<()> {
    if !root.is_dir() {
        return Ok(());
    }

    writeln!(stdout, "cargo:rerun-if-changed={}", root.display())?;

    let mut entries: Vec<_> = fs::read_dir(root)?
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .collect();
    entries.sort();

    for path in entries {
        if path.is_dir() {
            if path.file_name() != Some(OsStr::new("datasets")) {
                collect_test_resources(&path, resources, stdout)?;
            }
        } else if path.extension() == Some(OsStr::new("json")) {
            let normalized = path.to_string_lossy().replace('\\', "/");
            resources.push(normalized);
        }
    }

    Ok(())
}

fn sanitize_filename(filename: &str) -> String {
    let mut sanitized = String::with_capacity(filename.len());
    let mut prev_was_underscore = false;

    for c in filename.chars() {
        if c.is_alphanumeric() {
            if prev_was_underscore {
                sanitized.push('_');
                prev_was_underscore = false;
            }
            sanitized.push(c.to_ascii_lowercase());
        } else {
            prev_was_underscore = true;
        }
    }

    sanitized
}
