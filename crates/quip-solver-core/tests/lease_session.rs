//! Lease protocol tests against a real session and deterministic sampler.
mod common;

use common::example_bin;
use quip_proto::v1::{
    self as wire, coord_msg, miner_msg,
    miner_service_server::{MinerService, MinerServiceServer},
};
use quip_protocol::session::PROTOCOL_VERSION;
use quip_protocol::{
    lease::{verify_lease_result, LeaseSpec, TopologyView},
    target::Target,
};
use std::{
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, Instant},
};
use tokio::sync::{mpsc, Mutex};
use tokio_stream::wrappers::{ReceiverStream, UnixListenerStream};
use tonic::{Request, Response, Status, Streaming};

type Link = (
    Streaming<wire::MinerMsg>,
    mpsc::Sender<Result<wire::CoordMsg, Status>>,
);

struct Coordinator(Mutex<Option<tokio::sync::oneshot::Sender<Link>>>);
#[tonic::async_trait]
#[expect(
    clippy::unwrap_used,
    reason = "test coordinator accepts exactly one connection"
)]
impl MinerService for Coordinator {
    type SessionStream = ReceiverStream<Result<wire::CoordMsg, Status>>;
    async fn session(
        &self,
        req: Request<Streaming<wire::MinerMsg>>,
    ) -> Result<Response<Self::SessionStream>, Status> {
        let (tx, rx) = mpsc::channel(32);
        self.0
            .lock()
            .await
            .take()
            .unwrap()
            .send((req.into_inner(), tx))
            .map_err(|_| Status::internal("test ended"))?;
        Ok(Response::new(ReceiverStream::new(rx)))
    }
}
struct Session {
    inbound: Streaming<wire::MinerMsg>,
    tx: mpsc::Sender<Result<wire::CoordMsg, Status>>,
    child: tokio::process::Child,
    server: tokio::task::JoinHandle<Result<(), tonic::transport::Error>>,
    dir: std::path::PathBuf,
    gate: std::sync::Arc<tokio::net::UnixListener>,
    logs: std::sync::Arc<(std::sync::Mutex<Vec<String>>, tokio::sync::Notify)>,
    /// `Capabilities.native_topology_hash` of the Hello.
    native_hash: Option<Vec<u8>>,
}

#[expect(
    clippy::unwrap_used,
    reason = "the stderr reader stops if the test log buffer is poisoned"
)]
fn capture_stderr(
    child: &mut tokio::process::Child,
) -> std::sync::Arc<(std::sync::Mutex<Vec<String>>, tokio::sync::Notify)> {
    let logs = std::sync::Arc::new((
        std::sync::Mutex::new(Vec::new()),
        tokio::sync::Notify::new(),
    ));
    if let Some(pipe) = child.stderr.take() {
        let logs = std::sync::Arc::clone(&logs);
        drop(tokio::spawn(async move {
            use tokio::io::AsyncBufReadExt as _;
            let mut lines = tokio::io::BufReader::new(pipe).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                logs.0.lock().unwrap().push(line);
                logs.1.notify_waiters();
            }
        }));
    }
    logs
}

