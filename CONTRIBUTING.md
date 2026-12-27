# Contributing to Slimetrail

Slimetrail is a small, solo-maintained project. Issues and pull requests are welcome and handled on
a best-effort basis.

## Prepare the checkout

Install Rustup, Python 3.11+, [just](https://github.com/casey/just), curl, tar and `timeout`
(install coreutils if it is missing). `rust-toolchain.toml` pins the development compiler with
rustfmt, Clippy and the LLVM tools; `Cargo.toml` separately declares the supported minimum Rust
version. CI checks both.

```sh
timeout 900 just setup
timeout 900 just check
```

`just setup` downloads checksum-verified tools into `.cache/tools`, fetches locked Cargo
dependencies, installs the Lefthook hooks and runs `just doctor`. `just setup-tools` installs only
the tools and is what CI uses. Tool versions and their four platform checksums live in
`scripts/tooling.sh`; update them together. It does not install `slimetrail` globally; that is an
explicit `just install`.

| Command | Runs |
| --- | --- |
| `just check` | Rust and Python formatting and lint, Rust all-target and all-feature tests, Python tooling tests, worktree secret scan |
| `just check-all` | `just check` plus dependency policy, unused dependencies, workflow lint and rustdoc with warnings denied |
| `just dependency-policy` | cargo-deny advisories, licenses, sources and version policy |
| `just check-dist` | Assemble `dist/` from downloaded `binaries/binary-<target>/slimetrail` build artifacts and check the binary version against `Cargo.toml` |
| `just check-secret-history` | Betterleaks scan of reachable Git history |
| `just coverage` | LLVM coverage summary, HTML and LCOV under `.cache/coverage` |
| `just bench` | Release build, synthetic search measurements, and incremental and cleanup validation |
| `just build` | Host release binary under `target/release` |
| `just install` / `just uninstall` | Cargo installation; respects `CARGO_INSTALL_ROOT` |

The pre-commit hook checks changed Rust and Python files and scans staged changes for secrets;
pre-push runs `just check-all` through `curtains run`, so pushing needs `curtains` on `PATH` and
`just release` skips the check when the push already passed it. Betterleaks uses its embedded rules
and path prefilter, except for Bun lockfiles, with validation and analysis disabled. Scan output is
suppressed to avoid exposing findings. Exit 1 indicates a finding; exit 2 indicates a failure or a
Git content limit warning, including when a blob exceeds 128 MiB. Other warnings do not fail the scan.
The staged
scan reads index blobs; the worktree scan reads tracked and unignored files; the history scan includes
refs, merges and Git notes, including in linked worktrees. Filesystem
scans skip symlinks; the worktree scan excludes private `.local` indexes.

## Code and tests

[Slugline](https://github.com/nielsmadan/slugline) reads the native stores. Change readers there
and update the published crate version in `Cargo.toml` and `Cargo.lock` here. Slimetrail's index, search
and CLI live in `src/`. Integration tests and synthetic fixtures are under `tests/`. Python
tooling and its tests live under `scripts/`. Start with [architecture](docs/architecture.md)
and the [documentation map](docs/overview.md).

- Clippy enables `pedantic` and `nursery` with warnings denied. Rust forbids unsafe code and warns
  on unreachable public items. Internal APIs allow `missing_errors_doc`, `must_use_candidate` and
  `redundant_pub_crate`. Narrow exceptions carry reasons at their use sites. Review new nursery
  suggestions before applying them.
- Tests and lint run with `--all-features`, which enables the `test-hooks` feature: a build-limit
  override (`SLIMETRAIL_TEST_BUILD_LIMIT_MS`) and a discovery counter some integration tests need.
  Release builds leave it off, so plain `cargo test` skips those tests.
- Tests use synthetic fixtures only. Never add a real transcript to the repository.
- Checks use command deadlines. Coverage has no arbitrary minimum and the benchmark no latency
  threshold; see the [search performance procedure](docs/tests/search-performance/README.md).
- To support another agent, follow [add-harness](.claude/skills/add-harness/SKILL.md).

Update the [README](README.md) and the linked [Markdown guides](docs/overview.md) when public
behavior changes, and keep relative links valid when moving documentation.

## Commits

Use one of `feat:`, `fix:` or `chore:` without scopes. `feat` and `fix` subjects appear in the
release's changelog entry and release notes. Mark breaking changes with `feat!:` / `fix!:` or a
`BREAKING CHANGE:` footer.

Report bugs through [GitHub issues](https://github.com/nielsmadan/slimetrail/issues). Report
security issues privately as described in [SECURITY.md](SECURITY.md).
