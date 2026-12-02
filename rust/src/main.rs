//! darkLua: one executable. Launched normally it opens the control panel; the panel starts the
//! background bridge by running this same executable with `bridge serve`.
#![cfg_attr(windows, windows_subsystem = "windows")]

use darklua::util::paths::DarkLuaPaths;
use tracing_subscriber::EnvFilter;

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
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("warn"));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(false)
        .try_init();

    let args: Vec<String> = std::env::args().skip(1).collect();
    let bridge = args.first().map(String::as_str) == Some("bridge");

    let result: Result<(), Box<dyn std::error::Error>> = if bridge {
        darklua::server::app::run_server(6767).await
    } else {
        match DarkLuaPaths::from_env() {
            Ok(paths) => darklua::gui::run_gui(paths, 6768, true).await,
            Err(e) => Err(e.into()),
        }
    };
    if let Err(e) = result {
        if bridge {
            eprintln!("error: {e}");
        } else {
            show_error(&format!("darkLua could not start:\n\n{e}"));
        }
        std::process::exit(1);
    }
}
