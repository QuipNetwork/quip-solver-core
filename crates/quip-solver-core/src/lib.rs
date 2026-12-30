//! The Quip solver contract.
//!
//! Holds the [`Sampler`] trait every solver implements, the base Ising types,
//! the CSR representation GPU backends upload, the beta ladder, the adaptive
//! sampling budget, and the generic gRPC session loop. A solver provides a
//! [`Sampler`] and calls [`run`]; this crate owns everything else (Hello and
//! Welcome, Configure, credits, reject reasons, Status, Shutdown, exit codes).

pub mod adapt;
mod backend;
pub mod beta;
mod calibrate;
pub mod cli;
pub mod coefficient;
pub mod config;
pub mod csr;
mod display;
pub mod driver;
mod encoding;
pub mod error;
pub mod families;
mod headroom;
pub mod iqm;
pub mod ising;
mod job;
mod lease;
pub mod limits;
pub mod logging;
pub mod options;
mod pipeline;
mod session;
mod task;
mod topology;

pub use backend::{BackendIdentity, EXACT_COEFFICIENTS_FEATURE, LINEAR_SCHEDULE_FEATURE};
pub use calibrate::Calibration;
pub use cli::CommonArgs;
pub use csr::CsrGraph;
pub use error::SampleError;
pub use headroom::Headroom;
pub use iqm::IqmModel;
pub use ising::{
    Algorithm, BetaLadder, BetaSchedule, IsingGraph, SampleParams, SamplerResult, WarmStart,
};
pub use lease::{FamilyLease, Lease, LeaseSink, LeaseStopped};
pub use limits::ModelLimits;
pub use options::{OptionDecl, OptionValue, SolveOptions};
pub use quip_protocol::lease::TopologyView;
pub use session::{
    capabilities, capabilities_for, run, run_code, OpenError, CALIBRATE_FEATURE,
    INITIAL_SPINS_FEATURE,
};
pub use topology::{NativeTopology, TopologyFit};

/// Family descriptors, canonical instances, `ChaCha8` streams, and nonce
/// derivation.
///
/// Re-exported for the same reason as [`quip_protocol`]. A solver that derives
/// a nonce calls `quip_solver_core::ising_generators::random::derive_nonce`
/// without adding a dependency that must move in lockstep.
pub use ising_generators;
/// The generated protobuf and tonic stubs for the wire contract.
///
/// Re-exported so a solver depends on this one crate. Reaching for
/// `quip-proto` directly only pins a second version of the same code.
pub use quip_proto;
/// The consensus primitives: energy and diversity scoring, the `ChaCha8` draw,
/// wire codecs, and the handshake.
///
/// Re-exported for the same reason as [`quip_proto`]. A solver that scores its
/// own solutions calls `quip_solver_core::quip_protocol::scoring::energy_milli`
/// rather than adding a second dependency that must move in lockstep.
pub use quip_protocol;
/// Process exit codes from SPEC section 2, and the values `Fatal.exit_code`
/// carries.
pub use quip_protocol::session::ExitCode;

use crate::coefficient::Coefficient;

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

/// Cancellation point for in-flight work.
///
/// The session raises it when the coordinator abandons a round; the solver
/// reads it to skip work nobody is waiting for. Cheap to clone (one
/// `Arc<AtomicU64>`) and monotonic, so out-of-order or repeated cancels are
/// idempotent.
///
/// Watermarks are opaque and start at 1. The stored value `0` is the sentinel
/// for "nothing cancelled yet", so a fresh token cancels nothing. Which jobs
/// carry a watermark at all is a caller decision: a job built with
/// `watermark: None` is never cancelled.
#[derive(Clone, Default)]
pub struct CancelToken(Arc<AtomicU64>);

impl CancelToken {
    /// Abandon every watermark at or below `watermark`.
    pub fn cancel_through(&self, watermark: u64) {
        let _ = self.0.fetch_max(watermark, Ordering::Relaxed);
    }

    /// The highest watermark abandoned so far. `0` means nothing is abandoned.
    #[must_use]
    pub fn abandoned(&self) -> u64 {
        self.0.load(Ordering::Relaxed)
    }

    /// True when this job's watermark has been abandoned.
    #[must_use]
    pub fn is_cancelled(&self, watermark: Option<u64>) -> bool {
        let Some(w) = watermark else { return false };
        let point = self.0.load(Ordering::Relaxed);
        point != 0 && w <= point
    }
}

#[cfg(test)]
mod cancel_tests {
    use super::CancelToken;

    #[test]
    fn cancel_token_marks_watermarks_monotonically() {
        // (label, cancel_through calls in order, watermark, expected)
        let rows: [(&str, &[u64], Option<u64>, bool); 9] = [
            ("nothing cancelled yet", &[], Some(5), false),
            ("at the cancel point", &[5], Some(5), true),
            ("below the cancel point", &[5], Some(4), true),
            ("above the cancel point", &[5], Some(6), false),
            ("no watermark is never cancelled", &[u64::MAX], None, false),
            // A lower value must not lower the cancel point.
            ("monotonic at the high point", &[7, 3], Some(7), true),
            ("monotonic below the high point", &[7, 3], Some(4), true),
            // The zero sentinel must not read as "watermark 0 is cancelled".
            ("fresh token, watermark 0", &[], Some(0), false),
            ("fresh token, watermark 1", &[], Some(1), false),
        ];
        for (label, calls, watermark, expected) in rows {
            let t = CancelToken::default();
            for &point in calls {
                t.cancel_through(point);
            }
            assert_eq!(t.is_cancelled(watermark), expected, "{label}");
        }
    }
}

