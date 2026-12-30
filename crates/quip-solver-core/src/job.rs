//! Job validation and dispatch: wire fields → [`IsingGraph`] → [`Sampler`] →
//! `Result`/`Reject`.

use crate::adapt::adapt_params;
use crate::backend::{BackendIdentity, LINEAR_SCHEDULE_FEATURE};
use crate::coefficient::Coefficient;
use crate::families::{FamilyContext, FamilyTable};
use crate::headroom::Headroom;
use crate::ising::{BetaSchedule, IsingGraph, SampleParams, WarmStart};
use crate::Sampler;
use crate::{StreamJob, StreamOutcome, StreamResult};
use quip_proto::v1::{
    ising_problem, miner_msg, BetaRange, Configure, Fatal, IsingProblem, Job, JobKind, JobRequest,
    MinerMsg, Reject, RejectReason, Result as JobResult, SamplerMeta, Solution, Status, Topology,
};
use quip_protocol::family::{reject_reason, CodePhase};
use quip_protocol::session::ExitCode;
use quip_protocol::wire::{decode_spins_packed, encode_spins_packed};
use std::collections::HashMap;
use std::time::{SystemTime, UNIX_EPOCH};

/// Session-cached topology, used to resolve `TopologyHash` jobs to dense edges.
///
/// Built once from the `Topology` message at Configure. `pos` maps each native
/// node id to its dense position (id → index in received order), so sparse
/// D-Wave qubit ids resolve without a per-job remap.
pub(crate) struct TopologyCache {
    hash: Vec<u8>,
    edges: Vec<(u32, u32)>,
    pos: HashMap<u32, usize>,
    allowed_h: Vec<i32>,
    /// `Some(reason)` when the `Topology` message itself did not validate.
    ///
    /// `Topology` arrives outside any job, so there is no message to reject at
    /// the moment the fault is found; the cache remembers it and every job that
    /// names this topology is rejected with it. Keeping a silently truncated or
    /// collapsed cache is the failure this replaces — the miner would sample a
    /// *different* graph than the coordinator scored against and return
    /// confident, wrong energies on the live mining path.
    invalid: Option<RejectReason>,
}

impl TopologyCache {
    /// Record that the device lacks a qubit or a coupler of this topology.
    /// Every job that names it is then rejected with `TOPOLOGY_MISMATCH`, so
    /// the device never samples a clamped version of the model. A `Topology`
    /// that did not validate keeps its own reason.
    pub(crate) fn mark_unfit(&mut self) {
        if self.invalid.is_none() {
            self.invalid = Some(RejectReason::TopologyMismatch);
        }
    }

    /// Build from a `Topology` message. Node ids map to their received-order
    /// position; edges keep received order (the consensus `j`-zip invariant).
    ///
    /// The inline-edge path in [`resolve_edges`] already rejects an unequal
    /// `u`/`v` pair, and this path now holds the same bar: a cached topology is
    /// the *more* dangerous of the two, because one bad `Configure` misdirects
    /// every job in the session rather than one job.
    pub(crate) fn from_proto(t: &Topology) -> Self {
        let mut invalid = None;
        let mut pos = HashMap::with_capacity(t.nodes.len());
        for (i, &node) in t.nodes.iter().enumerate() {
            // A repeated id collapses two dense positions onto one, leaving
            // `pos` shorter than `nodes` and silently renumbering every node
            // after it.
            if pos.insert(node, i).is_some() {
                invalid = Some(RejectReason::Malformed);
            }
        }
        let edges: Vec<(u32, u32)> = match t.edges.as_ref() {
            Some(e) => {
                // `zip` stops at the shorter side, so an unequal u/v pair drops
                // the tail of the longer one without a trace.
                if e.u.len() != e.v.len() {
                    invalid = Some(RejectReason::Malformed);
                }
                e.u.iter().zip(&e.v).map(|(&u, &v)| (u, v)).collect()
            }
            None => Vec::new(),
        };
        Self {
            hash: t.hash.clone(),
            edges,
            pos,
            allowed_h: t.allowed_h_milli.clone(),
            invalid,
        }
    }

    pub(crate) fn allowed_h(&self) -> &[i32] {
        &self.allowed_h
    }

    /// Number of nodes in the cached topology. Equal to `nodes.len()`, since
    /// [`Self::from_proto`] marks a duplicate id invalid rather than dropping it.
    pub(crate) fn num_nodes(&self) -> usize {
        self.pos.len()
    }
}

/// Session difficulty target from `SetTarget`. The miner adapts its sampling
/// budget from `max_energy_milli`; the `num_*` fields are optional overrides.
#[derive(Clone)]
pub(crate) struct SessionTarget {
    pub(crate) max_energy_milli: i64,
    pub(crate) min_solutions: u32,
    pub(crate) max_proof_solutions: u32,
    pub(crate) num_reads: u32,
    pub(crate) num_sweeps: u32,
}

impl SessionTarget {
    // anneal_time_us is ignored on the SA/GPU Rust path (QPU adapt lives in the
    // Python dwave miner). min_diversity_milli is not carried: lease results
    // go out unfiltered, with no proof set built from it here.
    pub(crate) fn from_proto(s: &quip_proto::v1::SetTarget) -> Self {
        Self {
            max_energy_milli: s.max_energy_milli,
            min_solutions: s.min_solutions,
            max_proof_solutions: s.max_proof_solutions,
            num_reads: s.num_reads,
            num_sweeps: s.num_sweeps,
        }
    }
}

/// Resolve one sampling param: per-job override, else `SetTarget` override,
/// else the adapted value, else the fallback. `0` means "unset".
pub(crate) fn pick_param(job: u32, target: u32, adapt: Option<u32>, fallback: u32) -> u32 {
    if job != 0 {
        job
    } else if target != 0 {
        target
    } else {
        adapt.unwrap_or(fallback)
    }
}

pub(crate) const DEFAULT_NUM_SWEEPS: usize = 64;

// v0.2 parity: the Python GPU miners ran Gibbs at 2x the SA sweep budget
// (`GIBBS_SWEEP_MULTIPLIER` in GPU/cuda_miner.py, GPU/metal_miner.py) because
// Gibbs converges slower per sweep than SA. The v0.3 adapt path resolves an
// algorithm-agnostic `num_sweeps`, so this gate restores that parity for all
// backends (cpu/cuda/metal) sharing this code path.
const GIBBS_SWEEP_MULTIPLIER: u32 = 2;

/// Wall-clock milliseconds since the Unix epoch, or `None` when the clock is
/// before the epoch and no deadline can be judged against it.
///
/// The `None` is not theoretical: a container that starts before NTP sets the
/// clock, or a board with a dead RTC, reports a pre-epoch time. Defaulting to
/// `0` there — which is what this used to do — reads every deadline as "far in
/// the future" and silently accepts expired work for as long as the clock is
/// wrong. Callers fail closed instead.
pub(crate) fn now_unix_ms() -> Option<u64> {
    #[expect(
        clippy::cast_possible_truncation,
        reason = "unix ms since epoch fits u64 for the lifetime of this protocol"
    )]
    {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .ok()
            .map(|d| d.as_millis() as u64)
    }
}

/// Fresh per-job seed from OS entropy, or `None` when the OS CSPRNG failed.
///
/// Two jobs issued in the same millisecond must not sample identically, which a
/// wall-clock-derived seed would cause (solver-core is shared by
/// cpu/cuda/metal), so there is no fallback source: a job without a real seed is
/// not sampled at all.
///
/// Failure here used to panic. A panic unwinds to the process boundary and
/// exits 101, which is not one of the SPEC section 2 codes a supervisor knows
/// how to read, and it takes down a miner over a condition that is usually
/// transient (exhausted descriptors, a seccomp filter, an unseeded early-boot
/// pool). Rejecting the one job instead keeps the miner up and tells the
/// coordinator to place the work elsewhere.
pub(crate) fn os_seed() -> Option<u64> {
    let mut bytes = [0u8; 8];
    match getrandom::getrandom(&mut bytes) {
        Ok(()) => Some(u64::from_le_bytes(bytes)),
        Err(e) => {
            tracing::error!("OS CSPRNG unavailable, rejecting job: {e}");
            None
        }
    }
}

pub(crate) fn miner(msg: miner_msg::Msg) -> MinerMsg {
    MinerMsg { msg: Some(msg) }
}

pub(crate) fn status_msg(
    miner_id: &str,
    jobs_done: u64,
    utilization: f64,
    abandoned_generation: u64,
    headroom: Option<Headroom>,
) -> MinerMsg {
    miner(miner_msg::Msg::Status(Status {
        miner_id: miner_id.into(),
        utilization,
        jobs_done,
        abandoned_generation,
        sampler_stats: HashMap::default(),
        headroom: headroom.map(|h| h.fraction),
        limit_reached: headroom.is_some_and(|h| h.limit_reached),
    }))
}

pub(crate) fn reject(job_id: Vec<u8>, reason: RejectReason) -> MinerMsg {
    miner(miner_msg::Msg::Reject(Reject {
        job_id,
        reason: reason as i32,
    }))
}

fn resolve_edges(
    ising: &IsingProblem,
    cache: Option<&TopologyCache>,
) -> Result<Vec<(usize, usize)>, RejectReason> {
    match &ising.graph {
        // Inline edges use dense 0..n-1 ids straight off the wire.
        Some(ising_problem::Graph::Edges(e)) => dense_pairs(e),
        // Topology-hash jobs resolve against the session-cached topology,
        // mapping native (possibly sparse) node ids to dense positions.
        Some(ising_problem::Graph::TopologyHash(h)) => {
            let cache = cache.ok_or(RejectReason::TopologyMissing)?;
            if *h != cache.hash {
                return Err(RejectReason::TopologyMismatch);
            }
            // Hash checked first: it is the more precise answer, and a cache
            // that failed validation still carries the hash verbatim. Only once
            // the job really names *this* topology does its validity matter.
            if let Some(reason) = cache.invalid {
                return Err(reason);
            }
            let mut out = Vec::with_capacity(cache.edges.len());
            for &(u, v) in &cache.edges {
                let pu = *cache.pos.get(&u).ok_or(RejectReason::Malformed)?;
                let pv = *cache.pos.get(&v).ok_or(RejectReason::Malformed)?;
                out.push((pu, pv));
            }
            Ok(out)
        }
        None => Ok(Vec::new()),
    }
}

/// The `(u, v)` pairs of an inline edge list, or `Malformed` when `u` and `v`
/// differ in length.
pub(crate) fn dense_pairs(
    e: &quip_proto::v1::EdgeList,
) -> Result<Vec<(usize, usize)>, RejectReason> {
    if e.u.len() != e.v.len() {
        return Err(RejectReason::Malformed);
    }
    Ok(e.u
        .iter()
        .zip(&e.v)
        .map(|(&u, &v)| (u as usize, v as usize))
        .collect())
}

