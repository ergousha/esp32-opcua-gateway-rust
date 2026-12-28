//! The OPC UA server that stands in for the PLC.
//!
//! Built on `async-opcua-server`, the server half of the very library the
//! gateway's client uses, and configured to match exactly what the firmware
//! supports in phase 1: SecurityPolicy `None`, MessageSecurityMode `None`,
//! anonymous identity (decision D2 in `docs/OPCUA_CLIENT_REQUIREMENTS.md`).
//!
//! Uses a custom [`InMemoryNodeManagerImpl`] so absolute/percent deadband
//! filters on non-numeric nodes (`Boolean`, `String`, `ByteString`, `Guid`)
//! are strictly rejected with `StatusCode::BadFilterNotAllowed`, matching real
//! industrial OPC UA servers.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{anyhow, Context, Result};
use async_trait::async_trait;
use opcua_core::sync::RwLock;
use opcua_nodes::{AccessLevel, Variable};
use opcua_server::address_space::AddressSpace;
use opcua_server::authenticator::{AuthManager, DefaultAuthenticator, UserToken};
use opcua_server::diagnostics::NamespaceMetadata;
use opcua_server::node_manager::memory::{
    InMemoryNodeManager, InMemoryNodeManagerBuilder, InMemoryNodeManagerImpl,
    InMemoryNodeManagerImplBuilder,
};
use opcua_server::node_manager::{ParsedReadValueId, RequestContext, ServerContext};
use opcua_server::{
    CreateMonitoredItem, ServerBuilder, ServerEndpoint, ServerHandle, ANONYMOUS_USER_TOKEN_ID,
};
use opcua_types::{
    DataValue, DateTime, Error, NodeId, ObjectId, StatusCode, TimestampsToReturn, UserTokenPolicy,
    Variant, VariantScalarTypeId, VariantTypeId,
};
use serde::Serialize;
use tokio::net::TcpListener;
use tokio::sync::Notify;
use tokio::task::JoinHandle;

use crate::catalogue::{self, Tag, FAULT_CLEARED_VALUE, NAMESPACE_URI};
use crate::export::{self, ExportTag};
use crate::http;
use crate::perf::{perf_tags, Churn, PerfTag, Profile};

/// Endpoint path the server listens under.
pub const DEFAULT_PATH: &str = "/ergousha/test";

/// Port the standalone server uses when none is given (async-opcua's default).
pub const DEFAULT_PORT: u16 = 4855;

/// How often values are stepped.
///
/// Half the fastest contract scan rate, so the 1 s monitored items always have
/// a fresh value and the report-by-exception behaviour of `Line1.Static` stands
/// out against them.
pub const DEFAULT_TICK: Duration = Duration::from_millis(500);

/// How to run a [`TestServer`].
#[derive(Debug, Clone)]
pub struct Options {
    /// Address to bind. Loopback for host tests — which is also what keeps a
    /// host firewall out of the picture — and `0.0.0.0` when a device on the
    /// LAN has to reach the server.
    pub bind: IpAddr,
    /// TCP port; 0 picks a free one.
    pub port: u16,
    /// Endpoint path.
    pub path: String,
    /// Host name in the endpoint URL. Defaults to the bind address, which is
    /// wrong for `0.0.0.0`; the gateway never follows discovery, so this only
    /// matters for [`TestServer::endpoint`].
    pub advertised_host: Option<String>,
    /// Value update interval.
    pub tick: Duration,
    /// Whether the faulty tag starts with its Bad StatusCode.
    pub fault: bool,
    /// Address-space profile (`contract` 15 tags or `perf` N tags).
    pub profile: Profile,
    /// Tag count when `profile == Profile::Perf`.
    pub tags: usize,
    /// Value-change churn preset for `profile == Profile::Perf`.
    pub churn: Churn,
    /// Optional HTTP control/stats port (`None` disables the HTTP server).
    pub control_port: Option<u16>,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            bind: IpAddr::V4(Ipv4Addr::LOCALHOST),
            port: 0,
            path: DEFAULT_PATH.to_string(),
            advertised_host: None,
            tick: DEFAULT_TICK,
            // On from the start, so the very first sync already has a
            // Bad-status tag to report in contract mode.
            fault: true,
            profile: Profile::Contract,
            tags: 250,
            churn: Churn::Normal,
            control_port: None,
        }
    }
}

