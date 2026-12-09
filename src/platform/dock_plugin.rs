//! Client for makiwm's own Dock plug-in (MAKI-65).
//!
//! Only the Dock may move, hide or re-desktop other apps' windows freely. When makiwm's plug-in
//! is loaded into `Dock.app` it listens on [`makiwm_dock_ipc::socket_path`], and makiwm sends it
//! window moves there instead of going through Accessibility. When it isn't loaded (the normal
//! case today: the plug-in itself isn't built yet), every call reports "not done" and callers
//! use Accessibility, so behaviour is exactly as without this module.
//!
//! Anything unexpected (a refused connection, a timeout, a protocol version mismatch, a malformed
//! answer) drops the connection; makiwm keeps working on Accessibility and retries the
//! handshake every few seconds.

use std::io::{Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use makiwm_dock_ipc::{
    body_len, socket_path, Capabilities, DecodeError, Request, Response, PROTOCOL_VERSION,
};

use super::ffi::CGWindowID;

/// How makiwm moves windows without Accessibility, when it can.
///
/// The mover and the daemon only see this trait, so tests can stand in for the plug-in and the
/// Accessibility-only path stays the default.
pub trait DirectMoves: Send + Sync {
    /// Whether direct moves are available right now.
    fn is_active(&self) -> bool;

    /// Moves window `wid`'s top-left corner to `(x, y)`, fully off screen if asked. Returns
    /// `false` when it wasn't done, so the caller falls back to Accessibility.
    fn move_window(&self, wid: CGWindowID, x: i32, y: i32) -> bool;

    /// Whether the loaded plug-in can move windows between macOS Spaces (MAKI-69).
    fn can_move_to_space(&self) -> bool {
        false
    }

    /// Moves window `wid` to managed desktop Space `space_id`. Returns `false` if unavailable or
    /// the plug-in rejected the request.
    fn move_window_to_space(&self, _wid: CGWindowID, _space: u64) -> bool {
        false
    }

    /// Whether the loaded plug-in can change window opacity (`SLSSetWindowAlpha`).
    fn can_set_opacity(&self) -> bool {
        false
    }

    /// Sets window `wid`'s opacity (`0.0..=1.0`). Returns `false` if unavailable or rejected.
    fn set_opacity(&self, _wid: CGWindowID, _opacity: f32) -> bool {
        false
    }

    /// Whether the loaded plug-in can toggle window shadows (`SLSSetWindowTags`/`SLSClearWindowTags`).
    fn can_set_shadow(&self) -> bool {
        false
    }

    /// Turns window `wid`'s drop shadow on or off. Returns `false` if unavailable or rejected.
    fn set_shadow(&self, _wid: CGWindowID, _shadow: bool) -> bool {
        false
    }

    /// Whether the loaded plug-in supports visual transform sliding (`SLSSetWindowTransform`)
    /// for smooth 120 fps animations past the menu bar and screen edges.
    fn can_slide(&self) -> bool {
        false
    }

    /// Visually slides window `wid`'s top-left corner to `(x, y)` via WindowServer transform
    /// without moving its AppKit backing bounds. Call [`DirectMoves::move_window`] when the
    /// animation settles to commit backing bounds and reset the transform to identity.
    fn slide_window(&self, _wid: CGWindowID, _x: i32, _y: i32) -> bool {
        false
    }
}

/// No direct moves: Accessibility only.
pub struct NoDirectMoves;

impl DirectMoves for NoDirectMoves {
    fn is_active(&self) -> bool {
        false
    }

    fn move_window(&self, _wid: CGWindowID, _x: i32, _y: i32) -> bool {
        false
    }
}

/// Round trips with the plug-in are local socket calls answered on the Dock's run loop; anything
/// slower means the Dock is busy or stuck, and Accessibility is the better bet.
const IO_TIMEOUT: Duration = Duration::from_millis(50);

/// How often to look for the plug-in again while it isn't connected.
const PROBE_INTERVAL: Duration = Duration::from_secs(5);

/// What a successful handshake reported.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PluginInfo {
    pub protocol_version: u16,
    pub capabilities: Capabilities,
}

