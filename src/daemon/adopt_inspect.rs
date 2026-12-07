//! `adopt.inspect` (onboarding design, phase 2): read-only facts about one unmanaged Herdr tab or pane, for the
//! adopt skill. One Herdr snapshot, `process_info` per pane, the pane-seat map and the seat view; nothing is
//! committed and no plan is created, so the deps hold no writer. Threads memberships are not read here: the
//! graph has no service operation for them, so the CLI adds them from the user's threads CLI.
use crate::daemon::registry::{CommandCtx, CommandError, Registry};
use crate::model::IdKind;
use crate::model::common::CloneLifecycle;
use crate::model::harness::for_agent_kind;
use crate::observe::sessions::capture_session;
use crate::ports::herdr::{HerdrApi, HerdrSnapshot, PaneInfo, TabInfo, WorkspaceInfo};
use crate::ports::store::Store;
use crate::ports::threads::{ThreadsSeatRef, ThreadsSeatView};
use crate::reconcile::planner::token_of;
use crate::store::layout;
use crate::store::tree::CommitView;
use crate::threads::mapping::PaneSeatMap;
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub struct AdoptInspectDeps {
    pub herdr: Option<Arc<dyn HerdrApi>>,
    pub seats: Arc<dyn PaneSeatMap>,
    pub seat_view: Arc<dyn ThreadsSeatView>,
    pub claude_root: PathBuf,
    /// The committed graph, to tell a live clone's token from a released or unknown one. None: every clone
    /// token counts as managed.
    pub store: Option<Arc<dyn Store>>,
}

/// Registers `adopt.inspect`. Request `{target}`; reply is the schema-1 document of the design.
pub fn register(reg: &mut Registry, deps: AdoptInspectDeps) {
    let deps = Arc::new(deps);
    reg.command("adopt.inspect", move |_cx: CommandCtx, args: Value| {
        let d = deps.clone();
        async move { handle(&d, &args).await }
    });
}

type Found<'a> = (&'a WorkspaceInfo, &'a TabInfo, Vec<&'a PaneInfo>);

/// An exact pane id, else an exact tab id, else a unique tab label across the snapshot.
fn resolve<'a>(snap: &'a HerdrSnapshot, target: &str) -> Result<Found<'a>, CommandError> {
    let tabs = || {
        snap.workspaces
            .iter()
            .flat_map(|w| w.tabs.iter().map(move |t| (w, t)))
    };
    if let Some((w, t)) = tabs().find(|(_, t)| t.panes.iter().any(|p| p.id.0 == target)) {
        let pane = t.panes.iter().find(|p| p.id.0 == target).expect("found");
        return Ok((w, t, vec![pane]));
    }
    if let Some((w, t)) = tabs().find(|(_, t)| t.id.0 == target) {
        return Ok((w, t, t.panes.iter().collect()));
    }
    let by_label: Vec<_> = tabs().filter(|(_, t)| t.label == target).collect();
    match by_label.as_slice() {
        [(w, t)] => Ok((w, t, t.panes.iter().collect())),
        [] => Err(CommandError::bad_request(format!(
            "no pane, tab id or tab label matches {target:?}"
        ))),
        many => Err(CommandError::bad_request(format!(
            "tab label {target:?} is ambiguous: {}",
            many.iter()
                .map(|(w, t)| format!("{} ({})", t.id, w.label))
                .collect::<Vec<_>>()
                .join(", ")
        ))),
    }
}

/// The clone a pane's graph token names, if any (a workspace token does not make a tab managed).
fn managed_clone(md: &std::collections::BTreeMap<String, String>) -> Option<String> {
    token_of(md)
        .filter(|id| id.kind() == IdKind::Clone)
        .map(|id| id.as_str().to_owned())
}

