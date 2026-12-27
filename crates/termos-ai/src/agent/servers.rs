// SPDX-License-Identifier: GPL-3.0-or-later
//! MCP servers in a session (D-161): their keys, a sign-in that is wanted,
//! the way back after it, and what they ask while one of their tools runs.

use std::collections::{BTreeSet, VecDeque};

use termos_core::config::agents::{EnvValue, McpServerConfig};

use super::*;
use crate::mcp::oauth;
use crate::mcp::questions::{Answer as Given, Ask, Asked, Heard};
use crate::mcp::tokens::{SignIns, can_keep, secret_name};
use crate::mcp::{SignedOut, Why};
use crate::ui::human as human_tokens;

/// A question of a server, in the window.
#[derive(Debug, Clone, PartialEq)]
pub struct Shown {
    pub id: QuestionId,
    /// By its name in the config, whatever it calls itself.
    pub server: String,
    pub ask: Ask,
    /// So many wait behind it.
    pub more: usize,
}

/// What a session knows of its servers besides their tools.
pub(super) struct Servers {
    configs: BTreeMap<String, McpServerConfig>,
    /// What they ask.
    asked: mpsc::UnboundedReceiver<Heard>,
    secrets: Arc<SecretSlot>,
    sign_ins: Option<Arc<SignIns>>,
    /// Where the user was told to sign in.
    told: BTreeMap<String, SignedOut>,
    /// Those that did not connect after a sign-in, by its id.
    failed: BTreeMap<String, String>,
    /// Those whose sign-in the user did not unlock, by its id.
    locked: BTreeMap<String, String>,
}

/// What is there before the servers start.
pub(super) struct Before {
    pub servers: Servers,
    /// By the names of the secrets.
    pub keys: BTreeMap<String, SecretString>,
    pub asks: Option<mpsc::UnboundedSender<Heard>>,
    /// The user goes on without them: what they need is in the locked secrets
    /// file.
    pub left_out: BTreeSet<String>,
}

impl Before {
    pub(super) fn sign_ins(&self) -> Option<Arc<SignIns>> {
        self.servers.sign_ins.clone()
    }
}

/// Reads what the servers of `profile` need from the secret store. What
/// cannot be read is said, and those servers do not start.
pub(super) async fn prepare(
    launch: &Launch,
    profile: &ProfileConfig,
    redactor: &mut Redactor,
    shared: &Shared,
    rx: &mut mpsc::UnboundedReceiver<Input>,
) -> Result<Before, Option<String>> {
    let (tx, asked) = mpsc::unbounded_channel();
    let mut before = Before {
        servers: Servers {
            configs: BTreeMap::new(),
            asked,
            secrets: Arc::clone(&launch.secrets),
            sign_ins: None,
            told: BTreeMap::new(),
            failed: BTreeMap::new(),
            locked: BTreeMap::new(),
        },
        keys: BTreeMap::new(),
        asks: Some(tx),
        left_out: BTreeSet::new(),
    };
    // Nobody could answer, and none is started.
    if launch.headless.is_on() {
        return Ok(before);
    }
    let all = &launch.agents.mcp;
    let named = profile.mcp_servers.iter();
    let named = named.filter_map(|n| Some((n.clone(), all.get(n)?.clone())));
    before.servers.configs = named.collect();
    for (name, cfg) in &before.servers.configs {
        let of_env = cfg.env.values().filter_map(|v| match v {
            EnvValue::Secret(r) => Some(r),
            EnvValue::Plain(_) => None,
        });
        // The secret of a `client-id` is kept with the sign-in.
        for r in cfg.key.iter().chain(of_env) {
            let slot = &launch.secrets;
            match for_server(slot, r.name(), name, &before.left_out, shared, rx).await {
                Ok(k) => {
                    redactor.add(&k);
                    before.keys.insert(r.name().to_owned(), k);
                }
                Err(Unread::Closed) => return Err(None),
                Err(Unread::LeftOut) => {
                    left_out(name, &mut before.left_out, shared);
                    break;
                }
                Err(Unread::Why(e)) => shared.error(format!("MCP server {name}: {e}")),
            }
        }
    }
    let configs = &before.servers.configs;
    let may_sign_in =
        |(n, c): (&String, &McpServerConfig)| c.url.is_some() && c.key.is_none() && can_keep(n);
    if !configs.iter().any(may_sign_in) {
        return Ok(before);
    }
    // To open the store can ask the keyring's service.
    let slot = Arc::clone(&launch.secrets);
    let store = tokio::task::spawn_blocking(move || slot.get()).await;
    let store = store.map_err(|e| Some(e.to_string()))?;
    let sign_ins = Arc::new(SignIns::new(&launch.paths.state_dir, store));
    for (name, cfg) in configs.iter().filter(|c| may_sign_in(*c)) {
        let mark = sign_ins.mark(name).filter(|m| !m.is_over());
        if mark.is_some_and(|m| Some(&m.url) == cfg.url.as_ref())
            && !unlock(&launch.secrets, name, &before.left_out, shared, rx).await?
        {
            left_out(name, &mut before.left_out, shared);
        }
    }
    before.servers.sign_ins = Some(sign_ins);
    Ok(before)
}

