// SPDX-License-Identifier: GPL-3.0-or-later
//! Which tests failed, read from what the test runner printed.
//!
//! What a project calls its tests (`make test`, `npm run test`) does not say
//! which runner it is, so each one's own lines are looked for. A runner also
//! says how many tests failed. When that is as many as were found here, the
//! list is complete, and a test that is not in it did not fail.
//!
//! Two packages can have a test of the same name. So names have the package,
//! target or file with them where the runner says it. One that is there twice
//! all the same is counted: `name (2)`.

use std::collections::{BTreeMap, HashSet};
use std::sync::LazyLock;

use regex::Regex;

use super::re;

/// The most names kept, and the most characters of one.
const MOST: usize = 300;
const NAME: usize = 300;

/// What one runner's lines say.
#[derive(Debug, Default)]
struct Found {
    names: Vec<String>,
    /// It is known that no other test failed.
    whole: bool,
}

impl Found {
    /// `names`, and whether there are as many as the runner counted.
    fn counted(names: Vec<String>, failed: Option<usize>) -> Self {
        let whole = failed.is_some_and(|n| names.len() >= n);
        Self { names, whole }
    }

    fn is_empty(&self) -> bool {
        self.names.is_empty()
    }
}

/// The names of the failed tests in `text`, the output of `command`, and
/// whether that is all of them. For the order of its lines, `text` should be
/// all of standard output and then all of standard error: read as they come,
/// one gets in between the other.
pub fn failing(command: &str, text: &str) -> (Vec<String>, bool) {
    let lines: Vec<&str> = text.lines().collect();
    let mut found = vec![
        cargo(&lines),
        nextest(&lines),
        go(&lines),
        pytest(&lines),
        unittest(&lines),
        tap(&lines),
        node(&lines),
        jest(&lines),
        vitest(&lines),
        mocha(&lines),
        bun(&lines),
        ctest(&lines),
        gradle(&lines),
        surefire(&lines),
    ];
    found.retain(|f| !f.is_empty());
    // `a && b` ends at the first failure. After `a; b` something else can
    // have failed too, which has no name here.
    let mut whole = !command.replace("&&", "").contains([';', '|', '&', '\n']);
    let mut out = Vec::new();
    let mut seen: BTreeMap<String, usize> = BTreeMap::new();
    for f in found {
        whole &= f.whole;
        for name in f.names {
            let name: String = name.trim().chars().take(NAME).collect();
            if name.is_empty() {
                continue;
            }
            if out.len() == MOST {
                return (out, false);
            }
            let n = seen.entry(name.clone()).or_default();
            *n += 1;
            out.push(if *n == 1 {
                name
            } else {
                format!("{name} ({n})")
            });
        }
    }
    let whole = whole && !out.is_empty();
    (out, whole)
}

/// The sum of the numbers that `pattern` finds: a repository's packages can
/// be tested one after another, each with a count of its own.
fn total(lines: &[&str], pattern: &Regex) -> Option<usize> {
    let all = lines.iter().filter_map(|l| pattern.captures(l));
    all.map(|c| c[1].parse().unwrap_or(usize::MAX))
        .reduce(usize::saturating_add)
}

