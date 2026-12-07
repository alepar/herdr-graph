# Verification matrix

Which contract behaviours of herdr-graph are checked against what. Written by hg-zmi.19; the README's
"Verification matrix" section summarises this file.

## Threads pin: v3.6.0 and the 3.1.0 to 3.6.0 contract audit (2026-11-26, hg-lnw.6)

Graph pins official threads v3.6.0 `7c3c09082e8894ebceec9c060b769b07e359a2ad` (annotated tag `5bcb8a7b5f2ef0c1d0fd88b3b21870256e389852`), superseding v3.1.0. Wire `PROTOCOL_VERSION` stays 9 and `service_session_v1`..`v3` stay accepted. The node store is schema 19 (one-way: 3.3.0 moved it to 18, 3.5.0 to 19; 3.6.0 has no schema change). `Cargo.lock` resolves `herdr-threads` to 3.6.0 with no other dependency change. The graph library and binaries build against 3.6.0 with no source change (`cargo build`, `cargo build --all-features`). One test-only break: the fake service daemon in `src/threads/service_tests.rs` matches `ServiceOperation` exhaustively, and the enum has carried `ResurrectSeat` since 3.5.0, so it now answers that operation `Unsupported` like the other v3 lifecycle calls it does not model. At the pin commit the graph client still registered `service_session_v3`; hg-lnw.7 moved it to `service_session_v4` and calls `ResurrectSeat`. Daemon requirement once that lands: herdr-threads daemon ≥ 3.6.0. A daemon older than 3.5.0 refuses the v4 registration, and graph's registration-failure path reports it (no fallback to v3); 3.5.x serves v4, so graph's discovery refuses it by the descriptor's `software_version` (hg-lnw.25).

Audit, from the herdr-threads CHANGELOG and source at each tag (3.1.0 to 3.5.0 from spec §2 of the hg-lnw design, at v3.5.0 `6aa914a`; 3.6.0 from `git log v3.5.0..v3.6.0` and the source at `7c3c090`). Graph's only threads CLI call is `thread list --seat` (`src/cli/adopt.rs`); every other call goes through the public service client.

| Release | Change graph depends on | Graph action |
|---|---|---|
| 3.1.1 | binding cursor starts at the seat's furthest-offered notice; renumbered-socket reads as daemon-not-running (exit 3) | none |
| 3.1.2, 3.2.0, 3.2.1, 3.4.0, 3.4.1 | harness and text changes; `thread list --seat` unchanged | none |
| 3.2.2 | person commands refused in an agent environment; operator repairs unaffected | none (graph runs no `human` command) |
| 3.3.0 | node schema 18, one-way | daemon migration note |
| 3.5.0 | node schema 19, one-way; every `Closed` retirement reversible, keyless included (7 d, obligations settle at 24 h); `service_session_v4` with `ResurrectSeat`; keyless `FinalizeRetirement` allowed (store-level, v3 too); new `RepairHistory.decision_kind` strings; test env `HT_TEST_OBLIGATION_EXPIRY_MS`, `HT_TEST_KEYLESS_FINALIZE_MS` (test-support builds) | keyless undo resurrects (spec §3, hg-lnw.4); daemon migration note; purge path keeps working |
| 3.6.0, U1 (ht-lzhi) | `PersistentServiceClient::with_level(ServiceSessionLevel::V4)` registers `service_session_v4`; default stays V3; a daemon that does not serve the level refuses at register, no fallback. `submit` and replay refuse an operation above the client's level locally (`ServiceSessionLevel::required_by`: `ResurrectSeat` needs V4), before journaling, so the operation key is not consumed | the real adapter builds its client with `with_level(V4)` (hg-lnw.7) |
| 3.6.0, U2 (ht-0f0r) | `ResurrectSeat { seat, target, host, replace, operation }` (v4, no new field) also restores a seat left unresolved and held by a Herdr restart, onto its own saved pane. New `ServiceResult::SeatAlreadyResolved(SeatId)` (wire `seat_already_resolved`) when a resumed session reattached first: nothing changed. Refusals: seat not reversible and not held on that pane, other pane, or a host kind that does not restore saved targets → `NotFound`; recovery reconciliation of the current host epoch not finished, or a kept continuity claim on the target → `ServiceBusy` (retry); `replace` set on a held seat → `InvalidRequest`. A hook whose continuity claim loses the race checks in onto the pane's owner | `rebind_held_seat` = `ResurrectSeat` with `replace: None` (spec §4); the adapter maps `SeatAlreadyResolved` to done and `ServiceBusy` to transient (hg-lnw.7). The adapter's `restore_outcome` matches `SeatAlreadyResolved` explicitly; no catch-all arm reads it |
| 3.6.0, other | macOS Codex queue wake (ht-8t52), herdr-core 0.1.22 added to tested releases, macOS symlinked-path canonicalization; no store schema change; peer wire frozen | none |

ResurrectSeat at 3.6.0 still carries ht-eu3v's semantics with the windows hg-lnw.2's fake models: `src/store/seats/reversible.rs` is unchanged since v3.5.0, with `OBLIGATION_EXPIRY_MS` = 24 h (pending ACK requests and ordinary invitations settle as recipient-retired) and `KEYLESS_FINALIZE_MS` = 7 d (the retirement becomes final), overridable in test-support builds through `TEST_OBLIGATION_EXPIRY_ENV` (`HT_TEST_OBLIGATION_EXPIRY_MS`) and `TEST_KEYLESS_FINALIZE_ENV` (`HT_TEST_KEYLESS_FINALIZE_MS`).

Authority: in 3.6.0 both the resurrect and the restore case run `reversible::require_v4_authority`, which accepts a keyless seat (no continuity key) from any v4 service session and requires the key owner for a keyed seat (`src/store/seats/operator.rs` `service_case_of`, `src/store/seats/reversible.rs`). hg-lnw.7 checked it against the shipped code at `7c3c090`: in `mutate_operator_guarded` the service actor's `service_case_of` (resurrect, held-seat restore or already resolved) is followed by `require_v4_authority` for every case, and the check reads only the seat's current continuity key (`continuity_keys::key_of_seat`), not when or by whom the seat was adopted, so a keyless seat adopted before the upgrade qualifies from any v4 session.