/// The shape invariant every Ising problem must satisfy, whichever entry point
/// it arrived by: exactly one coupling per edge, every edge endpoint inside
/// `h`, and no edge from a node to itself.
///
/// This is a memory-safety boundary, not a tidiness check. `CSampler::sample`
/// (quip-solver-c) hands the C callback `num_edges = j.len()` alongside an
/// `edges` array built from `edges.len()` pairs, so a problem where those two
/// disagree makes the callback read `2 * j.len()` u32 out of an array that is
/// shorter — reproduced under `ASan` as a SEGV driven by a coordinator message.
/// The `!edges.is_empty() &&` short-circuit this replaces let the worst case
/// straight through: an `IsingProblem` with no graph oneof at all resolves to
/// zero edges, so a nonempty `j` was paired with `edges.as_ptr()` on an *empty*
/// `Vec`, i.e. a dangling pointer.
///
/// Both callers reject on any error; the message exists so driver mode can tell
/// its caller which invariant failed.
pub(crate) fn validate_shape(
    h_len: usize,
    j_len: usize,
    edges: &[(usize, usize)],
) -> Result<(), String> {
    if j_len != edges.len() {
        return Err(format!(
            "j has {j_len} couplings but the graph has {} edges",
            edges.len()
        ));
    }
    for &(u, v) in edges {
        if u >= h_len || v >= h_len {
            return Err(format!(
                "edge ({u}, {v}) references a node outside h (h has {h_len} entries)"
            ));
        }
        // A coupling of a spin to itself is a constant, s_u·s_u = 1, not an
        // interaction. Samplers read an edge as two distinct endpoints, and a
        // CSR build lists the node as its own neighbour, so the device and the
        // consensus scorer would disagree about the energy.
        if u == v {
            return Err(format!("edge ({u}, {v}) is a self-loop"));
        }
    }
    Ok(())
}

/// Validate wire fields and build the base Ising graph, or a reject reason.
fn parse_ising<C: Coefficient>(
    ising: &IsingProblem,
    max_nodes: u32,
    max_edges: u32,
    cache: Option<&TopologyCache>,
) -> Result<ParsedIsing<C>, RejectReason> {
    let decoded = crate::encoding::decode_problem::<C>(ising)?;
    let edges = resolve_edges(ising, cache)?;
    let n = decoded.h.len();

    // A topology-hash job names the cached graph, so its biases must cover
    // exactly that graph's nodes. The endpoint bounds in `validate_shape` only
    // catch an `h` that is too *short*; an over-long `h` would otherwise sample
    // a graph padded with phantom, unconnected variables and report an energy
    // for it. `cache` is always Some here — resolve_edges returned
    // TopologyMissing otherwise.
    let is_hash_job = matches!(&ising.graph, Some(ising_problem::Graph::TopologyHash(_)));
    if is_hash_job && cache.is_some_and(|c| n != c.num_nodes()) {
        return Err(RejectReason::Malformed);
    }

    // Shape before size: a malformed problem is malformed at any size, and
    // answering TooLarge would invite the coordinator to retry it on a bigger
    // miner, where it fails exactly the same way.
    validate_shape(n, decoded.j.len(), &edges).map_err(|_| RejectReason::Malformed)?;

    // `0` means "no limit" in the advertised caps (see Capabilities in
    // quip_protocol::session; the coordinator's router reads it the same way).
    // A zero-initialized C identity therefore advertises "unlimited", and must
    // not then reject every job it is sent as TooLarge.
    let over_nodes = max_nodes != 0 && n > max_nodes as usize;
    let over_edges = max_edges != 0 && edges.len() > max_edges as usize;
    if over_nodes || over_edges {
        return Err(RejectReason::TooLarge);
    }

    let graph = IsingGraph {
        h: decoded.h,
        j: decoded.j,
        edges: edges.into(),
    };
    let exact_energy = decoded
        .exact_milli
        .map(|(h, j)| ExactEnergy::new(h, j, std::sync::Arc::clone(&graph.edges)));
    Ok(ParsedIsing {
        graph,
        exact_energy,
    })
}

/// Check a parsed plain job against the identity's [`ModelLimits`], and, for a
/// solver that lists `exact-coefficients`, refuse one its coefficient type did
/// not convert exactly.
///
/// The limits read the model as received, so a lossy conversion is checked on
/// the original milli values rather than on the rounded or saturated ones.
///
/// [`ModelLimits`]: crate::ModelLimits
fn check_limits<C: Coefficient>(
    id: &BackendIdentity,
    graph: &IsingGraph<C>,
    exact_energy: Option<&ExactEnergy>,
) -> Result<(), String> {
    let exact_only = id
        .features
        .contains(&crate::backend::EXACT_COEFFICIENTS_FEATURE);
    if exact_only && exact_energy.is_some() {
        return Err("a coefficient is not exactly representable by this solver".into());
    }
    if id.limits == crate::limits::ModelLimits::UNSTATED {
        return Ok(());
    }
    let (h, j) = exact_energy.map_or_else(
        || {
            // An exact conversion: units times 1000 is the wire milli value,
            // up to float rounding in the multiply.
            let milli = |values: &[C]| -> Vec<f64> {
                values
                    .iter()
                    .map(|v| (v.to_unit() * 1000.0).round())
                    .collect()
            };
            (milli(&graph.h), milli(&graph.j))
        },
        ExactEnergy::milli,
    );
    id.limits.check(&h, &j, &graph.edges, exact_only)
}

/// Validate the warm-start fields (`IsingProblem` 9 to 12) against a job of
/// `num_nodes` variables, and decode them when `decode` is set.
///
/// Validation runs for every solver, so one malformed job gets the same
/// `Malformed` everywhere, whether or not the solver uses the states. Decoding
/// runs only for a solver that does. The start-point fields mean nothing
/// without a state, so a job with no state yields `None` whatever they hold.
/// The states are cut to `num_reads`: a state past the last read has no read to
/// seed.
fn parse_warm_start(
    ising: &IsingProblem,
    num_nodes: usize,
    num_reads: usize,
    decode: bool,
) -> Result<Option<WarmStart>, RejectReason> {
    if ising.initial_spins.is_empty() {
        return Ok(None);
    }
    // `s` is a fraction of the anneal, strictly inside (0, 1); 0 means unset.
    if ising.reversal_s_milli >= 1000 {
        return Err(RejectReason::Malformed);
    }
    let mut spins = Vec::new();
    for packed in &ising.initial_spins {
        let state = decode_spins_packed(packed, num_nodes).map_err(|_| RejectReason::Malformed)?;
        if decode && spins.len() < num_reads {
            spins.push(state);
        }
    }
    if !decode {
        return Ok(None);
    }
    let milli = |v: u32| (v != 0).then(|| f64::from(v) / 1000.0);
    Ok(Some(WarmStart {
        spins,
        start_beta: milli(ising.start_beta_milli),
        reversal_s: milli(ising.reversal_s_milli),
        reversal_pause_us: (ising.reversal_pause_us != 0).then_some(ising.reversal_pause_us),
    }))
}

/// Read a wire [`BetaRange`] as `(hot, cold)`.
///
/// `None` for a range no ladder can be built from: an end that is not finite,
/// a hot end that is not positive, or a cold end below the hot end.
pub(crate) fn beta_range_ends(range: &BetaRange) -> Option<(f64, f64)> {
    let BetaRange { hot, cold } = *range;
    (hot.is_finite() && cold.is_finite() && hot > 0.0 && cold >= hot).then_some((hot, cold))
}

/// Read a wire schedule kind for this solver. `Ok(None)` when it is
/// unspecified, and the reason when the value is unknown or the solver cannot
/// run it.
///
/// Linear is refused here for the reason `--solve` refuses it: a binary that
/// does not read the schedule kind would run geometric and report nothing.
pub(crate) fn schedule_from_wire(
    id: &BackendIdentity,
    value: i32,
) -> Result<Option<BetaSchedule>, String> {
    use quip_proto::v1::BetaSchedule as Wire;
    match Wire::try_from(value) {
        Ok(Wire::Unspecified) => Ok(None),
        Ok(Wire::Geometric) => Ok(Some(BetaSchedule::Geometric)),
        Ok(Wire::Linear) if id.features.contains(&LINEAR_SCHEDULE_FEATURE) => {
            Ok(Some(BetaSchedule::Linear))
        }
        Ok(Wire::Linear) => Err(format!(
            "BETA_SCHEDULE_LINEAR needs a solver that lists \"{LINEAR_SCHEDULE_FEATURE}\""
        )),
        Err(_) => Err(format!("unknown beta schedule value {value}")),
    }
}

/// The ladder defaults one `Configure` sets for the session. A job that
/// carries its own range or schedule overrides the matching field.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct SessionLadder {
    /// `Configure.beta_range`; `None` leaves the range to each model.
    pub(crate) beta_range: Option<(f64, f64)>,
    /// `Configure.beta_schedule`, geometric when unspecified.
    pub(crate) schedule: BetaSchedule,
}

impl SessionLadder {
    /// Read both defaults, or say why this solver cannot run them. The caller
    /// ends the session on an error: dropping a default would sample every
    /// model on a ladder the coordinator did not ask for.
    pub(crate) fn from_configure(id: &BackendIdentity, c: &Configure) -> Result<Self, String> {
        let beta_range = match c.beta_range.as_ref().map(beta_range_ends) {
            Some(None) => {
                return Err("Configure.beta_range is not a usable ladder: both ends \
                            finite, hot above 0, cold at least hot"
                    .to_owned())
            }
            range => range.flatten(),
        };
        let schedule = schedule_from_wire(id, c.beta_schedule)
            .map_err(|detail| format!("Configure.beta_schedule: {detail}"))?
            .unwrap_or_default();
        Ok(Self {
            beta_range,
            schedule,
        })
    }
}

/// Read the session loop's `num_sweeps` out of `Configure.backend_toml`.
///
/// The hand-rolled line scan this replaces was wrong in both directions. It
/// accepted `num_sweeps_extra = 512` (a prefix match, not a key match) and any
/// `num_sweeps` nested under a backend's own `[table]`, and it silently
/// rejected quoted values, underscore separators, and any `#` inside a quoted
/// string. Every rejection fell through to [`DEFAULT_NUM_SWEEPS`] without a
/// word, so a coordinator that asked for 512 sweeps and got 64 had no way to
/// find out — a wrong-answer bug that looks exactly like a slow miner.
///
/// The `toml` crate is already compiled in this workspace (cbindgen builds the
/// quip-solver-c header with it), so the 0.9 line adds no new crate to the
/// dependency tree — only a direct edge to one already in it.
pub(crate) fn num_sweeps_from_toml(backend_toml: &str) -> usize {
    let table: toml::Table = match backend_toml.parse() {
        Ok(t) => t,
        Err(e) => {
            tracing::warn!(
                "config: backend_toml does not parse as TOML ({e}); \
                 using num_sweeps = {DEFAULT_NUM_SWEEPS}"
            );
            return DEFAULT_NUM_SWEEPS;
        }
    };
    // Only a top-level key configures the session loop. A `num_sweeps` under
    // `[some_backend]` belongs to that backend's own schema.
    let Some(value) = table.get("num_sweeps") else {
        return DEFAULT_NUM_SWEEPS;
    };
    match value.as_integer().and_then(|n| usize::try_from(n).ok()) {
        Some(n) if n > 0 => n,
        // Present but unusable: wrong type, zero, or negative. Warn rather than
        // quietly substituting the default (see above).
        _ => {
            tracing::warn!(
                "config: num_sweeps = {value} is not a positive integer; \
                 using {DEFAULT_NUM_SWEEPS}"
            );
            DEFAULT_NUM_SWEEPS
        }
    }
}

/// Original wire coefficients retained only for lossy samplers.
#[derive(Debug)]
pub(crate) struct ExactEnergy {
    h: Vec<i32>,
    j: Vec<i32>,
    edges: std::sync::Arc<[(usize, usize)]>,
}

impl ExactEnergy {
    pub(crate) fn new(h: Vec<i32>, j: Vec<i32>, edges: std::sync::Arc<[(usize, usize)]>) -> Self {
        Self { h, j, edges }
    }

    /// The original coefficients in milli, for the model-limit check.
    fn milli(&self) -> (Vec<f64>, Vec<f64>) {
        let widen = |values: &[i32]| values.iter().map(|&v| f64::from(v)).collect();
        (widen(&self.h), widen(&self.j))
    }