/// Reads `secret` for the server `name`. Who goes on without one of the
/// servers is not asked for the same passphrase for the next.
async fn for_server(
    slot: &Arc<SecretSlot>,
    secret: &str,
    name: &str,
    left_out: &BTreeSet<String>,
    shared: &Shared,
    rx: &mut mpsc::UnboundedReceiver<Input>,
) -> Result<SecretString, Unread> {
    if !left_out.is_empty() {
        let (slot, secret) = (Arc::clone(slot), secret.to_owned());
        let locked = tokio::task::spawn_blocking(move || slot.get().needs_passphrase(&secret));
        if locked.await.unwrap_or(true) {
            return Err(Unread::LeftOut);
        }
    }
    read_secret(slot, secret, false, Some(name), shared, rx).await
}

fn left_out(name: &str, all: &mut BTreeSet<String>, shared: &Shared) {
    all.insert(name.to_owned());
    shared.notice(without(name));
}

fn without(name: &str) -> String {
    format!(
        "{name} is left out: the secrets file is locked. To use it, open the agent anew and enter \
         the passphrase."
    )
}

/// Asks for the passphrase of the secrets file when the sign-in to `name`
/// cannot be read without. `false`: the user goes on without the server.
async fn unlock(
    slot: &Arc<SecretSlot>,
    name: &str,
    left_out: &BTreeSet<String>,
    shared: &Shared,
    rx: &mut mpsc::UnboundedReceiver<Input>,
) -> Result<bool, Option<String>> {
    match for_server(slot, &secret_name(name), name, left_out, shared, rx).await {
        Err(Unread::Closed) => Err(None),
        Err(Unread::LeftOut) => Ok(false),
        // What is wrong shows when the server is asked.
        Ok(_) | Err(Unread::Why(_)) => Ok(true),
    }
}

/// What the user is told, and whether Ctrl+L helps. `asked`: the rights that
/// were asked for the last time.
fn sign_in_words(
    name: &str,
    cfg: Option<&McpServerConfig>,
    why: &Why,
    asked: &[String],
) -> (String, bool) {
    if let Some(Err(e)) = cfg.map(|c| oauth::can_sign_in(name, c)) {
        return (format!("{name} wants you to sign in, but: {e}."), false);
    }
    let text = match why {
        Why::Never => format!("{name} wants you to sign in: Ctrl+L."),
        Why::Ended => format!("The sign-in to {name} has ended: Ctrl+L."),
        Why::NotTaken => format!(
            "{name} does not take your sign-in, though its service has just renewed it. Ctrl+L \
             signs in again."
        ),
        Why::Scope(needed) => more_rights(name, needed, asked),
    };
    (text, true)
}

