//! Unix domain socket IPC server & client speaking `niri_ipc`'s JSON-lines protocol,
//! including continuous `Request::EventStream` broadcasting for bars like SketchyBar/Übersicht.
//!
//! Listening on `$MAKIWM_SOCKET` (or `/tmp/makiwm-<uid>.sock`), makiwm speaks the exact same
//! `niri_ipc::{Request, Reply, Response, Event}` wire format as upstream niri. Child processes
//! spawned by makiwm receive both `MAKIWM_SOCKET` and `NIRI_SOCKET` in their environment.

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread;

use anyhow::{Context, Result};
use niri_ipc::{Event, Reply, Request, Response};

use crate::platform::RunLoopWaker;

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
}

/// Background Unix socket server forwarding decoded `Request`s onto the daemon's main loop
/// and broadcasting `niri_ipc::Event` JSON lines to all active `EventStream` subscribers.
pub struct IpcServer {
    path: PathBuf,
    rx: Receiver<IncomingRequest>,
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
                for stream in listener.incoming() {
                    match stream {
                        Ok(stream) => {
                            let tx = tx.clone();
                            let waker = waker.clone();
                            thread::spawn(move || handle_client(stream, tx, waker));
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

    /// Drains all queued IPC requests without blocking.
    pub fn try_recv(&self) -> Option<IncomingRequest> {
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

fn handle_client(stream: UnixStream, tx: Sender<IncomingRequest>, waker: RunLoopWaker) {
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
                .send(IncomingRequest {
                    request,
                    reply_tx,
                    event_stream_tx: Some(ev_tx),
                })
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
            .send(IncomingRequest {
                request,
                reply_tx,
                event_stream_tx: None,
            })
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
