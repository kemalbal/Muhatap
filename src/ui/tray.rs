//! Windows notification-area (tray) icon. Closing the main window hides it there instead of quitting; a click on the
//! icon brings it back, and only the icon's "Quit" ends the app. Minimising works as usual (taskbar).
//!
//! The icon has its own thread and a hidden window that receives the icon's messages, so it does not depend on
//! eframe's event loop. Its texts (tooltip with the phone state, menu in the interface language, "Update available")
//! are shared with the UI thread and refreshed whenever they change.
//!
//! "In the tray" does not mean hidden. Windows sends no WM_PAINT to a hidden window, so eframe would stop running the
//! UI: no call cards, and the icon's "Quit" would never be handled. The main window is parked instead: moved off-screen
//! and made a tool window, which has no taskbar button and is not in Alt+Tab. Bringing it back restores its place.

use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex, PoisonError};

use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::Shell::{
    NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_MODIFY, NOTIFYICONDATAW, Shell_NotifyIconW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyMenu, DestroyWindow, DispatchMessageW,
    GWL_EXSTYLE, GetCursorPos, GetMessageW, GetSystemMetrics, GetWindowLongPtrW, GetWindowPlacement, IDI_APPLICATION,
    IMAGE_ICON, IsIconic, LR_DEFAULTCOLOR, LoadIconW, LoadImageW, MF_SEPARATOR, MF_STRING, MSG, PostMessageW,
    PostQuitMessage, RegisterClassW, RegisterWindowMessageW, SM_CXSMICON, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN,
    SW_HIDE, SW_RESTORE, SW_SHOWMAXIMIZED, SW_SHOWMINIMIZED, SW_SHOWNOACTIVATE, SW_SHOWNORMAL, SendMessageW,
    SetForegroundWindow, SetMenuDefaultItem, SetWindowLongPtrW, SetWindowPlacement, ShowWindow, TPM_NONOTIFY,
    TPM_RETURNCMD, TPM_RIGHTBUTTON, TrackPopupMenu, TranslateMessage, WINDOWPLACEMENT, WM_APP, WM_CLOSE,
    WM_CONTEXTMENU, WM_DESTROY, WM_LBUTTONDBLCLK, WM_LBUTTONUP, WM_NULL, WM_RBUTTONUP, WNDCLASSW,
    WPF_RESTORETOMAXIMIZED, WS_EX_APPWINDOW, WS_EX_TOOLWINDOW,
};

/// Message the icon sends to the hidden window; the mouse event is in `lParam`.
const ICON_MESSAGE: u32 = WM_APP + 1;
/// Posted by the UI thread when the texts changed: the tooltip is updated (the menu is built from them each time).
const TEXTS_CHANGED: u32 = WM_APP + 2;
const MENU_OPEN: usize = 1;
const MENU_QUIT: usize = 2;
const MENU_UPDATE: usize = 3;

/// Texts shown by the icon, in the UI language.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrayTexts {
    /// Tooltip, e.g. "Muhatap - Telefon bağlı".
    pub tip: String,
    pub open: String,
    /// "Update available" while a newer version is on offer; the item opens the window, where the banner is.
    pub update: Option<String>,
    pub quit: String,
}

/// The texts, shared by the UI thread (writes) and the icon's thread (reads).
type Texts = Arc<Mutex<TrayTexts>>;

/// Where the main window was before it went to the tray, and its extended style.
#[derive(Clone, Copy)]
struct Parking {
    placement: WINDOWPLACEMENT,
    ex_style: isize,
}

/// `Some` while the main window is in the tray. Shared by the UI thread (parks) and the icon's thread (brings back).
type Parked = Arc<Mutex<Option<Parking>>>;

/// The tray icon. Dropping it removes the icon.
pub struct Tray {
    main: isize,
    window: isize,
    /// Set by the icon's "Quit" just before it closes the main window, so the close is not turned into a hide.
    quit: Arc<AtomicBool>,
    parked: Parked,
    texts: Texts,
}

