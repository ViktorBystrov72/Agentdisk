<p align="center"><a href="https://laaielichter.github.io/Agentdisk/"><img src="docs/assets/social.jpg" alt="agentdisk — Clear the clutter. Keep the work." width="1000"></a></p>
<p align="center"><img src="docs/logo.svg" width="60" height="60" alt="agentdisk drive icon"></p>
<h1 align="center">agentdisk</h1>
<p align="center">English | <a href="docs/README.es.md">Español</a></p>
<p align="center"><a href="https://laaielichter.github.io/Agentdisk/">Website</a> · <a href="https://laaielichter.github.io/Agentdisk/#install">Get agentdisk</a> · <a href="docs/clients.md">Connect your agent</a></p>
<p align="center"><b>The honest disk report for AI coding agents: what Claude Code, Cursor, Codex and friends left on your disk, and a cleanup you can undo.</b></p>
<p align="center">
  <a href="LICENSE"><img alt="License: MIT or Apache-2.0" src="https://img.shields.io/badge/license-MIT%20%7C%20Apache--2.0-blue"></a>
  <img alt="Platforms: Windows, macOS, Linux" src="https://img.shields.io/badge/platforms-Windows%20%7C%20macOS%20%7C%20Linux-informational">
  <img alt="MCP server" src="https://img.shields.io/badge/MCP-server-8A2BE2">
  <a href="https://github.com/laaielichter/Agentdisk/stargazers"><img alt="GitHub stars" src="https://img.shields.io/github/stars/laaielichter/Agentdisk?style=social"></a>
</p>
<p align="center">
  <img src="docs/demo.gif" alt="agentdisk scanning agent worktrees and build folders, making a cleanup plan, and explaining why a worktree with a .env file is kept" width="900">
  <br><sub>Real output on a test machine with sample projects.</sub>
</p>

agentdisk is a single-binary CLI and **MCP server** that finds the git worktrees, checkpoints,
transcripts and duplicate `node_modules`, `.venv`, `target/` and `.godot/` folders that AI coding
agents leave behind. It shows what is *really* reclaimable and cleans up only what is safe, with undo.

## Quickstart

```sh
agentdisk scan -p ~/Projects
```

You get three tables (agent and tool data, worktrees, dependency and build folders), a summary of
what is reclaimable, and what each agent already cleans up by itself. Nothing on disk changes.

Then, if you want space back:

```sh
agentdisk plan -p ~/Projects     # a plan; moves nothing
agentdisk apply <plan-id>        # you type a code; items move to quarantine
agentdisk restore <plan-id>      # changed your mind? everything goes back
```

### Try it on sample data

From a checkout on macOS or Linux, run [`./scripts/sample-projects.sh`](scripts/sample-projects.sh)
with Git installed. It creates a temporary workspace and prints commands for scanning it,
making a plan, and trying apply and restore in your terminal. The sample includes old
Node and Rust builds, a recent build, and two worktrees. Use the printed `explain` command
to see why the worktree containing a sample `.env` is kept.

## Why agentdisk?

- **See the real cost of parallel agents.** Every agent worktree gets its own `node_modules`, `.venv`, `target/` or `.godot/`. agentdisk puts them in one table, per agent.
- **Trust the numbers.** Hardlinked files (pnpm, uv) are counted once, and "reclaimable" only counts bytes that actually come back.
- **Clean up without losing work.** Worktrees with uncommitted files, a `.env`, a lock from a running agent, or commits on no branch are never touched. Transcripts and memories are never planned.
- **Undo anything.** Cleanup moves items to quarantine first; deletion is a separate, later step.
- **Keep the human in charge.** Only a person at a terminal can apply a plan. AI agents can scan, explain and plan, nothing more.

## Install

