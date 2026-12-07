//! Client for the yabai-compatible Dock scripting addition (`/tmp/yabai-sa_<user>.socket`).
//!
//! When SIP is partially disabled and the scripting addition is loaded into Dock.app, this lets
//! makiwm move windows directly via SkyLight (`SLSMoveWindowWithGroup`), bypass macOS's on-screen
//! clamp for off-screen scrolling columns, control opacity/shadows/layering, and scale windows
//! without Accessibility round-trips.
//!
//! If the socket is missing or unreachable, every operation returns `false` and the caller falls
//! back to the standard Accessibility / SkyLight path.

#![allow(dead_code)]

use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use super::ffi::CGWindowID;

const SA_OPCODE_HANDSHAKE: u8 = 0x01;
const SA_OPCODE_WINDOW_MOVE: u8 = 0x06;
const SA_OPCODE_WINDOW_OPACITY: u8 = 0x07;
const SA_OPCODE_WINDOW_OPACITY_FADE: u8 = 0x08;
const SA_OPCODE_WINDOW_LAYER: u8 = 0x09;
const SA_OPCODE_WINDOW_STICKY: u8 = 0x0A;
const SA_OPCODE_WINDOW_SHADOW: u8 = 0x0B;
const SA_OPCODE_WINDOW_FOCUS: u8 = 0x0C;
const SA_OPCODE_WINDOW_SCALE: u8 = 0x0D;
const SA_OPCODE_WINDOW_ORDER: u8 = 0x10;
const SA_OPCODE_WINDOW_ORDER_IN: u8 = 0x11;

/// Handshake result returned by the scripting addition.
#[derive(Debug, Clone)]
pub struct HandshakeInfo {
    pub version: String,
    pub capabilities: u32,
}

#[derive(Debug)]
pub struct ScriptingAddition {
    socket_path: PathBuf,
    enabled: AtomicBool,
    available: AtomicBool,
}

impl ScriptingAddition {
    pub fn new(enabled: bool) -> Self {
        let socket_path = default_socket_path();
        let sa = Self {
            socket_path,
            enabled: AtomicBool::new(enabled),
            available: AtomicBool::new(false),
        };
        if enabled {
            sa.probe();
        }
        sa
    }

    pub fn set_enabled(&self, enabled: bool) {
        self.enabled.store(enabled, Ordering::Relaxed);
        if enabled {
            self.probe();
        } else {
            self.available.store(false, Ordering::Relaxed);
        }
    }

    pub fn is_active(&self) -> bool {
        self.enabled.load(Ordering::Relaxed) && self.available.load(Ordering::Relaxed)
    }

    pub fn socket_path(&self) -> &PathBuf {
        &self.socket_path
    }

    /// Probes the scripting addition socket with a handshake packet.
    pub fn probe(&self) -> Option<HandshakeInfo> {
        let info = self.handshake();
        let ok = info.is_some();
        self.available.store(ok, Ordering::Relaxed);
        if let Some(ref info) = info {
            tracing::info!(
                "connected to Dock scripting addition v{} (caps=0x{:x}) at {}",
                info.version,
                info.capabilities,
                self.socket_path.display()
            );
        } else {
            tracing::debug!(
                "Dock scripting addition unavailable at {} (falling back to AX)",
                self.socket_path.display()
            );
        }
        info
    }

    fn connect(&self) -> Option<UnixStream> {
        let stream = UnixStream::connect(&self.socket_path).ok()?;
        let _ = stream.set_read_timeout(Some(Duration::from_millis(150)));
        let _ = stream.set_write_timeout(Some(Duration::from_millis(150)));
        Some(stream)
    }

    pub fn handshake(&self) -> Option<HandshakeInfo> {
        let mut stream = self.connect()?;
        // Protocol: [len_lo, len_hi, opcode] where len = 1 (opcode byte only).
        stream.write_all(&[0x01, 0x00, SA_OPCODE_HANDSHAKE]).ok()?;
        let mut buf = [0u8; 256];
        let n = stream.read(&mut buf).ok()?;
        if n == 0 {
            return None;
        }
        let nul = buf[..n].iter().position(|&b| b == 0)?;
        let version = String::from_utf8_lossy(&buf[..nul]).into_owned();
        let capabilities = if nul + 5 <= n {
            u32::from_ne_bytes(buf[nul + 1..nul + 5].try_into().ok()?)
        } else {
            0
        };
        Some(HandshakeInfo {
            version,
            capabilities,
        })
    }

