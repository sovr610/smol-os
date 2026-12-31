// SPDX-License-Identifier: GPL-3.0-or-later
//! `termos mcp login|logout|list`: the MCP servers of TermOS's own agent, and
//! signing in to them (D-161). An agent's window opens `login` in a window of
//! its own (Ctrl+L); it is the same command in any shell, also over SSH, where
//! the user pastes the address at which their browser ended.

use std::io::{IsTerminal as _, Write as _};
use std::process::ExitCode;
use std::sync::Arc;

use anyhow::{Context as _, bail};
use secrecy::SecretString;
use termos_ai::mcp::oauth::{self, SignInError};
use termos_ai::mcp::tokens::{self, Entry, Mark, SignIns};
use termos_ai::secrets::SecretStore;
use termos_core::config::Config;
use termos_core::config::agents::McpServerConfig;
use termos_core::paths::Paths;
use termos_term::program_status::Kind;
use tokio::sync::mpsc;

use crate::agents::{For, open_store, pause, read_hidden, referenced};

#[derive(Debug, clap::Args)]
pub(crate) struct LoginArgs {
    /// Its name under [agents.mcp].
    name: String,
    /// Only print the address, and open nothing.
    #[arg(long)]
    no_browser: bool,
    /// Wait for Enter at the end (used by TermOS's windows).
    #[arg(long, hide = true)]
    pub(crate) wait: bool,
}

/// A window or shell where the user can answer.
fn on_a_terminal() -> anyhow::Result<()> {
    if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
        bail!("run this in a terminal: signing in needs you");
    }
    Ok(())
}

pub(crate) fn login(args: &LoginArgs, config: &Config, paths: &Paths) -> anyhow::Result<ExitCode> {
    let prepared = on_a_terminal().and_then(|()| Prepared::new(&args.name, config, paths));
    let prepared = match prepared {
        Ok(p) => p,
        Err(e) => return pause(args.wait, Err(e)),
    };
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let raw = Raw::begins()?;
    // An agent could else paste an address that ends at somebody else's
    // account. Before the first key is read: it can have done so already.
    let waits = crate::pane::Waits::begins(Kind::Auth);
    let mut keys = Keyboard::start(raw)?;
    let result = rt.block_on(prepared.sign_in(args, &mut keys));
    drop(waits);
    match (&result, args.wait) {
        (Ok(true), _) => used_by(&args.name, config),
        // The window closes when this ends: it is said first.
        (Err(e), true) => say(&format!("termos: {e:#}")),
        _ => {}
    }
    if args.wait {
        say("\n[press Enter to close]");
        rt.block_on(keys.enter());
    }
    drop(keys);
    match result {
        Ok(true) => Ok(ExitCode::SUCCESS),
        Ok(false) => Ok(ExitCode::FAILURE),
        Err(_) if args.wait => Ok(ExitCode::FAILURE),
        Err(e) => Err(e),
    }
}

/// Which servers there are, for a name that is none of them.
fn server<'a>(name: &str, config: &'a Config) -> anyhow::Result<&'a McpServerConfig> {
    let all = &config.agents.mcp;
    all.get(name).with_context(|| {
        let names: Vec<&str> = all.keys().map(String::as_str).collect();
        match names.is_empty() {
            true => format!("no MCP server named {name}: there is none under [agents.mcp] yet"),
            false => format!(
                "no MCP server named {name} under [agents.mcp]; there are {}",
                names.join(", ")
            ),
        }
    })
}

/// Asks for the passphrase of the secrets file when `name` is only there.
fn unlock_for(store: &SecretStore, name: &str) -> anyhow::Result<()> {
    if store.needs_passphrase(name) {
        let prompt = format!("Passphrase for {}", store.file().display());
        store.unlock(read_hidden(&prompt)?)?;
    }
    Ok(())
}

/// All that is needed before the page is opened: its code is good for a
/// minute or so, and does not wait for a passphrase.
struct Prepared {
    name: String,
    cfg: McpServerConfig,
    secret: Option<SecretString>,
    earlier: Option<Entry>,
    sign_ins: SignIns,
}

