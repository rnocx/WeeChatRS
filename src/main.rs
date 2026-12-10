#![cfg_attr(target_os = "windows", windows_subsystem = "windows")]

mod relay;
mod ui;
#[cfg(any(target_os = "linux", test))]
mod desktop_integration;

use ui::app::WeeChatApp;

fn load_icon() -> egui::IconData {
    // macOS: padded Dock-style icon. Elsewhere: the full-bleed 256px icon; X11 taskbars may
    // ignore a 1024px (4 MB) _NET_WM_ICON.
    #[cfg(target_os = "macos")]
    let bytes = include_bytes!("../assets/icon.png");
    #[cfg(not(target_os = "macos"))]
    let bytes = include_bytes!("../assets/notification-icon.png");
    let img = image::load_from_memory(bytes)
        .expect("invalid icon")
        .into_rgba8();
    let (w, h) = img.dimensions();
    egui::IconData { rgba: img.into_raw(), width: w, height: h }
}

#[cfg(target_os = "linux")]
fn app_id() -> String {
    desktop_integration::app_id()
}
#[cfg(not(target_os = "linux"))]
fn app_id() -> String {
    "weechatrs".to_string()
}

fn main() -> eframe::Result<()> {
    if std::env::args().any(|arg|arg=="--crypto-self-test") {
        match chat_crypto::self_test::run() {
            Ok(())=>{println!("{{\"version\":\"{}\",\"otr\":true,\"signal\":true}}",env!("CARGO_PKG_VERSION"));std::process::exit(0);}
            Err(error)=>{eprintln!("Encryption self-test failed: {error}");std::process::exit(1);}
        }
    }
    // Before the async runtime starts its threads: this edits the environment.
    #[cfg(target_os = "linux")]
    desktop_integration::use_x11_on_gnome_wayland();
    run()
}

#[tokio::main]
async fn run() -> eframe::Result<()> {
    // ssh starts this binary to answer its password and passphrase prompts.
    if let Some(code) = ui::ssh_tunnel::askpass_main() {
        std::process::exit(code);
    }
    env_logger::init();

    // Before the window exists, so the compositor can match app_id to the desktop entry.
    #[cfg(target_os = "linux")]
    desktop_integration::ensure_installed();

    let icon = load_icon();

    let viewport = egui::ViewportBuilder::default()
        .with_inner_size([1024.0, 768.0])
        .with_min_inner_size([400.0, 300.0])
        .with_transparent(true)
        // Linux: Wayland app_id / X11 WM_CLASS, matched against weechatrs.desktop (or
        // the Flatpak's own entry).
        .with_app_id(app_id())
        .with_icon(icon);

    // On macOS a transparent window also makes the native titlebar see-through.
    // Extend content under it instead and let the app paint an opaque bar there.
    #[cfg(target_os = "macos")]
    let viewport = viewport
        .with_fullsize_content_view(true)
        .with_titlebar_shown(false)
        .with_title_shown(false);

    let native_options = eframe::NativeOptions {
        viewport,
        ..Default::default()
    };

    eframe::run_native(
        "WeeChatRS",
        native_options,
        Box::new(|cc| Ok(Box::new(WeeChatApp::new(cc)))),
    )
}
