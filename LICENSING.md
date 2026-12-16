<!-- SPDX-License-Identifier: MIT -->
<!-- SPDX-FileCopyrightText: 2026 AlexanderWagnerDev -->
# Licensing

Own code is **MIT** (`LICENSE`).

`third_party/srt/` is an unmodified clone of
[Haivision/srt](https://github.com/Haivision/srt) and is licensed under the
**Mozilla Public License 2.0**. The text is in `LICENSES/MPL-2.0.txt`.

The MPL-2.0 is file-level copyleft: every file stays MPL. Static linking with
MIT code is allowed as long as the MPL files stay unmodified and their source is
available. `third_party/srt` is therefore never changed; patches belong in
`srt-patches/` and stay MPL-2.0 as well.

Third-party crates keep their own licenses (mostly MIT or Apache-2.0). The
policy is in `deny.toml` and is checked by `cargo-deny`.

The documents in this repository are a technical description, not a legal
clearance.
