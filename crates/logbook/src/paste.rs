//! Native Wayland paste chord via `zwp-virtual-keyboard-v1`, with `wtype`
//! fallback when the protocol is unavailable.

use crate::proc;
use anyhow::{anyhow, Result};
use logbook_core::paths;
use std::io::Write;
use std::os::fd::{AsFd, FromRawFd, OwnedFd};
use std::process::Stdio;
use std::time::{Duration, Instant};
use wayland_client::protocol::{wl_keyboard, wl_registry, wl_seat};
use wayland_client::{Connection, Dispatch, QueueHandle};
use wayland_protocols_misc::zwp_virtual_keyboard_v1::client::{
    zwp_virtual_keyboard_manager_v1::ZwpVirtualKeyboardManagerV1,
    zwp_virtual_keyboard_v1::ZwpVirtualKeyboardV1,
};

const KEY_LEFTCTRL: u32 = 29;
const KEY_LEFTSHIFT: u32 = 42;
const KEY_V: u32 = 47;
const MOD_SHIFT: u32 = 0x01;
const MOD_CTRL: u32 = 0x04;

/// Minimal valid XKB keymap covering Left Ctrl, Left Shift, and `v`/`V`.
const MINIMAL_KEYMAP: &[u8] = b"xkb_keymap {\n\
xkb_keycodes \"(unnamed)\" {\n\
    minimum = 8;\n\
    maximum = 255;\n\
    <LCTL> = 37;\n\
    <LFSH> = 50;\n\
    <AB04> = 55;\n\
};\n\
xkb_types \"(unnamed)\" {\n\
    type \"TWO_LEVEL\" {\n\
        modifiers = Shift;\n\
        map[Shift] = Level2;\n\
        level_name[Level1] = \"Base\";\n\
        level_name[Level2] = \"Shift\";\n\
    };\n\
    type \"ONE_LEVEL\" {\n\
        modifiers = None;\n\
        level_name[Level1] = \"Base\";\n\
    };\n\
};\n\
xkb_compatibility \"(unnamed)\" {\n\
    interpret Any+AnyOf(all) { action = SetMods(modifiers=modMapMods); };\n\
};\n\
xkb_symbols \"(unnamed)\" {\n\
    key <LCTL> { type = \"ONE_LEVEL\", [ Control_L ] };\n\
    key <LFSH> { type = \"ONE_LEVEL\", [ Shift_L ] };\n\
    key <AB04> { type = \"TWO_LEVEL\", [ v, V ] };\n\
    modifier_map Control { <LCTL> };\n\
    modifier_map Shift { <LFSH> };\n\
};\n\
};\n\0";

/// Returns true when `app_id` matches any configured terminal class
/// (case-insensitive, trimmed).
pub fn is_terminal_class(app_id: &str, terminal_classes: &[String]) -> bool {
    let want = app_id.trim();
    if want.is_empty() {
        return false;
    }
    terminal_classes.iter().any(|c| {
        let c = c.trim();
        !c.is_empty() && c.eq_ignore_ascii_case(want)
    })
}

/// Returns the focused window's app ID via `bar-anchor`, if known.
pub fn focused_app() -> Option<String> {
    let win = bar_anchor::active_window().ok().flatten()?;
    let id = win.app_id.trim();
    if !id.is_empty() {
        return Some(id.to_string());
    }
    let init = win.initial_app_id.trim();
    (!init.is_empty()).then(|| init.to_string())
}

enum PasteErr {
    Unavailable(anyhow::Error),
    SendFailed(anyhow::Error),
}

/// Emits `Ctrl+Shift+V` (for terminals) or `Ctrl+V` using
/// `zwp-virtual-keyboard-v1`, falling back to `wtype` only if the virtual
/// keyboard failed before any key event was emitted.
pub fn paste_chord(terminal: bool) -> Result<()> {
    match virtual_keyboard_paste(terminal) {
        Ok(()) => Ok(()),
        Err(PasteErr::SendFailed(err)) => Err(err),
        Err(PasteErr::Unavailable(err)) => {
            if paths::which("wtype").is_some() {
                let args: &[&str] = if terminal {
                    &[
                        "-M", "ctrl", "-M", "shift", "-k", "v", "-m", "shift", "-m", "ctrl",
                    ]
                } else {
                    &["-M", "ctrl", "-k", "v", "-m", "ctrl"]
                };
                let status = proc::command("wtype")
                    .args(args)
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status()
                    .map_err(|e| anyhow!("virtual keyboard failed ({err}); wtype failed: {e}"))?;
                if status.success() {
                    return Ok(());
                }
                return Err(anyhow!(
                    "virtual keyboard failed ({err}); wtype exited with {status}"
                ));
            }
            Err(err)
        }
    }
}

#[derive(Default)]
struct VkState {
    seat: Option<wl_seat::WlSeat>,
    mgr: Option<ZwpVirtualKeyboardManagerV1>,
}

impl Dispatch<wl_registry::WlRegistry, ()> for VkState {
    fn event(
        state: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _data: &(),
        _conn: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::Global {
            name, interface, ..
        } = event
        {
            match interface.as_str() {
                "wl_seat" if state.seat.is_none() => {
                    state.seat = Some(registry.bind::<wl_seat::WlSeat, _, _>(name, 1, qh, ()));
                }
                "zwp_virtual_keyboard_manager_v1" if state.mgr.is_none() => {
                    state.mgr =
                        Some(registry.bind::<ZwpVirtualKeyboardManagerV1, _, _>(name, 1, qh, ()));
                }
                _ => {}
            }
        }
    }
}

