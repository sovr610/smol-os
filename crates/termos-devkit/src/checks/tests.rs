// SPDX-License-Identifier: GPL-3.0-or-later
//! The outputs are of the real programs (cargo 1.97, Go 1.27, pytest 9.1,
//! Python 3.13, Node 22, jest 30, vitest 5, mocha 11, Bun 1.4, CTest 3.28,
//! Maven 3.9 with surefire 3.2, Gradle 8.14), but nextest's and .NET's, which
//! are as their documentation shows them. Lines that no parser looks at are
//! left out.

use super::*;

fn project(files: &[(&str, &str)]) -> tempfile::TempDir {
    let dir = tempfile::tempdir().expect("tempdir");
    for (name, text) in files {
        write(dir.path(), name, text);
    }
    dir
}

fn write(dir: &Path, name: &str, text: &str) {
    let p = dir.join(name);
    std::fs::create_dir_all(p.parent().expect("parent")).expect("mkdir");
    std::fs::write(p, text).expect("write");
}

/// `name: command` of the steps after each task, and of those at the end.
fn found(top: &Path, project: &str, trusted: bool) -> (Vec<String>, Vec<String>, Vec<String>) {
    let c = find(top, Path::new(project), trusted);
    let show = |all: &[Step]| {
        let one = |s: &Step| format!("{}: {}", s.name, s.command);
        all.iter().map(one).collect::<Vec<_>>()
    };
    (show(&c.each), show(&c.end), c.notes)
}

const PACKAGE: &str = r#"{"scripts": {"typecheck": "tsc", "lint": "eslint .", "test": "vitest", "build": "vite build", "dev": "vite"}}"#;

/// A `typecheck` that is taken for `check` would leave the tests out.
#[test]
fn a_type_check_does_not_replace_the_tests() {
    let d = project(&[("package.json", PACKAGE)]);
    let (each, end, _) = found(d.path(), "", true);
    assert_eq!(
        each,
        [
            "typecheck: npm run typecheck",
            "lint: npm run lint",
            "test: npm run test"
        ]
    );
    assert!(end.is_empty());
    // With a check of its own the tests run once, at the end.
    let own = PACKAGE.replace("\"dev\"", "\"check\"");
    let d = project(&[("package.json", &own)]);
    let (each, end, _) = found(d.path(), "", true);
    assert_eq!(each, ["check: npm run check", "lint: npm run lint"]);
    assert_eq!(end, ["test: npm run test"]);
}

#[test]
fn what_the_checks_of_other_projects_are() {
    // Every crate's failures, but only with TermOS's own command.
    let d = project(&[("Cargo.toml", "")]);
    let (each, end, _) = found(d.path(), "", true);
    assert_eq!(
        (each, end.len()),
        (vec!["test: cargo test --no-fail-fast".to_owned()], 0)
    );
    let d = project(&[
        ("Cargo.toml", ""),
        ("termos.toml", "[tasks]\ntest = \"cargo test\"\n"),
    ]);
    assert_eq!(found(d.path(), "", true).0, ["test: cargo test"]);
    // Not its own commands without trust, and that is said.
    let (each, _, notes) = found(d.path(), "", false);
    assert_eq!(each, ["test: cargo test --no-fail-fast"]);
    assert!(
        notes.iter().any(|n| n.contains("termos trust")),
        "{notes:?}"
    );
    // What was built last is not the code there is.
    let d = project(&[("CMakeLists.txt", "project(x C)\n")]);
    assert_eq!(
        found(d.path(), "", true).0,
        ["test: cmake -S . -B build && cmake --build build && ctest --test-dir build"]
    );
    // With `-q` Maven does not say that there are no tests.
    let d = project(&[("pom.xml", "<project/>")]);
    assert_eq!(found(d.path(), "", true).0, ["test: mvn test"]);
    // A build only when there is nothing else.
    let d = project(&[("Makefile", "build:\n\tcc x.c\ntests:\n\t./t\n")]);
    assert_eq!(found(d.path(), "", true).0, ["tests: make tests"]);
    let d = project(&[("Makefile", "build:\n\tcc x.c\nrun:\n\t./x\n")]);
    assert_eq!(found(d.path(), "", true).0, ["build: make build"]);
    // Nothing is said, never "passed".
    let d = project(&[("Makefile", "run:\n\t./x\n")]);
    let c = find(d.path(), Path::new(""), true);
    assert!(c.is_empty() && !c.notes.is_empty(), "{c:?}");
}

/// Below the checkout's top folder it is that project's checks, and they
/// run there.
#[test]
fn a_project_below_the_top_is_checked_there() {
    let d = project(&[
        (".git/HEAD", ""),
        ("Cargo.toml", ""),
        ("web/package.json", PACKAGE),
        ("web/src/a.ts", ""),
    ]);
    let c = find(d.path(), Path::new("web/src"), true);
    assert_eq!(c.each.len(), 3);
    assert!(c.each.iter().all(|s| s.dir == Path::new("web")), "{c:?}");
    assert_eq!(c.each[0].from, "package.json");
    let c = find(d.path(), Path::new(""), true);
    assert_eq!(c.each[0].dir, Path::new(""));
    // One above the folder is not in it.
    let d = project(&[("Cargo.toml", ""), ("sub/x", "")]);
    let c = find(&d.path().join("sub"), Path::new(""), true);
    assert!(c.is_empty() && c.notes[0].contains("above"), "{c:?}");
}

/// The names in standard output, then standard error.
fn names(text: &str) -> (Vec<String>, bool) {
    failing("make test", text)
}

const CARGO_OUT: &str = "
running 2 tests
test tests::ok ... ok
test tests::it_works ... FAILED

failures:

---- tests::it_works stdout ----

thread 'tests::it_works' (17189) panicked at a/src/lib.rs:5:50:
assertion `left == right` failed
    left: 1

failures:
    tests::it_works

test result: FAILED. 1 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s

running 1 test
test fine ... ok

test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s

running 2 tests
test tests::ok ... ok
test tests::it_works ... FAILED

failures:

failures:
    tests::it_works

test result: FAILED. 1 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s

running 1 test
test a/src/lib.rs - f (line 1) ... FAILED

failures:
    a/src/lib.rs - f (line 1)

test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.09s
";
const CARGO_ERR: &str = "   Compiling a v0.1.0 (/tmp/x/a)
     Running unittests src/lib.rs (target/debug/deps/a-048faa1df42a1507)
error: test failed, to rerun pass `-p a --lib`
     Running tests/t.rs (target/debug/deps/t-d6f29a251b811ff4)
     Running unittests src/lib.rs (target/debug/deps/b-d5f6f51a7f5b0cd0)
error: test failed, to rerun pass `-p b --lib`
   Doc-tests a
error: doctest failed, to rerun pass `-p a --doc`
error: 3 targets failed:
    `-p a --lib`
    `-p b --lib`
    `-p a --doc`
";

