//! Double-clickable launcher for the darkLua control panel (no console window).
#![cfg_attr(windows, windows_subsystem = "windows")]

use darklua::util::paths::DarkLuaPaths;

#[cfg(windows)]
fn show_error(msg: &str) {
    #[link(name = "user32")]
    extern "system" {
        fn MessageBoxW(hwnd: *mut u8, text: *const u16, caption: *const u16, flags: u32) -> i32;
    }
    let wide = |s: &str| s.encode_utf16().chain(std::iter::once(0)).collect::<Vec<u16>>();
    let (t, c) = (wide(msg), wide("darkLua"));
    // SAFETY: both buffers are NUL-terminated UTF-16 that outlive the call; hwnd may be null.
    unsafe {
        MessageBoxW(std::ptr::null_mut(), t.as_ptr(), c.as_ptr(), 0x10);
    }
}

#[cfg(not(windows))]
fn show_error(msg: &str) {
    eprintln!("{msg}");
}

#[tokio::main]
async fn main() {
    let result = match DarkLuaPaths::from_env() {
        Ok(paths) => darklua::gui::run_gui(paths, 6768, true).await,
        Err(e) => Err(e.into()),
    };
    if let Err(e) = result {
        show_error(&format!("darkLua could not start:\n\n{e}"));
        std::process::exit(1);
    }
}