#[expect(
    clippy::print_stderr,
    reason = "show captured child logs when a lease test fails"
)]
impl Drop for Session {
    fn drop(&mut self) {
        if std::thread::panicking() {
            if let Ok(lines) = self.logs.0.lock() {
                eprintln!("miner stderr:\n{}", lines.join("\n"));
            }
        }
        self.server.abort();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}
#[expect(
    clippy::unwrap_used,
    clippy::panic,
    reason = "fixture failures must fail the session test immediately"
)]
impl Session {
    async fn start(zero: bool) -> Self {
        Self::start_with_gate(zero, false).await
    }
    async fn start_with_gate(zero: bool, gated: bool) -> Self {
        Self::start_mode(zero, gated, None).await
    }
    async fn start_mode(zero: bool, gated: bool, mode: Option<&str>) -> Self {
        Self::start_full(zero, gated, mode, None).await
    }
    /// The default binary with a mock device whose working graph is `native`.
    async fn start_native(native: &str) -> Self {
        Self::start_full(false, false, None, Some(native)).await
    }
    async fn start_full(zero: bool, gated: bool, mode: Option<&str>, native: Option<&str>) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let bin = default_binary();
        let dir = std::path::PathBuf::from(format!(
            "target/t7-tmp/{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let gate_path = dir.join("g");
        let gate = std::sync::Arc::new(tokio::net::UnixListener::bind(&gate_path).unwrap());
        let socket = dir.join("s");
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let (link_tx, link_rx) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(
            tonic::transport::Server::builder()
                .add_service(MinerServiceServer::new(Coordinator(Mutex::new(Some(
                    link_tx,
                )))))
                .serve_with_incoming(UnixListenerStream::new(listener)),
        );
        let local = mode.map(|mode| {
            if mode == "wide" {
                example_bin("mock_sampler_lease_wide")
            } else {
                local_binary()
            }
        });
        let mut command = tokio::process::Command::new(local.as_ref().unwrap_or(&bin));
        let _ = command.stderr(std::process::Stdio::piped());
        if let Some(mode) = mode.filter(|m| *m != "wide") {
            let _ = command.args(["--mode", mode]);
        }
        let _ = command
            .args([
                "--quip-coordinator",
                &format!("unix://{}", socket.display()),
                "--log-level",
                "error",
            ])
            .env("QUIP_SESSION_TOKEN", "test")
            .kill_on_drop(true);
        if zero {
            let _ = command.arg("--zero");
        }
        if gated {
            let _ = command.arg("--gate").arg(gate_path);
        }
        if let Some(native) = native {
            let _ = command.args(["--native", native]);
        }
        let mut child = command.spawn().unwrap();
        let logs = capture_stderr(&mut child);
        let (inbound, tx) = tokio::time::timeout(Duration::from_secs(30), link_rx)
            .await
            .unwrap()
            .unwrap();
        let mut s = Self {
            inbound,
            tx,
            child,
            server,
            dir,
            gate,
            logs,
            native_hash: None,
        };
        let miner_msg::Msg::Hello(hello) = s.recv().await else {
            panic!("expected Hello")
        };
        let caps = hello.capabilities.unwrap();
        s.native_hash.clone_from(&caps.native_topology_hash);
        assert_eq!(caps.protocol_version, PROTOCOL_VERSION);
        assert!(caps
            .supported_kinds
            .contains(&(wire::JobKind::IsingGenerate as i32)));
        if gated {
            assert_eq!(caps.stream_width, if mode == Some("wide") { 2 } else { 1 });
        }
        // The default session path generates every registered family, so the
        // family algorithm is listed too (FAM-58).
        assert_eq!(
            caps.generators,
            vec![
                wire::GeneratorAlgorithm::Blake3Chacha8V1 as i32,
                wire::GeneratorAlgorithm::FamilyChacha8V1 as i32,
            ]
        );
        s.send(coord_msg::Msg::Welcome(wire::Welcome {
            protocol_version: PROTOCOL_VERSION,
        }))
        .await;
        s.send(coord_msg::Msg::Configure(wire::Configure {
            queue_depth: 8,
            ..Default::default()
        }))
        .await;
        assert!(matches!(s.recv().await, miner_msg::Msg::Ready(_)));
        assert!(matches!(s.recv().await, miner_msg::Msg::JobRequest(_)));
        s
    }
    async fn wait_for_log(&self, needle: &str) {
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let notified = self.logs.1.notified();
                if self
                    .logs
                    .0
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|l| l.contains(needle))
                {
                    return;
                }
                notified.await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("miner never logged {needle:?}"));
    }
    async fn blocked_sample(&self) -> tokio::net::UnixStream {
        tokio::time::timeout(Duration::from_secs(10), self.gate.accept())
            .await
            .unwrap()
            .unwrap()
            .0
    }
    async fn identified_sample(&self) -> (tokio::net::UnixStream, Vec<u8>) {
        use tokio::io::AsyncReadExt as _;
        let mut stream = self.blocked_sample().await;
        let id = tokio::time::timeout(Duration::from_secs(10), async {
            let len = stream.read_u32_le().await.unwrap();
            let mut id = vec![0; len as usize];
            let _ = stream.read_exact(&mut id).await.unwrap();
            id
        })
        .await
        .unwrap();
        (stream, id)
    }
    async fn ack(&mut self) {
        self.send(coord_msg::Msg::Ping(wire::Ping {})).await;
        assert!(matches!(self.recv().await, miner_msg::Msg::Status(_)));
    }
    fn release_remaining(&self) -> tokio::task::JoinHandle<()> {
        let gate = std::sync::Arc::clone(&self.gate);
        tokio::spawn(async move {
            loop {
                let (mut stream, _) = gate.accept().await.unwrap();
                release(&mut stream).await;
            }
        })
    }
    async fn send(&self, msg: coord_msg::Msg) {
        self.tx
            .send(Ok(wire::CoordMsg { msg: Some(msg) }))
            .await
            .unwrap();
    }
    async fn recv(&mut self) -> miner_msg::Msg {
        tokio::time::timeout(Duration::from_secs(10), self.inbound.message())
            .await
            .unwrap()
            .unwrap()
            .unwrap()
            .msg
            .unwrap()
    }
    async fn setup(&self, ceiling: i64) {
        self.send(coord_msg::Msg::Topology(topology())).await;
        self.send(coord_msg::Msg::SetTarget(target(ceiling))).await;
    }
    async fn refund(&mut self) {
        assert!(matches!(self.recv().await, miner_msg::Msg::JobRequest(r) if r.credits == 1));
    }
    /// `recv` whose transport failures name `label`.
    async fn recv_for(&mut self, label: &str) -> miner_msg::Msg {
        let received = tokio::time::timeout(Duration::from_secs(10), self.inbound.message()).await;
        assert!(
            matches!(&received, Ok(Ok(Some(m))) if m.msg.is_some()),
            "{label}: no message from the miner: {received:?}"
        );
        received.unwrap().unwrap().unwrap().msg.unwrap()
    }
    /// `refund` whose failures name `label`.
    async fn refund_for(&mut self, label: &str) {
        let msg = self.recv_for(label).await;
        assert!(
            matches!(&msg, miner_msg::Msg::JobRequest(r) if r.credits == 1),
            "{label}: expected a one-credit refund, got {msg:?}"
        );
    }
    async fn finish(mut self) {
        self.send(coord_msg::Msg::Shutdown(wire::Shutdown { grace_ms: 2000 }))
            .await;
        assert!(
            tokio::time::timeout(Duration::from_secs(10), self.inbound.message())
                .await
                .unwrap()
                .unwrap()
                .is_none()
        );
        self.tx = mpsc::channel(1).0;
        assert!(
            tokio::time::timeout(Duration::from_secs(10), self.child.wait())
                .await
                .unwrap()
                .unwrap()
                .success()
        );
    }
}
#[expect(clippy::unwrap_used, reason = "test barrier must release the sampler")]
async fn release(stream: &mut tokio::net::UnixStream) {
    use tokio::io::AsyncWriteExt as _;
    stream.write_all(&[1]).await.unwrap();
}
fn topology() -> wire::Topology {
    wire::Topology {
        hash: vec![7; 32],
        nodes: vec![10, 20],
        edges: Some(wire::EdgeList {
            u: vec![10],
            v: vec![20],
        }),
        allowed_h_milli: vec![-1000, 0, 1000],
        allowed_j_milli: vec![-1000, 1000],
    }
}
fn target(ceiling: i64) -> wire::SetTarget {
    wire::SetTarget {
        max_energy_milli: ceiling,
        min_solutions: 1,
        min_diversity_milli: 0,
        max_proof_solutions: 32,
        num_reads: 1,
        num_sweeps: 1,
        ..Default::default()
    }
}
fn job(count: u64) -> wire::Job {
    wire::Job {
        job_id: b"lease".to_vec(),
        kind: wire::JobKind::IsingGenerate as i32,
        generation: 1,
        generator: Some(wire::IsingProblemGenerator {
            algorithm: wire::GeneratorAlgorithm::Blake3Chacha8V1 as i32,
            topology_hash: vec![7; 32],
            last_proof_block_hash: vec![1; 32],
            miner_account: vec![2; 32],
            base_salt: vec![0; 32],
            salt_start: 10,
            salt_count: count,
            ..Default::default()
        }),
        ..Default::default()
    }
}
#[expect(
    clippy::unwrap_used,
    reason = "verification inputs are fixed valid fixtures"
)]
fn verify(result: &wire::Result) {
    assert_eq!(result.job_id, b"lease");
    assert!(verify_lease_result(
        &job(10_000).generator.unwrap(),
        &TopologyView::from_proto(&topology()).unwrap(),
        &Target::from_proto(&target(i64::MAX)),
        result
    )
    .is_ok());
}
#[expect(clippy::panic, reason = "a missing winner is a test failure")]
async fn first(s: &mut Session) {
    let miner_msg::Msg::Result(r) = s.recv().await else {
        panic!("expected winner")
    };
    verify(&r);
}

