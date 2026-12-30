//! Mock coordinator: a tonic `MinerService` server that walks a miner binary
//! through a scripted protocol-conformance session over a Unix domain socket.
//!
//! The script is **phase-driven**: each phase sends its `CoordMsg`s and then
//! blocks on a barrier that reads inbound messages until the causally-required
//! reply arrives. Without that, a driver that fires the whole script and then
//! drains cannot attribute a reply to the message that caused it — every
//! `Status` looks like the `Cancel` acknowledgement, and a miner that answers
//! `Ping` but ignores `Cancel` grades the same as one that does both.

use quip_proto::v1::miner_service_server::{MinerService, MinerServiceServer};
use quip_proto::v1::{
    coord_msg, ising_problem, miner_msg, BetaRange, BetaSchedule, Calibrate, CalibrateOutcome,
    CalibrationInstance, Cancel, Capabilities, Configure, CoordMsg, EdgeList, GetCapabilities,
    Hello, IqmProblem, IsingProblem, IsingProblemGenerator, Job, JobKind, MinerMsg, Ping,
    RejectReason, SetTarget, Shutdown, Status as MinerStatus, Topology, Welcome,
};
use quip_protocol::lease::{verify_lease_result, TopologyView};
use quip_protocol::scoring::{energy_milli, iqm_energy_from_milli};
use quip_protocol::session::{
    supports_beta_ladder, COORDINATOR_PROTOCOL_VERSIONS, PROTOCOL_VERSION,
};
use quip_protocol::target::Target;
use quip_protocol::wire::{decode_i32_le, decode_spins_packed, encode_i32_le, encode_spins_packed};
use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::net::UnixListener;
use tokio::process::Command;
use tokio::sync::{mpsc, oneshot, Mutex};
use tokio_stream::wrappers::{ReceiverStream, UnixListenerStream};
use tonic::transport::Server;
use tonic::{Request, Response, Status, Streaming};

use crate::case::FamilyCase;

/// How long one phase waits for the reply its `CoordMsg` must cause.
///
/// A phase that is never satisfied records itself in
/// [`DriverReport::timed_out_phases`] and the walk continues, so one
/// unimplemented feature surfaces as one named failure rather than a hang.
pub(crate) const PHASE_TIMEOUT: Duration = Duration::from_secs(10);

/// How long the harness waits for the miner process to exit.
///
/// Expressed in phase budgets rather than as a flat number: a walk in which
/// every phase times out must still run to completion, so the report names all
/// the phases that failed instead of reporting a single kill.
const CHILD_TIMEOUT: Duration = Duration::from_secs(PHASE_TIMEOUT.as_secs() * 15);

/// How long the harness waits for the session handler to hand back its outcome
/// once the child has exited.
const OUTCOME_TIMEOUT: Duration = Duration::from_secs(5);

/// How long the harness waits for the miner's stderr pipe to close once the
/// miner has exited.
pub(crate) const STDERR_DRAIN_TIMEOUT: Duration = Duration::from_secs(5);

/// `num_sweeps` the script pushes through `Configure.backend_toml`. Chosen
/// different from the SDK default (64) so an implementation that ignores
/// `backend_toml` and reports its default cannot pass by coincidence.
///
/// Public so a solver repository's tests can state expectations against the
/// same budget instead of mirroring the literal.
pub const CONFIGURED_SWEEPS: u32 = 512;

/// Sweep multiplier a `gibbs` solver applies to the configured budget.
///
/// SPEC.md: the pin is a sweep budget, not a literal count — a Gibbs solver
/// runs, and reports, twice the pinned number because Gibbs converges slower
/// per sweep. Mirrors the session's `GIBBS_SWEEP_MULTIPLIER` in
/// quip-solver-core, which this crate cannot depend on without a publish
/// cycle.
pub const GIBBS_SWEEP_MULTIPLIER: u32 = 2;

/// Generation carried by every ordinary job in the walk.
const LIVE_GENERATION: u64 = 2;

/// Generation used by the cancellation phases. Higher than
/// [`LIVE_GENERATION`], so cancelling it cannot retroactively abandon the
/// ordinary jobs — every one of those is already settled behind a barrier.
const CANCEL_GENERATION: u64 = 3;

/// Id of the job the walk sends to a solver that reported `limit_reached`.
const LIMIT_JOB_ID: &[u8] = b"job-limit";

const LEASE_JOB_ID: &[u8] = b"job-lease";

/// Id of the one `IQM_SAMPLE` job the walk sends.
const IQM_JOB_ID: &[u8] = b"job-iqm";

/// Observations from the `IQM_SAMPLE` job, sent to a miner that advertises
/// the kind.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct IqmOutcome {
    /// Solutions in the miner's `Result`, each checked against the bounds and
    /// re-scored.
    pub solutions: usize,
    /// The first defect found in that `Result`, when there was one.
    pub defect: Option<String>,
}
const LEASE_SALTS: u32 = 4;

/// How far ahead of sending it the walk sets the `Calibrate` deadline.
const CALIBRATE_BUDGET_MS: u64 = 2_000;

/// How late after the deadline a `CalibrateDone` may arrive. The session
/// enforces the deadline itself, so this covers only delivery.
const CALIBRATE_DELIVERY_SLACK_MS: u64 = 1_000;

/// One `CalibrateDone` the miner sent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObservedCalibrateDone {
    /// The wire `CalibrateOutcome` value.
    pub outcome: i32,
    /// The free-text summary, when the miner set one.
    pub summary: Option<String>,
    /// Unix time in milliseconds at which the driver read the message.
    pub received_unix_ms: u64,
}

/// Observations from the four-salt generation scenario.
#[derive(Debug, Clone, Default)]
pub struct LeaseOutcome {
    /// Number of lease results received.
    pub results: u32,
    /// Number of distinct salts verified before completion.
    pub results_verified: u32,
    /// `(salts_done, best_energy_milli)` from `LeaseDone`.
    pub lease_done: Option<(u64, i64)>,
    /// Whether one credit arrived after `LeaseDone`.
    pub credit_refunded: bool,
}

/// A reject observed during the scripted session, bound to its `job_id`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObservedReject {
    /// Job id the miner attached to the `Reject`.
    pub job_id: Vec<u8>,
    /// Proto `RejectReason` discriminant as `i32`.
    pub reason: i32,
}

/// A `Result` observed during the scripted session: its `job_id`, the reported
/// and independently re-scored energies, whether `SamplerMeta` was attached,
/// and the sweep count that meta declared.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObservedResult {
    /// Job id the miner attached to the `Result`.
    pub job_id: Vec<u8>,
    /// `energy_milli` the miner reported for each solution, in arrival order.
    pub solution_energies_milli: Vec<i64>,
    /// The driver's own score of the returned `spins` under the problem
    /// it sent, in arrival order. `None` for the whole vector when the driver
    /// has no problem on file for this job id (so it cannot re-score);
    /// `None` for one entry when that solution's spins did not decode to the
    /// problem's width.
    ///
    /// This is the consensus check the harness exists for: a solver may return
    /// any spins it likes, but the energy it claims for them must be the energy
    /// they have.
    pub rescored_energies_milli: Option<Vec<Option<i64>>>,
    /// Whether `SamplerMeta` was present on the `Result`.
    pub meta_present: bool,
    /// `SamplerMeta.sweeps`, or `0` when no meta was attached.
    pub meta_sweeps: u32,
}

/// How the miner's message stream ended. The three ways it can stop are
/// different failures, and folding them together hides which one happened.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum Terminal {
    /// The stream was still open when the walk finished. For the full walk
    /// this is itself a failure: `Shutdown` must end the session.
    #[default]
    Open,
    /// The miner closed its send stream cleanly (`Ok(None)`). The expected end.
    Closed,
    /// A `MinerMsg` arrived with no `msg` oneof set — a well-formed envelope
    /// carrying nothing, which the protocol has no meaning for.
    EmptyMessage,
    /// The transport failed. Carries the gRPC status code and message.
    Transport(String),
}

/// Outcome of driving one miner through the conformance session.
#[derive(Debug, Clone)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "an observation record, not a state machine: each flag is an independent axis the walk grades, and collapsing them into enums would hide which one failed"
)]
pub struct DriverReport {
    /// Lease observations, populated only when generation is advertised.
    pub lease: Option<LeaseOutcome>,
    /// `IQM_SAMPLE` observations, populated only when the kind is advertised.
    pub iqm: Option<IqmOutcome>,
    /// Unix deadline, in milliseconds, of the `Calibrate` the driver sent.
    /// `None` when it sent none.
    pub calibrate_deadline_ms: Option<u64>,
    /// Every `CalibrateDone` the miner sent, in arrival order.
    pub calibrate_dones: Vec<ObservedCalibrateDone>,
    /// True when the first inbound message was a valid `Hello`.
    pub handshake_ok: bool,
    /// The `Hello` the miner opened with, when it sent one.
    pub hello: Option<Hello>,
    /// True when a `Ready` arrived after `Configure` was sent.
    pub ready_received: bool,
    /// Credits advertised on each `JobRequest`, in arrival order. The first is
    /// the initial grant (the reply to `Configure`); the rest are refunds.
    pub job_request_credits: Vec<u32>,
    /// How many `Job`s the script dispatched. Every one of them must return
    /// exactly one credit, whatever its terminal state.
    pub jobs_dispatched: usize,
    /// Every `Result` received (order preserved).
    pub results: Vec<ObservedResult>,
    /// Every `Reject`, bound to its `job_id` (not just the reason code).
    pub rejects: Vec<ObservedReject>,
    /// Every `Status` received (order preserved).
    pub statuses: Vec<MinerStatus>,
    /// True when a `Status` arrived in the `Cancel` phase, with no other
    /// coordinator message outstanding that could have caused it.
    pub cancel_acked: bool,
    /// True when a `Status` arrived in the `Ping` phase.
    pub ping_acked: bool,
    /// True when the walk sent the limit probe job. It does so after a probing
    /// `Ping` whose `Status` carried `limit_reached`, to check that the solver
    /// refuses the next job with `OVERLOADED`.
    pub limit_probe_sent: bool,
    /// The `Capabilities` the miner returned for `GetCapabilities`.
    pub capabilities_received: Option<Capabilities>,
    /// Highest generation the script cancelled, or `0` when it cancelled none.
    pub cancelled_watermark: u64,
    /// `(exit_code, reason)` from a `Fatal`, if the miner sent one.
    pub fatal: Option<(i32, String)>,
    /// How the miner's message stream ended.
    pub terminal: Terminal,
    /// Phases whose causally-required reply never arrived, in script order.
    pub timed_out_phases: Vec<String>,
    /// Process exit code of the spawned miner binary.
    pub exit_code: i32,
    /// Everything the miner wrote to standard error during the session.
    pub stderr: String,
}

/// Job ids the full walk requires a `Result` for.
const REQUIRED_RESULTS: [&[u8]; 5] = [
    b"job-1",
    b"job-2",
    b"job-hash",
    b"job-sparse",
    b"job-seeded",
];

/// Job ids the full walk permits a `Result` for. `job-cancel` is cancelled
/// while live, which is a race the driver cannot win from outside the miner:
/// a fast sampler legitimately finishes before the `Cancel` lands. Its
/// *forbidden* outcomes are graded instead (see
/// [`live_cancel_conformant`](DriverReport::live_cancel_conformant)).
const PERMITTED_RESULTS: [&[u8]; 10] = [
    b"job-1",
    b"job-2",
    b"job-hash",
    b"job-sparse",
    b"job-seeded",
    b"job-warm-proof",
    b"job-cancel",
    LADDER_DEFAULT_JOB_ID,
    LADDER_JOB_ID,
    LADDER_LINEAR_JOB_ID,
];

/// Job on the session ladder a later `Configure` set. Version 3 sessions only.
const LADDER_DEFAULT_JOB_ID: &[u8] = b"job-ladder-default";
/// Job that carries its own valid range and a geometric schedule.
const LADDER_JOB_ID: &[u8] = b"job-ladder";
/// Job that asks for a linear schedule: solved by a solver that lists
/// [`LINEAR_SCHEDULE_FEATURE`], rejected as `MALFORMED` by any other.
const LADDER_LINEAR_JOB_ID: &[u8] = b"job-ladder-linear";
/// Job whose range has its cold end below its hot end.
const LADDER_BAD_RANGE_JOB_ID: &[u8] = b"job-bad-range";
/// Job whose schedule value no version defines.
const LADDER_BAD_SCHEDULE_JOB_ID: &[u8] = b"job-bad-schedule";

/// The feature string a solver lists when its ladder can be linear. Mirrors
/// `quip_solver_core::LINEAR_SCHEDULE_FEATURE`, which this crate cannot depend
/// on (see [`GIBBS_SWEEP_MULTIPLIER`]).
pub const LINEAR_SCHEDULE_FEATURE: &str = "linear-schedule";

/// The feature string a solver lists in `Hello.features` when it uses
/// `IsingProblem.initial_spins`. Mirrors `quip_solver_core::INITIAL_SPINS_FEATURE`,
/// which this crate cannot depend on (see [`GIBBS_SWEEP_MULTIPLIER`]).
pub const INITIAL_SPINS_FEATURE: &str = "initial-spins";

/// Spins in the warm-start proof ring. A cold anneal leaves domain walls behind,
/// because 1-D coarsening grows domains only as the square root of the sweep
/// count, and the wall count grows with the ring. At 4096 spins a simulated
/// cold Metropolis anneal kept a median of 21 walls even at 4096 sweeps, and
/// never reached the ground state in 40 trials; at 1024 spins it did in 4 of
/// 40. A solver that advertises `initial-spins` must accept a job this size.
const WARM_PROOF_NODES: usize = 4096;

/// Start beta sent with the proof seed, milli-units. Cold enough that a seeded
/// anneal keeps the planted ground state.
const WARM_PROOF_START_BETA_MILLI: u32 = 10_000;

/// Reversal point sent with the proof seed, milli-units, for a reverse-anneal
/// backend. Shallow, so the anneal stays near the seed.
const WARM_PROOF_REVERSAL_S_MILLI: u32 = 900;

impl DriverReport {
    /// Job ids of the observed results, in arrival order. Convenience over
    /// [`results`](Self::results) for callers that only correlate job ids.
    #[must_use]
    pub fn result_job_ids(&self) -> Vec<Vec<u8>> {
        self.results.iter().map(|r| r.job_id.clone()).collect()
    }

    /// Full conformance verdict — every axis the harness grades.
    #[must_use]
    pub fn is_conformant(&self) -> bool {
        self.handshake_ok
            && self.ready_received
            && !self.job_request_credits.is_empty()
            && self.job_request_credits.iter().all(|&c| c > 0)
            && self.results_conformant()
            && self.has_reject(b"job-bad-h", RejectReason::Malformed)
            && self.has_reject(b"job-bad-j", RejectReason::Malformed)
            && self.has_reject(b"job-gate", RejectReason::UnsupportedKind)
            && self.has_reject(b"job-old", RejectReason::Expired)
            && self.warm_start_conformant()
            && self.ladder_conformant()
            && self.lease_conformant()
            && self.iqm_conformant()
            && self.calibrate_conformant()
            && self.cancel_acked
            && self.ping_acked
            && self.capabilities_conformant()
            && self.live_cancel_conformant()
            && self.headroom_conformant()
            && self.limit_conformant()
            && self.credit_ledger_balanced()
            && self.terminal == Terminal::Closed
            && self.timed_out_phases.is_empty()
            && self.exit_code == 0
    }

    /// Grade salt leases. A miner that advertises `ISING_GENERATE` must serve
    /// the four-salt lease. A miner that does not must answer one lease with
    /// `Reject` `UNSUPPORTED_KIND`.
    #[must_use]
    pub fn lease_conformant(&self) -> bool {
        if advertises_lease(self.hello.as_ref()) {
            self.lease.as_ref().is_some_and(|lease| {
                lease.results == LEASE_SALTS
                    && lease.results_verified == LEASE_SALTS
                    && lease
                        .lease_done
                        .is_some_and(|(salts, _)| salts == u64::from(LEASE_SALTS))
                    && lease.credit_refunded
            })
        } else {
            self.has_reject(LEASE_JOB_ID, RejectReason::UnsupportedKind)
        }
    }

    /// Grade the `IQM_SAMPLE` job. A miner that advertises the kind must return
    /// a `Result` whose values respect the bounds and score to the energies it
    /// reports. A miner that does not must answer with `Reject`
    /// `UNSUPPORTED_KIND`.
    #[must_use]
    pub fn iqm_conformant(&self) -> bool {
        if advertises_iqm(self.hello.as_ref()) {
            self.iqm
                .as_ref()
                .is_some_and(|iqm| iqm.solutions > 0 && iqm.defect.is_none())
                && !self.rejects.iter().any(|r| r.job_id == IQM_JOB_ID)
        } else {
            self.has_reject(IQM_JOB_ID, RejectReason::UnsupportedKind)
        }
    }

    /// Grade the `Calibrate` exchange. A miner that lists `calibrate` gets one
    /// `Calibrate` and must answer with exactly one `CalibrateDone`: `DONE` or
    /// `FAILED` by the deadline, or `DEADLINE_PASSED` at the deadline. Each may
    /// arrive up to one second late. A miner that does not
    /// list it gets none and must send none.
    #[must_use]
    pub fn calibrate_conformant(&self) -> bool {
        if !advertises_calibrate(self.hello.as_ref()) {
            return self.calibrate_deadline_ms.is_none() && self.calibrate_dones.is_empty();
        }
        let Some(deadline) = self.calibrate_deadline_ms else {
            return false;
        };
        let [done] = self.calibrate_dones.as_slice() else {
            return false;
        };
        let latest = deadline.saturating_add(CALIBRATE_DELIVERY_SLACK_MS);
        match CalibrateOutcome::try_from(done.outcome) {
            Ok(CalibrateOutcome::Done | CalibrateOutcome::Failed) => {
                done.received_unix_ms <= latest
            }
            Ok(CalibrateOutcome::DeadlinePassed) => {
                (deadline..=latest).contains(&done.received_unix_ms)
            }
            Ok(CalibrateOutcome::Unspecified) | Err(_) => false,
        }
    }