/// Two crates with a test of the same name are two tests.
#[test]
fn rusts_tests_are_named_with_their_target() {
    let all = |text: &str| names(text);
    let text = format!("{CARGO_OUT}{CARGO_ERR}");
    assert_eq!(
        all(&text),
        (
            vec![
                "-p a --lib: tests::it_works".to_owned(),
                "-p b --lib: tests::it_works".to_owned(),
                "-p a --doc: a/src/lib.rs - f (line 1)".to_owned(),
            ],
            true
        )
    );
    // Without the list at the end cargo left targets out.
    let (cut, _) = text.split_once("error: 3 targets").expect("there");
    let (n, whole) = all(cut);
    assert_eq!((n.len(), whole), (3, false));
    // One more target without a block of its own: nobody can tell which is
    // which.
    let other = text.replace("    `-p a --doc`", "    `-p a --doc`\n    `-p a --bench x`");
    let (n, whole) = all(&other);
    assert!(!whole && n.contains(&"-p a --bench x".to_owned()), "{n:?}");
    // One that crashed says no more.
    let crashed = "running 2 tests\ntest fine ... ok\nerror: test failed, to rerun pass `-p a --test t`\nerror: 1 target failed:\n    `-p a --test t`\n";
    assert_eq!(
        all(crashed),
        (
            vec!["-p a --test t: ended without a result".to_owned()],
            false
        )
    );
}

#[test]
fn gos_tests_are_named_with_their_package() {
    let text = "--- FAIL: TestX (0.00s)
    --- FAIL: TestX/sub_a (0.00s)
        p_test.go:3: no
FAIL
FAIL\tm/p\t0.007s
--- FAIL: TestX (0.00s)
    q_test.go:3: no
FAIL
FAIL\tm/q\t0.005s
FAIL\tm/r [build failed]
?   \tm/s\t[no test files]
FAIL
";
    let (n, whole) = names(text);
    assert_eq!(
        n,
        [
            "m/p TestX",
            "m/p TestX/sub_a",
            "m/q TestX",
            "m/r [build failed]"
        ]
    );
    assert!(whole);
    // After a panic the rest of the package did not run.
    let text = "--- FAIL: TestP (0.00s)\npanic: boom [recovered, repanicked]\n\ngoroutine 7 [running]:\nFAIL\tm/q\t0.005s\nFAIL\n";
    assert_eq!(names(text), (vec!["m/q TestP".to_owned()], false));
    assert_eq!(
        names("FAIL\tm/q\t0.005s\n"),
        (vec!["m/q".to_owned()], false)
    );
}

#[test]
fn pythons_tests() {
    let text = "test_a.py:6: AssertionError
=========================== short test summary info ============================
FAILED test_a.py::test_x[a - b] - AssertionError: assert 'a - b' == 1
FAILED test_a.py::test_x[c]] - AssertionError: assert 'c]' == 1
FAILED test_a.py::TestC::test_m - AssertionError: multi - dash
ERROR test_a.py::test_e - RuntimeError: x
===================== 3 failed, 1 passed, 1 error in 0.02s =====================
";
    let expected = [
        "test_a.py::test_x[a - b]",
        "test_a.py::test_x[c]]",
        "test_a.py::TestC::test_m",
        "test_a.py::test_e",
    ];
    assert_eq!(names(text), (expected.map(str::to_owned).to_vec(), true));
    // One line is missing.
    let less = text.replace("ERROR test_a.py::test_e - RuntimeError: x\n", "");
    assert!(!names(&less).1);
    // Nothing else ran.
    let text = "=========================== short test summary info ============================
ERROR test_b.py
!!!!!!!!!!!!!!!!!!!! Interrupted: 1 error during collection !!!!!!!!!!!!!!!!!!!!
=============================== 1 error in 0.08s ===============================
";
    assert_eq!(names(text), (vec!["test_b.py".to_owned()], false));
    let text = "FEFFE
ERROR: test_b (utest.T.test_b)
a doc line
FAIL: test_s (utest.T.test_s) (i=0)
FAIL: test_s (utest.T.test_s) (i=2)
Ran 4 tests in 0.001s

FAILED (failures=2, errors=1)
";
    let (n, whole) = names(text);
    assert_eq!(n[0], "test_b (utest.T.test_b)");
    assert_eq!((n.len(), whole), (3, true));
    // Others print such lines too; without a count they are nothing.
    assert_eq!(names("ERROR: cannot open x\nFAIL: y\n"), (vec![], false));
}

#[test]
fn nodes_tests_in_both_ways_it_shows_them() {
    let text = "TAP version 13
# Subtest: adds \\# one
not ok 1 - adds \\# one
  ---
  duration_ms: 1.302716
  type: 'test'
  location: '/tmp/x/test/a.test.js:2:1'
  ...
# Subtest: suite
    # Subtest: inner
    not ok 1 - inner
      ---
      duration_ms: 0.28313
      type: 'test'
      location: '/tmp/x/test/a.test.js:3:25'
    1..2
not ok 2 - suite
  ---
  duration_ms: 0.779876
  type: 'suite'
  location: '/tmp/x/test/a.test.js:3:1'
not ok 3 - todo one # todo
  ---
not ok 4 - adds \\# one
  ---
  duration_ms: 0.797809
  type: 'test'
  location: '/tmp/x/test/b.test.js:2:1'
1..4
# tests 5
# fail 3
";
    let (n, whole) = names(text);
    assert_eq!(
        n,
        [
            "a.test.js: adds # one",
            "a.test.js: inner",
            "a.test.js: suite",
            "b.test.js: adds # one"
        ]
    );
    assert!(whole);
    let text = "✖ adds # one (0.99953ms)
ℹ tests 6
ℹ fail 2

✖ failing tests:

test at test/a.test.js:2:1
✖ adds # one (0.99953ms)
  AssertionError [ERR_ASSERTION]: 1 == 2

test at test/a.test.js:4:1
✖ todo one (0.104575ms) # todo

test at test/c.test.js:1:1
✖ test/c.test.js (30.664566ms)
  'test failed'
";
    let (n, whole) = names(text);
    assert_eq!(
        n,
        [
            "test/a.test.js: adds # one",
            "test/c.test.js: test/c.test.js"
        ]
    );
    assert!(whole);
}

#[test]
fn other_javascript_runners() {
    let jest = "FAIL src/a.test.js
  ● Console

    console.log
  ● suite › adds > one

    expect(received).toBe(expected) // Object.is equality
  ● top

FAIL src/b.test.js (5.2 s)
  ● Test suite failed to run

Test Suites: 2 failed, 1 passed, 3 total
Tests:       2 failed, 2 passed, 4 total
";
    let expected = [
        "src/a.test.js › suite › adds > one",
        "src/a.test.js › top",
        "src/b.test.js › Test suite failed to run",
    ];
    assert_eq!(names(jest), (expected.map(str::to_owned).to_vec(), true));
    // One of three names is missing.
    assert!(!names(&jest.replace("  ● top\n", "")).1);
    let vitest = " ❯ v/b.test.ts (0 test)

⎯⎯⎯⎯⎯⎯ Failed Suites 1 ⎯⎯⎯⎯⎯⎯⎯

 FAIL  v/b.test.ts [ v/b.test.ts ]
Error: Cannot find package 'nope'

⎯⎯⎯⎯⎯⎯⎯ Failed Tests 2 ⎯⎯⎯⎯⎯⎯⎯

 FAIL  v/a.test.ts > suite > adds > one
 FAIL  v/a.test.ts > top

 Test Files  2 failed (2)
      Tests  2 failed | 1 passed (3)
";
    let (n, whole) = names(vitest);
    assert_eq!(n[1], "v/a.test.ts > suite > adds > one");
    assert_eq!((n.len(), whole), (3, true));
    let mocha = "  1) top
  1 passing (3ms)
  3 failing

  1) top:
     Error: no

  2) suite
       adds one:
     Error: x

  3) suite
       deep
         inner: x:
     Error: y
";
    let expected = ["top", "suite › adds one", "suite › deep › inner: x"];
    assert_eq!(names(mocha), (expected.map(str::to_owned).to_vec(), true));
    let bun = "a.test.ts:
