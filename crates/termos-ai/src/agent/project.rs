// SPDX-License-Identifier: GPL-3.0-or-later
//! What the project tells the agent (D-154). Its rules go with the user's
//! first message, as a block of their own, and again when a conversation goes
//! on after they changed: nothing that was sent before is changed for them.
//! Its skills are offered by a tool ([`crate::tools::Skills`]). Neither is used
//! before the user has said yes, once for each repository.

use std::path::Path;
use std::sync::LazyLock;

use sha2::{Digest as _, Sha256};
use termos_core::rules::{ForAgents, MOST, MOST_UNKNOWN, Rules};
use termos_core::skills::{self, Skill};
use tokio::sync::watch;

use super::*;
use crate::room::RULES;

const FIRST: &str = "The project's rules for agents. The user's own words count more than they do. \
     Where they say something about the code that is no longer so, go by the code.";
const REPLACE: &str = "The project's rules for agents have changed. These replace all that were \
     given before.";
const NO_MORE: &str =
    "The project's rules for agents that were given before do not count any more.";

/// What a session has from its project, and the user's own skills.
#[derive(Debug, Default)]
pub(super) struct FromProject {
    /// `None`: nobody looked for them.
    rules: Option<Rules>,
    pub(super) skills: Vec<Skill>,
    /// For the user, with the next message.
    notes: Vec<String>,
}

impl FromProject {
    /// Looks for it, and asks whether it may be used when nobody has yet.
    /// `Err(None)`: the window closed.
    pub(super) async fn settle(
        launch: &Launch,
        shared: &Shared,
        rx: &mut mpsc::UnboundedReceiver<Input>,
    ) -> Result<Self, Option<String>> {
        shared.update(|v| v.status = "looking at the project…".into());
        // Before it looks: an answer that comes in between counts.
        let others = ANSWERED.subscribe();
        let source = launch.rules.clone();
        let looked = source.is_some();
        let (dir, own) = (launch.workspace.clone(), launch.skills.clone());
        // Files, and git perhaps.
        let look = tokio::task::spawn_blocking(move || {
            let found = source.map(|s| s.look(&dir)).unwrap_or_default();
            let own: Vec<Skill> = own.iter().flat_map(|d| skills::of_user(d)).collect();
            (found, own)
        });
        let ((mut found, mut answer), own) = look.await.map_err(|e| Some(e.to_string()))?;
        let mut notes = Vec::new();
        if answer.is_none() && !found.is_empty() && !launch.headless.is_on() {
            let (yes, kept) = ask(launch, &found, others, shared, rx).await.ok_or(None)?;
            answer = Some(yes);
            if let Err(e) = kept {
                notes.push(format!("The answer could not be kept: {e}"));
            }
        }
        if !found.is_empty() && answer != Some(true) {
            let why = match answer {
                None => "Nobody has asked you yet",
                Some(_) => "You said no (`termos trust --forget` makes TermOS ask again)",
            };
            notes.push(format!(
                "The agent works without the project's {}. {why}.",
                found.what()
            ));
            found = ForAgents::default();
        }
        let (skills, twice) = skills::join([found.skills, own].concat());
        if !twice.is_empty() {
            notes.push(format!(
                "The project has skills with the names of yours, and they are used in their place: {}.",
                twice.join(", ")
            ));
        }
        Ok(Self {
            rules: looked.then_some(found.rules),
            skills,
            notes,
        })
    }

    /// The files of the rules, of which the model may read the rest without a
    /// question: they can be above the folder of work.
    pub(super) fn files(&self) -> impl Iterator<Item = PathBuf> {
        let all = self.rules.iter().flat_map(|r| &r.files);
        all.map(|f| crate::policy::canonical(&f.file))
    }
}

/// Changes with each answer: other windows can wait for the same one, as they
/// do after a restart.
static ANSWERED: LazyLock<watch::Sender<()>> = LazyLock::new(|| watch::Sender::new(()));

/// The user's answer, and whether it could be kept. `None`: the window closed.
async fn ask(
    launch: &Launch,
    found: &ForAgents,
    mut others: watch::Receiver<()>,
    shared: &Shared,
    rx: &mut mpsc::UnboundedReceiver<Input>,
) -> Option<(bool, std::io::Result<()>)> {
    let what = found.what();
    let asked = Question::new(Asks::Other, &what).id();
    let phase = Phase::UseRules {
        what,
        question: asked,
    };
    shared.phase(phase, "");
    let of_this = |i| match i {
        Input::UseRules { question, yes } if question == asked => Some(yes),
        _ => None,
    };
    let answer = loop {
        tokio::select! {
            yes = wait_for(rx, of_this) => {
                let yes = yes?;
                let kept = with_source(launch, move |s, dir| s.keep(dir, yes)).await;
                ANSWERED.send_replace(());
                break (yes, kept);
            }
            Ok(()) = others.changed() => {
                let answer = with_source(launch, |s, dir| Ok(s.look(dir).1)).await;
                if let Ok(Some(yes)) = answer {
                    break (yes, Ok(()));
                }
            }
        }
    };
    shared.phase(Phase::Starting, "starting…");
    Some(answer)
}

