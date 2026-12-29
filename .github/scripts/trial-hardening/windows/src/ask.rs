// SPDX-License-Identifier: GPL-3.0-or-later
//! The questions of the trial.

use std::io;
use std::net::{SocketAddr, TcpListener};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::windows::named_pipe::NamedPipeServer;

use crate::text::{Seen, TALK, access_list, one_line, seen};
use crate::win::{self, Access, Capability, Child, Container, PipeMaker, Start, Watched, until};
use crate::{answers::Answers, inside, scripts};

const LIMIT: Duration = Duration::from_secs(30);
/// Another process has as long to come or go.
const SOON: Duration = Duration::from_secs(20);
const NO_NETWORK: &[Capability] = &[];

type Tried<T> = Result<T, String>;

fn text(e: io::Error) -> String {
    e.to_string()
}

/// The folders of the trial.
struct Place {
    base: PathBuf,
    plugin: PathBuf,
    data: PathBuf,
    program: String,
    count: AtomicU32,
}

impl Drop for Place {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.base);
    }
}

impl Place {
    fn new(parent: &Path) -> io::Result<Self> {
        let base = parent.join(format!("termos-trial-{}", std::process::id()));
        let (plugin, data) = (base.join("plugin"), base.join("data"));
        std::fs::create_dir_all(&plugin)?;
        std::fs::create_dir_all(&data)?;
        std::fs::create_dir_all(base.join("out"))?;
        let program = plugin.join("trial.exe");
        std::fs::copy(std::env::current_exe()?, &program)?;
        Ok(Self {
            base,
            plugin,
            data,
            program: program.display().to_string(),
            count: AtomicU32::new(0),
        })
    }

    fn out(&self) -> PathBuf {
        let n = self.count.fetch_add(1, Ordering::Relaxed);
        self.base.join("out").join(format!("{n}.txt"))
    }

    fn start(
        &self,
        container: Option<&Container>,
        capabilities: &[Capability],
        argv: &[String],
        job: bool,
    ) -> Tried<(Child, PathBuf)> {
        let out = self.out();
        let how = Start {
            container,
            capabilities,
            folder: &self.plugin,
            out: &out,
            job,
        };
        let child = win::start(argv, &how).map_err(|e| format!("it does not start: {e}"))?;
        Ok((child, out))
    }

    /// Runs a program to its end and reads what it says.
    fn run(
        &self,
        container: Option<&Container>,
        capabilities: &[Capability],
        argv: &[String],
    ) -> Seen {
        let (child, out) = match self.start(container, capabilities, argv, true) {
            Ok(started) => started,
            Err(why) => return Seen::Silent(why),
        };
        let end = match child.wait(LIMIT) {
            Some(code) => format!("exit {code:#x}"),
            None => format!("stopped after {} s", LIMIT.as_secs()),
        };
        child.end();
        seen(&read(&out), &end)
    }

    /// Has this program do one thing.
    fn act(
        &self,
        container: Option<&Container>,
        capabilities: &[Capability],
        what: &[&str],
    ) -> Seen {
        self.run(container, capabilities, &self.line("inside", what))
    }

    fn line(&self, mode: &str, what: &[&str]) -> Vec<String> {
        let mut argv = vec![self.program.clone(), mode.to_owned()];
        argv.extend(what.iter().map(|w| (*w).to_owned()));
        argv
    }
}

fn read(path: &Path) -> String {
    String::from_utf8_lossy(&std::fs::read(path).unwrap_or_default()).into_owned()
}

/// A server on a pipe that answers each line with the same, as TermOS's own
/// is built: the first instance claims the name, each client gets one.
struct Server {
    name: String,
    stop: Option<tokio::sync::oneshot::Sender<()>>,
    thread: Option<std::thread::JoinHandle<()>>,
    /// What it noticed: who came, and whether it could go on.
    notes: Arc<Mutex<Vec<String>>>,
}

