//! In-memory Herdr for unit tests of the other beads: implements [`HerdrApi`], records calls, injects
//! faults, and scripts the "user" side (closing, renaming, moving panes), emitting the matching events.
use super::wire;
use crate::model::harness::StartOutcome;
use crate::model::{HerdrPaneId, HerdrTabId, HerdrTerminalId, HerdrWorkspaceId, Incarnation};
use crate::ports::herdr::*;
use serde_json::json;
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use tokio::sync::mpsc;

#[derive(Debug, Clone, PartialEq)]
pub enum FakeCall {
    CreateWorkspace(CreateWorkspace),
    CreateTab(CreateTab),
    SplitPane(SplitPane),
    RenameWorkspace(HerdrWorkspaceId, String),
    RenameTab(HerdrTabId, String),
    RenamePane(HerdrPaneId, String),
    CloseWorkspace(HerdrWorkspaceId),
    CloseTab(HerdrTabId),
    ClosePane(HerdrPaneId),
    ReportPaneMetadata(HerdrPaneId, String, String),
    ReportWorkspaceMetadata(HerdrWorkspaceId, String, String),
    StartAgent(StartAgent),
    SendKeys(HerdrPaneId, Vec<KeyInput>),
}

#[derive(Debug, Clone)]
pub enum Fault {
    Unavailable,
    Timeout,
    Rejected(String),
    /// Perform the call but report `Timeout` (lost response).
    LostResponse,
    /// Perform the call (state change and events), then never return: the caller's future has to be cancelled,
    /// as the daemon's first-pass timeout does. Honoured by every mutating call and `agent.start`.
    Hang,
    /// `start_agent` only: return this outcome without starting anything. Ignored by other methods.
    StartOutcome(StartOutcome),
    /// Creates only: report `Timeout` without applying; [`FakeHerdr::apply_late`] applies the call later, as
    /// Herdr does with a request still buffered from a client that died. Other methods run normally.
    AppliedLate,
}

type LateCall = Box<dyn FnOnce(&mut FakeState, &mut Events) + Send>;

#[derive(Default)]
struct FakeState {
    next_ws: u64,
    next_tab: u64,
    next_pane: u64,
    next_term: u64,
    /// Bumped by every subscribe and every restart.
    generation: u64,
    restarts: u64,
    workspaces: Vec<WorkspaceInfo>,
    envs: BTreeMap<HerdrPaneId, Vec<(String, String)>>,
    agent_envs: BTreeMap<HerdrPaneId, Vec<(String, String)>>,
    processes: HashMap<HerdrPaneId, ProcessInfo>,
    calls: Vec<FakeCall>,
    faults: HashMap<String, VecDeque<Fault>>,
    last_tab_closes_workspace: bool,
    late: Vec<LateCall>,
    /// Herdr agent name of each agent `start_agent` started; a name is live while its pane has an agent.
    agent_names: HashMap<HerdrPaneId, String>,
}

pub struct FakeHerdr {
    state: Mutex<FakeState>,
    events: Mutex<Vec<mpsc::Sender<HerdrEvent>>>,
    snapshots: std::sync::atomic::AtomicUsize,
}

fn shell() -> ProcessInfo {
    ProcessInfo {
        foreground_pid: None,
        foreground_argv: Vec::new(),
        is_shell: true,
    }
}

fn rejected(method: &str, msg: impl Into<String>) -> HerdrError {
    HerdrError::Rejected {
        method: method.to_owned(),
        message: msg.into(),
    }
}

