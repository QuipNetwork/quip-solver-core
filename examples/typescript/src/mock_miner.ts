#!/usr/bin/env node
/**
 * A complete mock Quip solver in TypeScript.
 *
 * The npm package carries the consensus primitives as WebAssembly and the
 * generated gRPC stubs, but not the session loop, so this file writes the state
 * machine itself. Everything consensus-critical -- energy scoring and the spin
 * wire encoding -- runs the same compiled Rust the crates.io and PyPI releases
 * run, never a TypeScript reimplementation, because the network recomputes both
 * and rejects a mismatch.
 *
 * The session is promise-based: writes are awaited and the inbound stream is
 * consumed with `for await`. Awaiting each write is what makes the shutdown
 * path correct with no extra machinery, because by the time `Shutdown` arrives
 * every earlier Reject and JobRequest has already gone out.
 *
 * Modes, per SPEC section 2:
 *
 *   --capabilities   print the capabilities JSON and exit
 *   --solve          read one problem as JSON on stdin, write solutions on stdout
 *   --check          probe the device and exit
 *   (session)        --quip-coordinator unix://<path> --miner-id <id>
 */

import { credentials, type ClientDuplexStream } from "@grpc/grpc-js";
import {
  Algorithm,
  Backend,
  BetaSchedule,
  Capabilities,
  CoefficientEncoding,
  consensus,
  ExitCode,
  JobKind,
  RejectReason,
  MinerServiceClient,
  type BetaRange,
  type CoordMsg,
  type IsingProblem,
  type Job,
  type MinerMsg,
  type Topology,
} from "@quip.network/quip-solver-core";

const BACKEND = "mock-typescript";
const MAX_NODES = 100_000;
const MAX_EDGES = 1_000_000;
const PROTOCOL_VERSION = 3;
// Stable CLI identity names from quip_protocol::session.
const BACKEND_NAMES = {
  [Backend.BACKEND_UNSPECIFIED]: "unspecified",
  [Backend.BACKEND_CPU]: "cpu",
  [Backend.BACKEND_CUDA]: "cuda",
  [Backend.BACKEND_METAL]: "metal",
  [Backend.BACKEND_ANE]: "ane",
  [Backend.BACKEND_DWAVE_QPU]: "dwave-qpu",
  [Backend.BACKEND_EXEC]: "exec",
  [Backend.BACKEND_MOCK]: "mock",
  [Backend.UNRECOGNIZED]: "unspecified",
};
const ALGORITHM_NAMES = {
  [Algorithm.ALGORITHM_UNSPECIFIED]: "unspecified",
  [Algorithm.ALGORITHM_SA]: "sa",
  [Algorithm.ALGORITHM_GIBBS]: "gibbs",
  [Algorithm.ALGORITHM_QUANTUM_ANNEAL]: "quantum-anneal",
  [Algorithm.ALGORITHM_FSA]: "fsa",
  [Algorithm.ALGORITHM_MSA]: "msa",
  [Algorithm.ALGORITHM_FLATIRON]: "flatiron",
  [Algorithm.ALGORITHM_MPS]: "mps",
  [Algorithm.ALGORITHM_MFA]: "mfa",
  [Algorithm.ALGORITHM_SB]: "sb",
  [Algorithm.ALGORITHM_BSB]: "bsb",
  [Algorithm.ALGORITHM_GBSB]: "gbsb",
  [Algorithm.ALGORITHM_GDSB]: "gdsb",
  [Algorithm.ALGORITHM_GGDSB]: "ggdsb",
  [Algorithm.ALGORITHM_HBSB]: "hbsb",
  [Algorithm.ALGORITHM_HDSB]: "hdsb",
  [Algorithm.ALGORITHM_SBQA]: "sbqa",
  [Algorithm.ALGORITHM_TEDSB]: "tedsb",
  [Algorithm.ALGORITHM_EXTERNAL]: "external",
  [Algorithm.ALGORITHM_OTSUKA]: "otsuka",
  [Algorithm.ALGORITHM_SAT]: "sat",
  [Algorithm.ALGORITHM_GREEDY]: "greedy",
  [Algorithm.ALGORITHM_PAIR_WORM]: "pair-worm",
  [Algorithm.ALGORITHM_WEIGHTED_DIMER]: "weighted-dimer",
  [Algorithm.ALGORITHM_FLOW]: "flow",
  [Algorithm.ALGORITHM_TILE_WORM]: "tile-worm",
  [Algorithm.ALGORITHM_GADGET_REPAIR]: "gadget-repair",
  [Algorithm.ALGORITHM_ROUTING]: "routing",
  [Algorithm.ALGORITHM_FLOW_LOOPS]: "flow-loops",
  [Algorithm.ALGORITHM_DIPOLAR]: "dipolar",
  [Algorithm.UNRECOGNIZED]: "unspecified",
};
// Mirrors the Rust session loop's DEFAULT_NUM_SWEEPS in quip-solver-core.
const DEFAULT_NUM_SWEEPS = 64;

