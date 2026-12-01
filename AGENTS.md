# AGENTS.md

## Releases and dependency updates

semantic-release publishes to crates.io on every merge to `main`, based on the squash-merge commit title. `fix:` releases a patch, `feat:` and breaking changes release a minor, and `chore:` releases nothing.

Keep the version requirements in `Cargo.toml` as low as possible. Renovate handles dependency updates this way:

- Non-breaking updates only change `Cargo.lock`. They're titled `chore(deps):` and automerge without a release, because downstream users never see our lockfile.
- Breaking updates (0.x minors and majors) wait for approval on the Dependency Dashboard. They're titled `fix(deps):` and release, because they change what downstream users resolve.

If a `chore(deps):` PR fails CI because a dependency broke semver, and you push a code change to fix it, retitle the PR to `fix: <what broke>` before merging. Otherwise the fix never gets released. Don't raise a `Cargo.toml` requirement in that fix unless the code actually needs the newer version.