impl Prepared {
    fn new(name: &str, config: &Config, paths: &Paths) -> anyhow::Result<Self> {
        let cfg = server(name, config)?.clone();
        oauth::can_sign_in(name, &cfg)?;
        let kept_as = tokens::secret_name(name);
        if let Some((_, by)) = referenced(config).into_iter().find(|(n, _)| *n == kept_as) {
            bail!("the config uses the secret `{kept_as}` for {by}: give that one another name");
        }
        let store = open_store(config, paths, For::SignIn(name))?;
        let secret = match &cfg.client_secret {
            Some(r) => {
                unlock_for(&store, r.name())?;
                Some(store.get(r.name())?)
            }
            None => None,
        };
        let sign_ins = SignIns::new(&paths.state_dir, Arc::new(store));
        let mut earlier = None;
        if sign_ins.mark(name).is_some() {
            unlock_for(sign_ins.store(), &kept_as)?;
            earlier = sign_ins.load_any(name)?;
        }
        Ok(Self {
            name: name.to_owned(),
            cfg,
            secret,
            earlier,
            sign_ins,
        })
    }

    /// Whether the user is signed in; `false`: they stopped it.
    async fn sign_in(self, args: &LoginArgs, keys: &mut Keyboard) -> anyhow::Result<bool> {
        let name = &self.name;
        let at = self.cfg.url.as_deref().and_then(oauth::host);
        let at = at.unwrap_or_default();
        // It can take its time.
        say(&format!("Asking {at} how to sign in to {name}…\n"));
        let begin = oauth::begin(name, &self.cfg, self.secret, self.earlier);
        let waiting = tokio::select! {
            w = begin => w?,
            () = keys.stop() => return Ok(stopped()),
        };
        let page = waiting.page();
        let host = &page.host;
        say(&format!("{}\n", link(&page.url)));
        if page.looks_foreign {
            say(&format!(
                "{host} is written in letters of another script, which can look like a name you \
                 know. This is how it is spelled for computers: look closely."
            ));
        }
        let opened = if args.no_browser {
            Err("Open it in your browser".to_owned())
        } else {
            crate::opener::open_page(&page.url)
                .map_err(|why| format!("Open it in your browser: {why}"))
        };
        let how = match (opened, args.wait) {
            (Ok(()), _) => "It opens in your browser.".to_owned(),
            (Err(how), false) => format!("{how}."),
            // In a window of TermOS.
            (Err(how), true) => format!("{how}. Ctrl+click on the address opens it, or copies it."),
        };
        // A server can send the user to somebody else's page, and what they
        // allow there is for the server.
        let whom = match *host == at {
            true => String::new(),
            false => format!(" What you allow there is for {at}."),
        };
        // Below the address, which can push the rest out of a small window.
        say(&format!("The page is at {host}.{whom} {how}"));
        if page.is_known {
            say(&format!(
                "If the page does not know TermOS: Ctrl+C, then `termos mcp logout {name}`."
            ));
        }
        say(
            "TermOS waits, five minutes at most. If the browser ends at an address that does not \
             open (over SSH), paste that whole address here, then Enter. It is not shown. Ctrl+C \
             stops.",
        );
        let Keyboard { lines, stops, .. } = keys;
        let entry = tokio::select! {
            e = waiting.finish(lines, say) => e?,
            _ = stops.recv() => return Ok(stopped()),
        };
        self.sign_ins.keep(name, &entry).with_context(|| {
            format!("the sign-in to {name} worked, but TermOS could not keep it")
        })?;
        let lasts = self.sign_ins.mark(name).map(|m| lasts(&m));
        say(&format!(
            "Signed in to {name}. {} Kept in {}.",
            lasts.unwrap_or_default(),
            self.sign_ins.store().stored_in()
        ));
        Ok(true)
    }
}

fn stopped() -> bool {
    say("Stopped: nothing has changed.");
    false
}

