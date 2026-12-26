// SPDX-License-Identifier: GPL-3.0-or-later
//! The tool `skill`: instructions for a task that somebody wrote, loaded when
//! the model finds that it has such a task. The model sees the names and
//! descriptions in the tool's own description, and the text as its result.
//! From then on it may read the skill's folder, and only that one.

use std::path::PathBuf;

use serde_json::{Value, json};
use termos_core::skills::Skill;

use super::{Kind, Output, Toolbox};
use crate::provider::{Block, Message, ToolSpec};
use crate::room::BYTES_PER_TOKEN;

/// The tool's name. Conversations are not shortened by its results
/// ([`crate::room::NEVER`]).
pub(crate) const NAME: &str = "skill";

/// The most the list of skills takes, in bytes, and of the model's window one
/// part in so many.
const MOST: usize = 8000;
const PART: usize = 50;

/// The skills of a session, and the tool that has them.
#[derive(Debug, Clone, Default)]
pub struct Skills {
    all: Vec<Skill>,
    pub(super) spec: Option<ToolSpec>,
    /// How many have no room in it.
    pub(crate) left_out: usize,
}

impl Skills {
    pub fn new(all: Vec<Skill>, window: Option<u32>) -> Self {
        let mut skills = Self {
            all,
            ..Self::default()
        };
        skills.fit(window);
        skills
    }

    /// How long their list is when nothing is cut.
    pub(crate) fn whole(&self) -> usize {
        listed(&self.all, usize::MAX).0.len()
    }

    /// Makes the tool for a model that takes `window` tokens. Not in the middle
    /// of a conversation: its tools must not change.
    pub(crate) fn fit(&mut self, window: Option<u32>) {
        let part = window.map(|w| w as usize / PART * BYTES_PER_TOKEN);
        let (list, left_out) = listed(&self.all, part.unwrap_or(MOST).min(MOST));
        let shown = &self.all[..self.all.len() - left_out];
        let names: Vec<&str> = shown.iter().map(|s| s.name.as_str()).collect();
        self.left_out = left_out;
        self.spec = (!names.is_empty()).then(|| ToolSpec {
            name: NAME.into(),
            description: format!(
                "Load a skill: instructions for one kind of task. Do it before you begin such a \
                 task, once. The skills:\n{list}"
            ),
            schema: json!({"type": "object", "properties": {
                "name": {"type": "string", "enum": names}
            }, "required": ["name"]}),
        });
    }

    fn get(&self, name: &str) -> Option<&Skill> {
        self.all.iter().find(|s| s.name == name)
    }

    pub(super) fn prepare(&self, args: &Value) -> Result<Kind, String> {
        let name = super::str_arg(args, "name")?;
        self.get(name)
            .map(|s| Kind::Skill(s.clone()))
            .ok_or_else(|| format!("no skill named {name}"))
    }
}

/// The list in at most `most` bytes, and how many skills are not in it. Long
/// descriptions are cut first, all to the same length.
fn listed(all: &[Skill], most: usize) -> (String, usize) {
    let line = |s: &Skill, length: usize| {
        let d = &s.description;
        match d.char_indices().nth(length) {
            None => format!("- {}: {d}\n", s.name),
            Some(_) if length == 0 => format!("- {}\n", s.name),
            Some((end, _)) => format!("- {}: {}…\n", s.name, d[..end].trim_end()),
        }
    };
    let whole =
        |n: usize, length: usize| -> String { all[..n].iter().map(|s| line(s, length)).collect() };
    let mut size = 0;
    let fits = all.iter().take_while(|s| {
        size += line(s, 0).len();
        size <= most
    });
    let shown = fits.count();
    // The greatest length of a description that fits.
    let longest = all.iter().map(|s| s.description.chars().count()).max();
    let (mut fits, mut not) = (0, longest.unwrap_or(0) + 1);
    while fits + 1 < not {
        let length = fits.midpoint(not);
        if whole(shown, length).len() <= most {
            fits = length;
        } else {
            not = length;
        }
    }
    (whole(shown, fits), all.len() - shown)
}

/// Where a skill's files really are, when that is where they have to be.
fn folder(s: &Skill) -> Option<PathBuf> {
    let folder = crate::policy::canonical(&s.folder);
    let inside = |top| folder.starts_with(crate::policy::canonical(top));
    s.within.as_deref().is_none_or(inside).then_some(folder)
}

