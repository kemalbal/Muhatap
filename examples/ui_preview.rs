//! Runs the Muhatap UI against a fake backend so it can be developed without a phone, a speech engine or the real
//! core. Usage: `cargo run --example ui_preview -- [scene]` with scene one of
//! - `main` (default): header with both status pills, the tabs and the contact list;
//! - `phone`, `phone-searching`, `phone-failed`, `phone-setup`, `phone-off`: the Phone tab in each connection state;
//! - `wizard` (first start, language step), `wizard-downloads` (one button, total and per-item progress),
//!   `wizard-failed` (a download that fails with a plain reason);
//! - `settings` (all sections; About is the last one);
//! - call cards: `known`, `unknown`, `joined`, `compact`, `ended`, `all`; `stack` (a call going on above an older
//!   finished conversation without a note, folded); `player` (a finished call with its recording, a 65 s silent WAV
//!   written under the system temp dir at start);
//! - contact list: `list` (Bugün with every section and the contacted-today fold), `list-all` (nothing due, so
//!   the list opens on Tümü), `list-open` (a due contact open with its timeline and form, and a notice),
//!   `list-detail` (the same without the notice), `list-done` (everyone due was contacted), `list-empty` (the
//!   welcome panel), `list-phoneless` (no phone: copy and "Aradım"), `list-nodate`,
//!   `list-whatsapp-id` (a contact WhatsApp knows only by an ID: the WhatsApp button alone).
//! - `recordings`: the Kayıtlar tab with invented calls in every state.
//! - `import`: the "Listeyi içe aktar" dialog with an invented list already chosen (a click cannot be simulated);
//!   `import-start`: the same dialog before a file is chosen.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::{Duration as Dur, Local, NaiveDate};
use muhatap::config::{
    Config, ContactColumns, EngineChoice, PhoneConfig, Profile, SummaryConfig, TranscriptionConfig, UiLanguage,
};
use muhatap::core::{
    AppState, CallPhase, Card, Command, Connection, ContactView, DetailView, EngineState, ListOp, ListSnapshot,
    LiveView, Notice,
};
use muhatap::followup::{
    Channel, ContactEvent, ContactFacts, Dir, EventSource, FollowupRules, FollowupWithKey, LastContact, Reason,
    apply_quota,
};
use muhatap::leads::{ArchiveInfo, ContactSummary, Detail, ListRow, fold};
use muhatap::paths::Paths;
use muhatap::phone::discovery::PairingCode;
use muhatap::setup::catalog::{EngineVariant, ModelInfo};
use muhatap::setup::download::{DownloadState, Progress, Task};
use muhatap::store::Note;
use muhatap::store::{CallRecord, Direction};
use muhatap::stt::Speaker;
use muhatap::ui::setup_wizard::Probe;
use muhatap::ui::{Backend, BackendFactory, Hooks, JobFn, MainTab, RunOptions};

/// A backend that keeps the state in memory and answers commands the way the real core roughly would.
struct Fake {
    state: Arc<Mutex<AppState>>,
}

impl Backend for Fake {
    fn state(&self) -> Arc<Mutex<AppState>> {
        self.state.clone()
    }