impl Drop for Server {
    fn drop(&mut self) {
        drop(self.stop.take());
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn note(notes: &Mutex<Vec<String>>, what: String) {
    if let Ok(mut notes) = notes.lock() {
        notes.push(what);
    }
}

impl Server {
    fn new(sddl: &str) -> Tried<Self> {
        static COUNT: AtomicU32 = AtomicU32::new(0);
        let name = format!(
            r"\\.\pipe\termos-trial-{}-{}",
            std::process::id(),
            COUNT.fetch_add(1, Ordering::Relaxed)
        );
        let maker = PipeMaker::new(&name, sddl).map_err(|e| format!("{sddl}: {e}"))?;
        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        let (ready, is_ready) = mpsc::channel();
        let notes = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&notes);
        let thread = std::thread::spawn(move || {
            let runtime = match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(runtime) => runtime,
                Err(e) => {
                    let _ = ready.send(Err(text(e)));
                    return;
                }
            };
            runtime.block_on(async move {
                match maker.make(true) {
                    Ok(first) => {
                        let _ = ready.send(Ok(()));
                        tokio::spawn(accept(maker, first, seen));
                        let _ = stopped.await;
                    }
                    Err(e) => {
                        let _ = ready.send(Err(text(e)));
                    }
                }
            });
        });
        let server = Self {
            name,
            stop: Some(stop),
            thread: Some(thread),
            notes,
        };
        match is_ready.recv_timeout(SOON) {
            Ok(Ok(())) => Ok(server),
            Ok(Err(e)) => Err(format!("the pipe cannot be made: {e}")),
            Err(e) => Err(format!("the server does not start: {e}")),
        }
    }

    fn notes(&self) -> String {
        self.notes.lock().map(|n| n.join("; ")).unwrap_or_default()
    }
}

async fn accept(maker: PipeMaker, mut pipe: NamedPipeServer, notes: Arc<Mutex<Vec<String>>>) {
    use std::os::windows::io::AsRawHandle as _;
    loop {
        if let Err(e) = pipe.connect().await {
            note(&notes, format!("a client was lost: {e}"));
        }
        let who = match (win::client_user(pipe.as_raw_handle()), win::current_user()) {
            (Ok(client), Ok(user)) if client == user => "the same user".into(),
            (Ok(client), _) => format!("another user, {client}"),
            (Err(e), _) => format!("nobody knows: {e}"),
        };
        note(&notes, format!("the server sees {who}"));
        let next = maker.make(false);
        tokio::spawn(answer(pipe));
        match next {
            Ok(next) => pipe = next,
            Err(e) => {
                note(&notes, format!("no second instance for the server: {e}"));
                return;
            }
        }
    }
}

async fn answer(mut pipe: NamedPipeServer) {
    let mut data = [0u8; 256];
    // Until the client closes: what is in a closed pipe can be lost.
    while let Ok(n) = pipe.read(&mut data).await {
        let reply = [b"echo: ", &data[..n]].concat();
        if n == 0 || pipe.write_all(&reply).await.is_err() {
            return;
        }
    }
}

/// A server on this computer, out here, that greets.
fn greeter() -> Tried<SocketAddr> {
    let server = TcpListener::bind("127.0.0.1:0").map_err(text)?;
    let to = server.local_addr().map_err(text)?;
    std::thread::spawn(move || inside::greet(&server));
    Ok(to)
}