struct State {
    main: HWND,
    texts: Texts,
    quitting: Arc<AtomicBool>,
    parked: Parked,
    /// Explorer broadcasts this after a restart; the icon is added again.
    taskbar_created: u32,
}

thread_local! {
    static STATE: RefCell<Option<State>> = const { RefCell::new(None) };
}

impl Tray {
    /// Adds the icon for the main window `main`. None if Windows refuses it (the app then minimises as before).
    pub fn start(main: HWND, texts: TrayTexts) -> Option<Self> {
        let (tx, rx) = mpsc::channel();
        let main_id = main as isize;
        let quit = Arc::new(AtomicBool::new(false));
        let quitting = quit.clone();
        let parked: Parked = Arc::default();
        let shared = parked.clone();
        let texts: Texts = Arc::new(Mutex::new(texts));
        let thread_texts = texts.clone();
        std::thread::Builder::new()
            .name("muhatap-tray".into())
            // SAFETY: the thread owns its window and message loop; `main` is only passed to Win32 calls.
            .spawn(move || unsafe { run(main_id as HWND, thread_texts, quitting, shared, &tx) })
            .ok()?;
        let window = rx.recv().ok()??;
        Some(Self { main: main_id, window, quit, parked, texts })
    }

    /// Replaces the texts (language switch, phone state, update notice); cheap when nothing changed.
    pub fn set_texts(&self, new: TrayTexts) {
        {
            let mut texts = self.texts.lock().unwrap_or_else(PoisonError::into_inner);
            if *texts == new {
                return;
            }
            *texts = new;
        }
        // SAFETY: posting to our own window; the icon's thread reads the shared texts when it handles the message.
        unsafe {
            PostMessageW(self.window as HWND, TEXTS_CHANGED, 0, 0);
        }
    }

    /// True while the main window is in the tray.
    pub fn in_tray(&self) -> bool {
        self.parked.lock().unwrap_or_else(PoisonError::into_inner).is_some()
    }

    /// True once the icon's "Quit" was chosen: the main window's close request must go through.
    pub fn quitting(&self) -> bool {
        self.quit.load(Ordering::SeqCst)
    }

    /// Takes the main window off the screen and the taskbar; it stays reachable from the icon.
    pub fn hide_main(&self) {
        // SAFETY: plain Win32 calls on our own window.
        unsafe { park(self.main as HWND, &self.parked) }
    }

    /// Puts the main window back on the screen and in front, as a click on the icon does.
    pub fn show_main(&self) {
        // SAFETY: plain Win32 calls on our own window.
        unsafe { show_main(self.main as HWND, &self.parked) }
    }
}