/// One job entering the streaming sampler.
pub struct StreamJob<C: Coefficient = f64> {
    /// Opaque job id from the coordinator (echoed on Result/Reject).
    pub job_id: Vec<u8>,
    /// Wire-parsed Ising problem for this job.
    pub graph: IsingGraph<C>,
    /// Resolved sampling knobs for this job.
    pub params: SampleParams,
    /// Cancellation watermark for this job, or `None` when the job cannot be
    /// cancelled. The caller decides which jobs carry one.
    pub watermark: Option<u64>,
}

/// One job entering [`Sampler::sample_stream_warm`]: the plain job, plus its
/// warm start when the coordinator sent one and its family context when the
/// sampler opted in and the job carries one.
#[non_exhaustive]
pub struct WarmStreamJob<C: Coefficient = f64> {
    /// The job, exactly as [`Sampler::sample_stream`] would receive it.
    pub job: StreamJob<C>,
    /// Start states and anneal start point, or `None` for a cold job.
    pub warm_start: Option<WarmStart>,
    /// The validated family structure, or `None` for a job without one. Set
    /// only when [`Sampler::accepts_family_metadata`] is `true`.
    pub family: Option<families::FamilyContext>,
}

/// One job leaving the streaming sampler, in completion order.
pub struct StreamResult {
    /// Opaque job id, matching the inbound [`StreamJob`].
    pub job_id: Vec<u8>,
    /// Completed samples, a device error, or a cancelled watermark.
    pub outcome: StreamOutcome,
    /// Per-model device/sample time in microseconds, reported in `SamplerMeta`.
    pub device_access_time_us: u64,
}

/// Outcome of one streamed job.
pub enum StreamOutcome {
    /// Ran to completion, or failed with a device condition.
    Completed(Result<Vec<SamplerResult>, SampleError>),
    /// Abandoned because its watermark was cancelled; the caller has moved
    /// on, so nothing is sent upstream — only the local credit is refunded to
    /// keep pipeline depth for the live round.
    Cancelled,
}