// Read the session-wide `num_sweeps` from `Configure.backend_toml`, matching
// the Rust session loop: only a top-level key counts (one under a backend's
// own `[table]` belongs to that backend), and anything absent or unusable
// falls back to the default.
function numSweepsFromToml(backendToml: string): number {
  for (const line of backendToml.split("\n")) {
    const stripped = (line.split("#", 1)[0] ?? "").trim();
    if (stripped.startsWith("[")) {
      // First table header ends the top-level scope.
      break;
    }
    const eq = stripped.indexOf("=");
    if (eq === -1 || stripped.slice(0, eq).trim() !== "num_sweeps") {
      continue;
    }
    const n = Number(stripped.slice(eq + 1).trim());
    if (Number.isInteger(n) && n > 0) {
      return n;
    }
    break;
  }
  return DEFAULT_NUM_SWEEPS;
}

/** What this solver supports. Must answer without touching the device. */
function capabilities(): Capabilities {
  return {
    backend: Backend.BACKEND_MOCK,
    algorithm: Algorithm.ALGORITHM_SA,
    supportedKinds: [JobKind.ISING_SAMPLE],
    maxNodes: MAX_NODES,
    maxEdges: MAX_EDGES,
    features: [] as string[],
    protocolVersion: PROTOCOL_VERSION,
    streamWidth: 1,
    nativeTopologyHash: undefined,
    encodings: [CoefficientEncoding.COEFFICIENT_ENCODING_I32],
    generators: [],
    solverId: "",
    generatedFamilies: [],
    acceptedFamilies: [],
    solveOptions: [],
  };
}

/** Thrown for anything malformed on the wire; the caller rejects the job. */
class MalformedProblem extends Error {}

/**
 * Rejects a beta range or a beta schedule that is not valid. `Configure` and
 * `IsingProblem` carry the same two fields. This mock builds no ladder and
 * lists no `linear-schedule` feature, but it owes the check, so that a
 * coordinator gets one answer from every solver.
 */
export function checkBetaLadder(range: BetaRange | undefined, schedule: BetaSchedule): void {
  if (range) {
    const { hot, cold } = range;
    if (!(Number.isFinite(hot) && Number.isFinite(cold) && hot > 0 && cold >= hot)) {
      throw new MalformedProblem(
        "beta_range needs both ends finite, hot above 0, and cold at least hot",
      );
    }
  }
  if (schedule === BetaSchedule.BETA_SCHEDULE_LINEAR) {
    throw new MalformedProblem('BETA_SCHEDULE_LINEAR needs a solver that lists "linear-schedule"');
  }
  if (
    schedule !== BetaSchedule.BETA_SCHEDULE_UNSPECIFIED &&
    schedule !== BetaSchedule.BETA_SCHEDULE_GEOMETRIC
  ) {
    throw new MalformedProblem(`unknown beta schedule value ${schedule}`);
  }
}
/** Thrown when a job names a topology this session never received. */
class MissingTopology extends Error {}

/**
 * Session-cached topology. `pos` maps each native (possibly sparse) node id to
 * its dense position in received order, matching Rust `TopologyCache`.
 */
interface CachedTopology {
  u: number[];
  v: number[];
  pos: Map<number, number>;
}

/** Decodes I32 coefficients through exact milli units via the WASM codec. */
function decodeMilli(bytes: Uint8Array, scale: number): number[] {
  return Array.from(consensus.decodeI32Le(bytes), (v) => {
    // An I32 value times 1000 remains an exact JavaScript integer.
    const product = v * 1000;
    const milli = product / scale;
    if (product % scale !== 0 || milli < -2147483648 || milli > 2147483647) {
      throw new MalformedProblem("coefficient is not exact i32 milli");
    }
    return milli / 1000;
  });
}

