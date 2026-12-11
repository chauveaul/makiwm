//! Unix domain socket IPC server & client speaking `niri_ipc`'s JSON-lines protocol,
//! including continuous `Request::EventStream` broadcasting for bars like SketchyBar/Übersicht.
//!
//! Listening on `$MAKIWM_SOCKET` (or `/tmp/makiwm-<uid>.sock`), makiwm speaks the exact same
//! `niri_ipc::{Request, Reply, Response, Event}` wire format as upstream niri. Child processes
//! spawned by makiwm receive both `MAKIWM_SOCKET` and `NIRI_SOCKET` in their environment.

use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread;

use anyhow::{Context, Result};
use makiwm_layout::LayoutElement;
use niri_ipc::{
    Event, LogicalOutput, Output as IpcOutput, Overview as IpcOverview, Reply, Request, Response,
    Window as IpcWindow, Workspace as IpcWorkspace,
};

use crate::platform::displays::Display;
use crate::platform::RunLoopWaker;
use crate::wm::{WindowInfo, Wm};

pub const MAKIWM_SOCKET_ENV: &str = "MAKIWM_SOCKET";

/// Resolves the IPC socket path: `$MAKIWM_SOCKET` -> `$NIRI_SOCKET` -> `/tmp/makiwm-<uid>.sock`.
pub fn default_socket_path() -> PathBuf {
    if let Ok(p) = std::env::var(MAKIWM_SOCKET_ENV) {
        if !p.is_empty() {
            return PathBuf::from(p);
        }
    }
    if let Ok(p) = std::env::var(niri_ipc::socket::SOCKET_PATH_ENV) {
        if !p.is_empty() {
            return PathBuf::from(p);
        }
    }
    let uid = unsafe { libc::getuid() };
    PathBuf::from(format!("/tmp/makiwm-{uid}.sock"))
}

/// An incoming IPC request paired with a one-shot channel for its `Reply`.
pub struct IncomingRequest {
    pub request: Request,
    pub reply_tx: Sender<Reply>,
    /// Populated only for `Request::EventStream`: initial snapshot events to send immediately.
    pub event_stream_tx: Option<Sender<String>>,
    /// The connection it came on, for state that lives as long as the client
    /// (`Request::SetExclusiveZone`).
    pub client: u64,
}

/// What the socket threads hand the daemon's main loop.
pub enum IpcMessage {
    Request(IncomingRequest),
    /// A client hung up: drop whatever it held.
    Closed(u64),
}

/// Background Unix socket server forwarding decoded `Request`s onto the daemon's main loop
/// and broadcasting `niri_ipc::Event` JSON lines to all active `EventStream` subscribers.
pub struct IpcServer {
    path: PathBuf,
    rx: Receiver<IpcMessage>,
    subscribers: Arc<Mutex<Vec<Sender<String>>>>,
}

impl IpcServer {
    pub fn bind(path: PathBuf, waker: RunLoopWaker) -> Result<Self> {
        if path.exists() {
            if UnixStream::connect(&path).is_ok() {
                anyhow::bail!(
                    "another makiwm instance is already listening at {}",
                    path.display()
                );
            }
            let _ = std::fs::remove_file(&path);
        }

        let listener = UnixListener::bind(&path)
            .with_context(|| format!("failed to bind IPC socket at {}", path.display()))?;

        let (tx, rx) = mpsc::channel();
        let subscribers: Arc<Mutex<Vec<Sender<String>>>> = Arc::new(Mutex::new(Vec::new()));
        let sock_path = path.clone();

        thread::Builder::new()
            .name("makiwm-ipc-accept".into())
            .spawn(move || {
                tracing::info!("IPC listening on {}", sock_path.display());
                let next_client = AtomicU64::new(1);
                for stream in listener.incoming() {
                    match stream {
                        Ok(stream) => {
                            let tx = tx.clone();
                            let waker = waker.clone();
                            let client = next_client.fetch_add(1, Ordering::Relaxed);
                            thread::spawn(move || {
                                handle_client(stream, client, &tx, &waker);
                                if tx.send(IpcMessage::Closed(client)).is_ok() {
                                    waker.wake();
                                }
                            });
                        }
                        Err(err) => {
                            tracing::debug!("IPC accept error: {err}");
                        }
                    }
                }
            })?;

        Ok(Self {
            path,
            rx,
            subscribers,
        })
    }