impl Options {
    /// Loopback on an ephemeral port: what host tests want.
    pub fn loopback() -> Self {
        Self::default()
    }

    fn host(&self) -> String {
        self.advertised_host
            .clone()
            .unwrap_or_else(|| self.bind.to_string())
    }
}

/// Live stats reported by [`TestServer::stats`] and `GET /stats`.
#[derive(Debug, Clone, Serialize)]
pub struct ServerStats {
    /// Active profile (`contract` or `perf`).
    pub profile: String,
    /// Number of exported tags (including deliberately absent contract tag).
    pub tag_count: usize,
    /// Sessions activated since startup.
    pub sessions_activated: u64,
    /// Total node value writes performed since startup.
    pub writes_total: u64,
    /// Observed value writes per second on the last tick.
    pub writes_per_sec: f64,
    /// Whether fault injection is active.
    pub fault: bool,
    /// Whether value updates are frozen.
    pub frozen: bool,
    /// Active churn preset (`steady`, `normal`, `burst`).
    pub churn: String,
}

/// Fault-injection & stats state shared between the tick loop and HTTP server.
pub(crate) struct SharedControl {
    profile: Profile,
    tag_count: usize,
    fault: AtomicBool,
    frozen: AtomicBool,
    churn: AtomicU8,
    writes_total: AtomicU64,
    writes_per_sec_x100: AtomicU64,
    activations: Arc<AtomicU64>,
    changed: Notify,
    pub(crate) export_tags: Vec<ExportTag>,
}

impl SharedControl {
    pub(crate) fn set_fault(&self, on: bool) {
        self.fault.store(on, Ordering::SeqCst);
        self.changed.notify_one();
    }

    pub(crate) fn set_frozen(&self, frozen: bool) {
        self.frozen.store(frozen, Ordering::SeqCst);
    }

    pub(crate) fn set_churn(&self, churn: Churn) {
        self.churn.store(churn.to_u8(), Ordering::SeqCst);
    }

    pub(crate) fn churn(&self) -> Churn {
        Churn::from_u8(self.churn.load(Ordering::SeqCst))
    }

    pub(crate) fn stats(&self) -> ServerStats {
        ServerStats {
            profile: self.profile.as_str().to_string(),
            tag_count: self.tag_count,
            sessions_activated: self.activations.load(Ordering::SeqCst),
            writes_total: self.writes_total.load(Ordering::SeqCst),
            writes_per_sec: self.writes_per_sec_x100.load(Ordering::SeqCst) as f64 / 100.0,
            fault: self.fault.load(Ordering::SeqCst),
            frozen: self.frozen.load(Ordering::SeqCst),
            churn: self.churn().as_str().to_string(),
        }
    }
}

struct TestNodeManagerBuilder {
    namespace: NamespaceMetadata,
}

struct TestNodeManagerImpl {
    namespace: NamespaceMetadata,
}

type TestNodeManager = InMemoryNodeManager<TestNodeManagerImpl>;

impl InMemoryNodeManagerImplBuilder for TestNodeManagerBuilder {
    type Impl = TestNodeManagerImpl;

    fn build(mut self, context: ServerContext, address_space: &mut AddressSpace) -> Self::Impl {
        {
            let mut type_tree = context.type_tree.write();
            self.namespace.namespace_index = type_tree
                .namespaces_mut()
                .add_namespace(&self.namespace.namespace_uri);
        }
        address_space.add_namespace(
            &self.namespace.namespace_uri,
            self.namespace.namespace_index,
        );
        TestNodeManagerImpl {
            namespace: self.namespace,
        }
    }
}

fn is_numeric_variant(value: Option<&Variant>) -> bool {
    let Some(v) = value else {
        return false;
    };
    let scalar = match v.type_id() {
        VariantTypeId::Scalar(s) | VariantTypeId::Array(s, _) => s,
        VariantTypeId::Empty => return false,
    };
    matches!(
        scalar,
        VariantScalarTypeId::SByte
            | VariantScalarTypeId::Byte
            | VariantScalarTypeId::Int16
            | VariantScalarTypeId::UInt16
            | VariantScalarTypeId::Int32
            | VariantScalarTypeId::UInt32
            | VariantScalarTypeId::Int64
            | VariantScalarTypeId::UInt64
            | VariantScalarTypeId::Float
            | VariantScalarTypeId::Double
    )
}