/**
 * Decodes an IsingProblem into `h`, `j` and a flat edge array.
 *
 * Every length rule below is a real wire invariant. Silently truncating here
 * would submit a confidently wrong energy rather than a clean rejection.
 * Topology-hash jobs remap native node ids through `pos` onto dense 0..n-1
 * indices that line up with `h`.
 */
export function decodeProblem(
  ising: IsingProblem | undefined,
  topologies: Map<string, CachedTopology>,
): { h: number[]; j: number[]; edges: number[] } {
  if (!ising) throw new MalformedProblem("job carries no ising problem");
  if (ising.encoding !== CoefficientEncoding.COEFFICIENT_ENCODING_I32 || ising.scale === 0) {
    throw new MalformedProblem("coefficients must be I32 with a positive scale");
  }
  if (ising.h.length % 4 !== 0) {
    throw new MalformedProblem("h length is not a multiple of 4");
  }
  if (ising.j.length % 4 !== 0) {
    throw new MalformedProblem("j length is not a multiple of 4");
  }

  const h = decodeMilli(ising.h, ising.scale);
  const j = decodeMilli(ising.j, ising.scale);

  let u: number[];
  let v: number[];
  let pos: Map<number, number> | undefined;
  if (ising.edges) {
    // Inline edges use dense 0..n-1 ids straight off the wire.
    u = ising.edges.u;
    v = ising.edges.v;
  } else if (ising.topologyHash && ising.topologyHash.length > 0) {
    const cached = topologies.get(Buffer.from(ising.topologyHash).toString("hex"));
    if (!cached) throw new MissingTopology("job references an unknown topology");
    u = cached.u;
    v = cached.v;
    pos = cached.pos;
  } else {
    throw new MalformedProblem("job carries neither edges nor a topology hash");
  }

  if (u.length !== v.length) throw new MalformedProblem("edge halves differ in length");
  if (u.length !== j.length) {
    throw new MalformedProblem(`${u.length} edges but ${j.length} couplings`);
  }
  const edges: number[] = [];
  for (let i = 0; i < u.length; i += 1) {
    const nu = u[i];
    const nv = v[i];
    if (nu === undefined || nv === undefined) {
      throw new MalformedProblem("edge halves differ in length");
    }
    let pu = nu;
    let pv = nv;
    if (pos) {
      const mappedU = pos.get(nu);
      const mappedV = pos.get(nv);
      if (mappedU === undefined || mappedV === undefined) {
        throw new MalformedProblem("edge references a node not in topology.nodes");
      }
      pu = mappedU;
      pv = mappedV;
    }
    if (pu >= h.length || pv >= h.length) {
      throw new MalformedProblem("edge references a node outside h");
    }
    if (pu === pv) {
      throw new MalformedProblem(`edge (${pu}, ${pv}) is a self-loop`);
    }
    edges.push(pu, pv);
  }
  return { h, j, edges };
}

/** Returns `numReads` all-(+1) solutions, scored by the WASM consensus scorer. */
function sample(h: number[], j: number[], edges: number[], numReads: number) {
  const spins = new Int8Array(h.length).fill(1);
  const energy = consensus.energyMilli(
    spins,
    Float64Array.from(h),
    Float64Array.from(j),
    Uint32Array.from(edges),
  );
  return Array.from({ length: numReads }, () => ({ spins, energy }));
}

/**
 * Writes one message and resolves once the stream has accepted it.
 *
 * grpc-js `write` is callback-based and returns a backpressure boolean.
 * Wrapping it in a promise lets the session await ordering rather than track
 * it, which is what removes the need for an outbound queue.
 */
function write(
  stream: ClientDuplexStream<MinerMsg, CoordMsg>,
  msg: Partial<MinerMsg>,
): Promise<void> {
  return new Promise((resolve, reject) => {
    stream.write(msg as MinerMsg, (e: Error | null | undefined) =>
      e ? reject(e) : resolve(),
    );
  });
}

