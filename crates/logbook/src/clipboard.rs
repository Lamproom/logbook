//! Native Wayland clipboard owner using `ext-data-control-v1` with
//! `wlr-data-control-v1` fallback.
//!
//! Runs lazily inside `logbook daemon`: connects only when text is first copied
//! so headless daemons without `WAYLAND_DISPLAY` start cleanly.

use anyhow::{anyhow, Result};
use std::os::fd::{AsRawFd, OwnedFd};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;
use std::time::{Duration, Instant};
use wayland_client::protocol::{wl_registry, wl_seat};
use wayland_client::{Connection, Dispatch, EventQueue, Proxy, QueueHandle};
use wayland_protocols::ext::data_control::v1::client::{
    ext_data_control_device_v1::{self, ExtDataControlDeviceV1},
    ext_data_control_manager_v1::ExtDataControlManagerV1,
    ext_data_control_offer_v1::ExtDataControlOfferV1,
    ext_data_control_source_v1::{self, ExtDataControlSourceV1},
};
use wayland_protocols_wlr::data_control::v1::client::{
    zwlr_data_control_device_v1::{self, ZwlrDataControlDeviceV1},
    zwlr_data_control_manager_v1::ZwlrDataControlManagerV1,
    zwlr_data_control_offer_v1::ZwlrDataControlOfferV1,
    zwlr_data_control_source_v1::{self, ZwlrDataControlSourceV1},
};

const MIME_TYPES: &[&str] = &["text/plain;charset=utf-8", "text/plain", "UTF8_STRING"];
/// What password managers offer beside a secret. Clipboard histories
/// (Concourse, Klipper, cliphist) read it and keep nothing.
const HINT_MIME: &str = "x-kde-passwordManagerHint";
const SEND_TIMEOUT: Duration = Duration::from_secs(2);
const SET_TIMEOUT: Duration = Duration::from_secs(5);

struct EventFd(i32);

impl EventFd {
    fn new() -> Option<EventFd> {
        let fd = unsafe { libc::eventfd(0, libc::EFD_NONBLOCK | libc::EFD_CLOEXEC) };
        (fd >= 0).then_some(EventFd(fd))
    }

    fn signal(&self) {
        let one: u64 = 1;
        unsafe {
            let _ = libc::write(self.0, (&one as *const u64).cast(), 8);
        }
    }

    fn drain(&self) {
        let mut buf: u64 = 0;
        loop {
            let n = unsafe { libc::read(self.0, (&mut buf as *mut u64).cast(), 8) };
            if n <= 0 {
                break;
            }
        }
    }
}

impl Drop for EventFd {
    fn drop(&mut self) {
        unsafe {
            libc::close(self.0);
        }
    }
}

/// What the selection holds.
struct Payload {
    bytes: Vec<u8>,
    /// Not for a clipboard history to keep.
    private: bool,
}

impl Payload {
    fn mimes(&self) -> impl Iterator<Item = &'static str> {
        let hint = self.private.then_some(HINT_MIME);
        MIME_TYPES.iter().copied().chain(hint)
    }

    fn of(&self, mime: &str) -> &[u8] {
        if mime == HINT_MIME {
            b"secret"
        } else {
            &self.bytes
        }
    }
}

enum Cmd {
    Set {
        payload: Arc<Payload>,
        reply: Sender<Result<()>>,
    },
}

/// Handle to the daemon's clipboard-owner thread.
#[derive(Clone)]
pub struct Clipboard {
    tx: Option<Sender<Cmd>>,
    wake: Option<Arc<EventFd>>,
}

