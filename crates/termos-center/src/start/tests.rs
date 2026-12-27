// SPDX-License-Identifier: GPL-3.0-or-later
//! The start page with a stand-in for the computer and the network.

use std::sync::Condvar;
use std::time::Duration;

use super::*;
use crate::start_data::{Downloaded, Fitness};
use termos_core::app::render_app;
use termos_models::catalog::Kind;
use termos_models::fit::Placement;
use termos_models::hub::RepoFile;
use termos_render::grid::{Grid, Rect};

const CANARY: &str = "sk-canary-0123456789";
const WIDTHS: [u16; 3] = [34, 70, 106];

/// Holds a thread until the test lets it go.
#[derive(Default)]
struct Gate(Mutex<bool>, Condvar);

impl Gate {
    fn close(&self) {
        *self.0.lock().expect("gate") = true;
    }

    fn open(&self) {
        *self.0.lock().expect("gate") = false;
        self.1.notify_all();
    }

    fn pass(&self) {
        let shut = self.0.lock().expect("gate");
        let _ = self
            .1
            .wait_timeout_while(shut, Duration::from_secs(20), |s| *s);
    }
}

struct Fake {
    clis: Mutex<Vec<Cli>>,
    providers: Vec<Configured>,
    needs: Needs,
    models: Vec<Downloaded>,
    codex: bool,
    offers: Vec<Offer>,
    room: Room,
    /// All that was asked, in words; keys as they came.
    asked: Mutex<Vec<String>>,
    gate: Gate,
}

impl Fake {
    fn note(&self, what: String) {
        self.asked.lock().expect("asked").push(what);
        self.gate.pass();
    }

    fn asked(&self) -> Vec<String> {
        self.asked.lock().expect("asked").clone()
    }
}

fn cli(name: &'static str, title: &'static str, state: CliState) -> Cli {
    Cli {
        name,
        title,
        account: "default".into(),
        state,
    }
}

fn configured(name: &str, address: &str, state: Standing) -> Configured {
    Configured {
        name: name.into(),
        address: address.into(),
        state,
    }
}

const ANTHROPIC: &str = "https://api.anthropic.com";

fn fitness(placement: Placement, context: u64, tools: bool) -> Fitness {
    Fitness {
        placement,
        context,
        tools,
    }
}

fn plan(repo: &str, size: u64) -> Arc<Plan> {
    let file = format!("{}-Q4_K_M.gguf", repo.rsplit('/').next().unwrap_or(repo));
    Arc::new(Plan {
        repo: repo.into(),
        revision: "main".into(),
        commit: "0".repeat(40),
        files: vec![RepoFile {
            path: file.clone(),
            size,
            sha256: None,
            git_oid: "1".repeat(40),
        }],
        kind: Kind::Gguf { file },
        choices: Vec::new(),
        estimate: None,
        placement: None,
        tools: true,
        chat: true,
    })
}

fn offer(repo: &str, size: u64, fitness: Fitness) -> Offer {
    Offer {
        plan: plan(repo, size),
        size,
        licence: Some("apache-2.0".into()),
        gated: false,
        fitness,
    }
}

fn fake() -> Fake {
    let small = fitness(Placement::Gpu, 65_536, true);
    let slow = fitness(Placement::Cpu, 32_768, true);
    Fake {
        clis: Mutex::new(vec![
            cli(
                "claude",
                "Claude Code",
                CliState::SignedIn("Claude Max · you@example.com".into()),
            ),
            cli("codex", "Codex CLI", CliState::SignedOut),
            cli("gemini", "Gemini CLI", CliState::Missing),
            cli("antigravity", "Antigravity CLI", CliState::SignedOut),
        ]),
        providers: Vec::new(),
        needs: Needs::Nothing,
        models: vec![
            Downloaded {
                id: "fixture-lab/tiny-coder-GGUF".into(),
                size: 5_400_000_000,
                fitness: small,
            },
            Downloaded {
                id: "fixture-lab/old-talker-GGUF".into(),
                size: 2_100_000_000,
                fitness: fitness(Placement::Cpu, 8_192, false),
            },
        ],
        codex: false,
        offers: vec![
            offer("fixture-lab/tiny-coder-GGUF", 5_400_000_000, small),
            offer("fixture-lab/slow-coder-GGUF", 9_200_000_000, slow),
            offer(
                "fixture-lab/giant-GGUF",
                190_000_000_000,
                fitness(Placement::TooBig, 4_096, true),
            ),
        ],
        room: Room {
            need: 5_400_000_000,
            free: Some(200_000_000_000),
        },
        asked: Mutex::new(Vec::new()),
        gate: Gate::default(),
    }
}

impl Setup for Fake {
    fn clis(&self) -> Vec<Cli> {
        self.note("clis".into());
        self.clis.lock().expect("clis").clone()
    }

