# AGENTS.md

## Commands

- `cargo test` runs unit tests plus the generated JSONata test suite. `cargo test testsuite` runs just the suite
- `cargo test --target wasm32-wasip1` must also pass. CI runs it
- `cargo +nightly update -Z direct-minimal-versions && cargo test --all-features` tests against the `Cargo.toml` floors. CI runs it. Run `git checkout Cargo.lock` afterwards
- `just fix` runs clippy fix, `cargo +nightly fmt`, `cargo shear --fix` and `cargo sort`. It needs nightly rustfmt, `cargo-shear` and `cargo-sort`. CI fails on any diff it would produce
- `just mutants-diff` runs `cargo-mutants` on lines changed since `origin/main` (matching the CI mutation job). `just install-hooks` enables `.githooks/pre-push` to run it automatically before pushes touching `src/` (bypass with `SKIP_MUTANTS=1`)

## Tests

`build.rs` generates one test per JSON file under `tests/testsuite` and `tests/customsuite`. Files under a `skip/` directory are generated as `#[ignore]`.

- `tests/testsuite` is forked from upstream jsonata-js. Don't add cases there. Put new regression cases in `tests/customsuite`
- Only move a group from `tests/testsuite/skip` to `tests/testsuite/groups` once every case in it passes

## Public API

The crate exports `Expression`, `Context`, `Binding`, `ValueRef`, `ValueKind`, `ValueMembers`, `ValueEntries`, `FunctionContext`, `Error`, `Result`, and the `wtf8` module. Internal arena allocation (`bumpalo`) and object map storage (`hashbrown`) are crate-private and must not appear in public types or signatures. Heap-owning callable state lives in `src/arena.rs` typed arenas so destructors run on reset and drop.

## Releases and dependency updates

semantic-release publishes to crates.io on every merge to `main`, based on the squash-merge commit message. While pre-1.0, `fix:`, `feat:`, and `perf:` release a patch, breaking changes (`type!:` or a `BREAKING CHANGE:` footer) release a minor, and `chore:`, `ci:`, `docs:`, `refactor:`, and `test:` release nothing. Because semantic-release checks commit messages rather than the Rust API, mark breaking public API changes with `!:` or `BREAKING CHANGE:`.

Keep the version requirements in `Cargo.toml` as low as possible. Renovate handles dependency updates this way:

- Non-breaking updates only change `Cargo.lock`. They're titled `chore(deps):` and automerge without a release, because downstream users never see our lockfile.
- Renovate opens PRs automatically for breaking updates (0.x minors and majors) and leaves them for manual merge. They're titled `fix(deps):` and release, because they change what downstream users resolve.

If a `chore(deps):` PR fails CI because a dependency broke semver, and you push a code change to fix it, retitle the PR to `fix: <what broke>` before merging. Otherwise the fix never gets released. Don't raise a `Cargo.toml` requirement in that fix unless the code actually needs the newer version. If the code does need it, the minimal versions CI job fails until you raise the floor.

## Pull requests

Keep PR descriptions short and focused on why and what changed. Skip boilerplate sections like `Blast Radius`, `Verification`, `Test Plan`, `Tradeoffs`, or `Scope` (CI checks and the diff already cover them).
