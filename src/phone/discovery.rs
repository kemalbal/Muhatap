//! Finding, connecting and pairing the phone over wireless debugging.
//!
//! Pairing by QR code works like Android Studio: the PC invents a service name and password and shows
//! `WIFI:T:ADB;S:<name>;P:<password>;;` as a QR code. The phone (Developer options → Wireless debugging → Pair device
//! with QR code) scans it and advertises `<name>._adb-tls-pairing._tcp` over mDNS; the PC sees it in
//! `adb mdns services` and runs `adb pair <ip:port> <password>`. Afterwards the phone advertises
//! `adb-<serial number>-<random>._adb-tls-connect._tcp`, which `find_and_connect` uses.
//!
//! The phone is recognised by its serial number (`ro.serialno`), not by its address: the port changes every time
//! wireless debugging restarts, and an emulator or a second phone on USB must not be taken for it.

use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use rand::Rng;

use super::{Adb, PhoneError};

const MDNS_TIMEOUT: Duration = Duration::from_secs(15);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const PAIR_TIMEOUT: Duration = Duration::from_secs(30);
/// How often `find_and_connect` looks for the phone on the network, and how long it waits in between.
const DISCOVERY_ATTEMPTS: u32 = 4;
const DISCOVERY_PAUSE: Duration = Duration::from_secs(2);
const PAIRING_POLL: Duration = Duration::from_secs(1);

const ALPHANUMERIC: &[u8] = b"abcdefghijklmnopqrstuvwxyz0123456789";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServiceKind {
    Connect,
    Pairing,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MdnsService {
    pub name: String,
    pub kind: ServiceKind,
    /// `ip:port`
    pub addr: String,
}

/// Parses `adb mdns services` output.
///
/// Lines look like `<name> <type> <ip:port>`, separated by tabs or runs of spaces. The header line and any service of
/// another type are skipped.
pub fn parse_mdns(output: &str) -> Vec<MdnsService> {
    output
        .lines()
        .filter_map(|line| {
            let fields: Vec<&str> = line.split_whitespace().collect();
            let [name, service_type, addr] = fields[..] else {
                return None;
            };
            let kind = if service_type.contains("_adb-tls-connect") {
                ServiceKind::Connect
            } else if service_type.contains("_adb-tls-pairing") {
                ServiceKind::Pairing
            } else {
                return None;
            };
            Some(MdnsService { name: name.to_string(), kind, addr: addr.to_string() })
        })
        .collect()
}

pub fn mdns_services(adb: &Adb) -> Result<Vec<MdnsService>> {
    let output = adb.run(&["mdns", "services"], MDNS_TIMEOUT).context("Could not look for phones on the network")?;
    Ok(parse_mdns(&output))
}

/// Parses `adb devices` into (serial, state) pairs, e.g. `("192.168.1.110:40755", "device")`.
fn parse_devices(output: &str) -> Vec<(String, String)> {
    output
        .lines()
        .map(str::trim)
        // Skips the header and daemon notices such as "* daemon started successfully".
        .filter(|line| !line.is_empty() && !line.starts_with('*') && !line.starts_with("List of devices"))
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            Some((fields.next()?.to_string(), fields.next()?.to_string()))
        })
        .collect()
}

fn list_devices(adb: &Adb) -> Result<Vec<(String, String)>> {
    let output = adb.run(&["devices"], MDNS_TIMEOUT).context("Could not ask adb for connected phones")?;
    Ok(parse_devices(&output))
}

/// Serials of devices in state "device" (`adb devices`).
pub fn connected_devices(adb: &Adb) -> Result<Vec<String>> {
    Ok(list_devices(adb)?.into_iter().filter(|(_, state)| state == "device").map(|(serial, _)| serial).collect())
}

/// Devices Muhatap may use: connected ("device") and not an emulator (Android Studio's `emulator-5554`).
fn usable(devices: &[(String, String)]) -> Vec<String> {
    devices
        .iter()
        .filter(|(serial, state)| state == "device" && !serial.starts_with("emulator-"))
        .map(|(serial, _)| serial.clone())
        .collect()
}

