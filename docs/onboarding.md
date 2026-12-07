# Onboarding: move an existing Herdr space into herdr-graph

> Needs herdr-graph v0.4.0 or later and a herdr-threads daemon of 3.6.0 or later.

You already run agents in Herdr tabs and they talk over herdr-threads. This guide brings those tabs under herdr-graph one at a time, without restarting anything.

## What you get

- **Adoption relaunches nothing.** Adopting a tab records it as a seat. The agent in it keeps running, with its session and its threads memberships.
- **One tab at a time.** Adoption and release never touch unadopted tabs.
- **You can back out.** `release` returns a tab or a whole space to unmanaged, and nothing closes.
- **You confirm every change.** The agent proposes a plan; it is applied only after your explicit yes.
- **An agent does the work.** You point an agent at this guide, name a tab, and answer its questions.

### Four terms to know

- **Teamspace** = a Herdr workspace that graph manages.
- **Seat** = a managed tab (holds a role, instructions, and manager pointer).
- **Clone** = a live pane inside a seat (most seats have one clone; you will see clone ids in `roster` and `status`).
- **Node manager** = the top escalation seat for the whole graph; graph always keeps its tab open.

**Supported harnesses:** Claude Code (`setup claude`), Codex (`setup codex`), and plain `shell` tabs. Tabs running harnesses without `setup` integration (such as `agy` or other third-party CLIs) should normally be left unmanaged unless you want them tracked as plain `shell` tabs.

**One rule to remember:** to leave graph management without closing anything, use **`release`** (`plan seat release` / `plan teamspace release`). **`retire`** (`seat retire`, `teamspace retire`) **closes** the tab or the entire workspace, unadopted tabs included.

## Quick start for agents

If the user pointed you at this guide, do this in order. Stop and report on any failure.

0. Check `herdr-threads --version`: graph refuses a daemon older than 3.6.0. If it is older, tell the user to upgrade herdr-threads and restart its daemon first.
1. Install, from a checkout of this repo (on immutable hosts without a host C toolchain, run `scripts/build.sh` inside the project toolbox, e.g. `toolbox run -c hg-build scripts/build.sh`):

   ```sh
   scripts/build.sh                                        # builds and copies to bin/herdr-graph
   ln -sf "$(pwd)/bin/herdr-graph" ~/.local/bin/herdr-graph # put herdr-graph on PATH (or add bin/ to PATH)
   herdr plugin link "$(pwd)"
   herdr-graph init ~/herdr-graph --with-examples          # ask the user for the path; omit --with-examples if they want an empty repo
   herdr-graph setup claude                                # and/or: herdr-graph setup codex; installs skills (`adopt` included)
   herdr-graph daemon --ensure
   herdr-graph doctor
   ```

   Rebuild after every pull: an old `bin/herdr-graph` has no `adopt` commands. After `setup codex`, the user must trust the new hook in an interactive Codex session (the startup review or `/hooks`).
2. List what is unmanaged: `herdr-graph roster --live --unmanaged`.
3. If the user has not named a tab (or named a whole workspace), list the unmanaged tabs and ask which single tab to adopt first. If the graph has no seats yet, recommend a long-lived coordinator tab because **tab #1 becomes the node manager**. Adopt one tab at a time; never batch.
4. Run the `adopt` skill on that tab. It proposes each change as a separate plan (typically 2–4 confirmations for the first tab; instruction drafts can be skipped on Day 1 if the user wants). Show each plan to the user verbatim, wait for their explicit yes, and only then apply it:

   ```sh
   herdr-graph apply <plan-id> --confirm <hash> --confirmed-by user-relay
   ```

5. Never run `seat retire` or `teamspace retire` on adopted objects to back out. Use `plan seat release` or `plan teamspace release`.

## Adopt your first space

The example is one project workspace, `myproject`, with four tabs:

| Tab | What runs there | In this example |
|---|---|---|
| `main` | Claude Code, the coordinator | adopted first |
| `impl` | Codex, implements tasks | adopted second |
| `review` | Claude Code, reviews | adopted later, or never |
| `shell` | a plain shell | left unmanaged |

> **Before you pick tab #1:** The very first seat on a graph automatically becomes the **node manager** — the escalation root that graph keeps open and will not let you release while any other seat is live. Pick a long-lived coordinator tab first (not a throwaway test tab). If you ever want to move the role later, one `herdr-graph plan node-manager set <other-seat>` transfers it.
>
> Expect **2–4 confirmation prompts** on your first tab (`teamspace adopt`, `seat adopt`, and optional instruction drafts). You can skip instruction drafts on Day 1 and add them later.

