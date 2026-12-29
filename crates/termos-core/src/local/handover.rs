// SPDX-License-Identifier: GPL-3.0-or-later
//! Listeners that are made in a sandbox and served outside of it (D-168,
//! Linux).
//!
//! A sandbox with a network of its own reaches nothing. Its first program
//! ([`give`]) listens there on 127.0.0.1 and hands the listeners out through a
//! socket file, the doorway, before anything else runs in it. Then the doorway
//! is shut, from outside ([`Doorway::take`]): nobody in the sandbox can use
//! it, and the ports are taken. So there is no forwarder in there that
//! somebody could stop or replace, and no descriptor that a program started
//! at the same moment could inherit.

use std::io::{self, IoSlice, IoSliceMut, Read as _, Write as _};
use std::mem::MaybeUninit;
use std::net::{SocketAddr, TcpListener};
use std::os::fd::{AsFd as _, BorrowedFd, OwnedFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::time::Duration;

use rustix::io::retry_on_intr;
use rustix::net::{
    RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags, ReturnFlags, SendAncillaryBuffer,
    SendAncillaryMessage, SendFlags, SocketType, ipproto, recvmsg, sendmsg, sockopt,
};
use tokio::io::Interest;

/// The most listeners that go through a doorway.
pub const MOST: usize = 32;

/// How long whoever knocks may take to hand something in.
const TO_GIVE: Duration = Duration::from_secs(10);
/// How long the other side waits for the word.
const TO_ANSWER: Duration = Duration::from_secs(30);

const LISTENERS: &[u8] = b"L";
const TAKEN: &[u8] = b"k";

/// The outer end: a socket file that takes one handover. Dropped, it is gone.
#[derive(Debug)]
pub struct Doorway {
    listener: UnixListener,
    at: PathBuf,
}

impl Drop for Doorway {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.at);
    }
}

impl Doorway {
    /// Makes it at `at`, in a folder of the user's alone.
    pub fn bind(at: &Path) -> io::Result<Self> {
        let listener = UnixListener::bind(at)?;
        listener.set_nonblocking(true)?;
        Ok(Self {
            listener,
            at: at.to_owned(),
        })
    }

    pub fn path(&self) -> &Path {
        &self.at
    }

    /// Waits for the listeners, which have to be at exactly the addresses
    /// `expected`, and shuts the doorway before the other side is told to go
    /// on. Connections that bring nothing are passed over: a trial start makes
    /// one ([`knock`]).
    pub async fn take(self, expected: &[SocketAddr]) -> io::Result<Vec<TcpListener>> {
        let (listeners, giver) = self.shut(expected).await?;
        giver.writable().await?;
        // Its buffer is empty.
        if giver.try_write(TAKEN)? != TAKEN.len() {
            return Err(io::ErrorKind::WriteZero.into());
        }
        Ok(listeners)
    }

    /// The listeners, and who waits for a word. The doorway is gone by then:
    /// this takes it.
    async fn shut(
        self,
        expected: &[SocketAddr],
    ) -> io::Result<(Vec<TcpListener>, tokio::net::UnixStream)> {
        let listener = tokio::net::UnixListener::from_std(self.listener.try_clone()?)?;
        let me = rustix::process::getuid().as_raw();
        loop {
            let (stream, _) = listener.accept().await?;
            if stream.peer_cred()?.uid() != me {
                continue;
            }
            let Ok(got) = tokio::time::timeout(TO_GIVE, receive(&stream)).await else {
                continue;
            };
            let Some(got) = got? else {
                continue;
            };
            return Ok((checked(got, expected)?, stream));
        }
    }
}

/// The descriptors in the one message, or `None` when none came.
async fn receive(stream: &tokio::net::UnixStream) -> io::Result<Option<Vec<OwnedFd>>> {
    let once = || {
        let mut byte = [0u8; 2];
        let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(MOST))];
        let mut control = RecvAncillaryBuffer::new(&mut space);
        let got = retry_on_intr(|| {
            recvmsg(
                stream,
                &mut [IoSliceMut::new(&mut byte)],
                &mut control,
                RecvFlags::CMSG_CLOEXEC,
            )
        })?;
        // All of them are ours to close, whatever is wrong with them.
        let mut all = Vec::new();
        let mut odd = false;
        for m in control.drain() {
            match m {
                RecvAncillaryMessage::ScmRights(fds) => all.extend(fds),
                _ => odd = true,
            }
        }
        if got.bytes == 0 {
            return Ok(None);
        }
        let cut = got
            .flags
            .intersects(ReturnFlags::CTRUNC | ReturnFlags::TRUNC);
        if odd || cut || &byte[..got.bytes] != LISTENERS {
            return Err(invalid("something else came through the doorway"));
        }
        Ok(Some(all))
    };
    loop {
        stream.readable().await?;
        match stream.try_io(Interest::READABLE, once) {
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
            // The trial's end is gone already.
            Err(e) if e.kind() == io::ErrorKind::ConnectionReset => return Ok(None),
            got => return got,
        }
    }
}