    #[allow(dead_code)]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Drains all queued IPC messages without blocking.
    pub fn try_recv(&self) -> Option<IpcMessage> {
        self.rx.try_recv().ok()
    }

    /// Registers a new `EventStream` client and sends its initial state snapshot events.
    pub fn add_event_subscriber(&self, sub_tx: Sender<String>, initial_events: Vec<Event>) {
        for ev in initial_events {
            if let Ok(mut line) = serde_json::to_string(&ev) {
                line.push('\n');
                if sub_tx.send(line).is_err() {
                    return;
                }
            }
        }
        if let Ok(mut subs) = self.subscribers.lock() {
            subs.push(sub_tx);
        }
    }

    /// Broadcasts a `niri_ipc::Event` to all connected `EventStream` subscribers.
    pub fn broadcast_event(&self, event: &Event) {
        let Ok(mut subs) = self.subscribers.lock() else {
            return;
        };
        if subs.is_empty() {
            return;
        }
        let Ok(mut line) = serde_json::to_string(event) else {
            return;
        };
        line.push('\n');
        subs.retain(|tx| tx.send(line.clone()).is_ok());
    }
}

impl Drop for IpcServer {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

fn handle_client(stream: UnixStream, client: u64, tx: &Sender<IpcMessage>, waker: &RunLoopWaker) {
    let mut reader = BufReader::new(match stream.try_clone() {
        Ok(s) => s,
        Err(_) => return,
    });
    let mut writer = stream;
    let mut line = String::new();

    loop {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) => break,
            Ok(_) => {}
            Err(_) => break,
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let request: Request = match serde_json::from_str(trimmed) {
            Ok(req) => req,
            Err(err) => {
                let reply: Reply = Err(format!("invalid request: {err}"));
                let _ = write_reply(&mut writer, &reply);
                continue;
            }
        };

        if matches!(request, Request::EventStream) {
            let (reply_tx, reply_rx) = mpsc::channel();
            let (ev_tx, ev_rx) = mpsc::channel::<String>();
            if tx
                .send(IpcMessage::Request(IncomingRequest {
                    request,
                    reply_tx,
                    event_stream_tx: Some(ev_tx),
                    client,
                }))
                .is_err()
            {
                break;
            }
            waker.wake();

            match reply_rx.recv() {
                Ok(reply) => {
                    if write_reply(&mut writer, &reply).is_err() {
                        break;
                    }
                    if !matches!(reply, Ok(Response::Handled)) {
                        break;
                    }
                }
                Err(_) => break,
            }

            // Stream JSON-line events until client disconnects.
            for ev_line in ev_rx {
                if writer.write_all(ev_line.as_bytes()).is_err() || writer.flush().is_err() {
                    break;
                }
            }
            break;
        }

        let (reply_tx, reply_rx) = mpsc::channel();
        if tx
            .send(IpcMessage::Request(IncomingRequest {
                request,
                reply_tx,
                event_stream_tx: None,
                client,
            }))
            .is_err()
        {
            break;
        }
        waker.wake();

        match reply_rx.recv() {
            Ok(reply) => {
                if write_reply(&mut writer, &reply).is_err() {
                    break;
                }
            }
            Err(_) => break,
        }
    }
}

fn write_reply(writer: &mut UnixStream, reply: &Reply) -> std::io::Result<()> {
    let mut json = serde_json::to_string(reply).unwrap_or_else(|e| format!("{{\"Err\":\"{e}\"}}"));
    json.push('\n');
    writer.write_all(json.as_bytes())?;
    writer.flush()
}

