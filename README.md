# Dubsar

Shared memory for coding agents. One local index answers two questions at once: **where is this in the code** and **what did we already decide about it**.

*Dub-sar* is Sumerian for "tablet writer", the scribe.

- **Always current.** Every command first re-reads only the files that changed. There is no rebuild step.
- **Gives the code, not just the place.** `show` prints one function or section instead of a whole file.
- **Warns before a change.** `impact` lists the functions that use something, calls through traits, files that usually change with it and plans that mention it.
- **Renames exactly.** `rename` changes the uses the language analyzer confirms, lists every place it left alone, and touches no file if anything is unclear.
- **Agents hear of each other.** Whoever asks about a file is told who is working on it and what was already tried without success.
- **Proof with a version.** `record` runs a check and remembers the exact code it ran on; `proof` says whether that still holds.
- **Many agents at once.** Any number of processes can ask while files change; the index is one SQLite file.
- **Code and documents together.** Functions and types with their comments, and Markdown plans split by heading, with dates.
- **Knows unmerged work.** Files changed in recently active git worktrees are indexed automatically and hide the older main copy; they leave once merged.
- **Reads commit messages.** They say in plain words why a file changed, so a question finds code that never uses those words.
- **Says what it cannot see.** A configured directory that moved is reported in every answer instead of silently disappearing.
- **Works across word forms.** Questions match inflected words; Turkish letters are folded.

![The window: every point is a file, every line a real link](docs/window.png)

**[What every module does](docs/MODULES.md)**, in detail.

## Start

