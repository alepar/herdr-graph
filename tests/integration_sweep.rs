//! Root integration sweep (hg-zmi.20): the unknown-unknowns net over the composed daemon.
//!
//! * `golden` (feature `private-herdr`): the goal's main flow end to end, real daemon and CLI against a PRIVATE
//!   Herdr, harness `shell` (the test plays the summarizer through the CLI).
//! * `wiring` (default tier): in-process `compose_with` against FakeHerdr / FakeThreads, one test per seam that no
//!   per-seam bead covers (config values, launch env, harness profiles, record envelopes, capability switch).
//! * `cli_sweep` (feature `test-support`): the real binary against a daemon with fake services.
//!
//! Nothing here touches a live Herdr, live threads or the memory observer.

// Always compiled: `wiring` (default tier) uses `support::node_manager_opt_out`.
mod support;

// =============================================================================================
// golden path
// =============================================================================================

#[cfg(feature = "private-herdr")]
mod golden {
    use super::support;
    use herdr_graph::config::InstancePaths;
    use herdr_graph::daemon::client::Client;
    use herdr_graph::daemon::lock;
    use herdr_graph::herdr::HerdrClient;
    use herdr_graph::ports::herdr::*;
    use serde_json::{Value, json};
    use std::io::Write;
    use std::path::{Path, PathBuf};
    use std::process::{Command, Output, Stdio};
    use std::time::{Duration, Instant};
    use support::private_herdr::PrivateHerdr;

    const BIN: &str = env!("CARGO_BIN_EXE_herdr-graph");
    const WAIT: Duration = Duration::from_secs(40);

    struct Rig {
        herdr: PrivateHerdr,
        instance: PathBuf,
        rt: tokio::runtime::Runtime,
    }

    fn stdout(o: &Output) -> String {
        String::from_utf8_lossy(&o.stdout).into_owned()
    }
    fn stderr(o: &Output) -> String {
        String::from_utf8_lossy(&o.stderr).into_owned()
    }

    fn tstr(v: &toml::Value, path: &str) -> String {
        let mut cur = v;
        for key in path.split('.') {
            match cur.get(key) {
                Some(n) => cur = n,
                None => return String::new(),
            }
        }
        cur.as_str().unwrap_or_default().to_owned()
    }

    struct Row {
        id: String,
        name: String,
        state: String,
        path: PathBuf,
    }

    impl Rig {
        fn start() -> Option<Self> {
            let herdr = match PrivateHerdr::start() {
                Ok(h) => h,
                Err(e) if support::herdr_binary().is_none() => {
                    support::skip(&format!("{e}"));
                    return None;
                }
                Err(e) => panic!("private herdr failed to start: {e:#}"),
            };
            let instance = herdr.root.join("graph");
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            Some(Self {
                herdr,
                instance,
                rt,
            })
        }

        fn command(&self) -> Command {
            let mut c = self.herdr.command(Path::new(BIN));
            c.env("HERDR_GRAPH_INSTANCE", &self.instance);
            c
        }

        fn cli(&self, args: &[&str]) -> Output {
            self.command().args(args).output().unwrap()
        }

        fn cli_ok(&self, args: &[&str]) -> String {
            let o = self.cli(args);
            assert!(
                o.status.success(),
                "{args:?} failed: {}{}",
                stderr(&o),
                stdout(&o)
            );
            stdout(&o)
        }

        /// `plan --json` then `apply --confirm <hash> --confirmed-by user-relay`; returns the plan reply and
        /// the apply output.
        fn plan_apply(&self, words: &[&str]) -> (Value, String) {
            let mut args = vec!["plan", "--json"];
            args.extend_from_slice(words);
            let plan: Value = serde_json::from_str(&self.cli_ok(&args))
                .unwrap_or_else(|e| panic!("plan {words:?}: {e}"));
            let (id, hash) = (
                plan["plan_id"].as_str().expect("plan_id"),
                plan["hash"].as_str().expect("hash"),
            );
            let out = self.cli(&[
                "apply",
                id,
                "--confirm",
                hash,
                "--confirmed-by",
                "user-relay",
            ]);
            let text = format!("{}{}", stdout(&out), stderr(&out));
            assert!(
                out.status.success(),
                "apply {words:?} did not commit: {text}"
            );
            (plan, text)
        }

        fn snapshot(&self) -> HerdrSnapshot {
            let c: HerdrClient = self.herdr.client();
            self.rt.block_on(c.snapshot()).expect("snapshot")
        }

        fn raw_ok(&self, method: &'static str, params: Value) -> Value {
            let c = self.herdr.client();
            self.rt
                .block_on(c.request(method, params))
                .unwrap_or_else(|e| panic!("{method}: {e}"))
        }

        fn tab_labelled(&self, label: &str) -> Option<TabInfo> {
            self.snapshot()
                .workspaces
                .into_iter()
                .flat_map(|w| w.tabs)
                .find(|t| t.label == label)
        }

        fn pane_of(&self, clone: &str) -> Option<PaneInfo> {
            let token = format!("hg={clone}");
            self.snapshot()
                .workspaces
                .iter()
                .flat_map(|w| &w.tabs)
                .flat_map(|t| &t.panes)
                .find(|p| p.metadata.get("hg").map(String::as_str) == Some(token.as_str()))
                .cloned()
        }

        fn wait_until(&self, desc: &str, mut pred: impl FnMut(&Self) -> bool) {
            let deadline = Instant::now() + WAIT;
            while Instant::now() < deadline {
                if pred(self) {
                    return;
                }
                std::thread::sleep(Duration::from_millis(150));
            }
            panic!(
                "timed out ({}s) waiting for {desc}\ndaemon log:\n{}",
                WAIT.as_secs(),
                self.daemon_log()
            );
        }

        fn daemon_log(&self) -> String {
            std::fs::read_to_string(self.instance.join(".graph-local/daemon.log"))
                .unwrap_or_default()
        }

        /// Effects that act on Herdr and are not terminal. Thread effects stay pending here (no threads
        /// service runs in this rig), so they are not waited for.
        fn open_herdr_effects(&self) -> Vec<(String, String)> {
            use herdr_graph::model::effect::EffectStatus::{NeedsRevision, Pending, Unknown};
            const THREADS: [&str; 6] = [
                "ensure_thread",
                "invite",
                "release_requirement",
                "notify",
                "set_topic",
                "deliver_request",
            ];
            let j =
                herdr_graph::journal::Journal::open(&InstancePaths::new(&self.instance).journal)
                    .expect("journal");
            j.effects_with_status(&[Pending, Unknown, NeedsRevision])
                .expect("effects")
                .into_iter()
                // The seat-identity effects (`threads.reserve_key`, `threads.resolve_seat`, ...) are custom
                // kinds named `threads.*`; they also stay pending without a threads service.
                .filter(|e| {
                    !THREADS.contains(&e.kind.as_str()) && !e.kind.as_str().starts_with("threads.")
                })
                .map(|e| (e.kind.as_str().to_owned(), e.object.to_string()))
                .collect()
        }

        fn wait_settled(&self) {
            self.wait_until("the reconciler to settle", |r| {
                Client::connect(
                    &InstancePaths::new(&r.instance).socket,
                    Duration::from_secs(30),
                )
                .is_ok()
                    && r.open_herdr_effects().is_empty()
            });
        }

        fn show(&self, id: &str) -> toml::Value {
            // A seat's `show` appends a `manager: ...` line (spec §4.12) after the record's TOML.
            let text = self.cli_ok(&["show", id]);
            let text: String = text
                .lines()
                .filter(|l| !l.starts_with("manager: "))
                .map(|l| format!("{l}\n"))
                .collect();
            toml::Value::Table(
                text.parse::<toml::Table>()
                    .unwrap_or_else(|e| panic!("show {id} is not toml ({e}): {text}")),
            )
        }

        fn rows(&self, kind: &str) -> Vec<Row> {
            self.cli_ok(&["list", kind])
                .lines()
                .filter(|l| !l.trim().is_empty())
                .map(|l| {
                    let mut f = l.split("  ");
                    Row {
                        id: f.next().unwrap().to_owned(),
                        name: f.next().unwrap_or_default().to_owned(),
                        state: f.next().unwrap_or_default().to_owned(),
                        path: PathBuf::from(f.next().unwrap_or_default()),
                    }
                })
                .collect()
        }

        fn row(&self, kind: &str, name: &str, state: &str) -> Option<Row> {
            self.rows(kind)
                .into_iter()
                .find(|r| r.name == name && r.state == state)
        }

        fn clone_of(&self, seat_id: &str, state: &str) -> Option<Row> {
            self.rows("clones")
                .into_iter()
                .find(|c| c.state == state && tstr(&self.show(&c.id), "seat") == seat_id)
        }

        fn undo_candidates(&self) -> Vec<Value> {
            let v: Value =
                serde_json::from_str(&self.cli_ok(&["undo", "--json"])).expect("undo --json");
            v.as_array().cloned().unwrap_or_default()
        }

        fn pane_sh(&self, pane: &str, cmd: &str) {
            self.raw_ok("pane.send_text", json!({ "pane_id": pane, "text": cmd }));
            self.raw_ok(
                "pane.send_keys",
                json!({ "pane_id": pane, "keys": ["Enter"] }),
            );
        }

        /// Run `cmd` in a graph pane; what it printed lands in a file under the private root.
        fn pane_capture(&self, pane: &str, name: &str, cmd: &str) -> String {
            let file = self.herdr.root.join(name);
            self.pane_sh(pane, &format!("{cmd} > {} 2>&1", file.display()));
            self.wait_until(&format!("{name} output"), |_| {
                std::fs::metadata(&file).is_ok_and(|m| m.len() > 0)
            });
            std::thread::sleep(Duration::from_millis(200));
            std::fs::read_to_string(&file).unwrap()
        }

        /// The CLI as the hook of a graph pane runs it: `HERDR_GRAPH_CLONE` set, a payload on stdin.
        fn session_report(&self, clone: &str, payload: &str) -> Output {
            let mut child = self
                .command()
                .env("HERDR_GRAPH_CLONE", clone)
                .args(["session-report", "--from-hook", "claude"])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap();
            child
                .stdin
                .take()
                .unwrap()
                .write_all(payload.as_bytes())
                .unwrap();
            child.wait_with_output().unwrap()
        }

        /// A shipped template (its `template.toml` in the instance) with every member's harness forced to
        /// `shell`, written to a file.
        fn shell_template(&self, name: &str) -> String {
            let row = self
                .row("templates", name, "-")
                .unwrap_or_else(|| panic!("no template {name}"));
            let text = std::fs::read_to_string(row.path.join("template.toml")).unwrap();
            let mut doc: toml::Table = text
                .parse()
                .unwrap_or_else(|e| panic!("template {name}: {e}"));
            let members = doc
                .get_mut("members")
                .and_then(toml::Value::as_array_mut)
                .expect("template members");
            for m in members {
                let t = m.as_table_mut().unwrap();
                let defaults = t
                    .entry("defaults")
                    .or_insert_with(|| toml::Value::Table(Default::default()));
                defaults
                    .as_table_mut()
                    .unwrap()
                    .insert("harness".into(), toml::Value::String("shell".into()));
            }
            let path = self.herdr.root.join(format!("{name}-shell.toml"));
            std::fs::write(&path, toml::to_string(&doc).unwrap()).unwrap();
            path.to_string_lossy().into_owned()
        }
    }

    impl Drop for Rig {
        /// The daemon is detached and would outlive the test: stop it after an argv check.
        fn drop(&mut self) {
            if let Some(pid) = lock::read_info(&self.instance.join(".graph-local/daemon.lock")).map(|i| i.pid)
                // SAFETY: signal 0 only probes existence.
                && unsafe { libc::kill(pid as i32, 0) } == 0
            {
                let ps = Command::new("/bin/ps")
                    .args(["-o", "command=", "-p", &pid.to_string()])
                    .output()
                    .unwrap();
                let cmdline = String::from_utf8_lossy(&ps.stdout).into_owned();
                if cmdline.contains(BIN) && cmdline.contains(" daemon") {
                    // SAFETY: argv-verified as this rig's daemon.
                    unsafe { libc::kill(pid as i32, libc::SIGKILL) };
                }
            }
            // Everything else that inherited the root marker (pane shells, hook-started daemons).
            support::isolated::reap_root(&self.herdr.root);
        }
    }

    #[test]
    fn sweep_golden_path() {
        let Some(rig) = Rig::start() else { return };

        // init --with-examples, daemon.
        let inst = rig.instance.to_str().unwrap().to_owned();
        let out = rig.cli(&["init", &inst, "--with-examples"]);
        assert!(
            out.status.success(),
            "init: {}{}",
            stderr(&out),
            stdout(&out)
        );
        rig.cli_ok(&["daemon", "--ensure"]);

        // Shell-harness versions of the shipped templates (no agent binaries at tier 3).
        for tpl in ["project-team", "system-summarizer"] {
            let doc = rig.shell_template(tpl);
            rig.plan_apply(&["template", "edit", tpl, "--from", &doc]);
        }

        // Teamspace and both applications.
        rig.plan_apply(&["teamspace", "create", "demo", "--active"]);
        // The first seat created on the node becomes the node manager, which closure never retires: give the
        // rig a dedicated first seat so the seats below are ordinary.
        rig.plan_apply(&[
            "seat",
            "create",
            "nm",
            "--teamspace",
            "demo",
            "--active",
            "--harness",
            "shell",
        ]);
        rig.plan_apply(&[
            "application",
            "apply",
            "project-team",
            "--teamspace",
            "demo",
            "--name",
            "proj",
        ]);
        rig.plan_apply(&[
            "application",
            "apply",
            "system-summarizer",
            "--teamspace",
            "demo",
            "--name",
            "sum",
        ]);
        rig.wait_until("the foreman and summarizer tabs", |r| {
            r.tab_labelled("foreman").is_some() && r.tab_labelled("summarizer").is_some()
        });
        rig.wait_settled();
        assert!(
            rig.tab_labelled("researcher").is_none(),
            "a deferred member gets no tab"
        );

        // Seats activate: tab, pane and the four launch env values.
        let foreman = rig.row("seats", "foreman", "active").expect("foreman seat");
        let fclone = rig.clone_of(&foreman.id, "active").expect("foreman clone");
        let tab = rig.tab_labelled("foreman").unwrap();
        assert_eq!(tab.panes.len(), 1);
        let pane = rig
            .pane_of(&fclone.id)
            .expect("foreman pane carries the clone token")
            .id
            .0;
        assert_eq!(tab.panes[0].id.0, pane);
        let env = rig.pane_capture(&pane, "env-foreman.txt", "env | grep '^HERDR_GRAPH' | sort");
        for want in [
            "HERDR_GRAPH=1".to_owned(),
            format!("HERDR_GRAPH_INSTANCE={}", rig.instance.display()),
            format!("HERDR_GRAPH_SEAT={}", foreman.id),
            format!("HERDR_GRAPH_CLONE={}", fclone.id),
        ] {
            assert!(env.lines().any(|l| l == want), "missing {want} in {env}");
        }

        // /seat resolves from the pane.
        let seat: Value = serde_json::from_str(&rig.pane_capture(
            &pane,
            "seat.json",
            &format!("{BIN} seat --json"),
        ))
        .expect("seat --json");
        assert_eq!(seat["resolution"]["status"], "bound", "{seat}");
        assert_eq!(seat["resolution"]["seat"], foreman.id.as_str());
        assert_eq!(seat["resolution"]["clone"], fclone.id.as_str());

        // Rename the tab in Herdr: the seat is renamed, its folder moves, history is kept.
        rig.raw_ok(
            "tab.rename",
            json!({ "tab_id": tab.id.0, "label": "chief" }),
        );
        rig.wait_until("the seat to be renamed", |r| {
            r.row("seats", "chief", "active").is_some()
        });
        // Committed reads can observe the rename before the derived worktree fast-forward finishes.
        rig.wait_until("the renamed working-tree view", |r| {
            use herdr_graph::ports::store::Store;
            let store = herdr_graph::store::GitStore::open(&r.instance).unwrap();
            herdr_graph::writer::worktree::view_rev(&r.instance) == Some(store.head().unwrap())
        });
        let chief = rig.row("seats", "chief", "active").unwrap();
        assert_eq!(chief.id, foreman.id, "same seat, new name");
        assert!(
            chief.path.exists() && !foreman.path.exists(),
            "folder moved {} -> {}",
            foreman.path.display(),
            chief.path.display()
        );
        assert!(
            rig.show(&chief.id)["name_history"]
                .to_string()
                .contains("foreman")
        );
        rig.wait_settled();

        // The seat's session: a fake transcript, reported the way the SessionStart hook does.
        let transcript = rig.herdr.root.join("foreman-session.jsonl");
        let body =
            "{\"role\":\"user\",\"text\":\"hello\"}\n{\"role\":\"assistant\",\"text\":\"hi\"}\n";
        std::fs::write(&transcript, body).unwrap();
        let payload = format!(
            r#"{{"session_id":"sess-1","transcript_path":"{}","cwd":"/tmp","source":"startup"}}"#,
            transcript.display()
        );
        let rep = rig.session_report(&fclone.id, &payload);
        assert!(
            rep.status.success() && stderr(&rep).is_empty(),
            "session-report: {}",
            stderr(&rep)
        );
        rig.wait_until("the session on the clone", |r| {
            r.show(&fclone.id)["sessions"].as_array().is_some_and(|s| {
                s.iter()
                    .any(|s| s["native_session_id"].as_str() == Some("sess-1"))
            })
        });

        // Close the last pane: pane -> tab -> seat, retired once, one act_.
        rig.raw_ok("pane.close", json!({ "pane_id": pane }));
        rig.wait_until("the seat to retire", |r| {
            tstr(&r.show(&chief.id), "lifecycle") == "retired"
        });
        rig.wait_settled();
        let archived = rig
            .row("seats", "chief", "retired")
            .expect("retired seat listed")
            .path;
        assert!(
            archived.to_string_lossy().contains("/archive/"),
            "{}",
            archived.display()
        );
        let all_acts = rig.undo_candidates();
        let acts: Vec<Value> = all_acts
            .iter()
            .filter(|c| c["kind"] == "closure_cascade")
            .cloned()
            .collect();
        assert!(
            acts[0]["summary"]
                .as_str()
                .unwrap()
                .contains("1 seat, 1 clone"),
            "{acts:?}"
        );
        assert_eq!(acts.len(), 1, "exactly one act for the cascade: {acts:?}");
        let act = acts[0]["act"].as_str().expect("act id").to_owned();
        assert!(act.starts_with("act_"), "{act}");

        // A transcript request exists. No threads daemon runs here, and the summarizer shell has no agent
        // occupant, so the request cannot be delivered: it stays pending with a recorded reason (the delivery
        // path itself is tier 2 / tier 5).
        rig.wait_until("a pending request", |r| {
            r.cli_ok(&["request", "list", "--pending"]).contains("rq_")
        });
        let line = rig.cli_ok(&["request", "list", "--pending"]);
        let mut cols = line.split_whitespace();
        let (rq, status, tr) = (
            cols.next().unwrap().to_owned(),
            cols.next().unwrap().to_owned(),
            cols.next().unwrap().to_owned(),
        );
        assert!(rq.starts_with("rq_") && tr.starts_with("tr_"), "{line}");
        assert!(
            line.contains(&format!("0-{}", body.len())),
            "the request covers the transcript: {line}"
        );
        let rq_doc = rig.show(&rq);
        eprintln!(
            "GOLDEN delivery: status={status} undeliverable={:?} attempts={}",
            rq_doc.get("undeliverable"),
            rq_doc["delivery"]["attempts"]
        );
        assert!(
            status == "pending" || status == "delivered",
            "pending with a reason, or delivered by the configured capability: {line}"
        );

        // ACK records dispatch, never completion.
        assert_eq!(
            rig.cli_ok(&["request", "ack", &rq]).trim(),
            format!("{rq} dispatched")
        );
        let acked = rig.show(&rq);
        assert!(
            acked["delivery"].get("dispatched_at").is_some(),
            "dispatched_at set: {acked}"
        );
        assert_ne!(tstr(&acked, "status"), "completed");

        // The summarizer completes with the summary file; the daemon stores it in the archived seat folder
        // (summaries/ only) and completes the request in one commit.
        let summary = rig.herdr.root.join("summary.md");
        std::fs::write(&summary, "# hello\nthe user said hello\n").unwrap();
        let covered = format!("0-{}", body.len());
        let stored = format!("summaries/{tr}-{covered}.md");
        assert_eq!(
            rig.cli_ok(&[
                "request",
                "complete",
                &rq,
                "--summary-from",
                summary.to_str().unwrap(),
                "--covered",
                &covered
            ])
            .trim(),
            format!("{rq} completed")
        );
        assert_eq!(
            std::fs::read_to_string(archived.join(&stored)).unwrap(),
            "# hello\nthe user said hello\n",
            "landed in the archived folder {}",
            archived.display()
        );
        assert_eq!(tstr(&rig.show(&rq), "status"), "completed");
        let coverage = rig.show(&tr)["coverage"].to_string();
        assert!(
            coverage.contains(&format!("end = {}", body.len()))
                || coverage.contains(&body.len().to_string()),
            "coverage recorded: {coverage}"
        );
        assert!(
            !rig.cli_ok(&["request", "list", "--pending"]).contains(&rq),
            "no longer pending"
        );

        // Undo the cascade: the seat and its clone come back, in a NEW tab.
        let (plan, text) = rig.plan_apply(&["undo", &act]);
        assert!(
            plan["rendered"].as_str().unwrap().contains("chief"),
            "{}",
            plan["rendered"]
        );
        assert!(text.contains("committed"), "{text}");
        rig.wait_until("the seat to be active again", |r| {
            tstr(&r.show(&chief.id), "lifecycle") == "active"
        });
        rig.wait_until("the restored clone's pane", |r| {
            r.pane_of(&fclone.id).is_some()
        });
        rig.wait_settled();
        assert_eq!(tstr(&rig.show(&fclone.id), "lifecycle"), "active");
        let restored = rig.tab_labelled("chief").expect("restored tab");
        assert_ne!(restored.id, tab.id, "a new tab");
        assert_eq!(restored.panes.len(), 1);
        let again = rig
            .row("seats", "chief", "active")
            .expect("seat active again");
        assert!(again.path.exists(), "folder is back out of the archive");
        assert!(
            again.path.join(&stored).exists(),
            "the summary went back with the folder"
        );
    }