/// `parent` is where the trial makes its folders: in the user's profile, as a
/// plugin's are.
pub fn ask(a: &mut Answers, parent: &Path, short: bool) {
    let made = (|| -> io::Result<_> {
        let place = Place::new(parent)?;
        let id = std::process::id();
        let begin = Instant::now();
        let plugin = Container::make(&format!("TermOS.Trial.{id}.one"))?;
        let took = begin.elapsed();
        let other = Container::make(&format!("TermOS.Trial.{id}.two"))?;
        for c in [&plugin, &other] {
            c.grant(&place.plugin, Access::Read)?;
        }
        plugin.grant(&place.data, Access::Write)?;
        Ok((place, plugin, other, took))
    })();
    let question = "a container can be made and given folders";
    let (place, plugin, other, took) = match made {
        Ok(made) => made,
        Err(e) => return a.broken(question, &text(e)),
    };
    a.say(question, &format!("YES ({} ms to make)", took.as_millis()));
    let first = place.act(Some(&plugin), NO_NETWORK, &["hello"]);
    if !matches!(first, Seen::Did(_)) {
        return a.broken("a program starts in the container", &format!("{first:?}"));
    }
    a.door("a program starts in the container", first);

    let _ = pipes(a, &place, &plugin, &other).map_err(|e| a.broken("the pipes", &e));
    let _ = files(a, &place, &plugin, &other).map_err(|e| a.broken("the files", &e));
    let _ = network(a, &place, &plugin, &other).map_err(|e| a.broken("the network", &e));
    let _ = stopping(a, &place, &plugin).map_err(|e| a.broken("stopping", &e));
    names(a);
    starts(a, &place, &plugin);
    if !short {
        let _ = python(a, &place, &plugin).map_err(|e| a.broken("python", &e));
        let _ = node(a, &place, &plugin).map_err(|e| a.broken("node", &e));
        toolchains(a, &plugin);
    }
}

fn pipes(a: &mut Answers, place: &Place, plugin: &Container, other: &Container) -> Tried<()> {
    let user = win::current_user().map_err(text)?;
    let (own, theirs) = (plugin.text.clone(), other.text.clone());
    let talk = |c: Option<&Container>, s: &Server| place.act(c, NO_NETWORK, &["pipe", &s.name]);
    let instance = |s: &Server| place.act(Some(plugin), NO_NETWORK, &["make-pipe", &s.name]);

    // As the session's pipe is today.
    let s = Server::new(&access_list(&[("GA", &user)], None))?;
    a.control(talk(None, &s), "a program outside talks over a pipe")?;
    a.denied(
        "a pipe for the user alone is closed to the container",
        talk(Some(plugin), &s),
    );

    // As the plugin's own would be.
    let s = Server::new(&access_list(&[("GA", &user), (TALK, &own)], None))?;
    a.door(
        "with 0x12019b for the container, a program in it talks both ways",
        talk(Some(plugin), &s),
    );
    a.door(
        "with 0x12019b for the container, a second program talks after the first",
        talk(Some(plugin), &s),
    );
    a.door(
        "a program outside can make an instance of the pipe",
        place.act(None, NO_NETWORK, &["make-pipe", &s.name]),
    );
    a.say(
        "what the server saw of the programs in the container",
        &s.notes(),
    );
    a.denied(
        "with 0x12019b for the container, it cannot make an instance of the pipe",
        instance(&s),
    );
    a.denied(
        "another container does not open the pipe",
        talk(Some(other), &s),
    );
    let two = Server::new(&access_list(&[("GA", &user), (TALK, &theirs)], None))?;
    a.denied(
        "the container does not open the pipe of another",
        talk(Some(plugin), &two),
    );

    // As the design has it: the server is the user too, and needs the right to
    // make its next instance.
    match Server::new(&access_list(&[(TALK, &user), (TALK, &own)], None)) {
        Ok(s) => {
            let came = talk(Some(plugin), &s);
            a.door("with 0x12019b for the user too, a program talks", came);
            let notes = s.notes();
            let good = if notes.contains("no second") {
                "NO"
            } else {
                "YES"
            };
            a.say(
                "with 0x12019b for the user too, the server can serve a second client",
                &format!("{good} ({notes})"),
            );
        }
        Err(e) => a.say(
            "with 0x12019b for the user too, a program talks",
            &format!("NO ({e})"),
        ),
    }

    for (rights, name) in [("GRGW", "read and write in general"), ("GA", "everything")] {
        let s = Server::new(&access_list(&[("GA", &user), (rights, &own)], None))?;
        a.denied(
            &format!("with {name} for the container, it makes no instance"),
            instance(&s),
        );
    }
    // S-1-15-2-1: every container.
    let s = Server::new(&access_list(&[("GA", &user), (TALK, "S-1-15-2-1")], None))?;
    a.denied(
        "with every container named, another one stays out",
        talk(Some(other), &s),
    );
    for (label, name) in [("ME", "medium"), ("LW", "low"), ("HI", "high")] {
        let list = access_list(&[("GA", &user), (TALK, &own)], Some(label));
        let q = format!("with a {name} label on the pipe, a program in the container talks");
        match Server::new(&list) {
            Ok(s) => a.door(&q, talk(Some(plugin), &s)),
            Err(e) => a.say(&q, &format!("not tried: {e}")),
        }
    }

    let id = std::process::id();
    let mut make = |q: &str, name: String| {
        let came = place.act(Some(plugin), NO_NETWORK, &["make-pipe", &name]);
        a.door(q, came);
    };
    make(
        "the container makes a pipe of its own with a plain name",
        format!(r"\\.\pipe\trial-own-{id}"),
    );
    make(
        "the container makes a pipe of its own with a name in LOCAL",
        format!(r"\\.\pipe\LOCAL\trial-own-{id}"),
    );
    Ok(())
}

