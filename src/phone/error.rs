//! Why the phone is not connected, as a type: the status line shows [`PhoneError::text`] in the interface
//! language, and the English [`Display`](std::fmt::Display) text (with the technical detail) goes to the log.

use crate::config::UiLanguage;

/// The oldest Android the phone helper runs on: Android 12 (API level 31). The dex is built with `--min-api 31` and
/// uses `AttributionSource` and `AudioRecord.Builder.setContext`, which older versions do not have.
pub const MIN_SDK: u32 = 31;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PhoneError {
    /// No usable phone: not on this Wi-Fi, wireless debugging off, or not paired with this computer.
    NotFound,
    /// The phone waits for the user to allow debugging from this computer.
    Unauthorized,
    /// Another program runs a different adb version, and the two keep stopping each other's adb server.
    AdbConflict { adb_path: String },
    /// adb itself could not be run.
    AdbFailed { detail: String },
    /// The phone runs an Android older than [`MIN_SDK`].
    AndroidTooOld { release: String, sdk: u32 },
    /// The helper could not be copied to the phone or started there.
    HelperFailed { detail: String },
    /// The call watcher started but did not say READY in time; `detail` holds its last lines.
    WatcherNotReady { detail: String },
    /// The connection dropped; `detail` is adb's last word, if any.
    Disconnected { detail: String },
}

impl std::fmt::Display for PhoneError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let detail = |d: &str| if d.is_empty() { String::new() } else { format!(": {d}") };
        match self {
            Self::NotFound => write!(f, "phone not found on this network"),
            Self::Unauthorized => write!(f, "the phone has not allowed debugging from this computer"),
            Self::AdbConflict { adb_path } => {
                write!(f, "another program uses a different adb version (Muhatap's adb: {adb_path})")
            }
            Self::AdbFailed { detail: d } => write!(f, "adb failed{}", detail(d)),
            Self::AndroidTooOld { release, sdk } => {
                write!(f, "the phone runs Android {release} (API {sdk}); Muhatap needs Android 12 (API {MIN_SDK})")
            }
            Self::HelperFailed { detail: d } => write!(f, "the phone helper did not start{}", detail(d)),
            Self::WatcherNotReady { detail: d } => {
                write!(f, "the call watcher on the phone did not become ready{}", detail(d))
            }
            Self::Disconnected { detail: d } => write!(f, "the connection to the phone was closed{}", detail(d)),
        }
    }
}

impl std::error::Error for PhoneError {}