    /// Verdict for [`drive_miner_unlisted_calibrate`]: a miner that does not
    /// list `calibrate` answers the one `Calibrate` it gets with exactly one
    /// `CalibrateDone` outcome `FAILED`, then shuts down cleanly.
    #[must_use]
    pub fn unlisted_calibrate_conformant(&self) -> bool {
        self.handshake_ok
            && !advertises_calibrate(self.hello.as_ref())
            && self.calibrate_deadline_ms.is_some()
            && matches!(
                self.calibrate_dones.as_slice(),
                [done] if done.outcome == CalibrateOutcome::Failed as i32
            )
            && self.terminal == Terminal::Closed
            && self.exit_code == 0
    }

    /// Every required `Result` present, no unexpected one, and each carrying
    /// solutions whose reported energy survives an independent re-score, plus
    /// a `SamplerMeta` echoing the configured sweep budget.
    #[must_use]
    pub fn results_conformant(&self) -> bool {
        REQUIRED_RESULTS
            .iter()
            .all(|id| self.results.iter().any(|r| r.job_id == *id))
            && self
                .results
                .iter()
                .all(|r| PERMITTED_RESULTS.iter().any(|id| r.job_id == *id))
            && self
                .results
                .iter()
                .all(|r| !r.solution_energies_milli.is_empty() && r.meta_present)
            && self.energies_rescore_clean()
            && self.sweeps_honoured()
    }

    /// Every reported `energy_milli` equals the driver's own score of the spins
    /// that came back with it.
    ///
    /// Both sides call `quip_protocol::scoring::energy_milli` on the same spins
    /// and the same problem, so the comparison is exact by construction: any
    /// difference is the solver reporting an energy its spins do not have.
    /// Results the driver has no problem on file for are not graded.
    #[must_use]
    pub fn energies_rescore_clean(&self) -> bool {
        self.results.iter().all(|r| {
            r.rescored_energies_milli.as_ref().is_none_or(|scored| {
                scored.len() == r.solution_energies_milli.len()
                    && scored
                        .iter()
                        .zip(&r.solution_energies_milli)
                        .all(|(mine, &theirs)| *mine == Some(theirs))
            })
        })
    }

    /// The `SamplerMeta.sweeps` a conformant solver reports: the configured
    /// budget, doubled when the `Hello` advertised the `gibbs` algorithm.
    ///
    /// Before a `Hello` arrives no `Result` can have arrived either, so the
    /// un-doubled budget is the right default.
    #[must_use]
    pub fn expected_meta_sweeps(&self) -> u32 {
        if self.hello.as_ref().is_some_and(|h| {
            h.capabilities
                .as_ref()
                .is_some_and(|c| c.algorithm == quip_proto::v1::Algorithm::Gibbs as i32)
        }) {
            CONFIGURED_SWEEPS * GIBBS_SWEEP_MULTIPLIER
        } else {
            CONFIGURED_SWEEPS
        }
    }

    /// Every `SamplerMeta` reports the sweep budget the script configured,
    /// adjusted for the advertised algorithm ([`Self::expected_meta_sweeps`]).
    #[must_use]
    pub fn sweeps_honoured(&self) -> bool {
        let expected = self.expected_meta_sweeps();
        self.results.iter().all(|r| r.meta_sweeps == expected)
    }

    /// The returned `Capabilities` agrees with the identity the miner
    /// advertised in its own `Hello`.
    ///
    /// Every field must match the handshake except features, stream width,
    /// and the three model limits (`max_degree`, `max_local_field_milli`,
    /// `exact_resolution_milli`), which this check does not compare.
    #[must_use]
    pub fn capabilities_conformant(&self) -> bool {
        let (Some(c), Some(h)) = (self.capabilities_received.as_ref(), self.hello.as_ref()) else {
            return false;
        };
        let Some(h) = h.capabilities.as_ref() else {
            return false;
        };
        c.backend == h.backend
            && c.algorithm == h.algorithm
            && c.protocol_version == h.protocol_version
            && c.max_nodes == h.max_nodes
            && c.max_edges == h.max_edges
            && c.supported_kinds == h.supported_kinds
            && c.native_topology_hash == h.native_topology_hash
            && c.encodings == h.encodings
            && c.generators == h.generators
            && c.solver_id == h.solver_id
            && c.generated_families == h.generated_families
            && c.accepted_families == h.accepted_families
    }

    /// Cancellation is honoured: a job at or below the cancelled watermark
    /// yields neither a `Result` nor a `Reject`, the acknowledging `Status`
    /// carries the watermark, and the live-cancelled job is never *rejected*
    /// (cancelled work is reported through `Status`, never as a rejection).
    #[must_use]
    pub fn live_cancel_conformant(&self) -> bool {
        self.cancelled_watermark > 0
            && !self.results.iter().any(|r| r.job_id == b"job-stale")
            && !self.rejects.iter().any(|r| r.job_id == b"job-stale")
            && !self.rejects.iter().any(|r| r.job_id == b"job-cancel")
            && self.abandoned_watermark() >= self.cancelled_watermark
    }

    /// True when the `Hello` advertised [`INITIAL_SPINS_FEATURE`]. Only then
    /// is [`warm_start_conformant`](Self::warm_start_conformant) graded.
    #[must_use]
    pub fn advertises_initial_spins(&self) -> bool {
        self.hello.as_ref().is_some_and(|h| {
            h.capabilities
                .as_ref()
                .is_some_and(|c| c.features.iter().any(|f| f == INITIAL_SPINS_FEATURE))
        })
    }

    /// A solver that advertises [`INITIAL_SPINS_FEATURE`] rejects a malformed
    /// state as `Malformed`, and uses the states it is sent: seeded with the
    /// planted ground state of the proof ring, it returns that ground energy,
    /// which a cold anneal of the same budget does not reach.
    ///
    /// A solver that does not advertise the feature passes: it may ignore the
    /// field. The seeded `job-seeded`, which every solver must answer, already
    /// proves it still answers a seeded job.
    #[must_use]
    pub fn warm_start_conformant(&self) -> bool {
        if !self.advertises_initial_spins() {
            return true;
        }
        let ground = warm_proof_ground_milli();
        self.has_reject(b"job-bad-seed", RejectReason::Malformed)
            && self.results.iter().any(|r| {
                r.job_id == b"job-warm-proof"
                    && r.solution_energies_milli.iter().min() == Some(&ground)
            })
    }

    /// True when the session ran on a version that carries the beta ladder.
    /// Only then does the walk send a ladder field or a later `Configure`,
    /// and only then is [`ladder_conformant`](Self::ladder_conformant) graded.
    #[must_use]
    pub fn speaks_beta_ladder(&self) -> bool {
        speaks_beta_ladder(self.hello.as_ref())
    }

    /// A version 3 solver answers the beta ladder: it solves a job on the
    /// session default and a job with its own range, and rejects a range or a
    /// schedule that is not valid as `MALFORMED`. A linear schedule is solved
    /// by a solver that lists [`LINEAR_SCHEDULE_FEATURE`] and rejected as
    /// `MALFORMED` by any other.
    ///
    /// The later `Configure` that sets the session default must not start the
    /// session again. That is graded by the credit ledger: a second grant
    /// leaves more credits than jobs.
    ///
    /// A version 2 session passes: the walk sends it none of this.
    #[must_use]
    pub fn ladder_conformant(&self) -> bool {
        if !self.speaks_beta_ladder() {
            return true;
        }
        let solved = |id: &[u8]| self.results.iter().any(|r| r.job_id == id);
        let linear = if advertises_linear_schedule(self.hello.as_ref()) {
            solved(LADDER_LINEAR_JOB_ID)
        } else {
            self.has_reject(LADDER_LINEAR_JOB_ID, RejectReason::Malformed)
        };
        solved(LADDER_DEFAULT_JOB_ID)
            && solved(LADDER_JOB_ID)
            && linear
            && self.has_reject(LADDER_BAD_RANGE_JOB_ID, RejectReason::Malformed)
            && self.has_reject(LADDER_BAD_SCHEDULE_JOB_ID, RejectReason::Malformed)
    }

    /// Every `Status.headroom` the solver sent is a finite fraction in
    /// `0.0..=1.0`. An unset headroom passes: reporting it is optional.
    #[must_use]
    pub fn headroom_conformant(&self) -> bool {
        self.statuses
            .iter()
            .filter_map(|s| s.headroom)
            .all(|h| (0.0..=1.0).contains(&h))
    }

    /// A solver whose `Status` carried `limit_reached` refused the next job
    /// with `OVERLOADED`: the probe job drew that `Reject` and no `Result`.
    /// Passes when the walk never saw `limit_reached` and sent no probe.
    #[must_use]
    pub fn limit_conformant(&self) -> bool {
        !self.limit_probe_sent
            || (self.has_reject(LIMIT_JOB_ID, RejectReason::Overloaded)
                && !self.results.iter().any(|r| r.job_id == LIMIT_JOB_ID))
    }

    /// Highest `abandoned_generation` any `Status` reported.
    #[must_use]
    pub fn abandoned_watermark(&self) -> u64 {
        self.statuses
            .iter()
            .map(|s| s.abandoned_generation)
            .max()
            .unwrap_or(0)
    }

    /// Credits returned after the initial grant, summed over the whole walk.
    #[must_use]
    pub fn credits_refunded(&self) -> u64 {
        self.job_request_credits
            .iter()
            .skip(1)
            .map(|&c| u64::from(c))
            .sum()
    }

    /// The ledger invariant: every dispatched job returns exactly one credit,
    /// whether it ended in a `Result`, a `Reject`, or an abandonment. A solver
    /// that forgets one leaks a slot from the coordinator's
    /// consume-on-dispatch pool and slowly starves its own pipeline — a defect
    /// that is invisible in any single-job test.
    #[must_use]
    pub fn credit_ledger_balanced(&self) -> bool {
        self.jobs_dispatched > 0 && self.credits_refunded() == self.jobs_dispatched as u64
    }

    /// One line per graded axis, each marked pass or fail.
    ///
    /// The `Debug` rendering carries every observation, which is what a
    /// failing assertion needs but not what a person reading a CLI run needs:
    /// the axis that failed is buried in several hundred lines of spin bytes.
    #[must_use]
    pub fn summary(&self) -> String {
        let mark = |ok: bool| if ok { "pass" } else { "FAIL" };
        let mut out = String::new();
        for (axis, ok) in [
            ("handshake", self.handshake_ok),
            ("ready", self.ready_received),
            (
                "credits granted",
                !self.job_request_credits.is_empty()
                    && self.job_request_credits.iter().all(|&c| c > 0),
            ),
            ("results", self.results_conformant()),
            ("energies re-score", self.energies_rescore_clean()),
            ("configured sweeps", self.sweeps_honoured()),
            ("capabilities", self.capabilities_conformant()),
            (
                if self.advertises_initial_spins() {
                    "warm start used"
                } else {
                    "warm start (not advertised, not graded)"
                },
                self.warm_start_conformant(),
            ),
            (
                if self.speaks_beta_ladder() {
                    "beta ladder"
                } else {
                    "beta ladder (version 2 session, not sent)"
                },
                self.ladder_conformant(),
            ),
            ("ping ack", self.ping_acked),
            ("cancel ack", self.cancel_acked),
            ("cancellation honoured", self.live_cancel_conformant()),
            ("headroom in range", self.headroom_conformant()),
            (
                if self.limit_probe_sent {
                    "limit refuses with OVERLOADED"
                } else {
                    "limit refuses with OVERLOADED (no limit reported)"
                },
                self.limit_conformant(),
            ),
            ("credit ledger", self.credit_ledger_balanced()),
            (
                if advertises_lease(self.hello.as_ref()) {
                    "salt lease"
                } else {
                    "salt lease (not advertised, must be rejected)"
                },
                self.lease_conformant(),
            ),
            (
                if advertises_iqm(self.hello.as_ref()) {
                    "IQM job scored"
                } else {
                    "IQM job (not advertised, must be rejected)"
                },
                self.iqm_conformant(),
            ),
            (
                if advertises_calibrate(self.hello.as_ref()) {
                    "calibrate answered once"
                } else {
                    "calibrate (not advertised, not sent)"
                },
                self.calibrate_conformant(),
            ),
            ("clean stream end", self.terminal == Terminal::Closed),
            ("no phase timed out", self.timed_out_phases.is_empty()),
            ("exit code 0", self.exit_code == 0),
        ] {
            let _ = writeln!(out, "  [{}] {axis}", mark(ok));
        }
        let _ = writeln!(out, "  stream ended: {:?}", self.terminal);
        if let Some(lease) = &self.lease {
            let _ = writeln!(out, "  lease: {lease:?}");
        }
        if let Some(iqm) = &self.iqm {
            let _ = writeln!(out, "  iqm: {iqm:?}");
        }
        for done in &self.calibrate_dones {
            let _ = writeln!(out, "  calibrate: {done:?}");
        }
        if !self.timed_out_phases.is_empty() {
            let _ = writeln!(
                out,
                "  phases with no reply: {}",
                self.timed_out_phases.join(", ")
            );
        }
        let _ = writeln!(
            out,
            "  credits: granted {}, refunded {}, jobs dispatched {}",
            self.job_request_credits.first().copied().unwrap_or(0),
            self.credits_refunded(),
            self.jobs_dispatched,
        );
        out
    }

    /// True when a `Reject` with the given `job_id` and `reason` was observed.
    #[must_use]
    pub fn has_reject(&self, job_id: &[u8], reason: RejectReason) -> bool {
        self.rejects
            .iter()
            .any(|r| r.job_id == job_id && r.reason == reason as i32)
    }
}

/// The problem the driver sent with a job, in the miner's dense index space —
/// what re-scoring a returned solution needs.
#[derive(Debug, Clone)]
pub(crate) struct ScoreSpec {
    h: Vec<f64>,
    j: Vec<f64>,
    edges: Vec<(usize, usize)>,
}

/// Everything the scripted session observes, excluding the child's exit code.
#[derive(Debug, Default)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "mirrors DriverReport's independent observation axes"
)]
pub(crate) struct SessionOutcome {
    lease: Option<LeaseOutcome>,
    iqm: Option<IqmOutcome>,
    calibrate_deadline_ms: Option<u64>,
    calibrate_dones: Vec<ObservedCalibrateDone>,
    lease_salts: HashSet<Vec<u8>>,
    lease_refund_messages: u32,
    handshake_ok: bool,
    pub(crate) hello: Option<Hello>,
    pub(crate) ready_received: bool,
    pub(crate) job_request_credits: Vec<u32>,
    pub(crate) jobs_dispatched: usize,
    results: Vec<ObservedResult>,
    rejects: Vec<ObservedReject>,
    pub(crate) statuses: Vec<MinerStatus>,
    cancel_acked: bool,
    ping_acked: bool,
    limit_probe_sent: bool,
    capabilities_received: Option<Capabilities>,
    cancelled_watermark: u64,
    fatal: Option<(i32, String)>,
    pub(crate) terminal: Terminal,
    timed_out_phases: Vec<String>,
    /// Problems the script dispatched, keyed by job id, for re-scoring.
    expected: HashMap<Vec<u8>, ScoreSpec>,
    /// Every inbound message after the `Hello`, in arrival order.
    pub(crate) messages: Vec<miner_msg::Msg>,
    /// The cases the family script graded, in run order.
    pub(crate) family_cases: Vec<FamilyCase>,
    /// True when the miner opened a session. Set by [`run_miner`], so it
    /// holds even when the script's outcome never arrived.
    pub(crate) connected: bool,
}

impl SessionOutcome {
    /// Credits returned after the initial grant. Mirrors
    /// [`DriverReport::credits_refunded`]; the barriers need it mid-walk.
    pub(crate) fn credits_refunded(&self) -> u64 {
        self.job_request_credits
            .iter()
            .skip(1)
            .map(|&c| u64::from(c))
            .sum()
    }

    /// True once the miner's stream has ended, however it ended. No further
    /// barrier can be satisfied after this, so the script stops sending.
    pub(crate) fn stream_ended(&self) -> bool {
        self.terminal != Terminal::Open
    }
}

/// Which scripted session `MockCoordinator` plays against a connecting miner.
#[derive(Debug, Clone, Copy)]
pub(crate) enum ScriptKind {
    /// The full conformance walk: handshake, capabilities, ping, jobs,
    /// rejects, cancellation, shutdown.
    Full,
    /// Send a `Welcome` on the supported version the miner does not speak and
    /// observe how the miner rejects it (expected: `Fatal` + exit
    /// `ConfigInvalid`).
    BadWelcome,
    /// Handshake, then a `Configure` whose beta range is not valid (expected:
    /// `Fatal` + exit `ConfigInvalid`, and no `Ready`).
    BadConfigure,
    /// Handshake, one valid job, then wait. No `Shutdown`. A miner that ends
    /// the session after a device fault closes on its own. A miner that keeps
    /// reading hangs until the harness timeout.
    OneJobThenWait,
    /// Read `Hello`, send `Welcome`, then drop the outbound stream without a
    /// `Shutdown`. The coordinator has vanished mid-session, which is not a
    /// clean end (expected: exit `InternalFatal`).
    CloseAfterWelcome,
    /// Read `Hello`, then drop the outbound stream without ever sending
    /// `Welcome`. From the miner's side this is indistinguishable from a
    /// coordinator that refused the session token (expected: exit
    /// `TokenRejected`).
    CloseBeforeWelcome,
    /// Handshake, then one `Calibrate` even to a miner that does not list the
    /// feature, then `Shutdown`.
    Calibrate,
}