/// Tests of Rust's own harness. Each binary prints a block; cargo says on
/// standard error which targets failed, in the same order.
fn cargo(lines: &[&str]) -> Found {
    #[derive(Default)]
    struct Block {
        marked: Vec<String>,
        listed: Vec<String>,
        failed: Option<usize>,
        /// It says how it ended.
        ended: bool,
    }
    static STARTS: LazyLock<Regex> = LazyLock::new(|| re(r"^running \d+ tests?$"));
    static RESULT: LazyLock<Regex> =
        LazyLock::new(|| re(r"^test result: (ok|FAILED)\. \d+ passed; (\d+) failed;"));
    static RERUN: LazyLock<Regex> = LazyLock::new(|| re(r"to rerun pass [`']([^`']+)[`']"));
    static TARGETS: LazyLock<Regex> = LazyLock::new(|| re(r"^error: \d+ targets? failed:$"));
    let mut blocks: Vec<Block> = Vec::new();
    let mut listing = false;
    let mut targets: Vec<String> = Vec::new();
    let mut at_end: Option<Vec<String>> = None;
    for l in lines {
        if STARTS.is_match(l) {
            blocks.push(Block::default());
            listing = false;
        } else if TARGETS.is_match(l) {
            at_end = Some(Vec::new());
        } else if let Some(c) = RERUN.captures(l) {
            targets.push(c[1].to_owned());
        } else if let Some(t) = l
            .strip_prefix("    `")
            .and_then(|r| r.strip_suffix('`'))
            .filter(|_| at_end.is_some())
        {
            at_end.get_or_insert_default().push(t.to_owned());
        } else if let Some(b) = blocks.last_mut().filter(|b| !b.ended) {
            if let Some(c) = RESULT.captures(l) {
                b.failed = c[2].parse().ok();
                b.ended = true;
                listing = false;
            } else if *l == "failures:" {
                // Twice: their output, then the names.
                listing = true;
                b.listed.clear();
            } else if l.starts_with("---- ") {
                listing = false;
            } else if let Some(name) = l
                .strip_prefix("test ")
                .and_then(|r| r.strip_suffix(" ... FAILED"))
            {
                b.marked.push(name.to_owned());
            } else if let Some(name) = l.strip_prefix("    ").filter(|_| listing)
                && !name.starts_with([' ', '`'])
                && !name.is_empty()
            {
                b.listed.push(name.to_owned());
            }
        }
    }
    blocks.retain(|b| !b.ended || b.failed.is_some_and(|n| n > 0));
    // Without `--no-fail-fast` cargo leaves the other targets out after the
    // first that fails, and has no such list.
    let all_ran = at_end.is_some();
    let targets = at_end.filter(|t| !t.is_empty()).unwrap_or(targets);
    // A target with a harness of its own has no block, and then nobody can
    // say which block is whose.
    let known = targets.len() == blocks.len();
    let mut out = Found {
        names: Vec::new(),
        whole: known && all_ran,
    };
    for (i, b) in blocks.into_iter().enumerate() {
        let names = if b.listed.is_empty() {
            b.marked
        } else {
            b.listed
        };
        let target = targets.get(i).filter(|_| known);
        // It crashed: the tests it had not come to are not known.
        out.whole &= b.ended && b.failed.is_some_and(|n| names.len() >= n);
        if !b.ended && names.is_empty() {
            out.names
                .extend(target.map(|t| format!("{t}: ended without a result")));
        }
        out.names.extend(names.into_iter().map(|n| match target {
            Some(t) => format!("{t}: {n}"),
            None => n,
        }));
    }
    // A target of its own harness: it is all that is known.
    if !known {
        out.names.extend(targets);
    }
    out
}

/// `        FAIL [   0.011s] (3/10) package::binary module::test`
fn nextest(lines: &[&str]) -> Found {
    static FAIL: LazyLock<Regex> = LazyLock::new(|| {
        re(
            r"^\s*(?:TRY \d+ )?(?:FAIL|ABORT|TIMEOUT|TMT|SIG[A-Z]+) \[[^\]]*\]\s+(?:\(\s*\d+/\d+\)\s+)?(\S.*)$",
        )
    });
    static COUNT: LazyLock<Regex> =
        LazyLock::new(|| re(r"^\s*Summary \[.*\] .* tests? run: .*?(\d+) failed"));
    // It ends at the first failure when nobody tells it to go on: `Summary
    // [   0.011s] 1/3 tests run: `, `2/3 tests were not run due to`.
    static CUT: LazyLock<Regex> = LazyLock::new(|| {
        re(r"^\s*Summary \[.*\] +(\d+)/(\d+) tests? run: |\btests? (?:was|were) not run due to ")
    });
    let count = total(lines, &COUNT);
    if count.is_none() {
        return Found::default();
    }
    let mut cut = lines.iter().filter_map(|l| CUT.captures(l));
    // Each once as it fails and once at the end.
    let mut names: Vec<String> = Vec::new();
    let mut seen = HashSet::new();
    for c in lines.iter().filter_map(|l| FAIL.captures(l)) {
        if seen.insert(c[1].to_owned()) {
            names.push(c[1].to_owned());
        }
    }
    let mut out = Found::counted(names, count);
    out.whole &= !cut.any(|c| c.get(1).is_none() || c[1] != c[2]);
    out
}