/// What Muhatap remembers of its phone (`phone.last_device`): the address that worked last and the phone's own
/// serial number, written `"<address> <serial number>"` (an older setting holds only the address).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct KnownPhone {
    pub addr: String,
    /// `ro.serialno`; stays the same when the address changes.
    pub id: Option<String>,
}

impl KnownPhone {
    pub fn parse(s: &str) -> Option<Self> {
        let mut parts = s.split_whitespace();
        let addr = parts.next()?.to_string();
        Some(Self { addr, id: parts.next().map(str::to_string) })
    }

    /// The form stored in `phone.last_device`.
    pub fn to_setting(&self) -> String {
        match &self.id {
            Some(id) => format!("{} {id}", self.addr),
            None => self.addr.clone(),
        }
    }

    /// Whether an adb serial or an mDNS service name is this phone's without asking it: wireless debugging names
    /// the phone `adb-<serial number>-<random>`, and over USB the adb serial is the serial number itself.
    fn named_in(&self, name: &str) -> bool {
        self.id.as_deref().is_some_and(|id| name == id || name.starts_with(&format!("adb-{id}-")))
    }
}

/// The phone `find_and_connect` settled on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Found {
    /// The adb serial to use with `-s`.
    pub serial: String,
    /// The phone's serial number, when it could be read.
    pub id: Option<String>,
}

impl Found {
    /// What to remember for the next start.
    pub fn known(&self) -> KnownPhone {
        KnownPhone { addr: self.serial.clone(), id: self.id.clone() }
    }
}

