//! The local control socket: how the CLI talks to the running app, and the single-instance guard.
//!
//! - At start the app binds `127.0.0.1:0` and writes `{port, token, pid, version}` atomically to
//!   `Paths::control_file` (the local app folder or `MUHATAP_HOME`, never the data folder). The token is random and
//!   new on every start.
//! - One request is one JSON line `{"token": "...", "request": {...}}`; the answer is one JSON line
//!   ([`Response`]). A wrong token is refused.
//! - One app per control file: on Windows a named mutex (derived from the control file's path, so a test instance
//!   under `MUHATAP_HOME` can run beside the installed one) decides at once, without waiting on a socket. A second
//!   start asks the running one to show its window ([`request_show`]) and exits. Without the mutex (other systems)
//!   a ping with a short timeout decides; no answer means "take over".
//! - `control.json` holds the token, so it is written readable by the current user only (Windows ACL).
//! - Each connection is served on its own thread, at most [`MAX_CONNECTIONS`] at a time.
//!
//! Only loopback is ever bound.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::Duration;

use crossbeam_channel::Sender;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::config::Config;
use crate::core::{AppState, CallPhase, Command, Connection, DialError, EngineState};
use crate::leads::{CardInfo, Leads, Request, Response, StatusInfo, exit};
use crate::paths::Paths;

/// Longest request line accepted.
const MAX_LINE: u64 = 1 << 20;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(2);
/// Dialling goes through adb and can take a while.
const REPLY_TIMEOUT: Duration = Duration::from_secs(60);
const READ_TIMEOUT: Duration = Duration::from_secs(10);
/// A ping or a show request is answered at once by a healthy app; a hung one must not stall a second start.
const QUICK_TIMEOUT: Duration = Duration::from_secs(2);
/// Connections served at the same time; more are closed at once (a local program flooding the port must not start
/// threads without bound).
pub const MAX_CONNECTIONS: usize = 16;

/// Contents of `control.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ControlFile {
    pub port: u16,
    pub token: String,
    pub pid: u32,
    pub version: String,
}

#[derive(Debug, Serialize, Deserialize)]
struct Envelope {
    token: String,
    request: Request,
}

/// "Show your window": sent by a second app start. Not a [`Request`], because it is about the app's window, not
/// its data, and the CLI has no verb for it.
#[derive(Debug, Serialize, Deserialize)]
struct ShowEnvelope {
    token: String,
    show: bool,
}

#[derive(Debug)]
pub enum ClientError {
    /// No control file, or nothing answers on its port.
    NotRunning,
    Io(String),
}

/// Answers requests that need the running app.
pub type Handler = Arc<dyn Fn(Request) -> Response + Send + Sync>;

/// Brings the app's window to the front (a second start asked for it).
pub type ShowHook = Arc<dyn Fn() + Send + Sync>;

/// What the connection threads call into; filled in once the app is up.
#[derive(Default)]
struct Hooks {
    handler: Mutex<Option<Handler>>,
    show: Mutex<Option<ShowHook>>,
}

pub fn read_file(path: &Path) -> Option<ControlFile> {
    let text = std::fs::read_to_string(path).ok()?;
    serde_json::from_str(text.trim_start_matches('\u{feff}')).ok()
}

/// Writes `control.json` through a temp file that is made readable by the current user only before the token goes
/// in: anyone who reads the token can drive the app (dial, read the contacts).
fn write_file(path: &Path, info: &ControlFile) -> Result<()> {
    if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
        std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    }
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    let tmp = PathBuf::from(tmp);
    let written = std::fs::File::create(&tmp).and_then(|mut f| {
        if let Err(e) = owner_only(&tmp) {
            // A volume without ACLs (FAT, some network shares): the folder's own permissions remain.
            log::warn!("restricting {} to the current user: {e}", tmp.display());
        }
        f.write_all(serde_json::to_string(info)?.as_bytes())?;
        f.sync_all()
    });
    if let Err(e) = written {
        let _ = std::fs::remove_file(&tmp);
        return Err(e).with_context(|| format!("writing {}", tmp.display()));
    }
    crate::store::replace_file(&tmp, path)
}

