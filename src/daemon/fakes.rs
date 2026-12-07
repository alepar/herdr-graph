//! `HG_TEST_FAKE_SERVICES=1` (feature `test-support`): `FakeHerdr` whose state survives a daemon restart,
//! `FakeThreads`, `FakePaneSeatMap` and the system clock.
use super::DaemonCtx;
use super::compose::Services;
use crate::herdr::FakeHerdr;
use crate::model::harness::StartOutcome;
use crate::model::{HerdrPaneId, HerdrTabId, HerdrWorkspaceId};
use crate::ports::clock::SystemClock;
use crate::ports::herdr::*;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

/// One mutating Herdr call that succeeded, in order. The log is `.graph-local/fake-herdr.json`; replaying
/// it against a fresh `FakeHerdr` (ids are counters) rebuilds the state a restarted daemon finds.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Logged {
    CreateWorkspace {
        label: String,
        cwd: PathBuf,
        env: Vec<(String, String)>,
    },
    CreateTab {
        workspace: HerdrWorkspaceId,
        label: String,
        cwd: PathBuf,
        env: Vec<(String, String)>,
    },
    SplitPane {
        target: HerdrPaneId,
        down: bool,
        cwd: PathBuf,
        env: Vec<(String, String)>,
    },
    RenameWorkspace {
        id: HerdrWorkspaceId,
        label: String,
    },
    RenameTab {
        id: HerdrTabId,
        label: String,
    },
    RenamePane {
        id: HerdrPaneId,
        label: String,
    },
    CloseWorkspace {
        id: HerdrWorkspaceId,
    },
    CloseTab {
        id: HerdrTabId,
    },
    ClosePane {
        id: HerdrPaneId,
    },
    PaneMetadata {
        id: HerdrPaneId,
        key: String,
        value: String,
    },
    WorkspaceMetadata {
        id: HerdrWorkspaceId,
        key: String,
        value: String,
    },
    StartAgent {
        pane: HerdrPaneId,
        kind: String,
        args: Vec<String>,
        #[serde(default)]
        env: Vec<(String, String)>,
    },
}

pub struct PersistentFakeHerdr {
    inner: Arc<FakeHerdr>,
    path: PathBuf,
    log: Mutex<Vec<Logged>>,
    replayed: tokio::sync::OnceCell<()>,
}

impl PersistentFakeHerdr {
    pub fn open(path: PathBuf) -> Self {
        let log = std::fs::read(&path)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default();
        Self {
            inner: FakeHerdr::new(),
            path,
            log: Mutex::new(log),
            replayed: tokio::sync::OnceCell::new(),
        }
    }

    async fn replay(&self) {
        self.replayed
            .get_or_init(|| async {
                let entries = self.log.lock().unwrap_or_else(|e| e.into_inner()).clone();
                for e in entries {
                    if let Err(err) = self.apply(&e).await {
                        eprintln!("herdr-graph daemon: fake herdr replay of {e:?} failed: {err}");
                    }
                }
            })
            .await;
    }

    async fn apply(&self, e: &Logged) -> Result<(), HerdrError> {
        let h = &self.inner;
        match e.clone() {
            Logged::CreateWorkspace { label, cwd, env } => h
                .create_workspace(CreateWorkspace { label, cwd, env })
                .await
                .map(drop),
            Logged::CreateTab {
                workspace,
                label,
                cwd,
                env,
            } => h
                .create_tab(CreateTab {
                    workspace,
                    label,
                    cwd,
                    env,
                })
                .await
                .map(drop),
            Logged::SplitPane {
                target,
                down,
                cwd,
                env,
            } => {
                let direction = if down {
                    SplitDirection::Down
                } else {
                    SplitDirection::Right
                };
                h.split_pane(SplitPane {
                    target,
                    direction,
                    cwd,
                    env,
                })
                .await
                .map(drop)
            }
            Logged::RenameWorkspace { id, label } => h.rename_workspace(&id, &label).await,
            Logged::RenameTab { id, label } => h.rename_tab(&id, &label).await,
            Logged::RenamePane { id, label } => h.rename_pane(&id, &label).await,
            Logged::CloseWorkspace { id } => h.close_workspace(&id).await,
            Logged::CloseTab { id } => h.close_tab(&id).await,
            Logged::ClosePane { id } => h.close_pane(&id).await,
            Logged::PaneMetadata { id, key, value } => {
                h.report_pane_metadata(&id, &key, &value).await
            }
            Logged::WorkspaceMetadata { id, key, value } => {
                h.report_workspace_metadata(&id, &key, &value).await
            }
            Logged::StartAgent {
                pane,
                kind,
                args,
                env,
            } => h
                .start_agent(StartAgent {
                    pane,
                    kind,
                    args,
                    env,
                })
                .await
                .map(drop),
        }
    }

    /// Record a call that succeeded; the file is written before the caller sees the result, so a crash
    /// right after the call still leaves it on disk.
    fn record<T>(&self, entry: Logged, result: Result<T, HerdrError>) -> Result<T, HerdrError> {
        if result.is_ok() {
            let mut log = self.log.lock().unwrap_or_else(|e| e.into_inner());
            log.push(entry);
            if let Ok(bytes) = serde_json::to_vec_pretty(&*log) {
                let tmp = self.path.with_extension("json.tmp");
                if std::fs::write(&tmp, bytes).is_ok() {
                    let _ = std::fs::rename(&tmp, &self.path);
                }
            }
        }
        result
    }
}

