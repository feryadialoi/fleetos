# Version

What `fleetos --version` says, so the number always tells which build is running: a release
says its tag, and a build from a checkout says where it came from instead of the crate's stale
version (a local build of v0.1.29 said `fleetos 0.1.15` on 2026-12-13).

## Requirements

- R-001: A release build reports the version CI stamps in through `FLEETOS_VERSION`, as is.
  Why: the release tag is the version people install and talk about.
  - AC-001: Given `FLEETOS_VERSION` is `0.1.29`, when the version is made, then it is `0.1.29`.
- R-002: A build from a git checkout without `FLEETOS_VERSION` reports the nearest release tag
  as `git describe --tags --match 'v*' --dirty` gives it, without the `v`, followed by
  `(local build)`.
  Why: it says which release the build starts from, how far past it, at which commit, and that
  it is not a release.
  - AC-002: Given git describes the checkout as `v0.1.29-3-g2c596ad`, when the version is made,
    then it is `0.1.29-3-g2c596ad (local build)`.
  - AC-003: Given the checkout has uncommitted changes and git describes it as
    `v0.1.29-dirty`, when the version is made, then it is `0.1.29-dirty (local build)`.
- R-003: A build where git gives no description (no git, no tag) reports the crate version
  followed by `(local build)`, never a bare number that reads as a release.
  - AC-004: Given no description and crate version `0.1.15`, when the version is made, then
    it is `0.1.15 (local build)`.
- R-004: `fleetos --version` prints `fleetos ` and the version made for this build.
  - AC-005: Given a test build of this checkout, when `fleetos --version` runs, then it prints
    `fleetos ` and a version that ends in `(local build)`.

## Assumptions

Taken as true; never tested.

- AS-001: The release workflow sets `FLEETOS_VERSION` for every build it publishes.
