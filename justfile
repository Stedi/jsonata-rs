fix:
    cargo clippy --fix --allow-dirty --allow-staged --all-targets --all-features
    cargo clippy --manifest-path xtask/Cargo.toml --fix --allow-dirty --allow-staged --all-targets
    cargo +nightly fmt --all
    cargo +nightly fmt --manifest-path xtask/Cargo.toml
    # cargo shear --fix exits 1 even when it fixes everything, so re-check to get the real result.
    cargo shear --fix || cargo shear
    cargo sort --workspace --grouped

# Run mutation tests, optionally filtering mutation names with a regular expression.
mutants $pattern='.*':
    ./scripts/mutants "$pattern"

# Run mutation tests only on lines changed since `base`.
mutants-diff $base='origin/main':
    #!/usr/bin/env bash
    set -euo pipefail
    diff_file=$(mktemp)
    trap 'rm -f "$diff_file"' EXIT
    git diff "$base"...HEAD > "$diff_file"
    ./scripts/mutants --in-diff "$diff_file"