    #[test]
    fn sweep_software_factory_applies() {
        let Some(rig) = Rig::start() else { return };
        let inst = rig.instance.to_str().unwrap().to_owned();
        let out = rig.cli(&["init", &inst, "--with-examples"]);
        assert!(out.status.success(), "init: {}", stderr(&out));
        rig.cli_ok(&["daemon", "--ensure"]);
        let doc = rig.shell_template("software-factory");
        rig.plan_apply(&["template", "edit", "software-factory", "--from", &doc]);

        rig.plan_apply(&["teamspace", "create", "factory", "--active"]);
        // A dedicated first seat takes the node manager role, so the template's seats stay ordinary.
        rig.plan_apply(&[
            "seat",
            "create",
            "nm",
            "--teamspace",
            "factory",
            "--active",
            "--harness",
            "shell",
        ]);
        rig.plan_apply(&[
            "application",
            "apply",
            "software-factory",
            "--teamspace",
            "factory",
            "--name",
            "proj",
        ]);
        rig.wait_until("the foreman tab", |r| r.tab_labelled("foreman").is_some());
        rig.wait_settled();
        for name in ["secretary", "lead-researcher", "designer", "engineer"] {
            assert!(
                rig.row("seats", name, "dormant").is_some(),
                "{name} dormant"
            );
            assert!(rig.tab_labelled(name).is_none(), "{name} has no tab");
        }

        // The foreman's pane reads the rulebook and its role through the committed instruction stack.
        let foreman = rig.row("seats", "foreman", "active").expect("foreman seat");
        let fclone = rig.clone_of(&foreman.id, "active").expect("foreman clone");
        let pane = rig.pane_of(&fclone.id).expect("foreman pane").id.0;
        let text = rig.pane_capture(
            &pane,
            "foreman-instructions.txt",
            &format!("{BIN} seat --instructions"),
        );
        for want in [
            "# Software factory rulebook",
            "# foreman",
            "responsibility: Maintain the project's direction",
        ] {
            assert!(text.contains(want), "missing {want:?} in {text}");
        }
    }
}

// =============================================================================================
// wiring sweep (default tier): the composed daemon against fakes
// =============================================================================================

mod wiring {
    use herdr_graph::config::InstancePaths;
    use herdr_graph::daemon::DaemonCtx;
    use herdr_graph::daemon::client::{Client, ClientError};
    use herdr_graph::daemon::compose::{Services, compose_with};
    use herdr_graph::daemon::registry::{Registry, Shutdown, shutdown_channel};
    use herdr_graph::herdr::FakeHerdr;
    use herdr_graph::herdr::fake::FakeCall;
    use herdr_graph::journal::Journal;
    use herdr_graph::model::HerdrPaneId;
    use herdr_graph::model::action::ActionRecord;
    use herdr_graph::model::clone::CloneRecord;
    use herdr_graph::model::effect::{EffectRecord, EffectStatus};
    use herdr_graph::model::harness::{Harness, profile};
    use herdr_graph::model::launch::{ENV_CLONE, ENV_GRAPH, ENV_INSTANCE, ENV_SEAT};
    use herdr_graph::model::seat::SeatRecord;
    use herdr_graph::ports::clock::ManualClock;
    use herdr_graph::ports::herdr::{AgentInfo, AgentSession, AgentStatus, HerdrApi};
    use herdr_graph::ports::store::Store;
    use herdr_graph::ports::threads::*;
    use herdr_graph::store::GitStore;
    use herdr_graph::store::init::init_instance;
    use herdr_graph::store::layout;
    use herdr_graph::store::tree::CommitView;
    use herdr_graph::threads::{FakePaneSeatMap, FakeThreads, FakeThreadsSeatView};
    use serde_json::{Value, json};
    use std::path::{Path, PathBuf};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    const WAIT: Duration = Duration::from_secs(20);

    async fn eventually(what: &str, mut cond: impl FnMut() -> bool) {
        let deadline = Instant::now() + WAIT;
        while Instant::now() < deadline {
            if cond() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        panic!("timed out waiting for {what}");
    }

    type Sent = (ThreadRef, Vec<ThreadsSeatRef>, String);

    /// FakeThreads that supports the ACK-required delivery path: `send_request` records its recipients,
    /// everything else is the plain fake. `capability` is what `delivery_capability` reports.
    struct AckThreads {
        inner: Arc<FakeThreads>,
        capability: DeliveryCapability,
        sent: Mutex<Vec<Sent>>,
    }

    #[async_trait::async_trait]
    impl ThreadsPort for AckThreads {
        async fn ensure_thread(
            &self,
            s: ChannelScope,
            t: &str,
            k: &OpKey,
        ) -> Result<ThreadRef, ThreadsError> {
            self.inner.ensure_thread(s, t, k).await
        }
        async fn invite(
            &self,
            t: &ThreadRef,
            s: &ThreadsSeatRef,
            c: herdr_graph::model::clone::InviteConstraint,
            k: &OpKey,
        ) -> Result<(), ThreadsError> {
            self.inner.invite(t, s, c, k).await
        }
        async fn membership(
            &self,
            t: &ThreadRef,
            s: &ThreadsSeatRef,
        ) -> Result<Option<herdr_graph::model::clone::InvitationState>, ThreadsError> {
            self.inner.membership(t, s).await
        }
        async fn notify(
            &self,
            t: &ThreadRef,
            sev: Severity,
            b: &str,
            k: &OpKey,
        ) -> Result<(), ThreadsError> {
            self.inner.notify(t, sev, b, k).await
        }
        async fn set_topic(
            &self,
            t: &ThreadRef,
            topic: &str,
            k: &OpKey,
        ) -> Result<(), ThreadsError> {
            self.inner.set_topic(t, topic, k).await
        }
        async fn release_requirement(
            &self,
            t: &ThreadRef,
            s: &ThreadsSeatRef,
            k: &OpKey,
        ) -> Result<(), ThreadsError> {
            self.inner.release_requirement(t, s, k).await
        }
        async fn send_request(
            &self,
            thread: &ThreadRef,
            recipients: &[ThreadsSeatRef],
            body: &str,
            _op_key: &OpKey,
        ) -> Result<MessageRef, ThreadsError> {
            let mut sent = self.sent.lock().unwrap();
            sent.push((thread.clone(), recipients.to_vec(), body.to_owned()));
            Ok(MessageRef(format!("msg-{}", sent.len())))
        }
        async fn receipt_state(
            &self,
            _messages: &[MessageRef],
        ) -> Result<Vec<MessageReceipts>, ThreadsError> {
            Ok(Vec::new())
        }
        async fn delivery_capability(&self) -> Result<DeliveryCapability, ThreadsError> {
            Ok(self.capability)
        }
    }

    #[derive(Clone)]
    struct Fakes {
        herdr: Arc<FakeHerdr>,
        threads: Arc<FakeThreads>,
        panes: Arc<FakePaneSeatMap>,
        seat_view: Arc<FakeThreadsSeatView>,
        clock: Arc<ManualClock>,
    }

    impl Fakes {
        fn new() -> Self {
            Self {
                herdr: FakeHerdr::new(),
                threads: Arc::new(FakeThreads::new()),
                panes: Arc::new(FakePaneSeatMap::new()),
                seat_view: Arc::new(FakeThreadsSeatView::new()),
                clock: Arc::new(ManualClock::new(chrono::Utc::now())),
            }
        }

        fn services(&self, threads: Arc<dyn ThreadsPort>) -> Services {
            let mut s = Services::new(
                self.herdr.clone(),
                threads,
                self.panes.clone(),
                self.clock.clone(),
            );
            s.reminder_period = Duration::from_millis(40);
            s.seat_view = self.seat_view.clone();
            s
        }
    }

    /// A composed daemon serving on a temp socket, with its loops spawned.
    struct Daemon {
        root: PathBuf,
        sock: PathBuf,
        fakes: Fakes,
        stop: Arc<tokio::sync::watch::Sender<bool>>,
        tasks: Vec<tokio::task::JoinHandle<()>>,
    }

    impl Daemon {
        async fn start(root: &Path) -> Daemon {
            let fakes = Fakes::new();
            let threads = fakes.threads.clone();
            Self::start_with(root, fakes, threads).await
        }

        async fn start_with(root: &Path, fakes: Fakes, threads: Arc<dyn ThreadsPort>) -> Daemon {
            let ctx = DaemonCtx {
                paths: InstancePaths::new(root),
                herdr_socket: root.join("no-herdr.sock"),
                started_at: chrono::Utc::now(),
                claude_root: root.join("claude"),
            };
            let mut reg = Registry::default();
            compose_with(&mut reg, &ctx, fakes.services(threads))
                .await
                .expect("compose");
            let (stop, shutdown): (_, Shutdown) = shutdown_channel();
            let mut tasks: Vec<_> = reg
                .take_loops()
                .into_iter()
                .map(|(_, f)| {
                    let fut = f(shutdown.clone());
                    tokio::spawn(async move {
                        let _ = fut.await;
                    })
                })
                .collect();
            let sock = root.join("t.sock");
            let _ = std::fs::remove_file(&sock);
            let listener = tokio::net::UnixListener::bind(&sock).unwrap();
            let builtins = herdr_graph::daemon::server::Builtins {
                instance: root.to_path_buf(),
                herdr_socket: root.join("no-herdr.sock"),
                started_at: chrono::Utc::now(),
                shutdown_tx: stop.clone(),
            };
            tasks.push(tokio::spawn(herdr_graph::daemon::server::serve(
                listener,
                Arc::new(reg),
                builtins,
                shutdown,
            )));
            Daemon {
                root: root.to_path_buf(),
                sock,
                fakes,
                stop,
                tasks,
            }
        }

        async fn call(&self, kind: &str, args: Value) -> Result<Value, ClientError> {
            let (sock, kind) = (self.sock.clone(), kind.to_owned());
            tokio::task::spawn_blocking(move || {
                let mut c = Client::connect(&sock, Duration::from_secs(30))
                    .map_err(|e| ClientError::Unavailable(e.to_string()))?;
                c.call(&kind, args)
            })
            .await
            .unwrap()
        }

        /// `plan.create` then `plan.apply` with the relay confirmation; the op must commit.
        async fn committed(&self, words: &[&str]) -> Value {
            let plan = self
                .call("plan.create", json!({ "words": words }))
                .await
                .unwrap_or_else(|e| panic!("plan {words:?}: {e}"));
            let apply =
                json!({ "plan": plan["plan_id"], "confirm": plan["hash"], "mode": "relay" });
            let r = self
                .call("plan.apply", apply)
                .await
                .unwrap_or_else(|e| panic!("apply {words:?}: {e}"));
            assert_eq!(r["state"], "committed", "{words:?}: {r}");
            r
        }

        fn with_view<T>(&self, f: impl FnOnce(&dyn herdr_graph::store::tree::TreeRead) -> T) -> T {
            let store = GitStore::open(&self.root).unwrap();
            let at = store.head().unwrap();
            f(&CommitView { store: &store, at })
        }

        fn seat(&self, name: &str) -> SeatRecord {
            self.with_view(|v| {
                layout::all_seats(v)
                    .unwrap()
                    .into_iter()
                    .map(|(_, s)| s)
                    .find(|s| s.name == name)
            })
            .unwrap_or_else(|| panic!("no seat {name}"))
        }

        fn clones_of(&self, seat: &str) -> Vec<CloneRecord> {
            let id = self.seat(seat).id;
            self.with_view(|v| {
                layout::all_clones(v)
                    .unwrap()
                    .into_iter()
                    .map(|(_, c)| c)
                    .filter(|c| c.seat == id)
                    .collect()
            })
        }

        fn clone_of(&self, seat: &str) -> CloneRecord {
            self.clones_of(seat)
                .into_iter()
                .next()
                .unwrap_or_else(|| panic!("no clone of {seat}"))
        }

        fn pane(&self, seat: &str) -> Option<HerdrPaneId> {
            self.clone_of(seat).runtime.bound.and_then(|b| b.pane_id)
        }

        fn request_count(&self) -> usize {
            self.with_view(|v| layout::list_requests(v).unwrap().len())
        }

        fn resolve(&self, name: &str) -> herdr_graph::model::effective::EffectiveSeatConfig {
            self.with_view(|v| {
                herdr_graph::model::effective::resolve_in(v, &self.seat(name)).unwrap()
            })
        }

        async fn stop(self) {
            let _ = self.stop.send(true);
            for t in self.tasks {
                let _ = tokio::time::timeout(Duration::from_secs(10), t).await;
            }
        }
    }

    fn new_instance() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("instance");
        init_instance(&root).unwrap();
        (dir, root)
    }

    fn agent(kind: &str, session: AgentSession) -> Option<AgentInfo> {
        Some(AgentInfo {
            kind: kind.into(),
            status: AgentStatus::Idle,
            session: Some(session),
        })
    }