type Events = Vec<(&'static str, serde_json::Value)>;

impl FakeState {
    fn pane_id(&mut self) -> HerdrPaneId {
        self.next_pane += 1;
        HerdrPaneId(format!("p{}", self.next_pane))
    }
    fn tab_id(&mut self) -> HerdrTabId {
        self.next_tab += 1;
        HerdrTabId(format!("t{}", self.next_tab))
    }
    fn ws_id(&mut self) -> HerdrWorkspaceId {
        self.next_ws += 1;
        HerdrWorkspaceId(format!("w{}", self.next_ws))
    }
    fn term_id(&mut self) -> HerdrTerminalId {
        self.next_term += 1;
        HerdrTerminalId(format!("term{}", self.next_term))
    }
    fn new_pane(
        &mut self,
        label: Option<String>,
        cwd: PathBuf,
        env: Vec<(String, String)>,
    ) -> PaneInfo {
        let id = self.pane_id();
        let terminal_id = Some(self.term_id());
        self.envs.insert(id.clone(), env);
        self.processes.insert(id.clone(), shell());
        PaneInfo {
            id,
            terminal_id,
            label,
            cwd: Some(cwd),
            metadata: BTreeMap::new(),
            agent: None,
        }
    }
    fn incarnation(&self) -> Incarnation {
        Incarnation {
            generation: self.generation,
            server_pid: Some(10_000 + self.restarts as u32),
            server_started: Some(format!("fake-start-{}", self.restarts)),
        }
    }
    fn find_pane(&mut self, id: &HerdrPaneId) -> Option<&mut PaneInfo> {
        self.workspaces
            .iter_mut()
            .flat_map(|w| w.tabs.iter_mut())
            .flat_map(|t| t.panes.iter_mut())
            .find(|p| &p.id == id)
    }
    /// Herdr's rule: an agent name is unique among live agents. `name` is live when another pane that still
    /// has an agent was started under it.
    fn agent_name_live(&self, name: &str, except: &HerdrPaneId) -> bool {
        self.workspaces
            .iter()
            .flat_map(|w| &w.tabs)
            .flat_map(|t| &t.panes)
            .any(|p| {
                &p.id != except
                    && p.agent.is_some()
                    && self.agent_names.get(&p.id).map(String::as_str) == Some(name)
            })
    }
    fn find_ws(&mut self, id: &HerdrWorkspaceId) -> Option<&mut WorkspaceInfo> {
        self.workspaces.iter_mut().find(|w| &w.id == id)
    }
    fn find_tab(&mut self, id: &HerdrTabId) -> Option<&mut TabInfo> {
        self.workspaces
            .iter_mut()
            .flat_map(|w| w.tabs.iter_mut())
            .find(|t| &t.id == id)
    }
    fn ws_of_tab(&self, id: &HerdrTabId) -> Option<HerdrWorkspaceId> {
        self.workspaces
            .iter()
            .find(|w| w.tabs.iter().any(|t| &t.id == id))
            .map(|w| w.id.clone())
    }
    fn tab_of_pane(&self, id: &HerdrPaneId) -> Option<HerdrTabId> {
        self.workspaces
            .iter()
            .flat_map(|w| &w.tabs)
            .find(|t| t.panes.iter().any(|p| &p.id == id))
            .map(|t| t.id.clone())
    }

    fn drop_pane_state(&mut self, id: &HerdrPaneId) {
        self.envs.remove(id);
        self.agent_envs.remove(id);
        self.processes.remove(id);
        self.agent_names.remove(id);
    }

    fn remove_pane_from_tab(&mut self, tab_id: &HerdrTabId, p: &HerdrPaneId) -> (PaneInfo, bool) {
        let tab = self.find_tab(tab_id).expect("source tab");
        let i = tab
            .panes
            .iter()
            .position(|q| &q.id == p)
            .expect("pane in source tab");
        let pane = tab.panes.remove(i);
        let emptied = tab.panes.is_empty();
        (pane, emptied)
    }

    /// Remove a workspace and everything in it; events: pane_closed per pane, tab_closed per tab, workspace_closed.
    fn remove_ws(&mut self, id: &HerdrWorkspaceId, ev: &mut Events) {
        let Some(i) = self.workspaces.iter().position(|w| &w.id == id) else {
            return;
        };
        let ws = self.workspaces.remove(i);
        for t in &ws.tabs {
            for p in &t.panes {
                self.drop_pane_state(&p.id);
                ev.push((
                    "pane_closed",
                    json!({ "pane_id": p.id, "tab_id": t.id, "workspace_id": ws.id }),
                ));
            }
            ev.push((
                "tab_closed",
                json!({ "tab_id": t.id, "workspace_id": ws.id }),
            ));
        }
        ev.push(("workspace_closed", json!({ "workspace_id": ws.id })));
    }

    /// Remove a tab; closes the workspace too when it was the last tab and that policy is on.
    fn remove_tab(&mut self, id: &HerdrTabId, ev: &mut Events) {
        let Some(ws_id) = self.ws_of_tab(id) else {
            return;
        };
        let policy = self.last_tab_closes_workspace;
        let ws = self.find_ws(&ws_id).expect("workspace of tab");
        let i = ws
            .tabs
            .iter()
            .position(|t| &t.id == id)
            .expect("tab in workspace");
        let tab = ws.tabs.remove(i);
        let now_empty = ws.tabs.is_empty();
        for p in &tab.panes {
            self.drop_pane_state(&p.id);
            ev.push((
                "pane_closed",
                json!({ "pane_id": p.id, "tab_id": tab.id, "workspace_id": ws_id }),
            ));
        }
        ev.push((
            "tab_closed",
            json!({ "tab_id": tab.id, "workspace_id": ws_id }),
        ));
        if now_empty && policy {
            self.remove_ws(&ws_id, ev);
        }
    }

    /// Remove a pane; the tab goes with its last pane (and the workspace with its last tab by policy).
    fn remove_pane(&mut self, id: &HerdrPaneId, ev: &mut Events) {
        let Some(tab_id) = self.tab_of_pane(id) else {
            return;
        };
        let ws_id = self.ws_of_tab(&tab_id).expect("workspace of tab");
        let tab = self.find_tab(&tab_id).expect("tab of pane");
        tab.panes.retain(|p| &p.id != id);
        let empty = tab.panes.is_empty();
        self.drop_pane_state(id);
        ev.push((
            "pane_closed",
            json!({ "pane_id": id, "tab_id": tab_id, "workspace_id": ws_id }),
        ));
        if empty {
            self.remove_tab(&tab_id, ev);
        }
    }
}

impl FakeHerdr {
    pub fn new() -> Arc<Self> {
        let state = FakeState {
            last_tab_closes_workspace: true,
            ..FakeState::default()
        };
        Arc::new(Self {
            state: Mutex::new(state),
            events: Mutex::new(Vec::new()),
            snapshots: Default::default(),
        })
    }

    /// How many `snapshot()` calls were attempted (faulted ones included).
    pub fn snapshot_calls(&self) -> usize {
        self.snapshots.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Every call attempted so far, in order (faulted ones included).
    pub fn calls(&self) -> Vec<FakeCall> {
        self.state.lock().unwrap().calls.clone()
    }

    pub fn clear_calls(&self) {
        self.state.lock().unwrap().calls.clear();
    }

    /// Queue a fault for the next call of `method` (wire method name, e.g. "tab.create").
    pub fn fail_next(&self, method: &str, fault: Fault) {
        self.state
            .lock()
            .unwrap()
            .faults
            .entry(method.to_owned())
            .or_default()
            .push_back(fault);
    }

    /// Herdr agent name of every pane whose agent `start_agent` started and that still has an agent.
    pub fn agent_names(&self) -> HashMap<HerdrPaneId, String> {
        let mut st = self.state.lock().unwrap();
        let names = st.agent_names.clone();
        names
            .into_iter()
            .filter(|(p, _)| st.find_pane(p).is_some_and(|p| p.agent.is_some()))
            .collect()
    }

    /// Env a pane was created with (not part of the snapshot).
    pub fn pane_env(&self, pane: &HerdrPaneId) -> Option<Vec<(String, String)>> {
        self.state.lock().unwrap().envs.get(pane).cloned()
    }

    /// Env passed to `start_agent` for `pane`, if any.
    pub fn agent_env(&self, pane: &HerdrPaneId) -> Option<Vec<(String, String)>> {
        self.state.lock().unwrap().agent_envs.get(pane).cloned()
    }

    fn emit(&self, events: Events) {
        let mut subs = self.events.lock().unwrap();
        for (name, payload) in events {
            let ev = HerdrEvent {
                name: name.to_owned(),
                payload,
            };
            subs.retain(|tx| match tx.try_send(ev.clone()) {
                Ok(()) => true,
                Err(mpsc::error::TrySendError::Full(_)) => true,
                Err(mpsc::error::TrySendError::Closed(_)) => false,
            });
        }
    }

    /// Record the call, then apply a queued fault. `Ok(None)` = run normally; `Ok(Some(f))` = run, then
    /// fail with `f` afterwards (lost response) or short-circuit with a start outcome; `Err` = fail now.
    fn enter(&self, method: &str, call: FakeCall) -> Result<Option<Fault>, HerdrError> {
        let mut st = self.state.lock().unwrap();
        st.calls.push(call);
        let fault = st.faults.get_mut(method).and_then(VecDeque::pop_front);
        match fault {
            None => Ok(None),
            Some(Fault::Unavailable) => Err(HerdrError::Unavailable("fake: unavailable".into())),
            Some(Fault::Timeout) => Err(HerdrError::Timeout),
            Some(Fault::Rejected(m)) => Err(rejected(method, m)),
            Some(
                f @ (Fault::LostResponse
                | Fault::Hang
                | Fault::StartOutcome(_)
                | Fault::AppliedLate),
            ) => Ok(Some(f)),
        }
    }

    /// Shared tail of every mutating call: run `f` on the state, emit its events, honour a lost response.
    async fn mutate<T>(
        &self,
        method: &str,
        call: FakeCall,
        f: impl FnOnce(&mut FakeState, &mut Events) -> Result<T, HerdrError>,
    ) -> Result<T, HerdrError> {
        let fault = self.enter(method, call)?;
        self.run(fault, f).await
    }

    /// A mutating call that may also be applied late ([`Fault::AppliedLate`]).
    async fn create<T>(
        &self,
        method: &str,
        call: FakeCall,
        f: impl FnOnce(&mut FakeState, &mut Events) -> Result<T, HerdrError> + Send + 'static,
    ) -> Result<T, HerdrError> {
        let fault = self.enter(method, call)?;
        if matches!(fault, Some(Fault::AppliedLate)) {
            self.state
                .lock()
                .unwrap()
                .late
                .push(Box::new(move |st, ev| {
                    let _ = f(st, ev);
                }));
            return Err(HerdrError::Timeout);
        }
        self.run(fault, f).await
    }

    async fn run<T>(
        &self,
        fault: Option<Fault>,
        f: impl FnOnce(&mut FakeState, &mut Events) -> Result<T, HerdrError>,
    ) -> Result<T, HerdrError> {
        let mut ev = Vec::new();
        let out = f(&mut self.state.lock().unwrap(), &mut ev)?;
        self.emit(ev);
        if matches!(fault, Some(Fault::Hang)) {
            std::future::pending::<()>().await;
        }
        if matches!(fault, Some(Fault::LostResponse)) {
            return Err(HerdrError::Timeout);
        }
        Ok(out)
    }

    fn scripted<R>(&self, f: impl FnOnce(&mut FakeState, &mut Events) -> R) -> R {
        let mut ev = Vec::new();
        let out = f(&mut self.state.lock().unwrap(), &mut ev);
        self.emit(ev);
        out
    }

    /// Apply every call parked by [`Fault::AppliedLate`], in order, emitting their events.
    pub fn apply_late(&self) {
        let late = std::mem::take(&mut self.state.lock().unwrap().late);
        for f in late {
            self.scripted(f);
        }
    }

    pub fn user_close_pane(&self, p: &HerdrPaneId) {
        self.scripted(|st, ev| st.remove_pane(p, ev));
    }

    pub fn user_close_tab(&self, t: &HerdrTabId) {
        self.scripted(|st, ev| st.remove_tab(t, ev));
    }

    pub fn user_close_workspace(&self, w: &HerdrWorkspaceId) {
        self.scripted(|st, ev| st.remove_ws(w, ev));
    }

    pub fn user_rename_tab(&self, t: &HerdrTabId, label: &str) {
        self.scripted(|st, ev| {
            let ws = st.ws_of_tab(t);
            if let (Some(tab), Some(ws)) = (st.find_tab(t), ws) {
                tab.label = label.to_owned();
                ev.push((
                    "tab_renamed",
                    json!({ "tab_id": t, "workspace_id": ws, "label": label }),
                ));
            }
        });
    }

    pub fn user_rename_workspace(&self, w: &HerdrWorkspaceId, label: &str) {
        self.scripted(|st, ev| {
            if let Some(ws) = st.find_ws(w) {
                ws.label = label.to_owned();
                ev.push((
                    "workspace_renamed",
                    json!({ "workspace_id": w, "label": label }),
                ));
            }
        });
    }

    /// Move a pane to another tab; its old tab closes (and the workspace by policy) when left empty.
    pub fn user_move_pane(&self, p: &HerdrPaneId, to_tab: &HerdrTabId) {
        self.scripted(|st, ev| {
            let (Some(from), Some(_)) = (st.tab_of_pane(p), st.ws_of_tab(to_tab)) else {
                return;
            };
            if &from == to_tab {
                return;
            }
            let (pane, emptied) = st.remove_pane_from_tab(&from, p);
            st.find_tab(to_tab).expect("target tab").panes.push(pane);
            ev.push((
                "pane_moved",
                json!({ "pane_id": p, "from_tab_id": from, "tab_id": to_tab }),
            ));
            if emptied {
                st.remove_tab(&from, ev);
            }
        });
    }

    /// `herdr pane move <p> --new-tab [--workspace <ws>]` (or `--new-workspace` when `ws` is None): the pane
    /// lands alone in a fresh tab labelled `label`; its old tab closes (and the workspace by policy) when left
    /// empty. Returns the new tab.
    pub fn user_move_pane_new_tab(
        &self,
        p: &HerdrPaneId,
        ws: Option<&HerdrWorkspaceId>,
        label: &str,
    ) -> HerdrTabId {
        self.scripted(|st, ev| {
            let from = st.tab_of_pane(p).expect("pane moved");
            let (pane, emptied) = st.remove_pane_from_tab(&from, p);
            let tab_id = st.tab_id();
            let tab = TabInfo {
                id: tab_id.clone(),
                label: label.to_owned(),
                panes: vec![pane],
            };
            let ws_id = match ws {
                Some(w) => {
                    st.find_ws(w).expect("target workspace").tabs.push(tab);
                    w.clone()
                }
                None => {
                    let w = st.ws_id();
                    st.workspaces.push(WorkspaceInfo {
                        id: w.clone(),
                        label: label.to_owned(),
                        metadata: BTreeMap::new(),
                        tabs: vec![tab],
                    });
                    ev.push((
                        "workspace_created",
                        json!({ "workspace_id": w, "label": label }),
                    ));
                    w
                }
            };
            ev.push((
                "tab_created",
                json!({ "tab_id": tab_id, "workspace_id": ws_id, "label": label }),
            ));
            ev.push((
                "pane_moved",
                json!({ "pane_id": p, "from_tab_id": from, "tab_id": tab_id }),
            ));
            if emptied {
                st.remove_tab(&from, ev);
            }
            tab_id
        })
    }

    /// An agent appears in (`Some`) or leaves (`None`) a pane.
    pub fn set_agent(&self, p: &HerdrPaneId, agent: Option<AgentInfo>) {
        self.scripted(|st, ev| {
            let appeared = agent.is_some();
            if let Some(pane) = st.find_pane(p) {
                pane.agent = agent;
                ev.push((
                    if appeared {
                        "pane_agent_detected"
                    } else {
                        "pane_updated"
                    },
                    json!({ "pane_id": p }),
                ));
            }
        });
    }

    pub fn set_process(&self, p: &HerdrPaneId, info: ProcessInfo) {
        self.state.lock().unwrap().processes.insert(p.clone(), info);
    }

    pub fn add_user_pane(&self, tab: &HerdrTabId, label: &str) -> HerdrPaneId {
        self.scripted(|st, ev| {
            let ws = st.ws_of_tab(tab).expect("add_user_pane: unknown tab");
            let cwd = PathBuf::from("/");
            let pane = st.new_pane(Some(label.to_owned()), cwd, Vec::new());
            let id = pane.id.clone();
            ev.push((
                "pane_created",
                json!({ "pane_id": pane.id, "tab_id": tab, "workspace_id": ws }),
            ));
            st.find_tab(tab).expect("tab").panes.push(pane);
            id
        })
    }

    fn do_restart(&self, new_pane_ids: bool, keep_metadata: bool, keep_terminal_ids: bool) {
        {
            let mut st = self.state.lock().unwrap();
            st.generation += 1;
            st.restarts += 1;
            let mut workspaces = std::mem::take(&mut st.workspaces);
            let mut envs = if new_pane_ids {
                std::mem::take(&mut st.envs)
            } else {
                BTreeMap::new()
            };
            let mut agent_envs = if new_pane_ids {
                std::mem::take(&mut st.agent_envs)
            } else {
                BTreeMap::new()
            };
            let mut processes = if new_pane_ids {
                std::mem::take(&mut st.processes)
            } else {
                HashMap::new()
            };
            let mut agent_names = if new_pane_ids {
                std::mem::take(&mut st.agent_names)
            } else {
                HashMap::new()
            };
            for ws in &mut workspaces {
                if !keep_metadata {
                    ws.metadata.clear();
                }
                for pane in ws.tabs.iter_mut().flat_map(|t| t.panes.iter_mut()) {
                    if !keep_metadata {
                        pane.metadata.clear();
                    }
                    if !keep_terminal_ids {
                        pane.terminal_id = Some(st.term_id());
                    }
                    if new_pane_ids {
                        let old = pane.id.clone();
                        pane.id = st.pane_id();
                        if let Some(e) = envs.remove(&old) {
                            st.envs.insert(pane.id.clone(), e);
                        }
                        if let Some(ae) = agent_envs.remove(&old) {
                            st.agent_envs.insert(pane.id.clone(), ae);
                        }
                        if let Some(pr) = processes.remove(&old) {
                            st.processes.insert(pane.id.clone(), pr);
                        }
                        if let Some(n) = agent_names.remove(&old) {
                            st.agent_names.insert(pane.id.clone(), n);
                        }
                    }
                }
            }
            st.workspaces = workspaces;
        }
        self.disconnect_subscribers();
    }

    /// Simulate a Herdr restart: new generation and server pid, every pane gets a fresh pane id, terminal
    /// ids are kept or regenerated, pane/workspace metadata is kept or dropped, and subscribers disconnect.
    pub fn restart(&self, keep_metadata: bool, keep_terminal_ids: bool) {
        self.do_restart(true, keep_metadata, keep_terminal_ids);
    }

    /// Simulate a Herdr cold restart that restores its session with the pane ids preserved (as it preserves
    /// tab and workspace ids): new generation and server pid, terminal ids regenerated, pane/workspace metadata
    /// kept or dropped, subscribers disconnected; every pane keeps its id, env and process. `restart` models
    /// the case where pane ids are not preserved.
    pub fn cold_restart_keeping_pane_ids(&self, keep_metadata: bool) {
        self.do_restart(false, keep_metadata, false);
    }

    /// Simulate `herdr update --handoff`: new generation and server pid, but every workspace, tab and pane id,
    /// agent, env and process survives; terminal ids are reallocated, pane/workspace metadata tokens are dropped,
    /// and subscribers disconnect. `restart` models a cold restart (new pane ids) and is not this.
    pub fn live_handoff(&self) {
        self.do_restart(false, false, false);
    }

    /// Test-only: every workspace and tab gets a fresh id (panes, labels and metadata kept), modelling ids that
    /// do not survive a restart. `restart` itself keeps tab and workspace ids, as Herdr does.
    pub fn renumber_tabs_and_workspaces(&self) {
        let mut st = self.state.lock().unwrap();
        let mut workspaces = std::mem::take(&mut st.workspaces);
        for ws in &mut workspaces {
            ws.id = st.ws_id();
            for tab in &mut ws.tabs {
                tab.id = st.tab_id();
            }
        }
        st.workspaces = workspaces;
    }

    /// Subscribers' streams end (reconnect test).
    pub fn disconnect_subscribers(&self) {
        self.events.lock().unwrap().clear();
    }

    /// Closing the last tab closes the workspace when true (default true).
    pub fn set_last_tab_closes_workspace(&self, v: bool) {
        self.state.lock().unwrap().last_tab_closes_workspace = v;
    }
}

#[async_trait::async_trait]
impl HerdrApi for FakeHerdr {
    async fn snapshot(&self) -> Result<HerdrSnapshot, HerdrError> {
        self.snapshots
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let mut st = self.state.lock().unwrap();
        if let Some(f) = st
            .faults
            .get_mut(wire::M_SNAPSHOT)
            .and_then(VecDeque::pop_front)
        {
            return match f {
                Fault::Unavailable => Err(HerdrError::Unavailable("fake: unavailable".into())),
                Fault::Timeout | Fault::LostResponse | Fault::Hang => Err(HerdrError::Timeout),
                Fault::Rejected(m) => Err(rejected(wire::M_SNAPSHOT, m)),
                Fault::StartOutcome(_) | Fault::AppliedLate => Ok(HerdrSnapshot {
                    incarnation: st.incarnation(),
                    workspaces: st.workspaces.clone(),
                }),
            };
        }
        Ok(HerdrSnapshot {
            incarnation: st.incarnation(),
            workspaces: st.workspaces.clone(),
        })
    }

    async fn subscribe(&self) -> Result<HerdrEventStream, HerdrError> {
        if let Some(Fault::Unavailable) = self
            .state
            .lock()
            .unwrap()
            .faults
            .get_mut(wire::M_SUBSCRIBE)
            .and_then(VecDeque::pop_front)
        {
            return Err(HerdrError::Unavailable("fake: unavailable".into()));
        }
        self.state.lock().unwrap().generation += 1;
        let (tx, rx) = mpsc::channel(1024);
        self.events.lock().unwrap().push(tx);
        Ok(rx)
    }

    async fn create_workspace(&self, req: CreateWorkspace) -> Result<Created, HerdrError> {
        self.create(
            wire::M_WORKSPACE_CREATE,
            FakeCall::CreateWorkspace(req.clone()),
            move |st, ev| {
                let ws_id = st.ws_id();
                let tab_id = st.tab_id();
                let pane = st.new_pane(None, req.cwd.clone(), req.env.clone());
                let pane_id = pane.id.clone();
                let tab = TabInfo {
                    id: tab_id.clone(),
                    label: "1".to_owned(),
                    panes: vec![pane],
                };
                st.workspaces.push(WorkspaceInfo {
                    id: ws_id.clone(),
                    label: req.label.clone(),
                    metadata: BTreeMap::new(),
                    tabs: vec![tab],
                });
                ev.push((
                    "workspace_created",
                    json!({ "workspace_id": ws_id, "label": req.label }),
                ));
                ev.push((
                    "tab_created",
                    json!({ "tab_id": tab_id, "workspace_id": ws_id }),
                ));
                ev.push((
                    "pane_created",
                    json!({ "pane_id": pane_id, "tab_id": tab_id, "workspace_id": ws_id }),
                ));
                Ok(Created {
                    workspace: Some(ws_id),
                    tab: Some(tab_id),
                    pane: Some(pane_id),
                })
            },
        )
        .await
    }

    async fn rename_workspace(&self, id: &HerdrWorkspaceId, label: &str) -> Result<(), HerdrError> {
        self.mutate(
            wire::M_WORKSPACE_RENAME,
            FakeCall::RenameWorkspace(id.clone(), label.to_owned()),
            |st, ev| {
                let ws = st.find_ws(id).ok_or_else(|| {
                    rejected(
                        wire::M_WORKSPACE_RENAME,
                        format!("workspace {id} not found"),
                    )
                })?;
                ws.label = label.to_owned();
                ev.push((
                    "workspace_renamed",
                    json!({ "workspace_id": id, "label": label }),
                ));
                Ok(())
            },
        )
        .await
    }

    async fn close_workspace(&self, id: &HerdrWorkspaceId) -> Result<(), HerdrError> {
        self.mutate(
            wire::M_WORKSPACE_CLOSE,
            FakeCall::CloseWorkspace(id.clone()),
            |st, ev| {
                st.find_ws(id).ok_or_else(|| {
                    rejected(wire::M_WORKSPACE_CLOSE, format!("workspace {id} not found"))
                })?;
                st.remove_ws(id, ev);
                Ok(())
            },
        )
        .await
    }

    async fn create_tab(&self, req: CreateTab) -> Result<Created, HerdrError> {
        self.create(
            wire::M_TAB_CREATE,
            FakeCall::CreateTab(req.clone()),
            move |st, ev| {
                let ws = req.workspace.clone();
                st.find_ws(&ws).ok_or_else(|| {
                    rejected(wire::M_TAB_CREATE, format!("workspace {ws} not found"))
                })?;
                let tab_id = st.tab_id();
                let pane = st.new_pane(None, req.cwd.clone(), req.env.clone());
                let pane_id = pane.id.clone();
                st.find_ws(&ws).expect("workspace").tabs.push(TabInfo {
                    id: tab_id.clone(),
                    label: req.label.clone(),
                    panes: vec![pane],
                });
                ev.push((
                    "tab_created",
                    json!({ "tab_id": tab_id, "workspace_id": ws, "label": req.label }),
                ));
                ev.push((
                    "pane_created",
                    json!({ "pane_id": pane_id, "tab_id": tab_id, "workspace_id": ws }),
                ));
                Ok(Created {
                    workspace: Some(ws),
                    tab: Some(tab_id),
                    pane: Some(pane_id),
                })
            },
        )
        .await
    }

    async fn rename_tab(&self, id: &HerdrTabId, label: &str) -> Result<(), HerdrError> {
        self.mutate(
            wire::M_TAB_RENAME,
            FakeCall::RenameTab(id.clone(), label.to_owned()),
            |st, ev| {
                let ws = st.ws_of_tab(id);
                let tab = st
                    .find_tab(id)
                    .ok_or_else(|| rejected(wire::M_TAB_RENAME, format!("tab {id} not found")))?;
                tab.label = label.to_owned();
                ev.push((
                    "tab_renamed",
                    json!({ "tab_id": id, "workspace_id": ws, "label": label }),
                ));
                Ok(())
            },
        )
        .await
    }

    async fn close_tab(&self, id: &HerdrTabId) -> Result<(), HerdrError> {
        self.mutate(
            wire::M_TAB_CLOSE,
            FakeCall::CloseTab(id.clone()),
            |st, ev| {
                st.find_tab(id)
                    .ok_or_else(|| rejected(wire::M_TAB_CLOSE, format!("tab {id} not found")))?;
                st.remove_tab(id, ev);
                Ok(())
            },
        )
        .await
    }

    async fn split_pane(&self, req: SplitPane) -> Result<Created, HerdrError> {
        self.create(
            wire::M_PANE_SPLIT,
            FakeCall::SplitPane(req.clone()),
            move |st, ev| {
                let tab_id = st.tab_of_pane(&req.target).ok_or_else(|| {
                    rejected(wire::M_PANE_SPLIT, format!("pane {} not found", req.target))
                })?;
                let ws = st.ws_of_tab(&tab_id).expect("workspace of tab");
                let pane = st.new_pane(None, req.cwd.clone(), req.env.clone());
                let pane_id = pane.id.clone();
                st.find_tab(&tab_id).expect("tab").panes.push(pane);
                ev.push((
                    "pane_created",
                    json!({ "pane_id": pane_id, "tab_id": tab_id, "workspace_id": ws }),
                ));
                Ok(Created {
                    workspace: Some(ws),
                    tab: Some(tab_id),
                    pane: Some(pane_id),
                })
            },
        )
        .await
    }

    async fn rename_pane(&self, id: &HerdrPaneId, label: &str) -> Result<(), HerdrError> {
        self.mutate(
            wire::M_PANE_RENAME,
            FakeCall::RenamePane(id.clone(), label.to_owned()),
            |st, ev| {
                let pane = st
                    .find_pane(id)
                    .ok_or_else(|| rejected(wire::M_PANE_RENAME, format!("pane {id} not found")))?;
                pane.label = Some(label.to_owned());
                ev.push(("pane_updated", json!({ "pane_id": id })));
                Ok(())
            },
        )
        .await
    }

    async fn close_pane(&self, id: &HerdrPaneId) -> Result<(), HerdrError> {
        self.mutate(
            wire::M_PANE_CLOSE,
            FakeCall::ClosePane(id.clone()),
            |st, ev| {
                st.find_pane(id)
                    .ok_or_else(|| rejected(wire::M_PANE_CLOSE, format!("pane {id} not found")))?;
                st.remove_pane(id, ev);
                Ok(())
            },
        )
        .await
    }

    async fn report_pane_metadata(
        &self,
        id: &HerdrPaneId,
        key: &str,
        value: &str,
    ) -> Result<(), HerdrError> {
        let call = FakeCall::ReportPaneMetadata(id.clone(), key.to_owned(), value.to_owned());
        self.mutate(wire::M_PANE_REPORT_METADATA, call, |st, ev| {
            let pane = st.find_pane(id).ok_or_else(|| {
                rejected(wire::M_PANE_REPORT_METADATA, format!("pane {id} not found"))
            })?;
            pane.metadata.insert(key.to_owned(), value.to_owned());
            ev.push(("pane_updated", json!({ "pane_id": id })));
            Ok(())
        })
        .await
    }

    async fn report_workspace_metadata(
        &self,
        id: &HerdrWorkspaceId,
        key: &str,
        value: &str,
    ) -> Result<(), HerdrError> {
        let call = FakeCall::ReportWorkspaceMetadata(id.clone(), key.to_owned(), value.to_owned());
        self.mutate(wire::M_WORKSPACE_REPORT_METADATA, call, |st, ev| {
            let ws = st.find_ws(id).ok_or_else(|| {
                rejected(
                    wire::M_WORKSPACE_REPORT_METADATA,
                    format!("workspace {id} not found"),
                )
            })?;
            ws.metadata.insert(key.to_owned(), value.to_owned());
            ev.push(("workspace_metadata_updated", json!({ "workspace_id": id })));
            Ok(())
        })
        .await
    }

    async fn start_agent(&self, req: StartAgent) -> Result<StartOutcome, HerdrError> {
        let fault = self.enter(wire::M_AGENT_START, FakeCall::StartAgent(req.clone()))?;
        if let Some(Fault::StartOutcome(o)) = fault {
            return Ok(o);
        }
        let mut ev = Vec::new();
        {
            let mut st = self.state.lock().unwrap();
            let label = st
                .find_pane(&req.pane)
                .ok_or_else(|| {
                    rejected(wire::M_AGENT_START, format!("pane {} not found", req.pane))
                })?
                .label
                .clone();
            if !req.env.is_empty() {
                if let Err(reason) = super::client::export_line(&req.env) {
                    return Ok(StartOutcome::NeedsRevision { reason });
                }
                st.agent_envs.insert(req.pane.clone(), req.env.clone());
            }
            // The client's naming and its one retry on `agent_name_taken`, against Herdr's uniqueness rule.
            let names = super::client::agent_names(label.as_deref(), &req.kind, &req.pane);
            let Some(name) = names
                .iter()
                .find(|n| !st.agent_name_live(n, &req.pane))
                .cloned()
            else {
                return Ok(StartOutcome::NeedsRevision {
                    reason: format!(
                        "agent_name_taken: agent name {} is already in use",
                        names[1]
                    ),
                });
            };
            st.agent_names.insert(req.pane.clone(), name);
            let pane = st.find_pane(&req.pane).expect("pane checked above");
            pane.agent = Some(AgentInfo {
                kind: req.kind.clone(),
                status: AgentStatus::Idle,
                session: None,
            });
            ev.push((
                "pane_agent_detected",
                json!({ "pane_id": req.pane, "agent": req.kind }),
            ));
        }
        self.emit(ev);
        if matches!(fault, Some(Fault::Hang)) {
            std::future::pending::<()>().await;
        }
        if matches!(fault, Some(Fault::LostResponse)) {
            return Err(HerdrError::Timeout);
        }
        Ok(StartOutcome::Started)
    }

    async fn agent(&self, pane: &HerdrPaneId) -> Result<Option<AgentInfo>, HerdrError> {
        Ok(self
            .state
            .lock()
            .unwrap()
            .find_pane(pane)
            .and_then(|p| p.agent.clone()))
    }

    async fn process_info(&self, pane: &HerdrPaneId) -> Result<ProcessInfo, HerdrError> {
        let st = self.state.lock().unwrap();
        st.processes
            .get(pane)
            .cloned()
            .ok_or_else(|| rejected(wire::M_PANE_PROCESS_INFO, format!("pane {pane} not found")))
    }

    async fn send_keys(&self, pane: &HerdrPaneId, keys: &[KeyInput]) -> Result<(), HerdrError> {
        self.mutate(
            wire::M_PANE_SEND_KEYS,
            FakeCall::SendKeys(pane.clone(), keys.to_vec()),
            |_, _| Ok(()),
        )
        .await
    }
}
