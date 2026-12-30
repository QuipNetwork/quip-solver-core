import math
import os
from collections.abc import Iterable, Sequence
from dataclasses import dataclass

from quip.v1 import miner_pb2

from quip_solver_core._core import families

# Protocol version this SDK speaks. Welcome.protocol_version must equal this.
PROTOCOL_VERSION = 3

# Feature string of a solver whose beta ladder can be linear.
LINEAR_SCHEDULE_FEATURE = "linear-schedule"

# Stable lowercase names for the wire identity enums. The strings are the
# quip_protocol::session maps (backend_name / algorithm_name).
BACKEND_NAMES: dict[int, str] = {
    miner_pb2.BACKEND_UNSPECIFIED: "unspecified",
    miner_pb2.BACKEND_CPU: "cpu",
    miner_pb2.BACKEND_CUDA: "cuda",
    miner_pb2.BACKEND_METAL: "metal",
    miner_pb2.BACKEND_ANE: "ane",
    miner_pb2.BACKEND_DWAVE_QPU: "dwave-qpu",
    miner_pb2.BACKEND_EXEC: "exec",
    miner_pb2.BACKEND_MOCK: "mock",
}
ALGORITHM_NAMES: dict[int, str] = {
    miner_pb2.ALGORITHM_UNSPECIFIED: "unspecified",
    miner_pb2.ALGORITHM_SA: "sa",
    miner_pb2.ALGORITHM_GIBBS: "gibbs",
    miner_pb2.ALGORITHM_QUANTUM_ANNEAL: "quantum-anneal",
    miner_pb2.ALGORITHM_FSA: "fsa",
    miner_pb2.ALGORITHM_MSA: "msa",
    miner_pb2.ALGORITHM_FLATIRON: "flatiron",
    miner_pb2.ALGORITHM_MPS: "mps",
    miner_pb2.ALGORITHM_MFA: "mfa",
    miner_pb2.ALGORITHM_SB: "sb",
    miner_pb2.ALGORITHM_BSB: "bsb",
    miner_pb2.ALGORITHM_GBSB: "gbsb",
    miner_pb2.ALGORITHM_GDSB: "gdsb",
    miner_pb2.ALGORITHM_GGDSB: "ggdsb",
    miner_pb2.ALGORITHM_HBSB: "hbsb",
    miner_pb2.ALGORITHM_HDSB: "hdsb",
    miner_pb2.ALGORITHM_SBQA: "sbqa",
    miner_pb2.ALGORITHM_TEDSB: "tedsb",
    miner_pb2.ALGORITHM_EXTERNAL: "external",
    miner_pb2.ALGORITHM_OTSUKA: "otsuka",
    miner_pb2.ALGORITHM_SAT: "sat",
    miner_pb2.ALGORITHM_GREEDY: "greedy",
    miner_pb2.ALGORITHM_PAIR_WORM: "pair-worm",
    miner_pb2.ALGORITHM_WEIGHTED_DIMER: "weighted-dimer",
    miner_pb2.ALGORITHM_FLOW: "flow",
    miner_pb2.ALGORITHM_TILE_WORM: "tile-worm",
    miner_pb2.ALGORITHM_GADGET_REPAIR: "gadget-repair",
    miner_pb2.ALGORITHM_ROUTING: "routing",
    miner_pb2.ALGORITHM_FLOW_LOOPS: "flow-loops",
    miner_pb2.ALGORITHM_DIPOLAR: "dipolar",
}

# Configure zeros mean "use the SDK default". These match
# quip_protocol::session::SessionConfig::from_configure.
DEFAULT_QUEUE_DEPTH = 3
DEFAULT_IDLE_TIMEOUT_S = 300
DEFAULT_HEARTBEAT_S = 15
DEFAULT_RECONNECT_WINDOW_S = 60
# Mirrors the Rust session loop's DEFAULT_NUM_SWEEPS in quip-solver-core.
DEFAULT_NUM_SWEEPS = 64


class MissingToken(Exception):
    pass


class BadWelcome(Exception):
    """Welcome.protocol_version is not what this SDK speaks."""

    def __init__(self, version: int):
        self.version = version
        super().__init__(f"unexpected protocol version in Welcome: {version}")


# Sysexits-style process exit codes (also carried on Fatal.exit_code).
EXIT_CLEAN = 0
EXIT_CONFIG_INVALID = 64
EXIT_CAPACITY = 65
EXIT_ENV_INCOMPATIBLE = 69
EXIT_INTERNAL_FATAL = 70
EXIT_TOKEN_REJECTED = 77


@dataclass
class SessionConfig:
    miner_id: str
    queue_depth: int
    idle_timeout_s: int
    heartbeat_s: int
    reconnect_window_s: int
    # Session-wide sampling budget from Configure.backend_toml, applied when a
    # job does not pin its own num_sweeps. Mirrors the Rust session loop's
    # num_sweeps_from_toml (default 64).
    num_sweeps: int


def build_hello(miner_id: str, capabilities: miner_pb2.Capabilities) -> miner_pb2.Hello:
    """Build the miner Hello, reading QUIP_SESSION_TOKEN from the env."""
    token = os.environ.get("QUIP_SESSION_TOKEN")
    if not token:
        raise MissingToken("QUIP_SESSION_TOKEN unset")
    return miner_pb2.Hello(
        miner_id=miner_id,
        session_token=token,
        capabilities=capabilities,
    )