    fn providers(&self) -> Vec<Configured> {
        self.providers.clone()
    }

    fn check(&self, target: &Target, key: Option<&SecretString>) -> Result<Checked, String> {
        let key = key.map_or("none", |k| k.expose_secret());
        self.note(format!("check {} {key}", target.title()));
        if key == "wrong" {
            return Err("It does not know this key. Nothing was stored.".into());
        }
        Ok(Checked {
            target: target.clone(),
            base_url: None,
            only_model: key.ends_with("only").then(|| "fixture-model".to_owned()),
        })
    }

    fn store_needs(&self) -> Needs {
        self.needs
    }

    fn open_store(&self, needs: Needs, passphrase: SecretString) -> Result<(), String> {
        self.note(format!("open {needs:?} {}", passphrase.expose_secret()));
        match passphrase.expose_secret() {
            "not this one" => Err("That is not the passphrase.".into()),
            "made meanwhile" => Err("Another window has made the file.".into()),
            _ => Ok(()),
        }
    }

    fn save(&self, checked: &Checked, key: Option<SecretString>) -> Result<Saved, String> {
        let key = key.map_or("none".into(), |k| k.expose_secret().to_owned());
        self.note(format!("save {key}"));
        if key == "unwritten" {
            return Err("But config.toml could not be changed.".into());
        }
        Ok(Saved {
            provider: "lab".into(),
            model: checked.only_model.clone(),
            said: "It is stored in the OS keyring, as lab. New conversations use lab.".into(),
        })
    }

    fn machine(&self) -> Machine {
        self.note("machine".into());
        Machine {
            has: "This computer has 32 GB of memory, 20 GB of it free, and the graphics card Fixture \
                  9000 (12 GB)."
                .into(),
            good_for: crate::start_data::good_for(14_000_000_000, Some(8_000_000_000)),
            models: self.models.clone(),
            codex: self.codex,
        }
    }

    fn local_provider(&self) -> Result<String, String> {
        Ok("local".into())
    }

    fn search(
        &self,
        query: &str,
        looked_at: &(dyn Fn(usize, usize) -> bool + Sync),
    ) -> Result<Vec<Offer>, String> {
        self.note(format!("search {query:?}"));
        if !looked_at(1, 3) {
            self.note("nobody waits".into());
            return Ok(Vec::new());
        }
        match query {
            "offline" => Err("The Hugging Face Hub cannot be asked: no network".into()),
            "nothing" => Ok(Vec::new()),
            _ => Ok(self.offers.clone()),
        }
    }

    fn room(&self, plan: &Plan) -> Room {
        self.note(format!("room {}", plan.repo));
        self.room
    }

    fn download(&self, plan: &Arc<Plan>) -> Result<(), String> {
        self.note(format!("download {}", plan.repo));
        Ok(())
    }

    fn id_of(&self, plan: &Plan) -> Option<String> {
        Some(plan.repo.clone())
    }
}

struct T {
    page: StartPage,
    fake: Arc<Fake>,
    downloads: Downloads,
    size: (u16, u16),
}

fn open(fake: Fake) -> T {
    let (fake, downloads) = (Arc::new(fake), Downloads::default());
    let setup: Arc<dyn Setup> = fake.clone();
    let mut page = StartPage::open(setup, downloads.clone(), Some("/work/project".into()));
    page.set_waker(AppWaker::new(|| {}));
    T {
        page,
        fake,
        downloads,
        size: (70, 40),
    }
}

impl T {
    fn text(&mut self) -> String {
        let (w, h) = self.size;
        let mut grid = Grid::new(w, h);
        render_app(
            &mut self.page,
            &Theme::default(),
            &mut grid,
            Rect::new(0, 0, w, h),
        );
        grid.to_text()
            .lines()
            .map(|l| l.trim_end().to_owned() + "\n")
            .collect()
    }