/// A scripted session that `MockCoordinator` plays against each connecting
/// miner. It owns the miner's inbound stream and the coordinator's sender, and
/// returns what it observed.
pub(crate) type Script = std::sync::Arc<
    dyn Fn(
            Streaming<MinerMsg>,
            mpsc::Sender<Result<CoordMsg, Status>>,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = SessionOutcome> + Send>>
        + Send
        + Sync,
>;

impl ScriptKind {
    /// The session this kind names.
    pub(crate) fn into_script(self) -> Script {
        std::sync::Arc::new(move |mut inbound, tx| {
            Box::pin(async move {
                match self {
                    Self::Full => run_script(&mut inbound, &tx).await,
                    Self::BadWelcome => run_script_bad_welcome(&mut inbound, &tx).await,
                    Self::BadConfigure => run_script_bad_configure(&mut inbound, &tx).await,
                    Self::OneJobThenWait => run_script_one_job(&mut inbound, &tx).await,
                    Self::Calibrate => run_script_calibrate(&mut inbound, &tx).await,
                    // These two take the sender by value: dropping it is the whole
                    // point of the script, and a borrow cannot close the stream.
                    Self::CloseAfterWelcome => {
                        run_script_close(&mut inbound, tx, /* send_welcome */ true).await
                    }
                    Self::CloseBeforeWelcome => {
                        run_script_close(&mut inbound, tx, /* send_welcome */ false).await
                    }
                }
            })
        })
    }
}

struct MockCoordinator {
    outcome_tx: Mutex<Option<oneshot::Sender<SessionOutcome>>>,
    script: Script,
    connected: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

#[tonic::async_trait]
impl MinerService for MockCoordinator {
    type SessionStream = ReceiverStream<Result<CoordMsg, Status>>;

    async fn session(
        &self,
        request: Request<Streaming<MinerMsg>>,
    ) -> Result<Response<Self::SessionStream>, Status> {
        self.connected
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let inbound = request.into_inner();
        let (tx, rx) = mpsc::channel::<Result<CoordMsg, Status>>(64);
        let outcome_tx = self.outcome_tx.lock().await.take();
        let script = std::sync::Arc::clone(&self.script);

        let _handle = tokio::spawn(async move {
            let outcome = script(inbound, tx).await;
            if let Some(otx) = outcome_tx {
                let _ = otx.send(outcome);
            }
        });

        Ok(Response::new(ReceiverStream::new(rx)))
    }
}

fn now_unix_ms() -> u64 {
    #[expect(
        clippy::cast_possible_truncation,
        reason = "unix epoch millis fit in u64 for practical wall-clock times"
    )]
    {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64
    }
}

/// Build a `CoordMsg` from a oneof payload. Callers wrap it in `Ok` for the
/// channel, whose item type is `Result<_, Status>` per tonic's `SessionStream`;
/// this mock never emits a stream-level error.
fn coord(msg: coord_msg::Msg) -> CoordMsg {
    CoordMsg { msg: Some(msg) }
}

/// Hash of the dense `Topology` the script sends first; `job-hash` references it.
const TOPOLOGY_HASH: [u8; 32] = [0x11; 32];

/// Hash of the sparse `Topology` the script sends second; `job-sparse`
/// references it.
const SPARSE_TOPOLOGY_HASH: [u8; 32] = [0x22; 32];

/// Native node ids of the sparse topology. Deliberately neither contiguous nor
/// zero-based past the first entry: a solver that treats native ids as dense
/// indices reads out of bounds or scores the wrong spins, and only a sparse
/// topology catches it.
const SPARSE_NODES: [u32; 3] = [0, 12, 2400];

/// A minimal, well-formed two-spin Ising problem with an edge (0,1).
fn valid_ising() -> IsingProblem {
    IsingProblem {
        graph: Some(ising_problem::Graph::Edges(EdgeList {
            u: vec![0],
            v: vec![1],
        })),
        encoding: quip_proto::v1::CoefficientEncoding::I32 as i32,
        scale: 1000,
        h: encode_i32_le(&[1000, -1000]),
        j: encode_i32_le(&[500]),
        num_reads: 1,
        num_sweeps: 0,
        anneal_time_us: 0,
        ..Default::default()
    }
}

/// The dense-space problem `valid_ising` describes, for re-scoring.
fn valid_spec() -> ScoreSpec {
    ScoreSpec {
        h: vec![1.0, -1.0],
        j: vec![0.5],
        edges: vec![(0, 1)],
    }
}

/// Same problem as `valid_ising`, but referenced by `topology_hash` — the miner
/// must resolve it against the cached `Topology` (nodes [0,1], edge (0,1)).
fn hash_ising() -> IsingProblem {
    IsingProblem {
        graph: Some(ising_problem::Graph::TopologyHash(TOPOLOGY_HASH.to_vec())),
        encoding: quip_proto::v1::CoefficientEncoding::I32 as i32,
        scale: 1000,
        h: encode_i32_le(&[1000, -1000]),
        j: encode_i32_le(&[500]),
        num_reads: 1,
        num_sweeps: 0,
        anneal_time_us: 0,
        ..Default::default()
    }
}

/// A three-spin problem referenced by the *sparse* topology hash. The miner
/// must map native ids [0, 12, 2400] to dense positions [0, 1, 2] and score in
/// that space.
fn sparse_ising() -> IsingProblem {
    IsingProblem {
        graph: Some(ising_problem::Graph::TopologyHash(
            SPARSE_TOPOLOGY_HASH.to_vec(),
        )),
        encoding: quip_proto::v1::CoefficientEncoding::I32 as i32,
        scale: 1000,
        h: encode_i32_le(&[1000, -1000, 250]),
        j: encode_i32_le(&[500, -750]),
        num_reads: 1,
        num_sweeps: 0,
        anneal_time_us: 0,
        ..Default::default()
    }
}

/// The dense-space problem `sparse_ising` resolves to: native (0,12) and
/// (12,2400) become dense (0,1) and (1,2).
fn sparse_spec() -> ScoreSpec {
    ScoreSpec {
        h: vec![1.0, -1.0, 0.25],
        j: vec![0.5, -0.75],
        edges: vec![(0, 1), (1, 2)],
    }
}

/// `valid_ising` seeded with its ground state `[-1, +1]`. Every solver must
/// answer it: one that ignores the seed returns a cold result, which is valid.
fn seeded_ising() -> IsingProblem {
    IsingProblem {
        initial_spins: vec![encode_spins_packed(&[-1, 1])],
        ..valid_ising()
    }
}

/// The planted spin of node `i` in the proof ring. Deterministic and
/// irregular, so no simple cold start (all `+1`, alternating) matches it.
fn warm_proof_spin(i: usize) -> i8 {
    if (i.wrapping_mul(2_654_435_761) >> 7) & 1 == 1 {
        1
    } else {
        -1
    }
}

/// Coupling of ring edge `(i, i + 1)`: `-s_i * s_(i+1)` in milli-units, so the
/// planted state satisfies every edge. With `h = 0` that state and its flip are
/// the only ground states, at energy `-WARM_PROOF_NODES` units.
fn warm_proof_j_milli() -> Vec<i32> {
    (0..WARM_PROOF_NODES)
        .map(|i| {
            let (a, b) = (
                warm_proof_spin(i),
                warm_proof_spin((i + 1) % WARM_PROOF_NODES),
            );
            -1000 * i32::from(a) * i32::from(b)
        })
        .collect()
}

fn warm_proof_edges() -> Vec<(usize, usize)> {
    (0..WARM_PROOF_NODES)
        .map(|i| (i, (i + 1) % WARM_PROOF_NODES))
        .collect()
}

/// The proof ring, seeded with its planted ground state at a cold start.
fn warm_proof_ising() -> IsingProblem {
    let edges = warm_proof_edges();
    let planted: Vec<i8> = (0..WARM_PROOF_NODES).map(warm_proof_spin).collect();
    IsingProblem {
        graph: Some(ising_problem::Graph::Edges(EdgeList {
            u: edges.iter().map(|&(u, _)| as_node_id(u)).collect(),
            v: edges.iter().map(|&(_, v)| as_node_id(v)).collect(),
        })),
        encoding: quip_proto::v1::CoefficientEncoding::I32 as i32,
        scale: 1000,
        h: encode_i32_le(&vec![0; WARM_PROOF_NODES]),
        j: encode_i32_le(&warm_proof_j_milli()),
        num_reads: 1,
        initial_spins: vec![encode_spins_packed(&planted)],
        start_beta_milli: WARM_PROOF_START_BETA_MILLI,
        reversal_s_milli: WARM_PROOF_REVERSAL_S_MILLI,
        ..Default::default()
    }
}

fn warm_proof_spec() -> ScoreSpec {
    ScoreSpec {
        h: vec![0.0; WARM_PROOF_NODES],
        j: warm_proof_j_milli()
            .into_iter()
            .map(|m| f64::from(m) / 1000.0)
            .collect(),
        edges: warm_proof_edges(),
    }
}

/// Energy of the proof ring's planted state, scored the consensus way.
fn warm_proof_ground_milli() -> i64 {
    let spec = warm_proof_spec();
    let planted: Vec<i8> = (0..WARM_PROOF_NODES).map(warm_proof_spin).collect();
    energy_milli(&planted, &spec.h, &spec.j, &spec.edges)
}

/// A dense index as a wire node id. The proof ring is far below `u32::MAX`.
fn as_node_id(i: usize) -> u32 {
    u32::try_from(i).unwrap_or(u32::MAX)
}

/// The dense topology `job-hash` resolves against.
fn dense_topology() -> Topology {
    Topology {
        allowed_j_milli: vec![],
        hash: TOPOLOGY_HASH.to_vec(),
        nodes: vec![0, 1],
        edges: Some(EdgeList {
            u: vec![0],
            v: vec![1],
        }),
        allowed_h_milli: vec![-1000, 0, 1000],
    }
}

/// The sparse topology `job-sparse` resolves against.
fn sparse_topology() -> Topology {
    Topology {
        allowed_j_milli: vec![],
        hash: SPARSE_TOPOLOGY_HASH.to_vec(),
        nodes: SPARSE_NODES.to_vec(),
        edges: Some(EdgeList {
            u: vec![SPARSE_NODES[0], SPARSE_NODES[1]],
            v: vec![SPARSE_NODES[1], SPARSE_NODES[2]],
        }),
        allowed_h_milli: vec![-1000, 0, 1000],
    }
}

/// The `Configure` the script sends. `backend_toml` is populated: an empty
/// string never proves the field is read at all.
pub(crate) fn configure() -> Configure {
    Configure {
        queue_depth: 3,
        idle_timeout_s: 300,
        heartbeat_s: 15,
        reconnect_window_s: 60,
        backend_toml: format!("num_sweeps = {CONFIGURED_SWEEPS}\n"),
        beta_range: None,
        beta_schedule: 0,
    }
}

fn job_at(job_id: &[u8], deadline_ms: u64, generation: u64, ising: IsingProblem) -> Job {
    Job {
        generator: None,
        job_id: job_id.to_vec(),
        kind: JobKind::IsingSample as i32,
        generation,
        deadline_ms,
        ising: Some(ising),
        provenance: None,
        iqm: None,
    }
}

fn job(job_id: &[u8], deadline_ms: u64, ising: IsingProblem) -> Job {
    job_at(job_id, deadline_ms, LIVE_GENERATION, ising)
}

fn job_kind(job_id: &[u8], deadline_ms: u64, kind: JobKind, ising: IsingProblem) -> Job {
    Job {
        generator: None,
        job_id: job_id.to_vec(),
        kind: kind as i32,
        generation: LIVE_GENERATION,
        deadline_ms,
        ising: Some(ising),
        provenance: None,
        iqm: None,
    }
}

/// The `Welcome` for the solver whose `Hello` is in `outcome`. The driver is a
/// coordinator that supports both protocol versions, so it answers with the
/// version the solver speaks. A `Hello` with any other version already failed
/// the handshake grade, and gets the current version: that is how a
/// coordinator refuses it, because the solver answers a `Welcome` on a version
/// it does not speak with `Fatal`.
pub(crate) fn welcome(outcome: &SessionOutcome) -> Welcome {
    let spoken = outcome
        .hello
        .as_ref()
        .and_then(|h| h.capabilities.as_ref())
        .map(|c| c.protocol_version)
        .filter(|v| COORDINATOR_PROTOCOL_VERSIONS.contains(v));
    Welcome {
        protocol_version: spoken.unwrap_or(PROTOCOL_VERSION),
    }
}

/// A `Welcome` the solver whose `Hello` is in `outcome` must reject: the
/// supported version that is not the one [`welcome`] answers with.
fn mismatched_welcome(outcome: &SessionOutcome) -> Welcome {
    let spoken = welcome(outcome).protocol_version;
    let other = COORDINATOR_PROTOCOL_VERSIONS
        .into_iter()
        .find(|v| *v != spoken)
        .unwrap_or(0);
    Welcome {
        protocol_version: other,
    }
}

/// Read the first inbound message, which must be a valid `Hello`. Returns
/// `false` (without touching `outcome.handshake_ok`) if the stream ended or
/// the first message was something else.
pub(crate) async fn read_hello(
    inbound: &mut Streaming<MinerMsg>,
    outcome: &mut SessionOutcome,
) -> bool {
    match tokio::time::timeout(PHASE_TIMEOUT, inbound.message()).await {
        Ok(Ok(Some(MinerMsg {
            msg: Some(miner_msg::Msg::Hello(h)),
        }))) => {
            outcome.handshake_ok = h.session_token == "test-token"
                && h.capabilities
                    .as_ref()
                    .is_some_and(|c| COORDINATOR_PROTOCOL_VERSIONS.contains(&c.protocol_version));
            outcome.hello = Some(h);
            true
        }
        Ok(Ok(None)) => {
            outcome.terminal = Terminal::Closed;
            false
        }
        Ok(Err(s)) => {
            outcome.terminal = Terminal::Transport(format!("{}: {}", s.code(), s.message()));
            false
        }
        Ok(Ok(Some(MinerMsg { msg: None }))) => {
            outcome.terminal = Terminal::EmptyMessage;
            false
        }
        Ok(Ok(Some(_))) => false,
        Err(_) => {
            outcome.timed_out_phases.push("hello".to_owned());
            false
        }
    }
}

/// Fold one inbound message into the running outcome.
fn fold(outcome: &mut SessionOutcome, m: miner_msg::Msg) {
    outcome.messages.push(m.clone());
    match m {
        miner_msg::Msg::Ready(_) => outcome.ready_received = true,
        miner_msg::Msg::JobRequest(jr) => {
            outcome.job_request_credits.push(jr.credits);
            // The refund after `LeaseDone` is the lease's own. The limit probe
            // runs after the lease phase and draws a refund of its own.
            if let Some(lease) = &mut outcome.lease {
                if lease.lease_done.is_some() && !outcome.limit_probe_sent {
                    outcome.lease_refund_messages += 1;
                    lease.credit_refunded = jr.credits == 1 && outcome.lease_refund_messages == 1;
                }
            }
        }
        miner_msg::Msg::Result(r) if r.job_id == LEASE_JOB_ID && outcome.lease.is_some() => {
            if let Some(lease) = &mut outcome.lease {
                lease.results += 1;
                if let Ok(topology) = TopologyView::from_proto(&lease_topology()) {
                    let verified = verify_lease_result(
                        &lease_generator(),
                        &topology,
                        &Target::from_proto(&lease_target()),
                        &r,
                    )
                    .is_ok();
                    if verified && lease.lease_done.is_none() && outcome.lease_salts.insert(r.salt)
                    {
                        lease.results_verified += 1;
                    }
                }
            }
        }
        miner_msg::Msg::Result(r) if r.job_id == IQM_JOB_ID && outcome.iqm.is_some() => {
            if let Some(iqm) = &mut outcome.iqm {
                match grade_iqm_result(&r) {
                    Ok(solutions) => iqm.solutions += solutions,
                    Err(defect) => {
                        let _ = iqm.defect.get_or_insert(defect);
                    }
                }
            }
        }
        miner_msg::Msg::Result(r) => {
            let spec = outcome.expected.get(&r.job_id);
            let rescored = spec.map(|s| {
                r.solutions
                    .iter()
                    .map(|sol| {
                        // A solution whose spins do not decode, or that is the
                        // wrong width for the problem, cannot be re-scored.
                        // Recording `None` keeps it distinguishable from a
                        // genuine score of zero.
                        decode_spins_packed(&sol.spins, s.h.len())
                            .ok()
                            .filter(|v| v.len() == s.h.len())
                            .map(|v| energy_milli(&v, &s.h, &s.j, &s.edges))
                    })
                    .collect()
            });
            outcome.results.push(ObservedResult {
                job_id: r.job_id,
                solution_energies_milli: r.solutions.iter().map(|s| s.energy_milli).collect(),
                rescored_energies_milli: rescored,
                meta_present: r.meta.is_some(),
                meta_sweeps: r.meta.map_or(0, |m| m.sweeps),
            });
        }
        miner_msg::Msg::Reject(r) => outcome.rejects.push(ObservedReject {
            job_id: r.job_id,
            reason: r.reason,
        }),
        // Attribution to Ping or Cancel is the caller's job: the phase that was
        // waiting when this arrived is the one that caused it.
        miner_msg::Msg::Status(s) => outcome.statuses.push(s),
        miner_msg::Msg::Capabilities(c) => outcome.capabilities_received = Some(c),
        miner_msg::Msg::Fatal(f) => {
            outcome.fatal = Some((f.exit_code.cast_signed(), f.reason));
        }
        miner_msg::Msg::LeaseDone(done) => {
            if done.job_id == LEASE_JOB_ID {
                if let Some(lease) = &mut outcome.lease {
                    // A second completion cannot replace a malformed first one.
                    lease.lease_done = Some(if lease.lease_done.is_some() {
                        (0, done.best_energy_milli)
                    } else {
                        (done.salts_done, done.best_energy_milli)
                    });
                }
            }
        }
        miner_msg::Msg::CalibrateDone(done) => {
            outcome.calibrate_dones.push(ObservedCalibrateDone {
                outcome: done.outcome,
                summary: done.summary,
                received_unix_ms: now_unix_ms(),
            });
        }
        miner_msg::Msg::Hello(_) => {}
    }
}

/// The feature string a solver lists in `Capabilities.features` when it serves
/// the `Calibrate` exchange. Mirrors `quip_solver_core::CALIBRATE_FEATURE`.
pub const CALIBRATE_FEATURE: &str = "calibrate";

fn advertises_calibrate(hello: Option<&Hello>) -> bool {
    hello
        .and_then(|h| h.capabilities.as_ref())
        .is_some_and(|c| c.features.iter().any(|f| f == CALIBRATE_FEATURE))
}

/// The walk's `Calibrate`: two reference instances on the session topology.
/// It carries no family, because the walk grades the exchange and not the
/// tuning.
fn calibrate_request(deadline_ms: u64) -> Calibrate {
    Calibrate {
        family: None,
        instances: vec![
            CalibrationInstance {
                id: "reference-0".into(),
                nonce: vec![1; 32],
                achieved_energy_milli: -9_000,
                max_energy_milli: -8_000,
            },
            CalibrationInstance {
                id: "reference-1".into(),
                nonce: vec![2; 32],
                achieved_energy_milli: -9_500,
                max_energy_milli: -8_000,
            },
        ],
        deadline_ms,
    }
}