impl Dispatch<wl_seat::WlSeat, ()> for VkState {
    fn event(
        _state: &mut Self,
        _proxy: &wl_seat::WlSeat,
        _event: wl_seat::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<ZwpVirtualKeyboardManagerV1, ()> for VkState {
    fn event(
        _state: &mut Self,
        _proxy: &ZwpVirtualKeyboardManagerV1,
        _event: wayland_protocols_misc::zwp_virtual_keyboard_v1::client::zwp_virtual_keyboard_manager_v1::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<ZwpVirtualKeyboardV1, ()> for VkState {
    fn event(
        _state: &mut Self,
        _proxy: &ZwpVirtualKeyboardV1,
        _event: wayland_protocols_misc::zwp_virtual_keyboard_v1::client::zwp_virtual_keyboard_v1::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
    }
}

fn keymap_memfd() -> Result<OwnedFd> {
    let raw = unsafe { libc::memfd_create(c"logbook-keymap".as_ptr(), libc::MFD_CLOEXEC) };
    if raw < 0 {
        return Err(anyhow!(
            "memfd_create failed: {}",
            std::io::Error::last_os_error()
        ));
    }
    // SAFETY: memfd_create returned a valid owned descriptor.
    let owned = unsafe { OwnedFd::from_raw_fd(raw) };
    let mut file = std::fs::File::from(owned);
    file.write_all(MINIMAL_KEYMAP)?;
    use std::io::{Seek, SeekFrom};
    file.seek(SeekFrom::Start(0))?;
    Ok(OwnedFd::from(file))
}

fn virtual_keyboard_paste(terminal: bool) -> std::result::Result<(), PasteErr> {
    struct VkGuard<'a> {
        vk: &'a ZwpVirtualKeyboardV1,
        conn: &'a Connection,
        terminal: bool,
        keys_sent: bool,
        start: Instant,
    }
    impl Drop for VkGuard<'_> {
        fn drop(&mut self) {
            if self.keys_sent {
                let t = self.start.elapsed().as_millis() as u32;
                self.vk.key(t, KEY_V, 0);
                if self.terminal {
                    self.vk.key(t, KEY_LEFTSHIFT, 0);
                }
                self.vk.key(t, KEY_LEFTCTRL, 0);
                self.vk.modifiers(0, 0, 0, 0);
            }
            self.vk.destroy();
            let _ = self.conn.flush();
        }
    }

    let conn = Connection::connect_to_env()
        .map_err(|e| PasteErr::Unavailable(anyhow!("cannot connect to Wayland: {e}")))?;
    let display = conn.display();
    let mut eq = conn.new_event_queue::<VkState>();
    let qh = eq.handle();
    let mut state = VkState::default();
    let _registry = display.get_registry(&qh, ());
    eq.roundtrip(&mut state)
        .map_err(|e| PasteErr::Unavailable(anyhow!("Wayland registry roundtrip failed: {e}")))?;
    let seat = state
        .seat
        .clone()
        .ok_or_else(|| PasteErr::Unavailable(anyhow!("Wayland compositor has no wl_seat")))?;
    let mgr = state.mgr.clone().ok_or_else(|| {
        PasteErr::Unavailable(anyhow!("Wayland compositor lacks zwp-virtual-keyboard-v1"))
    })?;
    let vk = mgr.create_virtual_keyboard(&seat, &qh, ());
    let start = Instant::now();
    let mut guard = VkGuard {
        vk: &vk,
        conn: &conn,
        terminal,
        keys_sent: false,
        start,
    };
    let fd = keymap_memfd().map_err(PasteErr::Unavailable)?;
    vk.keymap(
        wl_keyboard::KeymapFormat::XkbV1 as u32,
        fd.as_fd(),
        MINIMAL_KEYMAP.len() as u32,
    );
    eq.roundtrip(&mut state).map_err(|e| {
        PasteErr::Unavailable(anyhow!("virtual keyboard keymap roundtrip failed: {e}"))
    })?;

    let now_ms = || start.elapsed().as_millis() as u32;
    let mods = if terminal {
        MOD_CTRL | MOD_SHIFT
    } else {
        MOD_CTRL
    };

    guard.keys_sent = true;
    vk.key(now_ms(), KEY_LEFTCTRL, 1);
    if terminal {
        vk.key(now_ms(), KEY_LEFTSHIFT, 1);
    }
    vk.modifiers(mods, 0, 0, 0);
    vk.key(now_ms(), KEY_V, 1);
    eq.roundtrip(&mut state).map_err(|e| {
        PasteErr::SendFailed(anyhow!("virtual keyboard press roundtrip failed: {e}"))
    })?;
    std::thread::sleep(Duration::from_millis(10));

    guard.keys_sent = false;
    vk.key(now_ms(), KEY_V, 0);
    if terminal {
        vk.key(now_ms(), KEY_LEFTSHIFT, 0);
    }
    vk.key(now_ms(), KEY_LEFTCTRL, 0);
    vk.modifiers(0, 0, 0, 0);
    eq.roundtrip(&mut state).map_err(|e| {
        PasteErr::SendFailed(anyhow!("virtual keyboard release roundtrip failed: {e}"))
    })?;
    // Give the compositor time to deliver the chord before destroying the
    // virtual keyboard device.
    std::thread::sleep(Duration::from_millis(20));
    drop(guard);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_terminal_classes_case_insensitively() {
        let classes = vec![
            "kitty".into(),
            "Alacritty".into(),
            "com.mitchellh.ghostty".into(),
        ];
        assert!(is_terminal_class("kitty", &classes));
        assert!(is_terminal_class("KITTY", &classes));
        assert!(is_terminal_class("alacritty", &classes));
        assert!(is_terminal_class(" com.mitchellh.ghostty ", &classes));
        assert!(!is_terminal_class("firefox", &classes));
        assert!(!is_terminal_class("", &classes));
    }
}
