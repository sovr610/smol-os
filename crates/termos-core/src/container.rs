// SPDX-License-Identifier: GPL-3.0-or-later
//! Windows: TermOS's AppContainers (D-108, D-170), as far as both the server
//! and the sandbox's helper have to know them: their names, who may open a
//! plugin's pipe, and what the helper says while it starts a plugin.

use std::fmt;
use std::io;
use std::path::{Path, PathBuf};

use crate::paths::fnv1a64;

/// The container for agents' commands of one TermOS installation (its state
/// folder), so a test's container is not the user's.
pub fn for_agents(state_dir: &Path) -> String {
    format!("TermOS.Agents.{:016x}", key(state_dir))
}

/// The container of the plugin whose own folder is `data`,
/// `<state>/plugins/<name>`: 63 characters at most, where Windows takes 64.
/// `None`: there can be no such plugin.
pub fn for_plugin(data: &Path) -> Option<String> {
    let name = data.file_name()?.to_str()?;
    let known = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'_');
    if name.len() > 32 || !name.bytes().all(known) {
        return None;
    }
    Some(format!("TermOS.Plugin.{:016x}.{name}", key(data.parent()?)))
}

fn key(folder: &Path) -> u64 {
    // However a variable writes it: with `/`, or one at the end.
    let folder: PathBuf = folder.components().collect();
    fnv1a64(folder.to_string_lossy().to_lowercase().as_bytes())
}

/// The SID of one container, as text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sid(String);

