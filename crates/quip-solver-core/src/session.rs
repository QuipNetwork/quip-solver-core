//! Generic gRPC session loop over a UDS bidi stream.
//!
//! Modeled on `quip-mock-miner`: Hello → Welcome → Configure → Ready, job
//! handling with Reject reasons, Status on Ping/Cancel, clean drain on
//! Shutdown / idle timeout. Backends supply only a [`Sampler`].

use crate::backend::BackendIdentity;
use crate::cli::CommonArgs;
use crate::coefficient::Coefficient;
use crate::display::{energy_units, format_duration_ms, lease_salt_line};
use crate::families::{DeclarationError, FamilyTable};
use crate::job::{
    finalize_result, miner, num_sweeps_from_toml, prepare_job, status_msg, Prepared, SessionLadder,
    SessionTarget, TopologyCache, DEFAULT_NUM_SWEEPS,
};
use crate::lease::{self, Expander, LeaseLink};
use crate::pipeline::{pending_id, send_control, Control, JobSender, PendingJob, PendingParams};
use crate::task::{join_expanders, panic_payload_message};
use crate::{
    CancelToken, NativeTopology, Sampler, StreamJob, StreamOutcome, StreamResult, WarmStreamJob,
};
use base64::engine::general_purpose::STANDARD;
use base64::Engine as _;
use quip_proto::v1::miner_service_client::MinerServiceClient;
use quip_proto::v1::{
    coord_msg, miner_msg, Capabilities, CoefficientEncoding, CoordMsg, FamilySupport, Fatal,
    GeneratorAlgorithm, JobKind, JobRequest, MinerMsg, Ready, SolveOption,
};
use quip_protocol::session::{
    algorithm_name, backend_name, build_hello, check_welcome, ExitCode, SessionConfig, SessionError,
};
use serde::Serialize;
use std::collections::HashMap;
use std::io::Write;
use std::process::ExitCode as StdExitCode;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;
use tokio::sync::{mpsc, watch, Semaphore};
use tonic::transport::{Endpoint, Uri};

mod transport;

/// Failure to open a device / build a sampler, surfaced as `EnvIncompatible`.
#[derive(Debug)]
pub struct OpenError(pub String);

/// A session that ended for a reason with a known exit code, but with no
/// [`SessionError`] to carry it — an unannounced stream close, a transport
/// failure, a coordinator that opened with the wrong message.
///
/// [`map_err_to_exit`] recovers the code by downcasting to this, so these exits
/// stay typed instead of being recognized from the text of a `Display` impl
/// that belongs to another crate.
#[derive(Debug)]
struct SessionExit {
    code: ExitCode,
    detail: String,
}

impl SessionExit {
    fn new(code: ExitCode, detail: impl Into<String>) -> Self {
        Self {
            code,
            detail: detail.into(),
        }
    }
}

impl std::fmt::Display for SessionExit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.detail)
    }
}

impl std::error::Error for SessionExit {}

/// Build the `Fatal` the coordinator gets before the miner disconnects.
///
/// The conformance driver grades on this message, not only on the process exit
/// status: the coordinator has to learn why the session ended from the session,
/// because the miner's exit code is not visible to it.
fn fatal_msg(code: ExitCode, reason: String) -> MinerMsg {
    miner(miner_msg::Msg::Fatal(Fatal {
        #[expect(
            clippy::cast_sign_loss,
            reason = "every ExitCode is a small positive sysexits value; Fatal.exit_code is u32"
        )]
        exit_code: code.as_i32() as u32,
        reason,
        // These are contract/protocol faults, not device faults: restarting the
        // process changes nothing until the configuration or the peer changes.
        restart_required: false,
    }))
}

/// Name of a `CoordMsg` payload, for logs and handshake diagnostics.
fn coord_msg_name(msg: Option<&coord_msg::Msg>) -> &'static str {
    match msg {
        Some(coord_msg::Msg::Welcome(_)) => "Welcome",
        Some(coord_msg::Msg::Configure(_)) => "Configure",
        Some(coord_msg::Msg::Topology(_)) => "Topology",
        Some(coord_msg::Msg::SetTarget(_)) => "SetTarget",
        Some(coord_msg::Msg::Job(_)) => "Job",
        Some(coord_msg::Msg::Cancel(_)) => "Cancel",
        Some(coord_msg::Msg::Ping(_)) => "Ping",
        Some(coord_msg::Msg::GetCapabilities(_)) => "GetCapabilities",
        Some(coord_msg::Msg::Calibrate(_)) => "Calibrate",
        Some(coord_msg::Msg::Shutdown(_)) => "Shutdown",
        None => "unset",
    }
}

/// Build the generic-tier [`Capabilities`] for this identity and width: no
/// `solver_id`, no family list. It is the base message only. What the
/// `--capabilities` flag, Hello and `GetCapabilities` carry is built by
/// [`capabilities_for`], which adds the sampler's declaration.
#[must_use]
pub fn capabilities(id: &BackendIdentity, stream_width: u32) -> Capabilities {
    Capabilities {
        backend: id.backend as i32,
        algorithm: id.algorithm as i32,
        supported_kinds: vec![JobKind::IsingSample as i32, JobKind::IsingGenerate as i32],
        max_nodes: id.max_nodes,
        max_edges: id.max_edges,
        features: id.features.iter().map(|f| (*f).to_owned()).collect(),
        protocol_version: quip_protocol::session::PROTOCOL_VERSION,
        stream_width,
        native_topology_hash: None,
        encodings: vec![CoefficientEncoding::I32 as i32],
        generators: vec![GeneratorAlgorithm::Blake3Chacha8V1 as i32],
        max_degree: id.limits.max_degree,
        max_local_field_milli: id.limits.max_local_field_milli,
        exact_resolution_milli: id.limits.exact_resolution_milli,
        // The base message is the generic tier. `advertised_capabilities` fills
        // fields 17 to 19 and the FAM-58 generator from `Sampler::declaration`.
        solver_id: String::new(),
        generated_families: vec![],
        accepted_families: vec![],
        solve_options: vec![],
    }
}

/// Protobuf JSON view of [`Capabilities`]. Field order matches the message.
///
/// `native_topology_hash` and the three optional model limits are omitted when
/// unset, which is the protobuf JSON mapping. When set,
/// protobuf JSON maps `bytes` to a standard-base64 string, not a number array.
/// An empty `solverId`, an empty family list and an empty `paramsDigests` are
/// omitted the same way (FAM-63).
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct CapabilitiesJson<'a> {
    supported_kinds: Vec<&'a str>,
    max_nodes: u32,
    max_edges: u32,
    features: &'a [String],
    protocol_version: u32,
    stream_width: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    native_topology_hash: Option<String>,
    encodings: Vec<&'static str>,
    generators: Vec<&'static str>,
    backend: &'static str,
    algorithm: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_degree: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_local_field_milli: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    exact_resolution_milli: Option<u32>,
    #[serde(skip_serializing_if = "str::is_empty")]
    solver_id: &'a str,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    generated_families: Vec<FamilySupportJson<'a>>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    accepted_families: Vec<FamilySupportJson<'a>>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    solve_options: Vec<SolveOptionJson<'a>>,
}

/// Protobuf JSON view of a [`SolveOption`].
#[derive(Serialize)]
struct SolveOptionJson<'a> {
    name: &'a str,
    #[serde(rename = "type")]
    kind: &'static str,
}

/// Protobuf JSON view of a [`FamilySupport`].
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct FamilySupportJson<'a> {
    family_id: &'a str,
    #[serde(skip_serializing_if = "<[_]>::is_empty")]
    revisions: &'a [u32],
    /// Standard base64, as protobuf JSON maps `bytes`.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    params_digests: Vec<String>,
}

fn family_support_json(entries: &[FamilySupport]) -> Vec<FamilySupportJson<'_>> {
    entries
        .iter()
        .map(|e| FamilySupportJson {
            family_id: &e.family_id,
            revisions: &e.revisions,
            params_digests: e
                .params_digests
                .iter()
                .map(|d| STANDARD.encode(d))
                .collect(),
        })
        .collect()
}

/// The `Capabilities` this sampler advertises: what `--capabilities` prints
/// and what Hello carries. The `GetCapabilities` reply differs only in a
/// declared `stream_width` of 0 (SPEC section 8). Opens no device.
///
/// # Errors
/// Returns the [`DeclarationError`] of an invalid [`Sampler::declaration`].
pub fn capabilities_for<S: Sampler<C>, C: Coefficient>(
    id: &BackendIdentity,
) -> Result<Capabilities, DeclarationError> {
    let families = validated_families::<S, C>()?;
    Ok(advertised_capabilities::<S, C>(id, &families))
}

/// The validated family table of `S`: its declaration, checked against itself
/// and against [`Sampler::accepts_leases`].
///
/// # Errors
/// Returns the first [`DeclarationError`] of the declaration, or
/// [`DeclarationError::GeneratedWithoutLeases`] when it lists `generated`
/// families on a sampler that declines leases.
fn validated_families<S: Sampler<C>, C: Coefficient>() -> Result<FamilyTable, DeclarationError> {
    let declaration = S::declaration();
    let families = declaration.validate()?;
    if !S::accepts_leases() && !declaration.generated.is_empty() {
        return Err(DeclarationError::GeneratedWithoutLeases);
    }
    Ok(families)
}

/// The `Capabilities` this solver advertises, from the one place both answers
/// come from.
///
/// SPEC section 8: `--capabilities` and the in-session `Capabilities` reply are
/// the same message, so they must carry the same `stream_width`. The flag runs
/// with the device closed, which rules out `Sampler::stream_width(&self)` and
/// is why the advertised width is [`Sampler::declared_stream_width`] — an
/// answer available without an instance. `--capabilities` used to hardcode `1`
/// here while the session reported the live width, so a multi-lane backend gave
/// two different numbers for one message.
fn advertised_capabilities<S: Sampler<C>, C: Coefficient>(
    id: &BackendIdentity,
    families: &FamilyTable,
) -> Capabilities {
    let mut caps = capabilities(id, S::declared_stream_width());
    let own_encoding = match C::WIRE_FORM {
        crate::coefficient::WireForm::Int { encoding, .. }
        | crate::coefficient::WireForm::Float(encoding) => Some(encoding as i32),
        crate::coefficient::WireForm::None => None,
    };
    if let Some(encoding) = own_encoding {
        if !caps.encodings.contains(&encoding) {
            caps.encodings.push(encoding);
        }
    }
    caps.features = advertised_features::<S, C>(id)
        .into_iter()
        .map(str::to_owned)
        .collect();
    families.solver_id().clone_into(&mut caps.solver_id);
    caps.accepted_families = families.accepted().to_vec();
    caps.solve_options = S::solve_options()
        .iter()
        .map(|o| SolveOption {
            name: o.name.to_owned(),
            r#type: o.kind as i32,
        })
        .collect();
    if S::accepts_iqm() {
        caps.supported_kinds.push(JobKind::IqmSample as i32);
    }
    if !S::accepts_leases() {
        // A solver that declines leases expands none, so it lists no
        // generators and no generated families.
        caps.supported_kinds
            .retain(|&kind| kind != JobKind::IsingGenerate as i32);
        caps.generators.clear();
        return caps;
    }
    caps.generated_families = families.generated().to_vec();
    if !caps.generated_families.is_empty() {
        // FAM-58
        caps.generators
            .push(GeneratorAlgorithm::FamilyChacha8V1 as i32);
    }
    caps
}

/// Feature string for a solver that uses `IsingProblem.initial_spins`.
pub const INITIAL_SPINS_FEATURE: &str = "initial-spins";

/// Feature string for a solver that serves the `Calibrate` exchange.
pub const CALIBRATE_FEATURE: &str = "calibrate";

/// The features `Hello` and `Capabilities` carry: the identity's own list, plus
/// [`INITIAL_SPINS_FEATURE`] when [`Sampler::accepts_warm_start`] is true.
/// [`CALIBRATE_FEATURE`] is listed exactly when
/// [`Sampler::accepts_calibrate`] is true. Deriving it from the trait keeps the
/// advertisement and the behaviour from drifting apart.
fn advertised_features<S: Sampler<C>, C: Coefficient>(id: &BackendIdentity) -> Vec<&'static str> {
    let mut features = id.features.to_vec();
    if S::accepts_warm_start() && !features.contains(&INITIAL_SPINS_FEATURE) {
        features.push(INITIAL_SPINS_FEATURE);
    }
    if !S::accepts_calibrate() {
        features.retain(|&f| f != CALIBRATE_FEATURE);
    } else if !features.contains(&CALIBRATE_FEATURE) {
        features.push(CALIBRATE_FEATURE);
    }
    features
}

/// The receiving half matching [`JobSender`], moved into the sampler thread.
enum JobReceiver<C: Coefficient> {
    Plain(mpsc::Receiver<StreamJob<C>>),
    Warm(mpsc::Receiver<WarmStreamJob<C>>),
}

/// The `Capabilities` the in-session reply carries.
///
/// Identical to [`advertised_capabilities`] except for a device-dependent
/// declaration: a backend that declares `0` (width unknown until the device
/// opens) gets the live width filled in, because the session holds the device
/// open. The static `--capabilities` answer keeps the `0`.
fn session_capabilities<S: Sampler<C>, C: Coefficient>(
    id: &BackendIdentity,
    families: &FamilyTable,
    live_width: usize,
) -> Capabilities {
    let mut caps = advertised_capabilities::<S, C>(id, families);
    if caps.stream_width == 0 {
        caps.stream_width = u32::try_from(live_width).unwrap_or(u32::MAX);
    }
    caps
}

/// `caps` with `native_topology_hash` set to the hash of the device's working
/// graph, when the sampler reports one.
fn with_native_hash(mut caps: Capabilities, native: Option<&NativeTopology>) -> Capabilities {
    caps.native_topology_hash = native
        .and_then(NativeTopology::hash)
        .map(|hash| hash.to_vec());
    caps
}

/// Render [`Capabilities`] in the protobuf JSON mapping.
///
/// The generated prost types carry no serde derives, and adding them to
/// `quip-proto` would put a serde dependency in the wire crate for one CLI
/// flag. This view keeps serialization local to the session layer.
fn capabilities_json_from(c: &Capabilities) -> String {
    let view = CapabilitiesJson {
        backend: backend_name(c.backend()),
        algorithm: algorithm_name(c.algorithm()),
        encodings: c
            .encodings
            .iter()
            .filter_map(|&e| CoefficientEncoding::try_from(e).ok())
            .map(|e| e.as_str_name())
            .collect(),
        generators: c
            .generators
            .iter()
            .filter_map(|&g| GeneratorAlgorithm::try_from(g).ok())
            .map(|g| g.as_str_name())
            .collect(),
        supported_kinds: c
            .supported_kinds
            .iter()
            .filter_map(|k| JobKind::try_from(*k).ok())
            .map(|k| k.as_str_name())
            .collect(),
        max_nodes: c.max_nodes,
        max_edges: c.max_edges,
        features: &c.features,
        protocol_version: c.protocol_version,
        stream_width: c.stream_width,
        native_topology_hash: c
            .native_topology_hash
            .as_deref()
            .map(|h| STANDARD.encode(h)),
        max_degree: c.max_degree,
        max_local_field_milli: c.max_local_field_milli,
        exact_resolution_milli: c.exact_resolution_milli,
        solver_id: &c.solver_id,
        generated_families: family_support_json(&c.generated_families),
        accepted_families: family_support_json(&c.accepted_families),
        solve_options: c
            .solve_options
            .iter()
            .map(|o| SolveOptionJson {
                name: &o.name,
                kind: o.r#type().as_str_name(),
            })
            .collect(),
    };
    #[expect(
        clippy::expect_used,
        reason = "CapabilitiesJson is strings and integers; serialization cannot fail"
    )]
    serde_json::to_string(&view).expect("serialize capabilities")
}

fn print_capabilities<S: Sampler<C>, C: Coefficient>(
    id: &BackendIdentity,
    families: &FamilyTable,
) -> ExitCode {
    // The protobuf JSON mapping, so the flag and the session reply agree on
    // field names and on every value. Both answers are built by
    // [`advertised_capabilities`].
    //
    // Routed through `write_and_map` for the same reason `--solve` is:
    // `println!` panics on a closed pipe. Reachability does not depend on the
    // output being large enough to fill the pipe buffer — `--capabilities |
    // false` closes the reader before the write happens, and that panics too.
    let mut line =
        capabilities_json_from(&advertised_capabilities::<S, C>(id, families)).into_bytes();
    line.push(b'\n');
    write_and_map(&mut std::io::stdout(), &line)
}

/// Write `--solve` JSON to `writer` and map the I/O result to an exit code.
///
/// `ErrorKind::BrokenPipe` is not an error: the consumer stopped reading,
/// which is its right. `head` closing the pipe means it got what it asked
/// for. Exiting non-zero would make ordinary shell pipelines report
/// spurious failures. Normal Unix tools die silently on SIGPIPE. Rust
/// suppresses SIGPIPE and surfaces EPIPE instead, and restoring the default
/// handler needs `unsafe`, which this workspace denies.
fn write_and_map<W: Write>(writer: &mut W, bytes: &[u8]) -> ExitCode {
    match writer.write_all(bytes) {
        Ok(()) => ExitCode::Clean,
        Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => ExitCode::Clean,
        Err(_) => ExitCode::InternalFatal,
    }
}

/// Emit a miner progress line every N completed jobs (v0.2 `mine_work_item`
/// parity).
const PROGRESS_LOG_INTERVAL: u64 = 10;

/// Depth of the read loop's queue to the outbound writer task.
///
/// Carries only control replies — `Ready`, `JobRequest`, `Status`, and
/// prepare-time `Reject`s — which are small and, apart from a burst of rejects
/// from a malformed job run, rare. Sized so the read loop never waits on it in
/// practice while still bounding memory if the peer stops reading entirely.
const CTRL_CHANNEL_DEPTH: usize = 256;

/// How many results the outbound writer handles back-to-back before it serves
/// the control queue.
///
/// The writer prefers results so a busy sampler never backs up, but that
/// preference must not become starvation: a coordinator that sends `Cancel` and
/// waits for the `Status` ack, or `Ping` and waits for the reply, is entitled
/// to an answer while the miner is at full tilt. Eight bounds the wait to a few
/// results while still amortizing the check.
const RESULT_BATCH: u32 = 8;

/// How often to send an HTTP/2 PING on an otherwise quiet session.
///
/// A miner grinding one hard nonce sends nothing for minutes at a time, so the
/// PINGs have to keep going while idle (`keep_alive_while_idle`) or the exact
/// case they exist for is the case they skip.
const KEEPALIVE_INTERVAL: Duration = Duration::from_secs(20);

/// How long to wait for a PING ack before treating the coordinator as gone.
const KEEPALIVE_TIMEOUT: Duration = Duration::from_secs(20);

/// How often to re-check whether the sampler worker has finished, while waiting
/// out the shutdown grace window.
const SAMPLER_JOIN_POLL: Duration = Duration::from_millis(20);

/// How long a new lease waits for finished lease threads to exit before the
/// session calls them stuck. A lease refunds its credit just before its
/// thread returns, so the next lease can arrive while that thread still runs.
const LEASE_RETIRE_GRACE: Duration = Duration::from_secs(1);

/// Join every finished lease thread. Returns the message of a thread that
/// panicked, if any did.
fn reap_lease_threads(threads: &mut Vec<std::thread::JoinHandle<()>>) -> Option<String> {
    let mut failure = None;
    while let Some(index) = threads
        .iter()
        .position(std::thread::JoinHandle::is_finished)
    {
        if let Err(panic) = threads.swap_remove(index).join() {
            failure = Some(format!(
                "lease thread panicked: {}",
                panic_payload_message(&*panic)
            ));
        }
    }
    failure
}

fn wire_job_id(id: &[u8]) -> Vec<u8> {
    match id.split_first() {
        Some((0, wire)) => wire.to_vec(),
        Some((1, wire)) => wire
            .get(..wire.len().saturating_sub(8))
            .unwrap_or_default()
            .to_vec(),
        _ => Vec::new(),
    }
}

/// Render the leading bytes of a job id for logs.
///
/// Job ids are opaque and long. Eight bytes is enough to correlate a completion
/// with its dispatch in a coordinator log without wrapping the line.
fn short_job_id(job_id: &[u8]) -> String {
    use std::fmt::Write as _;
    let mut s = String::with_capacity(18);
    for b in job_id.iter().take(8) {
        let _ = write!(s, "{b:02x}");
    }
    if job_id.len() > 8 {
        s.push_str("..");
    }
    s
}

#[expect(
    clippy::cast_precision_loss,
    reason = "job count and elapsed seconds are small; the f64 rate is display-only"
)]
fn log_progress(
    backend: &str,
    jobs_done: u64,
    elapsed: Duration,
    best_energy_milli: i64,
    pending: Option<&PendingJob<LeaseLink>>,
) {
    let secs = elapsed.as_secs_f64();
    let rate = if secs > 0.0 {
        jobs_done as f64 / secs
    } else {
        0.0
    };
    let best = if best_energy_milli == i64::MAX {
        "n/a".to_owned()
    } else {
        energy_units(best_energy_milli).to_string()
    };
    let (reads, sweeps) = pending.map_or((0, 0), |p| (p.num_reads, p.num_sweeps));
    let requirement = format_requirement(pending);
    tracing::info!(
        "[quip-solver-{backend}] progress: {jobs_done} jobs | {rate:.1} jobs/s | reads={reads} sweeps={sweeps} | best={best} | {requirement}"
    );
}