def native_topology_hash(
    nodes: Iterable[int], edges: Iterable[tuple[int, int]]
) -> bytes:
    """The hash of a device's working graph for ``Capabilities.native_topology_hash``.

    It is the FAM-19 topology order digest of the graph with the qubits
    ascending and the couplers ``(min, max)`` ascending, the value the Rust
    session advertises for ``Sampler::native_topology``.
    """
    sorted_nodes = sorted({int(n) for n in nodes})
    sorted_edges = sorted(
        {(min(int(u), int(v)), max(int(u), int(v))) for u, v in edges}
    )
    return families.topology_order_digest(sorted_nodes, sorted_edges)


def topology_fit(
    native_nodes: Iterable[int],
    native_edges: Iterable[tuple[int, int]],
    nodes: Sequence[int],
    edges: Iterable[tuple[int, int]],
) -> tuple[int, int]:
    """How a session ``Topology`` fits on the device's working graph.

    Returns ``(missing_nodes, missing_edges)``: the qubits of the topology
    that the device lacks, and the couplers between two live qubits that it
    lacks. A coupler at a missing qubit counts under the qubit only. A miner
    refuses every lease and hash job on a topology that does not fit, with
    ``TOPOLOGY_MISMATCH``, in place of clamping the lost part.
    """
    live = {int(n) for n in native_nodes}
    couplers = {(min(int(u), int(v)), max(int(u), int(v))) for u, v in native_edges}
    missing_nodes = sum(1 for n in nodes if int(n) not in live)
    missing_edges = 0
    for u, v in edges:
        u, v = int(u), int(v)
        if u in live and v in live and (min(u, v), max(u, v)) not in couplers:
            missing_edges += 1
    return missing_nodes, missing_edges


def check_welcome(welcome: miner_pb2.Welcome) -> None:
    """Reject a Welcome whose protocol_version is not what this SDK speaks."""
    version = welcome.protocol_version
    if version != PROTOCOL_VERSION:
        raise BadWelcome(version)


def check_beta_ladder(
    message: miner_pb2.Configure | miner_pb2.IsingProblem,
    features: Iterable[str] = (),
) -> None:
    """Reject a beta range or a beta schedule that is not valid.

    ``message`` is a ``Configure`` or an ``IsingProblem``. Both carry the
    fields ``beta_range`` and ``beta_schedule``. Raises ``ValueError``. The
    caller answers it with ``Fatal`` and exit code 64 for a ``Configure``, and
    with ``Reject{MALFORMED}`` for a job. A solver that builds no ladder still
    owes the check, so that a coordinator gets one answer from every solver.
    """
    if message.HasField("beta_range"):
        hot, cold = message.beta_range.hot, message.beta_range.cold
        if not (math.isfinite(hot) and math.isfinite(cold) and 0 < hot <= cold):
            raise ValueError(
                "beta_range needs both ends finite, hot above 0, and cold at least hot"
            )
    schedule = message.beta_schedule
    if schedule == miner_pb2.BETA_SCHEDULE_LINEAR:
        if LINEAR_SCHEDULE_FEATURE not in features:
            raise ValueError(
                f'BETA_SCHEDULE_LINEAR needs a solver that lists "{LINEAR_SCHEDULE_FEATURE}"'
            )
    elif schedule not in (
        miner_pb2.BETA_SCHEDULE_UNSPECIFIED,
        miner_pb2.BETA_SCHEDULE_GEOMETRIC,
    ):
        raise ValueError(f"unknown beta schedule value {schedule}")


def num_sweeps_from_toml(backend_toml: str) -> int:
    """Read the session-wide `num_sweeps` from `Configure.backend_toml`.

    Matches the Rust session loop: only a top-level key counts (a `num_sweeps`
    under a backend's own `[table]` belongs to that backend), and anything
    absent or unusable falls back to DEFAULT_NUM_SWEEPS.
    """
    for line in backend_toml.splitlines():
        stripped = line.split("#", 1)[0].strip()
        if stripped.startswith("["):
            # First table header ends the top-level scope.
            break
        key, sep, value = stripped.partition("=")
        if sep and key.strip() == "num_sweeps":
            try:
                n = int(value.strip())
            except ValueError:
                break
            if n > 0:
                return n
            break
    return DEFAULT_NUM_SWEEPS


def session_config_from_configure(
    miner_id: str, configure: miner_pb2.Configure
) -> SessionConfig:
    def d(v: int, default: int) -> int:
        return default if v == 0 else v

    return SessionConfig(
        miner_id=miner_id,
        queue_depth=d(configure.queue_depth, DEFAULT_QUEUE_DEPTH),
        idle_timeout_s=d(configure.idle_timeout_s, DEFAULT_IDLE_TIMEOUT_S),
        heartbeat_s=d(configure.heartbeat_s, DEFAULT_HEARTBEAT_S),
        reconnect_window_s=d(configure.reconnect_window_s, DEFAULT_RECONNECT_WINDOW_S),
        num_sweeps=num_sweeps_from_toml(configure.backend_toml),
    )
