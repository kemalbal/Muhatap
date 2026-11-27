# Contributing to Muhatap

Thank you for helping. Muhatap is a small project; issues, device reports and pull requests are all welcome.

## Reporting a problem

Open an issue with the *Bug report* form. The most useful things to include:

- Muhatap version (Settings > About) and Windows version;
- phone model and Android version, if the problem involves the phone;
- what you did, what you expected and what happened;
- the relevant lines of `logs\muhatap.log` in the program folder (Settings > About > Open logs folder).

Logs mask phone numbers, but read them before you paste: remove anything you do not want to publish.

**Device reports** are especially valuable: if Muhatap works (or does not) on your phone, open an issue with the
*Device report* form so the list of supported phones grows.

## Security issues

Do not open a public issue for a vulnerability. See [SECURITY.md](SECURITY.md).

## Building

Muhatap is plain Rust (edition 2024, Rust 1.88 or newer). Both Windows toolchains work:

- `x86_64-pc-windows-msvc` (what the releases use): needs the Visual Studio Build Tools.
- `x86_64-pc-windows-gnu`: needs a MinGW-w64 toolchain on `PATH` (for example WinLibs).

```sh
cargo build
cargo test
cargo run -- --demo                    # simulated call, no phone needed
cargo run --example ui_preview -- list  # the UI against a fake backend; see the file for scenes
```

The speech engine (whisper.cpp) and adb are downloaded at runtime, so no C/C++ libraries are linked. Keep it that
way: every dependency must be pure Rust or use operating-system APIs only.

`MUHATAP_HOME=<folder>` keeps every file of a test run (config, data, logs, downloads) in that folder.

The phone helper is Java compiled to `phone/muhatap.dex`, which is checked in and embedded in the executable. To
rebuild it you need JDK 17, `android.jar` and `d8.jar`; see `phone/build.sh`.

## Pull requests

- One topic per pull request; describe the user-visible change.
- `cargo fmt`, `cargo clippy --all-targets -- -D warnings` and `cargo test` must pass (CI runs them).
- Add a test for a bug fix where a unit test is possible. UI changes: add or update a scene in
  `examples/ui_preview.rs`, and an `egui_kittest` test for new interactions.
- Every user-visible string goes through `src/ui/i18n.rs` in both Turkish and English.
- Commit messages follow [Conventional Commits](https://www.conventionalcommits.org/) (`feat(list): …`,
  `fix(core): …`).
- Never commit personal data: no real names, phone numbers or recordings, also not in tests or screenshots.

By contributing you agree that your contribution is licensed under the GPL-3.0-or-later, like the rest of the
project.

## Releases

Maintainers raise `version` in `Cargo.toml`, add a `## [x.y.z]` section to `CHANGELOG.md`, merge to `main`, run
`scripts\release.ps1` on `main` (a dry run that refuses any other commit) and push the tag `v<version>` it prints. The
*Release* workflow tests, builds, packages and publishes the zip and its `.sha256`; installed copies of Muhatap pick
it up through the built-in updater.
