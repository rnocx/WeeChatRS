//! Cross-platform desktop notifications using direct OS APIs (Option A).
//!
//! - **Linux**: zbus → `org.freedesktop.Notifications.Notify` with embedded
//!   PNG passed as `image-data` hint. No subprocess, no fallback CLI. In a
//!   Flatpak, the notification portal instead.
//! - **macOS**: `UNUserNotificationCenter` (bundled `.app` only). The banner
//!   shows the bundle icon, plus the app icon attached as an image.
//! - **Windows**: `notify-rust` toasts, sent under the app's own AppUserModelID
//!   (registered under HKCU on start) so they show "WeeChatRS" and its icon.
//!
//! Every call spawns a short-lived OS thread so we never block the UI loop, and
//! so zbus on Linux gets a clean stack outside of any tokio runtime context
//! (zbus's blocking proxy calls `block_on` which panics if invoked inside one).

#[allow(dead_code)]
pub struct Notification {
    pub app_name: String,
    pub title: String,
    pub body: String,
}

/// Fire the notification on a background thread. Errors are logged via `log::warn!`
/// and otherwise swallowed — a failed notification must never crash the app.
pub fn show(notif: Notification) {
    std::thread::spawn(move || {
        if let Err(e) = backend::deliver(&notif) {
            log::warn!("desktop notification failed: {}", e);
        }
    });
}

/// Call once at startup. Currently only used on macOS to register the bundle
/// identifier with `mac-notification-sys` so it doesn't fall back to its
/// auto-discovery path (which triggers the LaunchServices picker on some
/// macOS setups).
pub fn init() {
    backend::init();
}

/// Installed from an MSIX package (the Microsoft Store). Always false elsewhere.
pub fn is_packaged() -> bool {
    #[cfg(target_os = "windows")]
    return backend::is_packaged();
    #[cfg(not(target_os = "windows"))]
    false
}

#[cfg(target_os = "linux")]
mod backend {
    use super::Notification;
    use std::collections::HashMap;
    use zbus::blocking::Connection;
    use zbus::zvariant::{Structure, Value};

    pub fn init() {}

    /// Embedded application icon, decoded once and cached as a structured
    /// `image-data` payload ready to hand to the FDO Notifications service.
    fn icon_image_data() -> Option<(i32, i32, i32, bool, i32, i32, Vec<u8>)> {
        use std::sync::OnceLock;
        static CACHED: OnceLock<Option<(i32, i32, i32, bool, i32, i32, Vec<u8>)>> = OnceLock::new();
        CACHED.get_or_init(|| {
            let bytes: &[u8] = include_bytes!("../../assets/notification-icon.png");
            let img = image::load_from_memory(bytes).ok()?.to_rgba8();
            let (w, h) = (img.width() as i32, img.height() as i32);
            let rowstride = w * 4;
            let data = img.into_raw();
            // (width, height, rowstride, has_alpha, bits_per_sample, channels, data)
            Some((w, h, rowstride, true, 8, 4, data))
        }).clone()
    }

    /// The body as the notification service reads it: it takes markup there, so text
    /// someone else wrote must not be read as tags, and a bare `&` or `<` is invalid.
    fn markup_escaped(text: &str) -> String {
        text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
    }