/// Returns true when a monitored item requests a non-None deadband filter.
///
/// `FilterType` is not publicly exported by `async-opcua-server` 0.19.0, so
/// this inspects the derived `Debug` representation of `node.filter()`.
fn has_deadband_filter(item: &CreateMonitoredItem) -> bool {
    let dbg = format!("{:?}", item.filter());
    dbg.contains("Absolute(") || dbg.contains("Percent(")
}

#[async_trait]
impl InMemoryNodeManagerImpl for TestNodeManagerImpl {
    async fn init(&self, _address_space: &mut AddressSpace, _context: ServerContext) {}

    fn name(&self) -> &str {
        "ergousha-test"
    }

    fn namespaces(&self) -> Vec<NamespaceMetadata> {
        vec![self.namespace.clone()]
    }

    async fn create_value_monitored_items(
        &self,
        context: &RequestContext,
        address_space: &RwLock<AddressSpace>,
        items: &mut [&mut &mut CreateMonitoredItem],
    ) {
        let to_read: Vec<&ParsedReadValueId> = items.iter().map(|r| r.item_to_monitor()).collect();
        let values = self
            .read_values(
                context,
                address_space,
                &to_read,
                0.0,
                TimestampsToReturn::Both,
            )
            .await;

        for (value, node) in values.into_iter().zip(items.iter_mut()) {
            if has_deadband_filter(node) && !is_numeric_variant(value.value.as_ref()) {
                node.set_status(StatusCode::BadFilterNotAllowed);
                continue;
            }
            if value.status() != StatusCode::BadAttributeIdInvalid {
                node.set_initial_value(value);
            }
            node.set_status(StatusCode::Good);
        }
    }
}

/// A running test server.
///
/// Dropping it without [`TestServer::stop`] aborts the tasks, which is enough
/// for a test that is failing anyway.
pub struct TestServer {
    options: Options,
    handle: ServerHandle,
    manager: Arc<TestNodeManager>,
    server_task: Option<JoinHandle<()>>,
    tick_task: JoinHandle<()>,
    http_task: Option<JoinHandle<()>>,
    control_port: Option<u16>,
    control: Arc<SharedControl>,
    ns: u16,
}

