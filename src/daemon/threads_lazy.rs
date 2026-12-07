//! Production threads ports that discover the `herdr-threads` service lazily and enforce the
//! committed namespace boundary around every delegated call.
use super::DaemonCtx;
use super::compose::{SeatRefusals, SeatViewError};
use crate::model::HerdrPaneId;
use crate::model::clone::{InvitationState, InviteConstraint};
use crate::ports::threads::*;
use crate::threads::discovery::{DiscoveryInputs, resolve_state_dir};
use crate::threads::namespace::{self, EXPECTED_EPOCH, Transition};
use crate::threads::{Discovered, PaneSeatMap, ServiceThreads, ThreadsSeatMap};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

/// Every failure the endpoint itself raises (explicit config, namespace guard and bind, host claim, intent
/// dir) is graph-local: `Disconnected` with a `graph-local: ` prefix, so restore calls retry it in the same
/// incarnation. `Rejected` stays reserved for answers threads itself returned.
pub(crate) struct Endpoint {
    inputs: DiscoveryInputs,
    explicit: Result<Option<Discovered>, String>,
    herdr_socket: PathBuf,
    intents: PathBuf,
    graph_root: PathBuf,
}

impl Endpoint {
    pub(crate) fn from_env(ctx: &DaemonCtx, inputs: DiscoveryInputs) -> Self {
        let explicit = parse_explicit(
            std::env::var_os("HERDR_GRAPH_THREADS_SOCKET"),
            std::env::var_os("HERDR_GRAPH_THREADS_INSTANCE"),
        );
        Self {
            inputs,
            explicit,
            herdr_socket: ctx.herdr_socket.clone(),
            intents: ctx.paths.threads_intents.clone(),
            graph_root: ctx.paths.root.clone(),
        }
    }

    pub(crate) fn locate(&self) -> Result<Discovered, ThreadsError> {
        self.locate_with(None)
    }

    fn locate_with(
        &self,
        committed_known: Option<Option<&Transition>>,
    ) -> Result<Discovered, ThreadsError> {
        if let Some(d) = self
            .explicit
            .as_ref()
            .map_err(|e| ThreadsError::Disconnected(format!("graph-local: {e}")))?
        {
            self.bind(d.instance, committed_known)?;
            return Ok(d.clone());
        }
        let found = resolve_state_dir(&self.inputs).map_err(ThreadsError::Disconnected)?;
        let Some((dir, source)) = found else {
            return Err(ThreadsError::Disconnected(
                "herdr-threads state directory not found (looked at HERDR_GRAPH_THREADS_STATE_DIR, threads_state_dir in config.toml, \
                 the herdr-threads sibling of the plugin state dir, $XDG_STATE_HOME/herdr/plugins/herdr-threads and \
                 ~/.local/state/herdr/plugins/herdr-threads); install/start herdr-threads or set threads_state_dir in config.toml"
                    .into(),
            ));
        };
        let discovered = crate::threads::discover(&dir, &self.herdr_socket).map_err(|e| {
            // A daemon below the 3.6.0 floor is running: name the upgrade, retried after it.
            if e.kind() == std::io::ErrorKind::Unsupported {
                return ThreadsError::Disconnected(e.to_string());
            }
            ThreadsError::Disconnected(format!(
                "herdr-threads is not running (state dir {} from {source}): {e}",
                dir.display()
            ))
        })?;
        self.bind(discovered.instance, committed_known)?;
        Ok(discovered)
    }

    /// The Herdr host locator of graph's panes. RuntimeContext canonicalizes the selected host parent
    /// consistently with threads.
    fn host(&self) -> Result<herdr_threads::protocol::ids::HostLocator, ThreadsError> {
        herdr_threads::daemon::paths::RuntimeContext::explicit(
            self.graph_root.clone(),
            self.herdr_socket.clone(),
            None,
        )
        .and_then(|context| context.claim_host())
        .map_err(|e| ThreadsError::Disconnected(format!("graph-local: host claim: {e}")))
    }

    #[cfg(test)]
    async fn guard(&self) -> Result<std::fs::File, ThreadsError> {
        namespace::guard(&self.graph_root)
            .await
            .map_err(|e| ThreadsError::Disconnected(format!("graph-local: {e}")))
    }

    fn bind(
        &self,
        node: herdr_threads::node::NodeUuid,
        committed_known: Option<Option<&Transition>>,
    ) -> Result<(), ThreadsError> {
        namespace::ensure_with_committed(
            &self.intents,
            node,
            Some(&self.graph_root),
            committed_known,
        )
        .map_err(|e| ThreadsError::Disconnected(format!("graph-local: {e}")))
    }

    /// Acquire the shared calls lock, verify `expected_epoch`, locate the endpoint and compute the intent
    /// directory in one blocking step with at most a single git open.
    fn prepare_call(
        &self,
        expected_epoch: &str,
    ) -> Result<(std::fs::File, Discovered, PathBuf), ThreadsError> {
        let guard = namespace::lock(&self.graph_root, "threads-calls.lock", false)
            .map_err(|e| ThreadsError::Disconnected(format!("graph-local: {e}")))?;
        let transition = if self.graph_root.join(".git").exists() {
            namespace::check_call_with_expected(&self.graph_root, expected_epoch)
                .map_err(|e| ThreadsError::Disconnected(format!("graph-local: {e}")))?
        } else {
            None
        };
        let intents = namespace::intent_dir_for(&self.intents, transition.as_ref());
        let d = self.locate_with(Some(transition.as_ref()))?;
        Ok((guard, d, intents))
    }
}