    pub fn deliver(notif: &Notification) -> Result<(), String> {
        let conn = Connection::session().map_err(|e| format!("dbus session: {}", e))?;
        if std::env::var_os("FLATPAK_ID").is_some() {
            return deliver_portal(&conn, notif);
        }

        let mut hints: HashMap<&str, Value> = HashMap::new();

        // image-data: (iiibii ay) per the Desktop Notifications spec
        if let Some((w, h, rs, alpha, bps, ch, data)) = icon_image_data() {
            let s = Structure::from((w, h, rs, alpha, bps, ch, data));
            hints.insert("image-data", Value::Structure(s));
        }

        // Helps notification daemons categorise / pick a sound.
        hints.insert("category", Value::Str("im.received".into()));
        hints.insert("urgency", Value::U8(1)); // 0=low, 1=normal, 2=critical
        hints.insert("desktop-entry", Value::Str(crate::desktop_integration::app_id().into()));

        let actions: Vec<&str> = Vec::new();
        let app_icon: &str = ""; // covered by image-data hint
        let replaces_id: u32 = 0;
        let expire_timeout: i32 = -1; // server default

        conn.call_method(
            Some("org.freedesktop.Notifications"),
            "/org/freedesktop/Notifications",
            Some("org.freedesktop.Notifications"),
            "Notify",
            &(
                notif.app_name.as_str(),
                replaces_id,
                app_icon,
                notif.title.as_str(),
                markup_escaped(&notif.body).as_str(),
                actions,
                hints,
                expire_timeout,
            ),
        ).map_err(|e| format!("Notify call: {}", e))?;
        Ok(())
    }

    /// In a Flatpak, through the notification portal: the sandbox can't reach the
    /// notification service, and the portal shows the app's name and icon itself.
    fn deliver_portal(conn: &Connection, notif: &Notification) -> Result<(), String> {
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT_ID: AtomicU64 = AtomicU64::new(0);
        // A notification replaces an earlier one with the same id; each is its own.
        let id = format!("message-{}", NEXT_ID.fetch_add(1, Ordering::Relaxed));
        let mut fields: HashMap<&str, Value> = HashMap::new();
        fields.insert("title", Value::Str(notif.title.as_str().into()));
        fields.insert("body", Value::Str(notif.body.as_str().into()));
        fields.insert("priority", Value::Str("normal".into()));
        conn.call_method(
            Some("org.freedesktop.portal.Desktop"),
            "/org/freedesktop/portal/desktop",
            Some("org.freedesktop.portal.Notification"),
            "AddNotification",
            &(id.as_str(), fields),
        ).map_err(|e| format!("AddNotification call: {}", e))?;
        Ok(())
    }
}

#[cfg(target_os = "macos")]
mod backend {
    use super::Notification;
    use block2::RcBlock;
    use objc2::rc::Retained;
    use objc2::runtime::{Bool, ProtocolObject};
    use objc2::{define_class, msg_send, AnyThread};
    use objc2_foundation::{NSArray, NSError, NSObject, NSObjectProtocol, NSString, NSURL};
    use objc2_user_notifications::{
        UNAuthorizationOptions, UNMutableNotificationContent, UNNotificationAttachment,
        UNNotification, UNNotificationPresentationOptions,
        UNNotificationRequest, UNUserNotificationCenter,
        UNUserNotificationCenterDelegate,
    };

    const ICON_PNG: &[u8] = include_bytes!("../../assets/notification-icon.png");

    /// The banner's left-hand icon is always the bundle icon (which macOS caches
    /// aggressively); attaching the app icon as well shows it in the banner body.
    /// The system *moves* attachment files into its own store, so each
    /// notification needs a fresh copy.
    fn icon_attachment(id: &str) -> Option<Retained<UNNotificationAttachment>> {
        let path = std::env::temp_dir().join(format!("{id}.png"));
        std::fs::write(&path, ICON_PNG).ok()?;
        let url = NSURL::fileURLWithPath(&NSString::from_str(&path.to_string_lossy()));
        let attachment = unsafe {
            UNNotificationAttachment::attachmentWithIdentifier_URL_options_error(
                &NSString::from_str("icon"),
                &url,
                None,
            )
        };
        match attachment {
            Ok(a) => Some(a),
            Err(e) => {
                log::warn!("notification icon attachment: {:?}", e);
                let _ = std::fs::remove_file(&path);
                None
            }
        }
    }

