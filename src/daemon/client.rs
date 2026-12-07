//! Synchronous daemon client used by the CLI (spec §1): connect, call, locate-and-ensure.
use super::registry::CallerInfo;
use crate::config::{Env, plugin_config_dir_via_herdr, socket_path};
use crate::ipc::{
    FrameError, IPC_VERSION, IpcCommand, IpcErrorCode, IpcRequest, IpcResponse, IpcResult,
    read_frame, write_frame,
};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::Duration;

pub use super::budget::CALL_TIMEOUT;

pub const EXIT_NO_INSTANCE: u8 = 2;
/// The change was admitted and is still running (finishes in the background).
pub const EXIT_STILL_RUNNING: u8 = 3;
/// The graph daemon is unavailable (not running, hung, still starting, wrong Herdr, version mismatch).
pub const EXIT_DAEMON_UNAVAILABLE: u8 = 5;
/// A graph reference does not resolve at the committed revision: not transient.
pub const EXIT_INTEGRITY: u8 = 6;
const ENSURE_TIMEOUT: Duration = super::budget::STARTUP_WAIT;

#[derive(Debug, thiserror::Error)]
pub enum ClientError {
    #[error("no instance configured — run herdr-graph init")]
    NoInstance,
    /// `CallMode::Ensure` without HERDR_SOCKET_PATH: this process is not inside a Herdr pane.
    #[error("not inside Herdr")]
    NotInHerdr,
    #[error("daemon unavailable: {0}")]
    Unavailable(String),
    #[error("{message}")]
    Remote { code: IpcErrorCode, message: String },
    #[error(transparent)]
    Frame(#[from] FrameError),
}

pub struct Client {
    stream: UnixStream,
    caller: Option<serde_json::Value>,
}

impl Client {
    /// Connect to the daemon socket; `timeout` bounds every later read and write.
    pub fn connect(socket: &Path, timeout: Duration) -> std::io::Result<Client> {
        let stream = UnixStream::connect(socket)?;
        stream.set_read_timeout(Some(timeout))?;
        stream.set_write_timeout(Some(timeout))?;
        Ok(Client {
            stream,
            caller: None,
        })
    }

    pub fn call(
        &mut self,
        kind: &str,
        mut args: serde_json::Value,
    ) -> Result<serde_json::Value, ClientError> {
        if let (Some(caller), Some(obj)) = (&self.caller, args.as_object_mut()) {
            obj.entry("_caller").or_insert_with(|| caller.clone());
        }
        let request_id = ulid::Ulid::new().to_string();
        let req = IpcRequest {
            version: IPC_VERSION,
            request_id: request_id.clone(),
            command: IpcCommand {
                kind: kind.to_string(),
                args,
            },
        };
        write_frame(&mut self.stream, &req)?;
        let resp: IpcResponse = read_frame(&mut self.stream)?;
        if resp.request_id != request_id {
            return Err(ClientError::Unavailable(format!(
                "daemon answered request {} to request {request_id}",
                resp.request_id
            )));
        }
        match resp.result {
            IpcResult::Ok { value } => Ok(value),
            IpcResult::Error { code, message } => Err(ClientError::Remote { code, message }),
        }
    }
}

/// `hello` against a socket path: Some(reply) iff a daemon answers.
pub fn hello(socket: &Path) -> Option<serde_json::Value> {
    Client::connect(socket, Duration::from_secs(2))
        .ok()?
        .call("hello", serde_json::json!({}))
        .ok()
}

pub fn caller_info_from_env() -> CallerInfo {
    CallerInfo::from_env(&Env::from_process())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CallMode {
    /// mutating, seat, undo, request commands (spec §1)
    Ensure,
    /// reads: never start a daemon
    NoEnsure,
}

/// Locate instance → connect → on failure with CallMode::Ensure: if HERDR_SOCKET_PATH is unset →
/// NotInHerdr; else run ensure (STARTUP_WAIT) once and retry once; still failing → Unavailable(<reason>).
/// Attaches `CallerInfo` from the current environment so every `.call()` on the returned `Client`
/// injects `args["_caller"]` (the daemon verifies `herdr_socket` server-side).
pub fn connect_daemon(mode: CallMode, timeout: Duration) -> Result<Client, ClientError> {
    let env = Env::from_process();
    let (root, _) = crate::config::locate_instance(&env, &plugin_config_dir_via_herdr)
        .ok_or(ClientError::NoInstance)?;
    if mode == CallMode::Ensure && env.herdr_socket.is_none() {
        return Err(ClientError::NotInHerdr);
    }
    let socket = socket_path(&root);
    let mut client = match Client::connect(&socket, timeout) {
        Ok(c) => c,
        Err(first) => {
            if mode == CallMode::NoEnsure {
                return Err(ClientError::Unavailable(format!("not running ({first})")));
            }
            super::ensure::ensure(&env, ENSURE_TIMEOUT)
                .map_err(|e| ClientError::Unavailable(format!("{e:#}")))?;
            Client::connect(&socket, timeout)
                .map_err(|e| ClientError::Unavailable(format!("not running after ensure ({e})")))?
        }
    };
    client.caller =
        Some(serde_json::to_value(CallerInfo::from_env(&env)).expect("caller info serializes"));
    Ok(client)
}

/// Locate instance → connect (ensuring if `CallMode::Ensure`) → inject `args["_caller"]` → call `kind`.
pub fn call_daemon(
    kind: &str,
    args: serde_json::Value,
    mode: CallMode,
) -> Result<serde_json::Value, ClientError> {
    call_daemon_with_timeout(kind, args, mode, CALL_TIMEOUT)
}

/// `call_daemon` with `timeout` bounding every connect-time read and write instead of `CALL_TIMEOUT`.
pub fn call_daemon_with_timeout(
    kind: &str,
    args: serde_json::Value,
    mode: CallMode,
    timeout: Duration,
) -> Result<serde_json::Value, ClientError> {
    connect_daemon(mode, timeout)?.call(kind, args)
}

/// For read-only commands: Some(instance root), or None after printing "no instance configured — run herdr-graph init"
/// (the caller exits `EXIT_NO_INSTANCE`).
pub fn instance_or_none() -> Option<PathBuf> {
    let env = Env::from_process();
    match crate::config::locate_instance(&env, &plugin_config_dir_via_herdr) {
        Some((root, _)) => Some(root),
        None => {
            eprintln!("no instance configured — run herdr-graph init");
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn integrity_reply_is_remote_integrity() {
        let (a, mut b) = UnixStream::pair().unwrap();
        let server = std::thread::spawn(move || {
            let req: IpcRequest = read_frame(&mut b).unwrap();
            let resp = IpcResponse {
                version: IPC_VERSION,
                request_id: req.request_id,
                result: IpcResult::Error {
                    code: IpcErrorCode::Integrity,
                    message: "st_a: template_ref tp_b not found at the committed revision".into(),
                },
            };
            write_frame(&mut b, &resp).unwrap();
        });
        a.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let mut client = Client {
            stream: a,
            caller: None,
        };
        let err = client
            .call("seat.resolve", serde_json::json!({}))
            .unwrap_err();
        server.join().unwrap();
        match err {
            ClientError::Remote { code, message } => {
                assert_eq!(code, IpcErrorCode::Integrity);
                assert!(message.contains("tp_b"), "{message}");
            }
            other => panic!("expected Remote, got {other:?}"),
        }
    }
}