fn invalid(why: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, why)
}

/// `got` as the listeners at `expected`, and nothing else.
fn checked(got: Vec<OwnedFd>, expected: &[SocketAddr]) -> io::Result<Vec<TcpListener>> {
    if got.len() != expected.len() {
        return Err(invalid("not as many listeners as there should be"));
    }
    let one = |(fd, at): (OwnedFd, &SocketAddr)| {
        let tcp = sockopt::socket_type(&fd)? == SocketType::STREAM
            && sockopt::socket_protocol(&fd)? == Some(ipproto::TCP)
            && sockopt::socket_acceptconn(&fd)?;
        let l = TcpListener::from(fd);
        if !tcp || l.local_addr()? != *at || !at.ip().is_loopback() {
            return Err(invalid("not the listener that should have come"));
        }
        l.set_nonblocking(true)?;
        Ok(l)
    };
    got.into_iter().zip(expected).map(one).collect()
}

/// The inner end: listens at `at`, hands the listeners out through `doorway`
/// and returns once it is shut. Afterwards this process has none of it.
pub fn give(doorway: &Path, at: &[SocketAddr]) -> io::Result<()> {
    let listeners = listen(at)?;
    let mut stream = UnixStream::connect(doorway)?;
    let fds: Vec<BorrowedFd<'_>> = listeners.iter().map(|l| l.as_fd()).collect();
    let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(MOST))];
    let mut control = SendAncillaryBuffer::new(&mut space);
    if !control.push(SendAncillaryMessage::ScmRights(&fds)) {
        return Err(invalid("too many listeners"));
    }
    let sent = retry_on_intr(|| {
        sendmsg(
            &stream,
            &[IoSlice::new(LISTENERS)],
            &mut control,
            SendFlags::NOSIGNAL,
        )
    })?;
    if sent != LISTENERS.len() {
        return Err(io::ErrorKind::WriteZero.into());
    }
    stream.set_read_timeout(Some(TO_ANSWER))?;
    let mut byte = [0u8; 1];
    stream.read_exact(&mut byte)?;
    if byte != TAKEN {
        return Err(invalid("the doorway was not shut"));
    }
    stream.flush()
}

/// What [`give`] does, but for the handover: whether all of it would work.
pub fn knock(doorway: &Path, at: &[SocketAddr]) -> io::Result<()> {
    listen(at)?;
    UnixStream::connect(doorway).map(drop)
}

fn listen(at: &[SocketAddr]) -> io::Result<Vec<TcpListener>> {
    let one = |a: &SocketAddr| {
        TcpListener::bind(a)
            .map_err(|e| io::Error::new(e.kind(), format!("port {}: {e}", a.port())))
    };
    at.iter().map(one).collect()
}

#[cfg(test)]
mod tests {
    use std::net::{Ipv4Addr, TcpStream};
    use std::os::fd::AsFd;

    use super::*;