/// Replaces the file's permissions with one entry: full access for the current user, nothing inherited.
#[cfg(windows)]
fn owner_only(path: &Path) -> std::io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
    use windows_sys::Win32::Security::{
        ACL, ACL_REVISION, AddAccessAllowedAce, DACL_SECURITY_INFORMATION, GetLengthSid, GetTokenInformation,
        InitializeAcl, InitializeSecurityDescriptor, PROTECTED_DACL_SECURITY_INFORMATION, SE_DACL_PROTECTED,
        SECURITY_DESCRIPTOR, SetFileSecurityW, SetSecurityDescriptorControl, SetSecurityDescriptorDacl, TOKEN_QUERY,
        TOKEN_USER, TokenUser,
    };
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
    /// `FILE_ALL_ACCESS` (kept here so no extra windows-sys feature is needed).
    const FILE_ALL_ACCESS: u32 = 0x001F_01FF;
    const SECURITY_DESCRIPTOR_REVISION: u32 = 1;
    let fail = || Err(std::io::Error::last_os_error());
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    // SAFETY: every buffer outlives the calls that use it, is aligned for the structure it holds (u64 arrays) and
    // is large enough (the token's size is asked first; a SID is at most 68 bytes, the ACL buffer holds 512).
    unsafe {
        let mut token: HANDLE = std::ptr::null_mut();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &raw mut token) == 0 {
            return fail();
        }
        let mut len = 0u32;
        GetTokenInformation(token, TokenUser, std::ptr::null_mut(), 0, &raw mut len);
        let mut user = vec![0u64; (len as usize).div_ceil(8).max(1)];
        let got = GetTokenInformation(token, TokenUser, user.as_mut_ptr().cast(), len, &raw mut len);
        CloseHandle(token);
        if got == 0 {
            return fail();
        }
        let sid = (*user.as_ptr().cast::<TOKEN_USER>()).User.Sid;
        let mut acl_buf = [0u64; 64];
        let acl = acl_buf.as_mut_ptr().cast::<ACL>();
        let acl_len = u32::try_from(std::mem::size_of_val(&acl_buf)).unwrap_or(512);
        if GetLengthSid(sid) > 128
            || InitializeAcl(acl, acl_len, ACL_REVISION) == 0
            || AddAccessAllowedAce(acl, ACL_REVISION, FILE_ALL_ACCESS, sid) == 0
        {
            return fail();
        }
        let mut sd: SECURITY_DESCRIPTOR = std::mem::zeroed();
        let psd = (&raw mut sd).cast();
        if InitializeSecurityDescriptor(psd, SECURITY_DESCRIPTOR_REVISION) == 0
            || SetSecurityDescriptorDacl(psd, 1, acl, 0) == 0
            // Protected: the folder's permissions are not inherited, now or when they are reapplied later.
            || SetSecurityDescriptorControl(psd, SE_DACL_PROTECTED, SE_DACL_PROTECTED) == 0
            || SetFileSecurityW(wide.as_ptr(), DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION, psd)
                == 0
        {
            return fail();
        }
    }
    Ok(())
}

#[cfg(unix)]
fn owner_only(path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
}

#[cfg(not(any(windows, unix)))]
fn owner_only(_path: &Path) -> std::io::Result<()> {
    Ok(())
}

/// Sends one request to the app named by `control_file` and returns its answer.
pub fn send(control_file: &Path, req: &Request) -> Result<Response, ClientError> {
    let info = read_file(control_file).ok_or(ClientError::NotRunning)?;
    send_with(&info, req)
}

/// [`send`] with an explicit token and port (tests use it to try a wrong token).
pub fn send_with(info: &ControlFile, req: &Request) -> Result<Response, ClientError> {
    let timeout = if *req == Request::Ping { QUICK_TIMEOUT } else { REPLY_TIMEOUT };
    let line = serde_json::to_string(&Envelope { token: info.token.clone(), request: req.clone() })
        .map_err(|e| ClientError::Io(e.to_string()))?;
    exchange(info, &line, timeout)
}