Download a prebuilt binary for Windows, macOS or Linux from the
[Releases page](https://github.com/laaielichter/agentdisk/releases/latest), unpack it and put
`agentdisk` on your `PATH`. `SHA256SUMS.txt` lists the checksums.

Or build from source with [Rust](https://rustup.rs) 1.82 or newer:

```sh
git clone https://github.com/laaielichter/agentdisk
cd agentdisk
cargo install --locked --path crates/agentdisk-cli
```

On Windows you can run `.\scripts\install.ps1` instead. Check it works: `agentdisk --version`

## Commands

| Command | What it does | Changes disk? |
|---|---|---|
| `scan [-p dir] [--full-paths] [--compare file]` | Agent and tool data, worktrees, build folders, and changes since a saved scan | No |
| `explain <dir>` | What a folder is, who made it, may it be cleaned, and why | No |
| `size <dir>` | Size, size on disk, freed if deleted | No |
| `advise [-p dir]` | Shared stores (pnpm, uv), duplicates, caches, Docker/WSL disks, agent settings | No |
| `check` | Fast warning when space is low or worktrees pile up (for hooks) | No |
| `adapters` | Which agents and tools are known, and found here | No |
| `plan [-p dir] [--full-paths]` | Saves a cleanup plan | Writes a plan file |
| `plans` | Saved plans, newest first, with size and whether they were applied | No |
| `plans --prune [--older-than DAYS] [--dry-run]` | Removes saved plan files nobody needs: empty, restored and purged plans, and never-applied plans older than 30 days (or DAYS). Never an applied plan. `--dry-run` only lists them | Deletes plan files |
| `apply <id>` | Moves plan items to quarantine (asks for a code). Use `--only 1,3` or `--skip 2` with the item numbers from the plan | Moves files |
| `restore <id>` | Puts them back | Moves files |
| `purge` | Deletes quarantined items older than 7 days (asks you) | Deletes |
| `compact <dir>` | Windows WOF compression for read-mostly folders | Compresses |
| `mcp` | MCP server on stdio | No |

Redirected and piped `scan` and `plan` tables show full paths. Use `--full-paths` to see the full paths in a terminal too.

Every read command has `--json`. See the [JSON formats and examples](docs/json.md).
Save your projects folder once with `agentdisk config --init`.
The fast `check` also uses configured adapter folders and the `min_free_gb` and
`max_worktrees` warning limits (both default to 20). Its CLI flags override those limits.

## See what grew

Save a snapshot, then compare a later scan of the same folders:

```sh
agentdisk scan -p ./projects --json > last.json
agentdisk scan -p ./projects --compare last.json
```

With Windows PowerShell 5.1, save the snapshot as UTF-8:

```powershell
agentdisk scan -p .\projects --json | Out-File last.json -Encoding utf8
```

The comparison shows changes in free space and summary totals, plus the ten largest item changes by allocated size. Add `--json` for a `changes` object that scripts can read.

## What is safe to clean

Use `keep = ["{home}/Projects/*/Library"]` in `config.toml` to keep folders visible in scans and out of cleanup. Plans also skip folders inside a kept path and parents that would move a kept folder. Relative keep paths start from the home directory. A saved plan checks the current keep list again when applied. If the configuration or a keep path cannot be read, cleanup skips the candidates and explains why.

| Kind | Planned when… | Never when… |
|---|---|---|
| Agent worktrees | clean, idle 7+ days, unlocked, commits on a branch | uncommitted or untracked files, ignored files that are not build output (like `.env`), locked, main worktree |
| Build folders ([full list and markers](docs/build-folders.md)) | marker file present, git-ignored, idle for `build_days` (14 days by default) | tracked by git, its editor is running (Godot, Unity, Unreal), all files shared via hardlinks |
| Agent logs and caches | marked regenerable, idle for `worktree_days` (7 days by default), agent not running | — |
| Transcripts, checkpoints, memories, settings, models, SDK downloads | — | **always reported, never planned** |

Branches are always kept. Quarantine sits on the same drive, so `apply` is instant.

## Use it from your agent (MCP server)

`agentdisk mcp` offers read-only tools (`agentdisk_scan`, `agentdisk_explain`, `agentdisk_size`,
`agentdisk_advise`, `agentdisk_check`, `agentdisk_quarantine`) plus `agentdisk_plan`. There is no
tool to move or delete files.

**Claude Code plugin** (MCP server + skill + a disk check when a session starts):

```
/plugin marketplace add laaielichter/agentdisk
/plugin install agentdisk@agentdisk
```

Already using the ReversePort marketplace? `/plugin install agentdisk@reverseport` works too. The plugin starts
the `agentdisk` binary, so [install it](#install) first.

**Cursor, Codex, GitHub Copilot, Gemini CLI, Cline, Windsurf, Kiro, Zed, OpenCode:** see
[docs/clients.md](docs/clients.md).

## Supported agents and tools

Claude Code · Cursor · OpenAI Codex · GitHub Copilot · Gemini CLI · Cline · Roo Code · Windsurf ·
Kiro · OpenCode · Amp · Aider · Zed · pi · Ollama · LM Studio · Hugging Face cache · Godot editor ·
ReversePort · Playwright

Each one is a small TOML file. Missing one, or a path changed? [Add an adapter](docs/adapters.md).

## How it compares

| | agentdisk | Disk analyzers (WizTree, dua, WinDirStat) | Build cleaners (kondo, npkill) | Agents' own cleanup |
|---|---|---|---|---|
| Knows which agent made a folder | Yes, 20 agents and tools | No | No | Only its own |
| Knows what is safe to delete | Yes, with git checks | No | Build folders only | Its own data |
| Counts hardlinked bytes once | Yes | Some do | No | — |
| Undo | Quarantine + restore | No | No | Varies |
| Usable by AI agents | MCP server (read-only + plan) | No | No | — |
| What it does not do | No GUI; does not count copy-on-write clones as shared yet | | | |

## Why not just compress?

Compression gives about 1.3–2x on code and build output and almost nothing on `.git`, images,
audio and video. The big waste is duplication. `agentdisk advise` points at shared stores,
copy-on-write clones and the agents' own limits; `agentdisk compact` handles read-mostly folders on Windows.

## FAQ

**Will it delete my work?** Not by itself. Scans never write. A plan moves nothing. `apply` needs you
to type a code and only moves items to quarantine. Only `purge` deletes, and it asks too.

**Can my AI agent clean up for me?** It can make a plan and show you the command. Applying it is yours.

**Does it send data anywhere?** No. It runs locally and has no network code.

**Why is something "undocumented"?** Some agents do not document where they store data. Those paths
come from user reports and are reported only.

## Known limits

- Copy-on-write clones (ReFS block cloning, APFS clones, Btrfs reflinks) still count as separate space.
- "In use" detection: Windows refuses to move open folders; Linux checks open files; macOS relies on idle time and editor detection.
- Agent storage paths change between versions; `agentdisk adapters` shows what was found on your machine.

## Sister tools

From the same author; local, open source, each with its own MCP server.

- [**Stashpad**](https://github.com/laaielichter/stashpad): memory for agents that you can read, edit and trust. Plain Markdown files with a source and dates, and a
  review queue for agent writes.
- [**ReversePort**](https://github.com/laaielichter/reverseport): reverse engineer apps, games, binaries and websites and port them between Godot, Unity, Unreal, three.js
  and languages.

In Claude Code you can get all three from one marketplace: `/plugin marketplace add laaielichter/reverseport`,
then `/plugin install reverseport@reverseport`, `stashpad@reverseport` or `agentdisk@reverseport`.

## Contributing

Adapters for more agents are the most welcome help. See [CONTRIBUTING.md](CONTRIBUTING.md) and
[docs/adapters.md](docs/adapters.md). Changes per version: [CHANGELOG.md](CHANGELOG.md).

## Support the project

If agentdisk is useful to you, a ⭐ on [GitHub](https://github.com/laaielichter/Agentdisk) helps other people find it.

Thanks to everyone who has contributed: [@ViktorBystrov72](https://github.com/ViktorBystrov72), [@ariktadas144](https://github.com/ariktadas144) and [@dannyward630](https://github.com/dannyward630).

## License

Licensed under either of [MIT](LICENSE) or [Apache-2.0](LICENSE-APACHE), at your option.