/// Why the plug-in isn't usable.
#[derive(Debug)]
pub enum ProbeError {
    /// `macos { dock-plugin false; }`.
    Disabled,
    /// Nothing listens on the socket: the plug-in isn't loaded.
    NotLoaded(std::io::Error),
    /// The plug-in speaks another protocol version (makiwm or the plug-in needs updating).
    VersionMismatch { plugin: u16 },
    /// The plug-in can't move windows, which is the one thing makiwm needs it for.
    CannotMove(Capabilities),
    /// The socket answered, but not with a valid handshake.
    Protocol(String),
}

impl std::fmt::Display for ProbeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Disabled => write!(f, "turned off in config (macos {{ dock-plugin false; }})"),
            Self::NotLoaded(err) => write!(f, "not loaded ({err})"),
            Self::VersionMismatch { plugin } => write!(
                f,
                "speaks protocol v{plugin}, makiwm speaks v{PROTOCOL_VERSION}: reload the plug-in \
                 that ships with this makiwm"
            ),
            Self::CannotMove(caps) => {
                write!(f, "can't move windows (capabilities {:#x})", caps.0)
            }
            Self::Protocol(why) => write!(f, "answered with an invalid handshake: {why}"),
        }
    }
}

struct State {
    conn: Option<UnixStream>,
    info: Option<PluginInfo>,
    last_probe: Option<Instant>,
}

/// The connection to makiwm's Dock plug-in, shared by the daemon and the mover threads.
pub struct DockPlugin {
    path: PathBuf,
    enabled: AtomicBool,
    active: AtomicBool,
    can_move_to_space: AtomicBool,
    can_set_opacity: AtomicBool,
    can_set_shadow: AtomicBool,
    can_slide: AtomicBool,
    state: Mutex<State>,
}

impl DockPlugin {
    /// A client for the plug-in socket in the user's Application Support folder. Doesn't connect
    /// yet: call [`DockPlugin::reprobe_if_due`] from the run loop.
    pub fn new(enabled: bool) -> Self {
        let home = std::env::var_os("HOME")
            .map(PathBuf::from)
            .unwrap_or_default();
        Self::with_socket(socket_path(&home), enabled)
    }

    pub fn with_socket(path: PathBuf, enabled: bool) -> Self {
        Self {
            path,
            enabled: AtomicBool::new(enabled),
            active: AtomicBool::new(false),
            can_move_to_space: AtomicBool::new(false),
            can_set_opacity: AtomicBool::new(false),
            can_set_shadow: AtomicBool::new(false),
            can_slide: AtomicBool::new(false),
            state: Mutex::new(State {
                conn: None,
                info: None,
                last_probe: None,
            }),
        }
    }

    pub fn socket_path(&self) -> &Path {
        &self.path
    }

    /// Performs a one-shot handshake to read the loaded plug-in's capabilities, or
    /// `Capabilities::default()` when disabled or not loaded.
    pub fn probe_capabilities(enabled: bool) -> Capabilities {
        let client = Self::new(enabled);
        client
            .probe()
            .map(|info| info.capabilities)
            .unwrap_or_default()
    }

    /// Applies `macos { dock-plugin }`. Turning it off drops the connection at once.
    pub fn set_enabled(&self, enabled: bool) {
        self.enabled.store(enabled, Ordering::Relaxed);
        if !enabled {
            self.disconnect("turned off in config");
        }
    }

    /// The handshake of the current connection, if any.
    #[cfg(test)]
    pub fn info(&self) -> Option<PluginInfo> {
        self.state.lock().ok()?.info
    }

    /// Clears the probe backoff so the next `reprobe_if_due` connects right away (e.g. right
    /// after [`crate::plugin_cmd::DockReloader`] reloads the plug-in into a restarted Dock).
    pub fn request_immediate_probe(&self) {
        if let Ok(mut state) = self.state.lock() {
            state.last_probe = None;
        }
    }

