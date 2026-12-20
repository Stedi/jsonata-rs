use glob::glob;
use std::env;
use std::ffi::OsStr;
use std::fs;
use std::io::Write;
use std::path::Path;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    watch_test_dirs(Path::new("tests/testsuite"));
    watch_test_dirs(Path::new("tests/customsuite"));

    let out_dir = env::var("OUT_DIR").unwrap();
    let dest_path = Path::new(&out_dir).join("generated_tests.rs");
    let mut file = fs::File::create(dest_path).unwrap();

    let resources = {
        let mut r = get_test_resources("tests/testsuite/**/*.json");
        r.extend(get_test_resources("tests/customsuite/**/*.json"));
        r
    };

    for resource in resources {
        if resource.contains("/skip/") {
            writeln!(
                file,
                r#"
                #[test]
                #[ignore]
                fn test_{}() {{
                    test_case(r"{}");
                }}
                "#,
                sanitize_filename(&resource),
                resource
            )
            .unwrap();
        } else {
            writeln!(
                file,
                r#"
                #[test]
                fn test_{}() {{
                    test_case(r"{}");
                }}
                "#,
                sanitize_filename(&resource),
                resource
            )
            .unwrap();
        }
    }
}

fn watch_test_dirs(root: &Path) {
    if !root.is_dir() {
        return;
    }

    println!("cargo:rerun-if-changed={}", root.display());

    let Ok(entries) = fs::read_dir(root) else {
        return;
    };
    let mut subdirs: Vec<_> = entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| path.is_dir() && path.file_name() != Some(OsStr::new("datasets")))
        .collect();
    subdirs.sort();

    for subdir in subdirs {
        watch_test_dirs(&subdir);
    }
}

fn get_test_resources(pattern: &str) -> Vec<String> {
    glob(pattern)
        .expect("Failed to read glob pattern")
        .filter_map(Result::ok)
        .filter(|path| !path.to_string_lossy().contains("datasets")) // Exclude datasets folder
        .map(|path| path.to_string_lossy().into_owned())
        .collect()
}

fn sanitize_filename(filename: &str) -> String {
    let mut sanitized = String::new();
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