fn parse_explicit(
    socket: Option<std::ffi::OsString>,
    node: Option<std::ffi::OsString>,
) -> Result<Option<Discovered>, String> {
    match (socket, node) {
        (None, None) => Ok(None),
        (Some(socket), Some(node)) => {
            let path = PathBuf::from(socket);
            if !path.is_absolute() {
                return Err("HERDR_GRAPH_THREADS_SOCKET must be an absolute socket path".into());
            }
            let instance = node
                .to_str()
                .ok_or("HERDR_GRAPH_THREADS_INSTANCE must be UTF-8")?
                .parse()
                .map_err(|e| format!("invalid HERDR_GRAPH_THREADS_INSTANCE: {e}"))?;
            Ok(Some(Discovered {
                socket: path,
                instance,
            }))
        }
        _ => Err(
            "HERDR_GRAPH_THREADS_SOCKET and HERDR_GRAPH_THREADS_INSTANCE must be configured together"
                .into(),
        ),
    }
}

/// A resolved client paired with the shared `threads-calls.lock` guard taken before it was located; keep
/// it alive until the delegated threads call returns so a `ThreadsReconnect` cannot commit mid-call.
struct Guarded<T> {
    _guard: std::fs::File,
    inner: T,
}

#[derive(Clone)]
pub(crate) struct LazyThreads {
    endpoint: Arc<Endpoint>,
    inner: Arc<Mutex<Option<(Discovered, PathBuf, Arc<ServiceThreads>)>>>,
}

impl LazyThreads {
    pub(crate) fn new(endpoint: Arc<Endpoint>) -> Self {
        Self {
            endpoint,
            inner: Arc::new(Mutex::new(None)),
        }
    }

    async fn guarded(&self) -> Result<Guarded<Arc<ServiceThreads>>, ThreadsError> {
        let me = self.clone();
        let expected = EXPECTED_EPOCH.try_with(Clone::clone).unwrap_or_default();
        tokio::task::spawn_blocking(move || {
            let (guard, d, intents) = me.endpoint.prepare_call(&expected)?;
            let inner = me.get_or_init(d, intents)?;
            Ok(Guarded {
                _guard: guard,
                inner,
            })
        })
        .await
        .map_err(|e| ThreadsError::Disconnected(e.to_string()))?
    }

    #[cfg(test)]
    fn get(&self) -> Result<Arc<ServiceThreads>, ThreadsError> {
        let transition = if self.endpoint.graph_root.join(".git").exists() {
            Some(
                namespace::committed(&self.endpoint.graph_root).map_err(|e| {
                    ThreadsError::Disconnected(format!("graph-local: intent dir: {e}"))
                })?,
            )
        } else {
            None
        };
        let committed_ref = transition.as_ref().map(|o| o.as_ref());
        let intents = match &transition {
            Some(t) => namespace::intent_dir_for(&self.endpoint.intents, t.as_ref()),
            None => self.endpoint.intents.clone(),
        };
        let d = self.endpoint.locate_with(committed_ref)?;
        self.get_or_init(d, intents)
    }

    fn get_or_init(
        &self,
        d: Discovered,
        intents: PathBuf,
    ) -> Result<Arc<ServiceThreads>, ThreadsError> {
        {
            let slot = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if let Some((cached, journal, t)) = &*slot
                && cached == &d
                && journal == &intents
            {
                return Ok(t.clone());
            }
        }
        let host = self.endpoint.host()?;
        let built = Arc::new(
            ServiceThreads::with_system_clock(d.socket.clone(), intents.clone(), d.instance, host)
                .map_err(|e| ThreadsError::Disconnected(format!("threads intent journal: {e}")))?,
        );
        let mut slot = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((cached, journal, t)) = &*slot
            && cached == &d
            && journal == &intents
        {
            return Ok(t.clone());
        }
        *slot = Some((d, intents, built.clone()));
        Ok(built)
    }
}

