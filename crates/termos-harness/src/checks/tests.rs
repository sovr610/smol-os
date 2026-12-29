// SPDX-License-Identifier: GPL-3.0-or-later
//! With the real sandbox where there is one, and with what a system without
//! one would say.

use termos_ai::sandbox::Landlock;

use super::*;

/// A checkout with what a run needs beside it.
struct Fixture {
    dir: tempfile::TempDir,
    cache: Cache,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::create_dir_all(dir.path().join("web")).expect("mkdir");
        let cache = Cache::new(&dir.path().join("state")).expect("a cache");
        Self { dir, cache }
    }

    fn top(&self) -> PathBuf {
        self.dir.path().join("web")
    }

    fn policy(&self) -> Policy {
        let (data, state) = (self.dir.path().join("data"), self.dir.path().join("state"));
        let limit = Duration::from_secs(60);
        Policy::new(&self.top(), Some(&data), &state, &self.cache, limit)
    }

    /// Of a system that has none.
    fn bare(&self) -> Policy {
        Policy {
            caps: Some(Capabilities::none()),
            ..self.policy()
        }
    }

    fn yes(&self) {
        let data = self.dir.path().join("data");
        trust::unsandboxed_checks(Some(&data), &self.top())
            .save(&data, true)
            .expect("save");
    }

    fn run(&self, commands: &[&str], policy: &Policy) -> Vec<Done> {
        let (_tx, stop) = watch::channel(false);
        self.run_with(commands, policy, stop, None)
    }

    fn run_with(
        &self,
        commands: &[&str],
        policy: &Policy,
        stop: watch::Receiver<bool>,
        live: Option<Live>,
    ) -> Vec<Done> {
        let steps: Vec<Step> = commands.iter().map(|c| step(c)).collect();
        block_on(run(&self.top(), &steps, policy, stop, live))
    }

    fn run_step(&self, step: Step, policy: &Policy) -> Done {
        let (_tx, stop) = watch::channel(false);
        block_on(run(&self.top(), &[step], policy, stop, None)).remove(0)
    }
}

fn block_on<T>(what: impl Future<Output = T>) -> T {
    let mut rt = tokio::runtime::Builder::new_current_thread();
    let rt = rt.enable_all().build().expect("a runtime");
    rt.block_on(what)
}

fn step(command: &str) -> Step {
    Step {
        name: "test".into(),
        command: command.into(),
        dir: PathBuf::new(),
        from: "Makefile".into(),
    }
}

fn why(d: &Done) -> &str {
    match &d.outcome {
        Outcome::NotRun(why) => why,
        other => panic!("{other:?}: {:?}", d.tail),
    }
}

/// The real sandbox, or `None` where there is none.
#[cfg(target_os = "linux")]
fn sandboxed(f: &Fixture) -> Option<Policy> {
    let caps = sandbox::probe(None);
    if caps.confinement(SandboxMode::Auto) == Confinement::Full {
        return Some(f.policy());
    }
    let line = caps.describe(SandboxMode::Auto);
    // CI sets this where bubblewrap is installed, so a broken sandbox cannot
    // pass as an absent one.
    assert!(
        std::env::var("TERMOS_REQUIRE_SANDBOX").is_err(),
        "the sandbox is required here but: {line}"
    );
    eprintln!("SKIPPED: {line}");
    None
}

/// The rule above all others.
#[test]
fn without_a_sandbox_nothing_runs_unless_the_user_said_so() {
    let f = Fixture::new();
    let marker = f.top().join("ran");
    let command = "echo x > ran";
    let landlock = Policy {
        caps: Some(Capabilities {
            landlock: Landlock::Full,
            ..Capabilities::none()
        }),
        ..f.policy()
    };
    // Its helper is not there.
    let seatbelt = Policy {
        caps: Some(Capabilities {
            seatbelt: true,
            ..Capabilities::none()
        }),
        ..f.policy()
    };
    // Trust in the project's own commands is another answer.
    let data = f.dir.path().join("data");
    std::fs::write(f.top().join("termos.toml"), "[tasks]\ntest = \"x\"\n").expect("write");
    trust::check(Some(&data), &f.top())
        .save(&data, true)
        .expect("save");
    for policy in [f.bare(), landlock, seatbelt] {
        let done = f.run(&[command, command], &policy);
        assert_eq!(done.len(), 2);
        assert!(why(&done[0]).contains("not said yes"), "{done:?}");
        assert!(!done[0].sandboxed && !marker.exists());
    }
    f.yes();
    let done = f.run(&[command], &f.bare());
    assert_eq!(done[0].outcome, Outcome::Passed, "{done:?}");
    assert!(!done[0].sandboxed && marker.exists());
}

