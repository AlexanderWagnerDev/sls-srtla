# Agent rules for this repository

Applies to every AI agent.

## Licensing first

Own code is **MIT**. The only exceptions:

| Area               | License | Why                          |
| ------------------ | ------- | ---------------------------- |
| `third_party/srt/` | MPL-2.0 | Haivision libsrt, unmodified |
| `srt-patches/`     | MPL-2.0 | Patches to those MPL files   |

What follows from that: do not add code under an incompatible license to an MIT file. Many SRTLA
receivers in the wild are AGPL; their code is not an implementation template. Implement from public
protocol facts and the documents in this repository.

The compatibility target, `srt-live-server` (SLS), is **MIT**: you may read it and derive from it.
Compatibility means the documented migration and stats contracts and the same streaming ports, not
every legacy endpoint. See the project scope and open work in `docs/IMPLEMENTATION-STATUS.md` before
proposing new functionality.

## Binding rules

1. Read `README.md` and the document that matches the task before you start.
2. Do not add a dependency without checking it against `deny.toml` and the dependency policy in
   `LICENSING.md`.
3. `unsafe` only in `crates/srt-sys` and `crates/srt`, every block with a `// SAFETY:` comment.
4. No `unwrap`/`expect` on paths that process external input.
5. SPDX header on every new source file (not on Markdown, dotfiles, `.github/`, `scripts/`,
   `examples/` or tests; `REUSE.toml` covers those):

   ```rust
   // SPDX-License-Identifier: MIT
   // SPDX-FileCopyrightText: 2027 AlexanderWagnerDev
   ```

6. Test what you build. A new branch, loop or parser needs a test whose name states the rule
   (`reg_07_reg2_with_known_id_adds_link_and_answers_reg3`).
7. Ask when the specification does not cover a situation. Do not guess.
8. Update `docs/IMPLEMENTATION-STATUS.md` in the same pull request.

## Roles

| Role  | Task                                   | May write            |
| ----- | -------------------------------------- | -------------------- |
| R-RES | Research the protocol, derive the spec | `docs/`              |
| R-SPR | Review the spec                        | `docs/`              |
| R-IMP | Implement                              | `crates/**`          |
| R-VAL | Interop, load, long-running tests      | `tests/`, `scripts/` |
| R-LIC | Licenses and dependencies              | `LICENSING.md`, CI   |

## What you do not do

- Use code under a license incompatible with MIT as a basis.
- Remove copyright notices.
- Change `third_party/srt` (patches belong in `srt-patches/`).
- Mix code of different licenses in one file.

## When unsure

Stop and write the question into the pull request or an issue.