fn files(a: &mut Answers, place: &Place, plugin: &Container, other: &Container) -> Tried<()> {
    let path = |p: &Path| p.display().to_string();
    let act =
        |c: &Container, what: &str, p: &Path| place.act(Some(c), NO_NETWORK, &[what, &path(p)]);
    let secret = place.base.join("secret");
    std::fs::write(&secret, "secret").map_err(text)?;
    a.control(
        place.act(None, NO_NETWORK, &["read", &path(&secret)]),
        "a file is read outside",
    )?;
    a.denied(
        "a file in the profile is not read",
        act(plugin, "read", &secret),
    );
    a.denied(
        "the folder of its own program is not written",
        act(plugin, "write", &place.plugin.join("new")),
    );
    let own = place.data.join("own");
    a.door("its data folder is written", act(plugin, "write", &own));
    a.denied(
        "another container does not read there",
        act(other, "read", &own),
    );

    // `~/.cargo` with its credentials, for agents' commands and for plugins.
    let tools = place.base.join("tools");
    std::fs::create_dir_all(&tools).map_err(text)?;
    let (key, tool) = (tools.join("credentials.toml"), tools.join("tool"));
    std::fs::write(&key, "secret").map_err(text)?;
    std::fs::write(&tool, "tool").map_err(text)?;
    plugin.grant(&tools, Access::Read).map_err(text)?;
    a.control(
        act(plugin, "read", &key),
        "a file in a granted folder is read",
    )?;
    plugin
        .hide(&key)
        .map_err(|e| format!("hiding a file: {e}"))?;
    a.denied(
        "a hidden file in a granted folder is not read",
        act(plugin, "read", &key),
    );
    a.door(
        "the file beside a hidden one is read",
        act(plugin, "read", &tool),
    );
    std::fs::write(&key, "new secret").map_err(text)?;
    a.denied(
        "a hidden file is not read after it was written again",
        act(plugin, "read", &key),
    );
    a.control(
        place.act(None, NO_NETWORK, &["read", &path(&key)]),
        "the user reads the hidden file",
    )?;
    // Granting the folder again passes its list on to what is inside.
    plugin.grant(&tools, Access::Read).map_err(text)?;
    a.denied(
        "a hidden file is not read after its folder was granted again",
        act(plugin, "read", &key),
    );
    let fresh = tools.join("credentials.tmp");
    std::fs::write(&fresh, "newest secret").map_err(text)?;
    std::fs::rename(&fresh, &key).map_err(text)?;
    a.denied(
        "a hidden file is not read after a new file took its place",
        act(plugin, "read", &key),
    );
    Ok(())
}