/// Requirement text shared by the progress line.
///
/// The per-attempt line no longer carries this. Sampling parameters stay
/// constant for a round, so the progress interval is enough.
fn format_requirement(pending: Option<&PendingJob<LeaseLink>>) -> String {
    match pending.and_then(|p| p.max_energy_milli) {
        Some(max) => format!(
            "requires energy<={}, solutions>={}",
            energy_units(max),
            pending.map_or(0, |p| p.min_solutions)
        ),
        None => "no target set".to_owned(),
    }
}

/// Log one finished attempt, mirroring the v0.2.1 miner's per-attempt line.
///
/// Every terminal outcome is logged, not only the ones that clear the target.
/// A miner that is working correctly but not winning looks identical to a
/// wedged one unless the losing attempts are visible, which is the gap this
/// closes: the only per-job signal before this was [`log_progress`], and it
/// fires once per ten jobs, so a miner taking minutes per job showed nothing
/// for the better part of an hour.
///
/// `pending` is `None` when the writer sees a result for a job the read loop
/// never recorded. That is not reachable through the normal path, so the line
/// still goes out, with the parameters and elapsed time reported as unknown.
fn log_attempt(backend: &str, sr: &StreamResult, pending: Option<&PendingJob<LeaseLink>>) {
    let job = short_job_id(&sr.job_id);
    #[expect(
        clippy::cast_possible_truncation,
        reason = "attempt wall time in ms fits u64 for any realistic job"
    )]
    let elapsed_ms = pending.map_or(0, |p| p.started.elapsed().as_millis() as u64);
    let device_ms = sr.device_access_time_us / 1000;
    let wall = format_duration_ms(elapsed_ms);
    let device = format_duration_ms(device_ms);

    match &sr.outcome {
        StreamOutcome::Completed(Ok(samples)) => {
            let best = samples.iter().map(|r| r.energy_milli).min();
            // Solutions at or below the session threshold: the count the
            // coordinator scores the attempt on. Without a target none of them
            // qualify yet, so report the raw sample count instead.
            let valid = match pending.and_then(|p| p.max_energy_milli) {
                Some(max) => samples.iter().filter(|r| r.energy_milli <= max).count(),
                None => samples.len(),
            };
            tracing::info!(
                "[quip-solver-{backend}] attempt {job}: energy {}, valid {valid}/{} \
                 | {wall} wall, {device} device",
                best.map_or_else(|| "n/a".to_owned(), |e| energy_units(e).to_string()),
                samples.len(),
            );
        }
        StreamOutcome::Completed(Err(err)) => {
            tracing::warn!("[quip-solver-{backend}] attempt {job}: rejected {err} | {wall} wall",);
        }
        // Expected on every reseed, so this is not a degraded condition.
        StreamOutcome::Cancelled => {
            tracing::debug!("[quip-solver-{backend}] attempt {job}: cancelled after {wall}");
        }
    }
}

/// What the outbound writer shares with the read loop, gathered so the writer
/// takes a handful of arguments instead of a list nobody can read.
struct WriterContext {
    aborted: Arc<AtomicBool>,
    /// Prepare-time parameters per job, removed as each one finalizes.
    pending: PendingParams<LeaseLink>,
    /// Completed plain jobs plus sampled lease salts, published in `Status`.
    jobs_done: Arc<AtomicU64>,
    /// Set when the writer sends `Fatal` for an unrecoverable device.
    device_faulted: Arc<AtomicBool>,
    /// Cancellation watermark, re-checked here so no `Result` for an abandoned
    /// generation reaches the wire.
    cancel: CancelToken,
    /// Lease close deadline, re-checked when each result reaches the writer.
    shutdown: watch::Receiver<Option<lease::ShutdownDeadlines>>,
    /// Backend name for the log lines.
    backend: &'static str,
}

/// Send every control reply already queued, without waiting for more.
///
/// Returns `false` when the outbound channel closed and the writer must stop.
/// Clears `ctrl_open` when the read loop is gone, which is what stops the
/// caller's `select!` from spinning on a closed receiver.
async fn drain_queued_ctrl(
    tx: &mpsc::Sender<MinerMsg>,
    ctrl_rx: &mut mpsc::Receiver<Control>,
    ctrl_open: &mut bool,
    cancel: &CancelToken,
) -> bool {
    while *ctrl_open {
        match ctrl_rx.try_recv() {
            Ok(msg) => {
                if !send_control(tx, msg, cancel).await {
                    return false;
                }
            }
            Err(mpsc::error::TryRecvError::Empty) => break,
            Err(mpsc::error::TryRecvError::Disconnected) => *ctrl_open = false,
        }
    }
    true
}

fn rescore_result(sr: &mut StreamResult, entry: Option<&PendingJob<LeaseLink>>, required: bool) {
    if !required {
        return;
    }
    if let StreamOutcome::Completed(Ok(reads)) = &mut sr.outcome {
        if let Some(original) = entry.and_then(|job| job.exact_energy.as_ref()) {
            original.rescore(reads);
        } else {
            sr.outcome = StreamOutcome::Completed(Err(crate::SampleError::DeviceFault(
                "completed lossy job has no original coefficients".into(),
            )));
        }
    }
}

/// Add a family lease salt's instance offset to each read (FAM-33, D4-A).
/// FAM-37 bounds keep the sampled energy below 2^57 and the offset at most
/// 2^56, so the sum never saturates on a valid instance.
fn add_offset(sr: &mut StreamResult, entry: Option<&PendingJob<LeaseLink>>) {
    let Some(job) = entry.filter(|job| job.lease.is_some()) else {
        return;
    };
    if let StreamOutcome::Completed(Ok(reads)) = &mut sr.outcome {
        for read in reads {
            read.energy_milli = read.energy_milli.saturating_add(job.offset_milli);
        }
    }
}

/// Outbound half of a session.
///
/// Reading the inbound stream and writing to the outbound one must not live in
/// the same task. A `tx.send().await` blocks once the outbound channel fills,
/// which happens whenever the coordinator is slow to read — and if that await
/// sits in the same loop as `inbound.message()`, the miner stops reading jobs
/// precisely because it is busy returning results. The coordinator,
/// symmetrically blocked writing jobs, then stops reading results, and both
/// peers park forever. This was reproducible: a 480-credit grant (~89 MB of
/// inline h/J in flight) deadlocked the session within three dispatches.
///
/// So the read loop hands outbound traffic here and never awaits the wire
/// itself. Results (large) arrive on `res_rx` straight from the sampler;
/// control replies (small, rare) arrive on `ctrl_rx` from the read loop.
///
/// After Hello, this task is the only sender on the outbound channel.
/// `run_session` keeps its own `Sender` so the stream stays open until the
/// shutdown path drops it. Returning here after `Fatal` therefore does not
/// close the stream; `run_session` watches this task's `JoinHandle`.
///
/// Returns once both inputs are finished, after sending `Fatal` for a device
/// fault, or as soon as the outbound channel closes.
#[expect(
    clippy::too_many_lines,
    reason = "keep cancellation, scoring, logging, and reply ordering in one writer loop"
)]
async fn outbound_writer<C: Coefficient>(
    tx: mpsc::Sender<MinerMsg>,
    mut res_rx: mpsc::Receiver<StreamResult>,
    mut ctrl_rx: mpsc::Receiver<Control>,
    ctx: WriterContext,
) {
    let WriterContext {
        pending,
        jobs_done,
        device_faulted,
        cancel,
        shutdown,
        backend,
        aborted,
    } = ctx;
    // Progress logging (mirrors v0.2 mine_work_item's every-N-attempts line).
    let session_start = std::time::Instant::now();
    let mut best_energy_milli: i64 = i64::MAX;
    let mut done: u64 = 0;
    // Disables the control branch once the read loop is gone. A closed
    // `ctrl_rx` completes `recv()` with `None` immediately and forever, so
    // leaving the branch enabled turns this `select!` into a hot spin for the
    // whole shutdown drain — the stretch between `drop(ctrl_tx)` and the sampler
    // releasing `res_tx`, which lasts as long as the last in-flight job. Results
    // still drain: the branch that stays enabled is the one that waits properly.
    let mut ctrl_open = true;
    // Results handled back-to-back since the control queue was last served.
    let mut result_streak: u32 = 0;
    loop {
        // `biased` alone starves the control branch: a sampler that keeps the
        // result queue non-empty means the first arm is always ready, so Cancel
        // acks, Ping replies, and Capabilities wait for a lull that a busy
        // miner never has. Serve whatever control replies are already queued
        // after every RESULT_BATCH results, which bounds their wait without
        // giving up the result-first ordering that keeps the sampler unblocked.
        if result_streak >= RESULT_BATCH {
            result_streak = 0;
            if !drain_queued_ctrl(&tx, &mut ctrl_rx, &mut ctrl_open, &cancel).await {
                return;
            }
            // Same end-of-session test as the control branch below: the read
            // loop is gone and the sampler has released its sender.
            if !ctrl_open && res_rx.is_closed() {
                return;
            }
        }
        tokio::select! {
            biased;
            // Drain completed results first so a busy sampler never backs up.
            Some(mut sr) = res_rx.recv() => {
                result_streak = result_streak.saturating_add(1);
                let entry = {
                    let mut p = match pending.lock() {
                        Ok(p) => p,
                        // Recoverable: the map is a plain HashMap, so a panic
                        // elsewhere cannot have left it half-updated. Logged
                        // because a poisoned lock means some task panicked.
                        Err(poisoned) => {
                            tracing::error!(
                                "pending-job map was poisoned by a panicking task; recovering it"
                            );
                            poisoned.into_inner()
                        }
                    };
                    p.remove(&sr.job_id)
                };
                sr.job_id = wire_job_id(&sr.job_id);
                let (reads, sweeps) = entry
                    .as_ref()
                    .map_or((0, 0), |e| (e.num_reads, e.num_sweeps));
                // Defence in depth for SPEC section 5. `sample_stream` already
                // re-checks the watermark, but a backend that overrides it may
                // only check at dequeue, and a Result for an abandoned
                // generation must not reach the wire. Errors are left alone: a
                // device fault is about the device, not the job.
                let stopped = entry.as_ref().is_some_and(|e| {
                    cancel.is_cancelled(e.watermark)
                        || e.lease.as_ref().is_some_and(|link| {
                            link.state.expired()
                                || aborted.load(Ordering::Relaxed)
                                || shutdown.borrow().is_some_and(|deadlines| {
                                    tokio::time::Instant::now() >= deadlines.close
                                })
                        })
                });
                let mut sr = match sr.outcome {
                    StreamOutcome::Completed(Ok(_)) if stopped =>
                    {
                        tracing::debug!(
                            "[quip-solver-{backend}] dropping a late Result for cancelled job {}",
                            short_job_id(&sr.job_id),
                        );
                        StreamResult { outcome: StreamOutcome::Cancelled, ..sr }
                    }
                    _ => sr,
                };
                rescore_result(&mut sr, entry.as_ref(), entry.as_ref().map_or(!C::EXACT, |job| job.exact_energy.is_some()));
                add_offset(&mut sr, entry.as_ref());
                if let Some(link) = entry.as_ref().and_then(|e| e.lease.as_ref()) {
                    if let StreamOutcome::Completed(Err(error)) = &sr.outcome {
                        if error.is_fatal() {
                            aborted.store(true, Ordering::Relaxed);
                            device_faulted.store(true, Ordering::Relaxed);
                            let _ = tx.send(miner(miner_msg::Msg::Fatal(Fatal {
                                exit_code: ExitCode::InternalFatal as u32,
                                reason: error.to_string(),
                                restart_required: true,
                            }))).await;
                            return;
                        }
                        tracing::warn!(%error, "lease salt failed");
                    }
                    if let StreamOutcome::Completed(Ok(samples)) = &sr.outcome {
                        #[expect(
                            clippy::cast_possible_truncation,
                            reason = "salt wall time in ms fits u64 for any realistic job"
                        )]
                        let wall_ms = entry.as_ref().map_or(0, |e| e.started.elapsed().as_millis() as u64);
                        tracing::debug!(
                            "{}",
                            lease_salt_line(
                                backend,
                                &short_job_id(&sr.job_id),
                                link.index,
                                samples.iter().map(|r| r.energy_milli).min(),
                                samples.len(),
                                reads,
                                sweeps,
                                wall_ms,
                                sr.device_access_time_us / 1000,
                            )
                        );
                    }
                    let reply = lease::handle_result(link, sr, reads, sweeps);
                    if let Some(reply) = reply {
                        if tx.send(reply).await.is_err() {
                            return;
                        }
                    }
                    if lease::finish_result(link, &tx, &cancel).await.is_err() {
                        return;
                    }
                    continue;
                }
                // A Cancelled job neither advances progress nor updates
                // best energy; finalize_result just refunds its credit.
                let completed = matches!(sr.outcome, StreamOutcome::Completed(_));
                if let StreamOutcome::Completed(Ok(samples)) = &sr.outcome {
                    if let Some(e) = samples.iter().map(|r| r.energy_milli).min() {
                        best_energy_milli = best_energy_milli.min(e);
                    }
                }
                log_attempt(backend, &sr, entry.as_ref());
                let before = done;
                for reply in finalize_result(sr, reads, sweeps, &mut done) {
                    let fatal = matches!(reply.msg, Some(miner_msg::Msg::Fatal(_)));
                    if tx.send(reply).await.is_err() {
                        return;
                    }
                    if fatal {
                        // The device will not recover without a restart. Stop
                        // now rather than keep accepting jobs it cannot serve.
                        device_faulted.store(true, Ordering::Relaxed);
                        aborted.store(true, Ordering::Relaxed);
                        return;
                    }
                }
                // Lease salts add to the same counter, so add rather than overwrite.
                let _ = jobs_done.fetch_add(done - before, Ordering::Relaxed);
                if completed && done > 0 && done.is_multiple_of(PROGRESS_LOG_INTERVAL) {
                    log_progress(
                        backend,
                        done,
                        session_start.elapsed(),
                        best_energy_milli,
                        entry.as_ref(),
                    );
                }
            }
            ctrl = ctrl_rx.recv(), if ctrl_open => {
                result_streak = 0;
                if let Some(msg) = ctrl {
                    if !send_control(&tx, msg, &cancel).await {
                        return;
                    }
                } else {
                    // Read loop is gone. Finish if the sampler has already
                    // drained too, otherwise keep draining results with this
                    // branch switched off.
                    ctrl_open = false;
                    if res_rx.is_closed() {
                        return;
                    }
                }
            }
            else => return,
        }
    }
}

/// Leases close this long before the grace deadline, so their summaries reach
/// the writer while it can still flush them.
fn summary_margin(grace: Duration) -> Duration {
    (grace / 4).min(Duration::from_millis(250))
}

async fn run_session<S: Sampler<C>, C: Coefficient>(
    uri: &str,
    miner_id: &str,
    id: &BackendIdentity,
    families: &FamilyTable,
    sampler: Arc<S>,
    sweeps_per_beta: Option<usize>,
) -> Result<(), Box<dyn std::error::Error>> {
    // Resolve token before any network I/O so a missing QUIP_SESSION_TOKEN
    // always maps to exit 77 (never InternalFatal from a connect failure).
    let native = sampler.native_topology();
    let hello = build_hello(
        miner_id,
        with_native_hash(
            advertised_capabilities::<S, C>(id, families),
            native.as_ref(),
        ),
    )?;

    let (tx, rx) = mpsc::channel::<MinerMsg>(16);
    let (transport, outbound, sockets) = transport::TransportClose::new(rx);
    let path = uri.strip_prefix("unix://").unwrap_or(uri).to_string();
    let channel = Endpoint::try_from("http://[::]:50051")? // dummy authority for UDS
        // The keepalive the read loop's comment below assumes. It has to be
        // configured to exist: tonic's defaults leave HTTP/2 PINGs off, so a
        // coordinator that vanished without closing the socket left this session
        // parked in `inbound.message()` indefinitely, with no application-level
        // timeout to catch it by design.
        //
        // Scope, stated so the claim is not overread a second time: PINGs are
        // answered by the peer's HTTP/2 layer, not its application. This detects
        // a peer that is *gone*. It does nothing for a peer that is alive but
        // has stopped reading — that is a flow-control stall, and it needs
        // different tools.
        .http2_keep_alive_interval(KEEPALIVE_INTERVAL)
        .keep_alive_timeout(KEEPALIVE_TIMEOUT)
        .keep_alive_while_idle(true)
        .connect_with_connector(tower::service_fn(move |_: Uri| {
            let p = path.clone();
            let sockets = sockets.clone();
            async move {
                let s = tokio::net::UnixStream::connect(p).await?;
                Ok::<_, std::io::Error>(hyper_util::rt::TokioIo::new(sockets.wrap(s)))
            }
        }))
        .await?;
    let mut client = MinerServiceClient::new(channel);

    tx.send(miner(miner_msg::Msg::Hello(hello))).await?;

    let inbound = client.session(outbound).await?.into_inner();
    let mut shutdown_deadline = None;
    let result = run_connected_session(
        inbound,
        tx,
        miner_id,
        id,
        families,
        sampler,
        native.as_ref(),
        sweeps_per_beta,
        &mut shutdown_deadline,
    )
    .await;
    // The writer, the sampler, and the inbound drain are done, but Hyper's
    // connection task may still hold the final request frames. `run_code`
    // drops the runtime when this returns, which used to kill that task with
    // the frames unwritten. Dropping the last channel handle lets tonic drop
    // Hyper's request sender, so the connection closes once the request ends.
    drop(client);
    match shutdown_deadline {
        Some(deadline) => transport.finish(result, deadline).await,
        // The session failed before shutdown began, so it has no deadline to
        // wait within and its error already decides the exit code.
        None => result,
    }
}

