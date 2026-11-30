# Releases

Decides how a version of `rhizodb` is cut and published.

## Background

The crate is developed and released from its own repository, and hosts depend on it through crates.io. A release must be the exact code that passed every check, so publishing is automated from a tag.

## Decisions

- The `rhizodb` crate is published, and before it `rhizodb-shm`, the crate of platform calls it depends on, at the same version, skipped when that version is already on crates.io.
- Versions follow Semantic Versioning, and they stay below 1.0 until the public API is declared stable.
- Below 1.0, a breaking change to the public API or the on-disk format raises the minor version.
- A release is a tag `v<version>` on `main` whose version equals the crate version in `Cargo.toml`.
- Pushing such a tag runs the full check on every supported platform, then publishes the crate to crates.io and creates a GitHub release.
- A maintainer or an agent that cannot push tags runs the `tag` workflow on `main`, which tags the crate version of `main`'s head through the GitHub API, and then runs the release workflow by hand on that tag, since a tag the workflow token creates starts no workflow by itself.
- Running the release workflow by hand on `main` releases the crate version of `main`'s head the same way, and its GitHub release creates the tag, but a `release` environment that admits only tags refuses it.
- Before it publishes, the release workflow runs `mise run random` on the tagged commit with three times its usual cases, since a tag may come before that commit's randomized run on `main`.
- A release that stopped partway finishes when its workflow is run again, skipping the steps that already happened.
- The crates.io token is a secret of the `release` environment, which needs a reviewer's approval, and only the step that uploads sets it.
- A job without the token packages the crate and builds it from its packaged files, and the publish job installs only the pinned Rust toolchain and uploads the package unbuilt, so no dependency's build script runs on the runner that holds the token.
- Every workflow pins each action to a full commit SHA, which a guard rule checks.
- `CHANGELOG.md` keeps an `Unreleased` section, and each user-visible change adds a line to it in the same pull request.
- A `feat` or breaking commit adds that line in the same commit, unless it changes only the unpublished crates, the fuzz targets, the docs, the CI workflows, or `mise.toml`.
- Cutting a release renames `Unreleased` to the new version, which becomes the GitHub release notes, and opens a new empty `Unreleased` above it.
- Every pull request checks that the crate packages and builds from its packaged files alone.
- Every pull request runs the doctests from the unpacked package, so a doc include that reaches outside the package fails before release.
- The minimum supported Rust version is the toolchain that `mise.toml` pins, declared as `rust-version`, so every check runs on it except the stable-toolchain job, which may fail without failing the workflow, and the fuzz jobs, which run on the nightly toolchain that `fuzz/run.sh` pins.
- Raising the minimum supported Rust version is a change the changelog lists, and below 1.0 it may ship in any release.
- docs.rs builds the documentation for one Linux target, since the API is the same on every platform.
- The published crate carries both license texts.
- The guide for hosts is the crate-level documentation, so docs.rs shows it and its examples run as doctests.
- The README's example runs as a doctest, and every program in `crates/rhizodb/examples` runs in `mise run check`, so neither goes stale.
- The crate keeps a byte-identical copy of the workspace README, not a symlink, since a checkout without symlinks would turn a symlink into a text file, and a check fails when the copy differs.
- Every public item has documentation, which a lint enforces.

## Open

None