    pub(crate) fn rescore(&self, reads: &mut [crate::SamplerResult]) {
        for read in reads {
            read.energy_milli = quip_protocol::scoring::energy_from_milli(
                &read.spins,
                &self.h,
                &self.j,
                &self.edges,
            );
        }
    }
}

#[derive(Debug)]
struct ParsedIsing<C: Coefficient> {
    graph: IsingGraph<C>,
    exact_energy: Option<ExactEnergy>,
}

/// A validated job ready to sample, or an immediate reject reply.
pub(crate) enum Prepared<C: Coefficient> {
    /// Reject reply to send now (no sampling).
    Reject(MinerMsg),
    /// Hand to the streaming sampler; `num_reads`/`num_sweeps` are the resolved
    /// values, carried so [`finalize_result`] can build `SamplerMeta`.
    Sample {
        job: StreamJob<C>,
        /// Decoded start states, `Some` only for a seeded job sent to a
        /// sampler whose `accepts_warm_start` is true.
        warm_start: Option<WarmStart>,
        /// Original coefficients when sampler conversion loses information.
        exact_energy: Option<ExactEnergy>,
        /// The validated family structure of an explicit job, `Some` only
        /// for a binding that passed FAM-65 and a sampler whose
        /// `accepts_family_metadata` is true.
        family: Option<FamilyContext>,
        num_reads: u32,
        num_sweeps: u32,
    },
}

/// The FAM-65 checks of an explicit family job, as a wire reason (FAM-42).
/// The context is kept only for a sampler that opts in.
fn check_family<S: Sampler<C>, C: Coefficient>(
    families: &FamilyTable,
    ising: &IsingProblem,
    edges: &[(usize, usize)],
) -> Result<Option<FamilyContext>, RejectReason> {
    match crate::families::check_binding(families, ising, edges) {
        Ok(context) => Ok(context.filter(|_| S::accepts_family_metadata())),
        Err(code) => {
            tracing::debug!(code = code.value(), "explicit family job rejected");
            Err(reject_reason(code, CodePhase::ExplicitJob).unwrap_or(RejectReason::Malformed))
        }
    }
}

/// Whether a job's `deadline_ms` has passed. `0` means no deadline (only
/// mempool and chain jobs carry one).
pub(crate) fn deadline_passed(deadline_ms: u64) -> bool {
    if deadline_ms == 0 {
        return false;
    }
    // Fail closed on an unusable clock: it cannot say the job is still live,
    // and sampling work that has already expired spends device time on
    // results the coordinator discards.
    now_unix_ms().map_or_else(
        || {
            tracing::error!(
                "system clock is before the Unix epoch; rejecting deadlined jobs as Expired"
            );
            true
        },
        |now| deadline_ms < now,
    )
}

/// Validate + resolve one job: reject reasons short-circuit; otherwise resolve
/// the sampling budget (per-job override > `SetTarget` override > adapt > default)
/// and return a [`StreamJob`] for the streaming sampler. An explicit family
/// job for an accepted revision is checked after every plain-job check (G9).
#[expect(
    clippy::too_many_arguments,
    clippy::too_many_lines,
    reason = "the session state one job is validated against, one check after another"
)]
pub(crate) fn prepare_job<S: Sampler<C>, C: Coefficient>(
    job: Job,
    sampler: &S,
    id: &BackendIdentity,
    families: &FamilyTable,
    default_sweeps: usize,
    sweeps_per_beta: Option<usize>,
    ladder: SessionLadder,
    cache: Option<&TopologyCache>,
    target: Option<&SessionTarget>,
) -> Prepared<C> {
    let job_id = job.job_id.clone();

    if job.kind != JobKind::IsingSample as i32 {
        return Prepared::Reject(reject(job_id, RejectReason::UnsupportedKind));
    }
    if deadline_passed(job.deadline_ms) {
        return Prepared::Reject(reject(job_id, RejectReason::Expired));
    }
    let Some(ising) = job.ising else {
        return Prepared::Reject(reject(job_id, RejectReason::Malformed));
    };

    let ParsedIsing {
        graph,
        exact_energy,
    } = match parse_ising::<C>(&ising, id.max_nodes, id.max_edges, cache) {
        Ok(parsed) => parsed,
        Err(reason) => return Prepared::Reject(reject(job_id, reason)),
    };
    if let Err(detail) = check_limits(id, &graph, exact_energy.as_ref()) {
        tracing::debug!("rejecting job as too large: {detail}");
        return Prepared::Reject(reject(job_id, RejectReason::TooLarge));
    }

    // adapt runs only when a target is set (uses the parsed problem's node/edge
    // counts and the topology's allowed_h).
    let adapt = target.map(|t| {
        let allowed_h = cache.map_or(&[][..], TopologyCache::allowed_h);
        adapt_params(
            t.max_energy_milli,
            t.min_solutions.max(1),
            graph.num_nodes(),
            graph.edges.len(),
            allowed_h,
            &id.adapt,
        )
    });
    let t_reads = target.map_or(0, |t| t.num_reads);
    let t_sweeps = target.map_or(0, |t| t.num_sweeps);
    let num_reads = pick_param(ising.num_reads, t_reads, adapt.map(|a| a.num_reads), 1);
    #[expect(
        clippy::cast_possible_truncation,
        reason = "default_sweeps comes from config/CLI and is a small sweep budget well under u32::MAX"
    )]
    let num_sweeps = pick_param(
        ising.num_sweeps,
        t_sweeps,
        adapt.map(|a| a.num_sweeps),
        default_sweeps as u32,
    );
    let num_sweeps = if id.algorithm == quip_proto::v1::Algorithm::Gibbs {
        num_sweeps.saturating_mul(GIBBS_SWEEP_MULTIPLIER)
    } else {
        num_sweeps
    };

    // Shape before size, as in parse_ising.
    let warm_start = match parse_warm_start(
        &ising,
        graph.num_nodes(),
        num_reads as usize,
        S::accepts_warm_start(),
    ) {
        Ok(w) => w,
        Err(reason) => return Prepared::Reject(reject(job_id, reason)),
    };

    // A range no ladder can be built from is malformed.
    let job_beta_range = match ising.beta_range.as_ref().map(beta_range_ends) {
        Some(None) => return Prepared::Reject(reject(job_id, RejectReason::Malformed)),
        range => range.flatten(),
    };

    let schedule = match schedule_from_wire(id, ising.beta_schedule) {
        Ok(kind) => kind.unwrap_or(ladder.schedule),
        Err(detail) => {
            tracing::debug!("rejecting job as malformed: {detail}");
            return Prepared::Reject(reject(job_id, RejectReason::Malformed));
        }
    };

    // No offset is added for an explicit job (FAM-64).
    let family = match check_family::<S, C>(families, &ising, &graph.edges) {
        Ok(family) => family,
        Err(reason) => return Prepared::Reject(reject(job_id, reason)),
    };

    if num_reads > sampler.max_reads() {
        return Prepared::Reject(reject(job_id, RejectReason::TooLarge));
    }

    // Overloaded, not Malformed: the job is fine, this miner just cannot serve
    // it right now. That is the reason code that asks the coordinator to retry
    // the work somewhere else.
    let Some(seed) = os_seed() else {
        return Prepared::Reject(reject(job_id, RejectReason::Overloaded));
    };

    let params = SampleParams {
        num_reads: num_reads as usize,
        num_sweeps: num_sweeps as usize,
        seed,
        sweeps_per_beta: sweeps_per_beta.unwrap_or(1),
        beta_range: job_beta_range.or(ladder.beta_range),
        schedule,
        ..Default::default()
    };
    Prepared::Sample {
        job: StreamJob {
            job_id,
            graph,
            params,
            // Generation 0 marks a mempool job, which a reseed never cancels. That
            // is a chain rule, so it is applied here rather than inside
            // CancelToken.
            watermark: (job.generation != 0).then_some(job.generation),
        },
        warm_start,
        exact_energy,
        family,
        num_reads,
        num_sweeps,
    }
}