ResurrectSeat op-key idempotency (hg-lnw.7, same code): the daemon runs the decision in `execute_idempotent_transaction` under the service session's scope (`service:<instance>:<author>`) with a digest of the typed operator command (seat, target, host, replace, key). A success is stored and a replay under the key returns it; the same key with a changed payload (another `replace`, pane or seat) is refused `OperationPayloadMismatch`; a refusal rolls the transaction back and stores nothing, so a retry under the same key is a fresh decision. Graph's client intent journal keeps a definitive refusal as the key's completion, which `mutate` would replay once; the adapter forgets it after every restore refusal, so a `NotFound` or `StaleHostObservation` retried under the same key reaches the daemon again. `ServiceBusy` and a dropped call keep the intent pending and replay its original envelope. A changed payload needs a new key, which the resurrect executor's key (`resurrect:<clone>:<epoch>:<replace or none>:<refusal count>`) provides. The adapter maps the answers per the hg-lnw.14 split: `SeatResurrected` done, `SeatAlreadyResolved` already resolved (done), `ServiceBusy` (and `StoreBusy`), `StaleHostObservation`, transport trouble and an unknown outcome transient; `NotFound`, `Unauthorized`, `TargetAlreadyOwned`, `InvalidRequest` (also `OperationPayloadMismatch`), `Unsupported` (also a refused v4 registration) and `InstanceMismatch` definitive. Graph registers `with_level(ServiceSessionLevel::V4)`; a pre-3.5.0 daemon's `unsupported service capability` refusal is the named error `herdr-threads daemon refused service_session_v4 (...); upgrade the herdr-threads daemon to >= 3.6.0`, shown by the `threads` status component and the doctor's `threads` check with the upgrade step.

## v0.4.1 qualification: threads 3.6.0 (2026-12-07)

Run in the `hg-build` toolbox on Linux x86_64 with Herdr 0.9.5, at `82d5cc0`. The Herdr release matrix did not run (hg-aka).

| Tier | Result |
|---|---|
| 1 `cargo test` | 1705 passed, 0 failed, 1 ignored |
| 2 `--no-default-features` | 1702 passed, 0 failed, 1 ignored |
| `--features test-support` | 1731 passed, 0 failed, 1 ignored |
| 3 `--features private-herdr -- --test-threads=1` | 1795 passed, 0 failed, 6 ignored |
| 5 real threads (`threads_real`) | 9 passed, 0 failed |
| scripts (`unittest`) | 35 passed |

No test rig was left running.

## v0.4.0 qualification: threads 3.6.0 (2026-11-27)

Run in the `hg-build` toolbox on Linux x86_64 with Herdr 0.9.5, on the tree merged as `a59a39b` (hg-lnw on top of adoption, hg-ihi). The Herdr release matrix did not run (hg-aka), so Herdr 0.9.1-0.9.4 are unverified for this release.

| Tier | Command | Result |
|---|---|---|
| 1 | `cargo test` | 1688 passed, 0 failed, 1 ignored |
| 2 | `cargo test --no-default-features` | 1685 passed, 0 failed, 1 ignored |
| test-support | `cargo test --features test-support` | 1714 passed, 0 failed, 1 ignored |
| 3 | `cargo test --features private-herdr -- --test-threads=1` | 1778 passed, 0 failed, 6 ignored |
| 5 | `HG_REAL_THREADS=1 cargo test --features private-herdr --test threads_real -- --test-threads=1` | 9 passed, 0 failed |
| scripts | `python3 -m unittest discover -s scripts/tests` | 35 passed |

No test rig was left running. Known open item: `e2e_cold_restart_attended_keeps_clones_on_their_seats` timed out in two earlier full serial runs on the branch and has no root cause (hg-mn3); it passed in this run.

## v0.3.0 qualification: threads 3.1.0 (2026-11-07)

Graph pins official threads v3.1.0 `482e0d2f8de761d7d31e562faf38c06bdab5f30e` (annotated tag `4fea9a5eddc0f4b145b388b42abb6fe2e1e1f00b`), superseding v3.0.0. Wire protocol stays 9; the threads node store is schema 17 (one-way). Graph registers `service_session_v3`, so the threads daemon must be 3.1.0 before graph connects. Run at main `f9f5bdd` on Linux x86_64 (Fedora 44) in the `hg-build` toolbox with Herdr 0.9.5.

| Tier | Result |
| --- | --- |
| `cargo test` | 1316 passed, 0 failed, 1 ignored |
| `cargo test --no-default-features` | 1312 passed, 1 failed, 1 ignored |
| `cargo test --features test-support` | 1341 passed, 0 failed, 1 ignored |
| `cargo test --features private-herdr -- --test-threads=1` | 1379 passed, 1 failed, 6 ignored |
| `HG_REAL_THREADS=1 … --test threads_real` | 3 passed (pinned v3.1.0 build), 3 passed (installed 3.1.0 daemon) |
| `cargo test --test packaging -- --ignored build_script_places_binary` | 1 passed |
| `python3 -m unittest discover -s scripts/tests` | 35 passed |
| `scripts/herdr-release-smoke --versions 0.9.1 … 0.9.5` | not run to completion (see below) |

The two failures are known flakes outside this release's changes: `session_end_flows_to_transcripts` times out under full-suite load (5/5 alone, 5/5 as the whole `daemon_composed` file; hg-yu6), and `private_process_info_is_shell` samples the shell mid fork/exec (hg-5it). No test rig leaked after any run.

Qualification found two regressions from the threads-seat-identity merge, both fixed before the release:

- `e2e_daemon_kill_mid_op_recovers_no_duplicates` failed about 2 runs in 3 (3/3 before the merge). Live refs were compared on the full Herdr incarnation, including the per-daemon connection generation, so a daemon restart dropped refs that still named the same server's objects and duplicated a seat's pane. Fixed in 5278a66 (`Incarnation::same_server`); 10/10 alone after.
- `e2e_close_then_undo_keeps_the_seat_and_memberships` failed about 1 run in 5. Threads 3.1.0 reads every membership of a retired seat as Retired; the invitation poll recorded that as the invitation's state. Fixed in 5ad9cea; 17/17 alone after.