#[tokio::test]
async fn a_local_lease_reports_unique_verified_winners_and_counts_them() {
    let mut s = Session::start_mode(false, false, Some("honest")).await;
    s.setup(i64::MAX).await;
    s.send(coord_msg::Msg::Job(job(5))).await;
    let mut salts = std::collections::HashSet::new();
    for _ in 0..5 {
        let miner_msg::Msg::Result(r) = s.recv().await else {
            panic!("expected winner")
        };
        verify(&r);
        assert!(salts.insert(r.salt));
    }
    assert!(matches!(s.recv().await, miner_msg::Msg::LeaseDone(d) if d.salts_done == 5));
    s.refund().await;
    s.send(coord_msg::Msg::Ping(wire::Ping {})).await;
    assert!(matches!(s.recv().await, miner_msg::Msg::Status(v) if v.jobs_done == 5));
    s.finish().await;
}

#[tokio::test]
async fn a_lease_reports_winners_then_one_lease_done() {
    let mut s = Session::start(false).await;
    s.setup(i64::MAX).await;
    let j = job(5);
    let spec = LeaseSpec::from_proto(j.generator.as_ref().unwrap()).unwrap();
    s.send(coord_msg::Msg::Job(j)).await;
    let mut salts = Vec::new();
    for _ in 0..5 {
        let miner_msg::Msg::Result(r) = s.recv().await else {
            panic!("expected winner")
        };
        verify(&r);
        salts.push(r.salt);
    }
    salts.sort();
    let mut expected = (0..5)
        .map(|i| spec.salt(i).unwrap().to_vec())
        .collect::<Vec<_>>();
    expected.sort();
    assert_eq!(salts, expected);
    assert!(matches!(s.recv().await, miner_msg::Msg::LeaseDone(d) if d.salts_done == 5));
    s.refund().await;
    s.finish().await;
}
#[tokio::test]
async fn a_lease_reports_every_salt_even_below_an_unreachable_target() {
    let mut s = Session::start(false).await;
    s.setup(i64::MIN).await;
    let j = job(5);
    let spec = LeaseSpec::from_proto(j.generator.as_ref().unwrap()).unwrap();
    let top = TopologyView::from_proto(&topology()).unwrap();
    let best = (0..5)
        .map(|i| {
            let (h, j) = top.draw(spec.nonce(i).unwrap()).unwrap();
            quip_protocol::scoring::energy_from_milli(&[1, 1], &h, &j, &top.edges)
        })
        .min()
        .unwrap();
    s.send(coord_msg::Msg::Job(j)).await;
    // Every completed salt is reported here, regardless of whether it
    // clears the (unreachable) target set above: a lease Result carries no
    // target filtering. `verify` checks structure against a permissive
    // target, not the session's actual one, since a lease Result carries no
    // target of its own.
    for _ in 0..5 {
        let miner_msg::Msg::Result(r) = s.recv().await else {
            panic!("expected every salt to be reported")
        };
        verify(&r);
    }
    assert!(
        matches!(s.recv().await, miner_msg::Msg::LeaseDone(d) if d.salts_done == 5 && d.best_energy_milli == best)
    );
    s.refund().await;
    s.finish().await;
}
#[tokio::test]
async fn cancel_stops_a_lease_and_reports_what_finished() {
    let mut s = Session::start(false).await;
    s.setup(i64::MAX).await;
    s.send(coord_msg::Msg::Job(job(10_000))).await;
    first(&mut s).await;
    let start = Instant::now();
    s.send(coord_msg::Msg::Cancel(wire::Cancel { max_generation: 1 }))
        .await;
    let mut ack = false;
    let mut done = false;
    let mut refund = false;
    while !(ack && done && refund) {
        match s.recv().await {
            miner_msg::Msg::Status(v) => {
                assert_eq!(v.abandoned_generation, 1);
                ack = true;
            }
            miner_msg::Msg::Result(r) => {
                assert!(!ack);
                verify(&r);
            }
            miner_msg::Msg::LeaseDone(d) => {
                assert!(!done);
                assert!(d.salts_done < 10_000);
                assert!(start.elapsed() < Duration::from_secs(1));
                done = true;
            }
            miner_msg::Msg::JobRequest(r) => {
                assert!(done);
                assert_eq!(r.credits, 1);
                refund = true;
            }
            other => panic!("unexpected {other:?}"),
        }
    }
    s.finish().await;
}

