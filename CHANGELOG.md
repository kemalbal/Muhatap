# Changelog

All notable changes to Muhatap are listed here. The format follows [Keep a Changelog](https://keepachangelog.com/),
and versions follow [Semantic Versioning](https://semver.org/).

## [Unreleased]

### Added
- Play a call's recording on its card: once the recording is in (about 20 s after the call), a play/pause button,
  a seek bar and the time sit next to "Klasörü aç". If it cannot be played, the card says so and opens it in
  Windows' own player instead.

### Fixed
- A finished conversation's card no longer disappears when the next call starts: it stays until its note is written
  or you close it. Older finished cards fold to two lines (who, when, what is left to do) with "Aç" to open them.
  This also holds for a waiting call and a call whose phone went away, until the call log says nobody answered.
- The next-call date field's hint is no longer cut off.

## [0.2.0-beta.1] - 2026-11-27

The first public release. Download `Muhatap-0.2.0-beta.1-windows-x64.zip`, unzip it into a folder of its own and
start `muhatap.exe`; later versions install from inside the app.

### The contact list
- **Today** shows who to call and why, in sections: waiting for a reply, promised for today, follow-ups, and a few
  old leads a day. Every row says why it is there ("wrote on WhatsApp, not answered yet", "3rd try") and when you
  last talked, on which channel and what about.
- Follow-up rules come from the profile: unanswered tries again on days 0, 1, 3, 5, 8 and 14, follow-ups 7, 21 and
  45 days after the last conversation (per status), on-hold reminders at 30, 60 and 90 days, five old leads a day.
- One form after a contact: how (phone, WhatsApp, in person), reached or not, the outcome, a note, the next date
  (typed as 5.12.2026, 5/12, tomorrow or +3, or left empty for the rules to pick) and the status. The outcome
  sets the status for you.
- Import an existing CSV list and map its columns by clicking; the file stays where it is and keeps working in
  Excel. Muhatap adds a missing column (such as the next call date) the first time it writes to the file.
- An optional read-only `[history]` CSV (a WhatsApp export, a CRM export) counts as contact history.
- Search, chips instead of drop-downs, keyboard shortcuts (Ctrl+F, ↑/↓, Enter, Ctrl+Enter, Ctrl+D).

### Calls and transcripts
- A clearer after-call transcript that tells the speakers apart, made in one pass over the whole call.
- The speech engine falls back to the processor when the graphics card fails, restarts itself when it stops, and
  never blocks live transcription with an after-call job.
- Recordings on the phone are deleted only after Muhatap has a verified copy; 48 kHz and one-channel recordings
  work.
- The phone helpers carry the app version, are replaced after an update and stop when Muhatap quits or the phone
  is turned off in the settings.
- Several numbers in one cell (`0532 … / 0533 …`, `veya`, `;`) are split; Turkish numbers are shown as
  `0532 111 22 33`.

### The app
- A new main window with three tabs: Contacts, Phone and Settings. The setup asks for the language first, picks
  the speech model for the computer (small without an NVIDIA card), shows the total download size and offers to
  start at login. An English setup transcribes with automatic language detection instead of Turkish.
- Phone pairing explained from zero, with the QR code shown only when you are ready.
- Settings in plain sections (General, Contact list, Profile, Phone, Transcription, Agents, Updates, About), with
  rare options folded under Advanced.
- Every message is in Turkish or English; errors say what to do, and the technical detail goes to the log.
- Notes are never lost: a card keeps the note until it is saved, and a file open in Excel is retried. A call that
  cannot be written yet waits in `calls.pending.csv` and is written later, also after a restart; a `calls.csv`
  that Excel opened and saved is read back as it was.
- A second start brings the running window forward instead of starting another copy.

### Updates
- Updates come from this repository's public releases, with no account or token. The download is checked against
  its published SHA-256, nothing installs during a call, and a version that does not start is rolled back.
- In the first minute after an update, Settings > Updates can also return to the previous version by hand.

### For developers
- Licensed under GPL-3.0-or-later. Builds and releases run on GitHub Actions; `cargo test`, `cargo clippy` and
  `cargo fmt --check` gate every change.
