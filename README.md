<p align="center"><img src="assets/icon/muhatap-256.png" width="112" alt="Muhatap"></p>

<h1 align="center">Muhatap</h1>

<p align="center"><b>Know who you are calling, why, and what you talked about last time.</b><br>
A caller card, live call transcripts and a follow-up list for your Android phone, on your Windows desktop.</p>

<p align="center">
<a href="https://github.com/kemalbal/Muhatap/releases"><img alt="Latest release" src="https://img.shields.io/github/v/release/kemalbal/Muhatap?include_prereleases&label=download"></a>
<a href="LICENSE"><img alt="Licence: GPL-3.0-or-later" src="https://img.shields.io/badge/licence-GPL--3.0--or--later-blue"></a>
<a href="https://github.com/kemalbal/Muhatap/actions/workflows/ci.yml"><img alt="CI" src="https://github.com/kemalbal/Muhatap/actions/workflows/ci.yml/badge.svg"></a>
</p>

<p align="center"><a href="README.tr.md">Türkçe</a></p>

> **Beta.** Muhatap is used every day by a small sales office, but it has been tested on few phones. Please
> [report](https://github.com/kemalbal/Muhatap/issues/new/choose) what works and what does not on yours.

<p align="center">
<img src="docs/images/list.png" width="49%" alt="Today's list: who to call, and why">
<img src="docs/images/contact.png" width="49%" alt="A contact opened: the history and the form after a contact">
</p>
<p align="center">
<img src="docs/images/call-card.png" width="30%" alt="The caller card with the live transcript">
<img src="docs/images/import.png" width="45%" alt="Importing an existing CSV list by clicking its columns">
</p>
<p align="center"><sub>Shown in Turkish with made-up contacts; the interface is also in English (Settings > General).</sub></p>

## What it does

- **A list that tells you who to call today, and why.** Every contact shows the reason it is due ("wrote on
  WhatsApp, not answered yet", "3rd try, the first two did not pick up", "9 days of silence"), when you last talked,
  on which channel and what about. Overdue promises, unanswered messages and follow-ups come first; leads that went
  cold come back a few a day instead of all at once.
- **A caller card on every call.** When your phone rings, or when you dial, the card opens on your desktop with the
  contact's status, last contact and next step. One click adds an unknown number.
- **Live transcript.** Both sides of the call are recorded on separate channels and transcribed while you talk, on
  your own computer with [whisper.cpp](https://github.com/ggml-org/whisper.cpp) (an NVIDIA GPU is used when there is
  one). After the call you get a cleaner transcript that tells the speakers apart. Numbers you mark *personal* are
  never transcribed, and they open no card unless they are also in your contacts.
- **One form after the call.** Reached or not, the outcome, a note, the next date (or let the rules pick it), the
  status. The outcome moves the status for you ("Appointment set" → *appointment*).
- **Your list stays yours.** Contacts are a CSV file you can also open in Excel: import your existing list, map its
  columns, keep working on it in both places.
- **Works without a phone, too.** Then Muhatap is a follow-up list with notes and WhatsApp links, and you dial
  yourself.
- **For coding agents.** A command line (`muhatap-cli`) lets Claude Code, Codex or a script look up contacts, read
  transcripts, log calls and see today's list.
- **Turkish and English** interface. Profiles for general sales and real estate; statuses, outcomes and follow-up
  intervals are editable. Calls are transcribed in Turkish with the Turkish interface and with automatic language
  detection with the English one; Settings > Transcription sets the language.

Nothing is installed on the phone: Muhatap connects over Android's *wireless debugging* and runs a small helper in
the debugging shell. No account, no cloud, no telemetry: your calls and contacts stay on your computer (see
[Privacy](#privacy-and-the-law) for the two exceptions you can choose).

## Install

Requirements: Windows 10 or 11 (64-bit); for calls, an Android 12+ phone on the same Wi-Fi network.

1. Download `Muhatap-<version>-windows-x64.zip` from the [latest release](https://github.com/kemalbal/Muhatap/releases).
2. Unzip it into a folder of its own that you can write to, for example `%LOCALAPPDATA%\Programs\Muhatap` or
   `Documents\Muhatap`. Everything Muhatap needs and saves stays in this folder (in a folder Windows protects, such
   as Program Files, the settings go to `%APPDATA%\Muhatap` and the rest to `%LOCALAPPDATA%\Muhatap`).
3. Start `muhatap.exe`. The executables are not code-signed yet, so Windows may show *Windows protected your PC*:
   choose *More info* → *Run anyway*.
4. The setup asks for the language, your line of work and whether you use a phone, then downloads what it needs
   (about 0.2 GB on a computer without an NVIDIA graphics card, about 1.3 GB with one: Android platform-tools from
   Google, the whisper.cpp engine and a speech model), with progress.
5. With a phone: on the phone tap *Build number* seven times to enable *Developer options* (it is under
   *Settings → About phone*, on Samsung under *Software information*; menu names vary by brand); then
   *Developer options → Wireless debugging → Pair device with QR code*, press *Start pairing* in Muhatap's Phone tab
   and scan the code it shows.

Closing the window keeps Muhatap in the notification area so calls still bring up the card; quit from the tray
icon's menu.

### Updates

Muhatap checks this repository's releases at start and every six hours and shows an *Update* button when a new
version is out. Nothing is installed until you press it, never during a call, and only after the download matches
its published SHA-256. If the new version does not start, Muhatap goes back to the previous one. Your settings, data
and downloads are never touched.

## Your contacts

Muhatap works on a CSV file. Start empty and add contacts as they call, or *Import a list* (in the Contacts tab while
it is empty, or Settings > Contact list): pick a CSV (in Excel: *Save as → CSV UTF-8*), check which column is the
phone, the name, the status and so on, and save. The file stays where it is, so Excel and other tools can keep using
it; Muhatap adds a column only when it needs one (for example the next call date).

Calls, notes and transcripts are kept in Muhatap's `data` folder (`calls.csv`, `notes.csv`, and one folder per
call with the audio and transcripts). Settings > General > Advanced can point Muhatap at another data folder, for
example a synced one. Muhatap does not move the files: copy the contents of `data` there first.

### How "Today" is built

A contact is due today when, first match wins:

1. they called or wrote and nobody answered yet;
2. the date you promised has come (for appointments: the day before, to confirm);
3. they are new and nobody has talked to them yet;
4. nobody answered your tries: again on day 0, 1, 3, 5, 8 and 14, then the list suggests giving up or putting them
   on hold;
5. you talked and then it went quiet: per status, for example on days 7, 21 and 45 after the last conversation.

With a profile that has an on-hold status (the real-estate one has *on hold*), on-hold contacts get a message
reminder at 30, 60 and 90 days, then every 90 days; a due reminder is listed first under the *On hold* chip, not in
*Today*. Contacts that fit none of these (old imports, lists that went cold) wait under *Old leads*, and five of them
a day join *Today*. Closed statuses are never due unless the contact calls or writes again (rule 1). All of these
numbers are in the profile in `config.toml` (see [config.example.toml](config.example.toml)).

If you keep a contact history elsewhere (a WhatsApp export tool, a CRM export), set `[history] file` to that CSV and
`contact` to its column with the contact id or phone number, and Muhatap reads it too, read-only.

## Privacy and the law

Muhatap records phone calls. **In many countries, including Türkiye (Turkish Penal Code art. 133, KVKK), you need
the other party's consent before recording: tell them, and record only if they agree.** Doing so is your
responsibility.

All audio, transcripts, notes and contacts stay on your computer in Muhatap's folder. The only internet traffic is
the downloads from their publishers (Google, GitHub, Hugging Face), at setup or when you pick another model, and the
update check against this repository's releases. The phone connection runs over your local Wi-Fi. The log masks
phone numbers. Two exceptions are yours to make: a summary command you set under Settings > Transcription gets each
transcript and sends it wherever that command sends it, and a coding agent you let run `muhatap-cli` (Claude Code,
Codex) sends what it reads to its own service.

## Command line for coding agents

`muhatap-cli <verb>` (next to `muhatap.exe`) works on the same files, also while the app is closed: `list --due`,
`find`, `show`, `calls`, `transcript`, `set`, `note`, `log`, `fix`, `add`, `whatsapp`, `statuses`; `call` and
`status` talk to the running app. Every verb takes `--json`; `muhatap-cli help` lists them. Settings > Agents can
install a skill that teaches Claude Code or Codex these commands (it asks before writing anything).

## Building and contributing

See [CONTRIBUTING.md](CONTRIBUTING.md). In short: `cargo run -- --demo` runs a simulated call without a phone, and
`cargo run --example ui_preview -- list` shows the interface with made-up data. Design notes are in
[docs/design.md](docs/design.md).

## Licence

Muhatap is free software: GNU General Public License v3.0 or later ([LICENSE](LICENSE)). Third-party components
and their licences are listed in [THIRD-PARTY-NOTICES.md](THIRD-PARTY-NOTICES.md).