/// It would look like a failed test, or run without one.
#[cfg(unix)]
#[test]
fn a_sandbox_that_does_not_start_checks_nothing() {
    let f = Fixture::new();
    // Also with the user's yes: there is a sandbox, so that was not asked.
    f.yes();
    let policy = stand_in(&f, "echo 'bwrap: no luck' >&2; exit 1");
    let done = f.run(&["echo x > ran"], &policy);
    assert_eq!(why(&done[0]), "the sandbox does not start: bwrap: no luck");
    assert!(!f.top().join("ran").exists());
}

/// A socket that it was to hide has gone just now: the check itself runs all
/// the same, once, and what is said of it is its own.
#[cfg(unix)]
#[test]
fn a_socket_that_goes_does_not_fail_a_check() {
    let f = Fixture::new();
    let tries = f.dir.path().join("tries");
    let script = |fails: u32| {
        format!(
            "case \"$*\" in *its-check*) echo x >> '{0}'; [ $(wc -l < '{0}') -gt {fails} ] || {{ echo \"bwrap: Can't mkdir parents for /a/s: Read-only file system\" >&2; exit 1; }}; echo not ok 1; exit 1;; esac",
            tries.display()
        )
    };
    let ran = |fails| {
        let done = f.run(&["its-check"], &stand_in(&f, &script(fails)));
        let times = std::fs::read_to_string(&tries)
            .expect("tries")
            .lines()
            .count();
        std::fs::remove_file(&tries).expect("rm");
        (done, times)
    };
    let (done, times) = ran(2);
    assert_eq!(done[0].outcome, Outcome::Failed, "{done:?}");
    assert_eq!((done[0].tail.join(" "), times), ("not ok 1".into(), 3));
    // Not for ever.
    assert_eq!(ran(9).1, 3);
}

/// A `bwrap` that is this script.
#[cfg(unix)]
fn stand_in(f: &Fixture, script: &str) -> Policy {
    let bwrap = f.dir.path().join("bwrap");
    // Not by this process: a child another test starts meanwhile would hold
    // it open, and it could not run ("Text file busy").
    let made = std::process::Command::new("/bin/sh")
        .args(["-c", "printf '%s' \"$2\" > \"$1\"; chmod 755 \"$1\"", "sh"])
        .args([&bwrap, Path::new(&format!("#!/bin/sh\n{script}\n"))])
        .status();
    assert!(made.expect("sh").success());
    Policy {
        caps: Some(Capabilities {
            bwrap: Some(bwrap),
            ..Capabilities::none()
        }),
        ..f.policy()
    }
}

/// It can hang as it starts, on a network drive for example. Whoever stops
/// the checks does not wait for that, and nothing runs afterwards.
#[cfg(unix)]
#[test]
fn stopping_ends_a_sandbox_that_hangs_as_it_starts() {
    let f = Fixture::new();
    let policy = stand_in(&f, "echo x > hangs; exec sleep 50");
    let (tx, stop) = watch::channel(false);
    let hangs = f.top().join("hangs");
    let stopper = std::thread::spawn(move || {
        while !hangs.exists() {
            std::thread::sleep(Duration::from_millis(10));
        }
        let _ = tx.send(true);
        // Not closed: the checks would then not look any more.
        tx
    });
    let start = Instant::now();
    let done = f.run_with(&["echo x > ran"], &policy, stop, None);
    assert!(start.elapsed() < Duration::from_secs(20), "{done:?}");
    assert_eq!(done[0].outcome, Outcome::Stopped, "{done:?}");
    assert!(!f.top().join("ran").exists());
    drop(stopper.join().expect("joined"));
}

/// TermOS can be replaced by an update while a check runs. But a check that
/// breaks its own sandbox has failed.
#[cfg(unix)]
#[test]
fn only_what_the_sandbox_says_is_not_the_checks_fault() {
    let f = Fixture::new();
    // The first run is the look whether it starts.
    let once = "test -e ../twice && { echo \"$SAYS\"; exit 1; }; echo > ../twice";
    let policy = stand_in(&f, once);
    let run = |says: &str| {
        let _ = std::fs::remove_file(f.dir.path().join("twice"));
        let mut policy = policy.clone();
        policy.env.push(("SAYS".into(), says.into()));
        f.run(&["x"], &policy).remove(0)
    };
    let gone = run("bwrap: execvp /x/termos: No such file or directory");
    assert!(why(&gone).contains("/x/termos"), "{gone:?}");
    assert!(why(&gone).contains("does not start"), "{gone:?}");
    assert_eq!(run("a test broke").outcome, Outcome::Failed);
}

