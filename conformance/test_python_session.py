import pytest
from family_oracle.digests import topology_order_digest
from quip.v1 import miner_pb2
from quip_solver_core import session
from quip_solver_core._core import ExitCode


def _sample_capabilities() -> miner_pb2.Capabilities:
    return miner_pb2.Capabilities(
        backend=miner_pb2.BACKEND_DWAVE_QPU,
        algorithm=miner_pb2.ALGORITHM_QUANTUM_ANNEAL,
        supported_kinds=[miner_pb2.ISING_SAMPLE],
        max_nodes=100,
        max_edges=200,
        protocol_version=3,
    )


def test_hello_requires_token(monkeypatch):
    monkeypatch.delenv("QUIP_SESSION_TOKEN", raising=False)
    with pytest.raises(session.MissingToken):
        session.build_hello("qpu-0", _sample_capabilities())


@pytest.mark.parametrize(
    ("caps", "scalars", "features", "native_hash"),
    [
        pytest.param(
            _sample_capabilities(),
            {"max_nodes": 100, "max_edges": 200},
            [],
            None,
            id="sample",
        ),
        pytest.param(
            miner_pb2.Capabilities(
                backend=miner_pb2.BACKEND_CPU,
                algorithm=miner_pb2.ALGORITHM_SA,
                supported_kinds=[miner_pb2.ISING_SAMPLE],
                features=["streaming"],
                protocol_version=3,
                native_topology_hash=b"\x01\x02",
            ),
            {},
            ["streaming"],
            b"\x01\x02",
            id="features-and-topology-hash",
        ),
    ],
)
def test_build_hello(monkeypatch, caps, scalars, features, native_hash):
    monkeypatch.setenv("QUIP_SESSION_TOKEN", "tok-abc")
    h = session.build_hello("qpu-0", caps)
    assert h.miner_id == "qpu-0"
    assert h.session_token == "tok-abc"
    assert h.capabilities.protocol_version == 3
    for field, value in scalars.items():
        assert getattr(h.capabilities, field) == value, field
    assert list(h.capabilities.features) == features
    if native_hash is None:
        assert not h.capabilities.HasField("native_topology_hash")
    else:
        assert h.capabilities.native_topology_hash == native_hash


def test_configure_defaults():
    c = miner_pb2.Configure()  # all zero
    cfg = session.session_config_from_configure("qpu-0", c)
    assert (
        cfg.queue_depth,
        cfg.idle_timeout_s,
        cfg.heartbeat_s,
        cfg.reconnect_window_s,
    ) == (
        3,
        300,
        15,
        60,
    )


def test_welcome_rejects_other_protocol_version():
    session.check_welcome(miner_pb2.Welcome(protocol_version=3))
    # Version 2 is refused too: a solver speaks one version.
    for other in (1, 2):
        with pytest.raises(session.BadWelcome) as ei:
            session.check_welcome(miner_pb2.Welcome(protocol_version=other))
        assert ei.value.version == other


def test_identity_names_match_the_rust_map():
    assert session.PROTOCOL_VERSION == 3
    assert session.BACKEND_NAMES == {
        miner_pb2.BACKEND_UNSPECIFIED: "unspecified",
        miner_pb2.BACKEND_CPU: "cpu",
        miner_pb2.BACKEND_CUDA: "cuda",
        miner_pb2.BACKEND_METAL: "metal",
        miner_pb2.BACKEND_ANE: "ane",
        miner_pb2.BACKEND_DWAVE_QPU: "dwave-qpu",
        miner_pb2.BACKEND_EXEC: "exec",
        miner_pb2.BACKEND_MOCK: "mock",
    }
    assert session.ALGORITHM_NAMES == {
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


def test_session_exit_codes_match_core():
    assert session.EXIT_CLEAN == ExitCode.CLEAN == 0
    assert session.EXIT_CONFIG_INVALID == ExitCode.CONFIG_INVALID == 64
    assert session.EXIT_CAPACITY == ExitCode.CAPACITY == 65
    assert session.EXIT_ENV_INCOMPATIBLE == ExitCode.ENV_INCOMPATIBLE == 69
    assert session.EXIT_INTERNAL_FATAL == ExitCode.INTERNAL_FATAL == 70
    assert session.EXIT_TOKEN_REJECTED == ExitCode.TOKEN_REJECTED == 77


def test_native_topology_hash_is_the_order_digest_of_the_sorted_graph():
    h = session.native_topology_hash([30, 10, 20], [(30, 20), (10, 20)])
    assert h == topology_order_digest([10, 20, 30], [(10, 20), (20, 30)])
    assert h != session.native_topology_hash([10, 20, 30], [(10, 20)])


def test_topology_fit_counts_lost_qubits_and_couplers_between_live_qubits():
    native_nodes, native_edges = [10, 30, 40], [(10, 30)]
    # Qubit 20 is lost with its two couplers; coupler 30-40 is lost on its own.
    fit = session.topology_fit(
        native_nodes,
        native_edges,
        [10, 20, 30, 40],
        [(10, 20), (20, 30), (10, 30), (40, 30)],
    )
    assert fit == (1, 1)
    assert session.topology_fit(native_nodes, native_edges, [10, 30], [(30, 10)]) == (
        0,
        0,
    )