impl PhoneError {
    /// The reason in the interface language, written for the user: what happened and what to do. Technical detail
    /// stays in the log.
    pub fn text(&self, lang: UiLanguage) -> String {
        let tr = lang == UiLanguage::Tr;
        match self {
            Self::NotFound if tr => "Telefon bu ağda bulunamadı. Telefon ile bilgisayar aynı Wi-Fi'de mi, \
                 \"Kablosuz hata ayıklama\" açık mı (Ayarlar > Geliştirici seçenekleri), telefon bu bilgisayarla \
                 eşleştirildi mi?"
                .into(),
            Self::NotFound => "Phone not found on this Wi-Fi. Check that the phone and this computer are on the same \
                 Wi-Fi network, that \"Wireless debugging\" is on (Settings > Developer options), and that the phone \
                 has been paired with this computer."
                .into(),
            Self::Unauthorized if tr => "Telefon izin bekliyor. Kilidi açıp \"Hata ayıklamaya izin verilsin mi?\" \
                 sorusuna \"İzin ver\" deyin."
                .into(),
            Self::Unauthorized => "The phone is asking for permission. Unlock it and tap \"Allow\" on the \"Allow \
                 debugging?\" message."
                .into(),
            // The adb Muhatap uses is set only in config.toml ([phone] adb_path); Settings has no control for it.
            Self::AdbConflict { adb_path } if tr => format!(
                "Başka bir program (Android Studio, scrcpy gibi) farklı sürüm bir adb kullanıyor ve bağlantıyı \
                 kesiyor. O programı kapat ya da ikisine aynı adb'yi kullandır: config.toml dosyasının [phone] \
                 bölümünde adb_path'e o programın adb'sini yaz (Muhatap'ın adb'si: {adb_path})."
            ),
            Self::AdbConflict { adb_path } => format!(
                "Another program (such as Android Studio or scrcpy) uses a different adb version and keeps dropping \
                 the connection. Close it, or make both use the same adb: set adb_path in the [phone] section of \
                 config.toml to that program's adb (Muhatap's adb: {adb_path})."
            ),
            Self::AdbFailed { .. } if tr => "Telefon araçları (adb) çalışmadı; ayrıntı günlükte.".into(),
            Self::AdbFailed { .. } => "The phone tools (adb) did not work; details are in the log.".into(),
            Self::AndroidTooOld { release, sdk } if tr => format!(
                "Muhatap, Android 12 (API {MIN_SDK}) ya da daha yeni bir telefon ister; bu telefon Android {release} \
                 (API {sdk})."
            ),
            Self::AndroidTooOld { release, sdk } => format!(
                "Muhatap needs a phone with Android 12 (API {MIN_SDK}) or newer; this phone has Android {release} \
                 (API {sdk})."
            ),
            Self::HelperFailed { .. } if tr => {
                "Muhatap'ın telefondaki yardımcısı başlamadı. Telefonu yeniden başlatıp tekrar deneyin; ayrıntı \
                 günlükte."
                    .into()
            }
            Self::HelperFailed { .. } => {
                "Muhatap's helper did not start on the phone. Restart the phone and try again; details are in the log."
                    .into()
            }
            Self::WatcherNotReady { .. } if tr => "Telefondaki arama izleyici hazır olmadı. Telefonu yeniden \
                 başlatıp tekrar deneyin; ayrıntı günlükte."
                .into(),
            Self::WatcherNotReady { .. } => "The call watcher on the phone did not become ready. Restart the phone \
                 and try again; details are in the log."
                .into(),
            Self::Disconnected { .. } if tr => "Telefonla bağlantı koptu.".into(),
            Self::Disconnected { .. } => "The connection to the phone was closed.".into(),
        }
    }

    /// The phone error in `e`'s chain, or `fallback` built from the whole chain when there is none.
    pub fn from_chain(e: &anyhow::Error, fallback: impl FnOnce(String) -> PhoneError) -> PhoneError {
        e.chain().find_map(|c| c.downcast_ref::<PhoneError>()).cloned().unwrap_or_else(|| fallback(format!("{e:#}")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn turkish_texts_are_turkish_and_english_texts_english() {
        let all = [
            PhoneError::NotFound,
            PhoneError::Unauthorized,
            PhoneError::AdbConflict { adb_path: r"C:\araclar\adb.exe".into() },
            PhoneError::AdbFailed { detail: "Could not start adb".into() },
            PhoneError::AndroidTooOld { release: "11".into(), sdk: 30 },
            PhoneError::HelperFailed { detail: "java.lang.RuntimeException".into() },
            PhoneError::WatcherNotReady { detail: "INFO could not set up".into() },
            PhoneError::Disconnected { detail: "protocol fault".into() },
        ];
        for e in &all {
            let tr = e.text(UiLanguage::Tr);
            let en = e.text(UiLanguage::En);
            assert_ne!(tr, en, "{e:?}");
            // The technical detail is for the log, not for the status line.
            for technical in ["java.lang", "INFO ", "protocol fault", "Could not start adb"] {
                assert!(!tr.contains(technical) && !en.contains(technical), "{e:?}");
            }
        }
        assert!(PhoneError::AndroidTooOld { release: "11".into(), sdk: 30 }.text(UiLanguage::Tr).contains("API 31"));
        assert!(PhoneError::Disconnected { detail: "protocol fault".into() }.to_string().contains("protocol fault"));
    }

    #[test]
    fn finds_the_phone_error_in_a_chain() {
        let e = anyhow::Error::new(PhoneError::Unauthorized).context("looking for the phone");
        assert_eq!(PhoneError::from_chain(&e, |d| PhoneError::AdbFailed { detail: d }), PhoneError::Unauthorized);
        let other = anyhow::anyhow!("boom").context("installing");
        assert_eq!(
            PhoneError::from_chain(&other, |d| PhoneError::HelperFailed { detail: d }),
            PhoneError::HelperFailed { detail: "installing: boom".into() }
        );
    }
}