#[tokio::test]
async fn cancel_reports_a_lease_while_its_salt_is_still_running() {
    let mut s = Session::start_with_gate(false, true).await;
    s.setup(i64::MAX).await;
    s.send(coord_msg::Msg::Job(job(40))).await;
    let mut held = s.blocked_sample().await;
    s.send(coord_msg::Msg::Cancel(wire::Cancel { max_generation: 1 }))
        .await;
    let (mut ack, mut done, mut refund) = (false, false, false);
    while !(ack && done && refund) {
        match s.recv().await {
            miner_msg::Msg::Status(v) => {
                assert!(!ack);
                assert_eq!(v.abandoned_generation, 1);
                ack = true;
            }
            miner_msg::Msg::LeaseDone(d) => {
                assert!(!done);
                assert_eq!(d.salts_done, 0);
                done = true;
            }
            miner_msg::Msg::JobRequest(r) => {
                assert!(done && !refund);
                assert_eq!(r.credits, 1);
                refund = true;
            }
            other => panic!("unexpected {other:?}"),
        }
    }
    release(&mut held).await;
    // The late salt must not add a Result, a summary, or a refund.
    s.ack().await;
    s.finish().await;
}

#[tokio::test]
async fn a_deadline_reports_a_lease_while_its_salt_is_still_running() {
    let mut s = Session::start_with_gate(false, true).await;
    s.setup(i64::MAX).await;
    let mut lease = job(40);
    lease.deadline_ms = u64::try_from(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis(),
    )
    .unwrap()
        + 100;
    s.send(coord_msg::Msg::Job(lease)).await;
    let mut held = s.blocked_sample().await;
    assert!(matches!(s.recv().await, miner_msg::Msg::LeaseDone(d) if d.salts_done == 0));
    s.refund().await;
    release(&mut held).await;
    // The lane's NEXT salt was handed over behind the held one; let it finish.
    // It belongs to a reported lease, so it adds no Result, summary, or refund.
    let releases = s.release_remaining();
    s.ack().await;
    s.finish().await;
    releases.abort();
}

#[tokio::test]
async fn plain_jobs_interleave_with_a_lease() {
    let mut s = Session::start(false).await;
    s.setup(i64::MAX).await;
    s.send(coord_msg::Msg::Job(job(10_000))).await;
    first(&mut s).await;
    for id in 0..3 {
        s.send(coord_msg::Msg::Job(wire::Job {
            job_id: vec![id],
            kind: wire::JobKind::IsingSample as i32,
            ising: Some(wire::IsingProblem {
                encoding: wire::CoefficientEncoding::I32 as i32,
                scale: 1000,
                h: quip_protocol::wire::encode_i32_le(&[1000]),
                num_reads: 1,
                ..Default::default()
            }),
            ..Default::default()
        }))
        .await;
    }
    let mut ids = Vec::new();
    while ids.len() < 3 {
        let miner_msg::Msg::Result(r) = s.recv().await else {
            panic!("lease ended before plain jobs")
        };
        if r.job_id == b"lease" {
            verify(&r);
        } else {
            ids.push(r.job_id);
            s.refund().await;
        }
    }
    ids.sort();
    assert_eq!(ids, vec![vec![0], vec![1], vec![2]]);
    s.send(coord_msg::Msg::Cancel(wire::Cancel { max_generation: 1 }))
        .await;
    let mut ack = false;
    let mut done = false;
    let mut salts_done = 0;
    let mut refunded = false;
    while !(ack && done && refunded) {
        match s.recv().await {
            miner_msg::Msg::Status(_) => ack = true,
            miner_msg::Msg::LeaseDone(d) => {
                assert!(!done);
                done = true;
                salts_done = d.salts_done;
            }
            miner_msg::Msg::JobRequest(r) => {
                assert!(done);
                assert_eq!(r.credits, 1);
                refunded = true;
            }
            miner_msg::Msg::Result(r) => {
                assert!(!ack);
                verify(&r);
            }
            other => panic!("unexpected {other:?}"),
        }
    }
    // Three plain jobs plus every sampled lease salt share one counter.
    s.send(coord_msg::Msg::Ping(wire::Ping {})).await;
    assert!(matches!(s.recv().await, miner_msg::Msg::Status(v) if v.jobs_done == 3 + salts_done));
    s.finish().await;
}
#[tokio::test]
async fn a_new_target_applies_to_later_salts_and_the_topology_is_a_snapshot() {
    let mut s = Session::start_with_gate(false, true).await;
    s.setup(i64::MAX).await;
    s.send(coord_msg::Msg::Job(job(40))).await;
    release(&mut s.blocked_sample().await).await;
    first(&mut s).await;
    let mut before_update = s.blocked_sample().await;
    let mut top = topology();
    top.hash = vec![8; 32];
    top.allowed_h_milli = vec![9000];
    s.send(coord_msg::Msg::Topology(top)).await;
    s.ack().await;
    release(&mut before_update).await;
    // This salt was drawn before the update.
    first(&mut s).await;
    // Width one keeps the next draw behind the blocked salt's completion.
    release(&mut s.blocked_sample().await).await;
    let miner_msg::Msg::Result(confirming) = s.recv().await else {
        panic!("expected confirming winner")
    };
    verify(&confirming);
    let spec = LeaseSpec::from_proto(job(40).generator.as_ref().unwrap()).unwrap();
    assert_eq!(
        confirming.salt,
        spec.salt(2).unwrap(),
        "confirmation must be drawn after the acknowledged update"
    );
    let mut after_confirmation = s.blocked_sample().await;
    s.send(coord_msg::Msg::SetTarget(target(i64::MIN))).await;
    s.ack().await;
    release(&mut after_confirmation).await;
    let releases = s.release_remaining();
    // Every remaining salt is still reported as it completes, an unreachable
    // target included: a lease Result carries no target filtering.
    let done = loop {
        match s.recv().await {
            miner_msg::Msg::Result(r) => verify(&r),
            miner_msg::Msg::LeaseDone(d) => break d,
            other => panic!("unexpected {other:?}"),
        }
    };
    assert_eq!(done.salts_done, 40);
    s.refund().await;
    s.finish().await;
    releases.abort();
}
#[tokio::test]
async fn zero_read_salts_count_but_never_win() {
    let mut s = Session::start(true).await;
    s.setup(i64::MAX).await;
    s.send(coord_msg::Msg::Job(job(5))).await;
    assert!(
        matches!(s.recv().await, miner_msg::Msg::LeaseDone(d) if d.salts_done == 5 && d.best_energy_milli == i64::MAX)
    );
    s.refund().await;
    s.send(coord_msg::Msg::Ping(wire::Ping {})).await;
    assert!(matches!(s.recv().await, miner_msg::Msg::Status(v) if v.jobs_done == 5));
    s.finish().await;
}
#[tokio::test]
async fn shutdown_drains_in_flight_winners_then_lease_done() {
    let mut s = Session::start(false).await;
    s.setup(i64::MAX).await;
    s.send(coord_msg::Msg::Job(job(10_000))).await;
    first(&mut s).await;
    s.send(coord_msg::Msg::Shutdown(wire::Shutdown { grace_ms: 2000 }))
        .await;
    let mut done = false;
    while let Some(msg) = tokio::time::timeout(Duration::from_secs(10), s.inbound.message())
        .await
        .unwrap()
        .unwrap()
    {
        match msg.msg.unwrap() {
            miner_msg::Msg::Result(r) => {
                assert!(!done);
                verify(&r);
            }
            miner_msg::Msg::LeaseDone(d) => {
                assert!(!done);
                assert!(d.salts_done < 10_000);
                done = true;
            }
            miner_msg::Msg::JobRequest(r) => {
                assert!(done);
                assert_eq!(r.credits, 1);
            }
            other => panic!("unexpected {other:?}"),
        }
    }
    assert!(done);
    s.tx = mpsc::channel(1).0;
    assert!(s.child.wait().await.unwrap().success());
}
#[tokio::test]
async fn an_expired_lease_is_rejected_and_a_deadline_mid_lease_stops_it() {
    let mut s = Session::start(false).await;
    s.setup(i64::MAX).await;
    let mut j = job(5);
    j.deadline_ms = 1;
    s.send(coord_msg::Msg::Job(j)).await;
    assert!(
        matches!(s.recv().await, miner_msg::Msg::Reject(r) if r.reason == wire::RejectReason::Expired as i32)
    );
    s.refund().await;
    let start = Instant::now();
    let mut j = job(10_000);
    j.deadline_ms = u64::try_from(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis(),
    )
    .unwrap()
        + 500;
    // Model a coordinator task descheduled between constructing and sending a job.
    let _ = tokio::time::timeout(Duration::from_millis(100), std::future::pending::<()>()).await;
    let deadline_ms = j.deadline_ms;
    s.send(coord_msg::Msg::Job(j)).await;
    first(&mut s).await;
    loop {
        match s.recv().await {
            miner_msg::Msg::Result(r) => verify(&r),
            miner_msg::Msg::LeaseDone(d) => {
                assert!(d.salts_done < 10_000);
                assert!(start.elapsed() < Duration::from_secs(2));
                assert!(
                    std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .unwrap()
                        .as_millis()
                        >= u128::from(deadline_ms)
                );
                break;
            }
            other => panic!("unexpected {other:?}"),
        }
    }
    s.refund().await;
    s.finish().await;
}