/// Send one `Calibrate` and wait for its `CalibrateDone`.
async fn run_calibrate(
    tx: &mpsc::Sender<Result<CoordMsg, Status>>,
    inbound: &mut Streaming<MinerMsg>,
    outcome: &mut SessionOutcome,
) {
    let deadline_ms = now_unix_ms() + CALIBRATE_BUDGET_MS;
    outcome.calibrate_deadline_ms = Some(deadline_ms);
    let _ = send(
        tx,
        coord_msg::Msg::Calibrate(calibrate_request(deadline_ms)),
    )
    .await;
    let _ = read_until(inbound, outcome, "calibrate->calibrate-done", |o| {
        !o.calibrate_dones.is_empty()
    })
    .await;
}

fn advertises_iqm(hello: Option<&Hello>) -> bool {
    hello
        .and_then(|h| h.capabilities.as_ref())
        .is_some_and(|c| c.supported_kinds.contains(&(JobKind::IqmSample as i32)))
}

/// The walk's integer quadratic model: three variables on a path, mixed
/// signs, I32 milli coefficients.
fn iqm_problem() -> IqmProblem {
    IqmProblem {
        edges: Some(EdgeList {
            u: vec![0, 1],
            v: vec![1, 2],
        }),
        upper_bounds: vec![3, 1, 5],
        encoding: quip_proto::v1::CoefficientEncoding::I32 as i32,
        scale: 1000,
        h: encode_i32_le(&[-1000, 500, -250]),
        j: encode_i32_le(&[750, -1500]),
        num_reads: 2,
        num_sweeps: 0,
    }
}

/// The consensus energy of `values` under [`iqm_problem`], in milli.
fn iqm_score(values: &[u32]) -> Result<i64, String> {
    let problem = iqm_problem();
    let h = decode_i32_le(&problem.h).map_err(|e| e.to_string())?;
    let j = decode_i32_le(&problem.j).map_err(|e| e.to_string())?;
    let edges: Vec<(usize, usize)> = problem.edges.as_ref().map_or_else(Vec::new, |e| {
        e.u.iter()
            .zip(&e.v)
            .map(|(&u, &v)| (u as usize, v as usize))
            .collect()
    });
    Ok(iqm_energy_from_milli(values, &h, &j, &edges))
}

/// Check one IQM `Result`: a `SamplerMeta`, at least one solution, and each
/// solution's values within the bounds and scoring to its reported energy.
/// Returns the solution count.
fn grade_iqm_result(r: &quip_proto::v1::Result) -> Result<usize, String> {
    let problem = iqm_problem();
    if r.meta.is_none() {
        return Err("the IQM Result has no SamplerMeta".into());
    }
    if r.solutions.is_empty() {
        return Err("the IQM Result has no solutions".into());
    }
    for (index, solution) in r.solutions.iter().enumerate() {
        if solution.values.len() != problem.upper_bounds.len() {
            return Err(format!(
                "solution {index} has {} values for {} variables",
                solution.values.len(),
                problem.upper_bounds.len()
            ));
        }
        if let Some(variable) = solution
            .values
            .iter()
            .zip(&problem.upper_bounds)
            .position(|(x, bound)| x > bound)
        {
            return Err(format!(
                "solution {index} sets variable {variable} above its bound"
            ));
        }
        let rescored = iqm_score(&solution.values)?;
        if solution.energy_milli != rescored {
            return Err(format!(
                "solution {index} reports energy_milli {}, its values score {rescored}",
                solution.energy_milli
            ));
        }
    }
    Ok(r.solutions.len())
}

fn speaks_beta_ladder(hello: Option<&Hello>) -> bool {
    hello
        .and_then(|h| h.capabilities.as_ref())
        .is_some_and(|c| supports_beta_ladder(c.protocol_version))
}

fn advertises_linear_schedule(hello: Option<&Hello>) -> bool {
    hello
        .and_then(|h| h.capabilities.as_ref())
        .is_some_and(|c| c.features.iter().any(|f| f == LINEAR_SCHEDULE_FEATURE))
}

/// `valid_ising` with a beta range and a schedule of its own.
fn ladder_ising(range: Option<(f64, f64)>, schedule: i32) -> IsingProblem {
    IsingProblem {
        beta_range: range.map(|(hot, cold)| BetaRange { hot, cold }),
        beta_schedule: schedule,
        ..valid_ising()
    }
}

/// The beta ladder, in a version 3 session only: a version 2 solver drops the
/// fields unread and starts the session again on a second `Configure`, so the
/// walk sends it neither.
///
/// A later `Configure` sets a session range, five jobs follow, and one more
/// `Configure` clears the range again. The barrier is one credit per job. A
/// solver that answers the later `Configure` with a second grant leaves the
/// ledger with more credits than jobs.
///
/// Both later `Configure` messages leave `backend_toml` empty. A solver that
/// takes its sweep count from them reports the default from then on, and
/// fails [`DriverReport::sweeps_honoured`].
async fn run_ladder(
    tx: &mpsc::Sender<Result<CoordMsg, Status>>,
    inbound: &mut Streaming<MinerMsg>,
    outcome: &mut SessionOutcome,
    deadline_ms: u64,
) {
    if !speaks_beta_ladder(outcome.hello.as_ref()) {
        return;
    }
    let _ = send(
        tx,
        coord_msg::Msg::Configure(Configure {
            beta_range: Some(BetaRange {
                hot: 0.5,
                cold: 4.0,
            }),
            ..Configure::default()
        }),
    )
    .await;
    let unspecified = BetaSchedule::Unspecified as i32;
    let solved = [
        (LADDER_DEFAULT_JOB_ID, ladder_ising(None, unspecified)),
        (
            LADDER_JOB_ID,
            ladder_ising(Some((0.25, 8.0)), BetaSchedule::Geometric as i32),
        ),
        // Solved or rejected, by what the solver lists. A spec is on file
        // either way, so a Result is re-scored.
        (
            LADDER_LINEAR_JOB_ID,
            ladder_ising(None, BetaSchedule::Linear as i32),
        ),
    ];
    for (job_id, ising) in solved {
        let _ = dispatch(
            tx,
            outcome,
            job(job_id, deadline_ms, ising),
            Some(valid_spec()),
        )
        .await;
    }
    let refused = [
        (
            LADDER_BAD_RANGE_JOB_ID,
            ladder_ising(Some((4.0, 0.5)), unspecified),
        ),
        (LADDER_BAD_SCHEDULE_JOB_ID, ladder_ising(None, 99)),
    ];
    for (job_id, ising) in refused {
        let _ = dispatch(tx, outcome, job(job_id, deadline_ms, ising), None).await;
    }
    let _ = send(tx, coord_msg::Msg::Configure(Configure::default())).await;
    let expect_credits = outcome.jobs_dispatched as u64;
    let _ = read_until(inbound, outcome, "beta-ladder", |o| {
        o.credits_refunded() >= expect_credits
    })
    .await;
}

/// Send one `IQM_SAMPLE` job and wait for its terminal reply and its credit.
/// A miner that advertises the kind must solve it; any other must reject it
/// with `UNSUPPORTED_KIND`. Generation 0, so the earlier `Cancel` cannot
/// cover it.
async fn run_iqm(
    tx: &mpsc::Sender<Result<CoordMsg, Status>>,
    inbound: &mut Streaming<MinerMsg>,
    outcome: &mut SessionOutcome,
    deadline_ms: u64,
) {
    if advertises_iqm(outcome.hello.as_ref()) {
        outcome.iqm = Some(IqmOutcome::default());
    }
    let _ = dispatch(
        tx,
        outcome,
        Job {
            job_id: IQM_JOB_ID.to_vec(),
            kind: JobKind::IqmSample as i32,
            generation: 0,
            deadline_ms,
            iqm: Some(iqm_problem()),
            ..Default::default()
        },
        None,
    )
    .await;
    let expect_credits = outcome.jobs_dispatched as u64;
    let _ = read_until(inbound, outcome, "iqm-job", |o| {
        let answered = o.rejects.iter().any(|r| r.job_id == IQM_JOB_ID)
            || o.iqm
                .as_ref()
                .is_some_and(|iqm| iqm.solutions > 0 || iqm.defect.is_some());
        answered && o.credits_refunded() >= expect_credits
    })
    .await;
}

fn advertises_lease(hello: Option<&Hello>) -> bool {
    hello
        .and_then(|h| h.capabilities.as_ref())
        .is_some_and(|c| c.supported_kinds.contains(&(JobKind::IsingGenerate as i32)))
}

fn lease_topology() -> Topology {
    // An eight-node ring with four opposite-node chords: connected, degree three.
    Topology {
        hash: vec![0x33; 32],
        nodes: (0..8).collect(),
        edges: Some(EdgeList {
            u: vec![0, 1, 2, 3, 4, 5, 6, 0, 0, 1, 2, 3],
            v: vec![1, 2, 3, 4, 5, 6, 7, 7, 4, 5, 6, 7],
        }),
        allowed_h_milli: vec![-1000, 0, 1000],
        allowed_j_milli: vec![-1000, 1000],
    }
}

fn lease_generator() -> IsingProblemGenerator {
    IsingProblemGenerator {
        algorithm: quip_proto::v1::GeneratorAlgorithm::Blake3Chacha8V1 as i32,
        topology_hash: lease_topology().hash,
        last_proof_block_hash: vec![0x11; 32],
        miner_account: vec![0x22; 32],
        base_salt: vec![0x44; 32],
        salt_start: 10,
        salt_count: u64::from(LEASE_SALTS),
        family: None,
        topology_order_digest: vec![],
    }
}

fn lease_target() -> SetTarget {
    SetTarget {
        max_energy_milli: i64::MAX,
        min_solutions: 1,
        min_diversity_milli: 0,
        max_proof_solutions: 32,
        num_reads: 1,
        num_sweeps: CONFIGURED_SWEEPS,
        ..Default::default()
    }
}

async fn run_lease(
    tx: &mpsc::Sender<Result<CoordMsg, Status>>,
    inbound: &mut Streaming<MinerMsg>,
    outcome: &mut SessionOutcome,
    budget: Duration,
) {
    outcome.lease = Some(LeaseOutcome::default());
    let _ = send(tx, coord_msg::Msg::Topology(lease_topology())).await;
    let _ = send(tx, coord_msg::Msg::SetTarget(lease_target())).await;
    let _ = dispatch(
        tx,
        outcome,
        Job {
            job_id: LEASE_JOB_ID.to_vec(),
            kind: JobKind::IsingGenerate as i32,
            generation: CANCEL_GENERATION + 1,
            generator: Some(lease_generator()),
            // Zero means no deadline. The driver's timeout bounds this scenario.
            deadline_ms: 0,
            ..Default::default()
        },
        None,
    )
    .await;
    // Bound the whole scenario, including its refund, even if messages keep arriving.
    if tokio::time::timeout(
        budget,
        read_until(inbound, outcome, "salt-lease", |o| {
            o.lease
                .as_ref()
                .is_some_and(|l| l.lease_done.is_some() && l.credit_refunded)
        }),
    )
    .await
    .is_err()
    {
        outcome.timed_out_phases.push("salt-lease".to_owned());
    }
}

/// Send one lease to a miner that does not advertise `ISING_GENERATE` and wait
/// for its `Reject`. The lease is valid in every other respect, so the only
/// ground to refuse it is its kind.
async fn run_declined_lease(
    tx: &mpsc::Sender<Result<CoordMsg, Status>>,
    inbound: &mut Streaming<MinerMsg>,
    outcome: &mut SessionOutcome,
    budget: Duration,
) {
    let _ = send(tx, coord_msg::Msg::Topology(lease_topology())).await;
    let _ = send(tx, coord_msg::Msg::SetTarget(lease_target())).await;
    let _ = dispatch(
        tx,
        outcome,
        Job {
            job_id: LEASE_JOB_ID.to_vec(),
            kind: JobKind::IsingGenerate as i32,
            generation: CANCEL_GENERATION + 1,
            generator: Some(lease_generator()),
            deadline_ms: 0,
            ..Default::default()
        },
        None,
    )
    .await;
    if tokio::time::timeout(
        budget,
        read_until(inbound, outcome, "declined-lease", |o| {
            o.rejects.iter().any(|r| r.job_id == LEASE_JOB_ID)
        }),
    )
    .await
    .is_err()
    {
        outcome.timed_out_phases.push("declined-lease".to_owned());
    }
}

/// Read and fold inbound messages until `satisfied` holds, the stream ends, or
/// the phase budget runs out. Returns whether `satisfied` was reached.
///
/// This is the barrier that gives the walk its causality: nothing is sent for
/// the next phase until the reply this phase requires has actually arrived.
pub(crate) async fn read_until<F>(
    inbound: &mut Streaming<MinerMsg>,
    outcome: &mut SessionOutcome,
    phase: &str,
    mut satisfied: F,
) -> bool
where
    F: FnMut(&SessionOutcome) -> bool,
{
    loop {
        if satisfied(outcome) {
            return true;
        }
        if outcome.stream_ended() {
            return false;
        }
        match tokio::time::timeout(PHASE_TIMEOUT, inbound.message()).await {
            Ok(Ok(Some(MinerMsg { msg: Some(m) }))) => fold(outcome, m),
            Ok(Ok(Some(MinerMsg { msg: None }))) => outcome.terminal = Terminal::EmptyMessage,
            Ok(Ok(None)) => outcome.terminal = Terminal::Closed,
            Ok(Err(s)) => {
                outcome.terminal = Terminal::Transport(format!("{}: {}", s.code(), s.message()));
            }
            Err(_) => {
                outcome.timed_out_phases.push(phase.to_owned());
                return false;
            }
        }
    }
}

/// Read to the end of the miner's stream, folding everything that arrives.
/// Used after `Shutdown`, where the terminal condition is itself the assertion.
pub(crate) async fn drain_to_end(inbound: &mut Streaming<MinerMsg>, outcome: &mut SessionOutcome) {
    // Never satisfied: only the stream ending or the budget expiring stops it.
    let _ = read_until(inbound, outcome, "drain", |_| false).await;
}

/// Send one `CoordMsg`. Returns `false` when the miner is already gone, which
/// tells the script to stop rather than push into a closed channel.
pub(crate) async fn send(tx: &mpsc::Sender<Result<CoordMsg, Status>>, msg: coord_msg::Msg) -> bool {
    tx.send(Ok(coord(msg))).await.is_ok()
}

/// Dispatch a job, recording both the credit obligation it creates and the
/// problem needed to re-score whatever comes back.
pub(crate) async fn dispatch(
    tx: &mpsc::Sender<Result<CoordMsg, Status>>,
    outcome: &mut SessionOutcome,
    j: Job,
    spec: Option<ScoreSpec>,
) -> bool {
    if let Some(s) = spec {
        let _ = outcome.expected.insert(j.job_id.clone(), s);
    }
    outcome.jobs_dispatched += 1;
    send(tx, coord_msg::Msg::Job(j)).await
}