/// Turn a [`StreamResult`] into the reply(s): a `Result` on completion, a
/// `Reject` on sampler error, or nothing upstream when the job's generation was
/// cancelled. Every path refunds one credit (`JobRequest{1}`) so the
/// coordinator's consume-on-dispatch pool never leaks a slot. `num_reads`/
/// `num_sweeps` are the resolved values from [`prepare_job`], echoed into
/// `SamplerMeta`.
pub(crate) fn finalize_result(
    sr: StreamResult,
    num_reads: u32,
    num_sweeps: u32,
    jobs_done: &mut u64,
) -> Vec<MinerMsg> {
    let samples = match sr.outcome {
        StreamOutcome::Completed(Ok(s)) => s,
        // A reject is terminal for this job too, so replace its credit like a
        // completion does — otherwise the coordinator's consume-on-dispatch
        // pool leaks one slot per reject and the pipeline slowly starves.
        //
        // A DeviceFault is the exception: the device will not recover, so the
        // session sends Fatal instead of asking for more work.
        StreamOutcome::Completed(Err(err)) => {
            let reason = err.to_reject_reason();
            if err.is_fatal() {
                return vec![
                    reject(sr.job_id, reason),
                    miner(miner_msg::Msg::Fatal(Fatal {
                        exit_code: ExitCode::InternalFatal as u32,
                        reason: err.to_string(),
                        restart_required: true,
                    })),
                ];
            }
            return vec![
                reject(sr.job_id, reason),
                miner(miner_msg::Msg::JobRequest(JobRequest { credits: 1 })),
            ];
        }
        // Generation abandoned on reseed: the coordinator has moved on, so send
        // no stale Result/Reject — only refund the credit to keep pipeline depth.
        StreamOutcome::Cancelled => {
            return vec![miner(miner_msg::Msg::JobRequest(JobRequest { credits: 1 }))]
        }
    };
    let solutions: Vec<Solution> = samples
        .into_iter()
        .map(|r| Solution {
            spins: encode_spins_packed(&r.spins),
            energy_milli: r.energy_milli,
            values: vec![],
        })
        .collect();

    *jobs_done = jobs_done.saturating_add(1);

    let result = JobResult {
        salt: vec![],
        nonce: vec![],
        job_id: sr.job_id,
        solutions,
        meta: Some(SamplerMeta {
            reads: num_reads,
            sweeps: num_sweeps,
            device_access_time_us: sr.device_access_time_us,
            qpu_access_us: 0,
            extra: HashMap::default(),
        }),
    };

    vec![
        miner(miner_msg::Msg::Result(result)),
        miner(miner_msg::Msg::JobRequest(JobRequest { credits: 1 })),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapt::AdaptBounds;
    use crate::families::{Declaration, FamilyClaim, FamilySource};
    use crate::ising::{IsingGraph, SamplerResult};
    use ising_generators::descriptor::{params_digest, Contract, Descriptor, IdContext};
    use ising_generators::instance::{Instance, InstanceLimits, InstanceParts};
    use ising_generators::Code;
    use quip_proto::v1::{ising_problem::Graph, EdgeList, Topology};
    use quip_protocol::wire::encode_i32_le;

    struct StubSampler;

    impl Sampler for StubSampler {
        fn sample(
            &self,
            _graph: &IsingGraph,
            _params: &SampleParams,
        ) -> Result<Vec<SamplerResult>, crate::SampleError> {
            Ok(vec![])
        }
    }

    /// The family table of a solver with no family declaration.
    fn generic() -> FamilyTable {
        Declaration::GENERIC
            .validate()
            .expect("the generic declaration is valid")
    }

    const TEST_ADAPT: AdaptBounds = AdaptBounds {
        min_sweeps: 1,
        max_sweeps: u32::MAX,
        min_reads: 1,
        max_reads: u32::MAX,
        reads_solution_min_factor: 1,
        reads_solution_max_factor: 1,
        reads_solution_floor_factor: 0,
    };

    fn identity(algorithm: &'static str) -> BackendIdentity {
        BackendIdentity {
            backend: quip_proto::v1::Backend::Mock,
            algorithm: quip_protocol::session::algorithm_from_name(algorithm).unwrap(),
            max_nodes: 100_000,
            max_edges: 1_000_000,
            features: &[],
            adapt: TEST_ADAPT,
            limits: crate::limits::ModelLimits::UNSTATED,
        }
    }

    /// A minimal valid `IsingSample` job with inline edges (no topology cache
    /// needed) and `num_sweeps` left unset (0), so `prepare_job` falls back to
    /// `default_sweeps`.
    /// `edges_job` with an explicit chain generation, for the watermark rule.
    fn edges_job_at_generation(job_id: u8, generation: u64) -> Job {
        Job {
            generation,
            ..edges_job(job_id)
        }
    }

    fn edges_job(job_id: u8) -> Job {
        Job {
            generator: None,
            iqm: None,
            job_id: vec![job_id],
            kind: JobKind::IsingSample as i32,
            generation: 0,
            deadline_ms: now_unix_ms().map_or(u64::MAX, |now| now + 60_000),
            ising: Some(IsingProblem {
                graph: Some(Graph::Edges(EdgeList {
                    u: vec![0],
                    v: vec![1],
                })),
                encoding: quip_proto::v1::CoefficientEncoding::I32 as i32,
                scale: 1000,
                h: encode_i32_le(&[1000, 1000]),
                j: encode_i32_le(&[1000]),
                num_reads: 0,
                num_sweeps: 0,
                anneal_time_us: 0,
                ..Default::default()
            }),
            provenance: None,
        }
    }

    fn hash_job(hash: Vec<u8>, h_milli: &[i32], j_milli: &[i32]) -> IsingProblem {
        IsingProblem {
            graph: Some(Graph::TopologyHash(hash)),
            encoding: quip_proto::v1::CoefficientEncoding::I32 as i32,
            scale: 1000,
            h: encode_i32_le(h_milli),
            j: encode_i32_le(j_milli),
            num_reads: 0,
            num_sweeps: 0,
            anneal_time_us: 0,
            ..Default::default()
        }
    }

    /// The reject reason `prepare_job` answers `job` with, or `None` when it
    /// accepts the job.
    fn reject_reason_for<C: Coefficient, S: Sampler<C>>(
        label: &str,
        job: Job,
        sampler: &S,
        id: &BackendIdentity,
    ) -> Option<i32> {
        reject_reason_labelled(label, job, sampler, id, &generic())
    }

    /// `reject_reason_for` with the family table of the solver.
    fn reject_reason_for_with<C: Coefficient, S: Sampler<C>>(
        job: Job,
        sampler: &S,
        id: &BackendIdentity,
        families: &FamilyTable,
    ) -> Option<i32> {
        reject_reason_labelled("", job, sampler, id, families)
    }

    /// `reject_reason_for_with`, naming the table row in a malformed reply.
    fn reject_reason_labelled<C: Coefficient, S: Sampler<C>>(
        label: &str,
        job: Job,
        sampler: &S,
        id: &BackendIdentity,
        families: &FamilyTable,
    ) -> Option<i32> {
        match prepare_job::<S, C>(
            job,
            sampler,
            id,
            families,
            64,
            None,
            SessionLadder::default(),
            None,
            None,
        ) {
            Prepared::Reject(message) => match message.msg {
                Some(miner_msg::Msg::Reject(reject)) => Some(reject.reason),
                _ => panic!("{label}: expected a Reject message"),
            },
            Prepared::Sample { .. } => None,
        }
    }

    /// A second edge on node 0 lifts its degree to 2.
    fn two_edges(mut job: Job) -> Job {
        if let Some(ising) = job.ising.as_mut() {
            ising.graph = Some(Graph::Edges(EdgeList {
                u: vec![0, 0],
                v: vec![1, 1],
            }));
            ising.j = encode_i32_le(&[0, 0]);
        }
        job
    }

    /// `edges_job` with a half-unit bias, which an int8 solver cannot hold
    /// exactly.
    fn lossy_job() -> Job {
        let mut job = edges_job(1);
        if let Some(ising) = job.ising.as_mut() {
            ising.h = encode_i32_le(&[500, 1000]);
        }
        job
    }

    fn self_loop_job() -> Job {
        let mut job = edges_job(1);
        if let Some(ising) = job.ising.as_mut() {
            ising.graph = Some(Graph::Edges(EdgeList {
                u: vec![1],
                v: vec![1],
            }));
        }
        job
    }

    fn generator_job() -> Job {
        let mut job = edges_job(1);
        job.kind = JobKind::IsingGenerate as i32;
        job
    }

    /// A sampler that declines `IQM_SAMPLE` reaches `prepare_job` with it, and
    /// the kind alone refuses it, whatever the problem.
    #[test]
    fn an_iqm_job_reaching_prepare_job_is_unsupported() {
        assert_eq!(
            reject_reason_for("an IQM job", iqm_job(), &StubSampler, &identity("sa")),
            Some(RejectReason::UnsupportedKind as i32)
        );
    }

    fn iqm_job() -> Job {
        let mut job = edges_job(1);
        job.kind = JobKind::IqmSample as i32;
        job.iqm = Some(quip_proto::v1::IqmProblem {
            upper_bounds: vec![3, 3],
            ..Default::default()
        });
        job
    }

    fn zero_field_job() -> Job {
        let mut job = edges_job(1);
        if let Some(ising) = job.ising.as_mut() {
            ising.h = encode_i32_le(&[0, 0]);
        }
        job
    }

    /// Each row is a job, the identity it runs under, and the reject reason
    /// `prepare_job` answers with (`None` when it accepts). The first table
    /// runs on `StubSampler`, the second on the int8 `NarrowStub`.
    #[test]
    fn prepare_job_rejects_by_limits_exactness_and_kind() {
        let malformed = Some(RejectReason::Malformed as i32);
        let too_large = Some(RejectReason::TooLarge as i32);
        let with = |limits| BackendIdentity {
            limits,
            ..identity("sa")
        };
        let unlimited = crate::limits::ModelLimits::UNSTATED;
        // `edges_job` has one edge and biases of one unit, so each node has
        // degree 1 and a local field of 2000 milli.
        let at_limits = crate::limits::ModelLimits {
            max_degree: Some(1),
            max_local_field_milli: Some(2000),
            exact_resolution_milli: Some(1000),
        };
        let too_field = crate::limits::ModelLimits {
            max_local_field_milli: Some(1999),
            ..unlimited
        };
        let too_degree = crate::limits::ModelLimits {
            max_degree: Some(1),
            ..unlimited
        };
        let plain_rows = [
            ("a self-loop", self_loop_job(), identity("sa"), malformed),
            ("at the limits", edges_job(1), with(at_limits), None),
            ("local field over", edges_job(1), with(too_field), too_large),
            (
                "degree over",
                two_edges(edges_job(1)),
                with(too_degree),
                too_large,
            ),
            // A family binding adds no limit of its own and removes none: the
            // model limits still apply to a bound job (the generic tier).
            (
                "bound local field over",
                bound(edges_job(1)),
                with(too_field),
                too_large,
            ),
            (
                "bound degree over",
                bound(two_edges(edges_job(1))),
                with(too_degree),
                too_large,
            ),
            // IsingGenerate through `prepare_job` waits for lease support.
            (
                "a generator job",
                generator_job(),
                identity("sa"),
                Some(RejectReason::UnsupportedKind as i32),
            ),
        ];
        for (label, job, id, expected) in plain_rows {
            assert_eq!(
                reject_reason_for(label, job, &StubSampler, &id),
                expected,
                "{label}"
            );
        }

        let exact = || BackendIdentity {
            features: &[crate::backend::EXACT_COEFFICIENTS_FEATURE],
            ..identity("sa")
        };
        // A zero field is on every resolution step, so a bound job with `h`
        // all zero runs on an exact solver.
        let exact_on_a_step = BackendIdentity {
            limits: crate::limits::ModelLimits {
                exact_resolution_milli: Some(1000),
                ..unlimited
            },
            ..exact()
        };
        let narrow_rows = [
            // Refuse-not-quantize in session mode: an int8 solver that lists
            // `exact-coefficients` refuses a half-unit bias rather than
            // rounding it.
            ("lossy on a lossy solver", lossy_job(), identity("sa"), None),
            ("lossy on an exact solver", lossy_job(), exact(), too_large),
            (
                "an exactly representable job still runs",
                edges_job(2),
                exact(),
                None,
            ),
            (
                "bound lossy on an exact solver",
                bound(lossy_job()),
                exact(),
                too_large,
            ),
            (
                "bound zero field on an exact solver",
                bound(zero_field_job()),
                exact_on_a_step,
                None,
            ),
        ];
        for (label, job, id, expected) in narrow_rows {
            assert_eq!(
                reject_reason_for(label, job, &NarrowStub, &id),
                expected,
                "{label}"
            );
        }
    }

    struct NarrowStub;
    impl Sampler<crate::coefficient::Fixed<i8, 1>> for NarrowStub {
        fn sample(
            &self,
            _graph: &IsingGraph<crate::coefficient::Fixed<i8, 1>>,
            _params: &SampleParams,
        ) -> Result<Vec<SamplerResult>, crate::SampleError> {
            Ok(vec![])
        }
    }

    fn bound(mut job: Job) -> Job {
        if let Some(ising) = job.ising.as_mut() {
            ising.family = Some(quip_proto::v1::FamilyBinding {
                node_ids: vec![10, 11],
                ..Default::default()
            });
        }
        job
    }

    #[test]
    fn topology_cache_maps_sparse_ids_to_positions() {
        let topo = Topology {
            allowed_j_milli: vec![],
            hash: vec![0xAB; 32],
            nodes: vec![0, 12, 2400],
            allowed_h_milli: vec![],
            edges: Some(EdgeList {
                u: vec![0, 12],
                v: vec![12, 2400],
            }),
        };
        let c = TopologyCache::from_proto(&topo);
        assert_eq!(c.pos.get(&0), Some(&0));
        assert_eq!(c.pos.get(&12), Some(&1));
        assert_eq!(c.pos.get(&2400), Some(&2));
        // received order, unsorted
        assert_eq!(c.edges, vec![(0, 12), (12, 2400)]);
        assert_eq!(c.hash, vec![0xAB; 32]);
    }

    #[test]
    fn hash_job_resolves_sparse_edges_to_positions() {
        let topo = Topology {
            allowed_j_milli: vec![],
            hash: vec![7; 32],
            nodes: vec![0, 12, 2400],
            allowed_h_milli: vec![],
            edges: Some(EdgeList {
                u: vec![0, 12],
                v: vec![12, 2400],
            }),
        };
        let cache = TopologyCache::from_proto(&topo);
        let ising = hash_job(vec![7; 32], &[1000, -1000, 1000], &[1000, -1000]);
        let g = parse_ising::<f64>(&ising, 100_000, 1_000_000, Some(&cache))
            .unwrap()
            .graph;
        assert_eq!(*g.edges, [(0, 1), (1, 2)]);
        assert_eq!(g.h, vec![1.0, -1.0, 1.0]);
        assert_eq!(g.j, vec![1.0, -1.0]);
    }

    #[test]
    fn param_precedence_job_over_target_over_adapt_over_fallback() {
        // per-job override wins over everything
        assert_eq!(pick_param(5, 7, Some(268), 1), 5);
        // SetTarget override wins when no per-job override
        assert_eq!(pick_param(0, 7, Some(268), 1), 7);
        // adapt value when neither override set
        assert_eq!(pick_param(0, 0, Some(268), 1), 268);
        // fallback when no target/adapt (e.g. no SetTarget cached)
        assert_eq!(pick_param(0, 0, None, 64), 64);
    }

    #[test]
    fn session_target_from_proto_carries_target_and_overrides() {
        let s = quip_proto::v1::SetTarget {
            max_proof_solutions: 0,
            max_energy_milli: -14_700_000,
            min_solutions: 5,
            min_diversity_milli: 200,
            num_reads: 0,
            num_sweeps: 99,
            anneal_time_us: 0,
        };
        let t = SessionTarget::from_proto(&s);
        assert_eq!(t.max_energy_milli, -14_700_000);
        assert_eq!(t.min_solutions, 5);
        assert_eq!(t.num_sweeps, 99);
        assert_eq!(t.num_reads, 0);
    }

    /// Build an inline-edge problem straight from parts, bypassing the helpers
    /// so a test can state a deliberately inconsistent shape.
    fn inline_job(h_milli: &[i32], j_milli: &[i32], u: Vec<u32>, v: Vec<u32>) -> IsingProblem {
        IsingProblem {
            graph: Some(Graph::Edges(EdgeList { u, v })),
            encoding: quip_proto::v1::CoefficientEncoding::I32 as i32,
            scale: 1000,
            h: encode_i32_le(h_milli),
            j: encode_i32_le(j_milli),
            num_reads: 0,
            num_sweeps: 0,
            anneal_time_us: 0,
            ..Default::default()
        }
    }

    /// The same invariant from the other side: no graph and no couplings is a
    /// legitimate (if trivial) problem, so the fix must not reject it.
    #[test]
    fn a_problem_with_no_graph_and_no_couplings_is_accepted() {
        let ising = IsingProblem {
            graph: None,
            encoding: quip_proto::v1::CoefficientEncoding::I32 as i32,
            scale: 1000,
            h: encode_i32_le(&[1000, 1000]),
            j: encode_i32_le(&[]),
            num_reads: 0,
            num_sweeps: 0,
            anneal_time_us: 0,
            ..Default::default()
        };
        let g = parse_ising::<f64>(&ising, 100_000, 1_000_000, None)
            .expect("an edgeless problem is fine")
            .graph;
        assert_eq!(g.num_nodes(), 2);
        assert!(g.edges.is_empty());
        assert!(g.j.is_empty());
    }

    // ---- quip-solver-core-oul: cached topology validation ----

    fn topology(nodes: Vec<u32>, u: Vec<u32>, v: Vec<u32>) -> Topology {
        Topology {
            allowed_j_milli: vec![],
            hash: vec![7; 32],
            nodes,
            allowed_h_milli: vec![],
            edges: Some(EdgeList { u, v }),
        }
    }

    /// A hash job names the cached graph, so `h` must cover exactly its nodes.
    /// An over-long `h` passes every endpoint bound and still samples the wrong
    /// problem.
    #[test]
    fn a_hash_job_whose_h_does_not_cover_the_topology_is_malformed() {
        let cache = TopologyCache::from_proto(&topology(vec![0, 1, 2], vec![0, 1], vec![1, 2]));
        for h in [
            vec![1000, 1000],                   // too short
            vec![1000, 1000, 1000, 1000],       // too long
            vec![1000, 1000, 1000, 1000, 1000], // much too long
        ] {
            let ising = hash_job(vec![7; 32], &h, &[1000, 1000]);
            assert_eq!(
                parse_ising::<f64>(&ising, 100_000, 1_000_000, Some(&cache)).unwrap_err(),
                RejectReason::Malformed,
                "h of {} against a 3-node topology must not sample",
                h.len()
            );
        }
        // The matching length still works.
        let ising = hash_job(vec![7; 32], &[1000, 1000, 1000], &[1000, 1000]);
        let g = parse_ising::<f64>(&ising, 100_000, 1_000_000, Some(&cache))
            .expect("matching h")
            .graph;
        assert_eq!(g.num_nodes(), 3);
    }

    /// Every row is a `Malformed` rejection of an inline problem.
    #[test]
    fn malformed_inline_models_are_rejected() {
        let base = edges_job(1).ising.expect("edges_job carries a problem");
        let encoding_and_scale = |encoding, scale| {
            let mut ising = base.clone();
            ising.encoding = encoding;
            ising.scale = scale;
            ising
        };
        let rows = [
            ("encoding 0, scale 1000", encoding_and_scale(0, 1000)),
            ("encoding 99, scale 1000", encoding_and_scale(99, 1000)),
            ("encoding 1, scale 0", encoding_and_scale(1, 0)),
            ("encoding 4, scale 5", encoding_and_scale(4, 5)),
            ("encoding 5, scale 5", encoding_and_scale(5, 5)),
            ("encoding 6, scale 5", encoding_and_scale(6, 5)),
            // The headline bug (quip-solver-core-3eb). An `IsingProblem`
            // carrying no graph oneof resolves to zero edges, and the old
            // `!edges.is_empty() && j.len() != edges.len()` guard skipped the
            // length check entirely for it. `CSampler::sample` then passed the
            // callback `num_edges = 3` against an `edges` array built from an
            // empty `Vec`, which is a dangling pointer, an out-of-bounds read
            // reached from a coordinator message.
            (
                "3 couplings against 0 edges must never reach a sampler",
                IsingProblem {
                    graph: None,
                    encoding: quip_proto::v1::CoefficientEncoding::I32 as i32,
                    scale: 1000,
                    h: encode_i32_le(&[1000, 1000, 1000]),
                    j: encode_i32_le(&[1000, -1000, 1000]),
                    num_reads: 0,
                    num_sweeps: 0,
                    anneal_time_us: 0,
                    ..Default::default()
                },
            ),
            // resolve_edges rejects the pair before it can zip-truncate.
            (
                "unequal u and v",
                inline_job(&[1000, 1000, 1000], &[1000, 1000], vec![0, 1], vec![1]),
            ),
            (
                "2 edges, 1 coupling",
                inline_job(&[1000, 1000, 1000], &[1000], vec![0, 1], vec![1, 2]),
            ),
            // The direction that used to reach the C ABI.
            (
                "1 edge, 2 couplings",
                inline_job(&[1000, 1000], &[1000, 1000], vec![0], vec![1]),
            ),
            (
                "an edge endpoint outside h",
                inline_job(&[1000, 1000], &[1000], vec![0], vec![7]),
            ),
        ];
        for (label, ising) in rows {
            assert_eq!(
                parse_ising::<f64>(&ising, 100_000, 1_000_000, None).err(),
                Some(RejectReason::Malformed),
                "{label}"
            );
        }
        let ising = edges_job(1).ising.unwrap();
        assert!(parse_ising::<f64>(&ising, 100, 100, None).is_ok());
    }

    /// A cache whose `Topology` names a qubit or a coupler the device lacks
    /// rejects every job that names it, instead of clamping the lost part. A
    /// malformed `Topology` keeps its own reason.
    #[test]
    fn an_unfit_cache_rejects_its_hash_jobs_with_topology_mismatch() {
        let rows = [
            (
                "unfit",
                topology(vec![0, 1], vec![0], vec![1]),
                vec![1000, 1000],
                RejectReason::TopologyMismatch,
            ),
            (
                "malformed and unfit",
                topology(vec![0, 1, 1], vec![0], vec![1]),
                vec![1000, 1000, 1000],
                RejectReason::Malformed,
            ),
        ];
        for (label, topo, h, expected) in rows {
            let mut cache = TopologyCache::from_proto(&topo);
            cache.mark_unfit();
            let ising = hash_job(vec![7; 32], &h, &[1000]);
            assert_eq!(
                parse_ising::<f64>(&ising, 100_000, 1_000_000, Some(&cache)).err(),
                Some(expected),
                "{label}"
            );
        }
    }

    /// Every row names a hash job and the cache it runs against, if any.
    #[test]
    fn cached_topology_jobs_reject_with_the_right_reason() {
        let rows = [
            (
                "no cache",
                None,
                vec![7; 32],
                vec![1000],
                vec![],
                RejectReason::TopologyMissing,
            ),
            (
                "wrong hash",
                Some(Topology {
                    allowed_j_milli: vec![],
                    hash: vec![1; 32],
                    nodes: vec![0],
                    allowed_h_milli: vec![],
                    edges: None,
                }),
                vec![2; 32],
                vec![1000],
                vec![],
                RejectReason::TopologyMismatch,
            ),
            // The edge references id 999, which is not in nodes, so it has no
            // position.
            (
                "edge id absent from the map",
                Some(topology(vec![0, 1], vec![0], vec![999])),
                vec![7; 32],
                vec![1000, 1000],
                vec![1000],
                RejectReason::Malformed,
            ),
            // `zip` truncates, so an unequal u/v pair silently dropped the
            // tail. The inline path already rejected this; the cached path is
            // worse, because one bad Configure misdirects every job for the
            // rest of the session.
            (
                "topology with unequal u and v",
                Some(topology(vec![0, 1, 2], vec![0, 1], vec![1])),
                vec![7; 32],
                vec![1000, 1000, 1000],
                vec![1000],
                RejectReason::Malformed,
            ),
            // A repeated node id collapses two dense positions onto one,
            // renumbering every node after it. The miner would sample a
            // different graph than the coordinator scored.
            (
                "topology with duplicate node ids",
                Some(topology(vec![0, 1, 1], vec![0], vec![1])),
                vec![7; 32],
                vec![1000, 1000, 1000],
                vec![1000],
                RejectReason::Malformed,
            ),
            // A wrong hash is still reported as a mismatch even when the cache
            // itself is invalid: it is the more precise answer, and the hash
            // is copied verbatim regardless.
            (
                "invalid cache with a wrong hash",
                Some(topology(vec![0, 1, 1], vec![0], vec![1])),
                vec![9; 32],
                vec![1000, 1000, 1000],
                vec![1000],
                RejectReason::TopologyMismatch,
            ),
        ];
        for (label, topo, hash, h, j, expected) in rows {
            let cache = topo.as_ref().map(TopologyCache::from_proto);
            let ising = hash_job(hash, &h, &j);
            assert_eq!(
                parse_ising::<f64>(&ising, 100_000, 1_000_000, cache.as_ref()).err(),
                Some(expected),
                "{label}"
            );
        }
    }

    /// `0` is "no limit" in the advertised Hello caps. Treating it as a hard
    /// zero made a zero-initialized C identity advertise unlimited and then
    /// reject every job it was sent.
    #[test]
    fn size_caps_bound_nodes_and_edges_and_zero_is_unlimited() {
        // 3 nodes, 2 edges.
        let ising = inline_job(&[1000, 1000, 1000], &[1000, 1000], vec![0, 1], vec![1, 2]);
        let rows = [
            ("n == max_nodes", 3, 2, Ok(())),
            ("n == max_nodes + 1", 2, 2, Err(RejectReason::TooLarge)),
            ("edges == max_edges + 1", 3, 1, Err(RejectReason::TooLarge)),
            // Zero must accept a large problem, not reject every one.
            ("both caps zero", 0, 0, Ok(())),
            // Each bound is independently unlimited.
            ("max_nodes zero", 0, 2, Ok(())),
            ("max_edges zero", 3, 0, Ok(())),
            // A zero cap on one axis does not excuse a real cap on the other.
            (
                "max_nodes zero, edges capped",
                0,
                1,
                Err(RejectReason::TooLarge),
            ),
        ];
        for (label, max_nodes, max_edges, expected) in rows {
            assert_eq!(
                parse_ising::<f64>(&ising, max_nodes, max_edges, None).map(|_| ()),
                expected,
                "{label}"
            );
        }
    }

    /// `num_sweeps` is read from the backend TOML and falls back to the default
    /// whenever it is unusable.
    #[test]
    fn num_sweeps_from_toml_follows_the_table() {
        let rows = [
            ("num_sweeps = 512", 512),
            ("num_sweeps=512", 512),
            ("num_sweeps = 512 # trailing comment", 512),
            // TOML digit separators, which the old line scan could not parse.
            ("num_sweeps = 1_024", 1024),
            ("other = 1\nnum_sweeps = 512\n", 512),
            ("num_sweeps = 0", DEFAULT_NUM_SWEEPS), // zero is not a sweep budget
            ("num_sweeps = \"128\"", DEFAULT_NUM_SWEEPS), // a string is not an integer
            ("num_sweeps = -5", DEFAULT_NUM_SWEEPS), // negative
            ("num_sweeps = 1.5", DEFAULT_NUM_SWEEPS), // not an integer
            ("", DEFAULT_NUM_SWEEPS),               // nothing configured
            // Prefix match: the old scan took this as num_sweeps.
            ("num_sweeps_extra = 512", DEFAULT_NUM_SWEEPS),
            ("extra_num_sweeps = 512", DEFAULT_NUM_SWEEPS),
            ("not valid toml at all {{{", DEFAULT_NUM_SWEEPS), // unparseable
            // A `num_sweeps` under a backend's own table belongs to that
            // backend, not to the session loop. The old line scan matched it
            // and applied it anyway.
            ("[other]\nnum_sweeps = 512", DEFAULT_NUM_SWEEPS),
            // A top-level key still wins when it precedes a table.
            ("num_sweeps = 128\n[other]\nnum_sweeps = 512", 128),
            // A `#` inside a quoted string is not a comment. The old scan cut
            // the line there and mangled whatever followed.
            ("name = \"a # b\"\nnum_sweeps = 512", 512),
        ];
        for (input, want) in rows {
            assert_eq!(num_sweeps_from_toml(input), want, "input: {input:?}");
        }
    }

    /// A gibbs job resolves twice the sweeps of the same SA job, and the
    /// doubled budget must reach the wire: `SamplerMeta.sweeps` echoes what
    /// `prepare_job` resolved.
    #[test]
    fn gibbs_doubles_the_sweeps_through_to_the_wire() {
        let sampler = StubSampler;
        let default_sweeps = 64;

        let sa_id = identity("sa");
        let Prepared::Sample {
            num_sweeps: sa_sweeps,
            ..
        } = prepare_job(
            edges_job(1),
            &sampler,
            &sa_id,
            &generic(),
            default_sweeps,
            None,
            SessionLadder::default(),
            None,
            None,
        )
        else {
            panic!("expected Sample");
        };

        let gibbs_id = identity("gibbs");
        let Prepared::Sample {
            job,
            num_reads,
            num_sweeps: gibbs_sweeps,
            ..
        } = prepare_job(
            edges_job(2),
            &sampler,
            &gibbs_id,
            &generic(),
            default_sweeps,
            None,
            SessionLadder::default(),
            None,
            None,
        )
        else {
            panic!("expected Sample");
        };

        #[expect(
            clippy::cast_possible_truncation,
            reason = "test default_sweeps is a small constant well under u32::MAX"
        )]
        {
            assert_eq!(sa_sweeps, default_sweeps as u32);
            assert_eq!(gibbs_sweeps, sa_sweeps * GIBBS_SWEEP_MULTIPLIER);
        }

        let mut jobs_done = 0;
        let msgs = finalize_result(
            StreamResult {
                job_id: job.job_id,
                outcome: StreamOutcome::Completed(Ok(vec![SamplerResult {
                    spins: vec![1, -1],
                    energy_milli: -1000,
                }])),
                device_access_time_us: 7,
            },
            num_reads,
            gibbs_sweeps,
            &mut jobs_done,
        );

        let sweeps: Vec<u32> = msgs
            .iter()
            .filter_map(|m| {
                if let Some(miner_msg::Msg::Result(r)) = &m.msg {
                    r.meta.as_ref().map(|meta| meta.sweeps)
                } else {
                    None
                }
            })
            .collect();
        assert_eq!(sweeps, vec![64 * GIBBS_SWEEP_MULTIPLIER]);
    }

    #[test]
    fn back_to_back_jobs_get_different_os_entropy_seeds() {
        let sampler = StubSampler;
        let id = identity("sa");

        let Prepared::Sample { job: job1, .. } = prepare_job(
            edges_job(1),
            &sampler,
            &id,
            &generic(),
            64,
            None,
            SessionLadder::default(),
            None,
            None,
        ) else {
            panic!("expected Sample");
        };
        let Prepared::Sample { job: job2, .. } = prepare_job(
            edges_job(2),
            &sampler,
            &id,
            &generic(),
            64,
            None,
            SessionLadder::default(),
            None,
            None,
        ) else {
            panic!("expected Sample");
        };

        assert_ne!(job1.params.seed, job2.params.seed);
    }

    /// Each row is the range on the job and the session default from
    /// `Configure`, against the range the sampler gets or the reject reason.
    #[test]
    fn beta_range_resolves_job_then_session_then_solver() {
        let range = |hot, cold| Some(BetaRange { hot, cold });
        let session = Some((0.5, 4.0));
        let malformed = Err(RejectReason::Malformed as i32);
        let rows = [
            ("nothing set", None, None, Ok(None)),
            ("session default", None, session, Ok(session)),
            (
                "job overrides the session",
                range(0.25, 8.0),
                session,
                Ok(Some((0.25, 8.0))),
            ),
            ("job alone", range(0.25, 8.0), None, Ok(Some((0.25, 8.0)))),
            ("one rung", range(2.0, 2.0), None, Ok(Some((2.0, 2.0)))),
            ("cold below hot", range(8.0, 0.25), None, malformed),
            ("zero hot", range(0.0, 1.0), None, malformed),
            ("negative hot", range(-1.0, 1.0), None, malformed),
            ("unset ends", range(0.0, 0.0), None, malformed),
            ("infinite cold", range(1.0, f64::INFINITY), None, malformed),
            ("NaN hot", range(f64::NAN, 1.0), None, malformed),
            ("NaN cold", range(1.0, f64::NAN), None, malformed),
        ];
        for (label, on_job, session, want) in rows {
            let ladder = SessionLadder {
                beta_range: session,
                ..Default::default()
            };
            let got = prepared_ladder(&[], ladder, |ising| ising.beta_range = on_job)
                .map(|params| params.beta_range);
            assert_eq!(got, want, "{label}");
        }
    }

    /// `edges_job` after `edit`, prepared for a solver with `features` under
    /// the session `ladder`: the params the sampler gets, or the reject reason.
    fn prepared_ladder(
        features: &'static [&'static str],
        ladder: SessionLadder,
        edit: impl FnOnce(&mut IsingProblem),
    ) -> Result<SampleParams, i32> {
        let id = BackendIdentity {
            features,
            ..identity("sa")
        };
        let mut job = edges_job(1);
        if let Some(ising) = job.ising.as_mut() {
            edit(ising);
        }
        match prepare_job(
            job,
            &StubSampler,
            &id,
            &generic(),
            64,
            None,
            ladder,
            None,
            None,
        ) {
            Prepared::Sample { job, .. } => Ok(job.params),
            Prepared::Reject(MinerMsg {
                msg: Some(miner_msg::Msg::Reject(r)),
            }) => Err(r.reason),
            // A reject with no Reject payload; no reason code can match -1.
            Prepared::Reject(_) => Err(-1),
        }
    }

    /// Each row is the schedule on the job, the session default from
    /// `Configure`, and whether the solver lists `linear-schedule`, against the
    /// schedule the sampler gets or the reject reason.
    #[test]
    fn schedule_resolves_job_then_session_then_geometric() {
        use quip_proto::v1::BetaSchedule as Wire;
        use BetaSchedule::{Geometric, Linear};
        let malformed = Err(RejectReason::Malformed as i32);
        let rows = [
            (
                "nothing set",
                true,
                Wire::Unspecified as i32,
                Geometric,
                Ok(Geometric),
            ),
            (
                "session default",
                true,
                Wire::Unspecified as i32,
                Linear,
                Ok(Linear),
            ),
            (
                "job overrides the session",
                true,
                Wire::Geometric as i32,
                Linear,
                Ok(Geometric),
            ),
            (
                "job alone",
                true,
                Wire::Linear as i32,
                Geometric,
                Ok(Linear),
            ),
            // Geometric needs no feature.
            (
                "geometric, unlisted",
                false,
                Wire::Geometric as i32,
                Geometric,
                Ok(Geometric),
            ),
            // A solver that cannot run linear refuses it, as `--solve` does.
            (
                "linear, unlisted",
                false,
                Wire::Linear as i32,
                Geometric,
                malformed,
            ),
            ("unknown value", true, 3, Geometric, malformed),
        ];
        for (label, listed, on_job, session, want) in rows {
            let features: &'static [&'static str] = if listed {
                &[LINEAR_SCHEDULE_FEATURE]
            } else {
                &[]
            };
            let ladder = SessionLadder {
                schedule: session,
                ..Default::default()
            };
            let got = prepared_ladder(features, ladder, |ising| ising.beta_schedule = on_job)
                .map(|params| params.schedule);
            assert_eq!(got, want, "{label}");
        }
    }

    /// `Configure` sets both defaults, and a default this solver cannot run is
    /// an error for the session, not a value to drop.
    #[test]
    fn session_ladder_reads_configure_or_says_why_not() {
        use quip_proto::v1::BetaSchedule as Wire;
        let configure = |range: Option<(f64, f64)>, schedule: i32| Configure {
            beta_range: range.map(|(hot, cold)| BetaRange { hot, cold }),
            beta_schedule: schedule,
            ..Default::default()
        };
        let linear = BackendIdentity {
            features: &[LINEAR_SCHEDULE_FEATURE],
            ..identity("sa")
        };
        let plain = identity("sa");
        let ok = |beta_range, schedule| {
            Some(SessionLadder {
                beta_range,
                schedule,
            })
        };
        let rows = [
            (
                "empty",
                &plain,
                configure(None, 0),
                ok(None, BetaSchedule::Geometric),
            ),
            (
                "both set",
                &linear,
                configure(Some((0.5, 4.0)), Wire::Linear as i32),
                ok(Some((0.5, 4.0)), BetaSchedule::Linear),
            ),
            (
                "range, explicit geometric",
                &plain,
                configure(Some((0.5, 4.0)), Wire::Geometric as i32),
                ok(Some((0.5, 4.0)), BetaSchedule::Geometric),
            ),
            (
                "cold below hot",
                &linear,
                configure(Some((4.0, 0.5)), 0),
                None,
            ),
            (
                "linear, unlisted",
                &plain,
                configure(None, Wire::Linear as i32),
                None,
            ),
            ("unknown schedule", &linear, configure(None, 3), None),
        ];
        for (label, id, configure, want) in rows {
            assert_eq!(
                SessionLadder::from_configure(id, &configure).ok(),
                want,
                "{label}"
            );
        }
    }

    #[test]
    fn sweeps_per_beta_flag_flows_into_sample_params() {
        let sampler = StubSampler;
        let id = identity("sa");

        // The miner-local CLI value threads through to SampleParams.
        let Prepared::Sample { job, .. } = prepare_job(
            edges_job(1),
            &sampler,
            &id,
            &generic(),
            64,
            Some(3),
            SessionLadder::default(),
            None,
            None,
        ) else {
            panic!("expected Sample");
        };
        assert_eq!(job.params.sweeps_per_beta, 3);

        // Unset falls back to the default of 1.
        let Prepared::Sample { job, .. } = prepare_job(
            edges_job(2),
            &sampler,
            &id,
            &generic(),
            64,
            None,
            SessionLadder::default(),
            None,
            None,
        ) else {
            panic!("expected Sample");
        };
        assert_eq!(job.params.sweeps_per_beta, 1);
    }

    /// The chain rule lives here, not in `CancelToken`: generation 0 means a
    /// mempool job, and a mempool job is never reseed-cancelled. Without the
    /// first row an accidental unconditional `Some(job.generation)` compiles,
    /// passes clippy, and passes every other test, while silently making
    /// mempool jobs cancellable.
    #[test]
    fn the_watermark_follows_the_generation() {
        let sampler = StubSampler;
        let id = identity("sa");
        for (generation, expected) in [
            (0_u64, None),
            (1, Some(1)),
            (2, Some(2)),
            (7, Some(7)),
            (u64::MAX, Some(u64::MAX)),
        ] {
            let Prepared::Sample { job, .. } = prepare_job(
                edges_job_at_generation(1, generation),
                &sampler,
                &id,
                &generic(),
                64,
                None,
                SessionLadder::default(),
                None,
                None,
            ) else {
                panic!("generation {generation}: expected Sample");
            };
            assert_eq!(
                job.watermark, expected,
                "generation {generation}: 0 is a mempool job and never carries a watermark, a chain job carries its generation"
            );
        }
    }

    #[test]
    fn status_carries_the_headroom_fields_only_when_the_sampler_reports_them() {
        let Some(miner_msg::Msg::Status(status)) = status_msg("miner", 3, 0.5, 0, None).msg else {
            panic!("expected Status");
        };
        assert_eq!(status.headroom, None, "no report leaves headroom unset");
        assert!(!status.limit_reached);

        let reported = Headroom {
            fraction: 0.25,
            limit_reached: true,
        };
        let Some(miner_msg::Msg::Status(status)) =
            status_msg("miner", 3, 0.5, 0, Some(reported)).msg
        else {
            panic!("expected Status");
        };
        assert_eq!(status.headroom, Some(0.25));
        assert!(status.limit_reached);
    }

    #[test]
    fn status_carries_the_abandoned_watermark() {
        let Some(miner_msg::Msg::Status(status)) = status_msg("miner", 3, 0.5, 7, None).msg else {
            panic!("expected Status");
        };
        assert_eq!(
            status.abandoned_generation, 7,
            "a non-zero watermark must be carried into Status"
        );

        let Some(miner_msg::Msg::Status(status)) = status_msg("miner", 3, 0.5, 0, None).msg else {
            panic!("expected Status");
        };
        assert_eq!(
            status.abandoned_generation, 0,
            "a zero watermark must stay zero"
        );
    }

    /// A sampler that opts in to warm starts. `sample` is never reached here;
    /// these tests stop at `prepare_job`.
    struct WarmSampler;

    impl Sampler for WarmSampler {
        fn sample(
            &self,
            _graph: &IsingGraph,
            _params: &SampleParams,
        ) -> Result<Vec<SamplerResult>, crate::SampleError> {
            Ok(vec![])
        }

        fn accepts_warm_start() -> bool {
            true
        }
    }

    /// `edges_job` (2 nodes) carrying the given packed states and start point,
    /// with `num_reads` pinned.
    fn seeded_job(states: Vec<Vec<u8>>, num_reads: u32, start: (u32, u32, u32)) -> Job {
        let mut job = edges_job(1);
        if let Some(ising) = job.ising.as_mut() {
            ising.initial_spins = states;
            ising.num_reads = num_reads;
            ising.start_beta_milli = start.0;
            ising.reversal_s_milli = start.1;
            ising.reversal_pause_us = start.2;
        }
        job
    }

    fn prepared_warm_start<S: Sampler<C>, C: Coefficient>(
        job: Job,
        sampler: &S,
    ) -> Result<Option<WarmStart>, i32> {
        match prepare_job(
            job,
            sampler,
            &identity("sa"),
            &generic(),
            64,
            None,
            SessionLadder::default(),
            None,
            None,
        ) {
            Prepared::Sample { warm_start, .. } => Ok(warm_start),
            Prepared::Reject(MinerMsg {
                msg: Some(miner_msg::Msg::Reject(r)),
            }) => Err(r.reason),
            // A reject with no Reject payload; no reason code can match -1.
            Prepared::Reject(_) => Err(-1),
        }
    }

    /// Which sampler a warm-start row runs against.
    #[derive(Clone, Copy, Debug)]
    enum Kind {
        Warm,
        Plain,
    }

    /// Each row is a seeded job and the warm start `prepare_job` hands the
    /// sampler, or the reject reason. Validation is the same for every solver
    /// on this version, so one malformed job gets one answer whether or not
    /// the solver uses the states: those rows run against both samplers.
    #[test]
    fn warm_start_preparation_follows_the_table() {
        let both = [Kind::Warm, Kind::Plain];
        let malformed: Result<Option<WarmStart>, i32> = Err(RejectReason::Malformed as i32);
        let warm = |spins: Vec<Vec<i8>>, start_beta, reversal_s, reversal_pause_us| {
            Ok(Some(WarmStart {
                spins,
                start_beta,
                reversal_s,
                reversal_pause_us,
            }))
        };
        // (label, states, num_reads, start point, samplers, expected)
        let rows = [
            // Node 0 is bit 0: 0b01 = [+1, -1], 0b10 = [-1, +1],
            // 0b11 = [+1, +1].
            (
                "decoded states cut to num_reads",
                vec![vec![0b01], vec![0b10], vec![0b11]],
                2,
                (2500, 400, 7),
                &[Kind::Warm][..],
                warm(
                    vec![vec![1, -1], vec![-1, 1]],
                    Some(2.5),
                    Some(0.4),
                    Some(7),
                ),
            ),
            (
                "unset start point fields decode to none",
                vec![vec![0b01]],
                1,
                (0, 0, 0),
                &[Kind::Warm][..],
                warm(vec![vec![1, -1]], None, None, None),
            ),
            (
                "a plain sampler never receives the states",
                vec![vec![0b01]],
                1,
                (2500, 0, 0),
                &[Kind::Plain][..],
                Ok(None),
            ),
            (
                "a start point without a state is a cold job",
                vec![],
                1,
                (2500, 400, 7),
                &[Kind::Warm][..],
                Ok(None),
            ),
            (
                "2 bytes for 2 nodes",
                vec![vec![0b01, 0x00]],
                1,
                (0, 0, 0),
                &both[..],
                malformed.clone(),
            ),
            (
                "empty entry",
                vec![vec![]],
                1,
                (0, 0, 0),
                &both[..],
                malformed.clone(),
            ),
            // The padding bit is set in the second state.
            (
                "padding bit set",
                vec![vec![0b01], vec![0b100]],
                1,
                (0, 0, 0),
                &both[..],
                malformed.clone(),
            ),
            (
                "a reversal point outside the anneal",
                vec![vec![0b01]],
                1,
                (0, 1000, 0),
                &[Kind::Warm][..],
                malformed,
            ),
        ];
        for (label, states, num_reads, start, kinds, expected) in rows {
            for &kind in kinds {
                let job = seeded_job(states.clone(), num_reads, start);
                let got = match kind {
                    Kind::Warm => prepared_warm_start(job, &WarmSampler),
                    Kind::Plain => prepared_warm_start(job, &StubSampler),
                };
                assert_eq!(got, expected, "{label}: {kind:?}");
            }
        }
    }

    #[test]
    fn lossy_decode_keeps_originals_but_exact_types_do_not() {
        use crate::coefficient::{Fixed, Milli};
        let problem = hash_job(vec![], &[499, -501], &[1501]);
        let problem = IsingProblem {
            graph: Some(Graph::Edges(EdgeList {
                u: vec![0],
                v: vec![1],
            })),
            ..problem
        };
        let parsed = parse_ising::<Fixed<i8, 1>>(&problem, 0, 0, None).expect("valid");
        assert_eq!(parsed.graph.h, vec![Fixed(0), Fixed(-1)]);
        assert_eq!(parsed.graph.j, vec![Fixed(2)]);
        let mut reads = vec![SamplerResult {
            spins: vec![1, -1],
            energy_milli: 123,
        }];
        parsed
            .exact_energy
            .expect("lossy input retained")
            .rescore(&mut reads);
        assert_eq!(reads.first().map(|r| r.energy_milli), Some(-501));
        let float = parse_ising::<f64>(&problem, 0, 0, None).expect("valid");
        let milli = parse_ising::<Milli>(&problem, 0, 0, None).expect("valid");
        assert!(float.exact_energy.is_none());
        assert!(milli.exact_energy.is_none());
        assert_eq!(milli.graph.h, vec![Fixed(499), Fixed(-501)]);
    }

    #[test]
    fn a_family_binding_does_not_change_the_plain_model() {
        let plain = edges_job(1).ising.unwrap();
        let bound = IsingProblem {
            family: Some(quip_proto::v1::FamilyBinding {
                node_ids: vec![10, 11],
                offset_milli: 5,
                ..Default::default()
            }),
            ..plain.clone()
        };
        let plain = parse_ising::<f64>(&plain, 100, 100, None).expect("plain");
        let bound = parse_ising::<f64>(&bound, 100, 100, None).expect("bound");
        assert_eq!(bound.graph.edges, plain.graph.edges);
        assert_eq!(bound.graph.h, plain.graph.h);
        assert_eq!(bound.graph.j, plain.graph.j);
    }

    // Explicit family jobs (FAM-64 to FAM-69) on the one-edge model of
    // `edges_job`, bound to the layered construction with one layer.

    const ONE_EDGE: Contract = Contract {
        family_id: "vectors/uniform-field",
        revision: 1,
        schema: quip_solver_conformance::families::layered::UNIFORM_FIELD,
        metadata_kinds: &[1],
        limits: InstanceLimits::FAM_37,
        size_bounds: quip_solver_conformance::families::layered::example_size_bounds,
        construction: Some(&quip_solver_conformance::families::layered::LAYERED),
    };
    const RESTRICTED: Contract = Contract {
        family_id: "vectors/restricted-field",
        ..ONE_EDGE
    };
    /// One layer, field 0.
    const P_L1: [u8; 19] = [0x01, 1, 0, 2, 0, 0, 0, 1, 0, 2, 0, 4, 0, 0, 0, 0, 0, 0, 0];
    /// Two layers, field 0.
    const P_L2: [u8; 19] = [0x01, 1, 0, 2, 0, 0, 0, 2, 0, 2, 0, 4, 0, 0, 0, 0, 0, 0, 0];
    /// Two layers, field 5000: over the schema bound (code 9).
    const P_F5000: [u8; 19] = [
        0x01, 1, 0, 2, 0, 0, 0, 2, 0, 2, 0, 4, 0, 0, 0, 0x88, 0x13, 0, 0,
    ];
    const P_MALFORMED: [u8; 1] = [0x02];
    const ACCEPTED: &[FamilyClaim] = &[
        FamilyClaim {
            revisions: &[ONE_EDGE],
            only_params: &[],
        },
        FamilyClaim {
            revisions: &[RESTRICTED],
            only_params: &[&P_L2],
        },
    ];
    /// The layered metadata region for `layers` layers of two nodes.
    fn region(layers: u8) -> Vec<u8> {
        vec![1, 0, 1, 0, 6, 0, 0, 0, layers, 0, 2, 0, 0, 0]
    }

    fn accepted() -> FamilyTable {
        Declaration {
            solver_id: "quip-test/one-edge",
            generated: &[],
            accepted: ACCEPTED,
        }
        .validate()
        .expect("the test declaration is valid")
    }

    /// Set `instance_digest` to the FAM-68 digest of the job as it stands,
    /// when the job is within the FAM-37 bounds.
    fn seal(job: &mut Job) {
        let ising = job.ising.as_mut().expect("job has a model");
        let (h, j) = crate::encoding::decode_milli(ising).expect("model decodes");
        let binding = ising.family.as_mut().expect("job has a binding");
        let family = binding.family.as_ref().expect("binding has a descriptor");
        let descriptor = Descriptor::new(
            family.family_id.as_bytes(),
            family.revision,
            &family.params,
            IdContext::Lease,
        )
        .expect("valid id");
        let parts = InstanceParts {
            descriptor_digest: descriptor.digest(),
            topology_order_digest: [3; 32],
            nonce: Some([4; 32]),
            node_ids: binding.node_ids.clone(),
            edges: vec![(0, 1)],
            h,
            j,
            offset_milli: binding.offset_milli,
            metadata: binding.metadata.clone(),
        };
        // An instance beyond a bound has no digest to seal; code 13 wins first.
        if let Ok(instance) = Instance::new(parts, &InstanceLimits::FAM_37, &[1], None) {
            binding.instance_digest = instance.digest().to_vec();
        }
    }

    /// `edges_job` with a valid binding for `P_L1` on `vectors/uniform-field`.
    fn bound_job() -> Job {
        let mut job = edges_job(1);
        if let Some(ising) = job.ising.as_mut() {
            ising.family = Some(quip_proto::v1::FamilyBinding {
                family: Some(quip_proto::v1::FamilyDescriptor {
                    family_id: ONE_EDGE.family_id.into(),
                    revision: 1,
                    params: P_L1.to_vec(),
                    params_digest: params_digest(&P_L1).to_vec(),
                }),
                nonce: vec![4; 32],
                instance_digest: vec![],
                metadata: region(1),
                topology_order_digest: vec![3; 32],
                node_ids: vec![10, 11],
                offset_milli: 250,
            });
        }
        seal(&mut job);
        job
    }

    /// `bound_job` with the FAM-65 faults in `faults`, each by its code.
    fn faulty_job(faults: &[u8]) -> Job {
        let mut job = bound_job();
        let has = |code| faults.contains(&code);
        {
            let binding = job
                .ising
                .as_mut()
                .and_then(|i| i.family.as_mut())
                .expect("bound");
            let family = binding.family.as_mut().expect("descriptor");
            let set_params = |family: &mut quip_proto::v1::FamilyDescriptor, p: &[u8]| {
                family.params = p.to_vec();
                family.params_digest = params_digest(p).to_vec();
            };
            if has(10) {
                RESTRICTED.family_id.clone_into(&mut family.family_id);
            }
            if has(9) {
                set_params(family, &P_F5000);
            }
            if has(7) {
                set_params(family, &P_MALFORMED);
            }
            if has(8) {
                family.params_digest = vec![0; 32];
            }
            if has(13) {
                binding.offset_milli = (1 << 56) + 1;
            }
            if has(16) {
                binding.metadata = region(3);
            }
        }
        seal(&mut job);
        if has(15) {
            let binding = job
                .ising
                .as_mut()
                .and_then(|i| i.family.as_mut())
                .expect("bound");
            if let Some(first) = binding.instance_digest.first_mut() {
                *first ^= 1;
            }
        }
        job
    }

    fn binding_code(job: &Job) -> Result<Option<FamilyContext>, Code> {
        let ising = job.ising.as_ref().expect("job has a model");
        crate::families::check_binding(&accepted(), ising, &[(0, 1)])
    }

    /// FAM-65: with every fault present the lowest code wins; removing the
    /// winner each time exposes the next code in order.
    #[test]
    fn binding_checks_run_in_fam_65_order() {
        let ladder: [(u8, Code); 7] = [
            (7, Code::ParamsMalformed),
            (8, Code::ParamsDigestMismatch),
            (9, Code::ParamsOutOfBounds),
            (10, Code::ParamsRestricted),
            (13, Code::BoundsExceeded),
            (15, Code::InstanceDigestMismatch),
            (16, Code::MetadataInvalid),
        ];
        for (at, (_, expected)) in ladder.iter().enumerate() {
            let faults = ladder
                .iter()
                .skip(at)
                .map(|(code, _)| *code)
                .collect::<Vec<_>>();
            let got = binding_code(&faulty_job(&faults)).map(|c| c.is_some());
            assert_eq!(got, Err(*expected), "faults {faults:?}");
        }
        let context = binding_code(&bound_job())
            .expect("a valid binding passes")
            .expect("an accepted family gives a context");
        assert_eq!(context.source(), FamilySource::ExplicitJob);
        assert_eq!(context.offset_milli(), 250);
        assert_eq!(context.params(), &P_L1);
        assert_eq!(context.instance().node_ids(), &[10, 11]);

        // FAM-42 wire reasons for the explicit-job phase.
        let wire = |faults: &[u8]| {
            reject_reason_for_with(
                faulty_job(faults),
                &StubSampler,
                &identity("sa"),
                &accepted(),
            )
        };
        let malformed = Some(RejectReason::Malformed as i32);
        assert_eq!(wire(&[9, 10]), malformed, "code 9 beats code 10");
        assert_eq!(wire(&[10]), Some(RejectReason::FamilyUnsupported as i32));
        assert_eq!(wire(&[13, 15]), Some(RejectReason::TooLarge as i32));
        assert_eq!(wire(&[15, 16]), malformed);
        assert_eq!(wire(&[16]), malformed);
        assert_eq!(wire(&[]), None);
    }

    /// FAM-65, FAM-69, G12: an unlisted pair, a binding without a descriptor,
    /// and a generic table all solve the plain model, faults and all.
    #[test]
    fn unlisted_bindings_are_solved_as_plain_models() {
        let mut unlisted = faulty_job(&[15, 16]);
        if let Some(family) = unlisted
            .ising
            .as_mut()
            .and_then(|i| i.family.as_mut())
            .and_then(|b| b.family.as_mut())
        {
            "vectors/other".clone_into(&mut family.family_id);
        }
        assert!(matches!(binding_code(&unlisted), Ok(None)));
        let mut no_descriptor = faulty_job(&[15]);
        if let Some(binding) = no_descriptor.ising.as_mut().and_then(|i| i.family.as_mut()) {
            binding.family = None;
        }
        assert!(matches!(binding_code(&no_descriptor), Ok(None)));
        assert_eq!(
            reject_reason_for_with(faulty_job(&[15]), &StubSampler, &identity("sa"), &generic()),
            None
        );
    }

    /// FAM-64: the `topology_hash` graph form is code 15 for an accepted
    /// family, even when the cached graph resolves to the bound instance and
    /// every other check would pass.
    #[test]
    fn a_topology_hash_form_binding_is_code_15() {
        let cache = TopologyCache::from_proto(&Topology {
            hash: vec![9; 32],
            nodes: vec![10, 11],
            edges: Some(EdgeList {
                u: vec![10],
                v: vec![11],
            }),
            allowed_h_milli: vec![],
            allowed_j_milli: vec![],
        });
        let mut job = bound_job();
        if let Some(ising) = job.ising.as_mut() {
            ising.graph = Some(Graph::TopologyHash(vec![9; 32]));
        }
        assert_eq!(
            binding_code(&job).map(|c| c.is_some()),
            Err(Code::InstanceDigestMismatch)
        );
        let reason = match prepare_job(
            job,
            &StubSampler,
            &identity("sa"),
            &accepted(),
            64,
            None,
            SessionLadder::default(),
            Some(&cache),
            None,
        ) {
            Prepared::Reject(MinerMsg {
                msg: Some(miner_msg::Msg::Reject(r)),
            }) => Some(r.reason),
            _ => None,
        };
        assert_eq!(reason, Some(RejectReason::Malformed as i32));
        // The same model in the edges form passes, so only the form differs.
        assert!(matches!(binding_code(&bound_job()), Ok(Some(_))));
    }

    /// G9: the parse, shape, size, model-limit and warm-start checks of a
    /// plain job run before any binding check.
    #[test]
    fn plain_checks_come_before_binding_checks() {
        let table = accepted();
        let over_field = BackendIdentity {
            limits: crate::limits::ModelLimits {
                max_local_field_milli: Some(1999),
                ..crate::limits::ModelLimits::UNSTATED
            },
            ..identity("sa")
        };
        assert_eq!(
            reject_reason_for_with(faulty_job(&[15]), &StubSampler, &over_field, &table),
            Some(RejectReason::TooLarge as i32),
            "model limits before code 15"
        );
        let mut bad_start = faulty_job(&[13]);
        if let Some(ising) = bad_start.ising.as_mut() {
            ising.initial_spins = vec![vec![1]];
            ising.reversal_s_milli = 1000;
        }
        assert_eq!(
            reject_reason_for_with(bad_start, &StubSampler, &identity("sa"), &table),
            Some(RejectReason::Malformed as i32),
            "warm-start shape before code 13"
        );
        let mut small = identity("sa");
        small.max_nodes = 1;
        assert_eq!(
            reject_reason_for_with(faulty_job(&[15]), &StubSampler, &small, &table),
            Some(RejectReason::TooLarge as i32),
            "max_nodes before code 15"
        );
    }

    /// An opted-in sampler gets the context of a passing binding; any other
    /// sampler gets none. Neither job carries an offset (FAM-64).
    #[test]
    fn only_an_opted_in_sampler_gets_the_explicit_job_context() {
        let table = accepted();
        let family_of = |prepared: Prepared<f64>| match prepared {
            Prepared::Sample { family, .. } => family,
            Prepared::Reject(_) => panic!("a valid binding must prepare"),
        };
        let plain = family_of(prepare_job(
            bound_job(),
            &StubSampler,
            &identity("sa"),
            &table,
            64,
            None,
            SessionLadder::default(),
            None,
            None,
        ));
        assert!(plain.is_none());
        let aware = family_of(prepare_job(
            bound_job(),
            &AwareStub,
            &identity("sa"),
            &table,
            64,
            None,
            SessionLadder::default(),
            None,
            None,
        ))
        .expect("an opted-in sampler gets the context");
        assert_eq!(aware.source(), FamilySource::ExplicitJob);
    }

    /// A seeded explicit job with a valid binding gives a sampler that opts in
    /// to both features its start states and its family context.
    #[test]
    fn a_seeded_explicit_job_keeps_both_warm_start_and_family() {
        let mut job = bound_job();
        if let Some(ising) = job.ising.as_mut() {
            ising.initial_spins = vec![vec![0b01]];
            ising.num_reads = 1;
        }
        seal(&mut job);
        let prepared = prepare_job(
            job,
            &WarmAwareStub,
            &identity("sa"),
            &accepted(),
            64,
            None,
            SessionLadder::default(),
            None,
            None,
        );
        let Prepared::Sample {
            warm_start, family, ..
        } = prepared
        else {
            panic!("a valid seeded binding must prepare");
        };
        assert!(warm_start.is_some());
        assert!(family.is_some());
    }

    struct WarmAwareStub;

    impl Sampler for WarmAwareStub {
        fn sample(
            &self,
            _graph: &IsingGraph,
            _params: &SampleParams,
        ) -> Result<Vec<SamplerResult>, crate::SampleError> {
            Ok(vec![])
        }

        fn accepts_warm_start() -> bool {
            true
        }

        fn accepts_family_metadata() -> bool {
            true
        }
    }

    struct AwareStub;

    impl Sampler for AwareStub {
        fn sample(
            &self,
            _graph: &IsingGraph,
            _params: &SampleParams,
        ) -> Result<Vec<SamplerResult>, crate::SampleError> {
            Ok(vec![])
        }

        fn accepts_family_metadata() -> bool {
            true
        }
    }
}