Herdr release matrix: every suite on 0.9.1–0.9.5 stops after its first test, because the matrix's cleanup and diagnostic gates predate the test-root watchdog (hg-aka). v0.3.0 is therefore qualified on Herdr 0.9.5 only; 0.9.1–0.9.4 are unverified for this release. The matrix's `SUITES` inventory is updated to 38 + 7 + 3 cases.

Not covered by any tier: Herdr live handoff (not runnable on a private rig) and a threads cold restart with a graph client attached.

## Threads 2.6.4 qualification and session-context re-injection (2026-10-29)

Graph pins official threads v2.6.4 `cdc8423f51417670426a798d529d394d36fdafb9` (annotated tag `c5b35ad8be314069da471536e31d3581be0c755d`), superseding v2.3.1. Wire protocol stays 9 and node schema is 10, with one-way store upgrades in 2.4.1 (schema 8), 2.4.2 (9) and 2.6.0 (10). Graph compiles against the API with no production change; the lockfile change is the threads version only. All targets and features also compile against v2.7.0, which is in qualification. The real-threads tier passes against a v2.7.0 daemon (2/2), which is the version installed on blacky.

| Tier (Linux x86_64, Herdr 0.9.5) | Result |
| --- | --- |
| `cargo test` | 699 passed, 0 failed, 1 ignored |
| `cargo test --no-default-features` | 696 passed, 0 failed, 1 ignored |
| `cargo test --features test-support` | 715 passed, 0 failed, 1 ignored |
| `cargo test --features private-herdr -- --test-threads=1` | 746 passed, 0 failed, 6 ignored |
| `HG_REAL_THREADS=1 … --test threads_real` | 2 passed (v2.6.4), 2 passed (v2.7.0) |
| `python3 -m unittest discover -s scripts/tests` | 35 passed |
| `scripts/herdr-release-smoke --versions 0.9.1 … 0.9.5 --jobs 2` | 185/185, all cleanup and diagnostic gates clean |

The first full run failed one test, `readme_has_required_sections`, because the README heading was renamed to "Claude and Codex setup". It passes after updating the expected heading; that rerun covered `--test packaging` only.

Session context after compaction. Graph's SessionStart hook prints the `/seat` prompt in a graph pane. Claude fires SessionStart with source `startup`, `resume`, `clear` and `compact`, and Codex 0.163 does the same. The checks:

- Claude 2.1.312, headless (`claude -p`, `/compact` on resume). `SessionStart:compact` re-runs graph's hook, and its output lands after the compact boundary. The old text `run /seat` led to `/seat` in 1 of 4 opportunities, and never after compaction. The new text says why and that a summary is not a substitute. With it, `/seat` ran 12 of 12 times: at start and again after compaction in each of 6 sessions. All 6 then answered with the codeword from the stub seat's AGENTS.md.
- Codex 0.163.0, interactive in a throwaway Herdr tab. Graph had no Codex hook before; `setup codex` adds one to `hooks.json` that returns `additionalContext`. After trusting it through `/hooks`, startup ran the seat skill, and so did `/compact` followed by a prompt. The rollout carries the hook text twice, and Codex answered with the stub seat's codeword. The profile's `hooks.json` and `config.toml` were restored to their exact prior bytes afterwards.

Both runs used a stub `herdr-graph` on PATH that returns a bound seat, since this machine has no graph instance. A real `seat.resolve` reply was not exercised in these sessions.

## Threads 2.3.1 qualification (2026-10-23)

Graph pins official threads v2.3.1 `bdb0c5a5ac4623dc3a3187d53f6b20f814bd4144` (annotated tag `558ae85fc7594fde685b120dda8a15dde14a83cb`), protocol 9, superseding v2.0.4. Consumed public API delta from v2.0.4: `BindingPresence` gains optional, defaulted `binding_id`/`native_session`/`provenance`; `CheckInMode` gains `Fork`; capabilities `seat.binding_details_v1` and `handoff.launch_directories_v1` are added. Graph constructs and matches neither type, and no graph production code changed for the dependency. The lockfile change is the threads package version plus `tempfile`'s `getrandom` 0.4.3 → 0.3.4 from re-resolution.

Run on Linux x86_64 (Fedora 44) with Herdr 0.9.5; this is the first Linux run. It required making the fixtures and the long-path socket fallback use `/tmp` off macOS (macOS keeps `/private/tmp`), Linux-compatible `ps` arguments in the isolation reaper, and `linux` in the plugin manifest's `platforms`.

| Tier | Result |
| --- | --- |
| `cargo test` | 694 passed, 0 failed, 1 ignored |
| `cargo test --features test-support` | 710 passed, 0 failed, 1 ignored |
| `cargo test --features private-herdr -- --test-threads=1` | 741 passed, 0 failed, 6 ignored |
| `HG_REAL_THREADS=1 … --test threads_real` (threads built from the pinned submodule) | 2 passed, 0 failed |

No `hg-`/`hgt-` roots remained under `/tmp` afterwards. Tier 4 real agents was not run.

The release matrix driver now also runs on Linux. Its first Linux run (Herdr 0.9.1–0.9.5) failed 1 case on 0.9.2: an intermittent duplicate workspace after a mid-operation daemon kill. Graph's lost-response recovery could snapshot Herdr before Herdr applied a create still buffered from the killed daemon. Commit `7110552` closes such late workspace and tab copies; panes from a lost split remain uncovered. The rerun passed **185/185** with clean cleanup and diagnostic gates. See [herdr-release-matrix.md](validation/herdr-release-matrix.md#linux-x86_64-run-at-threads-v231--2026-10-23). The macOS sweep has not been rerun at v2.3.1.

## Replacement threads 2.0.4 qualification (2026-10-18)

