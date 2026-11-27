# Security policy

## Supported versions

Only the latest release (including the latest beta) receives fixes.

## Reporting a vulnerability

Please report vulnerabilities privately through GitHub: open the repository's **Security** tab and choose
**Report a vulnerability**. Do not open a public issue.

Include what an attacker can do, the steps to reproduce, and the Muhatap version. You will get an answer within a
week. Once a fix is released, the advisory is published with credit to you unless you prefer otherwise.

## What Muhatap does that matters for security

- It talks to your phone over Android wireless debugging (adb) and runs a small helper in the adb shell. Anyone who
  can pair with your phone's wireless debugging can do the same, so turn wireless debugging off on untrusted
  networks.
- It records calls and stores audio, transcripts and notes as plain files in its own folder. Protect that folder
  like any other personal data.
- It listens on a loopback TCP port so the command line and coding agents can reach the running app. Requests need
  the random token in `control.json`, which only your Windows user can read.
- It updates itself from this repository's GitHub releases over HTTPS and checks each download against the
  published SHA-256 before replacing any file. Releases are built by GitHub Actions from the tagged source.
- Executables are not code-signed yet, so Windows SmartScreen may warn on first start.
