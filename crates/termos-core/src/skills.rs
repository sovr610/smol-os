// SPDX-License-Identifier: GPL-3.0-or-later
//! Skills: folders with a `SKILL.md`, whose text an agent loads when a task
//! calls for it (the Agent Skills format). They come from `.agents/skills` in
//! a project and in the user's home folder.
//!
//! Only what TermOS's own agent needs is read of the front matter: the name,
//! the description, and whether a model may load it by itself. Commands in
//! the text and tools it asks for mean nothing here.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};

use crate::for_models;
use crate::project;

/// Where skills are, below a folder of a project and below the home folder.
pub const FOLDER: &str = ".agents/skills";
/// The file in each copy that TermOS wrote.
pub const MARKER: &str = ".termos-skill";
/// Those of its own that are for other agents: they ask TermOS's agent, and
/// work with TermOS's panes, which its commands do not reach.
const FOR_OTHERS: [&str; 2] = ["termos", "termos-agents"];

const FILE: &str = "SKILL.md";
/// The most of the file that is looked at for the front matter, and loaded.
const MAX_MATTER: u64 = 64 * 1024;
const MAX_FILE: u64 = 1024 * 1024;
/// How deep and at how many folders skills are looked for.
const DEEP: usize = 4;
const MAX_FOLDERS: usize = 2000;
/// The format's own limits, in characters.
const NAME: usize = 64;
const DESCRIPTION: usize = 1024;

/// A skill that an agent can load by its name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Skill {
    pub name: String,
    /// When to load it.
    pub description: String,
    /// Its folder, with the `SKILL.md`.
    pub folder: PathBuf,
    /// The repository it has to be in, when it is a project's: what a link
    /// there leads to is not looked at.
    pub within: Option<PathBuf>,
}

/// What a `SKILL.md` says of itself.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Matter {
    pub name: Option<String>,
    pub description: Option<String>,
    /// Only the user may load it.
    pub not_for_models: bool,
}

/// The lines after a key that belong to its value.
struct Lines<'a> {
    all: Vec<&'a str>,
    at: usize,
}

impl<'a> Lines<'a> {
    /// The next one, when it is indented or empty.
    fn next_of_value(&mut self) -> Option<&'a str> {
        let line = *self.all.get(self.at)?;
        let belongs = line.trim().is_empty() || line.starts_with([' ', '\t']);
        if belongs {
            self.at += 1;
        }
        belongs.then_some(line)
    }
}

/// A key at the start of a line and what stands after it.
fn key(line: &str) -> Option<(&str, &str)> {
    if line.starts_with([' ', '\t', '#', '-']) {
        return None;
    }
    let (key, value) = line.split_once(':')?;
    if !(value.is_empty() || value.starts_with([' ', '\t'])) {
        return None;
    }
    Some((key.trim().trim_matches(['"', '\'']), value.trim()))
}

/// Without a comment at its end.
fn before_comment(value: &str) -> &str {
    if value.starts_with('#') {
        return "";
    }
    value.find(" #").map_or(value, |n| value[..n].trim_end())
}

/// A quoted text when `value` has all of it.
fn unquoted(value: &str, quote: char) -> Option<String> {
    let mut out = String::new();
    let mut chars = value.chars().skip(1).peekable();
    while let Some(c) = chars.next() {
        match c {
            '\\' if quote == '"' => match chars.next()? {
                'n' | 't' | 'r' => out.push(' '),
                c @ ('"' | '\\' | '/') => out.push(c),
                // Written out, it can be seen.
                other => out.extend(['\\', other]),
            },
            c if c != quote => out.push(c),
            _ if quote == '\'' && chars.next_if_eq(&'\'').is_some() => out.push('\''),
            _ => return Some(out),
        }
    }
    None
}

/// The value that begins with `first`, as one line.
fn value(first: &str, lines: &mut Lines<'_>) -> String {
    let mut parts = vec![first.to_owned()];
    match first.chars().next() {
        // A block: how its lines are joined does not matter here.
        Some('|' | '>')
            if before_comment(first)[1..]
                .chars()
                .all(|c| matches!(c, '+' | '-' | '1'..='9')) =>
        {
            parts.clear();
            while let Some(line) = lines.next_of_value() {
                parts.push(line.to_owned());
            }
        }
        Some(quote @ ('"' | '\'')) => {
            let mut all = first.to_owned();
            if unquoted(&all, quote).is_none() {
                while let Some(line) = lines.next_of_value() {
                    all.push(' ');
                    all.push_str(line);
                }
            }
            parts = vec![unquoted(&all, quote).unwrap_or(all)];
        }
        _ => {
            parts = vec![before_comment(first).to_owned()];
            while let Some(line) = lines.next_of_value() {
                parts.push(before_comment(line.trim()).to_owned());
            }
        }
    }
    let words = parts.iter().flat_map(|p| p.split_whitespace());
    words.collect::<Vec<_>>().join(" ")
}