/** True when this job's generation has already been abandoned by Cancel. */
function isCancelled(generation: bigint, abandonedGeneration: bigint): boolean {
  // Generation 0 is mempool: SPEC section 5, never cancelled.
  return generation !== 0n && abandonedGeneration !== 0n && generation <= abandonedGeneration;
}

/**
 * Reads `--name <value>` from argv. A value that is missing or itself starts
 * with `--` is invalid (so `--miner-id --capabilities` is not a miner id).
 */
function readFlag(
  argv: string[],
  name: string,
): { kind: "missing" } | { kind: "invalid" } | { kind: "ok"; value: string } {
  const i = argv.indexOf(name);
  if (i < 0) return { kind: "missing" };
  const value = argv[i + 1];
  if (value === undefined || value.startsWith("--")) return { kind: "invalid" };
  return { kind: "ok", value };
}

/** The solver side of the bidirectional stream. */
class Session {
  private topologies = new Map<string, CachedTopology>();
  private sessionSweeps = DEFAULT_NUM_SWEEPS;
  private jobsDone = 0n;
  private abandonedGeneration = 0n;
  private sawWelcome = false;
  private configured = false;
  private sawShutdown = false;

  constructor(
    private readonly minerId: string,
    private readonly stream: ClientDuplexStream<MinerMsg, CoordMsg>,
  ) {}

  get receivedWelcome(): boolean {
    return this.sawWelcome;
  }

  get receivedShutdown(): boolean {
    return this.sawShutdown;
  }

  private send(msg: Partial<MinerMsg>): Promise<void> {
    return write(this.stream, msg);
  }

  async hello(token: string): Promise<void> {
    await this.send({
      hello: {
        minerId: this.minerId,
        sessionToken: token,
        capabilities: capabilities(),
      },
    });
  }

  private async status(): Promise<void> {
    await this.send({
      status: {
        minerId: this.minerId,
        utilization: 0,
        jobsDone: this.jobsDone,
        abandonedGeneration: this.abandonedGeneration,
        samplerStats: {},
        limitReached: false,
      },
    });
  }

  /** Rejects one job and refunds the credit it consumed. */
  private async reject(jobId: Uint8Array, reason: RejectReason): Promise<void> {
    await this.send({ reject: { jobId, reason } });
    await this.send({ jobRequest: { credits: 1 } });
  }

  private async handleJob(job: Job): Promise<void> {
    const jobId = job.jobId;

    if (isCancelled(job.generation, this.abandonedGeneration)) {
      // SPEC section 5: no Result for a generation already cancelled. Refund
      // the credit so the coordinator's consume-on-dispatch pool does not leak.
      await this.send({ jobRequest: { credits: 1 } });
      return;
    }

    if (job.kind !== JobKind.ISING_SAMPLE) {
      await this.reject(jobId, RejectReason.UNSUPPORTED_KIND);
      return;
    }
    // deadlineMs is an absolute unix timestamp; 0 means no deadline.
    const deadline = job.deadlineMs;
    if (deadline !== 0n && deadline < BigInt(Date.now())) {
      await this.reject(jobId, RejectReason.EXPIRED);
      return;
    }

    let decoded;
    try {
      decoded = decodeProblem(job.ising, this.topologies);
      checkBetaLadder(job.ising?.betaRange, job.ising?.betaSchedule ?? 0);
    } catch (e) {
      await this.reject(
        jobId,
        e instanceof MissingTopology ? RejectReason.TOPOLOGY_MISSING : RejectReason.MALFORMED,
      );
      return;
    }

    if (decoded.h.length > MAX_NODES || decoded.j.length > MAX_EDGES) {
      await this.reject(jobId, RejectReason.TOO_LARGE);
      return;
    }

    const numReads = job.ising?.numReads || 1;
    const started = process.hrtime.bigint();
    const solutions = sample(decoded.h, decoded.j, decoded.edges, numReads);
    const deviceUs = (process.hrtime.bigint() - started) / 1000n;

    this.jobsDone += 1n;
    await this.send({
      result: {
        jobId,
        salt: new Uint8Array(),
        nonce: new Uint8Array(),
        solutions: solutions.map((s) => ({
          spins: consensus.encodeSpinsPacked(s.spins),
          energyMilli: s.energy,
          values: [],
        })),
        meta: {
          reads: numReads,
          // A per-job pin wins; otherwise the session-wide budget the
          // coordinator set through Configure.backend_toml.
          sweeps: job.ising?.numSweeps || this.sessionSweeps,
          deviceAccessTimeUs: deviceUs,
          qpuAccessUs: 0n,
          extra: {},
        },
      },
    });
    await this.send({ jobRequest: { credits: 1 } });
  }