    fn send(&self, cmd: Command) {
        // Like the core: a numbered list command is answered with its id, which the list tab waits for.
        if let Command::List { id, cmd } = cmd {
            self.send(*cmd);
            if let Some(n) = self.state.lock().unwrap().list_notice.as_mut() {
                n.id = id;
            }
            return;
        }
        let mut st = self.state.lock().unwrap();
        st.activity.push_back(format!("{}  {:?}", Local::now().format("%H:%M:%S"), short(&cmd)));
        match cmd {
            Command::CloseCard { card } | Command::MarkPersonal { card } => st.cards.retain(|c| c.id != card),
            Command::SetDirty { card, dirty } => {
                st.cards.iter_mut().filter(|c| c.id == card).for_each(|c| c.dirty = dirty)
            }
            Command::Expand { card } => st.cards.iter_mut().filter(|c| c.id == card).for_each(|c| c.compact = false),
            Command::SaveNote { card, outcome, note, next_call } => {
                for c in st.cards.iter_mut().filter(|c| c.id == card) {
                    c.note_saved = true;
                    c.saved_note = Some(muhatap::core::StagedNote {
                        outcome: outcome.clone(),
                        note: note.clone(),
                        next_call: next_call.clone(),
                    });
                    c.dirty = false;
                }
            }
            Command::AddContact { card, name, interest, .. } => {
                for c in st.cards.iter_mut().filter(|c| c.id == card) {
                    c.contact = Some(ContactView { name: name.clone(), status: "new".into(), ..Default::default() });
                    c.message = Some(format!("Kişilere eklendi ({interest})"));
                }
            }
            Command::Simulate(_) => st.cards.push(known_card(9, true)),
            Command::LoadDetail { key } => st.detail = Some(Arc::new(fake_detail(&st.list, &key))),
            Command::UpdateContact { key, patch } => {
                let mut list = (*st.list).clone();
                if let Some(r) = list.rows.iter_mut().find(|r| r.key == key) {
                    if let Some(v) = patch.status {
                        r.summary.status = v;
                    }
                    if let Some(v) = patch.next_step {
                        r.summary.next_step = v;
                    }
                    if let Some(v) = patch.next_step_date {
                        r.due = v.clone();
                        r.due_unreadable = false;
                        r.summary.next_step_date = v;
                    }
                }
                list.revision += 1;
                list.statuses = statuses_of(&list.rows);
                st.detail = Some(Arc::new(fake_detail(&list, &key)));
                st.list = Arc::new(list);
                notice(&mut st, true, "Kaydedildi.", Some(ListOp::Update));
            }
            Command::AddNote { .. } => notice(&mut st, true, "Not eklendi.", Some(ListOp::Note)),
            Command::LogCall { key, call } => {
                let mut list = (*st.list).clone();
                if let Some(r) = list.rows.iter_mut().find(|r| r.key == key) {
                    let channel = Channel::from_call_column(&call.channel);
                    r.followup.last_contact = Some(LastContact {
                        at: Local::now().naive_local(),
                        timed: true,
                        channel,
                        dir: Dir::Out,
                        two_way: call.reached,
                        attempt: !call.reached,
                        summary: muhatap::followup::summary_text(&call.outcome, &call.note),
                    });
                    if !call.status.is_empty() {
                        r.summary.status = call.status;
                    }
                    if !call.next_call.is_empty() {
                        r.due = call.next_call.clone();
                        r.due_unreadable = false;
                        r.summary.next_step_date = call.next_call;
                    }
                }
                list.revision += 1;
                list.statuses = statuses_of(&list.rows);
                st.detail = Some(Arc::new(fake_detail(&list, &key)));
                st.list = Arc::new(list);
                notice(&mut st, true, "Arama kaydedildi.", Some(ListOp::Call));
            }
            Command::AddListContact { number, name, .. } => {
                let mut list = (*st.list).clone();
                let row = list_row(&name, &number, "yeni", "", "");
                let key = row.key.clone();
                list.rows.push(row);
                list.revision += 1;
                list.statuses = statuses_of(&list.rows);
                st.list = Arc::new(list);
                notice(&mut st, true, "Kişi eklendi.", Some(ListOp::Add));
                // Like the core: the tab selects the new contact.
                if let Some(n) = st.list_notice.as_mut() {
                    n.select = Some(key);
                }
            }
            Command::FixCall { .. } => notice(&mut st, true, "Arama kaydı düzeltildi.", Some(ListOp::Fix)),
            Command::DialContact { .. } => notice(&mut st, false, "Telefon yanıt vermedi.", None),
            Command::OpenWhatsApp { .. } => notice(&mut st, true, "WhatsApp açılıyor.", None),
            _ => {}
        }
    }
}

fn notice(st: &mut AppState, ok: bool, text: &str, done: Option<ListOp>) {
    let seq = st.list_notice.as_ref().map_or(1, |n| n.seq + 1);
    st.list_notice = Some(Notice { seq, id: 0, ok, text: text.into(), done, select: None });
}

fn list_row(name: &str, phone: &str, status: &str, step: &str, date: &str) -> ListRow {
    let readable = chrono::NaiveDate::parse_from_str(date, "%Y-%m-%d").is_ok();
    let digits: String = phone.chars().filter(char::is_ascii_digit).collect();
    ListRow {
        summary: ContactSummary {
            id: String::new(),
            name: name.into(),
            phone: phone.into(),
            status: status.into(),
            next_step: step.into(),
            next_step_date: date.into(),
        },
        search: fold(&format!("{name} {phone} {status} {step} {digits}")),
        key: format!("tel:{phone}"),
        due: if readable { date.into() } else { String::new() },
        due_unreadable: !date.is_empty() && !readable,
        // The demo profile shows the interest column on the card.
        shown: vec![["3+1", "2+1", "Dükkân", "4+1", "1+1"][name.len() % 5].to_string()],
        followup: Default::default(),
        has_number: !phone.is_empty(),
        whatsapp_id: String::new(),
    }
}

fn statuses_of(rows: &[ListRow]) -> Vec<(String, usize)> {
    // Like the core: the profile's statuses first, in order, then the others in use.
    let mut out: Vec<(String, usize)> = demo_config().profile.statuses.into_iter().map(|s| (s, 0)).collect();
    for r in rows.iter().filter(|r| !r.summary.status.is_empty()) {
        match out.iter_mut().find(|(s, _)| *s == r.summary.status) {
            Some((_, n)) => *n += 1,
            None => out.push((r.summary.status.clone(), 1)),
        }
    }
    out
}

/// An invented contact event `days_ago` days before `today`, at `hour`:15.
fn event(
    today: NaiveDate,
    days_ago: i64,
    hour: u32,
    channel: Channel,
    dir: Dir,
    two_way: bool,
    summary: &str,
) -> ContactEvent {
    ContactEvent {
        at: (today - Dur::days(days_ago)).and_hms_opt(hour, 15, 0).unwrap_or_default(),
        timed: true,
        channel,
        dir,
        two_way,
        attempt: dir == Dir::Out && !two_way,
        summary: summary.into(),
        source: if channel == Channel::Phone { EventSource::MuhatapCall } else { EventSource::History },
        next_call: None,
        courtesy: None,
    }
}