Frozen graph `1005d04657a260dc89a55d3b1d37ce6b6f7cdb7e` uses official threads v2.0.4 `b83d032a64cb9f665f49806b744f7cc730626819`, protocol 9, macOS aarch64. The replacement matrix adds post-cleanup inspection and retention of Herdr, graph, threads and private plugin diagnostic logs. The earlier matrix below checked only harness output for panics and removed daemon logs; it cannot establish absence of private-daemon panics.

All five Herdr releases **0.9.1–0.9.5 passed 37/37 cases each** (30 graph + 5 API + 2 actual threads): **185 total**. All **15 cleanup gates and 15 diagnostic gates passed**, with **190 owned roots removed**, zero emergency reaping/survivors, and **570 raw diagnostic files (1,686,907 bytes)** retained. Actual binary versions and SHA-256 values matched the official pins. There were no skipped/ignored/filtered matrix cases, Rust panic diagnostics in the inspected streams, timeouts or cancellations.

Focused v2.0.4 validation and exact source/command/count details are recorded in [the current handoff](releases/2026-10-17-threads2-herdr-qualification.md) and [replacement evidence](validation/2026-10-18-threads2-log-qualification/README.md). All-consumer, adapter/reconnect, isolation and driver checks cover the latest exact dependency. Broad Rust feature suites below remain evidence for their recorded v2.0.3 source; no result is relabeled. Native, remote and live-session exclusions remain unchanged.

## Historical threads 2.0.3 qualification (2026-10-17)

Historical Task 4 qualification used graph `d9a50590c6ca3dccc558664d4ed608eb2153605d`, official threads v2.0.3 commit `ded34fa971c18cef81ea1b597097a8ff7cd91eb3`, protocol **9**, and macOS aarch64. The dependency is an exact-release Git submodule; no moving external source checkout is used. Final docs add no executable-source changes. Older dated evidence below remains historical.

| Check | Result |
|---|---|
| all-consumer locked/offline check | pass, exit 0 |
| default | 694 passed, 0 failed, 1 explicit packaging-build ignored |
| no-default | 691 passed, 0 failed, 1 explicit packaging-build ignored |
| test-support, ordinary parallel harness | 710 passed, 0 failed, 1 explicit packaging-build ignored |
| remaining private config/isolation | 16 harness passes: 12 isolation, shell, summary printer, 2 native early returns |
| driver behavioral regressions | 24 passed, 0 errors/skips |
| Herdr 0.9.1 / 0.9.2 / 0.9.3 / 0.9.4 / 0.9.5 | each 30 graph + 5 API + 2 actual threads = 37 passed; 185 total |
| matrix cleanup | all 15 gates clean; 190 owned roots removed; no emergency reaping/survivors |
| fmt / whitespace | pass |

Default/no-default ran at `33be69e`; the controller retained those unaffected passes after the narrowly gated test-only `test-support` subprocess-fixture fix in `d9a5059`. Final all-consumer/test-support/matrix checks cover that final source. The first default and parallel test-support failures remain FAIL in the evidence; the fixes and red/green checks are documented, without relaxing any matrix gate.

Native agents were disabled (`HG_REAL_AGENTS=0`): Claude/Codex config early returns are not launch/resume evidence. The 37-case matrix has no skipped/ignored/filtered cases and does not repeat those native opt-ins. It uses shells, synthetic hooks/transcripts and cooperative CLI acceptance/ACK, with summary completion played through the CLI. Real native bootstrap/root-agent/summarizer inference, credentials, remote continuity, actual restore holds and live-session handoff remain unverified. Restore/epoch fake and hybrid evidence is not relabeled as real remote behavior.

See [the exact commands, per-version checksums, migration limits and rulings](releases/2026-10-17-threads2-herdr-qualification.md), [the 37-case contract](validation/herdr-release-matrix.md), and [the durable evidence bundle](validation/2026-10-17-threads2-qualification/README.md). Graph rebuild/operator restart is required to load protocol-9 code; no source plugin binary was replaced and no live restart was performed. Independent Task 4/whole-branch review and integration remain controller gates.

## Agreed fixes and herdr-threads 0.2.9 (2026-10-07)

Current integration uses herdr-threads **0.2.9**, commit `223b61a88625d7f442d22d9b8728dc4b2282b15f`, annotated tag `v0.2.9`, wire protocol **6**, and private Herdr **0.9.1**. The local checkout and official remote tag match; release metadata and source/API inspection are recorded in [the release handoff](releases/2026-10-07-agreed-fixes-handoff.md). That handoff also records the exact sequential validation commands/counts for reusable templates, dual-layout storage and service integration. Older tables/claims below retain their original dates and evidence.

The private threads fixture registers a synthetic Claude SessionStart through the public hook, then runs explicit cooperative CLI invitation acceptance/read/exact-ID ACK. This proves real daemon/service contracts and isolated production discovery; it does not prove real native agent launch, bootstrap, summarizer execution, root-agent cells or live-session behavior. Unsupported-v2 fallback and waived-ACK behavior are covered by graph adapter/fake tests; no older real daemon is launched. No live services or native instances were changed.

| | |
|---|---|
| date | 2026-10-03 |
| herdr | 0.9.1 (API protocol 22), private server per test, never the user's session |
| code under test | `ca853f3` behavioral fixes, `f9ce9e2` formatting, `43dc14d` isolation-comment repair, `d849baa` unstamped workspace recovery, `2d4578b` golden-path rename wait |
| machine | macOS, aarch64 |
| threads dependency | product code at `2fbe38ee`; checkout ended at `0a532229` (upstream test support/profile changes only). `d254ee5d` supplies live-ACK evidence |

## herdr-threads 0.2.6 compatibility (2026-10-05)

The graph adapter was verified against herdr-threads **0.2.6**, commit `0baf8654`, using wire protocol **6**. Rebuild graph and restart its daemon after upgrading the dependency; the older graph binary uses an incompatible wire version. The October 3 sweep below remains historical evidence.

