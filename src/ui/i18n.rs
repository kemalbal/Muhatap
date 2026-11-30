//! UI strings in Turkish and English. OWNER: ui agent.
//!
//! One table of `(key, Turkish, English)`. Turkish is the default and is written as a Turkish speaker would say it,
//! not translated word for word. A unit test checks that every key used in the UI sources exists in the table.
//!
//! Glossary: one word per thing, everywhere (tabs, cards, settings, tray, errors). Add here before using a new term.
//!
//! | Türkçe | English | Not this |
//! |---|---|---|
//! | Kişiler | Contacts | rehber, liste |
//! | Telefon | Phone | cihaz, adb |
//! | Ayarlar | Settings | tercihler |
//! | Yazıya dökme | Transcription | konuşma yazısı, transkript |
//! | Konuşma motoru | Speech engine | whisper |
//! | Konuşma modeli | Speech model | |
//! | Eşleştir | Pair | bağla (bağla = connect, after pairing) |
//! | Kablosuz hata ayıklama | Wireless debugging | (Android's own name) |
//! | Sonraki arama | Next call | sonraki adım (= next step, a free text) |
//! | Not | Note | |
//! | Sonuç | Outcome | |
//! | Durum | Status | |
//! | Ulaşıldı / Ulaşılamadı | Reached / Not reached | konuşuldu, cevap yok |
//! | Kişisel numara | Personal number | özel |
//! | Kaydet / Kaydedildi / Kaydedilemedi | Save / Saved / Could not save | |
//! | İndir | Download | kur (kur = install, for things already downloaded) |
//! | Günlük | Log | log |
//! | Veri klasörü | Data folder | |
//! | Gelişmiş | Advanced | |
//! | Güncelleme | Update | |
//!
//! Errors are one plain sentence that says what to do; the technical detail goes to the log, never on screen.

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

use crate::config::UiLanguage;
use crate::setup::catalog::ModelInfo;