/// Asks the app named by `control_file` to bring its window to the front; returns whether it said yes. Called by a
/// second start, which first allows the running app to take the foreground (Windows only lets the foreground
/// process hand it on).
pub fn request_show(control_file: &Path) -> bool {
    let Some(info) = read_file(control_file) else { return false };
    #[cfg(windows)]
    // SAFETY: a plain Win32 call with a process id.
    unsafe {
        windows_sys::Win32::UI::WindowsAndMessaging::AllowSetForegroundWindow(info.pid);
    }
    let Ok(line) = serde_json::to_string(&ShowEnvelope { token: info.token.clone(), show: true }) else { return false };
    matches!(exchange(&info, &line, QUICK_TIMEOUT), Ok(r) if r.ok)
}

/// Writes one request line and reads one answer line.
fn exchange(info: &ControlFile, line: &str, timeout: Duration) -> Result<Response, ClientError> {
    let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, info.port));
    let connect = timeout.min(CONNECT_TIMEOUT);
    let stream = TcpStream::connect_timeout(&addr, connect).map_err(|_| ClientError::NotRunning)?;
    let io = |e: std::io::Error| ClientError::Io(e.to_string());
    stream.set_read_timeout(Some(timeout)).map_err(io)?;
    stream.set_write_timeout(Some(connect)).map_err(io)?;
    let mut writer = &stream;
    writer
        .write_all(line.as_bytes())
        .and_then(|()| writer.write_all(b"\n"))
        .and_then(|()| writer.flush())
        .map_err(io)?;
    let mut reply = String::new();
    BufReader::new(&stream).take(MAX_LINE).read_line(&mut reply).map_err(io)?;
    if reply.trim().is_empty() {
        return Err(ClientError::Io("the app closed the connection without answering".into()));
    }
    serde_json::from_str(reply.trim()).map_err(|e| ClientError::Io(format!("unreadable answer: {e}")))
}

/// Whether a live app answers a ping with the control file's token.
pub fn is_running(control_file: &Path) -> bool {
    matches!(send(control_file, &Request::Ping), Ok(r) if r.ok)
}

/// Result of [`Server::start`].
pub enum Start {
    Started(Server),
    /// Another app instance answered; this one should exit quietly.
    AlreadyRunning,
}

/// The listening side. Dropping it stops the listener and removes `control.json` (if it is still ours).
pub struct Server {
    file: PathBuf,
    info: ControlFile,
    hooks: Arc<Hooks>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
    /// Held for the server's life; another start of the same app sees it and steps aside.
    _instance: InstanceGuard,
}

impl Server {
    /// Takes over when no other instance runs; otherwise reports [`Start::AlreadyRunning`]. Requests that need the
    /// app are answered "starting" until [`Server::set_handler`] is called.
    pub fn start(control_file: &Path) -> Result<Start> {
        let Some(instance) = InstanceGuard::take(control_file) else {
            return Ok(Start::AlreadyRunning);
        };
        if !instance.exclusive() && is_running(control_file) {
            return Ok(Start::AlreadyRunning);
        }
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).context("binding the control socket")?;
        let info = ControlFile {
            port: listener.local_addr()?.port(),
            token: hex::encode(rand::random::<[u8; 16]>()),
            pid: std::process::id(),
            version: env!("CARGO_PKG_VERSION").to_string(),
        };
        write_file(control_file, &info)?;
        let hooks: Arc<Hooks> = Arc::default();
        let stop = Arc::new(AtomicBool::new(false));
        let thread = {
            let (hooks, stop, info) = (hooks.clone(), stop.clone(), info.clone());
            std::thread::Builder::new()
                .name("muhatap-control".into())
                .spawn(move || accept_loop(&listener, &info, &hooks, &stop))
                .context("starting the control thread")?
        };
        Ok(Start::Started(Self {
            file: control_file.to_path_buf(),
            info,
            hooks,
            stop,
            thread: Some(thread),
            _instance: instance,
        }))
    }

    pub fn info(&self) -> &ControlFile {
        &self.info
    }

    pub fn set_handler(&self, handler: Handler) {
        self.slot().set(handler);
    }

    /// A handle that installs the handler later, from a closure that cannot borrow the server.
    pub fn slot(&self) -> HandlerSlot {
        HandlerSlot(self.hooks.clone())
    }
}

#[derive(Clone)]
pub struct HandlerSlot(Arc<Hooks>);