impl TestServer {
    /// Builds the address space and starts serving.
    ///
    /// Returns once the listener is bound, so a client may connect immediately.
    pub async fn start(options: Options) -> Result<Self> {
        let listener = TcpListener::bind(SocketAddr::new(options.bind, options.port))
            .await
            .with_context(|| format!("binding {}:{}", options.bind, options.port))?;
        let port = listener.local_addr()?.port();
        let options = Options { port, ..options };

        let activations = Arc::new(AtomicU64::new(0));
        let (server, handle) = ServerBuilder::new()
            .application_name("Ergousha OPC UA Test Server")
            .application_uri("urn:ergousha:opcua-test-server")
            .product_uri("urn:ergousha:opcua-test-server")
            .host(options.host())
            .port(port)
            .add_endpoint(
                "none",
                ServerEndpoint::new_none(&options.path, &[ANONYMOUS_USER_TOKEN_ID.to_string()]),
            )
            .discovery_urls(vec![options.path.clone()])
            .create_sample_keypair(false)
            .pki_dir(pki_dir())
            .with_authenticator(Arc::new(CountingAuthenticator {
                inner: DefaultAuthenticator::new(Default::default()),
                activations: Arc::clone(&activations),
            }))
            .with_node_manager(InMemoryNodeManagerBuilder::new(TestNodeManagerBuilder {
                namespace: NamespaceMetadata {
                    namespace_uri: NAMESPACE_URI.to_string(),
                    ..Default::default()
                },
            }))
            .build()
            .map_err(|e| anyhow!("invalid server configuration: {e}"))?;

        let manager = handle
            .node_managers()
            .get_of_type::<TestNodeManager>()
            .ok_or_else(|| anyhow!("test node manager missing"))?;
        let ns = handle
            .get_namespace_index(NAMESPACE_URI)
            .ok_or_else(|| anyhow!("{NAMESPACE_URI} was not registered"))?;

        let perf_list = match options.profile {
            Profile::Contract => Vec::new(),
            Profile::Perf => perf_tags(options.tags),
        };
        let export_tags = match options.profile {
            Profile::Contract => export::from_contract(),
            Profile::Perf => export::from_perf(&perf_list),
        };
        let initial_fault = match options.profile {
            Profile::Contract => options.fault,
            // Perf profile starts healthy unless explicitly faulted so 250-tag
            // benchmarks run with clean Good status by default.
            Profile::Perf => false,
        };

        let control = Arc::new(SharedControl {
            profile: options.profile,
            tag_count: export_tags.len(),
            fault: AtomicBool::new(initial_fault),
            frozen: AtomicBool::new(false),
            churn: AtomicU8::new(options.churn.to_u8()),
            writes_total: AtomicU64::new(0),
            writes_per_sec_x100: AtomicU64::new(0),
            activations,
            changed: Notify::new(),
            export_tags,
        });

        match options.profile {
            Profile::Contract => populate_contract(&manager, ns, initial_fault),
            Profile::Perf => populate_perf(&manager, ns, &perf_list, options.churn, initial_fault),
        }

        let (http_task, control_port) = match options.control_port {
            Some(cp) => {
                let http_listener = TcpListener::bind(SocketAddr::new(options.bind, cp))
                    .await
                    .with_context(|| format!("binding HTTP control {}:{}", options.bind, cp))?;
                let bound = http_listener.local_addr()?.port();
                log::info!(
                    "OPC UA test server HTTP control on http://{}:{bound}",
                    options.host()
                );
                (
                    Some(http::spawn(http_listener, Arc::clone(&control))),
                    Some(bound),
                )
            }
            None => (None, None),
        };

        let server_task = tokio::spawn(async move {
            if let Err(e) = server.run_with(listener).await {
                log::error!("OPC UA test server stopped: {e}");
            }
        });
        let tick_task = match options.profile {
            Profile::Contract => tokio::spawn(tick_loop_contract(
                Arc::clone(&manager),
                handle.clone(),
                Arc::clone(&control),
                ns,
                options.tick,
            )),
            Profile::Perf => tokio::spawn(tick_loop_perf(
                Arc::clone(&manager),
                handle.clone(),
                Arc::clone(&control),
                ns,
                perf_list,
                options.tick,
            )),
        };

        let server = Self {
            options,
            handle,
            manager,
            server_task: Some(server_task),
            tick_task,
            http_task,
            control_port,
            control,
            ns,
        };
        log::info!(
            "OPC UA test server on {} (profile={}, tags={}, namespace {NAMESPACE_URI:?} = ns {ns})",
            server.endpoint(),
            server.options.profile,
            server.control.tag_count
        );
        Ok(server)
    }

    /// `opc.tcp://host:port/path`.
    pub fn endpoint(&self) -> String {
        format!(
            "opc.tcp://{}:{}{}",
            self.options.host(),
            self.options.port,
            self.options.path
        )
    }

    /// The port actually bound.
    pub fn port(&self) -> u16 {
        self.options.port
    }

    /// Bound HTTP control port, when enabled.
    pub fn control_port(&self) -> Option<u16> {
        self.control_port
    }

    /// Index [`NAMESPACE_URI`] landed on.
    pub fn namespace_index(&self) -> u16 {
        self.ns
    }

    /// Sessions activated since this server started.
    pub fn sessions_activated(&self) -> u64 {
        self.control.activations.load(Ordering::SeqCst)
    }

    /// Live stats snapshot.
    pub fn stats(&self) -> ServerStats {
        self.control.stats()
    }

    /// Import-ready tag descriptors for the active profile.
    pub fn export_tags(&self) -> Vec<ExportTag> {
        self.control.export_tags.clone()
    }

    /// Sets or clears the Bad StatusCode on every tag that declares one.
    pub fn set_fault(&self, on: bool) {
        self.control.set_fault(on);
    }

    /// Stops (or resumes) value updates.
    pub fn set_frozen(&self, frozen: bool) {
        self.control.set_frozen(frozen);
    }

    /// Updates the churn preset for [`Profile::Perf`].
    pub fn set_churn(&self, churn: Churn) {
        self.control.set_churn(churn);
    }