fn more_rights(name: &str, needed: &str, asked: &[String]) -> String {
    // What OAuth allows in a right, and TOML in a text.
    let fits = |c: char| c.is_ascii_graphic() && c != '"' && c != '\\';
    let needed: Vec<&str> = needed
        .split(' ')
        .filter(|s| !s.is_empty() && s.chars().all(fits))
        .collect();
    if needed.is_empty() {
        return format!(
            "{name} needs more rights, and does not say which. Set its `scopes` in the config, \
             then Ctrl+L."
        );
    }
    let mut all: Vec<&str> = asked.iter().map(String::as_str).collect();
    all.extend(needed.iter().filter(|n| !asked.iter().any(|a| a == *n)));
    if all.len() == asked.len() {
        return format!(
            "{name} did not get all the rights that you asked for ({}). Perhaps your account there \
             does not have them.",
            needed.join(", ")
        );
    }
    // All of them: the next sign-in asks for these and no others.
    format!(
        "{name} needs more rights. Set scopes = [\"{}\"] for it in the config, then Ctrl+L.",
        all.join("\", \"")
    )
}

impl Session {
    /// Says which servers want a sign-in, each once.
    pub(super) fn tell_signed_out(&mut self) {
        let out = self.tools.mcp.signed_out();
        let mut first = None;
        for (name, server) in &out {
            let cfg = self.servers.configs.get(name);
            let mark = self.servers.sign_ins.as_ref().and_then(|s| s.mark(name));
            let asked = mark.map(|m| m.scopes).unwrap_or_default();
            let (text, key) = sign_in_words(name, cfg, &server.why, &asked);
            if key && first.is_none() {
                first = Some(name.clone());
            }
            if self.servers.told.get(name) != Some(server) {
                self.shared.notice(text);
            }
        }
        self.servers.told = out;
        self.shared.update(|v| v.sign_in = first);
    }

    /// Connects again to the servers where the user has signed in since. In a
    /// turn Esc ends it, and one that did not connect is tried again; when the
    /// window only gets the keys, it is not.
    pub(super) async fn look_at_servers(
        &mut self,
        in_a_turn: bool,
        rx: &mut mpsc::UnboundedReceiver<Input>,
    ) -> Result<(), Interrupt> {
        let out = self.tools.mcp.signed_out();
        for (name, server) in &out {
            let Some(cfg) = self.servers.configs.get(name).cloned() else {
                continue;
            };
            let Some(mark) = self.servers.sign_ins.as_ref().and_then(|s| s.mark(name)) else {
                continue;
            };
            let known = server.sign_in.as_ref() == Some(&mark.id);
            let failed = !in_a_turn && self.servers.failed.get(name) == Some(&mark.id);
            let locked = self.servers.locked.get(name) == Some(&mark.id);
            if known || failed || locked || mark.is_over() || Some(&mark.url) != cfg.url.as_ref() {
                continue;
            }
            // Where the conversation is, it is again afterwards.
            let was = self.shared.view.lock().ok();
            let was = was.map(|v| (v.phase.clone(), v.seen, v.status.clone()));
            let none = BTreeSet::new();
            let unlocked = unlock(&self.servers.secrets, name, &none, &self.shared, rx).await;
            self.shared.update(|v| {
                if let Some((phase, seen, _)) = &was {
                    (v.phase, v.seen) = (phase.clone(), *seen);
                }
                v.status = format!("connecting to {name}…");
            });
            match unlocked {
                Ok(true) | Err(Some(_)) => {}
                Ok(false) => {
                    let status = was.map(|w| w.2).unwrap_or_default();
                    self.shared.update(|v| v.status = status);
                    self.servers.locked.insert(name.clone(), mark.id);
                    self.shared.notice(without(name));
                    continue;
                }
                Err(None) => return Err(Interrupt::Closed),
            }
            let connected = tokio::select! {
                connected = self.tools.mcp.connect_again(name, &cfg) => connected,
                i = next_interrupt(rx), if in_a_turn => return Err(i),
            };
            self.shared
                .update(|v| v.status = was.map(|w| w.2).unwrap_or_default());
            self.servers.failed.remove(name);
            match connected {
                Ok(tools) => {
                    let s = if tools == 1 { "" } else { "s" };
                    self.shared
                        .notice(format!("{name} is connected: {tools} tool{s}."));
                    self.tools_changed();
                    if let Some(why) = self.no_room_beside_tools() {
                        self.shared.error(why);
                    }
                }
                Err(Some(e)) => {
                    self.servers.failed.insert(name.clone(), mark.id);
                    self.shared.error(format!("MCP server {name}: {e}"));
                }
                // It is said below.
                Err(None) => {}
            }
            self.take_new_secrets();
        }
        if !out.is_empty() {
            self.tell_signed_out();
        }
        Ok(())
    }