/// The phone's own serial number (`getprop ro.serialno`).
fn serial_number(adb: &Adb, serial: &str) -> Option<String> {
    let out = adb.run(&["-s", serial, "shell", "getprop ro.serialno"], CONNECT_TIMEOUT).ok()?;
    let id = out.lines().map(str::trim).find(|l| !l.is_empty())?;
    (id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')).then(|| id.to_string())
}

fn found(adb: &Adb, serial: &str) -> Found {
    Found { serial: serial.to_string(), id: serial_number(adb, serial) }
}

/// Whether `adb connect` output says the connection is up ("connected to …" or "already connected to …").
fn connect_succeeded(output: &str) -> bool {
    output.to_ascii_lowercase().contains("connected to")
}

/// Runs `adb connect <addr>` and confirms the phone shows up as a usable device.
fn try_connect(adb: &Adb, addr: &str) -> bool {
    match adb.run(&["connect", addr], CONNECT_TIMEOUT) {
        Ok(output) if connect_succeeded(&output) => {
            connected_devices(adb).map(|devices| devices.iter().any(|d| d == addr)).unwrap_or(false)
        }
        _ => false,
    }
}

/// Finds and connects the phone. `last` is `phone.last_device` ([`KnownPhone`]).
///
/// With a known phone: its address if connected, else a connected device with its serial number (its address
/// changed, or it is on USB), else `adb connect` to its address, else its mDNS service. Only when the known phone
/// cannot be reached is another phone taken: the single connected one, or a paired one found over mDNS (the user
/// switched phones). Without a known phone: the first connected device, else the first paired mDNS service.
/// Emulators are never used.
pub fn find_and_connect(adb: &Adb, last: Option<&str>) -> Result<Found, PhoneError> {
    let known = last.and_then(KnownPhone::parse);
    let devices = list_devices(adb).map_err(|e| PhoneError::AdbFailed { detail: format!("{e:#}") })?;
    let connected = usable(&devices);
    if let Some(k) = &known {
        if connected.contains(&k.addr) {
            let f = found(adb, &k.addr);
            // A reused address may now belong to another device.
            if k.id.is_none() || f.id == k.id {
                return Ok(f);
            }
        }
        if k.id.is_some() {
            for serial in &connected {
                if k.named_in(serial) || serial_number(adb, serial) == k.id {
                    return Ok(Found { serial: serial.clone(), id: k.id.clone() });
                }
            }
        }
        if !connected.contains(&k.addr) && try_connect(adb, &k.addr) {
            let f = found(adb, &k.addr);
            if k.id.is_none() || f.id == k.id {
                return Ok(f);
            }
        }
        if k.id.is_some()
            && let Some(f) = connect_by_mdns(adb, |service| k.named_in(&service.name))
        {
            return Ok(f);
        }
        if let [only] = &connected[..] {
            log::warn!("the remembered phone ({}) is not reachable; using {only}", k.to_setting());
            return Ok(found(adb, only));
        }
    } else if let Some(first) = connected.first() {
        if connected.len() > 1 {
            log::warn!("several phones are connected ({}); using {first}", connected.join(", "));
        }
        return Ok(found(adb, first));
    }
    if let Some(f) = connect_by_mdns(adb, |_| true) {
        return Ok(f);
    }

    // The list from the start is stale after the connect attempts.
    let devices = list_devices(adb).unwrap_or(devices);
    if devices.iter().any(|(_, state)| state == "unauthorized") {
        return Err(PhoneError::Unauthorized);
    }
    Err(PhoneError::NotFound)
}

/// Connects to the first `_adb-tls-connect` mDNS service that `wanted` accepts; looks a few times, 2 s apart.
fn connect_by_mdns(adb: &Adb, wanted: impl Fn(&MdnsService) -> bool) -> Option<Found> {
    for attempt in 0..DISCOVERY_ATTEMPTS {
        if attempt > 0 {
            thread::sleep(DISCOVERY_PAUSE);
        }
        // A failing mDNS lookup is just "not found yet".
        let services = mdns_services(adb).unwrap_or_default();
        for service in services.iter().filter(|s| s.kind == ServiceKind::Connect && wanted(s)) {
            if try_connect(adb, &service.addr) {
                return Some(found(adb, &service.addr));
            }
        }
    }
    None
}

#[derive(Debug, Clone)]
pub struct PairingCode {
    pub service_name: String,
    pub password: String,
}

impl PairingCode {
    /// Random `muhatap-XXXXXX` name and 10-char password.
    pub fn generate() -> Self {
        let mut rng = rand::rng();
        let mut random_chars = |n: usize| -> String {
            (0..n).map(|_| ALPHANUMERIC[rng.random_range(0..ALPHANUMERIC.len())] as char).collect()
        };
        Self { service_name: format!("muhatap-{}", random_chars(6)), password: random_chars(10) }
    }

    pub fn qr_payload(&self) -> String {
        format!("WIFI:T:ADB;S:{};P:{};;", self.service_name, self.password)
    }
}

/// Turns the text printed by `adb pair` into a result with a message a user can act on.
fn check_pair_output(output: &str) -> Result<()> {
    if output.to_ascii_lowercase().contains("successfully paired") {
        return Ok(());
    }
    let detail = output.trim();
    Err(anyhow::Error::new(PairError::Failed { adb_text: detail.to_string() }))
}

/// Why pairing failed. The English text is what the pairing screen showed so far; [`PairError::text`] is the same
/// in the interface language.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PairError {
    Cancelled,
    /// The phone did not scan the QR code in time.
    NotScanned,
    /// `adb pair` refused; `adb_text` is what it said.
    Failed {
        adb_text: String,
    },
    MissingAddress,
    BadCode,
}

impl std::fmt::Display for PairError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.text(crate::config::UiLanguage::En))
    }
}

impl std::error::Error for PairError {}