Required changes: active-only pane lookup now sets `SeatsQuery.include_retired = false`; `ReceiptStatus::NotRequired` maps to a distinct graph `ReceiptState::NotRequired`. A waived ACK never records summarizer dispatch. Existing persisted graph receipt values remain valid. Graph-managed channels are excluded from upstream automatic quiet-channel archival.

| check | result |
|---|---|
| `cargo check --offline --all-targets --all-features` | pass |
| `cargo test --offline --no-fail-fast` | 645 passed, 0 failed, 1 intentionally ignored |
| `cargo check --offline --no-default-features --all-targets` | pass |
| `cargo test --offline --no-default-features --lib threads::` | 48 passed, 0 failed |
| `HG_REAL_THREADS=1 cargo test --offline --features private-herdr --test threads_real -- --test-threads=1 --nocapture` | 2 passed, 0 failed; private real 0.2.6 daemon |
| `cargo fmt --check`, `git diff --check` | pass |

The private service test resolves a seat and registers a synthetic Claude SessionStart through public APIs, then uses cooperative top-level claims for acceptance, reads and exact-ID ACK. It verifies discovery, idempotent channel creation, topic changes, required invitation acceptance, notifications, Pending → Acknowledged receipts, requirement release and ServiceBusy handling. It uses no credentials or live Herdr resources. Human-only service audiences now produce `InvalidRequest: no receipt recipients`; the old human fixture therefore could not exercise agent delivery.

`waived_receipt_is_not_an_acknowledgement` covers wire-to-port mapping, while `service_ack_delivery_records_message_id_and_receipt` includes both Pending and NotRequired recipients and verifies that the request stays Delivered until an actual ACK arrives. Full native agent launch/bootstrap/summarizer execution remains subject to the credential limits documented below. Review found no additional production compatibility gaps.

## Status words

- `verified-real`: a test ran the behaviour against a private real Herdr (tier 3), real agents (tier 4) or real
  herdr-threads (tier 5) and passed on the date above.
- `verified-fake`: tiers 1-2 with fakes (`FakeHerdr`, `FakeThreads`, `ManualClock`) or a real git store/journal without
  Herdr; the unit test path is cited.
- `assumed`: the behavior remains unexercised or was skipped. Never read `assumed` as working.
  Historical defects D1–D3 below have been fixed and their regressions run in the normal suite.

Verification commands (run sequentially; concurrent feature builds can replace the binary used by subprocess tests):

```sh
cargo test --no-fail-fast
cargo test --features test-support
cargo test --features private-herdr -- --test-threads=1
cargo test --no-default-features
HG_REAL_THREADS=1 cargo test --features private-herdr --test threads_real -- --test-threads=1 --nocapture
HG_REAL_AGENTS=1 cargo test --features private-herdr --test config_smoke --test real_agent_smoke -- --test-threads=1 --nocapture
cargo fmt --check
```

## Final follow-up sweep

All five tiers completed with exit code 0. Default/crash/no-default used the same runtime code as the final private run. The additional correction (`2d4578b`) only changes the private golden-path rename wait; the full private tier ran again after it.

| tier | passed | failed | ignored |
|---|---:|---:|---:|
| default | 644 | 0 | 1 |
| test-support | 658 | 0 | 1 |
| private-herdr | 690 | 0 | 6 |
| no-default | 642 | 0 | 1 |
| real-threads | 2 | 0 | 0 |

`cargo fmt --check` and `git diff --check` passed. Counts are test-harness results, not claims that opted-out real-agent tests exercised agents. The opted-in agent attempt verified the shell configuration but skipped Claude/Codex launch-resume and the summarizer flow for absent credentials/private login. Packaging and spikes remain intentionally ignored in the normal sweep.

Durable summary: [followup-verification.json](superpowers/runs/2026-10-02-herdr-graph-implementation/followup-verification.json). The upstream checkout advanced to `0a532229` during verification; its source changes are confined to cfg-gated test support, and its dependency-owned profile does not apply when graph is the Cargo root. Graph dependency production code is unchanged from `2fbe38ee`.

Spikes 1–4 retain their historical private-server evidence from 2026-10-02; they are ignored during the normal sweep.

## Tier-3 flows (`tests/e2e_private_herdr.rs`, real daemon + CLI + private Herdr, harness `shell`)