(fail) suite > adds > one [6.24ms]
(fail) top [0.38ms]

b.test.ts:

# Unhandled error between tests

 1 pass
 3 fail
 1 error
";
    let expected = [
        "a.test.ts: suite > adds > one",
        "a.test.ts: top",
        "b.test.ts: cannot be read",
    ];
    assert_eq!(names(bun), (expected.map(str::to_owned).to_vec(), true));
}

#[test]
fn nextest_ctest_gradle_and_maven() {
    let nextest = "        PASS [   0.005s] (1/3) web::it fine
        FAIL [   0.011s] (2/3) web::it tests::broken
     SIGABRT [   0.011s] (3/3) web tests::crash
     Summary [   0.015s] 3 tests run: 1 passed, 2 failed, 0 skipped
        FAIL [   0.011s] (2/3) web::it tests::broken
     SIGABRT [   0.011s] (3/3) web tests::crash
";
    assert_eq!(
        names(nextest),
        (
            vec!["web::it tests::broken".into(), "web tests::crash".into()],
            true
        )
    );
    // It ended at the first failure: another one can be behind it.
    let early = "        FAIL [   0.011s] (1/3) web::it a_fails
     Summary [   0.011s] 1/3 tests run: 0 passed, 1 failed, 0 skipped
        FAIL [   0.011s] (1/3) web::it a_fails
warning: 2/3 tests were not run due to test failure (run with --no-fail-fast to run all tests, or run with --max-fail)
";
    let one = || vec!["web::it a_fails".to_owned()];
    assert_eq!(names(early), (one(), false));
    let (summary, _) = early.split_once("warning").expect("there");
    assert_eq!(names(summary), (one(), false));
    assert_eq!(
        names(&summary.replace("1/3 tests", "3 tests")),
        (one(), true)
    );
    let ctest = "33% tests passed, 2 tests failed out of 3

The following tests FAILED:
\t  2 - bad (Failed)
\t  3 - bad (Not Run)
Errors while running CTest
";
    // The same name twice is two.
    assert_eq!(names(ctest), (vec!["bad".into(), "bad (2)".into()], true));
    let gradle = "> Task :compileJava NO-SOURCE
> Task :test FAILED

AppTest > bad() FAILED
    org.opentest4j.AssertionFailedError at AppTest.java:2

AppTest > boom() FAILED

3 tests completed, 2 failed
";
    let expected = [":test AppTest > bad()", ":test AppTest > boom()"];
    assert_eq!(names(gradle), (expected.map(str::to_owned).to_vec(), true));
    // Other modules were left out after this one.
    assert!(!names(&gradle.replace(":test", ":app:test")).1);
    let maven = "[ERROR] Tests run: 3, Failures: 1, Errors: 1, Skipped: 0, Time elapsed: 0.090 s <<< FAILURE! -- in x.AppTest
[ERROR] x.AppTest.bad -- Time elapsed: 0.038 s <<< FAILURE!
[ERROR] x.AppTest.boom -- Time elapsed: 0.002 s <<< ERROR!
[ERROR] Failures:
[ERROR]   AppTest.bad:2 expected: <1> but was: <2>
[ERROR] Tests run: 3, Failures: 1, Errors: 1, Skipped: 0
";
    let expected = ["x.AppTest.bad", "x.AppTest.boom"];
    assert_eq!(names(maven), (expected.map(str::to_owned).to_vec(), true));
}

/// The packages of a repository are tested one after another, each by a
/// runner of its own: what the last one counts says nothing of the others.
#[test]
fn several_runs_are_counted_together() {
    let mocha =
        |name: &str| format!("  1 passing (3ms)\n  1 failing\n\n  1) {name}:\n     Error\n");
    let old = names(&mocha("b"));
    assert_eq!(old, (vec!["b".to_owned()], true));
    let both = format!("{}{}", mocha("a"), mocha("b"));
    assert_eq!(names(&both), (vec!["a".to_owned(), "b".to_owned()], true));
    let pytest = |name: &str| {
        format!("== short test summary info ==\nFAILED t.py::{name} - x\n== 1 failed in 0.02s ==\n")
    };
    let both = format!("{}{}", pytest("a"), pytest("b"));
    let all = ["t.py::a", "t.py::b"].map(str::to_owned).to_vec();
    assert_eq!(names(&both), (all, true));
    let ctest = |name: &str| {
        format!(
            "50% tests passed, 1 tests failed out of 2\n\nThe following tests FAILED:\n\t  2 - {name} (Failed)\nErrors while running CTest\n"
        )
    };
    let both = format!("{}{}", ctest("a"), ctest("b"));
    assert_eq!(names(&both), (vec!["a".to_owned(), "b".to_owned()], true));
    // The same file and name in two packages looks like one.
    let jest = "FAIL src/a.test.js\n  ● works\n\nTest Suites: 1 failed, 1 total\nTests:       1 failed, 1 total\n";
    assert!(names(jest).1);
    assert!(!names(&jest.repeat(2)).1);
    let vitest = " FAIL  a.test.ts > works\n Test Files  1 failed (1)\n      Tests  1 failed (1)\n";
    assert!(names(vitest).1);
    assert!(!names(&vitest.repeat(2)).1);
    let python = "FAIL: test_a (t.T.test_a)\nFAILED (failures=1)\n";
    let crashed = python.replace("FAIL: test_a (t.T.test_a)\n", "");
    assert!(!names(&format!("{crashed}{python}")).1);
}

/// It planned more tests than it came to.
#[test]
fn tap_that_ends_early_is_not_whole() {
    let all = "not ok 1 - a\nok 2 - b\n1..2\n";
    assert_eq!(names(all), (vec!["a".to_owned()], true));
    for cut in [
        "1..5\nnot ok 1 - a\nok 2 - b\n",
        "1..1\nnot ok 1 - a\nBail out! no database\n",
    ] {
        assert_eq!(names(cut), (vec!["a".to_owned()], false), "{cut}");
    }
}

/// After `a; b` something without a name can have failed too.
#[test]
fn a_list_is_only_whole_when_nothing_else_ran() {
    let text = format!("{CARGO_OUT}{CARGO_ERR}");
    for (command, whole) in [
        ("cargo test", true),
        ("npm run lint && cargo test", true),
        ("cargo test; cargo clippy", false),
        ("cargo test | tee log", false),
    ] {
        assert_eq!(failing(command, &text).1, whole, "{command}");
    }
    // Longer than anybody reads.
    let many: String = (0..1000)
        .map(|i| format!("not ok {i} - t{i}\n"))
        .chain(["1..1000\n".to_owned()])
        .collect();
    let (n, whole) = names(&many);
    assert_eq!((n.len(), whole), (300, false));
}

fn step(name: &str, command: &str) -> Step {
    Step {
        name: name.into(),
        command: command.into(),
        dir: PathBuf::new(),
        from: "Makefile".into(),
    }
}

