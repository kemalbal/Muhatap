//! Windows: the main window's title-bar and taskbar icons come straight from the executable's icon resource
//! (`build.rs`), so Windows picks the hand-tuned image for each size and DPI instead of scaling one PNG.

use eframe::Frame;
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use windows_sys::Win32::Foundation::HWND;
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::HiDpi::{GetDpiForWindow, GetSystemMetricsForDpi};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    ICON_BIG, ICON_SMALL, IMAGE_ICON, LR_DEFAULTCOLOR, LR_DEFAULTSIZE, LR_SHARED, LoadImageW, SM_CXICON, SM_CXSMICON,
    SendMessageW, WM_SETICON,
};

/// Resource id of the app icon (see `build.rs`).
pub const ICON_ID: usize = 1;

/// True when this executable carries the icon resource. Examples and tests do not; they keep the PNG icon.
pub fn has_resource_icon() -> bool {
    // SAFETY: loads a shared icon from our own module; nothing to free.
    unsafe {
        let module = GetModuleHandleW(std::ptr::null());
        !LoadImageW(module, ICON_ID as *const u16, IMAGE_ICON, 0, 0, LR_DEFAULTCOLOR | LR_DEFAULTSIZE | LR_SHARED)
            .is_null()
    }
}

/// Sets the small and large icon of the window behind `frame`. Returns false when there is no window handle or no
/// icon resource (a build without resources); the PNG icon handed to eframe then stays.
pub fn apply(frame: &Frame) -> bool {
    let Some(hwnd) = hwnd(frame) else { return false };
    let mut applied = false;
    // SAFETY: plain Win32 calls on our own window; the icons stay loaded for the life of the process.
    unsafe {
        let module = GetModuleHandleW(std::ptr::null());
        let dpi = GetDpiForWindow(hwnd).max(96);
        for (kind, metric) in [(ICON_SMALL, SM_CXSMICON), (ICON_BIG, SM_CXICON)] {
            let size = GetSystemMetricsForDpi(metric, dpi);
            let icon = LoadImageW(module, ICON_ID as *const u16, IMAGE_ICON, size, size, LR_DEFAULTCOLOR);
            if !icon.is_null() {
                SendMessageW(hwnd, WM_SETICON, kind as usize, icon as isize);
                applied = true;
            }
        }
    }
    applied
}

/// The main window behind `frame`, once it exists.
pub fn hwnd(frame: &Frame) -> Option<HWND> {
    let handle = frame.window_handle().ok()?;
    let RawWindowHandle::Win32(win) = handle.as_raw() else { return None };
    Some(win.hwnd.get() as HWND)
}