/// The status, next step, next-step date (days from today) and events of invented contact `i`: ten scenes that
/// together put a contact in every follow-up section (and one without a number).
fn scene(i: usize, today: NaiveDate) -> (&'static str, &'static str, Option<i64>, Vec<ContactEvent>) {
    use Channel::{InPerson, Phone, WhatsApp};
    use Dir::{In, Out};
    let ev = |days, hour, channel, dir, two_way, summary| event(today, days, hour, channel, dir, two_way, summary);
    match i % 10 {
        // Awaiting: they wrote on WhatsApp / called and we missed it.
        0 if i.is_multiple_of(20) => (
            "görüşülüyor",
            "Fiyat listesini gönder",
            None,
            vec![
                ev(9, 11, Phone, Out, true, "Görüştük — 3+1 soruyor"),
                ev(1, 21, WhatsApp, In, true, "Kat planı istedi"),
            ],
        ),
        0 => ("yeni", "", None, vec![ev(0, 9, Phone, In, false, "")]),
        // Promised: the user's date has come (or passed).
        1 => (
            "görüşülüyor",
            "Hafta sonu tekrar ara",
            Some(-(i as i64 % 3)),
            vec![ev(6, 18, Phone, Out, true, "Sonra ara — eşiyle konuşacak")],
        ),
        // Unreached ladder: the next try is due.
        2 => (
            "yeni",
            "İlk arama: hangi daire, bütçe, ne zaman",
            None,
            vec![ev(4, 10, Phone, Out, false, "Tekrar ara"), ev(3, 15, Phone, Out, false, "Mesaj bıraktım")],
        ),
        // Stale: every try made long ago; the daily quota picks a few.
        3 => ("yeni", "", None, (0..6).map(|k| ev(60 - k * 3, 12, Phone, Out, false, "Tekrar ara")).collect()),
        // On hold: a message reminder is due.
        4 => (
            "beklemede",
            "Yeni blok çıkınca haber ver",
            None,
            vec![ev(31 + i as i64 % 4, 16, Phone, Out, true, "Görüştük — şimdilik bekliyor")],
        ),
        // Scheduled: an appointment ahead (tomorrow for some, to confirm today).
        5 => (
            "randevu",
            "Planları göster, ofise davet et",
            Some(1 + i as i64 / 10),
            vec![ev(2, 14, Phone, Out, true, "Ofise gelecek")],
        ),
        // Contacted today: listed under "Bugün görüşülenler".
        6 if i >= 20 => (
            "görüşülüyor",
            "Kat planı hakkında bilgi ver",
            None,
            vec![ev(5, 17, Phone, In, true, "Görüştük"), ev(0, 9, Phone, Out, true, "Görüştük — plan istedi")],
        ),
        // Not due: talked yesterday, the cadence waits.
        6 => ("görüşülüyor", "Kat planı hakkında bilgi ver", None, vec![ev(1, 17, Phone, In, true, "Görüştük")]),
        // Closed.
        7 => (
            if i < 10 { "satış" } else { "kapalı" },
            "",
            None,
            vec![ev(12, 11, InPerson, Out, true, "Sözleşme imzalandı")],
        ),
        // Without a number (the row gets no phone).
        8 => ("yeni", "Numarasını bul", None, Vec::new()),
        // Follow-up after a visit: the cadence step is due.
        _ => ("ofise geldi", "Teklifi hatırlat", None, vec![ev(3, 13, InPerson, In, true, "Ofise geldi, 2+1 baktı")]),
    }
}

/// About 30 invented contacts, evaluated by the real follow-up rules so every section has rows.
fn fake_list() -> ListSnapshot {
    let names = [
        "Selin Kaya",
        "Deniz Aydın",
        "Mert Çelik",
        "Ece Yıldız",
        "Burak Demir",
        "Zeynep Arslan",
        "Can Öztürk",
        "Elif Şahin",
        "Emre Koç",
        "Aylin Doğan",
        "Kerem Polat",
        "Ceren Aksoy",
        "Onur Güneş",
        "Defne Yalçın",
        "Tolga Erdem",
        "Irmak Tan",
        "Barış Kurt",
        "Pelin Acar",
        "Murat Işık",
        "Seda Bulut",
        "Arda Karaca",
        "Gizem Uçar",
        "Yiğit Başaran",
        "Nehir Çakır",
        "Efe Sezer",
        "Buse Taş",
        "Kaan Özkan",
        "Dilara Eren",
        "Volkan Avcı",
        "Merve Kılıç",
    ];
    let today = Local::now().date_naive();
    let day = |d: i64| (today + Dur::days(d)).format("%Y-%m-%d").to_string();
    let rules = FollowupRules::from(&demo_config().profile);
    let mut rows = Vec::new();
    let mut items = Vec::new();
    for (i, n) in names.iter().enumerate() {
        let (status, step, date, events) = scene(i, today);
        let phone = if i % 10 == 8 { String::new() } else { format!("+90555000{:02}{:02}", i / 10, i % 100) };
        // One date the core could not read, to see how it is shown.
        let date = if i == 11 { "ertesi hafta".to_string() } else { date.map(day).unwrap_or_default() };
        let mut row = list_row(n, &phone, status, step, &date);
        if phone.is_empty() {
            row.key = format!("row:{i}:{n}");
        }
        let facts = ContactFacts {
            status,
            next_date: chrono::NaiveDate::parse_from_str(&row.due, "%Y-%m-%d").ok(),
            next_step: step,
            opted_out: false,
            has_number: row.has_number,
            events: &events,
        };
        items.push(FollowupWithKey::new(row.key.clone(), &facts, &rules, today));
        rows.push(row);
    }
    apply_quota(&mut items, &rules, today, None);
    for (row, item) in rows.iter_mut().zip(items) {
        row.followup = item.followup;
    }
    ListSnapshot {
        revision: 1,
        statuses: statuses_of(&rows),
        rows,
        error: None,
        has_status: true,
        has_date: true,
        history: None,
        conflict_copies: Vec::new(),
    }
}