#[async_trait::async_trait]
impl ThreadsPort for LazyThreads {
    async fn ensure_thread(
        &self,
        scope: ChannelScope,
        topic: &str,
        op_key: &OpKey,
    ) -> Result<ThreadRef, ThreadsError> {
        let g = self.guarded().await?;
        g.inner.ensure_thread(scope, topic, op_key).await
    }
    async fn invite(
        &self,
        thread: &ThreadRef,
        seat: &ThreadsSeatRef,
        constraint: InviteConstraint,
        op_key: &OpKey,
    ) -> Result<(), ThreadsError> {
        let g = self.guarded().await?;
        g.inner.invite(thread, seat, constraint, op_key).await
    }
    async fn membership(
        &self,
        thread: &ThreadRef,
        seat: &ThreadsSeatRef,
    ) -> Result<Option<InvitationState>, ThreadsError> {
        let g = self.guarded().await?;
        g.inner.membership(thread, seat).await
    }
    async fn membership_detail(
        &self,
        thread: &ThreadRef,
        seat: &ThreadsSeatRef,
    ) -> Result<Option<MembershipDetail>, ThreadsError> {
        let g = self.guarded().await?;
        g.inner.membership_detail(thread, seat).await
    }
    async fn notify(
        &self,
        thread: &ThreadRef,
        severity: Severity,
        body: &str,
        op_key: &OpKey,
    ) -> Result<(), ThreadsError> {
        let g = self.guarded().await?;
        g.inner.notify(thread, severity, body, op_key).await
    }
    async fn set_topic(
        &self,
        thread: &ThreadRef,
        topic: &str,
        op_key: &OpKey,
    ) -> Result<(), ThreadsError> {
        let g = self.guarded().await?;
        g.inner.set_topic(thread, topic, op_key).await
    }
    async fn release_requirement(
        &self,
        thread: &ThreadRef,
        seat: &ThreadsSeatRef,
        op_key: &OpKey,
    ) -> Result<(), ThreadsError> {
        let g = self.guarded().await?;
        g.inner.release_requirement(thread, seat, op_key).await
    }
    async fn send_request(
        &self,
        thread: &ThreadRef,
        recipients: &[ThreadsSeatRef],
        body: &str,
        op_key: &OpKey,
    ) -> Result<MessageRef, ThreadsError> {
        let g = self.guarded().await?;
        g.inner.send_request(thread, recipients, body, op_key).await
    }
    async fn receipt_state(
        &self,
        messages: &[MessageRef],
    ) -> Result<Vec<MessageReceipts>, ThreadsError> {
        let g = self.guarded().await?;
        g.inner.receipt_state(messages).await
    }
    async fn reserve_continuity_key(
        &self,
        key: &str,
        seat: Option<&ThreadsSeatRef>,
        op: &OpKey,
    ) -> Result<ReserveOutcome, ThreadsError> {
        let g = self.guarded().await?;
        g.inner.reserve_continuity_key(key, seat, op).await
    }
    async fn unretire_seat(&self, seat: &ThreadsSeatRef, op: &OpKey) -> Result<(), ThreadsError> {
        let g = self.guarded().await?;
        g.inner.unretire_seat(seat, op).await
    }
    async fn finalize_retirement(
        &self,
        seat: &ThreadsSeatRef,
        op: &OpKey,
    ) -> Result<(), ThreadsError> {
        let g = self.guarded().await?;
        g.inner.finalize_retirement(seat, op).await
    }
    async fn resurrect_seat(
        &self,
        seat: &ThreadsSeatRef,
        pane: &HerdrPaneId,
        replace: Option<&ThreadsSeatRef>,
        op: &OpKey,
    ) -> SeatRestoreOutcome {
        match self.guarded().await {
            Ok(g) => g.inner.resurrect_seat(seat, pane, replace, op).await,
            Err(e) => SeatRestoreOutcome::from_error(&e),
        }
    }
    async fn rebind_held_seat(
        &self,
        seat: &ThreadsSeatRef,
        pane: &HerdrPaneId,
        op: &OpKey,
    ) -> SeatRestoreOutcome {
        match self.guarded().await {
            Ok(g) => g.inner.rebind_held_seat(seat, pane, op).await,
            Err(e) => SeatRestoreOutcome::from_error(&e),
        }
    }
    async fn release_continuity_key(&self, key: &str, op: &OpKey) -> Result<(), ThreadsError> {
        let g = self.guarded().await?;
        g.inner.release_continuity_key(key, op).await
    }
    async fn delivery_capability(&self) -> Result<DeliveryCapability, ThreadsError> {
        let g = self.guarded().await?;
        g.inner.delivery_capability().await
    }
}

#[derive(Clone)]
pub(crate) struct LazyMap {
    endpoint: Arc<Endpoint>,
    inner: Arc<Mutex<Option<(Discovered, Arc<ThreadsSeatMap>)>>>,
    seat_view_error: SeatViewError,
    seat_refusals: SeatRefusals,
}

impl LazyMap {
    pub(crate) fn new(endpoint: Arc<Endpoint>) -> Self {
        Self {
            endpoint,
            inner: Arc::new(Mutex::new(None)),
            seat_view_error: SeatViewError::default(),
            seat_refusals: SeatRefusals::default(),
        }
    }

    /// The slot holding the seats the last read refused one by one, for the `threads` status component.
    pub(crate) fn seat_refusals(&self) -> SeatRefusals {
        self.seat_refusals.clone()
    }

    /// The slot holding the last Rejected/Unsupported seat read, for the `threads` status component.
    pub(crate) fn seat_view_error(&self) -> SeatViewError {
        self.seat_view_error.clone()
    }

    /// The seat map for the currently located endpoint, rebuilt when discovery points elsewhere.
    async fn map(&self) -> Result<Guarded<Arc<ThreadsSeatMap>>, ThreadsError> {
        let me = self.clone();
        let expected = EXPECTED_EPOCH.try_with(Clone::clone).unwrap_or_default();
        tokio::task::spawn_blocking(move || {
            let (guard, d, _) = me.endpoint.prepare_call(&expected)?;
            let inner = me.get_or_init(d)?;
            Ok(Guarded {
                _guard: guard,
                inner,
            })
        })
        .await
        .map_err(|e| ThreadsError::Disconnected(e.to_string()))?
    }