#[test]
fn a_run_without_tests_is_no_pass() {
    let zero = "\nrunning 0 tests\n\ntest result: ok. 0 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s\n";
    let one = "\nrunning 1 test\ntest x ... ok\n";
    let of = |name: &str, command: &str, code: i32, text: &str| {
        outcome(&step(name, command), End::Exited(Some(code)), text)
    };
    assert_eq!(of("test", "cargo test", 0, zero), Outcome::NoTests);
    let both = format!("{zero}{one}");
    assert_eq!(of("test", "cargo test", 0, &both), Outcome::Passed);
    // Another runner had some.
    let more = format!("{zero}=== 3 passed in 0.1s ===\n");
    assert_eq!(of("test", "make test", 0, &more), Outcome::Passed);
    // Another task does more than its tests.
    assert_eq!(of("check", "make check", 0, zero), Outcome::Passed);
    let go = "?   \tz/a\t[no test files]\n";
    assert_eq!(of("test", "go test ./...", 0, go), Outcome::NoTests);
    let tap = "TAP version 13\n1..0 # SKIP nothing here\n";
    assert_eq!(of("test", "make test", 0, tap), Outcome::NoTests);
    let tap = format!("{tap}1..1\nok 1 - a\n");
    assert_eq!(of("test", "make test", 0, &tap), Outcome::Passed);
    let go = "?   \tz/a\t[no test files]\nok  \tz/b\t0.002s\n";
    assert_eq!(of("test", "go test ./...", 0, go), Outcome::Passed);
    let go = "ok  \tz/a\t0.002s [no tests to run]\n";
    assert_eq!(of("test", "go test ./...", 0, go), Outcome::NoTests);
    let ctest = "Test project /x/build\nNo tests were found!!!\n";
    assert_eq!(of("test", "ctest", 0, ctest), Outcome::NoTests);
    let gradle =
        "> Task :compileTestJava NO-SOURCE\n> Task :test NO-SOURCE\n\nBUILD SUCCESSFUL in 5s\n";
    assert_eq!(of("test", "gradle test", 0, gradle), Outcome::NoTests);
    // Another module has some, or had them pass before.
    for more in ["> Task :app:test\n", "> Task :app:test UP-TO-DATE\n"] {
        let more = format!("{gradle}{more}");
        assert_eq!(of("test", "gradle test", 0, &more), Outcome::Passed);
    }
    let maven = "[INFO] No tests to run.\n";
    assert_eq!(of("test", "mvn test", 0, maven), Outcome::NoTests);
    let more = format!("{maven}[INFO] Tests run: 3, Failures: 0, Errors: 0, Skipped: 0\n");
    assert_eq!(of("test", "mvn test", 0, &more), Outcome::Passed);
    let skipped = "[INFO] Tests are skipped.\n";
    assert_eq!(of("test", "mvn test", 0, skipped), Outcome::NoTests);
    // Python before 3.12.
    let python = "\n----------------------------------------------------------------------\nRan 0 tests in 0.000s\n\nOK\n";
    let unittest = "python3 -m unittest";
    assert_eq!(of("test", unittest, 0, python), Outcome::NoTests);
    let some = python.replace("Ran 0 tests", "Ran 1 test");
    assert_eq!(of("test", unittest, 0, &some), Outcome::Passed);
    let both = format!("{python}{some}");
    assert_eq!(of("test", "make test", 0, &both), Outcome::Passed);
    let dotnet = "No test is available in /x/A.dll. Make sure that test discoverer & executors are registered and platform & framework version settings are appropriate and try again.\n";
    assert_eq!(of("test", "dotnet test", 0, dotnet), Outcome::NoTests);
    for some in [
        "Passed!  - Failed:     0, Passed:     3, Skipped:     0, Total:     3, Duration: 20 ms - B.dll (net8.0)\n",
        "Test summary: total: 3, failed: 0, succeeded: 3, skipped: 0, duration: 1.2s\n",
    ] {
        let more = format!("{dotnet}{some}");
        assert_eq!(of("test", "dotnet test", 0, &more), Outcome::Passed);
    }
    let gradle = "> Task :compileTestJava\n> Task :test SKIPPED\n\nBUILD SUCCESSFUL in 5s\n";
    assert_eq!(of("test", "gradle test", 0, gradle), Outcome::NoTests);
    let node = "TAP version 13\n1..0\n# tests 0\n# suites 0\n# pass 0\n";
    assert_eq!(of("test", "npm run test", 0, node), Outcome::NoTests);
    let bun = "bun test v1.4.5 (a7733435c)\n\na.test.ts:\n\n 0 pass\n 0 fail\nRan 0 tests across 1 file. [346.00ms]\n";
    let deno = "running 0 tests from ./a_test.ts\n\nok | 0 passed | 0 failed (2ms)\n";
    for (none, some) in [
        (
            bun,
            " 2 pass\n 0 fail\nRan 2 tests across 1 file. [9.00ms]\n",
        ),
        (
            deno,
            "running 1 test from ./b_test.ts\nadds ... ok (0ms)\n\nok | 1 passed | 0 failed (2ms)\n",
        ),
        (
            "     Summary [   0.000s] 0 tests run: 0 passed, 0 skipped\n",
            "     Summary [   0.015s] 3 tests run: 3 passed, 0 skipped\n",
        ),
        (
            "No test files found, exiting with code 0\n",
            " Test Files  1 passed (1)\n      Tests  1 passed (1)\n",
        ),
        (
            "No tests found, exiting with code 0\n",
            "Tests:       2 passed, 2 total\n",
        ),
        ("\n\n  0 passing (1ms)\n\n", "  3 passing (3ms)\n"),
        (
            "No examples found.\n\n0 examples, 0 failures\n",
            "10 examples, 0 failures\n",
        ),
        ("No tests executed!\n", "OK (3 tests, 4 assertions)\n"),
    ] {
        assert_eq!(of("test", "x", 0, none), Outcome::NoTests, "{none}");
        assert_eq!(of("test", "x", 0, some), Outcome::Passed, "{some}");
        let both = format!("{none}{some}");
        assert_eq!(of("test", "x", 0, &both), Outcome::Passed, "{both}");
    }
    for (command, code, text) in [
        ("uv run pytest", 5, ""),
        ("python3 -m unittest", 5, ""),
        (
            "make test",
            2,
            "===== no tests ran in 0.01s =====\nmake: *** [test] Error 5\n",
        ),
        (
            "make test",
            2,
            "Ran 0 tests in 0.000s\n\nNO TESTS RAN\nmake: *** [Makefile:2: test] Error 5\n",
        ),
        ("go test ./...", 1, "no packages to test\n"),
        (
            "npm run test",
            1,
            "No test files found, exiting with code 1\n",
        ),
        (
            "bun test",
            1,
            "No tests found!\n\nTests need \".test\", \"_test_\", \".spec\" or \"_spec_\" in the filename (ex: \"MyApp.test.ts\")\n",
        ),
        ("deno test", 1, "error: No test modules found\n"),
        ("cargo nextest run", 4, "error: no tests to run\n"),
    ] {
        assert_eq!(
            of("test", command, code, text),
            Outcome::NoTests,
            "{command}"
        );
    }
    assert_eq!(of("test", "make test", 5, ""), Outcome::Failed);
    assert_eq!(of("test", "make test", 1, ""), Outcome::Failed);
    let ended = |end| outcome(&step("test", "x"), end, "");
    assert_eq!(ended(End::Exited(None)), Outcome::Failed);
    assert_eq!(ended(End::TimedOut), Outcome::TimedOut);
    assert_eq!(ended(End::Stopped), Outcome::Stopped);
    assert!(matches!(ended(End::NotStarted), Outcome::NotRun(_)));
}