/// Drive the full scripted `CoordMsg` sequence and collect the miner's replies.
///
/// Each numbered step ends at a barrier. Steps are ordered so that every
/// assertion downstream of them is deterministic: all ordinary jobs settle
/// before anything is cancelled, so the cancellation phases cannot swallow a
/// result the walk still needs.
#[expect(
    clippy::too_many_lines,
    reason = "single scripted session walk kept linear for readability"
)]
async fn run_script(
    inbound: &mut Streaming<MinerMsg>,
    tx: &mpsc::Sender<Result<CoordMsg, Status>>,
) -> SessionOutcome {
    let mut outcome = SessionOutcome::default();

    // 1. First inbound message must be a valid Hello.
    if !read_hello(inbound, &mut outcome).await {
        return outcome;
    }

    // 2. Handshake response, configuration, and the dense topology. The
    //    barrier is Ready plus the initial credit grant: no job may be sent
    //    before the miner has said it can take one.
    if !send(tx, coord_msg::Msg::Welcome(welcome(&outcome))).await {
        return outcome;
    }
    let _ = send(tx, coord_msg::Msg::Configure(configure())).await;
    let _ = send(tx, coord_msg::Msg::Topology(dense_topology())).await;
    let _ = read_until(inbound, &mut outcome, "configure->ready", |o| {
        o.ready_received && !o.job_request_credits.is_empty()
    })
    .await;
    if outcome.stream_ended() {
        return outcome;
    }

    // 2b. Calibrate, only to a miner that lists the feature: after Topology
    //     and before the first job, the driver waits for the CalibrateDone.
    if advertises_calibrate(outcome.hello.as_ref()) {
        run_calibrate(tx, inbound, &mut outcome).await;
    }

    // 3. GetCapabilities -> Capabilities. Sent on its own so the reply cannot
    //    be confused with an unprompted mid-session capability update.
    let _ = send(tx, coord_msg::Msg::GetCapabilities(GetCapabilities {})).await;
    let _ = read_until(inbound, &mut outcome, "get-capabilities", |o| {
        o.capabilities_received.is_some()
    })
    .await;

    // 4. Ping -> Status. Alone on the wire, so the Status it produces is
    //    attributable to the Ping and to nothing else.
    let before = outcome.statuses.len();
    let _ = send(tx, coord_msg::Msg::Ping(Ping {})).await;
    outcome.ping_acked = read_until(inbound, &mut outcome, "ping->status", |o| {
        o.statuses.len() > before
    })
    .await;

    // 5. Cancel a generation below every job this walk sends, so the ack can
    //    be observed without abandoning work the later phases still need. Its
    //    Status is attributable for the same reason the Ping's was.
    let before = outcome.statuses.len();
    let _ = send(tx, coord_msg::Msg::Cancel(Cancel { max_generation: 1 })).await;
    outcome.cancel_acked = read_until(inbound, &mut outcome, "cancel->status", |o| {
        o.statuses.len() > before
    })
    .await;
    outcome.cancelled_watermark = 1;

    // 6. Two valid jobs with far-future deadlines, plus the topology-hash job:
    //    same problem by hash, which the miner resolves against the cached
    //    dense Topology (regression guard for the session cache + resolution).
    let future = now_unix_ms() + 3_600_000;
    let _ = dispatch(
        tx,
        &mut outcome,
        job(b"job-1", future, valid_ising()),
        Some(valid_spec()),
    )
    .await;
    let _ = dispatch(
        tx,
        &mut outcome,
        job(b"job-2", future, valid_ising()),
        Some(valid_spec()),
    )
    .await;
    let _ = dispatch(
        tx,
        &mut outcome,
        job(b"job-hash", future, hash_ising()),
        Some(valid_spec()),
    )
    .await;
    // A seeded job goes to every solver. One built before `initial_spins`
    // existed skips the unknown field and answers it cold.
    let _ = dispatch(
        tx,
        &mut outcome,
        job(b"job-seeded", future, seeded_ising()),
        Some(valid_spec()),
    )
    .await;
    // Only a solver that says it uses the states is held to using them.
    let advertises_initial_spins = outcome.hello.as_ref().is_some_and(|h| {
        h.capabilities
            .as_ref()
            .is_some_and(|c| c.features.iter().any(|f| f == INITIAL_SPINS_FEATURE))
    });
    if advertises_initial_spins {
        let _ = dispatch(
            tx,
            &mut outcome,
            job(b"job-warm-proof", future, warm_proof_ising()),
            Some(warm_proof_spec()),
        )
        .await;
        let mut bad_seed = valid_ising();
        bad_seed.initial_spins = vec![vec![0x00, 0x00]]; // 2 bytes for 2 spins
        let _ = dispatch(
            tx,
            &mut outcome,
            job(b"job-bad-seed", future, bad_seed),
            None,
        )
        .await;
    }
    let expect_credits = outcome.jobs_dispatched as u64;
    let _ = read_until(inbound, &mut outcome, "valid-jobs", |o| {
        o.credits_refunded() >= expect_credits
    })
    .await;

    // 7. Sparse topology, then a hash job against it. Sent after the dense
    //    jobs settled, because the session caches one topology at a time and
    //    this replaces it.
    let _ = send(tx, coord_msg::Msg::Topology(sparse_topology())).await;
    let _ = dispatch(
        tx,
        &mut outcome,
        job(b"job-sparse", future, sparse_ising()),
        Some(sparse_spec()),
    )
    .await;
    let expect_credits = outcome.jobs_dispatched as u64;
    let _ = read_until(inbound, &mut outcome, "sparse-topology-job", |o| {
        o.credits_refunded() >= expect_credits
    })
    .await;

    // 8. The four rejection paths: h length not a multiple of 4, j length not
    //    a multiple of 4, an unsupported kind, and a deadline in the past.
    let mut malformed_h = valid_ising();
    malformed_h.h = vec![0x01, 0x02, 0x03]; // len 3, not a multiple of 4
    let _ = dispatch(
        tx,
        &mut outcome,
        job(b"job-bad-h", future, malformed_h),
        None,
    )
    .await;

    let mut malformed_j = valid_ising();
    malformed_j.j = vec![0x01, 0x02, 0x03];
    let _ = dispatch(
        tx,
        &mut outcome,
        job(b"job-bad-j", future, malformed_j),
        None,
    )
    .await;

    let _ = dispatch(
        tx,
        &mut outcome,
        job_kind(b"job-gate", future, JobKind::GateCircuit, valid_ising()),
        None,
    )
    .await;

    let past = now_unix_ms().saturating_sub(60_000);
    let _ = dispatch(tx, &mut outcome, job(b"job-old", past, valid_ising()), None).await;
    let expect_credits = outcome.jobs_dispatched as u64;
    let _ = read_until(inbound, &mut outcome, "reject-jobs", |o| {
        o.credits_refunded() >= expect_credits
    })
    .await;

    // 8b. The beta ladder, in a version 3 session only.
    run_ladder(tx, inbound, &mut outcome, future).await;

    // 9. Live-generation cancel: dispatch a job and immediately cancel its own
    //    generation. Whether the sampler finishes first is a race no external
    //    driver can win, so this grades the outcomes that are wrong either
    //    way — a Reject for cancelled work, or a missing credit — rather than
    //    demanding the cancel land first.
    let _ = dispatch(
        tx,
        &mut outcome,
        job_at(b"job-cancel", future, CANCEL_GENERATION, valid_ising()),
        Some(valid_spec()),
    )
    .await;
    let before = outcome.statuses.len();
    let _ = send(
        tx,
        coord_msg::Msg::Cancel(Cancel {
            max_generation: CANCEL_GENERATION,
        }),
    )
    .await;
    outcome.cancelled_watermark = CANCEL_GENERATION;
    let expect_credits = outcome.jobs_dispatched as u64;
    let _ = read_until(inbound, &mut outcome, "live-cancel", |o| {
        o.credits_refunded() >= expect_credits && o.statuses.len() > before
    })
    .await;

    // 10. Stale job: dispatched after the Cancel, at a generation the
    //     watermark already covers. This one is not a race — the miner set the
    //     watermark before the job existed — so it must produce no Result and
    //     no Reject, only the credit refund.
    let _ = dispatch(
        tx,
        &mut outcome,
        job_at(b"job-stale", future, CANCEL_GENERATION, valid_ising()),
        Some(valid_spec()),
    )
    .await;
    let expect_credits = outcome.jobs_dispatched as u64;
    let _ = read_until(inbound, &mut outcome, "stale-after-cancel", |o| {
        o.credits_refunded() >= expect_credits
    })
    .await;

    // 10b. One IQM_SAMPLE job: solved by a miner that advertises the kind,
    //      rejected as UNSUPPORTED_KIND by any other. Before the lease, whose
    //      refund accounting counts every credit after `LeaseDone`.
    run_iqm(tx, inbound, &mut outcome, future).await;

    // 11. Generation runs above the cancellation watermark from the plain jobs.
    if advertises_lease(outcome.hello.as_ref()) {
        run_lease(tx, inbound, &mut outcome, PHASE_TIMEOUT).await;
    } else {
        run_declined_lease(tx, inbound, &mut outcome, PHASE_TIMEOUT).await;
    }

    // 12. Limit probe. A solver that reports `limit_reached` refuses new work
    //      with OVERLOADED, so this final Ping reads the flag and, when it is set,
    //      one more job must draw that Reject. Sent after every job the walk
    //      needs a Result or a lease for, so a solver that has reached a
    //      limit still serves them.
    let before = outcome.statuses.len();
    let _ = send(tx, coord_msg::Msg::Ping(Ping {})).await;
    let _ = read_until(inbound, &mut outcome, "limit-probe->status", |o| {
        o.statuses.len() > before
    })
    .await;
    if outcome
        .statuses
        .get(before..)
        .is_some_and(|new| new.iter().any(|s| s.limit_reached))
    {
        outcome.limit_probe_sent = true;
        let _ = dispatch(
            tx,
            &mut outcome,
            job_at(LIMIT_JOB_ID, future, CANCEL_GENERATION + 1, valid_ising()),
            Some(valid_spec()),
        )
        .await;
        let expect_credits = outcome.jobs_dispatched as u64;
        let _ = read_until(inbound, &mut outcome, "limit-probe-job", |o| {
            o.credits_refunded() >= expect_credits
        })
        .await;
    }

    // 13. Shutdown -> miner flushes and exits 0, closing its send stream.
    let _ = send(tx, coord_msg::Msg::Shutdown(Shutdown { grace_ms: 1000 })).await;
    drain_to_end(inbound, &mut outcome).await;

    outcome
}

/// Handshake, then send a `Welcome` with the supported version the solver
/// does not speak. A conformant miner rejects this cleanly: it emits `Fatal`
/// and disconnects instead of proceeding to `Configure`. The other supported
/// version is the strict case: a solver that accepts any version a coordinator
/// supports would pass a check against an unsupported one.
async fn run_script_bad_welcome(
    inbound: &mut Streaming<MinerMsg>,
    tx: &mpsc::Sender<Result<CoordMsg, Status>>,
) -> SessionOutcome {
    let mut outcome = SessionOutcome::default();

    if !read_hello(inbound, &mut outcome).await {
        return outcome;
    }

    if !send(tx, coord_msg::Msg::Welcome(mismatched_welcome(&outcome))).await {
        return outcome;
    }

    drain_to_end(inbound, &mut outcome).await;
    outcome
}

/// Handshake, then a `Configure` whose beta range has its cold end below its
/// hot end. A conformant version 3 miner sends `Fatal` and exits 64 without a
/// `Ready`. Sampling every model on a ladder nobody chose is the alternative.
async fn run_script_bad_configure(
    inbound: &mut Streaming<MinerMsg>,
    tx: &mpsc::Sender<Result<CoordMsg, Status>>,
) -> SessionOutcome {
    let mut outcome = SessionOutcome::default();

    if !read_hello(inbound, &mut outcome).await {
        return outcome;
    }
    if !send(tx, coord_msg::Msg::Welcome(welcome(&outcome))).await {
        return outcome;
    }
    let _ = send(
        tx,
        coord_msg::Msg::Configure(Configure {
            beta_range: Some(BetaRange {
                hot: 4.0,
                cold: 0.5,
            }),
            ..configure()
        }),
    )
    .await;

    drain_to_end(inbound, &mut outcome).await;
    outcome
}

/// Handshake, one valid job, then wait for the miner to close. Unlike
/// [`run_script`], this does not send `Shutdown`, so a miner that stays in
/// its read loop after a device fault hangs until the harness timeout.
async fn run_script_one_job(
    inbound: &mut Streaming<MinerMsg>,
    tx: &mpsc::Sender<Result<CoordMsg, Status>>,
) -> SessionOutcome {
    let mut outcome = SessionOutcome::default();

    if !read_hello(inbound, &mut outcome).await {
        return outcome;
    }

    if !send(tx, coord_msg::Msg::Welcome(welcome(&outcome))).await {
        return outcome;
    }
    let _ = send(tx, coord_msg::Msg::Configure(configure())).await;
    let _ = send(tx, coord_msg::Msg::Topology(dense_topology())).await;
    let _ = read_until(inbound, &mut outcome, "configure->ready", |o| {
        o.ready_received && !o.job_request_credits.is_empty()
    })
    .await;

    let future = now_unix_ms() + 3_600_000;
    let _ = dispatch(
        tx,
        &mut outcome,
        job(b"job-1", future, valid_ising()),
        Some(valid_spec()),
    )
    .await;

    drain_to_end(inbound, &mut outcome).await;
    outcome
}

/// Handshake, one `Calibrate` whatever the miner lists, then `Shutdown`.
async fn run_script_calibrate(
    inbound: &mut Streaming<MinerMsg>,
    tx: &mpsc::Sender<Result<CoordMsg, Status>>,
) -> SessionOutcome {
    let mut outcome = SessionOutcome::default();

    if !read_hello(inbound, &mut outcome).await {
        return outcome;
    }

    if !send(tx, coord_msg::Msg::Welcome(welcome(&outcome))).await {
        return outcome;
    }
    let _ = send(tx, coord_msg::Msg::Configure(configure())).await;
    let _ = send(tx, coord_msg::Msg::Topology(dense_topology())).await;
    let _ = read_until(inbound, &mut outcome, "configure->ready", |o| {
        o.ready_received && !o.job_request_credits.is_empty()
    })
    .await;
    run_calibrate(tx, inbound, &mut outcome).await;
    let _ = send(tx, coord_msg::Msg::Shutdown(Shutdown { grace_ms: 1000 })).await;
    drain_to_end(inbound, &mut outcome).await;
    outcome
}

/// Read `Hello`, optionally answer with `Welcome`, then drop the outbound
/// stream. No `Shutdown` is ever sent: the coordinator simply disappears.
///
/// `tx` is taken by value because dropping it is the assertion. Dropping the
/// only sender ends the `ReceiverStream` tonic is serving, which closes the
/// coordinator-to-miner direction of the bidi stream.
///
/// What happens to `inbound` after that drop is deliberately not graded. Once
/// the response stream ends, tonic completes the RPC, and whether the request
/// body yields another item, an error, or nothing is a transport-timing
/// detail, not solver behaviour. The graded observable is the miner's process
/// exit code, which [`drive_miner_with_script`] captures independently of this
/// stream. The drain is here to keep reading until the miner is gone, so a
/// `Fatal` it manages to emit before the close lands is still recorded.
async fn run_script_close(
    inbound: &mut Streaming<MinerMsg>,
    tx: mpsc::Sender<Result<CoordMsg, Status>>,
    send_welcome: bool,
) -> SessionOutcome {
    let mut outcome = SessionOutcome::default();

    if !read_hello(inbound, &mut outcome).await {
        return outcome;
    }

    if send_welcome && !send(&tx, coord_msg::Msg::Welcome(welcome(&outcome))).await {
        return outcome;
    }

    // The close. Ordering is safe: a `Welcome` already handed to the channel
    // is buffered ahead of the close, so the miner reads it before the stream
    // ends rather than racing against it.
    drop(tx);

    drain_to_end(inbound, &mut outcome).await;
    outcome
}

/// Wait up to `drain` for the stderr reader, then return what it captured.
/// A read error, a failed reader task, or a timeout appends an
/// incomplete-capture marker line. On timeout the reader task is aborted.
async fn finish_stderr_capture(
    mut reader: Option<tokio::task::JoinHandle<std::io::Result<()>>>,
    captured: std::sync::Arc<std::sync::Mutex<Vec<u8>>>,
    drain: Duration,
) -> String {
    let incomplete_reason = match reader.as_mut() {
        Some(reader) => match tokio::time::timeout(drain, &mut *reader).await {
            Ok(Ok(Ok(()))) => None,
            Ok(Ok(Err(error))) => Some(format!("read error: {error}")),
            Ok(Err(error)) => Some(format!("reader task failed: {error}")),
            Err(_) => {
                reader.abort();
                Some("the pipe stayed open after the miner exited".to_owned())
            }
        },
        None => None,
    };
    let bytes = {
        let mut bytes = match captured.lock() {
            Ok(bytes) => bytes,
            Err(poisoned) => poisoned.into_inner(),
        };
        std::mem::take(&mut *bytes)
    };
    let mut stderr = String::from_utf8_lossy(&bytes).into_owned();
    if let Some(reason) = incomplete_reason {
        if !stderr.is_empty() && !stderr.ends_with('\n') {
            stderr.push('\n');
        }
        let _ = writeln!(stderr, "[stderr capture incomplete: {reason}]");
    }
    stderr
}

/// Yield the listener's connections unchanged, setting `accepted` as each one
/// is accepted and before the server dispatches it to a session handler.
fn track_accepts(
    incoming: UnixListenerStream,
    accepted: std::sync::Arc<std::sync::atomic::AtomicBool>,
) -> impl tokio_stream::Stream<Item = std::io::Result<tokio::net::UnixStream>> {
    tokio_stream::StreamExt::map(incoming, move |connection| {
        if connection.is_ok() {
            accepted.store(true, std::sync::atomic::Ordering::SeqCst);
        }
        connection
    })
}

/// Bind the socket, serve `MockCoordinator` with `script`, spawn
/// `bin_path --quip-coordinator <socket> --miner-id mock-0 <extra_args...>`,
/// and wait up to `child_timeout`, then up to `stderr_drain` for its stderr
/// pipe to close. Returns the outcome, the exit code (-1 on timeout), and stderr.
///
/// `socket` is a `unix://<path>` URI; the same value is passed to the miner via
/// `--quip-coordinator`.
pub(crate) async fn run_miner(
    bin_path: &str,
    extra_args: &[&str],
    socket: &str,
    script: Script,
    child_timeout: Duration,
    stderr_drain: Duration,
) -> (SessionOutcome, i32, String) {
    let path = socket.strip_prefix("unix://").unwrap_or(socket).to_string();
    let _ = std::fs::remove_file(&path);
    #[expect(
        clippy::expect_used,
        reason = "test harness panics on bind failure rather than restructuring error flow"
    )]
    let uds = UnixListener::bind(&path).expect("bind unix socket");
    let accepted = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let incoming = track_accepts(
        UnixListenerStream::new(uds),
        std::sync::Arc::clone(&accepted),
    );

    let (otx, orx) = oneshot::channel::<SessionOutcome>();
    let connected = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let svc = MockCoordinator {
        outcome_tx: Mutex::new(Some(otx)),
        script,
        connected: std::sync::Arc::clone(&connected),
    };
    let server = tokio::spawn(async move {
        Server::builder()
            .add_service(MinerServiceServer::new(svc))
            .serve_with_incoming(incoming)
            .await
    });

    #[expect(
        clippy::expect_used,
        reason = "test harness panics on spawn failure rather than restructuring error flow"
    )]
    let mut child = Command::new(bin_path)
        .arg("--quip-coordinator")
        .arg(socket)
        .arg("--miner-id")
        .arg("mock-0")
        .args(extra_args)
        .env("QUIP_SESSION_TOKEN", "test-token")
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("spawn miner");
    let captured_stderr = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let stderr_reader = child.stderr.take().map(|mut pipe| {
        let captured_stderr = std::sync::Arc::clone(&captured_stderr);
        tokio::spawn(async move {
            use tokio::io::AsyncReadExt as _;
            let mut chunk = [0_u8; 8192];
            loop {
                let count = pipe.read(&mut chunk).await?;
                if count == 0 {
                    return Ok::<(), std::io::Error>(());
                }
                let mut bytes = match captured_stderr.lock() {
                    Ok(bytes) => bytes,
                    Err(poisoned) => poisoned.into_inner(),
                };
                bytes.extend(chunk.iter().take(count).copied());
            }
        })
    });

    // Bound the wait so a hung miner can't hang the test suite; on timeout,
    // kill the child and report a sentinel exit code so callers fail loudly
    // instead of blocking forever. The caller's budget covers a walk whose
    // every phase times out, so a partial failure still produces a full phase
    // list.
    let exit_code = if let Ok(status) = tokio::time::timeout(child_timeout, child.wait()).await {
        #[expect(
            clippy::expect_used,
            reason = "test harness panics if wait fails after spawn succeeded"
        )]
        status.expect("wait for miner").code().unwrap_or(-1)
    } else {
        let _ = child.kill().await;
        -1
    };
    let stderr = finish_stderr_capture(stderr_reader, captured_stderr, stderr_drain).await;
    // The session handler sends the outcome as the miner closes its stream on
    // exit; the timeout guards a miner that dies before its session starts. A
    // miner whose connection was never accepted has no session, so there is no
    // outcome to wait for.
    let mut outcome = if accepted.load(std::sync::atomic::Ordering::SeqCst) {
        tokio::time::timeout(OUTCOME_TIMEOUT, orx)
            .await
            .ok()
            .and_then(Result::ok)
            .unwrap_or_default()
    } else {
        SessionOutcome::default()
    };
    outcome.connected = connected.load(std::sync::atomic::Ordering::SeqCst);
    server.abort();
    let _ = std::fs::remove_file(&path);

    (outcome, exit_code, stderr)
}