    fn send(&self, opcode: u8, payload: &[u8]) -> bool {
        if !self.is_active() {
            return false;
        }
        let Some(mut stream) = self.connect() else {
            self.available.store(false, Ordering::Relaxed);
            return false;
        };
        let total_len = (1 + payload.len()) as i16;
        let mut frame = Vec::with_capacity(2 + 1 + payload.len());
        frame.extend_from_slice(&total_len.to_ne_bytes());
        frame.push(opcode);
        frame.extend_from_slice(payload);

        if stream.write_all(&frame).is_err() {
            self.available.store(false, Ordering::Relaxed);
            return false;
        }
        let mut ack = [0u8; 1];
        let _ = stream.read(&mut ack);
        true
    }

    /// Moves a window directly through SkyLight (allows off-screen coordinates).
    pub fn move_window(&self, wid: CGWindowID, x: i32, y: i32) -> bool {
        let mut payload = [0u8; 12];
        payload[0..4].copy_from_slice(&wid.to_ne_bytes());
        payload[4..8].copy_from_slice(&x.to_ne_bytes());
        payload[8..12].copy_from_slice(&y.to_ne_bytes());
        self.send(SA_OPCODE_WINDOW_MOVE, &payload)
    }

    pub fn set_opacity(&self, wid: CGWindowID, opacity: f32, duration: f32) -> bool {
        let mut payload = [0u8; 12];
        payload[0..4].copy_from_slice(&wid.to_ne_bytes());
        payload[4..8].copy_from_slice(&opacity.to_ne_bytes());
        payload[8..12].copy_from_slice(&duration.to_ne_bytes());
        let op = if duration > 0.0 {
            SA_OPCODE_WINDOW_OPACITY_FADE
        } else {
            SA_OPCODE_WINDOW_OPACITY
        };
        self.send(op, &payload)
    }

    pub fn set_layer(&self, wid: CGWindowID, layer: i32) -> bool {
        let mut payload = [0u8; 8];
        payload[0..4].copy_from_slice(&wid.to_ne_bytes());
        payload[4..8].copy_from_slice(&layer.to_ne_bytes());
        self.send(SA_OPCODE_WINDOW_LAYER, &payload)
    }

    pub fn set_sticky(&self, wid: CGWindowID, sticky: bool) -> bool {
        let mut payload = [0u8; 5];
        payload[0..4].copy_from_slice(&wid.to_ne_bytes());
        payload[4] = u8::from(sticky);
        self.send(SA_OPCODE_WINDOW_STICKY, &payload)
    }

    pub fn set_shadow(&self, wid: CGWindowID, shadow: bool) -> bool {
        let mut payload = [0u8; 5];
        payload[0..4].copy_from_slice(&wid.to_ne_bytes());
        payload[4] = u8::from(shadow);
        self.send(SA_OPCODE_WINDOW_SHADOW, &payload)
    }

    pub fn focus_window(&self, wid: CGWindowID) -> bool {
        self.send(SA_OPCODE_WINDOW_FOCUS, &wid.to_ne_bytes())
    }

    pub fn scale_window(&self, wid: CGWindowID, x: f32, y: f32, w: f32, h: f32) -> bool {
        let mut payload = [0u8; 20];
        payload[0..4].copy_from_slice(&wid.to_ne_bytes());
        payload[4..8].copy_from_slice(&x.to_ne_bytes());
        payload[8..12].copy_from_slice(&y.to_ne_bytes());
        payload[12..16].copy_from_slice(&w.to_ne_bytes());
        payload[16..20].copy_from_slice(&h.to_ne_bytes());
        self.send(SA_OPCODE_WINDOW_SCALE, &payload)
    }

    pub fn order_window_in(&self, wid: CGWindowID) -> bool {
        self.send(SA_OPCODE_WINDOW_ORDER_IN, &wid.to_ne_bytes())
    }

    pub fn order_window(&self, a: CGWindowID, order: i32, b: CGWindowID) -> bool {
        let mut payload = [0u8; 12];
        payload[0..4].copy_from_slice(&a.to_ne_bytes());
        payload[4..8].copy_from_slice(&order.to_ne_bytes());
        payload[8..12].copy_from_slice(&b.to_ne_bytes());
        self.send(SA_OPCODE_WINDOW_ORDER, &payload)
    }
}

fn default_socket_path() -> PathBuf {
    let user = std::env::var("USER").unwrap_or_else(|_| {
        unsafe {
            let pw = libc::getpwuid(libc::getuid());
            if !pw.is_null() && !(*pw).pw_name.is_null() {
                std::ffi::CStr::from_ptr((*pw).pw_name)
                    .to_string_lossy()
                    .into_owned()
            } else {
                "unknown".to_string()
            }
        }
    });
    PathBuf::from(format!("/tmp/yabai-sa_{user}.socket"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disabled_sa_is_inactive() {
        let sa = ScriptingAddition::new(false);
        assert!(!sa.is_active());
        assert!(!sa.move_window(1, 10, 20));
    }
}