    /// Connects and handshakes if not connected and the last attempt is old enough. While
    /// connected, also checks whether the Dock closed its end of the socket so an idle Dock
    /// restart is detected without waiting for the next window move. Returns `true` when the
    /// plug-in just became usable, so the caller can re-place every window.
    pub fn reprobe_if_due(&self) -> bool {
        if !self.enabled.load(Ordering::Relaxed) {
            return false;
        }
        if self.is_active() {
            let dead = {
                let Ok(mut state) = self.state.lock() else {
                    return false;
                };
                if state
                    .last_probe
                    .is_some_and(|at| at.elapsed() < PROBE_INTERVAL)
                {
                    return false;
                }
                state.last_probe = Some(Instant::now());
                state.conn.as_ref().is_none_or(peer_closed)
            };
            if dead {
                self.disconnect("Dock closed the connection");
            }
            return false;
        }
        {
            let Ok(mut state) = self.state.lock() else {
                return false;
            };
            if state
                .last_probe
                .is_some_and(|at| at.elapsed() < PROBE_INTERVAL)
            {
                return false;
            }
            state.last_probe = Some(Instant::now());
        }
        match self.probe() {
            Ok(info) => {
                tracing::info!(
                    "Dock plug-in connected (protocol v{}, capabilities {:#x}): moving windows \
                     directly",
                    info.protocol_version,
                    info.capabilities.0
                );
                true
            }
            Err(ProbeError::NotLoaded(_) | ProbeError::Disabled) => false,
            Err(err) => {
                tracing::warn!("Dock plug-in {err}; staying on Accessibility");
                false
            }
        }
    }

    /// Connects, handshakes and, on success, keeps the connection for later requests.
    pub fn probe(&self) -> Result<PluginInfo, ProbeError> {
        if !self.enabled.load(Ordering::Relaxed) {
            return Err(ProbeError::Disabled);
        }
        let mut conn = UnixStream::connect(&self.path).map_err(ProbeError::NotLoaded)?;
        let _ = conn.set_read_timeout(Some(IO_TIMEOUT));
        let _ = conn.set_write_timeout(Some(IO_TIMEOUT));
        let resp = round_trip(
            &mut conn,
            &Request::Handshake {
                protocol_version: PROTOCOL_VERSION,
            },
        )
        .map_err(|e| ProbeError::Protocol(e.to_string()))?;
        let info = match resp {
            Response::Handshake {
                protocol_version,
                capabilities,
            } => PluginInfo {
                protocol_version,
                capabilities,
            },
            other => return Err(ProbeError::Protocol(format!("{other:?}"))),
        };
        if info.protocol_version != PROTOCOL_VERSION {
            return Err(ProbeError::VersionMismatch {
                plugin: info.protocol_version,
            });
        }
        if !info.capabilities.contains(Capabilities::MOVE) {
            return Err(ProbeError::CannotMove(info.capabilities));
        }
        if let Ok(mut state) = self.state.lock() {
            state.conn = Some(conn);
            state.info = Some(info);
        }
        self.can_move_to_space.store(
            info.capabilities.contains(Capabilities::MOVE_TO_SPACE),
            Ordering::Relaxed,
        );
        self.can_set_opacity.store(
            info.capabilities.contains(Capabilities::OPACITY),
            Ordering::Relaxed,
        );
        self.can_set_shadow.store(
            info.capabilities.contains(Capabilities::SHADOW),
            Ordering::Relaxed,
        );
        self.can_slide.store(
            info.capabilities.contains(Capabilities::SLIDE),
            Ordering::Relaxed,
        );
        self.active.store(true, Ordering::Relaxed);
        Ok(info)
    }

    /// Sends one request; any failure drops the connection.
    fn request(&self, req: &Request) -> Option<Response> {
        if !self.is_active() {
            return None;
        }
        let mut state = self.state.lock().ok()?;
        let conn = state.conn.as_mut()?;
        match round_trip(conn, req) {
            Ok(resp) => Some(resp),
            Err(err) => {
                drop(state);
                self.disconnect(&err.to_string());
                None
            }
        }
    }

    fn disconnect(&self, why: &str) {
        let was_active = self.active.swap(false, Ordering::Relaxed);
        self.can_move_to_space.store(false, Ordering::Relaxed);
        self.can_set_opacity.store(false, Ordering::Relaxed);
        self.can_set_shadow.store(false, Ordering::Relaxed);
        self.can_slide.store(false, Ordering::Relaxed);
        if let Ok(mut state) = self.state.lock() {
            state.conn = None;
            state.info = None;
        }
        if was_active {
            tracing::warn!("Dock plug-in disconnected ({why}); back to Accessibility");
        }
    }
}

impl DirectMoves for DockPlugin {
    fn is_active(&self) -> bool {
        self.active.load(Ordering::Relaxed)
    }

    fn move_window(&self, wid: CGWindowID, x: i32, y: i32) -> bool {
        matches!(
            self.request(&Request::MoveWindow { wid, x, y }),
            Some(Response::Ok)
        )
    }

    fn can_move_to_space(&self) -> bool {
        self.is_active() && self.can_move_to_space.load(Ordering::Relaxed)
    }

