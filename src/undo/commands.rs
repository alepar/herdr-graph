//! IPC handlers `undo.list` and `undo.apply` (spec §6, §10). Selecting an action and previewing its undo
//! reuse `plan.create` with the words `["undo", <act>]`; applying goes through `undo.apply`, which admits the
//! op and answers at once so the CLI can print the op id before the caller's own pane may close.
use super::candidates::{DEFAULT_LIMIT, list_candidates, render_list};
use crate::daemon::registry::{CommandCtx, CommandError, Registry};
use crate::plan::commands::{PlanDeps, admit_apply};
use crate::ports::store::Store;
use crate::store::tree::CommitView;
use serde_json::{Value, json};
use std::sync::Arc;

/// `undo.list` payload: `{candidates: [...], rendered: "<numbered text>"}`.
pub fn list_json(store: &dyn Store, limit: usize) -> Result<Value, CommandError> {
    let head = store
        .head()
        .map_err(|e| CommandError::internal(e.to_string()))?;
    let view = CommitView { store, at: head };
    let list = list_candidates(&view, limit).map_err(|e| CommandError::internal(e.to_string()))?;
    Ok(json!({ "candidates": list, "rendered": render_list(&list) }))
}

/// Registers `undo.list` and `undo.apply`.
pub fn register_commands(reg: &mut Registry, deps: PlanDeps) {
    let deps = Arc::new(deps);
    let d = deps.clone();
    reg.command("undo.list", move |_cx: CommandCtx, args: Value| {
        let d = d.clone();
        async move {
            let limit = args
                .get("limit")
                .and_then(Value::as_u64)
                .map_or(DEFAULT_LIMIT, |n| n as usize);
            tokio::task::spawn_blocking(move || list_json(&*d.store, limit))
                .await
                .map_err(|e| CommandError::internal(e.to_string()))?
        }
    });
    let d = deps;
    reg.command("undo.apply", move |cx: CommandCtx, args: Value| {
        let d = d.clone();
        async move {
            let plan = args
                .get("plan")
                .and_then(Value::as_str)
                .ok_or_else(|| CommandError::bad_request("undo.apply needs {plan}"))?
                .to_owned();
            let confirm = args
                .get("confirm")
                .and_then(Value::as_str)
                .map(str::to_owned);
            let mode = args
                .get("mode")
                .and_then(Value::as_str)
                .unwrap_or("relay")
                .to_owned();
            let op = {
                let d = d.clone();
                let caller = cx.caller.clone();
                tokio::task::spawn_blocking(move || {
                    admit_apply(&d, &caller, &plan, confirm.as_deref(), &mode)
                })
                .await
                .map_err(|e| CommandError::internal(e.to_string()))??
            };
            Ok(json!({ "op": op, "state": "admitted" }))
        }
    });
}
