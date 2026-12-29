# Taking back an agent's turn

TermOS keeps the files of a project as they are when an agent gets a prompt,
and again when it is done. So a turn that went wrong, or one of its files, can
be taken back, also when the agent ran `rm` or never told you what it wrote.

Open the window with `C-b U`, "Take back a turn" in the menu, or `U` in the
[review](review.md). It shows the git folder of the pane you are in.

```
 api   4 turns, kept for 7 days
 [Take back this turn] [Review the last turn]
 14:32 claude  3 files +40 -2  Fix the login   │ M src/login.rs        +12 -1
 14:20 codex   1 file +3 -0  Add a flag        │ A src/token.rs        +28 -0
 13:58 undo  2 files +9 -31                    │ D tests/old_login.rs   +0 -1
 …
 Not kept: files git ignores, files outside this folder, databases, what a …
 ↑↓ move · Enter files, then the diff · u take back · R review the last turn …
```

- `↑` `↓` select a turn, Enter goes to its files, and Enter again shows what
  the turn did to one.
- `u` takes back the turn, or in the list of files that one file. TermOS first
  says what will happen to each file, and does it only after your `y`.
- `R` opens the review of everything since the last turn began.

## What happens to your files

- **What is there now is kept first.** The undo is a turn of its own, at the
  top of the list: `u` there brings everything back.
- **A file that is still as the turn left it** becomes what it was before. One
  the turn made is deleted, one it deleted comes back.
- **A file that changed since,** by you or another agent, loses only the lines
  of this turn, when the two do not touch. Otherwise it stays as it is and the
  window says so. `a` takes those back too.
- **A file TermOS has not kept is never written over or deleted:** one that
  git ignores by now, that is too large, or that cannot be read.
- **Commits stay.** An agent's commit is not taken back, only the files are as
  before.
- **Your staged changes** stay as they are.

## Which turns

Those of Claude Code, Codex and Gemini CLI in a TermOS window, through their
hooks ([attention.md](attention.md)), and of TermOS's own agent. The folder
has to be a git repository; without a commit yet is fine.

- **Two agents in one folder:** what one did cannot be told from what the
  other did meanwhile. Both turns are marked, and each lists the changes of
  both. Give each a [worktree](worktrees.md) to keep them apart. The same when
  one agent starts another in its own window.
- **An agent that goes on by itself:** when a command it left in the
  background ends and wakes it, that is a turn too. When it works on after it
  said that it was done (a hook of yours sent it back to work, say), that is
  added to its last turn as soon as it says so once more.
- **The end of a turn can be missing:** the CLI crashed, its window was
  closed, a hook was not trusted yet. Then the turn ends at the next prompt in
  this folder, or when you open the window or the list.
- **Where the end is not certain,** in both cases above, what you edited
  yourself around it is in the turn too. The window says so.
- **The harness** needs none of this where its tasks work in worktrees of
  their own ([harness.md](harness.md#worktrees)). With `worktrees = false`
  they work in your folder, and what they change cannot be taken back.

## What is not kept

- **Files that git ignores,** such as `.env`, `node_modules` and build
  results.
- **Files outside the folder,** databases, containers, and anything a command
  did on another computer.
- **Files over 8 MB,** new files beyond the first 5,000 or 128 MB, and
  repositories inside the folder. The turn names them. With git's setting
  `status.showUntrackedFiles = no`, new files are not kept at all.
- **Files that git keeps in another form** (Git LFS, filters, other line
  ends), beyond 128 MB of them: TermOS has to copy these whole. The smallest
  are kept, and the turn names the others.
- **A folder too large to be read in about two seconds** when a prompt is
  sent. Agents wait for this, so it has a limit. The first time takes longest;
  what was read counts for the next time. (60,000 files need about two seconds
  at first and a twentieth of one afterwards.) Where even the list of files
  takes longer, as with a million new files that git does not ignore, TermOS
  leaves the folder alone for an hour before it tries again.

When the files could not be kept at a prompt or at the end of a turn, the
window and `termos undo --list` say why, until it works again. The server's
log has it too.

## Where, and for how long

In the repository's own `.git` folder (`.git/termos`), readable only by you,
where git's own commands do not find it: it is in no branch, log, clone or
push. Who deletes `.git` deletes it too. The list of turns is in TermOS's
state folder; it has names of files, no prompts and no answers.

What git's filters hide in a commit is kept as it is in the folder: with
git-crypt or a filter for secrets, those files are readable in `.git/termos`.

Turns go after 7 days, or when there are more than 100 for a folder or 1 GB
for a repository. TermOS sees to that in the background, for every repository
it keeps something of: when it starts, and at most once an hour when an agent
is done.

```toml
[agents]
undo = true        # false keeps nothing new
undo-days = 7
```

Switching `undo` off does not delete what is there: that goes after
`undo-days`, as before. `termos undo --forget-all` deletes it at once. A turn
that is under way then is still kept to its end.

In a [sandboxed window](agents.md#in-the-sandbox) nothing is kept: there an agent cannot
write to `.git`, and neither can TermOS's part inside.

## In a shell

```bash
termos undo --list          # the turns kept for this folder
termos undo                 # take back the last one, after asking
termos undo 3 --file src/login.rs     # also ../login.rs, or its full path
termos undo --forget-all    # delete everything kept for this repository
```

`--changed-since` also takes back files that changed since, `--yes` does not
ask, `--list --json` is for scripts.
