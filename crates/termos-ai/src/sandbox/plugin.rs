// SPDX-License-Identifier: GPL-3.0-or-later
//! Windows: a plugin in an AppContainer of its own (D-170).
//!
//! It reads its own folder, writes its data folder, and reads the folder of
//! the program that runs it (Python's, say), which no other container of
//! TermOS gets with it. Where Windows does not allow one of these, the plugin
//! runs without a container, as before there was one, and the helper says so
//! first ([`Said`]): the server tells the user. Not so one that ran in its
//! container before ([`unheld`]).

use std::path::{Path, PathBuf};

use termos_core::container::Said;

use super::appcontainer::{Access, Grant, Hidden, read_around, tool_folder};
use crate::policy::canonical;

/// A plugin, as the server starts it.
#[derive(Debug)]
pub struct Plugin<'a> {
    /// Its data folder, `<state>/plugins/<name>`.
    pub data: &'a Path,
    /// Where it is installed.
    pub folder: &'a Path,
    /// What it must not read, whatever that lies in.
    pub hidden: &'a [PathBuf],
    pub net: bool,
    /// Its program, by its path or by a name to look for, and arguments.
    pub argv: &'a [String],
}

/// Which file runs it.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Found {
    At(PathBuf),
    /// An alias of the Microsoft Store, which is no real file: a container
    /// cannot start what it stands for.
    Store(PathBuf),
    Nowhere,
}

/// Looks for `program` in the folders of `path`, as [`std::process::Command`]
/// does: `clock.exe` before `clock`, which is another system's. One with a
/// folder in its name is that file.
fn find(program: &str, path: &[PathBuf]) -> Found {
    let by_name = Path::new(program).components().count() == 1;
    let dirs = if by_name { path } else { &[PathBuf::new()] };
    let exe = format!("{program}.exe");
    let is_exe = program.to_ascii_lowercase().ends_with(".exe");
    let files: &[&str] = match (is_exe, by_name) {
        (true, _) => &[program],
        (false, true) if program.contains('.') => &[program],
        (false, true) => &[&exe],
        (false, false) => &[&exe, program],
    };
    for file in dirs.iter().flat_map(|d| files.iter().map(|f| d.join(f))) {
        // An alias cannot be followed, but looked at.
        let Ok(mut meta) = file.symlink_metadata() else {
            continue;
        };
        if meta.is_symlink() {
            let Ok(to) = file.metadata() else { continue };
            meta = to;
        }
        if meta.is_file() {
            // Without `.` in the middle, and with Windows's own separators.
            let file = file.components().collect();
            return match meta.len() {
                0 => Found::Store(file),
                _ => Found::At(file),
            };
        }
    }
    Found::Nowhere
}

/// The folders that `program` needs to start, but for the plugin's `own`; only
/// the file, where its folder is not to be opened ([`tool_folder`]).
fn folders(program: &Path, own: &Path, profile: &Path, hidden: &[PathBuf]) -> Vec<PathBuf> {
    let Some(dir) = program.parent() else {
        return Vec::new();
    };
    // A virtual environment names the Python that it was made with.
    let venv = [Some(dir), dir.parent()]
        .into_iter()
        .flatten()
        .find_map(|d| Some((d, std::fs::read_to_string(d.join("pyvenv.cfg")).ok()?)));
    let base = venv.as_ref().and_then(|(_, text)| {
        let home = text.lines().find_map(|l| {
            let (key, value) = l.split_once('=')?;
            (key.trim() == "home").then(|| PathBuf::from(value.trim()))
        })?;
        let name = program.file_name()?;
        (home.is_absolute() && home.join(name).is_file()).then(|| canonical(&home))
    });
    let may = |d: &Path| tool_folder(d, profile, hidden).map(Path::to_owned);
    let first = match &venv {
        // Its programs are in `Scripts`.
        Some((d, _)) => may(d).filter(|f| f == d),
        None => may(dir),
    };
    // A key is no program, whatever a manifest says.
    let is_key = hidden.iter().any(|h| program.starts_with(h)) && !starts_by_name(program);
    let first = first.or_else(|| (!is_key).then(|| program.to_owned()));
    let mut out: Vec<PathBuf> = Vec::new();
    for d in first.into_iter().chain(base.and_then(|d| may(&d))) {
        if !d.starts_with(own) && !out.iter().any(|o| d.starts_with(o)) {
            out.push(d);
        }
    }
    out
}