/// Says how to give an agent the server when no profile has it.
fn used_by(name: &str, config: &Config) {
    let mut profiles = config.agents.profiles.values();
    if profiles.any(|p| p.mcp_servers.iter().any(|s| s == name)) {
        say("Go back to the agent's window: it connects by itself.");
    } else {
        say(&format!(
            "No agent uses it yet: add \"{name}\" to mcp-servers under [agents.profiles.<name>]."
        ));
    }
}

/// An address as a link in all of its rows: a small window shows only the
/// last of them, and over SSH the user's own terminal can open it.
fn link(url: &str) -> String {
    if crate::pane::reads_sequences() && termos_render::link::allowed(url) {
        format!("\x1b]8;;{url}\x1b\\{url}\x1b]8;;\x1b\\")
    } else {
        url.to_owned()
    }
}

/// Prints lines while the terminal is raw.
fn say(text: &str) {
    let width = crossterm::terminal::size().map_or(80, |(cols, _)| usize::from(cols));
    let mut out = std::io::stdout().lock();
    // A terminal that is gone needs no words.
    let _ = write!(out, "{}\r\n", folded(text, width).replace('\n', "\r\n"));
    let _ = out.flush();
}

/// `text` in lines that fit, broken between words. An address stays whole.
fn folded(text: &str, width: usize) -> String {
    let mut out = String::new();
    let mut used = 0;
    for part in text.split_inclusive([' ', '\n']) {
        let word = part.trim_end();
        let long = word.chars().count();
        if used > 0 && used + long >= width {
            out.truncate(out.trim_end_matches(' ').len());
            out.push('\n');
            used = 0;
        }
        out.push_str(part);
        used = if part.ends_with('\n') {
            0
        } else {
            used + part.chars().count()
        };
    }
    out
}

/// The keyboard until the end. One thread reads it, so that no key is lost
/// between two readers, and nothing of a pasted address is shown.
struct Keyboard {
    lines: mpsc::Receiver<SecretString>,
    stops: mpsc::Receiver<()>,
    _raw: Raw,
}

struct Raw;

impl Raw {
    fn begins() -> anyhow::Result<Self> {
        crossterm::terminal::enable_raw_mode().context("cannot read from the terminal")?;
        Ok(Self)
    }
}

impl Drop for Raw {
    fn drop(&mut self) {
        let _ = crossterm::terminal::disable_raw_mode();
    }
}

impl Keyboard {
    fn start(raw: Raw) -> anyhow::Result<Self> {
        let (line, lines) = mpsc::channel(8);
        let (stop, stops) = mpsc::channel(1);
        // It ends with the program.
        std::thread::Builder::new()
            .name("keyboard".into())
            .spawn(move || read_keys(&line, &stop))?;
        Ok(Self {
            lines,
            stops,
            _raw: raw,
        })
    }

    async fn stop(&mut self) {
        if self.stops.recv().await.is_none() {
            std::future::pending::<()>().await;
        }
    }

    /// Waits for the Enter that closes the window, and not for one from
    /// before.
    async fn enter(&mut self) {
        while self.lines.try_recv().is_ok() {}
        tokio::select! {
            _ = self.lines.recv() => {}
            _ = self.stops.recv() => {}
        }
    }
}

fn read_keys(line: &mpsc::Sender<SecretString>, stop: &mpsc::Sender<()>) {
    use crossterm::event::{Event, KeyCode, KeyEventKind, KeyModifiers, read};
    let mut text = String::new();
    loop {
        match read() {
            Ok(Event::Key(k)) if k.kind != KeyEventKind::Release => match k.code {
                KeyCode::Char('c') if k.modifiers.contains(KeyModifiers::CONTROL) => {
                    let _ = stop.try_send(());
                }
                // No letter, but with both, which is AltGr on Windows. The
                // end of a pasted line can be Ctrl+J.
                KeyCode::Char(_)
                    if k.modifiers.contains(KeyModifiers::CONTROL)
                        != k.modifiers.contains(KeyModifiers::ALT) => {}
                KeyCode::Enter => {
                    let typed = SecretString::from(std::mem::take(&mut text));
                    if line.blocking_send(typed).is_err() {
                        return;
                    }
                }
                KeyCode::Backspace => {
                    text.pop();
                }
                KeyCode::Char(c) => text.push(c),
                _ => {}
            },
            Ok(Event::Paste(p)) => text.push_str(&p),
            Ok(_) => {}
            // The terminal is gone.
            Err(_) => return,
        }
    }
}

