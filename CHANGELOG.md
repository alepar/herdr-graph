# Changelog

## v0.4.1 — 2026-12-07

### Added

- **Warning on retiring an adopted seat or teamspace.** `plan seat retire` and `plan teamspace retire` of an adopted object now warn that the retire closes the tab or the whole workspace, and name the `release` command that stops management without closing anything.
- **Next step after `seat adopt`.** Applying a seat adoption prints a hint to run `/seat` in the adopted tab.
- **`plan --help` lists the plan commands**, with a note to use `release`, not `retire`, for adopted objects. `undo --help` points agents at `plan undo <action>`.

### Changed

- **Faster CLI reads.** On a benchmark instance (6 teamspaces, 30 seats, 30 clones, 250 commits), release build: `doctor` through Herdr about 170 ms to 16 ms, `roster` about 460 ms to 90 ms, `log` on a dormant seat about 400 ms to 70 ms, `list` through Herdr about 50 ms to 10 ms, the `seat` hook prompt about 30 ms to 9 ms.
- **Bounded prediction scans and shorter repository lock holds** (hg-299): unconsumed prediction effects are read with a bounded query, and the main-branch compare-and-swap runs outside the repository lock.
- **Onboarding guide restructured** (`docs/onboarding.md`): a glossary, a node-manager callout before the first adoption, how a running agent picks up its seat, a day-2 cheat sheet, and undo, release and uninstall in one section.
- **Skills.** `graph` and `seat` explain `apply` exit code 3 (still running: poll the admitted operation, do not apply again) and how to monitor; `adopt` gains a preflight and notes on several tabs, worktrees and harnesses. Rerun `herdr-graph setup claude` and `setup codex` to install them.
- Internal restructuring of the plan kinds, threads effects and templates modules, with no change to record formats.

### Fixed

- **Teamspace resurrect and tombstoned clones.** `plan teamspace resurrect` now uses the same rules as release and undo for which clones it revives.
- **Threads seat refusals could be overwritten** by a concurrent inspection of the seat map; refusals are now returned from the inspection itself.

## v0.4.0 — 2026-11-27

### Added

- **Adoption.** `herdr-graph plan teamspace adopt <workspace> [--name] [--project-repo]` and `plan seat adopt <tab> [--teamspace] [--name] [--harness]` bring a live Herdr workspace and tab under graph without relaunching the agent. The seat takes the pane's existing threads seat (so its memberships are kept); the observed harness, model and args are recorded as a seat override. The first adopted seat of a graph becomes the node manager. See README "Adopting existing Herdr spaces".
- **Keyless clones.** Adopted clones are keyless: no continuity key is reserved, linked or put in the launch environment; herdr-threads' own continuity keeps the seat. `CloneRecord.keyless` records the choice.
- **Release.** `plan seat release <seat>` and `plan teamspace release <teamspace>` retire adopted records with mechanism `released` (history kept), drop their bindings and release graph's own channel invitations. The tab, panes, agents and threads seat keep running. Graph-created seats are refused and leave by `seat retire`.
- **Undo of adoption.** Undo of an adoption is a release and never closes a tab.
- **`herdr-graph adopt inspect <tab|pane>`.** Read-only JSON of ids, labels, cwd, git toplevel, agent kind and argv, native session and transcript path, threads seat, status and memberships.
- **`plan seat override <seat> --cwd <path>`.** Sets the seat's launch directory.
- **`adopt` and `template-capture` skills.** `adopt` proposes teamspace adoption, seat adoption, instruction drafts and hierarchy changes for one session at a time, each as an ordinary plan. `template-capture` drafts a team template, seat templates, member `AGENTS.md` and `manager set` plans from one or two adopted teamspaces. Both are installed by `setup claude|codex`.

- **`software-factory` template.** A shipped team template for a project teamspace following [the software factory vision](SOFTWARE-FACTORY-VISION.md). The foreman starts active. The secretary, lead researcher (`researcher` seat template), designer (`designer`) and engineer (`engineer`) start deferred. All members share a `project` thread. The template's `AGENTS.md` is the factory rulebook, rendered for every member, and each member has role instructions. The rulebook is guidance only: graph does not enforce evidence, acceptance, budgets or retirement handoffs. New instances get it from `init --with-examples`. For an existing instance, CREATING_NEW_GRAPH.md describes loading it with `plan template create`.