| contract behaviour | spec § | status | evidence |
|---|---|---|---|
| create teamspace + seats: workspace, tab and pane appear; tokens stamped; env `HERDR_GRAPH`, `_INSTANCE`, `_SEAT`, `_CLONE` in the pane shell; dormant seat gets no tab | 4.1, 4.2 | verified-real | `e2e_create_teamspace_seats_tabs_panes_env` |
| rename a tab: seat renamed, directory moved, `name_history` kept, tab not reverted | 4.3 | verified-real | `e2e_rename_tab_renames_seat_moves_path_history` |
| close a pane: that clone retires, seat and tab stay, closure is undoable | 4.3, 6 | verified-real | `e2e_close_pane_retires_clone` |
| close a tab: seat and all its clones retire, folder archived, undoable "tab closure" | 4.3, 6 | verified-real | `e2e_close_tab_retires_seat_and_clones` |
| close a workspace: every seat of the teamspace retires, dormant ones included, teamspace retires, nothing recreated | 4.3 | verified-real | `e2e_close_workspace_retires_all_incl_dormant` |
| undo a tab closure: seat and clones active again, restored in a NEW tab | 6 | verified-real | `e2e_undo_tab_close_restores_in_new_tab` |
| undo run from a pane of the private Herdr adopts that pane as the restored clone (pane-closure and tab-closure variants) | 6 | verified-real | D1 (fixed by hg-zmi.51): `e2e_undo_from_pane_adopts_caller_pane`, `e2e_undo_tab_close_from_pane_adopts_caller_pane` |
| undo run from a pane bound to another clone adopts the pane; the displaced clone is retired, the pane is never closed | 6 | verified-real | F2 (hg-zmi.54): `e2e_undo_from_bound_pane_adopts_and_keeps_it`, composed `undo_from_pane_bound_to_other_clone_keeps_that_pane` (`tests/daemon_composed.rs`) |
| template edit adding a member opens exactly one new tab, existing members untouched | 5 | verified-real | `e2e_template_edit_adds_member_new_tab` |
| application retire closes the application's exclusive seats and their tabs, a bystander seat stays | 5 | verified-real | `e2e_application_retire_closes_exclusive_seats` |
| events withheld from the daemon (SIGSTOP burst: 60 renames, final rename, pane close) converge from a fresh snapshot | 4.3.1 | verified-real | `e2e_event_loss_reconnect_converges`; whether Herdr buffers or drops the withheld events was not distinguished, so a truly dropped event is not shown at this tier (tier 2: `src/observe/tests.rs`) |
| SIGKILL of the daemon right after three seat ops commit: restart converges, one tab/pane/token per seat, nothing duplicated | 3.6, 4.4 | verified-real | `e2e_daemon_kill_mid_op_recovers_no_duplicates` (the kill lands while effects are in flight; not a deterministic failpoint, those are tier 2) |
| Herdr private-server restart: no mass retirement, no recreation, no duplicate tab/pane; a seatless (shell) clone is recovered on its preserved pane id, a seated clone returns through its threads seat or key reattach (the removed `clone rebind` no longer re-adopts panes) | 4.3.2 | verified-real | `e2e_herdr_restart_no_mass_retirement_no_duplicates` |
| close a tab while the daemon is down: seat `unknown` on restart, not retired, tab not recreated | 4.3.2 | verified-real | `e2e_close_while_daemon_down_unknown_not_recreated` |
| retire a seat's last clone: plan shows the induced `seat.retire` and `runtime.close_tab`; afterwards tab gone, seat retired exactly once, no "observed" closure | 3.3, 4.4 | verified-real | `e2e_retire_last_clone_induced_seat_retirement_once` |
| seat deactivate: tab closed, seat dormant, clones and seat not retired, not recorded as a closure | 4.4 | verified-real | `e2e_seat_deactivate_closes_tab_no_retirement` |
| move a seat's only pane to another (non-seat) tab: clone `reload_required`, seat active + `absent` + `moved_out`, no tab recreated | 4.3 | verified-real | `e2e_move_only_pane_moved_out_no_recreate` |
| move a pane into ANOTHER seat's tab leaves that seat's name and tab label alone | 4.3 | verified-real | `e2e_move_pane_into_other_seat_tab_keeps_that_seats_name` (regression for D3) |
| a rename whose event the daemon never handled (daemon stopped, then killed) is recovered once from the snapshot diff | 4.3.2 | verified-real | `e2e_dropped_rename_recovered` |
| rename a tab while the daemon is down: recorded as an observed rename on restart, not reverted | 4.3.2 | verified-real | `e2e_rename_while_daemon_down_recorded` |
| summary of a closed seat: request routed to the summarizer, ack then complete, file lands in the archived seat folder (`summaries/` only) | 8.2, 3.5 | verified-real | `e2e_summary_lands_in_archived_seat_folder` (the test plays the summarizer; no real agent) |
| restored panes (after a Herdr restart, no `HERDR_GRAPH*` env) resolve via `/seat` and `session-report` through `HERDR_PANE_ID` and the binding | 4.2, 8.1, 9 | verified-real | `e2e_restored_panes_resolve_without_env` |
| `seat override --model`: recorded in the seat, clearing works, pane and tab untouched | 4.5 | verified-real | `e2e_seat_override_model_change_recorded_shell_not_replaced` |
| session replacement after an override (running agent relaunched with the new model) | 4.5 | verified-fake | `src/reconcile/tests.rs` (`ReplaceSession` cases, lines ~500-550); not reachable at tier 3 because a `shell` clone has no occupant and Herdr detects no agent; tier 4 (claude/codex configs) were skipped, see below |
| participation join/leave: seat scope and clone scope (opt-out), duplicates and scope mix-ups refused | 7.1 | verified-real | `e2e_participation_join_leave_scopes` (graph records only; no threads service runs at tier 3) |
| a stale plan applied by a clone is rejected; `ops --unresolved` lists it; `reassign` changes the requester; `cancel` stops reminders and resolves it | 3.7 | verified-real | `e2e_cancel_and_reassign_rejected_op` |
| resurrect a retired seat (`--active`): same seat id, folder out of the archive, tab and pane again, clones active | 2.2, 4.4 | verified-real | `e2e_resurrect_retired_seat` |
| `seat --json` in a bound pane resolves seat, clone, folders; a pane of no seat does not resolve | 9 | verified-real | `e2e_seat_resolution_in_bound_pane` |
| `herdr plugin link` against the private server with its own `HERDR_PLUGIN_STATE_DIR`: actions listed, `[[startup]]` launches exactly one daemon, second `--ensure` keeps the lock pid, the `status` action reports it | 12 | verified-real | `e2e_plugin_link_status_action_single_daemon` (runs `scripts/build.sh`, a release build) |

## Other contract behaviours

