// SPDX-License-Identifier: GPL-3.0-or-later
//! What needs no Windows: access lists as text, what a program in the
//! container says, command lines.

/// Reading and writing a pipe, without the right to make another instance of
/// it (`FILE_GENERIC_READ | FILE_GENERIC_WRITE` without
/// `FILE_CREATE_PIPE_INSTANCE`), as OpenSSH's agent for Windows has it.
pub const TALK: &str = "0x12019b";

/// An access list for `(rights, SID)`, nothing inherited; with the integrity
/// `label` of an object when one is named (`LW`, `ME`).
pub fn access_list(entries: &[(&str, &str)], label: Option<&str>) -> String {
    let mut out = String::from("D:P");
    for (rights, sid) in entries {
        out.push_str(&format!("(A;;{rights};;;{sid})"));
    }
    if let Some(label) = label {
        out.push_str(&format!("S:(ML;;NW;;;{label})"));
    }
    out
}

/// The access list `sddl` of a file without the entries for `sid`, with all
/// others as the file's own: what its folder passes on no longer counts.
pub fn without(sddl: &str, sid: &str) -> String {
    let start = sddl.find("D:").map_or(0, |at| at + 2);
    let mut out = String::from("D:P");
    for entry in sddl[start..].split('(').skip(1) {
        let Some(entry) = entry.split(')').next() else {
            continue;
        };
        let mut parts: Vec<&str> = entry.split(';').collect();
        if parts.last() == Some(&sid) || parts.len() < 6 {
            continue;
        }
        // Two letters for each flag; `ID` says that it was inherited.
        let flags: String = parts[1]
            .as_bytes()
            .chunks(2)
            .filter(|f| *f != b"ID")
            .map(String::from_utf8_lossy)
            .collect();
        parts[1] = &flags;
        out.push_str(&format!("({})", parts.join(";")));
    }
    out
}

/// The access list `sddl` with one more entry, before those inherited.
pub fn with(sddl: &str, rights: &str, sid: &str) -> String {
    let at = sddl.find('(').unwrap_or(sddl.len());
    format!("{}(A;;{rights};;;{sid}){}", &sddl[..at], &sddl[at..])
}

/// What came of something that a program tried in the container.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Seen {
    Did(String),
    /// Windows, or the program's own library, refused it.
    Refused(String),
    /// The program did not come so far as to say either.
    Silent(String),
}

pub const DID: &str = "trial: did";
pub const REFUSED: &str = "trial: refused";

/// Reads the last word of a program that says `DID …` or `REFUSED …`.
pub fn seen(said: &str, end: &str) -> Seen {
    for line in said.lines().rev().map(str::trim) {
        if let Some(what) = line.strip_prefix(DID) {
            return Seen::Did(what.trim().to_owned());
        }
        if let Some(what) = line.strip_prefix(REFUSED) {
            return Seen::Refused(what.trim().to_owned());
        }
    }
    let last = said.lines().rev().map(str::trim).find(|l| !l.is_empty());
    Seen::Silent(format!("{end}: {}", last.unwrap_or("it said nothing")))
}

/// One line of an answer.
pub fn one_line(said: &str) -> String {
    let said = said.split_whitespace().collect::<Vec<_>>().join(" ");
    said.chars().take(600).collect()
}

/// One argument as the C runtime reads a command line.
pub fn quote(arg: &str) -> String {
    if !arg.is_empty() && !arg.contains([' ', '\t', '\n', '"']) {
        return arg.to_owned();
    }
    let mut out = String::from('"');
    let mut slashes = 0;
    for c in arg.chars() {
        if c == '\\' {
            slashes += 1;
            continue;
        }
        // Backslashes count twice before a quote only.
        out.push_str(&"\\".repeat(if c == '"' { 2 * slashes + 1 } else { slashes }));
        slashes = 0;
        out.push(c);
    }
    out.push_str(&"\\".repeat(2 * slashes));
    out.push('"');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_access_list_names_each_and_the_label() {
        assert_eq!(
            access_list(&[("GA", "S-1-5-21-1"), (TALK, "S-1-15-2-7")], None),
            "D:P(A;;GA;;;S-1-5-21-1)(A;;0x12019b;;;S-1-15-2-7)"
        );
        assert_eq!(
            access_list(&[("GA", "S-1-5-21-1")], Some("ME")),
            "D:P(A;;GA;;;S-1-5-21-1)S:(ML;;NW;;;ME)"
        );
    }

    #[test]
    fn a_file_is_taken_out_of_what_its_folder_passes_on() {
        let old = "D:AI(A;ID;0x1200a9;;;S-1-15-2-7)(A;OICIID;FA;;;SY)(A;;FA;;;S-1-15-2-77)";
        assert_eq!(
            without(old, "S-1-15-2-7"),
            "D:P(A;OICI;FA;;;SY)(A;;FA;;;S-1-15-2-77)"
        );
    }

    #[test]
    fn an_entry_is_added_before_the_others() {
        assert_eq!(
            with("D:PAI(A;OICI;FA;;;SY)", "0x100080", "S-1-15-2-7"),
            "D:PAI(A;;0x100080;;;S-1-15-2-7)(A;OICI;FA;;;SY)"
        );
        assert_eq!(with("D:P", "GA", "SY"), "D:P(A;;GA;;;SY)");
    }

    #[test]
    fn a_program_that_says_nothing_has_not_been_refused() {
        assert_eq!(
            seen("x\r\ntrial: did echo: hi\r\n", "exit 0"),
            Seen::Did("echo: hi".into())
        );
        assert_eq!(
            seen("trial: refused 5\n", "exit 0"),
            Seen::Refused("5".into())
        );
        assert_eq!(
            seen("Fatal Python error\n\n", "exit 1"),
            Seen::Silent("exit 1: Fatal Python error".into())
        );
        assert_eq!(
            seen("", "exit 9"),
            Seen::Silent("exit 9: it said nothing".into())
        );
    }

    #[test]
    fn arguments_come_back_whole() {
        assert_eq!(quote(r"C:\a b\"), r#""C:\a b\\""#);
        assert_eq!(quote(r#"say "hi""#), r#""say \"hi\"""#);
        assert_eq!(quote(r#"\" x"#), r#""\\\" x""#);
        assert_eq!(quote(r"C:\plain"), r"C:\plain");
        assert_eq!(quote(""), "\"\"");
    }
}