  /** Says why the session ends, closes the stream, and returns the exit code. */
  private async fatal(exitCode: number, reason: string): Promise<number> {
    process.stderr.write(`error: ${reason}\n`);
    await this.send({ fatal: { exitCode, reason, restartRequired: false } });
    this.stream.end();
    return exitCode;
  }

  /** Dispatches one coordinator message. Returns an exit code to stop. */
  async handle(msg: CoordMsg): Promise<number | undefined> {
    if (msg.welcome) {
      if (msg.welcome.protocolVersion !== PROTOCOL_VERSION) {
        return this.fatal(
          ExitCode.CONFIG_INVALID,
          `unexpected protocol version in Welcome: ${msg.welcome.protocolVersion}`,
        );
      }
      this.sawWelcome = true;
      return undefined;
    }

    if (msg.configure) {
      // A ladder that is not valid ends the session, on the first Configure
      // and on a later one.
      try {
        checkBetaLadder(msg.configure.betaRange, msg.configure.betaSchedule);
      } catch (e) {
        return this.fatal(ExitCode.CONFIG_INVALID, (e as Error).message);
      }
      // Only the first Configure starts the session. A later one resets the
      // beta ladder defaults.
      if (this.configured) {
        return undefined;
      }
      this.configured = true;
      this.sessionSweeps = numSweepsFromToml(msg.configure.backendToml ?? "");
      await this.send({ ready: {} });
      // Open the pipeline to the depth the coordinator asked for.
      await this.send({ jobRequest: { credits: msg.configure.queueDepth || 3 } });
      return undefined;
    }

    if (msg.topology) {
      const topo: Topology = msg.topology;
      const pos = new Map<number, number>();
      const nodes = topo.nodes ?? [];
      for (let i = 0; i < nodes.length; i += 1) {
        const id = nodes[i];
        if (id === undefined) continue;
        pos.set(id, i);
      }
      this.topologies.set(Buffer.from(topo.hash).toString("hex"), {
        u: topo.edges?.u ?? [],
        v: topo.edges?.v ?? [],
        pos,
      });
      return undefined;
    }

    // SetTarget/adapt has no JavaScript binding in the wasm package, so this
    // mock cannot resolve a sampling budget from max_energy_milli. A real
    // solver would call the same adapt math the Rust path uses.
    if (msg.setTarget) return undefined;

    if (msg.job) {
      await this.handleJob(msg.job);
      return undefined;
    }

    if (msg.cancel) {
      // Every job at or below maxGeneration is abandoned. The watermark is
      // monotonic, so a later lower Cancel cannot revive an earlier one.
      if (msg.cancel.maxGeneration > this.abandonedGeneration) {
        this.abandonedGeneration = msg.cancel.maxGeneration;
      }
      await this.status();
      return undefined;
    }

    if (msg.ping) {
      await this.status();
      return undefined;
    }

    if (msg.getCapabilities) {
      await this.send({
        capabilities: capabilities(),
      });
      return undefined;
    }

    if (msg.shutdown) {
      // Every earlier write was awaited, so half-closing here cannot drop a
      // queued Reject or JobRequest.
      this.sawShutdown = true;
      this.stream.end();
      return ExitCode.CLEAN;
    }

    return undefined;
  }
}

