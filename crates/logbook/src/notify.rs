//! Desktop notifications: native `org.freedesktop.Notifications` over D-Bus on
//! Linux (falling back to `notify-send` if D-Bus fails), `osascript` on macOS,
//! and daemon log output on Windows.

#[cfg(target_os = "linux")]
use std::collections::HashMap;
#[cfg(target_os = "linux")]
use std::time::Duration;

#[cfg(target_os = "linux")]
const BUS: &str = "org.freedesktop.Notifications";
#[cfg(target_os = "linux")]
const PATH: &str = "/org/freedesktop/Notifications";
#[cfg(target_os = "linux")]
const IFACE: &str = "org.freedesktop.Notifications";

/// Sends a notification without blocking the caller.
pub fn send(title: &str, body: &str, icon: &str) {
    #[cfg(target_os = "linux")]
    {
        let title = title.to_string();
        let body = body.to_string();
        let icon = icon.to_string();
        std::thread::spawn(move || send_blocking(&title, &body, &icon));
    }
    #[cfg(target_os = "macos")]
    {
        let _ = icon;
        let script = format!(
            "display notification {} with title {}",
            applescript(body),
            applescript(&format!("Logbook: {title}"))
        );
        crate::proc::detach("osascript", &["-e", &script]);
    }
    #[cfg(windows)]
    {
        let _ = icon;
        log!("{title}: {body}");
    }
}

/// Sends a notification synchronously (for CLI paths that exit right after).
pub fn send_blocking(title: &str, body: &str, icon: &str) {
    #[cfg(target_os = "linux")]
    {
        if let Err(err) = send_dbus(title, body, icon) {
            if logbook_core::paths::which("notify-send").is_some() {
                let escaped_body = body
                    .replace('&', "&amp;")
                    .replace('<', "&lt;")
                    .replace('>', "&gt;");
                let status = crate::proc::command("notify-send")
                    .args(["-a", "Logbook", "-i", icon, "--", title, &escaped_body])
                    .stdin(std::process::Stdio::null())
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .status();
                if matches!(status, Ok(s) if s.success()) {
                    return;
                }
            }
            log!("notification failed ({err}): {title}: {body}");
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        send(title, body, icon);
    }
}

#[cfg(target_os = "linux")]
fn send_dbus(title: &str, body: &str, icon: &str) -> Result<(), String> {
    let conn = zbus::block_on(
        zbus::connection::Builder::session()
            .method_timeout(Duration::from_secs(2))
            .build(),
    )
    .map_err(|e| e.to_string())?;
    let actions: Vec<&str> = Vec::new();
    let hints: HashMap<&str, zbus::Variant<'_>> = HashMap::new();
    let escaped_body = body
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;");
    let args = (
        "Logbook",
        0u32,
        icon,
        title,
        escaped_body.as_str(),
        actions,
        hints,
        -1i32,
    );
    zbus::block_on(conn.call_method(Some(BUS), PATH, Some(IFACE), "Notify", &args))
        .map_err(|e| e.to_string())?;
    Ok(())
}

/// A string literal for AppleScript.
#[cfg(target_os = "macos")]
fn applescript(s: &str) -> String {
    format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""))
}