/// A backend that samples Ising problems for the miner harness.
///
/// Implementations own their device and algorithm. Only [`sample`](Sampler::sample)
/// is required; the other methods default to a no-governor, uncapped backend
/// (the CPU miner's shape).
pub trait Sampler<C: Coefficient = f64>: Send + Sync + 'static {
    /// Whether the backend draws lease problems itself, without opening a device.
    #[must_use]
    fn generates_locally() -> bool
    where
        Self: Sized,
    {
        false
    }

    /// Work a lease on a dedicated thread. Poll the sink to observe stops.
    /// Report each salt once, with `LeaseSink::push` for its reads or
    /// `LeaseSink::screen` when the backend screened it out. For a family
    /// lease, read the admitted inputs with `Lease::family` and generate each
    /// instance from `FamilyLease::generate`. Count a salt that generation
    /// skipped with `LeaseSink::skip`, and report energies with the instance
    /// offset included.
    ///
    /// # Errors
    /// Returns a device condition, or a device fault if local generation is unsupported.
    fn sample_lease(
        &self,
        _lease: &Lease,
        _topology: &TopologyView,
        _params: &SampleParams,
        _out: &LeaseSink,
    ) -> Result<(), SampleError> {
        Err(SampleError::DeviceFault(
            "sample_lease called on a sampler that does not generate locally".into(),
        ))
    }

    /// Sample one job.
    ///
    /// Each reported energy must be the exact energy of the model received by
    /// the solver, as required for an `f64` solver. The session skips rescoring
    /// when coefficient conversion preserves the exact problem. Otherwise it
    /// scores the returned spins against the original milli coefficients.
    ///
    /// # Errors
    ///
    /// Returns a [`SampleError`] when the device cannot complete the job.
    /// Use `Capacity` for a size bound, `DeviceBusy` for transient load, and
    /// `DeviceFault` for a state that needs a restart.
    fn sample(
        &self,
        graph: &IsingGraph<C>,
        params: &SampleParams,
    ) -> Result<Vec<SamplerResult>, SampleError>;

    /// The beta ladder this sampler runs for a job with these `params`.
    /// `--solve` reports it in the `sampler` output as `beta_ladder`, with
    /// `reported_by` set to `"sampler"`.
    ///
    /// A solver that lists [`LINEAR_SCHEDULE_FEATURE`] must override this, and
    /// return the ladder its kernel builds, so the output states what ran. The
    /// conformance gate fails a solver that lists the feature and does not.
    /// Derive the answer from `graph` and `params` alone, not from the state of
    /// an earlier call.
    ///
    /// The default is `None`: `--solve` reports the ladder
    /// [`BetaLadder::from_params`] builds from the request, with `reported_by`
    /// set to `"sdk"`. That is only the request, not proof of what ran.
    fn beta_ladder(&self, _graph: &IsingGraph<C>, _params: &SampleParams) -> Option<BetaLadder> {
        None
    }

    /// Stream-process jobs: pull from `jobs`, keep up to [`stream_width`] models
    /// in flight, emit each result to `out` in completion order. Blocks until
    /// `jobs` closes and all in-flight finish. Runs on a blocking thread (uses
    /// `blocking_recv`/`blocking_send`), so it must not be called from an async
    /// task directly. Default: serial loop over [`sample`](Sampler::sample).
    ///
    /// [`stream_width`]: Sampler::stream_width
    fn sample_stream(
        &self,
        jobs: tokio::sync::mpsc::Receiver<StreamJob<C>>,
        out: tokio::sync::mpsc::Sender<StreamResult>,
        cancel: CancelToken,
    ) {
        serial_stream(self, jobs, &out, &cancel, |j| (j, None, None));
    }

    /// The options `--solve` accepts in its `options` object, each with the
    /// type its value must have. Answered without a device, because
    /// `--capabilities` advertises it as `solve_options`.
    ///
    /// Default: none. `--solve` refuses, with exit 64 and before sampling, an
    /// option that is not listed here or whose value has another type. A
    /// sampler therefore finds only declared names, with values of the declared
    /// type, in [`SampleParams::options`].
    #[must_use]
    fn solve_options() -> &'static [OptionDecl]
    where
        Self: Sized,
    {
        &[]
    }

    /// Whether this solver supports `value` for the declared option `name`.
    /// `--solve` calls it for each option, after the type check and before
    /// sampling.
    ///
    /// Default: every value of the declared type is supported. Override it to
    /// refuse a value the solver cannot apply, for example a string outside an
    /// enumerated set. A refused value exits 64, with a message that names the
    /// option and the value. A solver that runs anyway must warn on stderr
    /// instead; it must never ignore the value silently.
    ///
    /// # Errors
    ///
    /// A reason for the operator when the value is not supported.
    fn check_option(_name: &str, _value: &OptionValue) -> Result<(), String>
    where
        Self: Sized,
    {
        Ok(())
    }

    /// Whether this backend serves `ISING_GENERATE` leases. Answered without a
    /// device, like [`declared_stream_width`](Sampler::declared_stream_width),
    /// because `--capabilities` reads it too.
    ///
    /// Default `true`. When `false`, the session lists only `ISING_SAMPLE` in
    /// `supported_kinds`, advertises no `generators`, and answers every
    /// `ISING_GENERATE` job with `Reject` reason `UNSUPPORTED_KIND`. Return
    /// `false` for a backend billed per call, or one that only descends from
    /// start states the coordinator supplies. Such a backend must not list
    /// `generated` families in its [`declaration`](Sampler::declaration):
    /// [`DeclarationError::GeneratedWithoutLeases`](families::DeclarationError::GeneratedWithoutLeases)
    /// reports the mismatch.
    #[must_use]
    fn accepts_leases() -> bool
    where
        Self: Sized,
    {
        true
    }

    /// Whether this backend serves `IQM_SAMPLE` jobs (integer quadratic
    /// models). Answered without a device, like
    /// [`accepts_leases`](Sampler::accepts_leases), because `--capabilities`
    /// reads it too.
    ///
    /// Default `false`: the session leaves `IQM_SAMPLE` out of
    /// `supported_kinds` and answers every `IQM_SAMPLE` job with `Reject`
    /// reason `UNSUPPORTED_KIND`, and `--solve` refuses the IQM form with exit
    /// 64. Return `true` together with an override of
    /// [`sample_iqm`](Sampler::sample_iqm).
    #[must_use]
    fn accepts_iqm() -> bool
    where
        Self: Sized,
    {
        false
    }

    /// Sample one integer quadratic model. Called only when
    /// [`accepts_iqm`](Sampler::accepts_iqm) is `true`, on a blocking thread
    /// of its own.
    ///
    /// The session runs at most [`stream_width`](Sampler::stream_width) calls
    /// of `sample_iqm` at once. Those calls can overlap the Ising pipeline
    /// ([`sample_stream`](Sampler::sample_stream) and its `sample` calls), so a
    /// backend that serves both kinds on one device must serialize its own
    /// device access.
    ///
    /// Return one assignment per read, exactly `params.num_reads` in all, each
    /// with one value per variable no greater than its bound. The SDK checks
    /// the count and each assignment and scores it with
    /// [`IqmModel::energy_milli`](iqm::IqmModel::energy_milli); any other
    /// output is a device fault.
    ///
    /// # Errors
    ///
    /// Same as [`sample`](Sampler::sample). The default declines every model
    /// with a `DeviceFault`, because a sampler that lists `IQM_SAMPLE` must
    /// override it.
    fn sample_iqm(
        &self,
        _model: &IqmModel,
        _params: &SampleParams,
    ) -> Result<Vec<Vec<u32>>, SampleError> {
        Err(SampleError::DeviceFault(
            "sample_iqm called on a sampler that does not accept IQM_SAMPLE".into(),
        ))
    }

    /// Whether this backend serves the `Calibrate` exchange. Answered without
    /// a device, like [`accepts_leases`](Sampler::accepts_leases), because
    /// `--capabilities` reads it too.
    ///
    /// Default `false`: the session advertises no `calibrate` feature and
    /// answers every `Calibrate` with `CalibrateDone` outcome `FAILED`. Return
    /// `true` together with an override of [`calibrate`](Sampler::calibrate);
    /// the session then adds [`CALIBRATE_FEATURE`] to the advertised features.
    #[must_use]
    fn accepts_calibrate() -> bool
    where
        Self: Sized,
    {
        false
    }

    /// Tune the solver against the reference instances of one `Calibrate`.
    /// Called only when [`accepts_calibrate`](Sampler::accepts_calibrate) is
    /// `true`, on a blocking thread of its own, one call at a time.
    /// `topology` is the session's latest `Topology`.
    ///
    /// Do not change the tuning the solver runs with here. Return the change
    /// as a [`Calibration`]: the session applies it only when this call
    /// returns `Ok` before `request.deadline_ms`, and answers `DONE`. An `Err`
    /// answers `FAILED`, and a call still running at the deadline answers
    /// `DEADLINE_PASSED`; in both cases the solver keeps its current tuning
    /// and the session continues. The session does not stop a call that
    /// overruns its deadline, so a long search should read the deadline
    /// itself.
    ///
    /// The session does not hold jobs during a calibration, so this hook and
    /// the [`Calibration`] apply step must be safe alongside
    /// [`sample`](Sampler::sample) if a coordinator breaks the order.
    ///
    /// # Errors
    ///
    /// Any [`SampleError`]: the session answers `FAILED` with the error text
    /// as the summary, and does not end the session. The default declines
    /// every request, because a sampler that lists `calibrate` must override
    /// it.
    fn calibrate(
        &self,
        _request: &quip_proto::v1::Calibrate,
        _topology: &quip_proto::v1::Topology,
    ) -> Result<Calibration<Self>, SampleError> {
        Err(SampleError::Declined(
            "calibrate called on a sampler that does not accept Calibrate".into(),
        ))
    }

    /// Whether this backend uses warm-start states (`IsingProblem` fields 9 to
    /// 12). Answered without a device, like
    /// [`declared_stream_width`](Sampler::declared_stream_width), because
    /// `--capabilities` reads it too.
    ///
    /// Default `false`: the session feeds [`sample_stream`](Sampler::sample_stream)
    /// and the states never reach the backend. When `true`, the session
    /// advertises the `initial-spins` feature and feeds every job through
    /// [`sample_stream_warm`](Sampler::sample_stream_warm) instead. Override it
    /// together with [`sample_warm`](Sampler::sample_warm), or with
    /// `sample_stream_warm` for a backend that keeps several models in flight.
    #[must_use]
    fn accepts_warm_start() -> bool
    where
        Self: Sized,
    {
        false
    }

    /// Sample one seeded job. Called only when
    /// [`accepts_warm_start`](Sampler::accepts_warm_start) is `true`.
    /// Default: ignore `warm` and call [`sample`](Sampler::sample).
    ///
    /// # Errors
    ///
    /// Same as [`sample`](Sampler::sample).
    fn sample_warm(
        &self,
        graph: &IsingGraph<C>,
        params: &SampleParams,
        warm: &WarmStart,
    ) -> Result<Vec<SamplerResult>, SampleError> {
        let _ = warm;
        self.sample(graph, params)
    }

    /// The warm-start form of [`sample_stream`](Sampler::sample_stream), with
    /// the same contract. Called instead of `sample_stream` only when
    /// [`accepts_warm_start`](Sampler::accepts_warm_start) or
    /// [`accepts_family_metadata`](Sampler::accepts_family_metadata) is `true`.
    /// Default: serial loop over [`sample_warm`](Sampler::sample_warm) for a
    /// seeded job and [`sample`](Sampler::sample) for a cold one.
    fn sample_stream_warm(
        &self,
        jobs: tokio::sync::mpsc::Receiver<WarmStreamJob<C>>,
        out: tokio::sync::mpsc::Sender<StreamResult>,
        cancel: CancelToken,
    ) {
        serial_stream(self, jobs, &out, &cancel, |w| {
            (w.job, w.warm_start, w.family)
        });
    }

    /// Whether this backend uses the validated family structure of a job.
    /// Answered without a device.
    ///
    /// Default `false`: the backend sees the plain model only. When `true`,
    /// the session calls [`sample_stream_warm`](Sampler::sample_stream_warm)
    /// for every job (plain jobs, legacy lease salts, and family jobs) and
    /// never calls [`sample_stream`](Sampler::sample_stream). A job that
    /// carries a [`FamilyContext`](families::FamilyContext) reaches
    /// [`sample_family`](Sampler::sample_family) through the default loop.
    ///
    /// A backend that overrides `sample_stream` must also override
    /// `sample_stream_warm` and route each job with `family: Some(..)` to
    /// `sample_family`. Without that override, all of its jobs run through the
    /// default serial loop.
    #[must_use]
    fn accepts_family_metadata() -> bool
    where
        Self: Sized,
    {
        false
    }

    /// Sample one job with its validated family structure. Called only when
    /// [`accepts_family_metadata`](Sampler::accepts_family_metadata) is `true`
    /// and the job carries a context. Report the energy of `graph` without the
    /// offset: the session adds it for a lease salt (FAM-52) and never for an
    /// explicit job (FAM-64).
    /// Default: ignore `family` and call [`sample_warm`](Sampler::sample_warm)
    /// for a seeded job, [`sample`](Sampler::sample) for a cold one.
    ///
    /// # Errors
    ///
    /// Same as [`sample`](Sampler::sample).
    fn sample_family(
        &self,
        graph: &IsingGraph<C>,
        params: &SampleParams,
        warm: Option<&WarmStart>,
        family: &families::FamilyContext,
    ) -> Result<Vec<SamplerResult>, SampleError> {
        let _ = family;
        match warm {
            Some(w) => self.sample_warm(graph, params, w),
            None => self.sample(graph, params),
        }
    }

    /// Number of models the backend keeps in flight. Default 1 (serial).
    fn stream_width(&self) -> usize {
        1
    }

    /// The stream width this backend advertises, answered without a device.
    ///
    /// `--capabilities` must not open the device, so it cannot call
    /// [`stream_width`](Sampler::stream_width), which takes `&self`. Both the
    /// flag and the in-session `Capabilities` reply read this instead, so the
    /// two answers are the same number by construction — SPEC section 8 says
    /// they are the same message.
    ///
    /// A backend that keeps several models in flight overrides this and
    /// [`stream_width`](Sampler::stream_width) with the same value. The session
    /// logs an error when they disagree, because the advertised number is then
    /// a misdeclaration.
    ///
    /// A backend whose width is a property of the opened device — a lane count
    /// derived from the GPU's multiprocessor count, say — has no honest static
    /// answer and declares `0`: width unknown until the device opens. The
    /// session then skips the mismatch check, and the in-session
    /// `Capabilities` reply carries the live width while `--capabilities`
    /// keeps the `0`.
    #[must_use]
    fn declared_stream_width() -> u32
    where
        Self: Sized,
    {
        1
    }

    /// The stable `solver_id` and the family revisions this backend lists,
    /// answered without a device, because `--capabilities` reads it too.
    ///
    /// Default: [`Declaration::GENERIC`](families::Declaration::GENERIC), the
    /// generic tier. The session validates it once at start and refuses to run
    /// any mode with an invalid one (exit 70).
    #[must_use]
    fn declaration() -> families::Declaration
    where
        Self: Sized,
    {
        families::Declaration::GENERIC
    }

    /// The working graph of the device in native ids, or `None` for a backend
    /// without a fixed graph, such as a CPU. The session reads it once, after
    /// the device opens. It advertises the graph's hash as
    /// `Capabilities.native_topology_hash` in Hello and in the
    /// `GetCapabilities` reply, and it refuses every lease and every hash job
    /// on a `Topology` that names a qubit or a coupler the graph lacks with
    /// `TOPOLOGY_MISMATCH`, so the device never anneals a clamped model.
    /// `--capabilities` runs with the device closed and carries no hash.
    /// Default `None`: no hash, and every `Topology` fits.
    fn native_topology(&self) -> Option<NativeTopology> {
        None
    }

    /// Current utilization for Status messages. `0.0` when no governor.
    fn utilization(&self) -> f64 {
        0.0
    }

    /// The budget this solver has left, copied into `Status.headroom` and
    /// `Status.limit_reached` on every `Status` the session sends. The session
    /// calls it for each `Status`, so it must be cheap.
    ///
    /// Default `None`: `headroom` stays unset and `limit_reached` is false. A
    /// solver that reports `limit_reached` as true must refuse every job it
    /// receives with `OVERLOADED` until the limit resets. See SPEC section 4.
    fn headroom(&self) -> Option<Headroom> {
        None
    }

    /// Whether to briefly back off before the next job (governor backpressure).
    fn should_throttle(&self) -> bool {
        false
    }

    /// Largest `num_reads` this backend accepts. Defaults to no cap; a backend
    /// with a device-memory bound overrides it.
    fn max_reads(&self) -> u32 {
        u32::MAX
    }

    /// Apply this backend's configuration from `Configure.backend_toml` — the
    /// verbatim `config.toml` subsection the coordinator forwards. Called once,
    /// when the first `Configure` arrives, before any job. A later `Configure`
    /// resets the ladder defaults only and does not reach the backend. Each backend parses against its
    /// own schema, applies recognized fields (config overrides CLI, see
    /// [`config::config_override`]), and warns on unknown fields
    /// ([`config::warn_unknown_fields`]). Default: no configurable settings (the
    /// CPU miner's shape).
    fn apply_config(&self, _backend_toml: &str) {}
}

