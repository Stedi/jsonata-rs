fix:
    cargo clippy --fix --allow-dirty --allow-staged --all-targets --all-features
    cargo clippy --manifest-path xtask/Cargo.toml --fix --allow-dirty --allow-staged --all-targets
    cargo +nightly fmt --all
    cargo +nightly fmt --manifest-path xtask/Cargo.toml
    # cargo shear --fix exits 1 even when it fixes everything, so re-check to get the real result.
    cargo shear --fix || cargo shear
    cargo sort --workspace --grouped

# Fast local check using kache automatically when installed.
[positional-arguments]
check *args:
    #!/usr/bin/env bash
    set -euo pipefail
    if [[ -z "${RUSTC_WRAPPER+x}" ]] && command -v kache >/dev/null; then
        export RUSTC_WRAPPER=kache
        export KACHE_CACHE_EXECUTABLES="${KACHE_CACHE_EXECUTABLES:-1}"
    fi
    cargo check --all-targets --all-features "$@"

# Fast local test run using kache automatically when installed.
[positional-arguments]
test *args:
    #!/usr/bin/env bash
    set -euo pipefail
    if [[ -z "${RUSTC_WRAPPER+x}" ]] && command -v kache >/dev/null; then
        export RUSTC_WRAPPER=kache
        export KACHE_CACHE_EXECUTABLES="${KACHE_CACHE_EXECUTABLES:-1}"
    fi
    cargo test --all-features "$@"

# Inner-loop tests skipping the 1,485-function testsuite binary while iterating.
[positional-arguments]
test-fast *args:
    #!/usr/bin/env bash
    set -euo pipefail
    if [[ -z "${RUSTC_WRAPPER+x}" ]] && command -v kache >/dev/null; then
        export RUSTC_WRAPPER=kache
        export KACHE_CACHE_EXECUTABLES="${KACHE_CACHE_EXECUTABLES:-1}"
    fi
    cargo test --all-features --lib --test regressions "$@"

# Fast local WASM test run using kache automatically when installed.
[positional-arguments]
test-wasm *args:
    #!/usr/bin/env bash
    set -euo pipefail
    if [[ -z "${RUSTC_WRAPPER+x}" ]] && command -v kache >/dev/null; then
        export RUSTC_WRAPPER=kache
        export KACHE_CACHE_EXECUTABLES="${KACHE_CACHE_EXECUTABLES:-1}"
    fi
    cargo test --target wasm32-wasip1 "$@"

# Enable tracked git hooks (pre-push diff mutation tests) for this repository and its worktrees.
install-hooks:
    git config core.hooksPath .githooks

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