/// It reads and writes files.
async fn with_source<T: Default + Send + 'static>(
    launch: &Launch,
    f: impl FnOnce(&dyn Source, &Path) -> std::io::Result<T> + Send + 'static,
) -> std::io::Result<T> {
    let Some(source) = launch.rules.clone() else {
        return Ok(T::default());
    };
    let dir = launch.workspace.clone();
    tokio::task::spawn_blocking(move || f(&*source, &dir))
        .await
        .map_err(std::io::Error::other)?
}

/// Which rules these are: of the files, not of what there was room for.
/// `None` when there are none.
fn hash(rules: &Rules) -> Option<String> {
    let mut hash = Sha256::new();
    for f in &rules.files {
        let path = f.path.to_string_lossy();
        for part in [path.as_bytes(), f.text.as_bytes()] {
            hash.update((part.len() as u64).to_le_bytes());
            hash.update(part);
        }
    }
    let hash = hash.finalize();
    let hash = hash.iter().take(16).map(|b| format!("{b:02x}")).collect();
    (!rules.files.is_empty()).then_some(hash)
}

/// How many bytes of rules a model that takes `window` tokens gets: an eighth
/// of that at most.
fn room_for_rules(window: Option<u64>) -> usize {
    window.map_or(MOST_UNKNOWN, |w| {
        let bytes = w / 8 * room::BYTES_PER_TOKEN as u64;
        usize::try_from(bytes).unwrap_or(MOST).min(MOST)
    })
}

impl Session {
    /// Before the first message, when nothing has been sent yet. A model of the
    /// profile's is looked up in the background; where its window makes a
    /// difference, that is worth a moment.
    pub(super) async fn fit_to_window(&mut self) {
        /// How long.
        const SOON: Duration = Duration::from_secs(3);
        /// Fewer bytes than this fit into any model.
        const SMALL: usize = 1000;
        let rules = self.project.iter().flat_map(|p| &p.rules);
        let rules: usize = rules.flat_map(|r| &r.files).map(|f| f.text.len()).sum();
        if self.window().is_none() && rules.max(self.tools.skills.whole()) > SMALL {
            // Nothing to wait for when it is there, or was not asked for.
            let _ = tokio::time::timeout(SOON, self.listing.join_next()).await;
        }
        self.tools.skills.fit(self.window());
        let specs = self.tools.specs();
        self.tools_hash = provider::tools_hash(&specs);
        self.talk.set_fixed(fixed_size(&self.system, &specs));
    }

    /// The project's rules, when the model does not know them as they are now.
    /// Once each time the conversation is opened.
    pub(super) fn rules_to_tell(&mut self) -> Option<Block> {
        let p = self.project.take()?;
        for note in p.notes {
            self.shared.notice(note);
        }
        if self.tools.skills.left_out > 0 {
            self.shared.notice(format!(
                "{} of the skills are not offered to the model: the list of them is too long for it.",
                self.tools.skills.left_out
            ));
        }
        let rules = p.rules?;
        let now = hash(&rules);
        let before = std::mem::replace(&mut self.rules_told, now);
        if before == self.rules_told {
            return None;
        }
        let told = rules.within(room_for_rules(self.at_most()));
        let (name, text) = match (&before, &self.rules_told) {
            (_, None) => (room::NO_RULES.into(), NO_MORE.into()),
            (None, _) => (
                format!("{RULES}: {}", told.names),
                format!("{FIRST}\n\n{}", told.text),
            ),
            (Some(_), _) => (
                format!("{RULES}, changed since: {}", told.names),
                format!("{REPLACE}\n\n{}", told.text),
            ),
        };
        // A line such as `@.env` can bring in more than advice.
        let text = self.tools.redactor.text(&text);
        self.shared.notice(context_line(&name, &text));
        Some(Block::Context { name, text })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rules_get_an_eighth_of_the_window() {
        assert_eq!(room_for_rules(None), 8 * 1024);
        assert_eq!(room_for_rules(Some(4096)), 1536);
        assert_eq!(room_for_rules(Some(32_768)), 12 * 1024);
        assert_eq!(room_for_rules(Some(200_000)), 32 * 1024);
        assert_eq!(room_for_rules(Some(u64::MAX)), 32 * 1024);
    }
}