    fn get_or_init(&self, d: Discovered) -> Result<Arc<ThreadsSeatMap>, ThreadsError> {
        {
            let slot = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if let Some((cached, m)) = &*slot
                && cached == &d
            {
                return Ok(m.clone());
            }
        }
        let clock: Arc<dyn herdr_threads::protocol::time::Clock> =
            Arc::new(herdr_threads::app::SystemClock::new());
        let host = self.endpoint.host()?;
        let built = Arc::new(ThreadsSeatMap::new(
            d.socket.clone(),
            d.instance,
            clock,
            host,
        ));
        let mut slot = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((cached, m)) = &*slot
            && cached == &d
        {
            return Ok(m.clone());
        }
        *slot = Some((d, built.clone()));
        Ok(built)
    }
}

#[async_trait::async_trait]
impl PaneSeatMap for LazyMap {
    async fn seat_for(&self, pane: &HerdrPaneId) -> Result<Option<ThreadsSeatRef>, ThreadsError> {
        let g = self.map().await?;
        g.inner.seat_for(pane).await
    }

    async fn resolve_seat(
        &self,
        pane: &HerdrPaneId,
        op: &crate::ports::threads::OpKey,
    ) -> Result<crate::threads::mapping::SeatResolution, ThreadsError> {
        let g = self.map().await?;
        g.inner.resolve_seat(pane, op).await
    }
}

#[async_trait::async_trait]
impl ThreadsSeatView for LazyMap {
    async fn inspect(
        &self,
        seats: &[ThreadsSeatRef],
    ) -> Result<std::collections::BTreeMap<ThreadsSeatRef, SeatStatus>, ThreadsError> {
        let read = async {
            let g = self.map().await?;
            let read = g.inner.inspect(seats).await;
            if read.is_ok() {
                *self.seat_refusals.lock().unwrap_or_else(|e| e.into_inner()) = g
                    .inner
                    .refusals()
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone();
            }
            read
        }
        .await;
        // A refusal is remembered for `status`; transient transport errors leave it as it was.
        let mut slot = self
            .seat_view_error
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        match &read {
            Ok(_) => *slot = None,
            Err(e @ (ThreadsError::Rejected(_) | ThreadsError::Unsupported)) => {
                *slot = Some(e.to_string())
            }
            Err(_) => {}
        }
        read
    }
}