    fn write_transcript(dir: &Path, name: &str) -> PathBuf {
        let p = dir.join(name);
        std::fs::write(&p, "{\"n\":1}\n{\"n\":2}\n").unwrap();
        p
    }

    fn sorted(mut env: Vec<(String, String)>) -> Vec<(String, String)> {
        env.sort();
        env
    }

    // -----------------------------------------------------------------------------------------
    // configuration smoke (hg-45e.12): the three instruction scopes and the two harness gates
    // -----------------------------------------------------------------------------------------

    /// `herdr-graph seat <args>` as a seat pane would run it: cleared env, the instance and the pane id only.
    fn seat_cmd(root: &Path, pane: &str, tmp: &Path, args: &[&str]) -> std::process::Output {
        std::process::Command::new(env!("CARGO_BIN_EXE_herdr-graph")) // isolation-ok: env cleared, HOME is a tempdir
            .env_clear()
            .env("HERDR_GRAPH_INSTANCE", root)
            .env("HERDR_PANE_ID", pane)
            .env("HOME", tmp) // isolation-ok: HOME is a tempdir
            .current_dir(tmp)
            .arg("seat")
            .args(args)
            .output()
            .unwrap()
    }

    fn stdout_ok(o: &std::process::Output) -> String {
        assert!(
            o.status.success(),
            "exit {:?}: {}",
            o.status.code(),
            String::from_utf8_lossy(&o.stderr)
        );
        String::from_utf8(o.stdout.clone()).unwrap()
    }

    /// Each scope: plan `instructions set` -> relay apply -> `seat --instructions` shows the text under its
    /// `## <scope> rules/smoke.md` header and the SessionStart hook render carries it; an uncommitted edit of
    /// the same working-tree file reaches neither.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn sweep_instruction_scopes_render_end_to_end() {
        let (dir, root) = new_instance();
        let d = Daemon::start(&root).await;
        d.committed(&["teamspace", "create", "ts", "--active"])
            .await;
        d.committed(&[
            "seat",
            "create",
            "smoker",
            "--teamspace",
            "ts",
            "--active",
            "--harness",
            "shell",
        ])
        .await;
        eventually("the seat pane bound", || d.pane("smoker").is_some()).await;
        let pane = d.pane("smoker").unwrap().0;
        let tmp = dir.path().to_path_buf();

        let scopes: [(&str, Vec<&str>); 3] = [
            ("global", vec!["global"]),
            ("teamspace", vec!["teamspace", "ts"]),
            ("seat", vec!["seat", "smoker"]),
        ];
        let mut seat_path = String::new();
        for (word, scope) in &scopes {
            let marker = format!("SMOKE-MARKER-{word}-committed");
            let src = tmp.join(format!("{word}.md"));
            std::fs::write(&src, format!("{marker}\n")).unwrap();
            let mut words = vec!["instructions", "set"];
            words.extend(scope);
            words.extend(["rules/smoke.md", "--from", src.to_str().unwrap()]);
            d.committed(&words).await;

            let inst = stdout_ok(&seat_cmd(&root, &pane, &tmp, &["--instructions"]));
            let header = inst
                .lines()
                .find(|l| l.starts_with(&format!("## {word} rules/smoke.md — ")))
                .unwrap_or_else(|| panic!("{word}: no header in:\n{inst}"));
            assert!(inst.contains(&marker), "{word}: {inst}");
            if *word == "seat" {
                seat_path = header.rsplit(" — ").next().unwrap().to_owned();
            }
            let hook = stdout_ok(&seat_cmd(&root, &pane, &tmp, &["--hook-prompt"]));
            assert!(
                hook.starts_with("herdr-graph: this pane is graph seat"),
                "{word}: {hook}"
            );
            assert!(hook.contains(&marker), "{word}: {hook}");
        }