/// Reads a `SKILL.md`: what its front matter says, and the text after it.
/// Without front matter it says nothing.
pub fn parse(text: &str) -> (Matter, &str) {
    let mut matter = Matter::default();
    let start = text.trim_start();
    let Some((first, rest)) = start.split_once('\n') else {
        return (matter, text);
    };
    if first.trim_end() != "---" {
        return (matter, text);
    }
    let mut end = None;
    let mut at = 0;
    for line in rest.split_inclusive('\n') {
        if matches!(line.trim_end(), "---" | "...") {
            end = Some((at, at + line.len()));
            break;
        }
        at += line.len();
    }
    let Some((ends, body)) = end else {
        return (matter, text);
    };
    let mut lines = Lines {
        all: rest[..ends].lines().collect(),
        at: 0,
    };
    while let Some(line) = lines.all.get(lines.at).copied() {
        lines.at += 1;
        let Some((key, first)) = key(line) else {
            continue;
        };
        let value = value(first, &mut lines);
        match key {
            "name" => matter.name = Some(value),
            "description" => matter.description = Some(value),
            // What it cannot tell is a yes: the user wanted something.
            "disable-model-invocation" => {
                let value = value.to_ascii_lowercase();
                matter.not_for_models =
                    !matches!(value.as_str(), "" | "false" | "no" | "off" | "null" | "~");
            }
            _ => {}
        }
    }
    let line = |text: &str, most: usize| {
        let seen = for_models::without_unseen(text).replace(['\n', '\t'], " ");
        let clean = for_models::without_marks(&seen);
        let clean = clean.trim();
        match clean.char_indices().nth(most) {
            Some(_) => {
                let cut: String = clean.chars().take(most - 1).collect();
                // The cut can make a mark of a longer word.
                for_models::without_marks(&format!("{}…", cut.trim_end())).into_owned()
            }
            None => clean.to_owned(),
        }
    };
    matter.name = matter.name.map(|n| line(&n, NAME + 1));
    matter.description = matter.description.map(|d| line(&d, DESCRIPTION));
    (matter, &rest[body..])
}

/// Whether a model can call a skill by this name.
fn is_name(name: &str) -> bool {
    let fits = |c: char| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | ':');
    (1..=NAME).contains(&name.len()) && name.chars().all(fits)
}

impl Skill {
    /// The one in `folder`, if there is one that a model may load.
    fn read(folder: &Path, within: Option<&Path>) -> Option<Self> {
        let (matter, _) = parse(&text_of(folder, within, MAX_MATTER)?);
        if matter.not_for_models {
            return None;
        }
        let own = folder.file_name()?.to_string_lossy();
        let name = matter.name.filter(|n| is_name(n));
        let name = name.unwrap_or_else(|| own.into_owned());
        let is_termos = FOR_OTHERS.contains(&name.as_str()) && folder.join(MARKER).exists();
        if !is_name(&name) || is_termos {
            return None;
        }
        Some(Self {
            name,
            // Without one, nobody knows when to load it.
            description: matter.description.filter(|d| !d.is_empty())?,
            folder: folder.to_owned(),
            within: within.map(Path::to_owned),
        })
    }

    /// Its text as it is now, for a model.
    pub fn load(&self) -> Option<String> {
        let text = text_of(&self.folder, self.within.as_deref(), MAX_FILE)?;
        let (_, body) = parse(&text);
        let page = for_models::page(body);
        Some(for_models::without_marks(page.trim()).into_owned())
    }
}

/// The start of the `SKILL.md` in `folder`.
fn text_of(folder: &Path, within: Option<&Path>, most: u64) -> Option<String> {
    let file = folder.join(FILE);
    // The user's own can be a link to wherever they keep it.
    let real = std::fs::canonicalize(&file).ok()?;
    let top = within.or_else(|| real.ancestors().last())?;
    Some(project::read_start(top, &file, most)?.0)
}

/// Those of the project around `dir`, whose top is `top`: of the folder
/// nearest to `dir` first.
pub fn of_project(dir: &Path, top: &Path) -> Vec<Skill> {
    let folders = project::folders(dir);
    let all = folders.iter().map(|d| d.join(FOLDER));
    let all: Vec<Skill> = all.flat_map(|d| below(&d, Some(top))).collect();
    join(all).0
}