#[cfg(test)]
mod namespace_tests {
    use super::*;
    use crate::daemon::compose::{
        SeatSlots, production_threads, register_threads_connection,
        register_threads_connection_with,
    };
    use crate::daemon::registry::Registry;
    use serde_json::json;
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    #[test]
    fn explicit_node_override_is_canonical_and_never_silently_falls_back() {
        assert!(parse_explicit(None, None).unwrap().is_none());
        for node in [
            "",
            "123e4567-e89b-12d3-a456-426614174001",
            "ABCDEF1234567890abcdef1234567890",
            "not-a-node",
        ] {
            assert!(parse_explicit(Some("/threads.sock".into()), Some(node.into())).is_err());
        }
        assert!(parse_explicit(Some("/threads.sock".into()), None).is_err());
        assert!(parse_explicit(None, Some("a".repeat(32).into())).is_err());
        assert!(parse_explicit(Some("relative.sock".into()), Some("a".repeat(32).into())).is_err());
        let d = parse_explicit(Some("/threads.sock".into()), Some("a".repeat(32).into()))
            .unwrap()
            .unwrap();
        assert_eq!(d.instance.to_string(), "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
    }

    #[tokio::test]
    async fn reconnect_background_connection_probe_reports_healthy() {
        use crate::plan::kinds_extra::testkit::{commit, fx};
        use crate::ports::store::Store;
        let fx = fx();
        commit(
            &fx,
            &format!(
                "threads reconnect --from legacy --to {} --head {}",
                "02".repeat(16),
                fx.store.head().unwrap().0
            ),
        );
        let threads = Arc::new(crate::threads::FakeThreads::new());
        threads.enforce_namespace(fx.deps.instance.clone());
        let mut registry = Registry::default();
        register_threads_connection(&mut registry, threads, fx.deps.instance.clone());
        let (stop, shutdown) = crate::daemon::registry::shutdown_channel();
        let (_, run) = registry.take_loops().pop().unwrap();
        let handle = tokio::spawn(run(shutdown));
        for _ in 0..100 {
            if registry.status_components()["threads"]
                .get("note")
                .is_none()
            {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        let component = registry.status_components()["threads"].clone();
        stop.send(true).unwrap();
        handle.await.unwrap().unwrap();
        assert_eq!(component["connected"], true, "{component}");
    }

    /// A threads stand-in that answers one `SeatInspect` with threads' own `Unsupported` refusal.
    fn refusing_seat_inspect(socket: &std::path::Path) -> tokio::task::JoinHandle<()> {
        use herdr_threads::daemon::transport::{read_frame, write_frame};
        use herdr_threads::protocol::commands::Command;
        use herdr_threads::protocol::results::{ApiError, ErrorCode};
        use herdr_threads::protocol::wire::{PROTOCOL_VERSION, WireRequest, WireResponse};
        let listener = tokio::net::UnixListener::bind(socket).unwrap();
        tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let request: WireRequest =
                serde_json::from_slice(&read_frame(&mut stream).await.unwrap()).unwrap();
            assert!(matches!(request.command, Command::SeatInspect(_)));
            let response = WireResponse {
                version: PROTOCOL_VERSION,
                request_id: request.request_id,
                instance: request.expected_instance,
                daemon_boot: "123e4567-e89b-12d3-a456-426614174001".into(),
                result: Err(ApiError::constructor_for(ErrorCode::Unsupported)(
                    "unsupported command",
                )),
            };
            write_frame(&mut stream, &serde_json::to_vec(&response).unwrap())
                .await
                .unwrap();
        })
    }

    #[tokio::test]
    async fn seat_view_rejection_is_visible_in_threads_status_and_records_nothing() {
        use crate::ports::store::Store;
        let dir = tempfile::tempdir().unwrap();
        // A service this graph cannot use: threads itself answers the seat read `Unsupported`, as one
        // older than the pin does. (A graph-local failure is retryable and never shows here.)
        let socket = dir.path().join("old.sock");
        let peer = refusing_seat_inspect(&socket);
        let endpoint = Arc::new(Endpoint {
            inputs: DiscoveryInputs::default(),
            explicit: Ok(Some(Discovered {
                socket,
                instance: herdr_threads::node::NodeUuid::from_bytes([1; 16]),
            })),
            herdr_socket: dir.path().join("host.sock"),
            intents: dir.path().join("graph/.graph-local/threads-intents"),
            graph_root: dir.path().join("graph"),
        });
        crate::store::init::init_instance(&endpoint.graph_root).unwrap();
        let store = crate::store::GitStore::open(&endpoint.graph_root).unwrap();
        let head = store.head().unwrap();
        let view = LazyMap::new(endpoint.clone());
        let mut registry = Registry::default();
        register_threads_connection_with(
            &mut registry,
            Arc::new(crate::threads::FakeThreads::new()),
            endpoint.graph_root.clone(),
            SeatSlots {
                error: view.seat_view_error(),
                ..Default::default()
            },
        );
        assert!(
            registry.status_components()["threads"]
                .get("seat_view_error")
                .is_none(),
            "no read yet, nothing to show"
        );
        let err = view
            .inspect(&[ThreadsSeatRef("seat-a".into())])
            .await
            .unwrap_err();
        assert!(matches!(err, ThreadsError::Unsupported), "{err:?}");
        peer.await.unwrap();
        let component = registry.status_components()["threads"].clone();
        assert_eq!(
            component["seat_view_error"],
            json!(err.to_string()),
            "{component}"
        );
        assert_eq!(
            store.head().unwrap(),
            head,
            "a refused read commits nothing"
        );
    }

    #[tokio::test]
    async fn transient_seat_read_failure_leaves_status_unchanged() {
        let dir = tempfile::tempdir().unwrap();
        let endpoint = Arc::new(Endpoint {
            inputs: DiscoveryInputs::default(),
            explicit: Ok(Some(Discovered {
                socket: dir.path().join("nobody-listens.sock"),
                instance: herdr_threads::node::NodeUuid::from_bytes([1; 16]),
            })),
            herdr_socket: dir.path().join("host.sock"),
            intents: dir.path().join("graph/.graph-local/threads-intents"),
            graph_root: dir.path().join("graph"),
        });
        crate::store::init::init_instance(&endpoint.graph_root).unwrap();
        let view = LazyMap::new(endpoint);
        let err = view
            .inspect(&[ThreadsSeatRef("seat-a".into())])
            .await
            .unwrap_err();
        assert!(
            !matches!(err, ThreadsError::Rejected(_) | ThreadsError::Unsupported),
            "{err:?}"
        );
        assert_eq!(
            *view.seat_view_error().lock().unwrap(),
            None,
            "status keeps its meaning"
        );
    }

    #[tokio::test]
    async fn delegated_seat_call_holds_the_threads_calls_guard() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("t.sock");
        // Accepts connections and never answers: the delegated call stays in flight.
        let _idle = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        let endpoint = Arc::new(Endpoint {
            inputs: DiscoveryInputs::default(),
            explicit: Ok(Some(Discovered {
                socket,
                instance: herdr_threads::node::NodeUuid::from_bytes([1; 16]),
            })),
            herdr_socket: dir.path().join("host.sock"),
            intents: dir.path().join("graph/.graph-local/threads-intents"),
            graph_root: dir.path().join("graph"),
        });
        crate::store::init::init_instance(&endpoint.graph_root).unwrap();
        let root = endpoint.graph_root.clone();
        // What a ThreadsReconnect needs: the calls lock exclusively, without waiting.
        let reconnect_can_commit = move || {
            use std::os::fd::AsRawFd;
            let f = std::fs::OpenOptions::new()
                .create(true)
                .truncate(false)
                .read(true)
                .write(true)
                .open(root.join(".graph-local").join("threads-calls.lock"))
                .unwrap();
            let rc = unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
            (rc == 0, std::io::Error::last_os_error().raw_os_error())
        };
        assert!(reconnect_can_commit().0, "idle: nothing holds the lock");
        let lazy_map = Arc::new(LazyMap::new(endpoint));
        let call = {
            let lazy_map = lazy_map.clone();
            tokio::spawn(async move { lazy_map.seat_for(&HerdrPaneId("w1:p1".into())).await })
        };
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        assert!(
            !call.is_finished(),
            "the delegated call must still be in flight"
        );
        let (acquired, errno) = reconnect_can_commit();
        assert!(
            !acquired && errno == Some(libc::EWOULDBLOCK),
            "a reconnect must not commit while a delegated call is in flight ({errno:?})"
        );
        call.abort();
        let _ = call.await;
        assert!(
            reconnect_can_commit().0,
            "the guard is released with the call"
        );
    }