impl PairError {
    pub fn text(&self, lang: crate::config::UiLanguage) -> String {
        let tr = lang == crate::config::UiLanguage::Tr;
        match self {
            Self::Cancelled if tr => "Eşleştirme iptal edildi.".into(),
            Self::Cancelled => "Pairing was cancelled.".into(),
            Self::NotScanned if tr => "Telefon kodu zamanında okutmadı. Telefonda Ayarlar > Geliştirici seçenekleri > \
                 Kablosuz hata ayıklama > \"Cihazı QR kodu ile eşle\" seçeneğini açıp buradaki kodu okutun."
                .into(),
            Self::NotScanned => "The phone did not scan the code in time. On the phone open Settings → Developer \
                 options → Wireless debugging → \"Pair device with QR code\" and scan the code shown here."
                .into(),
            Self::Failed { .. } if tr => {
                "Eşleştirme olmadı. Telefondaki eşleştirme ekranı hâlâ açık mı, bakıp tekrar deneyin.".into()
            }
            Self::Failed { adb_text } => format!(
                "Pairing did not work{}. Make sure the pairing screen is still open on the phone and try again.",
                if adb_text.is_empty() { String::new() } else { format!(" (adb said: {adb_text})") }
            ),
            Self::MissingAddress if tr => "Telefonun eşleştirme ekranındaki IP adresini ve bağlantı noktasını yazın, \
                 örneğin 192.168.1.110:37123."
                .into(),
            Self::MissingAddress => "Enter the IP address and port shown on the phone's pairing screen, for example \
                 192.168.1.110:37123."
                .into(),
            Self::BadCode if tr => "Eşleştirme kodu, telefonun eşleştirme ekranındaki altı rakamdır.".into(),
            Self::BadCode => "The pairing code is the six digits shown on the phone's pairing screen.".into(),
        }
    }
}

fn pair(adb: &Adb, addr: &str, password: &str) -> Result<()> {
    let output = adb.run(&["pair", addr, password], PAIR_TIMEOUT).context("Could not pair with the phone")?;
    check_pair_output(&output)
}

/// Waits until the phone advertises the pairing service, then pairs. Polls every second until `timeout` or `cancel`.
pub fn wait_and_pair(adb: &Adb, code: &PairingCode, timeout: Duration, cancel: &AtomicBool) -> Result<()> {
    let deadline = Instant::now() + timeout;
    loop {
        if cancel.load(Ordering::Relaxed) {
            return Err(PairError::Cancelled.into());
        }
        // A failed lookup is retried on the next poll; only the deadline ends the wait.
        let services = mdns_services(adb).unwrap_or_default();
        let found = services.iter().find(|s| s.kind == ServiceKind::Pairing && s.name == code.service_name);
        if let Some(service) = found {
            return pair(adb, &service.addr, &code.password);
        }
        if Instant::now() >= deadline {
            return Err(PairError::NotScanned.into());
        }
        thread::sleep(PAIRING_POLL);
    }
}