### Changed

- **herdr-threads 3.6.0.** `third_party/herdr-threads` is pinned at v3.6.0 (protocol 9), superseding v3.1.0. The 3.1.0 to 3.6.0 contract audit is in docs/verification-matrix.md.
- **Undo of a closed keyless tab keeps its threads seat.** A closed keyless seat is reversibly retired for 7 days, and undo resurrects the original seat onto the reopened pane (`ResurrectSeat`) instead of taking a fresh one. Within 24 h of the close everything returns. From 24 h to 7 d memberships and history return; graph re-issues its own seat-wide invitations, and invitations and ACK receipts from other parties, which threads settled at 24 h, are not restored. After 7 d the close is final and undo takes the fresh-seat path as before. The `undo` preview names the window for each seat, and the adoption plan warning says the same. `clone purge` of a closed keyless clone finalizes its seat at once.
- **Herdr restart needs no operator rebind.** After a Herdr restart graph rebinds every graph-managed seat that threads holds unresolved on a pane that still exists, and keeps retrying until it is placed. A fresh keyless start waits until the seat is placed or the 90 s grace ends, then starts; a fresh keyed start never waits. A resumed relaunch, keyed or keyless, waits out the full 90 s grace. Graph-created shell seats are placed, and an agent graph launched but never saw check in is started again.
- **Undo-restored agents are relaunched after they exit.** An undo-restored seat whose agent exits with the pane open now gets the ordinary exited-agent relaunch; the restore epoch's one-launch mark no longer suppresses it.
- **`clones.restart_held` and `clones.resurrect_held`.** `status` lists a seat still held 90 s after a Herdr restart (reason: the rebind refusal, or "rebind did not complete") and a seat whose resurrect threads refused on undo, still reversibly retired 90 s after the first refusal. `doctor` reports them as `restart held` and `resurrect held`. Each names the seat, pane, reason and the remedy `herdr-threads human seat rebind SEAT --pane PANE --operator`, and clears once the seat is back.
- **Older herdr-threads daemons are refused by name.** Graph registers `service_session_v4` with no fallback to v3. A daemon without `service_session_v4` (older than 3.5.0) refuses it; graph reports `herdr-threads daemon refused service_session_v4 (...); upgrade the herdr-threads daemon to >= 3.6.0`. A 3.5.x daemon serves v4, so graph checks the `software_version` in the daemon's published descriptor at discovery and refuses it with `herdr-threads daemon must be at least 3.6.0 (found <version>); upgrade the herdr-threads daemon and restart it`. The doctor `threads` line gives the upgrade step for both. The explicit-endpoint override (`HERDR_GRAPH_THREADS_SOCKET` + `HERDR_GRAPH_THREADS_INSTANCE`) reads no descriptor and skips the version check.
- **`/seat` in an unmanaged pane.** The proposal is now `seat adopt <tab>` for the caller's own tab (`teamspace adopt <workspace>` first when its workspace is not a teamspace) instead of `seat create`, which opened a second tab with a new agent.

### Migration

- **Upgrade herdr-threads first.** The herdr-threads daemon must run 3.6.0 before graph is upgraded: graph needs its `service_session_v4` (`ResurrectSeat`) and the restart-held seat rebind; a daemon older than 3.5.0 refuses the v4 registration, and graph refuses a 3.5.x daemon by its published version. Node schema 19 is one-way (3.3.0 moved the store to 18, 3.5.0 to 19); back up the threads state directory if you might downgrade.
- Rerun `herdr-graph setup claude` and `setup codex` to install the `adopt` and `template-capture` skills and the updated `seat` and `graph` skills.
- Clone records written by this version may carry `keyless`, and retirements may carry the mechanism `released`; older binaries do not know either.

## v0.3.0 — 2026-11-07

### Removed