/// Sends a single `Request` to the running makiwm daemon.
pub fn send_request(socket_path: Option<&Path>, request: Request) -> Result<Reply> {
    let path = socket_path
        .map(PathBuf::from)
        .unwrap_or_else(default_socket_path);
    let mut sock = niri_ipc::socket::Socket::connect_to(&path)
        .with_context(|| format!("failed to connect to makiwm socket at {}", path.display()))?;
    sock.send(request)
        .context("failed to communicate with makiwm")
}

/// Connects to the daemon's `EventStream` and prints incoming `niri_ipc::Event`s until EOF.
pub fn stream_events(socket_path: Option<&Path>, json: bool) -> Result<()> {
    let path = socket_path
        .map(PathBuf::from)
        .unwrap_or_else(default_socket_path);
    let mut sock = niri_ipc::socket::Socket::connect_to(&path)
        .with_context(|| format!("failed to connect to makiwm socket at {}", path.display()))?;
    let reply = sock.send(Request::EventStream)?;
    if let Err(err) = reply {
        anyhow::bail!("EventStream rejected: {err}");
    }
    let mut read_event = sock.read_events();
    while let Ok(ev) = read_event() {
        if json {
            println!("{}", serde_json::to_string(&ev)?);
        } else {
            println!("{ev:?}");
        }
    }
    Ok(())
}

/// Converts a macOS display into niri's IPC `Output` representation.
pub fn display_to_ipc(d: &Display) -> IpcOutput {
    IpcOutput {
        name: d.name.clone(),
        make: "Apple".to_string(),
        model: d.name.clone(),
        serial: Some(d.id.to_string()),
        physical_size: None,
        modes: Vec::new(),
        current_mode: None,
        is_custom_mode: false,
        vrr_supported: false,
        vrr_enabled: false,
        max_bpc: None,
        logical: Some(LogicalOutput {
            x: d.frame.origin.x.round() as i32,
            y: d.frame.origin.y.round() as i32,
            width: d.frame.size.width.round().max(1.0) as u32,
            height: d.frame.size.height.round().max(1.0) as u32,
            scale: d.scale,
            transform: niri_ipc::Transform::Normal,
        }),
    }
}

/// Builds the `niri_ipc::Workspace` list from `wm`.
pub fn ipc_workspaces<W: LayoutElement<Id = u64> + WindowInfo>(wm: &Wm<W>) -> Vec<IpcWorkspace> {
    let active_out = wm.layout.active_output();
    let mut out = Vec::new();
    for (mon, idx, ws) in wm.layout.workspaces() {
        let output_name = mon.map(|m| m.output_name().to_string());
        let is_active = mon.is_some_and(|m| m.active_workspace_idx() == idx);
        let is_focused =
            is_active && mon.is_some_and(|m| active_out.is_some_and(|a| a == m.output()));
        let active_window_id = ws.active_window().map(|w| *w.id());
        out.push(IpcWorkspace {
            id: ws.id().get(),
            idx: (idx + 1).min(u8::MAX as usize) as u8,
            name: ws.name().cloned(),
            output: output_name,
            is_urgent: ws.is_urgent(),
            is_active,
            is_focused,
            active_window_id,
        });
    }
    out
}

/// Looks up a single managed window by ID as an `niri_ipc::Window`.
pub fn ipc_window_by_id<W: LayoutElement<Id = u64> + WindowInfo>(
    wm: &Wm<W>,
    id: u64,
) -> Option<IpcWindow> {
    ipc_windows(wm).into_iter().find(|w| w.id == id)
}

/// Builds the `niri_ipc::Window` list from `wm`.
pub fn ipc_windows<W: LayoutElement<Id = u64> + WindowInfo>(wm: &Wm<W>) -> Vec<IpcWindow> {
    let focused_id = wm.layout.focus_window_id().copied();
    let mut out = Vec::new();
    wm.layout.with_windows(|w, _output, ws_id, layout| {
        let id = *w.id();
        out.push(IpcWindow {
            id,
            title: Some(w.title().to_string()),
            app_id: Some(w.app_id().unwrap_or_default().to_string()),
            pid: w.pid(),
            workspace_id: ws_id.map(|wid| wid.get()),
            is_focused: focused_id == Some(id),
            is_floating: w.is_floating(),
            is_urgent: w.is_urgent(),
            layout,
            focus_timestamp: None,
        });
    });
    out
}