    /// Until the page shows `what`.
    #[track_caller]
    fn sees(&mut self, what: &str) -> String {
        let until = Instant::now() + Duration::from_secs(10);
        loop {
            let text = self.text();
            if text.contains(what) {
                return text;
            }
            assert!(Instant::now() < until, "no {what:?} on\n{text}");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn key(&mut self, code: KeyCode) -> AppEffect {
        self.page.handle_key(KeyEvent::plain(code))
    }

    fn keys(&mut self, text: &str) -> AppEffect {
        let mut last = AppEffect::None;
        for c in text.chars() {
            last = self.key(match c {
                '\n' => KeyCode::Enter,
                '\u{1b}' => KeyCode::Esc,
                '↓' => KeyCode::Down,
                '↑' => KeyCode::Up,
                c => KeyCode::Char(c),
            });
        }
        last
    }

    /// A click on the text `what`.
    #[track_caller]
    fn click(&mut self, what: &str) -> AppEffect {
        let text = self.text();
        let (y, line) = text
            .lines()
            .enumerate()
            .find(|(_, l)| l.contains(what))
            .unwrap_or_else(|| panic!("no {what:?} on\n{text}"));
        let x = width(&line[..line.find(what).expect("there")]);
        self.page.handle_mouse(MouseEvent {
            kind: MouseKind::Down(MouseButton::Left),
            x: x + 1,
            y: u16::try_from(y).expect("a line"),
            mods: Mods::empty(),
        })
    }

    /// What the page does to the desktop once its answers have come.
    #[track_caller]
    fn does(&mut self) -> AppEffect {
        let until = Instant::now() + Duration::from_secs(10);
        loop {
            self.page.catch_up();
            // As the desktop does it.
            let now = Instant::now();
            if self.page.deadline().is_some_and(|d| d <= now) {
                return self.page.on_timer(now);
            }
            assert!(Instant::now() < until, "nothing on\n{}", self.text());
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// The page at each width, all of it: nothing cut, nothing hidden.
    fn everywhere(&mut self) -> String {
        let mut out = String::new();
        for w in WIDTHS {
            self.size = (w, 60);
            let text = self.text();
            let rest = text.trim_end();
            assert!(!text.contains(CANARY), "{text}");
            assert!(!text.contains("more ·"), "60 lines are enough:\n{text}");
            // The empty lines above the keys say nothing.
            let (page, keys) = rest.rsplit_once('\n').expect("lines");
            out.push_str(&format!(
                "── {w} columns ──\n{}\n\n{keys}\n",
                page.trim_end()
            ));
        }
        self.size = (70, 40);
        out
    }
}

fn instead(command: &str, first: Option<&str>) -> AppEffect {
    AppEffect::Instead {
        command: command.into(),
        dir: Some("/work/project".into()),
        first: first.map(str::to_owned),
    }
}

fn command(c: &str) -> AppEffect {
    AppEffect::Command(c.into())
}

#[test]
fn the_ways_are_shown_at_every_width() {
    let mut t = open(Fake {
        providers: vec![configured("anthropic", ANTHROPIC, Standing::Ready)],
        ..fake()
    });
    t.sees("Set up already");
    t.page.first_message("Why does this fail?");
    insta::assert_snapshot!("home", t.everywhere());
    t.keys("1");
    t.sees("Codex CLI · installed, not signed in");
    insta::assert_snapshot!("clis", t.everywhere());
    t.keys("\u{1b}2");
    insta::assert_snapshot!("services", t.everywhere());
    t.keys("\n");
    t.page.handle_paste(CANARY);
    insta::assert_snapshot!("key", t.everywhere());
    t.keys("\u{1b}5");
    t.keys("ai.example.com:8080");
    insta::assert_snapshot!("address", t.everywhere());
    t.keys("\u{1b}\u{1b}3");
    t.sees("Here already");
    insta::assert_snapshot!("local", t.everywhere());
    t.keys("↓↓\n");
    t.sees("slow-coder");
    insta::assert_snapshot!("find", t.everywhere());
    t.keys("↓\n");
    insta::assert_snapshot!("model", t.everywhere());
}

#[test]
fn a_download_is_shown_at_every_width() {
    let mut t = open(fake());
    let mut now = Download {
        plan: plan("fixture-lab/tiny-coder-GGUF", 5_400_000_000),
        done: 2_100_000_000,
        total: 5_400_000_000,
        state: State::Running,
    };
    t.downloads.pretend(now.clone());
    let home = t.sees("The download");
    assert!(home.contains("2.1 GB of 5.4 GB"), "{home}");
    t.keys("4");
    insta::assert_snapshot!("download-running", t.everywhere());
    now.state = State::Failed("the connection broke off".into());
    t.downloads.pretend(now.clone());
    insta::assert_snapshot!("download-broken", t.everywhere());
    now.done = now.total;
    now.state = State::Done;
    t.downloads.pretend(now);
    insta::assert_snapshot!("download-done", t.everywhere());
    t.keys("\n");
    assert_eq!(
        t.does(),
        instead("agent.with local fixture-lab/tiny-coder-GGUF", None)
    );
}

#[test]
fn a_cli_is_installed_signed_in_and_opened() {
    let mut t = open(fake());
    t.page.first_message("Why does this fail?");
    t.keys("1");
    t.sees("Gemini CLI · not installed");
    // Enter does the next step of each.
    assert_eq!(t.keys("↓\n"), command("account.sign-in codex default"));
    t.sees("The sign-in runs in a window of its own");
    assert_eq!(t.keys("↓\n"), command("agent.install gemini"));
    // Back from that window, the page looks again.
    let state = |s| cli("gemini", "Gemini CLI", s);
    t.fake.clis.lock().expect("clis")[2] = state(CliState::SignedOut);
    t.page.focused();
    t.sees("Gemini CLI · installed, not signed in");
    assert_eq!(t.keys("\n"), command("account.key gemini default"));
    assert_eq!(t.keys("s"), command("account.sign-in gemini default"));
    t.fake.clis.lock().expect("clis")[2] = state(CliState::Unsupported);
    t.keys("r");
    t.sees("there is none for this computer");
    assert_eq!(t.keys("\n"), AppEffect::Redraw);
    t.sees("There is no Gemini CLI for this computer.");
    // Signed in: it opens, and gets the message.
    t.keys("↑↑\n");
    let opened = instead("agent.external claude", Some("Why does this fail?"));
    assert_eq!(t.does(), opened);
    // The same with the mouse, at the narrowest.
    t.size = (34, 40);
    assert_eq!(
        t.click("[Sign in"),
        command("account.sign-in claude default")
    );
    t.click("Claude Code · signed in");
    assert_eq!(t.does(), opened);
}

/// Google's program signs in with an account, and only the user types there:
/// the desktop puts their message on the clipboard.
#[test]
fn antigravity_has_no_key_and_opens_with_the_message() {
    let mut t = open(fake());
    t.page.first_message("Why does this fail?");
    t.keys("1");
    t.sees("Antigravity CLI · installed, not signed in");
    t.sees("type there yourself.");
    t.keys("↓↓↓");
    assert_eq!(t.keys("k"), AppEffect::Redraw);
    t.sees("Antigravity CLI is used with a Google account here.");
    // One button less than the others have.
    let screen = t.sees("Antigravity CLI ·");
    let own = screen.split("Antigravity CLI ·").nth(1).expect("listed");
    assert!(
        own.contains("[Sign in") && !own.contains("API key"),
        "{own}"
    );
    assert_eq!(t.keys("\n"), command("account.sign-in antigravity default"));
    t.keys("o");
    assert_eq!(
        t.does(),
        instead("agent.external antigravity", Some("Why does this fail?"))
    );
}

#[test]
fn a_key_is_tried_and_then_stored() {
    let mut t = open(fake());
    t.keys("22");
    let text = t.sees("An API key from OpenAI");
    assert!(text.contains("https://platform.openai.com/api-keys"));
    assert_eq!(
        t.page.handle_key(KeyEvent::ctrl('o')),
        AppEffect::OpenUrl("https://platform.openai.com/api-keys".into())
    );
    // Nothing is asked without a key, or with what is none.
    t.keys("\n");
    t.sees("Paste or type the key first");
    // What a page made of the hyphens is no key either.
    for none in ["two words", "sk\u{2011}12", "sk-\u{200b}12"] {
        t.page.handle_paste(none);
        t.keys("\n");
        t.sees("A key is one word");
    }
    assert_eq!(t.fake.asked(), Vec::<String>::new());
    // A wrong one is said, and not stored.
    t.keys("wrong\n");
    t.sees("! It does not know this key.");
    t.page.handle_key(KeyEvent::ctrl('u'));
    // As it comes from a web page.
    t.page.handle_paste(&format!(" {CANARY}\r\n"));
    assert!(!format!("{:?}", t.page).contains(CANARY));
    t.keys("\n");
    t.sees("It is stored in the OS keyring, as lab.");
    assert_eq!(t.does(), command("config.reload"));
    insta::assert_snapshot!("stored", t.everywhere());
    assert!(t.page.deadline().is_none(), "it is read first");
    t.keys("\n");
    assert_eq!(t.does(), instead("agent.with lab", None));
    let key = CANARY;
    assert_eq!(
        t.fake.asked(),
        [
            "check OpenAI wrong".to_owned(),
            format!("check OpenAI {key}"),
            format!("save {key}")
        ]
    );
}

#[test]
fn a_server_without_a_key_and_with_one_model_asks_nothing_more() {
    let mut t = open(fake());
    t.keys("25");
    t.keys("\n");
    t.sees("Type the server's address");
    t.keys("box:11434\n");
    t.sees("Its key, if it wants one");
    t.sees("not encrypted");
    t.keys("\n");
    assert_eq!(t.does(), command("config.reload"));
    assert!(matches!(t.does(), AppEffect::Notify(_)));
    assert_eq!(t.does(), instead("agent.with lab", None));
    assert_eq!(t.fake.asked(), ["check box:11434 none", "save none"]);
    let mut t = open(fake());
    t.keys("25localhost:1\nthe-only\n");
    t.sees("The key works");
    t.keys("\n");
    assert_eq!(t.does(), command("config.reload"));
    assert_eq!(t.does(), instead("agent.with lab fixture-model", None));
}

#[test]
fn a_new_file_for_keys_wants_a_passphrase_twice() {
    let mut t = open(Fake {
        needs: Needs::NewPassphrase,
        ..fake()
    });
    t.keys("21");
    t.page.handle_paste(CANARY);
    t.keys("\n");
    t.sees("New passphrase:");
    insta::assert_snapshot!("passphrase", t.everywhere());
    t.keys("short\n");
    t.sees("Use at least 8 characters");
    t.keys("long enough\n");
    t.sees("The same again:");
    t.keys("something else\n");
    t.sees("The two were not the same");
    t.keys("long enough\n");
    t.keys("long enough\n");
    t.sees("The key works\n");
    // Back from there is the first page, not the passphrase.
    t.keys("\u{1b}");
    assert!(t.text().contains("Three ways"));
    let asked = t.fake.asked();
    assert_eq!(asked[1], "open NewPassphrase long enough");
    assert_eq!(asked[2], format!("save {CANARY}"));
}

/// What went wrong after the file for keys was made is tried again without
/// making it again, which nobody could.
#[test]
fn a_passphrase_is_asked_for_only_once() {
    let mut t = open(Fake {
        needs: Needs::NewPassphrase,
        ..fake()
    });
    for (key, passphrase, said) in [
        (
            "unwritten",
            "long enough",
            "! But config.toml could not be changed.",
        ),
        (
            "fine",
            "made meanwhile",
            "! Another window has made the file.",
        ),
    ] {
        t.keys("21");
        t.page.handle_paste(key);
        t.keys("\n");
        t.sees("New passphrase:");
        t.keys(&format!("{passphrase}\n"));
        t.sees("The same again:");
        t.keys(&format!("{passphrase}\n"));
        let text = t.sees(said);
        assert!(text.contains("An API key from Anthropic"), "{text}");
        t.keys("\u{1b}\u{1b}");
    }
}

#[test]
fn a_locked_file_is_opened_first() {
    let mut t = open(Fake {
        needs: Needs::Passphrase,
        ..fake()
    });
    t.keys("21");
    t.page.handle_paste(CANARY);
    t.keys("\n");
    t.sees("The passphrase of your keys");
    t.keys("not this one\n");
    let text = t.sees("! That is not the passphrase.");
    assert!(!text.contains("not this one"), "{text}");
    // Who has forgotten it can still go back.
    t.keys("\u{1b}");
    assert!(t.text().contains("An API key from Anthropic"));
    t.keys("\n");
    t.sees("The passphrase of your keys");
    t.keys("this one\n");
    t.sees("The key works\n");
}

/// `Esc` goes one step back, and takes nothing along.
#[test]
fn a_step_back_stops_what_is_waited_for() {
    let mut t = open(fake());
    t.keys("21");
    t.page.handle_paste(CANARY);
    t.fake.gate.close();
    t.keys("\n");
    t.sees("Asking Anthropic…");
    assert!(t.page.busy());
    while t.fake.asked().is_empty() {
        std::thread::sleep(Duration::from_millis(5));
    }
    // Nothing else can be begun meanwhile.
    t.keys("more\n");
    assert_eq!(t.fake.asked().len(), 1);
    assert_eq!(t.keys("\u{1b}"), AppEffect::Redraw);
    t.fake.gate.open();
    std::thread::sleep(Duration::from_millis(100));
    let text = t.text();
    assert!(text.contains("An API key from Anthropic") && text.contains('•'));
    assert!(!t.page.busy() && t.page.deadline().is_none());
    assert_eq!(t.fake.asked().len(), 1, "nothing was stored");
    // Then page by page, and out. The key is gone with its page.
    t.keys("\u{1b}");
    assert!(t.text().contains("Whose key is it?"));
    assert!(t.page.key.expose_secret().is_empty());
    t.keys("1");
    assert!(!t.text().contains('•'));
    t.keys("\u{1b}\u{1b}");
    assert!(t.text().contains("Three ways"));
    assert_eq!(t.keys("\u{1b}"), AppEffect::Close);
}

#[test]
fn a_model_is_found_and_downloaded() {
    let mut t = open(fake());
    t.keys("3");
    t.sees("Find a model");
    t.click("Find a model");
    t.sees("slow-coder");
    assert!(t.fake.asked().contains(&"search \"\"".to_owned()));
    t.keys("nothing\n");
    t.sees("Nothing found for “nothing”.");
    t.page.handle_key(KeyEvent::ctrl('u'));
    t.keys("offline\n");
    t.sees("! The Hugging Face Hub cannot be asked");
    t.page.handle_key(KeyEvent::ctrl('u'));
    t.keys("coder\n");
    t.sees("For “coder”");
    // What does not fit is not offered for download.
    t.click("giant-GGUF");
    let text = t.text();
    assert!(text.contains("too large for this computer"), "{text}");
    assert!(!text.contains("[Download"), "{text}");
    t.keys("\n");
    t.keys("\u{1b}");
    t.click("tiny-coder");
    assert!(t.text().contains("Licence: apache-2.0"));
    t.keys("\n");
    t.sees("Nothing is being downloaded");
    let asked = t.fake.asked();
    let last = &asked[asked.len() - 2..];
    assert_eq!(
        last,
        [
            "room fixture-lab/tiny-coder-GGUF",
            "download fixture-lab/tiny-coder-GGUF"
        ]
    );
    // Back from there to this computer's models, not to the search.
    t.keys("\u{1b}");
    t.sees("Here already");
}

#[test]
fn a_download_that_takes_much_of_the_disk_is_a_question() {
    let gb = 1_000_000_000;
    let with = |need, free| {
        let room = Room {
            need,
            free: Some(free),
        };
        let mut t = open(Fake { room, ..fake() });
        t.keys("3");
        t.sees("Find a model");
        t.keys("↓↓\n");
        t.sees("slow-coder");
        t.keys("\n\n");
        t
    };
    let downloads = |t: &T| t.fake.asked().iter().any(|a| a.starts_with("download"));
    let mut t = with(6 * gb, 10 * gb);
    t.sees("It takes 6.0 GB of the 10.0 GB that are free");
    insta::assert_snapshot!("much", t.everywhere());
    // Enter is no yes: it was pressed for the download.
    t.keys("\n");
    t.keys("n");
    assert!(!t.text().contains("It takes"));
    assert!(!downloads(&t));
    // Who goes back while the disk is looked at has changed their mind.
    t.fake.gate.close();
    t.keys("\n");
    t.sees("Looking at the disk…");
    t.keys("\u{1b}");
    t.fake.gate.open();
    std::thread::sleep(Duration::from_millis(100));
    assert!(!t.text().contains("It takes"));
    t.keys("\n");
    t.sees("It takes 6.0 GB");
    t.keys("y");
    t.sees("Nothing is being downloaded");
    assert!(downloads(&t));
    let mut t = with(11 * gb, 10 * gb);
    t.sees("! There is not enough room on the disk");
    assert!(!downloads(&t));
}

/// What was typed for an agent is not lost with the window.
#[test]
fn the_first_message_is_kept() {
    let mut t = open(fake());
    assert_eq!(t.page.unsent(), None);
    t.page.first_message("Why does this fail?");
    assert_eq!(t.page.unsent().as_deref(), Some("Why does this fail?"));
    t.sees("Your message is kept");
    t.keys("3");
    t.sees("Here already");
    t.click("old-talker");
    assert_eq!(
        t.does(),
        instead(
            "agent.with local fixture-lab/old-talker-GGUF",
            Some("Why does this fail?")
        )
    );
}

/// Where Codex is installed, a model here can answer it too (D-160).
#[test]
fn codex_can_use_a_model_of_this_computer() {
    let short = Downloaded {
        id: "fixture-lab/short-GGUF".into(),
        size: 1_000_000_000,
        fitness: fitness(Placement::Gpu, 8_192, true),
    };
    let mut models = fake().models;
    models.push(short);
    let with = |codex| {
        let mut t = open(Fake {
            codex,
            models: models.clone(),
            ..fake()
        });
        t.keys("3");
        t.sees("Here already");
        t
    };
    let mut t = with(true);
    insta::assert_snapshot!("local-codex", t.everywhere());
    let on = |model: &str| {
        instead(
            &format!("agent.external codex@local:fixture-lab/{model}"),
            None,
        )
    };
    t.keys("c");
    assert_eq!(t.does(), on("tiny-coder-GGUF"));
    t.click("[Codex  c]");
    assert_eq!(t.does(), on("tiny-coder-GGUF"));
    // Enter is still for TermOS's agent.
    t.keys("\n");
    let own = instead("agent.with local fixture-lab/tiny-coder-GGUF", None);
    assert_eq!(t.does(), own);
    // What Codex would refuse is said here, where there are others.
    t.keys("↓c");
    t.sees("! That model was not made to use tools, and Codex works with nothing");
    t.keys("↓c");
    t.sees("! That model would get 8K of context here. Codex needs 16K, better");
    assert_eq!(t.page.deadline(), None);
    // Nothing to choose from without it.
    let mut t = with(false);
    assert!(!t.text().contains("Codex"), "{}", t.text());
    assert_eq!(t.keys("c"), AppEffect::None);
    assert_eq!(t.page.deadline(), None);
}

/// "Codex on a local model" in the menu: what is chosen here is for that.
#[test]
fn who_asked_for_codex_chooses_a_model_for_it() {
    let for_codex = |fake: Fake| {
        let mut t = open(fake);
        t.page = std::mem::replace(&mut t.page, open(self::fake()).page).for_codex();
        t
    };
    let mut t = for_codex(fake());
    t.sees("Which model is Codex to use?");
    insta::assert_snapshot!("for-codex", t.everywhere());
    t.page.first_message("Why does this fail?");
    let first = Some("Why does this fail?");
    let codex = "agent.external codex@local:fixture-lab/tiny-coder-GGUF";
    t.keys("\n");
    assert_eq!(t.does(), instead(codex, first));
    t.keys("t");
    let own = "agent.with local fixture-lab/tiny-coder-GGUF";
    assert_eq!(t.does(), instead(own, first));

    let mut t = for_codex(Fake {
        models: Vec::new(),
        ..fake()
    });
    t.sees("Codex needs a model. There is none on this computer yet.");
    // Also the one that was downloaded for it.
    t.downloads.pretend(Download {
        plan: plan("fixture-lab/tiny-coder-GGUF", 5_400_000_000),
        done: 5_400_000_000,
        total: 5_400_000_000,
        state: State::Running,
    });
    t.sees("The download");
    t.keys("↓\n");
    let mut now = t.downloads.now().expect("a download");
    now.state = State::Done;
    t.downloads.pretend(now);
    t.sees("The model is here");
    t.keys("\n");
    assert_eq!(t.does(), instead(codex, None));
}

/// What is set up is opened as it is, or replaced.
#[test]
fn who_has_a_provider_can_go_on_with_it() {
    let ready = |names: &[&str]| {
        let at = |n: &&str| {
            if *n == "anthropic" {
                ANTHROPIC
            } else {
                "http://lab/v1"
            }
        };
        let mut t = open(Fake {
            providers: names
                .iter()
                .map(|n| configured(n, at(n), Standing::Ready))
                .collect(),
            ..fake()
        });
        t.sees("Set up already");
        t
    };
    let mut t = ready(&["anthropic"]);
    t.keys("4");
    assert_eq!(t.does(), instead("agent.with anthropic", None));
    t.keys("2");
    assert!(t.text().contains("Set up already, as anthropic."));
    // Of several, each: the profile can name one that does not work, and
    // `agent.open` would lead back here.
    let mut t = ready(&["anthropic", "lab"]);
    t.click("with lab");
    assert_eq!(t.does(), instead("agent.with lab", None));
}

#[test]
fn a_model_that_is_here_and_does_not_fit_is_not_opened() {
    let mut f = fake();
    f.models[1].fitness = fitness(Placement::TooBig, 4_096, true);
    let mut t = open(f);
    t.keys("3");
    t.sees("Here already");
    t.click("old-talker");
    t.sees("! That model is too large for this computer.");
    assert!(t.page.deadline().is_none() && !t.page.busy());
}

/// Another word is searched for at once, not after the first answer.
#[test]
fn a_search_can_be_changed_while_it_runs() {
    let mut t = open(fake());
    t.keys("3");
    t.sees("Find a model");
    t.fake.gate.close();
    t.click("Find a model");
    t.sees("Asking the Hugging Face Hub…");
    t.keys("\n");
    t.keys("nothing\n");
    t.fake.gate.open();
    t.sees("Nothing found for “nothing”.");
    let searches = |a: &String| a.starts_with("search");
    let asked = t.fake.asked();
    assert_eq!(asked.iter().filter(|a| searches(a)).count(), 2, "{asked:?}");
    std::thread::sleep(Duration::from_millis(50));
    assert!(
        t.text().contains("Nothing found"),
        "the first answer is late"
    );
}

/// On a window of a few lines, the choice is always on the screen.
#[test]
fn a_small_window_shows_what_is_chosen() {
    let mut t = open(Fake {
        providers: vec![configured("lab", "http://lab/v1", Standing::Ready)],
        ..fake()
    });
    t.sees("Set up already");
    t.size = (34, 9);
    for mark in ["▸ 1", "▸ 2", "▸ 3", "▸ 4"] {
        let text = t.text();
        assert!(text.contains(mark), "{text}");
        t.keys("↓");
    }
    t.keys("↑↑↑");
    let text = t.text();
    assert!(text.contains("▸ 1") && text.contains("↓ more"), "{text}");
    // The wheel shows the rest, and leaves the choice.
    t.page.handle_key(KeyEvent::plain(KeyCode::PageDown));
    assert!(!t.text().contains("▸ 1"));
    t.size = (16, 4);
    t.text();
    t.size = (5, 2);
    t.text();
    t.keys("4");
    assert_eq!(t.does(), instead("agent.with lab", None));
}

/// Names, licences and files are strangers' words. They neither push the
/// size and the buttons off the page nor hide what they are.
#[test]
fn what_strangers_wrote_is_cut() {
    let mut f = fake();
    f.offers[0].licence = Some(format!("\u{202e}tim \x1b[31m{}", "long-".repeat(2_000)));
    let mut t = open(f);
    t.size = (34, 24);
    t.keys("3");
    t.sees("Find a model");
    t.click("Find a model");
    t.sees("slow-coder");
    t.click("tiny-coder");
    let text = t.text();
    assert!(
        text.contains("Download: 5.4 GB") && text.contains("[Download"),
        "{text}"
    );
    assert!(text.contains("u{202e}"), "{text}");
}

/// Who has stopped a search has not been told that there is nothing.
#[test]
fn a_stopped_search_has_found_nothing_out() {
    let mut t = open(fake());
    t.keys("3");
    t.sees("Find a model");
    t.fake.gate.close();
    t.click("Find a model");
    t.sees("Asking the Hugging Face Hub…");
    t.keys("\u{1b}");
    let text = t.text();
    assert!(
        text.contains("Search:") && !text.contains("The Hub names none"),
        "{text}"
    );
    t.fake.gate.open();
    // Enter asks again.
    t.keys("\n");
    t.sees("slow-coder");
}

/// Behind dots nobody sees that a second key was put behind a first one.
#[test]
fn a_new_key_takes_the_place_of_the_last_one() {
    let mut t = open(fake());
    t.keys("21wrong\n");
    t.sees("! It does not know this key.");
    t.page.handle_paste(CANARY);
    t.keys("\n");
    t.sees("The key works");
    // The same for one that is typed, and a paste that came twice.
    let mut t = open(fake());
    t.keys("21wrong\n");
    t.sees("! It does not know this key.");
    t.keys("typed");
    t.page.handle_paste("pasted");
    t.page.handle_paste("pasted");
    t.keys("\n");
    t.sees("The key works");
    let mut t2 = open(fake());
    t2.keys("21wrong\n");
    t2.sees("! It does not know this key.");
    t2.keys("typed\n");
    t2.sees("The key works");
    assert_eq!(t.fake.asked()[1], "check Anthropic pasted");
    assert_eq!(t2.fake.asked()[1], "check Anthropic typed");
}

#[test]
fn how_long_a_key_is_stays_untold() {
    let shown = |key: &str| {
        let mut t = open(fake());
        t.size = (106, 40);
        t.keys("21");
        t.page.handle_paste(key);
        t.text()
    };
    assert_eq!(shown(CANARY), shown(&CANARY.repeat(3)));
    assert_ne!(shown(CANARY), shown("x"), "a key that is typed is seen");
}

/// Each page can be left with the mouse alone.
#[test]
fn the_mouse_finds_the_way_back() {
    let mut t = open(fake());
    for (way, there) in [
        ("1", "Gemini CLI · not installed"),
        ("2", "Whose key is it?"),
        ("3", "Here already"),
    ] {
        t.keys(way);
        t.sees(there);
        t.click("[Back");
        let text = t.text();
        assert!(text.contains("Three ways"), "{way}: {text}");
    }
    t.keys("3");
    t.sees("Here already");
    t.click("Find a model");
    t.sees("slow-coder");
    t.keys("coder");
    t.click("[Search");
    t.sees("For “coder”");
    t.click("[Back");
    t.sees("Here already");
    t.click("[Back");
    // A click looks again, as `r` does.
    t.keys("1");
    t.sees("Gemini CLI · not installed");
    t.fake.clis.lock().expect("clis")[2].state = CliState::SignedOut;
    t.click("[Look again");
    t.sees("Gemini CLI · installed, not signed in");
}

/// The key that is missing is asked for, at the address in the config, and
/// not mixed up with that of the company.
#[test]
fn a_provider_without_its_key_is_offered() {
    let mut t = open(Fake {
        providers: vec![
            configured("lab", "http://lab.example.com/v1", Standing::NoKey),
            configured("openai", "https://api.openai.com/v1", Standing::NoKey),
            configured("router", "", Standing::NoModel),
            configured("typo", "", Standing::Gone),
        ],
        ..fake()
    });
    t.sees("! Your settings name typo for new conversations");
    let home = t.sees("! The key for lab is missing");
    assert!(!home.contains("Open TermOS's agent"), "{home}");
    t.keys("2");
    insta::assert_snapshot!("services-missing", t.everywhere());
    t.keys("1");
    insta::assert_snapshot!("key-missing", t.everywhere());
    t.keys("\n");
    t.sees("Paste or type the key first");
    t.page.handle_paste(CANARY);
    t.keys("\n");
    t.sees("The key works");
    assert_eq!(t.fake.asked()[0], format!("check lab {CANARY}"));
}