    fn move_window_to_space(&self, wid: CGWindowID, space: u64) -> bool {
        if !self.can_move_to_space() {
            return false;
        }
        matches!(
            self.request(&Request::MoveWindowToSpace { wid, space }),
            Some(Response::Ok)
        )
    }

    fn can_set_opacity(&self) -> bool {
        self.is_active() && self.can_set_opacity.load(Ordering::Relaxed)
    }

    fn set_opacity(&self, wid: CGWindowID, opacity: f32) -> bool {
        if !self.can_set_opacity() {
            return false;
        }
        matches!(
            self.request(&Request::SetOpacity { wid, opacity }),
            Some(Response::Ok)
        )
    }

    fn can_set_shadow(&self) -> bool {
        self.is_active() && self.can_set_shadow.load(Ordering::Relaxed)
    }

    fn set_shadow(&self, wid: CGWindowID, shadow: bool) -> bool {
        if !self.can_set_shadow() {
            return false;
        }
        matches!(
            self.request(&Request::SetShadow { wid, shadow }),
            Some(Response::Ok)
        )
    }

    fn can_slide(&self) -> bool {
        self.is_active() && self.can_slide.load(Ordering::Relaxed)
    }

    fn slide_window(&self, wid: CGWindowID, x: i32, y: i32) -> bool {
        if !self.can_slide() {
            return false;
        }
        matches!(
            self.request(&Request::SlideWindow { wid, x, y }),
            Some(Response::Ok)
        )
    }
}

#[derive(Debug)]
enum RoundTripError {
    Io(std::io::Error),
    Decode(DecodeError),
}

impl std::fmt::Display for RoundTripError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(err) => write!(f, "{err}"),
            Self::Decode(err) => write!(f, "{err}"),
        }
    }
}

/// Non-blocking liveness check: returns `true` when the peer has closed or reset the socket.
/// Uses `MSG_PEEK | MSG_DONTWAIT`, so any unread bytes remain untouched.
fn peer_closed(conn: &UnixStream) -> bool {
    let mut byte = 0u8;
    // SAFETY: `conn` is an open socket fd and `byte` is a valid 1-byte buffer.
    let n = unsafe {
        libc::recv(
            conn.as_raw_fd(),
            (&mut byte as *mut u8).cast(),
            1,
            libc::MSG_PEEK | libc::MSG_DONTWAIT,
        )
    };
    if n == 0 {
        return true;
    }
    if n < 0 {
        let err = std::io::Error::last_os_error();
        return !matches!(
            err.kind(),
            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::Interrupted
        );
    }
    false
}

fn round_trip(conn: &mut UnixStream, req: &Request) -> Result<Response, RoundTripError> {
    conn.write_all(&req.encode()).map_err(RoundTripError::Io)?;
    let mut header = [0u8; 4];
    conn.read_exact(&mut header).map_err(RoundTripError::Io)?;
    let len = body_len(header).map_err(RoundTripError::Decode)?;
    let mut body = vec![0u8; len];
    conn.read_exact(&mut body).map_err(RoundTripError::Io)?;
    Response::decode_body(&body).map_err(RoundTripError::Decode)
}

#[cfg(test)]
mod tests {
    use std::os::unix::net::UnixListener;
    use std::thread;

    use makiwm_dock_ipc::{split_frame, ErrorCode};

    use super::*;

    /// A stand-in plug-in: answers the handshake with `handshake`, then each request with
    /// `answer(request)`, recording what it received.
    fn fake_plugin(
        handshake: Response,
        answer: fn(&Request) -> Response,
    ) -> (tempdir::Dir, thread::JoinHandle<Vec<Request>>) {
        let dir = tempdir::Dir::new();
        let listener = UnixListener::bind(dir.path().join("dock.sock")).unwrap();
        let handle = thread::spawn(move || {
            let (mut conn, _) = listener.accept().unwrap();
            let mut seen = Vec::new();
            let mut buf = Vec::new();
            let mut chunk = [0u8; 256];
            loop {
                while let Ok((body, rest)) = split_frame(&buf) {
                    let req = Request::decode_body(body).unwrap();
                    let consumed = buf.len() - rest.len();
                    let resp = if matches!(req, Request::Handshake { .. }) {
                        handshake
                    } else {
                        answer(&req)
                    };
                    seen.push(req);
                    conn.write_all(&resp.encode()).unwrap();
                    buf.drain(..consumed);
                }
                match conn.read(&mut chunk) {
                    Ok(0) | Err(_) => return seen,
                    Ok(n) => buf.extend_from_slice(&chunk[..n]),
                }
            }
        });
        (dir, handle)
    }