/// Bind a UDS mock coordinator, spawn `bin_path` as a miner client against it,
/// run the given scripted session, and report what was observed.
///
/// `socket` is a `unix://<path>` URI; the same value is passed to the miner via
/// `--quip-coordinator`.
async fn drive_miner_with_script(
    bin_path: &str,
    extra_args: &[&str],
    socket: &str,
    script: ScriptKind,
) -> DriverReport {
    let (outcome, exit_code, stderr) = run_miner(
        bin_path,
        extra_args,
        socket,
        script.into_script(),
        CHILD_TIMEOUT,
        STDERR_DRAIN_TIMEOUT,
    )
    .await;
    DriverReport {
        lease: outcome.lease,
        iqm: outcome.iqm,
        calibrate_deadline_ms: outcome.calibrate_deadline_ms,
        calibrate_dones: outcome.calibrate_dones,
        handshake_ok: outcome.handshake_ok,
        hello: outcome.hello,
        ready_received: outcome.ready_received,
        job_request_credits: outcome.job_request_credits,
        jobs_dispatched: outcome.jobs_dispatched,
        results: outcome.results,
        rejects: outcome.rejects,
        statuses: outcome.statuses,
        cancel_acked: outcome.cancel_acked,
        ping_acked: outcome.ping_acked,
        limit_probe_sent: outcome.limit_probe_sent,
        capabilities_received: outcome.capabilities_received,
        cancelled_watermark: outcome.cancelled_watermark,
        fatal: outcome.fatal,
        terminal: outcome.terminal,
        timed_out_phases: outcome.timed_out_phases,
        exit_code,
        stderr,
    }
}

/// Run the full conformance walk against `bin_path`.
pub async fn drive_miner(bin_path: &str, socket: &str) -> DriverReport {
    drive_miner_with_script(bin_path, &[], socket, ScriptKind::Full).await
}

/// Run the full conformance walk against `bin_path`, which the driver starts
/// with `extra_args` before its own `--quip-coordinator` argument.
pub async fn drive_miner_with_args(
    bin_path: &str,
    extra_args: &[&str],
    socket: &str,
) -> DriverReport {
    drive_miner_with_script(bin_path, extra_args, socket, ScriptKind::Full).await
}

/// Send a `Welcome` with an unsupported `protocol_version` and observe how
/// `bin_path` rejects it. A conformant miner exits `ConfigInvalid` (64) and
/// sends a `Fatal` before disconnecting.
pub async fn drive_miner_bad_welcome(bin_path: &str, socket: &str) -> DriverReport {
    drive_miner_with_script(bin_path, &[], socket, ScriptKind::BadWelcome).await
}

/// Send a version 3 miner a `Configure` whose beta range is not valid. Grade
/// it with [`DriverReport::bad_configure_conformant`].
pub async fn drive_miner_bad_configure(bin_path: &str, socket: &str) -> DriverReport {
    drive_miner_with_script(bin_path, &[], socket, ScriptKind::BadConfigure).await
}

/// Handshake, one valid job, then wait. Does not send `Shutdown`.
pub async fn drive_miner_one_job(bin_path: &str, socket: &str) -> DriverReport {
    drive_miner_with_script(bin_path, &[], socket, ScriptKind::OneJobThenWait).await
}

/// Answer `Hello` with `Welcome`, then drop the stream without `Shutdown`.
/// A conformant miner treats the vanished coordinator as a failure and exits
/// `InternalFatal` (70), not `Clean`.
pub async fn drive_miner_close_after_welcome(bin_path: &str, socket: &str) -> DriverReport {
    drive_miner_with_script(bin_path, &[], socket, ScriptKind::CloseAfterWelcome).await
}

/// Read `Hello`, then drop the stream without ever sending `Welcome`.
/// A conformant miner exits `TokenRejected` (77).
pub async fn drive_miner_close_before_welcome(bin_path: &str, socket: &str) -> DriverReport {
    drive_miner_with_script(bin_path, &[], socket, ScriptKind::CloseBeforeWelcome).await
}

/// Send one `Calibrate` to `bin_path` even when it does not list the
/// `calibrate` feature, which the full walk never does. Grade it with
/// [`DriverReport::unlisted_calibrate_conformant`]: the Rust SDK answers such a
/// `Calibrate` with outcome `FAILED`.
pub async fn drive_miner_unlisted_calibrate(bin_path: &str, socket: &str) -> DriverReport {
    drive_miner_with_script(bin_path, &[], socket, ScriptKind::Calibrate).await
}

/// Exit code a miner must use when it refuses a `Welcome` it cannot speak.
pub const EXIT_CONFIG_INVALID: i32 = 64;

/// Exit code a miner must use when the coordinator vanishes after `Welcome`.
pub const EXIT_INTERNAL_FATAL: i32 = 70;

/// Exit code a miner must use when the coordinator vanishes before `Welcome`.
pub const EXIT_TOKEN_REJECTED: i32 = 77;

impl DriverReport {
    /// Verdict for [`drive_miner_bad_welcome`]: the miner must say *why* it is
    /// leaving before it leaves.
    ///
    /// A bare exit 64 is indistinguishable, from the coordinator's side, from
    /// a crash during startup. The `Fatal` is what turns an unexplained
    /// disconnect into a diagnosable one, so the exit code alone is not enough.
    #[must_use]
    pub fn bad_welcome_conformant(&self) -> bool {
        self.handshake_ok
            && self.exit_code == EXIT_CONFIG_INVALID
            && self
                .fatal
                .as_ref()
                .is_some_and(|(code, _)| *code == EXIT_CONFIG_INVALID)
            && self.results.is_empty()
    }

    /// Verdict for [`drive_miner_bad_configure`]: a version 3 miner explains
    /// itself with `Fatal`, exits 64, and never says `Ready`. A `Ready` would
    /// mean it took the session on a ladder the coordinator did not ask for.
    ///
    /// Not a verdict for a version 2 miner, which does not read the field.
    #[must_use]
    pub fn bad_configure_conformant(&self) -> bool {
        self.bad_welcome_conformant() && !self.ready_received
    }

    /// Verdict for [`drive_miner_close_after_welcome`]: a coordinator that
    /// disappears mid-session is a failure, and the exit code has to say so.
    ///
    /// The distinction being graded is against exit `0`. `Shutdown` is the
    /// only clean end to a session; a stream that simply stops is a lost
    /// coordinator, and a miner that reports it as success tells its
    /// supervisor nothing went wrong when the session was in fact cut short.
    ///
    /// No `Fatal` is required. The channel the miner would send it on is the
    /// one that just closed, so demanding a `Fatal` here would demand the
    /// impossible.
    #[must_use]
    pub fn close_after_welcome_conformant(&self) -> bool {
        self.handshake_ok && self.exit_code == EXIT_INTERNAL_FATAL && self.results.is_empty()
    }