fn network(a: &mut Answers, place: &Place, plugin: &Container, other: &Container) -> Tried<()> {
    let site = ["connect", "github.com", "443"];
    let address = ["connect", "1.1.1.1", "443"];
    let outside = place.act(None, NO_NETWORK, &address);
    let reachable = matches!(outside, Seen::Did(_));
    a.control(
        place.act(None, NO_NETWORK, &site),
        "a website is reached outside",
    )?;
    a.wall(
        "without a capability, no website is reached",
        place.act(Some(plugin), NO_NETWORK, &site),
    );
    if reachable {
        a.wall(
            "without a capability, no bare address is reached",
            place.act(Some(plugin), NO_NETWORK, &address),
        );
    }
    a.door(
        "with internetClient, a website is reached",
        place.act(Some(plugin), &[Capability::Internet], &site),
    );

    let here = greeter()?.port().to_string();
    let all = [Capability::Internet, Capability::PrivateNetwork];
    for capabilities in [&all[..0], &all[..1], &all[1..], &all[..]] {
        let names: Vec<&str> = capabilities.iter().map(|c| c.name()).collect();
        let with = if names.is_empty() {
            "no capability".to_owned()
        } else {
            names.join(" and ")
        };
        a.door(
            &format!("with {with}, a program reaches itself on 127.0.0.1"),
            place.act(Some(plugin), capabilities, &["loop"]),
        );
        let q = format!("with {with}, two programs in one container reach each other on 127.0.0.1");
        let line = place.line("inside", &["serve"]);
        let (server, out) = place.start(Some(plugin), capabilities, &line, true)?;
        let port = until(SOON, || {
            read(&out)
                .lines()
                .find_map(|l| Some(l.strip_prefix("port ")?.trim().to_owned()))
        });
        let Some(port) = port else {
            a.say(
                &q,
                &format!("NO (no server: {:?})", seen(&read(&out), "it runs")),
            );
            continue;
        };
        let to = ["connect", "127.0.0.1", &port];
        a.door(&q, place.act(Some(plugin), capabilities, &to));
        a.wall(
            &format!("with {with}, another container does not reach it"),
            place.act(Some(other), capabilities, &to),
        );
        a.wall(
            &format!("with {with}, a program outside does not reach it"),
            place.act(None, NO_NETWORK, &to),
        );
        server.end();
        a.wall(
            &format!("with {with}, a program in the container does not reach a server outside on 127.0.0.1"),
            place.act(Some(plugin), capabilities, &["connect", "127.0.0.1", &here]),
        );
    }
    Ok(())
}

/// Starts a tree of three programs and waits until all are there.
fn tree(
    place: &Place,
    container: Option<&Container>,
    argv: &[String],
    job: bool,
) -> Tried<(Child, Vec<Watched>)> {
    let (child, out) = place.start(container, NO_NETWORK, argv, job)?;
    let pids = || -> Vec<u32> {
        let said = read(&out);
        said.lines()
            .filter_map(|l| l.strip_prefix("pid ")?.trim().parse().ok())
            .collect()
    };
    if until(SOON, || (pids().len() >= 3).then_some(())).is_none() {
        child.end();
        return Err(format!("no tree of three: {}", one_line(&read(&out))));
    }
    let watched: io::Result<Vec<_>> = pids().into_iter().map(Watched::new).collect();
    match watched {
        Ok(watched) => Ok((child, watched)),
        Err(e) => {
            child.end();
            Err(format!("cannot watch the programs: {e}"))
        }
    }
}