/// "No tests" is no failure, so nothing else may be wrong. pytest says it
/// also when it did not get as far as its tests.
#[test]
fn an_error_before_the_tests_is_no_run_without_tests() {
    let of = |command: &str, code: i32, text: &str| {
        outcome(&step("test", command), End::Exited(Some(code)), text)
    };
    let gone = "collected 0 items\n\n===== no tests ran in 0.02s =====\nERROR: file or directory not found: tests/gone.py\n\n";
    let make = format!("{gone}make: *** [Makefile:4: test] Error 4\n");
    let exit = "collected 1 item\n\n!!!!! _pytest.outcomes.Exit: no database !!!!!\n===== no tests ran in 0.01s =====\n";
    for (command, code, text) in [
        ("pytest tests/gone.py", 4, gone),
        ("make test", 2, &make),
        ("npm run test", 1, exit),
        // One package has none, the other does not build.
        (
            "npm run test",
            2,
            "No tests found, exiting with code 1\nnpm error Lifecycle script `test` failed with error:\nnpm error code 1\n\nsrc/x.ts(3,5): error TS2322: no\nnpm error Lifecycle script `test` failed with error:\nnpm error code 2\n",
        ),
        (
            "npm run test",
            1,
            "No tests found, exiting with code 1\nnpm error Lifecycle script `test` failed with error:\nnpm error code 1\n\nit broke\nnpm error Lifecycle script `test` failed with error:\nnpm error code 1\n",
        ),
    ] {
        assert_eq!(of(command, code, text), Outcome::Failed, "{text}");
    }
    let none = "No tests found, exiting with code 1\nnpm error Lifecycle script `test` failed with error:\nnpm error code 1\n";
    assert_eq!(of("npm run test", 1, none), Outcome::NoTests);
    let just = "===== no tests ran in 0.01s =====\nerror: Recipe `test` failed on line 2 with exit code 5\n";
    assert_eq!(of("just test", 5, just), Outcome::NoTests);
}

/// Without `.PHONY`, a folder `test` is what `make test` makes: it is there,
/// and nothing runs. The same goes for `test: unit integration` where those
/// two are folders.
#[test]
fn make_with_nothing_to_do_is_no_pass() {
    let of = |name: &str, text: &str| outcome(&step(name, "x"), End::Exited(Some(0)), text);
    for name in ["check", "lint", "typecheck", "test"] {
        let idle = format!("make: '{name}' is up to date.\n");
        assert!(matches!(of(name, &idle), Outcome::NotRun(_)), "{name}");
        let nothing = format!("make: Nothing to be done for '{name}'.\n");
        assert!(matches!(of(name, &nothing), Outcome::NotRun(_)), "{name}");
        // Something else ran.
        for idle in [idle, nothing] {
            assert_eq!(of(name, &format!("{idle}cc x.c\n")), Outcome::Passed);
        }
    }
    // One make starts another one.
    let inner = "make[1]: Entering directory '/x/web'\nmake[1]: 'test' is up to date.\nmake[1]: Leaving directory '/x/web'\n";
    for echo in [
        "",
        "make -C web test\n",
        "/usr/bin/make -C web test\n",
        "cd web && make test\n",
    ] {
        let text = format!("{echo}{inner}");
        assert!(matches!(of("test", &text), Outcome::NotRun(_)), "{text}");
    }
    // Which need not have been all.
    for echo in ["make -C web test && ./unit\n", "./unit\n"] {
        assert_eq!(of("test", &format!("{echo}{inner}")), Outcome::Passed);
    }
    for quiet in ["", "\n", "make -C web test\n"] {
        assert_eq!(of("test", quiet), Outcome::Passed, "{quiet:?}");
    }
    // That is what a build is for.
    let built = "make: 'build' is up to date.\n";
    assert_eq!(of("build", built), Outcome::Passed);
}

/// It says nothing of the code, as in a worktree without its
/// `node_modules`.
#[test]
fn a_missing_program_is_no_failure() {
    let of = |name: &str, code: i32, text: &str| {
        outcome(&step(name, "x"), End::Exited(Some(code)), text)
    };
    for (code, text, says) in [
        (
            127,
            "sh: 1: vitest: not found\n",
            "sh: 1: vitest: not found",
        ),
        (127, "", "exit status 127"),
        (
            127,
            "> eslint .\n\nsh: 1: eslint: not found\nnpm error code 127\n",
            "sh: 1: eslint: not found",
        ),
        (
            2,
            "make: eslint: No such file or directory\nmake: *** [Makefile:2: lint] Error 127\n",
            "make: eslint: No such file or directory",
        ),
        (
            2,
            "/bin/sh: line 1: x: command not found\nmake[1]: *** [Makefile:2: lint] Error 127\nmake: *** [Makefile:9: all] Error 2\n",
            "/bin/sh: line 1: x: command not found",
        ),
        (
            2,
            "eslint . --max-warnings 0\nmake: eslint: No such file or directory\nmake: *** [lint] Error 1\n",
            "make: eslint: No such file or directory",
        ),
        // pnpm, and npm before 7, say 1.
        (
            1,
            "> x@1.0.0 lint /x\n> eslint .\n\nsh: 1: eslint: not found\n\u{2009}ELIFECYCLE\u{2009} Command failed.\n\u{2009}WARN\u{2009}  Local package.json exists, but node_modules missing, did you mean to install?\n",
            "sh: 1: eslint: not found",
        ),
        (
            1,
            "'eslint' is not recognized as an internal or external command,\r\noperable program or batch file.\r\n",
            "'eslint' is not recognized as an internal or external command,",
        ),
        // TermOS's own command, without a virtual environment.
        (
            1,
            "/usr/bin/python3: No module named pytest\n",
            "/usr/bin/python3: No module named pytest",
        ),
    ] {
        let expected = Outcome::NotRun(format!("a program is missing: {says}"));
        assert_eq!(of("test", code, text), expected, "{text}");
        assert_eq!(of("lint", code, text), expected, "{text}");
    }
    for (code, text) in [
        // A test ran, or an error is in the code.
        (127, "not ok 1 - adds\n1..1\nsh: 1: x: not found\n"),
        (
            127,
            "src/a.ts(3,5): error TS2322: no\nsh: 1: eslint: not found\n",
        ),
        // Something said so, and the script went on to fail otherwise.
        (1, "sh: 1: tput: not found\n3 problems\n"),
        (
            2,
            "3 of them failed\nsh: 1: notify-send: not found\nmake: *** [test] Error 1\n",
        ),
        (1, "open x.txt: No such file or directory\n"),
        (
            2,
            "make: x.mk: No such file or directory\nmake: *** No rule to make target 'x.mk'.  Stop.\n",
        ),
        (2, "make: *** No rule to make target 'lint'.  Stop.\n"),
        (1, "ModuleNotFoundError: No module named 'requests'\n"),
        (1, "404 not found\n"),
        (126, "sh: 1: ./x: Permission denied\n"),
    ] {
        assert_eq!(of("test", code, text), Outcome::Failed, "{text}");
    }
    // One line, for the window it stands in.
    let text = format!("sh: 1: \u{1b}[31mx{}: not found\n", "y".repeat(500));
    let Outcome::NotRun(why) = of("test", 127, &text) else {
        panic!("it failed");
    };
    assert!(
        !why.contains('\u{1b}') && why.chars().count() < 250,
        "{why}"
    );
}

/// A step that failed with these names and this output.
fn failed(names: &[&str], named: bool, output: &str) -> Done {
    Done {
        outcome: Outcome::Failed,
        exit: Some(1),
        failing: names.iter().map(|n| (*n).to_owned()).collect(),
        named,
        tail: output.lines().map(str::to_owned).collect(),
        print: print(output),
        ..Done::not_run(&step("test", "make test"), "")
    }
}

fn is(outcome: Outcome) -> Done {
    Done {
        outcome,
        seconds: 900.0,
        ..failed(&[], false, "")
    }
}

