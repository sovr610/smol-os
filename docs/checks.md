# Checking the code

An agent says that the tests pass. `termos check` finds out: TermOS runs the
project's own tests, linter and type check, in a sandbox, and remembers for
exactly which code they passed.

```sh
termos check              # the project in this folder
termos check web          # the one in web
termos check --all        # also what runs only at the end of a plan
termos check --json       # one JSON object, for scripts
termos check --no-sandbox # without the sandbox, this time
```

```
termos: checking /home/you/web: lint, test
termos: in the sandbox: they write in this checkout only, and have no internet

▶ npm run lint
✓ lint passed (3.2 s)

▶ npm run test
…
✗ test failed: exit status 1 (8.4 s)
    src/login.test.ts > login > checks the password
  its whole output: /home/you/.local/state/termos/runs/k7w2p9ab.log

✗ failed: test
```

Ctrl-C stops them, with everything they started. One check may take 15
minutes (`[harness] check-minutes`). Only one run at a time works in a checkout.

They also run from the [review window](review.md#checks) (`x`), and the
[harness](harness.md#checks) runs them on each task before it is merged.
`termos worktree status` names what is known of the code there, and merging or
opening a pull request says when it fails.

**The exit status** is 0 when every check that ran passed, 1 when one failed, and
3 when nothing was checked, or not all of it: no checks, no tests, no sandbox, a
missing program, a time limit, Ctrl-C.

## Which tasks are the checks

The tasks are those of `termos task`
([languages.md](languages.md#build-run-and-test)): from `termos.toml`, mise, a
justfile, a Makefile, `package.json`, or what the language's own tools do.
These names count:

| The project has | After each task of a plan, and `termos check` | Once at the end, and `--all` |
| --- | --- | --- |
| a task `check` | `check`, `lint` | `test` |
| no `check` | `typecheck`, `lint`, `test` | |
| none of these | `build` | |

- `type-check`, `clippy` and `tests` stand for `typecheck`, `lint` and `test`.
- In a folder below the repository's top it is the nearest project's checks,
  and they run in that project's folder.
- What is left for `--all` is named: "test not run".

**Nothing passes that did not run.** TermOS never says "passed" of

- a project with none of these tasks;
- a test run that finds no tests, whatever the linter says, also when it is told
  to pass without any (`--passWithNoTests`) or to skip them;
- a `make test` that makes nothing, because a file or folder has the name of the
  target (`.PHONY: test` in the Makefile helps);
- a check whose program is not there, such as `eslint` in a worktree without
  `node_modules`. That is no failure either: "did not run: a program is missing".

**The language's own test commands** are a little different here, so that they
say all there is to say:

- `cargo test` runs with `--no-fail-fast`: every crate's failures are seen.
- CMake builds first, in `build`, and then runs `ctest`. Alone that would test
  the program that was built last. Have git ignore `build`, or the check changes
  the code it is about, and its result cannot be kept.
- Maven runs without `-q`, with which it does not say that there are no tests.

To choose them yourself, name them in the project's `termos.toml`:

```toml
[tasks]
check = "npm run typecheck && npm run lint"
test = "npm run test -- --run"
```

These are the project's own commands, so TermOS asks once whether you trust
them ([trust.md](trust.md)). Without that they are left out.

## What the sandbox lets them do

The checks run the project's code, with tests an agent may have written a
minute ago. They run in the [sandbox](agents.md#the-sandbox) agents' commands
run in, with one difference: they have a network of their own. ([What is protected on your
system](sandbox.md), in a minute.)

- **Files:** they write in the checkout, but not in its `.git`, in a `/tmp`
  of their own, and in a cache folder that is deleted afterwards. They read the
  rest of the system, but not your keys, sign-ins and what TermOS keeps
  ([the list](agents.md#the-sandbox)).
- **Maven's `~/.m2/settings.xml`** is readable: without it Maven does not find
  what it has downloaded from a company's own server. A password is better kept in
  a variable that it names (`${env.MAVEN_PASSWORD}`): checks do not get those.
- **Files git ignores** are in the checkout too. A test can change your `.env`
  or a local database there. A [worktree](worktrees.md) has its own.
- **A home folder kept in git** is no checkout here, or the checks could change
  your `~/.bashrc`: of a project in it they write in the project's folder only,
  and checks of the home folder itself do not run.
- **Network:** a test can start a server and connect to it on `127.0.0.1`. It
  finds only itself there: not the internet, not the servers on your computer,
  and not Docker. ([macOS](#on-macos) has only one `127.0.0.1`.)
- **Nothing stays:** what they started ends with them.
- **Profilers** (`perf`, `rr`), containers and other sandboxes
  [do not work in it](agents.md#the-sandbox). A check that needs one needs
  `--no-sandbox`.
- **Variables:** `CI=true`, `LANGUAGE=en` (TermOS reads what they say), and none
  that look like a secret.

**What has to be there before,** as nothing can be downloaded: the dependencies.
Run `npm install`, `cargo fetch`, `go mod download`, `uv sync` or your build once
yourself. A check that needs the network fails, and its output says why.

**bubblewrap itself** is taken from your `PATH`, but not from a folder in a git
checkout, one below the folder you are in, or one without its full path. With a
virtual environment or `node_modules/.bin` on the `PATH`, an agent's command could
have put a `bwrap` there that is none.

**Cargo** always builds in the project's own `target` folder, also when your
settings name another. In a folder that two checkouts share, cargo can run the
other one's test program, and a broken test passes. Where git does not ignore
`target`, the build goes to the cache folder.

**Gradle** reads the dependencies and the Gradle versions you have downloaded.

### On macOS

The sandbox is [Seatbelt](agents.md#on-macos). It differs in this:

- **There is only one `127.0.0.1`,** the Mac's. The ports of the servers that run when a
  check begins are closed to it: a database there could start programs for it, outside the
  sandbox. A server that starts later is in reach until the check ends, so start none
  that does what it is told. The internet is not in reach, nor are Docker and what else
  listens on a Unix socket; a test that makes a Unix socket of its own fails.
- **There is no `/tmp` of their own.** `$TMPDIR` is a folder of the project's for
  this, and it stays for the next run.
- **What a test starts and lets go of** can go on after it, in the sandbox.

### On Windows

The sandbox is an AppContainer:

- **Network:** a test can start a server and connect to it on `127.0.0.1`. It does not
  reach the servers outside, nor the internet.
- **One sandbox for all projects:** the tests can also change projects in which an agent
  or checks ran before ([more](agents.md#what-stays-open-on-windows)).
- **node** works only in part in there ([more](agents.md#on-windows)): its test runners can
  fail or hang. Such checks need `--no-sandbox`.
- It does not reach what Gradle, Maven and .NET keep in your user folder
  (`~/.gradle`, `~/.m2`, `~/.nuget`), and nothing can be downloaded. Their checks
  fail there, and need `--no-sandbox`.

## Without a sandbox

On Linux the sandbox needs bubblewrap, and a system that lets it
start ([agents.md](agents.md#the-sandbox)). Landlock alone is not enough, as it
hides nothing. On macOS there is none where TermOS runs in a sandbox itself, or where
a new macOS does not keep to the rules any more. TermOS then asks once for each project:

```
There is no sandbox here: bubblewrap is not installed.
The checks of /home/you/web (`npm run lint`, `npm run test`) run its code, also
tests an agent has just written, as you: with your files, keys and network.
Run them without a sandbox, here and from now on? [y/N]
```

- **No, or no answer:** nothing runs. The work counts as not checked, never as
  passed. After a no, `termos trust --forget` makes TermOS ask again.
- **Yes** holds for the project and its worktrees, whatever its checks are by
  then. `termos trust` shows it, and `termos trust --no` takes it back.
- **In a script** nobody is asked, and nothing runs. `--no-sandbox` is a yes for
  this one run, and nothing is kept.

`--no-sandbox` also leaves out a sandbox that is there, for checks that need
the internet or Docker.

## Up to date, and out of date

A result is kept for the code it was for: every file git knows or would add, as
it was when the checks began. The commit does not matter, so a pass is still one
after you commit.

- **Passed:** the code is exactly the one that was checked.
- **Out of date:** a file has changed since. Undo the change, and the result
  counts again.
- **Not kept:** when files change while the checks run, by an agent, by you or
  by the checks themselves, the result is shown but not kept. Nobody could say
  which code it was for.

**Several runs on the same code count together.** Of each check in each folder of
the repository the last one that says something counts. So a failed test stays
failed when only the linter runs after it, when the checks of another project in
the repository pass ("test in api failed"), or when you stop a run.

It does not notice changes in files git ignores, nor in what lies outside the
checkout: a new version of a compiler, another `node_modules`. Large files are
left out, and named; so are new files where git is set not to look at them
(`status.showUntrackedFiles`).

**When the checks themselves were changed** TermOS says that too: an agent can
make a test pass by changing the test script, by deleting the Makefile that names
it, or the `pytest.ini` without which another runner is used. They are compared
with

- the commit a [worktree](worktrees.md) started from;
- elsewhere the commit where your branch left the one it goes to, as in the
  [review](review.md#what-it-compares);
- on that branch itself the last commit.

So it is said also when an agent has committed the change on a branch. TermOS
looks into the files that name the tasks, not into scripts that these start.

What is known of a checkout's last 50 states is in
`~/.local/state/termos/checks/`: names of tests, and the last 40 lines of each
output, masked as in [the runs](agents.md#whole-outputs). Only you can read them.
Nothing is left in the repository.
