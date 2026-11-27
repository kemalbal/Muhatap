# Muhatap design

## What it does

Muhatap is a call assistant that runs between an Android phone and a desktop computer. It does four things:

- When a call rings, or when you place one, it opens a card for the person on the computer screen.
- It transcribes the conversation live while you talk.
- It saves the outcome of the call and your note.
- It records both sides of the call on separate channels and produces a clean transcript afterwards.

Nothing is installed on the phone. The phone side runs inside the `adb` shell (`com.android.shell`, uid 2000)
through `app_process`. The shell user already has the permissions this needs: phone state, call log, contacts and
call audio capture.

Windows is the first target. The code is kept portable to macOS and Linux.

## Components

```
phone (adb shell)                             desktop (single exe, Rust)
┌──────────────────────────────┐   adb        ┌────────────────────────────────────────────┐
│ CallWatcher                  │── stdout ───▶│ core: call state machine → caller card     │
│  (muhatap_watcher_<host>_<v>)│              │   contacts CSV · notes · outcomes (egui)   │
│  READY / RINGING n /         │              │                                            │
│  OFFHOOK n / IDLE / INFO t   │              │                                            │
│ CallRecorder                 │── .up/.down ▶│ live transcript (whisper.cpp server)       │
│  (muhatap_recorder_<v>)      │   .raw       │ after-call transcript (.wav)               │
│  /sdcard/Recordings/Muhatap/ │── .wav ─────▶│ optional summary (external command)        │
└──────────────────────────────┘              └────────────────────────────────────────────┘
```

### Phone side (Java, `phone/`)

`CallWatcher.java` and `CallRecorder.java` are compiled into a single `muhatap.dex` by `phone/build.sh`. The Rust
binary embeds the dex with `include_bytes!`. On each connection Muhatap compares SHA-256 hashes and pushes it to
`/data/local/tmp/muhatap.dex` when the phone's copy differs. Android 12 (API 31) or newer is required; an older phone
gets a plain message instead of a half-working connection.

- **CallWatcher** runs in the foreground and exits when the adb connection drops. It prints one line per event:
  `READY`, `RINGING <number>`, `OFFHOOK <number>`, `IDLE`, `INFO <text>`. The connection counts as up only after
  `READY`; a watcher that does not say it within 15 s fails the session with its last `INFO` lines.

  Outgoing calls report the number too, but for an outgoing call `OFFHOOK` arrives when dialling starts, not when the
  other side answers. Whether the other side answered is read from the call log afterwards: a duration of 0 s means
  not reached (`content query --uri content://call_log/calls`).
- **CallRecorder** runs in the background (`setsid nohup`). When the audio mode becomes `IN_CALL` it starts two
  captures, `VOICE_UPLINK` (the user) and `VOICE_DOWNLINK` (the other side), each 16 kHz, 16-bit mono. During the
  call they are written to `call_<yyMMdd_HHmmss>.up.raw` and `.down.raw`. When the call ends both are merged into a
  stereo WAV (left = user, right = other side) and the raw files are removed.