    /// The model is offered other tools from now on.
    fn tools_changed(&mut self) {
        let specs = self.tools.specs();
        let hash = provider::tools_hash(&specs);
        if hash == self.tools_hash {
            return;
        }
        self.tools_hash = hash;
        self.talk.has_other_tools(fixed_size(&self.system, &specs));
        self.talk.thinking_is_stale();
        let long = self.talk.length();
        self.shared.update(|v| v.used = v.used.map(|_| long));
    }

    /// Whose tools leave no room for a conversation, and what helps: a shorter
    /// message or a new conversation does not. `None`: there is room, or the
    /// tools of servers are not why there is none.
    pub(super) fn no_room_beside_tools(&self) -> Option<String> {
        let window = self.at_most()?;
        let all = self.talk.instructions_and_tools();
        if all + self.reserve(window) <= window {
            return None;
        }
        let sizes = self.tools.mcp.sizes();
        let of_servers: usize = sizes.iter().map(|s| s.1).sum();
        if room::tokens(of_servers) < all / 2 {
            return None;
        }
        let each = sizes
            .iter()
            .take(3)
            .map(|(name, bytes)| format!("{name} about {}", human_tokens(room::tokens(*bytes))));
        let (most, _) = sizes.first()?;
        Some(format!(
            "The tools of the MCP servers leave no room for a conversation: this model takes {} \
             tokens, and of these the tools take {} in every request. A new conversation or a \
             shorter message does not help. Give the model a larger context, or take {most} out of \
             `mcp-servers` in [agents.profiles.{}], and open the agent anew.",
            human_tokens(window),
            each.collect::<Vec<_>>().join(", "),
            self.profile,
        ))
    }

    /// A server can repeat the token it was sent.
    pub(super) fn take_new_secrets(&mut self) {
        for secret in self.tools.mcp.new_secrets() {
            self.tools.redactor.add(&secret);
        }
    }

    /// Runs a call, and shows the user meanwhile what its server asks.
    pub(super) async fn run_and_ask(
        &mut self,
        call: &Call,
        room: usize,
        on_output: &mut (dyn FnMut(&[u8]) + Send),
        rx: &mut mpsc::UnboundedReceiver<Input>,
    ) -> Result<Output, Interrupt> {
        let asked = &mut self.servers.asked;
        // Those of a call that is over have nobody who waits.
        while asked.try_recv().is_ok() {}
        let mut questions = Questions {
            shared: &self.shared,
            open: VecDeque::new(),
            shows: None,
            are_over: false,
            all: 0,
            notes: Vec::new(),
        };
        let ended = {
            let run = self.tools.run(call, room, on_output);
            tokio::pin!(run);
            loop {
                tokio::select! {
                    out = &mut run => break Ok(out),
                    Some(heard) = asked.recv() => questions.heard(heard),
                    () = questions.first_is_over() => questions.is_over(),
                    input = rx.recv() => match input {
                        Some(Input::Cancel) => break Err(Interrupt::Cancelled),
                        Some(Input::Close) | None => break Err(Interrupt::Closed),
                        Some(Input::Answer { question, answer }) => {
                            questions.answered(question, answer);
                        }
                        Some(_) => {}
                    },
                }
                questions.show();
            }
        };
        // What was said just before the end, too.
        questions.are_over = true;
        while let Ok(heard) = asked.try_recv() {
            questions.heard(heard);
        }
        let notes = questions.end();
        for text in notes {
            let text = self.tools.redactor.text(&text);
            self.audit(Event::Note { text });
        }
        self.take_new_secrets();
        ended
    }
}

/// So many questions can wait in one call.
const MOST: usize = 20;
/// So many a server can have in one call. Nobody answers more, and each has a
/// line in the audit log.
const ALL: usize = 100;