/// Builds the focused `niri_ipc::Window`, if any.
pub fn ipc_focused_window<W: LayoutElement<Id = u64> + WindowInfo>(
    wm: &Wm<W>,
) -> Option<IpcWindow> {
    let focused_id = wm.layout.focus_window_id().copied()?;
    ipc_windows(wm).into_iter().find(|w| w.id == focused_id)
}

/// Handles read-only IPC `Request`s against `wm` and `displays`. Returns `None` for `Action`
/// requests (which the daemon dispatches) or `EventStream`.
pub fn handle_query_request<W: LayoutElement<Id = u64> + WindowInfo>(
    wm: &Wm<W>,
    displays: &HashMap<String, Display>,
    req: &Request,
) -> Option<Reply> {
    let reply = match req {
        Request::Version => Ok(Response::Version(env!("CARGO_PKG_VERSION").to_string())),
        Request::Outputs => {
            let map = displays
                .iter()
                .map(|(name, disp)| (name.clone(), display_to_ipc(disp)))
                .collect();
            Ok(Response::Outputs(map))
        }
        Request::FocusedOutput => {
            let out = wm
                .layout
                .active_output()
                .and_then(|o| displays.get(&o.name()))
                .map(display_to_ipc);
            Ok(Response::FocusedOutput(out))
        }
        Request::Workspaces => Ok(Response::Workspaces(ipc_workspaces(wm))),
        Request::Windows => Ok(Response::Windows(ipc_windows(wm))),
        Request::FocusedWindow => Ok(Response::FocusedWindow(ipc_focused_window(wm))),
        Request::OverviewState => Ok(Response::OverviewState(IpcOverview {
            is_open: wm.layout.is_overview_open(),
        })),
        Request::KeyboardLayouts => Ok(Response::KeyboardLayouts(
            crate::platform::keymap::current_keyboard_layouts(),
        )),
        Request::Layers => Ok(Response::Layers(Vec::new())),
        Request::Casts => Ok(Response::Casts(Vec::new())),
        Request::Action(_) | Request::EventStream | Request::SetExclusiveZone { .. } => {
            return None
        }
        other => Err(format!("request not supported on macOS yet: {other:?}")),
    };
    Some(reply)
}

/// Initial event snapshot sent to a newly connected `EventStream` subscriber.
pub fn initial_stream_events<W: LayoutElement<Id = u64> + WindowInfo>(wm: &Wm<W>) -> Vec<Event> {
    vec![
        Event::WorkspacesChanged {
            workspaces: ipc_workspaces(wm),
        },
        Event::WindowsChanged {
            windows: ipc_windows(wm),
        },
        Event::WindowFocusChanged {
            id: wm.layout.focus_window_id().copied(),
        },
        Event::OverviewOpenedOrClosed {
            is_open: wm.layout.is_overview_open(),
        },
        Event::KeyboardLayoutsChanged {
            keyboard_layouts: crate::platform::keymap::current_keyboard_layouts(),
        },
    ]
}

/// Tracks the last broadcast IPC snapshots so `EventStream` only emits deltas when state changes.
#[derive(Default)]
pub struct IpcEventTracker {
    workspaces: Vec<IpcWorkspace>,
    windows_json: String,
    focused: Option<u64>,
    urgent: HashSet<u64>,
    overview: bool,
}

