// SPDX-License-Identifier: GPL-3.0-or-later
//! `termos remote HOST` (D-184): the TermOS of another computer in this
//! terminal. The client runs here, so what this terminal can do (pictures, its
//! keyboard, its clipboard) counts; the server runs there.
//!
//! The way is the user's own `ssh`, with their keys and settings. There it runs
//! `termos stream`, which starts the server when there is none and joins its
//! input and output to the server's socket. `ssh` ends when nothing has come
//! back for 15 seconds (a laptop that slept, another network), and is then
//! started again until it gets through: the session went on there meanwhile.

use std::io::{IsTerminal as _, Write as _};
use std::pin::Pin;
use std::process::{ExitCode, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use anyhow::{Context as _, bail};
use termos_core::local::LocalStream;
use termos_core::paths::Paths;
use termos_core::transport::{ClientEnd, ConnectError, connect_over};
use termos_core::wire::{ConnKind, Hello, codes};
use termos_render::caps::Caps;
use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::mpsc::UnboundedSender;

use crate::{Cli, Target, attach_checks, client, runtime, show};

/// What `termos stream` says first. Before it can come what a shell's own
/// files print.
const READY: &str = "termos-stream-ready";
/// The most of that.
const NOISE: u64 = 64 * 1024;
/// The longest between two tries.
const SLOWEST: Duration = Duration::from_secs(20);

/// `termos stream`.
pub(crate) fn stream(t: &Target) -> anyhow::Result<ExitCode> {
    runtime()?.block_on(async {
        let server = LocalStream::connect(&t.socket).await?;
        let (mut from, mut to) = server.into_split();
        let mut out = tokio::io::stdout();
        out.write_all(format!("\n{READY}\n").as_bytes()).await?;
        out.flush().await?;
        let mut input = tokio::io::stdin();
        let up = async { tokio::io::copy(&mut input, &mut to).await.map(|_| ()) };
        let down = async {
            let mut buf = vec![0u8; 64 * 1024];
            loop {
                let n = from.read(&mut buf).await?;
                if n == 0 {
                    return Ok(());
                }
                out.write_all(&buf[..n]).await?;
                out.flush().await?;
            }
        };
        // Either end: the other has nothing to say any more.
        tokio::select! {
            r = up => r,
            r = down => r,
        }
    })?;
    // Its thread still waits for input.
    std::process::exit(0);
}

/// Why there is no connection.
enum Trouble {
    /// It may work later.
    Now(String),
    /// It will not.
    Never(String),
}

/// What `ssh` says on its error output: shown as it comes before the screen is
/// ours, and its last line kept.
#[derive(Clone, Default)]
struct Words {
    quiet: Arc<AtomicBool>,
    last: Arc<Mutex<String>>,
}

impl Words {
    fn last(&self) -> String {
        let mut last = self.last.lock().unwrap_or_else(PoisonError::into_inner);
        std::mem::take(&mut *last)
    }
}

/// How to get to the session there.
#[derive(Clone)]
struct Way {
    host: String,
    /// The server there (`-L`).
    server: Option<String>,
    words: Words,
}

/// Words of another computer as this terminal may have them: on one line, and
/// nothing that it acts on.
pub(crate) fn plain(text: &str) -> String {
    let seen = text.chars().filter(|c| !c.is_control());
    seen.take(500).collect()
}

/// Whether `host` is a name for `ssh`, and has nothing that a shell would act
/// on: a `ProxyCommand` can have one in between.
fn is_host(host: &str) -> bool {
    let fine = |c: char| c.is_ascii_alphanumeric() || "-_.@:[]+".contains(c);
    termos_core::ssh_config::valid_host(host) && host.chars().all(fine)
}

/// For a shell there, whatever the user's own one is.
fn quoted(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

impl Way {
    fn ssh(&self, script: &str, asks: bool) -> Command {
        let mut c = Command::new("ssh");
        c.args(["-T", "-o", "ServerAliveInterval=5"]);
        c.args(["-o", "ServerAliveCountMax=3", "-o", "ConnectTimeout=15"]);
        if !asks {
            // The screen is ours: nobody could type a password.
            c.args(["-o", "BatchMode=yes"]);
        }
        let all = format!("PATH=\"$HOME/.local/bin:$PATH\"; export PATH; {script}");
        c.arg("--").arg(&self.host);
        c.arg(format!("exec sh -c {}", quoted(&all)));
        c.kill_on_drop(true);
        c
    }

    /// One try: `ssh`, `termos stream`, and the session.
    async fn connect(&self, hello: &Hello, asks: bool) -> Result<(String, ClientEnd), Trouble> {
        let server = self.server.as_deref();
        let server = server.map(|s| format!("-L {} ", quoted(s)));
        let script = format!("exec termos {}stream", server.unwrap_or_default());
        let mut ssh = self.ssh(&script, asks);
        ssh.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let started = ssh.spawn();
        let mut child = started.map_err(|e| Trouble::Never(format!("cannot run ssh: {e}")))?;
        let (input, output) = (child.stdin.take(), child.stdout.take());
        if let Some(err) = child.stderr.take() {
            tokio::spawn(listen(BufReader::new(err), self.words.clone()));
        }
        let (Some(input), Some(output)) = (input, output) else {
            return Err(Trouble::Never("ssh has no input or output".into()));
        };
        let mut output = BufReader::new(output);
        if !is_ready(&mut output).await {
            return Err(self.why(child).await);
        }
        let joined = connect_over(output, input, hello).await;
        let (reply, end) = joined.map_err(|e| match e {
            ConnectError::Rpc(e) if e.code == codes::VERSION_MISMATCH => Trouble::Never(format!(
                "{} has another version of TermOS: {}",
                self.host, e.message
            )),
            ConnectError::Rpc(e) => Trouble::Never(e.message),
            e => Trouble::Now(e.to_string()),
        })?;
        // It ends with the connection.
        tokio::spawn(async move { child.wait().await });
        Ok((reply.session.unwrap_or_default(), end))
    }

    /// Why `ssh` ended before the server was there.
    async fn why(&self, mut child: Child) -> Trouble {
        let ended = tokio::time::timeout(Duration::from_secs(5), child.wait()).await;
        let code = ended.ok().and_then(Result::ok).and_then(|s| s.code());
        // Its last words may still be on their way.
        tokio::time::sleep(Duration::from_millis(50)).await;
        let last = self.words.last();
        match code {
            Some(127) => Trouble::Never(format!("TermOS is not installed on {}", self.host)),
            // ssh's own troubles, a network that is away among them.
            Some(255) | None => Trouble::Now(if last.is_empty() {
                format!("{} does not answer", self.host)
            } else {
                last
            }),
            Some(n) => Trouble::Never(format!("termos on {} ended with {n}: {last}", self.host)),
        }
    }
}

/// Reads on to the line that says the rest is the server's.
async fn is_ready(output: &mut BufReader<tokio::process::ChildStdout>) -> bool {
    let mut seen = 0;
    loop {
        let mut line = Vec::new();
        let left = NOISE.saturating_sub(seen);
        let n = (&mut *output).take(left).read_until(b'\n', &mut line).await;
        match n {
            Ok(n) if n > 0 => seen += n as u64,
            _ => return false,
        }
        if line.trim_ascii() == READY.as_bytes() {
            return true;
        }
    }
}

async fn listen(mut err: BufReader<tokio::process::ChildStderr>, words: Words) {
    let mut line = Vec::new();
    loop {
        line.clear();
        match (&mut err).take(4096).read_until(b'\n', &mut line).await {
            Ok(n) if n > 0 => {}
            _ => return,
        }
        let text = String::from_utf8_lossy(&line);
        let text = plain(text.trim_end());
        if !words.quiet.load(Ordering::Relaxed) {
            eprintln!("{text}");
        }
        if !text.is_empty() {
            *words.last.lock().unwrap_or_else(PoisonError::into_inner) = text;
        }
    }
}

/// Connects again to the session that was shown.
struct Same {
    way: Way,
    session: String,
}

impl client::Again for Same {
    fn connect(
        &self,
        say: UnboundedSender<String>,
    ) -> Pin<Box<dyn Future<Output = Result<ClientEnd, String>>>> {
        let mut hello = Hello::new(ConnKind::Frontend);
        hello.session = Some(self.session.clone());
        let way = self.way.clone();
        Box::pin(async move {
            let mut wait = Duration::from_millis(500);
            loop {
                match way.connect(&hello, false).await {
                    Ok((_, end)) => return Ok(end),
                    Err(Trouble::Never(why)) => return Err(why),
                    Err(Trouble::Now(why)) => {
                        let _ = say.send(format!("The connection was lost ({why}). Trying again…"));
                    }
                }
                tokio::time::sleep(wait).await;
                wait = (wait * 2).min(SLOWEST);
            }
        })
    }
}

/// `termos remote HOST`.
pub(crate) fn run(
    cli: &Cli,
    paths: &Paths,
    t: &Target,
    host: &str,
    session: Option<&str>,
    install: bool,
) -> anyhow::Result<ExitCode> {
    if !is_host(host) {
        bail!("`{host}` is not a host for ssh");
    }
    attach_checks(cli)?;
    if let Err(e) = termos_core::log::init_file_logging(&paths.log_dir(), "termos") {
        eprintln!("termos: logging disabled: {e}");
    }
    let way = Way {
        host: host.to_owned(),
        server: cli.socket_name.clone(),
        words: Words::default(),
    };
    let runtime = runtime()?;
    if install {
        runtime.block_on(put_there(&way))?;
    }
    let mut hello = Hello::new(ConnKind::Frontend);
    hello.session = session.map(str::to_owned);
    hello.create = true;
    let (session, end) = match runtime.block_on(way.connect(&hello, true)) {
        Ok(x) => x,
        Err(Trouble::Now(why)) => bail!("cannot connect to {host}: {}", plain(&why)),
        Err(Trouble::Never(why)) => bail!("{}{}", plain(&why), hint(&why, host)),
    };
    way.words.quiet.store(true, Ordering::Relaxed);
    let mut caps = Caps::from_env(|k: &str| std::env::var(k).ok());
    // As over ssh: every step of an animation would travel, and links there
    // are copied, not opened here.
    caps.remote = true;
    let same = Same { way, session };
    show(&runtime, t, end, caps, Some(&same))
}

fn hint(why: &str, host: &str) -> String {
    if why.contains("not installed") || why.contains("another version") {
        format!(
            "\n`termos remote --install {host}` puts this one there when it has the same system; else see docs/installing.md"
        )
    } else {
        String::new()
    }
}

/// Puts this program on the other computer, as `~/.local/bin/termos`.
async fn put_there(way: &Way) -> anyhow::Result<()> {
    let host = &way.host;
    let ask = async |script: &str, input: Option<std::path::PathBuf>| -> anyhow::Result<String> {
        let mut c = way.ssh(script, true);
        c.stdout(Stdio::piped()).stderr(Stdio::inherit());
        c.stdin(match input {
            Some(p) => Stdio::from(std::fs::File::open(p)?),
            None => Stdio::null(),
        });
        let out = c.output().await.context("cannot run ssh")?;
        if !out.status.success() {
            bail!("that did not work on {host}");
        }
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    };
    // A shell's own files can print something first.
    let system = ask("echo; uname -sm", None).await?;
    let system = system.trim_end().lines().last().unwrap_or_default();
    if system != ours() {
        bail!(
            "{host} has {}, this computer {}: install TermOS there as docs/installing.md says",
            plain(system),
            ours()
        );
    }
    if !std::io::stdin().is_terminal() {
        bail!("--install asks first, which needs a terminal");
    }
    print!("Put this TermOS on {host}, as ~/.local/bin/termos? [y/N] ");
    std::io::stdout().flush()?;
    let mut line = String::new();
    std::io::stdin().read_line(&mut line)?;
    if !matches!(line.trim(), "y" | "Y" | "yes") {
        bail!("nothing was changed on {host}");
    }
    let exe = std::env::current_exe().context("cannot find the termos executable")?;
    // It is tried before it takes the place of one that is there.
    let script = "set -e; cd; mkdir -p .local/bin; new=.local/bin/.termos-new; trap 'rm -f \"$new\"' EXIT; \
         cat > \"$new\"; chmod 755 \"$new\"; \"$new\" --version; mv -f \"$new\" .local/bin/termos";
    let said = ask(script, Some(exe)).await;
    let said = said.with_context(|| format!("this TermOS does not run on {host}"))?;
    let version = said.trim_end().lines().last().unwrap_or_default();
    println!("{} is on {host} now", plain(version));
    Ok(())
}

/// This computer as `uname -sm` names it.
fn ours() -> String {
    let system = match std::env::consts::OS {
        "linux" => "Linux",
        "macos" => "Darwin",
        other => other,
    };
    let machine = match (std::env::consts::OS, std::env::consts::ARCH) {
        ("macos", "aarch64") => "arm64",
        (_, other) => other,
    };
    format!("{system} {machine}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_comes_from_there_is_only_read() {
        assert_eq!(plain("a\u{1b}]52;c;AAAA\u{7}b\nc"), "a]52;c;AAAAbc");
        for good in ["box", "me@10.0.0.2", "me@[fe80::1]", "a-b.c_d"] {
            assert!(is_host(good), "{good}");
        }
        for bad in ["", "-oX", "$(id)", "x;id", "`id`", "a b", "a|b", "a'b"] {
            assert!(!is_host(bad), "{bad}");
        }
    }

    #[test]
    fn what_goes_to_the_shell_there_stays_one_word() {
        assert_eq!(quoted("a'b $c"), r"'a'\''b $c'");
        let way = Way {
            host: "box".into(),
            server: None,
            words: Words::default(),
        };
        let c = way.ssh("exec termos stream", false);
        let args: Vec<_> = c.as_std().get_args().map(|a| a.to_string_lossy()).collect();
        let n = args.len();
        assert_eq!((&*args[n - 3], &*args[n - 2]), ("--", "box"));
        assert!(args[n - 1].starts_with("exec sh -c 'PATH="), "{args:?}");
        assert!(args.iter().any(|a| a == "BatchMode=yes"));
    }
}