    /// Ports that nobody has.
    fn free(n: usize) -> Vec<SocketAddr> {
        let held: Vec<TcpListener> = (0..n)
            .map(|_| TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).expect("bind"))
            .collect();
        held.iter().map(|l| l.local_addr().expect("addr")).collect()
    }

    fn doorway() -> (tempfile::TempDir, Doorway, PathBuf) {
        let dir = tempfile::tempdir().expect("tempdir");
        let at = dir.path().join("wall");
        let d = Doorway::bind(&at).expect("bind");
        (dir, d, at)
    }

    fn send(at: &Path, byte: &[u8], fds: &[BorrowedFd<'_>]) -> UnixStream {
        let s = UnixStream::connect(at).expect("connect");
        let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(4))];
        let mut control = SendAncillaryBuffer::new(&mut space);
        assert!(control.push(SendAncillaryMessage::ScmRights(fds)));
        sendmsg(&s, &[IoSlice::new(byte)], &mut control, SendFlags::empty()).expect("send");
        s
    }

    #[tokio::test]
    async fn listeners_go_out_once() {
        let (_dir, d, at) = doorway();
        let addrs = free(2);
        // As the trial start does, and one that is still there.
        knock(&at, &addrs).expect("knock");
        let (at2, addrs2) = (at.clone(), addrs.clone());
        let inside = tokio::task::spawn_blocking(move || {
            give(&at2, &addrs2)?;
            // Shut before it goes on.
            let again = UnixStream::connect(&at2).map(drop);
            Ok::<_, io::Error>(again.map_err(|e| e.kind()))
        });
        // Shut while the other side still waits: only a word lets it go on.
        let (got, mut giver) = d.shut(&addrs).await.expect("shut");
        assert!(!at.exists());
        let early = UnixStream::connect(&at).map_err(|e| e.kind());
        assert_eq!(early.err(), Some(io::ErrorKind::NotFound));
        assert!(!inside.is_finished());
        tokio::io::AsyncWriteExt::write_all(&mut giver, TAKEN)
            .await
            .expect("write");
        let again = inside.await.expect("joined").expect("given");
        assert_eq!(again, Err(io::ErrorKind::NotFound));
        assert!(!at.exists());
        for (l, a) in got.iter().zip(&addrs) {
            assert_eq!(l.local_addr().expect("addr"), *a);
            TcpStream::connect(a).expect("somebody listens");
            let taken = TcpListener::bind(a).map(drop);
            assert_eq!(taken.expect_err("taken").kind(), io::ErrorKind::AddrInUse);
        }
        // The other side kept no copy.
        drop(got);
        for a in &addrs {
            assert!(TcpStream::connect(a).is_err(), "{a}");
        }
    }

    /// The file is another one inside, whose name outside is gone.
    #[tokio::test]
    async fn the_socket_behind_the_doorway_is_shut_too() {
        let (dir, d, at) = doorway();
        let addrs = free(1);
        let mounted = dir.path().join("mounted");
        std::fs::hard_link(&at, &mounted).expect("link");
        let (m, a) = (mounted.clone(), addrs.clone());
        let inside = tokio::task::spawn_blocking(move || {
            give(&m, &a).expect("given");
            UnixStream::connect(&m).map(drop).map_err(|e| e.kind())
        });
        let (_got, giver) = d.shut(&addrs).await.expect("shut");
        let early = UnixStream::connect(&mounted).map_err(|e| e.kind());
        assert_eq!(early.err(), Some(io::ErrorKind::ConnectionRefused));
        giver.try_write(TAKEN).expect("write");
        let again = inside.await.expect("joined");
        assert_eq!(again, Err(io::ErrorKind::ConnectionRefused));
    }

    #[tokio::test]
    async fn only_the_expected_listeners_are_taken() {
        let addrs = free(1);
        let right = || TcpListener::bind(addrs[0]).expect("bind");
        let other = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).expect("bind");
        let udp = std::net::UdpSocket::bind(addrs[0]).expect("bind");
        let file = std::fs::File::open("/dev/null").expect("open");
        let open = TcpListener::bind("0.0.0.0:0").expect("bind");
        for bad in [
            vec![other.as_fd()],
            vec![udp.as_fd()],
            vec![file.as_fd()],
            vec![open.as_fd()],
            vec![],
        ] {
            let (_dir, d, at) = doorway();
            let mut s = send(&at, LISTENERS, &bad);
            assert!(d.take(&addrs).await.is_err(), "{bad:?}");
            // And whoever waits is not told to go on.
            assert_ne!(s.read(&mut [0u8; 1]).unwrap_or(0), 1);
        }
        // Connected, not listening.
        let l = right();
        let c = TcpStream::connect(addrs[0]).expect("connect");
        let (_dir, d, at) = doorway();
        let _s = send(&at, LISTENERS, &[c.as_fd()]);
        assert!(d.take(&addrs).await.is_err());
        // There, but nobody could connect to it.
        let mute = free(1);
        let s = rustix::net::socket(rustix::net::AddressFamily::INET, SocketType::STREAM, None);
        let s = s.expect("socket");
        rustix::net::bind(&s, &mute[0]).expect("bind");
        let (_dir, d, at) = doorway();
        let _s = send(&at, LISTENERS, &[s.as_fd()]);
        assert!(d.take(&mute).await.is_err());
        // One more than asked for, and other words.
        for (byte, fds) in [
            (LISTENERS, vec![l.as_fd(), other.as_fd()]),
            (b"x", vec![l.as_fd()]),
            (b"LL", vec![l.as_fd()]),
        ] {
            let (_dir, d, at) = doorway();
            let _s = send(&at, byte, &fds);
            assert!(d.take(&addrs).await.is_err());
        }
        let (_dir, d, at) = doorway();
        let _s = send(&at, LISTENERS, &[l.as_fd()]);
        assert!(d.take(&addrs).await.is_ok());
    }

    /// Whoever made it is gone: the program inside must not begin.
    #[test]
    fn without_somebody_outside_nothing_is_given() {
        let (_dir, d, at) = doorway();
        let addrs = free(1);
        let inside = std::thread::spawn({
            let at = at.clone();
            move || give(&at, &addrs)
        });
        // It has connected once there is something to accept.
        let s = loop {
            match d.listener.accept() {
                Ok((s, _)) => break s,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => std::thread::yield_now(),
                Err(e) => panic!("{e}"),
            }
        };
        drop((s, d));
        assert!(inside.join().expect("joined").is_err());
        assert!(!at.exists());
        assert!(give(&at, &free(1)).is_err());
    }
}