    fn good_handshake() -> Response {
        Response::Handshake {
            protocol_version: PROTOCOL_VERSION,
            capabilities: Capabilities::MOVE,
        }
    }

    #[test]
    fn without_a_plugin_everything_falls_back_to_accessibility() {
        let dir = tempdir::Dir::new();
        let plugin = DockPlugin::with_socket(dir.path().join("dock.sock"), true);
        assert!(matches!(plugin.probe(), Err(ProbeError::NotLoaded(_))));
        assert!(!plugin.is_active());
        assert!(!plugin.move_window(1, 0, 0));
        assert!(!plugin.reprobe_if_due());
        // The second attempt waits for the probe interval instead of hammering the socket.
        assert!(!plugin.reprobe_if_due());
        assert!(!NoDirectMoves.is_active());
        assert!(!NoDirectMoves.move_window(1, 0, 0));
    }

    #[test]
    fn moves_go_to_the_plugin_after_the_handshake() {
        let (dir, server) = fake_plugin(good_handshake(), |_| Response::Ok);
        let plugin = DockPlugin::with_socket(dir.path().join("dock.sock"), true);
        assert!(plugin.reprobe_if_due());
        assert!(plugin.is_active());
        assert_eq!(plugin.info().unwrap().capabilities, Capabilities::MOVE);
        assert!(plugin.move_window(4871, -1767, 1200));
        plugin.set_enabled(false);
        assert!(!plugin.is_active());
        assert_eq!(
            server.join().unwrap(),
            vec![
                Request::Handshake {
                    protocol_version: PROTOCOL_VERSION
                },
                Request::MoveWindow {
                    wid: 4871,
                    x: -1767,
                    y: 1200
                },
            ]
        );
    }

    #[test]
    fn a_refused_move_falls_back_but_keeps_the_connection() {
        let (dir, server) = fake_plugin(good_handshake(), |_| {
            Response::Error(ErrorCode::NoSuchWindow)
        });
        let plugin = DockPlugin::with_socket(dir.path().join("dock.sock"), true);
        plugin.probe().unwrap();
        assert!(!plugin.move_window(9, 0, 0));
        assert!(plugin.is_active());
        plugin.set_enabled(false);
        server.join().unwrap();
    }

    #[test]
    fn rejects_a_plugin_from_another_version_or_without_moves() {
        let (dir, server) = fake_plugin(
            Response::Handshake {
                protocol_version: PROTOCOL_VERSION + 1,
                capabilities: Capabilities::MOVE,
            },
            |_| Response::Ok,
        );
        let plugin = DockPlugin::with_socket(dir.path().join("dock.sock"), true);
        assert!(matches!(
            plugin.probe(),
            Err(ProbeError::VersionMismatch { .. })
        ));
        assert!(!plugin.is_active());
        drop(plugin);
        server.join().unwrap();

        let (dir, server) = fake_plugin(
            Response::Handshake {
                protocol_version: PROTOCOL_VERSION,
                capabilities: Capabilities::OPACITY,
            },
            |_| Response::Ok,
        );
        let plugin = DockPlugin::with_socket(dir.path().join("dock.sock"), true);
        assert!(matches!(plugin.probe(), Err(ProbeError::CannotMove(_))));
        assert!(!plugin.is_active());
        drop(plugin);
        server.join().unwrap();
    }

    #[test]
    fn a_disabled_plugin_is_never_contacted() {
        let dir = tempdir::Dir::new();
        let path = dir.path().join("dock.sock");
        let _listener = UnixListener::bind(&path).unwrap();
        let plugin = DockPlugin::with_socket(path, false);
        assert!(matches!(plugin.probe(), Err(ProbeError::Disabled)));
        assert!(!plugin.reprobe_if_due());
        assert!(!plugin.is_active());
    }