impl HandlerSlot {
    pub fn set(&self, handler: Handler) {
        *self.0.handler.lock().unwrap_or_else(PoisonError::into_inner) = Some(handler);
    }

    /// Installs what a second start's "show your window" does. Until then such a request is answered yes (the
    /// window is about to appear anyway).
    pub fn set_show(&self, show: ShowHook) {
        *self.0.show.lock().unwrap_or_else(PoisonError::into_inner) = Some(show);
    }
}

/// The app's [`ShowHook`]: asks the core to bump [`AppState::show_requests`], which the window follows.
pub fn show_hook(commands: Sender<Command>) -> ShowHook {
    Arc::new(move || {
        let _ = commands.send(Command::ShowWindow);
    })
}

/// One running app per control file. On Windows a named mutex in the user's session; elsewhere nothing (the ping
/// decides).
struct InstanceGuard {
    #[cfg(windows)]
    handle: isize,
}

impl InstanceGuard {
    /// `None` when another instance holds the guard.
    #[cfg(windows)]
    fn take(control_file: &Path) -> Option<Self> {
        use windows_sys::Win32::Foundation::{CloseHandle, ERROR_ALREADY_EXISTS, GetLastError};
        use windows_sys::Win32::System::Threading::CreateMutexW;
        let name = mutex_name(control_file);
        let wide: Vec<u16> = name.encode_utf16().chain(Some(0)).collect();
        // SAFETY: a plain Win32 call with a NUL-terminated name; a handle we do not keep is closed.
        unsafe {
            let handle = CreateMutexW(std::ptr::null(), 0, wide.as_ptr());
            if handle.is_null() {
                // Could not create it at all (out of handles?): fall back to the ping.
                log::warn!("creating the instance mutex: {}", std::io::Error::last_os_error());
                return Some(Self { handle: 0 });
            }
            if GetLastError() == ERROR_ALREADY_EXISTS {
                CloseHandle(handle);
                return None;
            }
            Some(Self { handle: handle as isize })
        }
    }

    #[cfg(not(windows))]
    fn take(_control_file: &Path) -> Option<Self> {
        Some(Self {})
    }

    /// Whether the guard alone proves no other instance runs (no ping needed).
    fn exclusive(&self) -> bool {
        #[cfg(windows)]
        {
            self.handle != 0
        }
        #[cfg(not(windows))]
        {
            false
        }
    }
}

#[cfg(windows)]
impl Drop for InstanceGuard {
    fn drop(&mut self) {
        if self.handle != 0 {
            // SAFETY: the handle came from CreateMutexW and is closed once.
            unsafe {
                windows_sys::Win32::Foundation::CloseHandle(self.handle as windows_sys::Win32::Foundation::HANDLE);
            }
        }
    }
}

/// `Local\Muhatap-<hash of the control file's path>`: per user session and per app folder. FNV-1a, so every
/// version of the app computes the same name.
#[cfg_attr(not(windows), allow(dead_code))]
fn mutex_name(control_file: &Path) -> String {
    let path = std::path::absolute(control_file).unwrap_or_else(|_| control_file.to_path_buf());
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for b in path.to_string_lossy().to_lowercase().bytes() {
        hash = (hash ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3);
    }
    format!("Local\\Muhatap-{hash:016x}")
}

impl Drop for Server {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        // Wake the blocking accept.
        let _ = TcpStream::connect_timeout(&SocketAddr::from((Ipv4Addr::LOCALHOST, self.info.port)), CONNECT_TIMEOUT);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
        if read_file(&self.file).is_some_and(|f| f.token == self.info.token) {
            let _ = std::fs::remove_file(&self.file);
        }
    }
}

fn accept_loop(listener: &TcpListener, info: &ControlFile, hooks: &Arc<Hooks>, stop: &AtomicBool) {
    let busy = Arc::new(AtomicUsize::new(0));
    for stream in listener.incoming() {
        if stop.load(Ordering::SeqCst) {
            break;
        }
        let Ok(stream) = stream else { continue };
        if busy.fetch_add(1, Ordering::SeqCst) >= MAX_CONNECTIONS {
            busy.fetch_sub(1, Ordering::SeqCst);
            log::warn!("control: too many connections at once; one refused");
            continue;
        }
        let (info, hooks, done) = (info.clone(), hooks.clone(), busy.clone());
        // One thread per connection: a slow dial must not block a ping from a second app start.
        let spawned = std::thread::Builder::new().name("muhatap-control-conn".into()).spawn(move || {
            serve(&stream, &info, &hooks);
            done.fetch_sub(1, Ordering::SeqCst);
        });
        if spawned.is_err() {
            busy.fetch_sub(1, Ordering::SeqCst);
        }
    }
}