/// Grows with every load, like the real core's counter.
static REVISION: AtomicU64 = AtomicU64::new(0);

fn fake_detail(list: &ListSnapshot, key: &str) -> DetailView {
    let revision = REVISION.fetch_add(1, Ordering::Relaxed) + 1;
    let Some(row) = list.rows.iter().find(|r| r.key == key) else {
        return DetailView { revision, key: key.into(), detail: None, error: Some("Kişi bulunamadı.".into()) };
    };
    let call = |time: &str, dir, dur, reached, outcome: &str, note: &str| CallRecord {
        time: time.into(),
        number: key.into(),
        name: row.summary.name.clone(),
        direction: dir,
        duration_sec: dur,
        reached: Some(reached),
        outcome: outcome.into(),
        note: note.into(),
        next_call: String::new(),
        archive: String::new(),
        channel: String::new(),
    };
    let now = Local::now().naive_local();
    let at = |days: i64, hm: &str| format!("{} {hm}", (now.date() - Dur::days(days)).format("%Y-%m-%d"));
    let calls = vec![
        call(&at(2, "18:05"), Direction::Outgoing, Some(96), true, "Sonra ara", "Fiyat sordu, hafta sonu döner."),
        call(&at(6, "11:30"), Direction::Outgoing, None, false, "Mesaj bıraktım", ""),
    ];
    let mut events: Vec<ContactEvent> = calls.iter().filter_map(ContactEvent::from_call).collect();
    events.push(ContactEvent {
        at: now - Dur::hours(3),
        timed: true,
        channel: Channel::WhatsApp,
        dir: Dir::In,
        two_way: true,
        attempt: false,
        summary: "Kat planını tekrar istedi".into(),
        source: EventSource::History,
        next_call: None,
        courtesy: None,
    });
    events.sort_by_key(|e| e.at);
    let detail = Detail {
        contact: row.summary.clone(),
        fields: [("interest", "3+1"), ("source", "İlan"), ("notes", "Akşamları müsait.")]
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect(),
        events,
        calls,
        notes: vec![Note {
            time: at(2, "18:08"),
            number: key.into(),
            name: row.summary.name.clone(),
            note: "Eşiyle birlikte gelmek istiyor.".into(),
            source: String::new(),
        }],
        archives: vec![ArchiveInfo {
            folder: "calls/demo/180500_905550000000".into(),
            start: format!("{}:12", at(2, "18:05")),
            state: "done".into(),
            audio: None,
            transcript: Some("calls/demo/180500_905550000000/transcript.txt".into()),
            live: None,
            summary: None,
        }],
        followup: row.followup.clone(),
    };
    DetailView { revision, key: key.into(), detail: Some(detail), error: None }
}

fn probe_empty(_: &Paths, _: &Config) -> Probe {
    Probe::default()
}

fn probe_full(_: &Paths, _: &Config) -> Probe {
    Probe {
        adb: true,
        engine: true,
        engine_variant: Some(EngineVariant::Cuda12),
        models: vec!["large-v3-turbo".into()],
    }
}

fn short(cmd: &Command) -> String {
    format!("{cmd:?}").chars().take(90).collect()
}

fn demo_config() -> Config {
    Config {
        ui_language: UiLanguage::Tr,
        data_dir: None,
        default_country_code: "90".into(),
        contacts: ContactColumns {
            file: "contacts.csv".into(),
            phone: "phone".into(),
            other_phones: vec![],
            name: "name".into(),
            status: "status".into(),
            next_step: "next_step".into(),
            notes: "notes".into(),
            shown: vec!["interest".into()],
            interest: "interest".into(),
            source: "source".into(),
            ..ContactColumns::default()
        },
        history: Default::default(),
        profile: {
            let mut profile = Profile::preset("real-estate", UiLanguage::Tr).unwrap_or_default();
            profile.interests = ["1+1", "2+1", "3+1", "4+1", "5+1", "Dükkan"].map(String::from).to_vec();
            profile
        },
        transcription: TranscriptionConfig {
            enabled: true,
            live: true,
            after_call: true,
            language: "tr".into(),
            engine: EngineChoice::Auto,
            model: "large-v3-turbo".into(),
            prompt: "daire, kat, ruhsat, tapu, emsal".into(),
            contacts_only: false,
        },
        phone: PhoneConfig::default(),
        summary: SummaryConfig::default(),
        autostart: false,
        setup_done: true,
        update: Default::default(),
    }
}

fn models() -> Vec<ModelInfo> {
    let m = |id, file, size_mb, note, cpu_friendly| ModelInfo {
        id,
        file,
        size_mb,
        bytes: 0,
        sha256: "",
        note,
        cpu_friendly,
    };
    vec![
        m("large-v3-turbo", "ggml-large-v3-turbo-q5_0.bin", 574, "Best accuracy with fast live use on a GPU", false),
        m("small", "ggml-small-q5_1.bin", 181, "Good balance; fine on a CPU", true),
        m("base", "ggml-base-q5_1.bin", 57, "Fast but misses words", true),
        m("medium", "ggml-medium-q5_0.bin", 514, "Accurate, slow on a CPU", false),
    ]
}

