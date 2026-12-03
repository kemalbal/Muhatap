# Changelog

All notable changes to Muhatap are listed here. The format follows [Keep a Changelog](https://keepachangelog.com/),
and versions follow [Semantic Versioning](https://semver.org/).

## [Unreleased]

## [0.2.0-beta.5] - 2026-12-03

### Changed
- **Liste:** Bizim mesajımıza yalnız teşekkür ya da emojiyle (🙏, "Teşekkürler", "Sağ olun") verilen cevap artık
  kişiyi **Cevap bekliyor**'a taşımıyor. Cevap okundu sayılır, takip bu mesajın gününden sayılır ve gerekçe
  "🙏 ile cevap verdi · …" diye başlar. "Tamam", "olur" gerçek cevap sayılmaya devam eder. Konuşmayı emojiyle
  açan kişi yine cevap bekler. Geçmiş dosyasındaki işaret için yeni ayar: `history.courtesy_values`.

## [0.2.0-beta.4] - 2026-11-30

### Changed
- **Kişiler:** Aramalar ve notlar artık belirgin çerçeveli ayrı kartlarda görünüyor. En yeni iki kayıt açık.
  Daha eski kayıtları tek tıkla açabilirsiniz. Görüşme giriş formu **Yeni kayıt ekle** başlıklı ayrı bir kartta.
- **Contacts:** Calls and notes now appear on separate cards with clearer borders. The two newest entries are
  visible immediately. Expand the older entries to see the rest. The entry form now has its own **Add a new entry** card.

  Beta.4'ü daha önce kurduysanız yeni kartı almak için Windows paketini yeniden indirin.
  If you already installed beta.4, download the Windows package again to get the new form.

## [0.2.0-beta.3] - 2026-11-28

### Added
- A "Kayıtlar" tab lists every archived call, newest first, with buttons to play the audio, open the transcript and
  open the folder, and a search by name, number or date.

### Changed
- Calls made while the phone was away from the PC for more than a week are fetched too: the sweep at connect reads
  the call log back to a day before the oldest recording still on the phone, up to 60 days.
- Start at sign-in is on by default: a `config.toml` without `autostart` starts Muhatap when you sign in to Windows.
  Muhatap writes the entry only after the first start's questions are answered; turn it off in Settings.

## [0.2.0-beta.2] - 2026-11-27

### Added
- Play a call's recording on its card: once the recording is in (about 20 s after the call), a play/pause button,
  a seek bar and the time sit next to "Klasörü aç". If it cannot be played, the card says so and opens it in
  Windows' own player instead.
- A WhatsApp button for a contact WhatsApp knows only by an ID (`…@lid` instead of a number, as in a chat that began
  from an ad). It opens that chat in WhatsApp on the computer, or, when the computer has no WhatsApp, in WhatsApp
  on the phone (WhatsApp Business first). The contact still comes up when it is due.

### Fixed
- A WhatsApp ID (`…@lid`) in a phone column is no longer read as a phone number.
- A finished conversation's card no longer disappears when the next call starts: it stays until its note is written
  or you close it. Older finished cards fold to two lines (who, when, what is left to do) with "Aç" to open them.
  This also holds for a waiting call and a call whose phone went away, until the call log says nobody answered.
- The next-call date field's hint is no longer cut off.
- The phone cleanup no longer deletes a recording that may be the only copy of a call's audio. Besides the copies
  Muhatap has archived, it deletes only recordings the phone's call log shows as an unanswered try or a call with a
  personal number, and only when the recording's name and its file time both match that call and every other call
  at its time is also an unanswered try or a personal call. Every other recording stays on the phone and the log
  names it. Before, a recording that no archived call claimed was deleted a day later, which lost the recordings of
  two real calls whose folders said "no recording".
  - A recording that may belong to an archived call without audio (no recording found, given up, or a `call.json`
    that cannot be read) is kept, and the log says which call.
  - Only recordings of the last four days go: after that the call log may have lost calls of their time.
  - Nothing is deleted while the archive cannot be read, and no recording that no archived call takes while the call
    log cannot be read. Personal numbers count only while the personal list can be read and no other computer has
    transcribed from the same phone in the last two weeks; the log names such a computer.
- A call made while the personal list (or, with "contacts only", the contact list) could not be read is found again
  by the sweep once the list reads, so it is transcribed after all.
- The sweep and a call joined midway use the computer's clock, like the recordings, so a phone whose clock is off
  still gets the right recording for those calls.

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