fn serve(stream: &TcpStream, info: &ControlFile, hooks: &Hooks) {
    let _ = stream.set_read_timeout(Some(READ_TIMEOUT));
    let _ = stream.set_write_timeout(Some(READ_TIMEOUT));
    let mut line = String::new();
    let read = BufReader::new(stream).take(MAX_LINE).read_line(&mut line);
    let response = match read {
        Ok(n) if n > 0 => answer_with(line.trim(), info, hooks),
        _ => return,
    };
    if let Ok(text) = serde_json::to_string(&response) {
        let mut w = stream;
        let _ = w.write_all(text.as_bytes()).and_then(|()| w.write_all(b"\n")).and_then(|()| w.flush());
    }
}

/// Answers one request line. Public for tests of the protocol without sockets.
pub fn answer(line: &str, info: &ControlFile, handler: &Mutex<Option<Handler>>) -> Response {
    let installed = handler.lock().unwrap_or_else(PoisonError::into_inner).clone();
    let hooks = Hooks { handler: Mutex::new(installed), ..Hooks::default() };
    answer_with(line, info, &hooks)
}

fn answer_with(line: &str, info: &ControlFile, hooks: &Hooks) -> Response {
    let env = match serde_json::from_str::<Envelope>(line) {
        Ok(env) => env,
        Err(_) => match serde_json::from_str::<ShowEnvelope>(line) {
            Ok(show) if show.show && same_token(&show.token, &info.token) => {
                let hook = hooks.show.lock().unwrap_or_else(PoisonError::into_inner).clone();
                if let Some(hook) = hook {
                    hook();
                }
                return Response::ok(json!({ "pid": info.pid }));
            }
            Ok(_) => return Response::err(exit::REFUSED, "bad token"),
            Err(_) => return Response::err(exit::ERROR, "unreadable request"),
        },
    };
    if !same_token(&env.token, &info.token) {
        return Response::err(exit::REFUSED, "bad token");
    }
    if env.request == Request::Ping {
        return Response::ok(json!({ "pid": info.pid, "version": info.version }));
    }
    let h = hooks.handler.lock().unwrap_or_else(PoisonError::into_inner).clone();
    match h {
        Some(h) => h(env.request),
        None => Response::err(exit::ERROR, "the app is still starting; try again in a moment"),
    }
}