#[tokio::test]
async fn plain_id_equal_to_an_old_salt_id_keeps_its_metadata_and_credit() {
    let mut s = Session::start_with_gate(false, true).await;
    s.setup(i64::MAX).await;
    s.send(coord_msg::Msg::Job(job(2))).await;
    let mut salt = s.blocked_sample().await;
    let mut plain_id = b"lease".to_vec();
    plain_id.extend_from_slice(&0u64.to_le_bytes());
    s.send(coord_msg::Msg::Job(wire::Job {
        job_id: plain_id.clone(),
        kind: wire::JobKind::IsingSample as i32,
        ising: Some(wire::IsingProblem {
            encoding: wire::CoefficientEncoding::I32 as i32,
            scale: 1000,
            h: quip_protocol::wire::encode_i32_le(&[1000]),
            num_reads: 3,
            num_sweeps: 7,
            ..Default::default()
        }),
        ..Default::default()
    }))
    .await;
    s.ack().await;
    release(&mut salt).await;
    let releases = s.release_remaining();
    let mut plain = 0;
    let mut winners = 0;
    let mut done = 0;
    let mut refunds = 0;
    while refunds < 2 {
        match s.recv().await {
            miner_msg::Msg::Result(r) if r.job_id == plain_id => {
                plain += 1;
                assert!(r.salt.is_empty());
                assert!(r.nonce.is_empty());
                let meta = r.meta.unwrap();
                assert_eq!((meta.reads, meta.sweeps), (3, 7));
                assert_eq!(r.solutions.len(), 3);
                assert!(r.solutions.iter().all(|v| v.energy_milli == 1000));
                s.refund().await;
                refunds += 1;
            }
            miner_msg::Msg::Result(r) => {
                verify(&r);
                winners += 1;
            }
            miner_msg::Msg::LeaseDone(d) => {
                assert_eq!(d.job_id, b"lease");
                assert_eq!(d.salts_done, 2);
                done += 1;
                s.refund().await;
                refunds += 1;
            }
            other => panic!("unexpected {other:?}"),
        }
    }
    assert_eq!((plain, winners, done, refunds), (1, 2, 1, 2));
    s.finish().await;
    releases.abort();
}

/// The FAM-19 digest of a graph in canonical order, which is what a device
/// advertises as `native_topology_hash`.
#[expect(clippy::unwrap_used, reason = "the fixture graph is small")]
fn native_hash(nodes: &[u32], edges: &[(u32, u32)]) -> Vec<u8> {
    ising_generators::descriptor::topology_order_digest(nodes, edges)
        .unwrap()
        .to_vec()
}

/// A plain job that names the cached topology by hash.
fn hash_job(id: u8) -> wire::Job {
    wire::Job {
        job_id: vec![id],
        kind: wire::JobKind::IsingSample as i32,
        ising: Some(wire::IsingProblem {
            graph: Some(wire::ising_problem::Graph::TopologyHash(vec![7; 32])),
            encoding: wire::CoefficientEncoding::I32 as i32,
            scale: 1000,
            h: quip_protocol::wire::encode_i32_le(&[1000, 1000]),
            j: quip_protocol::wire::encode_i32_le(&[1000]),
            num_reads: 1,
            ..Default::default()
        }),
        ..Default::default()
    }
}