- **`rebind <clone> --pane <pane>`.** The command is gone, and `/seat` no longer prints accept or rebind commands; the seat skill leaves invitation acceptance to herdr-threads. A clone's pane is found through its herdr-threads seat (see Changed).
- **`content write`.** The daemon command and mutation are gone. The CLI stub keeps its arguments, exits 2 and prints guidance; the stub is removed next release. `RequestKind::ContentWrite` and `Category::Content` stay as legacy variants so old history still reads.

### Added

- **Summaries.** `herdr-graph request complete <rq> --summary-from <file> --covered <a-b>` writes `summaries/<transcript-id>-<a>-<b>.md` into the source seat's folder and completes the request in one commit. An identical retry is a no-op; different bytes are rejected as `summary_conflict`. Not combinable with `--output`.
- **Instruction plans.** `herdr-graph plan instructions set|clear <global|teamspace|seat> [<target>] <file> [--from <path>]` with a unified diff, an affected-seats warning, stale-plan detection and undo (`plan undo <act>`; `repair_required` when the file drifted). `herdr-graph instructions show <scope> [<target>] [<file>]` reads the committed head without a daemon.
- **Admissibility.** Names: seat `AGENTS.md` or `rules/<name>.md` with `<name>` matching `[a-z0-9][a-z0-9_-]*`, no nesting. Content: UTF-8, no control characters other than tab and newline, `\r` only as CRLF, none of the listed invisible or format code points. Dotfiles are ignored. Inadmissible files render as a placeholder and `doctor` warns (`instruction_files`). Plan-time checks also cover `plan template edit` and `plan seat override --section`.
- **Inline instructions.** `seat --instructions` prints the instruction stack rendered from the committed revision (no daemon). `seat --json` gains `instructions`. In a bound pane the SessionStart hook injects a header plus the render, capped at `HOOK_RENDER_CAP` (9000 bytes). Truncation keeps the most specific parts, omits general parts whole (stopping at the first part that does not fit), and ends with a marker line naming the omitted parts and `seat --instructions`. Plans that change rendered content warn when a seat's hook output would exceed the cap. A live or resumed session may hold earlier instruction text until its context is reset.
- **Apply ask rule.** `setup claude` adds `Bash(herdr-graph apply:*)` (and the absolute-binary variant) to `permissions.ask`; `setup codex` writes `rules/herdr-graph.rules`. Setup refuses a rules file it did not write or that was edited since it wrote it; uninstall removes only what setup added and leaves an edited rules file in place. `doctor` `harness_gate` warns when a harness with the owned hook lacks the rule. The plan's relay hint now reads "show this plan to the user, then run `herdr-graph apply <pl> --confirm <hash> --confirmed-by user-relay`; the harness asks the user to approve it". Check that the plan hash in the approval prompt matches the hash above the diff. The control is cooperative; residual vectors are listed in the README, including prompt-skipping modes, rewrapped invocations, direct daemon-socket calls, edited harness settings, direct git commits, cleared marker variables and harness-native project instruction files.
- **Seat failure exit codes.** `/seat` and every other command that calls the daemon now tell a transient outage from a broken graph. Exit 5: graph daemon unavailable (not running, still starting, no well-formed reply); retry later. Exit 6: graph integrity error; not transient, retrying will not help (`seat` also names the node manager to report it to). For `seat` both messages add that the seat context is not loaded, so do not guess your seat; the seat skill carries the matching branch. Among daemon failures, exit 2 means "not inside a Herdr pane" (a command that may start the daemon, such as `plan`, `apply` or `undo`, run outside Herdr, even with the daemon up) or "no instance configured"; a down daemon is exit 5 whatever the environment.
- **Manager seats.** Every seat has a manager it escalates lifecycle issues to: `SeatRecord.manager`, else `TeamspaceRecord.default_manager`, else the node manager (`node_manager_seat` in `graph.toml`). `herdr-graph plan manager set|clear <seat|teamspace> [<manager-seat>]` and `herdr-graph plan node-manager set <seat>` change them through the ordinary plan, confirm and apply flow. The first seat created on a fresh graph becomes the node manager; no plan retires or moves it, and it is reopened when closed. When its pane is moved outside a plan (`herdr pane move`) into a tab no other seat uses, the seat follows: that tab becomes its tab, with a warning; nothing is moved back. Retiring a seat reparents its reports to the nearest surviving manager, and `plan undo` of the retirement restores the pointers; `manager set|clear` and `node-manager set` themselves record no undoable action (plan the reverse change instead). `who` gains a `manager:` chain line, `show <seat>` prints the same line, and `seat.resolve` gains `manager`, `node_manager`, `reports`, `is_node_manager` and `node_manager_duties` (the duties only for the node manager). The shipped `node-manager` template defers to `/seat` for whether a seat holds the role.
- **Templates.** Shipped `node-manager` (seat) and `office` (team) templates.
- **`plan clone purge <clone>`.** Ends a retired clone's undo window and deletes its record. A purged clone that still holds a threads seat or a continuity key stays as an inert tombstone until herdr-threads acknowledges the finalize or key release.