#[async_trait::async_trait]
impl HerdrApi for PersistentFakeHerdr {
    async fn snapshot(&self) -> Result<HerdrSnapshot, HerdrError> {
        self.replay().await;
        self.inner.snapshot().await
    }
    async fn subscribe(&self) -> Result<HerdrEventStream, HerdrError> {
        self.replay().await;
        self.inner.subscribe().await
    }
    async fn create_workspace(&self, req: CreateWorkspace) -> Result<Created, HerdrError> {
        self.replay().await;
        let e = Logged::CreateWorkspace {
            label: req.label.clone(),
            cwd: req.cwd.clone(),
            env: req.env.clone(),
        };
        self.record(e, self.inner.create_workspace(req).await)
    }
    async fn rename_workspace(&self, id: &HerdrWorkspaceId, label: &str) -> Result<(), HerdrError> {
        self.replay().await;
        self.record(
            Logged::RenameWorkspace {
                id: id.clone(),
                label: label.into(),
            },
            self.inner.rename_workspace(id, label).await,
        )
    }
    async fn close_workspace(&self, id: &HerdrWorkspaceId) -> Result<(), HerdrError> {
        self.replay().await;
        self.record(
            Logged::CloseWorkspace { id: id.clone() },
            self.inner.close_workspace(id).await,
        )
    }
    async fn create_tab(&self, req: CreateTab) -> Result<Created, HerdrError> {
        self.replay().await;
        let e = Logged::CreateTab {
            workspace: req.workspace.clone(),
            label: req.label.clone(),
            cwd: req.cwd.clone(),
            env: req.env.clone(),
        };
        self.record(e, self.inner.create_tab(req).await)
    }
    async fn rename_tab(&self, id: &HerdrTabId, label: &str) -> Result<(), HerdrError> {
        self.replay().await;
        self.record(
            Logged::RenameTab {
                id: id.clone(),
                label: label.into(),
            },
            self.inner.rename_tab(id, label).await,
        )
    }
    async fn close_tab(&self, id: &HerdrTabId) -> Result<(), HerdrError> {
        self.replay().await;
        self.record(
            Logged::CloseTab { id: id.clone() },
            self.inner.close_tab(id).await,
        )
    }
    async fn split_pane(&self, req: SplitPane) -> Result<Created, HerdrError> {
        self.replay().await;
        let e = Logged::SplitPane {
            target: req.target.clone(),
            down: req.direction == SplitDirection::Down,
            cwd: req.cwd.clone(),
            env: req.env.clone(),
        };
        self.record(e, self.inner.split_pane(req).await)
    }
    async fn rename_pane(&self, id: &HerdrPaneId, label: &str) -> Result<(), HerdrError> {
        self.replay().await;
        self.record(
            Logged::RenamePane {
                id: id.clone(),
                label: label.into(),
            },
            self.inner.rename_pane(id, label).await,
        )
    }
    async fn close_pane(&self, id: &HerdrPaneId) -> Result<(), HerdrError> {
        self.replay().await;
        self.record(
            Logged::ClosePane { id: id.clone() },
            self.inner.close_pane(id).await,
        )
    }
    async fn report_pane_metadata(
        &self,
        id: &HerdrPaneId,
        key: &str,
        value: &str,
    ) -> Result<(), HerdrError> {
        self.replay().await;
        let e = Logged::PaneMetadata {
            id: id.clone(),
            key: key.into(),
            value: value.into(),
        };
        self.record(e, self.inner.report_pane_metadata(id, key, value).await)
    }
    async fn report_workspace_metadata(
        &self,
        id: &HerdrWorkspaceId,
        key: &str,
        value: &str,
    ) -> Result<(), HerdrError> {
        self.replay().await;
        let e = Logged::WorkspaceMetadata {
            id: id.clone(),
            key: key.into(),
            value: value.into(),
        };
        self.record(
            e,
            self.inner.report_workspace_metadata(id, key, value).await,
        )
    }
    async fn start_agent(&self, req: StartAgent) -> Result<StartOutcome, HerdrError> {
        self.replay().await;
        let e = Logged::StartAgent {
            pane: req.pane.clone(),
            kind: req.kind.clone(),
            args: req.args.clone(),
            env: req.env.clone(),
        };
        self.record(e, self.inner.start_agent(req).await)
    }
    async fn agent(&self, pane: &HerdrPaneId) -> Result<Option<AgentInfo>, HerdrError> {
        self.replay().await;
        self.inner.agent(pane).await
    }
    async fn process_info(&self, pane: &HerdrPaneId) -> Result<ProcessInfo, HerdrError> {
        self.replay().await;
        self.inner.process_info(pane).await
    }
    async fn send_keys(&self, pane: &HerdrPaneId, keys: &[KeyInput]) -> Result<(), HerdrError> {
        self.replay().await;
        self.inner.send_keys(pane, keys).await
    }
}

pub(crate) fn services(ctx: &DaemonCtx) -> Services {
    Services::new(
        Arc::new(PersistentFakeHerdr::open(
            ctx.paths.local.join("fake-herdr.json"),
        )),
        Arc::new(crate::threads::FakeThreads::new()),
        Arc::new(crate::threads::FakePaneSeatMap::new()),
        Arc::new(SystemClock),
    )
}