impl Sid {
    /// Only a single container's, `S-1-15-2-` and seven numbers:
    /// `S-1-15-2-1` is every one of all programs.
    pub fn new(text: &str) -> Option<Self> {
        let numbers = text.strip_prefix("S-1-15-2-")?;
        let all = numbers.split('-').all(|n| n.parse::<u32>().is_ok());
        (all && numbers.split('-').count() == 7).then(|| Self(text.to_owned()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// The SID of the container `name`, whether it is made already or not; `None`
/// where there are no containers.
#[cfg_attr(not(windows), allow(clippy::unnecessary_wraps))]
pub fn sid(name: &str) -> io::Result<Option<Sid>> {
    #[cfg(windows)]
    {
        sys::sid(name).map(Some)
    }
    #[cfg(not(windows))]
    {
        let _ = name;
        Ok(None)
    }
}

/// Reading and writing a pipe, without the right to make another instance of
/// it (`FILE_CREATE_PIPE_INSTANCE`), as OpenSSH's agent for Windows has it.
/// `GRGW` has that right: a plugin could pose as the server.
const TALK: &str = "0x12019b";

/// Who may open a pipe: `user`, and one container. The user needs `GA`: with
/// less the server could not make its own next instance.
#[cfg_attr(not(any(windows, test)), allow(dead_code))]
pub(crate) fn pipe_access(user: &str, container: Option<&Sid>) -> String {
    let container = container.map(|c| format!("(A;;{TALK};;;{})", c.0));
    format!("D:P(A;;GA;;;{user}){}", container.unwrap_or_default())
}

/// What the helper says on stderr before a plugin runs. Whatever follows
/// one that is not [`Said::Opens`] is the plugin's own.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Said {
    /// Windows changes the permissions of all that is in this folder.
    Opens(String),
    /// It runs in its container.
    Held,
    /// It runs without one: why.
    NotHeld(String),
    /// It does not run: why.
    Refused(String),
}

const OPENS: &str = "termos sandbox: opens ";
const HELD: &str = "termos sandbox: holds";
const NOT_HELD: &str = "termos sandbox: does not hold: ";
const REFUSED: &str = "termos sandbox: does not start it: ";

impl fmt::Display for Said {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (head, what) = match self {
            Self::Opens(folder) => (OPENS, folder.as_str()),
            Self::Held => (HELD, ""),
            Self::NotHeld(why) => (NOT_HELD, why.as_str()),
            Self::Refused(why) => (REFUSED, why.as_str()),
        };
        f.write_str(head)?;
        // One line, whatever is in it.
        let what: String = what
            .chars()
            .map(|c| if c.is_control() { ' ' } else { c })
            .collect();
        f.write_str(&what)
    }
}

impl Said {
    pub fn parse(line: &str) -> Option<Self> {
        if line == HELD {
            return Some(Self::Held);
        }
        let after = |head| line.strip_prefix(head).map(str::to_owned);
        let opens = after(OPENS).map(Self::Opens);
        let not_held = || after(NOT_HELD).map(Self::NotHeld);
        opens
            .or_else(not_held)
            .or_else(|| after(REFUSED).map(Self::Refused))
    }
}

#[cfg(windows)]
mod sys {
    use std::io;

    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::Security::Authorization::ConvertSidToStringSidW;
    use windows_sys::Win32::Security::Isolation::DeriveAppContainerSidFromAppContainerName;
    use windows_sys::Win32::Security::{FreeSid, PSID};

    #[allow(unsafe_code)]
    pub(super) fn sid(name: &str) -> io::Result<super::Sid> {
        let wide: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
        let mut sid: PSID = std::ptr::null_mut();
        // SAFETY: a string with its zero and a place for the SID.
        let hr = unsafe { DeriveAppContainerSidFromAppContainerName(wide.as_ptr(), &raw mut sid) };
        if hr < 0 {
            return Err(io::Error::other(format!(
                "Windows has no container for it ({hr:#x})"
            )));
        }
        let mut text: *mut u16 = std::ptr::null_mut();
        // SAFETY: the SID just made, freed once and not used after; the string
        // ends with a zero and is freed once, too.
        let said = unsafe {
            let ok = ConvertSidToStringSidW(sid, &raw mut text);
            let failed = io::Error::last_os_error();
            FreeSid(sid);
            if ok == 0 {
                return Err(failed);
            }
            let len = (0..).take_while(|&i| *text.add(i) != 0).count();
            let said = String::from_utf16_lossy(std::slice::from_raw_parts(text, len));
            LocalFree(text.cast());
            said
        };
        super::Sid::new(&said).ok_or_else(|| io::Error::other(format!("not a container: {said}")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    const ONE: &str = "S-1-15-2-1-22-333-4444-55555-666666-4294967295";

    #[test]
    fn each_plugin_has_a_container_of_its_own() {
        let root = Path::new("/home/me/state/plugins");
        let longest = "a-b_c".repeat(7)[..32].to_owned();
        let name = for_plugin(&root.join(&longest)).expect("a name");
        assert!(name.starts_with("TermOS.Plugin.") && name.ends_with(&format!(".{longest}")));
        assert_eq!(name.len(), 63);
        let other = |d: &str| for_plugin(Path::new(d)).expect("a name");
        assert_ne!(other("/s/plugins/clock"), other("/s/plugins/clock2"));
        assert_ne!(other("/s/plugins/clock"), other("/t/plugins/clock"));
        assert_eq!(other("/s/plugins/clock"), other("/S/Plugins/clock"));
        assert_eq!(other("/s/plugins/clock"), other("/s/./plugins//clock"));
        for bad in [
            "/s/plugins/Clock",
            "/s/plugins/a.b",
            "/",
            &format!("/s/{longest}x"),
        ] {
            assert_eq!(for_plugin(Path::new(bad)), None, "{bad}");
        }
        // What an installation has already stays its own.
        let agents = for_agents(Path::new(r"C:\Users\me\AppData\Local\termos"));
        assert!(agents.starts_with("TermOS.Agents.") && agents.len() == 30);
        assert_eq!(
            agents,
            for_agents(Path::new(r"c:\users\ME\AppData\Local\termos"))
        );
    }

    #[test]
    fn a_pipe_is_open_to_the_user_and_one_container() {
        let sid = Sid::new(ONE).expect("a container");
        assert_eq!(
            pipe_access("S-1-5-21-1", Some(&sid)),
            format!("D:P(A;;GA;;;S-1-5-21-1)(A;;0x12019b;;;{ONE})")
        );
        assert_eq!(pipe_access("S-1-5-21-1", None), "D:P(A;;GA;;;S-1-5-21-1)");
        // All containers, a user, something in between.
        for bad in [
            "S-1-15-2-1",
            "S-1-15-2-2",
            "S-1-5-21-1-2-3-1001",
            "S-1-15-2-1-2-3-4-5-6",
            "S-1-15-2-1-2-3-4-5-6-7-8",
            "S-1-15-2-1-2-3-4-5-6-x",
            "S-1-15-2-1-2-3-4-5-6-7)(A;;GA;;;WD",
            "AC",
        ] {
            assert_eq!(Sid::new(bad), None, "{bad}");
        }
    }

    /// The trial on Windows showed which rights are needed and which are too
    /// many; `GW` has 0x4 in it.
    #[test]
    fn talking_is_not_making_another_instance() {
        let talk = u32::from_str_radix(&TALK[2..], 16).expect("a number");
        const CREATE_PIPE_INSTANCE: u32 = 0x4;
        assert_eq!(talk & CREATE_PIPE_INSTANCE, 0);
        assert_eq!(talk & 0x3, 3, "it reads and writes");
    }

    proptest! {
        #[test]
        fn what_the_helper_says_comes_back(text in "\\PC{0,60}") {
            let with_text = [
                Said::Opens(text.clone()),
                Said::NotHeld(text.clone()),
                Said::Refused(text),
            ];
            for said in with_text.into_iter().chain([Said::Held]) {
                prop_assert_eq!(Said::parse(&said.to_string()), Some(said));
            }
        }

        #[test]
        fn it_is_one_line(text in "[a\r\n]{0,8}") {
            let line = Said::NotHeld(text).to_string();
            prop_assert_eq!(line.lines().count(), 1);
        }
    }

    #[test]
    fn what_programs_say_is_not_the_helpers() {
        for line in [
            "",
            "holds",
            "termos sandbox-exec: x",
            " termos sandbox: holds",
        ] {
            assert_eq!(Said::parse(line), None, "{line}");
        }
    }

    #[cfg(windows)]
    #[test]
    fn a_container_has_its_sid_before_it_is_made() {
        let one = sid("TermOS.Plugin.0000000000000000.a-b_c").expect("a SID");
        let two = sid("TermOS.Plugin.0000000000000000.b").expect("a SID");
        assert!(
            one.is_some() && two.is_some() && one != two,
            "{one:?} {two:?}"
        );
    }
}