fn starts_by_name(file: &Path) -> bool {
    let ending = file.extension().and_then(|e| e.to_str());
    let known = ["exe", "com", "bat", "cmd"];
    ending.is_some_and(|e| known.iter().any(|k| e.eq_ignore_ascii_case(k)))
}

/// What becomes of a plugin that cannot be held, and `why`. A `link` in the
/// place of its data folder, and what fails only since it `ran` in its
/// container, can be its own work: it would have found a way out.
fn unheld(why: String, ran: bool, link: bool) -> Said {
    if link {
        Said::Refused("its data folder is a link now, and has to be removed".into())
    } else if ran {
        Said::Refused(format!(
            "{why}. It was in a sandbox before, so it does not run without one. To let it, take it off the list, save, and put it back"
        ))
    } else {
        Said::NotHeld(why)
    }
}

/// What a container gives a plugin.
#[derive(Debug, PartialEq, Eq)]
struct Given {
    argv: Vec<String>,
    /// Its own two folders.
    own: Vec<Grant>,
    /// Its program's.
    program: Vec<Grant>,
}

/// What `p` gets, if `program` runs it.
fn given(p: &Plugin<'_>, program: &Path, profile: &Path) -> Given {
    // Where a link leads: its folder has what the program needs.
    let (real, own) = (canonical(program), canonical(p.folder));
    let runs = if real.starts_with(&own) {
        program
    } else {
        &real
    };
    let mut argv = vec![runs.display().to_string()];
    let name = runs.file_stem().and_then(|n| n.to_str());
    if name.is_some_and(|n| n.eq_ignore_ascii_case("node")) {
        // It asks what each folder above the script is, up to the disk, and
        // stops at the first that it may not look at; but not with these.
        argv.extend(["--preserve-symlinks", "--preserve-symlinks-main"].map(str::to_owned));
    }
    argv.extend(p.argv.iter().skip(1).cloned());
    let grant = |access, path: &Path| Grant {
        access,
        path: path.to_owned(),
    };
    let mut needs = Vec::new();
    let hidden: Vec<PathBuf> = p.hidden.iter().map(|h| canonical(h)).collect();
    let around = Hidden::new(p.hidden);
    for d in folders(&real, &own, &canonical(profile), &hidden) {
        read_around(&d, &around, &mut needs);
    }
    Given {
        argv,
        own: vec![grant(Access::Write, p.data), grant(Access::Read, p.folder)],
        program: needs,
    }
}

/// Runs a plugin to its end; its exit code.
#[cfg(windows)]
pub fn run(p: &Plugin<'_>) -> i32 {
    use super::appcontainer::Place;

    let Some(first) = p.argv.first() else {
        eprintln!("termos sandbox: nothing to run");
        return 2;
    };
    let program = match find(first, &split_path()) {
        Found::Nowhere => {
            eprintln!("termos sandbox: there is no {first} here");
            return 127;
        }
        Found::At(file) => Ok(file),
        Found::Store(file) => Err(format!(
            "{} is the Microsoft Store's, which cannot start in a sandbox",
            file.display()
        )),
    };
    // Whatever is granted there would be granted where a link leads.
    let link = p.data.is_symlink();
    let ran = Place::plugin(p.data).is_some_and(|place| place.held().exists());
    let ran_in_it = match link {
        true => Err(String::new()),
        false => program.and_then(|program| contained(p, &program)),
    };
    match ran_in_it {
        Ok(code) => {
            // Windows's own words for "could not begin", such as 0xc0000135
            // for a file that it may not read.
            if code >= 0xc000_0000 {
                eprintln!("termos sandbox: {first} ended with {code:#x} in its sandbox");
            }
            code as i32
        }
        Err(why) => {
            let said = unheld(why, ran, link);
            eprintln!("{said}");
            if matches!(said, Said::Refused(_)) {
                return 126;
            }
            let ended = std::process::Command::new(first)
                .args(&p.argv[1..])
                .status();
            match ended {
                Ok(s) => s.code().unwrap_or(1),
                Err(e) => {
                    eprintln!("termos sandbox: cannot run {first}: {e}");
                    126
                }
            }
        }
    }
}

#[cfg(windows)]
fn split_path() -> Vec<PathBuf> {
    let path = std::env::var_os("PATH").unwrap_or_default();
    std::env::split_paths(&path).collect()
}