/// Pairing with the six-digit code shown on the phone ("Pair device with pairing code").
pub fn pair_with_code(adb: &Adb, addr: &str, code: &str) -> Result<()> {
    let addr = addr.trim();
    let code = code.trim();
    if addr.is_empty() {
        return Err(PairError::MissingAddress.into());
    }
    if code.len() != 6 || !code.bytes().all(|b| b.is_ascii_digit()) {
        return Err(PairError::BadCode.into());
    }
    pair(adb, addr, code)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_mdns_with_tabs_and_spaces() {
        let output = "List of discovered mdns services\r\n\
                      adb-R5CX12345-AbCdEf\t_adb-tls-connect._tcp\t192.168.1.110:40755\r\n\
                      muhatap-abc123   _adb-tls-pairing._tcp   192.168.1.110:37123\n\
                      printer\t_ipp._tcp\t192.168.1.50:631\n\
                      \n";
        assert_eq!(
            parse_mdns(output),
            vec![
                MdnsService {
                    name: "adb-R5CX12345-AbCdEf".into(),
                    kind: ServiceKind::Connect,
                    addr: "192.168.1.110:40755".into()
                },
                MdnsService {
                    name: "muhatap-abc123".into(),
                    kind: ServiceKind::Pairing,
                    addr: "192.168.1.110:37123".into()
                },
            ]
        );
        assert!(parse_mdns("List of discovered mdns services\n").is_empty());
        assert!(parse_mdns("").is_empty());
    }

    #[test]
    fn parses_devices() {
        let output = "* daemon not running; starting now at tcp:5037\n* daemon started successfully\n\
                      List of devices attached\n\
                      192.168.1.110:40755\tdevice\n\
                      R5CX12345\tunauthorized\n\
                      emulator-5554\toffline\n\n";
        let devices = parse_devices(output);
        assert_eq!(
            devices,
            vec![
                ("192.168.1.110:40755".to_string(), "device".to_string()),
                ("R5CX12345".to_string(), "unauthorized".to_string()),
                ("emulator-5554".to_string(), "offline".to_string()),
            ]
        );
        assert!(parse_devices("List of devices attached\n\n").is_empty());
    }

    #[test]
    fn emulators_are_never_used() {
        let devices = parse_devices(
            "List of devices attached\nemulator-5554\tdevice\n192.168.1.110:40755\tdevice\nR5CX00000\tunauthorized\n",
        );
        assert_eq!(usable(&devices), ["192.168.1.110:40755"]);
    }

    #[test]
    fn the_known_phone_is_recognised_by_its_serial_number() {
        let k = KnownPhone::parse("192.168.1.110:40755 R5CX00000").unwrap();
        assert_eq!(k, KnownPhone { addr: "192.168.1.110:40755".into(), id: Some("R5CX00000".into()) });
        assert_eq!(k.to_setting(), "192.168.1.110:40755 R5CX00000");
        // Over USB, and auto-connected over Wi-Fi with a new port.
        assert!(k.named_in("R5CX00000"));
        assert!(k.named_in("adb-R5CX00000-AbCdEf._adb-tls-connect._tcp"));
        assert!(k.named_in("adb-R5CX00000-AbCdEf"));
        assert!(!k.named_in("adb-R5CX00001-AbCdEf"));
        assert!(!k.named_in("192.168.1.111:40755"));
        // An older setting holds only the address.
        let old = KnownPhone::parse("10.0.0.2:5555").unwrap();
        assert_eq!(old.id, None);
        assert_eq!(old.to_setting(), "10.0.0.2:5555");
        assert!(KnownPhone::parse("  ").is_none());
    }

    #[test]
    fn recognises_connect_results() {
        assert!(connect_succeeded("connected to 192.168.1.110:40755"));
        assert!(connect_succeeded("already connected to 192.168.1.110:40755\n"));
        assert!(!connect_succeeded("failed to connect to '192.168.1.110:40755': Connection refused"));
        assert!(!connect_succeeded("cannot connect to 192.168.1.110:40755: No connection could be made"));
    }

    #[test]
    fn recognises_pair_results() {
        assert!(check_pair_output("Successfully paired to 192.168.1.110:37123 [guid=adb-R5CX12345-AbCdEf]").is_ok());
        let err = check_pair_output("Failed: Wrong password or connection was dropped").unwrap_err();
        let message = err.to_string();
        assert!(message.contains("Wrong password"), "{message}");
        let typed = err.downcast_ref::<PairError>().unwrap();
        assert!(!typed.text(crate::config::UiLanguage::Tr).contains("Wrong password"));
        assert!(check_pair_output("").is_err());
    }

    #[test]
    fn generated_code_has_the_documented_shape() {
        let code = PairingCode::generate();
        let suffix = code.service_name.strip_prefix("muhatap-").expect("prefix");
        assert_eq!(suffix.len(), 6);
        assert_eq!(code.password.len(), 10);
        assert!(code.password.bytes().all(|b| b.is_ascii_alphanumeric()));
        assert_eq!(code.qr_payload(), format!("WIFI:T:ADB;S:{};P:{};;", code.service_name, code.password));
        assert_ne!(PairingCode::generate().password, code.password);
    }

    #[test]
    fn pairing_code_input_is_validated_before_adb_runs() {
        let adb = Adb::new("definitely-not-adb".into());
        assert!(pair_with_code(&adb, "", "123456").unwrap_err().to_string().contains("address"));
        assert!(pair_with_code(&adb, "1.2.3.4:5", "12345").unwrap_err().to_string().contains("six digits"));
        assert!(pair_with_code(&adb, "1.2.3.4:5", "12a456").is_err());
    }
}
