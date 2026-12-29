// SPDX-License-Identifier: GPL-3.0-or-later
//! Where the wall meets the sandbox: the ports in there that it serves, and
//! the doorway through which it gets them ([`termos_core::local::handover`]).

use std::io;
use std::net::{Ipv4Addr, SocketAddr, TcpListener};
use std::path::Path;

#[cfg(target_os = "linux")]
use termos_core::local::handover::{self, Doorway};

use super::Door;
#[cfg(target_os = "linux")]
use super::{DOORWAY, MOST_DOORS};
use crate::sandbox::Network;

/// The port of the proxy in the sandbox, or the next one that is no door. In
/// a network of its own nobody else has it. (Above those that Linux gives to
/// connections.)
const PORT: u16 = 61080;

/// A wall that waits for its sandbox. Only Linux can make one.
#[derive(Debug)]
pub struct Endpoint {
    #[cfg(target_os = "linux")]
    doorway: Doorway,
    #[cfg(not(target_os = "linux"))]
    never: std::convert::Infallible,
    port: u16,
    doors: Vec<SocketAddr>,
}

#[cfg(target_os = "linux")]
impl Endpoint {
    /// Makes the doorway in `dir`, a folder of the user's alone.
    pub fn bind(dir: &Path, doors: &[Door]) -> io::Result<Self> {
        const { assert!(MOST_DOORS < handover::MOST, "with the proxy itself") };
        if doors.len() > MOST_DOORS {
            return Err(io::Error::other("too many ports of this computer"));
        }
        let port = free_port(doors);
        Ok(Self {
            doorway: Doorway::bind(&dir.join(DOORWAY))?,
            port,
            doors: doors.iter().map(|d| d.inside).collect(),
        })
    }

    /// The network of the sandbox that belongs to it.
    pub fn network(&self) -> Network {
        Network::Only {
            listen: self.listen(),
            at: self.doorway.path().to_owned(),
        }
    }

    /// The listeners of the sandbox: the proxy's, then the doors'.
    pub(super) async fn take(self) -> io::Result<Vec<TcpListener>> {
        let listen = self.listen();
        self.doorway.take(&listen).await
    }
}

#[cfg(not(target_os = "linux"))]
impl Endpoint {
    pub fn bind(_dir: &Path, _doors: &[Door]) -> io::Result<Self> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "TermOS can limit the network on Linux only",
        ))
    }

    pub fn network(&self) -> Network {
        match self.never {}
    }

    pub(super) async fn take(self) -> io::Result<Vec<TcpListener>> {
        match self.never {}
    }
}

impl Endpoint {
    /// Of the proxy, in the sandbox.
    pub fn port(&self) -> u16 {
        self.port
    }

    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    fn listen(&self) -> Vec<SocketAddr> {
        let proxy = SocketAddr::from((Ipv4Addr::LOCALHOST, self.port));
        std::iter::once(proxy).chain(self.doors.clone()).collect()
    }
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn free_port(doors: &[Door]) -> u16 {
    let taken = |p: &u16| doors.iter().any(|d| d.inside.port() == *p);
    (PORT..=u16::MAX).find(|p| !taken(p)).unwrap_or(PORT)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_proxy_has_a_port_that_is_no_door() {
        let door = |port: u16| Door {
            inside: SocketAddr::from((Ipv4Addr::LOCALHOST, port)),
            outside: Vec::new(),
        };
        assert_eq!(free_port(&[door(80)]), PORT);
        assert_eq!(free_port(&[door(PORT + 1), door(PORT)]), PORT + 2);
    }
}
