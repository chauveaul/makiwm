//! Dev tool: talk to a loaded makiwm Dock plug-in directly, to test it live without the daemon.
//!
//!   cargo run -p makiwm-dock --example send                 # handshake only
//!   cargo run -p makiwm-dock --example send -- <wid> <x> <y>  # handshake, then move a window
//!
//! Run as the logged-in user (not sudo): it connects to the socket under your home.

use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;

use makiwm_dock_ipc::{body_len, socket_path, Request, Response, PROTOCOL_VERSION};

fn round_trip(stream: &mut UnixStream, req: &Request) -> Response {
    stream.write_all(&req.encode()).expect("write");
    let mut header = [0u8; 4];
    stream.read_exact(&mut header).expect("read header");
    let len = body_len(header).expect("len");
    let mut body = vec![0u8; len];
    stream.read_exact(&mut body).expect("read body");
    Response::decode_body(&body).expect("decode")
}

fn main() {
    let home = std::env::var_os("HOME").expect("HOME");
    let path = socket_path(Path::new(&home));
    let mut stream = match UnixStream::connect(&path) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("not connected to {}: {e}", path.display());
            eprintln!("is the plug-in loaded? (sudo makiwm plugin load)");
            std::process::exit(1);
        }
    };
    println!("connected to {}", path.display());
    println!(
        "handshake -> {:?}",
        round_trip(
            &mut stream,
            &Request::Handshake {
                protocol_version: PROTOCOL_VERSION,
            },
        )
    );

    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.len() == 3 {
        let wid: u32 = args[0].parse().expect("wid");
        let x: i32 = args[1].parse().expect("x");
        let y: i32 = args[2].parse().expect("y");
        println!(
            "move wid={wid} to ({x},{y}) -> {:?}",
            round_trip(&mut stream, &Request::MoveWindow { wid, x, y })
        );
    } else if !args.is_empty() {
        eprintln!("usage: send [<wid> <x> <y>]");
        std::process::exit(2);
    }
}