/// The whole home folder would be writable, with `~/.bashrc`.
#[cfg(target_os = "linux")]
#[test]
fn a_checkout_that_is_the_home_folder_has_no_sandbox() {
    let f = Fixture::new();
    let Some(policy) = sandboxed(&f) else {
        return;
    };
    let (_tx, stop) = watch::channel(false);
    let home = home().expect("a home");
    let done = block_on(run(&home, &[step("true")], &policy, stop, None));
    assert!(why(&done[0]).contains("home folder"), "{done:?}");
}

/// The sandbox itself, as agents' commands have it, but for the network.
#[cfg(target_os = "linux")]
#[test]
fn a_check_writes_in_the_checkout_only() {
    let f = Fixture::new();
    let Some(mut policy) = sandboxed(&f) else {
        return;
    };
    let secret = f.dir.path().join("recordings");
    std::fs::create_dir(&secret).expect("mkdir");
    std::fs::write(secret.join("a"), "canary").expect("write");
    policy.hide.push(secret.clone());
    std::fs::create_dir(f.top().join(".git")).expect("mkdir");
    std::fs::write(f.top().join(".git/config"), "[core]\n").expect("write");
    let outside = f.dir.path().join("outside");
    let script = format!(
        "echo in > in; echo x > {out}; echo x >> .git/config; echo x > \"$GOCACHE.x\"; cat {secret}/a; echo $CI $LANGUAGE; true",
        out = outside.display(),
        secret = secret.display(),
    );
    let done = f.run(&[&script], &policy);
    assert_eq!(done[0].outcome, Outcome::Passed, "{done:?}");
    assert!(done[0].sandboxed);
    assert!(f.top().join("in").exists());
    assert!(!outside.exists());
    let config = std::fs::read_to_string(f.top().join(".git/config")).expect("read");
    assert_eq!(config, "[core]\n");
    assert!(f.cache.path().join("go.x").exists());
    assert!(!done[0].tail.iter().any(|l| l == "canary"), "{done:?}");
    assert!(done[0].tail.iter().any(|l| l == "true en"), "{done:?}");
    // The user can leave it out for one run.
    let always = Policy {
        without: Without::Always,
        ..policy
    };
    let done = f.run(&[&format!("echo x > {}", outside.display())], &always);
    assert!(outside.exists() && !done[0].sandboxed, "{done:?}");
}

/// Started by root, bubblewrap would leave root's rights to the command: it
/// could take the sandbox apart where the kernel has no Landlock, as here,
/// without the helper.
#[cfg(target_os = "linux")]
#[test]
fn a_check_cannot_take_the_sandbox_apart() {
    let f = Fixture::new();
    let Some(policy) = sandboxed(&f) else {
        return;
    };
    let hooks = f.top().join(".git/hooks");
    std::fs::create_dir_all(&hooks).expect("mkdir");
    let state = f.dir.path().join("state");
    std::fs::write(state.join("log"), "canary").expect("write");
    let script = format!(
        "umount {state}; cat {state}/log; mount -o remount,rw,bind {git}; echo x > {git}/hooks/pre-commit; grep CapEff /proc/self/status; true",
        state = state.display(),
        git = f.top().join(".git").display(),
    );
    let done = f.run(&[&script], &policy);
    assert_eq!(done[0].outcome, Outcome::Passed, "{done:?}");
    assert!(done[0].sandboxed && !hooks.join("pre-commit").exists());
    let said = done[0].tail.join("\n");
    assert!(
        said.contains("CapEff:\t0000000000000000") && !said.contains("canary"),
        "{said}"
    );
}

/// Everything a check starts ends with it, also what makes itself a daemon.
#[cfg(target_os = "linux")]
#[test]
fn nothing_outlives_a_check() {
    let f = Fixture::new();
    let Some(mut policy) = sandboxed(&f) else {
        return;
    };
    policy.limit = Duration::from_secs(1);
    let beat = f.top().join("beat");
    let daemon = "setsid sh -c 'while :; do echo x >> beat; sleep 0.1; done' & sleep 60";
    let start = Instant::now();
    let done = f.run(&[daemon], &policy);
    assert_eq!(done[0].outcome, Outcome::TimedOut);
    assert!(start.elapsed() < Duration::from_secs(30));
    let size = || std::fs::metadata(&beat).map_or(0, |m| m.len());
    std::thread::sleep(Duration::from_millis(300));
    let then = size();
    std::thread::sleep(Duration::from_millis(500));
    assert!(then > 0 && size() == then, "it goes on");
}