        // An uncommitted working-tree edit of the committed seat file never reaches the render.
        let wt = root.join(&seat_path);
        assert!(wt.is_file(), "seat file not in the working tree: {wt:?}");
        std::fs::write(&wt, "SMOKE-MARKER-seat-uncommitted\n").unwrap();
        for flag in ["--instructions", "--hook-prompt"] {
            let out = stdout_ok(&seat_cmd(&root, &pane, &tmp, &[flag]));
            assert!(!out.contains("uncommitted"), "{flag}: {out}");
            assert!(out.contains("SMOKE-MARKER-seat-committed"), "{flag}: {out}");
        }
        d.stop().await;
    }

    /// `setup <harness>` installs the owned hook and its apply gate (doctor: `[ok] harness_gate <h>`);
    /// `setup <harness> --uninstall` removes both (doctor: no `harness_gate <h>` line).
    #[test]
    fn sweep_harness_gate_install_doctor_uninstall() {
        // The default tier has no `TestRoot` (it is gated on a feature): HOME and both harness config dirs sit in
        // a tempdir and the child gets nothing else.
        let dir = tempfile::tempdir().unwrap();
        let (home, instance) = (dir.path().join("home"), dir.path().join("graph"));
        let (claude, codex) = (dir.path().join("claude"), dir.path().join("codex"));
        let run = |args: &[&str]| {
            std::fs::create_dir_all(&home).unwrap();
            std::process::Command::new(env!("CARGO_BIN_EXE_herdr-graph")) // isolation-ok: env cleared, HOME is a tempdir
                .env_clear()
                .env("HOME", &home) // isolation-ok: tempdir HOME
                .env("CLAUDE_CONFIG_DIR", &claude) // isolation-ok: tempdir config dir
                .env("CODEX_HOME", &codex) // isolation-ok: tempdir config dir
                .env("HERDR_GRAPH_INSTANCE", &instance)
                .current_dir(dir.path())
                .args(args)
                .output()
                .unwrap()
        };
        let init = run(&["init", instance.to_str().unwrap()]);
        assert!(init.status.success(), "{:?}", init);
        for h in ["claude", "codex"] {
            let ok_line = format!("[ok] harness_gate {h}:");
            let doctor = |args: &[&str]| {
                let o = run(args);
                String::from_utf8_lossy(&o.stdout).into_owned()
            };
            let before = doctor(&["doctor"]);
            assert!(!before.contains(&format!("harness_gate {h}")), "{before}");

            let set = run(&["setup", h]);
            assert!(set.status.success(), "setup {h}: {:?}", set);
            let after = doctor(&["doctor"]);
            assert!(
                after.lines().any(|l| l.starts_with(&ok_line)),
                "{h} gate not ok:\n{after}"
            );

            let un = run(&["setup", h, "--uninstall"]);
            assert!(un.status.success(), "uninstall {h}: {:?}", un);
            let gone = doctor(&["doctor"]);
            assert!(!gone.contains(&format!("harness_gate {h}")), "{gone}");
        }
    }

    /// `harness_gate` is resolved through `Env::from_process`: `CLAUDE_CONFIG_DIR` / `CODEX_HOME` when set,
    /// `$HOME/.claude` / `$HOME/.codex` otherwise, and the env wins over HOME. A hand-removed gate is a warn.
    #[test]
    fn sweep_harness_gate_env_resolution() {
        let dir = tempfile::tempdir().unwrap();
        let (home, instance) = (dir.path().join("home"), dir.path().join("graph"));
        let (claude, codex) = (dir.path().join("claude"), dir.path().join("codex"));
        let empty = dir.path().join("empty");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&empty).unwrap();
        // `with_env` false: env cleared apart from HOME and the instance (HOME fallback).
        let run_with = |with_env: bool, claude_dir: &Path, args: &[&str]| {
            let mut c = std::process::Command::new(env!("CARGO_BIN_EXE_herdr-graph")); // isolation-ok: env cleared, HOME is a tempdir
            c.env_clear()
                .env("HOME", &home) // isolation-ok: tempdir HOME
                .env("HERDR_GRAPH_INSTANCE", &instance)
                .current_dir(dir.path())
                .args(args);
            if with_env {
                c.env("CLAUDE_CONFIG_DIR", claude_dir) // isolation-ok: tempdir config dir
                    .env("CODEX_HOME", &codex); // isolation-ok: tempdir config dir
            }
            c.output().unwrap()
        };
        let run = |args: &[&str]| run_with(true, &claude, args);
        let doctor_of = |o: std::process::Output| String::from_utf8_lossy(&o.stdout).into_owned();
        let init = run(&["init", instance.to_str().unwrap()]);
        assert!(init.status.success(), "{:?}", init);

        // Warn direction: install through the env dirs, then remove the gate by hand.
        for h in ["claude", "codex"] {
            let set = run(&["setup", h]);
            assert!(set.status.success(), "setup {h}: {:?}", set);
        }
        let settings = claude.join("settings.json");
        let mut v: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&settings).unwrap()).unwrap();
        let ask = v["permissions"]["ask"]
            .as_array_mut()
            .expect("permissions.ask");
        ask.retain(|e| !e.as_str().is_some_and(|s| s.contains("herdr-graph apply")));
        std::fs::write(&settings, serde_json::to_string_pretty(&v).unwrap()).unwrap();
        std::fs::remove_file(codex.join("rules/herdr-graph.rules")).unwrap();
        let doc = doctor_of(run(&["doctor"]));
        for h in ["claude", "codex"] {
            let line = doc
                .lines()
                .find(|l| l.contains(&format!("harness_gate {h}")))
                .unwrap_or_else(|| panic!("no harness_gate {h} line:\n{doc}"));
            assert!(line.starts_with("[WARN]"), "{h}: {doc}");
            assert!(
                line.contains(&format!("run herdr-graph setup {h}")),
                "{h}: {doc}"
            );
        }

        // HOME fallback: no CLAUDE_CONFIG_DIR / CODEX_HOME at all.
        for h in ["claude", "codex"] {
            let un = run(&["setup", h, "--uninstall"]);
            assert!(un.status.success(), "uninstall {h}: {:?}", un);
            let set = run_with(false, &claude, &["setup", h]);
            assert!(set.status.success(), "setup {h} (HOME): {:?}", set);
        }
        assert!(home.join(".claude/settings.json").is_file());
        assert!(home.join(".codex/hooks.json").is_file());
        let doc = doctor_of(run_with(false, &claude, &["doctor"]));
        for h in ["claude", "codex"] {
            assert!(
                doc.lines()
                    .any(|l| l.starts_with(&format!("[ok] harness_gate {h}:"))),
                "{h} HOME gate not ok:\n{doc}"
            );
        }

        // The env wins over HOME: an empty CLAUDE_CONFIG_DIR hides the HOME install (no claude line).
        let doc = doctor_of(run_with(true, &empty, &["doctor"]));
        assert!(!doc.contains("harness_gate claude"), "{doc}");
    }

    // -----------------------------------------------------------------------------------------
    // instruction gate sweep (hg-45e.16): summaries are data; summary into a retired seat, then instructions
    // -----------------------------------------------------------------------------------------

    /// The path `bookkeeping.request_complete` derives (`summaries/<tr>-<start>-<end>.md`) is data in every
    /// folder kind, never an instruction source; the neighbouring `rules/` and `AGENTS.md` paths stay instruction.
    #[test]
    fn sweep_summary_path_is_never_an_instruction_source() {
        use herdr_graph::model::TranscriptId;
        use herdr_graph::store::instruction_source::{
            FolderKind, PathClass, classify, is_instruction_source,
        };
        let tr = TranscriptId::new();
        let rel = format!("summaries/{tr}-0-10.md");
        for folder in [
            FolderKind::Root,
            FolderKind::Teamspace,
            FolderKind::Seat,
            FolderKind::Clone,
        ] {
            assert_eq!(classify(folder, &rel), PathClass::Data, "{folder:?} {rel}");
            assert!(!is_instruction_source(folder, &rel), "{folder:?} {rel}");
        }
        assert!(is_instruction_source(FolderKind::Seat, "rules/x.md"));
        assert!(is_instruction_source(FolderKind::Seat, "AGENTS.md"));
    }

    /// A summarizer completes a request with `summary_b64` after the source seat is retired: the file lands in
    /// the archived seat folder at the derived path and the request completes. Then a plan `instructions set seat`
    /// -> apply -> `seat --instructions` (the binary, from a bound pane) shows the committed text.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn sweep_summary_into_retired_seat_and_instruction_plan_flow() {
        let (dir, root) = new_instance();
        super::support::node_manager_opt_out(&root);
        let d = Daemon::start(&root).await;
        d.committed(&["teamspace", "create", "alpha", "--active"])
            .await;
        for (name, harness) in [("worker", "claude"), ("reader", "shell")] {
            d.committed(&[
                "seat",
                "create",
                name,
                "--teamspace",
                "alpha",
                "--active",
                "--harness",
                harness,
            ])
            .await;
        }
        eventually("both panes bound", || {
            d.pane("worker").is_some() && d.pane("reader").is_some()
        })
        .await;
        let worker_pane = d.pane("worker").unwrap();

        // The worker's session ends: one request over its transcript.
        let herdr = &d.fakes.herdr;
        herdr.set_agent(
            &worker_pane,
            agent(
                "claude",
                AgentSession::Path(write_transcript(dir.path(), "worker.jsonl")),
            ),
        );
        eventually("worker occupant", || {
            d.clone_of("worker").occupant.is_some()
        })
        .await;
        herdr.set_agent(&worker_pane, None);
        eventually("the worker's request", || d.request_count() == 1).await;
        let (rq, tr, range) = d.with_view(|v| {
            let rq = layout::list_requests(v).unwrap().remove(0).1;
            (rq.id, rq.transcript, rq.range)
        });

        // Retire the source seat, then complete from the summary text.
        d.committed(&["seat", "retire", "worker"]).await;
        let worker = d.seat("worker").id;
        let folder = d.with_view(|v| layout::locate(v, &worker.to_any()).unwrap().unwrap().folder);
        assert!(folder.as_str().contains("archive/"), "{}", folder.as_str());
        let text = "# worker\nsummary text\n";
        let done = d
            .call(
                "request.complete",
                json!({
                    "request": rq,
                    "summary_b64": herdr_graph::model::b64::b64_encode(text.as_bytes()),
                    "covered": { "start": range.start, "end": range.end },
                }),
            )
            .await
            .expect("request.complete");
        assert_eq!(done["status"], "completed", "{done}");
        let rel = format!("summaries/{tr}-{}-{}.md", range.start, range.end);
        let stored = d.with_view(|v| v.read_file(&folder.join(&rel).unwrap()).unwrap());
        assert_eq!(
            stored.as_deref(),
            Some(text.as_bytes()),
            "{rel} in {folder:?}"
        );
        assert!(d.with_view(|v| {
            layout::list_requests(v).unwrap().into_iter().any(|(_, r)| {
                r.id == rq && r.status == herdr_graph::model::request::RequestStatus::Completed
            })
        }));

        // The instruction path: plan -> apply -> the bound pane's `seat --instructions`.
        let src = dir.path().join("rule.md");
        std::fs::write(&src, "SWEEP-RULE-reader\n").unwrap();
        d.committed(&[
            "instructions",
            "set",
            "seat",
            "reader",
            "rules/sweep.md",
            "--from",
            src.to_str().unwrap(),
        ])
        .await;
        let pane = d.pane("reader").unwrap().0;
        let shown = stdout_ok(&seat_cmd(&root, &pane, dir.path(), &["--instructions"]));
        assert!(
            shown.contains("## seat rules/sweep.md") && shown.contains("SWEEP-RULE-reader"),
            "{shown}"
        );
        d.stop().await;
    }

    /// `request.complete` with `summary_b64` writes the summary and completes the request in ONE commit; an
    /// identical retry is a no-op (head unchanged); other bytes for the same range, or the same bytes for a
    /// different range, are a `summary_conflict` that leaves every file as it was.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn sweep_summary_complete_one_commit_retry_and_conflict() {
        let (dir, root) = new_instance();
        let d = Daemon::start(&root).await;
        d.committed(&["teamspace", "create", "alpha", "--active"])
            .await;
        d.committed(&[
            "seat",
            "create",
            "worker",
            "--teamspace",
            "alpha",
            "--active",
            "--harness",
            "claude",
        ])
        .await;
        eventually("worker pane", || d.pane("worker").is_some()).await;
        let pane = d.pane("worker").unwrap();
        d.fakes.herdr.set_agent(
            &pane,
            agent(
                "claude",
                AgentSession::Path(write_transcript(dir.path(), "worker.jsonl")),
            ),
        );
        eventually("worker occupant", || {
            d.clone_of("worker").occupant.is_some()
        })
        .await;
        d.fakes.herdr.set_agent(&pane, None);
        eventually("the worker's request", || d.request_count() == 1).await;
        let (rq, tr, range) = d.with_view(|v| {
            let rq = layout::list_requests(v).unwrap().remove(0).1;
            (rq.id, rq.transcript, rq.range)
        });
        let folder = {
            let id = d.seat("worker").id;
            d.with_view(|v| layout::locate(v, &id.to_any()).unwrap().unwrap().folder)
        };
        let rel = format!("summaries/{tr}-{}-{}.md", range.start, range.end);
        let file = folder.join(&rel).unwrap();
        let head = || GitStore::open(&root).unwrap().head().unwrap();
        let complete = |text: &str, start: u64, end: u64| {
            d.call(
                "request.complete",
                json!({
                    "request": rq,
                    "summary_b64": herdr_graph::model::b64::b64_encode(text.as_bytes()),
                    "covered": { "start": start, "end": end },
                }),
            )
        };
        let stored = || d.with_view(|v| v.read_file(&file).unwrap());
        let changed_between = |from: &herdr_graph::model::CommitId,
                               to: &herdr_graph::model::CommitId| {
            let repo = git2::Repository::open(&root).unwrap();
            let tree = |c: &herdr_graph::model::CommitId| {
                repo.find_commit(git2::Oid::from_str(&c.0).unwrap())
                    .unwrap()
                    .tree()
                    .unwrap()
            };
            let diff = repo
                .diff_tree_to_tree(Some(&tree(from)), Some(&tree(to)), None)
                .unwrap();
            diff.deltas()
                .map(|dl| dl.new_file().path().unwrap().to_string_lossy().into_owned())
                .collect::<Vec<String>>()
        };
        let (a, b) = ("# first\nsummary\n", "# second\nsummary\n");

        // Let background commits (observer, bindings) go quiet so "exactly one commit" is measurable.
        let mut last = head();
        let mut stable = 0;
        while stable < 10 {
            tokio::time::sleep(Duration::from_millis(50)).await;
            let now = head();
            if now == last {
                stable += 1;
            } else {
                stable = 0;
                last = now;
            }
        }

        // First completion: exactly one commit holding the summary file and the completed request record.
        let before = head();
        let done = complete(a, range.start, range.end)
            .await
            .expect("first completion");
        assert_eq!(done["status"], "completed", "{done}");
        let after = head();
        assert_ne!(before, after, "the completion committed");
        let repo = git2::Repository::open(&root).unwrap();
        let commit = repo
            .find_commit(git2::Oid::from_str(&after.0).unwrap())
            .unwrap();
        assert_eq!(commit.parent_count(), 1);
        assert_eq!(
            commit.parent_id(0).unwrap().to_string(),
            before.0,
            "one commit: the new head's parent is the old head"
        );
        let diff = repo
            .diff_tree_to_tree(
                Some(&commit.parent(0).unwrap().tree().unwrap()),
                Some(&commit.tree().unwrap()),
                None,
            )
            .unwrap();
        let changed: Vec<String> = diff
            .deltas()
            .map(|dl| dl.new_file().path().unwrap().to_string_lossy().into_owned())
            .collect();
        assert!(
            changed.iter().any(|p| p == file.as_str()),
            "the commit holds the summary file {file:?}: {changed:?}"
        );
        let request_path = d.with_view(|v| {
            let id = rq.clone();
            layout::locate(v, &id.to_any()).unwrap().unwrap().folder
        });
        assert!(
            changed.iter().any(|p| p.starts_with(request_path.as_str())),
            "the commit holds the completed request record {request_path:?}: {changed:?}"
        );
        assert_eq!(stored().as_deref(), Some(a.as_bytes()));

        // Identical retry: success, nothing committed.
        let retry = complete(a, range.start, range.end)
            .await
            .expect("identical retry succeeds");
        assert_eq!(retry["status"], "completed", "{retry}");
        // The writer records the no-op as an audit commit, but its tree is the previous tree.
        let retry_head = head();
        let touched = changed_between(&after, &retry_head);
        assert!(
            touched.iter().all(|p| p.starts_with("mutations/")),
            "an identical retry changes no graph file, only its own audit record: {touched:?}"
        );

        // Different bytes, same range -> summary_conflict; file unchanged.
        let err = complete(b, range.start, range.end)
            .await
            .expect_err("different bytes must conflict")
            .to_string();
        assert!(err.contains("summary_conflict"), "{err}");
        assert_eq!(stored().as_deref(), Some(a.as_bytes()));

        // Same bytes, different range -> summary_conflict; no new file.
        let err = complete(a, range.start, range.end + 1)
            .await
            .expect_err("a different range must conflict")
            .to_string();
        assert!(err.contains("summary_conflict"), "{err}");
        let other = folder
            .join(&format!(
                "summaries/{tr}-{}-{}.md",
                range.start,
                range.end + 1
            ))
            .unwrap();
        assert_eq!(d.with_view(|v| v.read_file(&other).unwrap()), None);
        assert_eq!(head(), retry_head, "rejected completions commit nothing");
        d.stop().await;
    }

    // -----------------------------------------------------------------------------------------

    /// Every `RequestKind` has a mutation the writer can run: an exact key, or (for the kinds that select a
    /// handler by `sub`) at least one `<kind>.<sub>` key. The match has no wildcard, so a new variant fails to
    /// compile here until it is listed.
    #[test]
    fn sweep_every_request_kind_has_a_mutation() {
        use herdr_graph::daemon::compose::mutation_registry;
        use herdr_graph::model::change::RequestKind as K;
        use herdr_graph::plan::store::PlanStore;
        use herdr_graph::writer::mutation::kind_name;

        let dir = tempfile::tempdir().unwrap();
        let journal = Arc::new(
            herdr_graph::journal::Journal::open(&dir.path().join("journal.sqlite3")).unwrap(),
        );
        let (_kinds, muts) =
            mutation_registry(Arc::new(PlanStore::new(dir.path().join("plans"))), journal);
        let keys = muts.keys();
        let all = [
            K::TeamspaceCreate,
            K::TeamspaceRename,
            K::TeamspaceRetire,
            K::TeamspaceResurrect,
            K::TeamspaceAdopt,
            K::TeamspaceRelease,
            K::SeatCreate,
            K::SeatActivate,
            K::SeatDeactivate,
            K::SeatRename,
            K::SeatRetire,
            K::SeatResurrect,
            K::SeatAdopt,
            K::SeatRelease,
            K::SeatOverride,
            K::ManagerEdit,
            K::NodeManagerSet,
            K::CloneAdd,
            K::CloneRetire,
            K::ClonePurge,
            K::ParticipationJoin,
            K::ParticipationLeave,
            K::TemplateCreate,
            K::TemplateEdit,
            K::TemplateCopy,
            K::ApplicationApply,
            K::ApplicationRetire,
            K::InstructionsEdit,
            K::ThreadsReconnect,
            K::Undo,
            K::Observed,
            K::Bookkeeping,
        ];
        for k in all {
            // Exhaustiveness guard: adding a variant breaks this match.
            match k {
                K::TeamspaceCreate
                | K::TeamspaceRename
                | K::TeamspaceRetire
                | K::TeamspaceResurrect
                | K::TeamspaceAdopt
                | K::TeamspaceRelease => {}
                K::SeatCreate
                | K::SeatActivate
                | K::SeatDeactivate
                | K::SeatRename
                | K::SeatRetire
                | K::SeatResurrect
                | K::SeatAdopt
                | K::SeatRelease
                | K::SeatOverride
                | K::ManagerEdit
                | K::NodeManagerSet => {}
                K::CloneAdd
                | K::CloneRetire
                | K::ClonePurge
                | K::ParticipationJoin
                | K::ParticipationLeave => {}
                K::TemplateCreate
                | K::TemplateEdit
                | K::TemplateCopy
                | K::ApplicationApply
                | K::ApplicationRetire
                | K::InstructionsEdit
                | K::ThreadsReconnect
                | K::Undo => {}
                // Legacy (journal deserialization only; `CloneRebind` since hg-66u.15): no mutation by design, so not in `all`.
                K::ContentWrite | K::CloneRebind => continue,
                K::Observed | K::Bookkeeping => {}
            }
            let name = kind_name(k);
            let has_sub = matches!(k, K::Observed | K::Bookkeeping);
            let ok = if has_sub {
                keys.iter().any(|key| key.starts_with(&format!("{name}.")))
            } else {
                keys.contains(&name)
            };
            assert!(
                ok,
                "RequestKind {name} has no registered mutation; keys: {keys:?}"
            );
        }
    }

    // -----------------------------------------------------------------------------------------

    /// summaries default from the system_duty: a summarizer member's own session end creates no request, an
    /// ordinary seat's does.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn sweep_summaries_role_defaults_flow_end_to_end() {
        let (dir, root) = new_instance();
        let d = Daemon::start(&root).await;
        d.committed(&["teamspace", "create", "alpha", "--active"])
            .await;
        d.committed(&[
            "seat",
            "create",
            "worker",
            "--teamspace",
            "alpha",
            "--active",
            "--harness",
            "claude",
        ])
        .await;
        d.committed(&[
            "seat",
            "create",
            "sum",
            "--teamspace",
            "alpha",
            "--active",
            "--harness",
            "claude",
            "--system-duty",
            "summarizer",
        ])
        .await;
        eventually("both panes bound", || {
            d.pane("worker").is_some() && d.pane("sum").is_some()
        })
        .await;
        let (worker_pane, sum_pane) = (d.pane("worker").unwrap(), d.pane("sum").unwrap());

        // Effective config: the system_duty decides the default, no override is stored.
        assert!(
            !d.resolve("sum").summaries,
            "system_duty summarizer: summaries default false"
        );
        assert!(
            d.resolve("worker").summaries,
            "ordinary seat: summaries default true"
        );
        assert_eq!(d.seat("sum").overrides.summaries, None);

        // The summarizer's session runs and ends: nothing is requested.
        let herdr = &d.fakes.herdr;
        herdr.set_agent(
            &sum_pane,
            agent(
                "claude",
                AgentSession::Path(write_transcript(dir.path(), "sum.jsonl")),
            ),
        );
        eventually("summarizer occupant", || {
            d.clone_of("sum").occupant.is_some()
        })
        .await;
        herdr.set_agent(&sum_pane, None);
        eventually("summarizer occupant to clear", || {
            d.clone_of("sum").occupant.is_none()
        })
        .await;
        tokio::time::sleep(Duration::from_millis(400)).await;
        assert_eq!(
            d.request_count(),
            0,
            "the summarizer's own session end is not summarized"
        );

        // The ordinary seat's session ends: exactly one request, for its transcript.
        herdr.set_agent(
            &worker_pane,
            agent(
                "claude",
                AgentSession::Path(write_transcript(dir.path(), "worker.jsonl")),
            ),
        );
        eventually("worker occupant", || {
            d.clone_of("worker").occupant.is_some()
        })
        .await;
        herdr.set_agent(&worker_pane, None);
        eventually("the worker's request", || d.request_count() == 1).await;
        let worker = d.seat("worker").id;
        let owners: Vec<_> = d.with_view(|v| {
            layout::list_transcripts(v)
                .unwrap()
                .into_iter()
                .map(|(_, t)| t.seat)
                .collect()
        });
        assert_eq!(
            owners,
            vec![worker],
            "the one transcript belongs to the worker"
        );
        d.stop().await;
    }

    /// Every create call carries the launch env of its level: a workspace two values, a tab and a pane the
    /// four ids of the clone they create.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn sweep_launch_env_reaches_create_calls() {
        let (_dir, root) = new_instance();
        let d = Daemon::start(&root).await;
        d.committed(&["teamspace", "create", "t", "--active"]).await;
        d.committed(&[
            "seat",
            "create",
            "foreman",
            "--teamspace",
            "t",
            "--active",
            "--harness",
            "shell",
        ])
        .await;
        eventually("the first pane bound", || d.pane("foreman").is_some()).await;
        d.committed(&["clone", "add", "foreman"]).await;
        eventually("two bound clones", || {
            d.clones_of("foreman").len() == 2
                && d.clones_of("foreman")
                    .iter()
                    .all(|c| c.runtime.bound.is_some())
        })
        .await;

        let seat = d.seat("foreman");
        let clones = d.clones_of("foreman");
        let instance = root.display().to_string();
        let four = |clone: &CloneRecord| {
            sorted(vec![
                (ENV_CLONE.to_owned(), clone.id.to_string()),
                (ENV_GRAPH.to_owned(), "1".to_owned()),
                (ENV_INSTANCE.to_owned(), instance.clone()),
                (ENV_SEAT.to_owned(), seat.id.to_string()),
            ])
        };
        let calls = d.fakes.herdr.calls();
        let ws = calls
            .iter()
            .find_map(|c| {
                if let FakeCall::CreateWorkspace(w) = c {
                    Some(w.clone())
                } else {
                    None
                }
            })
            .expect("CreateWorkspace");
        assert_eq!(
            sorted(ws.env),
            sorted(vec![
                (ENV_GRAPH.into(), "1".into()),
                (ENV_INSTANCE.into(), instance.clone())
            ]),
            "a workspace knows no seat"
        );
        let tab = calls
            .iter()
            .find_map(|c| {
                if let FakeCall::CreateTab(t) = c {
                    Some(t.clone())
                } else {
                    None
                }
            })
            .expect("CreateTab");
        let split = calls
            .iter()
            .find_map(|c| {
                if let FakeCall::SplitPane(s) = c {
                    Some(s.clone())
                } else {
                    None
                }
            })
            .expect("SplitPane");
        let owner_of = |env: Vec<(String, String)>, what: &str| {
            let env = sorted(env);
            clones
                .iter()
                .find(|c| four(c) == env)
                .unwrap_or_else(|| {
                    panic!("{what} env {env:?} is not the four ids of a clone of foreman")
                })
                .clone()
        };
        let (first, second) = (owner_of(tab.env, "tab"), owner_of(split.env, "split"));
        assert_ne!(
            first.id, second.id,
            "the tab and the split create different clones"
        );
        // What the pane actually received is what the clone's binding says.
        for c in [&first, &second] {
            let pane = c
                .runtime
                .bound
                .as_ref()
                .and_then(|b| b.pane_id.clone())
                .unwrap();
            assert_eq!(
                sorted(d.fakes.herdr.pane_env(&pane).expect("pane env")),
                four(c)
            );
        }
        d.stop().await;
    }

    /// Launch args come from the harness profile: at the first start, and with a resume id when the seat is
    /// reactivated after a session ended.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn sweep_harness_profiles_used_for_start_and_resume() {
        let (_dir, root) = new_instance();
        super::support::node_manager_opt_out(&root);
        let d = Daemon::start(&root).await;
        d.committed(&["teamspace", "create", "t", "--active"]).await;
        d.committed(&[
            "seat",
            "create",
            "cl",
            "--teamspace",
            "t",
            "--active",
            "--harness",
            "claude",
            "--model",
            "sonnet",
        ])
        .await;
        d.committed(&[
            "seat",
            "create",
            "cx",
            "--teamspace",
            "t",
            "--active",
            "--harness",
            "codex",
            "--model",
            "gpt-x",
        ])
        .await;
        let started = || -> Vec<(String, Vec<String>)> {
            d.fakes
                .herdr
                .calls()
                .into_iter()
                .filter_map(|c| {
                    if let FakeCall::StartAgent(s) = c {
                        Some((s.kind, s.args))
                    } else {
                        None
                    }
                })
                .collect()
        };
        eventually("both agents started", || started().len() == 2).await;
        let all = started();
        let find = |kind: &str| {
            all.iter()
                .find(|(k, _)| k == kind)
                .cloned()
                .unwrap_or_else(|| panic!("no {kind} start in {all:?}"))
        };
        assert_eq!(
            find("claude").1,
            profile(Harness::Claude).argv(Some("sonnet"), None, &[])
        );
        assert_eq!(
            find("codex").1,
            profile(Harness::Codex).argv(Some("gpt-x"), None, &[])
        );
        assert_eq!(
            find("codex").1,
            ["--no-daemon", "-m", "gpt-x"],
            "the codex profile's launch args and model flag"
        );
        assert_eq!(find("claude").1, ["--model", "sonnet"]);

        // A session ends, the seat is deactivated and activated again: the new start resumes that session.
        eventually("the claude pane bound", || d.pane("cl").is_some()).await;
        let pane = d.pane("cl").unwrap();
        d.fakes
            .herdr
            .set_agent(&pane, agent("claude", AgentSession::Id("native-1".into())));
        eventually("occupant", || d.clone_of("cl").occupant.is_some()).await;
        d.fakes.herdr.set_agent(&pane, None);
        eventually("the session to end", || {
            d.clone_of("cl").occupant.is_none()
                && d.clone_of("cl").sessions.iter().any(|s| s.ended.is_some())
        })
        .await;
        d.committed(&["seat", "deactivate", "cl"]).await;
        eventually("the tab to close", || {
            d.fakes
                .herdr
                .calls()
                .iter()
                .any(|c| matches!(c, FakeCall::CloseTab(_)))
        })
        .await;
        d.committed(&["seat", "activate", "cl"]).await;
        eventually("a resumed start", || {
            started().iter().filter(|(k, _)| k == "claude").count() == 2
        })
        .await;
        let resumed = started()
            .into_iter()
            .filter(|(k, _)| k == "claude")
            .nth(1)
            .unwrap();
        assert_eq!(
            resumed.1,
            profile(Harness::Claude).argv(Some("sonnet"), Some("native-1"), &[])
        );
        assert_eq!(resumed.1, ["--resume", "native-1", "--model", "sonnet"]);
        d.stop().await;
    }

    /// Records written by the daemon parse as their envelopes: every action file as `ActionRecord`, every
    /// journal effect as `EffectRecord` (and round-trips JSON), and `undo.list` offers every action.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn sweep_action_and_effect_envelopes_round_trip() {
        let (_dir, root) = new_instance();
        super::support::node_manager_opt_out(&root);
        let d = Daemon::start(&root).await;
        d.committed(&["teamspace", "create", "t", "--active"]).await;
        d.committed(&[
            "seat",
            "create",
            "foreman",
            "--teamspace",
            "t",
            "--active",
            "--harness",
            "shell",
        ])
        .await;
        d.committed(&[
            "seat",
            "create",
            "scribe",
            "--teamspace",
            "t",
            "--active",
            "--harness",
            "shell",
            "--system-duty",
            "summarizer",
        ])
        .await;
        eventually("both panes bound", || {
            d.pane("foreman").is_some() && d.pane("scribe").is_some()
        })
        .await;
        // A closure cascade (a user closes the tab) and a seat retire: two kinds of act. The close is a user
        // action on a settled Herdr, so wait until the creation effects (tokens, names) are all done.
        let settled = || {
            let j = Journal::open(&InstancePaths::new(&root).journal).unwrap();
            // `threads.*` effects wait on herdr-threads (a clone's seat resolves once threads answers), not
            // on Herdr: only the creation effects (tokens, names) have to be done.
            j.effects_with_status(&[EffectStatus::Pending, EffectStatus::Unknown])
                .unwrap()
                .iter()
                .all(|e| matches!(e.kind, herdr_graph::model::effect::EffectKind::Custom(_)))
        };
        eventually("the creation effects to settle", settled).await;
        let pane = d.pane("foreman").unwrap();
        let snap = d.fakes.herdr.snapshot().await.unwrap();
        let tab = snap
            .workspaces
            .iter()
            .flat_map(|w| &w.tabs)
            .find(|t| t.panes.iter().any(|p| p.id == pane))
            .expect("the foreman tab")
            .id
            .clone();
        // A retirement needs a same-incarnation diff. Dropping the event subscription here would
        // deliberately force a rebind, where absence is not evidence of a user retirement.
        eventually("foreman in the persisted observer baseline", || {
            herdr_graph::observe::baseline::load(&InstancePaths::new(&root).baseline).is_some_and(
                |b| {
                    b.incarnation == snap.incarnation
                        && b.snapshot
                            .workspaces
                            .iter()
                            .flat_map(|w| &w.tabs)
                            .flat_map(|t| &t.panes)
                            .any(|p| p.id == pane)
                },
            )
        })
        .await;
        d.fakes.herdr.user_close_tab(&tab);
        eventually("the foreman seat to retire", || {
            d.seat("foreman").lifecycle == herdr_graph::model::Lifecycle::Retired
        })
        .await;
        d.committed(&["seat", "retire", "scribe"]).await;
        // Retiring the seat's last clone closes its pane (and with it the tab).
        eventually("scribe's pane to be closed by the reconciler", || {
            d.fakes
                .herdr
                .calls()
                .iter()
                .any(|c| matches!(c, FakeCall::ClosePane(_)))
        })
        .await;
        eventually("the effects to settle", settled).await;

        // Action files on disk parse as ActionRecord.
        let mut acts = Vec::new();
        for month in std::fs::read_dir(root.join("mutations/undoable-actions"))
            .expect("actions dir")
            .flatten()
        {
            for f in std::fs::read_dir(month.path()).unwrap().flatten() {
                let text = std::fs::read_to_string(f.path()).unwrap();
                let a: ActionRecord = toml::from_str(&text)
                    .unwrap_or_else(|e| panic!("{}: {e}\n{text}", f.path().display()));
                assert_eq!(
                    f.path().file_stem().unwrap().to_str().unwrap(),
                    a.id.to_string()
                );
                acts.push(a);
            }
        }
        assert!(acts.len() >= 2, "a cascade and a retire at least: {acts:?}");
        let again: Vec<ActionRecord> = acts
            .iter()
            .map(|a| toml::from_str(&toml::to_string(a).unwrap()).unwrap())
            .collect();
        assert_eq!(acts, again, "ActionRecord round-trips TOML");

        // Every journal effect row round-trips.
        let j = Journal::open(&InstancePaths::new(&root).journal).unwrap();
        let all = [
            EffectStatus::Pending,
            EffectStatus::Done,
            EffectStatus::Obsolete,
            EffectStatus::Failed,
            EffectStatus::Unknown,
            EffectStatus::NeedsRevision,
            EffectStatus::BlockedNeedsHuman,
        ];
        let effects = j.effects_with_status(&all).unwrap();
        assert!(
            effects.iter().any(|e| e.kind.as_str() == "create_tab")
                && effects.iter().any(|e| e.kind.as_str() == "close_pane"),
            "{effects:?}"
        );
        for e in &effects {
            let back: EffectRecord =
                serde_json::from_value(serde_json::to_value(e).unwrap()).unwrap();
            assert_eq!(&back, e);
        }

        // undo --json lists every act.
        let listed = d.call("undo.list", json!({ "limit": 100 })).await.unwrap();
        let ids: Vec<&str> = listed["candidates"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|c| c["act"].as_str())
            .collect();
        for a in &acts {
            assert!(
                ids.contains(&a.id.to_string().as_str()),
                "undo list misses {}: {ids:?}",
                a.id
            );
        }
        d.stop().await;
    }

    // -----------------------------------------------------------------------------------------
    // delivery capability switch
    // -----------------------------------------------------------------------------------------

    /// With `threads-service-ack` and a service that reports ServiceAck, a request goes through
    /// `send_request` to the summarizer's mapped threads seat; without the feature the same service is used
    /// through the Notify fallback only.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn sweep_capability_switch() {
        let (dir, root) = new_instance();
        let fakes = Fakes::new();
        let ack = Arc::new(AckThreads {
            inner: fakes.threads.clone(),
            capability: DeliveryCapability::ServiceAck,
            sent: Default::default(),
        });
        let d = Daemon::start_with(&root, fakes, ack.clone()).await;
        d.committed(&["teamspace", "create", "alpha", "--active"])
            .await;
        d.committed(&[
            "seat",
            "create",
            "worker",
            "--teamspace",
            "alpha",
            "--active",
            "--harness",
            "claude",
        ])
        .await;
        d.committed(&[
            "seat",
            "create",
            "sum",
            "--teamspace",
            "alpha",
            "--active",
            "--harness",
            "claude",
            "--system-duty",
            "summarizer",
        ])
        .await;
        eventually("both panes bound", || {
            d.pane("worker").is_some() && d.pane("sum").is_some()
        })
        .await;
        eventually("the summarizer channel", || {
            d.seat("sum").channel.thread_id.is_some()
        })
        .await;
        let (worker_pane, sum_pane) = (d.pane("worker").unwrap(), d.pane("sum").unwrap());
        d.fakes.panes.set(&sum_pane, "threads-seat-sum");
        d.fakes.herdr.set_agent(
            &sum_pane,
            agent("claude", AgentSession::Id("sum-session".into())),
        );
        eventually("summarizer occupant", || {
            d.clone_of("sum").occupant.is_some()
        })
        .await;
        d.fakes.herdr.set_agent(
            &worker_pane,
            agent(
                "claude",
                AgentSession::Path(write_transcript(dir.path(), "w.jsonl")),
            ),
        );
        eventually("worker occupant", || {
            d.clone_of("worker").occupant.is_some()
        })
        .await;
        d.fakes.herdr.set_agent(&worker_pane, None);

        let thread = d.seat("sum").channel.thread_id.clone().unwrap();
        let notified = || {
            d.fakes
                .threads
                .notifications()
                .iter()
                .any(|n| n.thread.0 == thread && n.body.contains("rq_"))
        };
        if cfg!(feature = "threads-service-ack") {
            eventually("a send_request delivery", || {
                !ack.sent.lock().unwrap().is_empty()
            })
            .await;
            let sent = ack.sent.lock().unwrap().clone();
            assert_eq!(sent.len(), 1);
            assert_eq!(sent[0].0.0, thread);
            assert_eq!(
                sent[0].1,
                vec![ThreadsSeatRef("threads-seat-sum".into())],
                "addressed to the summarizer's threads seat"
            );
            assert!(sent[0].2.contains("rq_"), "{}", sent[0].2);
            assert!(!notified(), "the ACK path does not also notify");
        } else {
            eventually("a Notify delivery", notified).await;
            assert!(
                ack.sent.lock().unwrap().is_empty(),
                "without the feature the service-ack path is never taken"
            );
        }
        d.stop().await;
    }

    // -----------------------------------------------------------------------------------------
    // graph.toml
    // -----------------------------------------------------------------------------------------

    /// `graph.toml` values change behaviour: `defaults.harness/model` decide the launch of a seat that sets
    /// neither, and `summarizer_seat` is the destination when no seat has the summarizer system_duty.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn sweep_config_values_are_read() {
        let (dir, root) = new_instance();
        let fakes = Fakes::new();
        let threads = fakes.threads.clone();
        let d = Daemon::start_with(&root, fakes.clone(), threads.clone()).await;
        d.committed(&["teamspace", "create", "t", "--active"]).await;
        d.committed(&[
            "seat",
            "create",
            "boss",
            "--teamspace",
            "t",
            "--active",
            "--harness",
            "claude",
        ])
        .await;
        d.committed(&[
            "seat",
            "create",
            "worker",
            "--teamspace",
            "t",
            "--active",
            "--harness",
            "claude",
        ])
        .await;
        eventually("both panes bound", || {
            d.pane("boss").is_some() && d.pane("worker").is_some()
        })
        .await;
        eventually("boss channel", || {
            d.seat("boss").channel.thread_id.is_some()
        })
        .await;
        // Launches wait for the key reservation: let both graph launches land before the agents are set by hand.
        eventually("both agents launched", || {
            d.fakes
                .herdr
                .calls()
                .iter()
                .filter(|c| matches!(c, FakeCall::StartAgent(_)))
                .count()
                >= 2
        })
        .await;
        let (boss_pane, worker_pane) = (d.pane("boss").unwrap(), d.pane("worker").unwrap());
        d.fakes.herdr.set_agent(
            &boss_pane,
            agent("claude", AgentSession::Id("boss-session".into())),
        );
        eventually("boss occupant", || d.clone_of("boss").occupant.is_some()).await;
        d.fakes.herdr.set_agent(
            &worker_pane,
            agent(
                "claude",
                AgentSession::Path(write_transcript(dir.path(), "w.jsonl")),
            ),
        );
        eventually("worker occupant", || {
            d.clone_of("worker").occupant.is_some()
        })
        .await;
        let boss = d.seat("boss");
        let boss_thread = boss.channel.thread_id.clone().unwrap();
        d.stop().await;

        // Edit graph.toml by hand and commit it (the file has no command).
        let path = root.join("graph.toml");
        let mut doc: toml::Table = std::fs::read_to_string(&path).unwrap().parse().unwrap();
        doc.insert(
            "summarizer_seat".into(),
            toml::Value::String(boss.id.to_string()),
        );
        let defaults = doc
            .entry("defaults")
            .or_insert_with(|| toml::Value::Table(Default::default()));
        defaults
            .as_table_mut()
            .unwrap()
            .insert("harness".into(), "codex".into());
        defaults
            .as_table_mut()
            .unwrap()
            .insert("model".into(), "m-from-graph".into());
        std::fs::write(&path, toml::to_string(&doc).unwrap()).unwrap();
        let git = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .arg("-C")
                .arg(&root)
                .args(args)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "git {args:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        };
        git(&["add", "graph.toml"]);
        git(&[
            "-c",
            "user.name=sweep",
            "-c",
            "user.email=sweep@example.invalid",
            "commit",
            "-q",
            "-m",
            "config: graph defaults",
        ]);

        let d = Daemon::start_with(&root, fakes, threads).await;
        // A seat that sets neither harness nor model launches what graph.toml says.
        d.committed(&["seat", "create", "plain", "--teamspace", "t", "--active"])
            .await;
        let cfg = d.resolve("plain");
        assert_eq!(
            (cfg.harness, cfg.model.as_deref()),
            (Harness::Codex, Some("m-from-graph"))
        );
        assert_eq!(
            d.resolve("worker").harness,
            Harness::Claude,
            "a seat override beats graph.toml"
        );
        eventually("codex started with the graph defaults", || {
            d.fakes.herdr.calls().iter().any(|c| matches!(c, FakeCall::StartAgent(s) if s.kind == "codex" && s.args == ["--no-daemon", "-m", "m-from-graph"]))
        })
        .await;

        // No seat has the summarizer system_duty: the request goes to the configured `summarizer_seat`.
        d.fakes.herdr.set_agent(&worker_pane, None);
        eventually("a delivery to boss's channel", || {
            d.fakes
                .threads
                .notifications()
                .iter()
                .any(|n| n.thread.0 == boss_thread && n.body.contains("rq_"))
        })
        .await;
        assert_eq!(d.request_count(), 1);
        d.stop().await;
    }

    // -----------------------------------------------------------------------------------------
    // threads seat as the clone identity (hg-66u.26): the composed daemon, fake Herdr and fake threads
    // -----------------------------------------------------------------------------------------

    mod seat_identity {
        use super::*;
        use herdr_graph::model::clone::{SeatFactState, SeatIntent};
        use herdr_graph::model::common::{Availability, CloneLifecycle};
        use herdr_graph::ports::clock::Clock;

        fn tseat(s: &str) -> ThreadsSeatRef {
            ThreadsSeatRef(s.to_owned())
        }

        /// Team space `t` and an active seat `name` with one clone; returns the clone's bound pane.
        async fn start_seat(d: &Daemon, name: &str, harness: &str) -> HerdrPaneId {
            d.committed(&["teamspace", "create", "t", "--active"]).await;
            d.committed(&[
                "seat",
                "create",
                name,
                "--teamspace",
                "t",
                "--active",
                "--harness",
                harness,
            ])
            .await;
            eventually("the clone's pane", || d.pane(name).is_some()).await;
            d.pane(name).unwrap()
        }

        /// herdr-threads resolves `pane` to `seat` (what `resolve_seat` answers) and reports that seat
        /// `Resolved` on the pane (what the observation step reads).
        fn threads_resolves(d: &Daemon, pane: &HerdrPaneId, seat: &str) {
            d.fakes.panes.set(pane, seat);
            d.fakes
                .seat_view
                .set(&tseat(seat), SeatStatus::Resolved { pane: pane.clone() });
        }

        /// Every fake-threads thread the seat is a member of, with its state.
        fn memberships(
            d: &Daemon,
            seat: &str,
        ) -> Vec<(String, herdr_graph::model::clone::InvitationState)> {
            d.fakes
                .threads
                .threads()
                .into_iter()
                .filter_map(|t| {
                    d.fakes
                        .threads
                        .member(&t, &tseat(seat))
                        .map(|m| (t.0, m.state))
                })
                .collect()
        }

        fn seat_of(d: &Daemon, name: &str) -> Option<String> {
            d.clone_of(name).threads_seat
        }

        async fn seated_and_invited(
            d: &Daemon,
            name: &str,
            harness: &str,
            seat: &str,
        ) -> HerdrPaneId {
            let pane = start_seat(d, name, harness).await;
            threads_resolves(d, &pane, seat);
            eventually("the clone records its threads seat", || {
                seat_of(d, name).as_deref() == Some(seat)
            })
            .await;
            eventually("the clone is invited under that seat", || {
                let c = d.clone_of(name);
                !c.invitations.is_empty()
                    && c.invitations
                        .iter()
                        .all(|i| i.link.as_ref().is_some_and(|l| l.seat == seat))
                    && !memberships(d, seat).is_empty()
            })
            .await;
            pane
        }

        /// The seat-identity bookkeeping mutations are registered with the writer: without them every
        /// `bookkeeping.threads_seat` / `bookkeeping.seat_fact` write the tree produces would be rejected.
        #[test]
        fn sweep_seat_identity_mutations_are_registered() {
            use herdr_graph::daemon::compose::mutation_registry;
            use herdr_graph::plan::store::PlanStore;
            let dir = tempfile::tempdir().unwrap();
            let journal = Arc::new(
                herdr_graph::journal::Journal::open(&dir.path().join("journal.sqlite3")).unwrap(),
            );
            let (_kinds, muts) =
                mutation_registry(Arc::new(PlanStore::new(dir.path().join("plans"))), journal);
            let keys = muts.keys();
            for key in [
                "bookkeeping.threads_seat",
                "bookkeeping.seat_fact",
                "bookkeeping.channel",
                "bookkeeping.invitation",
            ] {
                assert!(
                    keys.iter().any(|k| k == key),
                    "{key} not registered: {keys:?}"
                );
            }
        }

        /// Flow 1: a clone gets a threads seat from the seat map, is invited under it and nowhere else, and
        /// the composed daemon reads that seat back through the seat view.
        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn sweep_clone_is_seated_and_invited_by_seat() {
            let (_dir, root) = new_instance();
            let d = Daemon::start(&root).await;
            let pane = start_seat(&d, "foreman", "shell").await;
            tokio::time::sleep(Duration::from_millis(300)).await;
            assert_eq!(seat_of(&d, "foreman"), None, "threads has not answered");
            assert!(
                d.clone_of("foreman").invitations.is_empty(),
                "no invitation without a threads seat"
            );

            threads_resolves(&d, &pane, "th-1");
            eventually("the threads seat", || {
                seat_of(&d, "foreman").as_deref() == Some("th-1")
            })
            .await;
            eventually("invitations keyed on the seat", || {
                let c = d.clone_of("foreman");
                !c.invitations.is_empty()
                    && c.invitations
                        .iter()
                        .all(|i| i.link.as_ref().is_some_and(|l| l.seat == "th-1"))
            })
            .await;
            let held = memberships(&d, "th-1");
            assert!(!held.is_empty(), "th-1 is a member of the clone's threads");
            assert!(
                d.fakes.panes.resolve_ops().len() >= 1,
                "the seat came from the pane resolution"
            );
            // The seat view is read by the composed observation step and its answer is committed.
            eventually("the committed seat fact", || {
                d.clone_of("foreman").seat_fact.is_some_and(|f| {
                    f.seat == "th-1" && f.state == SeatFactState::Resolved { pane: pane.clone() }
                })
            })
            .await;
            assert!(d.fakes.seat_view.reads() > 0);
            // The `clones` status component is registered.
            let status = d.call("status", json!({})).await.unwrap();
            let clones = &status["components"]["clones"];
            for list in ["retired_unpurged", "stuck_restores", "resume_blocked"] {
                assert!(
                    clones[list].is_array(),
                    "the clones status component lacks {list}: {status}"
                );
            }
            d.stop().await;
        }

        fn clone_by_id(d: &Daemon, seat: &str, id: &herdr_graph::model::CloneId) -> CloneRecord {
            d.clones_of(seat)
                .into_iter()
                .find(|c| &c.id == id)
                .unwrap_or_else(|| panic!("no clone {id} of {seat}"))
        }

        fn start_calls(d: &Daemon) -> Vec<herdr_graph::ports::herdr::StartAgent> {
            d.fakes
                .herdr
                .calls()
                .into_iter()
                .filter_map(|c| match c {
                    FakeCall::StartAgent(s) => Some(s),
                    _ => None,
                })
                .collect()
        }

        /// Calls that would build, launch into or tear down Herdr state.
        fn herdr_churn(d: &Daemon) -> Vec<FakeCall> {
            d.fakes
                .herdr
                .calls()
                .into_iter()
                .filter(|c| {
                    matches!(
                        c,
                        FakeCall::CreateWorkspace(_)
                            | FakeCall::CreateTab(_)
                            | FakeCall::SplitPane(_)
                            | FakeCall::StartAgent(_)
                            | FakeCall::CloseWorkspace(_)
                            | FakeCall::CloseTab(_)
                            | FakeCall::ClosePane(_)
                    )
                })
                .collect()
        }

        /// A claude session starts on `pane` and the observer records it as the clone's occupant.
        async fn session_starts(d: &Daemon, seat: &str, pane: &HerdrPaneId, id: &str) {
            let before = d.clone_of(seat).occupant.map(|o| o.native_session);
            d.fakes
                .herdr
                .set_agent(pane, agent("claude", AgentSession::Id(id.into())));
            eventually("the session is the clone's occupant", || {
                d.clone_of(seat)
                    .occupant
                    .is_some_and(|o| Some(o.native_session) != before)
            })
            .await;
        }

        async fn session_ends(d: &Daemon, seat: &str, pane: &HerdrPaneId) {
            d.fakes.herdr.set_agent(pane, None);
            eventually("the occupant is gone", || {
                d.clone_of(seat).occupant.is_none()
            })
            .await;
        }

        /// Herdr restarts as `restart(keep_metadata, keep_terminal_ids)` does and the daemon records the new
        /// incarnation (the resume grace runs from that record, so the clock moves only after it).
        async fn herdr_restarts(
            d: &Daemon,
            root: &Path,
            keep: bool,
            old: &HerdrPaneId,
        ) -> HerdrPaneId {
            let new = herdr_restart_with(d, root, old, |h| h.restart(keep, keep)).await;
            assert_ne!(&new, old, "the restart renumbered the pane");
            new
        }

        /// The same, for a restart that keeps the pane ids (Herdr's session restore, as in spike 3):
        /// returns the pane, which has the id it had.
        async fn herdr_restarts_keeping_pane_ids(
            d: &Daemon,
            root: &Path,
            keep: bool,
            old: &HerdrPaneId,
        ) -> HerdrPaneId {
            let new =
                herdr_restart_with(d, root, old, |h| h.cold_restart_keeping_pane_ids(keep)).await;
            assert_eq!(&new, old, "the restart preserved the pane id");
            new
        }

        async fn herdr_restart_with(
            d: &Daemon,
            root: &Path,
            old: &HerdrPaneId,
            restart: impl FnOnce(&FakeHerdr),
        ) -> HerdrPaneId {
            let journal = Journal::open(&Journal::path_in(root)).unwrap();
            let before = journal.meta_get("incarnation:changed_at").unwrap();
            let at = all_panes(d).await.iter().position(|p| p == old).unwrap();
            // The manual clock stamps the record: move it so the new stamp differs from the old one.
            d.fakes.clock.advance(chrono::Duration::seconds(5));
            restart(&d.fakes.herdr);
            let new = all_panes(d).await[at].clone();
            // The fake bumps its generation on every (re)subscription: wait for the observation loop to
            // resubscribe and for the journal to hold the incarnation Herdr reports now.
            let deadline = Instant::now() + WAIT;
            loop {
                let now =
                    serde_json::to_string(&d.fakes.herdr.snapshot().await.unwrap().incarnation)
                        .unwrap();
                if journal.meta_get("incarnation:changed_at").unwrap() != before
                    && journal.meta_get("incarnation:last").unwrap().as_deref()
                        == Some(now.as_str())
                {
                    break;
                }
                assert!(
                    Instant::now() < deadline,
                    "the new incarnation was never recorded"
                );
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            // Let the step that recorded it finish before the clock moves again.
            tokio::time::sleep(Duration::from_millis(300)).await;
            new
        }

        /// Any Herdr event makes the observation loop take another step (the manual clock does not).
        fn poke(d: &Daemon, tab: &herdr_graph::model::HerdrTabId) {
            d.fakes.herdr.add_user_pane(tab, "poke");
        }

        async fn only_tab(d: &Daemon) -> herdr_graph::model::HerdrTabId {
            let snap = d.fakes.herdr.snapshot().await.unwrap();
            snap.workspaces[0].tabs[0].id.clone()
        }

        async fn all_panes(d: &Daemon) -> Vec<HerdrPaneId> {
            d.fakes
                .herdr
                .snapshot()
                .await
                .unwrap()
                .workspaces
                .iter()
                .flat_map(|w| w.tabs.iter())
                .flat_map(|t| t.panes.iter())
                .map(|p| p.id.clone())
                .collect()
        }

        /// Flow 2: participation belongs to the seat, not the session. `/clear` (a new session on the same
        /// pane), the agent exiting and a new agent starting change no membership, release nothing and
        /// resolve no second seat.
        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn sweep_clear_and_agent_exit_keep_memberships() {
            let (_dir, root) = new_instance();
            let d = Daemon::start(&root).await;
            let pane = seated_and_invited(&d, "worker", "claude", "th-1").await;
            session_starts(&d, "worker", &pane, "s1").await;
            tokio::time::sleep(Duration::from_millis(300)).await;
            let members = memberships(&d, "th-1");
            let invitations = d.clone_of("worker").invitations;
            let resolves = d.fakes.panes.resolve_ops().len();
            assert!(!members.is_empty() && !invitations.is_empty());

            // `/clear`: the same pane, a new session id.
            session_starts(&d, "worker", &pane, "s2").await;
            // The agent exits, and later a new one starts.
            session_ends(&d, "worker", &pane).await;
            tokio::time::sleep(Duration::from_millis(300)).await;
            session_starts(&d, "worker", &pane, "s3").await;
            tokio::time::sleep(Duration::from_millis(300)).await;

            let now = d.clone_of("worker");
            assert_eq!(now.threads_seat.as_deref(), Some("th-1"));
            assert_eq!(now.lifecycle, CloneLifecycle::Active);
            assert_eq!(
                now.invitations, invitations,
                "the invitations are untouched"
            );
            assert_eq!(
                memberships(&d, "th-1"),
                members,
                "memberships are untouched"
            );
            assert_eq!(d.fakes.threads.call_count("release_requirement"), 0);
            assert_eq!(
                d.fakes.panes.resolve_ops().len(),
                resolves,
                "no second resolution"
            );
            d.stop().await;
        }

        /// Flow 3: a live Herdr handoff (same ids, tokens dropped) leaves the seated clone bound to its pane;
        /// nothing is created, launched or closed and no operator step is needed.
        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn sweep_live_handoff_recovers_without_operator() {
            let (_dir, root) = new_instance();
            let d = Daemon::start(&root).await;
            let pane = seated_and_invited(&d, "foreman", "shell", "th-1").await;
            eventually("the committed seat fact", || {
                d.clone_of("foreman").seat_fact.is_some()
            })
            .await;
            let journal = Journal::open(&Journal::path_in(&root)).unwrap();
            let before = journal.meta_get("incarnation:changed_at").unwrap();
            d.fakes.clock.advance(chrono::Duration::seconds(5));
            let resolves = d.fakes.panes.resolve_ops().len();
            d.fakes.herdr.clear_calls();

            d.fakes.herdr.live_handoff();
            eventually("the new incarnation is seen", || {
                journal.meta_get("incarnation:changed_at").unwrap() != before
            })
            .await;
            eventually("the seat fact is read again after the handoff", || {
                d.clone_of("foreman")
                    .seat_fact
                    .is_some_and(|f| f.read_at >= d.fakes.clock.now())
            })
            .await;
            tokio::time::sleep(Duration::from_millis(300)).await;

            let now = d.clone_of("foreman");
            assert_eq!(now.lifecycle, CloneLifecycle::Active);
            assert_eq!(now.runtime.availability, Availability::Present);
            assert_eq!(
                now.runtime.bound.and_then(|b| b.pane_id),
                Some(pane.clone())
            );
            assert_eq!(now.threads_seat.as_deref(), Some("th-1"));
            assert_eq!(d.fakes.panes.resolve_ops().len(), resolves);
            assert_eq!(herdr_churn(&d).len(), 0, "{:?}", d.fakes.herdr.calls());
            assert_eq!(d.fakes.threads.call_count("release_requirement"), 0);
            d.stop().await;
        }

        /// A claude clone whose first session ended, seated as `th-1`; returns its pane and the tab to poke.
        async fn resumable_clone(d: &Daemon) -> (HerdrPaneId, herdr_graph::model::HerdrTabId) {
            let pane = seated_and_invited(d, "worker", "claude", "th-1").await;
            session_starts(d, "worker", &pane, "sess-1").await;
            session_ends(d, "worker", &pane).await;
            eventually("the committed seat fact", || {
                d.clone_of("worker").seat_fact.is_some()
            })
            .await;
            let tab = only_tab(d).await;
            (pane, tab)
        }

        /// Flow 4a: headless cold restart that keeps the pane ids and the graph tokens, with threads unable to
        /// place the seat yet (the agent has not checked in again). A seated clone is located only by threads,
        /// so it is Unknown, never recreated; after the incarnation grace its agent is resumed with its last
        /// session into the pane it had, keyed; the keyed check-in resolves the seat and the clone is Present.
        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn sweep_headless_cold_restart_resumes() {
            let (_dir, root) = new_instance();
            let d = Daemon::start(&root).await;
            let (old, tab) = resumable_clone(&d).await;
            d.fakes
                .seat_view
                .set(&tseat("th-1"), SeatStatus::Unresolved);
            d.fakes.herdr.clear_calls();

            let pane = herdr_restarts_keeping_pane_ids(&d, &root, true, &old).await;
            eventually("the clone is Unknown while threads cannot place it", || {
                d.clone_of("worker").runtime.availability == Availability::Unknown
            })
            .await;
            assert!(start_calls(&d).is_empty(), "inside the incarnation grace");

            d.fakes.clock.advance(chrono::Duration::seconds(91));
            poke(&d, &tab);
            eventually("the agent is resumed", || !start_calls(&d).is_empty()).await;
            tokio::time::sleep(Duration::from_millis(300)).await;
            let starts = start_calls(&d);
            assert_eq!(starts.len(), 1, "{starts:?}");
            assert_eq!(starts[0].pane, pane);
            assert_eq!(starts[0].args, ["--resume", "sess-1"]);
            assert_eq!(
                starts[0].env,
                herdr_graph::model::launch::agent_env(&d.clone_of("worker").id, true)
            );
            assert_eq!(
                herdr_churn(&d).len(),
                1,
                "only the resume: {:?}",
                d.fakes.herdr.calls()
            );

            // The keyed check-in reattaches the seat: threads resolves it to the pane.
            d.fakes
                .seat_view
                .set(&tseat("th-1"), SeatStatus::Resolved { pane: pane.clone() });
            eventually("the clone is present on its pane", || {
                let c = d.clone_of("worker");
                c.runtime.availability == Availability::Present
                    && c.runtime.bound.and_then(|b| b.pane_id) == Some(pane.clone())
            })
            .await;
            assert_eq!(d.clone_of("worker").threads_seat.as_deref(), Some("th-1"));
            d.stop().await;
        }

        /// Flow 4b: headless cold restart that dropped the graph tokens, with Herdr resuming the agent in the
        /// renumbered pane. With no token and no operator, threads' Resolved answer for the seat is what binds
        /// the clone to that pane; the resumed session is adopted and graph launches nothing.
        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn sweep_headless_cold_restart_without_tokens_follows_the_seat() {
            let (_dir, root) = new_instance();
            let d = Daemon::start(&root).await;
            let (old, tab) = resumable_clone(&d).await;
            d.fakes.herdr.clear_calls();

            let new = herdr_restarts(&d, &root, false, &old).await;
            threads_resolves(&d, &new, "th-1");
            d.fakes
                .herdr
                .set_agent(&new, agent("claude", AgentSession::Id("sess-1".into())));
            eventually("the clone follows its seat to the renumbered pane", || {
                let c = d.clone_of("worker");
                c.runtime.availability == Availability::Present
                    && c.runtime.bound.and_then(|b| b.pane_id) == Some(new.clone())
            })
            .await;
            eventually("the resumed session is the clone's occupant", || {
                d.clone_of("worker").occupant.is_some()
            })
            .await;
            d.fakes.clock.advance(chrono::Duration::seconds(91));
            poke(&d, &tab);
            tokio::time::sleep(Duration::from_millis(500)).await;
            let now = d.clone_of("worker");
            assert_eq!(now.lifecycle, CloneLifecycle::Active);
            assert_eq!(now.threads_seat.as_deref(), Some("th-1"));
            assert!(start_calls(&d).is_empty(), "{:?}", d.fakes.herdr.calls());
            assert_eq!(
                herdr_churn(&d).len(),
                0,
                "nothing created or closed: {:?}",
                d.fakes.herdr.calls()
            );
            d.stop().await;
        }

        /// Flow 5: a clone closed with its pane and brought back by `undo` succeeds onto the seat of its
        /// reopened pane: `threads_seat` moves once (the old seat kept as history), the invitations are
        /// re-keyed to the new seat and the clone is active again.
        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn sweep_undo_restores_onto_a_succeeded_seat() {
            let (_dir, root) = new_instance();
            // `foreman` would be the node manager, whose observed closure is kept for a Restore instead of
            // retiring (manager-seats spec §4.9); this flow is about a retired clone, so opt out.
            crate::support::node_manager_opt_out(&root);
            let d = Daemon::start(&root).await;
            d.committed(&["teamspace", "create", "t", "--active"]).await;
            d.committed(&[
                "seat",
                "create",
                "foreman",
                "--teamspace",
                "t",
                "--active",
                "--harness",
                "shell",
            ])
            .await;
            eventually("the first pane", || d.pane("foreman").is_some()).await;
            d.committed(&["clone", "add", "foreman"]).await;
            eventually("both clones' panes", || {
                let cs = d.clones_of("foreman");
                cs.len() == 2 && cs.iter().all(|c| c.runtime.bound.is_some())
            })
            .await;
            let victim = d
                .clones_of("foreman")
                .into_iter()
                .find(|c| {
                    c.runtime.bound.as_ref().and_then(|b| b.pane_id.clone()) != d.pane("foreman")
                })
                .unwrap();
            let vpane = victim
                .runtime
                .bound
                .as_ref()
                .and_then(|b| b.pane_id.clone())
                .unwrap();
            threads_resolves(&d, &vpane, "th-A");
            eventually("the victim is seated and invited", || {
                let c = clone_by_id(&d, "foreman", &victim.id);
                c.threads_seat.as_deref() == Some("th-A")
                    && !c.invitations.is_empty()
                    && !memberships(&d, "th-A").is_empty()
            })
            .await;

            // Closing the pane retires the clone; threads retires its seat for good.
            d.fakes.herdr.user_close_pane(&vpane);
            d.fakes.seat_view.set(
                &tseat("th-A"),
                SeatStatus::Retired {
                    kind: RetirementKind::Final,
                    keyed: true,
                    retired_at: None,
                },
            );
            eventually("the clone retires", || {
                clone_by_id(&d, "foreman", &victim.id).lifecycle == CloneLifecycle::Retired
            })
            .await;
            let act = {
                let list = d.call("undo.list", json!({})).await.unwrap();
                list["candidates"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|c| c["summary"].as_str().is_some_and(|s| s.contains("closure")))
                    .unwrap_or_else(|| panic!("no closure to undo: {list}"))["act"]
                    .as_str()
                    .unwrap()
                    .to_owned()
            };
            let plan = d
                .call("plan.create", json!({ "words": ["undo", act] }))
                .await
                .unwrap();
            let r = d
                .call(
                    "undo.apply",
                    json!({ "plan": plan["plan_id"], "confirm": plan["hash"], "mode": "relay" }),
                )
                .await
                .unwrap();
            assert_eq!(r["state"], "admitted", "{r}");

            // The clone comes back with a Restore intent in a reopened pane; threads gives that pane a new seat.
            eventually("the clone is active in a reopened pane", || {
                let c = clone_by_id(&d, "foreman", &victim.id);
                c.lifecycle == CloneLifecycle::Active
                    && c.runtime
                        .bound
                        .as_ref()
                        .and_then(|b| b.pane_id.clone())
                        .is_some()
            })
            .await;
            let reopened = clone_by_id(&d, "foreman", &victim.id)
                .runtime
                .bound
                .and_then(|b| b.pane_id)
                .unwrap();
            assert_ne!(reopened, vpane);
            threads_resolves(&d, &reopened, "th-B");
            eventually("the seat succeeds to th-B", || {
                clone_by_id(&d, "foreman", &victim.id)
                    .threads_seat
                    .as_deref()
                    == Some("th-B")
            })
            .await;
            eventually("the invitations follow the new seat", || {
                let c = clone_by_id(&d, "foreman", &victim.id);
                !c.invitations.is_empty()
                    && c.invitations
                        .iter()
                        .all(|i| i.link.as_ref().is_some_and(|l| l.seat == "th-B"))
                    && !memberships(&d, "th-B").is_empty()
            })
            .await;
            let now = clone_by_id(&d, "foreman", &victim.id);
            assert_eq!(now.threads_seat_history, vec!["th-A".to_owned()]);
            assert_eq!(now.lifecycle, CloneLifecycle::Active);
            assert!(
                matches!(now.seat_intent, Some(SeatIntent::Restore { ref seat, threads_done: true, .. }) if seat == "th-B"),
                "{:?}",
                now.seat_intent
            );
            d.stop().await;
        }

        /// Flow 6: `/seat` reports pending invitations as thread and constraint only, never an acceptance
        /// command; acceptance belongs to herdr-threads.
        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn sweep_seat_reply_has_no_accept_command() {
            let (_dir, root) = new_instance();
            let d = Daemon::start(&root).await;
            let pane = seated_and_invited(&d, "worker", "claude", "th-1").await;
            session_starts(&d, "worker", &pane, "s1").await;
            let caller = serde_json::to_value(herdr_graph::daemon::registry::CallerInfo {
                pane_id: Some(pane.0.clone()),
                ..Default::default()
            })
            .unwrap();
            let deadline = Instant::now() + WAIT;
            let reply = loop {
                let r = d
                    .call("seat.resolve", json!({ "_caller": caller }))
                    .await
                    .unwrap();
                if r["pending_invitations"]
                    .as_array()
                    .is_some_and(|a| !a.is_empty())
                {
                    break r;
                }
                assert!(Instant::now() < deadline, "no pending invitation in {r}");
                tokio::time::sleep(Duration::from_millis(50)).await;
            };
            assert_eq!(reply["resolution"]["status"], "bound", "{reply}");
            for inv in reply["pending_invitations"].as_array().unwrap() {
                let mut keys: Vec<_> = inv.as_object().unwrap().keys().cloned().collect();
                keys.sort();
                assert_eq!(keys, ["constraint", "thread"], "{inv}");
            }
            let text = herdr_graph::bootstrap::render_seat(&reply);
            assert!(
                text.contains("pending invitations (accept through herdr-threads):"),
                "{text}"
            );
            for forbidden in [
                "accept-required",
                "accept_command",
                "herdr-threads accept",
                "--requirement",
            ] {
                assert!(!text.contains(forbidden), "{forbidden:?} in:\n{text}");
            }
            assert!(
                !text.lines().any(|l| l.trim_start().starts_with("run ")),
                "no command for the agent to run:\n{text}"
            );
            d.stop().await;
        }

        // -------------------------------------------------------------------------------------
        // resurrect on undo and frictionless Herdr restart (hg-lnw.12): the composed daemon with the
        // fake threads 3.6.0 seat-lifecycle model on
        // -------------------------------------------------------------------------------------

        /// A composed daemon whose fake threads runs the 3.5.0/3.6.0 seat-lifecycle model on the daemon's seat
        /// view and manual clock (reversible keyless closes, the 24 h and 7 d windows, ResurrectSeat, U2).
        async fn model_daemon(root: &Path) -> Daemon {
            let fakes = Fakes::new();
            fakes
                .threads
                .enable_resurrect(fakes.seat_view.clone(), fakes.clock.clone());
            let threads = fakes.threads.clone();
            Daemon::start_with(root, fakes, threads).await
        }

        /// A legacy workspace `legacy` with tab `worker`: one claude pane running session `session` (threads
        /// resolves it to `seat`) beside a plain pane, adopted as teamspace `legacy` and seat `worker`. Returns
        /// the keyless clone, its pane and the tab.
        async fn adopted_keyless(
            d: &Daemon,
            seat: &str,
            session: &str,
        ) -> (CloneRecord, HerdrPaneId, herdr_graph::model::HerdrTabId) {
            use herdr_graph::ports::herdr::{CreateTab, CreateWorkspace};
            let ws = d
                .fakes
                .herdr
                .create_workspace(CreateWorkspace {
                    label: "legacy".into(),
                    cwd: PathBuf::from("/"),
                    env: vec![],
                })
                .await
                .unwrap()
                .workspace
                .unwrap();
            let tab = d
                .fakes
                .herdr
                .create_tab(CreateTab {
                    workspace: ws,
                    label: "worker".into(),
                    cwd: PathBuf::from("/"),
                    env: vec![],
                })
                .await
                .unwrap();
            let (tab, pane) = (tab.tab.unwrap(), tab.pane.unwrap());
            d.fakes.herdr.add_user_pane(&tab, "notes");
            d.fakes
                .herdr
                .set_agent(&pane, agent("claude", AgentSession::Id(session.into())));
            threads_resolves(d, &pane, seat);
            d.committed(&["teamspace", "adopt", "legacy"]).await;
            d.committed(&["seat", "adopt", "worker", "--harness", "claude"])
                .await;
            eventually("the adopted keyless clone on its seat and pane", || {
                d.clones_of("worker").first().is_some_and(|c| {
                    c.keyless
                        && c.threads_seat.as_deref() == Some(seat)
                        && c.runtime.bound.as_ref().and_then(|b| b.pane_id.as_ref()) == Some(&pane)
                        && c.seat_fact.as_ref().is_some_and(|f| {
                            f.seat == seat
                                && f.state == SeatFactState::Resolved { pane: pane.clone() }
                        })
                })
            })
            .await;
            (d.clone_of("worker"), pane, tab)
        }

        /// The act of the observed closure of a pane, from `undo.list`.
        async fn closure_act(d: &Daemon) -> String {
            let list = d.call("undo.list", json!({})).await.unwrap();
            list["candidates"]
                .as_array()
                .unwrap()
                .iter()
                .find(|c| c["summary"].as_str().is_some_and(|s| s.contains("closure")))
                .unwrap_or_else(|| panic!("no closure to undo: {list}"))["act"]
                .as_str()
                .unwrap()
                .to_owned()
        }

        /// `undo <act>` through the daemon: returns the plan preview text and admits the undo.
        async fn undo(d: &Daemon, act: &str) -> String {
            let plan = d
                .call("plan.create", json!({ "words": ["undo", act] }))
                .await
                .unwrap();
            let r = d
                .call(
                    "undo.apply",
                    json!({ "plan": plan["plan_id"], "confirm": plan["hash"], "mode": "relay" }),
                )
                .await
                .unwrap();
            assert_eq!(r["state"], "admitted", "{r}");
            plan.to_string()
        }

        /// The keyless close-then-undo window under test, by the age of the threads retirement at the undo.
        #[derive(Clone, Copy, Debug, PartialEq)]
        enum Window {
            /// Before `retired_at + 24h`: everything returns.
            Fresh,
            /// 24 h to 7 d: memberships return, ordinary pending invitations settled.
            Settled,
            /// After 7 d: the retirement is final, fresh-seat succession.
            Final,
        }

        /// Spec §3 end to end through the composed daemon: an adopted keyless clone with an external accepted
        /// membership and an ordinary pending invitation is closed by the user (threads retires its seat
        /// reversibly), the clock moves into `w`, and `undo` brings it back. Inside 7 d the same seat is
        /// resurrected onto the reopened pane (external membership kept, invitation re-issued after 24 h) and
        /// the restore launch resumes the last session; after 7 d the clone succeeds onto the reopened pane's
        /// fresh seat. The undo preview names the window.
        async fn keyless_close_then_undo(w: Window) {
            let (_dir, root) = new_instance();
            // As flow 5: the node manager's observed closure is kept for a Restore instead of retiring.
            crate::support::node_manager_opt_out(&root);
            let d = model_daemon(&root).await;
            let (clone, pane, _tab) = adopted_keyless(&d, "th-A", "adopt-1").await;
            // A thread graph does not manage, which the seat accepted, and an ordinary invitation graph
            // does not own: what threads keeps (memberships) and settles (pending ordinary) by window.
            let ext = ThreadRef("ext-chat".into());
            let pending = ThreadRef("ext-pending".into());
            d.fakes.threads.add_thread(&ext.0, "external chat");
            d.fakes.threads.add_thread(&pending.0, "external invite");
            for t in [&ext, &pending] {
                d.fakes
                    .threads
                    .invite(
                        t,
                        &tseat("th-A"),
                        herdr_graph::model::clone::InviteConstraint::Ordinary,
                        &OpKey(format!("ext-{}", t.0)),
                    )
                    .await
                    .unwrap();
            }
            d.fakes.threads.accept(&ext, &tseat("th-A"));

            // The user closes the agent pane: threads retires the keyless seat reversibly (3.5.0) and graph
            // retires the clone.
            d.fakes.herdr.set_agent(&pane, None);
            d.fakes.herdr.user_close_pane(&pane);
            let kind = d
                .fakes
                .threads
                .close_pane(&d.fakes.seat_view, &tseat("th-A"));
            assert_eq!(kind, RetirementKind::Reversible);
            eventually("the clone retires on a reversible keyless fact", || {
                let c = clone_by_id(&d, "worker", &clone.id);
                c.lifecycle == CloneLifecycle::Retired
                    && c.seat_fact.as_ref().is_some_and(|f| {
                        matches!(
                            f.state,
                            SeatFactState::Retired {
                                reversible: true,
                                keyed: false,
                                ..
                            }
                        )
                    })
            })
            .await;

            let hours = match w {
                Window::Fresh => 1,
                Window::Settled => 30,
                Window::Final => 8 * 24,
            };
            d.fakes.clock.advance(chrono::Duration::hours(hours));
            d.fakes.threads.settle_windows();
            // A retired clone's fact is not re-read until the undo writes its Restore: the preview names the
            // window from the recorded `retired_at`, the want from the fact read after the undo.
            d.fakes.herdr.clear_calls();
            let preview = undo(&d, &closure_act(&d).await).await;
            let named = match w {
                Window::Fresh => "comes back with everything",
                Window::Settled => "comes back with its memberships and history",
                Window::Final => "is final; the pane gets a fresh threads seat",
            };
            assert!(
                preview.contains(named),
                "the undo preview names the {w:?} window ({named:?}): {preview}"
            );

            eventually("the clone is active in a reopened pane", || {
                let c = clone_by_id(&d, "worker", &clone.id);
                c.lifecycle == CloneLifecycle::Active
                    && c.runtime
                        .bound
                        .as_ref()
                        .and_then(|b| b.pane_id.as_ref())
                        .is_some_and(|p| p != &pane)
            })
            .await;
            let reopened = clone_by_id(&d, "worker", &clone.id)
                .runtime
                .bound
                .and_then(|b| b.pane_id)
                .unwrap();

            if w == Window::Final {
                assert_eq!(d.fakes.threads.call_count("resurrect_seat"), 0);
                threads_resolves(&d, &reopened, "th-B");
                eventually("the seat succeeds to the fresh seat", || {
                    clone_by_id(&d, "worker", &clone.id).threads_seat.as_deref() == Some("th-B")
                })
                .await;
                let now = clone_by_id(&d, "worker", &clone.id);
                assert_eq!(now.threads_seat_history, vec!["th-A".to_owned()]);
                assert!(d.fakes.threads.member(&ext, &tseat("th-B")).is_none());
                d.stop().await;
                return;
            }

            eventually("the original seat is resurrected and the restore launched", || {
                let c = clone_by_id(&d, "worker", &clone.id);
                matches!(c.seat_intent, Some(SeatIntent::Restore { ref seat, threads_done: true, .. }) if seat == "th-A")
                    && !start_calls(&d).is_empty()
            })
            .await;
            assert_eq!(
                d.fakes.threads.lifecycle_calls("resurrect_seat"),
                vec!["th-A"]
            );
            assert_eq!(d.fakes.threads.call_count("unretire_seat"), 0);
            assert_eq!(
                d.fakes.seat_view.status(&tseat("th-A")),
                Some(SeatStatus::Resolved {
                    pane: reopened.clone()
                })
            );
            let now = clone_by_id(&d, "worker", &clone.id);
            assert_eq!(now.threads_seat.as_deref(), Some("th-A"));
            assert!(now.threads_seat_history.is_empty(), "no succession");
            let starts = start_calls(&d);
            assert_eq!(starts.len(), 1, "{starts:?}");
            assert_eq!(starts[0].pane, reopened);
            assert_eq!(starts[0].args, ["--resume", "adopt-1"]);
            assert_eq!(
                d.fakes
                    .threads
                    .member(&ext, &tseat("th-A"))
                    .map(|m| m.state),
                Some(herdr_graph::model::clone::InvitationState::Accepted),
                "the external membership returns"
            );
            assert_eq!(
                d.fakes.threads.member(&pending, &tseat("th-A")).is_some(),
                w == Window::Fresh,
                "an ordinary invitation others sent returns only before 24 h"
            );
            d.stop().await;
        }

        /// Spec §3 row 1 end to end: a created (keyed) claude clone closed by the user retires its seat
        /// reversibly because its continuity key is bound; `undo` unretires the same seat (no ResurrectSeat, no
        /// succession), keeps the accepted external membership, and the restore launch resumes the session.
        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn sweep_keyed_close_then_undo_unretires_the_same_seat() {
            let (_dir, root) = new_instance();
            crate::support::node_manager_opt_out(&root);
            let d = model_daemon(&root).await;
            // A second clone of the seat is the one closed: closing the only clone's pane would make the
            // active seat start a replacement clone (as flow 5).
            start_seat(&d, "worker", "claude").await;
            d.committed(&["clone", "add", "worker"]).await;
            eventually("both clones' panes", || {
                let cs = d.clones_of("worker");
                cs.len() == 2 && cs.iter().all(|c| c.runtime.bound.is_some())
            })
            .await;
            let first = d.pane("worker");
            let clone = d
                .clones_of("worker")
                .into_iter()
                .find(|c| c.runtime.bound.as_ref().and_then(|b| b.pane_id.clone()) != first)
                .unwrap();
            let pane = clone
                .runtime
                .bound
                .as_ref()
                .and_then(|b| b.pane_id.clone())
                .unwrap();
            threads_resolves(&d, &pane, "th-A");
            d.fakes
                .herdr
                .set_agent(&pane, agent("claude", AgentSession::Id("sess-1".into())));
            eventually("seated, keyed on th-A, with its session", || {
                let c = clone_by_id(&d, "worker", &clone.id);
                c.threads_seat.as_deref() == Some("th-A")
                    && c.occupant.is_some()
                    && c.key_reservation.is_some_and(|k| {
                        d.fakes.threads.key_binding(&k.key).as_deref() == Some("th-A")
                    })
            })
            .await;
            let ext = ThreadRef("ext-chat".into());
            d.fakes.threads.add_thread(&ext.0, "external chat");
            d.fakes
                .threads
                .invite(
                    &ext,
                    &tseat("th-A"),
                    herdr_graph::model::clone::InviteConstraint::Ordinary,
                    &OpKey("ext".into()),
                )
                .await
                .unwrap();
            d.fakes.threads.accept(&ext, &tseat("th-A"));

            d.fakes.herdr.set_agent(&pane, None);
            d.fakes.herdr.user_close_pane(&pane);
            let kind = d
                .fakes
                .threads
                .close_pane(&d.fakes.seat_view, &tseat("th-A"));
            assert_eq!(kind, RetirementKind::Reversible);
            eventually("the clone retires", || {
                clone_by_id(&d, "worker", &clone.id).lifecycle == CloneLifecycle::Retired
            })
            .await;
            d.fakes.herdr.clear_calls();
            undo(&d, &closure_act(&d).await).await;
            eventually("the same seat is unretired and the restore launched", || {
                let c = clone_by_id(&d, "worker", &clone.id);
                matches!(c.seat_intent, Some(SeatIntent::Restore { ref seat, threads_done: true, .. }) if seat == "th-A")
                    && c.runtime.bound.as_ref().and_then(|b| b.pane_id.as_ref()).is_some_and(|p| p != &pane)
            })
            .await;
            let reopened = clone_by_id(&d, "worker", &clone.id)
                .runtime
                .bound
                .and_then(|b| b.pane_id)
                .unwrap();
            let on_reopened = || {
                start_calls(&d)
                    .into_iter()
                    .filter(|s| s.pane == reopened)
                    .collect::<Vec<_>>()
            };
            eventually("the restore launch", || !on_reopened().is_empty()).await;
            assert_eq!(
                d.fakes.threads.lifecycle_calls("unretire_seat"),
                vec!["th-A"]
            );
            assert_eq!(d.fakes.threads.call_count("resurrect_seat"), 0);
            let now = clone_by_id(&d, "worker", &clone.id);
            assert_eq!(now.threads_seat.as_deref(), Some("th-A"));
            assert!(now.threads_seat_history.is_empty(), "no succession");
            tokio::time::sleep(Duration::from_millis(300)).await;
            let starts = on_reopened();
            assert_eq!(starts.len(), 1, "{starts:?}");
            assert_eq!(starts[0].args, ["--resume", "sess-1"]);
            assert_eq!(
                d.fakes
                    .threads
                    .member(&ext, &tseat("th-A"))
                    .map(|m| m.state),
                Some(herdr_graph::model::clone::InvitationState::Accepted)
            );
            d.stop().await;
        }

        /// Spec §4 end to end through the composed daemon: a Herdr cold restart (pane ids kept) with a created
        /// keyed claude seat, an adopted keyless claude seat and a graph-created shell seat, each holding a
        /// session-less or ended agent, and threads holding every seat for the restart. With no operator step,
        /// graph rebinds each held seat onto its own pane (U2, one op key per incarnation), nothing launches in
        /// the shell pane, both agent seats resume their last session once the 90 s grace ends, and no
        /// `restart_held` row remains.
        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn sweep_cold_restart_rebinds_every_seat_kind() {
            let (_dir, root) = new_instance();
            crate::support::node_manager_opt_out(&root);
            let d = model_daemon(&root).await;
            let keyed = seated_and_invited(&d, "kc", "claude", "th-K").await;
            session_starts(&d, "kc", &keyed, "kc-1").await;
            session_ends(&d, "kc", &keyed).await;
            d.committed(&[
                "seat",
                "create",
                "sh",
                "--teamspace",
                "t",
                "--active",
                "--harness",
                "shell",
            ])
            .await;
            eventually("the shell clone's pane", || d.pane("sh").is_some()).await;
            let shell = d.pane("sh").unwrap();
            threads_resolves(&d, &shell, "th-S");
            eventually("the shell seat is seated", || {
                seat_of(&d, "sh").as_deref() == Some("th-S")
            })
            .await;
            let (_, adopted, tab) = adopted_keyless(&d, "th-A", "adopt-1").await;
            session_ends(&d, "worker", &adopted).await;
            eventually("every seat fact is Resolved on its pane", || {
                [("kc", &keyed), ("sh", &shell), ("worker", &adopted)]
                    .iter()
                    .all(|(n, p)| {
                        d.clone_of(n).seat_fact.is_some_and(|f| {
                            f.state == SeatFactState::Resolved { pane: (*p).clone() }
                        })
                    })
            })
            .await;
            d.fakes.herdr.clear_calls();

            herdr_restarts_keeping_pane_ids(&d, &root, true, &keyed).await;
            for (seat, pane) in [("th-K", &keyed), ("th-S", &shell), ("th-A", &adopted)] {
                d.fakes.threads.hold_for_restart(&tseat(seat), pane);
            }
            eventually("graph rebinds every held seat onto its own pane", || {
                [("th-K", &keyed), ("th-S", &shell), ("th-A", &adopted)]
                    .iter()
                    .all(|(s, p)| {
                        d.fakes.seat_view.status(&tseat(s))
                            == Some(SeatStatus::Resolved { pane: (*p).clone() })
                    })
            })
            .await;
            let mut rebound = d.fakes.threads.lifecycle_calls("rebind_held_seat");
            rebound.sort();
            rebound.dedup();
            assert_eq!(rebound, ["th-A", "th-K", "th-S"]);
            assert!(
                d.fakes
                    .threads
                    .lifecycle_ops("rebind_held_seat")
                    .iter()
                    .all(|op| op.0.starts_with("rebind:")),
                "{:?}",
                d.fakes.threads.lifecycle_ops("rebind_held_seat")
            );
            assert!(start_calls(&d).is_empty(), "resumes wait out the grace");

            d.fakes.clock.advance(chrono::Duration::seconds(91));
            poke(&d, &tab);
            eventually("both agent seats resume", || start_calls(&d).len() >= 2).await;
            tokio::time::sleep(Duration::from_millis(300)).await;
            let mut starts: Vec<_> = start_calls(&d)
                .into_iter()
                .map(|s| (s.pane, s.args))
                .collect();
            starts.sort();
            let mut want = vec![
                (
                    keyed.clone(),
                    vec!["--resume".to_owned(), "kc-1".to_owned()],
                ),
                (
                    adopted.clone(),
                    vec!["--resume".to_owned(), "adopt-1".to_owned()],
                ),
            ];
            want.sort();
            assert_eq!(starts, want, "nothing launches in the shell pane");
            for (n, s) in [("kc", "th-K"), ("sh", "th-S"), ("worker", "th-A")] {
                assert_eq!(seat_of(&d, n).as_deref(), Some(s), "{n} keeps its seat");
            }
            let status = d.call("status", json!({})).await.unwrap();
            assert_eq!(
                status["components"]["clones"]["restart_held"],
                json!([]),
                "{status}"
            );
            d.stop().await;
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn sweep_keyless_close_then_undo_before_24h_resurrects() {
            keyless_close_then_undo(Window::Fresh).await;
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn sweep_keyless_close_then_undo_between_24h_and_7d_resurrects() {
            keyless_close_then_undo(Window::Settled).await;
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn sweep_keyless_close_then_undo_after_7d_takes_a_fresh_seat() {
            keyless_close_then_undo(Window::Final).await;
        }
    }
}

// =============================================================================================
// every §10 command reaches a handler (feature test-support: the binary with fake services)
// =============================================================================================

#[cfg(feature = "test-support")]
mod cli_sweep {
    use serde_json::Value;
    use std::os::unix::net::UnixListener;
    use std::path::PathBuf;
    use std::process::{Command, Output};

    struct Fixture {
        /// Dropped first: shuts the daemon down and sweeps every process carrying its marker.
        root: super::support::isolated::TestRoot,
        instance: PathBuf,
        _listener: UnixListener,
    }

    impl Fixture {
        fn new() -> Self {
            let root = super::support::isolated::TestRoot::new();
            let listener = UnixListener::bind(root.herdr_socket()).unwrap();
            let l2 = listener.try_clone().unwrap();
            std::thread::spawn(move || for _conn in l2.incoming() {});
            Fixture {
                instance: root.instance(),
                root,
                _listener: listener,
            }
        }

        /// The binary with the root's scrubbed env: HOME and CLAUDE_CONFIG_DIR are inside the root, so `init`
        /// and `setup claude` write there.
        fn cmd(&self, args: &[&str]) -> Command {
            let mut c = self.root.command(env!("CARGO_BIN_EXE_herdr-graph"));
            c.args(args).env("HG_TEST_FAKE_SERVICES", "1");
            c
        }

        fn run(&self, args: &[&str]) -> Output {
            self.cmd(args).output().unwrap()
        }
    }

    fn text(o: &Output) -> String {
        format!(
            "{}{}",
            String::from_utf8_lossy(&o.stdout),
            String::from_utf8_lossy(&o.stderr)
        )
    }

    /// The binary-level relay leg (spec §3.3): under each agent marker `plan` prints the plan and the relay hint
    /// (never a `[y/n]` prompt, never an apply), and `apply --confirm <hash> --confirmed-by user-relay` commits
    /// it. A wrong hash is refused and creates nothing. A real terminal cannot be provided without a pty (no new
    /// crates), so stdin is null here; marker-over-tty precedence is unit-tested in src/cli/plan.rs
    /// (`agent_marker_blocks_the_prompt_on_a_terminal`) and src/cli/undo.rs (`relay_hint`).
    #[test]
    fn sweep_plan_relay_hint_then_user_relay_apply() {
        let f = Fixture::new();
        let out = f.run(&["init", f.instance.to_str().unwrap()]);
        assert!(out.status.success(), "init: {}", text(&out));
        let out = f.run(&["daemon", "--ensure"]);
        assert!(out.status.success(), "daemon --ensure: {}", text(&out));

        for (i, marker) in [
            "CLAUDE_CODE_SESSION_ID",
            "CODEX_SESSION_ID",
            "CODEX_THREAD_ID",
            "HERDR_GRAPH_SEAT",
        ]
        .into_iter()
        .enumerate()
        {
            let name = format!("relay{i}");
            let o = f
                .cmd(&["plan", "teamspace", "create", &name, "--active"])
                .env(marker, "x")
                .stdin(std::process::Stdio::null())
                .output()
                .unwrap();
            assert!(o.status.success(), "{marker}: {}", text(&o));
            let out = String::from_utf8_lossy(&o.stdout).into_owned();
            assert!(out.contains(&name), "{marker}: plan not shown: {out}");
            assert!(!out.contains("[y/n]"), "{marker}: prompted: {out}");
            let hint = out
                .lines()
                .find(|l| l.contains("show this plan to the user, then run herdr-graph apply "))
                .unwrap_or_else(|| panic!("{marker}: no relay hint: {out}"));
            let words: Vec<&str> = hint.split_whitespace().collect();
            let after = |w: &str| {
                let at = words.iter().position(|x| *x == w).unwrap();
                words[at + 1].trim_end_matches(';').to_owned()
            };
            let (pl, hash) = (after("apply"), after("--confirm"));
            assert!(pl.starts_with("pl_"), "{marker}: plan id {pl}");

            let listed = text(&f.run(&["list", "teamspaces"]));
            assert!(!listed.contains(&name), "{marker}: applied early: {listed}");

            if i == 0 {
                // A wrong hash is refused and creates nothing.
                let bad = f
                    .cmd(&[
                        "apply",
                        &pl,
                        "--confirm",
                        "0000",
                        "--confirmed-by",
                        "user-relay",
                    ])
                    .env(marker, "x")
                    .output()
                    .unwrap();
                assert!(!bad.status.success(), "wrong hash applied: {}", text(&bad));
                let listed = text(&f.run(&["list", "teamspaces"]));
                assert!(!listed.contains(&name), "wrong hash created it: {listed}");
            }

            let ok = f
                .cmd(&[
                    "apply",
                    &pl,
                    "--confirm",
                    &hash,
                    "--confirmed-by",
                    "user-relay",
                ])
                .env(marker, "x")
                .output()
                .unwrap();
            assert!(ok.status.success(), "{marker}: apply: {}", text(&ok));
            let listed = text(&f.run(&["list", "teamspaces"]));
            assert!(listed.contains(&name), "{marker}: not applied: {listed}");
        }
    }

    /// `instructions show` exit codes (spec §3.3): 2 without an instance, 1 with the reason on stderr for a
    /// bad scope, unknown seat or absent file, 0 with the placeholder for an empty scope.
    #[test]
    fn sweep_instructions_show_exit_codes() {
        let f = Fixture::new();
        // No instance configured at all (no env var, no config file): exit 2.
        let o = f
            .cmd(&["instructions", "show", "global"])
            .env_remove("HERDR_GRAPH_INSTANCE")
            .output()
            .unwrap();
        assert_eq!(o.status.code(), Some(2), "{}", text(&o));
        assert!(o.stdout.is_empty(), "{}", text(&o));
        assert!(
            String::from_utf8_lossy(&o.stderr).contains("no instance configured"),
            "{}",
            text(&o)
        );

        // An instance configured but never initialised is a store error, not "no instance": exit 1.
        let o = f.run(&["instructions", "show", "global"]);
        assert_eq!(o.status.code(), Some(1), "{}", text(&o));
        assert!(o.stdout.is_empty(), "{}", text(&o));
        assert!(
            String::from_utf8_lossy(&o.stderr).contains("no graph instance"),
            "{}",
            text(&o)
        );

        let out = f.run(&["init", f.instance.to_str().unwrap()]);
        assert!(out.status.success(), "init: {}", text(&out));

        let o = f.run(&["instructions", "show", "global"]);
        assert_eq!(o.status.code(), Some(0), "{}", text(&o));
        assert!(
            text(&o).contains("(no instruction files in global)"),
            "{}",
            text(&o)
        );

        for (argv, reason) in [
            (vec!["instructions", "show", "bogus"], "bogus"),
            (
                vec!["instructions", "show", "seat", "nobody", "AGENTS.md"],
                "nobody",
            ),
            (
                vec!["instructions", "show", "global", "rules/absent.md"],
                "no such instruction file",
            ),
        ] {
            let o = f.run(&argv);
            assert_eq!(o.status.code(), Some(1), "{argv:?}: {}", text(&o));
            assert!(o.stdout.is_empty(), "{argv:?}: stdout {}", text(&o));
            assert!(
                String::from_utf8_lossy(&o.stderr).contains(reason),
                "{argv:?}: stderr {}",
                text(&o)
            );
        }
    }

    #[test]
    fn sweep_every_cli_command_reaches_a_handler() {
        let f = Fixture::new();
        let out = f.run(&["init", f.instance.to_str().unwrap(), "--with-examples"]);
        assert!(out.status.success(), "init: {}", text(&out));
        let out = f.run(&["daemon", "--ensure"]);
        assert!(out.status.success(), "daemon --ensure: {}", text(&out));

        // Objects for the commands that take ids.
        let relay = |words: &[&str]| {
            let mut args = vec!["plan", "--json"];
            args.extend_from_slice(words);
            let o = f.run(&args);
            assert!(o.status.success(), "plan {words:?}: {}", text(&o));
            let plan: Value = serde_json::from_slice(&o.stdout).expect("plan --json prints JSON");
            let o = f.run(&[
                "apply",
                plan["plan_id"].as_str().unwrap(),
                "--confirm",
                plan["hash"].as_str().unwrap(),
                "--confirmed-by",
                "user-relay",
            ]);
            assert!(o.status.success(), "apply {words:?}: {}", text(&o));
        };
        relay(&["teamspace", "create", "t", "--active"]);
        relay(&[
            "seat",
            "create",
            "foreman",
            "--teamspace",
            "t",
            "--active",
            "--harness",
            "shell",
        ]);
        let first_col = |args: &[&str]| -> String {
            let o = f.run(args);
            text(&o)
                .split_whitespace()
                .next()
                .unwrap_or_default()
                .to_owned()
        };
        let seat = first_col(&["list", "seats"]);
        let clone = first_col(&["list", "clones"]);
        let op = first_col(&["ops"]);
        assert!(
            seat.starts_with("st_") && clone.starts_with("cl_") && op.starts_with("op_"),
            "{seat} {clone} {op}"
        );

        let body = f.root.path().join("body.md");
        std::fs::write(&body, "notes\n").unwrap();
        let body = body.to_str().unwrap().to_owned();
        let payload_free = ["session-report", "--from-hook", "claude"];
        relay(&[
            "instructions",
            "set",
            "seat",
            "foreman",
            "AGENTS.md",
            "--from",
            &body,
        ]);

        // The §10 surface (the same list as `every_spec_command_parses`, with real ids).
        let commands: Vec<Vec<&str>> = vec![
            vec!["status"],
            vec!["doctor"],
            vec!["setup", "claude"],
            vec!["setup", "claude", "--uninstall"],
            vec!["setup", "codex"],
            vec!["setup", "codex", "--uninstall"],
            vec!["seat", "--hook-prompt", "--codex"],
            vec!["seat", "--hook-prompt"],
            vec!["seat"],
            vec!["seat", "--json"],
            vec!["show", &seat],
            vec!["list"],
            vec!["list", "seats"],
            vec!["list", "templates"],
            vec!["path", &seat],
            vec!["plan", "--json", "seat", "rename", "foreman", "boss"],
            vec!["apply", "pl_does_not_exist"],
            vec![
                "content",
                "write",
                "--object",
                &seat,
                "--rel",
                "notes/a.md",
                "--from",
                &body,
            ],
            payload_free.to_vec(),
            vec!["ops"],
            vec!["ops", "--unresolved"],
            vec!["op", &op],
            vec!["cancel", &op],
            vec!["reassign", &op, "--to", &seat],
            vec!["check-instruction", &op, &seat, "1"],
            vec!["undo", "--list"],
            vec!["undo", "--json"],
            vec!["request", "list"],
            vec!["request", "list", "--pending"],
            vec!["request", "list", "--unresolved"],
            vec!["request", "list", "--undispatched"],
            vec!["request", "ack", "rq_does_not_exist"],
            vec![
                "request",
                "complete",
                "rq_does_not_exist",
                "--output",
                "o.md",
                "--covered",
                "0-1",
            ],
            vec!["who", "p-none"],
            vec!["who", &seat],
            vec!["instructions", "show", "global"],
            vec!["instructions", "show", "seat", &seat],
            vec![
                "plan",
                "--json",
                "instructions",
                "set",
                "seat",
                &seat,
                "rules/x.md",
                "--from",
                &body,
            ],
            // A plan error (no such file to clear), but it must reach a handler.
            vec![
                "plan",
                "--json",
                "instructions",
                "clear",
                "global",
                "rules/none.md",
            ],
            vec!["seat", "--instructions"],
            vec![
                "request",
                "complete",
                "rq_does_not_exist",
                "--summary-from",
                &body,
                "--covered",
                "0-1",
            ],
            vec!["undo"],
        ];
        let mut failures = Vec::new();
        for argv in &commands {
            let mut cmd = f.cmd(argv);
            cmd.stdin(std::process::Stdio::null());
            let o = cmd.output().unwrap();
            let t = text(&o);
            if t.contains("not implemented")
                || t.contains("panicked")
                || o.status.code() == Some(101)
            {
                failures.push(format!("{argv:?}: {t}"));
            }
        }
        assert!(
            failures.is_empty(),
            "commands without a handler or that panic:\n{}",
            failures.join("\n")
        );

        // `content write` is a stub: exit 2 with the guidance, nothing written.
        let stub = f.run(&[
            "content",
            "write",
            "--object",
            &seat,
            "--rel",
            "notes/a.md",
            "--from",
            &body,
        ]);
        assert_eq!(stub.status.code(), Some(2), "{}", text(&stub));
        assert!(
            text(&stub).contains("--summary-from") && text(&stub).contains("plan instructions"),
            "guidance text: {}",
            text(&stub)
        );

        // After a relayed `instructions set`, `undo` with no terminal prints the relay hint, not a prompt.
        let hint = f
            .cmd(&["undo"])
            .stdin(std::process::Stdio::null())
            .output()
            .unwrap();
        assert!(hint.status.success(), "{}", text(&hint));
        let hint = text(&hint);
        assert!(
            hint.contains("edited instructions AGENTS.md") && hint.contains("plan undo <act>"),
            "{hint}"
        );

        // The reads that must work on a healthy instance, with their content.
        let status = text(&f.run(&["status"]));
        assert!(status.contains("daemon: running"), "{status}");
        let listed = text(&f.run(&["list", "seats"]));
        assert!(listed.contains("foreman"), "{listed}");
        assert!(f.run(&["ops"]).status.success());
        assert!(f.run(&["undo", "--json"]).status.success());
        assert!(f.run(&["request", "list", "--pending"]).status.success());
    }
}