/// Comparison that does not stop at the first differing byte.
fn same_token(a: &str, b: &str) -> bool {
    a.len() == b.len() && a.bytes().zip(b.bytes()).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// What `status` reports. Reads the shared state only; no IO, so the state lock is never held across it.
pub fn status_info(state: &AppState, cfg: &Config) -> StatusInfo {
    let (connection, phone) = match &state.connection {
        Connection::Connected { serial } => ("connected", Some(serial.clone())),
        Connection::Off => ("off", None),
        Connection::Searching => ("searching", None),
        Connection::NeedsAdb => ("needs_adb", None),
        Connection::Failed { .. } => ("failed", None),
    };
    let phone_state = match &state.connection {
        Connection::Connected { .. } => "connected",
        Connection::Off => "off",
        Connection::NeedsAdb => "not_configured",
        _ if cfg.phone.last_device.is_none() => "not_configured",
        _ => "disconnected",
    };
    let engine = match &state.engine {
        EngineState::Disabled => "disabled",
        EngineState::NotInstalled => "not_installed",
        EngineState::Starting => "starting",
        EngineState::Ready(_) => "ready",
        EngineState::Failed(_) => "failed",
    };
    let card = state.cards.iter().rev().find(|c| c.phase != CallPhase::Ended).map(|c| CardInfo {
        number: c.number.clone(),
        phase: match c.phase {
            CallPhase::Ringing => "ringing",
            CallPhase::Active => "active",
            CallPhase::Ended => "ended",
        }
        .to_string(),
    });
    StatusInfo {
        version: env!("CARGO_PKG_VERSION").to_string(),
        pid: std::process::id(),
        connection: connection.to_string(),
        phone_state: phone_state.to_string(),
        phone,
        engine: engine.to_string(),
        card,
        contacts: state.contacts_count,
        dial_mode: cfg.phone.dial_mode.as_str().to_string(),
    }
}

/// The app's answers to control requests: `Status` and `Call` go to the core, data requests to the facade. They
/// use the settings the core holds (re-read when `config.toml` changes), never a fresh parse: a broken hand edit
/// must not send the CLI to the default data folder.
pub fn app_handler(state: Arc<Mutex<AppState>>, commands: Sender<Command>, paths: Paths) -> Handler {
    Arc::new(move |req| {
        let cfg = state.lock().unwrap_or_else(PoisonError::into_inner).config.config.clone();
        match req {
            Request::Ping => Response::ok(json!({ "pid": std::process::id() })),
            Request::Status => {
                let snapshot = state.lock().unwrap_or_else(PoisonError::into_inner).clone();
                Response::ok(status_info(&snapshot, &cfg))
            }
            Request::Call { number } => {
                let (tx, rx) = crossbeam_channel::bounded(1);
                if commands.send(Command::Dial { number, reply: tx }).is_err() {
                    return Response::err(exit::ERROR, "the app is shutting down");
                }
                match rx.recv_timeout(Duration::from_secs(45)) {
                    Ok(Ok(mode)) => Response::ok(json!({ "mode": mode.as_str() })),
                    Ok(Err(DialError::Refused(why))) => Response::err(exit::REFUSED, why),
                    Ok(Err(DialError::Failed(why))) => Response::err(exit::ERROR, why),
                    Err(_) => Response::err(exit::ERROR, "the phone did not answer in time"),
                }
            }
            data => match Leads::open(&cfg, &paths) {
                Ok(mut leads) => leads.handle(&data),
                Err(e) => Response::from_error(&e),
            },
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fake() -> Handler {
        Arc::new(|req| match req {
            Request::Status => Response::ok(json!({ "echo": "status" })),
            Request::Call { number } => Response::err(exit::REFUSED, format!("refused {number}")),
            _ => Response::err(exit::ERROR, "unexpected"),
        })
    }

    fn started(dir: &Path) -> Server {
        match Server::start(&dir.join("control.json")).unwrap() {
            Start::Started(s) => s,
            Start::AlreadyRunning => panic!("nothing should be running"),
        }
    }

    #[test]
    fn round_trip_with_a_fake_handler() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("control.json");
        let server = started(dir.path());
        let on_disk = read_file(&file).unwrap();
        assert_eq!(on_disk, *server.info());
        assert_eq!(on_disk.pid, std::process::id());
        assert_eq!(on_disk.token.len(), 32);

        // Before the handler is installed only ping works.
        assert!(send(&file, &Request::Ping).unwrap().ok);
        let early = send(&file, &Request::Status).unwrap();
        assert!(!early.ok && early.message.contains("starting"));

        server.set_handler(fake());
        let r = send(&file, &Request::Status).unwrap();
        assert!(r.ok);
        assert_eq!(r.data["echo"], "status");
        let r = send(&file, &Request::Call { number: "+905321110001".into() }).unwrap();
        assert_eq!((r.ok, r.code), (false, exit::REFUSED));
        assert_eq!(r.message, "refused +905321110001");
        assert!(is_running(&file));
    }

    #[test]
    fn wrong_token_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let server = started(dir.path());
        server.set_handler(fake());
        let mut forged = server.info().clone();
        forged.token = "0".repeat(32);
        let r = send_with(&forged, &Request::Status).unwrap();
        assert_eq!((r.ok, r.code, r.message.as_str()), (false, exit::REFUSED, "bad token"));
        // Even a ping needs the token.
        assert!(!send_with(&forged, &Request::Ping).unwrap().ok);
        // Garbage is refused too, without killing the server.
        let info = server.info();
        let mut s = TcpStream::connect((Ipv4Addr::LOCALHOST, info.port)).unwrap();
        s.write_all(b"not json\n").unwrap();
        let mut reply = String::new();
        BufReader::new(&s).read_line(&mut reply).unwrap();
        assert!(reply.contains("unreadable"));
        assert!(send_with(info, &Request::Status).unwrap().ok);
    }

    #[test]
    fn answer_checks_the_token_without_sockets() {
        let info = ControlFile { port: 1, token: "abc".into(), pid: 7, version: "x".into() };
        let none: Mutex<Option<Handler>> = Mutex::new(None);
        let line =
            |token: &str| serde_json::to_string(&Envelope { token: token.into(), request: Request::Ping }).unwrap();
        assert!(answer(&line("abc"), &info, &none).ok);
        assert!(!answer(&line("abd"), &info, &none).ok);
        assert!(!answer(&line("ab"), &info, &none).ok);
        assert!(same_token("abc", "abc") && !same_token("abc", "abd"));
    }

    #[test]
    fn second_start_exits_but_a_stale_file_is_taken_over() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("control.json");
        // A stale file (nothing listens on its port) is taken over.
        std::fs::write(&file, r#"{"port":9,"token":"old","pid":1,"version":"0"}"#).unwrap();
        assert!(!is_running(&file));
        let first = started(dir.path());
        assert!(matches!(Server::start(&file).unwrap(), Start::AlreadyRunning));
        let token = first.info().token.clone();
        drop(first);
        assert!(!file.exists(), "a clean exit removes the file");
        let again = started(dir.path());
        assert_ne!(again.info().token, token, "the token is new on every start");
    }

    #[test]
    fn no_file_means_not_running() {
        let dir = tempfile::tempdir().unwrap();
        assert!(matches!(send(&dir.path().join("control.json"), &Request::Ping), Err(ClientError::NotRunning)));
    }

    fn state(connection: Connection) -> AppState {
        AppState {
            connection,
            engine: EngineState::NotInstalled,
            contacts_count: 3,
            loading: false,
            ..AppState::new(Config::default())
        }
    }

    #[test]
    fn a_second_start_asks_the_first_to_show_its_window() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("control.json");
        let first = started(dir.path());
        let shown = Arc::new(AtomicUsize::new(0));
        let counter = shown.clone();
        first.slot().set_show(Arc::new(move || {
            counter.fetch_add(1, Ordering::SeqCst);
        }));
        assert!(matches!(Server::start(&file).unwrap(), Start::AlreadyRunning));
        assert!(request_show(&file));
        assert_eq!(shown.load(Ordering::SeqCst), 1);
        // A forged show request does nothing.
        let mut forged = first.info().clone();
        forged.token = "0".repeat(32);
        let line = serde_json::to_string(&ShowEnvelope { token: forged.token.clone(), show: true }).unwrap();
        assert!(!exchange(&forged, &line, QUICK_TIMEOUT).unwrap().ok);
        assert_eq!(shown.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn a_hung_app_does_not_stall_a_second_start() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("control.json");
        // Something listens on the port but never answers.
        let silent = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = silent.local_addr().unwrap().port();
        std::fs::write(&file, format!(r#"{{"port":{port},"token":"t","pid":1,"version":"0"}}"#)).unwrap();
        let started_at = std::time::Instant::now();
        assert!(!request_show(&file));
        assert!(!is_running(&file));
        assert!(started_at.elapsed() < Duration::from_secs(6), "{:?}", started_at.elapsed());
        // With no other instance holding the guard, the stale file is taken over without a ping.
        drop(silent);
        let server = started(dir.path());
        assert_eq!(read_file(&file).unwrap().pid, std::process::id());
        drop(server);
    }

    #[test]
    fn connections_beyond_the_limit_are_closed() {
        let dir = tempfile::tempdir().unwrap();
        let server = started(dir.path());
        server.set_handler(fake());
        let port = server.info().port;
        // Open connections that send nothing hold their threads until the read timeout.
        let held: Vec<TcpStream> =
            (0..MAX_CONNECTIONS).map(|_| TcpStream::connect((Ipv4Addr::LOCALHOST, port)).unwrap()).collect();
        std::thread::sleep(Duration::from_millis(300));
        let extra = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).unwrap();
        extra.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        let mut buf = [0u8; 1];
        assert_eq!((&extra).read(&mut buf).unwrap_or(0), 0, "the extra connection is closed without an answer");
        drop(held);
    }

    #[test]
    fn status_tells_not_configured_from_disconnected() {
        let mut cfg = Config::default();
        let s = status_info(&state(Connection::NeedsAdb), &cfg);
        assert_eq!((s.phone_state.as_str(), s.engine.as_str(), s.contacts), ("not_configured", "not_installed", 3));
        assert_eq!(status_info(&state(Connection::Searching), &cfg).phone_state, "not_configured");
        cfg.phone.last_device = Some("192.168.1.5:5555".into());
        assert_eq!(status_info(&state(Connection::Searching), &cfg).phone_state, "disconnected");
        let c = status_info(&state(Connection::Connected { serial: "abc".into() }), &cfg);
        assert_eq!(
            (c.phone_state.as_str(), c.phone.as_deref(), c.dial_mode.as_str()),
            ("connected", Some("abc"), "dial")
        );
        assert!(c.card.is_none());
        let off = status_info(&state(Connection::Off), &cfg);
        assert_eq!((off.phone_state.as_str(), off.connection.as_str()), ("off", "off"));
    }

    #[test]
    fn app_handler_answers_status_and_call_through_the_core_channel() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::under(dir.path().join("cfg"), dir.path().join("local"));
        let shared = Arc::new(Mutex::new(state(Connection::NeedsAdb)));
        let (tx, rx) = crossbeam_channel::unbounded();
        let h = app_handler(shared, tx, paths);
        let r = h(Request::Status);
        assert!(r.ok);
        assert_eq!(r.data["phone_state"], "not_configured");
        // A fake core: refuses the dial the way the real one does without a phone.
        let core = std::thread::spawn(move || {
            if let Ok(Command::Dial { reply, .. }) = rx.recv() {
                let _ = reply.send(Err(DialError::Refused("no phone connected; dial it yourself".into())));
            }
        });
        let r = h(Request::Call { number: "+905321110001".into() });
        core.join().unwrap();
        assert_eq!((r.ok, r.code), (false, exit::REFUSED));
        assert!(r.message.contains("no phone connected"));
        // Data requests work without any phone, engine or tools folder.
        let r = h(Request::List { filter: Default::default() });
        assert!(r.ok, "{}", r.message);
    }

    /// 4.17: `control.json` holds the token, so only the current user may read it: one entry, nothing inherited.
    #[cfg(windows)]
    #[test]
    fn the_control_file_is_readable_by_its_owner_only() {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::Security::{
            ACL, DACL_SECURITY_INFORMATION, GetFileSecurityW, GetSecurityDescriptorControl, GetSecurityDescriptorDacl,
            SE_DACL_PROTECTED,
        };
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("control.json");
        let server = started(dir.path());
        let wide: Vec<u16> = file.as_os_str().encode_wide().chain(Some(0)).collect();
        let mut buf = vec![0u64; 512];
        let mut needed = 0u32;
        // SAFETY: the buffer is large and aligned enough for a file's security descriptor; every out pointer is valid.
        let (aces, protected) = unsafe {
            let sd = buf.as_mut_ptr().cast();
            let size = u32::try_from(buf.len() * 8).unwrap();
            assert_ne!(GetFileSecurityW(wide.as_ptr(), DACL_SECURITY_INFORMATION, sd, size, &raw mut needed), 0);
            let (mut present, mut defaulted) = (0, 0);
            let mut acl: *mut ACL = std::ptr::null_mut();
            assert_ne!(GetSecurityDescriptorDacl(sd, &raw mut present, &raw mut acl, &raw mut defaulted), 0);
            assert!(present != 0 && !acl.is_null());
            let (mut control, mut revision) = (0u16, 0u32);
            assert_ne!(GetSecurityDescriptorControl(sd, &raw mut control, &raw mut revision), 0);
            ((*acl).AceCount, control & SE_DACL_PROTECTED != 0)
        };
        assert_eq!((aces, protected), (1, true));
        assert!(send(&file, &Request::Ping).unwrap().ok, "the owner still reads it");
        drop(server);
    }
}