### Changed

- **`seat --json` paths.** `paths.clone_files` is replaced by `paths.data` (context-only files under the seat and clone folders) and `paths.clone_record` (`clone.toml`).
- **`[y/n]` prompts.** `plan` and interactive `undo` refuse to prompt under `CLAUDE_CODE_SESSION_ID`, `CODEX_SESSION_ID`, `CODEX_THREAD_ID` or `HERDR_GRAPH_SEAT`; they print the plan and the relay hint instead.
- **Hydration.** Seats hydrated from an inline member no longer get a seeded copy of the member `AGENTS.md` as their seat `AGENTS.md`.
- **Daemon-free reads removed.** `who`, `ops` (list, get, check-instruction), `request` (list) and `undo` (candidate list) no longer fall back to reading the graph when the daemon is down; they exit 5. `status` keeps its fallback; `show`, `list`, `path`, `instructions show` and `seat --hook-prompt` stay daemon-free readers.
- **Dangling references fail.** References that used to be dropped silently (missing templates, seats and the like) now fail with a graph integrity error naming the broken reference: exit 6 for `seat`, `seat --instructions`, `who`, `show` and `plan`, and `seat` names the node manager to report it to. Plan-time hook-size warnings report such a seat as a warning instead of failing the plan.
- **Clone identity follows the herdr-threads seat.** Each clone holds one threads seat, written once. Graph starts agents with `HERDR_THREADS_CONTINUITY_KEY`, so a restarted or resumed agent returns to the same seat; retirement is reversible, and `plan undo` of a retirement un-retires the original seat with its memberships instead of creating a new one. Restart and restore go through one resume driver. The old clone matcher is removed; its one survivor matches a clone with no threads seat (a shell pane) by its preserved Herdr pane id. Tabs and workspaces are matched by preserved Herdr ids, and the daemon reconnects across `herdr update --handoff`.
- **herdr-threads 3.1.0.** `third_party/herdr-threads` is pinned at v3.1.0 (protocol 9). Graph registers `service_session_v3` for continuity keys, un-retirement and finalization.

### Compatibility

Qualified on Linux x86_64 with Herdr 0.9.5 and herdr-threads 3.1.0. The Herdr 0.9.1–0.9.4 release matrix was not run for this release (hg-aka); those versions are unverified. See docs/verification-matrix.md.

### Migration

**Upgrade herdr-threads first.** On every machine, the herdr-threads daemon must run 3.1.0 before a graph built from this release connects: older daemons refuse `service_session_v3`. The 3.1.0 daemon upgrades its node store to schema 17 one way; back up the threads state directory if you might downgrade. Clone records written by this release carry `threads_seat`, `threads_seat_history`, `seat_intent` and `seat_fact`; older graph binaries do not know these fields, and downgrade is not supported.

Operators of existing graphs: (1) a graph with a dangling reference that used to work now fails with a graph integrity error (exit 6); fix the reference named in the message. (2) Scripts that ran `who`, `ops`, `request list` or `undo` listing without a daemon now get exit 5 instead of output; start the daemon or retry. Scripts that tested for exit 2 on a down daemon should test for 5. (3) An existing graph with a live seat is never assigned a node manager automatically, so every graph command prints `herdr-graph: warning: no node manager is assigned; run herdr-graph plan node-manager set <seat>` on stderr until `plan node-manager set <seat>` is applied.

