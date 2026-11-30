# Changelog

This file documents changes to the Quip solver contract.

The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/).
This project follows [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## Unreleased

### Changed

- A later `Configure` in a version 3 session resets the beta ladder defaults
  and changes nothing else. The solver sends no second `Ready` and no second
  `JobRequest`, and it keeps the queue depth, the timers, and the backend
  configuration of the first `Configure`. Before this change, each
  `Configure` started the session again.
- `SPEC.md` defines the result of a version mismatch for every solver: the
  solver sends `Fatal` with exit code 64 and exits with code 64. A coordinator
  answers an unsupported version with `Welcome` on its latest version.
- `SPEC.md` states that the beta ladder does not apply to an `IQM_SAMPLE` job.
- The conformance driver sends the other supported version in its bad
  `Welcome` case, in place of version 1.
- `--solve` refuses a `beta_range` whose `hot` end is not greater than 0, or
  whose `cold` end is below `hot`, with exit code 64. The session already
  applied this rule. The `--solve` gate has the new case
  `reversed-beta-range`.
- `SPEC.md` states that a solver with no beta ladder still checks the range
  and the schedule.
- The case ID of FAM-45 is `families-add-no-protocol-version`. It was
  `protocol-version-stays-2-with-families`.

### Added

- The conformance driver sends the beta ladder cases in a version 3 session.
  The conformance section of `SPEC.md` lists them.
  `DriverReport::ladder_conformant` grades them, and `is_conformant` includes
  that grade. A version 2 session gets none of these messages.
- `drive_miner_bad_configure` and `DriverReport::bad_configure_conformant`.
  A solver that gets a `Configure` with a reversed range must send `Fatal`
  and exit with code 64 before it sends `Ready`.
- `quip_protocol::session::supports_beta_ladder`: true for a session version
  that carries the ladder fields and a later `Configure`.
- `QuipSampleParams.beta_schedule` in the C interface, with the constants
  `QUIP_BETA_SCHEDULE_GEOMETRIC` and `QUIP_BETA_SCHEDULE_LINEAR`. The field is
  the last one in the struct. Build a C solver again with the new header.
  Before this change, a C solver that listed `linear-schedule` got no
  schedule and ran geometric.
- `quip_solver_core.session.check_beta_ladder` in the Python package.

### Fixed

- The session exits with code 64 after a bad `Welcome`, a message before
  `Welcome`, or an invalid `Configure`, even when the coordinator closed the
  stream before the solver sent `Fatal`. It exited with code 0 in that case.
- The Python and TypeScript example miners send `Ready` for the first
  `Configure` only. They now check the beta ladder: a `Configure` that is not
  valid gives `Fatal` with exit code 64, and a job that is not valid gives
  `Reject` with `MALFORMED`.

### Removed

- The one-byte spin codec of protocol version 1: `encode_spins`,
  `decode_spins`, and `WireError::BadSpinByte` in `quip-protocol`, the
  `wire.encode_spins` and `wire.decode_spins` functions of the Python wheel,
  and `encodeSpins` and `decodeSpins` in the WASM package. Use the packed
  codec, which is the layout of `Solution.spins`.

## 0.0.18-rc1

Protocol version 3. It adds the beta ladder fields, so a coordinator can set
the beta range and the beta schedule for a whole session or for one model. A
solver built on this release speaks version 3 only. A coordinator supports
versions 2 and 3, as [the version 3 upgrade guide](docs/coordinator-upgrade-v3.md)
describes. Update the coordinator before the solvers. The default features do
not change.

### Added

- `miner.proto`: the message `BetaRange`, with the doubles `hot` and `cold`,
  in two new fields. `Configure.beta_range`, field 6, is the session default.
  `IsingProblem.beta_range`, field 18, is the range of one model and overrides
  the session default. The Rust, Python, and TypeScript bindings include them.
- `miner.proto`: the enum `BetaSchedule`, with the values
  `BETA_SCHEDULE_GEOMETRIC` = 1 and `BETA_SCHEDULE_LINEAR` = 2.
  `Configure.beta_schedule`, field 7, is the session default.
  `IsingProblem.beta_schedule`, field 19, is the schedule of one model and
  overrides the session default. An unspecified schedule is geometric. The
  Rust, Python, and TypeScript bindings include them.
- The session rejects a job with `MALFORMED` when its range or schedule is not
  valid. It sends `Fatal` with exit code 64 when the range or schedule in
  `Configure` is not valid. A range is valid when both ends are finite, `hot`
  is greater than 0, and `cold` is at least `hot`. A linear schedule is valid
  for a solver that lists `linear-schedule`.
- `quip_protocol::session::COORDINATOR_PROTOCOL_VERSIONS`, the versions 2 and 3
  that a coordinator accepts in `Hello`.
- `docs/coordinator-upgrade-v3.md`, the rules for a coordinator that supports
  both versions.

### Changed

- `PROTOCOL_VERSION` is 3 in the Rust and Python packages. A solver states
  version 3 in `Hello.capabilities` and `--capabilities`, and it rejects a
  `Welcome` that has any other version, version 2 included.
- The session sets `SampleParams.beta_range` and `SampleParams.schedule` from
  the new fields. Session jobs and leases had no range and were always
  geometric before.
- The conformance driver accepts a solver on version 2 or version 3 and sends
  `Welcome` with the version of the solver. The family case
  `hello-protocol-version-2` is now `hello-protocol-version`.
- The Python and TypeScript example solvers state version 3. They do not read
  the beta ladder fields.
- The generated Rust types `Configure` and `IsingProblem` have the new fields
  `beta_range` and `beta_schedule`. A literal that lists every field needs
  `beta_range: None` and `beta_schedule: 0`, or `..Default::default()`.

## 0.0.17

### Added

- A Rust solver can decline `ISING_GENERATE` leases. The new `Sampler::accepts_leases`
  method defaults to `true`. When it returns `false`, the solver lists only
  `ISING_SAMPLE`, advertises no generators and no generated families, and
  rejects a lease with `UNSUPPORTED_KIND`.
- The `--solve` output `sampler` object carries `beta_ladder`, with the `kind`,
  the `betas` the solve ran, and `reported_by`. `reported_by` is `"sampler"`
  when the sampler overrides the new `Sampler::beta_ladder` method, and `"sdk"`
  when the SDK built the ladder from the request. `beta_schedule_type` now
  equals the reported kind. A solver that lists `linear-schedule` must override
  the method. The `linear-schedule` conformance case requires
  `reported_by == "sampler"` and the linear ladder of the request, so a solver
  that lists the feature and runs another ladder, or reports none of its own,
  fails it (QUI-1833).
- A declaration that lists `generated` families is invalid for a sampler that
  declines leases. It fails with `DeclarationError::GeneratedWithoutLeases`.
- The conformance driver sends one lease to a solver that does not advertise
  `ISING_GENERATE`. It expects `Reject` with `UNSUPPORTED_KIND`.
- `Status` has two typed budget fields: `optional double headroom = 6`, the
  fraction of the budget still available from `0.0` to `1.0`, and
  `bool limit_reached = 7`. A Rust solver reports them through the new
  `Sampler::headroom` method, which returns `Option<Headroom>` and defaults to
  `None`. The session copies both fields into each `Status` without change, so
  it never clamps `fraction`. The conformance driver fails a solver that sends
  a `headroom` outside `0.0..=1.0`. It also fails a solver whose final `Status`
  reports `limit_reached` and that then accepts the next job instead of
  refusing it with `OVERLOADED` (QUI-1661).
- `SPEC.md` section 4 states how `SamplerMeta.device_access_time_us` and
  `qpu_access_us` differ, how a solver reports the cost of a cancelled or
  rejected job, and what `headroom` and `limit_reached` mean (QUI-1661).
- `--solve` accepts an optional `options` object. A solver lists the options it
  accepts, each with a name and a scalar type, in the new
  `Capabilities.solve_options` field 20. The field uses the new `SolveOption`
  and `OptionType` types. `--capabilities`, Hello, and `GetCapabilities` carry
  it. A Rust solver declares the list with the new `Sampler::solve_options`
  method, which defaults to none. The SDK exits 64 before sampling when an
  option is not listed or its value has another type. The sampler reads the
  checked values from the new `SampleParams::options` field. The conformance
  gate has the cases `option-valid`, `option-undeclared`, and
  `option-wrong-type` (QUI-2428).
- A new job kind, `IQM_SAMPLE = 4`, carries an integer quadratic model in the
  new `IqmProblem` message, `Job.iqm` field 8. Each variable has an inclusive
  upper bound and a lower bound of 0. The coefficients use the `IsingProblem`
  encoding rules. Each `Solution` returns the integer values in the new
  `values` field 4 (QUI-1663).
- A Rust solver serves the kind with the new `Sampler::accepts_iqm` and
  `Sampler::sample_iqm` methods. `accepts_iqm` defaults to `false`, and such a
  solver rejects an `IQM_SAMPLE` job with `UNSUPPORTED_KIND`. The SDK checks
  each returned assignment against the bounds and scores it (QUI-1663).
- `--solve` accepts an IQM form: `"problem": "iqm"` with `bounds`, `h`, `j`,
  and `edges`. Each read carries `values` in place of `spins`. A solver that
  does not list `IQM_SAMPLE` refuses the form with exit 64 (QUI-1663).
- `quip_protocol::scoring` has `iqm_energy_from_milli` and `iqm_energy_milli`.
  The Python `scoring.iqm_energy_milli` and the WebAssembly `iqmEnergyMilli`
  expose the second one (QUI-1663).
- The conformance driver sends one `IQM_SAMPLE` job in every session. It
  re-scores the values of a solver that lists the kind and checks the bounds.
  It expects `UNSUPPORTED_KIND` from any other solver. The `--solve` gate has
  the cases `iqm-solve`, `iqm-bounds-mismatch`, and `iqm-unsupported`
  (QUI-1663).
- The protocol has a calibrate exchange. A solver that lists the `calibrate`
  feature can get a `Calibrate`, `CoordMsg` field 10, after `Topology` and
  before the first job. It carries the family parameters, the reference
  instances, and a deadline. The solver answers with one `CalibrateDone`,
  `MinerMsg` field 10. It reports one of three outcomes, `DONE`, `FAILED`, or
  `DEADLINE_PASSED`, with an optional summary (QUI-2420).
- A Rust solver serves the exchange with the new `Sampler::accepts_calibrate`
  and `Sampler::calibrate` methods. The hook returns a `Calibration`, and the
  session applies it only when the hook returns before the deadline. A failure
  or a passed deadline keeps the current tuning, and the session continues. A
  solver without the feature answers `Calibrate` with outcome failed
  (QUI-2420).
- The conformance driver sends one `Calibrate` to a solver that lists
  `calibrate` and expects exactly one `CalibrateDone` by the deadline. The new
  `drive_miner_unlisted_calibrate` sends one to a solver without the feature
  and expects outcome failed (QUI-2420).
- A solver may refuse an option value of the listed type that it does not
  support. It exits 64 with a message that names the option and the value, or
  it runs and warns on stderr. The new `Sampler::check_option` method refuses a
  value with exit 64. The `option-valid` conformance case passes on a
  successful run or on exit 64 with a message on stderr (QUI-2428).

### Changed

- The release check no longer reports a license file as missing from the
  sdist when the file is present.
- `SPEC.md` section 3 defines the default start of a seeded SA run. When
  `start_beta_milli` is `0`, the run starts at the midpoint of the beta range
  in its ladder's spacing, and then descends to `beta_cold`.
- Every cargo, maturin, and wasm-pack build in CI and the Makefile now uses
  `--locked`. A build fails if `Cargo.lock` would change. It no longer picks a
  new set of dependencies. The one exception is `examples/rust`. CI patches it
  to the unpacked crates at run time, so it has no lockfile.

### Security

- The npm package requires `@grpc/grpc-js` 1.14.7 or later. Versions 1.14.0
  to 1.14.4 carry GHSA-m9gg-hp2v-232j and GHSA-f596-whhp-79r4. Both affect a
  grpc-js server, and this package ships a client, but the old range let a
  consumer resolve to an affected version.

## 0.0.16

### Added

- Python `families.Generator`, a descriptor admitted once on one topology.
  Its `generate(nonce)` builds the same instance as `families.generate`.
  Its `generate_batch(nonces, threads=0)` builds many nonces on Rust threads
  and returns a `SaltSkipped` object for each skipped salt.
- Python `Instance.node_ids_i64`, `edges_i64`, `h_i64`, and `j_i64`:
  little-endian `int64` bytes for `numpy.frombuffer`.

### Changed

- The solver contract does not change in this release. Generated instances and
  public Rust paths also stay the same.
- Shared types and helpers move into leaf modules, which removes the circular
  imports between modules in `quip-solver-core`, `ising-generators`,
  `quip-solver-conformance`, and the Python family oracle.
- The family vector files carry new source hashes, because the oracle's
  `canonical_json` moved to `conformance/family_oracle/canonical.py`.
- `families.generate`, `Instance.digest`, and `Instance.canonical_bytes`
  release the Python global interpreter lock while they build.
- With the `std` feature, a `BaseTopology` keeps the ice tile structure of each
  lattice after the first use, and later salts of the four ice families reuse
  it. The instances stay byte for byte the same.

## 0.0.15

### Changed

- The default session path generates every registered family revision for every
  binary. A sampler that declares no family now lists all eight canonical
  revision-1 families in `generated_families`. It also lists
  `FAMILY_CHACHA8_V1` in `generators`. The session regenerates each lease salt's instance and hands the
  sampler the plain graph, so a generic sampler such as simulated annealing mines
  a family topology. A declared claim for a family replaces the default for that
  family, and only a declared family reaches a binary's local lease path.
- The family gate skips every case of a listed revision when no reference params
  set admits and the binary's own advertised limits refuse at least one with
  code 13. It used to fail `supported-revision`.

## 0.0.14

### Added

- Lossless compact instance codecs and exact witness codecs for all eight canonical revision-1 families.
- Python `families.encode_instance`, `decode_instance`, `encode_witness`, and `decode_witness` exports.
- Python `CodecError(ValueError)` with stable error names. Descriptor failures still raise `AdmissionError`.
- Independent codec vectors and reproducible instance and witness size measurements.

## 0.0.13

A Python solver can check an explicit family job with the wheel alone.
`protocol_version` stays 2, and no digest changes.

### Added

- `families.descriptor_digest(family_id, revision, params, params_digest)`
  gives the FAM-18 descriptor digest of a descriptor. It runs the same code 3
  to 9 checks as `families.admit`. A `FamilyBinding` carries no descriptor
  digest, so a solver computes it with this function and passes the result to
  `families.validate_instance` (FAM-68). The solver needs no BLAKE3 code of
  its own.

## 0.0.12

The Python wheel gives the lease salts, the nonce of a salt, and the legacy
draw. A Python miner can now run lease jobs without its own copy of that code.
`protocol_version` stays 2. The nonce formula and the legacy draw,
`GENERATOR_ALGORITHM_BLAKE3_CHACHA8_V1`, do not change.

### Added

- The `quip_solver_core.lease` module, a binding to `quip_protocol::lease`.
  `lease.Lease` takes a serialized `IsingProblemGenerator` and checks it with
  `LeaseSpec::from_proto`. Its `salt`, `nonce`, and `index_of` methods give
  the values that the Rust session computes. `lease.derive_nonce` gives
  `BLAKE3(last_proof || miner || salt)`. `lease.draw` gives the legacy `h` and
  `j` milli values of a nonce on a topology given as node and edge lists.
- `quip_solver_core.LeaseError`, a `ValueError` with a stable `name` for each
  lease, topology, and draw fault.
- `conformance/test_lease.py` compares the Python salts, nonces, and draws
  with `golden_lease.json` and `golden_vectors.json`.

## 0.0.11

Structured generators build from the registered chip graph, and a solver that
reports its native working graph refuses a topology that the graph does not
host. The session now fills `Capabilities.native_topology_hash`, a field that
`miner.proto` already defines. `protocol_version` stays 2. The legacy draw,
`GENERATOR_ALGORITHM_BLAKE3_CHACHA8_V1`, does not change, so runtime 119
validators verify the same proofs.

### Added

- `Sampler::native_topology`, a defaulted method that returns the working graph
  of the device as a `NativeTopology`, or `None` for a backend without a fixed
  graph. The session reads it once after the device opens. It advertises the
  graph's hash as `Capabilities.native_topology_hash` in `Hello` and in the
  `GetCapabilities` reply. The hash is the FAM-19 topology order digest of the
  graph with the qubits ascending and the couplers `(min, max)` ascending.
  When a `Topology` names a qubit or a coupler that the graph lacks, the
  session logs the two counts and refuses every lease and every `topology_hash`
  job on that topology with `TOPOLOGY_MISMATCH`. A sampler that reports no
  native graph skips the check, so a miner that clamps keeps doing so.
  Inline jobs are not affected. `--capabilities` runs with the device closed
  and carries no hash.
- The Python wheel: `session.native_topology_hash(nodes, edges)` and
  `session.topology_fit(native_nodes, native_edges, nodes, edges)`, so a Python
  miner advertises the same hash and applies the same refusal as a Rust solver,
  and `families.topology_order_digest(nodes, edges)`, the FAM-19 digest.
- Tests that build the twisted-ice-dimer recipes on the Advantage2_system1
  working graph of 2026-11-11, which is the 2026-09-21 snapshot minus the 15
  qubits and 2 couplers that the chip lost, and check that every tile, pair, and
  edge of the output exists on that graph. Tests that a tile with one lost
  qubit or one lost coupler is not a tile, and that a pair needs both qubits
  and their coupler.

### Changed

- The `quip/twisted-ice-dimer@1` contract states how the construction responds
  to a smaller topology. The tile count and the weak-coupler count scale with
  the topology. The pair count stays fixed at `pairs`, with the admission bound
  `floor(n / 2)` and code 14 for a salt whose walk falls short. The
  construction itself did not change, and the vectors are the same.
  `docs/topology-format.md` describes the one step that refreshes the
  registered topology after a chip change.

## 0.0.10

The CPU family algorithm values and a session shutdown fix. `miner.proto`
adds eight `Algorithm` values for the CPU family solvers. The miner now waits
for the HTTP/2 connection to write its final frames before the session returns.
If the miner cannot confirm the close, it exits 70. `protocol_version` stays 2.
The default features do not change.

### Added

- `miner.proto`: eight enum values for the CPU family solvers. Each CPU binary
  declares its own algorithm. The Rust, Python, and TypeScript bindings include
  them.

  | Value | Number | Name | Solver |
  | --- | --- | --- | --- |
  | `ALGORITHM_PAIR_WORM` | 22 | `pair-worm` | pair-aware worm postprocess for twisted ice with planted pairs |
  | `ALGORITHM_WEIGHTED_DIMER` | 23 | `weighted-dimer` | weighted-dimer sampler |
  | `ALGORITHM_FLOW` | 24 | `flow` | constructive orientation and min-cost circulation baselines |
  | `ALGORITHM_TILE_WORM` | 25 | `tile-worm` | tile-worm postprocess for charged and field ice |
  | `ALGORITHM_GADGET_REPAIR` | 26 | `gadget-repair` | routing gadget-repair postprocess |
  | `ALGORITHM_ROUTING` | 27 | `routing` | two-commodity routing attack |
  | `ALGORITHM_FLOW_LOOPS` | 28 | `flow-loops` | constrained loop search for adapted P and F-static |
  | `ALGORITHM_DIPOLAR` | 29 | `dipolar` | D-static string and loop search |

### Fixed

- Session shutdown no longer drops the final results and refunds. The runtime
  used to stop before the HTTP/2 connection wrote the last request frames, and
  the process still exited 0. Now the miner waits for the end of the request
  stream and the release of the socket. The wait ends at the shutdown grace
  deadline, but it lasts at least 500 ms, so a sampler that uses up the grace
  window does not cause a false failure. A clean session exits 70 when the wait
  ends before both signals arrive, when a socket read, write, flush, or
  shutdown fails, or when the connection releases the socket without a clean
  shutdown. Stream resets and HTTP/2 protocol errors from the coordinator stay
  undetected.

## 0.0.9

The canonical problem families. The registry adds `quip/defects-static@1` and
`quip/flow-static@1` with status `research`. The Python wheel adds the
`families` module, which builds the same canonical instance bytes as the Rust
generator. The release checks now fail when a crate or the wheel lacks a family
file. `docs/family-release.md` lists every family revision with its vector pin.
`protocol_version` stays 2, and the default features do not change.

### Added

- `scripts/check-crate-contents.sh` and `scripts/check-wheel-families.sh`, and
  `docs/family-release.md`. `make check-crate-publish` now fails when the
  `ising-generators` tarball lacks a family source file, when the
  `quip-solver-conformance` tarball lacks a registered vector file, or when a
  crate is over the crates.io limit of 10 MiB. `make check-python-dist` now
  fails when the wheel lacks the `families` module or lists a set of families
  that differs from the registry. The release document lists every family
  revision with its vector pin, the package versions, the upgrade order, and
  the version 2 negotiation.
- The `families` module of the Python wheel. Import it with
  `from quip_solver_core import families`. It builds the canonical instance of a
  family lease from the topology and the nonce, so a Python miner produces the
  same bytes as the Rust generator. The functions are `supported`,
  `params_digest`, `admit`, `generate`, `validate_instance`, and `feasible`. The
  `Instance` class holds the canonical fields with the integer milli
  coefficients. Family faults raise `FamilyError` or one of its subclasses
  `AdmissionError`, `SaltSkipped`, `InstanceInvalid`, and `GeneratorDefect`.
  Each carries `code` and `name`.
- `ising_generators::registry::CONTRACTS`, the list of every family contract
  that the crate provides.
- `quip/defects-static@1`, a registered family with status `research` and class
  `hard`. It selects a low physical energy square-ice state on the native layout
  of `quip/polariton-static`. Each link is a dipolar island at its midpoint, and
  the couplings come from a table with the oracle calibration. The instance keeps
  the pairs of links that share a vertex, because only those pairs are couplers of
  the layout. The metadata stores the exact magnitude of the dropped pairs and the
  table commitment, and the observables report the truncation bound of the table. The request has balanced charges, obstacles that a
  route may not enter, and pinned boundary links. A charge penalty and a pin
  penalty with a checked weight make every infeasible state cost more than every
  feasible state. The parameters are the Zephyr shape, `side` of 2 or 3, `pairs`,
  `obstacles`, `pins`, `field_x`, and `field_y`. The metadata uses the kinds 4 and
  5 of the polariton family and the new kind 8, `defects`. A route is checked as
  combinatorial evidence and never changes `feasible`. The observables report
  `InsufficientPhysicalEvidence`, so the family makes no claim about a device, and
  sides 4, 6, 8, and 12 wait on a calibrated record. The contract is
  `docs/families/quip-defects-static-1.md`, the vectors are `defects.json`, and
  the Rust contract is `ising_generators::defects::DEFECTS_V1`.
- `quip/flow-static@1`, a registered family with status `research` and class
  `hard`. It is the adapted active-flow task on the native layout of
  `quip/polariton-static`. One unit of flow runs along every link, each vertex has
  a label, and the objective is the cost of the links that point against their
  requested direction. The `4 (L - 1)` boundary vertices of degree 3 get the
  labels `+1` and `-1` in equal numbers from a shuffle, with 4 tries before code
  14. A charge penalty with a checked weight makes every infeasible state cost
  more than every feasible state. The parameters are the Zephyr shape, `side`
  from 2 to 64, and `cost_half_max`. The metadata uses the kinds 4 and 5 of the
  polariton family and the new kind 9, `flow`. The function `flow_network` returns
  the supplies, the arcs, the targets, and the costs for a min-cost circulation
  baseline, and the family has no solver. The registered recipes are `l4`, `l6`,
  `l8`, and `l12` on the live z(12, 4) topology. The recipe `l12` gives code 12,
  because the live topology has no fully alive window above side 9. The contract
  is `docs/families/quip-flow-static-1.md`, the vectors are `flow.json` with the
  sections `cases`, `flow_witnesses`, `networks`, `flow_recipes`, and
  `admission`, and the Rust contract is `ising_generators::flow::FLOW_V1`.

## 0.0.8

The greedy algorithm value. `miner.proto` adds `ALGORITHM_GREEDY`, named
`greedy`, for a greedy-descent postprocess solver. The test suite is smaller and
faster. `protocol_version` stays 2, and the default features do not change.

### Added

- `miner.proto`: the enum value `ALGORITHM_GREEDY` = 21, named `greedy`, for a
  solver that runs a zero-temperature greedy descent, such as a postprocess of
  supplied states. The Rust, Python, and TypeScript bindings include it.

### Changed

- The test suite is smaller and faster. No public interface changed. Rust test
  functions went from 1093 to 685 and Python test functions from 182 to 121.
  Tests that differed only in their inputs became one table test per behavior,
  with a label per row, and the change removes tests whose assertions another
  test already made. The Rust test binaries now finish in about 40 seconds of test
  time, down from 171 seconds in the last pipeline before this change.
  Integration tests locate the example binaries that `cargo test` already built
  instead of running a nested `cargo build` in every test. The ising-generators
  tests decode the live topology once per test binary, and the slow sweeps in
  the twisted dimer, two commodity, polariton, square oracle, and topology blob
  tests use pinned nonces, a precomputed charge set, and two committed gzip
  fixtures. The full 32-nonce twisted dimer sweep stays as an ignored test. The
  conformance driver's unit tests reach the lease budget and the stderr drain
  wait through `pub(crate)` parameters. The production values did not change.
  When a miner process exits before the gate accepts any connection, the gate
  reports the never-connected outcome at once instead of after the outcome
  timeout. The Python oracle decodes the live blob once per process.
  `make test` runs the ising-generators suite once and the `cli` feature test
  on its own. The coverage table in `docs/family-conformance.md` cites the
  merged test names.

## 0.0.7

The SAT algorithm value, a way to decline a job, and the polariton family.
`miner.proto` adds `ALGORITHM_SAT` and the reject reason `NO_SOLUTION`, and
`SampleError` adds the `Declined` variant. `ising-generators` adds
`quip/polariton-static` revision 1 and the dipolar coefficient tables.
`protocol_version` stays 2, and the default features do not change.

### Added

- `miner.proto`: the enum value `ALGORITHM_SAT` = 20, named `sat`, for a solver
  that encodes the problem as Boolean satisfiability and runs a SAT solver. The
  first is the strong-layer baseline on synthetic ice. The Rust, Python, and
  TypeScript bindings include it.
- `miner.proto`: the reject reason `NO_SOLUTION` = 11. A solver sends it when it
  ran and has no solution to report for the instance, such as an UNSAT verdict.
- `SampleError::Declined(String)`, which maps to `NO_SOLUTION`. The session
  continues after a declined job. A lease salt that ends with it produces no result.
  A backend that matches `SampleError` exhaustively needs a new arm.
- `quip/polariton-static@1`, a registered family with status `research` and the
  first `hard` family. An open square-link lattice of side `L` sits natively on
  Zephyr cells, where each vertex is a cell K4 and each link is one shared segment
  qubit. The interior vertices carry balanced charges of `+2`, `-2`, and `0`, and
  the instance holds the charge penalty `(U / 2) * (Q - q)^2` with `U` of 250
  milli. A witness is valid only when every labeled charge holds. The charges draw
  from a ChaCha8 stream with at most four tries, and a salt whose four draws
  all fail the request check gives code 14. The metadata uses the registered kinds 4 and 5. The
  contract registers three parameter sets on z(12, 4) as recipes, `l4`, `l8`, and
  `l9`. A static pattern does not show optical preparation, retention, or
  transport. The family has no research cohort. The contract is
  `docs/families/quip-polariton-static-1.md`, the vectors are `polariton.json`,
  and the Rust contract is `ising_generators::polariton::POLARITON_V1`. The new
  hook `family::feasible` and the `feasible` field of `Construction` let a `hard`
  family state its feasibility constraint. The coordinator does not call the hook
  yet. The `--family` gate sends the revision the `routing-small` topology.
- `ising_generators::dipolar`: exact integer coefficient tables for axis-aligned
  square ice. A validator checks each entry with integers. The module also has the
  truncation bound, BLAKE3 digests, and `physical_status`. No result of
  `physical_status` is a physical-validation success. `docs/dipolar-numerics.md`
  has the formula and the `u128` bound.

## 0.0.6

Topology blob files and four ice families. `ising-generators` adds the ice tile
structure, the `quip/ice-glass`, `quip/twisted-ice-dimer`, `quip/charged-ice`,
and `quip/ice-fields` revision 1 constructions, and the optional `blob` and `cli`
features. The conformance crate adds their contracts and vectors.
`protocol_version` stays 2, and the default features do not change.

### Added

- The `--family` gate of `quip-solver-drive` also sends explicit family jobs for
  each revision that a binary lists in `accepted_families` and that has a reference
  contract. It adds five cases after the lease cases: `explicit-supported`,
  `explicit-digest-mismatch`, `explicit-metadata-invalid`,
  `explicit-params-out-of-bounds`, and `explicit-topology-hash-form`. Each explicit
  job must return exactly one credit. A binary that lists no accepted revision gets
  the same report as before.
- Each `ReferenceRevision` of `quip-solver-conformance` has a `topology` field, the
  base topology the `--family` gate sends for that revision. The layered revisions
  keep `T_SPARSE`. `quip/ice-glass@1` uses `z12-zephyr`, the other three ice
  revisions use `z22-zephyr`, and `quip/two-commodity-routing@1` uses
  `routing-small`, so these revisions pass `supported-revision` instead of failing
  with admission code 12. The gate sends a new `Topology` message with its
  own hash when a revision needs a topology that the session does not hold.
- `miner.proto`: the enum value `ALGORITHM_OTSUKA` = 19, named `otsuka`, for the
  Otsuka cluster anneal. The Rust, Python, and TypeScript bindings include it.
- The topology blob format, defined in `docs/topology-format.md`. A `.bin.gz` file
  holds an explicit topology or a Zephyr lattice minus removals.
- `ising-generators` features `blob` and `cli`. The `blob` feature is `no_std` and
  adds `ising_generators::blob::{encode, decode, Body, Topology, BlobError}`. It
  depends on `miniz_oxide`. The `cli` feature adds the `quip-topology` binary, with
  `encode` and `decode [--expand]`, and depends on `serde_json`. The default
  features do not change.
- `python -m family_oracle topology encode|decode`, the Python codec for the same
  format.
- `quip_solver_conformance::{topology, topology_bytes, t_sparse, TopologyError,
  TOPOLOGY_FILES, TOPOLOGY_INDEX}`. They decode the embedded topology files.
- SC-8 ice structure in `ising-generators`: the FAM-24 shuffle, ice tile candidates
  from Zephyr coordinates or adjacency, a maximum edge-disjoint tile selection in a
  fixed order, and the vectors `ice_structure.json` with the archived tile fixtures.
- `quip/ice-glass@1`, a registered family with status `research`. It plants
  edge-disjoint ice tiles in a spin glass and hides them with a random gauge. The
  parameters are the Zephyr shape and `glass_milli`. The metadata holds the tiles
  and the gauge. The contract is `docs/families/quip-ice-glass-1.md`, the vectors
  are the `cases` of `ice_structure.json`, and the Rust contract is
  `ising_generators::ice::ICE_GLASS_V1`. The research cohort is not regenerated.
- `quip/twisted-ice-dimer@1`, a registered family with status `research`. It gives
  each ice tile its own local gauge, adds a weak signed layer, and sets disjoint
  ferromagnetic pairs. The parameters are the Zephyr shape, `weak_milli`, and
  `pairs`. The metadata holds the tiles, the local gauges, and the pairs. The
  contract registers three parameter sets on z(12, 4) as recipes. The contract is
  `docs/families/quip-twisted-ice-dimer-1.md`, the vectors are `twisted_dimer.json`,
  and the Rust contract is `ising_generators::ice::TWISTED_DIMER_V1`. The gauge
  obstruction diagnostic `gauge_obstructions` describes an instance and never
  decides acceptance. The research cohort is not regenerated.
- `quip/charged-ice@1`, a registered family with status `research`. It gives each
  ice tile a local gauge and a prescribed synthetic charge of `0`, `+2`, or `-2`, writes
  the squared charge penalty into the couplings, the fields, and the offset, and
  adds a weak signed background. The parameters are the Zephyr shape,
  `scale_milli`, `background_milli`, and `charged_per_256`. The metadata holds the
  tiles, the local gauges, and the tile charges (kind 6). The contract registers
  one parameter set on z(12, 4) as a recipe. The contract is
  `docs/families/quip-charged-ice-1.md`, the vectors are `ice_charge.json`, and the
  Rust contract is `ising_generators::ice::CHARGED_ICE_V1`. The tile charges are
  synthetic and the family is not adapted. The diagnostic `charge_defects` never
  decides acceptance. The research cohort is not regenerated.
- `quip/ice-fields@1`, a registered family with status `research`. It is the
  globally gauged glass of `quip/ice-glass@1` with a sparse random field on
  `n / field_divisor` of the nodes that sit in exactly two selected tiles. The
  field is a drawn sign times the gauge, so a verifier cannot check its sign. The
  parameters are the Zephyr shape, `glass_milli`, `field_milli`, and
  `field_divisor`. The metadata is the ice-glass metadata. A nonce whose tile
  selection has too few eligible nodes gives code 14 and the miner skips the
  salt. The contract registers two parameter sets on z(12, 4) as recipes. The
  contract is `docs/families/quip-ice-fields-1.md`, the vectors are
  `ice_fields.json`, and the Rust contract is
  `ising_generators::ice::ICE_FIELDS_V1`. The research cohort is not regenerated.
- `quip/two-commodity-routing@1`, a registered family with status `research`. It
  is a two-commodity unit routing problem on a Manhattan-street template of
  Zephyr cells. The parameters are the Zephyr shape and `pairs_divisor`. The
  terminals draw from a ChaCha8 stream with at most four tries, and a salt with
  no routable terminals gives code 14 and the miner skips it. The metadata is the
  new kind 7, `routing`. The diagnostic `routing_defects` never decides
  acceptance. On the live z(12, 4) topology the template equals the template of
  the research generator. The contract registers one parameter set on z(12, 4) as
  a recipe. The contract is `docs/families/quip-two-commodity-routing-1.md`, the
  vectors are `two_commodity.json`, and the Rust contract is
  `ising_generators::routing::ROUTING_V1`. The research cohort is not regenerated.
- `ising_generators::square` and `ising_generators::witness`: the shared primitives
  for link-based families on a square lattice. The lattice is periodic or open with
  `2 <= L <= 64`. The charge of a vertex comes directly from the spins. A charge request has
  a shape check and a compatibility check. A witness holds packed bytes with labeled
  constraints and a canonical identity under the symmetries that preserve the
  request. A malformed request gives `WitnessError::Request` before any byte
  check, so `constraints` and `symmetries` return a `Result`. The modules register
  no family. The contract is `docs/square-links.md`.

### Changed

- The family vectors store each topology as a file under
  `crates/quip-solver-conformance/vectors/topologies/`, with `index.json`. A
  topology field in a vectors file is now a path. The `vectors_blake3` pins of
  `vectors/restricted-field@1` and `vectors/uniform-field@1` in `registry.json`
  changed because the topology field became a file reference. The instance bytes
  did not change. The Rust tests load `T_SPARSE` from the shared file.

## 0.0.5

The wire fields for problem families, and the declaration that advertises
them. A solver session admits and expands family leases for the revisions that
it generates. The default output and bytes of a solver that declares nothing do
not change. A solver that accepts a family checks the binding of each explicit
job before its sampler sees the metadata. `protocol_version` stays 2, and old
encodings do not change.

### Added

- `miner.proto`: the enum values `GENERATOR_ALGORITHM_FAMILY_CHACHA8_V1` = 2
  and `FAMILY_UNSUPPORTED` = 10. The messages `FamilyDescriptor`,
  `FamilyBinding`, and `FamilySupport`. The fields
  `IsingProblemGenerator.family` at tag 8, `IsingProblemGenerator.topology_order_digest`
  at tag 9, `IsingProblem.family` at tag 17, `Capabilities.solver_id` at tag 17,
  `Capabilities.generated_families` at tag 18, and `Capabilities.accepted_families`
  at tag 19. The Rust, Python, and TypeScript bindings include them.
- `quip_protocol::family::reject_reason` and `CodePhase`, behind the
  `session` feature. They map a family rejection code to a wire reject reason.
- `Sampler::declaration`, `families::{Declaration, FamilyClaim, FamilyList,
  FamilyTable, DeclarationError}`, and `capabilities_for`. A Rust solver
  declares its `solver_id` and family lists, and the session advertises them
  in `Hello` and `GetCapabilities`.
- `quip_protocol::family::{SolverIdClass, solver_id_class, entry_claims,
  support_code}`.
- The `--capabilities` keys `solverId`, `generatedFamilies`, and
  `acceptedFamilies`. Each key is absent when its list is empty.
- `ising_generators::family`: family constructions and canonical instance generation.
- `Contract.construction`, and `FamilyTable::{generated_contract, accepted_contract}`.
- `DeclarationError::{NoConstruction, InvalidLabel}`.
- `FamilyLease`, `Lease::family`, and `LeaseSink::skip`. A local sampler reads the
  family inputs of a lease and reports a skipped salt.
- `Generator::FamilyChacha8V1`, `LeaseError::DescriptorMissing`, and
  `VerifyError::FamilyLease`.
- `families::{FamilyContext, FamilySource}`, `Sampler::accepts_family_metadata`,
  and `Sampler::sample_family`. A sampler that opts in gets the validated family
  structure of a lease salt or an explicit job. The session then feeds every
  job through `sample_stream_warm`, so a sampler that overrides `sample_stream`
  must also override `sample_stream_warm`.
- `WarmStreamJob.family`. It holds the context for an opted-in sampler.
- `ising_generators::instance::InstanceParts::check_bounds`, the bounds step of `Instance::new`.
- `quip_solver_conformance::families`, with the `layered` module. The module holds
  `LAYERED`, `UNIFORM_FIELD`, `example_size_bounds`, `TIGHT_LIMITS`, `UNIFORM_V1`,
  and `RESTRICTED_V1`. The instance checker adds `export_instances`,
  `parse_vector_cases`, `first_diff`, `compare`, and `check_case`. It also adds the
  types `VectorCase`, `ExpectedSalt`, `Expected`, `Component`, `FirstDiff`, and
  `CaseMismatch`. A mismatch names the first differing component of the instance bytes.
- `FAMILY_LAYERED` and `vectors/families/layered.json`, the oracle vectors for the
  layered construction. Their provenance is `test-construction`.
- `quip-solver-drive --family <solver-binary> unix://<socket>`, the family gate.
  It grades the session cases and ten cases for each reference revision.
- `families::{drive_miner_family, FamilyReport, FamilyCase, ReferenceRevision,
  REFERENCE_REVISIONS, reference_revision}`.
- `families::layered::{P_SPEC, P_L2_F0, P_L3_F0, P_F5000}`.
- `docs/family-conformance.md`. It defines the FAM-57 gate and the coverage of
  the 44 SC-7 check ids.
- `vectors/families/registry.json` and `FAMILY_REGISTRY`, the family registry. Each
  entry pins the vectors of a revision with a BLAKE3 hash.
- `families::registry::{Status, RegistryEntry, parse_registry, unregistered_quip_ids,
  archived_among}`.
- The contracts in `docs/families/`, one for each registered revision.

### Changed

- `mock_sampler_families` declares the registered `vectors/uniform-field` contract.
- Section 6 of `SPEC.md` adds the family gate to the conformance definition.
- A solver that lists a pair in `accepted_families` gets the binding of an explicit
  job checked in FAM-65 order, after the plain checks and before `max_reads`. A
  failure maps to a wire reject reason. A job that passes reaches an opted-in
  sampler with its `FamilyContext`. A generic solver is not affected.
- `Instance::new` calls `check_bounds` for its bounds step. Its results do not change.
- A lease with generator value 2 gets the FAM-47 admission codes (FAM-54). A solver
  that lists no generated family answers with `FAMILY_UNSUPPORTED`, where it answered
  `MALFORMED` before.
- Every claimed contract needs a construction, and each label must be 1 to 32 ASCII
  bytes and unique.
- `verify_lease_result` returns `VerifyError::FamilyLease` for a family lease.
- `LeaseSpec::from_proto` now returns `Generator::FamilyChacha8V1` for value 2,
  where it returned `LeaseError::UnknownGenerator(2)` before.
  `verify_lease_solutions` returns `VerifyError::FamilyLease` for a family lease specification.
- A binary with an invalid declaration exits 70 in every mode, before the
  device opens.
- `DriverReport::capabilities_conformant` compares `Capabilities` fields 17
  to 19 between `Hello` and `GetCapabilities`.
- `LeaseSpec::from_proto` refuses a legacy lease with algorithm 1 that sets
  `family` or a non-empty `topology_order_digest`, with the new
  `LeaseError::DescriptorUnexpected`. A solver session maps it to `MALFORMED`.
  The new variant breaks an exhaustive `match` on `LeaseError`.
- Rust struct literals of `Capabilities`, `IsingProblemGenerator`, and
  `IsingProblem` need the new fields. In Rust, add `..Default::default()`.
- TypeScript object literals of `Capabilities`, `IsingProblem`, and
  `IsingProblemGenerator` need the new required keys, so `tsc` rejects them.
  Build these messages with `fromPartial` to avoid the break.
- `Generator` and `VerifyError` have new variants, so an exhaustive `match`
  on them fails to compile.
- `Contract` has the new `construction` field, so a struct literal needs it.
- `ising-generators` is a normal dependency of `quip-solver-conformance`.
- The layered construction moved from the `quip-solver-core` examples into
  `quip-solver-conformance`.
- Two evidence entries in the family vectors no longer defer to SC-5. They defer to
  SC-8, SC-12, and SC-13.

## 0.0.4

`--solve` keys for quantum annealers, faster lease mining on lane-paired
backends, a draft contract for problem families, and the `ising-generators`
crate. Existing solvers need no change: a solver that lists neither new
feature refuses the new key, as it already does. Rust code that imports the
scalar `ChaCha8Rng` or the nonce derivation from `quip_protocol` must import
them from `ising_generators` instead.

### Added

- SPEC section 2: an optional `anneal_time_us` key for a solver that lists
  `anneal-time`, echoed in `sampler`. A solver without the feature exits 64
  on it, and an anneal time of 0 exits 64.
- SPEC section 2: an `--embed` flag for a solver that lists `embed`. Under it
  the solver embeds the model onto its working graph and adds an `embedding`
  object to every read. Without it, a model off the working graph exits 65.
- The `--solve` gate's `anneal-time` and `embed` cases, with
  `ANNEAL_TIME_FEATURE` and `EMBED_FEATURE` in
  `quip_solver_conformance::solve`. The `anneal-time` case runs against every
  solver; the `embed` case runs only when the solver lists `embed`.
- `docs/problem-families.md`: the contract for problem families. It covers
  family identity, canonical parameter bytes, digests, the family random
  stream, size bounds, stable rejection codes, and the planned wire fields.
  `SPEC.md` and `docs/miner-side-generation.md` refer to it. The
  `ising-generators` crate holds its primitives. The `.proto` files do
  not change.
- The `ising-generators` crate, a `no_std` library with these modules:
  - `descriptor`: family identity, canonical parameter bytes, digests, size
    bounds, and descriptor admission.
  - `instance`: bounded canonical instances and metadata validation.
  - `rng`: the scalar `ChaCha8Rng`, `uniform`, and the family stream seeds.
  - `random`: `derive_nonce` and `NonceDeriver` for the random generator.

### Changed

- `ChaCha8Rng` moved from `quip_protocol::chacha8` to
  `ising_generators::rng`. `derive_nonce` and `NonceDeriver` moved from
  `quip_protocol::derive` to `ising_generators::random`. The old paths do not
  exist and have no re-export.
- `quip_solver_core` re-exports `ising_generators`.
- Draw output does not change. The golden vectors pin it.

### Fixed

- A session now keeps up to twice the stream width of lease salts in flight,
  the same look-ahead as plain jobs. Before, it kept only the stream width, so
  a backend that loads an ACTIVE and a NEXT job on each lane left half of its
  lanes idle during a lease. On an RTX 2070 with quip-cuda-msa, a 432-salt
  lease went from 4.66 to 7.88 salts/s.

## 0.0.4-rc1

A fix for whole-milli float coefficients. The solver API does not change.

### Fixed

- `--solve` and the float wire encodings accept a value that is the nearest
  `f64` to a whole number of milli, such as `536870.91`, even when the value
  times 1000 is not an integer in `f64`. Before, the SDK kept the fraction,
  and a solver that lists `exact-coefficients` refused the model as capacity.

## 0.0.3

`--solve` additions for callers that solve arbitrary models, and log names that
follow the `quip-solver-*` repository rename.
[MIGRATING.md](MIGRATING.md) lists the solver API changes.

### Added

- `linear_beta_schedule`, and `BetaSchedule` on `SampleParams.schedule`.
  `--solve` takes an optional `beta_schedule_type` of `"geometric"` or
  `"linear"`. A solver lists the `linear-schedule` feature when its ladder
  honours it; `--solve` refuses `"linear"` for one that does not.
- Every `--solve` solution carries `timing` and `sampler` objects beside
  `spins` and `energy_milli`.
- `Capabilities.max_degree`, `max_local_field_milli`, and
  `exact_resolution_milli`, fields 14 to 16, from `BackendIdentity.limits`.
  The SDK refuses a model beyond them: `TOO_LARGE` for a plain job, and
  exit 65 for `--solve`.
- The `exact-coefficients` feature. A solver that lists it gets every model
  its coefficient type would round or saturate refused as capacity, instead
  of quantized.
- `ExitCode::Capacity`, exit code 65, in Rust, Python, and TypeScript.
- SPEC section 2 specifies `--solve`: every input and output field, the exit
  codes, and the rejects.
- `quip-solver-drive --solve <solver-binary>` and
  `quip_solver_conformance::solve::drive_solve`: the `--solve` conformance
  gate. Base cases apply to every solver; the `linear-schedule`,
  `exact-coefficients`, and model-limit cases run when a solver advertises
  them. CI runs it on all four sample solvers.

### Changed

- An edge from a node to itself is `MALFORMED` in session mode and exit 64 in
  `--solve`.
- `--solve` exits 65 for a model beyond the solver's read, node, or edge
  caps, or for `SampleError::Capacity`. It exited 64 for the read cap, ignored
  the node and edge caps, and exited 70 for `SampleError::Capacity`.
- `driver::solve` takes the solver's `BackendIdentity`.
- The Python and TypeScript samples reject unknown, missing, and malformed
  `--solve` keys and self-loops, and write `timing` and `sampler` on each
  solution.
- Session log lines start with `[quip-solver-{backend}]` instead of
  `[quip-miner-{backend}]`, and the fatal and logger-setup error lines
  name `quip-solver-{backend}`. The solver repositories are renamed from
  `quip-miner-*` to `quip-solver-*`.

## 0.0.2

Protocol version 2, salt leases, selectable coefficient types, warm starts,
and faster lease generation. This section consolidates the four release
candidates below. Nothing shipped in 0.0.2 that was not in 0.0.2-rc4.

Protocol version 2 breaks the v1 wire contract. Update the coordinator and
solvers together, using the
[coordinator upgrade guide](docs/coordinator-upgrade-v2.md).
[MIGRATING.md](MIGRATING.md) lists the solver API changes.

### Added

- `ISING_GENERATE` salt leases. The coordinator sends a lease description,
  and the miner derives each nonce and draws each problem itself.
  `Lease`, `LeaseSink`, `generates_locally`, and `sample_lease` let a Rust
  sampler draw and sample a lease on its own device. `LeaseSink::screen`
  counts a salt that the backend screened out.
- `IsingGraph<C>` and `Sampler<C>` select the coefficient type: `f64`,
  `f32`, `half::f16`, or fixed-point integers. `CoefficientEncoding` adds
  integer and float wire forms.
- Warm starts: `IsingProblem.initial_spins` and the seeded-anneal fields,
  with the `initial-spins` feature.
- `meets_target` and `verify_lease_result` give the coordinator one shared
  verification path, with golden vectors.
- `chacha8::draw_into`, `chacha8::draw_ising`, and `derive::NonceDeriver`,
  with the [miner hardware guide](docs/miner-side-generation.md).

### Changed

- Lease expansion takes 41 µs per salt, down from 383 µs, on a topology with
  4577 nodes and 41,515 edges.
- A lease `Result` carries every read for each salt that the backend
  reports. The coordinator verifies and selects against the target.
- `IsingGraph::edges` and `CsrGraph::edges` are `Arc<[(usize, usize)]>`.
- `Solution.spins` uses bit-packed spins.

### Removed

- The v1 `Hello` and `Capabilities` string fields,
  `IsingProblem.h_milli_le32`, `IsingProblem.j_milli_le32`, and
  `Solution.spins_bytes`.

## 0.0.2-rc4

### Added

- `LeaseSink::screen` counts a salt the backend screened out and folds its
  energy into the lease's best energy, without sending reads.
- `LeaseSink::target_energy_milli` returns the live session target's
  maximum energy.
- `chacha8::draw_into` draws any range of the draw stream from its first keystream word.
  Threads can draw separate ranges of one problem and join them, and the result is the same as one sequential draw.
- `chacha8::draw_ising` draws into a table of any `Copy` type that has one entry for each allowed milli value.
- `derive::NonceDeriver` compresses the BLAKE3 block that all salts in a lease share once, then derives each nonce with one compression.
  `Lease::nonce` uses it.
- The [miner hardware guide](docs/miner-side-generation.md) describes the complete draw for GPU and other device implementations.

### Changed

- A lease `Result` is now a salt the backend chose to report, not a winner
  solver-core selected. `LeaseSink::push` for local generation and the
  default sampler-stream lease path both send a `Result` for every
  completed salt with a non-empty read set. Each `Result` carries every
  read, unfiltered by target. Solver-core no longer redraws or rescores a
  locally pushed salt to check its energy. The backend owns its own
  device-energy audit. The coordinator verifies everything it receives and
  decides whether a reported salt clears the target.
- The `ChaCha8` draw computes four keystream blocks in each pass, or eight with AVX2.
  On `x86_64` it checks for AVX2 at run time.
  The output stays the same, and the golden vectors and the scalar `ChaCha8Rng` pin it.
- Lease expansion draws directly into the solver coefficient type when every allowed value converts without loss.
  On a topology with 4577 nodes and 41,515 edges, one salt takes 41 µs, down from 383 µs.
- `IsingGraph::edges` and `CsrGraph::edges` are `Arc<[(usize, usize)]>`, and the graphs of one lease share one edge list.
  This change breaks samplers that build a graph or iterate `&graph.edges`. See [MIGRATING.md](MIGRATING.md).

## 0.0.2-rc3

### Added

- `ISING_GENERATE` salt leases, `IsingProblemGenerator`, and `LeaseDone`.
  The default Rust and C session generates problems and reports winning salts.
- Optional Rust `generates_locally`, `sample_lease`, `Lease`, and `LeaseSink` APIs.
  The host verifies candidate winners from local generation.
  The writer checks local winners for cancellation and lease expiry before transmission.
  Shutdown stops new salts but accepts verified winners from running work until the lease close deadline.
  The local lease closes at the lease close deadline before grace expires.
  Local fatal errors send no lease summary or credit refund.
  The advertised credit window bounds live local workers.
  Stopped workers that prevent replacement work cause a device fault.
- `CoefficientEncoding` and integer scales, with `I32`, `I16`, `I8`, `F16`, `F32`, and `F64` wire forms.
- `Topology.allowed_j_milli`, `SetTarget.max_proof_solutions`, and the `TARGET_MISSING` reject reason.
- Shared `meets_target` and `verify_lease_result` checks, with validator-derived golden vectors.
- The [coordinator upgrade guide](docs/coordinator-upgrade-v2.md).

### Changed

- Cancellation and lease deadlines send `LeaseDone` with the salts finished so far.
- Shutdown closes leases at `grace_ms - min(grace_ms / 4, 250 ms)`.
- `LeaseDone` and its credit refund use one outbound reservation. The miner commits both to the outbound queue without an intervening await, so the coordinator receives both unless the connection fails.
- `LeaseSink::push` ignores a repeated salt index and returns `Ok(())`.
- `Status.jobs_done` counts completed plain jobs and sampled lease salts.
- The conformance driver captures miner stderr in `DriverReport.stderr` and prints it after the report summary.
- Protocol version 2 requires a coordinated upgrade of solvers and coordinators.
  `Hello.capabilities` carries the capability message.
- `Backend` and `Algorithm` identities use enums. Command-line identity names remain lowercase.
- `Solution.spins` uses bit-packed spins. Lease results add `salt` and `nonce`.
- The session checks coefficient exactness per problem and rescores only lossy conversions.
  Matching encoding and scale permit direct decoding without a retained milli copy.
- Python and TypeScript stubs and example miners use v2 plain jobs.
- Example version output reports protocol 2.
  C identity comments describe enum defaults and invalid names.
  Python codec comments distinguish one byte per spin from bit-packed spins.

### Removed

- The duplicated v1 `Hello` fields.
  These cover the version and identity, supported kinds, limits, topology hash, and features.
- The v1 string fields at `Capabilities` numbers 1 and 2.
- `IsingProblem.h_milli_le32`, `IsingProblem.j_milli_le32`, and `Solution.spins_bytes`.
  Their old names and numbers remain reserved.
  `IsingProblem.gates` also has a reserved name alongside its already reserved number 6.

## 0.0.2-rc2

### Added

- `IsingGraph<C = f64>` and `Sampler<C = f64>` let a Rust sampler select
  its coefficient representation. The fields keep the names `h` and `j`.
- The sealed `Coefficient` trait supports `f64`, `f32`, `half::f16`, and
  `Fixed<T, SCALE>` for `i32`, `i16`, `i8`, and `I4` storage.
  `Milli` is `Fixed<i32, 1000>`. Fixed-point conversions round halfway
  values away from zero and saturate to the storage range.
- Lossy samplers receive converted coefficients. The session and JSON
  driver re-score their results from the original coefficients.
- `quip_protocol::scoring::energy_from_milli` scores `i32` coefficients
  directly. The Rust example uses `Sampler<Milli>` and this scorer.

The default coefficient type is `f64`. C, Python, WebAssembly, JSON, and
wire interfaces keep their existing forms.

### Changed

- `run`, `run_code`, and `driver::solve` take a second type parameter for
  the coefficient type. A call that names the sampler type explicitly, such
  as `solve::<S>(...)`, now writes `solve::<S, _>(...)` or lets the compiler
  infer both. Calls that infer the sampler type compile unchanged.
- A struct literal `IsingGraph { h: vec![], j: vec![], edges: vec![] }` whose
  type nothing else fixes no longer infers `f64`. Write
  `IsingGraph::<f64> { .. }`, give the binding the type `IsingGraph`, or call
  `IsingGraph::new`.

## 0.0.2-rc1

Optional warm-start states on `IsingProblem`, for quantum processing unit reverse anneal and
seeded SA.

### Added

- `IsingProblem` field 9, `initial_spins`, carries bit-packed start states.
  Fields 10 to 12 (`start_beta_milli`, `reversal_s_milli`,
  `reversal_pause_us`) set where a seeded anneal starts. A solver that uses
  them advertises the `initial-spins` feature. `SPEC.md` section 3 describes the
  encoding and the solver behavior.
- `Sampler::accepts_warm_start`, `Sampler::sample_warm`, and
  `Sampler::sample_stream_warm`, all defaulted, plus the `WarmStart` and
  `WarmStreamJob` types and the `INITIAL_SPINS_FEATURE` constant.
- `quip_protocol::wire::encode_spins_packed` and `decode_spins_packed`, with
  the `WireError::BadPackedLength` and `WireError::NonZeroPadding` variants.
- The conformance driver sends a seeded job to every solver. It grades a
  solver that advertises `initial-spins` on a malformed state and on a
  seeded 4096-spin ring. `DriverReport::advertises_initial_spins()` and
  `DriverReport::warm_start_conformant()` are public.

### Changed

- The session rejects a start state with the wrong length or a padding bit set with `MALFORMED`.
  It also rejects `reversal_s_milli` values of 1000 or more. This applies to every solver, including one that does not use the
  states.

## 0.0.1

Packaging, conformance, and release-pipeline fixes. This section consolidates
the two release candidates below. Nothing shipped in 0.0.1 that was not in
0.0.1-rc2.

### Fixed

- The sdist now carries the generated `quip` gRPC stub package, so an install
  that falls back to the sdist works. 0.0.0 marked it wheel-only, and a
  from-sdist install failed at first import.
- The conformance driver expects the doubled sweep echo from a `gibbs`
  solver, so a gibbs solver can pass `is_conformant()`.
- The release-tag rule requires a full `v<major>.<minor>.<patch>` with an
  optional prerelease. The old rule matched any tag that starts with `v` and
  a digit.
- `release:validate` waits for the lint job.

### Added

- PyPI wheels for macOS arm64 and Linux aarch64.
- `CONFIGURED_SWEEPS`, `GIBBS_SWEEP_MULTIPLIER`,
  `DriverReport::expected_meta_sweeps()`, and `SampleError::is_fatal()` are
  public.
- `Sampler::declared_stream_width()` accepts `0` for a device-dependent width
  that is unknown until the device opens.
- `release:tag-guard`, which fails the pipeline of any tag outside the
  release pattern instead of skipping every release job on a green pipeline.

## 0.0.1-rc2

Release-pipeline fixes from the v0.0.1-rc1 recon: an anchored tag rule, a
guard job for malformed tags, and a lint gate on releases.

### Fixed

- The release-tag rule matched any tag that starts with `v` and a digit. A
  malformed tag such as `v0.0.1-typo` started the whole publish sequence and
  failed only at the version check. The rule now requires a full
  `v<major>.<minor>.<patch>` with an optional prerelease.
- `release:validate` now waits for the lint job. A comment excused the gap:
  four unformatted files predate the job.
  The 0.0.0 release already includes those format fixes.

### Added

- `release:tag-guard`, which fails the pipeline of any tag outside the release
  pattern. Before this job, such a tag skipped every release job while
  `release:validate` ran and passed: a green pipeline that published nothing.

## 0.0.1-rc1

This release fixes packaging and conformance in 0.0.0.
The sdist installs correctly. PyPI covers macOS arm64 and Linux aarch64.
A Gibbs solver can pass the conformance driver.

### Fixed

- The sdist now carries the generated `quip` gRPC stub package. 0.0.0 marked
  it wheel-only, so an install that fell back to the sdist built successfully
  and then failed at first import with `ModuleNotFoundError: No module named
  'quip'`. `make check-python-dist` now fails when the stubs are missing from
  the tarball.
- The conformance driver expects the doubled sweep echo from a `gibbs`
  solver. `SPEC.md` pins a sweep budget. A Gibbs solver runs and reports twice that budget.
  `sweeps_honoured()` compared every solver with the raw budget, so no Gibbs solver could pass `is_conformant()`.

### Added

- PyPI wheels for macOS arm64 and Linux aarch64, built on the group's Apple
  Silicon and arm64 docker runners. 0.0.0 shipped only the linux/amd64 wheel,
  which sent every other platform to the broken sdist.
- `CONFIGURED_SWEEPS`, `GIBBS_SWEEP_MULTIPLIER`, and
  `DriverReport::expected_meta_sweeps()` are public, so a solver repository's
  tests can state sweep expectations without mirroring the literals.
- `SampleError::is_fatal()` is public, so a solver with its own
  `sample_stream` pump reuses the session's fatality rule instead of
  matching variants.
- `Sampler::declared_stream_width()` accepts `0`: a device-dependent width,
  unknown until the device opens. `--capabilities` keeps the `0`, the
  in-session `Capabilities` reply carries the live width, and the session
  logs no misdeclaration for a width it could never state.

## 0.0.0

The first release. Use 0.0.0 rather than any release candidate: the rc tags
only exercised the deployment pipeline.

### Fixed

- The floating-point energy scorer, which disagreed with the integer-milli
  consensus rule near a rounding boundary. Scoring now recovers the exact
  milli values and sums them in 128-bit integers.
- The C binary interface read out of bounds when `j` and `edges` had different lengths.
  It also returned the legal energy 0 for invalid calls.
  It passed `NULL` to `slice::from_raw_parts` for empty solutions.
  It could leave the sampler thread running after `quip_solver_run` returned.
- Cancelled in-flight jobs no longer emit a `Result`. The session checks the
  cancel watermark again after sampling, and the writer drops stale results.
- A panic in the outbound writer now exits 70 rather than 0. An unexpected
  stream close exits 70 after `Welcome` and 77 before it, in all three example
  programs.
- The release pipeline. The publish jobs now wait for conformance and the smoke tests.
  PyPI and npm promote the exact artifacts the smoke tests ran.
- `Hello.features` was always empty, and `--capabilities` hardcoded the
  stream width. Both answers now come from one function.

### Added

- A conformance driver that checks message causality, scores returned spins
  again, exercises `GetCapabilities`, `Ping`, live cancellation, and
  `backend_toml`, and keeps a credit ledger.
- Byte-level wire fixtures in `golden_wire.json`, which the Rust tests check.
- A lint job for shell and Python, with shellcheck, shfmt, and ruff.
  Run `make lint` locally or in CI.
- Tests for the C binding crate and exit codes 64, 69, 70, and 77.

### Changed

- The TypeScript stubs encode 64-bit integers as `bigint` rather than
  `number`, so watermarks greater than 2^53 survive the round trip.
- `max_nodes = 0` and `max_edges = 0` mean unlimited everywhere. The parser
  read 0 as a zero cap while `Hello` advertised unlimited.
- A tag now moves the npm `latest` dist-tag to the version it publishes.
  The job used `rc`, which left `latest` on the first version.
  OpenID Connect permits only `npm publish` and `npm stage publish` here.
  A later `npm dist-tag add` needs a stored token, which the pipeline does not hold.

## 0.0.0-rc6

Use 0.0.0-rc6, the first version present on all three registries. 0.0.0-rc1 and
0.0.0-rc2 reached crates.io only. 0.0.0-rc3 reached PyPI only, as a wheel with
no source distribution. 0.0.0-rc4 published nowhere. 0.0.0-rc5 reached npm only.

### Fixed

- The source distribution declared `License-File: LICENSE` and `License-File: NOTICE`, but contained neither file.
  Both files sit at the repository root.
  Maturin named them in the metadata without packing them.
  PyPI rejected the source upload with 400 after accepting the wheel.

### Added

- `scripts/check-sdist-license-files.sh`, which fails when a source
  distribution names a license file it does not contain. `twine check` accepts
  that combination, because the metadata itself is well formed, so nothing
  before the upload caught it.

### Changed

- The registries publish in order of recovery cost, starting with npm, then PyPI, then crates.io.
  An operator can unpublish an npm version within 72 hours.
  An operator can delete a PyPI release, but cannot reuse its filenames.
  An operator can only yank a crates.io version.
  The first failure stops the remaining jobs.

### Fixed

- The npm registry rejected the publish with 422.
  It accepts provenance attestations only from GitLab-hosted runners, and every runner here is self-hosted. Trusted publishing turns provenance on by itself, so the
  job now disables it. Published packages carry no provenance attestation until
  this job moves to a hosted runner.
- The PyPI upload, which reported a bare `400 Bad Request` and discarded the
  response body. The upload now runs with `--verbose`, which prints the reason.

## 0.0.0-rc3

0.0.0-rc3 reached PyPI only, and only as a wheel.

### Changed

- crates.io publishes last and waits for PyPI and npm to succeed.
  It cannot accept a second upload of a version.
  Publishing it first spent a version number when a later job failed.
  Publishing it last keeps that version free after an earlier failure.
  The operator can then fix and push the tag again.

### Fixed

- The npm publish, which failed on provenance after authenticating. The
  job drops the explicit `--provenance` flag.
  Trusted publishing generates provenance itself.
  The flag turned a missing attestation token into a failed publish. `SIGSTORE_ID_TOKEN` is now declared for the
  automatic path.
- The order of the PyPI job, which ran `twine check` before installing twine.

## 0.0.0-rc2

0.0.0-rc2 reached crates.io only.

### Fixed

- The PyPI release job, which never ran a line of its script. The maturin image
  sets an entrypoint, so each command in the job arrived as an argument to
  `maturin` instead of running in a shell.
- The npm release job, which reported a missing login when the cause was an
  incomplete OpenID Connect exchange. The job now checks the Node and npm versions and
  the presence of the identity token, and reports which one is missing.

## 0.0.0-rc1

### Added

- Published releases. The Rust crates go to crates.io, the `quip-solver-core`
  wheel to PyPI, and `@quip.network/quip-solver-core` to npm. The C library ships as
  a release artifact. A tag builds and publishes all four.
- `quip-solver-c`, a C binary interface over the session loop. A C or C++ solver registers
  one sampling callback and calls `quip_solver_run`. It also exports
  `quip_energy_milli` so a C solver scores with the shipped scorer.
- `@quip.network/quip-solver-core`, the npm package. It carries the consensus
  primitives as WebAssembly and the generated gRPC stubs.
- `run_code`, which returns the `ExitCode` enum. `run` stays as a thin wrapper
  for a Rust `main`. A foreign function interface needs the numeric code, and
  `std::process::ExitCode` has no numeric accessor.
- `quip-solver-core` re-exports `quip_proto` and `quip_protocol`. A solver now
  names one dependency instead of two that must move in lockstep.
- Example solvers in Rust, C++, Python, and TypeScript under `examples/`. Each
  one passes the conformance gate.
- The `quip-solver-conformance` crate. It holds the golden vectors and the
  scripted session driver.
- `Capabilities` and `GetCapabilities` messages on the session stream.
  `--capabilities` prints that same message.
- `--solve` mode. The binary reads one JSON problem on stdin and writes JSON
  solutions on stdout.
- `CancelToken::abandoned`. `Status.abandoned_generation` now reports the
  current abandoned watermark.
- Workspace `license` and `repository` metadata on every crate.

### Changed

- **Breaking:** the licence changes from `AGPL-3.0-or-later` to Apache-2.0.
  Apache-2.0 adds an express patent grant and stays compatible with `AGPLv3`.
  A developer can combine this code into an `AGPLv3` work.
- `quip-proto` ships its generated stubs instead of running `tonic-build` from
  a build script. A consumer no longer needs `protoc` on the build host. A test
  regenerates the stubs and fails when the checked-in copy is stale.
- `quip-protocol` gates its `session` module behind a default feature. Turning
  the feature off drops `tonic` and `prost`, which is what lets the consensus
  core build for `wasm32`.
- **Breaking:** `Sampler::sample` now returns
  `Result<Vec<SamplerResult>, SampleError>`. The previous error type was
  `RejectReason`. `SampleError` has three variants: `Capacity`,
  `DeviceBusy`, and `DeviceFault`. The crate maps them to the wire
  `RejectReason` at the boundary. A `Sampler` no longer names wire enum
  values.
- **Breaking:** `CancelToken` replaces `CancelGuard`.
  `StreamJob.watermark: Option<u64>` replaces `StreamJob.generation`.
  A job with no watermark is never cancelled.
- This repository renames `quip-miner-core` to `quip-solver-core`. The
  public surface is otherwise unchanged.
- `--capabilities` JSON uses the protobuf JSON mapping. Field names are
  lowerCamelCase.
- A closed stdout pipe from `--solve` or `--capabilities` exits 0.
- `native_topology_hash` serializes as standard base64.

### Removed

- The `tonic`, `prost`, and `tokio` dependencies of `quip-protocol`. No source
  file used them.
- The `quip-proto` build script.
- `CancelGuard`.
- `StreamJob.generation`.
- `RejectReason` as the `Sampler::sample` error type.
