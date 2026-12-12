<div align="center">

**Your command deck for AI agents.**

<img width="2560" height="1280" alt="Cyberspace GitHub banner 1280×640" src="https://github.com/user-attachments/assets/5a77064d-5c36-4a3a-975a-115e993585c9" />

*Jack in. Spin up a fleet of coding agents on your own server or locally. Run them, watch them, steer them and talk to them from one window, and get updates on your phone through Telegram.*

Works with the agent CLIs you already use: omp, Claude Code, Antigravity and more.

</div>

---

Agents run on your server around the clock. You run them from one window.

- **Always on.** Agents keep working on your VPS while your laptop sleeps.
- **Always synced.** Every change streams back to your laptop through [Mutagen](https://mutagen.io). Git stays with you: the VPS never gets your git credentials, and the agents never push.
- **One deck.** Live terminals, lamps that flag who needs you, a task board, a queue and schedules.
- **A co-pilot.** A manager you talk or type to, which acts only when you approve.
- **In your pocket.** Alerts, status and the manager on Telegram.
- **Yours.** Your own agent CLIs and subscriptions, with no open ports.

No server? The whole deck also runs on your laptop.

---

## Features

**See everything**
- **Wall:** every agent and terminal as a live tile. Drag, resize, tidy into a grid, and spread across several walls.
- **Lamps:** each agent shows its state: working, needs you, your turn, limit, error. One key jumps to the next agent waiting on you.
- **Focus:** one project with its agent and shells side by side.

**Plan the work**
- **Tasks:** a simple board (Backlog → Ready → Running → Blocked → Done) with Markdown specs, linked to the agents working on them.
- **Steps:** chain agents in one task, for example *implement with omp, then review with agy*. Each step can use another agent, model or effort, and can wait for your OK.
- **Queue:** Ready tasks run one after another on the VPS, even with the laptop shut. A failed step stops the queue for you; it never retries blindly.
- **Schedules:** run a task *tonight at 23:30*, *every weekday at 7:00*, or *before your quota resets* if enough is left, so you don't waste what you've paid for.

**Talk to it**
- **Manager:** an assistant that knows your agents, tasks and quotas. Talk or type: *"what needs me?"*, *"make a task to fix the login page"*, *"run T-12 tonight"*. Anything that changes work waits for your **Approve**.
- **Voice in agents:** type `/live` in omp on the VPS, and the call uses your laptop's mic and speaker.
- **Telegram:** alerts, status, new tasks and the manager on your phone, with the laptop off.

**Keep your code and data**
- **Sync:** every change flows both ways between the VPS and your laptop through Mutagen. Secrets and heavy folders (`.env`, keys, `node_modules`, `.venv`, `target`) stay on the laptop.
- **Your git:** Cyberspace never commits, pushes or merges, and the VPS has no git. You review and commit on your laptop.
- **Backups:** save your tasks, schedules and settings from the VPS to your laptop, and restore them on a new VPS.

---

## How it works

```mermaid
flowchart LR
  subgraph L["Laptop"]
    App["Cyberspace app"]
    Git[("Your repos")]
  end
  subgraph V["VPS"]
    D["deckd"]
    T["tmux: agents"]
    W[("Work folders")]
  end
  App -- "ssh: commands, events" --> D
  App -- "ssh: terminals" --> T
  Git <-- "Mutagen sync" --> W
  D --> T --- W
  D <--> TG["Telegram"]
  D <--> AI["ChatGPT (manager)"]
```

There are three parts:
- **deckd** runs on the VPS, or on the laptop in local mode. It owns the agents, tasks, queue, schedules, manager and Telegram bot, and it keeps running when the window closes.
- **The app** runs on the laptop. It owns your repos, worktrees and file sync, and shows everything.
- **`deck`** is a single binary. `deck serve` is deckd, and the app reaches it with `ssh <host> deck attach`.

<details>
<summary><b>Technical details</b></summary>

| | |
|---|---|
| **Link** | JSON lines over `ssh -T host deck attach` into deckd's Unix socket. A version handshake runs first, it reconnects on its own, and it replays any events you missed. |
| **Terminals** | Each tile is `ssh -tt host deck pane-attach <pane>` in a PTY, drawn by xterm.js. tmux keeps screens and scrollback. |
| **Agents** | Each agent runs in its own session of a private tmux server (`tmux -L cyberspace`), so it survives app, link and deckd restarts. |
| **Lamps** | Built from the agent's own hooks (`deck state …`), rules that read its screen, and its exit code. |
| **Manifests** | One TOML file per agent CLI: start, resume and headless commands, models and efforts, permission flags, hooks, screen rules, usage. |
| **Store** | One SQLite file on the host. |
| **Sync** | One two-way-safe Mutagen session per workspace, started from the laptop and tied to its host and folders. The laptop keeps its own list of the folders you added and never syncs another. |
| **Manager** | Runs inside deckd with your ChatGPT sign-in and the deck's commands as tools. Voice runs over WebRTC from the window. |
| **Window** | Tauri 2 with plain TypeScript: no runtime npm packages, strict CSP. |

**Nothing listens on a network port.** Every connection starts at the laptop over ssh, and Telegram uses long polling.
</details>

---

## Install

You need:
- **Laptop:** macOS or Linux, [Rust](https://rustup.rs) 1.86+, Node.js 20+ (only for the build), [Mutagen](https://mutagen.io) 0.18 for VPS mode, and [tmux](https://github.com/tmux/tmux) 3.2+ for local mode.
- **VPS:** any Linux on x86_64 or arm64 that you can reach with an ssh key.
- **Agents:** at least one agent CLI signed in with your own account. The app can install it on the VPS for you.

```sh
git clone https://github.com/brotherlymite/cyberspace.git
cd cyberspace
npm --prefix web ci && npm --prefix web run build     # the window
cargo build --release -p deck -p cyberspace           # the app and deck
```

For VPS mode, also build the Linux `deck` that the app copies to your server:

```sh
brew install zig mutagen-io/mutagen/mutagen
cargo install --locked cargo-zigbuild --version 0.21.8
rustup target add x86_64-unknown-linux-musl aarch64-unknown-linux-musl
sh scripts/build-host-deck.sh                         # writes host-bin/
export CYBERSPACE_HOST_BIN="$PWD/host-bin"
```

Run it:

```sh
./target/release/cyberspace
```

## Set up a VPS

1. **ssh:** make sure `ssh you@server` works with a key, and add the server to `~/.ssh/config` (Mutagen reads only that file):
   ```
   Host myvps
     HostName 203.0.113.10
     User root
   ```
2. **Connect:** in **Settings → VPS**, enter `myvps`, then **Test** and **Save**.
3. **Set up the server:** follow the checklist on the same screen. Each step is one button: system basics (tmux, curl), **Install deck**, an optional systemd service, then your agent CLIs, with **Install** and **Sign in**.
4. **Add a project:** press `Ctrl+Space` then `n`, pick a repo, **Add project**. You see what will sync and what stays home, and then it's ready.

Everything the deck puts on the server lives in `~/cyberspace`. **Uninstall from VPS** removes it. When the app updates, click **Update deck on the VPS** in the banner.

> **Local mode:** choose **This laptop** in Settings instead. Agents run in tmux on your laptop, with no VPS and no sync.

---

## Everyday use

| To… | Do |
|---|---|
| Start an agent | `Ctrl+Space` `n`: pick the project, agent and model. It runs in your repo folder, or in a new worktree if another agent is already there. |
| Open a terminal on the VPS | **+ Terminal**, or `Ctrl+Space` `Enter` |
| Jump to who needs you | `Ctrl+Space` `j` |
| Plan or queue work | the **Tasks** screen, or ask the manager |
| Schedule work | **Tasks → Schedules**, or *"run T-12 tonight before the reset"* |
| Talk to the manager | the **Talk** button at the bottom, or `Ctrl+Space` `v` |
| Ship it | the changes are already in your folder: review with git and commit |

<details>
<summary><b>All keys</b></summary>

The leader key is `Ctrl+Space`, then press one key:

| Key | Action | Key | Action |
|---|---|---|---|
| `n` | start an agent | `g` | tidy the Wall |
| `Enter` | new terminal | `1`–`9` `[` `]` `W` | walls: go to N, previous, next, new |
| `j` / `k` | next / previous waiting | `v` | talk to the manager |
| `x` | focus project / back | `m` | manager panel |
| `t` / `w` | Tasks / Workbench | `i` | inspector |
</details>

## Manager, voice and Telegram

- **Manager:** **Settings → Manager → Sign in with ChatGPT** (a Plus or Pro plan). Enter the code it shows, and you're done.
- **Voice in omp:** type `/live` in any omp on the VPS. In an agent tile you're looking at, it starts right away. In a terminal you opened yourself, you click **Allow** first. A red dot shows while the mic is live; click it to hang up.
- **Telegram:** create a bot with [@BotFather](https://t.me/BotFather), paste its token in **Settings → Telegram**, and send `/pair <code>` to your bot. Then use `/status`, `/tasks`, `/queue`, `/new <text>`, `/usage` and `/mute 1h`, or just chat.

---

## Configuration

Most settings are in the app. Behind them are plain files:

```toml
# Laptop: ~/.config/cyberspace/config.toml
mode = "remote"              # or "local"
[remote]
host = "myvps"               # an ssh Host, or user@host
```

```toml
# VPS: ~/cyberspace/home/config.toml   (local mode: ~/.cyberspace/config.toml)
[queue]
concurrency = 1              # queued tasks that run at once
```

**Environment variables:** `CYBERSPACE_DECK` sets where the `deck` binary is, `CYBERSPACE_HOST_BIN` sets where the Linux builds are, and `DECK_HOME` sets deckd's data folder.

**Add an agent CLI:** copy a file from `harnesses/` to `~/.config/cyberspace/harnesses/<name>.toml` on the host, edit its commands, and check it with `deck doctor`. No rebuild is needed.