/// Two checkouts with one target folder: cargo runs the first one's test
/// program for the second, and a broken test passes.
#[test]
fn cargo_never_builds_in_a_folder_checkouts_share() {
    let f = Fixture::new();
    f.yes();
    let mut policy = f.bare();
    policy
        .env
        .push(("CARGO_TARGET_DIR".into(), "/shared".into()));
    let print = if cfg!(windows) {
        "echo %CARGO_TARGET_DIR%& echo %CARGO_BUILD_BUILD_DIR%"
    } else {
        "echo $CARGO_TARGET_DIR; echo $CARGO_BUILD_BUILD_DIR"
    };
    let targets = |policy: &Policy| {
        let done = f.run(&[print], policy);
        assert_eq!(done[0].outcome, Outcome::Passed, "{done:?}");
        assert_eq!(done[0].tail[0], done[0].tail[1]);
        PathBuf::from(&done[0].tail[0])
    };
    let top = termos_ai::policy::canonical(&f.top());
    assert_eq!(targets(&policy), top.join("target"));
    // The workspace's, as cargo has it, when git ignores it.
    termos_devkit::worktrees::git(&f.top(), &["init", "-q"]).expect("git");
    let unknown = targets(&policy);
    assert!(unknown.starts_with(f.cache.path()), "{unknown:?}");
    std::fs::write(f.top().join(".gitignore"), "target/\n").expect("write");
    assert_eq!(targets(&policy), top.join("target"));
    let crates = f.top().join("rust/crates/x");
    std::fs::create_dir_all(&crates).expect("mkdir");
    std::fs::write(f.top().join("rust/Cargo.toml"), "[workspace]\n").expect("write");
    std::fs::write(crates.join("Cargo.toml"), "[package]\n").expect("write");
    let inner = Step {
        dir: "rust/crates/x".into(),
        ..step(print)
    };
    let done = f.run_step(inner, &policy);
    assert_eq!(
        Path::new(&done.tail[0]),
        top.join("rust").join("target"),
        "{done:?}"
    );
}

#[cfg(unix)]
#[test]
fn what_failed_is_named_and_seen_as_it_comes() {
    let f = Fixture::new();
    f.yes();
    let seen: Arc<std::sync::Mutex<Vec<String>>> = Arc::default();
    let to = Arc::clone(&seen);
    let live: Live = Arc::new(move |said| {
        let line = match said {
            Said::Begins(s) => format!("> {}", s.name),
            Said::Output(_, line) => String::from_utf8_lossy(line).trim_end().to_owned(),
            Said::Ended(d) => format!("= {}", d.outcome.word()),
        };
        to.lock().expect("lock").push(line);
    });
    let script = "echo 'FAIL: test_a (m.T.test_a)'\necho 'FAILED (failures=1)' >&2\npwd\nexit 1\n";
    std::fs::write(f.top().join("t.sh"), script).expect("write");
    let fails = "sh t.sh";
    let (_tx, stop) = watch::channel(false);
    let done = f.run_with(&[fails, "true"], &f.bare(), stop, Some(live));
    assert_eq!(done[0].failing, ["test_a (m.T.test_a)"]);
    assert_eq!((done[0].named, done[0].exit), (true, Some(1)));
    assert!(done[0].log.is_some() && !done[0].print.is_empty());
    assert_eq!(done[1].outcome, Outcome::Passed);
    let seen = seen.lock().expect("lock").clone();
    assert_eq!((seen[0].as_str(), seen.len()), ("> test", 7), "{seen:?}");
    assert_eq!(seen[4..], ["= failed", "> test", "= passed"]);
    // In another checkout it is the same failure.
    let g = Fixture::new();
    g.yes();
    std::fs::write(g.top().join("t.sh"), script).expect("write");
    let there = g.run(&[fails], &g.bare());
    assert_eq!(there[0].print, done[0].print);
    assert_ne!(there[0].tail, done[0].tail, "the folder is in it");
}