    #[tokio::test]
    async fn cached_client_rediscovers_and_refuses_a_fresh_node_at_same_socket() {
        use herdr_threads::daemon::paths::NodePaths;
        use herdr_threads::node::NodeUuid;
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("state");
        std::fs::create_dir_all(&state).unwrap();
        let state = state.canonicalize().unwrap();
        let paths = NodePaths::resolve(&state).unwrap();
        paths.prepare_node_dir().unwrap();
        let _socket = std::os::unix::net::UnixListener::bind(&paths.socket_path).unwrap();
        let meta = std::fs::metadata(&paths.socket_path).unwrap();
        let publish = |node: NodeUuid| {
            std::fs::write(
                &paths.node_json_path,
                serde_json::to_vec(&json!({
                    "format": 1, "node_uuid": node, "tag": "abc", "tag_k": 0, "created_at": 1
                }))
                .unwrap(),
            )
            .unwrap();
            std::fs::write(
                &paths.descriptor_path,
                serde_json::to_vec(&herdr_threads::daemon::ownership::EndpointDescriptor {
                    software_version: "3.6.0".into(),
                    protocol_version: herdr_threads::protocol::wire::PROTOCOL_VERSION,
                    node_uuid: node,
                    boot_id: uuid::Uuid::new_v4(),
                    endpoint: paths.socket_path.clone(),
                    pid: std::process::id(),
                    socket_device: meta.dev(),
                    socket_inode: meta.ino(),
                })
                .unwrap(),
            )
            .unwrap();
        };
        publish(NodeUuid::from_bytes([1; 16]));
        for path in [
            &paths.node_json_path,
            &paths.descriptor_path,
            &paths.socket_path,
        ] {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
        let endpoint = Arc::new(Endpoint {
            inputs: DiscoveryInputs {
                env_state_dir: Some(state),
                ..Default::default()
            },
            explicit: Ok(None),
            herdr_socket: dir.path().join("host.sock"),
            intents: dir.path().join("graph/.graph-local/threads-intents"),
            graph_root: dir.path().join("graph"),
        });
        crate::store::init::init_instance(&endpoint.graph_root).unwrap();
        let ctx = DaemonCtx {
            paths: crate::config::InstancePaths::new(&endpoint.graph_root),
            herdr_socket: endpoint.herdr_socket.clone(),
            started_at: chrono::Utc::now(),
            claude_root: dir.path().join("claude"),
        };
        let _assembled = production_threads(&ctx, endpoint.inputs.clone());
        assert!(
            crate::threads::namespace::binding_path(&endpoint.intents).exists(),
            "production assembly binds the fresh graph before any first mutation or external call"
        );
        let lazy = LazyThreads::new(endpoint.clone());
        // A valid unresolved A envelope is loaded into the first client's pending list.
        use sha2::{Digest, Sha256};
        let old_journal =
            herdr_threads::client::service::ServiceIntentJournal::open(&endpoint.intents).unwrap();
        let pending_path = endpoint
            .intents
            .join(format!("{:x}.intent", Sha256::digest(b"oldpending")));
        let pending_bytes = serde_json::to_vec(&json!({
            "author":"graph", "request": {
                "version":herdr_threads::protocol::wire::PROTOCOL_VERSION,
                "request_id":"oldpending", "expected_instance":NodeUuid::from_bytes([1;16]).to_string(),
                "service":{"kind":"operation","args":{"kind":"ensure_thread","args":{
                    "thread":"old-channel", "topic":"old", "goal":"old", "operation":"oldpending"
                }}}
            }
        }))
        .unwrap();
        std::fs::write(&pending_path, &pending_bytes).unwrap();
        assert_eq!(old_journal.pending().unwrap().len(), 1);
        let first = lazy.get().unwrap();
        assert!(Arc::ptr_eq(&first, &lazy.get().unwrap()));
        let binding =
            std::fs::read(crate::threads::namespace::binding_path(&endpoint.intents)).unwrap();
        let lazy_map = LazyMap::new(endpoint.clone());
        let found = endpoint.locate().unwrap();
        *lazy_map.inner.lock().unwrap() = Some((
            found.clone(),
            Arc::new(ThreadsSeatMap::new(
                found.socket,
                found.instance,
                Arc::new(herdr_threads::app::SystemClock::new()),
                herdr_threads::protocol::ids::HostLocator::parse("/host.sock").unwrap(),
            )),
        ));
        publish(NodeUuid::from_bytes([2; 16]));
        // A namespace-bind refusal is graph-local: retryable, never a definitive threads answer.
        assert!(matches!(lazy.get(), Err(ThreadsError::Disconnected(_))));
        assert!(matches!(
            lazy_map.seat_for(&HerdrPaneId("w1:p1".into())).await,
            Err(ThreadsError::Disconnected(_))
        ));
        assert_eq!(
            std::fs::read(crate::threads::namespace::binding_path(&endpoint.intents)).unwrap(),
            binding
        );
        let transition = |from: NodeUuid, to: NodeUuid, previous: &str, epoch: &str| {
            let repo = git2::Repository::open(&endpoint.graph_root).unwrap();
            let parent = repo.head().unwrap().peel_to_commit().unwrap();
            let marker = crate::threads::namespace::Transition {
                version: 1,
                node: to,
                from: from.to_string(),
                previous_epoch: previous.into(),
                epoch: epoch.into(),
                base_head: parent.id().to_string(),
                op: epoch.into(),
            };
            let blob = repo.blob(&serde_json::to_vec(&marker).unwrap()).unwrap();
            let mut builder = repo.treebuilder(Some(&parent.tree().unwrap())).unwrap();
            builder
                .insert(crate::threads::namespace::MARKER, blob, 0o100644)
                .unwrap();
            let tree = repo.find_tree(builder.write().unwrap()).unwrap();
            let sig = git2::Signature::now("test", "test@example.invalid").unwrap();
            repo.commit(Some("HEAD"), &sig, &sig, epoch, &tree, &[&parent])
                .unwrap();
        };
        let a = NodeUuid::from_bytes([1; 16]);
        let b = NodeUuid::from_bytes([2; 16]);
        transition(a, b, "", "epoch_b");
        // Mapping publishes B before its query waits on this fixture's idle socket.
        let _ = tokio::time::timeout(
            std::time::Duration::from_secs(1),
            crate::threads::namespace::EXPECTED_EPOCH.scope(
                "epoch_b".into(),
                lazy_map.seat_for(&HerdrPaneId("w1:p1".into())),
            ),
        )
        .await;
        assert_eq!(
            crate::threads::namespace::bound(&endpoint.intents).unwrap(),
            Some(b)
        );
        transition(b, a, "epoch_b", "epoch_a_return");
        publish(a);
        let returned = lazy.get().unwrap();
        assert!(
            !Arc::ptr_eq(&first, &returned),
            "returning to A must not reuse its retired journal/client"
        );
        assert!(Arc::ptr_eq(&returned, &lazy.get().unwrap()));
        assert_eq!(std::fs::read(pending_path).unwrap(), pending_bytes);
        assert_eq!(old_journal.pending().unwrap().len(), 1);
        let current_dir =
            crate::threads::namespace::intent_dir(&endpoint.intents, &endpoint.graph_root).unwrap();
        assert!(
            herdr_threads::client::service::ServiceIntentJournal::open(current_dir)
                .unwrap()
                .pending()
                .unwrap()
                .is_empty()
        );
    }

    // --- graph-local failures on the restore path are retryable (hg-lnw.24) ---

    const NODE_A: [u8; 16] = [1; 16];
    const NODE_B: [u8; 16] = [2; 16];

    /// An endpoint on `dir/graph` with the given explicit config; no service listens at any socket.
    fn local_endpoint(
        dir: &std::path::Path,
        explicit: Result<Option<Discovered>, String>,
        herdr_socket: PathBuf,
    ) -> Arc<Endpoint> {
        Arc::new(Endpoint {
            inputs: DiscoveryInputs::default(),
            explicit,
            herdr_socket,
            intents: dir.join("graph/.graph-local/threads-intents"),
            graph_root: dir.join("graph"),
        })
    }

    fn explicit(dir: &std::path::Path, node: [u8; 16]) -> Result<Option<Discovered>, String> {
        Ok(Some(Discovered {
            socket: dir.join("nobody-listens.sock"),
            instance: herdr_threads::node::NodeUuid::from_bytes(node),
        }))
    }

    /// Commit a namespace marker naming `node` (reached from `legacy`) under `epoch` on main.
    fn commit_marker(root: &std::path::Path, node: [u8; 16], epoch: &str) {
        let repo = git2::Repository::open(root).unwrap();
        let parent = repo.head().unwrap().peel_to_commit().unwrap();
        let marker = crate::threads::namespace::Transition {
            version: 1,
            node: herdr_threads::node::NodeUuid::from_bytes(node),
            from: "legacy".into(),
            previous_epoch: String::new(),
            epoch: epoch.into(),
            base_head: parent.id().to_string(),
            op: epoch.into(),
        };
        let blob = repo.blob(&serde_json::to_vec(&marker).unwrap()).unwrap();
        let mut builder = repo.treebuilder(Some(&parent.tree().unwrap())).unwrap();
        builder
            .insert(crate::threads::namespace::MARKER, blob, 0o100644)
            .unwrap();
        let tree = repo.find_tree(builder.write().unwrap()).unwrap();
        let sig = git2::Signature::now("test", "test@example.invalid").unwrap();
        repo.commit(Some("HEAD"), &sig, &sig, epoch, &tree, &[&parent])
            .unwrap();
    }

    /// Both restore calls through the production port, under `epoch` when given: each must come back as the
    /// retryable `Unreachable` refusal, so the executor retries it in the same incarnation.
    async fn assert_restores_retryable(endpoint: &Arc<Endpoint>, epoch: Option<&str>) {
        let lazy = LazyThreads::new(endpoint.clone());
        let seat = ThreadsSeatRef("seat-a".into());
        let pane = HerdrPaneId("w1:p1".into());
        let calls = async {
            (
                lazy.resurrect_seat(&seat, &pane, None, &OpKey("resurrect:o".into()))
                    .await,
                lazy.rebind_held_seat(&seat, &pane, &OpKey("rebind:o".into()))
                    .await,
            )
        };
        let (resurrect, rebind) = match epoch {
            Some(e) => {
                crate::threads::namespace::EXPECTED_EPOCH
                    .scope(e.into(), calls)
                    .await
            }
            None => calls.await,
        };
        let want = SeatRestoreOutcome::refused(SeatRestoreRefusal::Unreachable);
        assert_eq!(resurrect, want, "resurrect_seat");
        assert_eq!(rebind, want, "rebind_held_seat");
    }

    fn local_message<T>(r: Result<T, ThreadsError>) -> String {
        match r {
            Err(ThreadsError::Disconnected(m)) => {
                assert!(m.starts_with("graph-local: "), "{m}");
                m
            }
            Err(other) => panic!("expected a graph-local Disconnected, got {other:?}"),
            Ok(_) => panic!("expected a graph-local Disconnected, got Ok"),
        }
    }

    #[tokio::test]
    async fn stale_snapshot_guard_is_a_retryable_restore_refusal() {
        let dir = tempfile::tempdir().unwrap();
        let endpoint = local_endpoint(
            dir.path(),
            explicit(dir.path(), NODE_A),
            dir.path().join("host.sock"),
        );
        crate::store::init::init_instance(&endpoint.graph_root).unwrap();
        commit_marker(&endpoint.graph_root, NODE_A, "epoch_a");
        // Outside the committed epoch's scope: the call snapshot is stale.
        let m = local_message(endpoint.guard().await);
        assert!(m.contains("stale external call snapshot"), "{m}");
        assert_restores_retryable(&endpoint, None).await;
        assert_restores_retryable(&endpoint, Some("epoch_old")).await;
    }

    #[tokio::test]
    async fn namespace_bind_mismatch_is_a_retryable_restore_refusal() {
        let dir = tempfile::tempdir().unwrap();
        let endpoint = local_endpoint(
            dir.path(),
            explicit(dir.path(), NODE_B),
            dir.path().join("host.sock"),
        );
        crate::store::init::init_instance(&endpoint.graph_root).unwrap();
        commit_marker(&endpoint.graph_root, NODE_A, "epoch_a");
        // The guard passes under the committed epoch; the discovered node is not the committed one.
        let m = crate::threads::namespace::EXPECTED_EPOCH
            .scope("epoch_a".into(), async { local_message(endpoint.locate()) })
            .await;
        assert!(m.contains("committed node"), "{m}");
        assert_restores_retryable(&endpoint, Some("epoch_a")).await;
    }

    #[tokio::test]
    async fn lazy_host_claim_failure_is_a_retryable_restore_refusal() {
        let dir = tempfile::tempdir().unwrap();
        let endpoint = local_endpoint(
            dir.path(),
            explicit(dir.path(), NODE_A),
            dir.path().join("no-such-dir/host.sock"),
        );
        crate::store::init::init_instance(&endpoint.graph_root).unwrap();
        endpoint.locate().unwrap();
        let m = local_message(endpoint.host());
        assert!(m.contains("host claim"), "{m}");
        let lazy = LazyThreads::new(endpoint.clone());
        assert!(local_message(lazy.get()).contains("host claim"));
        assert_restores_retryable(&endpoint, None).await;
    }

    #[tokio::test]
    async fn broken_graph_repo_intent_dir_is_a_retryable_restore_refusal() {
        let dir = tempfile::tempdir().unwrap();
        let endpoint = local_endpoint(
            dir.path(),
            explicit(dir.path(), NODE_A),
            dir.path().join("host.sock"),
        );
        // A `.git` that is no repository: the committed namespace (read by the guard, the bind and the
        // intent dir alike) cannot be read.
        std::fs::create_dir_all(endpoint.graph_root.join(".git")).unwrap();
        assert!(
            crate::threads::namespace::intent_dir(&endpoint.intents, &endpoint.graph_root).is_err()
        );
        local_message(LazyThreads::new(endpoint.clone()).get());
        assert_restores_retryable(&endpoint, None).await;
    }

    #[tokio::test]
    async fn explicit_config_error_is_a_retryable_restore_refusal() {
        let dir = tempfile::tempdir().unwrap();
        let endpoint = local_endpoint(
            dir.path(),
            Err("HERDR_GRAPH_THREADS_SOCKET and HERDR_GRAPH_THREADS_INSTANCE must be configured together".into()),
            dir.path().join("host.sock"),
        );
        crate::store::init::init_instance(&endpoint.graph_root).unwrap();
        let m = local_message(endpoint.locate());
        assert!(m.contains("configured together"), "{m}");
        assert_restores_retryable(&endpoint, None).await;
    }
}