**1. Install.** Run the install block from the quick start once per machine (including putting `herdr-graph` on `PATH`). For Codex, open an interactive session afterwards and trust the new hook (`/hooks`).

**2. Adopt the coordinator tab.** In any agent pane, say:

> Read docs/onboarding.md in herdr-graph and adopt the tab `main` in workspace `myproject`.

The agent reads the tab, its transcript and its threads history, then shows you up to three kinds of plan:

1. `teamspace adopt`: the workspace becomes a teamspace. No tab is adopted by this step.
2. `seat adopt`: the tab becomes a seat. Graph records the harness, model and arguments it observes.
3. Instructions (optional on Day 1): a draft role (`AGENTS.md`) and standing rules for the seat, taken from what you told that agent in its transcript. Edit the drafts before you say yes. Your repo's `AGENTS.md` and `CLAUDE.md` are not copied; they keep loading as before.

**3. Let the adopted agent pick up its seat.** Because adoption relaunches nothing, a running agent does **not** auto-reload mid-session (immediately after adoption, `roster` will show `instructions: unknown` for it — that is normal):

- To pick up graph instructions right away, run `/seat` inside that adopted tab.
- Otherwise, it picks them up automatically on its next SessionStart (`/clear`, compaction, or restart).
- Verify anytime with `herdr-graph instructions stack main` (`current` means the live session matches HEAD; `stale` means instructions changed since it last loaded).

**4. Adopt the next tab.** Same sentence, with `impl`. This time the agent also proposes who manages the seat (`herdr-graph plan manager set impl main`), and quotes the messages that show it.

**5. Check.** `herdr-graph roster --live --unmanaged` now lists only `review` and `shell`. `herdr-graph roster --live` shows the two managed seats and their live agent status.

Stop here for as long as you like. A half-adopted space is a supported state.

## What changes once a tab is managed