    /// Verdict for [`drive_miner_close_before_welcome`]: a coordinator that
    /// drops the connection before it ever answers `Hello` is reported as a
    /// rejected session, not as an internal fault and not as success.
    ///
    /// The two close verdicts differ only in the expected code, and that is
    /// the point: the miner has to distinguish "never accepted" from "accepted
    /// then lost", because they send an operator to different places.
    #[must_use]
    pub fn close_before_welcome_conformant(&self) -> bool {
        self.handshake_ok && self.exit_code == EXIT_TOKEN_REJECTED && self.results.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use quip_proto::v1::FamilySupport;

    fn bare_report() -> DriverReport {
        DriverReport {
            lease: None,
            iqm: None,
            calibrate_deadline_ms: None,
            calibrate_dones: vec![],
            handshake_ok: true,
            hello: None,
            ready_received: false,
            job_request_credits: vec![],
            jobs_dispatched: 0,
            results: vec![],
            rejects: vec![],
            statuses: vec![],
            cancel_acked: false,
            ping_acked: false,
            limit_probe_sent: false,
            capabilities_received: None,
            cancelled_watermark: 0,
            fatal: None,
            terminal: Terminal::Open,
            timed_out_phases: vec![],
            exit_code: 0,
            stderr: String::new(),
        }
    }

    fn hello(backend: &str) -> Hello {
        Hello {
            miner_id: "mock-0".into(),
            session_token: "test-token".into(),
            capabilities: Some(caps(backend)),
        }
    }

    /// The driver is a coordinator on both versions: it answers a solver on
    /// its own version, and any other `Hello` on the current one.
    #[test]
    fn welcome_echoes_a_supported_version_and_defaults_to_the_current_one() {
        let welcome_for = |version: Option<u32>| {
            let hello = version.map(|protocol_version| Hello {
                capabilities: Some(Capabilities {
                    protocol_version,
                    ..caps("cpu")
                }),
                ..Default::default()
            });
            let outcome = SessionOutcome {
                hello,
                ..Default::default()
            };
            welcome(&outcome).protocol_version
        };
        for supported in COORDINATOR_PROTOCOL_VERSIONS {
            assert_eq!(welcome_for(Some(supported)), supported);
        }
        assert_eq!(welcome_for(Some(1)), PROTOCOL_VERSION);
        assert_eq!(welcome_for(Some(PROTOCOL_VERSION + 1)), PROTOCOL_VERSION);
        assert_eq!(welcome_for(None), PROTOCOL_VERSION);
    }

    fn caps(backend: &str) -> Capabilities {
        Capabilities {
            backend: quip_protocol::session::backend_from_name(backend).unwrap() as i32,
            algorithm: quip_proto::v1::Algorithm::Sa as i32,
            supported_kinds: vec![JobKind::IsingSample as i32],
            max_nodes: 100,
            max_edges: 200,
            features: vec!["streaming".to_owned()],
            protocol_version: 2,
            stream_width: 1,
            native_topology_hash: None,
            encodings: vec![quip_proto::v1::CoefficientEncoding::I32 as i32],
            generators: vec![],
            max_degree: None,
            max_local_field_milli: None,
            exact_resolution_milli: None,
            solver_id: String::new(),
            generated_families: vec![],
            accepted_families: vec![],
            solve_options: vec![],
        }
    }

    fn status(abandoned: u64) -> MinerStatus {
        MinerStatus {
            miner_id: "mock-0".to_owned(),
            utilization: 0.0,
            jobs_done: 0,
            abandoned_generation: abandoned,
            sampler_stats: HashMap::new(),
            headroom: None,
            limit_reached: false,
        }
    }

    fn limited_status(headroom: Option<f64>, limit_reached: bool) -> MinerStatus {
        MinerStatus {
            headroom,
            limit_reached,
            ..status(0)
        }
    }

    fn limit_reject(reason: RejectReason) -> ObservedReject {
        ObservedReject {
            job_id: LIMIT_JOB_ID.to_vec(),
            reason: reason as i32,
        }
    }

    fn result(job_id: &[u8], reported: i64, rescored: Option<i64>) -> ObservedResult {
        ObservedResult {
            job_id: job_id.to_vec(),
            solution_energies_milli: vec![reported],
            rescored_energies_milli: Some(vec![rescored]),
            meta_present: true,
            meta_sweeps: CONFIGURED_SWEEPS,
        }
    }

    fn full_results() -> Vec<ObservedResult> {
        REQUIRED_RESULTS
            .iter()
            .map(|id| result(id, 500, Some(500)))
            .collect()
    }

    /// A report that passes every axis, to mutate one field at a time from.
    fn conformant_report() -> DriverReport {
        let mut r = bare_report();
        r.hello = Some(hello("mock"));
        r.ready_received = true;
        // Grant of 3, then one refund per dispatched job.
        r.job_request_credits = vec![3, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1];
        r.jobs_dispatched = 12;
        r.results = full_results();
        r.rejects = vec![
            ObservedReject {
                job_id: b"job-bad-h".to_vec(),
                reason: RejectReason::Malformed as i32,
            },
            ObservedReject {
                job_id: b"job-bad-j".to_vec(),
                reason: RejectReason::Malformed as i32,
            },
            ObservedReject {
                job_id: b"job-gate".to_vec(),
                reason: RejectReason::UnsupportedKind as i32,
            },
            ObservedReject {
                job_id: b"job-old".to_vec(),
                reason: RejectReason::Expired as i32,
            },
            // The report advertises no lease, so the driver sent one anyway.
            ObservedReject {
                job_id: LEASE_JOB_ID.to_vec(),
                reason: RejectReason::UnsupportedKind as i32,
            },
            // Nor IQM_SAMPLE, so the driver sent one IQM job anyway.
            ObservedReject {
                job_id: IQM_JOB_ID.to_vec(),
                reason: RejectReason::UnsupportedKind as i32,
            },
        ];
        r.statuses = vec![status(1), status(CANCEL_GENERATION)];
        r.cancel_acked = true;
        r.ping_acked = true;
        r.capabilities_received = Some(caps("mock"));
        r.cancelled_watermark = CANCEL_GENERATION;
        r.terminal = Terminal::Closed;
        r
    }

    /// The ladder rows a version 3 solver that lists no linear schedule owes.
    fn ladder_report() -> DriverReport {
        let mut r = conformant_report();
        let mut hello = hello("mock");
        hello.capabilities.as_mut().unwrap().protocol_version = PROTOCOL_VERSION;
        r.capabilities_received = hello.capabilities.clone();
        r.hello = Some(hello);
        r.results.extend([
            result(LADDER_DEFAULT_JOB_ID, 500, Some(500)),
            result(LADDER_JOB_ID, 500, Some(500)),
        ]);
        r.rejects.extend(
            [
                LADDER_LINEAR_JOB_ID,
                LADDER_BAD_RANGE_JOB_ID,
                LADDER_BAD_SCHEDULE_JOB_ID,
            ]
            .map(|job_id| ObservedReject {
                job_id: job_id.to_vec(),
                reason: RejectReason::Malformed as i32,
            }),
        );
        r.job_request_credits.extend([1; 5]);
        r.jobs_dispatched += 5;
        r
    }

    #[test]
    fn the_beta_ladder_is_graded_in_a_version_three_session_only() {
        // The base report is a version 2 session: no ladder job, and a pass.
        let v2 = conformant_report();
        assert!(!v2.speaks_beta_ladder());
        assert!(
            v2.ladder_conformant() && v2.is_conformant(),
            "{}",
            v2.summary()
        );

        let v3 = ladder_report();
        assert!(v3.speaks_beta_ladder());
        assert!(v3.is_conformant(), "{}", v3.summary());

        // A version 3 solver that ignores the fields answers every job.
        let mut ignores = ladder_report();
        ignores
            .rejects
            .retain(|r| r.job_id != LADDER_BAD_RANGE_JOB_ID);
        assert!(!ignores.ladder_conformant());
        assert!(!ignores.is_conformant());

        // Listing the feature turns the linear reject into a defect.
        let mut lists = ladder_report();
        let caps = lists.hello.as_mut().unwrap().capabilities.as_mut().unwrap();
        caps.features.push(LINEAR_SCHEDULE_FEATURE.to_owned());
        assert!(!lists.ladder_conformant());
        lists.rejects.retain(|r| r.job_id != LADDER_LINEAR_JOB_ID);
        lists
            .results
            .push(result(LADDER_LINEAR_JOB_ID, 500, Some(500)));
        assert!(lists.ladder_conformant());

        // A second grant for the later Configure breaks the ledger.
        let mut regrants = ladder_report();
        regrants.job_request_credits.push(3);
        assert!(!regrants.is_conformant());
    }

    #[test]
    fn a_bad_configure_must_not_reach_ready() {
        let mut r = bare_report();
        r.handshake_ok = true;
        r.exit_code = EXIT_CONFIG_INVALID;
        r.fatal = Some((EXIT_CONFIG_INVALID, "bad range".to_owned()));
        assert!(r.bad_configure_conformant());
        r.ready_received = true;
        assert!(!r.bad_configure_conformant());
    }

    #[test]
    fn headroom_must_stay_within_the_unit_interval() {
        // (label, reported headroom, conformant)
        let rows = [
            ("unset", None, true),
            ("empty", Some(0.0), true),
            ("full", Some(1.0), true),
            ("half", Some(0.5), true),
            ("above one", Some(1.5), false),
            ("below zero", Some(-0.1), false),
            ("not a number", Some(f64::NAN), false),
            ("infinite", Some(f64::INFINITY), false),
        ];
        for (label, headroom, conformant) in rows {
            let mut r = conformant_report();
            r.statuses.push(limited_status(headroom, false));
            assert_eq!(r.headroom_conformant(), conformant, "{label}");
            assert_eq!(r.is_conformant(), conformant, "{label}");
        }
    }

    #[test]
    fn a_limit_reached_solver_must_refuse_the_probe_job_with_overloaded() {
        // (label, probe sent, rejects for the probe job, result for it, conformant)
        let rows = [
            ("no probe sent", false, vec![], false, true),
            (
                "refused with OVERLOADED",
                true,
                vec![limit_reject(RejectReason::Overloaded)],
                false,
                true,
            ),
            ("no reply to the probe job", true, vec![], false, false),
            (
                "refused with another reason",
                true,
                vec![limit_reject(RejectReason::Malformed)],
                false,
                false,
            ),
            ("served the probe job", true, vec![], true, false),
        ];
        for (label, probe_sent, rejects, served, conformant) in rows {
            let mut r = conformant_report();
            r.limit_probe_sent = probe_sent;
            if probe_sent {
                r.statuses.push(limited_status(Some(0.0), true));
                r.jobs_dispatched += 1;
                r.job_request_credits.push(1);
            }
            r.rejects.extend(rejects);
            if served {
                r.results.push(result(LIMIT_JOB_ID, 0, Some(0)));
            }
            assert_eq!(r.limit_conformant(), conformant, "{label}");
            assert_eq!(r.is_conformant(), conformant, "{label}");
        }
    }

    fn lease_report() -> DriverReport {
        let mut r = conformant_report();
        let caps = r.hello.as_mut().unwrap().capabilities.as_mut().unwrap();
        caps.supported_kinds.push(JobKind::IsingGenerate as i32);
        r.capabilities_received = Some(caps.clone());
        // An advertised lease is served, not rejected.
        r.rejects.retain(|reject| reject.job_id != LEASE_JOB_ID);
        r
    }

    #[test]
    fn lease_grading_follows_the_advertisement() {
        let full = LeaseOutcome {
            results: 4,
            results_verified: 4,
            lease_done: Some((4, -1000)),
            credit_refunded: true,
        };
        // (label, whether the report advertises the lease generator, lease outcome,
        // whether the report is conformant)
        let rows = [
            ("an advertised lease without an outcome", true, None, false),
            ("a complete lease", true, Some(full.clone()), true),
            (
                "a lease done for three salts",
                true,
                Some(LeaseOutcome {
                    lease_done: Some((3, -1000)),
                    ..full.clone()
                }),
                false,
            ),
            (
                "three results",
                true,
                Some(LeaseOutcome {
                    results: 3,
                    ..full.clone()
                }),
                false,
            ),
            (
                "three verified results",
                true,
                Some(LeaseOutcome {
                    results_verified: 3,
                    ..full.clone()
                }),
                false,
            ),
            (
                "no lease done",
                true,
                Some(LeaseOutcome {
                    lease_done: None,
                    ..full.clone()
                }),
                false,
            ),
            (
                "no refund",
                true,
                Some(LeaseOutcome {
                    credit_refunded: false,
                    ..full
                }),
                false,
            ),
            (
                "an unadvertised lease rejected as unsupported",
                false,
                None,
                true,
            ),
            (
                "an unadvertised lease with an empty outcome",
                false,
                Some(LeaseOutcome {
                    results: 0,
                    results_verified: 0,
                    lease_done: None,
                    credit_refunded: false,
                }),
                true,
            ),
        ];
        for (label, advertised, lease, conformant) in rows {
            let mut r = if advertised {
                lease_report()
            } else {
                conformant_report()
            };
            r.lease = lease;
            assert_eq!(r.is_conformant(), conformant, "{label}: {r:?}");
        }
    }

    #[test]
    fn an_unadvertised_lease_must_be_rejected_as_unsupported() {
        let mut served = conformant_report();
        served
            .rejects
            .retain(|reject| reject.job_id != LEASE_JOB_ID);
        assert!(!served.lease_conformant(), "no reject: {served:?}");
        assert!(!served.is_conformant());

        let mut wrong = conformant_report();
        for reject in &mut wrong.rejects {
            if reject.job_id == LEASE_JOB_ID {
                reject.reason = RejectReason::Malformed as i32;
            }
        }
        assert!(!wrong.lease_conformant(), "wrong reason: {wrong:?}");

        assert!(conformant_report().lease_conformant());
    }

    #[test]
    fn an_unadvertised_iqm_job_must_be_rejected_as_unsupported() {
        assert!(conformant_report().iqm_conformant());
        assert!(conformant_report().is_conformant());

        let mut served = conformant_report();
        served.rejects.retain(|reject| reject.job_id != IQM_JOB_ID);
        assert!(!served.iqm_conformant(), "no reject: {served:?}");
        assert!(!served.is_conformant());

        let mut wrong = conformant_report();
        for reject in &mut wrong.rejects {
            if reject.job_id == IQM_JOB_ID {
                reject.reason = RejectReason::Malformed as i32;
            }
        }
        assert!(!wrong.iqm_conformant(), "wrong reason: {wrong:?}");
    }

    fn calibrate_done(outcome: CalibrateOutcome, received_unix_ms: u64) -> ObservedCalibrateDone {
        ObservedCalibrateDone {
            outcome: outcome as i32,
            summary: None,
            received_unix_ms,
        }
    }

    #[test]
    fn an_unadvertised_calibrate_is_never_sent_or_answered() {
        assert!(conformant_report().calibrate_conformant());
        assert!(conformant_report().is_conformant());

        let mut unsolicited = conformant_report();
        unsolicited.calibrate_dones = vec![calibrate_done(CalibrateOutcome::Failed, 5)];
        assert!(!unsolicited.calibrate_conformant(), "{unsolicited:?}");
        assert!(!unsolicited.is_conformant());
    }

    #[test]
    fn an_advertised_calibrate_needs_one_answer_on_time() {
        let deadline = 10_000;
        let late = deadline + CALIBRATE_DELIVERY_SLACK_MS + 1;
        // (label, answers, conformant)
        let rows = [
            ("no answer", vec![], false),
            (
                "done early",
                vec![calibrate_done(CalibrateOutcome::Done, 9_000)],
                true,
            ),
            (
                "failed early",
                vec![calibrate_done(CalibrateOutcome::Failed, 9_000)],
                true,
            ),
            (
                "done within the delivery slack",
                vec![calibrate_done(CalibrateOutcome::Done, deadline + 10)],
                true,
            ),
            (
                "done too late",
                vec![calibrate_done(CalibrateOutcome::Done, late)],
                false,
            ),
            (
                "deadline passed at the deadline",
                vec![calibrate_done(
                    CalibrateOutcome::DeadlinePassed,
                    deadline + 5,
                )],
                true,
            ),
            (
                "deadline passed before the deadline",
                vec![calibrate_done(
                    CalibrateOutcome::DeadlinePassed,
                    deadline - 1,
                )],
                false,
            ),
            (
                "deadline passed too late",
                vec![calibrate_done(CalibrateOutcome::DeadlinePassed, late)],
                false,
            ),
            (
                "unspecified outcome",
                vec![calibrate_done(CalibrateOutcome::Unspecified, 9_000)],
                false,
            ),
            (
                "two answers",
                vec![
                    calibrate_done(CalibrateOutcome::Done, 9_000),
                    calibrate_done(CalibrateOutcome::Done, 9_001),
                ],
                false,
            ),
        ];
        for (label, answers, conformant) in rows {
            let mut report = conformant_report();
            if let Some(caps) = report.hello.as_mut().and_then(|h| h.capabilities.as_mut()) {
                caps.features.push(CALIBRATE_FEATURE.to_owned());
            }
            report.calibrate_deadline_ms = Some(deadline);
            report.calibrate_dones = answers;
            assert_eq!(report.calibrate_conformant(), conformant, "{label}");
        }

        let mut unsent = conformant_report();
        if let Some(caps) = unsent.hello.as_mut().and_then(|h| h.capabilities.as_mut()) {
            caps.features.push(CALIBRATE_FEATURE.to_owned());
        }
        assert!(!unsent.calibrate_conformant(), "advertised but never sent");
    }

    /// The `Result` a correct IQM solver returns: every variable at its
    /// bound, with the consensus energy.
    fn iqm_result() -> quip_proto::v1::Result {
        let values = iqm_problem().upper_bounds;
        quip_proto::v1::Result {
            job_id: IQM_JOB_ID.to_vec(),
            solutions: vec![quip_proto::v1::Solution {
                energy_milli: iqm_score(&values).unwrap(),
                spins: vec![],
                values,
            }],
            meta: Some(quip_proto::v1::SamplerMeta::default()),
            ..Default::default()
        }
    }

    /// A conformant report from a miner that advertises `IQM_SAMPLE`, before
    /// its IQM `Result` is folded in.
    fn iqm_report() -> DriverReport {
        let mut r = conformant_report();
        r.rejects.retain(|reject| reject.job_id != IQM_JOB_ID);
        let caps = r.hello.as_mut().unwrap().capabilities.as_mut().unwrap();
        caps.supported_kinds.push(JobKind::IqmSample as i32);
        r.capabilities_received = Some(caps.clone());
        r
    }

    #[test]
    fn an_advertised_iqm_job_needs_values_within_bounds_and_their_energy() {
        type Edit = fn(&mut quip_proto::v1::Result);
        let rows: [(&str, Edit, bool); 6] = [
            ("correct", |_| {}, true),
            (
                "energy off by one",
                |r| {
                    if let Some(s) = r.solutions.first_mut() {
                        s.energy_milli += 1;
                    }
                },
                false,
            ),
            (
                "a value above its bound",
                |r| {
                    if let Some(s) = r.solutions.first_mut() {
                        if let Some(x) = s.values.first_mut() {
                            *x += 1;
                        }
                    }
                },
                false,
            ),
            (
                "one value short",
                |r| {
                    if let Some(s) = r.solutions.first_mut() {
                        let _ = s.values.pop();
                    }
                },
                false,
            ),
            ("no solutions", |r| r.solutions.clear(), false),
            ("no meta", |r| r.meta = None, false),
        ];
        for (label, edit, ok) in rows {
            let mut outcome = SessionOutcome {
                iqm: Some(IqmOutcome::default()),
                ..SessionOutcome::default()
            };
            let mut result = iqm_result();
            edit(&mut result);
            fold(&mut outcome, miner_msg::Msg::Result(result));
            assert!(outcome.results.is_empty(), "{label}: graded apart");
            let mut report = iqm_report();
            report.iqm = outcome.iqm;
            assert_eq!(report.iqm_conformant(), ok, "{label}: {:?}", report.iqm);
            assert_eq!(report.is_conformant(), ok, "{label}");
        }

        // An advertised kind must not be refused.
        let mut refused = iqm_report();
        refused.iqm = Some(IqmOutcome::default());
        refused.rejects.push(ObservedReject {
            job_id: IQM_JOB_ID.to_vec(),
            reason: RejectReason::UnsupportedKind as i32,
        });
        assert!(!refused.iqm_conformant());
    }

    fn lease_result(index: u64) -> quip_proto::v1::Result {
        let generator = lease_generator();
        let spec = quip_protocol::lease::LeaseSpec::from_proto(&generator).unwrap();
        let topology = TopologyView::from_proto(&lease_topology()).unwrap();
        let nonce = spec.nonce(index).unwrap();
        let (h, j) = topology.draw(nonce).unwrap();
        let spins = vec![1; topology.num_nodes];
        quip_proto::v1::Result {
            job_id: LEASE_JOB_ID.to_vec(),
            salt: spec.salt(index).unwrap().to_vec(),
            nonce: nonce.to_vec(),
            solutions: vec![quip_proto::v1::Solution {
                spins: encode_spins_packed(&spins),
                energy_milli: quip_protocol::scoring::energy_from_milli(
                    &spins,
                    &h,
                    &j,
                    &topology.edges,
                ),
                values: vec![],
            }],
            ..Default::default()
        }
    }

    #[test]
    fn lease_fold_verifies_distinct_salts_and_refund_order() {
        let mut o = SessionOutcome {
            lease: Some(LeaseOutcome::default()),
            ..Default::default()
        };
        // These credits belong to the earlier plain jobs, not the lease completion.
        fold(
            &mut o,
            miner_msg::Msg::JobRequest(quip_proto::v1::JobRequest { credits: 1 }),
        );
        assert!(!o.lease.as_ref().unwrap().credit_refunded);
        for index in 0..4 {
            fold(&mut o, miner_msg::Msg::Result(lease_result(index)));
        }
        assert!(o.results.is_empty());
        assert_eq!(o.lease.as_ref().unwrap().results_verified, 4);
        fold(
            &mut o,
            miner_msg::Msg::LeaseDone(quip_proto::v1::LeaseDone {
                job_id: LEASE_JOB_ID.to_vec(),
                salts_done: 4,
                best_energy_milli: -1000,
            }),
        );
        assert!(!o.lease.as_ref().unwrap().credit_refunded);
        fold(
            &mut o,
            miner_msg::Msg::JobRequest(quip_proto::v1::JobRequest { credits: 1 }),
        );
        assert!(o.lease.as_ref().unwrap().credit_refunded);
        let mut r = lease_report();
        r.lease = o.lease;
        assert!(r.is_conformant());
    }

    /// The folds that route lease results. See `fold_routes_lease_traffic`.
    fn fold_result_rows() -> [FoldRow; 4] {
        let result_at = |index| miner_msg::Msg::Result(lease_result(index));
        let mut wrong_job = lease_result(0);
        wrong_job.job_id = b"wrong-lease".to_vec();
        let mut bad_nonce = lease_result(1);
        bad_nonce.nonce = vec![0; 32];
        let mut bad_energy = lease_result(2);
        if let Some(solution) = bad_energy.solutions.first_mut() {
            solution.energy_milli += 1;
        }
        [
            (
                "duplicate salts and bad proofs",
                Some(LeaseOutcome::default()),
                vec![
                    result_at(0),
                    result_at(0),
                    miner_msg::Msg::Result(bad_nonce),
                    miner_msg::Msg::Result(bad_energy),
                ],
                Some(4),
                Some(1),
                None,
                None,
                false,
            ),
            (
                "a result after completion",
                Some(done_lease()),
                vec![result_at(0)],
                Some(1),
                Some(0),
                None,
                None,
                true,
            ),
            (
                "a wrong job id during an active lease",
                Some(LeaseOutcome::default()),
                vec![miner_msg::Msg::Result(wrong_job)],
                Some(0),
                None,
                Some(1),
                None,
                true,
            ),
            (
                "an unsolicited lease result",
                None,
                vec![result_at(0)],
                None,
                None,
                Some(1),
                None,
                true,
            ),
        ]
    }

    /// A lease that has its `LeaseDone` and no refund yet.
    fn done_lease() -> LeaseOutcome {
        LeaseOutcome {
            lease_done: Some((4, -1000)),
            ..Default::default()
        }
    }

    /// The folds of one, two, and three refunds after the `LeaseDone`. Only the first
    /// refund counts.
    fn fold_refund_rows() -> [FoldRow; 3] {
        let request = || miner_msg::Msg::JobRequest(quip_proto::v1::JobRequest { credits: 1 });
        [
            (
                "the first refund",
                Some(done_lease()),
                vec![request()],
                None,
                None,
                None,
                Some(true),
                false,
            ),
            (
                "a second refund",
                Some(done_lease()),
                vec![request(), request()],
                None,
                None,
                None,
                Some(false),
                false,
            ),
            (
                "a third refund",
                Some(done_lease()),
                vec![request(), request(), request()],
                None,
                None,
                None,
                Some(false),
                false,
            ),
        ]
    }

    #[test]
    fn fold_routes_lease_traffic() {
        // Each row has the label, the lease at the start, the messages, the lease
        // results, the verified lease results, the plain results, whether the credit
        // is refunded, and whether the report that holds the outcome fails. `None`
        // means the original test did not check it.
        let rows = fold_result_rows().into_iter().chain(fold_refund_rows());
        for (label, lease, messages, results, verified, plain, refunded, report_fails) in rows {
            let had_lease = lease.is_some();
            let mut o = SessionOutcome {
                lease,
                ..Default::default()
            };
            for message in messages {
                fold(&mut o, message);
            }
            let lease_checked = results.is_some() || verified.is_some() || refunded.is_some();
            assert!(
                !lease_checked || o.lease.is_some(),
                "{label}: lease missing"
            );
            let outcome = o.lease.as_ref();
            if let Some(results) = results {
                assert_eq!(
                    outcome.map(|l| l.results),
                    Some(results),
                    "{label}: lease results"
                );
            }
            if let Some(verified) = verified {
                assert_eq!(
                    outcome.map(|l| l.results_verified),
                    Some(verified),
                    "{label}: verified results"
                );
            }
            if let Some(plain) = plain {
                assert_eq!(o.results.len(), plain, "{label}: plain results");
            }
            if let Some(refunded) = refunded {
                assert_eq!(
                    outcome.map(|l| l.credit_refunded),
                    Some(refunded),
                    "{label}: credit refunded"
                );
            }
            if report_fails {
                let mut r = if had_lease {
                    lease_report()
                } else {
                    conformant_report()
                };
                r.lease = o.lease;
                r.results.extend(o.results);
                assert!(!r.is_conformant(), "{label}: {r:?}");
            }
        }
    }

    type FoldRow = (
        &'static str,
        Option<LeaseOutcome>,
        Vec<miner_msg::Msg>,
        Option<u32>,
        Option<u32>,
        Option<usize>,
        Option<bool>,
        bool,
    );

    struct LeaseTrafficCoordinator(Mutex<Option<oneshot::Sender<SessionOutcome>>>);
    #[tonic::async_trait]
    impl MinerService for LeaseTrafficCoordinator {
        type SessionStream = ReceiverStream<Result<CoordMsg, Status>>;
        async fn session(
            &self,
            request: Request<Streaming<MinerMsg>>,
        ) -> Result<Response<Self::SessionStream>, Status> {
            let sender = self.0.lock().await.take().unwrap();
            let (tx, rx) = mpsc::channel(8);
            let mut inbound = request.into_inner();
            let _task = tokio::spawn(async move {
                let mut outcome = SessionOutcome::default();
                run_lease(&tx, &mut inbound, &mut outcome, Duration::from_millis(200)).await;
                let _ = sender.send(outcome);
            });
            Ok(Response::new(ReceiverStream::new(rx)))
        }
    }

    #[tokio::test]
    async fn lease_collection_timeout_bounds_continuous_traffic() {
        use quip_proto::v1::miner_service_client::MinerServiceClient;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (done, outcome) = oneshot::channel();
        let server = tokio::spawn(
            Server::builder()
                .add_service(MinerServiceServer::new(LeaseTrafficCoordinator(
                    Mutex::new(Some(done)),
                )))
                .serve_with_incoming(tokio_stream::wrappers::TcpListenerStream::new(listener)),
        );
        let mut client = MinerServiceClient::connect(format!("http://{address}"))
            .await
            .unwrap();
        let (tx, rx) = mpsc::channel(8);
        let mut inbound = client
            .session(ReceiverStream::new(rx))
            .await
            .unwrap()
            .into_inner();
        for _ in 0..3 {
            assert!(inbound.message().await.unwrap().is_some());
        }
        let traffic = tokio::spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_millis(10));
            loop {
                let _ = tick.tick().await;
                if tx
                    .send(MinerMsg {
                        msg: Some(miner_msg::Msg::Status(MinerStatus::default())),
                    })
                    .await
                    .is_err()
                {
                    break;
                }
            }
        });
        let result = tokio::time::timeout(Duration::from_secs(2), outcome).await;
        traffic.abort();
        server.abort();
        let outcome = result
            .expect("continuous traffic must not renew the collection budget")
            .unwrap();
        assert_eq!(outcome.timed_out_phases, vec!["salt-lease"]);
        assert!(!outcome.statuses.is_empty());
    }

    /// A unique path under `/tmp`, short enough for a Unix socket.
    fn scratch_path(tag: &str) -> String {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        format!("/tmp/quip-conformance-{tag}-{}-{nanos}", std::process::id())
    }

    /// Owns the stderr wrapper's directory. On drop, including after a failed
    /// assertion, it kills the wrapper's background sleeper and removes the
    /// directory.
    struct WrapperFixture(std::path::PathBuf);
    impl Drop for WrapperFixture {
        fn drop(&mut self) {
            if let Ok(pid) = std::fs::read_to_string(self.0.join("miner-wrapper.pid")) {
                let _ = std::process::Command::new("kill")
                    .arg("-9")
                    .arg(pid.trim())
                    .status();
            }
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// Spawn the freshly written wrapper until one exec succeeds. A sibling
    /// test that forks while the wrapper is open for writing holds the write
    /// descriptor until its own exec, and exec meanwhile fails with
    /// `ExecutableFileBusy`. Once one exec succeeds no writer is left, so the
    /// driver's spawn cannot hit it.
    async fn wait_until_executable(wrapper: &std::path::Path) {
        for _ in 0..20 {
            match std::process::Command::new(wrapper).arg("--probe").status() {
                Ok(status) => {
                    assert!(status.success(), "wrapper probe failed: {status}");
                    return;
                }
                Err(error) if error.kind() == std::io::ErrorKind::ExecutableFileBusy => {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
                Err(error) => panic!("probe wrapper: {error}"),
            }
        }
        panic!("the wrapper stayed busy after 20 attempts");
    }

    #[tokio::test]
    async fn stderr_capture_preserves_partial_output_when_a_descendant_holds_the_pipe_open() {
        use std::os::unix::fs::PermissionsExt as _;

        let base = scratch_path("stderr");
        let dir = std::path::PathBuf::from(format!("{base}-wrapper"));
        std::fs::create_dir_all(&dir).expect("create wrapper directory");
        let fixture = WrapperFixture(dir);
        let wrapper = fixture.0.join("miner-wrapper");
        // The background sleep inherits stderr and holds the pipe open after
        // the wrapper exits. Its pid lets the fixture kill it afterwards.
        let script = "#!/bin/sh\n[ \"$1\" = --probe ] && exit 0\nsleep 30 &\necho $! > \"$0.pid\"\nprintf '%s\\n' 'known wrapper diagnostic' >&2\n";
        std::fs::write(&wrapper, script).expect("write miner wrapper");
        let mut permissions = std::fs::metadata(&wrapper)
            .expect("read wrapper metadata")
            .permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&wrapper, permissions).expect("make wrapper executable");
        wait_until_executable(&wrapper).await;

        let (_, _, stderr) = run_miner(
            &wrapper.to_string_lossy(),
            &[],
            &format!("unix://{base}.sock"),
            ScriptKind::Full.into_script(),
            PHASE_TIMEOUT,
            Duration::from_millis(300),
        )
        .await;

        assert!(stderr.contains("known wrapper diagnostic"), "{stderr}");
        assert!(
            stderr.contains(
                "[stderr capture incomplete: the pipe stayed open after the miner exited]"
            ),
            "{stderr}"
        );
    }

    #[tokio::test]
    async fn a_miner_that_exits_without_connecting_gets_the_default_outcome_at_once() {
        let socket = format!("unix://{}.sock", scratch_path("never-connects"));
        let start = std::time::Instant::now();
        let (outcome, exit_code, _) = run_miner(
            "/bin/true",
            &[],
            &socket,
            ScriptKind::Full.into_script(),
            PHASE_TIMEOUT,
            Duration::from_millis(300),
        )
        .await;
        assert!(
            start.elapsed() < OUTCOME_TIMEOUT / 2,
            "{:?}",
            start.elapsed()
        );
        assert_eq!(exit_code, 0);
        assert!(!outcome.connected);
        assert!(!outcome.handshake_ok);
        assert!(outcome.hello.is_none());
        assert_eq!(outcome.terminal, Terminal::default());
    }

    #[tokio::test]
    async fn a_connection_counts_as_accepted_before_any_session_handler_runs() {
        let path = format!("{}.sock", scratch_path("accepted"));
        let accepted = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let mut incoming = track_accepts(
            UnixListenerStream::new(UnixListener::bind(&path).unwrap()),
            std::sync::Arc::clone(&accepted),
        );
        // A client that connects and leaves before sending any request: no
        // server, and so no session handler, ever sees it.
        drop(tokio::net::UnixStream::connect(&path).await.unwrap());
        assert!(!accepted.load(std::sync::atomic::Ordering::SeqCst));
        assert!(tokio_stream::StreamExt::next(&mut incoming)
            .await
            .unwrap()
            .is_ok());
        assert!(accepted.load(std::sync::atomic::Ordering::SeqCst));
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn under_asserted_report_is_not_conformant() {
        // Regression: handshake+exit alone used to green-light non-conformant miners.
        let mut r = bare_report();
        r.handshake_ok = true;
        r.exit_code = 0;
        assert!(
            !r.is_conformant(),
            "Ready / JobRequest / per-job rejects / Cancel ack are required"
        );
    }

    #[test]
    fn per_job_id_reject_binding() {
        let mut r = bare_report();
        r.rejects.push(ObservedReject {
            job_id: b"job-bad-h".to_vec(),
            reason: RejectReason::Malformed as i32,
        });
        assert!(r.has_reject(b"job-bad-h", RejectReason::Malformed));
        assert!(!r.has_reject(b"job-old", RejectReason::Malformed));
        assert!(!r.has_reject(b"job-bad-h", RejectReason::Expired));
    }

    #[test]
    fn results_require_solutions_and_meta() {
        let mut r = bare_report();
        r.results = full_results();
        assert!(
            r.results_conformant(),
            "results with energy+meta must pass: {:?}",
            r.results
        );

        // Empty solutions on one Result -> fails, even though meta is present.
        let mut empty_solutions = full_results();
        #[expect(
            clippy::indexing_slicing,
            reason = "full_results always has REQUIRED_RESULTS.len() entries; index 0 is in bounds"
        )]
        {
            empty_solutions[0].solution_energies_milli.clear();
            empty_solutions[0].rescored_energies_milli = Some(vec![]);
        }
        let mut r_empty = bare_report();
        r_empty.results = empty_solutions;
        assert!(
            !r_empty.results_conformant(),
            "empty solutions must fail conformance"
        );

        // Missing meta on one Result -> fails, even though solutions are present.
        let mut missing_meta = full_results();
        #[expect(
            clippy::indexing_slicing,
            reason = "full_results always has REQUIRED_RESULTS.len() entries; index 1 is in bounds"
        )]
        {
            missing_meta[1].meta_present = false;
        }
        let mut r_meta = bare_report();
        r_meta.results = missing_meta;
        assert!(
            !r_meta.results_conformant(),
            "missing SamplerMeta must fail conformance"
        );

        // The documented failing example: no solutions and no meta at all.
        let mut r_bare_result = bare_report();
        r_bare_result.results = vec![ObservedResult {
            job_id: b"job-1".to_vec(),
            solution_energies_milli: vec![],
            rescored_energies_milli: None,
            meta_present: false,
            meta_sweeps: 0,
        }];
        assert!(!r_bare_result.results_conformant());
    }

    #[test]
    fn each_single_field_defect_fails_conformance() {
        type Damage = fn(&mut DriverReport);
        type Verdict = fn(&DriverReport) -> bool;
        // (label, defect, a verdict that must fail too, text the report must hold)
        let rows: [(&str, Damage, Option<Verdict>, Option<&str>); 9] = [
            (
                "a missing required result",
                |r| {
                    r.results.retain(|x| x.job_id != b"job-sparse");
                },
                None,
                None,
            ),
            // A Result for the stale post-cancel job is exactly what the
            // cancellation phase forbids.
            (
                "an unexpected result",
                |r| {
                    r.results.push(result(b"job-stale", 500, Some(500)));
                },
                Some(DriverReport::results_conformant),
                None,
            ),
            // Same spins, a different claimed energy: the whole point of the gate.
            (
                "a misreported energy",
                |r| {
                    if let Some(first) = r.results.first_mut() {
                        first.solution_energies_milli = vec![-9_000];
                    }
                },
                Some(DriverReport::energies_rescore_clean),
                None,
            ),
            // The SDK default of 64 sweeps, not the configured 512.
            (
                "ignoring backend_toml",
                |r| {
                    if let Some(first) = r.results.first_mut() {
                        first.meta_sweeps = 64;
                    }
                },
                Some(DriverReport::sweeps_honoured),
                None,
            ),
            ("an unanswered ping", |r| r.ping_acked = false, None, None),
            (
                "an open terminal",
                |r| r.terminal = Terminal::Open,
                None,
                None,
            ),
            (
                "an empty-message terminal",
                |r| {
                    r.terminal = Terminal::EmptyMessage;
                },
                None,
                None,
            ),
            (
                "a transport terminal",
                |r| {
                    r.terminal = Terminal::Transport("Cancelled: peer went away".to_owned());
                },
                None,
                None,
            ),
            (
                "a timed-out phase",
                |r| {
                    r.timed_out_phases = vec!["ping->status".to_owned()];
                },
                None,
                Some("ping->status"),
            ),
        ];
        for (label, defect, verdict, text) in rows {
            let mut r = conformant_report();
            defect(&mut r);
            assert!(!r.is_conformant(), "{label}: {r:?}");
            if let Some(verdict) = verdict {
                assert!(!verdict(&r), "{label}: the sub-verdict still passes");
            }
            if let Some(text) = text {
                assert!(format!("{r:?}").contains(text), "{label}: not named");
            }
        }
    }

    #[test]
    fn undecodable_spins_fail() {
        let mut r = conformant_report();
        #[expect(
            clippy::indexing_slicing,
            reason = "conformant_report always has REQUIRED_RESULTS.len() results"
        )]
        {
            r.results[0].rescored_energies_milli = Some(vec![None]);
        }
        assert!(
            !r.energies_rescore_clean(),
            "spins that do not decode cannot be accepted"
        );
    }

    #[test]
    fn a_result_the_driver_cannot_score_is_not_graded() {
        // No problem on file -> no re-score claim either way.
        let mut r = bare_report();
        r.results = vec![ObservedResult {
            job_id: b"job-1".to_vec(),
            solution_energies_milli: vec![123],
            rescored_energies_milli: None,
            meta_present: true,
            meta_sweeps: CONFIGURED_SWEEPS,
        }];
        assert!(r.energies_rescore_clean());
    }

    #[test]
    fn gibbs_sweep_echo_must_be_doubled() {
        // SPEC.md: the pin is a budget, and a gibbs solver runs, and reports,
        // twice it. The driver must expect the doubled echo rather than fail the
        // solver for following the spec.
        let mut r = conformant_report();
        if let Some(h) = r.hello.as_mut() {
            h.capabilities.as_mut().unwrap().algorithm = quip_proto::v1::Algorithm::Gibbs as i32;
        }
        if let Some(c) = r.capabilities_received.as_mut() {
            c.algorithm = quip_proto::v1::Algorithm::Gibbs as i32;
        }
        // The un-doubled echo means the solver skipped its own 2x rule.
        assert!(!r.sweeps_honoured(), "the raw budget: {r:?}");
        for result in &mut r.results {
            result.meta_sweeps = CONFIGURED_SWEEPS * GIBBS_SWEEP_MULTIPLIER;
        }
        assert!(r.is_conformant(), "the doubled budget: {r:?}");
    }

    #[test]
    fn capabilities_conformance_follows_the_mutations() {
        type Edit = fn(&mut DriverReport);
        fn list() -> Vec<FamilySupport> {
            vec![FamilySupport {
                family_id: "quip/x".into(),
                revisions: vec![1],
                params_digests: vec![],
            }]
        }
        // (label, edit of the conformant report, whether the capabilities are conformant)
        let rows: [(&str, Edit, bool); 9] = [
            (
                "a solver id that differs",
                |r| {
                    if let Some(c) = r.capabilities_received.as_mut() {
                        c.solver_id = "abc".into();
                    }
                },
                false,
            ),
            (
                "a solver id that agrees",
                |r| {
                    if let Some(c) = r.capabilities_received.as_mut() {
                        c.solver_id = "abc".into();
                    }
                    if let Some(c) = r.hello.as_mut().and_then(|h| h.capabilities.as_mut()) {
                        c.solver_id = "abc".into();
                    }
                },
                true,
            ),
            (
                "generated families that differ",
                |r| {
                    if let Some(c) = r.capabilities_received.as_mut() {
                        c.generated_families = list();
                    }
                },
                false,
            ),
            (
                "generated families that agree",
                |r| {
                    if let Some(c) = r.capabilities_received.as_mut() {
                        c.generated_families = list();
                    }
                    if let Some(c) = r.hello.as_mut().and_then(|h| h.capabilities.as_mut()) {
                        c.generated_families = list();
                    }
                },
                true,
            ),
            (
                "accepted families that differ",
                |r| {
                    if let Some(c) = r.capabilities_received.as_mut() {
                        c.accepted_families = list();
                    }
                },
                false,
            ),
            (
                "accepted families that agree",
                |r| {
                    if let Some(c) = r.capabilities_received.as_mut() {
                        c.accepted_families = list();
                    }
                    if let Some(c) = r.hello.as_mut().and_then(|h| h.capabilities.as_mut()) {
                        c.accepted_families = list();
                    }
                },
                true,
            ),
            // Capabilities.backend must agree with Hello.backend.
            (
                "a backend that differs from the Hello",
                |r| {
                    r.capabilities_received = Some(caps("cuda"));
                },
                false,
            ),
            // GetCapabilities must be answered.
            (
                "no capabilities answer",
                |r| {
                    r.capabilities_received = None;
                },
                false,
            ),
            ("no Hello", |r| r.hello = None, false),
        ];
        for (label, edit, conformant) in rows {
            let mut r = conformant_report();
            edit(&mut r);
            assert_eq!(r.capabilities_conformant(), conformant, "{label}: {r:?}");
        }
    }

    #[test]
    fn cancellation_must_be_honoured() {
        // A Reject for a cancelled job: cancelled work is reported through
        // Status, never as a rejection.
        let mut rejected = conformant_report();
        rejected.rejects.push(ObservedReject {
            job_id: b"job-stale".to_vec(),
            reason: RejectReason::Malformed as i32,
        });
        assert!(!rejected.live_cancel_conformant());

        // Status never carried the cancelled watermark.
        let mut no_watermark = conformant_report();
        no_watermark.statuses = vec![status(1)];
        assert!(
            !no_watermark.live_cancel_conformant(),
            "Status.abandoned_generation must carry the cancelled watermark"
        );
    }

    #[test]
    fn the_credit_ledger_must_balance() {
        let mut leaked = conformant_report();
        let _ = leaked.job_request_credits.pop(); // one job never refunded
        assert!(
            !leaked.credit_ledger_balanced(),
            "a dropped refund leaks a coordinator slot"
        );
        assert!(!leaked.is_conformant(), "{leaked:?}");

        let mut doubled = conformant_report();
        doubled.job_request_credits.push(1); // one refund too many
        assert!(
            !doubled.credit_ledger_balanced(),
            "an extra refund inflates the pool"
        );
    }

    #[test]
    fn close_verdicts_follow_the_exit_code() {
        // The whole value of the pair is that the miner tells the two close points
        // apart: "never accepted" and "accepted then lost" send an operator to
        // different places, so each verdict must reject the other's code.
        type Edit = fn(&mut DriverReport);
        assert_ne!(EXIT_INTERNAL_FATAL, EXIT_TOKEN_REJECTED);
        // (label, edit of the bare report, whether the close-after-welcome verdict
        // passes, whether the close-before-welcome verdict passes)
        let rows: [(&str, Edit, bool, bool); 5] = [
            // Exit 0 is the failure these two verdicts exist to catch: `Shutdown`
            // is the only clean end, so a stream that just stops must not report
            // success.
            ("a clean exit", |r| r.exit_code = 0, false, false),
            (
                "the exit code of a lost session",
                |r| r.exit_code = EXIT_INTERNAL_FATAL,
                true,
                false,
            ),
            (
                "the exit code of a rejected token",
                |r| r.exit_code = EXIT_TOKEN_REJECTED,
                false,
                true,
            ),
            // The right exit code for the wrong reason is not conformance.
            (
                "no handshake",
                |r| {
                    r.handshake_ok = false;
                    r.exit_code = EXIT_INTERNAL_FATAL;
                },
                false,
                false,
            ),
            // No job was ever dispatched, so no result can be legitimate.
            (
                "a result",
                |r| {
                    r.exit_code = EXIT_INTERNAL_FATAL;
                    r.results.push(ObservedResult {
                        job_id: b"job-1".to_vec(),
                        solution_energies_milli: vec![0],
                        rescored_energies_milli: None,
                        meta_present: false,
                        meta_sweeps: 0,
                    });
                },
                false,
                false,
            ),
        ];
        for (label, edit, after, before) in rows {
            let mut r = bare_report();
            edit(&mut r);
            assert_eq!(
                r.close_after_welcome_conformant(),
                after,
                "{label}: after the welcome"
            );
            assert_eq!(
                r.close_before_welcome_conformant(),
                before,
                "{label}: before the welcome"
            );
        }
    }

    #[test]
    fn bad_welcome_requires_fatal_before_the_exit_code() {
        let mut silent = bare_report();
        silent.exit_code = EXIT_CONFIG_INVALID;
        assert!(
            !silent.bad_welcome_conformant(),
            "exit 64 without a Fatal is an unexplained disconnect"
        );

        let mut spoken = bare_report();
        spoken.exit_code = EXIT_CONFIG_INVALID;
        spoken.fatal = Some((
            EXIT_CONFIG_INVALID,
            "unsupported protocol version".to_owned(),
        ));
        assert!(spoken.bad_welcome_conformant(), "{spoken:?}");

        // A Fatal whose code disagrees with the process exit is still wrong.
        let mut mismatched = bare_report();
        mismatched.exit_code = EXIT_CONFIG_INVALID;
        mismatched.fatal = Some((70, "internal".to_owned()));
        assert!(!mismatched.bad_welcome_conformant());
    }
}