async function runSession(endpoint: string, minerId: string): Promise<number> {
  const token = process.env["QUIP_SESSION_TOKEN"];
  if (!token) {
    process.stderr.write("error: QUIP_SESSION_TOKEN unset\n");
    return ExitCode.TOKEN_REJECTED;
  }
  if (!endpoint.startsWith("unix://")) {
    process.stderr.write(`error: --quip-coordinator must be a unix:// path, got ${endpoint}\n`);
    return ExitCode.CONFIG_INVALID;
  }

  const client = new MinerServiceClient(
    `unix:${endpoint.slice("unix://".length)}`,
    credentials.createInsecure(),
    {
      // A Unix socket has no hostname, so grpc would otherwise derive an
      // :authority from the socket path, which tonic rejects as malformed.
      "grpc.default_authority": "localhost",
    },
  );

  const stream = client.session();
  const session = new Session(minerId, stream);

  try {
    await session.hello(token);
    // ClientDuplexStream is a Node readable, so it iterates directly. This
    // replaces a data/end/error callback trio with ordinary control flow, and
    // an exception from handle() propagates instead of being swallowed by an
    // event handler.
    for await (const msg of stream) {
      const code = await session.handle(msg as CoordMsg);
      if (code !== undefined) return code;
    }
    if (!session.receivedWelcome) return ExitCode.TOKEN_REJECTED;
    if (!session.receivedShutdown) return ExitCode.INTERNAL_FATAL;
    return ExitCode.CLEAN;
  } catch (e) {
    process.stderr.write(`error: session failed: ${e instanceof Error ? e.message : e}\n`);
    return ExitCode.INTERNAL_FATAL;
  } finally {
    client.close();
  }
}

/** Every `--solve` key but `beta_schedule_type` is required (SPEC section 2). */
const SOLVE_KEYS = [
  "h",
  "j",
  "edges",
  "num_reads",
  "num_sweeps",
  "sweeps_per_beta",
  "beta_range",
  "seed",
] as const;
const OPTIONAL_SOLVE_KEYS = ["beta_schedule_type"] as const;

interface SolveProblem {
  h: number[];
  j: number[];
  edges: number[];
  numReads: number;
  numSweeps: number;
  sweepsPerBeta: number;
  betaRange: [number, number] | null;
  seed: number;
}

function solveInt(rec: Record<string, unknown>, key: string, minimum: number): number {
  const value = rec[key];
  if (typeof value !== "number" || !Number.isSafeInteger(value) || value < minimum) {
    throw new Error(`${key} must be an integer of at least ${minimum}`);
  }
  return value;
}

function numbers(rec: Record<string, unknown>, key: string): number[] {
  const value = rec[key];
  if (!Array.isArray(value) || !value.every((x) => typeof x === "number")) {
    throw new Error(`${key} must be an array of numbers`);
  }
  return value as number[];
}

/** Validates one `--solve` problem. Throws when it is malformed. */
export function parseSolveProblem(parsed: unknown): SolveProblem {
  if (parsed === null || typeof parsed !== "object" || Array.isArray(parsed)) {
    throw new Error("problem JSON must be an object");
  }
  const rec = parsed as Record<string, unknown>;
  const known = new Set<string>([...SOLVE_KEYS, ...OPTIONAL_SOLVE_KEYS]);
  for (const key of SOLVE_KEYS) {
    if (!(key in rec)) throw new Error(`missing key ${key}`);
  }
  for (const key of Object.keys(rec)) {
    if (!known.has(key)) throw new Error(`unknown key ${key}`);
  }
  const schedule = rec.beta_schedule_type ?? "geometric";
  if (schedule !== "geometric" && schedule !== "linear") {
    throw new Error(`unknown beta_schedule_type ${JSON.stringify(schedule)}`);
  }
  if (schedule === "linear") {
    // This sampler has no ladder, so it does not list linear-schedule.
    throw new Error("beta_schedule_type linear needs a solver that lists linear-schedule");
  }
  const h = numbers(rec, "h");
  const j = numbers(rec, "j");
  if (!Array.isArray(rec.edges)) throw new Error("edges must be an array");
  const edges: number[] = [];
  for (const pair of rec.edges) {
    if (!Array.isArray(pair) || pair.length !== 2) {
      throw new Error("each edge must be a [u, v] pair");
    }
    const [u, v] = pair as unknown[];
    if (!Number.isSafeInteger(u) || !Number.isSafeInteger(v)) {
      throw new Error("edge endpoints must be integers");
    }
    const nu = u as number;
    const nv = v as number;
    if (nu < 0 || nv < 0 || nu >= h.length || nv >= h.length) {
      throw new Error("edge references a node outside h");
    }
    if (nu === nv) throw new Error(`edge (${nu}, ${nv}) is a self-loop`);
    edges.push(nu, nv);
  }
  if (j.length * 2 !== edges.length) {
    throw new Error(`${edges.length / 2} edges but ${j.length} couplings`);
  }
  const range = rec.beta_range;
  if (
    range !== null &&
    !(Array.isArray(range) && range.length === 2 && range.every((x) => typeof x === "number"))
  ) {
    throw new Error("beta_range must be null or [hot, cold]");
  }
  if (range !== null) {
    const [hot, cold] = range as [number, number];
    if (!(hot > 0 && cold >= hot)) {
      throw new Error("beta_range needs hot above 0 and cold at least hot");
    }
  }
  return {
    h,
    j,
    edges,
    numReads: solveInt(rec, "num_reads", 1),
    numSweeps: solveInt(rec, "num_sweeps", 0),
    sweepsPerBeta: solveInt(rec, "sweeps_per_beta", 1),
    betaRange: range as [number, number] | null,
    seed: solveInt(rec, "seed", 0),
  };
}