/// The serial loop behind the default [`Sampler::sample_stream`] and
/// [`Sampler::sample_stream_warm`]. `split` pulls the plain job and its
/// optional warm start and family context out of the channel item.
fn serial_stream<S, J, C>(
    sampler: &S,
    mut jobs: tokio::sync::mpsc::Receiver<J>,
    out: &tokio::sync::mpsc::Sender<StreamResult>,
    cancel: &CancelToken,
    split: impl Fn(
        J,
    ) -> (
        StreamJob<C>,
        Option<WarmStart>,
        Option<families::FamilyContext>,
    ),
) where
    S: Sampler<C> + ?Sized,
    C: Coefficient,
{
    while let Some(item) = jobs.blocking_recv() {
        let (j, warm, family) = split(item);
        // Skip a job the coordinator abandoned on reseed; refund the credit
        // (via the session's Cancelled handling) so the pipeline keeps depth.
        // The serial default can only check at dequeue; backends that own a
        // sweep/read loop poll `cancel` at their finer checkpoints.
        if cancel.is_cancelled(j.watermark) {
            if out
                .blocking_send(StreamResult {
                    job_id: j.job_id,
                    outcome: StreamOutcome::Cancelled,
                    device_access_time_us: 0,
                })
                .is_err()
            {
                break;
            }
            continue;
        }
        if sampler.should_throttle() {
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        let t0 = std::time::Instant::now();
        let result = match (&family, &warm) {
            (Some(f), _) => sampler.sample_family(&j.graph, &j.params, warm.as_ref(), f),
            (None, Some(w)) => sampler.sample_warm(&j.graph, &j.params, w),
            (None, None) => sampler.sample(&j.graph, &j.params),
        };
        #[expect(
            clippy::cast_possible_truncation,
            reason = "per-job sample duration in micros fits u64 for any realistic device runtime"
        )]
        let device_access_time_us = t0.elapsed().as_micros() as u64;
        // A `Cancel` that lands while `sample` runs abandons this job too.
        // Checking only at dequeue lets the finished samples out as a
        // `Result` for a generation the coordinator has already moved past,
        // which SPEC section 5 forbids: an abandoned generation gets no
        // `Result` at all. The credit is still refunded, by the same
        // `Cancelled` path the dequeue check uses.
        //
        // A device fault is the exception. It describes the device, not the
        // job, and the session ends on it, so swallowing it here would hide
        // a wedged device behind an ordinary cancellation.
        let cancelled =
            cancel.is_cancelled(j.watermark) && !matches!(&result, Err(e) if e.is_fatal());
        let outcome = if cancelled {
            StreamOutcome::Cancelled
        } else {
            StreamOutcome::Completed(result)
        };
        if out
            .blocking_send(StreamResult {
                job_id: j.job_id,
                outcome,
                device_access_time_us,
            })
            .is_err()
        {
            break;
        }
    }
}

