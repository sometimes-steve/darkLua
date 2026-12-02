//! Double-clickable launcher for the MacLua control panel (no console window).
#![cfg_attr(windows, windows_subsystem = "windows")]

use maclua::util::paths::MacLuaPaths;

#[cfg(windows)]
fn show_error(msg: &str) {
    #[link(name = "user32")]
    extern "system" {
        fn MessageBoxW(hwnd: *mut u8, text: *const u16, caption: *const u16, flags: u32) -> i32;
    }
    let wide = |s: &str| s.encode_utf16().chain(std::iter::once(0)).collect::<Vec<u16>>();
    let (t, c) = (wide(msg), wide("MacLua"));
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
    let result = match MacLuaPaths::from_env() {
        Ok(paths) => maclua::gui::run_gui(paths, 6768, true).await,
        Err(e) => Err(e.into()),
    };
    if let Err(e) = result {
        show_error(&format!("MacLua could not start:\n\n{e}"));
        std::process::exit(1);
    }
}