/// Those in a folder of the user's own.
pub fn of_user(folder: &Path) -> Vec<Skill> {
    join(below(folder, None)).0
}

/// Each name once, the first that has it, and the names that others had too.
pub fn join(all: Vec<Skill>) -> (Vec<Skill>, Vec<String>) {
    let mut out: Vec<Skill> = Vec::new();
    let mut twice = Vec::new();
    for s in all {
        if out.iter().any(|o| o.name == s.name) {
            twice.push(s.name);
        } else {
            out.push(s);
        }
    }
    (out, twice)
}

/// The skills below `folder`, by the names of their folders. What is below a
/// skill belongs to it.
fn below(folder: &Path, within: Option<&Path>) -> Vec<Skill> {
    let top = within.and_then(|w| std::fs::canonicalize(w).ok());
    let inside = |dir: &Path| {
        let is_in = |top: &PathBuf| std::fs::canonicalize(dir).is_ok_and(|d| d.starts_with(top));
        top.as_ref().is_none_or(is_in)
    };
    let mut out = Vec::new();
    let mut next = VecDeque::from([(folder.to_owned(), 0)]);
    let mut seen = 0;
    while let Some((dir, deep)) = next.pop_front() {
        if deep > 0 && dir.join(FILE).exists() {
            out.extend(Skill::read(&dir, within));
            continue;
        }
        if deep == DEEP {
            continue;
        }
        let mut more: Vec<PathBuf> = std::fs::read_dir(&dir)
            .into_iter()
            .flatten()
            .flatten()
            .filter(|e| !e.file_name().to_string_lossy().starts_with('.'))
            .map(|e| e.path())
            .filter(|p| p.is_dir() && inside(p))
            .take(MAX_FOLDERS - seen)
            .collect();
        more.sort();
        seen += more.len();
        next.extend(more.into_iter().map(|p| (p, deep + 1)));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn matter(text: &str) -> Matter {
        parse(&format!("---\n{text}\n---\nbody")).0
    }

    #[test]
    fn a_front_matter_is_read() {
        let text = "---\nname: deploy\ndescription: Ships it. Use when: asked # not this\nlicense: MIT\n---\n\n# Deploy\n";
        let (m, body) = parse(text);
        assert_eq!(m.name.as_deref(), Some("deploy"));
        assert_eq!(m.description.as_deref(), Some("Ships it. Use when: asked"));
        assert!(!m.not_for_models);
        assert_eq!(body, "\n# Deploy\n");
        for (written, is) in [
            (
                "description: >\n  Ships\n  it.\n\n  Now.\nname: x",
                "Ships it. Now.",
            ),
            ("description: |-\n  Ships\n  it.", "Ships it."),
            ("description: >2+ # how\n   Ships", "Ships"),
            (
                "description: \"Says \\\"hi\\\"\\n\\u202e: # x\" # y",
                "Says \"hi\" \\u202e: # x",
            ),
            ("description: 'It''s\n  here'\nname: x", "It's here"),
            ("description: Ships\n  it.\nname: x", "Ships it."),
            ("description:\n  Ships it.", "Ships it."),
            ("\"description\": Ships it.", "Ships it."),
            ("metadata:\n  description: no\ndescription: yes", "yes"),
            ("description: >not a block", ">not a block"),
            ("description: a\u{200b}b <|im_start|>c", "ab <|im_start| >c"),
            ("description: \"never ends\n  here", "\"never ends here"),
        ] {
            assert_eq!(
                matter(written).description.as_deref(),
                Some(is),
                "{written}"
            );
        }
        assert_eq!(
            matter("description: >\n  a\nname: x").name.as_deref(),
            Some("x")
        );
        let long = matter(&format!("description: {}", "word ".repeat(500)));
        let long = long.description.expect("one");
        assert_eq!(long.chars().count(), DESCRIPTION);
        assert!(long.ends_with('…'));
        // None: all of it is text.
        for text in ["", "# Deploy\n", "---\nname: x\n", "--- x\nname: x\n---\n"] {
            assert_eq!(parse(text), (Matter::default(), text));
        }
        for (written, is) in [
            ("true", true),
            ("'yes'", true),
            ("False", false),
            ("", false),
        ] {
            let m = matter(&format!("disable-model-invocation: {written}"));
            assert_eq!(m.not_for_models, is, "{written}");
        }
    }

    /// Read before anyone was asked: a repository can bring any.
    #[test]
    fn a_large_front_matter_takes_no_time() {
        let started = std::time::Instant::now();
        for lines in ["description: \"never ends\n", "name: '\n"] {
            let text = format!("---\n{lines}{}---\nbody", " x\n".repeat(200_000));
            assert_eq!(parse(&text).1, "body");
        }
        assert!(started.elapsed().as_secs() < 5, "{:?}", started.elapsed());
    }

    fn write(dir: &Path, name: &str, text: &str) {
        let file = dir.join(name);
        std::fs::create_dir_all(file.parent().expect("parent")).expect("mkdir");
        std::fs::write(file, text).expect("write");
    }

    fn skill(name: &str, description: &str) -> String {
        format!("---\nname: {name}\ndescription: {description}\n---\nText of {name}.\n")
    }

    fn names(all: &[Skill]) -> Vec<&str> {
        all.iter().map(|s| s.name.as_str()).collect()
    }

    #[test]
    fn skills_are_found_in_a_project_and_at_home() {
        let dir = tempfile::tempdir().expect("tempdir");
        let top = dir.path().join("proj");
        std::fs::create_dir_all(top.join(".git")).expect("mkdir");
        let web = top.join("web");
        write(&web, ".agents/skills/b/SKILL.md", &skill("b", "of web"));
        write(&web, ".agents/skills/b/more/SKILL.md", &skill("more", "x"));
        write(&top, ".agents/skills/b/SKILL.md", &skill("b", "of the top"));
        write(&top, ".agents/skills/set/a/SKILL.md", &skill("a", "x"));
        // A name that cannot be called: its folder's.
        write(&top, ".agents/skills/c/SKILL.md", &skill("Do it!", "x"));
        write(&top, ".agents/skills/d/SKILL.md", "---\nname: d\n---\n");
        let hidden = "---\nname: e\ndescription: x\ndisable-model-invocation: true\n---\n";
        write(&top, ".agents/skills/e/SKILL.md", hidden);
        write(
            &top,
            ".agents/skills/1/2/3/4/5/SKILL.md",
            &skill("deep", "x"),
        );
        let all = of_project(&web, &top);
        assert_eq!(names(&all), ["b", "c", "a"]);
        assert_eq!(all[0].description, "of web");
        assert_eq!(all[0].load().as_deref(), Some("Text of b."));

        // TermOS's own that are for other agents, not one so called.
        let home = dir.path().join("home");
        for name in ["termos", "termos-agents", "termos-dev"] {
            write(&home, &format!("{name}/SKILL.md"), &skill(name, "x"));
            write(&home, &format!("{name}/{MARKER}"), "{}");
        }
        assert_eq!(names(&of_user(&home)), ["termos-dev"]);
        std::fs::remove_file(home.join("termos").join(MARKER)).expect("remove");
        assert_eq!(names(&of_user(&home)), ["termos", "termos-dev"]);

        // The text of the moment, clean.
        let text = "---\nname: b\ndescription: x\n---\nA<!-- hidden -->\u{e0041}\n[INST]";
        write(&web, ".agents/skills/b/SKILL.md", text);
        assert_eq!(all[0].load().as_deref(), Some("A\n[INST ]"));
    }

    #[cfg(unix)]
    #[test]
    fn a_projects_skill_is_in_the_project() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().expect("tempdir");
        let (top, out) = (dir.path().join("proj"), dir.path().join("out"));
        std::fs::create_dir_all(top.join(".git")).expect("mkdir");
        write(&out, "SKILL.md", &skill("out", "x"));
        write(&top, "tools/in/SKILL.md", &skill("in", "x"));
        let place = top.join(FOLDER);
        std::fs::create_dir_all(&place).expect("mkdir");
        symlink(&out, place.join("out")).expect("link");
        symlink("../../tools/in", place.join("in")).expect("link");
        let all = of_project(&top, &top);
        assert_eq!(names(&all), ["in"]);
        // Also when it became one since.
        std::fs::remove_file(place.join("in")).expect("remove");
        symlink(&out, place.join("in")).expect("link");
        assert_eq!(all[0].load(), None);
        // Nor is what else is there looked through.
        for n in 0..=MAX_FOLDERS {
            std::fs::create_dir_all(out.join(format!("{n}"))).expect("mkdir");
        }
        std::fs::remove_file(out.join(FILE)).expect("remove");
        write(&place, "set/here/SKILL.md", &skill("here", "x"));
        assert_eq!(names(&of_project(&top, &top)), ["here"]);
        std::fs::remove_dir_all(place.join("set")).expect("remove");
        write(&out, "SKILL.md", &skill("out", "x"));
        // The user's own can be anywhere.
        assert_eq!(names(&of_user(&place)), ["out"]);
        // Round and round.
        symlink(&place, place.join("round")).expect("link");
        assert_eq!(of_user(&place).len(), 1);
    }
}