fn stopping(a: &mut Answers, place: &Place, plugin: &Container) -> Tried<()> {
    let line = place.line("inside", &["tree", "2"]);
    let left =
        |watched: &[Watched], limit| watched.iter().filter(|w| !w.ends_within(limit)).count();

    let (child, watched) = tree(place, Some(plugin), &line, false)?;
    child.end();
    child.wait(SOON);
    let still = left(&watched, Duration::from_secs(1));
    for w in &watched {
        w.end();
    }
    let good = if still == 0 { "YES" } else { "NO" };
    a.say(
        "without a job, stopping the first ends all",
        &format!("{good} ({still} of 3 go on)"),
    );

    let ended = |watched: &[Watched]| match left(watched, SOON) {
        0 => Seen::Did("all three ended".into()),
        n => Seen::Refused(format!("{n} of 3 go on")),
    };
    let (child, watched) = tree(place, Some(plugin), &line, true)?;
    child.end();
    a.door("ending the job ends all of them", ended(&watched));
    let (child, watched) = tree(place, Some(plugin), &line, true)?;
    drop(child);
    a.door(
        "losing the job's last handle ends all of them, as when TermOS ends",
        ended(&watched),
    );

    // As with `termos sandbox run`: a helper outside the container, whose own
    // job holds the plugin, in the job of the server.
    let q = "ending a job around the helper ends what is in the helper's own job";
    let name = plugin.name().replace(".one", ".three");
    let helper = place.line("helper", &[&name]);
    match tree(place, None, &helper, true) {
        Ok((child, watched)) => {
            child.end();
            a.door(q, ended(&watched));
        }
        Err(e) => a.broken(q, &e),
    }
    // The helper was ended before it could take its container away.
    drop(Container::make(&name));
    Ok(())
}

/// What the helper of the last question does.
pub fn helper(name: &str) -> io::Result<u32> {
    let container = Container::make(name)?;
    let program = std::env::current_exe()?;
    let folder = program
        .parent()
        .ok_or_else(|| io::Error::other("no folder"))?;
    container.grant(folder, Access::Read)?;
    let out = folder.with_file_name(format!("helper-{}.txt", std::process::id()));
    let argv = ["inside", "tree", "2"].map(String::from);
    let argv: Vec<String> = std::iter::once(program.display().to_string())
        .chain(argv)
        .collect();
    let how = Start {
        container: Some(&container),
        capabilities: NO_NETWORK,
        folder,
        out: &out,
        job: true,
    };
    let child = win::start(&argv, &how)?;
    // Passed on, since each child of the trial writes into a file of its own.
    until(SOON, || {
        (read(&out).lines().filter(|l| l.starts_with("pid ")).count() >= 3).then_some(())
    });
    print!("{}", read(&out));
    Ok(child.wait(Duration::from_secs(300)).unwrap_or(1))
}

fn names(a: &mut Answers) {
    // `TermOS.Plugin.`, 16 digits, a dot, a name of 32.
    let long = format!(
        "TermOS.Plugin.{:016x}.{}",
        std::process::id(),
        "a-b_c".repeat(7)
    );
    for (length, what) in [
        (63, "a name of 63 characters with - and _"),
        (64, "a name of 64 characters"),
        (65, "a name of 65 characters"),
    ] {
        let name: String = long
            .chars()
            .chain(std::iter::repeat('x'))
            .take(length)
            .collect();
        let came = match Container::make(&name) {
            Ok(_) => Seen::Did(String::new()),
            Err(e) => Seen::Refused(text(e)),
        };
        a.door(&format!("a container can have {what}"), came);
    }
}

fn starts(a: &mut Answers, place: &Place, plugin: &Container) {
    let middle = |container: Option<&Container>| {
        let mut all: Vec<u128> = (0..15)
            .map(|_| {
                let begin = Instant::now();
                place.act(container, NO_NETWORK, &["hello"]);
                begin.elapsed().as_millis()
            })
            .collect();
        all.sort_unstable();
        all[all.len() / 2]
    };
    a.say(
        "how long a program takes from start to end",
        &format!(
            "{} ms in the container, {} ms outside",
            middle(Some(plugin)),
            middle(None)
        ),
    );
}

/// Grants a folder and says how long that took; how many files, too.
fn grant_timed(a: &mut Answers, plugin: &Container, folder: &Path) -> bool {
    let (mut files, mut bytes, mut todo) = (0u32, 0u64, vec![folder.to_owned()]);
    while let Some(dir) = todo.pop() {
        for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            files += 1;
            match entry.metadata() {
                // Not what lies behind a link.
                Ok(m) if m.is_dir() => todo.push(entry.path()),
                Ok(m) => bytes += m.len(),
                Err(_) => {}
            }
        }
    }
    let begin = Instant::now();
    let done = plugin.grant(folder, Access::Read);
    let took = begin.elapsed().as_millis();
    let q = format!("how long granting {} takes", folder.display());
    let size = format!("{files} files and folders, {} MB", bytes >> 20);
    match &done {
        Ok(()) => a.say(&q, &format!("{took} ms ({size})")),
        Err(e) => a.say(&q, &format!("not granted: {e} ({size})")),
    }
    done.is_ok()
}