#[expect(
    clippy::too_many_lines,
    clippy::too_many_arguments,
    reason = "single bidi session select-loop; splitting would obscure the control flow, \
              and the shutdown deadline it reports back is the ninth argument"
)]
async fn run_connected_session<S: Sampler<C>, C: Coefficient>(
    mut inbound: impl tokio_stream::Stream<Item = Result<CoordMsg, tonic::Status>> + Unpin,
    tx: mpsc::Sender<MinerMsg>,
    miner_id: &str,
    id: &BackendIdentity,
    families: &FamilyTable,
    sampler: Arc<S>,
    native: Option<&NativeTopology>,
    sweeps_per_beta: Option<usize>,
    // Set to the shutdown grace deadline once shutdown begins. The caller
    // waits for the transport to close within the same deadline.
    shutdown_deadline: &mut Option<tokio::time::Instant>,
) -> Result<(), Box<dyn std::error::Error>> {
    use tokio_stream::StreamExt as _;

    // Streaming sampler on a blocking thread: it pulls StreamJobs and emits
    // StreamResults in completion order, keeping `stream_width` models in flight.
    let width = sampler.stream_width().max(1);
    // The advertised width comes from `declared_stream_width` so `--capabilities`
    // can answer with the device closed. A backend that overrides only the live
    // one advertises a number its sampler contradicts, which is a misdeclaration
    // the operator has to fix in the backend. Declaring 0 is the honest opt-out
    // for a width that is a property of the opened device: no static answer
    // exists, so nothing is misdeclared, and the in-session reply carries the
    // live width instead.
    if S::declared_stream_width() == 0 {
        tracing::debug!(live = width, "device-dependent stream width resolved");
    } else if usize::try_from(S::declared_stream_width()) != Ok(width) {
        tracing::error!(
            declared = S::declared_stream_width(),
            live = width,
            "Sampler::declared_stream_width disagrees with Sampler::stream_width; \
             the advertised Capabilities carry the declared value"
        );
    }
    // Prefetch a full extra batch beyond the active set: the backend keeps each
    // stream lane's NEXT slot pre-loaded so a completed slot rotates into a
    // ready one with no idle gap while it is downloaded and refilled (the
    // 3-slot pipeline in quip-solver-cuda). Without this look-ahead the lane
    // stalls every cycle waiting for the next job to arrive over the wire.
    let prefetch = width.saturating_mul(2);
    let cap = prefetch.max(8);
    // Lease salts get the same look-ahead: one running and one NEXT per lane.
    // Bounded to `width`, they fill only the first half of the lanes (the
    // backend loads an ACTIVE and a NEXT job lane by lane) and leave the rest
    // idle: on an RTX 2070 that cut msa from 7.90 jobs/s to 4.64 salts/s.
    let lease_depth = prefetch;
    // Credited jobs occupy at most cap slots. The lease semaphore bounds salts
    // to lease_depth additional slots, so accepting a credited job never blocks.
    let (job_tx, job_rx) = if S::accepts_warm_start() || S::accepts_family_metadata() {
        let (tx, rx) = mpsc::channel::<WarmStreamJob<C>>(cap + lease_depth);
        (JobSender::Warm(tx), JobReceiver::Warm(rx))
    } else {
        let (tx, rx) = mpsc::channel::<StreamJob<C>>(cap + lease_depth);
        (JobSender::Plain(tx), JobReceiver::Plain(rx))
    };
    let (res_tx, res_rx) = mpsc::channel::<StreamResult>(cap);
    // Control-plane cancellation watermark: bumped here on `Cancel`, read by the
    // sampler thread to skip/abort jobs from generations the coordinator
    // abandoned on reseed.
    let cancel = CancelToken::default();
    let sampler_thread = {
        let s = Arc::clone(&sampler);
        let cancel = cancel.clone();
        // Named, because this is the thread anyone diagnosing a stalled miner
        // needs to find first. An unnamed thread inherits the process name, and
        // in a live stall this one sat among three other threads all reporting
        // `quip-cuda-sa` in `top -H`, identifiable only by elimination. Held to
        // 15 bytes, which is what Linux stores in `/proc/<pid>/task/*/comm`.
        std::thread::Builder::new()
            .name("quip-sampler".to_owned())
            .spawn(move || match job_rx {
                JobReceiver::Plain(rx) => s.sample_stream(rx, res_tx, cancel),
                JobReceiver::Warm(rx) => s.sample_stream_warm(rx, res_tx, cancel),
            })?
    };

    let mut grace_ms: u64 = 5000;
    let mut num_sweeps = DEFAULT_NUM_SWEEPS;
    // Ladder defaults from `Configure`; the solver's own until one arrives.
    let mut ladder = SessionLadder::default();
    let mut topology: Option<TopologyCache> = None;
    let (target_tx, target_rx) = watch::channel::<Option<SessionTarget>>(None);
    let mut lease_topology = None;
    let slots = Arc::new(Semaphore::new(lease_depth));
    let (shutdown_tx, shutdown_rx) = watch::channel(None);
    let aborted = Arc::new(AtomicBool::new(false));
    let mut expanders = tokio::task::JoinSet::new();
    // IQM jobs run apart from the Ising pipeline, at most `width` at once, and
    // are joined at shutdown against the grace deadline.
    let mut iqm_tasks = tokio::task::JoinSet::new();
    let iqm_permits = Arc::new(Semaphore::new(width));
    // `Calibrate` answers run apart from the read loop, so `Ping` and
    // `Shutdown` stay live, and are joined at shutdown like IQM jobs. One
    // permit: calibrations of one solver run one at a time.
    let mut calibrate_tasks = tokio::task::JoinSet::new();
    let calibrate_permits = Arc::new(Semaphore::new(1));
    // The latest `Topology` as sent, for the calibrate hook.
    let mut last_topology: Option<Arc<quip_proto::v1::Topology>> = None;
    let mut lease_threads: Vec<std::thread::JoinHandle<()>> = Vec::new();
    let mut shutdown_requested = false;
    let mut credit_window = cap;
    // job_id → (num_reads, num_sweeps) resolved at prepare, for the result meta.
    // Shared: the read loop inserts at prepare, the writer task removes at
    // finalize. The lock is never held across an await.
    let pending: PendingParams<LeaseLink> = Arc::new(StdMutex::new(HashMap::new()));
    // Published by the writer, read here for `Status.jobs_done`.
    let jobs_done = Arc::new(AtomicU64::new(0));

    let (ctrl_tx, ctrl_rx) = mpsc::channel::<Control>(CTRL_CHANNEL_DEPTH);
    let device_faulted = Arc::new(AtomicBool::new(false));
    let mut writer = tokio::spawn(outbound_writer::<C>(
        tx.clone(),
        res_rx,
        ctrl_rx,
        WriterContext {
            aborted: Arc::clone(&aborted),
            pending: Arc::clone(&pending),
            jobs_done: Arc::clone(&jobs_done),
            device_faulted: Arc::clone(&device_faulted),
            cancel: cancel.clone(),
            shutdown: shutdown_rx.clone(),
            backend: backend_name(id.backend),
        },
    ));
    // Set when the `select!` below polls `writer` to completion. A
    // `JoinHandle` must be joined exactly once: awaiting it again panics.
    let mut writer_joined = false;
    // Why the session ended badly, when it did. Recorded rather than returned
    // on the spot: every early return here would skip the shutdown path below,
    // which is what flushes the outbound half and — the part that is not
    // cosmetic — joins the sampler worker before this function returns.
    let mut writer_failure: Option<String> = None;
    let mut handshake_error: Option<SessionError> = None;
    let mut protocol_failure: Option<SessionExit> = None;
    // `Welcome` is the first message of a session. Until it arrives, nothing
    // has agreed on a protocol version.
    let mut welcome_seen = false;
    // Set by the first `Configure`, the one that starts the session.
    let mut configured = false;

    loop {
        // Read loop: owns the inbound stream and nothing else. Every outbound
        // message goes through `ctrl_tx` so this loop cannot be blocked by a
        // slow or backed-up peer.
        //
        // No wall-clock idle timeout: a miner grinding a hard nonce for
        // minutes-to-hours legitimately receives nothing from the
        // coordinator meanwhile — it is busy, not dead. Liveness of a
        // truly-gone peer surfaces here as a closed stream (`Ok(None)`) or
        // a transport error (`Err`); dead-peer detection over the network
        // belongs to HTTP/2 keepalive, not an application quiet-period.
        //
        // Also watch the writer. On a device fault it sends `Fatal` and
        // returns while this loop would otherwise sit in `inbound.message()`
        // until the coordinator sent `Shutdown` or closed. `biased` plus
        // writer-first means a completed writer wins when both are ready,
        // so an already-buffered later job is not dispatched after `Fatal`.
        // In the normal path the writer outlives this loop (`res_rx` and
        // `ctrl_rx` stay open until we drop them below), so it cannot win.
        let msg = tokio::select! {
            biased;
            join = &mut writer => {
                writer_joined = true;
                // A panicking writer used to be discarded here, so a miner
                // whose outbound half died mid-session still exited 0 and the
                // supervisor saw a clean stop.
                if let Err(e) = join {
                    writer_failure = Some(join_error_message(e));
                }
                break;
            }
            joined = expanders.join_next(), if !expanders.is_empty() => {
                if let Some(Err(error)) = joined {
                    writer_failure = Some(format!("lease expander failed: {error}"));
                    break;
                }
                continue;
            }
            joined = iqm_tasks.join_next(), if !iqm_tasks.is_empty() => {
                if let Some(Err(error)) = joined {
                    writer_failure = Some(format!("IQM job task failed: {error}"));
                    break;
                }
                // An IQM job that hit a device fault has sent `Fatal`; stop
                // reading jobs the device cannot serve.
                if device_faulted.load(Ordering::Relaxed) {
                    break;
                }
                continue;
            }
            joined = calibrate_tasks.join_next(), if !calibrate_tasks.is_empty() => {
                if let Some(Err(error)) = joined {
                    writer_failure = Some(format!("calibrate task failed: {error}"));
                    break;
                }
                continue;
            }
            msg = inbound.next() => msg.transpose(),
        };
        {
            let cm: CoordMsg = match msg {
                Ok(Some(cm)) => cm,
                Ok(None) => {
                    // A close is only clean when `Shutdown` asked for it, and
                    // that arm breaks the loop itself, so reaching here always
                    // means the coordinator hung up unannounced. Before
                    // `Welcome` that is how a rejected session token looks from
                    // this side: the coordinator reads the `Hello` and drops
                    // the stream instead of answering.
                    protocol_failure = Some(if welcome_seen {
                        SessionExit::new(
                            ExitCode::InternalFatal,
                            "coordinator closed the session stream without Shutdown",
                        )
                    } else {
                        SessionExit::new(
                            ExitCode::TokenRejected,
                            "coordinator closed the session stream before Welcome; \
                             the session token was rejected",
                        )
                    });
                    break;
                }
                Err(status) => {
                    // Typed, rather than left for the message-matching fallback
                    // in `map_err_to_exit`: an authentication failure on the
                    // transport is how a coordinator refuses a token once the
                    // stream is open.
                    let code = match status.code() {
                        tonic::Code::Unauthenticated | tonic::Code::PermissionDenied => {
                            ExitCode::TokenRejected
                        }
                        _ => ExitCode::InternalFatal,
                    };
                    protocol_failure = Some(SessionExit::new(
                        code,
                        format!("session stream failed: {status}"),
                    ));
                    break;
                }
            };
            // Nothing may precede `Welcome`: until it arrives no version has
            // been agreed, so acting on a `Configure` or a `Job` would mean
            // running an unchecked protocol. Refuse it the way a bad `Welcome`
            // is refused.
            if !welcome_seen && !matches!(cm.msg, Some(coord_msg::Msg::Welcome(_)) | None) {
                let detail = format!(
                    "coordinator sent {} before Welcome",
                    coord_msg_name(cm.msg.as_ref())
                );
                // Recorded before the send: a coordinator that has already
                // hung up fails the send, and the exit code must not depend
                // on whether the `Fatal` got out.
                let fatal = fatal_msg(ExitCode::ConfigInvalid, detail.clone());
                protocol_failure = Some(SessionExit::new(ExitCode::ConfigInvalid, detail));
                let _ = ctrl_tx.send(fatal.into()).await;
                break;
            }
            match cm.msg {
                Some(coord_msg::Msg::Welcome(w)) => {
                    // The canonical check, so a PROTOCOL_VERSION change cannot
                    // leave a second hand-inlined copy of it behind.
                    if let Err(e) = check_welcome(&w) {
                        // The coordinator learns why the session ended from the
                        // session: it never sees the process exit status.
                        let fatal = fatal_msg(ExitCode::from(e), e.to_string());
                        handshake_error = Some(e);
                        let _ = ctrl_tx.send(fatal.into()).await;
                        break;
                    }
                    welcome_seen = true;
                }
                Some(coord_msg::Msg::Configure(c)) => {
                    // Hand the verbatim config subsection to the backend to
                    // parse against its own schema (overrides CLI, warns on
                    // unknown fields / overrides) before mining starts.
                    // Checked before anything is applied. Dropping a default
                    // this solver cannot run would sample every model on a
                    // ladder the coordinator did not ask for.
                    ladder = match SessionLadder::from_configure(id, &c) {
                        Ok(ladder) => ladder,
                        Err(detail) => {
                            let fatal = fatal_msg(ExitCode::ConfigInvalid, detail.clone());
                            protocol_failure =
                                Some(SessionExit::new(ExitCode::ConfigInvalid, detail));
                            let _ = ctrl_tx.send(fatal.into()).await;
                            break;
                        }
                    };
                    // Only the first `Configure` starts the session. A later
                    // one resets the ladder defaults for the jobs and leases
                    // admitted after it, and nothing else: a second `Ready`
                    // and credit grant would push the pool past `cap`.
                    if configured {
                        continue;
                    }
                    configured = true;
                    sampler.apply_config(&c.backend_toml);
                    num_sweeps = num_sweeps_from_toml(&c.backend_toml);
                    let config = SessionConfig::from_configure(miner_id.into(), &c);
                    // A closed control channel means the writer is gone; break
                    // so the shutdown path runs, rather than returning past it.
                    if ctrl_tx
                        .send(miner(miner_msg::Msg::Ready(Ready {})).into())
                        .await
                        .is_err()
                    {
                        break;
                    }
                    // Request enough credits to keep the prefetch buffer
                    // full (active + next per lane), so the backend always
                    // has a NEXT slot to rotate into.
                    #[expect(
                        clippy::cast_possible_truncation,
                        reason = "stream width / prefetch are small device-local counts well under u32::MAX"
                    )]
                    let depth = config.queue_depth.max(prefetch as u32);
                    // INVARIANT: the granted pool must not exceed the job
                    // channel's credited capacity (`cap`), or the read loop can block
                    // on `job_tx.send` with jobs still arriving — the same
                    // deadlock one layer down. `cap == prefetch` and
                    // `depth <= prefetch` unless the coordinator's
                    // `queue_depth` is larger, so clamp to `cap`.
                    let depth = depth.min(u32::try_from(cap).unwrap_or(u32::MAX));
                    // The coordinator also seeds `queue_depth` credits when it
                    // reads `Ready`, before this request arrives, so that many
                    // more jobs can be outstanding.
                    credit_window = depth as usize + config.queue_depth.max(1) as usize;
                    if ctrl_tx
                        .send(
                            miner(miner_msg::Msg::JobRequest(JobRequest { credits: depth })).into(),
                        )
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
                Some(coord_msg::Msg::Topology(t)) => {
                    let mut cache = TopologyCache::from_proto(&t);
                    let mut lease_cache = lease::LeaseTopology::new(&t, families);
                    if let Some(native) = native {
                        let edges: Vec<(u32, u32)> = t.edges.as_ref().map_or_else(Vec::new, |e| {
                            e.u.iter().copied().zip(e.v.iter().copied()).collect()
                        });
                        let fit = native.fit(&t.nodes, &edges);
                        if !fit.hosted() {
                            // Refusal replaces clamping: a clamped model is a
                            // different problem, and its reads do not pool
                            // with reads of the full one.
                            tracing::error!(
                                "the device lacks {} qubits and {} couplers of the session \
                                 Topology; every lease and hash job on it is refused with \
                                 TOPOLOGY_MISMATCH and nothing is clamped",
                                fit.missing_nodes,
                                fit.missing_edges
                            );
                            cache.mark_unfit();
                            lease_cache.mark_unfit();
                        }
                    }
                    topology = Some(cache);
                    lease_topology = Some(Arc::new(lease_cache));
                    last_topology = Some(Arc::new(t));
                }
                Some(coord_msg::Msg::SetTarget(s)) => {
                    let _ = target_tx.send_replace(Some(SessionTarget::from_proto(&s)));
                }
                Some(coord_msg::Msg::Job(job)) => {
                    let target = target_tx.borrow().clone();
                    if job.kind == JobKind::IqmSample as i32 && S::accepts_iqm() {
                        // No await here: the job, its replies, and any refusal
                        // live in the spawned task, not in this future.
                        let prepared = crate::iqm::prepare(
                            job,
                            id,
                            sampler.max_reads(),
                            num_sweeps,
                            sweeps_per_beta,
                            target.as_ref(),
                        );
                        let session = crate::iqm::IqmSession {
                            permits: Arc::clone(&iqm_permits),
                            ctrl: ctrl_tx.clone(),
                            cancel: cancel.clone(),
                            jobs_done: Arc::clone(&jobs_done),
                            device_faulted: Arc::clone(&device_faulted),
                            aborted: Arc::clone(&aborted),
                        };
                        let _ = iqm_tasks.spawn(crate::iqm::run(
                            Arc::clone(&sampler),
                            prepared,
                            session,
                        ));
                        continue;
                    }
                    if job.kind == JobKind::IsingGenerate as i32 {
                        let prepared = if S::accepts_leases() {
                            lease::prepare(
                                &job,
                                lease_topology.as_ref(),
                                target.as_ref(),
                                id,
                                families,
                                sampler.max_reads(),
                                num_sweeps,
                                sweeps_per_beta,
                                ladder,
                                Arc::clone(&aborted),
                                Arc::clone(&jobs_done),
                            )
                        } else {
                            Err(quip_proto::v1::RejectReason::UnsupportedKind)
                        };
                        match prepared {
                            Ok((state, params)) => {
                                // A family the binary did not declare is
                                // generated on the default session path, even
                                // for a binary that expands leases locally.
                                let local = S::generates_locally()
                                    && state.family_contract().is_none_or(|c| {
                                        families.declares_generated(c.family_id, c.revision)
                                    });
                                if local {
                                    let retire_by =
                                        tokio::time::Instant::now() + LEASE_RETIRE_GRACE;
                                    loop {
                                        if let Some(failure) =
                                            reap_lease_threads(&mut lease_threads)
                                        {
                                            writer_failure = Some(failure);
                                        }
                                        if writer_failure.is_some()
                                            || lease_threads.len() < credit_window
                                            || tokio::time::Instant::now() >= retire_by
                                        {
                                            break;
                                        }
                                        tokio::time::sleep(Duration::from_millis(1)).await;
                                    }
                                    if writer_failure.is_some() {
                                        break;
                                    }
                                    if lease_threads.len() >= credit_window {
                                        aborted.store(true, Ordering::Relaxed);
                                        device_faulted.store(true, Ordering::Relaxed);
                                        let reason = crate::SampleError::DeviceFault(
                                            "stopped lease workers did not retire".into(),
                                        )
                                        .to_string();
                                        let _ = ctrl_tx
                                            .send(
                                                miner(miner_msg::Msg::Fatal(Fatal {
                                                    exit_code: ExitCode::InternalFatal as u32,
                                                    reason,
                                                    restart_required: true,
                                                }))
                                                .into(),
                                            )
                                            .await;
                                        break;
                                    }
                                    let sink = crate::LeaseSink {
                                        #[cfg(test)]
                                        before_send: StdMutex::new(None),
                                        state: Arc::clone(&state),
                                        cancel: cancel.clone(),
                                        shutdown: shutdown_rx.clone(),
                                        target: target_rx.clone(),
                                        ctrl: ctrl_tx.downgrade(),
                                        device_faulted: Arc::clone(&device_faulted),
                                        params,
                                    };
                                    let sampler = Arc::clone(&sampler);
                                    match std::thread::Builder::new()
                                        .name("quip-lease".into())
                                        .spawn(move || sink.run(&*sampler))
                                    {
                                        Ok(thread) => lease_threads.push(thread),
                                        Err(error) => {
                                            writer_failure =
                                                Some(format!("lease thread failed: {error}"));
                                            break;
                                        }
                                    }
                                    let _ = expanders.spawn(lease::monitor_local(
                                        state,
                                        cancel.clone(),
                                        shutdown_rx.clone(),
                                        tx.clone(),
                                    ));
                                } else {
                                    let expander = Expander {
                                        jobs: job_tx.clone(),
                                        pending: Arc::clone(&pending),
                                        slots: Arc::clone(&slots),
                                        cancel: cancel.clone(),
                                        shutdown: shutdown_rx.clone(),
                                        ctrl: ctrl_tx.clone(),
                                        family_context: S::accepts_family_metadata(),
                                    };
                                    let _ = expanders.spawn(expander.run(state, params));
                                }
                            }
                            Err(reason) => {
                                if ctrl_tx
                                    .send(crate::job::reject(job.job_id, reason).into())
                                    .await
                                    .is_err()
                                {
                                    break;
                                }
                                if ctrl_tx
                                    .send(
                                        miner(miner_msg::Msg::JobRequest(JobRequest {
                                            credits: 1,
                                        }))
                                        .into(),
                                    )
                                    .await
                                    .is_err()
                                {
                                    break;
                                }
                            }
                        }
                        continue;
                    }
                    match prepare_job(
                        job,
                        &*sampler,
                        id,
                        families,
                        num_sweeps,
                        sweeps_per_beta,
                        ladder,
                        topology.as_ref(),
                        target.as_ref(),
                    ) {
                        Prepared::Reject(msg) => {
                            // Rejecting at prepare time is terminal for the
                            // job, so ask for a replacement credit — same as
                            // a completion — to keep the coordinator's
                            // consume-on-dispatch pool from leaking a slot.
                            if ctrl_tx.send(msg.into()).await.is_err() {
                                break;
                            }
                            if ctrl_tx
                                .send(
                                    miner(miner_msg::Msg::JobRequest(JobRequest { credits: 1 }))
                                        .into(),
                                )
                                .await
                                .is_err()
                            {
                                break;
                            }
                        }
                        Prepared::Sample {
                            mut job,
                            warm_start,
                            num_reads,
                            num_sweeps: ns,
                            exact_energy,
                            family,
                        } => {
                            tracing::debug!(
                                "{} received job {}: {} nodes, {} edges | reads={num_reads} sweeps={ns}",
                                backend_name(id.backend),
                                short_job_id(&job.job_id),
                                job.graph.num_nodes(),
                                job.graph.edges.len(),
                            );
                            job.job_id = pending_id(&job.job_id, None);
                            {
                                let mut p = match pending.lock() {
                                    Ok(p) => p,
                                    // Recoverable: the map is a plain HashMap,
                                    // so a panic elsewhere cannot have left it
                                    // half-updated. Logged because a poisoned
                                    // lock means some task panicked.
                                    Err(poisoned) => {
                                        tracing::error!(
                                            "pending-job map was poisoned by a panicking task; \
                                             recovering it"
                                        );
                                        poisoned.into_inner()
                                    }
                                };
                                let _ = p.insert(
                                    job.job_id.clone(),
                                    PendingJob {
                                        lease: None,
                                        num_reads,
                                        num_sweeps: ns,
                                        exact_energy,
                                        offset_milli: 0,
                                        started: std::time::Instant::now(),
                                        watermark: job.watermark,
                                        // `drive` mode sets no real threshold
                                        // and sends `i64::MAX`. Reporting that
                                        // as a requirement is noise.
                                        max_energy_milli: target
                                            .as_ref()
                                            .map(|t| t.max_energy_milli)
                                            .filter(|&m| m != i64::MAX),
                                        min_solutions: target
                                            .as_ref()
                                            .map_or(0, |t| t.min_solutions),
                                    },
                                );
                            }
                            if job_tx.send(job, warm_start, family).await.is_err() {
                                break;
                            }
                        }
                    }
                }
                Some(coord_msg::Msg::Cancel(c)) => {
                    // Abandon every generation at/below the watermark; the
                    // sampler skips buffered stale jobs at dequeue and (in
                    // backends that override sample_stream) aborts the
                    // in-flight one at its next checkpoint.
                    cancel.cancel_through(c.max_generation);
                    if ctrl_tx
                        .send(
                            status_msg(
                                miner_id,
                                jobs_done.load(Ordering::Relaxed),
                                sampler.utilization(),
                                cancel.abandoned(),
                                sampler.headroom(),
                            )
                            .into(),
                        )
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
                Some(coord_msg::Msg::Ping(_)) => {
                    if ctrl_tx
                        .send(
                            status_msg(
                                miner_id,
                                jobs_done.load(Ordering::Relaxed),
                                sampler.utilization(),
                                cancel.abandoned(),
                                sampler.headroom(),
                            )
                            .into(),
                        )
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
                Some(coord_msg::Msg::GetCapabilities(_)) => {
                    // Same message `--capabilities` prints, same values —
                    // except a device-dependent width declaration (0), which
                    // the open device resolves.
                    if ctrl_tx
                        .send(
                            miner(miner_msg::Msg::Capabilities(with_native_hash(
                                session_capabilities::<S, C>(id, families, width),
                                native,
                            )))
                            .into(),
                        )
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
                Some(coord_msg::Msg::Calibrate(request)) => {
                    // Answered from a task, with exactly one `CalibrateDone`,
                    // whatever the sampler supports.
                    let _ = calibrate_tasks.spawn(crate::calibrate::run(
                        Arc::clone(&sampler),
                        request,
                        last_topology.clone(),
                        Arc::clone(&calibrate_permits),
                        ctrl_tx.clone(),
                    ));
                }
                Some(coord_msg::Msg::Shutdown(s)) => {
                    shutdown_requested = true;
                    grace_ms = if s.grace_ms == 0 {
                        5000
                    } else {
                        u64::from(s.grace_ms)
                    };
                    break;
                }
                // An unset oneof: either a coordinator bug or a field number
                // this build does not know, which prost keeps as an unknown
                // field and reports as no payload at all. Dropping it silently
                // made a peer speaking a newer dialect look like a quiet one.
                None => tracing::warn!(
                    "ignoring a CoordMsg with no recognized payload \
                     (unset, or a field this build does not know)"
                ),
            }
        }
    }

    // Stop feeding, then let the writer flush in-flight results within the
    // grace window. Closing both of its inputs is what ends it: `job_tx` stops
    // the sampler, which drops `res_tx`; `ctrl_tx` closes the control side.
    // The writer drains whatever the sampler already produced before returning,
    // so the drain that used to live here now happens there.
    if !shutdown_requested {
        aborted.store(true, Ordering::Relaxed);
    }
    let grace = Duration::from_millis(grace_ms);
    let deadline = tokio::time::Instant::now() + grace;
    *shutdown_deadline = Some(deadline);
    // Lease sinks, monitors, and expanders read this value as their close deadline.
    // Teardown below keeps the full grace deadline.
    let _ = shutdown_tx.send_replace(Some(lease::ShutdownDeadlines {
        close: deadline - summary_margin(grace),
        teardown: deadline,
    }));
    // IQM calls have no grace deadline of their own, so both branches below
    // bound them by this one.
    if let Some(error) = join_expanders(&mut iqm_tasks, deadline, "IQM job task").await {
        aborted.store(true, Ordering::Relaxed);
        writer_failure = Some(error);
    }
    // A calibrate call has no grace deadline of its own either. Its answer is
    // sent before the control channel closes below, or not at all.
    if let Some(error) = join_expanders(&mut calibrate_tasks, deadline, "calibrate task").await {
        writer_failure = Some(error);
    }
    if S::generates_locally() {
        // Local monitors enforce their own grace deadline, including blocked
        // sends. Let them send terminal summaries before ending the writer.
        while let Some(result) = expanders.join_next().await {
            if let Err(error) = result {
                aborted.store(true, Ordering::Relaxed);
                writer_failure = Some(format!("local lease monitor failed: {error}"));
            }
        }
    } else if let Some(error) = join_expanders(&mut expanders, deadline, "lease expander").await {
        aborted.store(true, Ordering::Relaxed);
        writer_failure = Some(error);
    }
    drop(job_tx);
    drop(ctrl_tx);
    drop(tx);
    let mut lease_join_tick = tokio::time::interval(SAMPLER_JOIN_POLL);
    while lease_threads.iter().any(|thread| !thread.is_finished())
        && tokio::time::Instant::now() < deadline
    {
        let _ = tokio::time::timeout_at(deadline, lease_join_tick.tick()).await;
    }
    for thread in lease_threads {
        if thread.is_finished() {
            if let Err(panic) = thread.join() {
                writer_failure = Some(format!(
                    "lease thread panicked: {}",
                    panic_payload_message(&*panic)
                ));
            }
        } else {
            tracing::warn!("lease thread exceeded the shutdown grace window; detaching it");
        }
    }
    if !writer_joined {
        match tokio::time::timeout_at(deadline, &mut writer).await {
            Ok(Ok(())) => {}
            // A panic here is not a clean drain: results the coordinator was
            // waiting for never went out. Surfaced so the process exits 70.
            Ok(Err(e)) => writer_failure = Some(join_error_message(e)),
            Err(_) => {
                tracing::warn!(
                    "outbound writer did not finish within the shutdown grace window; aborting it"
                );
                // Aborting drops the task, and with it the result receiver.
                // That is what unparks a sampler worker blocked in
                // `blocking_send`, which is what makes the join below bounded
                // for anything short of a backend stuck inside `sample`.
                writer.abort();
                let _ = (&mut writer).await;
            }
        }
    }
    // Wait out the grace window without blocking the runtime, so a worker that
    // finishes normally costs nothing, then join it. The join is not optional:
    // `sample_stream` runs on a borrow of the caller's `Sampler`, and this
    // function is reachable from C through `quip_solver_run`, where the caller
    // frees the `user_data` its sample callback closes over the moment the call
    // returns. A worker still running at that point calls into freed memory.
    //
    // This thread used to be abandoned when it overran the window, which traded
    // that use-after-free for a shorter shutdown. The trade is the wrong way
    // round: a slow exit is visible and survivable, a use-after-free is neither.
    //
    // What keeps the join bounded in practice: the outbound writer is finished
    // or aborted by now, so its `res_rx` is dropped and no `blocking_send` can
    // park — the case the old comment was written for. What remains unbounded
    // is a backend wedged inside `sample`, and the escalation below is the only
    // lever this layer has over it. If that backend ignores the token too, the
    // process parks here with the error below in the log, waiting for SIGKILL.
    while !sampler_thread.is_finished() && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(SAMPLER_JOIN_POLL).await;
    }
    if !sampler_thread.is_finished() {
        tracing::error!(
            "sampler thread did not finish within the shutdown grace window; \
             cancelling every generation and waiting for it to return"
        );
        // Cooperative stop: a backend that owns its sweep loop polls the token
        // at its checkpoints, so raising the watermark past every generation
        // abandons the work in flight.
        cancel.cancel_through(u64::MAX);
    }
    if let Err(panic) = sampler_thread.join() {
        let payload = panic_payload_message(&*panic);
        tracing::error!(panic = %payload, "sampler thread panicked");
        return Err(SessionExit::new(
            ExitCode::InternalFatal,
            format!("sampler thread panicked: {payload}"),
        )
        .into());
    }

    let drain = async {
        while inbound.next().await.transpose()?.is_some() {}
        Ok::<(), tonic::Status>(())
    };
    // Best-effort: the session is over either way, and a peer that errors or
    // stalls while we drain changes nothing. Logged rather than dropped so a
    // coordinator that consistently fails here is visible at all.
    match tokio::time::timeout_at(deadline, drain).await {
        Ok(Ok(())) => {}
        Ok(Err(status)) => tracing::debug!(%status, "final inbound drain ended with an error"),
        Err(_) => tracing::debug!("final inbound drain did not finish within the grace window"),
    }

    // Ordered by severity: the outbound half failing means results never
    // reached the coordinator, a protocol failure means the session was never
    // valid, and a device fault means this process cannot serve more work.
    if let Some(detail) = writer_failure {
        tracing::error!(detail, "outbound writer did not finish cleanly");
        return Err(SessionExit::new(ExitCode::InternalFatal, detail).into());
    }
    if let Some(e) = handshake_error {
        return Err(e.into());
    }
    if let Some(e) = protocol_failure {
        tracing::error!(detail = %e, "session ended without a clean shutdown");
        return Err(e.into());
    }
    if device_faulted.load(Ordering::Relaxed) {
        return Err(SessionExit::new(
            ExitCode::InternalFatal,
            "device fault: the backend reported an unrecoverable state",
        )
        .into());
    }
    Ok(())
}

/// Describe a writer-task `JoinError` for the log and the session error.
fn join_error_message(e: tokio::task::JoinError) -> String {
    if e.is_panic() {
        format!(
            "outbound writer panicked: {}",
            panic_payload_message(&*e.into_panic())
        )
    } else {
        format!("outbound writer did not run to completion: {e}")
    }
}

fn map_err_to_exit(err: Box<dyn std::error::Error>, backend: &str) -> ExitCode {
    // Prefer the canonical `SessionError -> ExitCode` mapping (quip-protocol)
    // over a hand-rolled match, so real miners exit the same code as the mock
    // reference (e.g. BadWelcome -> ConfigInvalid/64, not InternalFatal/70).
    let err = match err.downcast::<SessionError>() {
        Ok(se) => return ExitCode::from(*se),
        Err(err) => err,
    };
    // Ends this session layer chose itself, carrying their own exit code.
    let err = match err.downcast::<SessionExit>() {
        Ok(exit) => return exit.code,
        Err(err) => err,
    };
    // Type-erased fallback: the error crossed a boundary that lost the
    // concrete `SessionError` (e.g. tonic::Status::into()). Recover only the
    // two documented exit codes we can identify from the message.
    let msg = err.to_string();
    if msg.contains("QUIP_SESSION_TOKEN") || msg.contains("session token") {
        return ExitCode::TokenRejected;
    }
    if msg.contains("unexpected protocol version") {
        return ExitCode::ConfigInvalid;
    }
    tracing::error!("quip-solver-{backend} fatal: {err}");
    ExitCode::InternalFatal
}

/// Miner entry point returning the numeric exit code from SPEC section 2.
///
/// `open` opens the device and builds the [`Sampler`]; it runs for `--check`
/// (result discarded), `--solve`, and session mode. `--capabilities` never
/// calls it.
///
/// Prefer [`run`] from a Rust `main`. This variant exists because
/// `std::process::ExitCode` cannot be read back into a number, which a foreign
/// function interface has to do to return the code to its own caller.
///
/// An invalid [`Sampler::declaration`] exits 70 ([`ExitCode::InternalFatal`])
/// in every mode, before the device opens.
pub fn run_code<S: Sampler<C>, C: Coefficient>(
    id: BackendIdentity,
    common: &CommonArgs,
    open: impl FnOnce() -> Result<S, OpenError>,
) -> ExitCode {
    let backend = backend_name(id.backend);
    // Install the subscriber before anything else can log. `--capabilities`
    // writes JSON to stdout and must stay parseable, but the subscriber writes
    // to stderr, so installing first is safe for it too.
    if let Err(e) = crate::logging::init(&common.log_level) {
        #[expect(
            clippy::print_stderr,
            reason = "the subscriber failed to install, so tracing would discard this"
        )]
        {
            eprintln!("quip-solver-{backend}: {e}");
        }
        return ExitCode::ConfigInvalid;
    }

    let families = match validated_families::<S, C>() {
        Ok(families) => families,
        Err(e) => {
            tracing::error!("[quip-solver-{backend}] invalid family declaration: {e}");
            return ExitCode::InternalFatal;
        }
    };

    if common.capabilities {
        return print_capabilities::<S, C>(&id, &families);
    }
    if common.solve {
        let sampler = match open() {
            Ok(s) => s,
            Err(OpenError(e)) => {
                tracing::error!("[quip-solver-{}] cannot open device: {e}", backend);
                return ExitCode::EnvIncompatible;
            }
        };
        let mut input = Vec::new();
        if let Err(e) = std::io::Read::read_to_end(&mut std::io::stdin(), &mut input) {
            tracing::error!("[quip-solver-{}] cannot read stdin: {e}", backend);
            return ExitCode::ConfigInvalid;
        }
        return match crate::driver::solve(&sampler, &id, &input) {
            Ok(mut bytes) => {
                // `println!` supplied this before the broken-pipe fix. A CLI
                // that emits a JSON document should end it with a newline.
                bytes.push(b'\n');
                write_and_map(&mut std::io::stdout(), &bytes)
            }
            Err(crate::driver::SolveError::Malformed(detail)) => {
                tracing::error!(
                    "[quip-solver-{}] malformed problem JSON on stdin: {detail}",
                    backend
                );
                ExitCode::ConfigInvalid
            }
            Err(e) => {
                tracing::error!("[quip-solver-{}] solve failed: {e}", backend);
                e.exit_code()
            }
        };
    }
    if common.check {
        return match open() {
            Ok(_) => ExitCode::Clean,
            Err(e) => {
                tracing::error!("{} check failed: {}", backend, e.0);
                ExitCode::EnvIncompatible
            }
        };
    }

    let Some(uri) = common.quip_coordinator.clone() else {
        tracing::error!("error: --quip-coordinator required for session mode");
        return ExitCode::ConfigInvalid;
    };
    let miner_id = common
        .miner_id
        .clone()
        .unwrap_or_else(|| format!("{backend}-0"));

    let sampler = match open() {
        Ok(s) => s,
        Err(e) => {
            tracing::error!("failed to open {} device: {}", backend, e.0);
            return ExitCode::EnvIncompatible;
        }
    };

    let rt = match tokio::runtime::Runtime::new() {
        Ok(rt) => rt,
        Err(e) => {
            tracing::error!("failed to start tokio runtime: {e}");
            return ExitCode::InternalFatal;
        }
    };

    match rt.block_on(run_session(
        &uri,
        &miner_id,
        &id,
        &families,
        Arc::new(sampler),
        common.sweeps_per_beta,
    )) {
        Ok(()) => ExitCode::Clean,
        Err(e) => map_err_to_exit(e, backend),
    }
}