/// In its container; why not, if that could not even begin.
#[cfg(windows)]
fn contained(p: &Plugin<'_>, program: &Path) -> Result<u32, String> {
    use super::appcontainer::{Container, Place, Run, is_open};

    let profile = std::env::var_os("USERPROFILE").filter(|p| !p.is_empty());
    let profile = PathBuf::from(profile.ok_or("USERPROFILE is not set")?);
    let mut given = given(p, program, &profile);
    given.program.retain(|g| !is_open(&g.path));
    let place = Place::plugin(p.data).ok_or("no plugin has such a folder")?;
    let held = place.held();
    let inside = Container::make(place).map_err(|e| e.to_string())?;
    // Once, not for each thing beside a hidden one.
    let is_said = std::cell::Cell::new(false);
    inside
        .grant(&given.own, true, &|_| {})
        .and_then(|()| {
            inside.grant(&given.program, true, &|g| {
                if !is_said.replace(true) {
                    eprintln!("{}", Said::Opens(g.path.display().to_string()));
                }
            })
        })
        .map_err(|e| e.to_string())?;
    let env = inside.variables(&|_| true);
    inside
        .run(&Run {
            argv: &given.argv,
            folder: p.folder,
            unprotect: &[],
            net: p.net,
            env: &env,
            begins: &|| {
                if let Err(e) = std::fs::write(&held, "") {
                    eprintln!("termos sandbox: {}: {e}", held.display());
                }
                eprintln!("{}", Said::Held);
            },
        })
        .map_err(|e| format!("cannot start {}: {e}", given.argv[0]))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A disk with a user's profile and some programs on it.
    struct Disk(tempfile::TempDir);

    impl Disk {
        fn new() -> Self {
            Self(tempfile::tempdir().expect("tempdir"))
        }

        fn at(&self, p: &str) -> PathBuf {
            // With this system's own separators.
            let all = canonical(self.0.path()).join(p);
            all.components().collect()
        }

        fn file(&self, p: &str, text: &str) -> PathBuf {
            let f = self.at(p);
            std::fs::create_dir_all(f.parent().expect("a folder")).expect("mkdir");
            std::fs::write(&f, text).expect("write");
            f
        }

        fn folders(&self, program: &Path) -> Vec<PathBuf> {
            let hidden = [".ssh", ".docker"].map(|h| self.at("me").join(h));
            folders(program, &self.at("me/plugins/p"), &self.at("me"), &hidden)
        }
    }

    #[test]
    fn a_program_is_found_as_windows_does() {
        let d = Disk::new();
        let alias = d.file("store/python.exe", "");
        let python = d.file("py/python.exe", "MZ");
        let own = d.file("me/plugins/p/clock.exe", "MZ");
        let path = [d.at("missing"), d.at("py"), d.at("store")];
        assert_eq!(find("python", &path), Found::At(python.clone()));
        assert_eq!(find("python.exe", &path), Found::At(python));
        assert_eq!(find("python", &path[2..]), Found::Store(alias));
        assert_eq!(find("ruby", &path), Found::Nowhere);
        // `exec = ["./clock"]`, as the server hands it on.
        let named = d.at("me/plugins/p").join("./clock");
        // The program for Linux is beside it, and a script of pyenv's.
        d.file("me/plugins/p/clock", "ELF");
        d.file("py/ruby", "#!/bin/sh");
        let script = d.file("me/plugins/p/v1.2", "MZ");
        assert_eq!(find(&named.display().to_string(), &path), Found::At(own));
        assert_eq!(find("clock", &path), Found::Nowhere, "not from there");
        assert_eq!(find("ruby", &path), Found::Nowhere, "a script");
        let named = d.at("me/plugins/p").join("./v1.2");
        assert_eq!(find(&named.display().to_string(), &path), Found::At(script));
        assert_eq!(find("py", &[d.at("")]), Found::Nowhere, "a folder");
    }

    #[test]
    fn only_the_programs_folder_is_given() {
        let d = Disk::new();
        let python = d.file("py312/python.exe", "MZ");
        assert_eq!(d.folders(&python), [d.at("py312")]);
        // The plugin's own needs nothing.
        let own = d.file("me/plugins/p/bin/clock.exe", "MZ");
        assert_eq!(d.folders(&own), Vec::<PathBuf>::new());
        let shim = d.file("me/scoop/shims/python.exe", "MZ");
        assert_eq!(d.folders(&shim), [d.at("me/scoop")]);
        // Never the profile or what is around it.
        let lone = d.file("me/tool.exe", "MZ");
        assert_eq!(d.folders(&lone), [&*lone]);
        let bin = d.file("me/bin/tool.exe", "MZ");
        assert_eq!(d.folders(&bin), [d.at("me/bin")]);
        let above = d.file("tool.exe", "MZ");
        assert_eq!(d.folders(&above), [&*above]);
    }

    /// The manifest says which program it is, and can name any.
    #[test]
    fn one_program_opens_no_folder_that_others_use() {
        let d = Disk::new();
        for shared in [
            "me/Downloads",
            "me/documents",
            "me/AppData/Local",
            "me/.local",
        ] {
            let lone = d.file(&format!("{shared}/x.exe"), "MZ");
            assert_eq!(d.folders(&lone), [&*lone]);
            let inner = d.file(&format!("{shared}/bin/x.exe"), "MZ");
            assert_eq!(d.folders(&inner), [d.at(shared).join("bin")]);
        }
        let docker = d.file("me/.docker/bin/docker.exe", "MZ");
        assert_eq!(d.folders(&docker), [d.at("me/.docker/bin")]);
        let beside = d.file("me/.docker/x.EXE", "MZ");
        assert_eq!(d.folders(&beside), [&*beside]);
        let key = d.file("me/.ssh/id_ed25519", "key");
        assert_eq!(d.folders(&key), Vec::<PathBuf>::new());
    }

    #[test]
    fn a_plugin_that_was_held_does_not_get_out_by_breaking_that() {
        let why = || String::from("Windows says no");
        assert_eq!(unheld(why(), false, false), Said::NotHeld(why()));
        for (ran, link) in [(true, false), (false, true), (true, true)] {
            let said = unheld(why(), ran, link);
            assert!(matches!(said, Said::Refused(_)), "{said:?}");
        }
    }

    #[test]
    fn a_virtual_environment_brings_its_python() {
        let d = Disk::new();
        d.file("py312/python.exe", "MZ");
        d.file("me/.ssh/id", "key");
        let venv = |at: &str, home: &str| {
            let text = format!("home = {}\nversion = 3.12\n", d.at(home).display());
            d.file(&format!("{at}/pyvenv.cfg"), &text);
            d.file(&format!("{at}/Scripts/python.exe"), "MZ")
        };
        let own = venv("me/plugins/p/venv", "py312");
        assert_eq!(d.folders(&own), [d.at("py312")]);
        let other = venv("me/venvs/x", "py312");
        assert_eq!(d.folders(&other), [d.at("me/venvs/x"), d.at("py312")]);
        // It comes with the plugin: no way to any other folder.
        let false_one = venv("me/plugins/p/venv", "me/.ssh");
        assert_eq!(d.folders(&false_one), Vec::<PathBuf>::new());
        let lone = d.file("me/python.exe", "MZ");
        assert!(lone.is_file());
        let wide = venv("me/plugins/p/venv", "me");
        assert_eq!(d.folders(&wide), Vec::<PathBuf>::new());
    }

    #[test]
    fn what_a_plugin_is_given() {
        let d = Disk::new();
        let python = d.file("me/tools/python/python.exe", "MZ");
        d.file("me/tools/python/key", "secret");
        let node = d.file("node/node.exe", "MZ");
        let own = d.file("me/plugins/p/clock.exe", "MZ");
        let (data, folder) = (d.at("state/plugins/p"), d.at("me/plugins/p"));
        let hidden = [d.at("me/tools/python/key")];
        let with = |program: &Path| {
            let argv = [String::from("as written"), "a b.py".into()];
            let p = Plugin {
                data: &data,
                folder: &folder,
                hidden: &hidden,
                net: false,
                argv: &argv,
            };
            let mut g = given(&p, program, &d.at("me"));
            let words = g.argv.split_off(1);
            // Paths: Windows may write one with `\\`.
            assert_eq!(g.argv.len(), 1);
            assert_eq!(Path::new(&g.argv[0]), program);
            assert_eq!(
                g.own,
                [
                    Grant {
                        access: Access::Write,
                        path: data.clone()
                    },
                    Grant {
                        access: Access::Read,
                        path: folder.clone()
                    }
                ]
            );
            let needs: Vec<_> = g.program.into_iter().map(|g| (g.access, g.path)).collect();
            (words, needs)
        };
        assert_eq!(with(&own), (vec!["a b.py".into()], Vec::new()));
        let python_needs = vec![
            (Access::List, d.at("me/tools/python")),
            (Access::Read, python.clone()),
        ];
        assert_eq!(with(&python), (vec!["a b.py".into()], python_needs));
        let flags = ["--preserve-symlinks", "--preserve-symlinks-main", "a b.py"];
        assert_eq!(
            with(&node),
            (
                flags.map(str::to_owned).to_vec(),
                vec![(Access::Read, d.at("node"))]
            )
        );
    }
}