fn git_toplevel(cwd: &Path) -> Option<String> {
    let out = std::process::Command::new("git")
        .arg("-C")
        .arg(cwd)
        .args(["rev-parse", "--show-toplevel"])
        .stdin(std::process::Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let s = String::from_utf8(out.stdout).ok()?;
    let s = s.trim();
    (!s.is_empty()).then(|| s.to_owned())
}

enum SeatLookup {
    NoAgent,
    Found(ThreadsSeatRef),
    NoneMapped,
    Error(String),
}

struct PanePartial {
    idx: usize,
    out: Value,
    seat: Option<ThreadsSeatRef>,
}

async fn lookup_seat(d: &AdoptInspectDeps, pane: &PaneInfo) -> SeatLookup {
    if pane.agent.is_none() {
        return SeatLookup::NoAgent;
    }
    match d.seats.seat_for(&pane.id).await {
        Ok(Some(s)) => SeatLookup::Found(s),
        Ok(None) => SeatLookup::NoneMapped,
        Err(e) => SeatLookup::Error(e.to_string()),
    }
}

async fn pane_facts(d: &AdoptInspectDeps, idx: usize, pane: &PaneInfo) -> PanePartial {
    let cwd = pane.cwd.clone();
    let git_fut = async {
        match cwd.clone() {
            Some(c) => tokio::task::spawn_blocking(move || git_toplevel(&c))
                .await
                .ok()
                .flatten(),
            None => None,
        }
    };
    let proc_fut = async {
        match &d.herdr {
            Some(h) => match h.process_info(&pane.id).await {
                Ok(p) => (Some(p), None),
                Err(e) => (None, Some(e.to_string())),
            },
            None => (None, Some("no herdr client".into())),
        }
    };
    let seat_fut = lookup_seat(d, pane);
    let (git, (process, process_error), seat_lookup) = tokio::join!(git_fut, proc_fut, seat_fut);

    let harness = pane.agent.as_ref().and_then(|a| for_agent_kind(&a.kind));
    let session = match (harness, pane.agent.is_some()) {
        (Some(h), true) => {
            let pane_c = pane.clone();
            let proc_c = process.clone();
            let claude_root = d.claude_root.clone();
            let recorded = cwd.clone().unwrap_or_default();
            tokio::task::spawn_blocking(move || {
                capture_session(h, &pane_c, proc_c.as_ref(), &claude_root, &recorded)
            })
            .await
            .ok()
            .flatten()
            .map(|c| {
                json!({ "native_session_id": c.native_session_id, "transcript_path": c.transcript_path })
            })
        }
        _ => None,
    };
    let (seat_ref, threads) = match seat_lookup {
        SeatLookup::NoAgent => (
            None,
            json!({ "seat": null, "seat_note": "no agent in pane; not resolved" }),
        ),
        SeatLookup::NoneMapped => (
            None,
            json!({ "seat": null, "seat_note": "threads maps no seat to this pane" }),
        ),
        SeatLookup::Error(e) => (None, json!({ "seat": null, "seat_error": e })),
        SeatLookup::Found(s) => {
            let v = json!({ "seat": s.0 });
            (Some(s), v)
        }
    };
    let mut out = json!({
        "id": pane.id,
        "terminal_id": pane.terminal_id,
        "label": pane.label,
        "cwd": cwd,
        "git_toplevel": git,
        "agent": pane.agent.as_ref().map(|a| json!({ "kind": a.kind, "status": a.status, "harness": harness })),
        "process": process.as_ref().map(|p| json!({
            "foreground_pid": p.foreground_pid,
            "argv": p.foreground_argv,
            "is_shell": p.is_shell,
        })),
        "session": session,
        "threads": threads,
    });
    if let Some(e) = process_error {
        out["process_error"] = json!(e);
    }
    PanePartial {
        idx,
        out,
        seat: seat_ref,
    }
}

async fn handle(d: &Arc<AdoptInspectDeps>, args: &Value) -> Result<Value, CommandError> {
    let target = args
        .get("target")
        .and_then(Value::as_str)
        .filter(|t| !t.is_empty())
        .ok_or_else(|| CommandError::bad_request("adopt.inspect needs a non-empty `target`"))?;
    let herdr = d
        .herdr
        .as_ref()
        .ok_or_else(|| CommandError::unavailable("no herdr client"))?;
    let snap = herdr
        .snapshot()
        .await
        .map_err(|e| CommandError::unavailable(e.to_string()))?;
    let (ws, tab, panes) = resolve(&snap, target)?;
    // A token naming a clone that is retired in the committed head (a released adoption) or unknown to it
    // leaves the pane unmanaged, so a released tab can be inspected and adopted again.
    let candidate_managed: Vec<(&PaneInfo, String)> = panes
        .iter()
        .filter_map(|p| managed_clone(&p.metadata).map(|c| (*p, c)))
        .collect();
    if !candidate_managed.is_empty() {
        let live = match &d.store {
            Some(store) => {
                let store = store.clone();
                let set = tokio::task::spawn_blocking(move || {
                    let at = store
                        .head()
                        .map_err(|e| CommandError::unavailable(e.to_string()))?;
                    let view = CommitView {
                        store: store.as_ref(),
                        at,
                    };
                    let clones = layout::all_clones(&view)
                        .map_err(|e| CommandError::unavailable(e.to_string()))?;
                    Ok::<_, CommandError>(
                        clones
                            .into_iter()
                            .filter(|(_, c)| c.lifecycle != CloneLifecycle::Retired)
                            .map(|(_, c)| c.id.as_str().to_owned())
                            .collect::<BTreeSet<String>>(),
                    )
                })
                .await
                .map_err(|e| CommandError::internal(format!("adopt.inspect task failed: {e}")))??;
                Some(set)
            }
            None => None,
        };
        if let Some((p, cl)) = candidate_managed
            .iter()
            .find(|(_, c)| live.as_ref().is_none_or(|l| l.contains(c)))
        {
            return Err(CommandError::bad_request(format!(
                "pane {} is managed by graph (clone {cl})",
                p.id
            )));
        }
    }

    let expected_epoch = crate::threads::namespace::EXPECTED_EPOCH
        .try_with(Clone::clone)
        .ok();
    let mut set = tokio::task::JoinSet::new();
    for (idx, p) in panes.iter().enumerate() {
        let d = d.clone();
        let pane = (*p).clone();
        let epoch = expected_epoch.clone();
        set.spawn(async move {
            match epoch {
                Some(e) => {
                    crate::threads::namespace::EXPECTED_EPOCH
                        .scope(e, pane_facts(&d, idx, &pane))
                        .await
                }
                None => pane_facts(&d, idx, &pane).await,
            }
        });
    }
    let mut partials = Vec::with_capacity(panes.len());
    while let Some(res) = set.join_next().await {
        partials.push(
            res.map_err(|e| CommandError::internal(format!("adopt.inspect task failed: {e}")))?,
        );
    }
    partials.sort_by_key(|p| p.idx);

    let seats: Vec<ThreadsSeatRef> = partials
        .iter()
        .filter_map(|p| p.seat.as_ref())
        .cloned()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    if !seats.is_empty() {
        match d.seat_view.inspect(&seats).await {
            Ok(inspect) => {
                for p in &mut partials {
                    if let Some(seat) = &p.seat {
                        match inspect.statuses.get(seat) {
                            Some(st) => p.out["threads"]["status"] = json!(st),
                            None => {
                                p.out["threads"]["status_error"] =
                                    json!("seat view refused this seat")
                            }
                        }
                    }
                }
            }
            Err(e) => {
                let msg = e.to_string();
                for p in &mut partials {
                    if p.seat.is_some() {
                        p.out["threads"]["status_error"] = json!(msg);
                    }
                }
            }
        }
    }

    let out: Vec<Value> = partials.into_iter().map(|p| p.out).collect();
    Ok(json!({
        "schema": 1,
        "target": target,
        "workspace": { "id": ws.id, "label": ws.label },
        "tab": { "id": tab.id, "label": tab.label },
        "panes": out,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::registry::CallerInfo;
    use crate::herdr::fake::FakeHerdr;
    use crate::model::{HerdrPaneId, HerdrTabId};
    use crate::ports::herdr::{
        AgentInfo, AgentSession, AgentStatus, CreateTab, CreateWorkspace, ProcessInfo,
    };
    use crate::ports::threads::{SeatStatus, ThreadsError};
    use crate::threads::mapping::SeatResolution;
    use crate::threads::{FakePaneSeatMap, FakeThreadsSeatView};
    use std::sync::Mutex;

    /// Counts `seat_for` calls per pane over a fake map.
    struct CountingMap {
        inner: Arc<FakePaneSeatMap>,
        calls: Mutex<Vec<String>>,
    }

    #[async_trait::async_trait]
    impl PaneSeatMap for CountingMap {
        async fn seat_for(
            &self,
            pane: &HerdrPaneId,
        ) -> Result<Option<ThreadsSeatRef>, ThreadsError> {
            self.calls.lock().unwrap().push(pane.0.clone());
            self.inner.seat_for(pane).await
        }
        async fn resolve_seat(
            &self,
            pane: &HerdrPaneId,
            op: &crate::ports::threads::OpKey,
        ) -> Result<SeatResolution, ThreadsError> {
            self.inner.resolve_seat(pane, op).await
        }
    }

    struct Rig {
        reg: Registry,
        fake: Arc<FakeHerdr>,
        map: Arc<CountingMap>,
        seats: Arc<FakePaneSeatMap>,
        tab: HerdrTabId,
        claude: HerdrPaneId,
        shell: HerdrPaneId,
        managed: HerdrPaneId,
        managed_tab: HerdrTabId,
        repo: tempfile::TempDir,
    }

    async fn rig() -> Rig {
        let repo = tempfile::tempdir().unwrap();
        let ok = std::process::Command::new("git")
            .arg("init")
            .arg("-q")
            .arg(repo.path())
            .status()
            .unwrap()
            .success();
        assert!(ok, "git init");
        let fake = FakeHerdr::new();
        let ws = fake
            .create_workspace(CreateWorkspace {
                label: "legacy-ws".into(),
                cwd: repo.path().to_owned(),
                env: vec![],
            })
            .await
            .unwrap();
        let ws_id = ws.workspace.clone().unwrap();
        let tab = fake
            .create_tab(CreateTab {
                workspace: ws_id.clone(),
                label: "legacy".into(),
                cwd: repo.path().to_owned(),
                env: vec![],
            })
            .await
            .unwrap();
        let claude = tab.pane.clone().unwrap();
        let tab_id = tab.tab.clone().unwrap();
        let shell = fake.add_user_pane(&tab_id, "sh");
        fake.set_agent(
            &claude,
            Some(AgentInfo {
                kind: "claude".into(),
                status: AgentStatus::Idle,
                session: Some(AgentSession::Id("abc".into())),
            }),
        );
        fake.set_process(
            &claude,
            ProcessInfo {
                foreground_pid: Some(42),
                foreground_argv: vec!["claude".into(), "--model".into(), "x".into()],
                is_shell: false,
            },
        );
        let m = fake
            .create_tab(CreateTab {
                workspace: ws_id,
                label: "mine".into(),
                cwd: "/".into(),
                env: vec![],
            })
            .await
            .unwrap();
        let managed = m.pane.clone().unwrap();
        fake.report_pane_metadata(&managed, "hg", "hg=cl_01HYYYYYYYYYYYYYYYYYYYYYYY")
            .await
            .unwrap();
        let seats = Arc::new(FakePaneSeatMap::new());
        seats.set(&claude, "s1");
        let map = Arc::new(CountingMap {
            inner: seats.clone(),
            calls: Mutex::new(vec![]),
        });
        let view = Arc::new(FakeThreadsSeatView::new());
        view.set(
            &ThreadsSeatRef("s1".into()),
            SeatStatus::Resolved {
                pane: claude.clone(),
            },
        );
        let mut reg = Registry::default();
        register(
            &mut reg,
            AdoptInspectDeps {
                herdr: Some(fake.clone() as Arc<dyn HerdrApi>),
                seats: map.clone(),
                seat_view: view,
                claude_root: repo.path().join("claude-root"),
                store: None,
            },
        );
        Rig {
            reg,
            fake,
            map,
            seats,
            tab: tab_id,
            claude,
            shell,
            managed,
            managed_tab: m.tab.unwrap(),
            repo,
        }
    }

    async fn call(r: &Rig, target: &str) -> Result<Value, CommandError> {
        let cx = CommandCtx {
            request_id: "r".into(),
            caller: CallerInfo::default(),
        };
        r.reg
            .handler("adopt.inspect")
            .unwrap()
            .call(cx, json!({ "target": target }))
            .await
    }

    #[tokio::test]
    async fn inspect_pane_reports_ids_cwd_git_agent_process_session_and_seat() {
        let r = rig().await;
        let v = call(&r, &r.claude.0).await.unwrap();
        assert_eq!(v["schema"], json!(1));
        assert_eq!(v["target"], json!(r.claude.0));
        assert_eq!(v["workspace"]["label"], json!("legacy-ws"));
        assert_eq!(v["tab"]["id"], json!(r.tab.0));
        assert_eq!(v["tab"]["label"], json!("legacy"));
        let panes = v["panes"].as_array().unwrap();
        assert_eq!(panes.len(), 1, "a pane target yields only that pane");
        let p = &panes[0];
        assert_eq!(p["id"], json!(r.claude.0));
        let top = std::fs::canonicalize(r.repo.path()).unwrap();
        assert_eq!(p["cwd"], json!(r.repo.path()));
        assert_eq!(
            std::fs::canonicalize(p["git_toplevel"].as_str().unwrap()).unwrap(),
            top
        );
        assert_eq!(
            p["agent"],
            json!({"kind": "claude", "status": "idle", "harness": "claude"})
        );
        assert_eq!(
            p["process"],
            json!({"foreground_pid": 42, "argv": ["claude", "--model", "x"], "is_shell": false})
        );
        assert_eq!(p["session"]["native_session_id"], json!("abc"));
        assert_eq!(p["session"]["transcript_path"], json!(null));
        assert_eq!(p["threads"]["seat"], json!("s1"));
        assert_eq!(p["threads"]["status"]["state"], json!("resolved"));
        assert_eq!(p["threads"]["status"]["pane"], json!(r.claude.0));
        assert_eq!(r.fake.snapshot_calls(), 1);
    }

    #[tokio::test]
    async fn inspect_tab_reports_every_pane_and_skips_seat_resolution_without_an_agent() {
        let r = rig().await;
        let v = call(&r, &r.tab.0).await.unwrap();
        let panes = v["panes"].as_array().unwrap();
        assert_eq!(panes.len(), 2, "claude pane and shell pane of the tab");
        let sh = panes.iter().find(|p| p["id"] == json!(r.shell.0)).unwrap();
        assert_eq!(sh["threads"]["seat"], json!(null));
        assert!(
            sh["threads"]["seat_note"]
                .as_str()
                .unwrap()
                .contains("no agent")
        );
        assert_eq!(sh["agent"], json!(null));
        assert_eq!(sh["session"], json!(null));
        assert_eq!(sh["process"]["is_shell"], json!(true));
        assert_eq!(*r.map.calls.lock().unwrap(), vec![r.claude.0.clone()]);
    }

    #[tokio::test]
    async fn inspect_resolves_a_unique_tab_label_and_refuses_an_ambiguous_one() {
        let r = rig().await;
        let v = call(&r, "legacy").await.unwrap();
        assert_eq!(v["tab"]["id"], json!(r.tab.0));
        let e = call(&r, "nope").await.unwrap_err();
        assert_eq!(e.code, crate::ipc::IpcErrorCode::BadRequest);
        // a second tab with the same label, in another workspace
        let other = r
            .fake
            .create_workspace(CreateWorkspace {
                label: "second-ws".into(),
                cwd: "/".into(),
                env: vec![],
            })
            .await
            .unwrap();
        let t2 = r
            .fake
            .create_tab(CreateTab {
                workspace: other.workspace.unwrap(),
                label: "legacy".into(),
                cwd: "/".into(),
                env: vec![],
            })
            .await
            .unwrap()
            .tab
            .unwrap();
        let e = call(&r, "legacy").await.unwrap_err();
        assert_eq!(e.code, crate::ipc::IpcErrorCode::BadRequest);
        assert!(e.message.contains(&r.tab.0), "{}", e.message);
        assert!(
            e.message.contains(&format!("{} (second-ws)", t2.0)),
            "{}",
            e.message
        );
    }

    #[tokio::test]
    async fn inspect_treats_a_released_clone_token_as_unmanaged() {
        use crate::model::common::CloneLifecycle;
        use crate::plan::kinds_extra::testkit::{commit, fx_with};
        use crate::store::layout;
        use crate::store::tree::CommitView;
        let fx = fx_with(|_| {});
        commit(&fx, "teamspace create t");
        commit(
            &fx,
            "seat create live --teamspace t --active --harness shell",
        );
        commit(
            &fx,
            "seat create gone --teamspace t --active --harness shell",
        );
        commit(&fx, "seat retire gone");
        let head = crate::ports::store::Store::head(&*fx.store).unwrap();
        let clones = layout::all_clones(&CommitView {
            store: &*fx.store,
            at: head,
        })
        .unwrap();
        let id_of = |lifecycle| {
            clones
                .iter()
                .find(|(_, c)| c.lifecycle == lifecycle)
                .map(|(_, c)| c.id.to_string())
                .unwrap()
        };
        let (live, retired) = (
            id_of(CloneLifecycle::Active),
            id_of(CloneLifecycle::Retired),
        );

        let mut r = rig().await;
        r.reg = Registry::default();
        register(
            &mut r.reg,
            AdoptInspectDeps {
                herdr: Some(r.fake.clone() as Arc<dyn HerdrApi>),
                seats: r.map.clone(),
                seat_view: Arc::new(FakeThreadsSeatView::new()),
                claude_root: r.repo.path().join("claude-root"),
                store: Some(fx.store.clone()),
            },
        );
        // Control: a live clone's token still makes the pane managed.
        r.fake
            .report_pane_metadata(&r.managed, "hg", &format!("hg={live}"))
            .await
            .unwrap();
        let e = call(&r, &r.managed.0).await.unwrap_err();
        assert!(
            e.message.contains(&format!("clone {live}")),
            "{}",
            e.message
        );
        // A retired (released) clone's token, and one the graph does not know, leave the pane unmanaged.
        r.fake
            .report_pane_metadata(&r.managed, "hg", &format!("hg={retired}"))
            .await
            .unwrap();
        let v = call(&r, &r.managed.0).await.unwrap();
        assert_eq!(v["panes"][0]["id"], json!(r.managed.0));
        r.fake
            .report_pane_metadata(&r.managed, "hg", "hg=cl_01HYYYYYYYYYYYYYYYYYYYYYYY")
            .await
            .unwrap();
        call(&r, &r.managed.0).await.unwrap();
    }

    #[tokio::test]
    async fn inspect_refuses_a_managed_pane_and_a_tab_holding_one() {
        let r = rig().await;
        let e = call(&r, &r.managed.0).await.unwrap_err();
        assert_eq!(e.code, crate::ipc::IpcErrorCode::BadRequest);
        assert_eq!(
            e.message,
            format!(
                "pane {} is managed by graph (clone cl_01HYYYYYYYYYYYYYYYYYYYYYYY)",
                r.managed.0
            )
        );
        let e = call(&r, &r.managed_tab.0).await.unwrap_err();
        assert!(e.message.contains("managed by graph"), "{}", e.message);
        // a managed pane added to the unmanaged tab makes that tab refused too
        let extra = r.fake.add_user_pane(&r.tab, "extra");
        r.fake
            .report_pane_metadata(&extra, "hg", "hg=cl_01HYYYYYYYYYYYYYYYYYYYYYYY")
            .await
            .unwrap();
        let e = call(&r, &r.tab.0).await.unwrap_err();
        assert!(e.message.contains(&extra.0), "{}", e.message);
        // the unmanaged pane next to it is still inspectable on its own
        call(&r, &r.claude.0).await.unwrap();
    }

    #[tokio::test]
    async fn inspect_reports_threads_failure_instead_of_no_seat() {
        let r = rig().await;
        r.seats.set_failing(true);
        let v = call(&r, &r.claude.0).await.unwrap();
        let t = &v["panes"][0]["threads"];
        assert_eq!(t["seat"], json!(null));
        assert!(
            t["seat_error"].as_str().unwrap().contains("unavailable"),
            "{t}"
        );
        assert!(t.get("seat_note").is_none(), "an error is not a note: {t}");
    }

    #[tokio::test]
    async fn inspect_commits_nothing() {
        // The deps carry no writer and no store, so the handler cannot commit. What remains observable is that
        // it never calls a mutating Herdr method.
        let r = rig().await;
        r.fake.clear_calls();
        call(&r, &r.tab.0).await.unwrap();
        assert!(r.fake.calls().is_empty(), "{:?}", r.fake.calls());
    }
}