    /// Returns true only when running inside a proper `.app` bundle.
    /// `UNUserNotificationCenter::currentNotificationCenter()` crashes
    /// (bundleProxyForCurrentProcess is nil) when there is no bundle.
    fn in_app_bundle() -> bool {
        std::env::current_exe()
            .map(|p| p.to_string_lossy().contains(".app/Contents/MacOS/"))
            .unwrap_or(false)
    }

    // Delegate that tells macOS to show banners even when the app is in the
    // foreground. Without this the OS only bounces the dock icon.
    define_class!(
        #[unsafe(super(NSObject))]
        #[name = "WeeChatRSNotifDelegate"]
        struct NotifDelegate;

        unsafe impl NSObjectProtocol for NotifDelegate {}

        unsafe impl UNUserNotificationCenterDelegate for NotifDelegate {
            #[unsafe(method(userNotificationCenter:willPresentNotification:withCompletionHandler:))]
            fn will_present(
                &self,
                _center: &UNUserNotificationCenter,
                _notification: &UNNotification,
                completion_handler: &block2::DynBlock<dyn Fn(UNNotificationPresentationOptions)>,
            ) {
                completion_handler.call((
                    UNNotificationPresentationOptions::Banner
                        | UNNotificationPresentationOptions::Sound,
                ));
            }
        }
    );

    impl NotifDelegate {
        fn new() -> Retained<Self> {
            let this = Self::alloc();
            unsafe { msg_send![this, init] }
        }
    }

    pub fn init() {
        if !in_app_bundle() {
            return;
        }

        let center = UNUserNotificationCenter::currentNotificationCenter();

        // Install delegate so foreground notifications show as banners.
        // Leaked intentionally — delegate must live for the process lifetime.
        let delegate = NotifDelegate::new();
        let delegate_obj = ProtocolObject::from_retained(delegate);
        center.setDelegate(Some(&*delegate_obj));
        std::mem::forget(delegate_obj);

        // Request permission (macOS shows the prompt only once; subsequent
        // calls are no-ops if already authorized or denied).
        let options = UNAuthorizationOptions::Alert | UNAuthorizationOptions::Sound;
        let handler = RcBlock::new(|granted: Bool, error: *mut NSError| {
            if !granted.as_bool() {
                log::warn!("macOS notification permission not granted");
            }
            if !error.is_null() {
                log::warn!("macOS notification permission error: {:?}", unsafe { &*error });
            }
        });
        center.requestAuthorizationWithOptions_completionHandler(options, &handler);
    }

    pub fn deliver(notif: &Notification) -> Result<(), String> {
        if !in_app_bundle() {
            return Ok(());
        }

        let center = UNUserNotificationCenter::currentNotificationCenter();

        let content = UNMutableNotificationContent::new();
        content.setTitle(&NSString::from_str(&notif.title));
        content.setBody(&NSString::from_str(&notif.body));

        // Unique id per notification so they stack rather than replace.
        let ts = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let id_str = format!("weechat-{}", ts);
        let id = NSString::from_str(&id_str);

        if let Some(attachment) = icon_attachment(&id_str) {
            content.setAttachments(&NSArray::from_slice(&[&*attachment]));
        }

        let request = UNNotificationRequest::requestWithIdentifier_content_trigger(
            &id,
            &content,
            None,
        );

        center.addNotificationRequest_withCompletionHandler(&request, None);
        Ok(())
    }
}

#[cfg(target_os = "windows")]
mod backend {
    use super::Notification;
    use std::sync::OnceLock;

    /// AppUserModelID the toasts are sent under. Windows names a toast after its
    /// AUMID; without one, notify-rust falls back to PowerShell's.
    const APP_ID: &str = "com.github.rnocx.weechat-gui";

    /// The app's id in packaging/msix/AppxManifest.xml.
    const PACKAGE_APP: &str = "WeeChatRS";

    pub fn init() {
        if packaged_app_id().is_none() {
            register_app_id();
        }
    }