/// Miner entry point. Dispatches `--capabilities`/`--solve`/`--check`/session mode.
///
/// Thin wrapper over [`run_code`] for use as a Rust `main` return value.
pub fn run<S: Sampler<C>, C: Coefficient>(
    id: BackendIdentity,
    common: &CommonArgs,
    open: impl FnOnce() -> Result<S, OpenError>,
) -> StdExitCode {
    StdExitCode::from(run_code(id, common, open) as u8)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::families::Declaration;
    use crate::job::ExactEnergy;
    use quip_proto::v1::{Algorithm, Backend};
    use tokio_stream::wrappers::ReceiverStream;

    #[test]
    #[expect(
        clippy::duration_suboptimal_units,
        reason = "The test uses the specified grace value in milliseconds."
    )]
    fn leases_close_before_the_grace_deadline() {
        assert_eq!(
            summary_margin(Duration::from_millis(5000)),
            Duration::from_millis(250)
        );
        assert_eq!(
            summary_margin(Duration::from_millis(400)),
            Duration::from_millis(100)
        );
        assert_eq!(
            summary_margin(Duration::from_millis(1)),
            Duration::from_micros(250)
        );
    }

    /// One outbound writer wired to fresh channels, for the writer tests.
    struct WriterHarness {
        res_tx: mpsc::Sender<StreamResult>,
        ctrl_tx: mpsc::Sender<Control>,
        out_rx: mpsc::Receiver<MinerMsg>,
        pending: PendingParams<LeaseLink>,
        jobs_done: Arc<AtomicU64>,
        shutdown_tx: watch::Sender<Option<lease::ShutdownDeadlines>>,
        cancel: CancelToken,
        writer: tokio::task::JoinHandle<()>,
    }

    fn spawn_writer(depth: usize) -> WriterHarness {
        spawn_writer_for::<crate::coefficient::Milli>(depth)
    }

    fn spawn_writer_for<C: Coefficient>(depth: usize) -> WriterHarness {
        let (tx, out_rx) = mpsc::channel::<MinerMsg>(depth);
        let (res_tx, res_rx) = mpsc::channel::<StreamResult>(depth);
        let (ctrl_tx, ctrl_rx) = mpsc::channel::<Control>(depth);
        let pending: PendingParams<LeaseLink> = Arc::new(StdMutex::new(HashMap::new()));
        let cancel = CancelToken::default();
        let jobs_done = Arc::new(AtomicU64::new(0));
        let (shutdown_tx, shutdown) = watch::channel(None);
        let writer = tokio::spawn(outbound_writer::<C>(
            tx,
            res_rx,
            ctrl_rx,
            WriterContext {
                aborted: Arc::new(AtomicBool::new(false)),
                pending: Arc::clone(&pending),
                jobs_done: Arc::clone(&jobs_done),
                device_faulted: Arc::new(AtomicBool::new(false)),
                cancel: cancel.clone(),
                shutdown,
                backend: "test",
            },
        ));
        WriterHarness {
            res_tx,
            ctrl_tx,
            out_rx,
            pending,
            jobs_done,
            shutdown_tx,
            cancel,
            writer,
        }
    }

    #[tokio::test(start_paused = true)]
    async fn lease_result_reaching_writer_after_close_is_not_counted() {
        let mut harness = spawn_writer(4);
        let (link, _state) = lease::test_link();
        let internal_id = pending_id(b"lease", Some(0));
        let _ = harness.pending.lock().unwrap().insert(
            internal_id.clone(),
            PendingJob {
                lease: Some(link),
                exact_energy: None,
                offset_milli: 0,
                num_reads: 1,
                num_sweeps: 1,
                started: std::time::Instant::now(),
                max_energy_milli: None,
                min_solutions: 0,
                watermark: None,
            },
        );
        let now = tokio::time::Instant::now();
        let _ = harness
            .shutdown_tx
            .send_replace(Some(lease::ShutdownDeadlines {
                close: now,
                teardown: now + Duration::from_millis(10),
            }));
        harness
            .res_tx
            .send(StreamResult {
                job_id: internal_id,
                outcome: StreamOutcome::Completed(Ok(vec![crate::SamplerResult {
                    spins: vec![1],
                    energy_milli: -1000,
                }])),
                device_access_time_us: 0,
            })
            .await
            .unwrap();

        assert!(matches!(
            harness.out_rx.recv().await.unwrap().msg,
            Some(miner_msg::Msg::LeaseDone(done)) if done.salts_done == 0
        ));
        assert_eq!(harness.jobs_done.load(Ordering::Relaxed), 0);
        assert_eq!(
            harness.out_rx.recv().await.unwrap().msg,
            Some(miner_msg::Msg::JobRequest(JobRequest { credits: 1 }))
        );
        drop(harness.res_tx);
        drop(harness.ctrl_tx);
        harness.writer.await.unwrap();
    }

    struct PausingLocalSampler(Arc<dyn Fn() + Send + Sync>);
    impl Sampler<crate::coefficient::Milli> for PausingLocalSampler {
        fn generates_locally() -> bool {
            true
        }
        fn sample(
            &self,
            _: &crate::IsingGraph<crate::coefficient::Milli>,
            _: &crate::SampleParams,
        ) -> Result<Vec<crate::SamplerResult>, crate::SampleError> {
            Ok(vec![])
        }
        fn sample_lease(
            &self,
            _: &crate::Lease,
            _: &quip_protocol::lease::TopologyView,
            _: &crate::SampleParams,
            out: &crate::LeaseSink,
        ) -> Result<(), crate::SampleError> {
            let pause = Arc::clone(&self.0);
            *out.before_send.lock().unwrap() = Some(Box::new(move || pause()));
            let _ = out.push(
                0,
                vec![crate::SamplerResult {
                    spins: vec![1],
                    energy_milli: 1000,
                }],
            );
            Ok(())
        }
    }

    #[tokio::test]
    #[expect(
        clippy::too_many_lines,
        reason = "keep the barrier, real Cancel acknowledgement, and terminal ordering in one regression"
    )]
    async fn local_winner_paused_after_stop_check_is_dropped_after_cancel_ack() {
        let (paused, pause_rx) = tokio::sync::oneshot::channel();
        let paused = StdMutex::new(Some(paused));
        let (resume, resume_rx) = std::sync::mpsc::channel();
        let resume_rx = StdMutex::new(resume_rx);
        let sampler = Arc::new(PausingLocalSampler(Arc::new(move || {
            paused.lock().unwrap().take().unwrap().send(()).unwrap();
            resume_rx.lock().unwrap().recv().unwrap();
        })));
        let (input, incoming) = mpsc::channel(8);
        let (out, mut replies) = mpsc::channel(8);
        let identity = test_identity();
        let families = generic_table();
        let mut shutdown_deadline = None;
        let session = run_connected_session(
            ReceiverStream::new(incoming),
            out,
            "test",
            &identity,
            &families,
            sampler,
            None,
            None,
            &mut shutdown_deadline,
        );
        let coordinator = async move {
            let send = |msg| input.send(Ok(CoordMsg { msg: Some(msg) }));
            send(coord_msg::Msg::Welcome(quip_proto::v1::Welcome {
                protocol_version: quip_protocol::session::PROTOCOL_VERSION,
            }))
            .await
            .unwrap();
            send(coord_msg::Msg::Configure(
                quip_proto::v1::Configure::default(),
            ))
            .await
            .unwrap();
            assert!(matches!(
                replies.recv().await.unwrap().msg,
                Some(miner_msg::Msg::Ready(_))
            ));
            assert!(matches!(
                replies.recv().await.unwrap().msg,
                Some(miner_msg::Msg::JobRequest(_))
            ));
            send(coord_msg::Msg::Topology(quip_proto::v1::Topology {
                hash: vec![7; 32],
                nodes: vec![1],
                allowed_h_milli: vec![1000],
                ..Default::default()
            }))
            .await
            .unwrap();
            send(coord_msg::Msg::SetTarget(quip_proto::v1::SetTarget {
                max_energy_milli: i64::MAX,
                min_solutions: 1,
                max_proof_solutions: 32,
                num_reads: 1,
                num_sweeps: 1,
                ..Default::default()
            }))
            .await
            .unwrap();
            send(coord_msg::Msg::Job(quip_proto::v1::Job {
                job_id: b"local".to_vec(),
                kind: JobKind::IsingGenerate as i32,
                generation: 1,
                generator: Some(quip_proto::v1::IsingProblemGenerator {
                    algorithm: 1,
                    topology_hash: vec![7; 32],
                    last_proof_block_hash: vec![1; 32],
                    miner_account: vec![2; 32],
                    base_salt: vec![0; 32],
                    salt_count: 1,
                    ..Default::default()
                }),
                ..Default::default()
            }))
            .await
            .unwrap();
            pause_rx.await.unwrap();
            send(coord_msg::Msg::Cancel(quip_proto::v1::Cancel {
                max_generation: 1,
            }))
            .await
            .unwrap();
            assert!(
                matches!(replies.recv().await.unwrap().msg, Some(miner_msg::Msg::Status(s)) if s.abandoned_generation == 1)
            );
            resume.send(()).unwrap();
            assert!(
                matches!(replies.recv().await.unwrap().msg, Some(miner_msg::Msg::LeaseDone(d)) if d.job_id == b"local")
            );
            assert!(
                matches!(replies.recv().await.unwrap().msg, Some(miner_msg::Msg::JobRequest(r)) if r.credits == 1)
            );
            send(coord_msg::Msg::Shutdown(quip_proto::v1::Shutdown {
                grace_ms: 200,
            }))
            .await
            .unwrap();
            assert!(
                replies.recv().await.is_none(),
                "late local winner reached coordinator"
            );
        };
        let (result, ()) = Box::pin(tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(session, coordinator)
        }))
        .await
        .unwrap();
        result.unwrap();
    }

    /// A device whose lanes never finish on their own: it holds every job the
    /// session hands over until the test releases it, then answers them all.
    struct Hoarding {
        width: usize,
        seen: Arc<std::sync::atomic::AtomicUsize>,
        release: StdMutex<std::sync::mpsc::Receiver<()>>,
    }
    impl Sampler<crate::coefficient::Milli> for Hoarding {
        fn sample(
            &self,
            _: &crate::IsingGraph<crate::coefficient::Milli>,
            _: &crate::SampleParams,
        ) -> Result<Vec<crate::SamplerResult>, crate::SampleError> {
            Ok(Vec::new())
        }
        fn stream_width(&self) -> usize {
            self.width
        }
        fn sample_stream(
            &self,
            mut jobs: mpsc::Receiver<StreamJob<crate::coefficient::Milli>>,
            out: mpsc::Sender<StreamResult>,
            _: CancelToken,
        ) {
            let answer = |job: StreamJob<crate::coefficient::Milli>| {
                drop(out.blocking_send(StreamResult {
                    job_id: job.job_id,
                    outcome: StreamOutcome::Completed(Ok(Vec::new())),
                    device_access_time_us: 0,
                }));
            };
            let mut held = Vec::new();
            loop {
                match jobs.try_recv() {
                    Ok(job) => {
                        let _ = self.seen.fetch_add(1, Ordering::SeqCst);
                        held.push(job);
                    }
                    Err(mpsc::error::TryRecvError::Empty) => {
                        if self.release.lock().unwrap().try_recv().is_ok() {
                            break;
                        }
                        std::thread::sleep(Duration::from_millis(1));
                    }
                    Err(mpsc::error::TryRecvError::Disconnected) => break,
                }
            }
            held.into_iter().for_each(&answer);
            while let Some(job) = jobs.blocking_recv() {
                answer(job);
            }
        }
    }

    /// The CUDA backend keeps two jobs per lane: the one running and the NEXT
    /// one pre-loaded, filled lane by lane. Plain jobs get `2 * width` credits
    /// for exactly that reason. Lease salts must reach the same depth, or the
    /// lanes past the first half sit idle (measured on an RTX 2070: 4.64 lease
    /// salts/s against 7.90 plain jobs/s from the same binary).
    #[tokio::test]
    #[expect(
        clippy::too_many_lines,
        reason = "the session and its scripted coordinator read best side by side"
    )]
    async fn lease_salts_fill_the_same_prefetch_depth_as_plain_jobs() {
        let width = 4;
        let seen = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (release, release_rx) = std::sync::mpsc::channel();
        let sampler = Arc::new(Hoarding {
            width,
            seen: Arc::clone(&seen),
            release: StdMutex::new(release_rx),
        });
        let (input, incoming) = mpsc::channel(8);
        let (out, mut replies) = mpsc::channel(64);
        let drain = tokio::spawn(async move { while replies.recv().await.is_some() {} });
        let identity = test_identity();
        let families = generic_table();
        let mut shutdown_deadline = None;
        let session = run_connected_session(
            ReceiverStream::new(incoming),
            out,
            "test",
            &identity,
            &families,
            sampler,
            None,
            None,
            &mut shutdown_deadline,
        );
        let coordinator = async move {
            let send = |msg| input.send(Ok(CoordMsg { msg: Some(msg) }));
            send(coord_msg::Msg::Welcome(quip_proto::v1::Welcome {
                protocol_version: quip_protocol::session::PROTOCOL_VERSION,
            }))
            .await
            .unwrap();
            send(coord_msg::Msg::Configure(
                quip_proto::v1::Configure::default(),
            ))
            .await
            .unwrap();
            send(coord_msg::Msg::Topology(quip_proto::v1::Topology {
                hash: vec![7; 32],
                nodes: vec![1],
                allowed_h_milli: vec![1000],
                ..Default::default()
            }))
            .await
            .unwrap();
            send(coord_msg::Msg::SetTarget(quip_proto::v1::SetTarget {
                max_energy_milli: i64::MAX,
                min_solutions: 1,
                max_proof_solutions: 32,
                num_reads: 1,
                num_sweeps: 1,
                ..Default::default()
            }))
            .await
            .unwrap();
            send(coord_msg::Msg::Job(quip_proto::v1::Job {
                job_id: b"lease".to_vec(),
                kind: JobKind::IsingGenerate as i32,
                generation: 1,
                generator: Some(quip_proto::v1::IsingProblemGenerator {
                    algorithm: 1,
                    topology_hash: vec![7; 32],
                    last_proof_block_hash: vec![1; 32],
                    miner_account: vec![2; 32],
                    base_salt: vec![0; 32],
                    salt_count: 100,
                    ..Default::default()
                }),
                ..Default::default()
            }))
            .await
            .unwrap();
            // Wait for the hand-over to settle: no new job for 50 ms.
            let mut last = usize::MAX;
            loop {
                tokio::time::sleep(Duration::from_millis(50)).await;
                let now = seen.load(Ordering::SeqCst);
                if now == last {
                    break;
                }
                last = now;
            }
            let in_flight = seen.load(Ordering::SeqCst);
            release.send(()).unwrap();
            send(coord_msg::Msg::Shutdown(quip_proto::v1::Shutdown {
                grace_ms: 200,
            }))
            .await
            .unwrap();
            in_flight
        };
        let (result, in_flight) = Box::pin(tokio::time::timeout(Duration::from_secs(10), async {
            tokio::join!(session, coordinator)
        }))
        .await
        .unwrap();
        result.unwrap();
        drain.await.unwrap();
        assert_eq!(
            in_flight,
            2 * width,
            "lease salts handed to a {width}-lane device"
        );
    }

    /// Drive one `Calibrate` through a session, then a `Ping`. Returns every
    /// `CalibrateDone` and whether a `Status` answered the `Ping`.
    async fn calibrate_round<S: Sampler<crate::coefficient::Milli>>(
        sampler: S,
    ) -> (Vec<quip_proto::v1::CalibrateDone>, bool) {
        let (input, incoming) = mpsc::channel(8);
        let (out, mut replies) = mpsc::channel(64);
        let identity = test_identity();
        let families = generic_table();
        let mut shutdown_deadline = None;
        let session = run_connected_session(
            ReceiverStream::new(incoming),
            out,
            "test",
            &identity,
            &families,
            Arc::new(sampler),
            None,
            None,
            &mut shutdown_deadline,
        );
        let coordinator = async move {
            let send = |msg| input.send(Ok(CoordMsg { msg: Some(msg) }));
            send(coord_msg::Msg::Welcome(quip_proto::v1::Welcome {
                protocol_version: quip_protocol::session::PROTOCOL_VERSION,
            }))
            .await
            .unwrap();
            send(coord_msg::Msg::Configure(
                quip_proto::v1::Configure::default(),
            ))
            .await
            .unwrap();
            send(coord_msg::Msg::Topology(quip_proto::v1::Topology {
                hash: vec![7; 32],
                nodes: vec![1],
                ..Default::default()
            }))
            .await
            .unwrap();
            send(coord_msg::Msg::Calibrate(
                quip_proto::v1::Calibrate::default(),
            ))
            .await
            .unwrap();
            let mut done = Vec::new();
            while done.is_empty() {
                if let Some(miner_msg::Msg::CalibrateDone(d)) = replies.recv().await.unwrap().msg {
                    done.push(d);
                }
            }
            send(coord_msg::Msg::Ping(quip_proto::v1::Ping {}))
                .await
                .unwrap();
            let mut status = false;
            while !status {
                match replies.recv().await.unwrap().msg {
                    Some(miner_msg::Msg::CalibrateDone(d)) => done.push(d),
                    Some(miner_msg::Msg::Status(_)) => status = true,
                    _ => {}
                }
            }
            send(coord_msg::Msg::Shutdown(quip_proto::v1::Shutdown {
                grace_ms: 200,
            }))
            .await
            .unwrap();
            while let Some(reply) = replies.recv().await {
                if let Some(miner_msg::Msg::CalibrateDone(d)) = reply.msg {
                    done.push(d);
                }
            }
            (done, status)
        };
        let (result, answered) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(session, coordinator)
        })
        .await
        .unwrap();
        result.unwrap();
        answered
    }

    struct Calibrating;
    impl Sampler<crate::coefficient::Milli> for Calibrating {
        fn sample(
            &self,
            _: &crate::IsingGraph<crate::coefficient::Milli>,
            _: &crate::SampleParams,
        ) -> Result<Vec<crate::SamplerResult>, crate::SampleError> {
            Ok(Vec::new())
        }
        fn accepts_calibrate() -> bool {
            true
        }
        fn calibrate(
            &self,
            _: &quip_proto::v1::Calibrate,
            _: &quip_proto::v1::Topology,
        ) -> Result<crate::Calibration<Self>, crate::SampleError> {
            Ok(crate::Calibration::new("tuned", |_: &Self| {}))
        }
    }

    struct NotCalibrating;
    impl Sampler<crate::coefficient::Milli> for NotCalibrating {
        fn sample(
            &self,
            _: &crate::IsingGraph<crate::coefficient::Milli>,
            _: &crate::SampleParams,
        ) -> Result<Vec<crate::SamplerResult>, crate::SampleError> {
            Ok(Vec::new())
        }
    }

    #[tokio::test]
    async fn a_session_answers_calibrate_once_and_keeps_serving() {
        let (done, status) = calibrate_round(Calibrating).await;
        let outcomes: Vec<i32> = done.iter().map(|d| d.outcome).collect();
        assert_eq!(
            outcomes,
            [quip_proto::v1::CalibrateOutcome::Done as i32],
            "exactly one CalibrateDone"
        );
        assert!(status, "the session answers Ping after the exchange");
    }

    #[tokio::test]
    async fn a_session_without_the_feature_answers_calibrate_failed() {
        let (done, status) = calibrate_round(NotCalibrating).await;
        let outcomes: Vec<i32> = done.iter().map(|d| d.outcome).collect();
        assert_eq!(
            outcomes,
            [quip_proto::v1::CalibrateOutcome::Failed as i32],
            "exactly one CalibrateDone"
        );
        assert!(status, "the session answers Ping after the exchange");
    }

    /// Records the ladder each model is sampled with, keyed by `num_reads`
    /// because `sample` does not see the job id.
    struct RangeRecorder(StdMutex<Vec<SeenRange>>);
    /// `num_reads`, the range, and the schedule of one `sample` call.
    type SeenRange = (usize, Option<(f64, f64)>, crate::BetaSchedule);
    impl Sampler<crate::coefficient::Milli> for RangeRecorder {
        fn sample(
            &self,
            _: &crate::IsingGraph<crate::coefficient::Milli>,
            params: &crate::SampleParams,
        ) -> Result<Vec<crate::SamplerResult>, crate::SampleError> {
            self.0
                .lock()
                .unwrap()
                .push((params.num_reads, params.beta_range, params.schedule));
            Ok(Vec::new())
        }
    }

    /// A one-node plain job with `num_reads` reads, an optional range, and a
    /// schedule that may be unspecified.
    fn ranged_job(
        num_reads: u32,
        beta_range: Option<(f64, f64)>,
        schedule: quip_proto::v1::BetaSchedule,
    ) -> coord_msg::Msg {
        coord_msg::Msg::Job(quip_proto::v1::Job {
            job_id: vec![u8::try_from(num_reads).unwrap()],
            kind: JobKind::IsingSample as i32,
            ising: Some(quip_proto::v1::IsingProblem {
                encoding: CoefficientEncoding::I32 as i32,
                scale: 1000,
                h: quip_protocol::wire::encode_i32_le(&[1000]),
                num_reads,
                beta_range: beta_range.map(|(hot, cold)| quip_proto::v1::BetaRange { hot, cold }),
                beta_schedule: schedule as i32,
                ..Default::default()
            }),
            ..Default::default()
        })
    }

    /// Both ways to set the ladder, through a whole session: `Configure` sets
    /// it for the stream, and a job that carries its own overrides that.
    #[tokio::test]
    async fn the_configured_ladder_applies_until_a_job_carries_its_own() {
        use quip_proto::v1::BetaSchedule as Wire;
        let sampler = Arc::new(RangeRecorder(StdMutex::new(Vec::new())));
        let (input, incoming) = mpsc::channel(8);
        let (out, mut replies) = mpsc::channel(8);
        let identity = BackendIdentity {
            features: &[crate::LINEAR_SCHEDULE_FEATURE],
            adapt: crate::adapt::AdaptBounds {
                max_reads: 2,
                ..test_identity().adapt
            },
            ..test_identity()
        };
        let families = generic_table();
        let mut shutdown_deadline = None;
        let session = run_connected_session(
            ReceiverStream::new(incoming),
            out,
            "test",
            &identity,
            &families,
            Arc::clone(&sampler),
            None,
            None,
            &mut shutdown_deadline,
        );
        let coordinator = async move {
            let send = |msg| input.send(Ok(CoordMsg { msg: Some(msg) }));
            send(coord_msg::Msg::Welcome(quip_proto::v1::Welcome {
                protocol_version: quip_protocol::session::PROTOCOL_VERSION,
            }))
            .await
            .unwrap();
            send(coord_msg::Msg::Configure(quip_proto::v1::Configure {
                beta_range: Some(quip_proto::v1::BetaRange {
                    hot: 0.5,
                    cold: 4.0,
                }),
                beta_schedule: Wire::Linear as i32,
                ..Default::default()
            }))
            .await
            .unwrap();
            send(ranged_job(1, None, Wire::Unspecified)).await.unwrap();
            send(ranged_job(2, Some((0.25, 8.0)), Wire::Geometric))
                .await
                .unwrap();
            let mut results = 0;
            while results < 2 {
                if let Some(miner_msg::Msg::Result(_)) = replies.recv().await.unwrap().msg {
                    results += 1;
                }
            }
            send(coord_msg::Msg::Shutdown(quip_proto::v1::Shutdown {
                grace_ms: 200,
            }))
            .await
            .unwrap();
            // Keep the reply channel open until the session has shut down.
            while replies.recv().await.is_some() {}
        };
        let (result, ()) = tokio::time::timeout(Duration::from_secs(10), async {
            tokio::join!(session, coordinator)
        })
        .await
        .unwrap();
        result.unwrap();
        let mut seen = sampler.0.lock().unwrap().clone();
        seen.sort_by_key(|(num_reads, ..)| *num_reads);
        assert_eq!(
            seen,
            vec![
                (1, Some((0.5, 4.0)), crate::BetaSchedule::Linear),
                (2, Some((0.25, 8.0)), crate::BetaSchedule::Geometric)
            ]
        );
    }

    /// A `Configure` ladder this solver cannot run ends the session with a
    /// reason. Dropping it would sample every model on a ladder nobody chose.
    /// The solver here does not list `linear-schedule`.
    #[tokio::test]
    async fn an_unusable_configured_ladder_is_fatal_config_invalid() {
        let sampler = Arc::new(RangeRecorder(StdMutex::new(Vec::new())));
        let (input, incoming) = mpsc::channel(8);
        let (out, mut replies) = mpsc::channel(8);
        let identity = test_identity();
        let families = generic_table();
        let mut shutdown_deadline = None;
        let session = run_connected_session(
            ReceiverStream::new(incoming),
            out,
            "test",
            &identity,
            &families,
            sampler,
            None,
            None,
            &mut shutdown_deadline,
        );
        let coordinator = async move {
            let send = |msg| input.send(Ok(CoordMsg { msg: Some(msg) }));
            send(coord_msg::Msg::Welcome(quip_proto::v1::Welcome {
                protocol_version: quip_protocol::session::PROTOCOL_VERSION,
            }))
            .await
            .unwrap();
            send(coord_msg::Msg::Configure(quip_proto::v1::Configure {
                beta_schedule: quip_proto::v1::BetaSchedule::Linear as i32,
                ..Default::default()
            }))
            .await
            .unwrap();
            let mut fatal = None;
            while let Some(msg) = replies.recv().await {
                match msg.msg {
                    Some(miner_msg::Msg::Fatal(f)) => fatal = Some(f),
                    Some(miner_msg::Msg::Ready(_)) => panic!("Ready after a bad Configure"),
                    _ => {}
                }
            }
            drop(input);
            fatal
        };
        let (result, fatal) = tokio::time::timeout(Duration::from_secs(10), async {
            tokio::join!(session, coordinator)
        })
        .await
        .unwrap();
        assert_eq!(
            fatal.expect("the session explains itself").exit_code,
            ExitCode::ConfigInvalid as u32
        );
        assert_eq!(
            map_err_to_exit(result.unwrap_err(), "test"),
            ExitCode::ConfigInvalid
        );
    }

    /// A later `Configure` resets the ladder defaults and nothing else. The
    /// second one here sets no ladder field, so the next job is back on the
    /// solver default. A second `Ready` would grant credits past the job
    /// channel capacity.
    #[tokio::test]
    async fn a_later_configure_resets_the_ladder_defaults_without_a_second_ready() {
        use quip_proto::v1::BetaSchedule as Wire;
        let sampler = Arc::new(RangeRecorder(StdMutex::new(Vec::new())));
        let (input, incoming) = mpsc::channel(8);
        let (out, mut replies) = mpsc::channel(8);
        let identity = BackendIdentity {
            features: &[crate::LINEAR_SCHEDULE_FEATURE],
            adapt: crate::adapt::AdaptBounds {
                max_reads: 2,
                ..test_identity().adapt
            },
            ..test_identity()
        };
        let families = generic_table();
        let mut shutdown_deadline = None;
        let session = run_connected_session(
            ReceiverStream::new(incoming),
            out,
            "test",
            &identity,
            &families,
            Arc::clone(&sampler),
            None,
            None,
            &mut shutdown_deadline,
        );
        let coordinator = async move {
            let send = |msg| input.send(Ok(CoordMsg { msg: Some(msg) }));
            let mut readies = 0;
            send(coord_msg::Msg::Welcome(quip_proto::v1::Welcome {
                protocol_version: quip_protocol::session::PROTOCOL_VERSION,
            }))
            .await
            .unwrap();
            let configures = [
                quip_proto::v1::Configure {
                    beta_range: Some(quip_proto::v1::BetaRange {
                        hot: 0.5,
                        cold: 4.0,
                    }),
                    beta_schedule: Wire::Linear as i32,
                    ..Default::default()
                },
                quip_proto::v1::Configure::default(),
            ];
            for (configure, num_reads) in configures.into_iter().zip(1..) {
                send(coord_msg::Msg::Configure(configure)).await.unwrap();
                send(ranged_job(num_reads, None, Wire::Unspecified))
                    .await
                    .unwrap();
                loop {
                    match replies.recv().await.unwrap().msg {
                        Some(miner_msg::Msg::Ready(_)) => readies += 1,
                        Some(miner_msg::Msg::Result(_)) => break,
                        _ => {}
                    }
                }
            }
            send(coord_msg::Msg::Shutdown(quip_proto::v1::Shutdown {
                grace_ms: 200,
            }))
            .await
            .unwrap();
            // Keep the reply channel open until the session has shut down.
            while let Some(msg) = replies.recv().await {
                if matches!(msg.msg, Some(miner_msg::Msg::Ready(_))) {
                    readies += 1;
                }
            }
            readies
        };
        let (result, readies) = tokio::time::timeout(Duration::from_secs(10), async {
            tokio::join!(session, coordinator)
        })
        .await
        .unwrap();
        result.unwrap();
        assert_eq!(readies, 1);
        let mut seen = sampler.0.lock().unwrap().clone();
        seen.sort_by_key(|(num_reads, ..)| *num_reads);
        assert_eq!(
            seen,
            vec![
                (1, Some((0.5, 4.0)), crate::BetaSchedule::Linear),
                (2, None, crate::BetaSchedule::Geometric)
            ]
        );
    }

    struct Sampled(StdMutex<Option<tokio::sync::oneshot::Sender<()>>>);
    impl Sampler<crate::coefficient::Milli> for Sampled {
        fn sample(
            &self,
            _: &crate::IsingGraph<crate::coefficient::Milli>,
            _: &crate::SampleParams,
        ) -> Result<Vec<crate::SamplerResult>, crate::SampleError> {
            if let Some(tx) = self.0.lock().unwrap().take() {
                let _ = tx.send(());
            }
            Ok(Vec::new())
        }
    }

    #[tokio::test]
    async fn stalled_outbound_session_ends_within_shutdown_grace() {
        let (input, incoming) = mpsc::channel(1);
        let (out, _stalled_receiver) = mpsc::channel(1);
        out.send(miner(miner_msg::Msg::Ready(Ready {})))
            .await
            .unwrap();
        let (sampled_tx, sampled_rx) = tokio::sync::oneshot::channel();
        let sampler = Arc::new(Sampled(StdMutex::new(Some(sampled_tx))));
        let identity = test_identity();
        let families = generic_table();
        let mut shutdown_deadline = None;
        let session = run_connected_session(
            ReceiverStream::new(incoming),
            out,
            "test",
            &identity,
            &families,
            sampler,
            None,
            None,
            &mut shutdown_deadline,
        );
        let coordinator = async move {
            let send = |msg| input.send(Ok(CoordMsg { msg: Some(msg) }));
            send(coord_msg::Msg::Welcome(quip_proto::v1::Welcome {
                protocol_version: quip_protocol::session::PROTOCOL_VERSION,
            }))
            .await
            .unwrap();
            send(coord_msg::Msg::Configure(
                quip_proto::v1::Configure::default(),
            ))
            .await
            .unwrap();
            // Configure produces two replies. The blocked writer holds one and
            // these pings fill every remaining control slot before lease admission.
            for _ in 0..CTRL_CHANNEL_DEPTH - 1 {
                send(coord_msg::Msg::Ping(quip_proto::v1::Ping {}))
                    .await
                    .unwrap();
            }
            send(coord_msg::Msg::Topology(quip_proto::v1::Topology {
                hash: vec![7; 32],
                nodes: vec![1],
                allowed_h_milli: vec![1000],
                ..Default::default()
            }))
            .await
            .unwrap();
            send(coord_msg::Msg::SetTarget(quip_proto::v1::SetTarget {
                max_energy_milli: i64::MAX,
                min_solutions: 1,
                max_proof_solutions: 1,
                num_reads: 1,
                num_sweeps: 1,
                ..Default::default()
            }))
            .await
            .unwrap();
            let lease = |id| {
                coord_msg::Msg::Job(quip_proto::v1::Job {
                    job_id: vec![id],
                    kind: JobKind::IsingGenerate as i32,
                    generator: Some(quip_proto::v1::IsingProblemGenerator {
                        algorithm: GeneratorAlgorithm::Blake3Chacha8V1 as i32,
                        topology_hash: vec![7; 32],
                        last_proof_block_hash: vec![1; 32],
                        miner_account: vec![2; 32],
                        base_salt: vec![0; 32],
                        salt_count: 10,
                        ..Default::default()
                    }),
                    ..Default::default()
                })
            };
            send(lease(1)).await.unwrap();
            sampled_rx.await.unwrap();
            // The first lease owns the sole permit until its result is written.
            // The second expander closes without dispatching and blocks in send_done.
            send(lease(2)).await.unwrap();
            let start = tokio::time::Instant::now();
            send(coord_msg::Msg::Shutdown(quip_proto::v1::Shutdown {
                grace_ms: 200,
            }))
            .await
            .unwrap();
            start
        };
        let run = async {
            let (result, start) = tokio::join!(session, coordinator);
            assert!(result.is_ok(), "{result:?}");
            assert!(start.elapsed() < Duration::from_millis(1200));
        };
        assert!(
            tokio::time::timeout(Duration::from_secs(10), run)
                .await
                .is_ok(),
            "session never completed shutdown with saturated control and outbound queues"
        );
    }

    fn completed_result(job_id: u8) -> StreamResult {
        StreamResult {
            job_id: pending_id(&[job_id], None),
            outcome: StreamOutcome::Completed(Ok(vec![crate::SamplerResult {
                spins: vec![1i8, -1],
                energy_milli: -1000,
            }])),
            device_access_time_us: 0,
        }
    }

    fn pending_job(watermark: Option<u64>) -> PendingJob<LeaseLink> {
        PendingJob {
            lease: None,
            exact_energy: None,
            offset_milli: 0,
            num_reads: 1,
            num_sweeps: 1,
            started: std::time::Instant::now(),
            max_energy_milli: None,
            min_solutions: 0,
            watermark,
        }
    }

    /// The writer waits, rather than spins, once the read loop is gone while the
    /// sampler still holds `res_tx`.
    ///
    /// That window is every shutdown: `run_session` drops `ctrl_tx` first and
    /// the sampler keeps `res_tx` until its last in-flight job finishes. A
    /// closed `ctrl_rx` completes `recv()` with `None` immediately and forever,
    /// so a `select!` that leaves the branch enabled burns a core for the whole
    /// drain.
    ///
    /// The paused clock is what makes that observable rather than a matter of
    /// opinion: tokio advances a paused clock only while every task is idle, so
    /// a spinning writer stops the sleep below from ever returning and this test
    /// hangs instead of passing.
    #[tokio::test(start_paused = true)]
    async fn writer_parks_when_the_read_loop_closes_before_the_sampler() {
        let WriterHarness {
            res_tx,
            ctrl_tx,
            mut out_rx,
            writer,
            ..
        } = spawn_writer(16);

        // Read loop exits, as it does on Shutdown; the sampler is still working.
        drop(ctrl_tx);
        tokio::time::sleep(Duration::from_secs(30)).await;
        assert!(
            !writer.is_finished(),
            "writer must keep draining results until the sampler releases res_tx"
        );

        // And it is still serving the result side while the control side is shut.
        res_tx
            .send(StreamResult {
                job_id: pending_id(&[1, 2, 3], None),
                outcome: StreamOutcome::Cancelled,
                device_access_time_us: 0,
            })
            .await
            .unwrap();
        let msg = out_rx.recv().await.expect("credit refund reached the wire");
        assert!(
            matches!(msg.msg, Some(miner_msg::Msg::JobRequest(_))),
            "a Cancelled result refunds its credit and sends nothing else"
        );

        // Sampler finishes: both inputs are done, so the writer returns.
        drop(res_tx);
        tokio::time::timeout(Duration::from_secs(5), writer)
            .await
            .expect("writer returned once both inputs closed")
            .expect("writer did not panic");
    }

    fn test_identity() -> BackendIdentity {
        BackendIdentity {
            backend: Backend::Mock,
            algorithm: Algorithm::Sa,
            max_nodes: 100,
            max_edges: 200,
            features: &["streaming"],
            adapt: crate::adapt::AdaptBounds {
                min_sweeps: 1,
                max_sweeps: 1,
                min_reads: 1,
                max_reads: 1,
                reads_solution_min_factor: 1,
                reads_solution_max_factor: 1,
                reads_solution_floor_factor: 0,
            },
            limits: crate::limits::ModelLimits::UNSTATED,
        }
    }

    fn generic_table() -> FamilyTable {
        Declaration::GENERIC.validate().expect("generic is valid")
    }

    /// The bytes a solver with no family declaration advertises. A later
    /// change must leave them as they are.
    #[test]
    fn generic_capabilities_bytes_are_unchanged() {
        use prost::Message as _;
        use std::fmt::Write as _;
        struct Plain;
        impl Sampler for Plain {
            fn sample(
                &self,
                _graph: &crate::ising::IsingGraph,
                _params: &crate::SampleParams,
            ) -> Result<Vec<crate::SamplerResult>, crate::SampleError> {
                Ok(vec![])
            }
        }
        let bytes = advertised_capabilities::<Plain, f64>(&test_identity(), &generic_table())
            .encode_to_vec();
        let hex = bytes.iter().fold(String::new(), |mut out, b| {
            let _ = write!(out, "{b:02x}");
            out
        });
        assert_eq!(
            hex,
            "1a020103206428c801320973747265616d696e6738034001520201065a020102600768019201150a10717569702f636861726765642d6963651201019201180a13717569702f646566656374732d7374617469631201019201150a10717569702f666c6f772d7374617469631201019201140a0f717569702f6963652d6669656c64731201019201130a0e717569702f6963652d676c61737312010192011a0a15717569702f706f6c617269746f6e2d73746174696312010192011b0a16717569702f747769737465642d6963652d64696d657212010192011f0a1a717569702f74776f2d636f6d6d6f646974792d726f7574696e67120101"
        );
    }

    #[test]
    fn declared_solve_options_reach_the_message_and_the_printer() {
        use crate::OptionDecl;
        use quip_proto::v1::OptionType;
        struct WithOptions;
        impl Sampler for WithOptions {
            fn sample(
                &self,
                _graph: &crate::ising::IsingGraph,
                _params: &crate::SampleParams,
            ) -> Result<Vec<crate::SamplerResult>, crate::SampleError> {
                Ok(vec![])
            }
            fn solve_options() -> &'static [OptionDecl] {
                &[
                    OptionDecl {
                        name: "restarts",
                        kind: OptionType::Int,
                    },
                    OptionDecl {
                        name: "mode",
                        kind: OptionType::String,
                    },
                ]
            }
        }
        let caps = capabilities_for::<WithOptions, f64>(&test_identity()).expect("valid");
        let listed: Vec<_> = caps
            .solve_options
            .iter()
            .map(|o| (o.name.as_str(), o.r#type()))
            .collect();
        assert_eq!(
            listed,
            [("restarts", OptionType::Int), ("mode", OptionType::String)]
        );
        let v: serde_json::Value =
            serde_json::from_str(&capabilities_json_from(&caps)).expect("printer emits JSON");
        assert_eq!(
            v.get("solveOptions").expect("solveOptions"),
            &serde_json::json!([
                {"name": "restarts", "type": "OPTION_TYPE_INT"},
                {"name": "mode", "type": "OPTION_TYPE_STRING"}
            ])
        );
    }

    #[test]
    fn capabilities_constructor_matches_the_printer() {
        let id = test_identity();
        let c = capabilities(&id, 4);
        let v: serde_json::Value =
            serde_json::from_str(&capabilities_json_from(&c)).expect("printer emits JSON");
        assert_eq!(
            v.get("backend"),
            Some(&serde_json::json!(backend_name(c.backend())))
        );
        assert_eq!(
            v.get("algorithm"),
            Some(&serde_json::json!(algorithm_name(c.algorithm())))
        );
        assert_eq!(v.get("maxNodes"), Some(&serde_json::json!(c.max_nodes)));
        assert_eq!(v.get("maxEdges"), Some(&serde_json::json!(c.max_edges)));
        assert_eq!(
            v.get("protocolVersion"),
            Some(&serde_json::json!(c.protocol_version))
        );
        assert_eq!(
            v.get("streamWidth"),
            Some(&serde_json::json!(c.stream_width))
        );
        assert_eq!(v.get("features"), Some(&serde_json::json!(["streaming"])));
        assert_eq!(
            v.get("supportedKinds"),
            Some(&serde_json::json!(["ISING_SAMPLE", "ISING_GENERATE"]))
        );
        assert_eq!(
            c.supported_kinds,
            vec![JobKind::IsingSample as i32, JobKind::IsingGenerate as i32]
        );
        assert_eq!(c.features, vec!["streaming"]);
        assert_eq!(c.native_topology_hash, None);
    }

    #[test]
    fn the_capabilities_printer_handles_optional_and_escaped_fields() {
        // A quote in a feature is escaped, so the JSON stays valid.
        let id = BackendIdentity {
            features: &[r#"has"quote"#],
            ..test_identity()
        };
        let json = capabilities_json_from(&capabilities(&id, 1));
        let v: serde_json::Value =
            serde_json::from_str(&json).expect("quoted feature must produce valid JSON");
        assert_eq!(v.get("features"), Some(&serde_json::json!(["has\"quote"])));

        // Unset limits are omitted, as protobuf JSON omits an unset optional
        // field; set ones keep their value, `0` included, because `0`
        // (unbounded) and absent (no claim) mean different things.
        let unset = capabilities_json_from(&capabilities(&test_identity(), 1));
        let v: serde_json::Value = serde_json::from_str(&unset).expect("JSON");
        for key in ["maxDegree", "maxLocalFieldMilli", "exactResolutionMilli"] {
            assert!(v.get(key).is_none(), "{key} must be omitted when unset");
        }

        let id = BackendIdentity {
            limits: crate::limits::ModelLimits {
                max_degree: Some(20),
                max_local_field_milli: Some(0),
                exact_resolution_milli: Some(1000),
            },
            ..test_identity()
        };
        let c = capabilities(&id, 1);
        assert_eq!(c.max_degree, Some(20));
        assert_eq!(c.max_local_field_milli, Some(0));
        assert_eq!(c.exact_resolution_milli, Some(1000));
        let v: serde_json::Value = serde_json::from_str(&capabilities_json_from(&c)).expect("JSON");
        assert_eq!(v.get("maxDegree"), Some(&serde_json::json!(20)));
        assert_eq!(v.get("maxLocalFieldMilli"), Some(&serde_json::json!(0)));
        assert_eq!(
            v.get("exactResolutionMilli"),
            Some(&serde_json::json!(1000))
        );

        // `--capabilities` has no path that sets the native topology hash.
        // Build the JSON view from a Capabilities that carries one.
        let mut c = capabilities(&test_identity(), 1);
        c.native_topology_hash = Some(vec![1, 2, 3]);
        let json = capabilities_json_from(&c);
        let v: serde_json::Value = serde_json::from_str(&json).expect("printer emits JSON");
        let hash = v.get("nativeTopologyHash").expect("field present");
        assert!(
            hash.is_string(),
            "protobuf JSON maps bytes to a base64 string"
        );
        assert!(!hash.is_array(), "must not emit a JSON number array");
        assert_eq!(hash, &serde_json::json!("AQID"));
    }

    struct FailWrite(std::io::ErrorKind);

    impl Write for FailWrite {
        fn write(&mut self, _buf: &[u8]) -> std::io::Result<usize> {
            Err(std::io::Error::new(self.0, "test write failure"))
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// A continuously non-empty result queue must not starve control replies.
    ///
    /// `biased` puts results first, which is right until the sampler is fast
    /// enough that the result branch is always ready. A coordinator that sends
    /// `Cancel` and waits for the `Status` ack, or `Ping` and waits for the
    /// reply, then waits behind every result the miner has yet to produce. With
    /// the queue pre-filled, the unbounded version answers only after all 64.
    #[tokio::test]
    async fn control_replies_are_not_starved_by_a_busy_result_queue() {
        let harness = spawn_writer(128);
        let WriterHarness {
            res_tx,
            ctrl_tx,
            mut out_rx,
            writer,
            ..
        } = harness;

        // Fill the result queue, then queue one control reply behind it.
        for i in 0..64u8 {
            res_tx.send(completed_result(i)).await.expect("send result");
        }
        ctrl_tx
            .send(status_msg("miner", 0, 0.0, 0, None).into())
            .await
            .expect("send status");

        // Position of the Status among the outbound messages. Each Cancelled
        // result emits one JobRequest, so the index counts results served
        // before the control queue was.
        let mut index = 0_u32;
        loop {
            let msg = out_rx.recv().await.expect("writer keeps sending");
            if matches!(msg.msg, Some(miner_msg::Msg::Status(_))) {
                break;
            }
            index = index.saturating_add(1);
        }
        // An absolute bound, deliberately not written in terms of
        // RESULT_BATCH: expressing it relative to the constant would let a
        // raised constant make this assertion vacuous, which is exactly the
        // regression it exists to catch.
        assert!(
            index <= 16,
            "a control reply waited behind {index} results; RESULT_BATCH is {RESULT_BATCH}"
        );

        drop(res_tx);
        drop(ctrl_tx);
        let _ = tokio::time::timeout(Duration::from_secs(5), writer).await;
    }

    /// SPEC section 5, defence in depth: a `Result` whose generation was
    /// cancelled must not reach the wire even when the backend produced one.
    /// A backend that only checks the watermark at dequeue does exactly that.
    ///
    /// The second row is the same job with nothing cancelled, which still
    /// reports its `Result`. Without it the first row passes on a writer that
    /// drops every result.
    #[tokio::test]
    async fn the_writer_reports_live_generations_and_drops_cancelled_ones() {
        // (label, cancel through this generation, the job is dropped)
        for (label, cancel_through, dropped) in [
            ("cancelled generation", Some(4), true),
            ("live generation", None, false),
        ] {
            let WriterHarness {
                res_tx,
                ctrl_tx,
                mut out_rx,
                pending,
                cancel,
                writer,
                ..
            } = spawn_writer(16);

            {
                let mut p = pending
                    .lock()
                    .unwrap_or_else(|e| panic!("{label}: pending mutex: {e}"));
                let _ = p.insert(pending_id(&[7], None), pending_job(Some(4)));
            }
            if let Some(point) = cancel_through {
                cancel.cancel_through(point);
            }
            res_tx
                .send(completed_result(7))
                .await
                .unwrap_or_else(|e| panic!("{label}: send result: {e}"));

            let first = out_rx
                .recv()
                .await
                .unwrap_or_else(|| panic!("{label}: writer sent no reply"));
            if dropped {
                assert!(
                    matches!(first.msg, Some(miner_msg::Msg::JobRequest(jr)) if jr.credits == 1),
                    "{label}: a cancelled job refunds exactly one credit and sends no Result"
                );

                // Nothing else follows: no Result, no Reject.
                drop(res_tx);
                drop(ctrl_tx);
                assert!(
                    out_rx.recv().await.is_none(),
                    "{label}: a cancelled generation must produce no further outbound message"
                );
            } else {
                assert!(
                    matches!(first.msg, Some(miner_msg::Msg::Result(_))),
                    "{label}: a live generation must report its Result"
                );
                drop(res_tx);
                drop(ctrl_tx);
            }
            let _ = tokio::time::timeout(Duration::from_secs(5), writer).await;
        }
    }

    /// A panicking writer must not read as a clean session.
    ///
    /// The `JoinHandle` result used to be discarded on both paths, so a miner
    /// whose outbound half died mid-session still exited 0 and its supervisor
    /// saw a normal stop.
    #[tokio::test]
    async fn a_writer_panic_maps_to_internal_fatal() {
        let handle = tokio::spawn(async { panic!("writer exploded") });
        let err = handle.await.expect_err("the task panicked");
        let detail = join_error_message(err);
        assert!(
            detail.contains("panicked") && detail.contains("writer exploded"),
            "the panic payload must survive into the message: {detail}"
        );
        assert_eq!(
            map_err_to_exit(
                SessionExit::new(ExitCode::InternalFatal, detail).into(),
                "test"
            ),
            ExitCode::InternalFatal
        );
    }

    /// Every `SessionError` must reach its documented exit code after being
    /// boxed as `dyn Error`, which is the only shape `run_code` ever sees.
    ///
    /// A `SessionExit` carries its own code, so those exits do not depend on
    /// the wording of anyone's `Display`.
    ///
    /// The text-matching fallback still has to work: errors from crates this
    /// one does not own arrive with the concrete type erased. The fallback
    /// strings are the two `SessionError` `Display` forms, so a reword there
    /// fails here rather than silently turning a token failure into exit 70.
    #[test]
    fn boxed_session_errors_map_to_their_exit_codes() {
        let rows: [(&str, Box<dyn std::error::Error>, ExitCode); 9] = [
            (
                "missing token",
                Box::new(SessionError::MissingToken),
                ExitCode::TokenRejected,
            ),
            (
                "bad welcome 0",
                Box::new(SessionError::BadWelcome(0)),
                ExitCode::ConfigInvalid,
            ),
            (
                "bad welcome 2",
                Box::new(SessionError::BadWelcome(2)),
                ExitCode::ConfigInvalid,
            ),
            (
                "exit with token rejected",
                SessionExit::new(ExitCode::TokenRejected, "coordinator went away").into(),
                ExitCode::TokenRejected,
            ),
            (
                "exit with internal fatal",
                SessionExit::new(ExitCode::InternalFatal, "coordinator went away").into(),
                ExitCode::InternalFatal,
            ),
            (
                "exit with config invalid",
                SessionExit::new(ExitCode::ConfigInvalid, "coordinator went away").into(),
                ExitCode::ConfigInvalid,
            ),
            (
                "erased missing token",
                SessionError::MissingToken.to_string().into(),
                ExitCode::TokenRejected,
            ),
            (
                "erased bad welcome",
                SessionError::BadWelcome(9).to_string().into(),
                ExitCode::ConfigInvalid,
            ),
            // Anything else is an internal fault, not a guess.
            (
                "erased other",
                "transport closed".to_owned().into(),
                ExitCode::InternalFatal,
            ),
        ];
        for (label, boxed, want) in rows {
            assert_eq!(map_err_to_exit(boxed, "test"), want, "{label}");
        }
    }

    /// `--capabilities` and the in-session reply are one message, so they carry
    /// one `stream_width`. The flag used to hardcode `1` while the session
    /// reported the live width.
    #[test]
    fn both_capabilities_answers_carry_the_declared_stream_width() {
        struct WideSampler;
        impl Sampler for WideSampler {
            fn sample(
                &self,
                _graph: &crate::IsingGraph,
                _params: &crate::ising::SampleParams,
            ) -> Result<Vec<crate::SamplerResult>, crate::SampleError> {
                Ok(vec![])
            }
            fn stream_width(&self) -> usize {
                8
            }
            fn declared_stream_width() -> u32 {
                8
            }
        }

        let id = test_identity();
        // What GetCapabilities replies with.
        let reply = advertised_capabilities::<WideSampler, f64>(&id, &generic_table());
        assert_eq!(reply.stream_width, 8);
        // What `--capabilities` prints, from the same function.
        let v: serde_json::Value =
            serde_json::from_str(&capabilities_json_from(&reply)).expect("printer emits JSON");
        assert_eq!(v.get("streamWidth"), Some(&serde_json::json!(8)));
        // And the features the identity declares travel with it.
        assert_eq!(reply.features, vec!["streaming"]);
    }

    /// `initial-spins` is derived from `accepts_warm_start`, once, so the
    /// advertisement cannot drift from the behaviour.
    #[test]
    fn a_warm_sampler_advertises_initial_spins_once() {
        struct Warm;
        impl Sampler for Warm {
            fn sample(
                &self,
                _graph: &crate::IsingGraph,
                _params: &crate::ising::SampleParams,
            ) -> Result<Vec<crate::SamplerResult>, crate::SampleError> {
                Ok(vec![])
            }
            fn accepts_warm_start() -> bool {
                true
            }
        }
        struct Cold;
        impl Sampler for Cold {
            fn sample(
                &self,
                _graph: &crate::IsingGraph,
                _params: &crate::ising::SampleParams,
            ) -> Result<Vec<crate::SamplerResult>, crate::SampleError> {
                Ok(vec![])
            }
        }

        let id = test_identity();
        assert_eq!(
            advertised_capabilities::<Warm, f64>(&id, &generic_table()).features,
            vec!["streaming", INITIAL_SPINS_FEATURE]
        );
        assert_eq!(
            advertised_capabilities::<Cold, f64>(&id, &generic_table()).features,
            vec!["streaming"]
        );
        // An identity that already lists the feature does not get it twice.
        let listed = BackendIdentity {
            features: &[INITIAL_SPINS_FEATURE],
            ..test_identity()
        };
        assert_eq!(
            advertised_features::<Warm, f64>(&listed),
            vec![INITIAL_SPINS_FEATURE]
        );
    }

    /// `calibrate` follows `accepts_calibrate` alone: added once when the
    /// sampler serves the exchange, and dropped from an identity that lists it
    /// for a sampler that does not.
    #[test]
    fn the_calibrate_feature_follows_accepts_calibrate() {
        struct Calibrating;
        impl Sampler for Calibrating {
            fn sample(
                &self,
                _graph: &crate::IsingGraph,
                _params: &crate::ising::SampleParams,
            ) -> Result<Vec<crate::SamplerResult>, crate::SampleError> {
                Ok(vec![])
            }
            fn accepts_calibrate() -> bool {
                true
            }
        }
        struct Plain;
        impl Sampler for Plain {
            fn sample(
                &self,
                _graph: &crate::IsingGraph,
                _params: &crate::ising::SampleParams,
            ) -> Result<Vec<crate::SamplerResult>, crate::SampleError> {
                Ok(vec![])
            }
        }

        let id = test_identity();
        assert_eq!(
            advertised_capabilities::<Calibrating, f64>(&id, &generic_table()).features,
            vec!["streaming", CALIBRATE_FEATURE]
        );
        assert_eq!(
            advertised_capabilities::<Plain, f64>(&id, &generic_table()).features,
            vec!["streaming"]
        );
        let listed = BackendIdentity {
            features: &[CALIBRATE_FEATURE, "streaming"],
            ..test_identity()
        };
        assert_eq!(
            advertised_features::<Calibrating, f64>(&listed),
            vec![CALIBRATE_FEATURE, "streaming"]
        );
        assert_eq!(
            advertised_features::<Plain, f64>(&listed),
            vec!["streaming"]
        );
    }

    #[test]
    fn write_and_map_treats_broken_pipe_as_clean_and_other_errors_as_fatal() {
        // Bytes must be non-empty: write_all returns Ok on an empty slice
        // without calling write.
        assert_eq!(
            write_and_map(&mut FailWrite(std::io::ErrorKind::BrokenPipe), b"x"),
            ExitCode::Clean
        );
        assert_eq!(
            write_and_map(&mut FailWrite(std::io::ErrorKind::Other), b"x"),
            ExitCode::InternalFatal
        );
    }

    struct WrongNarrow;
    impl Sampler<crate::coefficient::Fixed<i8, 1>> for WrongNarrow {
        fn sample(
            &self,
            graph: &crate::IsingGraph<crate::coefficient::Fixed<i8, 1>>,
            _: &crate::SampleParams,
        ) -> Result<Vec<crate::SamplerResult>, crate::SampleError> {
            Ok(vec![crate::SamplerResult {
                spins: vec![1; graph.num_nodes()],
                energy_milli: 777,
            }])
        }
        fn accepts_warm_start() -> bool {
            true
        }
    }

    #[tokio::test]
    #[expect(
        clippy::too_many_lines,
        clippy::panic_in_result_fn,
        reason = "one end-to-end test asserts both stream paths and returns fixture errors"
    )]
    async fn lossy_plain_and_warm_results_are_rescored_out_of_order(
    ) -> Result<(), Box<dyn std::error::Error>> {
        use crate::coefficient::Fixed;
        let WriterHarness {
            res_tx,
            ctrl_tx,
            mut out_rx,
            pending,
            writer,
            ..
        } = spawn_writer(16);
        let id = BackendIdentity {
            backend: Backend::Mock,
            algorithm: Algorithm::Sa,
            max_nodes: 0,
            max_edges: 0,
            features: &[],
            adapt: crate::adapt::AdaptBounds {
                min_sweeps: 1,
                max_sweeps: 1,
                min_reads: 1,
                max_reads: 1,
                reads_solution_min_factor: 1,
                reads_solution_max_factor: 1,
                reads_solution_floor_factor: 0,
            },
            limits: crate::limits::ModelLimits::UNSTATED,
        };
        assert!(
            advertised_features::<WrongNarrow, Fixed<i8, 1>>(&id).contains(&INITIAL_SPINS_FEATURE)
        );
        let mut jobs = Vec::new();
        for (key, coefficient) in [(1_u8, 499), (2, -501), (3, 1000)] {
            let incoming = quip_proto::v1::Job {
                job_id: vec![key],
                kind: JobKind::IsingSample as i32,
                ising: Some(quip_proto::v1::IsingProblem {
                    encoding: CoefficientEncoding::I32 as i32,
                    scale: 1000,
                    h: quip_protocol::wire::encode_i32_le(&[coefficient]),
                    num_reads: 1,
                    initial_spins: if key == 2 { vec![vec![1]] } else { vec![] },
                    ..Default::default()
                }),
                ..Default::default()
            };
            let Prepared::Sample {
                mut job,
                warm_start,
                exact_energy,
                ..
            } = prepare_job(
                incoming,
                &WrongNarrow,
                &id,
                &Declaration::GENERIC.validate()?,
                1,
                None,
                SessionLadder::default(),
                None,
                None,
            )
            else {
                return Err("valid fixture must prepare".into());
            };
            assert_eq!(exact_energy.is_some(), key != 3);
            let mut entry = pending_job(None);
            entry.exact_energy = exact_energy;
            let _ = pending
                .lock()
                .expect("mutex")
                .insert(pending_id(&[key], None), entry);
            job.job_id = pending_id(&job.job_id, None);
            jobs.push((job, warm_start));
        }
        // Reverse completion order and use a different stream method for each job.
        for (job, warm_start) in jobs.into_iter().rev() {
            let warm = warm_start.is_some();
            let out = res_tx.clone();
            if warm {
                let (tx, rx) = mpsc::channel(1);
                tx.send(WarmStreamJob {
                    job,
                    warm_start,
                    family: None,
                })
                .await
                .expect("warm job");
                drop(tx);
                tokio::task::spawn_blocking(move || {
                    WrongNarrow.sample_stream_warm(rx, out, CancelToken::default());
                })
                .await
                .expect("warm worker");
            } else {
                let (tx, rx) = mpsc::channel(1);
                tx.send(job).await.expect("plain job");
                drop(tx);
                tokio::task::spawn_blocking(move || {
                    WrongNarrow.sample_stream(rx, out, CancelToken::default());
                })
                .await
                .expect("plain worker");
            }
        }
        drop(res_tx);
        drop(ctrl_tx);
        let mut energies = Vec::new();
        let mut credits = 0;
        while let Some(msg) = out_rx.recv().await {
            match msg.msg {
                Some(miner_msg::Msg::Result(result)) => {
                    energies.push((
                        result.job_id,
                        result.solutions.first().map(|r| r.energy_milli),
                    ));
                }
                Some(miner_msg::Msg::JobRequest(request)) => credits += request.credits,
                _ => {}
            }
        }
        writer.await.expect("writer");
        assert_eq!(
            energies,
            vec![
                (vec![3], Some(777)),
                (vec![2], Some(-501)),
                (vec![1], Some(499))
            ]
        );
        assert_eq!(credits, 3);
        assert!(pending.lock().expect("mutex").is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn lossy_writer_missing_pending_job_is_a_device_fault() {
        let WriterHarness {
            res_tx,
            ctrl_tx,
            mut out_rx,
            pending,
            writer,
            ..
        } = spawn_writer_for::<crate::coefficient::Fixed<i8, 1>>(16);
        assert!(pending.lock().unwrap().is_empty());
        res_tx.send(completed_result(1)).await.unwrap();
        drop(res_tx);
        drop(ctrl_tx);

        let mut results = 0;
        let mut credits = 0;
        let mut fatals = Vec::new();
        let mut rejects = Vec::new();
        while let Some(msg) = out_rx.recv().await {
            match msg.msg {
                Some(miner_msg::Msg::Result(_)) => results += 1,
                Some(miner_msg::Msg::JobRequest(request)) => credits += request.credits,
                Some(miner_msg::Msg::Fatal(fatal)) => fatals.push(fatal),
                Some(miner_msg::Msg::Reject(reject)) => rejects.push(reject),
                _ => {}
            }
        }
        writer.await.unwrap();
        assert_eq!(
            (results, credits, fatals.len(), rejects.len()),
            (0, 0, 1, 1)
        );
        let fatal = fatals.first().unwrap();
        assert_eq!(fatal.exit_code, ExitCode::InternalFatal as u32);
        assert!(fatal.restart_required);
        let reject = rejects.first().unwrap();
        assert_eq!(reject.job_id, vec![1]);
        assert_eq!(
            reject.reason,
            quip_proto::v1::RejectReason::Overloaded as i32
        );
    }

    #[tokio::test]
    async fn lossy_cancellation_and_device_fault_release_pending_state() {
        use crate::job::ExactEnergy;
        let WriterHarness {
            res_tx,
            ctrl_tx,
            mut out_rx,
            pending,
            cancel,
            writer,
            ..
        } = spawn_writer(16);
        for key in [1_u8, 2] {
            let mut entry = pending_job(Some(1));
            entry.exact_energy = Some(ExactEnergy::new(vec![499], vec![], Arc::new([])));
            let _ = pending
                .lock()
                .expect("mutex")
                .insert(pending_id(&[key], None), entry);
        }
        cancel.cancel_through(1);
        res_tx
            .send(completed_result(1))
            .await
            .expect("late completion");
        res_tx
            .send(StreamResult {
                job_id: pending_id(&[2], None),
                device_access_time_us: 0,
                outcome: StreamOutcome::Completed(Err(crate::SampleError::DeviceFault(
                    "device".into(),
                ))),
            })
            .await
            .expect("fault");
        drop(res_tx);
        drop(ctrl_tx);
        let mut results = 0;
        let mut credits = 0;
        let mut fatals = 0;
        while let Some(msg) = out_rx.recv().await {
            match msg.msg {
                Some(miner_msg::Msg::Result(_)) => results += 1,
                Some(miner_msg::Msg::JobRequest(request)) => credits += request.credits,
                Some(miner_msg::Msg::Fatal(_)) => fatals += 1,
                _ => {}
            }
        }
        writer.await.expect("writer");
        assert_eq!((results, credits, fatals), (0, 1, 1));
        assert!(pending.lock().expect("mutex").is_empty());
    }

    #[test]
    fn per_job_scoring_requires_metadata_only_for_lossy_problems() {
        let mut entry = pending_job(None);
        for (original, expected) in [(Some(499), 499), (None, 777)] {
            entry.exact_energy = original.map(|m| ExactEnergy::new(vec![m], vec![], Arc::new([])));
            let mut result = completed_result(1);
            result.outcome = StreamOutcome::Completed(Ok(vec![crate::SamplerResult {
                spins: vec![1],
                energy_milli: 777,
            }]));
            rescore_result(&mut result, Some(&entry), entry.exact_energy.is_some());
            let StreamOutcome::Completed(Ok(reads)) = result.outcome else {
                panic!("valid result must remain successful");
            };
            assert_eq!(reads.first().map(|read| read.energy_milli), Some(expected));
        }
        let mut exact = completed_result(1);
        rescore_result(&mut exact, None, false);
        assert!(matches!(exact.outcome, StreamOutcome::Completed(Ok(_))));
    }

    #[tokio::test(start_paused = true)]
    async fn the_offset_is_added_after_exact_rescoring() {
        let mut harness = spawn_writer(4);
        let (link, _state) = lease::test_link();
        let internal_id = pending_id(b"lease", Some(0));
        let _ = harness.pending.lock().unwrap().insert(
            internal_id.clone(),
            PendingJob {
                lease: Some(link),
                exact_energy: Some(ExactEnergy::new(vec![-700], vec![], Arc::new([]))),
                offset_milli: 500,
                ..pending_job(None)
            },
        );
        harness
            .res_tx
            .send(StreamResult {
                job_id: internal_id,
                outcome: StreamOutcome::Completed(Ok(vec![crate::SamplerResult {
                    spins: vec![1],
                    energy_milli: 12_345,
                }])),
                device_access_time_us: 0,
            })
            .await
            .unwrap();
        let Some(miner_msg::Msg::Result(result)) = harness.out_rx.recv().await.unwrap().msg else {
            panic!("expected the salt's Result");
        };
        assert_eq!(
            result
                .solutions
                .iter()
                .map(|s| s.energy_milli)
                .collect::<Vec<_>>(),
            vec![-700 + 500],
            "rescore, then the offset"
        );
        assert!(matches!(
            harness.out_rx.recv().await.unwrap().msg,
            Some(miner_msg::Msg::LeaseDone(done)) if done.best_energy_milli == -200
        ));
        drop(harness.res_tx);
        drop(harness.ctrl_tx);
        harness.writer.await.unwrap();
    }

    #[test]
    fn plain_entries_add_no_offset() {
        let plain = PendingJob {
            offset_milli: 500,
            ..pending_job(None)
        };
        let mut result = completed_result(1);
        result.outcome = StreamOutcome::Completed(Ok(vec![crate::SamplerResult {
            spins: vec![1],
            energy_milli: -1000,
        }]));
        add_offset(&mut result, Some(&plain));
        let StreamOutcome::Completed(Ok(reads)) = result.outcome else {
            panic!("valid result must remain successful");
        };
        assert_eq!(reads.first().map(|r| r.energy_milli), Some(-1000));
        let mut orphan = completed_result(1);
        add_offset(&mut orphan, None);
        assert!(matches!(orphan.outcome, StreamOutcome::Completed(Ok(_))));
    }

    // Family declarations. Constants as in `tests/family_capabilities.rs`.
    #[expect(
        clippy::indexing_slicing,
        reason = "test asserts on fixed-size results; an out-of-range index is the failure"
    )]
    mod families {
        use super::*;
        use crate::families::FamilyClaim;
        use crate::ising_generators::descriptor::{params_digest, Contract, Params};
        use crate::ising_generators::family::{BaseTopology, Construction, InstanceBody, Streams};
        use crate::ising_generators::instance::{Instance, InstanceLimits};
        use crate::ising_generators::registry::CONTRACTS;
        use crate::ising_generators::Code;
        use quip_solver_conformance::families::layered::{example_size_bounds, UNIFORM_FIELD};
        use std::sync::atomic::AtomicBool;

        const ZERO_FIELD_PARAMS: [u8; 19] =
            [0x01, 1, 0, 2, 0, 0, 0, 2, 0, 2, 0, 4, 0, 0, 0, 0, 0, 0, 0];

        const fn contract(revision: u32) -> Contract {
            Contract {
                family_id: "vectors/uniform-field",
                revision,
                schema: UNIFORM_FIELD,
                metadata_kinds: &[],
                limits: InstanceLimits::FAM_37,
                size_bounds: example_size_bounds,
                construction: Some(&TRIVIAL),
            }
        }

        fn accept_topology(_: &Params<'_>, _: &BaseTopology) -> bool {
            true
        }

        fn no_instance(
            _: &Params<'_>,
            _: &BaseTopology,
            _: &mut Streams<'_>,
        ) -> Result<InstanceBody, Code> {
            Err(Code::NoInstance)
        }

        fn accept_metadata(_: &Params<'_>, _: &Instance) -> bool {
            true
        }

        static TRIVIAL: Construction = Construction {
            labels: &[],
            check_topology: accept_topology,
            generate: no_instance,
            check_metadata: accept_metadata,
            feasible: None,
        };

        const UNIFORM_V1: Contract = contract(1);

        const GENERATED_CLAIMS: &[FamilyClaim] = &[FamilyClaim {
            revisions: &[UNIFORM_V1],
            only_params: &[&ZERO_FIELD_PARAMS],
        }];
        const ACCEPTED_CLAIMS: &[FamilyClaim] = &[FamilyClaim {
            revisions: &[UNIFORM_V1],
            only_params: &[],
        }];

        const FULL: Declaration = Declaration {
            solver_id: "quip-mock/families",
            generated: GENERATED_CLAIMS,
            accepted: ACCEPTED_CLAIMS,
        };
        const ACCEPT_ONLY: Declaration = Declaration {
            solver_id: "",
            generated: &[],
            accepted: ACCEPTED_CLAIMS,
        };
        const INVALID: Declaration = Declaration {
            solver_id: "Bad",
            generated: &[],
            accepted: &[],
        };

        static OPENED: AtomicBool = AtomicBool::new(false);

        macro_rules! sampler {
            ($name:ident, $decl:expr $(, width $width:expr)?) => {
                struct $name;
                impl Sampler for $name {
                    fn sample(
                        &self,
                        _graph: &crate::IsingGraph,
                        _params: &crate::SampleParams,
                    ) -> Result<Vec<crate::SamplerResult>, crate::SampleError> {
                        Ok(vec![])
                    }
                    fn declaration() -> Declaration {
                        $decl
                    }
                    $(
                        fn declared_stream_width() -> u32 {
                            $width
                        }
                    )?
                }
            };
        }

        sampler!(Generic, Declaration::GENERIC);
        sampler!(Full, FULL);
        sampler!(AcceptOnly, ACCEPT_ONLY);
        sampler!(Invalid, INVALID);
        sampler!(FullDeviceWidth, FULL, width 0);

        macro_rules! declining_sampler {
            ($name:ident, $decl:expr) => {
                struct $name;
                impl Sampler for $name {
                    fn sample(
                        &self,
                        _graph: &crate::IsingGraph,
                        _params: &crate::SampleParams,
                    ) -> Result<Vec<crate::SamplerResult>, crate::SampleError> {
                        Ok(vec![])
                    }
                    fn declaration() -> Declaration {
                        $decl
                    }
                    fn accepts_leases() -> bool {
                        false
                    }
                }
            };
        }

        declining_sampler!(Declines, ACCEPT_ONLY);
        declining_sampler!(DeclinesButGenerates, FULL);

        fn caps_of<S: Sampler>() -> Capabilities {
            let table = S::declaration().validate().expect("valid declaration");
            advertised_capabilities::<S, f64>(&test_identity(), &table)
        }

        fn json_of(caps: &Capabilities) -> serde_json::Value {
            serde_json::from_str(&capabilities_json_from(caps)).expect("printer emits JSON")
        }

        #[test]
        fn family_fields_reach_capabilities_and_its_json() {
            let caps = caps_of::<Full>();
            let digest = params_digest(&ZERO_FIELD_PARAMS);
            let registered = CONTRACTS.len();
            assert_eq!(caps.solver_id, "quip-mock/families");
            // The declared entry first, then one default entry per registered family.
            assert_eq!(caps.generated_families.len(), 1 + registered);
            assert_eq!(
                caps.generated_families[0].family_id,
                "vectors/uniform-field"
            );
            assert_eq!(caps.generated_families[0].revisions, [1]);
            assert_eq!(caps.generated_families[0].params_digests, [digest.to_vec()]);
            assert_eq!(caps.accepted_families.len(), 1);
            assert!(caps.accepted_families[0].params_digests.is_empty());

            let v = json_of(&caps);
            assert_eq!(v["solverId"], "quip-mock/families");
            assert_eq!(
                v["generatedFamilies"][0],
                serde_json::json!({
                    "familyId": "vectors/uniform-field",
                    "revisions": [1],
                    "paramsDigests": [STANDARD.encode(digest)],
                })
            );
            assert_eq!(
                v["acceptedFamilies"],
                serde_json::json!([{"familyId": "vectors/uniform-field", "revisions": [1]}])
            );

            let generic = json_of(&caps_of::<Generic>());
            for key in ["solverId", "acceptedFamilies"] {
                assert!(generic.get(key).is_none(), "{key} present in generic JSON");
            }
            assert_eq!(
                generic["generatedFamilies"].as_array().map(Vec::len),
                Some(registered),
                "the default path lists every registered family"
            );
        }

        #[test]
        fn generators_list_the_family_algorithm_iff_generated() {
            let legacy = GeneratorAlgorithm::Blake3Chacha8V1 as i32;
            let family = GeneratorAlgorithm::FamilyChacha8V1 as i32;
            // The default session path generates every registered family, so
            // every binary lists the family algorithm.
            assert_eq!(caps_of::<Generic>().generators, [legacy, family]);
            assert_eq!(caps_of::<AcceptOnly>().generators, [legacy, family]);
            assert_eq!(caps_of::<Full>().generators, [legacy, family]);
        }

        /// `Blake3Chacha8V1` is advertised only by a solver that accepts
        /// leases, and `FamilyChacha8V1` only when it generates families.
        #[test]
        fn generators_follow_lease_acceptance_and_generated_families() {
            let kinds = |caps: &Capabilities| caps.supported_kinds.clone();
            let accepting = caps_of::<Generic>();
            assert_eq!(
                kinds(&accepting),
                [JobKind::IsingSample as i32, JobKind::IsingGenerate as i32]
            );
            assert!(!accepting.generated_families.is_empty());
            assert!(accepting
                .generators
                .contains(&(GeneratorAlgorithm::Blake3Chacha8V1 as i32)));
            assert!(accepting
                .generators
                .contains(&(GeneratorAlgorithm::FamilyChacha8V1 as i32)));

            let declining = caps_of::<Declines>();
            assert_eq!(kinds(&declining), [JobKind::IsingSample as i32]);
            assert!(declining.generators.is_empty());
            assert!(declining.generated_families.is_empty());
            assert_eq!(
                declining.accepted_families.len(),
                1,
                "accepted is unchanged"
            );
            assert_eq!(
                declining.accepted_families,
                caps_of::<AcceptOnly>().accepted_families
            );
        }

        #[test]
        fn the_printer_reflects_a_declined_lease() {
            let v = json_of(&caps_of::<Declines>());
            assert_eq!(v["supportedKinds"], serde_json::json!(["ISING_SAMPLE"]));
            assert_eq!(v["generators"], serde_json::json!([]));
            assert!(v.get("generatedFamilies").is_none());
            assert!(v.get("acceptedFamilies").is_some());
        }

        #[test]
        fn generated_families_on_a_declining_sampler_are_invalid() {
            assert_eq!(
                capabilities_for::<DeclinesButGenerates, f64>(&test_identity()),
                Err(DeclarationError::GeneratedWithoutLeases)
            );
            assert!(capabilities_for::<Declines, f64>(&test_identity()).is_ok());
            assert!(capabilities_for::<Full, f64>(&test_identity()).is_ok());
        }

        #[test]
        fn a_declining_sampler_with_generated_families_stops_every_mode() {
            for common in [
                args(true, false, false),
                args(false, true, false),
                args(false, false, true),
                args(false, false, false),
            ] {
                let code = run_code::<DeclinesButGenerates, f64>(test_identity(), &common, || {
                    OPENED.store(true, Ordering::SeqCst);
                    Ok(DeclinesButGenerates)
                });
                assert_eq!(code, ExitCode::InternalFatal);
            }
        }

        #[test]
        fn the_session_reply_differs_only_in_the_live_width() {
            let id = test_identity();
            let table = FULL.validate().expect("valid");
            let advertised = advertised_capabilities::<FullDeviceWidth, f64>(&id, &table);
            assert_eq!(advertised.stream_width, 0);
            let reply = session_capabilities::<FullDeviceWidth, f64>(&id, &table, 6);
            let mut expected = advertised;
            expected.stream_width = 6;
            assert_eq!(reply, expected);
        }

        fn args(capabilities: bool, check: bool, solve: bool) -> CommonArgs {
            CommonArgs {
                quip_coordinator: Some("unix:///nonexistent".to_owned()),
                miner_id: None,
                capabilities,
                solve,
                check,
                log_level: "info".to_owned(),
                sweeps_per_beta: None,
            }
        }

        #[test]
        fn an_invalid_declaration_stops_every_mode_before_the_device() {
            for (name, common) in [
                ("capabilities", args(true, false, false)),
                ("check", args(false, true, false)),
                ("solve", args(false, false, true)),
                ("session", args(false, false, false)),
            ] {
                let code = run_code::<Invalid, f64>(test_identity(), &common, || {
                    OPENED.store(true, Ordering::SeqCst);
                    Ok(Invalid)
                });
                assert_eq!(code, ExitCode::InternalFatal, "mode {name}");
            }
            assert!(!OPENED.load(Ordering::SeqCst), "the device was opened");
        }

        #[test]
        fn capability_probes_open_no_device() {
            let opened = AtomicBool::new(false);
            let code = run_code::<Full, f64>(test_identity(), &args(true, false, false), || {
                opened.store(true, Ordering::SeqCst);
                Ok(Full)
            });
            assert_eq!(code, ExitCode::Clean);
            assert!(
                !opened.load(Ordering::SeqCst),
                "--capabilities opened the device"
            );
        }
    }

    mod iqm_session {
        use super::*;
        use crate::iqm::IqmModel;
        use quip_proto::v1::{CoefficientEncoding, EdgeList, IqmProblem, MinerMsg, RejectReason};
        use quip_protocol::wire::encode_i32_le;

        /// Answers every IQM job with each variable at its bound, or one
        /// above it when `OVER` is set.
        struct Iqm<const OVER: bool, const LEASES: bool>;
        impl<const OVER: bool, const LEASES: bool> Sampler for Iqm<OVER, LEASES> {
            fn sample(
                &self,
                _: &crate::IsingGraph,
                _: &crate::SampleParams,
            ) -> Result<Vec<crate::SamplerResult>, crate::SampleError> {
                Ok(vec![])
            }
            fn accepts_leases() -> bool {
                LEASES
            }
            fn accepts_iqm() -> bool {
                true
            }
            fn sample_iqm(
                &self,
                model: &IqmModel,
                params: &crate::SampleParams,
            ) -> Result<Vec<Vec<u32>>, crate::SampleError> {
                let values = model
                    .upper_bounds
                    .iter()
                    .map(|&b| b + u32::from(OVER))
                    .collect();
                Ok(vec![values; params.num_reads])
            }
        }
        type Serves = Iqm<false, true>;
        type ServesWithoutLeases = Iqm<false, false>;
        type Broken = Iqm<true, true>;

        struct Declines;
        impl Sampler for Declines {
            fn sample(
                &self,
                _: &crate::IsingGraph,
                _: &crate::SampleParams,
            ) -> Result<Vec<crate::SamplerResult>, crate::SampleError> {
                Ok(vec![])
            }
        }

        fn kinds<S: Sampler>() -> Vec<i32> {
            capabilities_for::<S, f64>(&test_identity())
                .expect("valid declaration")
                .supported_kinds
        }

        #[test]
        fn iqm_is_advertised_only_by_a_sampler_that_accepts_it() {
            let (sample, generate, iqm) = (
                JobKind::IsingSample as i32,
                JobKind::IsingGenerate as i32,
                JobKind::IqmSample as i32,
            );
            assert_eq!(kinds::<Declines>(), [sample, generate]);
            assert_eq!(kinds::<Serves>(), [sample, generate, iqm]);
            assert_eq!(kinds::<ServesWithoutLeases>(), [sample, iqm]);
            let caps = capabilities_for::<ServesWithoutLeases, f64>(&test_identity())
                .expect("valid declaration");
            let v: serde_json::Value =
                serde_json::from_str(&capabilities_json_from(&caps)).expect("JSON");
            assert_eq!(
                v.get("supportedKinds"),
                Some(&serde_json::json!(["ISING_SAMPLE", "IQM_SAMPLE"]))
            );
        }

        fn problem() -> IqmProblem {
            IqmProblem {
                edges: Some(EdgeList {
                    u: vec![0],
                    v: vec![1],
                }),
                upper_bounds: vec![2, 3],
                encoding: CoefficientEncoding::I32 as i32,
                scale: 1000,
                h: encode_i32_le(&[1000, -500]),
                j: encode_i32_le(&[250]),
                num_reads: 2,
                num_sweeps: 0,
            }
        }

        fn iqm_job(job_id: &[u8], problem: IqmProblem) -> quip_proto::v1::Job {
            quip_proto::v1::Job {
                job_id: job_id.to_vec(),
                kind: JobKind::IqmSample as i32,
                iqm: Some(problem),
                ..Default::default()
            }
        }

        /// Run a session that receives `jobs` after the handshake, then a
        /// `Shutdown` unless the session ends first. Returns every reply after
        /// the initial grant and the session's result.
        async fn session<S: Sampler>(
            sampler: S,
            jobs: Vec<quip_proto::v1::Job>,
            replies_wanted: usize,
        ) -> (Vec<MinerMsg>, Result<(), String>) {
            let msgs = jobs.into_iter().map(coord_msg::Msg::Job).collect();
            Box::pin(session_msgs(sampler, msgs, replies_wanted)).await
        }

        /// [`session`] for any coordinator messages after the handshake.
        async fn session_msgs<S: Sampler>(
            sampler: S,
            msgs: Vec<coord_msg::Msg>,
            replies_wanted: usize,
        ) -> (Vec<MinerMsg>, Result<(), String>) {
            let (input, incoming) = mpsc::channel(8);
            let (out, mut replies) = mpsc::channel(32);
            let identity = test_identity();
            let families = generic_table();
            let mut shutdown_deadline = None;
            let run = run_connected_session(
                ReceiverStream::new(incoming),
                out,
                "test",
                &identity,
                &families,
                Arc::new(sampler),
                None,
                None,
                &mut shutdown_deadline,
            );
            let coordinator = async move {
                let send = |msg| input.send(Ok(CoordMsg { msg: Some(msg) }));
                send(coord_msg::Msg::Welcome(quip_proto::v1::Welcome {
                    protocol_version: quip_protocol::session::PROTOCOL_VERSION,
                }))
                .await
                .unwrap();
                send(coord_msg::Msg::Configure(
                    quip_proto::v1::Configure::default(),
                ))
                .await
                .unwrap();
                for _ in 0..2 {
                    // Ready, then the initial JobRequest.
                    let _ = replies.recv().await;
                }
                for msg in msgs {
                    send(msg).await.unwrap();
                }
                let mut seen = Vec::new();
                while seen.len() < replies_wanted {
                    match replies.recv().await {
                        Some(reply) => seen.push(reply),
                        None => return seen,
                    }
                }
                let _ = send(coord_msg::Msg::Shutdown(quip_proto::v1::Shutdown {
                    grace_ms: 200,
                }))
                .await;
                while replies.recv().await.is_some() {}
                seen
            };
            let (result, seen) = tokio::time::timeout(Duration::from_secs(5), async {
                tokio::join!(run, coordinator)
            })
            .await
            .expect("the session ends");
            (seen, result.map_err(|e| e.to_string()))
        }

        #[tokio::test]
        async fn an_iqm_job_gets_scored_values_and_one_credit() {
            let (replies, result) =
                Box::pin(session(Serves {}, vec![iqm_job(b"iqm", problem())], 2)).await;
            result.expect("clean shutdown");
            let Some(miner_msg::Msg::Result(r)) = replies.first().and_then(|m| m.msg.as_ref())
            else {
                panic!("expected a Result, got {replies:?}");
            };
            assert_eq!(r.job_id, b"iqm");
            assert_eq!(r.solutions.len(), 2);
            for solution in &r.solutions {
                assert_eq!(solution.values, [2, 3]);
                assert!(solution.spins.is_empty());
                // 1000*2 - 500*3 + 250*2*3 = 2000
                assert_eq!(solution.energy_milli, 2000);
            }
            assert_eq!(r.meta.as_ref().map(|m| m.reads), Some(2));
            assert!(
                matches!(replies.get(1).and_then(|m| m.msg.as_ref()), Some(miner_msg::Msg::JobRequest(c)) if c.credits == 1)
            );
        }

        fn reject_of(reply: &MinerMsg) -> Option<(Vec<u8>, i32)> {
            match &reply.msg {
                Some(miner_msg::Msg::Reject(r)) => Some((r.job_id.clone(), r.reason)),
                _ => None,
            }
        }

        #[tokio::test]
        async fn a_malformed_iqm_job_is_rejected() {
            let mut bad = problem();
            bad.upper_bounds.push(1);
            let (replies, result) =
                Box::pin(session(Serves {}, vec![iqm_job(b"bad", bad)], 2)).await;
            result.expect("clean shutdown");
            assert_eq!(
                replies.first().and_then(reject_of),
                Some((b"bad".to_vec(), RejectReason::Malformed as i32))
            );
            assert!(
                matches!(replies.get(1).and_then(|m| m.msg.as_ref()), Some(miner_msg::Msg::JobRequest(c)) if c.credits == 1)
            );
        }

        /// Holds each IQM call for `hold`, and records the most calls that
        /// ran at once. `LOCAL` is what `generates_locally` answers, which
        /// selects the shutdown branch.
        struct Slow<const LOCAL: bool> {
            hold: Duration,
            running: Arc<std::sync::atomic::AtomicUsize>,
            peak: Arc<std::sync::atomic::AtomicUsize>,
        }
        impl<const LOCAL: bool> Sampler for Slow<LOCAL> {
            fn sample(
                &self,
                _: &crate::IsingGraph,
                _: &crate::SampleParams,
            ) -> Result<Vec<crate::SamplerResult>, crate::SampleError> {
                Ok(vec![])
            }
            fn generates_locally() -> bool {
                LOCAL
            }
            fn accepts_iqm() -> bool {
                true
            }
            fn sample_iqm(
                &self,
                model: &IqmModel,
                params: &crate::SampleParams,
            ) -> Result<Vec<Vec<u32>>, crate::SampleError> {
                let now = self.running.fetch_add(1, Ordering::SeqCst) + 1;
                let _ = self.peak.fetch_max(now, Ordering::SeqCst);
                std::thread::sleep(self.hold);
                let _ = self.running.fetch_sub(1, Ordering::SeqCst);
                Ok(vec![vec![0; model.num_vars()]; params.num_reads])
            }
        }

        fn slow<const LOCAL: bool>(
            hold: Duration,
        ) -> (Slow<LOCAL>, Arc<std::sync::atomic::AtomicUsize>) {
            let peak = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let sampler = Slow {
                hold,
                running: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
                peak: Arc::clone(&peak),
            };
            (sampler, peak)
        }

        /// An IQM job at a generation an earlier `Cancel` covers is stale: it
        /// gets its credit back, no `Result`, no `Reject`, and no device call.
        #[tokio::test]
        async fn a_stale_iqm_job_returns_its_credit_without_a_call() {
            let (sampler, peak) = slow::<false>(Duration::ZERO);
            let mut stale = iqm_job(b"stale", problem());
            stale.generation = 5;
            let msgs = vec![
                coord_msg::Msg::Cancel(quip_proto::v1::Cancel { max_generation: 5 }),
                coord_msg::Msg::Job(stale),
            ];
            // The Cancel's Status, then the job's credit.
            let (replies, result) = Box::pin(session_msgs(sampler, msgs, 2)).await;
            result.expect("clean shutdown");
            assert!(
                matches!(
                    replies.first().and_then(|m| m.msg.as_ref()),
                    Some(miner_msg::Msg::Status(_))
                ),
                "{replies:?}"
            );
            assert!(
                matches!(replies.get(1).and_then(|m| m.msg.as_ref()), Some(miner_msg::Msg::JobRequest(c)) if c.credits == 1),
                "{replies:?}"
            );
            assert_eq!(
                peak.load(Ordering::SeqCst),
                0,
                "the stale job reached the sampler"
            );
        }

        /// The deadline is checked again once the job holds its permit: a job
        /// that expired while an earlier call ran is refused `EXPIRED`, not
        /// sampled.
        #[tokio::test]
        async fn an_iqm_job_that_expires_while_waiting_is_rejected_expired() {
            let (sampler, _) = slow::<false>(Duration::from_millis(400));
            let mut late = iqm_job(b"late", problem());
            late.deadline_ms = crate::job::now_unix_ms().unwrap() + 150;
            let jobs = vec![iqm_job(b"first", problem()), late];
            // The first job's Result and credit, then the late job's two replies.
            let (replies, result) = Box::pin(session(sampler, jobs, 4)).await;
            result.expect("clean shutdown");
            assert!(
                replies
                    .iter()
                    .filter_map(reject_of)
                    .any(|r| r == (b"late".to_vec(), RejectReason::Expired as i32)),
                "{replies:?}"
            );
            let results = replies
                .iter()
                .filter(|m| matches!(m.msg, Some(miner_msg::Msg::Result(_))))
                .count();
            assert_eq!(results, 1, "{replies:?}");
        }

        /// The default stream width is 1, so IQM calls never overlap, however
        /// many credits are outstanding.
        #[tokio::test]
        async fn iqm_calls_stay_within_the_stream_width() {
            let (sampler, peak) = slow::<false>(Duration::from_millis(50));
            let jobs = (0..3_u8).map(|i| iqm_job(&[b'q', i], problem())).collect();
            // Three Results and three credits.
            let (replies, result) = Box::pin(session(sampler, jobs, 6)).await;
            result.expect("clean shutdown");
            let results = replies
                .iter()
                .filter(|m| matches!(m.msg, Some(miner_msg::Msg::Result(_))))
                .count();
            assert_eq!(results, 3);
            assert_eq!(peak.load(Ordering::SeqCst), 1, "IQM calls overlapped");
        }

        /// A `sample_iqm` call still running at `Shutdown` does not hold the
        /// session past its grace window, on either shutdown branch.
        #[tokio::test]
        async fn a_slow_iqm_call_does_not_overrun_the_shutdown_grace() {
            overrun_check::<true>().await;
            overrun_check::<false>().await;
        }

        async fn overrun_check<const LOCAL: bool>() {
            let (sampler, _) = slow::<LOCAL>(Duration::from_secs(3));
            let (input, incoming) = mpsc::channel(8);
            let (out, mut replies) = mpsc::channel(32);
            let identity = test_identity();
            let families = generic_table();
            let mut shutdown_deadline = None;
            let run = run_connected_session(
                ReceiverStream::new(incoming),
                out,
                "test",
                &identity,
                &families,
                Arc::new(sampler),
                None,
                None,
                &mut shutdown_deadline,
            );
            let coordinator = async move {
                let send = |msg| input.send(Ok(CoordMsg { msg: Some(msg) }));
                send(coord_msg::Msg::Welcome(quip_proto::v1::Welcome {
                    protocol_version: quip_protocol::session::PROTOCOL_VERSION,
                }))
                .await
                .unwrap();
                send(coord_msg::Msg::Configure(
                    quip_proto::v1::Configure::default(),
                ))
                .await
                .unwrap();
                for _ in 0..2 {
                    let _ = replies.recv().await;
                }
                send(coord_msg::Msg::Job(iqm_job(b"slow", problem())))
                    .await
                    .unwrap();
                // Let the call start before asking the session to stop.
                tokio::time::sleep(Duration::from_millis(50)).await;
                send(coord_msg::Msg::Shutdown(quip_proto::v1::Shutdown {
                    grace_ms: 200,
                }))
                .await
                .unwrap();
                while replies.recv().await.is_some() {}
            };
            let started = std::time::Instant::now();
            let _ = tokio::time::timeout(Duration::from_secs(5), async {
                tokio::join!(run, coordinator)
            })
            .await
            .expect("the session ends");
            assert!(
                started.elapsed() < Duration::from_secs(2),
                "local {LOCAL}: the session waited {:?} for the call",
                started.elapsed()
            );
        }

        #[tokio::test]
        async fn a_sampler_that_declines_iqm_rejects_it_as_unsupported() {
            let (replies, result) =
                Box::pin(session(Declines, vec![iqm_job(b"iqm", problem())], 2)).await;
            result.expect("clean shutdown");
            assert_eq!(
                replies.first().and_then(reject_of),
                Some((b"iqm".to_vec(), RejectReason::UnsupportedKind as i32))
            );
            assert!(
                matches!(replies.get(1).and_then(|m| m.msg.as_ref()), Some(miner_msg::Msg::JobRequest(c)) if c.credits == 1)
            );
        }

        #[tokio::test]
        async fn values_outside_a_bound_end_the_session() {
            let (replies, result) =
                Box::pin(session(Broken {}, vec![iqm_job(b"iqm", problem())], 2)).await;
            assert_eq!(
                replies.first().and_then(reject_of),
                Some((b"iqm".to_vec(), RejectReason::Overloaded as i32))
            );
            assert!(matches!(
                replies.get(1).and_then(|m| m.msg.as_ref()),
                Some(miner_msg::Msg::Fatal(_))
            ));
            assert!(result.is_err(), "a device fault ends the session");
        }
    }
}