    #[test]
    fn idle_disconnect_is_detected_on_liveness_check() {
        let dir = tempdir::Dir::new();
        let path = dir.path().join("dock.sock");
        let listener = UnixListener::bind(&path).unwrap();
        let server = thread::spawn(move || {
            let (mut conn, _) = listener.accept().unwrap();
            let mut buf = [0u8; 64];
            let n = conn.read(&mut buf).unwrap();
            assert!(n > 0);
            conn.write_all(&good_handshake().encode()).unwrap();
            // Drop `conn` immediately to simulate the Dock restarting while idle.
        });
        let plugin = DockPlugin::with_socket(path, true);
        plugin.probe().unwrap();
        server.join().unwrap();
        assert!(plugin.is_active());
        plugin.request_immediate_probe();
        assert!(!plugin.reprobe_if_due());
        assert!(!plugin.is_active());
    }

    #[test]
    fn move_window_to_space_requires_capability_and_sends_request() {
        let (dir, server) = fake_plugin(
            Response::Handshake {
                protocol_version: PROTOCOL_VERSION,
                capabilities: Capabilities::MOVE.union(Capabilities::MOVE_TO_SPACE),
            },
            |_| Response::Ok,
        );
        let plugin = DockPlugin::with_socket(dir.path().join("dock.sock"), true);
        plugin.probe().unwrap();
        assert!(plugin.can_move_to_space());
        assert!(plugin.move_window_to_space(121, 7));
        plugin.set_enabled(false);
        assert!(!plugin.can_move_to_space());
        assert_eq!(
            server.join().unwrap(),
            vec![
                Request::Handshake {
                    protocol_version: PROTOCOL_VERSION
                },
                Request::MoveWindowToSpace { wid: 121, space: 7 },
            ]
        );

        let (dir, server) = fake_plugin(good_handshake(), |_| Response::Ok);
        let plugin = DockPlugin::with_socket(dir.path().join("dock.sock"), true);
        plugin.probe().unwrap();
        assert!(!plugin.can_move_to_space());
        assert!(!plugin.move_window_to_space(121, 7));
        plugin.set_enabled(false);
        server.join().unwrap();
    }

    #[test]
    fn set_opacity_and_shadow_require_capabilities_and_send_requests() {
        let (dir, server) = fake_plugin(
            Response::Handshake {
                protocol_version: PROTOCOL_VERSION,
                capabilities: Capabilities::MOVE
                    .union(Capabilities::OPACITY)
                    .union(Capabilities::SHADOW),
            },
            |_| Response::Ok,
        );
        let plugin = DockPlugin::with_socket(dir.path().join("dock.sock"), true);
        plugin.probe().unwrap();
        assert!(plugin.can_set_opacity());
        assert!(plugin.can_set_shadow());
        assert!(plugin.set_opacity(42, 0.85));
        assert!(plugin.set_shadow(42, false));
        assert!(plugin.set_shadow(42, true));
        plugin.set_enabled(false);
        assert!(!plugin.can_set_opacity());
        assert!(!plugin.can_set_shadow());
        assert_eq!(
            server.join().unwrap(),
            vec![
                Request::Handshake {
                    protocol_version: PROTOCOL_VERSION
                },
                Request::SetOpacity {
                    wid: 42,
                    opacity: 0.85
                },
                Request::SetShadow {
                    wid: 42,
                    shadow: false
                },
                Request::SetShadow {
                    wid: 42,
                    shadow: true
                },
            ]
        );

        let (dir, server) = fake_plugin(good_handshake(), |_| Response::Ok);
        let plugin = DockPlugin::with_socket(dir.path().join("dock.sock"), true);
        plugin.probe().unwrap();
        assert!(!plugin.can_set_opacity());
        assert!(!plugin.can_set_shadow());
        assert!(!plugin.set_opacity(42, 0.5));
        assert!(!plugin.set_shadow(42, false));
        plugin.set_enabled(false);
        server.join().unwrap();
    }

    /// A temporary folder removed on drop (no extra dependency).
    mod tempdir {
        use std::path::{Path, PathBuf};
        use std::sync::atomic::{AtomicU32, Ordering};

        pub struct Dir(PathBuf);

        impl Dir {
            pub fn new() -> Self {
                static N: AtomicU32 = AtomicU32::new(0);
                // Short path: Unix socket paths are limited to ~104 bytes on macOS.
                let path = PathBuf::from(format!(
                    "/tmp/mkdock-{}-{}",
                    std::process::id(),
                    N.fetch_add(1, Ordering::Relaxed)
                ));
                std::fs::create_dir_all(&path).unwrap();
                Self(path)
            }

            pub fn path(&self) -> &Path {
                &self.0
            }
        }

        impl Drop for Dir {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
    }
}