fn revoke_timed(a: &mut Answers, plugin: &Container, folder: &Path) {
    let begin = Instant::now();
    let done = plugin.revoke(folder);
    let took = begin.elapsed().as_millis();
    let said = done.map_or_else(
        |e| format!("not taken back: {e}"),
        |()| format!("{took} ms"),
    );
    a.say(
        &format!("how long taking back {} takes", folder.display()),
        &said,
    );
}

/// The first `name` on `PATH` that is a real program: the Store's stand-ins
/// are links of no length.
fn find(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|dir| dir.join(name))
        .find(|p| p.metadata().is_ok_and(|m| m.len() > 0))
        .map(|p| {
            let real = p.canonicalize().unwrap_or(p);
            // Without the prefix that `canonicalize` adds, which many
            // programs do not take.
            let text = real.display().to_string();
            text.strip_prefix(r"\\?\")
                .map(PathBuf::from)
                .unwrap_or(real)
        })
}

fn python(a: &mut Answers, place: &Place, plugin: &Container) -> Tried<()> {
    let Some(program) = find("python.exe") else {
        a.say("python", "not tried: there is none here");
        return Ok(());
    };
    let home = program.parent().ok_or("python has no folder")?.to_owned();
    a.say("which python", &program.display().to_string());
    let user = win::current_user().map_err(text)?;
    let server = Server::new(&access_list(&[("GA", &user), (TALK, &plugin.text)], None))?;
    let line = |file: &str| -> Vec<String> {
        let script = place.plugin.join(file).display().to_string();
        vec![program.display().to_string(), script, server.name.clone()]
    };
    let programs = scripts::all_python();
    for (file, _, body) in &programs {
        std::fs::write(place.plugin.join(file), body).map_err(text)?;
    }
    a.control(
        place.run(None, NO_NETWORK, &line("pipe.py")),
        "python talks over the pipe outside",
    )?;
    let bare = place.run(Some(plugin), NO_NETWORK, &line("start.py"));
    a.door("python starts without its folder being granted", bare);
    if !grant_timed(a, plugin, &home) {
        return Ok(());
    }
    for (file, question, _) in &programs {
        // Not what the container is to blame for.
        if let Seen::Refused(e) | Seen::Silent(e) = place.run(None, NO_NETWORK, &line(file)) {
            a.say(
                &format!("python {question}"),
                &format!("not tried: it fails outside too ({e})"),
            );
            continue;
        }
        let offline = place.run(Some(plugin), NO_NETWORK, &line(file));
        let failed = !matches!(offline, Seen::Did(_));
        a.door(&format!("python {question}"), offline);
        if failed {
            let online = place.run(Some(plugin), &[Capability::Internet], &line(file));
            a.door(&format!("python {question}, with internetClient"), online);
        }
    }
    revoke_timed(a, plugin, &home);
    Ok(())
}

