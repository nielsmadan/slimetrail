# Release and distribution

- [CI and dependency maintenance](#ci-and-dependency-maintenance)
- [Build release artifacts](#build-release-artifacts)
- [Prepare and publish](#prepare-and-publish)
- [Changelog and release notes](#changelog-and-release-notes)

## CI and dependency maintenance

[CI](../.github/workflows/ci.yml) runs quality checks on Linux and macOS, checks the manifest's
minimum Rust version, builds all four release targets and produces Linux coverage artifacts, which
it uploads to Codecov for the README badge (the upload needs the `CODECOV_TOKEN` secret and never
fails the job). The final `check` job succeeds only when every required job succeeds. Workflows use
explicit permissions, bounded jobs and Rust caches. They name each action by tag, and
`.github/workflows/actions.lock` locks the tags to commits.

[Dependabot](../.github/dependabot.yml) checks Cargo, Actions and the Rust toolchain weekly on
Monday at 08:00 Europe/Berlin, groups minor and patch updates, and uses a seven-day cooldown. The
auto-merge workflow calls the shared one in `nielsmadan/workflows`, pinned to a commit. For
Dependabot minor and patch PRs it approves with the `QUANTUMCRAFTBOT_TOKEN` Dependabot secret and
enables squash auto-merge; an update that changes `.github/workflows/` waits for a manual review. It
never checks out PR content, and it refuses to arm auto-merge unless an active branch rule requires
a GitHub Actions status check. The repository must allow auto-merge.

An administrator can apply those settings with:

```sh
gh repo edit nielsmadan/slimetrail --enable-auto-merge --enable-squash-merge
gh api --method POST repos/nielsmadan/slimetrail/rulesets --input .github/required-ci.json
```

The ruleset gives repository administrators a bypass. Create it once; inspect `gh ruleset list`
before reapplying, and update an existing rule by its ID rather than duplicating it.

[Scheduled checks](../.github/workflows/scheduled.yml) repeat analysis weekly and keep aggregate
synthetic benchmark output. They never read real session stores.

## Build release artifacts

`just build-release` builds `aarch64-apple-darwin`, `x86_64-apple-darwin`,
`aarch64-unknown-linux-gnu` and `x86_64-unknown-linux-gnu`. The two Apple targets are combined with
`lipo`. The output is `dist/slimetrail-macos-universal`, `dist/slimetrail-linux-aarch64`,
`dist/slimetrail-linux-x86_64` and `dist/SHA256SUMS`. Pass a subset of targets when cross toolchains
are unavailable, for example `just build-release aarch64-apple-darwin x86_64-apple-darwin` on macOS.

Install the requested targets with Rustup first. Linux ARM cross-builds need a C compiler for the
bundled SQLite as well as the Rust linker; CI sets both `CC_aarch64_unknown_linux_gnu` and
`CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER` to `aarch64-linux-gnu-gcc`. Linux artifacts are
built on Ubuntu 24.04 with GNU libc. A failed build preserves an existing `dist`.

`just check-dist [binaries]` assembles the same files from downloaded
`binaries/binary-<target>/slimetrail` build artifacts (`scripts/build-release.sh --binaries`) and
checks that the universal binary's version equals `Cargo.toml`'s. CI runs it on pushes to `main`
and manual dispatch, and the publish job uses the same assemble mode.

## Prepare and publish

Releases use [Curtains](https://github.com/nielsmadan/curtaincall) 2.4 or later; install it with
`brew install nielsmadan/tap/curtaincall`. Run `just release` from a clean `main` with complete
history and signing and push credentials. Policy lives in
[`scripts/release.json`](../scripts/release.json). `just release --dry-run` previews the proposal;
`just release patch`, `minor` or an exact version selects the version.

Curtains runs `just check-all` (skipped when the pre-push hook passed it on the same tree), asks for
confirmation, then runs the release stage: `scripts/prepare_release.py` updates the Cargo manifest
and lock versions, and Curtains adds the release's entry to the top of `CHANGELOG.md`. Only those
three files may change. It commits `chore: release VERSION`, creates a signed annotated `vVERSION`
tag, and pushes the branch and tag atomically. This is a publication command, distinct from building
or installing locally. Agents never push or run a publishing release unless the user explicitly
asks.

The [tag workflow](../.github/workflows/release.yml) validates tag ancestry, runs the quality,
coverage and minimum-Rust gates while building all targets (publishing waits for both), verifies the
compiled version against the tag (assembling `dist` with `scripts/build-release.sh --binaries`),
emits checksums and build provenance, and publishes through Curtains. The publish job revalidates
the tag and uses narrowly scoped write permissions. A successful local command does not establish
that the workflow finished; check its result and assets separately.

Publication uses a draft until every asset is uploaded. If publication fails, rerun only that job to
reuse the same artifacts; never replace a public tag. Homebrew distribution, crates.io publication,
native-store mutations and consumer migrations are separate work. The Rust library is internal and
the package has `publish = false`.

## Changelog and release notes

Each release adds an entry to the top of `CHANGELOG.md` built from the release's commits: breaking
changes, then `feat` commits under Features and `fix` and `perf` commits under Fixes. Earlier
entries are never rewritten. `just release --dry-run` prints the entry before anything changes.

The release workflow writes the GitHub release notes with `curtains ci notes`: the version's
`CHANGELOG.md` entry as tagged, followed by a compare link to the previous tag.