/// `(key, Turkish, English)`.
const TABLE: &[(&str, &str, &str)] = &[
    // ---- common
    ("common.cancel", "İptal", "Cancel"),
    ("common.retry", "Tekrar dene", "Try again"),
    ("unit.sec", "sn", "s"),
    ("tab.phone", "Telefon", "Phone"),
    ("tab.settings", "Ayarlar", "Settings"),
    ("tab.contacts", "Kişiler", "Contacts"),
    ("tab.recordings", "Kayıtlar", "Recordings"),
    // ---- recordings tab
    ("rec.title", "Görüşme kayıtları", "Call recordings"),
    ("rec.count", "{n} kayıt", "{n} recordings"),
    ("rec.refresh", "Yenile", "Refresh"),
    ("rec.search_hint", "İsim, numara ya da tarih ara (25.11.2026)", "Search name, number or date (25.11.2026)"),
    ("rec.loading", "Kayıtlar okunuyor…", "Reading the recordings…"),
    (
        "rec.empty",
        "Henüz kayıt yok. Görüşmeler bittikten sonra burada görünür.",
        "No recordings yet. Calls show up here once they end.",
    ),
    ("rec.no_match", "Aramaya uyan kayıt yok.", "No recording matches the search."),
    ("rec.play", "Dinle", "Play"),
    ("rec.transcript", "Döküm", "Transcript"),
    ("rec.folder", "Klasör", "Folder"),
    ("rec.in", "Gelen", "Incoming"),
    ("rec.out", "Giden", "Outgoing"),
    ("rec.hidden", "Gizli numara", "Hidden number"),
    ("rec.pending", "Sırada", "Queued"),
    ("rec.no_audio", "Ses kaydı yok", "No audio"),
    ("rec.failed", "Hata", "Error"),
    ("tray.open", "Muhatap'ı aç", "Open Muhatap"),
    ("tray.quit", "Çık", "Quit"),
    ("tray.update", "Güncelleme var", "Update available"),
    ("lang.tr", "Türkçe", "Turkish"),
    ("lang.en", "İngilizce", "English"),
    ("lang.auto", "Otomatik algıla", "Detect automatically"),
    // ---- list tab
    ("list.search_hint", "Kişi bul: isim, numara, not… (Ctrl+F)", "Find a contact: name, number, note… (Ctrl+F)"),
    ("list.clear_search", "Aramayı temizle", "Clear the search"),
    ("list.found", "{n} kişi bulundu (bütün listede)", "{n} found (whole list)"),
    ("list.progress", "Bugün {done} kişiyle görüşüldü · {left} kişi kaldı", "Contacted today: {done} · {left} to go"),
    ("list.history_file", "Geçmiş dosyası: {when}", "History file: {when}"),
    ("list.history_old", "Geçmiş dosyası bir gündür değişmedi.", "The history file has not changed for a day."),
    ("list.history_skipped", "{n} satır okunamadı ve atlandı.", "{n} rows could not be read and were skipped."),
    ("list.history_skipped_one", "1 satır okunamadı ve atlandı.", "1 row could not be read and was skipped."),
    ("list.history_unreadable", "Geçmiş dosyası okunamadı", "The history file could not be read"),
    ("list.chip_today", "Bugün", "Today"),
    ("list.chip_stale", "Eski adaylar", "Old leads"),
    ("list.chip_on_hold", "Bekleyen", "On hold"),
    ("list.chip_no_number", "Numarasız", "No number"),
    ("list.chip_all", "Tümü", "All"),
    ("list.status_label", "Durum:", "Status:"),
    ("list.status_other", "Diğer", "Other"),
    ("list.sort_label", "Sırala:", "Sort:"),
    ("list.sort_date", "Tarih", "Date"),
    ("list.sort_last", "Son temas", "Last contact"),
    ("list.sort_name", "Ad", "Name"),
    ("list.sec_awaiting", "Cevap bekliyor", "Awaiting a reply"),
    ("list.sec_promised", "Bugün sözümüz var", "Promised for today"),
    ("list.sec_followup", "Takip", "Follow-up"),
    ("list.sec_quota", "Eski adaylardan", "From the old leads"),
    ("list.sec_touched", "Bugün görüşülenler ✔", "Contacted today ✔"),
    ("list.touched_today", "✔ bugün", "✔ today"),
    ("list.due_today", "Bugün", "Today"),
    ("list.due_tomorrow", "Yarın", "Tomorrow"),
    ("list.days_late", "{n} gün gecikti", "{n} days late"),
    ("list.days_late_one", "1 gün gecikti", "1 day late"),
    ("list.message_due_short", "Mesaj zamanı", "Message due"),
    ("list.mon_1", "Oca", "Jan"),
    ("list.mon_2", "Şub", "Feb"),
    ("list.mon_3", "Mar", "Mar"),
    ("list.mon_4", "Nis", "Apr"),
    ("list.mon_5", "May", "May"),
    ("list.mon_6", "Haz", "Jun"),
    ("list.mon_7", "Tem", "Jul"),
    ("list.mon_8", "Ağu", "Aug"),
    ("list.mon_9", "Eyl", "Sep"),
    ("list.mon_10", "Eki", "Oct"),
    ("list.mon_11", "Kas", "Nov"),
    ("list.mon_12", "Ara", "Dec"),
    ("list.ago_today", "bugün", "today"),
    ("list.ago_now", "az önce", "just now"),
    ("list.ago_min", "{n} dk önce", "{n} min ago"),
    ("list.ago_hours", "{n} saat önce", "{n} h ago"),
    ("list.ago_yesterday", "dün", "yesterday"),
    ("list.ago_yesterday_at", "dün {time}", "yesterday {time}"),
    ("list.ago_days", "{n} gün önce", "{n} days ago"),
    ("list.clock_today", "bugün {time}", "today {time}"),
    ("list.why_closed", "Kapandı; takip yok", "Closed; no follow-up"),
    ("list.why_opted_out", "Aranmak istemiyor", "Asked not to be contacted"),
    ("list.why_missed", "Aradı, dönülmedi · {ago}", "Called us, not called back · {ago}"),
    ("list.why_wrote_wa", "WhatsApp'tan yazdı, cevap verilmedi · {ago}", "Wrote on WhatsApp, not answered · {ago}"),
    ("list.why_wrote", "Yazdı, cevap verilmedi · {ago}", "Wrote to us, not answered · {ago}"),
    ("list.why_promised", "Bugün için söz verildi", "Promised for today"),
    ("list.why_promised_late", "Söz verilen gün {n} gün geçti ({date})", "The promised day was {n} days ago ({date})"),
    ("list.why_promised_late_one", "Söz verilen gün dündü ({date})", "The promised day was yesterday ({date})"),
    ("list.why_confirm", "Yarın randevu var, teyit et ({date})", "Appointment tomorrow; confirm it ({date})"),
    ("list.why_scheduled", "Planlı gün: {date}", "Planned for {date}"),
    ("list.why_new", "Yeni aday; ilk arama", "New lead; first call"),
    ("list.why_unreached", "Ulaşılamadı · {n}. deneme (son: {ago})", "Not reached · try {n} (last: {ago})"),
    ("list.why_unreached_until", "Ulaşılamadı · {n}. deneme {date}", "Not reached · try {n} on {date}"),
    ("list.why_gave_up", "{n} denemede ulaşılamadı", "Not reached in {n} tries"),
    ("list.why_silent", "{n} gündür ses yok · {step}. takip", "No contact for {n} days · follow-up {step}"),
    ("list.why_silent_one", "Dünden beri ses yok · {step}. takip", "No contact since yesterday · follow-up {step}"),
    ("list.why_silent_until", "Sonraki takip: {date}", "Next follow-up: {date}"),
    ("list.why_cadence_done", "Takipler bitti, {n} gündür ses yok", "Follow-ups done, no contact for {n} days"),
    ("list.why_cadence_done_one", "Takipler bitti, dünden beri ses yok", "Follow-ups done, no contact since yesterday"),
    ("list.why_message_due", "Beklemede · mesaj zamanı ({n}. gün)", "On hold · time for a message (day {n})"),
    ("list.why_on_hold_until", "Beklemede · sonraki mesaj {date}", "On hold · next message {date}"),
    ("list.why_never", "Hiç ulaşılamadı; eski aday", "Never reached; old lead"),
    ("list.why_nothing", "Şimdilik takip yok", "Nothing due for now"),
    ("list.last", "Son temas", "Last contact"),
    ("list.never", "Hiç temas yok", "No contact yet"),
    ("list.dir_out", "giden", "outgoing"),
    ("list.dir_in", "gelen", "incoming"),
    ("list.reached_short", "ulaşıldı", "reached"),
    ("list.not_reached_short", "ulaşılamadı", "not reached"),
    ("list.missed", "cevapsız arama", "missed call"),
    ("list.in_person", "yüz yüze", "in person"),
    ("list.next_step_pill", "Sonraki:", "Next:"),
    ("list.interest", "İlgi", "Interest"),
    ("list.no_number", "Numara yok", "No number"),
    ("list.call", "📞 Ara", "📞 Call"),
    ("list.whatsapp", "WhatsApp", "WhatsApp"),
    (
        "list.whatsapp_hidden_tip",
        "WhatsApp bu kişinin numarasını göstermiyor (reklamdan gelen sohbet). Sohbet WhatsApp'ın verdiği kimlikle \
         açılır: bilgisayarda WhatsApp yoksa telefondaki WhatsApp'ta.",
        "WhatsApp hides this contact's number (a chat that came from an ad). The chat opens by the ID WhatsApp gave: \
         in WhatsApp on the phone when this computer has no WhatsApp.",
    ),
    ("list.called", "Aradım", "I called"),
    ("list.called_tip", "Telefondan aradıysan sonucu buradan gir.", "Called from your phone? Enter the result here."),
    ("list.copy_tip", "Numarayı kopyala: {n}", "Copy the number: {n}"),
    (
        "list.copy_tip_manual",
        "Numarayı kopyalar; telefondan ara, sonra “Aradım”a bas.",
        "Copies the number; dial it on your phone, then press “I called”.",
    ),
    ("list.copy", "Kopyala", "Copy"),
    ("list.copied", "✔ Kopyalandı", "✔ Copied"),
    (
        "list.dial_no_phone",
        "Telefon bağlı değil; numarayı telefondan çevir.",
        "No phone connected; dial the number on your phone.",
    ),
    (
        "list.dial_mode_off",
        "Ayarlarda arama kapalı; numarayı telefondan çevir.",
        "Dialling is off in Settings; dial the number on your phone.",
    ),
    (
        "list.dial_searching",
        "Telefon aranıyor; bağlanınca buradan arayabilirsin.",
        "Looking for the phone; you can call from here once it connects.",
    ),
    (
        "list.date_unreadable",
        "Tarih okunamadı; 05.12.2026 gibi yaz.",
        "The date is not readable; write it like 2026-12-05.",
    ),
    ("list.add_btn", "+ Kişi ekle", "+ Add contact"),
    ("list.add_title", "Kişi ekle", "Add a contact"),
    ("list.number", "Numara", "Number"),
    ("list.name", "İsim", "Name"),
    ("list.note", "Not", "Note"),
    ("list.add", "Ekle", "Add"),
    ("list.loading", "Yükleniyor…", "Loading…"),
    (
        "list.read_error",
        "Kişi dosyası okunamadı; 5 sn sonra yeniden denenecek (Excel'de açık olabilir).",
        "The contacts file could not be read; trying again in 5 s (it may be open in Excel).",
    ),
    ("list.conflicts", "Eşitleme çakışması kopyaları var: {files}", "Sync conflict copies found: {files}"),
    ("list.welcome_title", "Kişi listen boş", "Your contact list is empty"),
    (
        "list.welcome_text",
        "Kişileri tek tek ekleyebilir ya da elindeki listeyi içe aktarabilirsin.",
        "Add contacts one by one, or import the list you already have.",
    ),
    ("list.import_btn", "Listeyi içe aktar (CSV / Excel'den kaydedilmiş)", "Import a list (CSV / saved from Excel)"),
    ("list.reading_from", "Okunan dosya:", "Reading:"),
    ("list.open_folder", "Klasörü aç", "Open folder"),
    ("list.search_empty", "“{q}” için kimse yok", "Nobody matches “{q}”"),
    ("list.status_empty", "Bu durumda kimse yok", "Nobody has this status"),
    ("list.chip_empty", "Bu listede kimse yok", "Nobody on this list"),
    ("list.today_done", "Bugün aranacak kimse kalmadı 👍", "Nobody left to call today 👍"),
    ("list.tomorrow_n", "Yarın: {n} kişi", "Tomorrow: {n}"),
    ("list.show_all", "Tümünü göster", "Show everyone"),
    (
        "list.unsaved",
        "Bu kişide kaydedilmemiş değişiklik var. Başka kişiye geçilirse kaybolur.",
        "This contact has unsaved changes. They are lost if you open another contact.",
    ),
    ("list.unsaved_leave", "Kaydetmeden geç", "Leave without saving"),
    ("list.unsaved_stay", "Bu kişide kal", "Stay on this contact"),
    (
        "list.detail_error",
        "Bu kişinin bilgileri okunamadı; birazdan yeniden denenecek.",
        "This contact's details could not be read; trying again shortly.",
    ),
    (
        "list.detail_retry",
        "Bilgiler yenilenemedi; son okunan hali gösteriliyor.",
        "Could not refresh; showing the last copy read.",
    ),
    ("list.no_history", "Henüz arama ya da not yok.", "No calls or notes yet."),
    ("list.history_title", "Aramalar ve notlar", "Calls and notes"),
    ("list.new_entry", "Yeni kayıt ekle", "Add a new entry"),
    ("list.history_older", "Daha eski kayıtlar ({n})", "Older entries ({n})"),
    ("list.from_history", "(geçmiş dosyasından)", "(from the history file)"),
    ("list.archive_entry", "Kayıt", "Recording"),
    ("list.listen", "Kaydı dinle", "Play recording"),
    ("list.open_transcript", "Dökümü aç", "Open transcript"),
    ("list.fix", "Düzelt", "Correct"),
    ("list.fix_title", "Arama kaydını düzelt", "Correct the call record"),
    ("list.fix_remove", "Kaydı sil", "Remove record"),
    ("list.fix_remove_sure", "Evet, sil", "Yes, remove"),
    (
        "list.fix_remove_hint",
        "Yanlış kişiye ya da yanlışlıkla girilen kayıt silinir. Kişinin durumu ve tarihi değişmez.",
        "For a call logged on the wrong contact or by mistake. The contact's status and date stay as they are.",
    ),
    ("list.outcome", "Sonuç", "Outcome"),
    ("list.how", "Nasıl?", "How?"),
    ("list.how_phone", "📞 Telefon", "📞 Phone"),
    ("list.how_whatsapp", "💬 WhatsApp", "💬 WhatsApp"),
    ("list.how_in_person", "👥 Yüz yüze", "👥 In person"),
    ("list.wa_hint", "Mesaj attıysan Kaydet'e bas", "Sent the message? Press Save"),
    ("list.result", "Görüşme", "Call"),
    ("list.reached", "Ulaştım", "Reached"),
    ("list.not_reached", "Ulaşamadım", "Not reached"),
    (
        "list.dialled",
        "Sonuç arama kartında kaydedilir; burada not, tarih ve durum kaydedilir.",
        "The result is recorded on the call card; here you save the note, date and status.",
    ),
    ("list.dialled_undo", "Aramadım, sonucu burada gireceğim", "I did not call; I'll enter the result here"),
    ("list.talk_hint", "Ne konuşuldu?", "What was said?"),
    ("list.next_call", "Sonraki arama", "Next call"),
    ("list.next_call_required", "Sonraki arama (gerekli)", "Next call (required)"),
    ("list.date_hint", "GG.AA.YYYY", "YYYY-MM-DD"),
    ("list.tomorrow", "Yarın", "Tomorrow"),
    ("list.days3", "+3 gün", "+3 days"),
    ("list.week", "+1 hafta", "+1 week"),
    ("list.date_needed", "Bu sonuç için sonraki arama tarihi gerekli.", "This outcome needs a next call date."),
    (
        "list.date_format",
        "Tarihi 05.12.2026, “yarın” ya da +3 gibi yaz.",
        "Write the date like 2026-12-05, “tomorrow” or +3.",
    ),
    (
        "list.no_date_col",
        "Sonraki arama tarihi için sütun seçilmemiş (Ayarlar › Kişi listesi); tarih tutulamıyor.",
        "No column is chosen for the next call date (Settings › Contact list), so the date cannot be kept.",
    ),
    (
        "list.date_col_needed",
        "Bu sonuç sonraki arama tarihi ister, ama tarih sütunu seçilmemiş. Ayarlar › Kişi listesi'nde “Sonraki arama” \
         için bir sütun seç (yoksa Muhatap ekler); sonra kaydedebilirsin.",
        "This outcome needs a next call date, but no date column is chosen. In Settings › Contact list, choose a \
         column for “Next call” (Muhatap can add one); then you can save.",
    ),
    (
        "list.date_past",
        "Bu gün geçti; bugünü ya da sonraki bir günü yaz.",
        "That day has passed; enter today or a later day.",
    ),
    ("list.saving", "Kaydediliyor…", "Saving…"),
    ("list.next_rule", "Boş bırakırsan sıradaki: {when}", "Left empty, next up: {when}"),
    ("list.next_try", ", {n}. deneme", ", try {n}"),
    ("list.next_today", "Boş bırakırsan bugünün listesinde kalır", "Left empty, the contact stays on today's list"),
    ("list.next_stale", "Boş bırakırsan eski adaylara düşer", "Left empty, the contact goes to the old leads"),
    ("list.next_closed", "Kapalı durum: takip yok", "Closed status: no follow-up"),
    ("list.next_none", "Boş bırakırsan sonraki arama planlanmaz", "Left empty, no next call is planned"),
    ("list.what_next", "Ne konuşulacak?", "Next step?"),
    ("list.status", "Durum", "Status"),
    ("list.hold_hint", "Ulaşılamıyor; beklemeye al?", "Can't reach them; put on hold?"),
    ("list.hold_btn", "{n} yap", "Set to {n}"),
    ("list.save", "Kaydet", "Save"),
    ("list.save_key", "Ctrl+Enter", "Ctrl+Enter"),
    ("list.as_note", "Sonuç seçilmedi; yazdığın not olarak eklenir.", "No result picked; the text is added as a note."),
    ("list.other_fields", "Diğer bilgiler", "Other details"),
    // ---- status header
    ("status.retry_now", "Şimdi dene", "Retry now"),
    ("status.activity", "Ayrıntılar (günlük)", "Details (log)"),
    ("status.demo", "Deneme araması", "Demo call"),
    ("status.demo_running", "Deneme sürüyor…", "Demo running…"),
    (
        "status.demo_hint",
        "Örnek bir arama kartı açar; gerçek arama yapılmaz.",
        "Opens a sample call card; no real call is made.",
    ),
    ("status.no_activity", "Henüz bir şey olmadı.", "Nothing has happened yet."),
    ("conn.needs_adb", "Telefon araçları (adb) kurulu değil", "Phone tools (adb) are not installed"),
    ("conn.needs_setup", "Telefon kurulumu bekliyor", "Phone setup needed"),
    ("conn.searching", "Telefon aranıyor…", "Looking for the phone…"),
    ("conn.connected", "Telefon bağlı", "Phone connected"),
    ("conn.problem", "Telefon bağlanamadı", "Phone connection problem"),
    ("conn.retry_in", "yeniden deneme:", "retrying in"),
    ("conn.off", "Telefon kapalı", "Phone off"),
    ("phoneless.title", "Muhatap telefonsuz kullanılıyor", "Muhatap is used without a phone"),
    (
        "phoneless.desc",
        "Muhatap şu an telefona bağlanmıyor. Kişiler, notlar ve WhatsApp telefonsuz da çalışır; aramayı telefonundan kendin yaparsın. Arayan kartı, kayıt ve yazıya dökme için telefonu bağla.",
        "Muhatap is not connecting to a phone. Contacts, notes and WhatsApp work without one; you dial from your phone yourself. Connect the phone for caller cards, recordings and transcripts.",
    ),
    ("phoneless.connect", "Telefonu bağla", "Connect a phone"),
    (
        "phone.connected",
        "Telefon hazır. Aramalar geldiğinde kişi kartı kendiliğinden açılır.",
        "The phone is ready. A contact card opens automatically for calls.",
    ),
    (
        "phone.searching",
        "Telefonda Kablosuz hata ayıklama açık olsun; telefonla bilgisayar aynı Wi-Fi'da olmalı.",
        "Turn on Wireless debugging and keep the phone and computer on the same Wi-Fi.",
    ),
    (
        "phone.needs_adb",
        "Telefonu bağlamak için önce gerekli araçları indir.",
        "Download the required tools before connecting the phone.",
    ),
    (
        "phone.failed",
        "Telefon bulunamadı. Kablosuz hata ayıklamayı ve aynı Wi-Fi bağlantısını denetleyip yeniden dene.",
        "The phone was not found. Check Wireless debugging and the Wi-Fi connection, then try again.",
    ),
    (
        "phone.engine_failed",
        "Yazıya dökme başlatılamadı. Yeniden başlatmayı dene.",
        "Transcription could not start. Try restarting it.",
    ),
    ("phone.restart_engine", "Yazıya dökmeyi yeniden başlat", "Restart transcription"),
    ("phone.starting", "Telefon bağlantısı başlatılıyor…", "Starting the phone connection…"),
    (
        "phone.pair_hint",
        "Telefon bu bilgisayarla hiç eşleşmediyse önce aşağıdaki adımlarla eşleştir.",
        "If the phone has never been paired with this computer, pair it with the steps below first.",
    ),
    ("phone.install_cpu", "İşlemci sürümünü indir", "Download the processor version"),
    ("set.phone", "Telefon", "Phone"),
    (
        "set.phone_enabled",
        "Telefonla çalış (arayan kartı, kayıt, yazıya dökme)",
        "Work with a phone (caller card, recording, transcripts)",
    ),
    (
        "set.phone_off_hint",
        "Kapalıyken Muhatap telefona bağlanmaz ve konuşma motorunu başlatmaz; kişiler, notlar ve WhatsApp çalışır.",
        "When off, Muhatap does not connect to a phone or start the speech engine; contacts, notes and WhatsApp still work.",
    ),
    ("set.dial_mode", "Bilgisayardan arama", "Dialling from the computer"),
    ("dial.dial", "Numarayı telefonda çeviriciye yaz", "Fill in the number on the phone's dialler"),
    ("dial.call", "Hemen ara", "Call at once"),
    ("dial.off", "Kapalı", "Off"),
    ("engine.disabled", "Yazıya dökme kapalı", "Transcription is off"),
    ("engine.not_installed", "Yazıya dökme kurulmadı", "Transcription is not set up"),
    ("engine.starting", "Yazıya dökme hazırlanıyor…", "Preparing transcription…"),
    ("engine.downloading", "İndiriliyor %{n}", "Downloading {n}%"),
    ("engine.ready", "Yazıya dökme hazır", "Transcription ready"),
    ("engine.failed", "Yazıya dökme sorunu", "Transcription problem"),
    ("engine.auto", "Otomatik (ekran kartı varsa o)", "Automatic (GPU if present)"),
    ("engine.cuda", "NVIDIA ekran kartı (CUDA)", "NVIDIA GPU (CUDA)"),
    ("engine.cpu", "İşlemci (CPU)", "Processor (CPU)"),
    // ---- setup wizard
    ("wiz.title", "Kurulum", "Setup"),
    (
        "wiz.intro",
        "Telefonla çalışmak için birkaç parça indirilir. Tek düğme hepsini indirir; iptal edip sonra devam edebilirsin.",
        "Working with a phone needs a few downloads. One button gets them all; you can cancel and continue later.",
    ),
    ("wiz.downloads.title", "İndirmeler", "Downloads"),
    ("wiz.skip", "Şimdilik atla", "Skip for now"),
    ("wiz.options", "Seçenekleri değiştir", "Change the choices"),
    ("wiz.done", "Tamam", "Done"),
    ("wiz.continue", "Devam", "Continue"),
    ("wiz.language.title", "Dil", "Language"),
    (
        "wiz.language.desc",
        "Muhatap bu dili hemen kullanır. Sonra Ayarlar'dan değiştirebilirsin.",
        "Muhatap uses this language immediately. You can change it later in Settings.",
    ),
    ("wiz.phone.title", "Telefon kullanımı", "Phone use"),
    ("wiz.phone.with", "Telefonla kullan", "Use with a phone"),
    (
        "wiz.phone.with_desc",
        "Arayan kartı, görüşme kaydı ve yazıya dökme çalışır.",
        "Use caller cards, call recording and transcription.",
    ),
    ("wiz.phone.without", "Telefonsuz kullan", "Use without a phone"),
    (
        "wiz.phone.without_desc",
        "Kişi listesi, notlar ve WhatsApp çalışır; aramaları telefondan kendin yaparsın.",
        "Contacts, notes and WhatsApp work; you make calls on the phone yourself.",
    ),
    ("wiz.profile.title", "Muhatap'ı ne iş için kullanacaksın?", "What will you use Muhatap for?"),
    (
        "wiz.profile.desc",
        "Kişi eklerken çıkan düğmeler, görüşme sonuçları ve durumlar buna göre gelir. Ayarlar > Profil'den sonra değiştirilebilir.",
        "The buttons for new contacts, the call outcomes and the statuses follow this choice. Change them later in Settings > Profile.",
    ),
    (
        "preset.general",
        "Her iş için: bilgi, teklif, randevu; durumlar yeni → görüşülüyor → kazanıldı / kaybedildi.",
        "Any line of work: information, quote, appointment; statuses new → in talks → won / lost.",
    ),
    (
        "preset.real-estate",
        "Emlak satışı: daire tipleri (2+1, 3+1…), ofis ziyareti, satış; konuşmada \"3-1\" → \"3+1\".",
        "Real-estate sales: flat types (2+1, 3+1…), office visits, sales; \"3-1\" → \"3+1\" in transcripts.",
    ),
    ("wiz.profile.later", "Şimdilik genel kalsın", "Keep the general one for now"),
    ("wiz.install_all", "İndir (≈ {size})", "Download (≈ {size})"),
    ("wiz.total", "Toplam", "Total"),
    ("wiz.installed", "kurulu", "installed"),
    ("wiz.recommended", "önerilen", "recommended"),
    (
        "wiz.failed",
        "İndirme tamamlanamadı. Bağlantını ve boş disk alanını denetleyip yeniden dene.",
        "The download could not finish. Check your connection and free disk space, then try again.",
    ),
    (
        "wiz.err_rate",
        "GitHub şu an çok fazla istek aldığı için indirmeye izin vermedi. Birkaç dakika sonra yeniden dene.",
        "GitHub refused the download because of too many requests. Try again in a few minutes.",
    ),
    (
        "wiz.err_refused",
        "Sunucu indirmeye izin vermedi. Ağındaki bir engel (ör. şirket güvenlik duvarı) olabilir; biraz sonra ya da başka bir ağdan yeniden dene.",
        "The server refused the download. Something on your network (such as a company firewall) may be blocking it; try again later or from another network.",
    ),
    (
        "wiz.err_disk",
        "Diskte yeterli boş yer yok. Biraz yer açıp yeniden dene.",
        "There is not enough free disk space. Free some space and try again.",
    ),
    (
        "wiz.err_checksum",
        "İndirilen dosya bozuk geldi. Yeniden dene; yine olursa sorunu bildir.",
        "The downloaded file arrived damaged. Try again; if it happens again, report the problem.",
    ),
    (
        "wiz.err_busy",
        "Eski dosya hâlâ kullanımda. Yazıya dökme durunca ya da Muhatap yeniden açılınca tekrar dene.",
        "The old file is still in use. Try again once transcription has stopped or after reopening Muhatap.",
    ),
    (
        "wiz.err_network",
        "İnternete ulaşılamadı. Bağlantını denetleyip yeniden dene.",
        "Could not reach the internet. Check your connection and try again.",
    ),
    ("wiz.show_details", "Ayrıntıları göster", "Show details"),
    ("wiz.cancelled", "İptal edildi.", "Cancelled."),
    ("wiz.preparing", "Hazırlanıyor…", "Preparing…"),
    ("wiz.verifying", "Doğrulanıyor…", "Verifying…"),
    ("wiz.extracting", "Açılıyor…", "Extracting…"),
    ("wiz.adb.title", "Telefon araçları (adb)", "Phone tools (adb)"),
    ("wiz.engine.title", "Konuşma motoru", "Speech engine"),
    (
        "wiz.engine.desc",
        "Konuşmayı yazıya çeviren motor bilgisayarında çalışır; ses dışarı gönderilmez.",
        "The engine that turns speech into text runs on your computer; audio never leaves it.",
    ),
    ("wiz.gpu.searching", "Ekran kartı aranıyor…", "Looking for a graphics card…"),
    (
        "wiz.gpu.found",
        "NVIDIA ekran kartı bulundu; CUDA sürümü önerilir.",
        "NVIDIA GPU found; the CUDA build is recommended.",
    ),
    (
        "wiz.gpu.none",
        "NVIDIA ekran kartı bulunamadı; işlemci sürümü önerilir.",
        "No NVIDIA GPU found; the CPU build is recommended.",
    ),
    (
        "wiz.engine.cuda",
        "NVIDIA ekran kartı (CUDA), yaklaşık 740 MB, çok hızlı",
        "NVIDIA GPU (CUDA), about 740 MB, very fast",
    ),
    ("wiz.engine.cpu", "İşlemci (CPU), küçük indirme, daha yavaş", "Processor (CPU), small download, slower"),
    ("wiz.model.title", "Konuşma modeli", "Speech model"),
    (
        "wiz.model.desc",
        "Büyük model daha doğru yazar ama daha çok bellek ve süre ister. Ekran kartında large-v3-turbo, işlemcide small önerilir.",
        "Bigger models are more accurate but need more memory and time. large-v3-turbo is recommended on a GPU, small on a CPU.",
    ),
    ("wiz.finish.title", "Hazır", "Ready"),
    (
        "wiz.finish.desc",
        "Muhatap hazır. Windows'a girdiğinde aramaları kaçırmamak için kendiliğinden başlayabilir.",
        "Muhatap is ready. It can start when you sign in so you do not miss calls.",
    ),
    ("wiz.finish.autostart", "Windows'a girdiğimde Muhatap'ı başlat", "Start Muhatap when I sign in to Windows"),
    ("wiz.finish.button", "Kurulumu bitir", "Finish setup"),
    (
        "wiz.finish.autostart_failed",
        "Windows'a girişte başlatma ayarlanamadı. Kutuyu kaldırıp bitirebilir ya da sonra Ayarlar'dan yeniden deneyebilirsin.",
        "Start at sign-in could not be set. Untick it and finish, or try again later in Settings.",
    ),
    (
        "wiz.finish.later_downloads",
        "Kalan indirmeler Telefon sekmesinde sürer.",
        "Any remaining downloads continue on the Phone tab.",
    ),
    // ---- pairing
    ("pair.title", "Telefonu eşleştir", "Pair the phone"),
    (
        "pair.connected_hint",
        "Telefon bağlı. Yeni bir telefon eklemek istersen buradan eşleştirebilirsin.",
        "The phone is connected. Pair here if you want to add a different phone.",
    ),
    (
        "pair.step1",
        "Geliştirici seçeneklerini aç: Ayarlar → Telefon hakkında → Yazılım bilgileri → Yapım numarası'na 7 kez dokun. Menü adları markaya göre değişebilir.",
        "Enable Developer options: Settings → About phone → Software information → tap Build number 7 times. Menu names vary by brand.",
    ),
    (
        "pair.step2",
        "Geliştirici seçenekleri → Kablosuz hata ayıklama'yı aç. Android 12 veya üstü gerekir.",
        "Open Developer options → Wireless debugging. Android 12 or later is required.",
    ),
    // Android's own names of the two pairing items, as the phone shows them (AOSP Turkish).
    ("pair.step3", "\"Cihazı QR kodu ile eşle\" seçeneğine dokun.", "Tap \"Pair device with QR code\"."),
    (
        "pair.step4",
        "Eşleştirmeyi başlat'a bas, sonra ekranda beliren QR kodunu okut.",
        "Press Start pairing, then scan the QR code that appears.",
    ),
    (
        "pair.same_wifi",
        "Telefon ve bilgisayar aynı Wi-Fi ağında olmalı.",
        "The phone and computer must be on the same Wi-Fi.",
    ),
    ("pair.start", "Eşleştirmeyi başlat", "Start pairing"),
    ("pair.waiting", "Telefon bekleniyor", "Waiting for the phone"),
    ("pair.done", "Eşleşti. Telefona bağlanılıyor…", "Paired. Connecting to the phone…"),
    (
        "pair.failed",
        "Eşleşme tamamlanamadı. Telefon aynı Wi-Fi'dayken yeniden dene.",
        "Pairing did not finish. Keep the phone on the same Wi-Fi and try again.",
    ),
    (
        "pair.err_timeout",
        "Telefon kodu zamanında okutmadı. Kablosuz hata ayıklama ekranında \"Cihazı QR kodu ile eşle\" seçeneğine dokunup yeniden dene.",
        "The phone did not scan the code in time. On its Wireless debugging screen tap \"Pair device with QR code\" and try again.",
    ),
    (
        "pair.err_address",
        "Telefonun eşleştirme ekranındaki IP adresini ve bağlantı noktasını yaz (ör. 192.168.1.20:37000).",
        "Type the IP address and port shown on the phone's pairing screen (e.g. 192.168.1.20:37000).",
    ),
    (
        "pair.err_code",
        "Eşleştirme kodu, telefonun eşleştirme ekranındaki altı hanedir.",
        "The pairing code is the six digits on the phone's pairing screen.",
    ),
    (
        "pair.qr_later",
        "QR kodu \"Eşleştirmeyi başlat\"a basınca burada çıkar.",
        "The QR code appears here after you press \"Start pairing\".",
    ),
    ("pair.no_adb", "adb bulunamadı; önce kurulum adımını tamamla.", "adb not found; finish the setup step first."),
    ("pair.code_title", "QR olmuyorsa: kodla eşleştir", "No QR? Pair with a code"),
    (
        "pair.code_hint",
        "Telefonda \"Eşleme kodu ile cihaz eşle\" seçeneğine dokun; ekrandaki IP:port ve 6 haneli kodu yaz.",
        "On the phone tap \"Pair device with pairing code\" and type the IP:port and six-digit code shown there.",
    ),
    ("pair.pair", "Eşleştir", "Pair"),
    // ---- settings
    ("set.general", "Genel", "General"),
    ("set.language", "Arayüz dili", "Interface language"),
    ("set.data_dir", "Veri klasörü", "Data folder"),
    ("set.open_folder", "Klasörü aç", "Open folder"),
    ("set.open_logs", "Günlük klasörünü aç", "Open logs folder"),
    ("set.open_data", "Veri klasörünü aç", "Open data folder"),
    (
        "set.data_missing",
        "Bu klasörde contacts.csv yok; kaydedersen boş bir kişi listesi açılabilir.",
        "This folder has no contacts.csv; saving it may open an empty contact list.",
    ),
    ("set.advanced", "Gelişmiş", "Advanced"),
    (
        "set.data_dir_hint",
        "Kişi listesi, arama kaydı ve yazılı görüşmeler burada durur. Drive ya da OneDrive klasörü verirsen birkaç bilgisayar aynı listeyi kullanır.",
        "Contacts, call log and transcripts live here. A Drive or OneDrive folder lets several computers share one list.",
    ),
    ("set.data_dir_change", "Başka bir klasör", "Another folder"),
    ("set.country", "Ülke kodu", "Country code"),
    (
        "set.country_hint",
        "90 = Türkiye; 0532… gibi numaralar buna göre tamamlanır.",
        "90 = Türkiye; national numbers like 0532… are completed with it.",
    ),
    ("set.profile", "Profil", "Profile"),
    ("set.preset", "Hazır ayar", "Preset"),
    (
        "set.preset_hint",
        "Seçince aşağıdaki listeler o işin sözcükleriyle dolar; Kaydet'e basınca uygulanır. Listeler sonra değiştirilebilir.",
        "Fills the lists below with that line of work's words; applied when you press Save. You can edit the lists afterwards.",
    ),
    ("set.my_name", "Profil adı", "Profile name"),
    (
        "set.my_name_hint",
        "Bu düğme takımının adı; düğmeler aşağıdaki listelerden gelir.",
        "Name of this button set; the buttons come from the lists below.",
    ),
    ("set.interests", "İlgi alanları (her satıra bir tane)", "Interests (one per line)"),
    (
        "set.interests_hint",
        "Bilinmeyen numara kişilere eklenirken düğme olarak çıkar.",
        "Offered as buttons when an unknown number is added.",
    ),
    (
        "set.outcomes_reached",
        "Ulaşılan aramadan sonraki sonuçlar (her satıra bir tane)",
        "Outcomes after a reached call (one per line)",
    ),
    ("set.outcomes_hint", "\"Ulaşıldı\" kendiliğinden kaydedilir.", "\"Reached\" is recorded automatically."),
    (
        "set.outcomes_not_reached",
        "Ulaşılamayan aramadan sonraki sonuçlar (her satıra bir tane)",
        "Outcomes after a call that was not reached (one per line)",
    ),
    ("set.outcomes_nr_hint", "\"Ulaşılamadı\" kendiliğinden kaydedilir.", "\"Not reached\" is recorded automatically."),
    (
        "set.statuses",
        "Durumlar (iş sırasıyla, her satıra bir tane)",
        "Statuses (in the order of the work, one per line)",
    ),
    (
        "set.statuses_hint",
        "Liste ve kodlama ajanları yalnız bunları ve dosyada zaten olanları kabul eder. Boş bırakılırsa durum serbest yazılır.",
        "The list and coding agents accept only these and the ones already in the file. Leave empty to type any status.",
    ),
    (
        "set.plus_rooms",
        "Konuşmada \"3-1\" yazılırsa \"3+1\" olarak düzelt",
        "Rewrite \"3-1\" as \"3+1\" in transcripts",
    ),
    ("set.transcription", "Yazıya dökme", "Transcription"),
    ("set.tr_enabled", "Görüşmeleri yazıya dök", "Transcribe calls"),
    ("set.tr_live", "Görüşme sürerken kartta canlı göster", "Show live text on the card during the call"),
    (
        "set.tr_after",
        "Görüşme bitince kaydı baştan yaz (daha temiz)",
        "Re-transcribe the recording after the call (cleaner)",
    ),
    ("set.tr_contacts_only", "Yalnız kişilerimdeki numaraları yazıya dök", "Only transcribe numbers in my contacts"),
    (
        "set.tr_contacts_only_hint",
        "Kapalıyken kişisel diye işaretlediğin numaralar dışında her görüşme yazıya dökülür.",
        "When off, every call is transcribed except numbers you marked personal.",
    ),
    ("set.tr_language", "Konuşma dili", "Speech language"),
    ("set.tr_engine", "Motor", "Engine"),
    ("set.tr_model", "Model", "Model"),
    ("set.engine_installed", "Kurulu", "Installed"),
    ("set.engine_missing", "Konuşma motoru kurulu değil.", "The speech engine is not installed."),
    ("set.model_missing", "Bu model kurulu değil.", "This model is not installed."),
    (
        "set.tr_prompt",
        "İpucu metni (alana özgü sözcükler tanımayı iyileştirir)",
        "Prompt (domain words improve recognition)",
    ),
    ("set.summary", "Özet komutu", "Summary command"),
    (
        "set.summary_hint",
        "İsteğe bağlı. Görüşmenin dökümü bu komuta verilir, çıktısı özet olur. Döküm, komutun gönderdiği yere gider: \
         bulut hizmeti kullanan bir komut (ör. claude -p) onu bu bilgisayarın dışına yollar.",
        "Optional. The call's transcript is piped to this command and its output becomes the summary. The transcript \
         goes wherever the command sends it: a command that uses a cloud service (such as claude -p) sends it off this \
         computer.",
    ),
    ("set.summary_placeholder", "ör. yerel bir modeli çalıştıran komut", "e.g. a command that runs a local model"),
    ("set.autostart", "Windows'a girdiğimde Muhatap'ı başlat", "Start Muhatap when I sign in to Windows"),
    (
        "set.autostart_hint",
        "Açık kalırsa Windows açılınca gelen aramalar kaçmaz.",
        "Keeps calls from being missed after Windows starts.",
    ),
    (
        "set.autostart_failed",
        "Windows'a girişte başlatma ayarlanamadı. Ayrıntı günlükte.",
        "Start at sign-in could not be set. The details are in the log.",
    ),
    ("set.installed", "kurulu", "installed"),
    ("set.download", "İndir", "Download"),
    ("set.agents", "Ajanlar", "Agents"),
    (
        "set.agents_hint",
        "Claude Code ve Codex, Muhatap'ı komut satırından kullanabilir. Bunun için kısa bir yetenek dosyası (SKILL.md) gerekir; yalnız sen onaylayınca yazılır.",
        "Claude Code and Codex can drive Muhatap from the command line. They need a short skill file (SKILL.md); it is written only after you confirm.",
    ),
    ("set.agents_install", "Claude Code / Codex'e tanıt", "Teach Claude Code / Codex"),
    ("set.agents_update", "Yeteneği güncelle (Claude Code / Codex)", "Update the skill (Claude Code / Codex)"),
    ("set.agents_confirm_title", "Yetenek dosyası yazılsın mı?", "Write the skill file?"),
    (
        "set.agents_confirm_body",
        "Şu klasörlere SKILL.md yazılacak (varsa üzerine):",
        "SKILL.md will be written to these folders (replacing an existing copy):",
    ),
    ("set.agents_do_install", "Yaz", "Write"),
    ("set.agents_state_none", "kurulu değil", "not installed"),
    ("set.agents_state_ok", "kurulu", "installed"),
    ("set.agents_state_old", "eski", "outdated"),
    ("set.agents_done", "Yazıldı", "Written"),
    ("set.agents_no_home", "Kullanıcı klasörü bulunamadı.", "Could not find your user folder."),
    (
        "set.agents_failed",
        "Yetenek dosyası yazılamadı. Ayrıntı günlükte.",
        "The skill file could not be written. The details are in the log.",
    ),
    ("set.save", "Kaydet", "Save"),
    ("set.discard", "Değişiklikleri at", "Discard changes"),
    ("set.unsaved", "Kaydedilmemiş değişiklik var.", "There are unsaved changes."),
    ("set.saved", "Kaydedildi.", "Saved."),
    ("set.about", "Hakkında", "About"),
    ("set.version", "Sürüm", "Version"),
    ("set.opensource", "Açık kaynak — GPL-3.0-or-later", "Open source — GPL-3.0-or-later"),
    ("set.project", "Proje sayfası", "Project page"),
    ("set.report", "Sorun bildir", "Report a problem"),
    ("set.license", "Lisans", "Licence"),
    (
        "set.third_party",
        "egui, whisper.cpp ve Android platform-tools kendi yayıncılarından sağlanır.",
        "egui, whisper.cpp and Android platform-tools are provided by their publishers.",
    ),
    // ---- caller card
    ("card.incoming", "Gelen arama", "Incoming call"),
    ("card.outgoing", "Giden arama", "Outgoing call"),
    ("card.ringing", "çalıyor", "ringing"),
    ("card.talking", "Görüşme sürüyor", "Call in progress"),
    // An outgoing call before the call log tells whether anyone answered: neither "talking" nor "ringing".
    ("card.calling", "Arama sürüyor", "Call in progress"),
    ("card.ended", "bitti", "ended"),
    ("card.reached", "ulaşıldı", "reached"),
    ("card.not_reached", "ulaşılamadı", "not reached"),
    ("card.hidden_number", "Gizli numara", "Hidden number"),
    ("card.number_unknown", "Numara alınamadı", "Number not available"),
    ("card.call", "Görüşme", "Call"),
    ("card.pick_title", "Kişiyi seç", "Pick the contact"),
    ("card.pick_hint", "İsim ya da numara yaz", "Type a name or number"),
    ("card.pick_number", "Bu numarayı kullan:", "Use this number:"),
    ("card.pick_none", "Listede bulunamadı.", "Not in the list."),
    ("card.not_contact", "Kişilerinde kayıtlı değil.", "Not in your contacts."),
    ("card.not_contact_short", "kişilerde yok", "not a contact"),
    ("card.status", "Durum", "Status"),
    ("card.next_step", "Sonraki adım", "Next step"),
    ("card.recent", "Son aramalar", "Recent calls"),
    ("card.in_short", "gelen", "in"),
    ("card.out_short", "giden", "out"),
    ("card.live", "Canlı yazı", "Live transcript"),
    ("card.live_done", "görüşme bitti", "call ended"),
    ("card.me", "Ben", "Me"),
    ("card.them", "Karşı", "Them"),
    ("card.summary", "Özet", "Summary"),
    ("card.open_folder", "Klasörü aç", "Open folder"),
    // the recording's player on a finished card
    ("card.play", "Dinle", "Play"),
    ("card.pause", "Duraklat", "Pause"),
    ("card.play_failed", "Kayıt çalınamadı.", "The recording could not be played."),
    ("card.open_in_player", "Oynatıcıda aç", "Open in player"),
    // an older finished card folded to one line
    ("card.unfold", "Aç", "Open"),
    ("card.fold", "Küçült", "Fold"),
    ("card.fold_unsaved", "Kaydedilmemiş not var", "Unsaved note"),
    ("card.fold_saved", "Not kaydedildi", "Note saved"),
    ("card.fold_no_details", "Bilgiler girilmedi", "Details not entered"),
    ("card.add_title", "Yeni kişi", "New contact"),
    ("card.add", "Kişilere ekle", "Add to contacts"),
    ("card.name_optional", "Ad (isteğe bağlı)", "Name (optional)"),
    ("card.short_note", "Kısa not", "Short note"),
    ("card.personal", "Kişisel numara", "Personal number"),
    (
        "card.personal_hint",
        "Bu numaraya bir daha kart açılmaz ve görüşme yazıya dökülmez.",
        "No card opens for this number again and its calls are not transcribed.",
    ),
    (
        "card.personal_confirm",
        "Bu numara bir daha kart açmaz ve yazıya dökülmez. Emin misin?",
        "No card will open for this number again and its calls will not be transcribed. Are you sure?",
    ),
    ("card.personal_yes", "Evet, kişisel", "Yes, mark personal"),
    ("card.personal_pending", "Kişisel olarak işaretleniyor…", "Marking as personal…"),
    ("card.undo", "Geri al", "Undo"),
    ("card.outcome", "Sonuç", "Outcome"),
    (
        "card.outcome_hint_reached",
        "Ulaşıldı olarak kaydedilir. Başka bir sonuç da olduysa seç:",
        "Recorded as reached. Pick another outcome if there was one:",
    ),
    (
        "card.outcome_hint_not_reached",
        "Ulaşılamadı olarak kaydedilir. Başka bir sonuç da varsa seç:",
        "Recorded as not reached. Pick another outcome if there was one:",
    ),
    (
        "card.outcome_hint_unknown",
        "Ulaşılıp ulaşılmadığı görüşme bitince telefonun arama kaydından okunur. Bir sonuç olduysa seç:",
        "Whether the call reached them is read from the phone's call log when it ends. Pick an outcome if there was one:",
    ),
    ("card.note", "Not", "Note"),
    ("card.next_call", "Sonraki arama", "Next call"),
    ("card.tomorrow", "Yarın", "Tomorrow"),
    ("card.friday", "Cuma", "Friday"),
    ("card.week", "1 hafta", "1 week"),
    ("card.date_required", "Bu sonuç için sonraki tarih gerekli.", "This outcome needs a next date."),
    (
        "card.date_format",
        "Tarihi {dmy}, {slash}, {iso}, yarın ya da +3 gibi yaz.",
        "Type the date like {dmy}, {slash}, {iso}, tomorrow or +3.",
    ),
    (
        "card.no_date_column",
        "Kişi listesinde sonraki arama sütunu yok; tarih yalnız arama kaydına yazılır.",
        "The contact list has no next-call column; the date is only written to the call log.",
    ),
    ("card.save", "Kaydet", "Save"),
    (
        "card.save_failed",
        "Kaydedilemedi. Yazdığın duruyor; biraz sonra yeniden kaydet. Ayrıntı günlükte.",
        "Could not save. Your text is kept; save again in a moment. The details are in the log.",
    ),
    (
        "card.save_locked",
        "Kaydedilemedi: dosya başka bir programda (ör. Excel) açık. Kapatıp yeniden kaydet; yazdığın duruyor.",
        "Could not save: the file is open in another program (e.g. Excel). Close it and save again; your text is kept.",
    ),
    (
        "card.save_folder",
        "Kaydedilemedi: veri klasörüne yazılamıyor (salt okunur ya da izin yok). Yazdığın duruyor.",
        "Could not save: the data folder cannot be written to (read-only or no permission). Your text is kept.",
    ),
    (
        "card.save_char",
        "Kaydedilemedi: yazdığın bir karakter (ör. emoji) bu dosyada saklanamıyor. O karakteri silip yeniden kaydet.",
        "Could not save: a character you typed (such as an emoji) cannot be stored in this file. Remove it and save \
         again.",
    ),
    (
        "card.save_calls_header",
        "Kaydedilemedi: calls.csv dosyasının ilk satırında Muhatap'ın sütunlarından biri (ör. time, number) yok. \
         Dosyayı düzeltip yeniden kaydet; yazdığın duruyor.",
        "Could not save: the first line of calls.csv lacks one of Muhatap's columns (such as time, number). Fix the \
         file and save again; your text is kept.",
    ),
    ("card.save_hidden", "Numara gizli olduğu için kaydedilemedi.", "The number is hidden, so this cannot be saved."),
    ("card.date_bad", "Tarih okunamadı. Yeniden yazıp kaydet.", "The date could not be read. Type it again and save."),
    ("day.mon", "Pazartesi", "Monday"),
    ("day.tue", "Salı", "Tuesday"),
    ("day.wed", "Çarşamba", "Wednesday"),
    ("day.thu", "Perşembe", "Thursday"),
    ("day.fri", "Cuma", "Friday"),
    ("day.sat", "Cumartesi", "Saturday"),
    ("day.sun", "Pazar", "Sunday"),
    ("card.close", "Kapat", "Close"),
    ("card.discard_q", "Kaydedilmemiş not var.", "There is an unsaved note."),
    ("card.discard", "Yine de kapat", "Close anyway"),
    ("card.keep", "Vazgeç", "Keep open"),
    // ---- updates (settings section and the main window banner)
    ("upd.title", "Güncelleme", "Updates"),
    ("upd.installed", "Kurulu sürüm", "Installed version"),
    ("upd.unavailable", "Güncelleme denetimi henüz başlamadı.", "Update checks have not started yet."),
    (
        "upd.hint",
        "Yeni sürümler github.com/kemalbal/Muhatap adresindeki herkese açık sürümlerden gelir; hesap ya da token gerekmez. İndirilen dosya kurulmadan önce .sha256 ile doğrulanır.",
        "New versions come from the public releases at github.com/kemalbal/Muhatap; no account or token is needed. The download is checked against its .sha256 before anything is installed.",
    ),
    ("upd.auto", "Güncellemeleri kendiliğinden denetle", "Check for updates automatically"),
    ("upd.beta", "Beta sürümlerini de al", "Include beta versions"),
    ("upd.check_now", "Şimdi denetle", "Check now"),
    ("upd.checking", "Denetleniyor…", "Checking…"),
    ("upd.never", "Henüz denetlenmedi.", "Not checked yet."),
    ("upd.last_check", "Son denetim:", "Last check:"),
    ("upd.newer", "yeni sürüm var: {v}", "new version available: {v}"),
    ("upd.up_to_date", "güncel", "up to date"),
    ("upd.up_to_date_latest", "güncel (son sürüm {v})", "up to date (latest {v})"),
    (
        "upd.err_rate",
        "GitHub istek sınırı doldu; Muhatap saat {time} sonrasında yeniden deneyecek",
        "GitHub request limit reached; Muhatap will try again after {time}",
    ),
    ("upd.err_not_found", "Depo GitHub'da bulunamadı", "Repository not found on GitHub"),
    ("upd.err_network", "Bağlantı yok; GitHub'a ulaşılamadı", "No connection; GitHub could not be reached"),
    (
        "upd.err_http",
        "GitHub beklenmeyen bir yanıt verdi (HTTP {code})",
        "GitHub gave an unexpected answer (HTTP {code})",
    ),
    ("upd.err_answer", "GitHub'ın yanıtı okunamadı", "Could not read GitHub's answer"),
    (
        "upd.err_protected",
        "Muhatap korumalı bir klasörde (ör. Program Files) olduğu için kendini güncelleyemez. Klasörü %LOCALAPPDATA%\\Programs\\Muhatap altına taşıyın ya da iki exe dosyasını sürüm sayfasındaki zip'ten elle değiştirin.",
        "Muhatap is in a protected folder (such as Program Files) and cannot update itself. Move it to %LOCALAPPDATA%\\Programs\\Muhatap, or replace the two exe files by hand from the zip on the release page.",
    ),
    (
        "upd.err_install",
        "kurulum sırasında bir sorun çıktı; ayrıntı günlükte",
        "something went wrong during the install; the details are in the log",
    ),
    ("upd.banner", "Yeni sürüm var: {v}", "New version: {v}"),
    ("upd.banner_beta", "Yeni beta sürümü var: {v}", "New beta version: {v}"),
    ("upd.update", "Güncelle", "Update"),
    ("upd.notes", "Sürüm notları", "Release notes"),
    ("upd.later", "Sonra", "Later"),
    ("upd.ok", "Tamam", "OK"),
    ("upd.not_during_call", "Görüşme sürerken güncelleme yapılmaz.", "No updates while a call is open."),
    (
        "upd.what_happens",
        "Güncelle'ye basınca yeni sürüm indirilir, doğrulanır ve Muhatap yeniden açılır. Ayarlar, kişiler, motor ve modeller yerinde kalır.",
        "Update downloads and verifies the new version, then restarts Muhatap. Settings, contacts, engine and models stay as they are.",
    ),
    ("upd.downloading", "Yeni sürüm indiriliyor…", "Downloading the new version…"),
    ("upd.verifying", "Doğrulanıyor (SHA-256)…", "Verifying (SHA-256)…"),
    ("upd.installing", "Kuruluyor…", "Installing…"),
    (
        "upd.installed_wait",
        "{v} kuruldu; görüşme bitince Muhatap yeniden açılacak.",
        "{v} is installed; Muhatap restarts when the call is over.",
    ),
    ("upd.restarting", "{v} kuruldu; Muhatap yeniden açılıyor…", "{v} is installed; restarting Muhatap…"),
    ("upd.failed", "Güncelleme kurulamadı", "The update could not be installed"),
    (
        "upd.err_checksum",
        "İndirilen {v} dosyası .sha256 ile tutmadı; hiçbir şey kurulmadı",
        "The downloaded {v} does not match its .sha256; nothing was installed",
    ),
    (
        "upd.rolled_back",
        "{v} sürümüne güncelleme açılışta başarısız oldu; önceki sürüme geri dönüldü.",
        "The update to {v} failed and was rolled back.",
    ),
    ("upd.revert", "Önceki sürüme dön", "Return to previous version"),
    ("upd.revert_to", "Önceki sürüme dön ({v})", "Return to previous version ({v})"),
    (
        "upd.revert_hint",
        "Yeni sürüm ilk dakikasını sorunsuz geçirene kadar önceki sürüm saklanır.",
        "The previous version is kept until the new one has run for a minute without trouble.",
    ),
    (
        "upd.revert_confirm",
        "Muhatap kapanıp önceki sürümle yeniden açılacak. Devam edilsin mi?",
        "Muhatap will close and start again with the previous version. Continue?",
    ),
    ("upd.revert_yes", "Evet, geri dön", "Yes, go back"),
    (
        "upd.revert_failed",
        "Önceki sürüme dönülemedi; ayrıntı günlükte.",
        "Could not return to the previous version; the details are in the log.",
    ),
    (
        "upd.reverting",
        "Önceki sürüme dönülüyor; Muhatap yeniden açılıyor…",
        "Returning to the previous version; restarting Muhatap…",
    ),
    (
        "upd.reverting_wait",
        "Önceki sürüm yerine kondu; görüşme bitince Muhatap yeniden açılacak.",
        "The previous version is back in place; Muhatap restarts when the call is over.",
    ),
    // ---- speech models (`setup::catalog`), shown through `model_note`; the English text is the catalog's note
    (
        "model.large-v3-turbo",
        "En iyi doğruluk, hızı da iyi. NVIDIA ekran kartıyla önerilir.",
        "Best accuracy at a good speed; recommended with an NVIDIA GPU.",
    ),
    (
        "model.small",
        "İyi doğruluk. Yeni bir işlemcide canlı yazıya yetecek kadar hızlı.",
        "Good accuracy; fast enough for live use on a modern CPU.",
    ),
    (
        "model.base",
        "En küçük ve en hızlı; doğruluğu düşük. Yavaş bilgisayarlar için.",
        "Smallest and fastest; lower accuracy, fine for slow computers.",
    ),
    (
        "model.medium",
        "Doğruluğu yüksek ama işlemcide yavaş. Daha çok görüşme sonrası döküm için.",
        "High accuracy but slow on CPU; mainly useful for post-call transcription.",
    ),
    // Activity lines of the core (`{who}`: number and name, `{d}`: detail) and the startup failure boxes.
    ("act.personal_no_card", "Kişisel numara, kart açılmadı: {who}", "Personal number, no card: {who}"),
    ("act.call_waiting", "Bekleyen arama: {who}", "Call waiting: {who}"),
    ("act.incoming", "Gelen arama: {who}", "Incoming call: {who}"),
    ("act.outgoing", "Giden arama: {who}", "Outgoing call: {who}"),
    ("act.in_progress", "Görüşme sürüyor: {who}", "Call in progress: {who}"),
    ("act.number_picked", "Numara belli oldu: {who}", "Number known: {who}"),
    ("act.call_ended", "Arama bitti: {who}", "Call ended: {who}"),
    ("act.not_answered", "Cevaplanmadı: {who}", "Not answered: {who}"),
    ("act.duration", "Görüşme {d} sn sürdü: {who}", "Call lasted {d} s: {who}"),
    ("act.duration_unknown", "Görüşme süresi okunamadı: {who}", "Call duration unknown: {who}"),
    ("act.marked_personal", "Kişisel olarak işaretlendi: {who}", "Marked as personal: {who}"),
    ("act.watcher_running", "Telefon izleniyor", "Watching the phone"),
    (
        "act.data_error",
        "Bir veri dosyası açılamadı; ayrıntı günlükte",
        "A data file could not be opened; details are in the log",
    ),
    ("act.dialled", "Bilgisayardan arandı: {who}", "Dialled from the computer: {who}"),
    ("act.contact_added", "Kişi eklendi: {who}", "Contact added: {who}"),
    ("act.note_saved", "Not kaydedildi: {who} {d}", "Note saved: {who} {d}"),
    ("act.contact_updated", "Kişi güncellendi: {who}", "Contact updated: {who}"),
    ("act.list_note_added", "Not eklendi: {who}", "Note added: {who}"),
    ("act.call_logged", "Arama kaydedildi: {who} {d}", "Call logged: {who} {d}"),
    (
        "act.call_logged_no_contact",
        "Arama kaydedildi, kişi güncellenmedi: {who} {d}",
        "Call logged, contact not updated: {who} {d}",
    ),
    ("act.call_fixed", "Arama kaydı düzeltildi: {who} {d}", "Call record corrected: {who} {d}"),
    ("act.call_removed", "Arama kaydı silindi: {who} {d}", "Call record removed: {who} {d}"),
    ("act.list_contact_added", "Listeden kişi eklendi: {who}", "Contact added from the list: {who}"),
    ("act.whatsapp", "WhatsApp açıldı: {who}", "Opened WhatsApp: {who}"),
    (
        "act.date_not_set",
        "Sonraki arama tarihi kişiye yazılamadı: {who}",
        "The next-call date was not set on the contact: {who}",
    ),
    (
        "act.calls_waiting",
        "Arama calls.csv dosyasına henüz yazılamadı ({d}); yeniden denenecek",
        "A call could not be written to calls.csv yet ({d}); it is tried again",
    ),
    (
        "act.calls_written",
        "Bekleyen aramalar calls.csv dosyasına yazıldı: {d}",
        "Waiting calls written to calls.csv: {d}",
    ),
    (
        "act.call_set_aside",
        "Arama calls.csv dosyasına yazılamadı ({d}); calls.unsaved.csv dosyasında saklandı",
        "A call could not be written to calls.csv ({d}); it is kept in calls.unsaved.csv",
    ),
    (
        "act.settings_not_saved",
        "Ayarlar kaydedilemedi; ayrıntı günlükte",
        "Could not save the settings; details are in the log",
    ),
    (
        "act.settings_reloaded",
        "config.toml değişti; yeni ayarlar uygulandı",
        "config.toml changed; the new settings are in use",
    ),
    (
        "act.settings_unreadable",
        "config.toml değişti ama okunamıyor; önceki ayarlar kullanılıyor",
        "config.toml changed but cannot be read; the previous settings stay in use",
    ),
    ("act.engine_ready", "Konuşma motoru hazır: {d}", "Speech engine ready: {d}"),
    ("act.engine_failed", "Konuşma motoru başlamadı: {d}", "Speech engine failed: {d}"),
    ("act.transcript_saved", "Döküm kaydedildi: {d}", "Transcript saved: {d}"),
    ("act.calls_found", "Telefonda bulunan aramalar: {d}", "Calls found on the phone: {d}"),
    ("act.phone", "Telefon: {d}", "Phone: {d}"),
    ("act.phone_connected", "Telefon bağlandı: {d}", "Phone connected: {d}"),
    ("act.recorder_failed", "Kayıt başlatılamadı: {d}", "Recorder could not start: {d}"),
    ("act.recorder_check_failed", "Kayıt denetlenemedi: {d}", "Recorder check failed: {d}"),
    (
        "act.recorder_not_started",
        "Telefondaki kaydedici başlamadı (ayrıntı günlükte)",
        "The recorder did not start on the phone (details in the log)",
    ),
    (
        "act.tracker_not_started",
        "Telefondaki arama takipçisi başlamadı (ayrıntı günlükte)",
        "The call tracker did not start on the phone (details in the log)",
    ),
    (
        "act.helpers_updated",
        "Telefondaki yardımcılar bu sürümle değiştirildi",
        "The phone helpers were replaced with this version's",
    ),
    ("act.helpers_stopped", "Telefondaki yardımcılar durduruldu", "The phone helpers were stopped"),
    ("act.engine_restarting", "Konuşma motoru durdu; yeniden başlatılıyor", "The speech engine stopped; restarting it"),
    (
        "act.engine_keeps_stopping",
        "Konuşma motoru art arda durdu; Telefon sekmesindeki \"Yazıya dökmeyi yeniden başlat\" düğmesine bas",
        "The speech engine keeps stopping; press \"Restart transcription\" on the Phone tab",
    ),
    (
        "act.engine_cpu_fallback",
        "Konuşma motoru: ekran kartı çalışmadı, işlemci deneniyor",
        "Speech engine: the graphics card did not work, trying the processor",
    ),
    (
        "act.mono_recording",
        "Telefon iki tarafı tek kanalda kaydediyor; dökümde kimin konuştuğu ayrılamıyor",
        "The phone records both sides in one channel, so the transcript cannot tell the speakers apart",
    ),
    // ---- list import (src/ui/import.rs) and Settings > Kişi listesi
    ("imp.title", "Listeyi içe aktar", "Import a list"),
    ("imp.open_button", "Listeyi içe aktar…", "Import a list…"),
    (
        "imp.intro",
        "Excel'deki listeni CSV olarak kaydet (Farklı Kaydet › CSV UTF-8), sonra burada seç ya da dosyayı Muhatap \
         penceresine sürükle.",
        "Save your Excel list as CSV (Save As › CSV UTF-8), then choose it here or drag the file onto the Muhatap \
         window.",
    ),
    ("imp.pick", "Dosya seç…", "Choose file…"),
    ("imp.pick_other", "Başka dosya…", "Another file…"),
    ("imp.picking", "Dosya seçiliyor…", "Choosing a file…"),
    ("imp.filter", "CSV dosyaları", "CSV files"),
    ("imp.in_use", "Şu an kullanılan liste", "List in use"),
    ("imp.preview", "İlk 3 satır", "First 3 rows"),
    ("imp.columns", "Hangi sütun ne?", "Which column is what?"),
    (
        "imp.columns_hint",
        "Muhatap sütunları başlıklarından tahmin etti; yanlış olanı tıklayıp doğrusunu seç.",
        "Muhatap guessed the columns from their headers; click a wrong one and choose the right column.",
    ),
    ("imp.change", "Değiştirmek için tıkla", "Click to change"),
    ("imp.pick_for", "{field} için sütun seç:", "Choose the column for {field}:"),
    ("imp.f_phone", "Numara", "Number"),
    ("imp.f_name", "Ad", "Name"),
    ("imp.f_status", "Durum", "Status"),
    ("imp.f_date", "Sonraki arama", "Next call"),
    ("imp.f_notes", "Not", "Note"),
    ("imp.f_interest", "İlgi", "Interest"),
    ("imp.f_next_step", "Sonraki adım", "Next step"),
    ("imp.f_id", "Kayıt no", "Record no."),
    ("imp.none", "Seçilmedi", "Not chosen"),
    ("imp.none_chip", "Hiçbiri", "None"),
    ("imp.new_column", "Yeni sütun", "New column"),
    ("imp.added_later", "Muhatap ilk kayıtta ekler", "Muhatap adds it on the first save"),
    ("imp.col_status", "Durum", "Status"),
    ("imp.col_date", "Sonraki arama", "Next call"),
    ("imp.example", "örn.", "e.g."),
    ("imp.shown", "Satırda göster", "Show on the row"),
    (
        "imp.shown_hint",
        "Seçtiğin sütunlar kişi satırında adlarıyla görünür.",
        "The chosen columns appear on the contact's row with their names.",
    ),
    ("imp.need_one", "Numara ya da ad sütunundan en az birini seç.", "Choose at least the number or the name column."),
    ("imp.summary", "{n} kişi okundu", "{n} contacts read"),
    ("imp.summary_missing", "{n} kişi okundu, {m} satırda numara yok", "{n} contacts read, {m} rows have no number"),
    (
        "imp.summary_no_phone",
        "{n} kişi okundu; numara sütunu seçilmedi, kişiler numarasız listelenir",
        "{n} contacts read; no number column chosen, so they are listed without numbers",
    ),
    (
        "imp.in_place",
        "Dosya yerinde kullanılır, kopyalanmaz. Durum, sonraki arama, sonraki adım ve ilgi sütunları yoksa Muhatap \
         onları ilk kayıtta dosyanın sonuna ekler; diğer sütunlara dokunmaz.",
        "The file is used where it is, not copied. If it has no status, next call, next step or interest column, \
         Muhatap adds them at its end on the first save; it leaves the other columns alone.",
    ),
    ("imp.save", "Kaydet ve listeyi aç", "Save and open the list"),
    (
        "imp.read_failed",
        "Dosya okunamadı. Excel'de açıksa kapatıp yeniden dene.",
        "The file could not be read. If it is open in Excel, close it and try again.",
    ),
    (
        "imp.no_header",
        "Dosyanın ilk satırında sütun adları yok. İlk satıra başlıkları (Ad, Telefon…) yazıp yeniden kaydet.",
        "The file's first line has no column names. Put the headers (Name, Phone…) on the first line and save it \
         again.",
    ),
    (
        "imp.excel",
        "Bu bir Excel dosyası. Excel'de Farklı Kaydet › CSV UTF-8 ile kaydet ve o dosyayı seç.",
        "This is an Excel workbook. Save it from Excel with Save As › CSV UTF-8 and choose that file.",
    ),
    ("imp.drop", "Listeyi içe aktarmak için bırak", "Drop to import the list"),
    ("imp.set_title", "Kişi listesi", "Contact list"),
    ("imp.set_file", "Kullanılan dosya", "File in use"),
    ("imp.set_columns", "Sütunlar", "Columns"),
    // list import, round 2: Muhatap's own columns, the record no., unusable files, a list in the temp folder
    ("imp.col_next_step", "Sonraki adım", "Next step"),
    ("imp.col_interest", "İlgi", "Interest"),
    ("imp.writes_chip", "Muhatap bu sütuna yazar", "Muhatap writes into this column"),
    ("imp.writes", "Muhatap bu sütunlara yazar: {columns}", "Muhatap writes into these columns: {columns}"),
    (
        "imp.id_repeats",
        "«{column}» sütununda aynı değer birden çok satırda var. Kayıt no her kişide farklı olmalı, bu yüzden \
         seçilmedi.",
        "The column \u{201c}{column}\u{201d} has the same value in more than one row. A record no. must differ for \
         every contact, so it was not chosen.",
    ),
    (
        "imp.need_key",
        "Muhatap bir kişinin satırını numarasından ya da kayıt numarasından bulur. Adın yanında bu ikisinden birini \
         de seç.",
        "Muhatap finds a contact's row by its number or its record no. Choose one of these besides the name.",
    ),
    ("imp.reading", "Okunuyor…", "Reading…"),
    (
        "imp.too_big",
        "Dosya çok büyük (50 MB'tan fazla); bir kişi listesi bu kadar büyük olmaz. Doğru dosyayı seçtiğine bak.",
        "The file is too big (over 50 MB) for a contact list. Check that you chose the right file.",
    ),
    (
        "imp.utf16",
        "Unicode metin desteklenmiyor; dosyayı Excel'de CSV UTF-8 olarak kaydet (Farklı Kaydet › CSV UTF-8) ve o \
         dosyayı seç.",
        "Unicode text is not supported; save the file from Excel as CSV UTF-8 (Save As › CSV UTF-8) and choose that \
         file.",
    ),
    (
        "imp.not_list",
        "Bu dosya bir kişi listesi değil. Listeni Excel'de Farklı Kaydet › CSV UTF-8 ile kaydet ve o dosyayı seç ya \
         da pencereye bırak.",
        "This file is not a contact list. Save your list from Excel with Save As › CSV UTF-8 and choose that file or \
         drop it on the window.",
    ),
    (
        "imp.temp",
        "Bu dosya geçici bir klasörde (örneğin bir zip dosyasının içinden açılmış). Windows onu silebilir; Muhatap'ın \
         ona yazdıkları da gider. Veri klasörüne kopyala ve oradan kullan.",
        "This file is in a temporary folder (opened from inside a zip file, for example). Windows may delete it, \
         together with what Muhatap writes into it. Copy it to the data folder and use it from there.",
    ),
    ("imp.copy", "Veri klasörüne kopyala", "Copy to the data folder"),
    (
        "imp.copy_failed",
        "Dosya veri klasörüne kopyalanamadı; ayrıntı günlükte.",
        "The file could not be copied to the data folder; the details are in the log.",
    ),
    ("fatal.title", "Muhatap", "Muhatap"),
    (
        "fatal.startup",
        "Muhatap başlatılamadı.\n\nAyrıntılar günlük dosyasında:\n{path}",
        "Muhatap could not start.\n\nThe details are in the log file:\n{path}",
    ),
    (
        "fatal.config",
        "Ayarlar dosyası (config.toml) okunamadığı için Muhatap başlatılamadı. Dosyayı düzeltin ya da silin \
         (varsayılan ayarlarla yeniden oluşturulur).\n\n{file}\n\nAyrıntılar günlük dosyasında:\n{path}",
        "The settings file (config.toml) cannot be read, so Muhatap could not start. Fix or delete the file \
         (it is recreated with the default settings).\n\n{file}\n\nThe details are in the log file:\n{path}",
    ),
    (
        "fatal.panic",
        "Muhatap beklenmeyen bir hatayla karşılaştı ve kapanması gerekebilir.\n\nAyrıntılar günlük dosyasında:\n{path}",
        "Muhatap ran into an unexpected error and may have to close.\n\nThe details are in the log file:\n{path}",
    ),
];
fn table() -> &'static HashMap<&'static str, (&'static str, &'static str)> {
    static MAP: OnceLock<HashMap<&'static str, (&'static str, &'static str)>> = OnceLock::new();
    MAP.get_or_init(|| TABLE.iter().map(|(k, tr, en)| (*k, (*tr, *en))).collect())
}

