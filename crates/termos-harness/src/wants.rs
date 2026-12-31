// SPDX-License-Identifier: GPL-3.0-or-later
//! What a tool of an agent CLI would do, in words that a person can judge: for
//! the hooks of its windows and for the harness.

use serde_json::{Map, Value};

/// The input of a tool: what is read is taken out, so that the rest can be
/// shown too. Nothing of it may go unseen.
pub struct Input(pub Map<String, Value>);

impl Input {
    fn text(&mut self, key: &str) -> Option<String> {
        match self.0.get(key) {
            Some(Value::String(_)) => match self.0.remove(key) {
                Some(Value::String(s)) => Some(s),
                _ => None,
            },
            _ => None,
        }
    }

    /// A switch; one that is off is not worth a line.
    fn is_on(&mut self, key: &str) -> bool {
        match self.0.get(key) {
            Some(Value::Bool(on)) => {
                let on = *on;
                self.0.remove(key);
                on
            }
            _ => false,
        }
    }

    /// What is left, a line for each. The names are the agent's words too: they
    /// must not look like TermOS's, and one like `password` says what to mask.
    pub fn rest(self) -> Option<String> {
        let lines: Vec<String> = self
            .0
            .into_iter()
            .map(|(name, value)| match value {
                Value::String(s) if !s.contains('\n') => format!("{name}: {s}"),
                other => format!("{name}: {other}"),
            })
            .collect();
        (!lines.is_empty()).then(|| lines.join("\n"))
    }
}

fn each_line(sign: char, text: &str) -> String {
    text.split('\n').map(|l| format!("{sign} {l}\n")).collect()
}

/// What a call of `tool` would do, and what else there is to know. `None`: a
/// tool TermOS does not know, or not with this input.
pub fn known(cli: &str, tool: &str, input: &mut Input) -> Option<(String, Vec<(String, String)>)> {
    let mut more: Vec<(String, String)> = Vec::new();
    let mut note = |label: &str, text: String| more.push((label.to_owned(), text));
    let change = |old: Option<String>, new: Option<String>| {
        let old = old.filter(|o| !o.is_empty());
        let old = old.map(|o| each_line('-', &o)).unwrap_or_default();
        old + &new.map(|n| each_line('+', &n)).unwrap_or_default()
    };
    let what = match (cli, tool) {
        (_, "Bash") | ("claude", "PowerShell") => {
            let command = input.text("command")?;
            let by_sandbox = input.text("sandbox_permissions");
            if input.is_on("dangerouslyDisableSandbox")
                || by_sandbox.is_some_and(|p| p != "use_default")
            {
                note("runs outside the sandbox", String::new());
            }
            if input.is_on("run_in_background") {
                note("runs in the background", String::new());
            }
            if let Some(d) = input.text("description") {
                // Codex asks for the network with the command again. That is
                // only a note of its own, which the model could write too.
                match d.strip_prefix("network-access ").filter(|_| cli == "codex") {
                    Some(host) => note("reaches the network, says Codex", host.to_owned()),
                    None => note("the agent calls it", d),
                }
            }
            command
        }
        ("codex", "apply_patch") => {
            note("can be written outside the sandbox too", String::new());
            input.text("command")?
        }
        ("claude", "Edit") => {
            let file = input.text("file_path")?;
            if input.is_on("replace_all") {
                note("everywhere in the file", String::new());
            }
            let (old, new) = (input.text("old_string")?, input.text("new_string")?);
            format!("edit {file}\n{}", change(Some(old), Some(new)))
        }
        ("claude", "Write") => {
            let file = input.text("file_path")?;
            let content = input.text("content")?;
            format!("write {file}\n{}", change(None, Some(content)))
        }
        ("claude", "NotebookEdit") => {
            let file = input.text("notebook_path")?;
            let source = input.text("new_source");
            format!("edit {file}\n{}", change(None, source))
        }
        ("claude", "Read") => format!("read {}", input.text("file_path")?),
        ("claude", "Glob" | "Grep") => format!("search for {}", input.text("pattern")?),
        ("claude", "WebFetch") => format!("fetch {}", input.text("url")?),
        ("claude", "WebSearch") => format!("search the web for {}", input.text("query")?),
        ("claude", _) => {
            let (server, name) = tool.strip_prefix("mcp__")?.split_once("__")?;
            // A browser's calls come one by one before any of them is made,
            // and mean nothing without the page they are for.
            let lower = server.to_lowercase();
            if ["chrome", "browser", "computer"]
                .iter()
                .any(|w| lower.contains(w))
            {
                return None;
            }
            format!("{name} (MCP server {server})")
        }
        _ => return None,
    };
    Some((what, more))
}