/// Seconds since 1970 as a day here.
fn day(seconds: u64) -> String {
    let at = i64::try_from(seconds).ok();
    let at = at.and_then(|s| jiff::Timestamp::from_second(s).ok());
    at.map(|t| {
        let here = t.to_zoned_datetime(jiff::tz::TimeZone::system());
        here.strftime("%Y-%m-%d %H:%M").to_string()
    })
    .unwrap_or_default()
}

fn lasts(mark: &Mark) -> String {
    match (mark.renews, mark.until) {
        (true, _) => "TermOS renews it by itself.".into(),
        (false, Some(until)) => format!(
            "It lasts until {}, and the service does not renew it.",
            day(until)
        ),
        (false, None) => "The service does not say how long it lasts.".into(),
    }
}

pub(crate) fn logout(name: &str, config: &Config, paths: &Paths) -> anyhow::Result<ExitCode> {
    if !tokens::can_keep(name) {
        bail!("nobody can be signed in to {name}");
    }
    // Also for one that is not in the config any more.
    if tokens::mark(&paths.state_dir, name).is_none() {
        println!("You are not signed in to {name}.");
        return Ok(ExitCode::SUCCESS);
    }
    // A locked file from another time does not matter where the keyring has it.
    let kept_as = tokens::secret_name(name);
    let store = open_store(config, paths, For::Reading(&kept_as)).with_context(|| {
        format!(
            "your sign-in to {name} is in the locked secrets file, and stays there without its passphrase. Esc in the agent's window goes on without {name}; without {name} in `mcp-servers` it is not asked for"
        )
    })?;
    let sign_ins = SignIns::new(&paths.state_dir, Arc::new(store));
    let entry = sign_ins.load_any(name)?;
    let told = match &entry {
        Some(entry) => {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?;
            Some(rt.block_on(oauth::revoke(entry)))
        }
        None => None,
    };
    sign_ins.forget(name)?;
    println!("Signed out of {name}: TermOS has forgotten its tokens.");
    match told {
        Some(Ok(true)) => println!("The service has ended them, too."),
        Some(Ok(false)) => println!(
            "The service has no address to end them: take TermOS off its list of connected apps."
        ),
        Some(Err(why)) => println!(
            "The service could not be told ({why}): take TermOS off its list of connected apps."
        ),
        None => {}
    }
    Ok(ExitCode::SUCCESS)
}

/// The server whose sign-in is in the secret `name`, or a piece of it.
pub(crate) fn sign_in_of<'a>(name: &'a str, paths: &Paths) -> Option<&'a str> {
    let server = name.strip_prefix("mcp.")?.split('.').next()?;
    tokens::mark(&paths.state_dir, server).map(|_| server)
}

/// How a server is reached and who is signed in there.
fn state(name: &str, cfg: &McpServerConfig, mark: Option<&Mark>) -> String {
    if let Some(why) = oauth::problem(cfg) {
        return format!("cannot be used: {why}");
    }
    let Some(url) = &cfg.url else {
        return "runs on this computer".into();
    };
    if let Some(key) = &cfg.key {
        return format!("with the key {key}");
    }
    let Some(mark) = mark.filter(|m| m.url == *url) else {
        return match oauth::can_sign_in(name, cfg) {
            Ok(_) => "not signed in".into(),
            Err(SignInError::Config(why)) => format!("not signed in; {why}"),
            Err(why) => why.to_string(),
        };
    };
    if mark.is_over() {
        return "the sign-in has ended".into();
    }
    let since = day(mark.since);
    let since = since.split(' ').next().unwrap_or_default();
    match mark.until {
        Some(until) => format!("signed in at {} until {}", mark.host, day(until)),
        None if mark.renews => format!("signed in at {} since {since}, renews itself", mark.host),
        None => format!("signed in at {} since {since}", mark.host),
    }
}