#[cfg(test)]
mod stream_tests {
    use super::*;

    struct OneResultSampler;
    impl Sampler for OneResultSampler {
        fn sample(
            &self,
            graph: &IsingGraph,
            _params: &SampleParams,
        ) -> Result<Vec<SamplerResult>, SampleError> {
            Ok(vec![SamplerResult {
                spins: vec![1i8; graph.num_nodes()],
                energy_milli: 0,
            }])
        }
    }

    fn tiny_graph() -> IsingGraph {
        IsingGraph::new(vec![1.0, -1.0], vec![1.0], vec![(0, 1)])
    }

    #[test]
    fn default_sample_stream_returns_every_result_once() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("rt");
        let (job_tx, job_rx) = tokio::sync::mpsc::channel::<StreamJob>(8);
        let (res_tx, mut res_rx) = tokio::sync::mpsc::channel::<StreamResult>(8);

        let worker = std::thread::spawn(move || {
            OneResultSampler.sample_stream(job_rx, res_tx, CancelToken::default());
        });

        rt.block_on(async {
            for i in 0u8..5 {
                job_tx
                    .send(StreamJob {
                        job_id: vec![i],
                        graph: tiny_graph(),
                        params: SampleParams::default(),
                        watermark: Some(1),
                    })
                    .await
                    .expect("send job");
            }
            drop(job_tx); // close the stream so the worker exits

            let mut seen: Vec<u8> = Vec::new();
            while let Some(r) = res_rx.recv().await {
                assert!(matches!(r.outcome, StreamOutcome::Completed(Ok(_))));
                #[expect(
                    clippy::indexing_slicing,
                    reason = "test jobs use single-byte ids (vec![i])"
                )]
                seen.push(r.job_id[0]);
            }
            seen.sort_unstable();
            assert_eq!(seen, vec![0, 1, 2, 3, 4]);
        });
        worker.join().expect("worker join");
    }

    struct CountingSampler(Arc<std::sync::atomic::AtomicUsize>);
    impl Sampler for CountingSampler {
        fn sample(
            &self,
            graph: &IsingGraph,
            _params: &SampleParams,
        ) -> Result<Vec<SamplerResult>, SampleError> {
            use std::sync::atomic::Ordering;
            let _ = self.0.fetch_add(1, Ordering::SeqCst);
            Ok(vec![SamplerResult {
                spins: vec![1i8; graph.num_nodes()],
                energy_milli: 0,
            }])
        }
    }

    #[test]
    fn sample_stream_skips_cancelled_generation_without_sampling() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("rt");
        let (job_tx, job_rx) = tokio::sync::mpsc::channel::<StreamJob>(8);
        let (res_tx, mut res_rx) = tokio::sync::mpsc::channel::<StreamResult>(8);
        let calls = Arc::new(AtomicUsize::new(0));
        let cancel = CancelToken::default();
        cancel.cancel_through(3); // generations 1..=3 abandoned

        let sampler = CountingSampler(Arc::clone(&calls));
        let worker = std::thread::spawn(move || sampler.sample_stream(job_rx, res_tx, cancel));

        rt.block_on(async {
            job_tx
                .send(StreamJob {
                    job_id: vec![1],
                    graph: tiny_graph(),
                    params: SampleParams::default(),
                    watermark: Some(2), // stale
                })
                .await
                .expect("send");
            job_tx
                .send(StreamJob {
                    job_id: vec![2],
                    graph: tiny_graph(),
                    params: SampleParams::default(),
                    watermark: Some(5), // live
                })
                .await
                .expect("send");
            drop(job_tx);

            let mut cancelled: std::collections::HashMap<u8, bool> =
                std::collections::HashMap::new();
            while let Some(r) = res_rx.recv().await {
                #[expect(
                    clippy::indexing_slicing,
                    reason = "test jobs use single-byte ids (vec![1]/vec![2])"
                )]
                let _ =
                    cancelled.insert(r.job_id[0], matches!(r.outcome, StreamOutcome::Cancelled));
            }
            assert_eq!(cancelled.get(&1), Some(&true)); // stale -> Cancelled
            assert_eq!(cancelled.get(&2), Some(&false)); // live -> Completed
        });
        worker.join().expect("worker join");
        assert_eq!(calls.load(Ordering::SeqCst), 1); // sample ran only for the live job
    }

    /// A sampler that raises the cancel watermark from inside `sample`, which
    /// is what a `Cancel` arriving mid-job looks like to `sample_stream`.
    struct CancelWhileSampling {
        cancel: CancelToken,
        outcome: Result<Vec<SamplerResult>, SampleError>,
    }

    impl Sampler for CancelWhileSampling {
        fn sample(
            &self,
            _graph: &IsingGraph,
            _params: &SampleParams,
        ) -> Result<Vec<SamplerResult>, SampleError> {
            self.cancel.cancel_through(9);
            self.outcome.clone()
        }
    }

    /// Drive one job with watermark `Some(5)` through a sampler that cancels
    /// generation 9 while sampling, and report the outcome.
    fn outcome_after_cancel_during_sample(
        label: &str,
        result: Result<Vec<SamplerResult>, SampleError>,
    ) -> StreamOutcome {
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap_or_else(|e| panic!("{label}: runtime: {e}"));
        let (job_tx, job_rx) = tokio::sync::mpsc::channel::<StreamJob>(4);
        let (res_tx, mut res_rx) = tokio::sync::mpsc::channel::<StreamResult>(4);
        let cancel = CancelToken::default();
        let sampler = CancelWhileSampling {
            cancel: cancel.clone(),
            outcome: result,
        };
        let worker = std::thread::spawn(move || sampler.sample_stream(job_rx, res_tx, cancel));

        let outcome = rt.block_on(async {
            job_tx
                .send(StreamJob {
                    job_id: vec![1],
                    graph: tiny_graph(),
                    params: SampleParams::default(),
                    watermark: Some(5),
                })
                .await
                .unwrap_or_else(|e| panic!("{label}: send: {e}"));
            drop(job_tx);
            let r = res_rx
                .recv()
                .await
                .unwrap_or_else(|| panic!("{label}: no result"));
            assert!(
                res_rx.recv().await.is_none(),
                "{label}: exactly one result per job"
            );
            r.outcome
        });
        worker
            .join()
            .unwrap_or_else(|_| panic!("{label}: worker panicked"));
        outcome
    }

    /// SPEC section 5: a generation abandoned while its job was sampling gets
    /// no `Result`. Checking the watermark only at dequeue lets the finished
    /// samples out anyway, which is the bug the first row pins.
    #[test]
    fn a_cancel_during_sample_suppresses_all_but_a_device_fault() {
        type Check = fn(&StreamOutcome) -> bool;
        type Row = (&'static str, Result<Vec<SamplerResult>, SampleError>, Check);
        let rows: [Row; 3] = [
            (
                "a job cancelled while sampling must not report Completed",
                Ok(vec![SamplerResult {
                    spins: vec![1i8, -1],
                    energy_milli: -1000,
                }]),
                |o| matches!(o, StreamOutcome::Cancelled),
            ),
            // The carve-out: a device fault describes the device, not the job.
            // A cancellation must not swallow it, or a wedged device keeps
            // taking work.
            (
                "a device fault must survive a concurrent cancel",
                Err(SampleError::DeviceFault("nvml: GPU 0 lost".to_owned())),
                |o| {
                    matches!(
                        o,
                        StreamOutcome::Completed(Err(SampleError::DeviceFault(_)))
                    )
                },
            ),
            // A non-fatal device error for an abandoned generation is still
            // abandoned: the coordinator has moved on, so a stale `Reject`
            // helps nobody.
            (
                "a non-fatal error is suppressed",
                Err(SampleError::DeviceBusy),
                |o| matches!(o, StreamOutcome::Cancelled),
            ),
        ];
        for (label, result, check) in rows {
            let outcome = outcome_after_cancel_during_sample(label, result);
            assert!(check(&outcome), "{label}");
        }
    }

    /// Reports which entry point handled each job through the read's energy:
    /// `sample_warm` returns the first seed's first spin, `sample` returns 0.
    struct WarmEcho;
    impl Sampler for WarmEcho {
        fn sample(
            &self,
            graph: &IsingGraph,
            _params: &SampleParams,
        ) -> Result<Vec<SamplerResult>, SampleError> {
            Ok(vec![SamplerResult {
                spins: vec![1i8; graph.num_nodes()],
                energy_milli: 0,
            }])
        }

        fn accepts_warm_start() -> bool {
            true
        }

        fn sample_warm(
            &self,
            _graph: &IsingGraph,
            _params: &SampleParams,
            warm: &WarmStart,
        ) -> Result<Vec<SamplerResult>, SampleError> {
            let first = warm.spins.first().cloned().unwrap_or_default();
            Ok(vec![SamplerResult {
                energy_milli: first.first().copied().map_or(0, i64::from),
                spins: first,
            }])
        }
    }

    /// A context over a two-node instance, for routing tests.
    fn family_context() -> families::FamilyContext {
        use ising_generators::instance::{Instance, InstanceLimits, InstanceParts};
        use quip_solver_conformance::families::layered;
        static CONTRACT: ising_generators::descriptor::Contract =
            ising_generators::descriptor::Contract {
                family_id: "vectors/uniform-field",
                revision: 1,
                schema: layered::UNIFORM_FIELD,
                metadata_kinds: &[1],
                limits: InstanceLimits::FAM_37,
                size_bounds: layered::example_size_bounds,
                construction: Some(&layered::LAYERED),
            };
        let instance = Instance::new(
            InstanceParts {
                descriptor_digest: [0; 32],
                topology_order_digest: [0; 32],
                nonce: None,
                node_ids: vec![0, 1],
                edges: vec![(0, 1)],
                h: vec![0, 0],
                j: vec![0],
                offset_milli: 0,
                metadata: vec![0, 0],
            },
            &InstanceLimits::FAM_37,
            &[1],
            None,
        )
        .expect("valid instance");
        families::FamilyContext::new(
            &CONTRACT,
            Arc::from(Vec::new()),
            Arc::new(instance),
            families::FamilySource::ExplicitJob,
        )
    }

    /// Energy 0 from `sample`, 1 from `sample_warm`; `sample_family` is the default.
    struct DefaultFamilyRoute;
    impl Sampler for DefaultFamilyRoute {
        fn sample(
            &self,
            _graph: &IsingGraph,
            _params: &SampleParams,
        ) -> Result<Vec<SamplerResult>, SampleError> {
            Ok(vec![SamplerResult {
                spins: vec![1, 1],
                energy_milli: 0,
            }])
        }

        fn sample_warm(
            &self,
            _graph: &IsingGraph,
            _params: &SampleParams,
            _warm: &WarmStart,
        ) -> Result<Vec<SamplerResult>, SampleError> {
            Ok(vec![SamplerResult {
                spins: vec![1, 1],
                energy_milli: 1,
            }])
        }

        fn accepts_family_metadata() -> bool {
            true
        }
    }

    fn warm_start() -> WarmStart {
        WarmStart {
            spins: vec![vec![-1, 1]],
            start_beta: None,
            reversal_s: None,
            reversal_pause_us: None,
        }
    }

    /// Run `sampler` over warm-stream jobs and return the first energy by job id.
    fn run_warm_stream<S: Sampler>(
        label: &str,
        sampler: S,
        jobs: Vec<(u8, Option<WarmStart>, Option<families::FamilyContext>)>,
    ) -> std::collections::HashMap<Vec<u8>, i64> {
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap_or_else(|e| panic!("{label}: runtime: {e}"));
        let (job_tx, job_rx) = tokio::sync::mpsc::channel::<WarmStreamJob>(4);
        let (res_tx, mut res_rx) = tokio::sync::mpsc::channel::<StreamResult>(4);
        let worker = std::thread::spawn(move || {
            sampler.sample_stream_warm(job_rx, res_tx, CancelToken::default());
        });
        let energies = rt.block_on(async {
            for (id, warm_start, family) in jobs {
                job_tx
                    .send(WarmStreamJob {
                        job: StreamJob {
                            job_id: vec![id],
                            graph: tiny_graph(),
                            params: SampleParams::default(),
                            watermark: None,
                        },
                        warm_start,
                        family,
                    })
                    .await
                    .unwrap_or_else(|e| panic!("{label}: send job {id}: {e}"));
            }
            drop(job_tx);
            let mut energies = std::collections::HashMap::new();
            while let Some(r) = res_rx.recv().await {
                let job_id = r.job_id.clone();
                let StreamOutcome::Completed(Ok(reads)) = r.outcome else {
                    panic!("{label}: job {job_id:?} must complete");
                };
                let energy = reads.first().map_or_else(
                    || panic!("{label}: job {job_id:?} returned no read"),
                    |x| x.energy_milli,
                );
                let _ = energies.insert(r.job_id, energy);
            }
            energies
        });
        worker
            .join()
            .unwrap_or_else(|_| panic!("{label}: worker panicked"));
        energies
    }

    /// Counts `sample_family` calls and reports the context's family id length.
    struct FamilyCounter(Arc<std::sync::atomic::AtomicUsize>);
    impl Sampler for FamilyCounter {
        fn sample(
            &self,
            _graph: &IsingGraph,
            _params: &SampleParams,
        ) -> Result<Vec<SamplerResult>, SampleError> {
            Ok(vec![SamplerResult {
                spins: vec![1, 1],
                energy_milli: 0,
            }])
        }

        fn accepts_family_metadata() -> bool {
            true
        }

        fn sample_family(
            &self,
            _graph: &IsingGraph,
            _params: &SampleParams,
            _warm: Option<&WarmStart>,
            family: &families::FamilyContext,
        ) -> Result<Vec<SamplerResult>, SampleError> {
            let _ = self.0.fetch_add(1, Ordering::SeqCst);
            Ok(vec![SamplerResult {
                spins: vec![-1, -1],
                energy_milli: i64::from(family.revision()) + 100,
            }])
        }
    }

    /// The default warm stream sends a seeded job to `sample_warm` and a cold
    /// one to `sample`. The default `sample_family` ignores the context and
    /// does the same. A sampler that implements `sample_family` gets a family
    /// job exactly once and a job without a context goes to `sample`.
    #[test]
    fn the_default_warm_stream_routes_each_job() {
        let energies = run_warm_stream(
            "warm echo",
            WarmEcho,
            vec![(1, Some(warm_start()), None), (2, None, None)],
        );
        assert_eq!(
            energies.get(&vec![1u8]),
            Some(&-1),
            "warm echo: sample_warm"
        );
        assert_eq!(energies.get(&vec![2u8]), Some(&0), "warm echo: sample");

        let energies = run_warm_stream(
            "default sample_family",
            DefaultFamilyRoute,
            vec![
                (1, Some(warm_start()), Some(family_context())),
                (2, None, Some(family_context())),
            ],
        );
        assert_eq!(
            energies.get(&vec![1u8]),
            Some(&1),
            "default sample_family: sample_warm"
        );
        assert_eq!(
            energies.get(&vec![2u8]),
            Some(&0),
            "default sample_family: sample"
        );

        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let energies = run_warm_stream(
            "family counter",
            FamilyCounter(Arc::clone(&calls)),
            vec![(1, None, Some(family_context())), (2, None, None)],
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1, "sample_family calls");
        assert_eq!(
            energies.get(&vec![1u8]),
            Some(&101),
            "family counter: sample_family"
        );
        assert_eq!(
            energies.get(&vec![2u8]),
            Some(&0),
            "family counter: no context, sample"
        );
    }

    /// The advertised width defaults to the live width, so a backend that
    /// overrides neither cannot advertise a number its sampler contradicts.
    #[test]
    fn the_declared_stream_width_defaults_to_the_live_one() {
        let declared = OneResultSampler::declared_stream_width();
        assert_eq!(
            usize::try_from(declared),
            Ok(OneResultSampler.stream_width())
        );
    }

    struct NarrowFixedSampler;
    impl Sampler<coefficient::Fixed<i8, 1>> for NarrowFixedSampler {
        fn sample(
            &self,
            graph: &IsingGraph<coefficient::Fixed<i8, 1>>,
            _params: &SampleParams,
        ) -> Result<Vec<SamplerResult>, SampleError> {
            Ok(vec![SamplerResult {
                spins: vec![1; graph.num_nodes()],
                energy_milli: 7,
            }])
        }
    }

    /// The default warm stream forwards one cold narrow job through `sample`.
    #[test]
    fn default_sample_stream_warm_runs_a_narrow_job() {
        use coefficient::Fixed;

        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("rt");
        let (job_tx, job_rx) = tokio::sync::mpsc::channel::<WarmStreamJob<Fixed<i8, 1>>>(8);
        let (res_tx, mut res_rx) = tokio::sync::mpsc::channel::<StreamResult>(8);
        let worker = std::thread::spawn(move || {
            NarrowFixedSampler.sample_stream_warm(job_rx, res_tx, CancelToken::default());
        });

        rt.block_on(async {
            job_tx
                .send(WarmStreamJob {
                    job: StreamJob {
                        job_id: b"n1".to_vec(),
                        graph: IsingGraph::<Fixed<i8, 1>> {
                            h: vec![Fixed(1), Fixed(-1)],
                            j: vec![Fixed(1)],
                            edges: vec![(0, 1)].into(),
                        },
                        params: SampleParams::default(),
                        watermark: None,
                    },
                    warm_start: None,
                    family: None,
                })
                .await
                .expect("send job");
            drop(job_tx);

            let result = res_rx.recv().await.expect("one result");
            assert!(res_rx.recv().await.is_none(), "exactly one result");
            assert_eq!(result.job_id, b"n1");
            let StreamOutcome::Completed(Ok(reads)) = result.outcome else {
                panic!("expected Completed(Ok)");
            };
            assert_eq!(reads.len(), 1);
            let read = reads.first().expect("one read");
            assert_eq!(read.spins.len(), 2);
        });
        worker.join().expect("worker join");
    }
}