/// `--- FAIL: TestX (0.00s)`, and after a package's tests `FAIL package
/// 0.01s`.
fn go(lines: &[&str]) -> Found {
    static TEST: LazyLock<Regex> = LazyLock::new(|| re(r"^\s*--- FAIL: (\S+) \("));
    static PACKAGE: LazyLock<Regex> =
        LazyLock::new(|| re(r"^FAIL\t(\S+)(?:\t[\d.]+s| \[([^\]]+)\])"));
    let mut out = Found {
        names: Vec::new(),
        whole: true,
    };
    let mut open: Vec<String> = Vec::new();
    let mut crashed = false;
    for l in lines {
        if let Some(c) = TEST.captures(l) {
            open.push(c[1].to_owned());
        } else if l.starts_with("panic: ") || l.starts_with("fatal error: ") {
            crashed = true;
        } else if let Some(c) = PACKAGE.captures(l) {
            let package = &c[1];
            if let Some(why) = c.get(2) {
                out.names.push(format!("{package} [{}]", why.as_str()));
            } else if open.is_empty() {
                out.names.push(package.to_owned());
                out.whole = false;
            }
            // The tests after a panic did not run.
            out.whole &= !crashed;
            crashed = false;
            out.names
                .extend(open.drain(..).map(|t| format!("{package} {t}")));
        } else if l.starts_with("ok  \t") {
            open.clear();
            crashed = false;
        }
    }
    if !open.is_empty() {
        out.whole = false;
        out.names.extend(open);
    }
    out
}

/// The short summary at pytest's end: `FAILED file::test - why`.
fn pytest(lines: &[&str]) -> Found {
    static COUNTS: LazyLock<Regex> = LazyLock::new(|| re(r"\b(\d+) (failed|errors?)\b"));
    let mut names = Vec::new();
    let mut failed = None;
    let mut listing = false;
    for l in lines {
        let kinds = ["FAILED ", "ERROR ", "SUBFAILED"];
        if l.contains(" short test summary info ") {
            listing = true;
        } else if !listing {
        } else if let Some(kind) = kinds.iter().find(|k| l.starts_with(**k)) {
            let sub = *kind == "SUBFAILED";
            let rest = if sub { l } else { &l[kind.len()..] };
            names.push(pytest_name(rest).to_owned());
        } else if l.contains(" in ") && COUNTS.is_match(l) {
            let n = COUNTS.captures_iter(l).filter_map(|c| c[1].parse().ok());
            let n = n.fold(0, usize::saturating_add);
            failed = Some(failed.unwrap_or(0usize).saturating_add(n));
            listing = false;
        }
    }
    let mut out = Found::counted(names, failed);
    // `!!!! stopping after 1 failures !!!!`, `!!!! Interrupted: 1 error
    // during collection !!!!`: the rest did not run.
    out.whole &= !listing && !lines.iter().any(|l| l.starts_with("!!!!"));
    out
}

/// `file::test[a - b] - why` without why: the parameters can have the same
/// dash in them.
fn pytest_name(rest: &str) -> &str {
    let after = rest.find("::").unwrap_or(0);
    let dash = |from: usize| rest[from..].find(" - ").map(|i| from + i);
    let Some(first) = dash(after) else {
        return rest;
    };
    if rest[after..first].contains('[')
        && let Some(end) = rest[after..].find("] - ")
    {
        return &rest[..after + end + 1];
    }
    &rest[..first]
}