    /// Writes one value, as a PLC program would.
    pub fn write(&self, address: &str, value: Variant) -> Result<()> {
        let node = NodeId::new(self.ns, address);
        let dv = data_value(value, StatusCode::Good);
        self.manager
            .set_values(self.handle.subscriptions(), [(&node, None, dv)].into_iter())
            .map_err(|s| anyhow!("writing {address}: {s}"))?;
        self.control.writes_total.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    /// Stops serving and closes every connection.
    pub async fn stop(mut self) -> Options {
        self.shutdown().await;
        log::info!("OPC UA test server on port {} stopped", self.options.port);
        self.options.clone()
    }

    async fn shutdown(&mut self) {
        self.tick_task.abort();
        if let Some(task) = self.http_task.take() {
            task.abort();
        }
        self.handle.cancel();
        if let Some(task) = self.server_task.take() {
            if tokio::time::timeout(Duration::from_secs(5), task)
                .await
                .is_err()
            {
                log::warn!("OPC UA test server did not stop within 5 s");
            }
        }
    }
}

impl Drop for TestServer {
    fn drop(&mut self) {
        self.tick_task.abort();
        if let Some(task) = self.http_task.take() {
            task.abort();
        }
        self.handle.cancel();
        if let Some(task) = self.server_task.take() {
            task.abort();
        }
    }
}

fn pki_dir() -> PathBuf {
    std::env::temp_dir().join("ergousha-opcua-test-server-pki")
}

fn data_value(value: Variant, status: StatusCode) -> DataValue {
    let now = DateTime::now();
    DataValue {
        value: Some(value),
        status: Some(status),
        source_timestamp: Some(now),
        server_timestamp: Some(now),
        ..Default::default()
    }
}

fn populate_contract(manager: &TestNodeManager, ns: u16, fault: bool) {
    let mut space = manager.address_space().write();
    let folder = NodeId::new(ns, "Plant");
    space.add_folder(
        &folder,
        "Plant",
        "Plant",
        &NodeId::from(ObjectId::ObjectsFolder),
    );

    for tag in catalogue::present() {
        let node = NodeId::new(ns, tag.address);
        let mut variable = Variable::new(&node, tag.address, tag.address, (tag.value)(0));
        if let (Some(bad), true) = (tag.bad_status, fault) {
            variable.set_data_value(data_value((tag.value)(0), bad));
        }
        space.add_variables(vec![variable], &folder);
        log::debug!("  ns={ns};s={:<20} {}", tag.address, tag.proves);
    }
    for address in catalogue::missing_addresses() {
        log::debug!("  (not created) {address:<20} -> expected to fail");
    }
}

fn populate_perf(manager: &TestNodeManager, ns: u16, tags: &[PerfTag], churn: Churn, fault: bool) {
    let mut space = manager.address_space().write();
    let plant = NodeId::new(ns, "Plant");
    space.add_folder(
        &plant,
        "Plant",
        "Plant",
        &NodeId::from(ObjectId::ObjectsFolder),
    );

    let fast_folder = NodeId::new(ns, "Fast");
    let med_folder = NodeId::new(ns, "Med");
    let slow_folder = NodeId::new(ns, "Slow");
    space.add_folder(&fast_folder, "Fast", "Fast", &plant);
    space.add_folder(&med_folder, "Med", "Med", &plant);
    space.add_folder(&slow_folder, "Slow", "Slow", &plant);

    let mut fast_vars = Vec::new();
    let mut med_vars = Vec::new();
    let mut slow_vars = Vec::new();

    for tag in tags {
        let node = NodeId::new(ns, tag.address.as_str());
        let initial = tag.value_at(0, churn);
        let mut variable = Variable::new(&node, tag.address.as_str(), tag.label.as_str(), initial);
        if fault && tag.faulty_slot {
            variable.set_data_value(data_value(tag.value_at(0, churn), catalogue::FAULT_STATUS));
        }
        if tag.address.starts_with("Fast.") {
            fast_vars.push(variable);
        } else if tag.address.starts_with("Med.") {
            med_vars.push(variable);
        } else {
            slow_vars.push(variable);
        }
    }
    space.add_variables(fast_vars, &fast_folder);
    space.add_variables(med_vars, &med_folder);
    space.add_variables(slow_vars, &slow_folder);
}

async fn tick_loop_contract(
    manager: Arc<TestNodeManager>,
    handle: ServerHandle,
    control: Arc<SharedControl>,
    ns: u16,
    period: Duration,
) {
    let changing: Vec<(NodeId, Tag)> = catalogue::present()
        .into_iter()
        .filter(|t| t.changes)
        .map(|t| (NodeId::new(ns, t.address), t))
        .collect();
    let faulty: Vec<(NodeId, Tag)> = catalogue::present()
        .into_iter()
        .filter(|t| t.bad_status.is_some())
        .map(|t| (NodeId::new(ns, t.address), t))
        .collect();

    let mut interval = tokio::time::interval(period);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    interval.tick().await;
    let mut tick = 0u64;
    let mut fault = control.fault.load(Ordering::SeqCst);
    let mut last_tick_at = Instant::now();

    loop {
        tokio::select! {
            _ = interval.tick() => {
                if control.frozen.load(Ordering::SeqCst) {
                    continue;
                }
                tick += 1;
                let count = changing.len() as u64;
                let updates = changing
                    .iter()
                    .map(|(node, tag)| (node, None, data_value((tag.value)(tick), StatusCode::Good)));
                if let Err(e) = manager.set_values(handle.subscriptions(), updates) {
                    log::warn!("value update failed: {e}");
                } else {
                    record_writes(&control, count, &mut last_tick_at);
                }
            }
            _ = control.changed.notified() => {
                let now = control.fault.load(Ordering::SeqCst);
                if now == fault {
                    continue;
                }
                fault = now;
                let updates = faulty.iter().map(|(node, tag)| {
                    let dv = match (fault, tag.bad_status) {
                        (true, Some(bad)) => data_value((tag.value)(0), bad),
                        _ => data_value(Variant::Double(FAULT_CLEARED_VALUE), StatusCode::Good),
                    };
                    (node, None, dv)
                });
                if let Err(e) = manager.set_values(handle.subscriptions(), updates) {
                    log::warn!("fault update failed: {e}");
                } else {
                    control.writes_total.fetch_add(faulty.len() as u64, Ordering::Relaxed);
                }
                log::info!("fault {}", if fault { "injected" } else { "cleared" });
            }
        }
    }
}

async fn tick_loop_perf(
    manager: Arc<TestNodeManager>,
    handle: ServerHandle,
    control: Arc<SharedControl>,
    ns: u16,
    tags: Vec<PerfTag>,
    period: Duration,
) {
    let nodes: Vec<(NodeId, PerfTag)> = tags
        .into_iter()
        .map(|t| (NodeId::new(ns, t.address.as_str()), t))
        .collect();
    let faulty: Option<(NodeId, PerfTag)> = nodes.iter().find(|(_, t)| t.faulty_slot).cloned();

    let mut interval = tokio::time::interval(period);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    interval.tick().await;
    let mut tick = 0u64;
    let mut fault = control.fault.load(Ordering::SeqCst);
    let mut last_tick_at = Instant::now();

    loop {
        tokio::select! {
            _ = interval.tick() => {
                if control.frozen.load(Ordering::SeqCst) {
                    continue;
                }
                tick += 1;
                let churn = control.churn();
                let mut count = 0u64;
                let updates = nodes.iter().filter_map(|(node, tag)| {
                    if fault && tag.faulty_slot {
                        return None;
                    }
                    count += 1;
                    Some((node, None, data_value(tag.value_at(tick, churn), StatusCode::Good)))
                });
                if let Err(e) = manager.set_values(handle.subscriptions(), updates) {
                    log::warn!("perf value update failed: {e}");
                } else {
                    record_writes(&control, count, &mut last_tick_at);
                }
            }
            _ = control.changed.notified() => {
                let now = control.fault.load(Ordering::SeqCst);
                if now == fault {
                    continue;
                }
                fault = now;
                if let Some((node, tag)) = &faulty {
                    let dv = if fault {
                        data_value(tag.value_at(tick, control.churn()), catalogue::FAULT_STATUS)
                    } else {
                        data_value(tag.value_at(tick, control.churn()), StatusCode::Good)
                    };
                    if let Err(e) = manager.set_values(handle.subscriptions(), [(node, None, dv)].into_iter()) {
                        log::warn!("perf fault update failed: {e}");
                    } else {
                        control.writes_total.fetch_add(1, Ordering::Relaxed);
                    }
                }
                log::info!("fault {}", if fault { "injected" } else { "cleared" });
            }
        }
    }
}

fn record_writes(control: &SharedControl, count: u64, last_tick_at: &mut Instant) {
    control.writes_total.fetch_add(count, Ordering::Relaxed);
    let now = Instant::now();
    let elapsed_s = now.duration_since(*last_tick_at).as_secs_f64();
    *last_tick_at = now;
    if elapsed_s > 0.0 {
        let rate_x100 = ((count as f64 / elapsed_s) * 100.0) as u64;
        control
            .writes_per_sec_x100
            .store(rate_x100, Ordering::Relaxed);
    }
}

/// The default authenticator, counting anonymous activations.
struct CountingAuthenticator {
    inner: DefaultAuthenticator,
    activations: Arc<AtomicU64>,
}

#[async_trait]
impl AuthManager for CountingAuthenticator {
    async fn authenticate_anonymous_token(&self, endpoint: &ServerEndpoint) -> Result<(), Error> {
        self.inner.authenticate_anonymous_token(endpoint).await?;
        self.activations.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    fn user_token_policies(&self, endpoint: &ServerEndpoint) -> Vec<UserTokenPolicy> {
        self.inner.user_token_policies(endpoint)
    }

    fn effective_user_access_level(
        &self,
        token: &UserToken,
        user_access_level: AccessLevel,
        node_id: &NodeId,
    ) -> AccessLevel {
        self.inner
            .effective_user_access_level(token, user_access_level, node_id)
    }
}

#[cfg(test)]
mod tests {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpStream;