/// The rows of the table that decides whether a task goes back to its
/// author.
#[test]
fn whose_fault_a_failure_is() {
    let bad = |new: &[&str], before: &[&str]| Verdict::Failed {
        new: new.iter().map(|n| (*n).to_owned()).collect(),
        before: before.iter().map(|n| (*n).to_owned()).collect(),
    };
    let passed = is(Outcome::Passed);
    let a = failed(&["a"], true, "a broke");
    assert_eq!(judge(Some(&a), &passed), Verdict::Passed);
    // It passed before: whatever keeps it from passing now, the change did.
    let missing = Outcome::NotRun("a program is missing: sh: 1: x: not found".into());
    let idle = Outcome::NotRun("make did nothing: a file or folder has its name".into());
    let gone = Outcome::NotRun(format!("{NO_FOLDER}: web"));
    let offline = failed(&[], false, "Could not resolve host: index.crates.io");
    let lost = [
        is(Outcome::NoTests),
        is(Outcome::TimedOut),
        is(missing),
        is(idle),
        is(gone),
        offline,
    ];
    for now in &lost {
        assert_eq!(judge(Some(&passed), now), bad(&[], &[]), "{now:?}");
        for base in [None, Some(&a), Some(now)] {
            let v = judge(base, now);
            let known = matches!(v, Verdict::NoTests | Verdict::NotRun(_));
            // (Tests with a name ran before, and need no network.)
            let named = now.outcome == Outcome::Failed && base == Some(&a);
            assert!(known || named, "{base:?} {now:?}: {v:?}");
        }
    }
    assert_eq!(judge(None, &is(Outcome::NoTests)), Verdict::NoTests);
    // But not that the sandbox does not start, nor that somebody stopped it.
    for now in [
        Outcome::Stopped,
        Outcome::NotRun("the sandbox does not start: x".into()),
        Outcome::NotRun("no sandbox here (x)".into()),
    ] {
        let v = judge(Some(&passed), &is(now));
        assert!(matches!(v, Verdict::NotRun(_)), "{v:?}");
    }
    // Another command's pass says nothing.
    let other = Done {
        command: "make all".into(),
        ..passed.clone()
    };
    let v = judge(Some(&other), &is(Outcome::TimedOut));
    assert!(matches!(v, Verdict::NotRun(_)), "{v:?}");
    // It passed before, or nobody knows.
    assert_eq!(judge(Some(&passed), &a), bad(&["a"], &[]));
    assert_eq!(judge(None, &a), bad(&["a"], &[]));
    let build = failed(&[], false, "src/a.rs:3: unknown name `x`");
    assert_eq!(judge(Some(&passed), &build), bad(&[], &[]));
    // Failed before with names: only new ones are the change's fault.
    let ab = failed(&["a", "b"], true, "a and b broke");
    assert_eq!(judge(Some(&a), &a), Verdict::FailedBefore);
    assert_eq!(
        judge(Some(&ab), &a),
        Verdict::FailedBefore,
        "one is repaired"
    );
    assert_eq!(judge(Some(&a), &ab), bad(&["b"], &["a"]));
    // The build broke, so no test ran: worse than one that failed.
    assert_eq!(judge(Some(&a), &build), bad(&[], &["a"]));
    // The list is not whole: another failure can hide behind the same name.
    let some = failed(&["a"], false, "a broke, and more");
    assert_eq!(judge(Some(&a), &some), bad(&[], &["a"]));
    assert_eq!(judge(Some(&some), &some), Verdict::FailedBefore, "the same");
    // No names on both sides: the output tells.
    let lint = |text: &str| failed(&[], false, text);
    let one = "src/a.rs:3:1: unused `x`\nerror: 1 found in 0.31s";
    let moved = "src/a.rs:17:4: unused `x`\nerror: 1 found in 1.20s";
    let two = "src/a.rs:3:1: unused `x`\nsrc/b.rs:9:1: unused `x`\nerror: 2 found in 0.31s";
    assert_eq!(judge(Some(&lint(one)), &lint(moved)), Verdict::FailedBefore);
    assert_eq!(judge(Some(&lint(one)), &lint(two)), bad(&[], &[]));
    // It did not even build before.
    assert_eq!(judge(Some(&build), &a), bad(&["a"], &[]));
    // Of another command nothing can be said.
    let other = Done {
        command: "make all".into(),
        ..a.clone()
    };
    assert_eq!(judge(Some(&other), &a), bad(&["a"], &[]));
}

#[test]
fn what_could_not_run_is_no_failure_and_no_pass() {
    let why = |now: &Done, base: Option<&Done>| match judge(base, now) {
        Verdict::NotRun(why) => why,
        other => panic!("{other:?}"),
    };
    assert_eq!(
        why(&is(Outcome::NotRun("no sandbox".into())), None),
        "no sandbox"
    );
    assert!(why(&is(Outcome::TimedOut), None).contains("longer than 15 minutes"));
    assert!(why(&is(Outcome::Stopped), None).contains("stopped"));
    let offline = "download of config.json failed\n  [6] Could not resolve hostname (Could not resolve host: index.crates.io)";
    assert!(why(&failed(&[], false, offline), None).contains("index.crates.io"));
    // A test with a name is one that ran.
    assert!(matches!(
        judge(None, &failed(&["a"], true, offline)),
        Verdict::Failed { .. }
    ));
    // Not for want of anything else.
    for text in ["Read-only file system", ""] {
        assert!(matches!(
            judge(None, &failed(&[], false, text)),
            Verdict::Failed { .. }
        ));
    }
    // Tools ask for news and go on without: then the rest counts.
    for wrong in [
        "src/a.ts(3,5): error TS2322: no",
        "src/a.ts:3:5 - error TS2322: no",
        "/x/src/a.js\n  3:5  error  'x' is not defined  no-undef",
        "error: unused variable: `x`\n --> src/a.rs:3:5",
        "a.c:3:5: error: unknown type name",
    ] {
        let text = format!("update check: getaddrinfo EAI_AGAIN registry\n{wrong}");
        assert!(
            matches!(
                judge(None, &failed(&[], false, &text)),
                Verdict::Failed { .. }
            ),
            "{wrong}"
        );
    }
    let go = "a.go:4:2: x.com/y@v1: dial tcp: lookup x.com: Temporary failure in name resolution";
    assert!(why(&failed(&[], false, go), None).contains("x.com"));
    // It never ran: nobody knows more now than before.
    let online = failed(&[], false, "npm error EAI_AGAIN registry");
    let base = failed(&[], false, offline);
    assert!(why(&online, Some(&base)).contains("network"));
    // The tests ran before, so they need no network.
    let a = failed(&["a"], true, "");
    assert!(matches!(
        judge(Some(&a), &failed(&[], false, offline)),
        Verdict::Failed { .. }
    ));
}

#[test]
fn the_same_failure_in_another_checkout_has_the_same_print() {
    let a = "   Compiling x v0.1.0 (/home/me/proj)\nerror[E0425]: no `y` in scope\n --> /home/me/proj/src/a.rs:5:9\nother\nTook 1.2s, id 0a1b2c3d4e";
    let b = "error[E0425]: no `y` in scope\n --> /data/worktrees/t1/src/a.rs:71:13\nTook 340 ms, id ffeeddccbb\nother";
    assert_eq!(print(a), print(b));
    assert_ne!(print(a), print(&a.replace("a.rs", "b.rs")));
    assert_ne!(print(a), print(&format!("{a}\nother")), "once more counts");
    // Numbers in a name are the name.
    assert_ne!(print("no `x1` in scope"), print("no `x2` in scope"));
    assert_ne!(print("a.ts(3,5): TS2322"), print("a.ts(3,5): TS2345"));
    assert_eq!(
        print("2026-12-26T05:03:11.5Z <T at 0x7f3a12>, 12 of 30"),
        print("2026-12-27T06:13:11Z <T at 0x7f19ce>, 9 of 31")
    );
    // A path from the project's own folder says which file it is.
    assert_ne!(print("src/a.rs:1: x"), print("lib/a.rs:1: x"));
}