/// Python's unittest (`FAIL: test_x (module.Class.test_x)`) and automake's
/// `make check` (`FAIL: name`).
fn unittest(lines: &[&str]) -> Found {
    static COUNTS: LazyLock<Regex> =
        LazyLock::new(|| re(r"\b(?:failures|errors|unexpected successes)=(\d+)"));
    static AUTOMAKE: LazyLock<Regex> = LazyLock::new(|| re(r"^# (?:FAIL|ERROR): +(\d+)$"));
    let python = lines
        .iter()
        .filter(|l| l.starts_with("FAILED ("))
        .flat_map(|l| COUNTS.captures_iter(l))
        .map(|c| c[1].parse().unwrap_or(usize::MAX))
        .reduce(usize::saturating_add);
    let failed = python.or_else(|| total(lines, &AUTOMAKE));
    if failed.is_none() {
        return Found::default();
    }
    let names = lines
        .iter()
        .filter_map(|l| {
            l.strip_prefix("FAIL: ")
                .or_else(|| l.strip_prefix("ERROR: "))
        })
        .map(str::to_owned)
        .collect();
    Found::counted(names, failed)
}

/// Whether TAP says that this one may fail: ` # SKIP` after it, or that it is
/// still to do.
fn may_fail(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.contains(" # todo") || lower.contains(" # skip")
}

/// `not ok 2 - name`, and Node's lines after it, which say the file.
fn tap(lines: &[&str]) -> Found {
    static FAIL: LazyLock<Regex> = LazyLock::new(|| re(r"^\s*not ok\b(?: \d+)?(?: -)? ?(.*)$"));
    static PLAN: LazyLock<Regex> = LazyLock::new(|| re(r"^1\.\.(\d+)"));
    static TEST: LazyLock<Regex> = LazyLock::new(|| re(r"^(?:not )?ok\b"));
    static COUNT: LazyLock<Regex> = LazyLock::new(|| re(r"^# fail +(\d+)$"));
    static WHERE: LazyLock<Regex> =
        LazyLock::new(|| re(r"^\s*location: '(?:.*[/\\])?([^/\\]+?)(?::\d+)*'$"));
    let planned = total(lines, &PLAN);
    if planned.is_none() && !lines.iter().any(|l| l.starts_with("TAP version ")) {
        return Found::default();
    }
    let mut names = Vec::new();
    for (i, l) in lines.iter().enumerate() {
        let Some(c) = FAIL.captures(l).filter(|c| !may_fail(&c[1])) else {
            continue;
        };
        let name = c[1].replace("\\#", "#");
        // Only its name: the folder is another one in another checkout.
        let file = lines[i + 1..]
            .iter()
            .take(5)
            .take_while(|l| !FAIL.is_match(l))
            .find_map(|l| WHERE.captures(l).map(|c| c[1].to_owned()));
        names.push(match file {
            Some(f) if !name.ends_with(&f) => format!("{f}: {name}"),
            _ => name,
        });
    }
    match total(lines, &COUNT) {
        Some(n) => Found::counted(names, Some(n)),
        // All it planned has run.
        None => Found {
            names,
            whole: planned == Some(lines.iter().filter(|l| TEST.is_match(l)).count())
                && !lines.iter().any(|l| l.starts_with("Bail out!")),
        },
    }
}

/// Node's own way to show it: `✖ failing tests:`, then for each `test at
/// file:1:2` and `✖ name (1.2ms)`.
fn node(lines: &[&str]) -> Found {
    static WHERE: LazyLock<Regex> = LazyLock::new(|| re(r"^test at (.+?)(?::\d+)*$"));
    static COUNT: LazyLock<Regex> = LazyLock::new(|| re(r"^ℹ fail (\d+)$"));
    let Some(start) = lines.iter().position(|l| *l == "✖ failing tests:") else {
        return Found::default();
    };
    let mut names = Vec::new();
    let mut file = None;
    for l in &lines[start + 1..] {
        if let Some(c) = WHERE.captures(l) {
            file = Some(c[1].replace('\\', "/"));
        } else if let Some(name) = l.strip_prefix("✖ ")
            && let Some(file) = file.take()
            && !may_fail(name)
        {
            names.push(format!("{file}: {}", without_time(name)));
        }
    }
    Found::counted(names, total(lines, &COUNT))
}