| contract behaviour | spec § | status | evidence |
|---|---|---|---|
| plan hash stable, ignores plan id and commit; unrelated commits do not stale a plan, a change to a relied-on object does | 3.3 | verified-fake | `src/plan/tests.rs`: `plan_hash_stable_across_runs_and_key_order`, `unrelated_commit_does_not_stale`, `same_object_change_stales`, `effects_change_without_relied_on_change_stales` |
| stale plan rejected at apply against a real daemon | 3.3 | verified-real | `e2e_cancel_and_reassign_rejected_op` |
| writer crash recovery at every failpoint (real git + journal, subprocess crash) | 3.6 | verified-fake | `tests/writer_crash.rs::crash_at_every_failpoint_recovers`, `tests/daemon_composed.rs` subprocess group (feature `test-support`) |
| crash recovery with the composed daemon against real Herdr | 3.6 | verified-real | `e2e_daemon_kill_mid_op_recovers_no_duplicates` |
| poison ops fail after panic or 3 attempts and the FIFO continues | 3.4 | verified-fake | `src/writer/tests.rs::poison_panic_marks_failed_and_fifo_continues`, `poison_after_three_attempts` |
| git lock handling: stale locks removed on start, contention retried, exhaustion halts the writer | 3.5 | verified-fake | `src/writer/tests.rs::recover_removes_stale_locks`, `lock_contention_retried`, `lock_contention_exhausted_halts_writer` |
| concurrent writers and readers see complete revisions; cancel vs commit linearizable | 3.5 | verified-fake | `tests/writer_concurrency.rs` |
| creation-nonce adoption of a create whose response was lost | 4.2 | verified-fake | `src/reconcile/tests.rs::lost_response_create_adopted_by_nonce`; the real server's nonce label is exercised by every create in tier 3 but a lost response was not induced (`assumed` for the real lost-response path) |
| predictions are single use and discarded when the container remains | 4.4 | verified-fake | `src/observe/tests.rs::prediction_single_use_and_discarded_if_container_remains`, `src/reconcile/tests.rs::predictions_listed_until_consumed` |
| induced closure explained once against real Herdr | 4.4 | verified-real | `e2e_retire_last_clone_induced_seat_retirement_once` |
| transcript coverage merge is order independent; a late older result never shrinks coverage | 8.2 | verified-fake | `src/transcripts/tests.rs`: `coverage_merge_is_order_independent`, `merge_adjacent_and_overlapping_ranges_coalesce`, `late_older_result_never_shrinks_coverage` |
| ACK records `dispatched`, never `completed`; completion records the result | 8.2 | verified-fake | `src/transcripts/tests.rs::ack_records_dispatched_not_completed`, `complete_records_result_and_merges_coverage` |
| ACK then completion through the real CLI and daemon | 8.2 | verified-real | `e2e_summary_lands_in_archived_seat_folder` |
| threads: an acceptance (Required invite) is never fabricated by graph | 7.1 | verified-fake | `src/threads/tests.rs::acceptance_never_fabricated`, `invite_required_for_occupied_clone_on_seat_and_teamspace_channels` |
| threads against a real herdr-threads daemon: channel, invite, membership, notify, release | 7.1 | verified-real | `tests/threads_real.rs::real_threads_channel_invite_membership_notify_release`, run with `HG_REAL_THREADS=1` on the date above: 1 passed (an isolated herdr-threads daemon built from `third_party/herdr-threads`); without the variable the test skips |
| fallback delivery notifies the summarizer channel with the rq id | 7.4 | verified-fake | `src/transcripts/tests.rs::fallback_delivery_notifies_summarizer_channel_with_rq_id` |
| service-ack delivery (graph hands the request to the threads service and waits for its receipt) | 7.4 | verified-real | herdr-threads ht-5nb (introduced at `84de563d`, tested at `2fbe38ee`); `tests/threads_real.rs::real_threads_channel_invite_membership_notify_release` (`HG_REAL_THREADS=1`: Send → Pending → native `ack` → Acknowledged); adapter `src/threads/service_tests.rs::ack::send_request_and_receipt_state_round_trip`; delivery `src/transcripts/tests.rs::service_ack::service_ack_delivery_records_message_id_and_receipt` (default features) |
| composition root: startup order, every kind registered, reminder loop, session end flows to transcripts | 1, 3.7 | verified-fake | `tests/daemon_composed.rs` (in-process) |
| Herdr client against a private server: create tab/panes with env, snapshot, events, reconnect, process info, rejections | 4.1 | verified-real | `tests/herdr_client.rs` |
| plugin manifest, build script, README structure | 12 | verified-real | `tests/packaging.rs` (`plugin_links_into_private_herdr`, `--disabled` link), `e2e_plugin_link_status_action_single_daemon` |

## Handoff regressions (2026-10-03)

| contract behavior | status | evidence |
|---|---|---|
| failed operation finalization halts the writer; resume recovers it, including when the halt marker could not be persisted | verified-fake | `src/writer/tests.rs::poison_finish_failed_error_halts_run_and_resume_finishes`, `corrupt_data_finalization_failure_halts_and_resume_finishes`, `finalization_and_halt_record_failure_remain_recoverable` |
| fast-forward clears resolved and orphaned dirty markers, preserves unresolved edits and per-op identities, and fails without replacing unreadable/malformed marker contents | verified-fake | `src/writer/worktree.rs::tests::dirty_entries_clear_after_resolution_but_keep_unresolved_edits`, `orphaned_edits_do_not_leave_active_dirty_markers`, `malformed_dirty_marker_is_preserved_on_refresh_failure` |
| a seatless attention notice waits durably for the affected seat channel, then delivers once | verified-fake | `src/reconcile/tests.rs::seatless_attention_notice_waits_for_affected_seat_channel`; requester delivery across threads disconnect: `needs_revision_notice_survives_threads_down` |
| completed workspace creation is recovered by its durable nonce after a generation change before stamping, even when another activation changes the desired operation; reused IDs, foreign tokens and ambiguous nonce matches are rejected | verified-fake | `completed_workspace_create_survives_generation_change_before_stamp`, `workspace_nonce_recovery_rejects_reused_ids_foreign_tokens_and_ambiguity`; private daemon-kill regression passed 10 consecutive runs |
| renamed directory assertions wait for `view_rev` to catch up with committed main | verified-real | `e2e_rename_tab_renames_seat_moves_path_history`, `integration_sweep::golden::sweep_golden_path` |
| undo adoption checks wait for the restored clone token, preserving caller pane and displaced clone history under parallel tests | verified-fake | `tests/daemon_composed.rs::undo_from_pane_bound_to_other_clone_keeps_that_pane` |

Upstream live service-ACK evidence is now available in herdr-threads at `d254ee5d`:
[service-send-native.md](../third_party/herdr-threads/docs/validation/service-send-native.md).
Pinned Claude 2.1.287 and Codex 0.159.3 manual initial cells passed SS0/SS1/SS2,
exact-message-ID root ACK, handoff ACK, and child-absence checks. Stored provenance
is `cooperative_top_level` joined to transcript calls. Codex used the per-run
`features.shell_snapshot=false` workaround; upstream driver hardening `ht-l16` remains open.
This is upstream service evidence, not graph's real-agent summarizer flow.