fn record(code: &str, outcome: Outcome) -> Record {
    Record {
        code: code.into(),
        commit: "c".into(),
        at: 1,
        by: "you".into(),
        steps: vec![is(outcome)],
        ..Record::default()
    }
}

/// `test` in `dir`, or another check.
fn done_in(dir: &str, name: &str, outcome: Outcome) -> Done {
    Done {
        step: name.into(),
        dir: dir.into(),
        ..is(outcome)
    }
}

/// What came of the checks, and what is left, by their labels.
fn known(r: &Records, code: &str) -> (Vec<String>, Vec<String>) {
    let r = r.for_code(code).expect("a record");
    let one = |d: &Done| format!("{} {}", d.label(), d.outcome.word());
    (r.steps.iter().map(one).collect(), r.later)
}

/// A run of less, of another project in the checkout, or one that was
/// stopped does not take a failure of this very code away.
#[test]
fn a_smaller_run_hides_no_failure() {
    use Outcome::{Failed, NoTests, NotRun, Passed, Stopped, TimedOut};
    let state = tempfile::tempdir().expect("tempdir");
    let r = Records::new(state.path(), Path::new("/p/a"));
    let put = |at: i64, steps: &[(&str, &str, Outcome)], later: &[&str]| {
        let steps = steps.iter();
        let record = Record {
            code: "c".into(),
            at,
            steps: steps.map(|(d, n, o)| done_in(d, n, o.clone())).collect(),
            later: later.iter().map(|l| (*l).to_owned()).collect(),
            ..Record::default()
        };
        r.put(record).expect("put");
    };
    put(1, &[("", "check", Passed)], &["test"]);
    assert_eq!(known(&r, "c").1, ["test"], "it did not run yet");
    put(2, &[("", "check", Passed), ("", "test", Failed)], &[]);
    put(3, &[("", "check", Passed)], &["test"]);
    let all = ["check passed", "test failed"];
    assert_eq!(known(&r, "c"), (all.map(str::to_owned).to_vec(), vec![]));
    // Another project's, with its own `test`.
    put(4, &[("docs", "test", Passed)], &[]);
    // Stopped: nothing new is known, not even when.
    let before = r.for_code("c");
    put(
        5,
        &[("", "test", Stopped), ("docs", "test", NotRun("x".into()))],
        &[],
    );
    assert_eq!(r.for_code("c"), before);
    let says = known(&r, "c").0;
    assert_eq!(says, ["check passed", "test failed", "test in docs passed"]);
    // What says something counts, the last one.
    for last in [TimedOut, NoTests, Passed] {
        let word = format!("test {}", last.word());
        put(6, &[("", "test", last)], &[]);
        assert_eq!(known(&r, "c").0[1], word);
    }
    assert!(r.for_code("c").is_some_and(|r| r.passed() && r.at == 6));
    // However often a part of it runs.
    put(7, &[("", "test", Failed)], &[]);
    for i in 0..60 {
        put(8 + i, &[("", "check", Passed)], &["test"]);
    }
    assert_eq!(known(&r, "c").0[1], "test failed");
    assert_eq!(r.list().len(), 1);
    // Of one that was stopped at once, there is nothing else to say.
    let r = Records::new(state.path(), Path::new("/p/b"));
    let mut stopped = record("c", Stopped);
    stopped.later = vec!["build".into()];
    r.put(stopped).expect("put");
    assert_eq!(known(&r, "c").0, ["test stopped"]);
}

/// What a comparison said is about the code, not about one run of it; the
/// remark about the checks is about the run whose results are shown.
#[test]
fn what_was_said_of_a_result_stays_with_it() {
    let state = tempfile::tempdir().expect("tempdir");
    let r = Records::new(state.path(), Path::new("/p/a"));
    let run = |names: &[&str], changed: bool| Record {
        steps: names
            .iter()
            .map(|n| done_in("web", n, Outcome::Failed))
            .collect(),
        changed_check: changed,
        ..record("c", Outcome::Passed)
    };
    let mut first = run(&["lint", "test"], true);
    first.compared = vec![Compared {
        step: "test".into(),
        before: vec!["old".into()],
        ..Compared::default()
    }];
    r.put(first).expect("put");
    r.put(run(&["test"], false)).expect("put");
    let now = r.for_code("c").expect("there");
    let test = now.steps.iter().find(|d| d.step == "test").expect("there");
    let compared = now.compared(test).expect("compared");
    assert_eq!(
        (compared.step.as_str(), &compared.before[..]),
        ("test in web", &["old".to_owned()][..])
    );
    assert!(now.changed_check, "lint is of the first run");
    // Of another failure on the same code nothing was said: a test that
    // fails now and then, or what comes after a program was installed.
    let mut other = run(&["test"], false);
    other.steps[0].failing = vec!["another".into()];
    r.put(other).expect("put");
    let now = r.for_code("c").expect("there");
    assert!(now.compared.is_empty(), "{now:?}");
    r.put(run(&["lint", "test"], false)).expect("put");
    assert!(!r.for_code("c").expect("there").changed_check);
}

/// A program that was there before the work, and is not now, is a failure:
/// who stops the next run learns nothing else.
#[test]
fn a_missing_program_that_counts_is_not_forgotten() {
    let state = tempfile::tempdir().expect("tempdir");
    let r = Records::new(state.path(), Path::new("/p/a"));
    let missing = Outcome::NotRun(format!("{MISSING}: sh: 1: x: not found"));
    let mut first = record("c", missing.clone());
    first.changed_check = true;
    first.compared = vec![Compared {
        step: "test".into(),
        ..Compared::default()
    }];
    r.put(first).expect("put");
    let before = r.for_code("c");
    r.put(record("c", Outcome::Stopped)).expect("put");
    assert_eq!(r.for_code("c"), before);
    // Nobody compared it: the last one counts.
    r.put(record("d", missing)).expect("put");
    r.put(record("d", Outcome::Stopped)).expect("put");
    assert_eq!(known(&r, "d").0, ["test stopped"]);
}

/// A pass is for exactly the code that was checked.
#[test]
fn records_are_for_one_state_of_the_code() {
    let state = tempfile::tempdir().expect("tempdir");
    let (a, b) = (Path::new("/p/a"), Path::new("/p/b"));
    let r = Records::new(state.path(), a);
    assert_eq!((r.latest(), r.running()), (None, None));
    r.put(record("one", Outcome::Failed)).expect("put");
    r.put(record("one", Outcome::Passed)).expect("put");
    r.put(record("two", Outcome::NotRun("x".into())))
        .expect("put");
    assert!(r.for_code("one").is_some_and(|r| r.passed()), "the latest");
    assert!(r.for_code("two").is_some_and(|r| !r.passed()));
    assert_eq!(r.for_code("three"), None);
    assert_eq!(r.latest().map(|r| r.code), Some("two".into()));
    assert_eq!(Records::new(state.path(), b).latest(), None);
    // Without the code it would be taken for whatever is there.
    assert!(r.put(record("", Outcome::Passed)).is_err());
    assert_eq!(r.for_code(""), None);
    for i in 0..KEPT + 5 {
        r.put(record(&format!("n{i}"), Outcome::Passed))
            .expect("put");
    }
    assert_eq!(r.list().len(), KEPT);
    assert_eq!(r.for_code("one"), None);
    // One that cannot be read has none, and the next is saved over it.
    std::fs::write(&r.file, "{ broken").expect("write");
    assert_eq!(r.latest(), None);
    r.put(record("x", Outcome::Passed)).expect("put");
    assert_eq!(r.list().len(), 1);
}