- **Call tracker** (`CallWatcher track`) runs in the background like the recorder. It notes each call as it begins
  in `/data/local/tmp/muhatap_call` (`<in|out> <start_ms> <answered_ms> <number>`) and removes the file when the
  phone is idle. A watcher started in the middle of a call learns only the state (the phone keeps only a ringing
  call's number), so when the first state after connecting is `OFFHOOK` Muhatap reads this file once. Without it
  (the tracker was not running when the call began) the card says the number could not be read and lets the user
  pick the contact.
- **Process names:** `muhatap_watcher_<host>_<v>`, `muhatap_recorder_<v>` and `muhatap_calls_<v>`, where `<v>` is the
  first eight hex digits of the dex's SHA-256. The watcher's name carries the computer's name, so when two computers
  use the same phone each one only replaces its own stale watcher. A single recorder and a single call tracker run
  per phone. Helpers of another version (an older Muhatap) are replaced at connect and after each call, never during
  one. Muhatap stops them when it quits or when the phone is turned off in the settings, so they do not keep
  recording on their own.

### Desktop side (Rust, `src/`)

| Module | Responsibility |
| --- | --- |
| `phone::adb` | Runs `adb` with timeouts and without console windows. |
| `phone::discovery` | Finds the phone with `adb mdns services` and connects. QR pairing: shows `WIFI:T:ADB;S:<name>;P:<password>;;`, waits for the phone to advertise `_adb-tls-pairing._tcp`, then runs `adb pair`. A six-digit pairing code works as a fallback. |
| `phone::device` | Pushes the dex, starts the watcher and reads its lines, keeps the recorder running, reads call durations and the phone book, streams the growing recordings. |
| `store` | The data folder: contacts CSV (column-mapped; UTF-8 with or without BOM or Windows-1254, `,` or `;`, line endings kept), call log, notes, personal list, call archive, the optional read-only history CSV. Files are replaced atomically; a lock file keeps two computers (or another program that uses the same lock) from writing the same CSV at once. |
| `stt` | Utterance segmenter, the whisper.cpp server backend, live and after-call transcription. |
| `setup` | First-run downloads with progress: Google's platform-tools (not bundled, for licence reasons), the whisper.cpp engine (CPU or CUDA build from its GitHub releases) and a model from Hugging Face. Downloads resume and are checked with SHA-256. |
| `followup` | The follow-up rules: which contact is due today, in which section and why, from the contact's status and date and its contact history (calls, notes, history CSV). Pure functions; the numbers come from the profile. See [leads-and-agents.md](leads-and-agents.md). |
| `update` | Checks this repository's public releases, downloads the zip, checks its SHA-256, swaps the executables and rolls back when the new version does not start. |
| `core` | The orchestrator: the call state machine, background threads and the shared `AppState`. |
| `ui` | egui: status window, setup wizard, phone pairing, settings and the always-on-top caller card. |

#### Caller card

- **Position:** top centre of the screen, above all windows.
- **Known contact:** contact fields and recent calls.
- **In the phone book but not a contact:** an "Add to contacts" form with the name filled in. With `contacts_only`,
  whose calls are not transcribed, a compact card that closes itself after the call unless touched.
- **Which calls are transcribed:** every call except numbers marked personal, live and after the call. With
  `contacts_only` (off by default) only numbers in the contacts. One function holds the rule: `transcribes` in
  `core/machine.rs`.
- **Unknown number:** an "Add to contacts" form with the profile's interest buttons.
- **"Personal":** the number goes to the personal list. Its calls are never transcribed, and no card opens for it
  again unless it is also a contact.
- **Outcome:** "talked" and "no answer" are detected, never chosen. The card only offers outcomes the program cannot
  know; they come from the profile. A note and the next call date are on the card too.
- **Several calls:** a new call ends the older ones. A finished conversation's card stays until its note is written
  or the user closes it, so the next call never takes away a card whose details are not entered yet; missed calls,
  compact cards, cards marked personal or with a saved note leave, and an outgoing call the call log reports as not
  answered leaves then. The newest card is drawn full; older finished cards fold to two lines (who, when, what is
  left to do) with "Aç" to open one again.
- **Recording:** once the recording is in the call's archive folder (about 20 s after the call) the finished card
  plays it: play/pause, a seek bar and the time, through Windows' own MCI (`ui/player.rs`). One recording plays at
  a time, and it stops when its card closes. If it cannot be played, the card says so and offers Windows' player.

#### Live transcript

- **Reading:** the growing `.raw` files are read about once a second with `adb exec-out tail -c +<offset>`.
- **Segmenting:** each channel separately. Audio is split into 30 ms frames; a frame is speech when its RMS exceeds
  `max(0.006, 3 × the 10th percentile of the last ~10 s)`. An utterance ends after 0.7 s of silence or at 12 s. It
  gets 0.3 s of pre-roll; anything shorter than 0.35 s is dropped.
- **Engine:** whisper.cpp's `whisper-server`, started hidden on a free local port. Utterances are posted to
  `/inference` as WAV. With an NVIDIA GPU: the CUDA build and large-v3-turbo; otherwise the CPU build and small.
- **Measurements:** large-v3-turbo on an RTX 3070 transcribes an utterance in about 0.2 s (prototype, faster-whisper).
  The small model on CPU takes about 4 s for 7 s of audio.
- **Robustness:** when the GPU build does not start, the CPU build is tried. An engine that stops is restarted (at
  most three times in ten minutes). Live requests are served before after-call work.

#### After-call transcript

When the call ends the stereo recording is pulled from the phone into the call's archive folder (below). Both
channels are mixed, pauses are shortened to 0.3 s with a time map, and the whole call is transcribed in one request
(no context carried over, temperature 0). Each segment goes to the speaker whose channel holds most of its energy
(75 % or more), otherwise its words are split between them; times are mapped back to the recording. A one-channel
recording (some phones) is transcribed as one speaker, "both sides". A recording is deleted from the phone only
after the pulled copy has the same size as the settled file on the phone and has been renamed into place.

### Data files (defaults)

| File | Content |
| --- | --- |
| `contacts.csv` | The contact list. Which column is the phone, name, status or note comes from the config. |
| `calls.csv` | One row per handled call: time, direction, duration, reached, outcome, note, next call. |
| `personal.csv` | `phone,name,added`. Numbers that are never transcribed and get no card unless they are contacts. |
| `notes.csv` | Notes added from the list or the command line. |
| `calls/<YYYY-MM>/<YYYY-MM-DD_HHMMSS>_<number>/` | One folder per call: `call.wav` (left = you, right = the other side), `live.txt`, `transcript.txt`, `summary.txt` (when a summary command is set) and `call.json` (number, times, outcome, note, transcription state). |

The phone's copy of an archived call's recording is deleted only after the job's last personal check, once the call
is done. When the number turns out to be personal, the archived `call.wav` is deleted only while the phone still has
its copy; once the phone's copy is gone, the archive keeps the only one. A recording that no archived call takes is
removed from the phone's `/sdcard/Recordings/Muhatap` only when the phone's call log proves it expendable: one to
four days after the call, the call-log row that fits both its name and its file time is an unanswered try or a
personal number, and so is every other row whose call overlaps the recording's time. Personal numbers count only
while the personal list can be read and no other computer has touched its marker on the phone in the last two weeks
(`/data/local/tmp/muhatap_host_<host>` stays after that computer quits, as it may still need a recording). After four
days the call log is not trusted: the phone keeps only so many rows per SIM card, so a recording's own row may be gone
while an unanswered try on the other SIM next to it stays. A recording that may belong to an archived call without
audio, and every recording the call log does not place, stays on the phone and is named in the log. Nothing is
deleted while the archive cannot be read, and no recording that no archived call takes while the call log cannot be
read. Not being claimed is never a reason to delete: that rule of 0.2.0-beta.1 deleted the recordings of two real
calls whose folders had been closed by hand as having no recording. That folder has a `.nomedia` file so the gallery does
not list them. The recorder runs only while a
computer transcribes calls. Quitting Muhatap or turning the phone off in the settings, on any computer, stops the
recorder and the call tracker at once, even while another computer's watcher is listed (a computer that went to sleep
leaves one behind for hours). Another connected computer that records starts them again at its next idle check, after
its next call. A computer that transcribes says so on the phone with a marker file,
`/data/local/tmp/muhatap_rec_<host>` (the host tag of its watcher's process name), and removes it when transcription
is turned off and when Muhatap quits or the phone is turned off. A computer with transcription off leaves the recorder
running while another computer that records is connected (its watcher is listed and its marker is there); otherwise
it stops the recorder at its idle check. A listed watcher without a marker, or a marker without a listed watcher,
does not keep it, so with transcription off on every computer the recorder stops.

## Lessons from the phone side

Seen on a Samsung Galaxy Z Fold6 (Android 17, One UI 9).

- On Samsung, `ActivityThread.getSystemContext()` throws a NullPointerException because of `CompatSandbox`. Put a
  `ConfigurationController` into `ActivityThread.mConfigurationController` first (the scrcpy approach).
- `TelephonyManager.listen()` crashes inside `app_process` unless
  `TelephonyFrameworkInitializer.setTelephonyServiceManager(new TelephonyServiceManager())` is called first.
- Build `TelephonyManager` with its hidden `TelephonyManager(Context)` constructor and a fake context that carries the
  shell identity. One obtained through `getSystemService` carries the system package's identity.
- An uncaught exception on the main thread does not kill the process; it hangs. The stack trace shows up in `logcat`
  under `AndroidRuntime(<pid>)`.
- The listener reports the current state (`IDLE`) right after registering, which confirms the registration worked.
- On Windows, a console-less process that spawns children opens a terminal window for each one. Spawn children with
  `CREATE_NO_WINDOW`.
- Whisper invents text on phone audio: without a prompt, silent tails turn into subtitle credits, and temperature
  fallback produces nonsense in other languages. So a prompt is always given, the temperature stays 0 with fallback
  disabled (`-nf`), and known hallucinations are filtered. Turkish "üç artı bir" is often written "3-1"; it is
  rewritten to "3+1" when the profile asks for it.

## Updates and releases

A tag `v<version>` (equal to the version in `Cargo.toml`) starts `.github/workflows/release.yml`: it runs the tests,
builds both executables with the MSVC toolchain (static C runtime, 8 MiB main-thread stack), packages
`Muhatap-<version>-windows-x64.zip` with `scripts/package.ps1` and publishes it with its `.sha256` as a GitHub
release (a pre-release when the version has a `-` suffix). The release notes are the matching `CHANGELOG.md` section.

The app checks the releases anonymously at start and every six hours. An update is installed only when the user
presses the button, never during a call, and only after the zip matches its `.sha256`. The previous executables are
kept as `*.old` until the new version has run for a minute; when it does not start, the previous one is restored.

## Limits and risks

- **Wireless debugging** turns off when the phone restarts or changes Wi-Fi. The user has to turn it on again.
- **Vendor and version differences:** shell permissions and audio sources are not the same on every phone. A list of
  supported devices is kept.
- **The method may be closed:** capturing call audio with shell permissions may be blocked by an Android update.
- **Law:** call recording rules differ by country. In Türkiye, Turkish Penal Code art. 133 and the KVKK (personal
  data protection law) apply. The other side must be informed before recording. This is the user's responsibility
  and the README says so plainly.