pub(super) fn load(s: &Skill) -> Output {
    let (Some(text), Some(folder)) = (s.load(), folder(s)) else {
        return Output::err(format!("the skill {} cannot be read any more", s.name));
    };
    Output::ok(format!(
        "The skill {}. Its files are in {}, where you may read them.\n\n{text}",
        s.name,
        folder.display()
    ))
}

impl Toolbox {
    /// The skill `name` was loaded: the files it names can be read without a
    /// question.
    pub(crate) fn skill_loaded(&mut self, name: &str) {
        if let Some(folder) = self.skills.get(name).and_then(folder)
            && !self.policy.read_paths.contains(&folder)
        {
            self.policy.read_paths.push(folder);
        }
    }

    /// The same for those of a conversation that goes on.
    pub(crate) fn skills_loaded_in(&mut self, messages: &[Message]) {
        let all = messages.iter().flat_map(|m| &m.content);
        let loaded = |id: &str| {
            let mut all = all.clone();
            all.any(|b| matches!(b, Block::ToolResult { tool_use_id, is_error: false, .. } if tool_use_id == id))
        };
        let names: Vec<String> = all
            .clone()
            .filter_map(|b| match b {
                Block::ToolUse { id, name, input } if name == NAME && loaded(id) => {
                    Some(input.get("name")?.as_str()?.to_owned())
                }
                _ => None,
            })
            .collect();
        for name in names {
            self.skill_loaded(&name);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn skill(name: &str, description: &str) -> Skill {
        Skill {
            name: name.into(),
            description: description.into(),
            folder: PathBuf::from("/nowhere"),
            within: None,
        }
    }

    #[test]
    fn descriptions_share_the_room() {
        let all = [
            skill("short", "Do it."),
            skill("long", &"é ".repeat(300)),
            skill("last", &"b ".repeat(300)),
        ];
        let (list, out) = listed(&all, 10_000);
        assert_eq!((list.len(), out), (all_bytes(&all), 0));
        let (list, out) = listed(&all, 300);
        assert!(list.len() <= 300 && list.len() > 280, "{}", list.len());
        assert_eq!(out, 0);
        assert!(list.starts_with("- short: Do it.\n- long: é é"), "{list}");
        assert!(list.contains("é…\n- last: b b"), "{list}");
        // Names first, and those of the project come first.
        assert_eq!(listed(&all, 24), ("- short\n- long\n- last\n".into(), 0));
        assert_eq!(listed(&all, 20), ("- short\n- long\n".into(), 1));
        assert_eq!(listed(&all, 3), (String::new(), 3));
        assert_eq!(listed(&[], 3), (String::new(), 0));
        // As many as a project can bring.
        let many: Vec<Skill> = (0..2000).map(|n| skill(&format!("s{n:04}"), "x")).collect();
        let started = std::time::Instant::now();
        assert_eq!(listed(&many, MOST).1, 2000 - 1000);
        assert!(started.elapsed().as_secs() < 1);
    }

    fn all_bytes(all: &[Skill]) -> usize {
        let line = |s: &Skill| s.name.len() + s.description.len() + "- : \n".len();
        all.iter().map(line).sum()
    }

    #[test]
    fn the_tool_is_there_when_there_are_skills() {
        assert!(crate::room::NEVER.contains(&NAME), "never left out");
        assert!(Skills::new(Vec::new(), None).spec.is_none());
        let many: Vec<Skill> = (0..40)
            .map(|n| skill(&format!("s{n:02}"), &"x".repeat(900)))
            .collect();
        for (window, most) in [(None, 8000), (Some(1_000_000), 8000), (Some(32_768), 1965)] {
            let skills = Skills::new(many.clone(), window);
            let spec = skills.spec.expect("a tool");
            assert_eq!((spec.name.as_str(), skills.left_out), ("skill", 0));
            let list = spec.description.split_once("skills:\n").expect("a list").1;
            assert!(
                list.len() <= most && list.len() > most * 9 / 10,
                "{window:?}"
            );
            assert_eq!(
                spec.schema["properties"]["name"]["enum"]
                    .as_array()
                    .map(Vec::len),
                Some(40)
            );
        }
        let skills = Skills::new(many, Some(2048));
        let left_out = skills.left_out;
        let names = &skills.spec.expect("a tool").schema["properties"]["name"]["enum"];
        assert_eq!(names.as_array().map(|n| n.len() + left_out), Some(40));
        assert!(left_out > 0);
    }
}
