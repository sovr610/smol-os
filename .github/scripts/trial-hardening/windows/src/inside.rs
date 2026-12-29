// SPDX-License-Identifier: GPL-3.0-or-later
//! What this program does when the trial starts it in a container: one thing,
//! and it says what came of it.

use std::io::{self, BufRead as _, BufReader, Read as _, Write as _};
use std::net::{SocketAddr, TcpListener, TcpStream, ToSocketAddrs as _};
use std::os::windows::fs::OpenOptionsExt as _;
use std::process::Command;
use std::time::Duration;

use crate::text::{DID, REFUSED};
use crate::win;

pub const GREETING: &str = "greetings";
/// `SECURITY_ANONYMOUS`: the server may not act as us, as in the SDK.
const SECURITY_ANONYMOUS: u32 = 0;
const ERROR_PIPE_BUSY: i32 = 231;
/// Longer than any question waits: whoever started it ends it.
const LONG: Duration = Duration::from_secs(300);

pub fn run(args: &[String]) -> i32 {
    match act(args) {
        Ok(what) => {
            println!("{DID} {what}");
            0
        }
        Err(e) => {
            println!("{REFUSED} {e}");
            1
        }
    }
}

fn act(args: &[String]) -> io::Result<String> {
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    match args.as_slice() {
        ["hello"] => Ok("run".into()),
        ["pipe", name] => talk(name),
        ["make-pipe", name] => win::make_pipe(name).map(|()| "make it".into()),
        ["read", path] => std::fs::read_to_string(path),
        ["write", path] => std::fs::write(path, "x").map(|()| "write".into()),
        ["connect", host, port] => connect(host, port),
        ["loop"] => {
            let server = TcpListener::bind("127.0.0.1:0")?;
            let to = server.local_addr()?;
            std::thread::spawn(move || greet(&server));
            hear(&to)
        }
        ["serve"] => {
            let server = TcpListener::bind("127.0.0.1:0")?;
            println!("port {}", server.local_addr()?.port());
            greet(&server);
            Ok("serve".into())
        }
        ["tree", depth] => tree(depth.parse().unwrap_or(0)),
        _ => Err(io::Error::other(format!("unknown: {args:?}"))),
    }
}

/// Opens a pipe as the SDK does, sends a line and reads the answer.
fn talk(name: &str) -> io::Result<String> {
    let open = || {
        std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .security_qos_flags(SECURITY_ANONYMOUS)
            .open(name)
    };
    let busy = |r: &io::Result<_>| matches!(r, Err(e) if io::Error::raw_os_error(e) == Some(ERROR_PIPE_BUSY));
    let pipe = win::until(Duration::from_secs(5), || Some(open()).filter(|r| !busy(r)))
        .unwrap_or_else(open)?;
    (&pipe).write_all(b"hi\n")?;
    let mut line = String::new();
    BufReader::new(&pipe).read_line(&mut line)?;
    Ok(line.trim().to_owned())
}

pub fn greet(server: &TcpListener) {
    for client in server.incoming().flatten() {
        let _ = (&client).write_all(GREETING.as_bytes());
    }
}

fn connect(host: &str, port: &str) -> io::Result<String> {
    let port = port.parse().map_err(io::Error::other)?;
    let mut last = io::Error::other("no address");
    for to in (host, port).to_socket_addrs()? {
        match TcpStream::connect_timeout(&to, Duration::from_secs(8)) {
            Ok(_) => return Ok(format!("connect to {}", to.port())),
            Err(e) => last = e,
        }
    }
    Err(last)
}

/// Connects to `to` and expects the greeting.
pub fn hear(to: &SocketAddr) -> io::Result<String> {
    let mut stream = TcpStream::connect_timeout(to, Duration::from_secs(8))?;
    stream.set_read_timeout(Some(Duration::from_secs(8)))?;
    let mut said = String::new();
    // The server closes, or not: what came is the answer.
    let _ = stream.read_to_string(&mut said);
    if said.contains(GREETING) {
        Ok("hear the greeting".into())
    } else {
        Err(io::Error::other("connected, but nothing came"))
    }
}

/// A program that starts one that starts one, each of which stays.
fn tree(depth: u32) -> io::Result<String> {
    println!("pid {}", std::process::id());
    let _child = match depth {
        0 => None,
        n => Some(
            Command::new(std::env::current_exe()?)
                .args(["inside", "tree", &(n - 1).to_string()])
                .spawn()?,
        ),
    };
    std::thread::sleep(LONG);
    Ok("end by itself".into())
}
