// SPDX-License-Identifier: GPL-3.0-or-later
//! Trial T2 of M12d, for `windows-latest`: what a plugin in an AppContainer of
//! its own can and cannot do (docs of the trial: `trial-hardening.yml`).
//!
//! `trial-appcontainer ask [--system NAME] [--in FOLDER] [--short]` asks and
//! answers; it starts itself again in containers it makes, as
//! `trial-appcontainer inside …`. `--short` is for a user who may not change the
//! folders of the interpreters. The exit code is 1 only when the trial itself is
//! broken.

#[cfg_attr(not(any(windows, test)), allow(dead_code))]
mod answers;
#[cfg(windows)]
mod ask;
#[cfg(windows)]
mod inside;
#[cfg_attr(not(any(windows, test)), allow(dead_code))]
mod scripts;
#[cfg_attr(not(any(windows, test)), allow(dead_code))]
mod text;
#[cfg(windows)]
mod win;

#[cfg(windows)]
fn main() {
    use std::time::Duration;
    // Whatever hangs: the job has 25 minutes, and its log should say so.
    const MOST: Duration = Duration::from_secs(18 * 60);

    let args: Vec<String> = std::env::args().skip(1).collect();
    let code = match args.first().map(String::as_str) {
        Some("inside") => inside::run(&args[1..]),
        Some("helper") if args.len() == 2 => match ask::helper(&args[1]) {
            Ok(code) => code as i32,
            Err(e) => {
                println!("the helper failed: {e}");
                1
            }
        },
        Some("ask") => {
            std::thread::spawn(|| {
                std::thread::sleep(MOST);
                println!("== BROKEN: the trial took longer than {} s", MOST.as_secs());
                std::process::exit(1);
            });
            let after = |flag: &str| {
                let at = args.iter().position(|a| a == flag)?;
                args.get(at + 1).cloned()
            };
            let system = after("--system").unwrap_or_else(|| "windows".into());
            let place = after("--in").or_else(|| std::env::var("LOCALAPPDATA").ok());
            let short = args.iter().any(|a| a == "--short");
            let mut answers = answers::Answers::new(&system);
            match place {
                Some(place) => ask::ask(&mut answers, place.as_ref(), short),
                None => answers.broken("where to work", "no LOCALAPPDATA and no --in"),
            }
            answers.end()
        }
        _ => {
            println!("usage: trial-appcontainer ask [--system NAME] [--in FOLDER] [--short]");
            2
        }
    };
    std::process::exit(code);
}

#[cfg(not(windows))]
fn main() {
    eprintln!("this trial is for Windows");
    std::process::exit(2);
}