    use super::*;

    async fn http_req(port: u16, req: &str) -> String {
        let mut s = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        s.write_all(req.as_bytes()).await.unwrap();
        let mut out = String::new();
        s.read_to_string(&mut out).await.unwrap();
        out
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn http_control_endpoints_work_for_perf_profile() {
        let server = TestServer::start(Options {
            profile: Profile::Perf,
            tags: 250,
            churn: Churn::Normal,
            control_port: Some(0),
            ..Options::loopback()
        })
        .await
        .unwrap();
        let cp = server.control_port().unwrap();

        let stats = http_req(cp, "GET /stats HTTP/1.1\r\nHost: localhost\r\n\r\n").await;
        assert!(stats.starts_with("HTTP/1.1 200 OK"), "{stats}");
        assert!(stats.contains("\"tag_count\":250"), "{stats}");
        assert!(stats.contains("\"profile\":\"perf\""), "{stats}");

        let fault_body = r#"{"enabled":true}"#;
        let fault = http_req(
            cp,
            &format!(
                "POST /fault HTTP/1.1\r\nHost: localhost\r\nContent-Length: {}\r\n\r\n{fault_body}",
                fault_body.len()
            ),
        )
        .await;
        assert!(fault.contains("\"fault\":true"), "{fault}");

        let freeze_body = r#"{"enabled":true}"#;
        let freeze = http_req(
            cp,
            &format!(
                "POST /freeze HTTP/1.1\r\nHost: localhost\r\nContent-Length: {}\r\n\r\n{freeze_body}",
                freeze_body.len()
            ),
        )
        .await;
        assert!(freeze.contains("\"frozen\":true"), "{freeze}");

        let churn_body = r#"{"preset":"burst"}"#;
        let churn = http_req(
            cp,
            &format!(
                "POST /churn HTTP/1.1\r\nHost: localhost\r\nContent-Length: {}\r\n\r\n{churn_body}",
                churn_body.len()
            ),
        )
        .await;
        assert!(churn.contains("\"churn\":\"burst\""), "{churn}");

        let csv = http_req(
            cp,
            "GET /export-tags?format=csv HTTP/1.1\r\nHost: localhost\r\n\r\n",
        )
        .await;
        let (_, body) = csv.split_once("\r\n\r\n").unwrap();
        assert_eq!(body.lines().count(), 251);

        let json = http_req(
            cp,
            "GET /export-tags?format=json HTTP/1.1\r\nHost: localhost\r\n\r\n",
        )
        .await;
        let (_, body) = json.split_once("\r\n\r\n").unwrap();
        let parsed: serde_json::Value = serde_json::from_str(body).unwrap();
        assert_eq!(parsed.as_array().unwrap().len(), 250);

        server.stop().await;
    }
}