fn node(a: &mut Answers, place: &Place, plugin: &Container) -> Tried<()> {
    let Some(program) = find("node.exe") else {
        a.say("node", "not tried: there is none here");
        return Ok(());
    };
    let home = program.parent().ok_or("node has no folder")?.to_owned();
    a.say("which node", &program.display().to_string());
    let user = win::current_user().map_err(text)?;
    let server = Server::new(&access_list(&[("GA", &user), (TALK, &plugin.text)], None))?;
    let programs = scripts::all_node();
    for (file, _, body) in &programs {
        std::fs::write(place.plugin.join(file), body).map_err(text)?;
    }
    std::fs::write(place.plugin.join("part.js"), "module.exports = 'part';").map_err(text)?;
    let line = |flags: &[&str], file: &str| -> Vec<String> {
        let mut argv = vec![program.display().to_string()];
        argv.extend(flags.iter().map(|f| (*f).to_owned()));
        argv.push(place.plugin.join(file).display().to_string());
        argv.push(server.name.clone());
        argv
    };
    a.control(
        place.run(None, NO_NETWORK, &line(&[], "pipe.js")),
        "node talks over the pipe outside",
    )?;
    let version = vec![
        program.display().to_string(),
        "-e".into(),
        "console.log('trial: did run')".into(),
    ];
    a.door(
        "node starts without its folder being granted",
        place.run(Some(plugin), NO_NETWORK, &version),
    );
    let granted = grant_timed(a, plugin, &home);

    let real = ["--preserve-symlinks", "--preserve-symlinks-main"];
    a.door(
        "node starts a script",
        place.run(Some(plugin), NO_NETWORK, &line(&[], "start.js")),
    );
    let flagged = place.run(Some(plugin), NO_NETWORK, &line(&real, "start.js"));
    a.door(
        "node starts a script with --preserve-symlinks and --preserve-symlinks-main",
        flagged.clone(),
    );

    // It asks what each folder above the script is. In the profile the user
    // may allow that; above it only an administrator.
    let profile = std::env::var_os("USERPROFILE")
        .map(PathBuf::from)
        .unwrap_or_default();
    let above: Vec<PathBuf> = place
        .plugin
        .ancestors()
        .skip(1)
        .map(PathBuf::from)
        .collect();
    let (own, top): (Vec<_>, Vec<_>) = above.into_iter().partition(|p| p.starts_with(&profile));
    let mut open = Vec::new();
    for (folders, name) in [(own, "in the profile"), (top, "up to the disk")] {
        let q = format!("node starts a script when the folders above it, {name}, may be looked at");
        let mut refused = Vec::new();
        for folder in folders {
            match plugin.look(&folder) {
                Ok(old) => open.push((folder, old)),
                Err(e) => refused.push(format!("{}: {e}", folder.display())),
            }
        }
        let came = place.run(Some(plugin), NO_NETWORK, &line(&[], "start.js"));
        if refused.is_empty() {
            a.door(&q, came);
        } else {
            a.say(
                &q,
                &format!("{came:?}; not granted: {}", refused.join("; ")),
            );
        }
    }
    let plain = place.run(Some(plugin), NO_NETWORK, &line(&[], "start.js"));
    for (folder, old) in &open {
        win::put_back(folder, old).map_err(text)?;
    }
    // The rest with what works without an administrator, if anything does.
    let works = |seen: &Seen| matches!(seen, Seen::Did(_));
    let (flags, again): (&[&str], bool) = if works(&flagged) {
        (&real, false)
    } else {
        (&[], works(&plain))
    };
    if again {
        for (folder, _) in &open {
            plugin.look(folder).map_err(text)?;
        }
    }
    for (file, question, _) in programs.iter().skip(1) {
        if let Seen::Refused(e) | Seen::Silent(e) = place.run(None, NO_NETWORK, &line(flags, file))
        {
            a.say(
                &format!("node {question}"),
                &format!("not tried: it fails outside too ({e})"),
            );
            continue;
        }
        a.door(
            &format!("node {question}"),
            place.run(Some(plugin), NO_NETWORK, &line(flags, file)),
        );
    }
    if again {
        for (folder, old) in &open {
            win::put_back(folder, old).map_err(text)?;
        }
    }
    if granted {
        revoke_timed(a, plugin, &home);
    }
    Ok(())
}

/// What the helper grants today to each container when these are on `PATH`.
fn toolchains(a: &mut Answers, plugin: &Container) {
    let Some(home) = std::env::var_os("USERPROFILE").map(PathBuf::from) else {
        return;
    };
    for name in [".cargo", ".rustup"] {
        let folder = home.join(name);
        if folder.is_dir() && grant_timed(a, plugin, &folder) {
            revoke_timed(a, plugin, &folder);
        }
    }
}