/// A device whose working graph hosts the session topology advertises the
/// graph's hash and serves leases and hash jobs on it.
#[tokio::test]
async fn a_native_graph_that_hosts_the_topology_serves_it_and_advertises_its_hash() {
    let mut s = Session::start_native("hosts").await;
    assert_eq!(s.native_hash, Some(native_hash(&[10, 20], &[(10, 20)])));
    s.send(coord_msg::Msg::GetCapabilities(wire::GetCapabilities {}))
        .await;
    let miner_msg::Msg::Capabilities(caps) = s.recv().await else {
        panic!("expected Capabilities")
    };
    assert_eq!(caps.native_topology_hash, s.native_hash);
    s.setup(i64::MAX).await;
    s.send(coord_msg::Msg::Job(job(2))).await;
    first(&mut s).await;
    first(&mut s).await;
    assert!(matches!(s.recv().await, miner_msg::Msg::LeaseDone(d) if d.salts_done == 2));
    s.refund().await;
    s.send(coord_msg::Msg::Job(hash_job(1))).await;
    assert!(matches!(s.recv().await, miner_msg::Msg::Result(r) if r.job_id == vec![1]));
    s.refund().await;
    s.finish().await;
}

/// A device whose working graph lost a qubit of the session topology refuses
/// every lease and hash job on that topology with `TOPOLOGY_MISMATCH`, in
/// place of clamping the lost qubit. Inline jobs still run.
#[tokio::test]
async fn a_native_graph_that_lacks_a_qubit_refuses_the_topology_instead_of_clamping() {
    let mut s = Session::start_native("lacks").await;
    assert_eq!(s.native_hash, Some(native_hash(&[10, 30], &[(10, 30)])));
    s.setup(i64::MAX).await;
    s.wait_for_log("lacks 1 qubits and 0 couplers").await;
    let mismatch = wire::RejectReason::TopologyMismatch as i32;
    s.send(coord_msg::Msg::Job(job(5))).await;
    assert!(matches!(s.recv().await, miner_msg::Msg::Reject(r) if r.reason == mismatch));
    s.refund().await;
    s.send(coord_msg::Msg::Job(hash_job(1))).await;
    assert!(matches!(s.recv().await, miner_msg::Msg::Reject(r) if r.reason == mismatch));
    s.refund().await;
    s.send(coord_msg::Msg::Job(wire::Job {
        job_id: vec![2],
        kind: wire::JobKind::IsingSample as i32,
        ising: Some(wire::IsingProblem {
            encoding: wire::CoefficientEncoding::I32 as i32,
            scale: 1000,
            h: quip_protocol::wire::encode_i32_le(&[1000]),
            num_reads: 1,
            ..Default::default()
        }),
        ..Default::default()
    }))
    .await;
    assert!(matches!(s.recv().await, miner_msg::Msg::Result(r) if r.job_id == vec![2]));
    s.refund().await;
    s.finish().await;
}

fn local_binary() -> std::path::PathBuf {
    example_bin("mock_sampler_lease_local")
}
fn default_binary() -> std::path::PathBuf {
    example_bin("mock_sampler_lease")
}

#[tokio::test]
async fn a_panicking_local_sampler_is_a_device_fault_without_shutdown() {
    let mut s = Session::start_mode(false, false, Some("panic")).await;
    s.setup(i64::MAX).await;
    s.send(coord_msg::Msg::Job(job(5))).await;
    let fatal = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            match s.recv().await {
                miner_msg::Msg::Fatal(fatal) => break fatal,
                miner_msg::Msg::Status(_) => {}
                other => panic!("unexpected message: {other:?}"),
            }
        }
    })
    .await
    .expect("panicking local sampler must report Fatal without Shutdown");
    assert!(fatal.restart_required);
    assert_eq!(
        fatal.exit_code,
        quip_protocol::session::ExitCode::InternalFatal as u32
    );
    assert!(fatal
        .reason
        .contains("lease thread panicked: local sampler exploded"));
    assert!(
        tokio::time::timeout(Duration::from_secs(10), s.inbound.message())
            .await
            .unwrap()
            .unwrap()
            .is_none()
    );
    // Keep the coordinator stream open so only the device fault ends the session.
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(10), s.child.wait())
            .await
            .unwrap()
            .unwrap()
            .code(),
        Some(quip_protocol::session::ExitCode::InternalFatal as i32)
    );
}

// A local push forwards whatever the backend reports, mismatched energy
// included: it does not redraw or rescore the reads. The device's own
// energy audit, and verification of what a backend reports, is the
// miner's and the coordinator's job.
#[tokio::test]
async fn a_mismatched_local_draw_is_forwarded_unchanged() {
    let mut s = Session::start_mode(false, false, Some("wrong-draw")).await;
    s.setup(i64::MAX).await;
    s.send(coord_msg::Msg::Job(job(5))).await;
    for _ in 0..5 {
        let miner_msg::Msg::Result(r) = s.recv().await else {
            panic!("expected a forwarded result, not a fault")
        };
        assert_eq!(r.job_id, b"lease");
        assert_eq!(
            r.solutions.len(),
            1,
            "push forwards the backend's single read unchanged"
        );
    }
    assert!(matches!(s.recv().await, miner_msg::Msg::LeaseDone(d) if d.salts_done == 5));
    s.refund().await;
    s.finish().await;
}

#[tokio::test]
async fn local_shutdown_accepts_a_finished_salt_during_grace() {
    let mut s = Session::start_mode(false, true, Some("grace")).await;
    s.setup(i64::MAX).await;
    s.send(coord_msg::Msg::Job(job(5))).await;
    let mut salt = s.blocked_sample().await;
    s.send(coord_msg::Msg::Shutdown(wire::Shutdown { grace_ms: 2000 }))
        .await;
    release(&mut salt).await;
    first(&mut s).await;
    assert!(matches!(s.recv().await, miner_msg::Msg::LeaseDone(d) if d.salts_done == 1));
    s.refund().await;
    assert!(s.inbound.message().await.unwrap().is_none());
    s.tx = mpsc::channel(1).0;
    assert!(s.child.wait().await.unwrap().success());
}