/// Translates a key; unknown keys return the key itself (visible in development, never panics).
pub fn t(lang: UiLanguage, key: &str) -> &'static str {
    match table().get(key) {
        Some((tr, en)) => match lang {
            UiLanguage::Tr => tr,
            UiLanguage::En => en,
        },
        None => unknown(key),
    }
}

/// A speech model's one-line description in the interface language; the catalog's English note when the table has
/// no entry for the model.
pub fn model_note(lang: UiLanguage, m: &ModelInfo) -> &'static str {
    match table().get(format!("model.{}", m.id).as_str()) {
        Some((tr, en)) => match lang {
            UiLanguage::Tr => tr,
            UiLanguage::En => en,
        },
        None => m.note,
    }
}

/// Returns an unknown key as a `'static` string; each distinct key is leaked once.
fn unknown(key: &str) -> &'static str {
    static SEEN: OnceLock<Mutex<HashMap<String, &'static str>>> = OnceLock::new();
    let mut seen = SEEN.get_or_init(Default::default).lock().unwrap_or_else(|p| p.into_inner());
    seen.entry(key.to_string()).or_insert_with(|| Box::leak(key.to_string().into_boxed_str()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_are_unique_and_filled() {
        assert_eq!(table().len(), TABLE.len(), "duplicate key in TABLE");
        for (k, tr, en) in TABLE {
            assert!(!tr.is_empty() && !en.is_empty(), "{k} is empty");
        }
    }

    #[test]
    fn model_notes_follow_the_interface_language() {
        for m in crate::setup::catalog::models() {
            let tr = model_note(UiLanguage::Tr, &m);
            assert!(!tr.is_empty() && tr != m.note, "{} has no Turkish note", m.id);
            assert_eq!(model_note(UiLanguage::En, &m), m.note, "{}: the English note differs from the catalog", m.id);
        }
        // The wizard and the settings show the notes through model_note, never the catalog's English text directly.
        let direct = regex::Regex::new(r"\bm\.note\b").unwrap();
        for src in [include_str!("setup_wizard.rs"), include_str!("settings.rs")] {
            assert!(!direct.is_match(src), "a model note is shown without model_note()");
        }
    }

    /// A text that sends the user to a control names one that exists, where it is.
    #[test]
    fn texts_point_to_controls_that_exist() {
        for l in [UiLanguage::Tr, UiLanguage::En] {
            // The only button that restarts the speech engine is on the Phone tab.
            let stopping = t(l, "act.engine_keeps_stopping");
            assert!(
                stopping.contains(t(l, "phone.restart_engine")) && stopping.contains(t(l, "tab.phone")),
                "{stopping}"
            );
            assert!(!stopping.contains(t(l, "tab.settings")), "{stopping}");
            // Settings has no adb choice; the adb path is set in config.toml only.
            let conflict = crate::phone::error::PhoneError::AdbConflict { adb_path: "adb.exe".into() }.text(l);
            assert!(conflict.contains("config.toml") && !conflict.contains(t(l, "tab.settings")), "{conflict}");
        }
    }

    #[test]
    fn the_pairing_steps_ask_for_the_android_the_phone_helper_needs() {
        // API 31 is Android 12: when the helper's minimum changes, the step text has to change with it.
        assert_eq!(crate::phone::error::MIN_SDK, 31);
        for l in [UiLanguage::Tr, UiLanguage::En] {
            assert!(t(l, "pair.step2").contains("Android 12"), "{}", t(l, "pair.step2"));
        }
    }

    #[test]
    fn android_items_and_downloads_have_one_name() {
        for l in [UiLanguage::Tr, UiLanguage::En] {
            // The Android item to tap is quoted with Android's own label, the same in every text.
            let step = t(l, "pair.step3");
            let item = step.split('"').nth(1).expect("pair.step3 quotes the Android item");
            let not_scanned = crate::phone::discovery::PairError::NotScanned.text(l);
            for text in [t(l, "pair.err_timeout"), not_scanned.as_str()] {
                assert!(text.contains(&format!("\"{item}\"")), "{text}");
            }
        }
        // A button that starts a download says so; "kur" is for what is already downloaded.
        assert!(t(UiLanguage::Tr, "phone.install_cpu").ends_with("indir"));
        assert!(t(UiLanguage::En, "phone.install_cpu").starts_with("Download"));
    }

    #[test]
    fn the_summary_hint_says_where_the_transcript_goes() {
        assert!(t(UiLanguage::Tr, "set.summary_hint").contains("bilgisayarın dışına"));
        assert!(t(UiLanguage::En, "set.summary_hint").contains("off this computer"));
        // The empty field does not suggest a cloud command as if it were the normal choice.
        assert!(!include_str!("settings.rs").contains("\"claude -p\""));
    }

    #[test]
    fn unknown_key_is_returned_as_is() {
        assert_eq!(t(UiLanguage::Tr, "nope.nothing"), "nope.nothing");
    }

    #[test]
    fn every_key_used_in_the_sources_exists() {
        let sources = [
            include_str!("card.rs"),
            include_str!("list.rs"),
            include_str!("mod.rs"),
            include_str!("pairing.rs"),
            include_str!("player.rs"),
            include_str!("recordings.rs"),
            include_str!("settings.rs"),
            include_str!("setup_wizard.rs"),
            include_str!("updates.rs"),
        ];
        let re = regex::Regex::new(r#""((?:card|list|pair|rec|wiz|set|status|conn|engine|tab|lang|unit|common|upd|phone|phoneless|tray|day|dial)\.[a-z_.0-9]+)""#).unwrap();
        for src in sources {
            for cap in re.captures_iter(src) {
                assert!(table().contains_key(&cap[1]), "missing i18n key {}", &cap[1]);
            }
        }
    }
}