/// A file too large to be read again would have none of them.
#[test]
fn records_with_long_lines_are_still_read() {
    let state = tempfile::tempdir().expect("tempdir");
    let r = Records::new(state.path(), Path::new("/p/a"));
    let mut long = record("", Outcome::Failed);
    long.steps[0].tail = vec!["x".repeat(16 * 1024); TAIL];
    long.steps = vec![long.steps.remove(0); 5];
    for i in 0..7 {
        let code = format!("n{i}");
        long.code.clone_from(&code);
        r.put(long.clone()).expect("put");
        assert!(r.for_code(&code).is_some(), "{code}");
    }
    assert!(r.list().len() > 1);
}

#[test]
fn only_one_run_at_a_time_in_a_checkout() {
    let state = tempfile::tempdir().expect("tempdir");
    let r = Records::new(state.path(), Path::new("/p/a"));
    let held = r.begin().expect("begin").expect("free");
    assert!(r.running().is_some_and(|since| since > 1_600_000_000_000));
    assert!(r.begin().expect("begin").is_none());
    let other = Records::new(state.path(), Path::new("/p/b"));
    assert!(other.begin().expect("begin").is_some());
    drop(held);
    assert_eq!(r.running(), None);
    assert!(r.begin().expect("begin").is_some());
}

#[test]
fn a_run_with_something_left_out_is_no_pass() {
    let done = |all: &[Outcome]| passed(&all.iter().cloned().map(is).collect::<Vec<_>>());
    assert!(done(&[Outcome::Passed, Outcome::Passed]));
    assert!(!done(&[]));
    for bad in [
        // An agent can delete the tests that fail.
        Outcome::NoTests,
        Outcome::Failed,
        Outcome::TimedOut,
        Outcome::Stopped,
        Outcome::NotRun("x".into()),
    ] {
        assert!(!done(&[Outcome::Passed, bad.clone()]), "{bad:?}");
    }
}

/// A repository with these files in its first commit.
fn committed(files: &[(&str, &str)]) -> (tempfile::TempDir, Own) {
    let dir = project(files);
    let top = dir.path();
    let git = |args: &[&str]| worktrees::git(top, args).expect("git");
    git(&["init", "-q"]);
    git(&["config", "user.name", "Fixture"]);
    git(&["config", "user.email", "fixture@example.com"]);
    git(&["add", "-A"]);
    git(&["commit", "-q", "-m", "x"]);
    let own = Own::find(top).expect("own");
    (dir, own)
}

/// An agent can make the check pass by changing the check.
#[test]
fn a_check_that_was_changed_is_told() {
    let (dir, own) = committed(&[
        ("web/package.json", PACKAGE),
        ("Makefile", "lint:\n\t./lint\n"),
        ("Cargo.toml", "[package]\nname = \"x\"\n"),
    ]);
    let top = dir.path();
    let web = find(top, Path::new("web"), true);
    let here = find(top, Path::new(""), true);
    let changed = |c: &Checks| changed_since(&own, "HEAD", &c.each);
    assert!(changed(&web).is_empty() && changed(&here).is_empty());
    // Something else in the same files.
    let more = PACKAGE.replacen('{', "{\"version\": \"2\", ", 1);
    write(top, "web/package.json", &more);
    write(top, "Cargo.toml", "[package]\nname = \"y\"\n");
    assert!(changed(&web).is_empty() && changed(&here).is_empty());
    write(top, "web/package.json", &more.replace("vitest", "true"));
    assert_eq!(changed(&web), ["typecheck", "lint", "test"]);
    write(top, "Makefile", "lint:\n\ttrue\n");
    assert_eq!(changed(&here), ["lint"]);
    std::fs::remove_file(top.join("Makefile")).expect("remove");
    assert_eq!(changed(&here), ["lint"]);
}

/// Without the file that names them the language's own command stands in
/// their place, and nothing in its file has changed.
#[test]
fn checks_that_are_gone_are_told() {
    let make = "lint:\n\t./lint\ntest:\n\t./test\n";
    let (dir, own) = committed(&[
        ("Makefile", make),
        ("requirements.txt", "x\n"),
        ("web/package.json", PACKAGE),
        ("web/src/a.ts", ""),
        ("run/main.lua", ""),
        ("py/pytest.ini", "[pytest]\n"),
        ("py/main.py", ""),
        ("own/termos.toml", "[tasks]\nlint = \"x\"\n"),
        ("own/go.mod", ""),
    ]);
    let top = dir.path();
    let gone_as = |project: &str, trusted: bool| {
        let project = Path::new(project);
        let now = find(top, project, trusted);
        gone_since(&own, "HEAD", project, trusted, &now)
    };
    let gone = |project: &str| gone_as(project, true);
    for project in ["", "web", "web/src", "run", "own", "py"] {
        assert!(gone(project).is_empty(), "{project}: {:?}", gone(project));
    }
    let removed = |file: &str| std::fs::remove_file(top.join(file)).expect("remove");
    removed("Makefile");
    let now = find(top, Path::new(""), true);
    assert_eq!(now.each.len(), 1, "the language's: {now:?}");
    assert!(changed_since(&own, "HEAD", &now.each).is_empty());
    assert_eq!(gone(""), ["lint", "test"]);
    // One of them is left, in the same file.
    write(top, "Makefile", "test:\n\t./test\n");
    assert_eq!(gone(""), ["lint"]);
    // A folder with its name takes a target away.
    write(top, "Makefile", make);
    std::fs::create_dir(top.join("test")).expect("mkdir");
    assert_eq!(gone(""), ["test"]);
    std::fs::remove_dir(top.join("test")).expect("remove");
    // Its tests run with unittest now, which does not know pytest's.
    removed("py/pytest.ini");
    assert_eq!(gone("py"), ["test"]);
    // The nearest project is another one now.
    removed("web/package.json");
    assert_eq!(gone("web/src"), ["typecheck", "lint", "test"]);
    removed("own/termos.toml");
    assert_eq!(gone_as("own", true), ["lint"]);
    assert!(gone_as("own", false).is_empty(), "nobody trusted it");
    assert!(gone_since(&own, "", Path::new("web"), true, &Checks::default()).is_empty());
}

/// Whoever switched the undo off wants no copies of their files kept.
#[test]
fn telling_which_code_it_is_leaves_nothing_behind() {
    let (dir, _) = committed(&[("a.txt", "one\n")]);
    let state = tempfile::tempdir().expect("tempdir");
    write(dir.path(), "notes.txt", "canary\n");
    let mut glance = Glance::new();
    let mut code = || {
        code_with(state.path(), dir.path(), &mut glance)
            .expect("an id")
            .0
    };
    let one = code();
    assert_eq!(code(), one);
    assert_eq!(
        code_of(state.path(), dir.path()).map(|c| c.0),
        Some(one.clone())
    );
    write(dir.path(), "notes.txt", "more\n");
    assert_ne!(code(), one);
    assert!(!dir.path().join(".git/termos").exists());
    assert!(!state.path().join("turns").exists());
}