/// Read the replies to a Cancel of `generation` until the acknowledgement, the
/// lease completion, and the refund have each arrived. A `strict` drain also
/// rejects duplicate acknowledgements, duplicate refunds, and winners after the
/// completion, and checks the acknowledged generation and each winner.
#[expect(clippy::panic, reason = "an unexpected message is a test failure")]
async fn drain_cancelled_lease(s: &mut Session, generation: u64, strict: bool) {
    let (mut acknowledged, mut done, mut refunded) = (false, false, false);
    // The local monitor can send completion before the writer sends Status.
    // Consume the Cancel reply before sending a Ping with its own Status reply.
    while !(acknowledged && done && refunded) {
        let label = format!("generation {generation}");
        match s.recv_for(&label).await {
            miner_msg::Msg::Result(r) => {
                assert!(
                    !acknowledged && (!strict || !done),
                    "generation {generation}: winner after cancellation or completion"
                );
                if strict {
                    verify(&r);
                }
            }
            miner_msg::Msg::Status(status) => {
                assert!(
                    !strict || !acknowledged,
                    "generation {generation}: duplicate Cancel acknowledgement"
                );
                if strict {
                    assert_eq!(status.abandoned_generation, generation);
                }
                acknowledged = true;
            }
            miner_msg::Msg::LeaseDone(d) => {
                assert!(!done, "generation {generation}: duplicate lease completion");
                if strict {
                    assert_eq!(d.job_id, b"lease");
                    assert!(d.salts_done >= 1);
                }
                done = true;
            }
            miner_msg::Msg::JobRequest(request) => {
                assert!(
                    done && (!strict || !refunded),
                    "generation {generation}: refund must follow one completion"
                );
                assert_eq!(request.credits, 1, "generation {generation}");
                refunded = true;
            }
            other => panic!("generation {generation}: unexpected message: {other:?}"),
        }
    }
}

/// Sixteen cancelled leases on an ignore-stop sampler fill the credit window;
/// the seventeenth is Fatal. The first cycle also pins the strict ordering of a
/// Cancel and that the sampler sends nothing after it.
#[tokio::test]
async fn an_ignore_stop_sampler_stays_inside_the_credit_window() {
    let mut s = Session::start_mode(false, false, Some("ignore-stop")).await;
    s.setup(i64::MAX).await;
    // Configure requests eight credits, clamped to the session capacity, and
    // the coordinator seeds another eight (`queue_depth`) on `Ready`.
    for generation in 1..=16 {
        let mut lease = job(u64::MAX - 10);
        lease.generation = generation;
        s.send(coord_msg::Msg::Job(lease)).await;
        first(&mut s).await;
        s.send(coord_msg::Msg::Cancel(wire::Cancel {
            max_generation: generation,
        }))
        .await;
        drain_cancelled_lease(&mut s, generation, generation == 1).await;
        if generation == 1 {
            s.wait_for_log("push returned LeaseStopped").await;
            s.ack().await;
        }
    }
    let mut lease = job(1);
    lease.generation = 17;
    s.send(coord_msg::Msg::Job(lease)).await;
    assert!(
        matches!(s.recv().await, miner_msg::Msg::Fatal(f) if f.reason.contains("stopped lease workers did not retire") && f.restart_required)
    );
    s.tx = mpsc::channel(1).0;
    assert_eq!(s.child.wait().await.unwrap().code(), Some(70));
}

#[tokio::test]
async fn width_two_leases_keep_permits_order_and_single_refunds() {
    let mut s = Session::start_mode(false, true, Some("wide")).await;
    s.setup(i64::MAX).await;
    for id in [b"a", b"b"] {
        let mut lease = job(2);
        lease.job_id = id.to_vec();
        s.send(coord_msg::Msg::Job(lease)).await;
    }
    // Two permits per lane: all four salts reach the width-two device.
    let mut held = Vec::new();
    for _ in 0..4 {
        held.push(s.identified_sample().await.0);
    }
    // Every permit is held. A plain job must still reach the sampler.
    s.send(coord_msg::Msg::Job(wire::Job {
        job_id: b"plain".to_vec(),
        kind: wire::JobKind::IsingSample as i32,
        ising: Some(wire::IsingProblem {
            encoding: wire::CoefficientEncoding::I32 as i32,
            scale: 1000,
            h: quip_protocol::wire::encode_i32_le(&[1000]),
            num_reads: 1,
            ..Default::default()
        }),
        ..Default::default()
    }))
    .await;
    let (mut plain, id) = s.identified_sample().await;
    assert_eq!(
        id,
        [vec![0], b"plain".to_vec()].concat(),
        "lease salts exceeded the shared permit bound"
    );
    release(&mut plain).await;
    assert!(matches!(s.recv().await, miner_msg::Msg::Result(r) if r.job_id == b"plain"));
    s.refund().await;
    // Complete the salts in reverse hand-over order.
    let mut winners = std::collections::HashMap::<Vec<u8>, usize>::new();
    let mut completed = std::collections::HashSet::new();
    let mut refunds = 1;
    for mut salt in held.into_iter().rev() {
        release(&mut salt).await;
        let miner_msg::Msg::Result(r) = s.recv().await else {
            panic!("winner must precede completion")
        };
        assert!(!completed.contains(&r.job_id));
        *winners.entry(r.job_id.clone()).or_default() += 1;
        if winners.get(&r.job_id) == Some(&2) {
            assert!(
                matches!(s.recv().await, miner_msg::Msg::LeaseDone(d) if d.job_id == r.job_id && d.salts_done == 2)
            );
            assert!(completed.insert(r.job_id));
            s.refund().await;
            refunds += 1;
        }
    }
    assert_eq!(completed.len(), 2);
    assert_eq!(refunds, 3);
    s.ack().await;
    s.finish().await;
}

