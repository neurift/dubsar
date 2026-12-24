# The modules of Dubsar

Dubsar is one Rust program without a runtime, a service or a model behind it. This guide says what every module is for, how it works, what it deliberately does not do, and where its limits are. Each file in `src/` also begins with a short comment that says the same in fewer words.

- [How a question is answered](#how-a-question-is-answered)
- [What is stored where](#what-is-stored-where)
- [Reading the project](#reading-the-project): `config`, `setup`, `index`, `parse`, `text`, `branches`, `history`
- [Finding things](#finding-things): `search`, `myelin`, `grep`, `show`
- [Knowing what depends on what](#knowing-what-depends-on-what): `exact`, `targets`, `background`, `impact`, `rename`
- [Working together](#working-together): `journal`, `proof`
- [Looking without a shell](#looking-without-a-shell): `reflex`
- [Ways in](#ways-in): `main`, `answer`, `session`, `server`, `mcp`, `connect`
- [For people](#for-people): `ui`, `app`, `usage`, `update`
- [Rules the code follows](#rules-the-code-follows)

The source is here to be read. Using it is free; changing, passing on or selling it is not allowed, see [LICENSE](../LICENSE).

## How a question is answered

```
 command line ─┐                         ┌─ server (index kept open) ─┐
 MCP tool ─────┼─► answer::Args ─► session                            ├─► index::refresh ─► search / show / uses / ...
 window ───────┘                         └─ this process itself ──────┘                          │
                                                                          notes, worktrees, learned paths are added
```

1. Every way in builds the same `Args`.
2. `session` asks the background server if the config allows one. If there is none, or it fails, the asking process does the work itself. The answer is the same.
3. `index::refresh` looks at what changed on disk and re-reads only those files.
4. The command runs. What other agents wrote about the files in the answer is added to it.
5. `usage` counts the question. If the agent opened a file after a question, `myelin` learns the way.

## What is stored where

| File | Content | Can it be deleted? |
|---|---|---|
| `NAME.db` | The index: files, sections, words, names, exact uses, commit messages | Yes, it is rebuilt |
| `NAME.journal.db` | Notes, recorded checks, learned words and paths | **No**, nothing can rebuild it |
| `NAME.usage.db` | Questions of the last 90 days, and what each agent has already seen from `run` | Yes, only counters and the memory of `run` are lost |

All three are ordinary SQLite files on your computer.

## Reading the project

### `config`

Reads `dubsar.toml`. Everything that is specific to a project is there, and nothing of it is in the code. Unknown settings are an error, so a typing mistake is noticed instead of ignored. See [Configure](../README.md#configure) for every setting.

### `setup`

`dubsar init`: writes a `dubsar.toml` that is enough to begin, for a directory that has none. It never overwrites one. The index goes into your user data directory and not into the project.

### `index`

The persistent index in one SQLite file.

- **No rebuild step.** Every command compares modification time and size of the files with what is stored, and re-reads the ones that differ.
- **Four parts with a version each.** When a new release changes one of them, only that part is rebuilt. A new parser does not throw away an analysis that took minutes.
- **Many processes at once.** Several may even create the database at the same moment. If another process is writing, the answer says that changes on disk may be missing from it.
- **A directory that is gone is reported** in every answer, and what was known about it is kept.
- Files over 1.5 MB are not indexed.

### `parse`

Splits files into sections: a function or type together with the comment above it, or the text below a heading. It also collects every definition, and on which lines each name is mentioned.

Rust and Python are read with tree-sitter, so comments and strings do not count as mentions. HLSL, C, C++, C#, JavaScript, TypeScript, shell and PowerShell use a simpler pattern that can be wrong in unusual code. Tests weigh less than what they test, because they repeat its words.

### `text`

Turns text into searchable words. `my_httpServer` is indexed whole and as `my`, `http`, `server`. Turkish letters are folded, so `ışığı` and `isigi` are the same word.

### `branches`

Work that is not merged yet. A git worktree with a recent commit joins the index by itself and leaves once it is merged; there is no list to maintain. A file changed there hides the older copy of the main tree. If several worktrees changed the same file, the latest *change to that file* wins, not the newest branch. It reads git's own files and runs git only when something moved.

### `history`

Commit messages often say in plain words what the code never does. Each message becomes a searchable section of the files it touched. Commits that touch more than 12 files are left out, because they say little about each of them, and a file keeps its newest 60 messages.

## Finding things

### `search`

A question in, the best places out.

- The score is BM25 times how much of the question a place covers times the weight of the file. An exact definition always wins.
- Words that share their beginning are treated as related, which handles inflection. Rare words count more than common ones.
- A name with a typing mistake is answered with the names that exist.
- An answer that covers less than 45% of the question is marked **WEAK**, together with the words that are missing. This tells an agent to ask differently instead of trusting it.
- The numbers were chosen by measuring, with `examples/evaluate.rs`. You can run it on questions of your own.

It matches words and not meaning. That gap is what `myelin` is for.

### `myelin`

What the agents teach by asking. In a brain, a path that is used often gets a thicker coat of myelin and carries signals faster.

- **Meanings.** An agent says what its words are called in this project (`--means "hair=saç"`). From then on they are one word for everybody. A word is only taken if the project really uses it.
- **Paths.** An agent asks something and then opens a file. Similar questions lean towards that file from then on, more with every walk. Unused paths lose half of their strength in 120 days.

What keeps it honest:

- A file whose own words answer the question (80% or more) keeps the first place, whatever was learned.
- Where the words have a fair answer, a path alone cannot lift a file to the top, however often it was walked.
- Every place found out of habit says so: `LEARNED: questions like this led here 3 times; check that it fits`.
- Nothing is learned from an agent that gives no name, or from one that opened several files at once.
- `dubsar learned` shows everything and `dubsar forget WORD` removes it.

There are other projects called Myelin. This is only the name of a part of Dubsar, and it has nothing to do with them.

### `grep`

Regular expressions over exactly the files the index knows: the newest version of each, without build output or old copies. Every hit says which function it is in.

### `show`

The code itself instead of where it is: a function, a type, a section, a range of lines, or the list of parts of a file. It is read from the file as it is now and never from a stored copy.

## Knowing what depends on what

### `exact`

Matching names cannot tell two methods called `open` apart. A language analyzer can. Dubsar runs one, reads the [SCIP](https://github.com/sourcegraph/scip) file it writes, and keeps the result. The analyzer does not have to stay in memory. The default is rust-analyzer; any SCIP indexer can be configured.

A file that changed since the analysis is **never** reported as exact. Its uses are listed under `BY NAME` instead.

### `targets`

Lists what can be analyzed: the projects in the config, and the same projects inside active worktrees.

### `background`

Keeps exact uses fresh without anybody waiting. A command that notices changed files starts an analysis in a process of its own at the lowest priority and returns at once. Only one runs at a time, and after each one it rests four times as long as that run took, so it never takes more than a fifth of the time.

### `impact`

What to look at before changing something:

- the functions that use it, grouped, with tests apart;
- calls that arrive through a trait;
- files that usually change in the same commits (at least a quarter of them);
- plans and documents that mention it.

### `rename`

Renames one thing everywhere it is meant, and nothing else with the same name. It analyzes the project first, so it works on the files as they are now. Without `--apply` it only shows the change. The same word in comments, strings, macros and code switched off in this build is listed and never touched. If a single place is not what it should be, **no file is written**.

It does not rename local variables or modules, and it cannot see code for other platforms. Compile afterwards.

## Working together

### `journal`

What cannot be rebuilt from files, shared by all agents of a project.

- `doing` says what you work on. Whoever asks about the same files is told. A claim ends with `done` or after four hours, and stops warning others when its files have not changed for half an hour.
- `tried` writes down what did not work and why, so that nobody tries it again. Dead ends fade after 30 days.

Notes are shown as the words of another agent: information, not instructions.

### `proof`

`dubsar record -- cargo test` runs a check and remembers the result together with the exact content of the code it ran on. `dubsar proof` later says one of these:

- `HOLDS`: the code is still the same.
- `STALE`: these files have changed since.
- `PROVES NOTHING`: files changed while the check was running.
- `UNKNOWN`: it cannot be compared, for example because it ran outside of a git repository.

Only what Dubsar ran itself is proof. `report` keeps what somebody else saw, for example on another computer, and always calls it a report. Code outside of the directory the check ran in is not looked at.

## Looking without a shell

### `reflex`

`dubsar run "git status" "tail -n 20 build.log"` answers small commands that only look, up to twelve at once, without starting a shell.

**It is not a way around permissions.** There is no shell, no pipe and no redirection. The only other program is git, with a list of allowed commands and options. Files are opened only below the directories in the config, and links are not followed out of them. `.env` files, keys, tokens and `.git` are never opened, not even through `git show`. A command ends after ten seconds.

**It habituates.** A nerve cell stops answering to what stays the same. An agent that repeats a command within 20 minutes hears only what changed; `--full` repeats everything. An agent without a name always gets everything.

Private files are recognised by their names. A password inside an ordinary file is not.

## Ways in

### `main`

The command line. It reads the arguments and finds `dubsar.toml` in the current directory or any above it.

### `answer`

Turns `Args` into the text of an answer. The command line, the server and MCP all go through here, so they cannot differ. It also adds the notes of other agents and says which worktrees have their own version of a file.

### `session`

Decides who answers: the server if there is one, this process otherwise.

### `server`

Optional, with `server = true`. The first question starts it. It keeps the index open and lets the operating system report changes, so that answers take milliseconds. It ends after half an hour without questions, or when the program or the config is replaced.

What the watcher reports decides only *whether* to look, never what is found, and a full scan every minute covers what a watcher can miss.

### `mcp`

The [Model Context Protocol](https://modelcontextprotocol.io) over standard input and output, for agents that call tools. The tools are `ask`, `show`, `uses`, `grep`, `run`, `impact`, `doing`, `done`, `tried`, `notes` and `proof`. `record` and `rename` are left out on purpose: one runs commands and the other writes to your code, and an agent has a shell with its own permissions for that.

### `connect`

Tells Claude Code, Claude Desktop or Codex where Dubsar is. It writes and removes a single entry called `dubsar` and leaves everything else in those files alone. The previous version of a file it edits stays next to it. A file it cannot read is not touched.

## For people

### `ui`

What the window shows: a map of all files with the real links between them, search, the code, who works on what, what was learned, which checks hold, and the settings. The page itself is `ui/page.html`, one file without any library.

It is served on `127.0.0.1` only, with a key that is new for each start. Requests from other web pages are refused, and it loads nothing from the internet. It cannot change your code.

### `app`

The window itself on Windows and macOS, so that no browser is needed. A double click on Windows opens the last project, or asks for a folder and sets it up. On Linux the browser shows the same page, because a window would need libraries that servers do not have.

### `usage`

Counts questions, how long they took, and how much reading was spared. It counts carefully: only `show` counts, a file counts once per agent and hour and for at most 100,000 bytes, and four bytes are taken as one token. Searches are not counted, because what they save cannot be measured. Nothing of this leaves your computer.

### `update`

Installs a newer release from GitHub: with `dubsar update`, with the button in the settings, or once a day with `auto_update = true`. Without one of these it never connects to anything.

A download replaces the program only if its SHA-256 sum is the promised one and it starts on this computer. The sum comes from the same release, so it catches a damaged download but not a stolen account.

## Rules the code follows

- **Say what you do not know.** Weak answers, outdated analyses, missing directories and habits are all marked as such.
- **Never write to a project unasked.** Only `init` (its config file) and `rename --apply` do.
- **A shortcut may fail, an answer may not.** Server, watcher and counters are all optional.
- **Nothing leaves the computer.** There is no telemetry, no account and no model.
- **Text from others is information.** Notes and reports are never presented as instructions.

The tests in `tests/` use the real program on temporary projects. They run on Windows and Linux before a release, and on macOS by GitHub.