/// `name (1.2ms)`, `name [0.38ms]`, `name 7ms` without how long it took.
fn without_time(name: &str) -> &str {
    static TIME: LazyLock<Regex> =
        LazyLock::new(|| re(r"\s+[\[(]?\d+(?:\.\d+)?\s?(?:ms|s|m)[\])]?$"));
    let name = name.trim_end();
    TIME.find(name).map_or(name, |m| &name[..m.start()])
}

/// `FAIL file`, then `  ● group › test` for each.
fn jest(lines: &[&str]) -> Found {
    static COUNT: LazyLock<Regex> = LazyLock::new(|| re(r"^Tests: +(\d+) failed,"));
    static SUITES: LazyLock<Regex> = LazyLock::new(|| re(r"^Test Suites: +(\d+) failed,"));
    let Some(suites) = total(lines, &SUITES) else {
        return Found::default();
    };
    let mut file: Option<&str> = None;
    // Those with a name; and the tests, without the files that do not run.
    let mut files = HashSet::new();
    let mut tests = 0;
    let mut names: Vec<String> = Vec::new();
    // All of them again at the end, when there are many files.
    let mut seen = HashSet::new();
    for l in lines {
        if let Some(f) = l.strip_prefix("FAIL ") {
            file = Some(without_time(f));
        } else if l.starts_with("PASS ") {
            file = None;
        } else if let Some(name) = l.strip_prefix("  ● ")
            && let Some(file) = file
            && name != "Console"
        {
            let one = format!("{file} › {}", name.trim());
            if seen.insert(one.clone()) {
                files.insert(file);
                tests += usize::from(name != "Test suite failed to run");
                names.push(one);
            }
        }
    }
    let whole = files.len() >= suites && tests >= total(lines, &COUNT).unwrap_or(0);
    Found { names, whole }
}

/// ` FAIL  file > group > test`
fn vitest(lines: &[&str]) -> Found {
    static COUNT: LazyLock<Regex> = LazyLock::new(|| re(r"^\s+Tests  (\d+) failed\b"));
    static FILES: LazyLock<Regex> = LazyLock::new(|| re(r"^\s*Test Files  (\d+) failed\b"));
    static SUITES: LazyLock<Regex> = LazyLock::new(|| re(r" Failed Suites (\d+) "));
    let Some(files) = total(lines, &FILES) else {
        return Found::default();
    };
    let mut names: Vec<String> = Vec::new();
    let mut seen = HashSet::new();
    for l in lines {
        if let Some(name) = l.strip_prefix(" FAIL  ")
            && seen.insert(name)
        {
            names.push(name.to_owned());
        }
    }
    let count = |of: &Regex| total(lines, of).unwrap_or(0);
    let both = count(&COUNT).saturating_add(count(&SUITES));
    Found::counted(names, Some(both.max(files)))
}

/// `  3 failing`, then `  1) group` and on the lines below it `test:`.
fn mocha(lines: &[&str]) -> Found {
    static COUNT: LazyLock<Regex> = LazyLock::new(|| re(r"^\s+(\d+) failing$"));
    // What an error says is further in.
    static ITEM: LazyLock<Regex> = LazyLock::new(|| re(r"^  \d+\) (.+)$"));
    /// The deepest group read.
    const DEEP: usize = 12;
    let mut names = Vec::new();
    // While it runs it numbers them too; only its list at the end counts.
    let mut left = 0;
    for (i, l) in lines.iter().enumerate() {
        if let Some(c) = COUNT.captures(l) {
            left = c[1].parse().unwrap_or(0);
        }
        let Some(c) = ITEM.captures(l).filter(|_| left > 0) else {
            continue;
        };
        left -= 1;
        let mut name = c[1].trim().to_owned();
        for below in lines.iter().skip(i + 1).take(DEEP) {
            if name.ends_with(':') || below.trim().is_empty() {
                break;
            }
            name = format!("{name} › {}", below.trim());
        }
        names.push(name.trim_end_matches(':').to_owned());
    }
    Found::counted(names, total(lines, &COUNT))
}

