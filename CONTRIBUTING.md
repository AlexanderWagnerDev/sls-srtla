<!-- SPDX-License-Identifier: MIT -->
<!-- SPDX-FileCopyrightText: 2026 AlexanderWagnerDev -->
# Contributing

These rules apply to human contributors and AI agents alike.

## 1. Licensing of contributions

- Own code is **MIT** (`LICENSE`): everything in this repository except the
  vendored libsrt. See [`LICENSING.md`](LICENSING.md).
- Do **not** add code under an incompatible license to an MIT file. Many SRTLA
  receivers in the wild are AGPL; their code must not influence this project.
- Changes to Haivision SRT files and `srt-patches/*.patch` stay **MPL-2.0**.
- Every new file carries an SPDX header, or is covered by an entry in
  `REUSE.toml`. `reuse lint` must pass.
- New Rust dependencies must be allowed by `deny.toml`
  (`cargo deny check`).
- Whether a sign-off (DCO) or a contributor agreement is required has not been
  decided yet.

## 2. Sources you may read

You may read permissively licensed sources (SLS, Haivision SRT) and derive from
them. Do not derive from AGPL-licensed SRTLA implementations: implement from
public protocol facts and the documents in this repository.

## 3. Pull requests

- Commit messages and PR descriptions are in English and follow Conventional Commits.
- PR description: Summary, Tests, Breaking changes, Open questions.
- A change that an operator, a client or a script can notice adds a line under
  `## [Unreleased]` in [`CHANGELOG.md`](CHANGELOG.md). What counts as a
  breaking change is defined in [`VERSIONING.md`](VERSIONING.md).
- Before you open a PR, run `cargo fmt --check`,
  `cargo clippy --workspace --all-targets -- -D warnings`,
  `cargo test --workspace`, `cargo deny check licenses bans sources` and
  `reuse lint`. `scripts/verify-all.sh` runs all of them.
- Changes to `crates/srt/**`, `crates/srt-sys/**` or `srt-patches/**` need a
  license review in addition to the technical review.

## 4. AI agents

AI agents follow [`AGENTS.md`](AGENTS.md).

## 5. Security issues

Do not report security vulnerabilities in public issues or pull requests. See
[`SECURITY.md`](SECURITY.md).