Existing instances are not migrated automatically. The shipped summarizer template now uses `request complete --summary-from`. Update the instance's summarizer template through `plan template edit`. Seats hydrated earlier from an inline (non-`seat_template`) member, the summarizer included, carry a seeded seat `AGENTS.md` copy that renders last and shadows the edited template: for each such seat run `herdr-graph plan instructions clear seat <name> AGENTS.md`, then apply.

A summary committed with `content write` before the upgrade, whose request was never completed, cannot be completed with `--summary-from` (it is rejected as `summary_conflict`); complete it with `request complete <rq> --output summaries/<file>.md`.

Template edits recorded before this release carry no raw bytes. `plan undo` restores their `AGENTS.md` text when it is admissible, and refuses with `repair_required` when the recorded text is lossy (invalid UTF-8, shown as U+FFFD) or inadmissible; restore such a file by hand or through `plan template edit`.

## v0.2.0 — 2026-10-30

### Added

- **Codex setup.** `herdr-graph setup codex [--uninstall]` installs an owned SessionStart hook in `${CODEX_HOME:-~/.codex}/hooks.json`, plus the `seat` and `graph` skills. `--uninstall` removes what setup added and leaves pre-existing artifacts in place. Codex runs the hook only after you trust it in an interactive session (the startup review or `/hooks`); setup never writes trust.
- **Linux.** The plugin manifest lists `linux`. Tests, fixtures, the long-path socket fallback and the release matrix driver all run on Linux x86_64.

### Changed

- **Seat role comes back after compaction.** Claude and Codex fire SessionStart on startup, resume, clear and compaction, and graph's hook now tells a graph pane's session why it must run the seat skill: a summary of an earlier `/seat` run is not a substitute. The old two-word `run /seat` was mostly ignored, above all after compaction (1 of 4 runs). The new text led to `/seat` in 12 of 12 Claude runs and in a live Codex run.
- **herdr-threads 2.6.4.** Pinned to official v2.6.4 (`cdc8423f`), wire protocol 9, and also verified against a 2.7.0 daemon. Threads 2.4.1–2.6.0 upgrade the threads store one way, to node schema 10.

### Fixed

- **No duplicate after a crash.** Recovery after a daemon crash no longer leaves a duplicate workspace or tab. Herdr can apply a create still buffered from the crashed daemon after recovery has started; graph now closes such a copy when it is still unused. If the copy is in use, graph reports it instead of closing it. A pane from a lost split is not covered.

### Packages

`herdr-graph-linux-x86_64.tar.gz` contains the Linux x86_64 release binary (vendored libgit2), plugin manifest, templates, skills, documentation and source, with the exact threads v2.6.4 source bundled at `third_party/herdr-threads`. `herdr-graph-source.tar.gz` contains the source with the same bundled threads source. `SHA256SUMS` covers both archives. No macOS binary is attached to this release, and the macOS sweep was not rerun at threads 2.6.4.

## v0.1.0 — 2026-10-07

First published release. Version matches the existing Cargo and plugin metadata; no crates.io publication (`publish = false`). Tag targets the reviewed and verified main commit `6c9db8f5d81cf1771d0afd3ea8e1d37a9c8027fa`.

### Changes

- Reusable seat and team templates with independent seats, explicit seat reuse, layered live instructions and runtime precedence: seat instance > team member > seat template > team template > graph defaults > built-ins. SystemDuty replaces profession-role machinery while retaining legacy serialized/CLI aliases and summarizer behavior.
- Human-browsable transcript indexes grouped by registration-time team/seat names and full stable IDs. Immutable registration attribution survives organizational changes; native transcripts are never copied or rewritten.
- Purpose-specific mutation records under `mutations/graph-changes`, `mutations/undoable-actions` and `mutations/transcript-processing`, retaining legacy readers and undo paths.
- Reviewed template instruction edits preserve stable member specialization through renames, name swaps and undo; ambiguous instruction slugs are rejected.
- Updated design, graph-state, authoring and CLI documentation, with preserved historical review artifacts.
- herdr-threads v0.2.9 compatibility, pinned to official release commit `223b61a88625d7f442d22d9b8728dc4b2282b15f` (wire protocol 6).