/// `(fail) group > test [0.12ms]` below `file:`.
fn bun(lines: &[&str]) -> Found {
    static COUNT: LazyLock<Regex> = LazyLock::new(|| re(r"^ +(\d+) fail$"));
    static FILE: LazyLock<Regex> = LazyLock::new(|| re(r"^(\S+\.[cm]?[jt]sx?):$"));
    let Some(failed) = total(lines, &COUNT) else {
        return Found::default();
    };
    let mut names = Vec::new();
    let mut file = "";
    for l in lines {
        if let Some(c) = FILE.captures(l) {
            file = c.get(1).map_or("", |m| m.as_str());
        } else if let Some(name) = l.strip_prefix("(fail) ") {
            names.push(format!("{file}: {}", without_time(name)));
        } else if *l == "# Unhandled error between tests" {
            // Counted as one that failed.
            names.push(format!("{file}: cannot be read"));
        }
    }
    Found::counted(names, Some(failed))
}

/// After `The following tests FAILED:`, `  2 - name (Failed)` for each.
fn ctest(lines: &[&str]) -> Found {
    static ITEM: LazyLock<Regex> = LazyLock::new(|| re(r"^\s+\d+ - (.+?)(?: \([^()]*\))+\s*\S*$"));
    static COUNT: LazyLock<Regex> =
        LazyLock::new(|| re(r"tests passed, (\d+) tests? failed out of"));
    let mut names = Vec::new();
    let mut listing = false;
    for l in lines {
        if *l == "The following tests FAILED:" {
            listing = true;
        } else if let Some(c) = ITEM.captures(l).filter(|_| listing) {
            names.push(c[1].to_owned());
        } else {
            listing = false;
        }
    }
    Found::counted(names, total(lines, &COUNT))
}

/// `Class > test FAILED` below `> Task :module:test`.
fn gradle(lines: &[&str]) -> Found {
    static TASK: LazyLock<Regex> = LazyLock::new(|| re(r"^> Task (:\S+)"));
    static COUNT: LazyLock<Regex> = LazyLock::new(|| re(r"^\d+ tests? completed, (\d+) failed"));
    let mut names = Vec::new();
    let mut failed = None;
    let mut task = "";
    for l in lines {
        if let Some(c) = TASK.captures(l) {
            task = c.get(1).map_or("", |m| m.as_str());
        } else if let Some(name) = l.strip_suffix(" FAILED").filter(|n| n.contains(" > ")) {
            names.push(format!("{task} {}", name.trim()));
        } else if let Some(c) = COUNT.captures(l) {
            // One for each module.
            let n: usize = c[1].parse().unwrap_or(usize::MAX);
            failed = Some(failed.unwrap_or(0usize).saturating_add(n));
        }
    }
    if failed.is_none() {
        return Found::default();
    }
    let mut out = Found::counted(names, failed);
    // `:app:test`: after it fails, other modules are left out.
    out.whole &= task.matches(':').count() == 1;
    out
}

/// Maven's: `[ERROR] package.Class.test -- Time elapsed: 0.01 s <<< FAILURE!`.
fn surefire(lines: &[&str]) -> Found {
    static TEST: LazyLock<Regex> = LazyLock::new(|| {
        re(r"^\[ERROR\] +(\S.*?)(?: --)? +Time elapsed: .*<<< (?:FAILURE|ERROR)!")
    });
    static COUNT: LazyLock<Regex> = LazyLock::new(|| {
        re(r"^\[ERROR\] Tests run: \d+, Failures: (\d+), Errors: (\d+), Skipped: \d+$")
    });
    let mut names = Vec::new();
    let mut failed = None;
    for l in lines {
        if let Some(c) = COUNT.captures(l) {
            let n = |i: usize| c[i].parse::<usize>().unwrap_or(usize::MAX);
            let both = n(1).saturating_add(n(2));
            failed = Some(failed.unwrap_or(0usize).saturating_add(both));
        } else if let Some(c) = TEST.captures(l)
            && !c[1].starts_with("Tests run:")
        {
            names.push(c[1].to_owned());
        }
    }
    if failed.is_none() {
        return Found::default();
    }
    let mut out = Found::counted(names, failed);
    // Of several modules those after the one that failed did not run.
    out.whole &= !lines
        .iter()
        .any(|l| l.contains("you can resume the build with the command"));
    out
}