#[cfg(unix)]
#[test]
fn stopping_ends_the_one_that_runs_and_leaves_the_rest_out() {
    let f = Fixture::new();
    f.yes();
    let (tx, stop) = watch::channel(false);
    let live: Live = Arc::new(move |said| {
        if matches!(said, Said::Output(..)) {
            let _ = tx.send(true);
        }
    });
    let start = Instant::now();
    let done = f.run_with(
        &["echo on; sleep 60", "echo x > ran"],
        &f.bare(),
        stop,
        Some(live),
    );
    assert!(start.elapsed() < Duration::from_secs(20));
    let all: Vec<&Outcome> = done.iter().map(|d| &d.outcome).collect();
    assert_eq!(all, [&Outcome::Stopped, &Outcome::Stopped]);
    assert!(!f.top().join("ran").exists());
}

/// An agent can put a link where the project's folder was.
#[cfg(unix)]
#[test]
fn a_check_does_not_run_outside_the_checkout() {
    let f = Fixture::new();
    f.yes();
    std::os::unix::fs::symlink(f.dir.path(), f.top().join("app")).expect("link");
    let there = Step {
        dir: "app".into(),
        ..step("echo x > ran")
    };
    let done = f.run_step(there, &f.bare());
    assert!(why(&done).contains("not in the checkout"));
    assert!(!f.dir.path().join("ran").exists());
}

#[test]
fn a_cache_does_not_stay() {
    let f = Fixture::new();
    let state = f.dir.path().join("state");
    let all = state.join("check-cache");
    let left = all.join("c-left");
    std::fs::create_dir(&left).expect("mkdir");
    std::fs::write(left.join("x"), "").expect("write");
    let old = std::time::SystemTime::now() - LEFT - Duration::from_secs(60);
    let set = std::fs::File::open(&left).and_then(|d| d.set_modified(old));
    let cache = Cache::new(&state).expect("a cache");
    // (Windows opens no folder like that.)
    assert!(
        set.is_err() || !left.exists(),
        "left by one that was stopped"
    );
    assert!(f.cache.path().exists(), "another run's");
    let at = cache.path().to_owned();
    std::fs::create_dir_all(at.join("go/a")).expect("mkdir");
    // What nobody may write in is no reason to keep all of it. (Root may.)
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let to = f.top().join("mine");
        std::fs::write(&to, "").expect("write");
        std::os::unix::fs::symlink(f.top(), at.join("go/a/link")).expect("link");
        for d in [f.top(), at.join("go/a"), at.join("go")] {
            let mode = std::fs::Permissions::from_mode(0o555);
            std::fs::set_permissions(d, mode).expect("mode");
        }
        drop(cache);
        assert!(!at.exists() && to.exists(), "it does not follow links");
        let mode = f.top().metadata().expect("there").permissions().mode();
        assert_eq!(mode & 0o777, 0o555, "nor change what they lead to");
        let back = std::fs::Permissions::from_mode(0o755);
        std::fs::set_permissions(f.top(), back).expect("mode");
    }
    #[cfg(not(unix))]
    drop(cache);
    assert!(!at.exists());
}

/// A plan can take longer than a folder left behind is kept.
#[cfg(unix)]
#[test]
fn a_cache_in_use_is_not_taken_for_one_left_behind() {
    let f = Fixture::new();
    f.yes();
    let old = std::time::SystemTime::now() - LEFT - Duration::from_secs(60);
    let set = std::fs::File::open(f.cache.path()).and_then(|d| d.set_modified(old));
    set.expect("set");
    assert_eq!(f.run(&["true"], &f.bare())[0].outcome, Outcome::Passed);
    drop(Cache::new(&f.dir.path().join("state")).expect("a cache"));
    assert!(f.cache.path().exists());
}

/// `~/.local/state` can be a link to another disk; bubblewrap makes no
/// folder below one.
#[cfg(target_os = "linux")]
#[test]
fn a_state_folder_behind_a_link_works() {
    let mut f = Fixture::new();
    let link = f.dir.path().join("link");
    std::os::unix::fs::symlink(f.dir.path().join("state"), &link).expect("link");
    f.cache = Cache::new(&link).expect("a cache");
    let Some(mut policy) = sandboxed(&f) else {
        return;
    };
    policy.state_dir = link;
    let done = f.run(&["echo x > \"$GOCACHE.x\""], &policy);
    assert_eq!(done[0].outcome, Outcome::Passed, "{done:?}");
    assert!(f.cache.path().join("go.x").exists());
}