/// A download that fills up over ~25 s, like a real one.
fn fake_spawn(label: String, _job: JobFn) -> Arc<Task> {
    let progress = Arc::new(Progress::default());
    let cancel = Arc::new(AtomicBool::new(false));
    let task = Arc::new(Task { label, progress: progress.clone(), cancel: cancel.clone() });
    std::thread::spawn(move || {
        progress.total.store(740 * 1_048_576, Ordering::Relaxed);
        progress.set_state(DownloadState::Downloading);
        while progress.done.load(Ordering::Relaxed) < 740 * 1_048_576 {
            if cancel.load(Ordering::Relaxed) {
                progress.set_state(DownloadState::Cancelled);
                return;
            }
            progress.done.fetch_add(6 * 1_048_576, Ordering::Relaxed);
            progress.speed.store(30 * 1_048_576, Ordering::Relaxed);
            std::thread::sleep(Duration::from_millis(200));
        }
        progress.set_state(DownloadState::Done);
    });
    task
}

/// A download that runs for a moment and then fails the way GitHub's rate limit does.
fn fake_spawn_failing(label: String, _job: JobFn) -> Arc<Task> {
    let progress = Arc::new(Progress::default());
    let cancel = Arc::new(AtomicBool::new(false));
    let task = Arc::new(Task { label, progress: progress.clone(), cancel });
    std::thread::spawn(move || {
        progress.total.store(574 * 1_048_576, Ordering::Relaxed);
        progress.set_state(DownloadState::Downloading);
        for _ in 0..10 {
            progress.done.fetch_add(4 * 1_048_576, Ordering::Relaxed);
            std::thread::sleep(Duration::from_millis(200));
        }
        progress.set_state(DownloadState::Failed(
            "querying the whisper.cpp releases at https://api.github.com/repos/x/y/releases: http status: 403".into(),
        ));
    });
    task
}

fn known_card(id: u64, live: bool) -> Card {
    let now = Local::now();
    let lines = [
        (Speaker::Me, "Alo, merhaba. Örnek Emlak'tan Deniz ben."),
        (Speaker::Them, "Merhaba Deniz Bey, ilanınızı gördüm. 3+1 daireyle ilgileniyorum."),
        (Speaker::Me, "Tabi, yeni projemizde 3+1 dairelerimiz var."),
        (Speaker::Me, "Ofisimize gelip planları görmek ister misiniz?"),
        (Speaker::Them, "Olur, yarın öğleden sonra uğrayabilirim."),
        (Speaker::Them, "Fiyatlar hakkında da konuşalım."),
    ];
    let last_call = CallRecord {
        time: (now - Dur::days(3)).format("%Y-%m-%d 14:20").to_string(),
        number: "+905550000021".into(),
        name: "Selin Kaya".into(),
        direction: Direction::Outgoing,
        duration_sec: Some(48),
        reached: Some(true),
        outcome: "Sonra ara".into(),
        note: "Fiyat sordu, hafta sonu döneceğini söyledi".into(),
        next_call: (now - Dur::days(1)).format("%Y-%m-%d").to_string(),
        archive: String::new(),
        channel: String::new(),
    };
    Card {
        id,
        number: "+905550000021".into(),
        display_number: "0555 000 00 21".into(),
        number_unknown: false,
        direction: Direction::Incoming,
        direction_unknown: false,
        started: now - Dur::seconds(134),
        phase: if live { CallPhase::Active } else { CallPhase::Ended },
        answered_at: Some(now - Dur::seconds(134)),
        ended_at: (!live).then_some(now),
        duration_sec: (!live).then_some(95),
        reached: Some(true),
        contact: Some(ContactView {
            name: "Selin Kaya".into(),
            status: "yeni".into(),
            next_step: "İlk arama: hangi daire, bütçe, ne zaman; ofise davet.".into(),
            notes: "İlandan aradı. Hafta içi akşamları müsait; eşiyle birlikte gelmek istiyor.".into(),
            extra: vec![("Kaynak".into(), "İlan".into()), ("İlgi".into(), "3+1".into())],
            last_contact: ContactEvent::from_call(&last_call).as_ref().map(LastContact::from),
            reason: Some(Reason::Promised {
                date: now.date_naive() - Dur::days(1),
                overdue_days: 1,
                next_step: "Fiyat listesini gönder".into(),
            }),
        }),
        phone_book_name: None,
        recent_calls: vec![last_call],
        compact: false,
        dirty: false,
        note_saved: false,
        saved_note: None,
        live: LiveView {
            running: live,
            status: if live { "large-v3-turbo, ekran kartı".into() } else { String::new() },
            lines: lines.iter().map(|(w, t)| (*w, t.to_string())).collect(),
        },
        transcript_status: if live { String::new() } else { "Kalıcı döküm hazırlanıyor…".into() },
        transcript_path: None,
        archive: None,
        recording: None,
        summary: (!live).then(|| "Müşteri 3+1 ile ilgileniyor, yarın öğleden sonra ofise gelecek.".into()),
        message: None,
        demo: false,
    }
}