## Harness configurations (hg-zmi.15, `tests/config_smoke.rs`)

| contract behaviour | spec § | status | evidence |
|---|---|---|---|
| `shell` seat: workspace and tab names, pane token, no `StartAgent`, env readable from the pane | 4.1 | verified-real | `config_shell_seat_tab_pane_env`: `CONFIG shell: VERIFIED` |
| `claude` seat: launch with profile args, session resume after a model change | 4.1, 4.5 | assumed | `config_claude_launch_and_resume`: `CONFIG claude: SKIPPED (ANTHROPIC_API_KEY not set)` on the opt-in run; needs `HG_REAL_AGENTS=1`, `claude` on PATH and an explicit `ANTHROPIC_API_KEY`, none used here |
| `codex` seat: launch with profile args, session resume after a model change | 4.1, 4.5 | assumed | `config_codex_launch_and_resume`: `CONFIG codex: SKIPPED (OPENAI_API_KEY not set)` on the opt-in run; needs `HG_REAL_AGENTS=1`, `codex` on PATH and `OPENAI_API_KEY`, none used here |

## Real agents (hg-zmi.16, `tests/real_agent_smoke.rs`)

| contract behaviour | spec § | status | evidence |
|---|---|---|---|
| a real Claude foreman is prompted `/seat` by the SessionStart hook and resolves; its session end creates an rq; a real summarizer acks and completes with coverage | 8, 9, 11 tier 4 | assumed | `real_agent_seat_bootstrap_and_summarizer_flow`: REAL-AGENT: SKIPPED (no `ANTHROPIC_API_KEY`; private `claude auth status` reports no login) with `HG_REAL_AGENTS=1`; the end-to-end agent path remains unverified |

## Herdr spikes (`docs/herdr-spikes.md`, `tests/herdr_spikes.rs`, run with `--ignored`)

| contract behaviour | spec § | status | evidence |
|---|---|---|---|
| closing a pane/tab/workspace announces only the container's own event; events are hints, never state | 4.3.1 | verified-real | spike 1; relied on by every tier-3 close flow |
| closing a workspace's last tab closes the workspace | 4.4 | verified-real | spike 2 |
| after a server restart tokens are lost, labels survive, terminal ids change, workspace and pane ids happen to be reused | 4.2 | verified-real | spike 3; confirmed again by `e2e_herdr_restart_no_mass_retirement_no_duplicates` (tokens gone, seatless clones recovered on the reused pane ids) |
| a detached daemon started from `[[startup]]` survives the hook's exit | 1 | verified-real | spike 4; confirmed by `e2e_plugin_link_status_action_single_daemon` |
| `agent_session` for an `agent.start`ed Claude without Herdr's Claude integration | 4.1 | assumed | spike 5: needs `HG_REAL_AGENTS=1` and an API key; never run |
| Herdr live handoff (`server.live_handoff`) keeps bindings | 4.2 | assumed | not exercised (spike 3 note) |

## Known defects found by this suite

These historical product defects were fixed during MVP implementation. Their regression tests run by default in the private-Herdr tier.

- **D1 (fixed by hg-zmi.51): undo adoption of the caller's pane lost a race with the reconciler.** `undo` run from a pane commits with
  `undo.adopt_pane pane=<caller>`; the daemon admits the adopted binding only after the op has committed, but the
  commit wakes the reconciler, which sees the restored clone without a live pane and creates one (a `split_pane`
  after a pane closure, a new tab after a tab closure). The new pane takes the token and the binding; the caller's
  pane stays unbound. Seen in both variants. Fix (hg-zmi.51): `undo.apply` reads the caller pane from Herdr's
  snapshot and the undo commit itself writes the adopted clone as `present` with the full binding (the post-commit
  `admit_adopted_binding` watcher is gone); `src/reconcile/planner.rs` stamps the token of a bound live pane
  outside the seat's own tab instead of creating a tab. Code: `src/undo/adopt.rs`, `src/undo/commands.rs`,
  `src/undo/compensate.rs`.
- **D2: no token re-stamp after `clone rebind` (the kind was removed by hg-66u.15; the fix stays in `LiveIndex::pane`).** The reconciler emits `stamp_token` with the clone's creation rev, so
  the effect id (`EffectRecord::identity(op, object, kind, rev)`) equals the original, already `done` effect and nothing
  runs. The binding names the pane but Herdr's pane metadata stays empty, so `LiveIndex::pane` works only through
  the same-incarnation binding, and the token never returns. Spec 4.2 says graph re-stamps tokens on rebind. The same
  collision affects D1's token. Fixed by hg-zmi.50: `clone rebind` attributes the seat to the rebind op, and
  `LiveIndex::pane` (with `tab_for_seat` and `workspace`) honors a `present` rebound pane of an older incarnation.
- **D3: a moved-out seat renames the destination tab.** (fixed by hg-zmi.49) After `pane.move` of seat A's only pane into seat B's tab the
  reconciler's `tab_for_seat(A)` finds that tab through A's token-bearing pane and plans `rename_tab`
  to A's name; the rename is then observed as a user rename of seat B, which becomes "A" (directory
  `A-<suffix>`), so two seats share a name. Moving into a tab that belongs to no seat relabels that tab with A's name
  (observed in a scratch run; `e2e_move_only_pane_moved_out_no_recreate` does not assert the label).

## Notes on what tier 3 could not induce

- A Herdr event that is really dropped (a stopped subscriber is the only way this tier can withhold events; whether Herdr then buffers or drops them was not distinguished). `e2e_event_loss_reconnect_converges`
  and `e2e_dropped_rename_recovered` therefore withhold events from the daemon (SIGSTOP, then SIGKILL for the second)
  and check convergence from snapshots.
- A deterministic crash between two named steps (failpoints need the `test-support` build; those cases are tier 2).
- Session replacement of a running agent (needs a real agent; see the real-agent and harness rows).
- A running herdr-threads service (every tier-3 rig leaves `ensure_thread` effects pending with "herdr-threads is not
  configured"; the rig's `settled()` ignores thread effects on purpose).