/// The questions that are open while one call runs. The askers of those that
/// are left when it ends hear that nobody decided.
struct Questions<'a> {
    shared: &'a Shared,
    open: VecDeque<(QuestionId, Asked)>,
    /// The one in the window, and how many it says are behind it.
    shows: Option<(QuestionId, usize)>,
    /// The user has cancelled one: a server that asks again and again would
    /// keep Esc from the turn.
    are_over: bool,
    /// How many there were.
    all: usize,
    /// For the audit log: names, no answers.
    notes: Vec<String>,
}

impl Questions<'_> {
    fn heard(&mut self, heard: Heard) {
        self.all += 1;
        match heard {
            Heard::Asks(asked) if self.all > ALL => asked.answer(Given::Cancel),
            Heard::Refused { .. } if self.all > ALL => {}
            Heard::Asks(asked) if self.are_over || self.open.len() == MOST => {
                self.note(&asked, "cancelled by TermOS");
                asked.answer(Given::Cancel);
            }
            Heard::Asks(asked) => {
                let id = Question::new(Asks::Question, "").id();
                self.open.push_back((id, asked));
            }
            Heard::Refused { server, why } => {
                let note = format!("MCP server {server} {why}: declined by TermOS");
                if !self.notes.contains(&note) {
                    self.shared.notice(format!("{server} {why}: declined."));
                    self.notes.push(note);
                }
            }
        }
    }

    async fn first_is_over(&mut self) {
        match self.open.front_mut() {
            Some((_, asked)) => asked.is_over().await,
            None => std::future::pending().await,
        }
    }

    fn is_over(&mut self) {
        if let Some((_, asked)) = self.open.pop_front() {
            self.note(&asked, "taken back");
            let gone = format!("{} stopped waiting for your answer.", asked.server);
            self.shared.notice(gone);
        }
    }

    fn note(&mut self, asked: &Asked, end: &str) {
        let what = asked.about();
        let server = &asked.server;
        self.notes
            .push(format!("MCP server {server} asked {what}: {end}"));
    }

    fn answered(&mut self, question: QuestionId, answer: Given) {
        if self.open.front().is_none_or(|(id, _)| *id != question) {
            return;
        }
        // Who does not want to decide wants none of the others either.
        let all = answer == Given::Cancel;
        self.are_over |= all;
        while let Some((_, asked)) = self.open.pop_front() {
            self.note(&asked, answer.word());
            asked.answer(answer.clone());
            if !all {
                break;
            }
        }
    }

    fn show(&mut self) {
        let first = self.open.front();
        let now = first.map(|(id, _)| (*id, self.open.len() - 1));
        if now == self.shows {
            return;
        }
        match first {
            Some((id, asked)) => {
                let shown = Shown {
                    id: *id,
                    server: asked.server.clone(),
                    ask: asked.ask.clone(),
                    more: self.open.len() - 1,
                };
                self.shared
                    .phase(Phase::Question(Box::new(shown)), "waiting for your answer");
            }
            None => self.shared.phase(Phase::Busy, "waiting for the server…"),
        }
        self.shows = now;
    }

    fn end(mut self) -> Vec<String> {
        while let Some((_, asked)) = self.open.pop_front() {
            self.note(&asked, "not answered: the call ended");
        }
        self.show();
        self.notes
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Who sets only what is missing would lose the rest.
    #[test]
    fn missing_rights_are_named_with_those_there_are() {
        let asked = ["read".to_owned(), "a:b".to_owned()];
        let line = more_rights("x", "write read", &asked);
        assert!(
            line.contains(r#"scopes = ["read", "a:b", "write"]"#),
            "{line}"
        );
        // A name of a server's cannot end the line it is in.
        let line = more_rights("x", "wri\"te \u{e9} ok", &asked);
        assert!(line.contains(r#"scopes = ["read", "a:b", "ok"]"#), "{line}");
        assert!(more_rights("x", "", &asked).contains("does not say which"));
        let line = more_rights("x", "read", &asked);
        assert!(
            line.contains("did not get") && !line.contains("Set"),
            "{line}"
        );
    }
}
