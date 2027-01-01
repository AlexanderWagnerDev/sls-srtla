# Versioning and releases

How versions are numbered, what a version number promises, and how a release is cut. The changes
themselves are listed in [`CHANGELOG.md`](CHANGELOG.md).

## 1. Scheme

[Semantic Versioning 2.0.0](https://semver.org/spec/v2.0.0.html): `MAJOR.MINOR.PATCH`, optionally
with a pre-release suffix.

| Part        | Form                                                             | Example                 |
| ----------- | ---------------------------------------------------------------- | ----------------------- |
| Release     | `MAJOR.MINOR.PATCH`                                              | `0.1.0`, `1.4.2`        |
| Pre-release | `-alpha.N`, `-beta.N`, `-rc.N` (N from 0 or 1, no leading zeros) | `1.0.0-rc.1`            |
| Git tag     | `v` + version                                                    | `v0.1.0`, `v1.0.0-rc.1` |

No build metadata (`+…`) and no other suffixes. `scripts/release-check.py` enforces the format.

**One version for the whole workspace.** `[workspace.package] version` in the root `Cargo.toml` is
the only place the number is written; every crate (`srt-sys`, `srt`, `srtla`, `sls-srtla`) inherits
it with `version.workspace = true`. The crates are not published to crates.io (`publish = false`):
the product is the `sls-srtla` binary, and the library crates are internal.

## 2. What a version promises

The public interface of this project is what an operator, a client or a script depends on, not the
Rust API of the internal crates:

| Surface                                                         | Where it is defined                                                          |
| --------------------------------------------------------------- | ---------------------------------------------------------------------------- |
| Configuration keys, defaults and validation                     | [`docs/CONFIGURATION.md`](docs/CONFIGURATION.md)                             |
| Command-line flags and exit codes                               | `sls-srtla --help`, [`docs/OPERATIONS.md`](docs/OPERATIONS.md)               |
| HTTP API `/api/v1`, `/stats`, `/healthz`, `/readyz`, `/metrics` | [`docs/API.md`](docs/API.md)                                                 |
| Webhook events and their signature                              | [`docs/API.md`](docs/API.md)                                                 |
| Ports and wire behaviour (SRT, SRTLA)                           | [`docs/SRTLA.md`](docs/SRTLA.md), [`docs/OPERATIONS.md`](docs/OPERATIONS.md) |
| Database schema and the SLS `streams.db` import                 | [`docs/MIGRATION.md`](docs/MIGRATION.md)                                     |
| Prometheus metric names and labels                              | [`docs/API.md`](docs/API.md)                                                 |

From 1.0.0 on:

- **MAJOR**: a change that makes a working deployment fail or behave differently without an edit on
  its side. Examples: a configuration key is removed or renamed, a default changes what is accepted,
  an API route or field is removed or changes type, a metric is renamed, a database migration cannot
  be rolled back, the minimum supported Rust version rises for a source build.
- **MINOR**: a backward-compatible addition. A new configuration key with a default that keeps the
  old behaviour, a new API route or optional field, a new metric, a new webhook event.
- **PATCH**: a fix that keeps the interface. A bug fix, a security fix, a performance change, a
  documentation correction, a dependency update without an interface change.

Before 1.0.0 (the current phase) the interface may still change: a breaking change raises **MINOR**
(`0.1.x` → `0.2.0`), everything else raises **PATCH**. Breaking changes are still marked in the
CHANGELOG, under a `### Breaking changes` heading, together with what an operator has to do.

The vendored libsrt version is not part of the version number. A libsrt update is listed in the
CHANGELOG and follows the rules above by its effect: a wire or behaviour change an operator notices
is treated like any other change of that kind.

## 3. CHANGELOG rules

- Format: [Keep a Changelog 1.1.0](https://keepachangelog.com/en/1.1.0/).
- Every pull request that changes behaviour, the interface, the build or the shipped files adds a
  line under `## [Unreleased]`, in one of the groups `Breaking changes`, `Added`, `Changed`,
  `Deprecated`, `Removed`, `Fixed`, `Security`.
- Write for the operator: what changed and what they have to do, not which function was touched.
- A security fix is described only once it is released (see [`SECURITY.md`](SECURITY.md)); until
  then the entry says "security fix" without detail.
- At release time `## [Unreleased]` becomes `## [X.Y.Z] - YYYY-MM-DD`, a new empty `## [Unreleased]`
  goes above it, and the link references at the bottom are updated. The release workflow refuses a
  tag whose section is missing, undated or empty, and publishes that section verbatim as the release
  notes.

## 4. Cutting a release

Releases are built and published only by
[`.github/workflows/release.yml`](.github/workflows/release.yml). Nothing is published to crates.io.

1. Make sure CI and the license workflow are green on `main`.
2. In a pull request against `main`:
   - set `[workspace.package] version` in `Cargo.toml` to the new version;
   - run `cargo update --workspace` so `Cargo.lock` carries the new version (the release builds with
     `--locked`);
   - turn `## [Unreleased]` in `CHANGELOG.md` into `## [X.Y.Z] - YYYY-MM-DD`, add a fresh empty
     `## [Unreleased]` above it, and update the link references:

     ```markdown
     [Unreleased]: https://github.com/AlexanderWagnerDev/sls-srtla/compare/vX.Y.Z...HEAD
     [X.Y.Z]: https://github.com/AlexanderWagnerDev/sls-srtla/compare/vPREV...vX.Y.Z
     ```

     (for the first release: `.../releases/tag/v0.1.0`);

   - update `docs/IMPLEMENTATION-STATUS.md` if the state changed;
   - check locally:

     ```bash
     python3 scripts/release-check.py --tag vX.Y.Z
     ```

3. Merge the pull request.
4. Start the release, either way:
   - push an annotated tag on the merge commit:

     ```bash
     git tag -a vX.Y.Z -m "Release vX.Y.Z"
     git push origin vX.Y.Z
     ```

   - or run the **Release** workflow by hand (Actions → Release → Run workflow) with the tag
     `vX.Y.Z`; it creates the tag on the tip of the branch it runs on (normally `main`) when it does
     not exist yet.
5. The workflow:
   1. checks the tag against `Cargo.toml`, `Cargo.lock` and `CHANGELOG.md`;
   2. runs `cargo fmt --check`, `clippy -D warnings`, the test suite and the live smoke test on the
      tagged commit;
   3. runs the license gate (`reuse lint`, `cargo deny`);
   4. creates a draft GitHub Release, uploads the source archive and the SBOM, and publishes it once
      every file and checksum is there.

No binaries and no container images are built or published; operators build `sls-srtla` from the
source (see the README).

A pre-release tag (`-alpha.N`, `-beta.N`, `-rc.N`) is published as a GitHub pre-release and never
becomes "latest".

### Release assets

| File                         | Content                                                                 |
| ---------------------------- | ----------------------------------------------------------------------- |
| `sls-srtla-X.Y.Z-src.tar.gz` | the complete source of the tag, including the vendored libsrt (MPL-2.0) |
| `sls-srtla-X.Y.Z.cdx.json`   | CycloneDX SBOM of the server and its dependencies                       |
| `*.sha256`, `SHA256SUMS`     | SHA-256 checksums                                                       |

libsrt is MPL-2.0; its source, unmodified, is in the source archive (see
[`LICENSING.md`](LICENSING.md)).

Verify a download:

```bash
sha256sum -c --ignore-missing SHA256SUMS
```

### When something goes wrong

- **The workflow fails before the release is published**: fix the cause on `main`. If the tag must
  point at a new commit, delete the draft release and the tag, then tag again. A published tag is
  never moved.
- **A published release is broken**: do not replace its files. Release a new PATCH version with the
  fix, and mark the broken one in its release notes.
- **Re-running** the workflow for a tag whose release is still a draft is safe: it updates the notes
  and replaces assets of the same name. A run for a tag whose release is already published fails
  without changing anything.

## 5. Supported versions

Before 1.0.0 only the latest release and `main` receive fixes. From 1.0.0 on, the latest MINOR
version receives fixes; see [`SECURITY.md`](SECURITY.md).