function runSolve(): Promise<number> {
  return new Promise((resolve) => {
    const started = process.hrtime.bigint();
    const chunks: Buffer[] = [];
    process.stdin.on("data", (c) => chunks.push(c));
    process.stdin.on("end", () => {
      let problem: SolveProblem;
      try {
        problem = parseSolveProblem(JSON.parse(Buffer.concat(chunks).toString("utf8")));
      } catch (e) {
        process.stderr.write(`error: malformed problem JSON on stdin: ${e}\n`);
        resolve(ExitCode.CONFIG_INVALID);
        return;
      }
      try {
        const sampleStarted = process.hrtime.bigint();
        const solutions = sample(problem.h, problem.j, problem.edges, problem.numReads);
        const finished = process.hrtime.bigint();
        const timing = {
          sample_us: Number((finished - sampleStarted) / 1000n),
          total_us: Number((finished - started) / 1000n),
        };
        const sampler = {
          backend: BACKEND_NAMES[Backend.BACKEND_MOCK],
          algorithm: ALGORITHM_NAMES[Algorithm.ALGORITHM_SA],
          num_reads: problem.numReads,
          num_sweeps: problem.numSweeps,
          sweeps_per_beta: problem.sweepsPerBeta,
          beta_range: problem.betaRange,
          beta_schedule_type: "geometric",
          seed: problem.seed,
        };
        process.stdout.write(
          `${JSON.stringify(
            solutions.map((s) => ({
              spins: Array.from(s.spins),
              energy_milli: Number(s.energy),
              timing,
              sampler,
            })),
          )}\n`,
        );
        resolve(ExitCode.CLEAN);
      } catch (e) {
        process.stderr.write(`error: ${e instanceof Error ? e.message : e}\n`);
        resolve(ExitCode.INTERNAL_FATAL);
      }
    });
  });
}

async function main(): Promise<number> {
  const argv = process.argv.slice(2);

  if (argv.includes("--capabilities")) {
    const message = capabilities();
    process.stdout.write(`${JSON.stringify({
      ...Capabilities.toJSON(message) as object,
      backend: BACKEND_NAMES[message.backend],
      algorithm: ALGORITHM_NAMES[message.algorithm],
    })}\n`);
    return ExitCode.CLEAN;
  }
  if (argv.includes("--check")) {
    // No device to open. A real backend probes its hardware here and returns
    // 69 when the host cannot run it.
    return ExitCode.CLEAN;
  }
  if (argv.includes("--solve")) {
    return runSolve();
  }

  const coordinator = readFlag(argv, "--quip-coordinator");
  if (coordinator.kind === "invalid") {
    process.stderr.write("error: --quip-coordinator value must not start with --\n");
    return ExitCode.CONFIG_INVALID;
  }
  if (coordinator.kind === "missing") {
    process.stderr.write("error: --quip-coordinator required for session mode\n");
    return ExitCode.CONFIG_INVALID;
  }

  const miner = readFlag(argv, "--miner-id");
  if (miner.kind === "invalid") {
    process.stderr.write("error: --miner-id value must not start with --\n");
    return ExitCode.CONFIG_INVALID;
  }
  return runSession(coordinator.value, miner.kind === "ok" ? miner.value : `${BACKEND}-0`);
}

if (require.main === module) {
  main()
    .then((code) => {
      process.exitCode = code;
    })
    .catch((e: unknown) => {
      process.stderr.write(`error: ${e instanceof Error ? e.message : e}\n`);
      process.exitCode = ExitCode.INTERNAL_FATAL;
    });
}