impl Clipboard {
    pub fn start() -> Clipboard {
        let Some(wake) = EventFd::new() else {
            log!(
                "clipboard: eventfd failed: {}",
                std::io::Error::last_os_error()
            );
            return Clipboard {
                tx: None,
                wake: None,
            };
        };
        let wake = Arc::new(wake);
        let wake_thread = Arc::clone(&wake);
        let (tx, rx) = mpsc::channel::<Cmd>();
        let spawned = std::thread::Builder::new()
            .name("logbook-clipboard".into())
            .spawn(move || worker(rx, wake_thread));
        if let Err(e) = spawned {
            log!("clipboard: cannot start owner thread: {e}");
            return Clipboard {
                tx: None,
                wake: None,
            };
        }
        Clipboard {
            tx: Some(tx),
            wake: Some(wake),
        }
    }

    /// Puts text on the clipboard. `private` asks clipboard histories not to
    /// keep it.
    pub fn set(&self, bytes: Vec<u8>, private: bool) -> Result<()> {
        let (Some(tx), Some(wake)) = (&self.tx, &self.wake) else {
            return Err(anyhow!("clipboard thread is unavailable"));
        };
        let (rtx, rrx) = mpsc::channel();
        let payload = Arc::new(Payload { bytes, private });
        tx.send(Cmd::Set {
            payload,
            reply: rtx,
        })
        .map_err(|_| anyhow!("clipboard thread stopped"))?;
        wake.signal();
        rrx.recv_timeout(SET_TIMEOUT)
            .map_err(|_| anyhow!("clipboard timed out"))?
    }
}

/// Probes which Wayland data-control protocol this compositor exposes.
pub fn probe() -> Option<&'static str> {
    let conn = Connection::connect_to_env().ok()?;
    let display = conn.display();
    let mut eq = conn.new_event_queue::<ProbeState>();
    let qh = eq.handle();
    let mut state = ProbeState::default();
    let _registry = display.get_registry(&qh, ());
    eq.roundtrip(&mut state).ok()?;
    if !state.has_seat {
        return None;
    }
    if state.has_ext {
        Some("ext-data-control-v1")
    } else if state.has_wlr {
        Some("wlr-data-control-v1")
    } else {
        None
    }
}

#[derive(Default)]
struct ProbeState {
    has_seat: bool,
    has_ext: bool,
    has_wlr: bool,
}

impl Dispatch<wl_registry::WlRegistry, ()> for ProbeState {
    fn event(
        state: &mut Self,
        _proxy: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::Global { interface, .. } = event {
            match interface.as_str() {
                "wl_seat" => state.has_seat = true,
                "ext_data_control_manager_v1" => state.has_ext = true,
                "zwlr_data_control_manager_v1" => state.has_wlr = true,
                _ => {}
            }
        }
    }
}

enum SourceHandle {
    Ext(ExtDataControlSourceV1),
    Wlr(ZwlrDataControlSourceV1),
}

enum DeviceHandle {
    Ext {
        mgr: ExtDataControlManagerV1,
        dev: ExtDataControlDeviceV1,
    },
    Wlr {
        mgr: ZwlrDataControlManagerV1,
        dev: ZwlrDataControlDeviceV1,
    },
}

struct ClipState {
    seat: Option<wl_seat::WlSeat>,
    ext_mgr: Option<ExtDataControlManagerV1>,
    wlr_mgr: Option<ZwlrDataControlManagerV1>,
    device: Option<DeviceHandle>,
    active_source: Option<SourceHandle>,
    finished: bool,
}

impl ClipState {
    fn new() -> Self {
        Self {
            seat: None,
            ext_mgr: None,
            wlr_mgr: None,
            device: None,
            active_source: None,
            finished: false,
        }
    }

    fn set_selection(&mut self, data: Arc<Payload>, qh: &QueueHandle<Self>) -> Result<()> {
        let Some(dev) = &self.device else {
            return Err(anyhow!("no Wayland data-control device"));
        };
        let new_src = match dev {
            DeviceHandle::Ext { mgr, dev } => {
                let src = mgr.create_data_source(qh, Arc::clone(&data));
                for mime in data.mimes() {
                    src.offer(mime.to_string());
                }
                dev.set_selection(Some(&src));
                SourceHandle::Ext(src)
            }
            DeviceHandle::Wlr { mgr, dev } => {
                let src = mgr.create_data_source(qh, Arc::clone(&data));
                for mime in data.mimes() {
                    src.offer(mime.to_string());
                }
                dev.set_selection(Some(&src));
                SourceHandle::Wlr(src)
            }
        };
        if let Some(old) = self.active_source.replace(new_src) {
            match old {
                SourceHandle::Ext(s) => s.destroy(),
                SourceHandle::Wlr(s) => s.destroy(),
            }
        }
        Ok(())
    }
}

