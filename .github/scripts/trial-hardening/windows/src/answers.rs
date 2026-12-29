// SPDX-License-Identifier: GPL-3.0-or-later
//! The answers: a line each, `== RESULT system / question: YES|NO|text`, where
//! YES is always what we hope for.

use std::io::Write as _;

use crate::text::{Seen, one_line};

#[derive(Debug, Default)]
pub struct Answers {
    system: String,
    said: Vec<(String, String)>,
    broken: usize,
}

impl Answers {
    pub fn new(system: &str) -> Self {
        Self {
            system: system.to_owned(),
            ..Self::default()
        }
    }

    pub fn say(&mut self, question: &str, answer: &str) {
        let answer = one_line(answer);
        println!("== RESULT {} / {question}: {answer}", self.system);
        self.said.push((question.to_owned(), answer));
    }

    /// The trial itself is at fault: no answer, and a red job.
    pub fn broken(&mut self, question: &str, why: &str) {
        println!("== BROKEN {} / {question}: {}", self.system, one_line(why));
        self.said
            .push((question.to_owned(), "**the trial is broken here**".into()));
        self.broken += 1;
    }

    /// Something that must work.
    pub fn door(&mut self, question: &str, came: Seen) {
        match came {
            Seen::Did(what) if what.is_empty() => self.say(question, "YES"),
            Seen::Did(what) => self.say(question, &format!("YES ({what})")),
            Seen::Refused(why) | Seen::Silent(why) => self.say(question, &format!("NO ({why})")),
        }
    }

    /// Something that must be refused. A program that did not even try proves
    /// no wall.
    pub fn wall(&mut self, question: &str, came: Seen) {
        match came {
            Seen::Did(what) => self.say(question, &format!("NO, it did ({what})")),
            Seen::Refused(why) => self.say(question, &format!("YES ({why})")),
            Seen::Silent(why) => self.broken(question, &format!("it did not try: {why}")),
        }
    }

    /// A wall that Windows's access lists make: refused for another reason, such
    /// as a pipe that is not there, it would prove nothing.
    pub fn denied(&mut self, question: &str, came: Seen) {
        match came {
            // ERROR_ACCESS_DENIED, as Rust writes it.
            Seen::Refused(why) if !why.contains("(os error 5)") => {
                self.broken(question, &format!("refused for another reason: {why}"));
            }
            other => self.wall(question, other),
        }
    }

    /// Something that works here without a container, or the questions after it
    /// mean nothing.
    pub fn control(&mut self, came: Seen, what: &str) -> Result<(), String> {
        match came {
            Seen::Did(_) => Ok(()),
            other => Err(format!("not so: {what} ({other:?})")),
        }
    }

    /// The page of the run, and the exit code.
    pub fn end(self) -> i32 {
        println!("{} answers, {} broken", self.said.len(), self.broken);
        if let Some(page) = std::env::var_os("GITHUB_STEP_SUMMARY") {
            let mut out = format!(
                "## {}\n\n| Question | Answer |\n| --- | --- |\n",
                self.system
            );
            for (question, answer) in &self.said {
                out.push_str(&format!("| {question} | {} |\n", answer.replace('|', "/")));
            }
            let file = std::fs::OpenOptions::new()
                .append(true)
                .create(true)
                .open(page);
            if let Err(e) = file.and_then(|mut f| f.write_all(out.as_bytes())) {
                println!("no page for this run: {e}");
            }
        }
        i32::from(self.broken > 0 || self.said.is_empty())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_program_that_did_not_try_proves_no_wall() {
        let mut a = Answers::new("test");
        a.wall("a", Seen::Refused("5".into()));
        a.wall("b", Seen::Did("read".into()));
        assert_eq!(a.said[0].1, "YES (5)");
        assert_eq!(a.said[1].1, "NO, it did (read)");
        assert_eq!(a.broken, 0);
        a.wall("c", Seen::Silent("exit 1".into()));
        assert_eq!(a.broken, 1);
        assert_eq!(a.end(), 1);
    }

    #[test]
    fn a_pipe_that_is_not_there_proves_no_wall() {
        let mut a = Answers::new("test");
        a.denied("a", Seen::Refused("Access is denied. (os error 5)".into()));
        assert_eq!(a.broken, 0);
        a.denied("b", Seen::Did("talk".into()));
        assert_eq!(a.said[1].1, "NO, it did (talk)");
        a.denied("c", Seen::Refused("not found (os error 2)".into()));
        assert_eq!(a.broken, 1);
    }

    #[test]
    fn what_must_work_and_does_not_is_an_answer() {
        let mut a = Answers::new("test");
        a.door("a", Seen::Did(String::new()));
        a.door("b", Seen::Silent("exit 1".into()));
        assert_eq!(a.said[0].1, "YES");
        assert_eq!(a.said[1].1, "NO (exit 1)");
        assert_eq!(a.end(), 0);
    }

    #[test]
    fn no_answers_are_a_broken_trial() {
        assert_eq!(Answers::new("test").end(), 1);
    }

    #[test]
    fn a_control_that_fails_ends_the_part() {
        let mut a = Answers::new("test");
        assert!(a.control(Seen::Did("x".into()), "x").is_ok());
        assert!(a.control(Seen::Refused("5".into()), "x").is_err());
    }
}
