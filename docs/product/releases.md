# Releases

Decides how a version of `rhizodb` is cut and published.

## Background

Hosts depend on the crate through crates.io. A release must be the exact code that passed every check, so publishing is automated from a tag.

## Decisions

- `rhizodb` and `rhizodb-shm`, the crate of platform calls it depends on, are published together at the same version.
- Versions follow Semantic Versioning and stay below 1.0 until the public API is declared stable.
- Below 1.0, a breaking change to the public API or the on-disk format raises the minor version.
- A release is a tag `v<version>` on `main` whose version equals the crate version, and nothing is published except by the release workflow.
- A tag runs the full check on every supported platform before anything is published.
- Who cannot push tags runs the `tag` workflow and then the release workflow by hand on that tag, since a tag the workflow token creates starts no workflow by itself.
- A release runs the randomized and loom tests on the tagged commit before it publishes, since a tag may come before that commit's randomized run on `main`.
- A release that stopped partway finishes when its workflow is run again.
- The crates.io token lives in a `release` environment that needs a reviewer's approval, and only the upload step sets it.
- The publish job uploads a package built and tested elsewhere, so no dependency's build script runs on the runner that holds the token.
- Every workflow pins each action to a full commit SHA.
- Every pull request checks that the crate packages, builds, and passes its doctests from its packaged files alone.
- `CHANGELOG.md` keeps an `Unreleased` section, and each user-visible change adds a line to it in the same pull request.
- Cutting a release renames `Unreleased` to the new version, which becomes the GitHub release notes.
- The minimum supported Rust version is the toolchain `mise.toml` pins, and every check runs on it.
- Raising the minimum supported Rust version is listed in the changelog, and below 1.0 it may ship in any release.
- The guide for hosts is the crate-level documentation, so docs.rs shows it and its examples run as doctests.

## Open

None