impl Dispatch<wl_registry::WlRegistry, ()> for ClipState {
    fn event(
        state: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _data: &(),
        _conn: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::Global {
            name,
            interface,
            version,
        } = event
        {
            match interface.as_str() {
                "wl_seat" if state.seat.is_none() => {
                    state.seat = Some(registry.bind::<wl_seat::WlSeat, _, _>(name, 1, qh, ()));
                }
                "ext_data_control_manager_v1" if state.ext_mgr.is_none() => {
                    state.ext_mgr =
                        Some(registry.bind::<ExtDataControlManagerV1, _, _>(name, 1, qh, ()));
                }
                "zwlr_data_control_manager_v1" if state.wlr_mgr.is_none() => {
                    let v = version.clamp(1, 2);
                    state.wlr_mgr =
                        Some(registry.bind::<ZwlrDataControlManagerV1, _, _>(name, v, qh, ()));
                }
                _ => {}
            }
        }
    }
}

impl Dispatch<wl_seat::WlSeat, ()> for ClipState {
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

impl Dispatch<ExtDataControlManagerV1, ()> for ClipState {
    fn event(
        _state: &mut Self,
        _proxy: &ExtDataControlManagerV1,
        _event: wayland_protocols::ext::data_control::v1::client::ext_data_control_manager_v1::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<ExtDataControlDeviceV1, ()> for ClipState {
    fn event(
        state: &mut Self,
        _proxy: &ExtDataControlDeviceV1,
        event: ext_data_control_device_v1::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        match event {
            ext_data_control_device_v1::Event::Selection { id: Some(offer) }
            | ext_data_control_device_v1::Event::PrimarySelection { id: Some(offer) } => {
                offer.destroy();
            }
            ext_data_control_device_v1::Event::Finished => {
                state.finished = true;
            }
            _ => {}
        }
    }

    wayland_client::event_created_child!(ClipState, ExtDataControlDeviceV1, [
        ext_data_control_device_v1::EVT_DATA_OFFER_OPCODE => (ExtDataControlOfferV1, ()),
    ]);
}

impl Dispatch<ExtDataControlOfferV1, ()> for ClipState {
    fn event(
        _state: &mut Self,
        _proxy: &ExtDataControlOfferV1,
        _event: wayland_protocols::ext::data_control::v1::client::ext_data_control_offer_v1::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<ExtDataControlSourceV1, Arc<Payload>> for ClipState {
    fn event(
        state: &mut Self,
        proxy: &ExtDataControlSourceV1,
        event: ext_data_control_source_v1::Event,
        data: &Arc<Payload>,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        match event {
            ext_data_control_source_v1::Event::Send { fd, mime_type } => {
                let payload = Arc::clone(data);
                std::thread::spawn(move || write_selection(fd, payload.of(&mime_type)));
            }
            ext_data_control_source_v1::Event::Cancelled => {
                if matches!(&state.active_source, Some(SourceHandle::Ext(s)) if s.id() == proxy.id())
                {
                    state.active_source = None;
                }
                proxy.destroy();
            }
            _ => {}
        }
    }
}

impl Dispatch<ZwlrDataControlManagerV1, ()> for ClipState {
    fn event(
        _state: &mut Self,
        _proxy: &ZwlrDataControlManagerV1,
        _event: wayland_protocols_wlr::data_control::v1::client::zwlr_data_control_manager_v1::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<ZwlrDataControlDeviceV1, ()> for ClipState {
    fn event(
        state: &mut Self,
        _proxy: &ZwlrDataControlDeviceV1,
        event: zwlr_data_control_device_v1::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        match event {
            zwlr_data_control_device_v1::Event::Selection { id: Some(offer) }
            | zwlr_data_control_device_v1::Event::PrimarySelection { id: Some(offer) } => {
                offer.destroy();
            }
            zwlr_data_control_device_v1::Event::Finished => {
                state.finished = true;
            }
            _ => {}
        }
    }

    wayland_client::event_created_child!(ClipState, ZwlrDataControlDeviceV1, [
        zwlr_data_control_device_v1::EVT_DATA_OFFER_OPCODE => (ZwlrDataControlOfferV1, ()),
    ]);
}

impl Dispatch<ZwlrDataControlOfferV1, ()> for ClipState {
    fn event(
        _state: &mut Self,
        _proxy: &ZwlrDataControlOfferV1,
        _event: wayland_protocols_wlr::data_control::v1::client::zwlr_data_control_offer_v1::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<ZwlrDataControlSourceV1, Arc<Payload>> for ClipState {
    fn event(
        state: &mut Self,
        proxy: &ZwlrDataControlSourceV1,
        event: zwlr_data_control_source_v1::Event,
        data: &Arc<Payload>,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        match event {
            zwlr_data_control_source_v1::Event::Send { fd, mime_type } => {
                let payload = Arc::clone(data);
                std::thread::spawn(move || write_selection(fd, payload.of(&mime_type)));
            }
            zwlr_data_control_source_v1::Event::Cancelled => {
                if matches!(&state.active_source, Some(SourceHandle::Wlr(s)) if s.id() == proxy.id())
                {
                    state.active_source = None;
                }
                proxy.destroy();
            }
            _ => {}
        }
    }
}

/// Writes selection bytes to the compositor-provided pipe fd with a deadline,
/// ignoring EPIPE/ECONNRESET when a client closes early.
fn write_selection(fd: OwnedFd, bytes: &[u8]) {
    let raw = fd.as_raw_fd();
    unsafe {
        let flags = libc::fcntl(raw, libc::F_GETFL);
        if flags >= 0 {
            libc::fcntl(raw, libc::F_SETFL, flags | libc::O_NONBLOCK);
        }
    }
    let mut deadline = Instant::now() + SEND_TIMEOUT;
    let mut written = 0usize;
    while written < bytes.len() {
        let rem = deadline.saturating_duration_since(Instant::now());
        if rem.is_zero() {
            return;
        }
        let n =
            unsafe { libc::write(raw, bytes[written..].as_ptr().cast(), bytes.len() - written) };
        if n > 0 {
            written += n as usize;
            // Reset idle deadline whenever forward progress is made.
            deadline = Instant::now() + SEND_TIMEOUT;
            continue;
        }
        if n == 0 {
            return;
        }
        let err = std::io::Error::last_os_error();
        if err.kind() == std::io::ErrorKind::Interrupted {
            continue;
        }
        if err.kind() == std::io::ErrorKind::WouldBlock {
            let mut pfd = libc::pollfd {
                fd: raw,
                events: libc::POLLOUT,
                revents: 0,
            };
            let timeout_ms = rem.as_millis().clamp(1, i32::MAX as u128) as i32;
            let pr = unsafe { libc::poll(&mut pfd, 1, timeout_ms) };
            if pr <= 0 || (pfd.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0) {
                return;
            }
            continue;
        }
        // EPIPE, ECONNRESET, or other peer disconnect.
        return;
    }
}

struct ActiveConn {
    event_queue: EventQueue<ClipState>,
    state: ClipState,
}

fn connect() -> Result<ActiveConn> {
    let conn =
        Connection::connect_to_env().map_err(|e| anyhow!("cannot connect to Wayland: {e}"))?;
    let display = conn.display();
    let mut event_queue = conn.new_event_queue::<ClipState>();
    let qh = event_queue.handle();
    let mut state = ClipState::new();
    let _registry = display.get_registry(&qh, ());
    event_queue
        .roundtrip(&mut state)
        .map_err(|e| anyhow!("Wayland registry roundtrip failed: {e}"))?;
    let seat = state
        .seat
        .clone()
        .ok_or_else(|| anyhow!("Wayland compositor has no wl_seat"))?;
    let device = if let Some(mgr) = state.ext_mgr.clone() {
        let dev = mgr.get_data_device(&seat, &qh, ());
        DeviceHandle::Ext { mgr, dev }
    } else if let Some(mgr) = state.wlr_mgr.clone() {
        let dev = mgr.get_data_device(&seat, &qh, ());
        DeviceHandle::Wlr { mgr, dev }
    } else {
        return Err(anyhow!(
            "Wayland compositor lacks ext-data-control-v1 and wlr-data-control-v1"
        ));
    };
    state.device = Some(device);
    event_queue
        .roundtrip(&mut state)
        .map_err(|e| anyhow!("Wayland data-control roundtrip failed: {e}"))?;
    Ok(ActiveConn { event_queue, state })
}

fn apply_set(active: &mut Option<ActiveConn>, payload: Arc<Payload>) -> Result<()> {
    for attempt in 0..2 {
        if active.is_none() {
            *active = Some(connect()?);
        }
        let Some(conn) = active.as_mut() else {
            continue;
        };
        let qh = conn.event_queue.handle();
        let res = conn
            .state
            .set_selection(Arc::clone(&payload), &qh)
            .and_then(|()| {
                conn.event_queue
                    .roundtrip(&mut conn.state)
                    .map(|_| ())
                    .map_err(|e| anyhow!("Wayland clipboard roundtrip failed: {e}"))
            });
        match res {
            Ok(()) if !conn.state.finished => return Ok(()),
            Ok(()) => {
                *active = None;
                if attempt == 1 {
                    return Err(anyhow!("Wayland data-control device finished"));
                }
            }
            Err(e) => {
                *active = None;
                if attempt == 1 {
                    return Err(e);
                }
            }
        }
    }
    Err(anyhow!("clipboard set failed"))
}

fn worker(rx: Receiver<Cmd>, wake: Arc<EventFd>) {
    let mut active: Option<ActiveConn> = None;
    loop {
        while let Ok(cmd) = rx.try_recv() {
            match cmd {
                Cmd::Set { payload, reply } => {
                    let res = apply_set(&mut active, payload);
                    let _ = reply.send(res);
                }
            }
        }
        if let Some(conn) = active.as_mut() {
            let _ = conn.event_queue.flush();
            if let Some(guard) = conn.event_queue.prepare_read() {
                let wl_fd = guard.connection_fd().as_raw_fd();
                let mut fds = [
                    libc::pollfd {
                        fd: wake.0,
                        events: libc::POLLIN,
                        revents: 0,
                    },
                    libc::pollfd {
                        fd: wl_fd,
                        events: libc::POLLIN,
                        revents: 0,
                    },
                ];
                let n = unsafe { libc::poll(fds.as_mut_ptr(), 2, -1) };
                if n > 0 && (fds[1].revents & (libc::POLLIN | libc::POLLERR | libc::POLLHUP) != 0) {
                    if guard.read().is_err() {
                        active = None;
                        continue;
                    }
                } else {
                    drop(guard);
                }
                if n > 0 && fds[0].revents != 0 {
                    wake.drain();
                }
            }
            if let Some(conn) = active.as_mut() {
                if conn.event_queue.dispatch_pending(&mut conn.state).is_err()
                    || conn.state.finished
                {
                    active = None;
                }
            }
        } else {
            let mut pfd = libc::pollfd {
                fd: wake.0,
                events: libc::POLLIN,
                revents: 0,
            };
            let n = unsafe { libc::poll(&mut pfd, 1, -1) };
            if n > 0 {
                wake.drain();
            } else if n < 0
                && std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted
            {
                return;
            }
        }
    }
}