- Closing the tab retires its seat. Undo reopens the tab and restarts its agent (see [Undo, back out & full uninstall](#undo-back-out--full-uninstall) below for the 24 h / 7 d threads resurrection window).
- Renaming the tab in Herdr renames the seat, and the other way round.
- If the agent exits and the pane stays, graph starts an agent in it again, resuming the last session. Shell seats are left alone.
- The node manager's tab is reopened if you close it.
- A Herdr restart needs nothing from you. Graph puts every managed seat back on its pane and restarts its agent; allow about 90 s.

## Day-2 cheat sheet & what's going on

### Which command answers which question?

| Question | Command | Needs daemon? |
|---|---|---|
| Is the daemon healthy? Any stuck/held seats? | `herdr-graph status` | No (shows more if up) |
| Is anything misconfigured (threads, hooks, rules)? | `herdr-graph doctor` | No (checks live if up) |
| What is managed, live, or stale right now? | `herdr-graph roster --live` | Yes (omit `--live` for offline) |
| Which Herdr tabs are still unmanaged? | `herdr-graph roster --live --unmanaged` | Yes |
| Did a seat actually load my latest instructions? | `herdr-graph instructions stack <seat>` | No |
| What committed changes happened recently? | `herdr-graph log [seat <seat>] --limit 20` | No |
| Did a plan/apply fail, reject, or stay in flight? | `herdr-graph ops --unresolved` | Yes |
| Which native sessions / transcripts ran on a seat? | `herdr-graph sessions seat <seat>` | No |
| Which graph seat owns a Herdr pane id? | `herdr-graph who <pane-id>` | Yes |

### Common day-2 edits (all go through plan → confirm → apply)

```sh
herdr-graph plan instructions set seat <seat> AGENTS.md --from <file>      # update a seat's role
herdr-graph plan instructions set teamspace <ts> rules/<name>.md --from <f> # add/edit a shared space rule
herdr-graph plan seat override <seat> --cwd <worktree-path>                # pin a worker's launch worktree
herdr-graph plan manager set <seat> <manager-seat>                         # change who a seat escalates to
herdr-graph plan node-manager set <seat>                                   # move the node-manager role
```

Forgot a plan verb? Run `herdr-graph plan --help`.

## Undo, back out & full uninstall

Pick the tool that matches what you want to reverse:

| Situation | What to run | Effect on running tabs |
|---|---|---|
| Accidentally closed a managed tab | `herdr-graph undo` (human terminal) or `herdr-graph plan undo <act>` (agent) | Reopens the tab and restarts the agent on its original threads seat (see window below). |
| Bad rename, manager change, or instruction edit | `herdr-graph undo` (or `herdr-graph undo --list` then `plan undo <act>`) | Reverts the committed change. (Instruction undo refuses with `repair_required` if the file was edited again since.) |
| Stop managing one tab (keep it running) | `herdr-graph plan seat release <seat>` | Tab, panes, agent, and threads memberships stay untouched; history/transcripts stay in Git. |
| Stop managing a whole workspace (keep it running) | `herdr-graph plan teamspace release <teamspace>` | Workspace, all tabs, and all agents stay untouched. |
| **Pause or fully uninstall herdr-graph** | See step-by-step exit ramp below | Zero tabs closed; returns Herdr and harnesses to plain unmanaged state. |

**Threads resurrection window when undoing a closed tab** (`herdr-graph undo` names the window in its preview):

| Time since the close | What returns |
|---|---|
| under 24 h | everything: memberships, history, pending receipts and invitations |
| 24 h to 7 d | memberships and history; other parties must resend receipts and invitations that were still pending |
| over 7 d | a fresh threads seat; graph re-invites its own channels, other memberships are lost |

**Releasing the node manager:** The node manager can be released only while it is the graph's only live seat. Otherwise move the role first with `herdr-graph plan node-manager set <other-seat>`. Releasing a teamspace holding the node manager works only when no live seat exists outside that teamspace.

**Remember:** Never use `seat retire` or `teamspace retire` to back out — `retire` **closes** tabs and workspaces (including unadopted tabs in a retired workspace).

### Full uninstall / exit ramp (zero tabs closed)

If you decide herdr-graph is not for you and want everything back to plain Herdr:

1. Release every other adopted teamspace first, then release the teamspace holding the node manager last:
   ```sh
   herdr-graph plan teamspace release <teamspace>
   ```
   (Confirm each plan; nothing closes.)
2. Remove harness hooks and skills:
   ```sh
   herdr-graph setup claude --uninstall
   herdr-graph setup codex --uninstall
   ```
3. Unlink the Herdr plugin and stop the daemon (or delete the instance repo if you no longer want the Git history).

## Recipes

Common team shapes, and how each maps to seats. Adopt in the order given.

| Your setup | Adopt | Leave unmanaged |
|---|---|---|
| **Independent agent tabs, you route between them** | Your longest-lived tab first (it becomes node manager), then the others as you go. | Throwaway tabs. |
| **Implementer plus reviewer** | Both tabs. The instruction drafts capture who writes and who only reads. | — |
| **Claude Code plus Codex** | Both; run `setup claude` and `setup codex`. Each seat records its own harness. Shared rules go on the teamspace (`rules/<name>.md`), once. | — |
| **Long-lived coordinator, short-lived workers** | The coordinator. Adopt a worker only if it will outlive its task. | Per-task workers: they end before adoption pays off. |
| **Utility panes** (dev server, logs, git UI) | Optional: a shell tab is adopted with the `shell` harness. | The default. A shell pane inside an agent's tab stays unmanaged in that tab. |
| **Unsupported harness tabs** (`agy`, custom CLIs) | Leave unmanaged (or adopt as `shell` only if you want plain tab tracking without hooks). | The default. |

Workers in their own worktrees: after adoption, `herdr-graph plan seat override <seat> --cwd <path>` records the directory the seat's agent starts in.

Two or more spaces with the same shape: the `template-capture` skill drafts a reusable team template from one or two adopted teamspaces.

## Troubleshooting

- **`herdr-graph: command not found`**: symlink `<repo>/bin/herdr-graph` into `~/.local/bin/herdr-graph` (or add `<repo>/bin` to `PATH`).
- **`herdr-graph` does not know `adopt`**: the binary is old. Run `scripts/build.sh` again.
- **A command exits with status 3**: `apply` was admitted and is still finishing in the background. Do not re-apply; check `herdr-graph op <op>`.
- **A command exits with status 5**: the daemon is not running. Run `herdr-graph daemon --ensure`.
- **`roster` shows `instructions: unknown` right after adoption**: normal for an already-running agent. Run `/seat` in that tab (or wait for its next SessionStart), then check `herdr-graph instructions stack <seat>`.
- **`/seat` in an unmanaged pane** proposes adopting that tab. That is the same flow, started from inside the tab.
- **Graph cannot connect to threads**: `doctor` fails on its `threads` line when the herdr-threads daemon is older than 3.6.0. Upgrade herdr-threads and restart its daemon.
- **`restart held` or `resurrect held` in `herdr-graph status` or `doctor`**: graph could not put a seat back after a restart or an undo. The row names the seat, the pane, the reason and the one command that fixes it. It clears once the seat is back.

Reference: README, [Adopting existing Herdr spaces](../README.md#adopting-existing-herdr-spaces).