/// Lines added to the live transcript every few seconds, to see the box scroll.
const MORE_LINES: [(Speaker, &str); 6] = [
    (Speaker::Them, "Otopark var mı, bir de asansör kaç kişilik?"),
    (Speaker::Me, "Her daireye bir kapalı otopark yeri düşüyor, asansör sekiz kişilik."),
    (Speaker::Them, "Teslim tarihi ne zaman, ona göre kira sözleşmemi uzatacağım."),
    (Speaker::Me, "Gelecek yılın eylül ayında anahtar teslimi planlıyoruz."),
    (Speaker::Them, "Peşinatın dışında kalan kısım için taksit yapıyor musunuz?"),
    (Speaker::Me, "Evet, yarın ofiste ödeme seçeneklerini de birlikte konuşalım."),
];

fn unknown_card(id: u64) -> Card {
    let mut c = known_card(id, false);
    c.number = "+905550000022".into();
    c.display_number = "0555 000 00 22".into();
    c.contact = None;
    c.recent_calls.clear();
    c.summary = None;
    c.transcript_status.clear();
    c
}

/// Muhatap connected in the middle of a call and could not read its number.
fn joined_card(id: u64) -> Card {
    let mut c = unknown_card(id);
    c.number.clear();
    c.display_number.clear();
    c.number_unknown = true;
    c.direction_unknown = true;
    c.phase = CallPhase::Active;
    c.ended_at = None;
    c.duration_sec = None;
    c.answered_at = None;
    c.reached = None;
    c
}

fn compact_card(id: u64) -> Card {
    let mut c = unknown_card(id);
    c.compact = true;
    c.phone_book_name = Some("Ayşe Teyze".into());
    c.display_number = "0555 000 00 23".into();
    c.phase = CallPhase::Active;
    c.live = LiveView::default();
    c
}

fn ended_card(id: u64) -> Card {
    let mut c = known_card(id, false);
    c.direction = Direction::Outgoing;
    c.reached = Some(false);
    c.duration_sec = Some(0);
    c.live = LiveView::default();
    c.summary = None;
    c.transcript_status.clear();
    c
}

/// A conversation that ended a quarter of an hour ago, its details not entered: under a newer call it is folded.
fn finished_card(id: u64) -> Card {
    let mut c = known_card(id, false);
    c.number = "+905550000024".into();
    c.display_number = "0555 000 00 24".into();
    if let Some(v) = c.contact.as_mut() {
        v.name = "Mert Örnek".into();
    }
    c.started = Local::now() - Dur::minutes(16);
    c.answered_at = Some(c.started);
    c.ended_at = Some(c.started + Dur::seconds(95));
    c
}

/// The recording of the `player` scene, written when the preview starts.
fn preview_recording() -> std::path::PathBuf {
    std::env::temp_dir().join("muhatap-ui-preview").join("call-player").join("call.wav")
}

/// `secs` of silence as the phone's recorder writes it: PCM, 16-bit, 16 kHz, stereo.
fn write_silent_wav(path: &std::path::Path, secs: u32) -> anyhow::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let spec = hound::WavSpec {
        channels: 2,
        sample_rate: 16_000,
        bits_per_sample: 16,
        sample_format: hound::SampleFormat::Int,
    };
    let mut w = hound::WavWriter::create(path, spec)?;
    let mut samples = w.get_i16_writer(16_000 * secs * 2);
    for _ in 0..16_000 * secs * 2 {
        samples.write_sample(0);
    }
    samples.flush()?;
    w.finalize()?;
    Ok(())
}

fn base_state() -> AppState {
    let mut activity = std::collections::VecDeque::new();
    for line in [
        "21:02:11  adb bulundu: platform-tools 36.0.0",
        "21:02:13  Telefon bulundu: 192.168.1.110:40755",
        "21:02:15  Kayıt aracı telefona yüklendi",
        "21:02:16  Rehber okundu: 1.284 kişi",
        "21:14:40  Gelen arama: 0555 000 00 21",
    ] {
        activity.push_back(line.to_string());
    }
    AppState {
        connection: Connection::Connected { serial: "192.168.1.110:40755".into() },
        engine: EngineState::Ready("large-v3-turbo".into()),
        cards: vec![],
        activity,
        contacts_count: 1284,
        demo_running: false,
        list: Default::default(),
        detail: None,
        list_notice: None,
        loading: false,
        recordings: Some(Arc::new(fake_recordings())),
        ..AppState::new(Config::default())
    }
}

fn fake_recordings() -> muhatap::core::RecordingsView {
    use muhatap::core::{RecordingRow, RecordingsView};
    use muhatap::store::archive::ArchiveState;
    let now = Local::now();
    let row = |mins: i64, name: &str, number: &str, out: bool, sec: u32, state: ArchiveState| {
        let audio = matches!(state, ArchiveState::Done | ArchiveState::Pending);
        let folder = std::path::PathBuf::from(format!("C:/Muhatap/data/calls/x{mins}"));
        RecordingRow {
            start: now - Dur::minutes(mins),
            name: name.into(),
            number: number.into(),
            direction: if out { Direction::Outgoing } else { Direction::Incoming },
            duration_sec: Some(sec),
            audio: audio.then(|| folder.join("call.wav")),
            transcript: matches!(state, ArchiveState::Done).then(|| folder.join("transcript.txt")),
            state: Some(state),
            folder,
        }
    };
    RecordingsView {
        revision: 1,
        rows: vec![
            row(12, "Selin Kaya", "0532 111 22 33", false, 192, ArchiveState::Pending),
            row(
                95,
                "Enes Almina Yönetim Şahinler Yanı İnşaat Yöneticisi Deniz Aydın",
                "0532 111 22 44",
                true,
                431,
                ArchiveState::Done,
            ),
            row(60 * 26, "", "0216 555 10 20", false, 64, ArchiveState::Done),
            row(60 * 50, "", "", false, 40, ArchiveState::NoRecording),
            row(60 * 72, "Murat Şahin", "0505 222 33 44", true, 15, ArchiveState::Failed("ses dosyası bozuk".into())),
        ],
    }
}