    pub fn is_packaged() -> bool {
        packaged_app_id().is_some()
    }

    /// Installed from an MSIX package (the Microsoft Store), Windows knows the app by
    /// the package's AUMID, with the name and icon from its manifest.
    fn packaged_app_id() -> Option<&'static str> {
        static PACKAGED: OnceLock<Option<String>> = OnceLock::new();
        PACKAGED.get_or_init(|| {
            use windows::core::PWSTR;
            use windows::Win32::Foundation::ERROR_SUCCESS;
            use windows::Win32::Storage::Packaging::Appx::GetCurrentPackageFamilyName;
            let mut len = 0u32;
            // Fails with APPMODEL_ERROR_NO_PACKAGE when not packaged, and otherwise
            // gives the length the name needs.
            let _ = unsafe { GetCurrentPackageFamilyName(&mut len, PWSTR::null()) };
            if len == 0 {
                return None;
            }
            let mut name = vec![0u16; len as usize];
            if unsafe { GetCurrentPackageFamilyName(&mut len, PWSTR(name.as_mut_ptr())) } != ERROR_SUCCESS {
                return None;
            }
            let name = String::from_utf16_lossy(&name[..(len as usize).saturating_sub(1)]);
            Some(format!("{}!{}", name, PACKAGE_APP))
        }).as_deref()
    }

    /// Give APP_ID a display name and icon under HKCU, which is how an app that
    /// has no Start-menu shortcut makes Windows show its own name on toasts.
    fn register_app_id() {
        use windows::core::{HSTRING, PCWSTR};
        use windows::Win32::System::Registry::{RegSetKeyValueW, HKEY_CURRENT_USER, REG_SZ};

        let key = HSTRING::from(format!(r"Software\Classes\AppUserModelId\{}", APP_ID));
        let mut values = vec![("DisplayName", "WeeChatRS".to_string())];
        if let Some(icon) = icon_path() {
            values.push(("IconUri", icon.to_string()));
        }
        for (name, value) in values {
            let data: Vec<u16> = value.encode_utf16().chain(std::iter::once(0)).collect();
            let name = HSTRING::from(name);
            let err = unsafe {
                RegSetKeyValueW(
                    HKEY_CURRENT_USER,
                    PCWSTR(key.as_ptr()),
                    PCWSTR(name.as_ptr()),
                    REG_SZ.0,
                    Some(data.as_ptr().cast()),
                    (data.len() * 2) as u32,
                )
            };
            if err.is_err() {
                log::warn!("notify: could not register {} {}: {:?}", APP_ID, name, err);
            }
        }
    }

    /// The icon as a PNG file, for the toast image and the registered IconUri. Kept
    /// in %LOCALAPPDATA% rather than the temp folder, which cleanup tools empty.
    fn icon_path() -> Option<&'static str> {
        static ICON_PATH: OnceLock<Option<String>> = OnceLock::new();
        ICON_PATH.get_or_init(|| {
            let bytes: &[u8] = include_bytes!("../../assets/notification-icon.png");
            let dir = std::env::var_os("LOCALAPPDATA")
                .map(|d| std::path::PathBuf::from(d).join("WeeChatRS"))
                .unwrap_or_else(std::env::temp_dir);
            std::fs::create_dir_all(&dir).ok()?;
            let path = dir.join("notification-icon.png");
            std::fs::write(&path, bytes).ok()?;
            Some(path.to_string_lossy().into_owned())
        }).as_deref()
    }

    pub fn deliver(notif: &Notification) -> Result<(), String> {
        let mut n = notify_rust::Notification::new();
        n.summary(&notif.title)
            .body(&notif.body)
            .appname(&notif.app_name)
            .app_id(packaged_app_id().unwrap_or(APP_ID));
        if let Some(p) = icon_path() {
            n.icon(p);
        }
        n.show().map_err(|e| format!("notify_rust: {}", e))?;
        Ok(())
    }
}