#[tokio::test]
async fn local_shutdown_closes_an_unreturned_worker_at_grace_deadline() {
    let mut s = Session::start_mode(false, true, Some("grace")).await;
    s.setup(i64::MAX).await;
    s.send(coord_msg::Msg::Job(job(5))).await;
    let _blocked = s.blocked_sample().await;
    s.send(coord_msg::Msg::Shutdown(wire::Shutdown { grace_ms: 100 }))
        .await;
    assert!(matches!(
        s.recv().await,
        miner_msg::Msg::LeaseDone(d) if d.job_id == b"lease" && d.salts_done == 0
    ));
    s.refund().await;
    assert!(
        tokio::time::timeout(Duration::from_secs(10), s.inbound.message())
            .await
            .unwrap()
            .unwrap()
            .is_none()
    );
    s.tx = mpsc::channel(1).0;
    // The blocked worker uses up the grace window. The transport close floor
    // still lets the miner confirm delivery, so the exit stays clean.
    assert!(
        tokio::time::timeout(Duration::from_secs(10), s.child.wait())
            .await
            .unwrap()
            .unwrap()
            .success()
    );
}

#[tokio::test]
async fn shutdown_reports_a_lease_whose_salt_never_returns() {
    let mut s = Session::start_with_gate(false, true).await;
    s.setup(i64::MAX).await;
    s.send(coord_msg::Msg::Job(job(40))).await;
    // Hold the salt through the whole grace window.
    let held = s.blocked_sample().await;
    s.send(coord_msg::Msg::Shutdown(wire::Shutdown { grace_ms: 100 }))
        .await;
    assert!(matches!(s.recv().await, miner_msg::Msg::LeaseDone(d) if d.salts_done == 0));
    s.refund().await;
    assert!(
        tokio::time::timeout(Duration::from_secs(10), s.inbound.message())
            .await
            .unwrap()
            .unwrap()
            .is_none()
    );
    s.wait_for_log("sampler thread did not finish within the shutdown grace window")
        .await;
    // The sampler thread blocks on the gate. Closing it lets the process exit.
    drop(held);
    s.tx = mpsc::channel(1).0;
    // The sampler returns after the grace deadline. The transport close
    // floor still lets the miner confirm delivery, so the exit stays clean.
    assert!(
        tokio::time::timeout(Duration::from_secs(10), s.child.wait())
            .await
            .unwrap()
            .unwrap()
            .success()
    );
}
/// A family descriptor naming a family this solver does not generate.
fn descriptor() -> quip_proto::v1::FamilyDescriptor {
    quip_proto::v1::FamilyDescriptor {
        family_id: "quip/x".into(),
        revision: 1,
        ..Default::default()
    }
}

type Mutation = fn(&mut wire::IsingProblemGenerator);

/// One row per bad lease: a label for the failure message, the change to a
/// valid legacy lease, and the reason the miner must give.
const REJECTED_LEASES: [(&str, Mutation, wire::RejectReason); 8] = [
    (
        "zero salts",
        |g| g.salt_count = 0,
        wire::RejectReason::Malformed,
    ),
    (
        "salt range past the end",
        |g| g.salt_start = u64::MAX,
        wire::RejectReason::Malformed,
    ),
    (
        "short base salt",
        |g| g.base_salt = vec![0; 31],
        wire::RejectReason::Malformed,
    ),
    (
        "algorithm 0",
        |g| g.algorithm = 0,
        wire::RejectReason::Malformed,
    ),
    (
        "family descriptor on a legacy lease",
        |g| g.family = Some(descriptor()),
        wire::RejectReason::Malformed,
    ),
    (
        "topology order digest on a legacy lease",
        |g| g.topology_order_digest = vec![7; 32],
        wire::RejectReason::Malformed,
    ),
    // FAM-54: value 2 is known; no generated family is code 5
    (
        "family algorithm with a descriptor and digest",
        |g| {
            g.algorithm = quip_proto::v1::GeneratorAlgorithm::FamilyChacha8V1 as i32;
            g.family = Some(descriptor());
            g.topology_order_digest = vec![7; 32];
        },
        wire::RejectReason::FamilyUnsupported,
    ),
    (
        "family algorithm alone",
        |g| g.algorithm = quip_proto::v1::GeneratorAlgorithm::FamilyChacha8V1 as i32,
        wire::RejectReason::Malformed,
    ),
];

#[tokio::test]
async fn malformed_and_unsupported_leases_are_rejected_before_drawing() {
    let mut s = Session::start(false).await;
    for (index, (label, reason)) in [
        (
            "a lease before any topology",
            wire::RejectReason::TopologyMissing,
        ),
        (
            "a lease before any target",
            wire::RejectReason::TargetMissing,
        ),
        (
            "a lease whose target admits no proof solutions",
            wire::RejectReason::TargetMissing,
        ),
    ]
    .into_iter()
    .enumerate()
    {
        s.send(coord_msg::Msg::Job(job(5))).await;
        let msg = s.recv_for(label).await;
        assert!(
            matches!(&msg, miner_msg::Msg::Reject(r) if r.reason == reason as i32),
            "{label}: expected {reason:?}, got {msg:?}"
        );
        s.refund_for(label).await;
        if index == 0 {
            s.send(coord_msg::Msg::Topology(topology())).await;
        }
        if index == 1 {
            let mut t = target(i64::MAX);
            t.max_proof_solutions = 0;
            s.send(coord_msg::Msg::SetTarget(t)).await;
        }
    }
    s.setup(i64::MAX).await;
    for (label, mutate, reason) in REJECTED_LEASES {
        let mut j = job(5);
        mutate(j.generator.as_mut().unwrap());
        s.send(coord_msg::Msg::Job(j)).await;
        let msg = s.recv_for(label).await;
        assert!(
            matches!(&msg, miner_msg::Msg::Reject(r) if r.reason == reason as i32),
            "{label}: expected {reason:?}, got {msg:?}"
        );
        s.refund_for(label).await;
    }
    s.finish().await;
}