fn scene_state(scene: &str) -> AppState {
    let mut st = base_state();
    match scene {
        "main" => st.list = Arc::new(fake_list()),
        "wizard" | "wizard-downloads" | "wizard-failed" | "phone-setup" => {
            st.connection = Connection::NeedsAdb;
            st.engine = EngineState::NotInstalled;
        }
        "phone-searching" => st.connection = Connection::Searching,
        "phone-off" => {
            st.connection = Connection::Off;
            st.engine = EngineState::Disabled;
        }
        "known" => st.cards = vec![known_card(1, true)],
        "unknown" => st.cards = vec![unknown_card(1)],
        "joined" => st.cards = vec![joined_card(1)],
        "compact" => st.cards = vec![compact_card(1)],
        "ended" => st.cards = vec![ended_card(1)],
        "all" => st.cards = vec![ended_card(1), compact_card(2), unknown_card(3), known_card(4, true)],
        "stack" => st.cards = vec![finished_card(1), known_card(2, true)],
        "player" => {
            let mut card = known_card(1, false);
            card.archive = preview_recording().parent().map(std::path::Path::to_path_buf);
            card.recording = Some(preview_recording());
            card.transcript_status = "Döküm kaydedildi".into();
            st.cards = vec![card];
        }
        "list" | "list-all" | "list-done" | "list-open" | "list-detail" | "list-phoneless" | "list-nodate"
        | "list-whatsapp-id" => {
            let mut list = fake_list();
            let now = Local::now().naive_local();
            if scene == "list-all" {
                // A quiet day: nothing due and nobody contacted yet, so the tab opens on Tümü by itself.
                for r in &mut list.rows {
                    r.followup.due_today = false;
                    r.followup.quota = false;
                    if let Some(c) = r.followup.last_contact.as_mut()
                        && c.at.date() == now.date()
                        && (c.dir == Dir::Out || c.two_way)
                    {
                        c.at -= Dur::days(1);
                    }
                }
            }
            if scene == "list-done" {
                // The day's work is done: everyone due was called, so Bugün shows the "all done" panel and the fold.
                for (i, r) in list.rows.iter_mut().enumerate().filter(|(_, r)| r.followup.due_today) {
                    r.followup.last_contact = Some(LastContact {
                        at: now - Dur::minutes(7 * i as i64 + 3),
                        timed: true,
                        channel: Channel::Phone,
                        dir: Dir::Out,
                        two_way: i % 3 != 0,
                        attempt: i % 3 == 0,
                        summary: if i % 3 == 0 { "Açmadı".into() } else { "Görüştük".into() },
                    });
                }
            }
            if scene == "list-nodate" {
                list.has_date = false;
            }
            if scene == "list-whatsapp-id" {
                // Selin wrote from an ad: WhatsApp gave an ID instead of her number.
                let r = &mut list.rows[0];
                r.summary.phone.clear();
                r.has_number = false;
                r.whatsapp_id = "100000000000001@lid".into();
            }
            st.list = Arc::new(list);
            st.contacts_count = st.list.rows.len();
            if matches!(scene, "list-open" | "list-detail" | "list-phoneless" | "list-nodate") {
                // A due contact is open, since clicks cannot be simulated here.
                let key = st.list.rows[0].key.clone();
                st.detail = Some(Arc::new(fake_detail(&st.list, &key)));
            }
            if scene == "list-open" {
                // An error notice stays until the next command: here, a write the contacts file refused.
                let text = "Kaydedilemedi: dosya başka bir programda açık (contacts.csv)".into();
                st.list_notice = Some(Notice { seq: 1, id: 0, ok: false, text, done: None, select: None });
            }
            if matches!(scene, "list-phoneless" | "list-nodate") {
                st.connection = Connection::Off;
                st.engine = EngineState::Disabled;
            }
        }
        "list-empty" => st.contacts_count = 0,
        "phone-failed" => {
            st.connection = Connection::Failed { reason: muhatap::phone::PhoneError::NotFound, retry_in_sec: 20 };
            st.engine = EngineState::Failed("başlamadı (ayrıntı günlükte)".into());
        }
        _ => {}
    }
    st
}

/// An invented lead list as Turkish Excel saves it: `;`, CR LF, a header without status or next-call date.
const FAKE_LIST: &str = "Müşteri Adı;Cep Telefonu;Proje;İlgilendiği;Görüşme Notu;Kayıt Tarihi\r\n\
    Ayşe Örnek;0555 000 00 01;Merkez Konutları;3+1;Fiyat listesi istedi;2026-11-02\r\n\
    Ali Örnek;;Kule Evleri;2+1;Numarasını sonra verecek;2026-11-05\r\n\
    Zeynep Deneme;0555 000 00 03;Merkez Konutları;Dükkan;Hafta sonu arayın, çok uzun bir not metni burada;2026-11-09\r\n\
    Mehmet Örnek;0555 000 00 04;Kule Evleri;4+1;;2026-11-12\r\n";