### Packages and installation

`herdr-graph-macos-aarch64.tar.gz` contains the macOS arm64 release binary, plugin manifest, build script, templates, skills, documentation and bundled source. macOS arm64 is the built and exercised architecture; no Intel macOS or Linux binary is supplied. Requires Herdr >= 0.9.1.

`herdr-graph-source.tar.gz` contains source with the exact threads v0.2.9 source bundled at `third_party/herdr-threads`; neither asset relies on the repository's absolute local dependency symlink. `SHA256SUMS` covers both archives. `RELEASE-PROVENANCE.json` inside each package identifies both commits. Dependencies from crates.io still require Cargo's cache or network for a source build.

Verify checksums, extract the chosen archive, then follow `README.md`. The prebuilt binary is `herdr-graph/bin/herdr-graph`. It is built with vendored libgit2 to avoid a Homebrew runtime dependency. Source builds use `scripts/build.sh`; to reproduce the portable binary, run `LIBGIT2_NO_VENDOR=0 cargo build --locked --release --bin herdr-graph --features libgit2-sys/vendored`, then copy `target/release/herdr-graph` to `bin/herdr-graph`. Link/setup commands are deliberate local actions and can activate the plugin; release publication does not install or restart anything. GitHub's automatic source archives retain the original absolute symlink: use the attached bundled source archive for portable builds.

### Compatibility and migration

Back up both the instance Git repository and SQLite journal before upgrading. There is no eager relocation: legacy transcript/request/action/operation paths remain readable and existing records update in place. Old compensation paths remain valid. New transcript folders retain registration-time names; legacy attribution stays unknown. Native transcript/history bytes remain untouched.

Older binaries cannot discover newly grouped records; downgrade discovery is unsupported. Saved plans can require re-planning. Direct template instruction writes must use `template edit`. Template create/edit documents reject colliding instruction slugs (including inverse documents); existing stored templates remain readable. Previously lost instruction text is not reconstructed. Existing native resume/replacement limits remain.

Targeted duplicate/corrupt IDs error; full enumeration detects history-wide corruption. Only documented layout depths are supported. No large-history latency benchmark is claimed. The graph's SQLite journal remains authoritative for live/rejected/failed/cancelled operation lifecycle.

### Verification and limits

Implementor's fresh merged-main default suite: 670 passed, 0 failed, one intentionally ignored release-build packaging test. Earlier default/no-default/test-support/private-server matrices and task reviews are recorded in [the integration handoff](https://github.com/alepar/herdr-graph/blob/6c9db8f5d81cf1771d0afd3ea8e1d37a9c8027fa/docs/releases/2026-10-07-agreed-fixes-handoff.md). The final member-rename correction has six red/green regressions and an approved scoped re-review.

Two opt-in isolated real-threads daemon tests actually ran and passed. They use synthetic public-hook registration and manual cooperative CLI invitation acceptance/read/ACK; ACK proves receipt/dispatch, not completed processing. Native model launch/bootstrap/root-agent/summarizer behavior remains unexercised. No live service or plugin was restarted.

Release-owner checks on a clean exported bundle: `cargo test --locked --offline` reports **670 passed, 0 failed, 1 ignored**; the normally ignored release-build packaging regression was separately run and **passed (1/0/0)**. The vendored optimized build succeeded, and its isolated release integration sweep reports **7 passed, 0 failed**. Formatting and source-byte comparisons passed. Binary reports 0.1.0, is Mach-O arm64, passes ad-hoc signature verification and links only macOS system libraries. Both downloaded draft archives are compared byte-for-byte and checked against SHA256SUMS before publication.

### Publication policy for this first release

Keep Cargo/plugin versions aligned. Publish an annotated `v<version>` tag on the exact verified commit after integration ownership transfer. Build locked from a clean export with pinned dependency source; supply platform and source archives plus checksums. Create a GitHub draft, upload and verify downloaded assets before publication. The release notes serve as this release's changelog. Do not claim platforms or integration cells that were not exercised.