1. Download the program for your system from the [newest release](https://github.com/neurift/dubsar/releases/latest). It is a single file and needs nothing else.
2. **Windows:** double-click it and choose the folder of your project. **macOS and Linux:** `chmod +x` it, then `dubsar init` in the project and `dubsar ui`.
3. In the window, under Settings, connect Claude or Codex.

The programs are not signed, so Windows and macOS warn at the first start. If you would rather not trust that, build it yourself (see below).

`dubsar update` installs the newest release, and so does the button in the settings. With `auto_update = true` it looks once a day; that is off unless you switch it on.

## Use

```
dubsar ask "how is the player speed limited"
dubsar ask "bridge material" --docs
dubsar show Player::speed_limit
dubsar uses speed_limit
dubsar impact Player::speed_limit
dubsar grep "speed_\w+\(" --in server
dubsar rename Player::speed_limit max_speed --in game/server
dubsar doing "new speed limit" --file server/src/speed.rs --as ada
dubsar tried "clamping on the client, it stutters" --file server/src/speed.rs --as ada
dubsar record --label "server tests" -- cargo test
dubsar proof
dubsar run "git status" "tail -n 20 build.log"
dubsar status
```

```
  server/src/speed.rs:41  speed_limit (function) | Speed limit of a player
DOC [2026-12-24] plans/bridge.md:3 § Bridge decision | The bridge is built of stone, no wood.
```

`uses Type::name` is exact for projects you analyze (see below): methods with the same name are kept apart. Files changed since the analysis are listed separately under `BY NAME`, never as exact. `dubsar analyze` runs the analyzer once and imports the result; it does not have to keep running. With `auto_minutes` this happens by itself: a command that notices changed files starts one idle-priority run in the background and answers without waiting.

### Myelin: it learns from being asked

Text search cannot know that "hair" is called `saç` in your comments. The agent asking does. So when nothing fits a question, dubsar asks back, and what the agent answers is kept for all of them:

```
dubsar ask "hair flickers near the camera"
  WEAK: nothing here fits all of the question; missing: flickers, hair, near. Comments here are mostly Turkish.
dubsar ask "hair flickers near the camera" --means "hair=saç, flickers=titreme, near=yakın"
  LEARNED for everybody: hair=sac, flickers=titreme, near=yakin
```

It also remembers where questions led. If an agent asks something and then opens a file with `show` or `impact`, similar questions lean towards that file from then on, a little more with each walk; unused paths fade. Habits can be wrong, so a file whose words answer the whole question keeps its first place whatever was learned; where the words answer a good part of it, repeating a path does not lift a file to the top on its own. Every hit that a path lifted says how often it was walked, so a wrong habit can be seen and removed with `forget`. In a brain, myelin does the same for the paths used most.

There is no model and nothing is guessed: a word is only taken if your project uses it, a path only if the agent gave its name (`--as`) and opened exactly one file. `dubsar learned` lists everything, `dubsar forget WORD` removes a wrong one.

Measured on a Turkish and English code base with 5,500 files (the authors' own, and they wrote the rewordings and the translations, so expect less elsewhere). 51 real questions were asked again in other words, mostly in English, and it was checked whether the right file comes first / in the first ten:

| | first | first ten |
|---|---|---|
| project's own words | 65% | 86% |
| other words, nothing learned | 2% | 6% |
| other words, after the words were taught | 43% | 73% |
| the same question again, after one walk | 41% | 100% |
| two multilingual embedding models (26 of the questions) | 0-4% | 4-8% |

300 other questions were answered as well as before (56% first). About half of the wrong answers are recognised as weak; a fifth of the right ones are called weak without need.

### Reflex: small looks without a shell

```
dubsar run "git status --short" "git log --oneline -5" "tail -n 20 build.log" "ls -lt out"
```

Agents spend many calls on commands that only look. `run` takes up to twelve of them at once and answers without starting a shell: `ls`, `find DIR PATTERN`, `head`, `tail`, `cat`, `wc`, `du`, `stat`, and the parts of `git` that cannot write. Long answers are cut and say so, and nothing runs longer than ten seconds.

**It habituates.** A nerve cell stops answering to what stays the same. If an agent with a name repeats a command within twenty minutes, it is told what changed since, or that nothing did; `--full` repeats everything.

**It is not a way around your permissions.** There are no pipes and no other programs, options of git are a list of allowed ones, and files are opened only below the directories in your config. Keys, tokens, `.env` files and `.git` are never opened, not even through `git show`; add your own names under `[reflex]`. This goes by names: a password inside an ordinary file is not recognised.

### Rename

`rename` needs an `[[analyze]]` entry for the project and analyzes it again each time, so it takes as long as the analyzer does. It shows the new lines and, separately, the same word in comments, strings, macros and code switched off in this build, which it never changes. Nothing is written without `--apply`. Methods of a trait are renamed together with their implementations. Locals and modules are refused. Compile afterwards: code for another platform or feature is not seen by the analyzer.

### As tools for an agent (MCP)

```
dubsar connect                 # what is connected
dubsar connect claude          # Claude Code
dubsar connect claude-desktop  # the Claude app
dubsar connect codex           # Codex with GPT: terminal, app and editor extension
```

The settings page of the window has the same as buttons. This writes one entry called `dubsar` into the user settings of that program and leaves everything else there alone; `dubsar disconnect` removes it. Restart the program afterwards. ChatGPT in the browser cannot reach a program on your computer. For anything else that supports MCP:

```json
{ "mcpServers": { "dubsar": { "command": "dubsar", "args": ["--config", "C:/work/dubsar.toml", "mcp"] } } }
```

`record` and `rename` are not offered as tools on purpose: one runs commands, the other writes to your code, and agents have a shell with its own permissions for that.

### Faster answers

With `server = true` the first question starts one background process per index. It watches the directories, answers in a few milliseconds and ends after half an hour without questions, or when the program or the config is replaced. It is only a shortcut: if it is missing or dies, the asking process answers itself, with the same result. A worktree is never watched directly, so it can be moved or removed at any time.

### The window

`dubsar ui` opens a window for people: one of its own on Windows and macOS, one of your browser on Linux. Every point is a file of the index and every line a real link between two files; when an agent asks something, the files it touched light up. You can search, read code, see who works on what, which checks still hold, change the settings and connect Claude and Codex. In English; Turkish can be chosen in the settings.

It also shows how many tokens were not read. Only one thing is counted: `show` printed a part of a file, so the agent did not have to open all of it. That is the size of the file minus the size of the answer, at most once per file, agent and hour, never more than 100,000 bytes per file, with four bytes as one token. Searches are not counted, because what they save cannot be measured.

The window is served by dubsar itself, only to this computer and only with a key that is new for each start. It loads nothing from the internet, cannot change code, runs nothing except Claude Code's own command when you connect it, and its server ends a few minutes after you close it. Your previous config is kept as `*.toml.before` when you change a setting there.

### What is kept where

The index (`database`) can be deleted at any time and is rebuilt. Notes, recorded checks and everything learned are in `*.journal.db` next to it and cannot be rebuilt. Questions asked in the last 90 days are in `*.usage.db`, only for the window; it can be deleted.

`HOLDS` compares file contents in the directory the check ran in: committing the same code does not make it stale, and code outside that directory is not looked at.

## Configure

`dubsar init` writes a `dubsar.toml` that is enough to begin. It is found from any directory below it. Everything it can contain:

```toml
database = "C:/index/project.db"
server = true                 # optional: keep a process running that answers faster
auto_update = true            # optional: look for a new version once a day
skip_dirs = ["target", "node_modules", "_*"]

[[repo]]                      # a git main tree plus its active worktrees
path = "C:/work/game"
name = "game"
worktree_name = "wt/{}"
dirs = ["src", "server"]

[[root]]                      # any other directory
path = "C:/work/plans"
name = "plans"
ext = ["md"]

[[analyze]]                   # optional: exact uses, needs rust-analyzer
path = "C:/work/game/server"
name = "game/server"
auto_minutes = 30             # analyze again in the background when files changed
# command = ["any-scip-indexer", "{path}", "{out}"]

[[weight]]                    # optional: first match wins
pattern = "^plans/archive/"
factor = 0.5

[reflex]                      # optional: what `run` may look at besides the directories above
dirs = ["C:/work/logs"]
private = ["customers*"]      # names it never opens

[synonyms]                    # optional: question word -> words used in the code
fog = "haze mist volume"
```

## Build

`cargo build --release`, with a current stable Rust and a C compiler (for SQLite and the grammars). The program is `target/release/dubsar`.

Everything stays on your computer: dubsar sends nothing anywhere. It connects to one place outside, GitHub, only to look for a new version, and only when you ask for it or switched that on. The window uses a local address (127.0.0.1) that other computers cannot reach.

## State

Young and in daily use by its authors on Windows. All tests also pass on Linux (Ubuntu 24.04). macOS uses the same code as Linux but has not been tried yet. New versions are never installed by themselves unless you allow it.

Search matches words, not meaning. A question that shares no word with the code, its comments or its commit messages finds nothing until somebody has taught those words or walked that path. Exact uses need a SCIP indexer such as rust-analyzer; without one, names are matched.

Rust and Python are parsed with tree-sitter; HLSL, C, C++, C#, JavaScript, TypeScript, shell and PowerShell use a simpler pattern.

## License

The source can be read by everybody, but this is not open source. You may use Dubsar for free, privately and at work. You may **not** sell it, pass it on, change it, or build something else from it. The exact terms are in [LICENSE](LICENSE): PolyForm Strict 1.0.0 with a permission for use at work.

Bug reports and ideas are welcome as issues. Code from others cannot be taken in at the moment.

The libraries inside Dubsar keep their own licenses, listed in [THIRD-PARTY.txt](THIRD-PARTY.txt).