/// The `import` scene: the dialog over a plain window, the way it sits over the main window.
struct ImportScene {
    dialog: muhatap::ui::import::ImportDialog,
    config: Config,
    data_dir: std::path::PathBuf,
}

impl eframe::App for ImportScene {
    fn update(&mut self, ctx: &eframe::egui::Context, _frame: &mut eframe::Frame) {
        use muhatap::ui::theme;
        let frame = eframe::egui::Frame::new().fill(theme::BG).inner_margin(eframe::egui::Margin::same(16));
        eframe::egui::CentralPanel::default().frame(frame).show(ctx, |ui| {
            ui.label(theme::bold("Muhatap").size(22.0));
            ui.label(theme::muted("Kişi listen boş"));
        });
        let env = muhatap::ui::import::ImportEnv {
            lang: self.config.ui_language,
            config: &self.config,
            data_dir: &self.data_dir,
            pick: |_| None,
        };
        if self.dialog.show(ctx, &env).is_some() || !self.dialog.is_open() {
            ctx.send_viewport_cmd(eframe::egui::ViewportCommand::Close);
        }
    }
}

fn run_import_scene(tmp: &std::path::Path, with_file: bool) -> anyhow::Result<()> {
    let data_dir = tmp.join("data");
    std::fs::create_dir_all(&data_dir)?;
    let file = data_dir.join("musteri-listesi.csv");
    std::fs::write(&file, FAKE_LIST)?;
    let mut dialog = muhatap::ui::import::ImportDialog::default();
    dialog.open(with_file.then_some(file));
    let scene = ImportScene { dialog, config: demo_config(), data_dir };
    let native = eframe::NativeOptions {
        viewport: eframe::egui::ViewportBuilder::default().with_title("Muhatap").with_inner_size([780.0, 800.0]),
        ..Default::default()
    };
    eframe::run_native(
        "Muhatap",
        native,
        Box::new(move |cc| {
            muhatap::ui::theme::install_fonts(&cc.egui_ctx);
            muhatap::ui::theme::apply(&cc.egui_ctx);
            Ok(Box::new(scene))
        }),
    )
    .map_err(|e| anyhow::anyhow!("{e}"))
}

fn main() -> anyhow::Result<()> {
    let scene = std::env::args().nth(1).unwrap_or_else(|| "main".into());
    // MUHATAP_PREVIEW_DIR moves the invented data out of %TEMP% (the import dialog warns about lists kept there).
    let tmp = std::env::var_os("MUHATAP_PREVIEW_DIR")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::env::temp_dir().join("muhatap-ui-preview"));
    if scene.starts_with("import") {
        return run_import_scene(&tmp, scene == "import");
    }
    if scene == "player" {
        write_silent_wav(&preview_recording(), 65)?;
    }
    let paths = Paths::under(tmp.join("cfg"), tmp.join("local"));
    let wizard = scene == "wizard";
    let downloads = matches!(scene.as_str(), "wizard-downloads" | "wizard-failed");
    let empty = wizard || downloads || scene == "phone-setup";
    let hooks = Hooks {
        probe: if empty { probe_empty } else { probe_full },
        models,
        has_nvidia_gpu: || {
            std::thread::sleep(Duration::from_millis(600));
            true
        },
        pairing_code: || PairingCode { service_name: "muhatap-4F7Q2K".into(), password: "x9Kd72LmQa".into() },
        spawn: if scene == "wizard-failed" { fake_spawn_failing } else { fake_spawn },
        // The preview must never change Windows' start-at-sign-in entry.
        autostart: |_| Ok(()),
        start_tab: match scene.as_str() {
            "settings" => MainTab::Settings,
            "recordings" => MainTab::Recordings,
            s if s.starts_with("phone") || downloads => MainTab::Phone,
            _ => MainTab::Contacts,
        },
        start_downloads: downloads,
    };
    let factory: BackendFactory = {
        let scene = scene.clone();
        Box::new(move |_, _, repaint| {
            let state = Arc::new(Mutex::new(scene_state(&scene)));
            if scene == "known" || scene == "all" {
                // A new transcript line every few seconds, to see the box scroll.
                let state = state.clone();
                std::thread::spawn(move || {
                    for n in 0..u32::MAX {
                        std::thread::sleep(Duration::from_secs(3));
                        if let Ok(mut st) = state.lock()
                            && let Some(c) = st.cards.iter_mut().find(|c| c.live.running)
                        {
                            let (who, line) = MORE_LINES[n as usize % MORE_LINES.len()];
                            c.live.lines.push((who, line.to_string()));
                        }
                        repaint();
                    }
                });
            }
            Box::new(Fake { state }) as Box<dyn Backend>
        })
    };
    let mut config = demo_config();
    config.phone.enabled = !matches!(scene.as_str(), "list-phoneless" | "list-nodate" | "phone-off");
    // The wizard scene is a first start: it opens with the line-of-work question.
    let opts = RunOptions { first_run: wizard, ..RunOptions::default() };
    muhatap::ui::run_with(config, paths, opts, hooks, factory)
}