impl IpcEventTracker {
    /// Computes the events that changed since the last call.
    pub fn diff<W: LayoutElement<Id = u64> + WindowInfo>(
        &mut self,
        wm: &Wm<W>,
        workspaces: Vec<IpcWorkspace>,
    ) -> Vec<Event> {
        let mut events = Vec::new();
        let windows = ipc_windows(wm);
        let focused = wm.layout.focus_window_id().copied();
        let overview_open = wm.layout.is_overview_open();

        if workspaces != self.workspaces {
            events.push(Event::WorkspacesChanged {
                workspaces: workspaces.clone(),
            });
            self.workspaces = workspaces;
        }
        let windows_json = serde_json::to_string(&windows).unwrap_or_default();
        if windows_json != self.windows_json {
            events.push(Event::WindowsChanged { windows });
            self.windows_json = windows_json;
        }
        if focused != self.focused {
            events.push(Event::WindowFocusChanged { id: focused });
            self.focused = focused;
        }
        if wm.urgent != self.urgent {
            for &id in wm.urgent.difference(&self.urgent) {
                events.push(Event::WindowUrgencyChanged { id, urgent: true });
            }
            for &id in self.urgent.difference(&wm.urgent) {
                events.push(Event::WindowUrgencyChanged { id, urgent: false });
            }
            self.urgent = wm.urgent.clone();
        }
        if overview_open != self.overview {
            events.push(Event::OverviewOpenedOrClosed {
                is_open: overview_open,
            });
            self.overview = overview_open;
        }
        events
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wm::tests::Harness;
    use niri_config::binds::Action;

    #[test]
    fn ipc_queries_reflect_wm_windows_workspaces_and_urgency() {
        let mut h = Harness::new("workspace \"code\"\n", &["A"]);
        h.open(1, "term");
        h.open(2, "browser");
        h.run(Action::SetWindowUrgent(1));

        let displays = HashMap::new();
        let Ok(Response::Workspaces(ws)) =
            handle_query_request(&h.wm, &displays, &Request::Workspaces).unwrap()
        else {
            panic!("expected Workspaces response");
        };
        assert!(ws.iter().any(|w| w.name.as_deref() == Some("code")));
        assert!(ws.iter().any(|w| w.is_focused && w.is_urgent));

        let Ok(Response::Windows(wins)) =
            handle_query_request(&h.wm, &displays, &Request::Windows).unwrap()
        else {
            panic!("expected Windows response");
        };
        assert_eq!(wins.len(), 2);
        let w1 = wins.iter().find(|w| w.id == 1).unwrap();
        let w2 = wins.iter().find(|w| w.id == 2).unwrap();
        assert!(w1.is_urgent && !w1.is_focused);
        assert!(!w2.is_urgent && w2.is_focused);

        let Ok(Response::FocusedWindow(Some(foc))) =
            handle_query_request(&h.wm, &displays, &Request::FocusedWindow).unwrap()
        else {
            panic!("expected FocusedWindow response");
        };
        assert_eq!(foc.id, 2);
    }

    #[test]
    fn event_tracker_emits_only_changed_events_including_urgency() {
        let mut h = Harness::new("", &["A"]);
        let mut tracker = IpcEventTracker::default();
        h.open(1, "term");
        h.open(2, "chat");

        let ws = ipc_workspaces(&h.wm);
        let first = tracker.diff(&h.wm, ws.clone());
        assert!(!first.is_empty());
        assert!(
            tracker.diff(&h.wm, ws).is_empty(),
            "unchanged state emits nothing"
        );

        h.run(Action::SetWindowUrgent(1));
        let events = tracker.diff(&h.wm, ipc_workspaces(&h.wm));
        assert!(events.iter().any(|e| matches!(
            e,
            Event::WindowUrgencyChanged {
                id: 1,
                urgent: true
            }
        )));

        h.run(Action::FocusColumnLeft);
        let events = tracker.diff(&h.wm, ipc_workspaces(&h.wm));
        assert!(events.iter().any(|e| matches!(
            e,
            Event::WindowUrgencyChanged {
                id: 1,
                urgent: false
            }
        )));
        assert!(events
            .iter()
            .any(|e| matches!(e, Event::WindowFocusChanged { id: Some(1) })));
    }
}