pub(crate) fn list(config: &Config, paths: &Paths) -> ExitCode {
    let all = &config.agents.mcp;
    if all.is_empty() {
        println!("No MCP servers for TermOS's agent: see [agents.mcp] in docs/agents.md.");
    }
    let mut can_sign_in = false;
    let rows = all.iter().map(|(name, cfg)| {
        let mark = tokens::mark(&paths.state_dir, name);
        let at = cfg.url.as_deref().and_then(oauth::host);
        let at = at.or_else(|| cfg.command.first().cloned());
        let is_in = |m: &Mark| !m.is_over() && Some(&m.url) == cfg.url.as_ref();
        can_sign_in |= !mark.as_ref().is_some_and(is_in) && oauth::can_sign_in(name, cfg).is_ok();
        let state = state(name, cfg, mark.as_ref());
        [name.clone(), at.unwrap_or_default(), state]
    });
    let rows: Vec<[String; 3]> = rows.collect();
    // One long name does not push all the others away.
    let widest = |n: usize, most: usize| {
        let all = rows.iter().map(|r| r[n].chars().count());
        all.max().unwrap_or(0).min(most)
    };
    let (names, places) = (widest(0, 16), widest(1, 24));
    for [name, at, state] in &rows {
        println!("{name:<names$}  {at:<places$}  {state}");
    }
    if can_sign_in {
        println!("Where a server wants you to sign in: termos mcp login NAME");
    }
    ExitCode::SUCCESS
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg(text: &str) -> McpServerConfig {
        let text = format!("[agents.mcp.x]\n{text}\n");
        let config = Config::parse(&text, std::path::Path::new("config.toml")).expect("parses");
        config.agents.mcp["x"].clone()
    }

    fn mark(text: &str) -> Mark {
        let whole = format!(
            r#"{{"name": "x", "url": "https://mcp.example.com/mcp", "host": "example.com",
                "since": 0, "renews": false, "scopes": [], "id": "1"{text}}}"#
        );
        serde_json::from_str(&whole).expect("a mark")
    }

    #[test]
    fn the_list_says_how_each_server_stands() {
        const URL: &str = "url = \"https://mcp.example.com/mcp\"";
        for (server, mark, says) in [
            ("command = [\"srv\"]", None, "runs on this computer"),
            (URL, None, "not signed in"),
            (URL, Some(mark("")), "signed in at example.com since"),
            (URL, Some(mark(r#", "ended": true"#)), "has ended"),
            (URL, Some(mark(r#", "until": 1000"#)), "has ended"),
            (
                "url = \"https://other.example.com/mcp\"",
                Some(mark("")),
                "not signed in",
            ),
            (
                "url = \"http://mcp.example.com/mcp\"",
                None,
                "could read the sign-in",
            ),
            (
                "url = \"https://x\"\nkey = \"keyring:k\"",
                None,
                "keyring:k",
            ),
            (
                "url = \"https://x\"\nkey = \"keyring:k\"\nscopes = [\"a\"]",
                None,
                "cannot be used",
            ),
        ] {
            let said = state("x", &cfg(server), mark.as_ref());
            assert!(said.contains(says), "{server}: {said}");
        }
    }

    #[test]
    fn lines_break_between_words_and_addresses_nowhere() {
        assert_eq!(folded("one two three\nfour", 9), "one two\nthree\nfour");
        let address = "https://example.com/a-long-address";
        assert_eq!(
            folded(&format!("at x:\n\n{address}\n"), 9),
            format!("at x:\n\n{address}\n")
        );
        assert_eq!(folded("", 9), "");
    }

    #[test]
    fn it_says_how_long_a_sign_in_lasts() {
        assert!(lasts(&mark(r#""#)).contains("does not say"));
        let ends: Mark = {
            let mut v = serde_json::to_value(mark("")).expect("json");
            v["until"] = 1_800_000_000u64.into();
            serde_json::from_value(v).expect("a mark")
        };
        assert!(lasts(&ends).contains("until 2027-01-1"), "{}", lasts(&ends));
    }
}
