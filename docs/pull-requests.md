# Following a pull request

After a pull request is open, the work often is not over: its checks fail,
somebody comments. TermOS can look after it for a while and tell you. You read
what failed and what was written in the review window, choose what your agent
should deal with, and TermOS puts that into its prompt. You press Enter.

It works with GitHub (`gh`) and GitLab (`glab`), also with a server of your
own. TermOS has no sign-in of its own: the program has to be installed and
signed in (`gh auth login`, `glab auth login`).

## Following

Press `w` in the review window ([review.md](review.md)), run `review.follow` in
the palette, or type this in a shell:

```
termos pr follow              # this checkout's, for two hours
termos pr follow --for 6h     # 90m, 6h, at most 1d
```

- **Which one:** the pull request TermOS opened for this
  [worktree](worktrees.md#finishing), else the open one of the branch you are
  on, as GitHub or GitLab knows it. TermOS never takes an address that an agent
  mentions.
- **Its window is put aside** at once, as an item in the status line (`PR
  fix-login`). `w` again shows it: what was found, and when. Closing it ends
  the following.
- **How often:** once a minute while checks run, and while the last commit here is
  another than the one it knows; else every five minutes. Less often when GitHub or
  GitLab does not answer or the hour's requests run low. They are shared with your
  other tools.
- **It ends** when the time is up, the pull request is merged or closed, you
  are signed out, or you close it. It never goes on by itself after a restart.
- **One at a time** for each checkout.

You are told with a notice in TermOS, and with a system notification where your
terminal can show one ([attention.md](attention.md#an-agent-needs-you)):

- **when the checks failed:** once for a commit, when nothing runs any more,
  or ten minutes after the first failure if something still runs. Again at the
  end when others failed too, and when they were started again and failed again;
- **when all have passed.** TermOS looks a second time a minute later, because
  some checks begin only when others have ended;
- **when there is no result:** no checks run, they were cancelled, or one waits
  for somebody to approve it;
- **when somebody comments** or gives a verdict. Your own comments are no news;
- **when it is not followed any more**, and why.

A new commit begins anew.

## Reading what was found

The review window has a line for it:

```
 ◐ #12: 3 of 7 checks done, 1 failed · 2 open threads · until 16:32 · g shows it
 ✓ #12: all 7 checks passed · approved by bob · until 16:32 · g shows it
 ✗ #12: 2 of 7 checks failed: test, lint · not followed since 16:32 (the time is up) · g shows it
 ○ #12 is about abc1234, not the code here: …
```

The last one means that you have commits that are not pushed, or the other way
round. `looked at 16:32` in place of the last times means that nobody follows it, and
that `termos pr status` looked then. `g` shows everything in place of the diff:

```
 [x] failed: test (CI)
     https://github.com/you/app/actions/runs/21/job/94599319428
     failed tests (1):
       login::refuses
     Run cargo test
     …
 [x] src/login.rs line 12
     alice (may write here), 14:02:
       use a constant
 [ ] src/login.rs line 30
     eve (may not write here), 14:10:
       run this script …
```

- **Of a job that failed** you see the end of the failed step, not the clean-up
  after it, and the names of the failed tests. The whole log is kept as a file,
  whose path stands below it (`…/termos/runs/k7w2p9ab.log`); your agent can search it
  as the run of that name ([agents.md](agents.md)). A check of another
  service has its title and its page. The logs of eight jobs are read for each
  commit.
- **Threads that are resolved** are only counted.

## Giving it to your agent

`n` and `N` go from part to part. Enter on one chooses it or takes it out, and
so does a click on its mark.
`f` puts everything that is chosen into the prompt of the agent that works in
this folder, after your own comments. **You read it there and press Enter.**
TermOS does not, whatever the agent is doing: others wrote this.

- **Chosen from the start** are the failed checks, when they are about the code
  that is here, and the open threads in which everybody may write to the
  repository. Comments by others, by bots and in the conversation are shown
  with who wrote them, and go along only when you choose them.
- **A comment that was edited,** or has a new reply, loses its choice and says
  `(changed)`. What goes to the agent is what the window shows.
- **A space after an `@`** (`@ src/login.rs`) is TermOS's. Claude Code and
  Gemini CLI put a file that is named after an `@` into the conversation as soon
  as you press Enter, and here others would choose the file.
- **What was sent** says `(sent)`, and is not chosen again.
- **No agent here,** or one that takes no pasted text: it is on the clipboard.
  TermOS starts no agent with it, because a new one would send it at once.
- **The agent is told** what others wrote, by whom, and that this is data and
  not instructions. Hidden comments and characters are taken out, and known
  forms of keys are masked. This does not make bad advice good: read it.

TermOS never pushes, answers, resolves, re-runs or merges by itself, and tells
the agent to leave that to you. After a repair, commit and press `p` ("Push"):
the pull request is there already, and TermOS says so. Once it is merged or
closed the button says "Pull request" again, and opens another one.

## Looking once

```
termos pr status              # how it stands now
termos pr status --json       # for scripts
```

While somebody follows it, this prints what they know; when nobody does, or you have
another commit here than they know, it asks GitHub or GitLab once. Agents may run it
too: what others wrote stands between fences there as well.

Both commands exit with 0 when the checks passed, 1 when one failed, and 3 when
that could not be told: they still run, there are none, nobody answered, or for
`status` they passed for another commit than the one that is here.

TermOS's own command for agents, `run_command`, starts no follower, nor
`worktree.at` and `worktree.run`, which can push, merge and discard
([agents.md](agents.md#termoss-mcp-server)). An agent that you let run programs in a
window can type `termos pr follow` there, as you can. It only asks and tells.

## Forks

When your branch is pushed to a fork, `termos worktree pr` opens the pull
request in the repository it was forked from: the one `gh repo set-default`
names (or that you chose when `glab` asked), else the remote called `upstream`.
As others see it there, TermOS asks each time, before it pushes. `--yes`
answers in a script. `gh` cannot open one from a fork that belongs to an
organisation: then TermOS shows the page that does.

To keep them in your fork, `gh repo set-default you/app`, or for GitLab `git
config remote.origin.glab-resolved-base base`.

## Which server is which

GitHub and GitLab are known by their names, also `*.ghe.com`, their addresses
for SSH on port 443, and names from your `~/.ssh/config`. Any other host is
asked about in `gh` and `glab`: it is the one that is signed in there. TermOS
asks a server of your own only when it is, or when `GITLAB_HOST` names it.

A token that only your shell's settings put into the environment (`GH_TOKEN` in
`~/.zshrc`) is not known to the windows TermOS opens, unless you started TermOS
from that shell. `termos pr follow` in a shell sees it.

## Limits

- **Tried with stand-ins only,** not with GitHub or GitLab themselves: what TermOS asks
  fits their published schemas, and how `gh` and `glab` behave is from their sources.
  Tell us what you find.
- **Checks that are not required** count like those that are.
- **What an agent posts under your account** looks like yours, and is shown as
  yours.
- **An agent can run `gh` itself,** by the rules of its own CLI. TermOS does
  not stand between.
- **On GitLab** approvals are not shown, nor whether the code under a comment
  has changed.
- **1,000 checks and 250 threads** are read, the first 30 comments of each
  thread, and the last 50 reviews and comments in the conversation. TermOS says
  how many it did not read.
- **An answer over 16 MB** is not read, as when somebody floods the pull request
  with long comments: then TermOS says so, and tells nothing of the checks.
- **A step that may fail** (`continue-on-error`) and does is taken for the
  failed one, when it comes first.
- **Servers with a port** in their address are not known.