impl Drop for Tray {
    fn drop(&mut self) {
        // SAFETY: synchronous, so the icon is gone before the process ends.
        unsafe {
            SendMessageW(self.window as HWND, WM_CLOSE, 0, 0);
        }
    }
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Thread body: hidden window, icon, message loop. Sends the window (or None) once the icon is up.
unsafe fn run(
    main: HWND,
    texts: Texts,
    quitting: Arc<AtomicBool>,
    parked: Parked,
    ready: &mpsc::Sender<Option<isize>>,
) {
    unsafe {
        let module = GetModuleHandleW(std::ptr::null());
        let class = wide("MuhatapTray");
        let wc = WNDCLASSW {
            lpfnWndProc: Some(window_proc),
            hInstance: module,
            lpszClassName: class.as_ptr(),
            ..std::mem::zeroed()
        };
        RegisterClassW(&wc);
        // A hidden top-level window rather than a message-only one: only top-level windows hear "TaskbarCreated".
        let window = CreateWindowExW(
            0,
            class.as_ptr(),
            class.as_ptr(),
            0,
            0,
            0,
            0,
            0,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            module,
            std::ptr::null(),
        );
        if window.is_null() {
            let _ = ready.send(None);
            return;
        }
        let taskbar_created = RegisterWindowMessageW(wide("TaskbarCreated").as_ptr());
        STATE.with(|s| *s.borrow_mut() = Some(State { main, texts, quitting, parked, taskbar_created }));
        if !add_icon(window) {
            DestroyWindow(window);
            let _ = ready.send(None);
            return;
        }
        let _ = ready.send(Some(window as isize));
        let mut msg: MSG = std::mem::zeroed();
        while GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

fn icon_data(window: HWND) -> NOTIFYICONDATAW {
    // SAFETY: a plain C struct; all-zero is its documented empty state.
    let mut data: NOTIFYICONDATAW = unsafe { std::mem::zeroed() };
    data.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
    data.hWnd = window;
    data.uID = 1;
    data
}

/// Copies the current tooltip into the icon data (cut to what Windows keeps).
fn put_tip(data: &mut NOTIFYICONDATAW) {
    STATE.with(|s| {
        if let Some(st) = s.borrow().as_ref() {
            let tip = wide(&st.texts.lock().unwrap_or_else(PoisonError::into_inner).tip);
            let n = tip.len().min(data.szTip.len()) - 1;
            data.szTip[..n].copy_from_slice(&tip[..n]);
            data.szTip[n] = 0;
        }
    });
}

/// The menu texts as wide strings: open, update (when on offer), quit.
type MenuTexts = (Vec<u16>, Option<Vec<u16>>, Vec<u16>);

fn menu_texts() -> Option<MenuTexts> {
    STATE.with(|s| {
        s.borrow().as_ref().map(|st| {
            let texts = st.texts.lock().unwrap_or_else(PoisonError::into_inner);
            (wide(&texts.open), texts.update.as_deref().map(wide), wide(&texts.quit))
        })
    })
}

/// Shows the new tooltip after [`Tray::set_texts`].
unsafe fn update_tip(window: HWND) {
    unsafe {
        let mut data = icon_data(window);
        data.uFlags = NIF_TIP;
        put_tip(&mut data);
        Shell_NotifyIconW(NIM_MODIFY, &data);
    }
}

unsafe fn add_icon(window: HWND) -> bool {
    unsafe {
        let mut data = icon_data(window);
        data.uFlags = NIF_ICON | NIF_MESSAGE | NIF_TIP;
        data.uCallbackMessage = ICON_MESSAGE;
        let module = GetModuleHandleW(std::ptr::null());
        let size = GetSystemMetrics(SM_CXSMICON);
        data.hIcon = LoadImageW(module, super::winicon::ICON_ID as *const u16, IMAGE_ICON, size, size, LR_DEFAULTCOLOR);
        if data.hIcon.is_null() {
            // Builds without the icon resource (examples, tests).
            data.hIcon = LoadIconW(std::ptr::null_mut(), IDI_APPLICATION);
        }
        put_tip(&mut data);
        Shell_NotifyIconW(NIM_ADD, &data) != 0
    }
}

/// Moves the main window off-screen and off the taskbar (see the module comment for why it is not hidden).
unsafe fn park(main: HWND, parked: &Parked) {
    unsafe {
        let mut slot = parked.lock().unwrap_or_else(PoisonError::into_inner);
        if slot.is_some() {
            return;
        }
        let mut placement: WINDOWPLACEMENT = std::mem::zeroed();
        placement.length = std::mem::size_of::<WINDOWPLACEMENT>() as u32;
        if GetWindowPlacement(main, &mut placement) == 0 {
            return;
        }
        let ex_style = GetWindowLongPtrW(main, GWL_EXSTYLE);
        *slot = Some(Parking { placement, ex_style });
        // The taskbar only notices the style change while the window is hidden.
        ShowWindow(main, SW_HIDE);
        SetWindowLongPtrW(main, GWL_EXSTYLE, (ex_style | WS_EX_TOOLWINDOW as isize) & !(WS_EX_APPWINDOW as isize));
        let r = placement.rcNormalPosition;
        let (w, h) = (r.right - r.left, r.bottom - r.top);
        let x = GetSystemMetrics(SM_XVIRTUALSCREEN) - w - 400;
        let y = GetSystemMetrics(SM_YVIRTUALSCREEN);
        let mut away = placement;
        away.rcNormalPosition = RECT { left: x, top: y, right: x + w, bottom: y + h };
        away.showCmd = SW_SHOWNOACTIVATE as u32;
        away.flags = 0;
        SetWindowPlacement(main, &away);
    }
}

/// Puts the main window back where it was, on the taskbar, in front.
unsafe fn show_main(main: HWND, parked: &Parked) {
    unsafe {
        let back = parked.lock().unwrap_or_else(PoisonError::into_inner).take();
        if let Some(mut p) = back {
            ShowWindow(main, SW_HIDE);
            SetWindowLongPtrW(main, GWL_EXSTYLE, p.ex_style);
            let cmd = p.placement.showCmd;
            let maximized = cmd == SW_SHOWMAXIMIZED as u32
                || (cmd == SW_SHOWMINIMIZED as u32 && p.placement.flags & WPF_RESTORETOMAXIMIZED != 0);
            p.placement.showCmd = if maximized { SW_SHOWMAXIMIZED } else { SW_SHOWNORMAL } as u32;
            SetWindowPlacement(main, &p.placement);
        } else if IsIconic(main) != 0 {
            ShowWindow(main, SW_RESTORE);
        }
        SetForegroundWindow(main);
    }
}

/// Right-click menu: open, "update available" (when on offer), quit.
unsafe fn menu(window: HWND, main: HWND, parked: &Parked) {
    unsafe {
        let menu = CreatePopupMenu();
        // The wide strings must live until the menu has been shown.
        let texts = menu_texts();
        if let Some((open, update, quit)) = &texts {
            AppendMenuW(menu, MF_STRING, MENU_OPEN, open.as_ptr());
            if let Some(update) = update {
                AppendMenuW(menu, MF_STRING, MENU_UPDATE, update.as_ptr());
            }
            AppendMenuW(menu, MF_SEPARATOR, 0, std::ptr::null());
            AppendMenuW(menu, MF_STRING, MENU_QUIT, quit.as_ptr());
        }
        SetMenuDefaultItem(menu, MENU_OPEN as u32, 0);
        let mut at = POINT { x: 0, y: 0 };
        GetCursorPos(&mut at);
        // Without these two calls the menu does not close when the user clicks elsewhere (documented quirk).
        SetForegroundWindow(window);
        let picked = TrackPopupMenu(
            menu,
            TPM_RETURNCMD | TPM_RIGHTBUTTON | TPM_NONOTIFY,
            at.x,
            at.y,
            0,
            window,
            std::ptr::null(),
        );
        PostMessageW(window, WM_NULL, 0, 0);
        DestroyMenu(menu);
        match picked as usize {
            MENU_OPEN | MENU_UPDATE => show_main(main, parked),
            MENU_QUIT => {
                log::info!("quit from the tray icon");
                STATE.with(|s| {
                    if let Some(st) = s.borrow().as_ref() {
                        st.quitting.store(true, Ordering::SeqCst);
                    }
                });
                PostMessageW(main, WM_CLOSE, 0, 0);
            }
            _ => {}
        }
    }
}

unsafe extern "system" fn window_proc(window: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    unsafe {
        let (main, taskbar_created, parked) = STATE
            .with(|s| s.borrow().as_ref().map(|st| (st.main, st.taskbar_created, st.parked.clone())))
            .unwrap_or((std::ptr::null_mut(), 0, Parked::default()));
        match msg {
            ICON_MESSAGE => {
                match lparam as u32 {
                    WM_LBUTTONUP | WM_LBUTTONDBLCLK => show_main(main, &parked),
                    WM_RBUTTONUP | WM_CONTEXTMENU => menu(window, main, &parked),
                    _ => {}
                }
                0
            }
            TEXTS_CHANGED => {
                update_tip(window);
                0
            }
            WM_CLOSE => {
                DestroyWindow(window);
                0
            }
            WM_DESTROY => {
                Shell_NotifyIconW(NIM_DELETE, &icon_data(window));
                PostQuitMessage(0);
                0
            }
            m if m != 0 && m == taskbar_created => {
                add_icon(window);
                0
            }
            _ => DefWindowProcW(window, msg, wparam, lparam),
        }
    }
}
