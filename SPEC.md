# Quip solver contract

This document is the Quip solver contract. A solver in any language
follows this document.

Sections 2, 3, 5, and 6 are normative for every language.
Section 4 binds that contract to Rust.

## 1. What a Quip solver is

A Quip solver is a binary that accepts Ising problems and returns spin
configurations with their energies. Each configuration is a vector of spins
in {-1, +1} together with the energy of that assignment.

## 2. The four modes

A solver binary supports four modes.

### `--capabilities`

This mode prints what the solver supports, then exits. It must not open the
device.

`supported_kinds` and `generators` must match what the solver serves. A solver
that declines leases lists only `ISING_SAMPLE` and no generators. It answers an
`ISING_GENERATE` job with `Reject` reason `UNSUPPORTED_KIND`. The Rust
`Sampler::accepts_leases` switch makes the session do all three.

`solve_options`, `Capabilities` field 20, lists the options that `--solve`
accepts in its `options` object. Each entry has a `name` and a `type`. The
type is `OPTION_TYPE_BOOL`, `OPTION_TYPE_INT`, `OPTION_TYPE_NUMBER`, or
`OPTION_TYPE_STRING`. An empty list means the solver accepts no options. The
Rust `Sampler::solve_options` method declares the list. Hello and
`GetCapabilities` carry the same list.

A solver may refuse an option value of the listed type that it does not
support. The user must learn of each such value, so the solver does one of
two things:

- It exits 64 and writes a message on stderr that names the option and the
  value.
- It runs, and writes a warning on stderr that names the option and the value
  it did not apply.

A solver must never ignore an option value without a message. The Rust
`Sampler::check_option` method refuses a value with exit 64.

### `--solve`

This mode reads one problem as JSON on stdin. It writes the solutions as JSON
on stdout, then exits.

`XQSA` and IsingMark use `--solve`.

The input is one JSON object. A solver requires every key except
`beta_schedule_type`, `anneal_time_us`, `options`, and the IQM keys `problem`
and `bounds`, and it rejects any other key.

| Key | Type | Meaning |
|---|---|---|
| `h` | array of numbers | Linear biases in units, one per node. |
| `j` | array of numbers | Couplings in units, one per edge. |
| `edges` | array of `[u, v]` pairs | Undirected edges. Each endpoint indexes `h`. |
| `num_reads` | integer, at least 1 | Reads to return. |
| `num_sweeps` | integer | Sweeps per read. |
| `sweeps_per_beta` | integer, at least 1 | Sweeps at each beta rung. |
| `beta_range` | `null` or `[hot, cold]` | Beta at the two ends of the ladder. `hot` is greater than 0, and `cold` is at least `hot`. `null` lets the solver choose. |
| `beta_schedule_type` | `"geometric"` or `"linear"` | Optional. Absent means `"geometric"`. |
| `seed` | integer from 0 to 2^64 − 1 | Random seed. The same seed gives the same samples. |
| `anneal_time_us` | integer, at least 1 | Optional. Anneal time of each read in microseconds, for a quantum annealer. Only a solver that lists `anneal-time` accepts it. |
| `options` | object | Optional. Absent, `null`, or `{}` means no options. Each key is an option name from `solve_options`. Each value is a JSON scalar of the listed type. A solver passes the object to its algorithm without change. |

A quantum annealer has no sweeps, beta ladder, or seed. It still requires
`num_sweeps`, `sweeps_per_beta`, `beta_range`, and `seed`, and echoes them in
`sampler`, so one input shape reaches every solver.

The output is one JSON array with one object per read, and a trailing newline.

| Key | Type | Meaning |
|---|---|---|
| `spins` | array of -1 and +1 | One spin per node. |
| `energy_milli` | integer | Exact energy of `spins` under the input model, in milli units. |
| `timing` | object | `sample_us`, the time inside the sampler, and `total_us`, the whole solve. Both are integers in microseconds. |
| `sampler` | object | `backend` and `algorithm` as `--capabilities` names them, then `num_reads`, `num_sweeps`, `sweeps_per_beta`, `beta_range`, `beta_schedule_type`, and `seed` as the solve used them, `beta_ladder`, and `anneal_time_us` when the input carried it. |
| `embedding` | object | Only under `--embed`. `embedded` is `true`, `chain_break_fraction` is the fraction of chains broken in this read, from 0 to 1, and `max_chain_length` is the longest chain in the embedding, an integer of at least 1. |

`timing` and `sampler` are the same for every read of one solve.

`beta_ladder` is an object that reports the ladder the solve ran, not an echo
of the input. `kind` is `"geometric"` or `"linear"`. `betas` is an array of
numbers, the beta at each rung in the order the solve visited them.
`reported_by` is `"sampler"` when the solver's own sampler stated the ladder,
and `"sdk"` when the SDK built it from the request because the sampler did not
state one. For a ladder built from the request, the rung count is `num_sweeps`
divided by `sweeps_per_beta`, rounded down, and at least 1. A ladder of one
rung holds the `cold` end.
`beta_schedule_type` equals `beta_ladder.kind`, so a solver that ran a
different kind than the one asked reports the kind it ran. A solver that
cannot run the requested schedule still refuses with exit 64.

A solver that lists `linear-schedule` must state its own ladder, so its
`reported_by` is `"sampler"`. For a `"linear"` request its `betas` must be the
evenly spaced ladder from the hot to the cold end of `beta_range`. A ladder
with `reported_by` `"sdk"` proves only what was asked, so the conformance gate
fails a solver that lists the feature and reports it. A solver that does not
list `linear-schedule` may omit `beta_ladder` or report `"sdk"`.

A solver that lists `embed` accepts the `--embed` flag beside `--solve`.
Without it, the solver samples the model on its working graph as given, and
a node or edge off that graph exceeds the solver. With it, the solver embeds
the model onto its working graph, samples, and returns one spin per logical
node. A model the embedder cannot place exceeds the solver too.

A solver exits with these codes:

| Code | When |
|---|---|
| 0 | It wrote the solutions. |
| 64 | The input is malformed. |
| 65 | The model exceeds what this solver solves. |
| 69 | The device does not open. |
| 70 | The sampler failed. |

The input is malformed, exit 64, when any of these holds:

- It is not JSON, or not an object.
- A required key is missing, or an unknown key is present.
- A value has the wrong type, or `num_reads` or `sweeps_per_beta` is 0.
- `j` and `edges` differ in length.
- An endpoint is outside `h`.
- An edge joins a node to itself.
- `beta_range` has a `hot` end that is not greater than 0, or a `cold` end below `hot`.
- `beta_schedule_type` is not `"geometric"` or `"linear"`.
- `beta_schedule_type` is `"linear"` and the solver does not list `linear-schedule`.
- `anneal_time_us` is present and the solver does not list `anneal-time`, or it is 0.
- `options` is not an object, or it has a key that `solve_options` does not list.
- An option value has a type other than the one `solve_options` lists for it.
  `OPTION_TYPE_NUMBER` takes any JSON number, `OPTION_TYPE_INT` takes only an
  integer, and `null` is never valid.
- The solver does not support an option value of the listed type, and it
  refuses that value.
- `problem` is not `"ising"` or `"iqm"`, or `bounds` is present and `problem`
  is not `"iqm"`.

The model exceeds the solver, exit 65, when any of these holds:

- It has more nodes or edges than `maxNodes` or `maxEdges`, where `0` is no limit.
- `num_reads` exceeds the solver's read limit.
- It exceeds `maxDegree` or `maxLocalFieldMilli`.
- The solver lists `exact-coefficients` and a coefficient is not exactly representable.
- A node or edge is off the solver's working graph and `--embed` is not set.
- `--embed` is set and the embedder cannot place the model.

A refused problem writes nothing on stdout.

The IQM form asks for an integer quadratic model, the `IQM_SAMPLE` kind of
section 3. It adds two keys to the input:

| Key | Type | Meaning |
|---|---|---|
| `problem` | `"ising"` or `"iqm"` | Optional. Absent means `"ising"`, the preceding form. `"iqm"` selects the IQM form. |
| `bounds` | array of integers from 0 to 2^32 − 1 | Required in the IQM form, refused in the Ising form. The inclusive upper bound of each variable, one per entry of `h`. The lower bound is 0. |

In the IQM form, `h` holds the linear coefficients and `j` the pair
coefficients, both in units. `edges` holds the pairs. Every other key keeps
its meaning. Each read has `values`, one integer per variable in `h` order,
in place of `spins`. `energy_milli` is the exact energy of `values`.
`sampler` has the same fields as in the Ising form, without `beta_ladder`.

A solver refuses the IQM form as malformed, exit 64, when any rule for the
Ising form fails, or when any of these holds:

- The solver does not list `IQM_SAMPLE` in `supportedKinds`.
- `bounds` is missing or empty, or it has a different length than `h`.
- A coefficient is not a whole number of milli.

`maxNodes` and `maxEdges` bound the variables and the pairs, and a model over
either exits 65. The model limits `maxDegree`, `maxLocalFieldMilli`, and
`exactResolutionMilli` do not apply to the IQM form.

### `--check`

This mode opens the device and exits. Exit 0 means the device is runnable.
Exit 69 means the host cannot run this solver. It does not start a session.

### Session mode

This mode streams jobs for the life of the process. quipminer uses session
mode.

The session-mode command line is normative. A solver must accept these two
flags:

- `--quip-coordinator <unix://path>`
- `--miner-id <id>`

The solver dials that Unix socket. The solver must not listen on the socket.

`quip-solver-drive` launches a solver that accepts those two arguments and
speaks the proto.

### Exit codes

These codes apply to all four modes. They are the same values that
`Fatal.exit_code` carries.

| Code | Name | Meaning |
|---|---|---|
| 0 | Clean | Clean exit. |
| 64 | ConfigInvalid | Missing or invalid command-line flags or config. Examples: no `--quip-coordinator`, a bad Welcome, a malformed `--solve` problem. |
| 65 | Capacity | The `--solve` model exceeds what this solver solves. The same model may succeed on another solver. |
| 69 | EnvIncompatible | The host cannot run this solver. `--check` failed. |
| 70 | InternalFatal | Unexpected internal failure. |
| 77 | TokenRejected | `QUIP_SESSION_TOKEN` is missing, empty, or rejected. |

## 3. The wire contract

`proto/quip/v1/miner.proto` is the normative message definition.

The coordinator serves a bidirectional gRPC stream on a Unix-domain socket.
The solver dials that socket.

The coordinator passes the session token in the `QUIP_SESSION_TOKEN`
environment variable. The solver echoes the token in `Hello`. The solver
must not put the token on the command line.

Messages flow in this order:

1. The solver sends `Hello`.
2. The coordinator sends `Welcome`.
3. The coordinator sends `Configure`.
4. The solver sends `Ready`.
5. The coordinator may send `Topology` and `SetTarget` before or after
   `Ready`. A round that never sends them is valid.
6. The coordinator may send `Calibrate` to a solver that lists `calibrate`,
   after `Topology` and before the first `Job`. It waits for
   `CalibrateDone` before it sends a job. See [Calibration](#calibration).
7. The solver and the coordinator exchange `JobRequest` and `Job` until
   `Shutdown`.

The first `Configure` starts the session.
In a version 3 session, the coordinator may send `Configure` again after `Ready`.
A later `Configure` resets the beta ladder defaults and changes nothing else.
The solver sends no `Ready` and no `JobRequest` for it.
The solver keeps the `queue_depth`, the timers, and the `backend_toml` of the first `Configure`.
A coordinator must not send a later `Configure` in a version 2 session.
See [Beta ladder](#beta-ladder).

`Hello.capabilities` holds the protocol version, identity enums, limits, and supported features.
A solver speaks one protocol version and states it in `Hello.capabilities.protocol_version`.
This release speaks version 3.
A coordinator supports version 2 and version 3.
It sends `Welcome` with the version that the solver stated, and it uses that version for the whole session.
No version before version 2 is supported.
A coordinator that gets any other version in `Hello` sends `Welcome` with the latest version that it supports.
When a `Welcome` has a version other than the version of the solver, the solver sends `Fatal` with exit code 64, and then exits with code 64.
This rule ends every session in which the two sides have no common version.
The package name remains `quip.v1`.

Version 3 adds two things to version 2: the beta ladder fields, and a later `Configure` that resets the ladder defaults.
A coordinator must not send those fields, or a later `Configure`, in a version 2 session.
See the [version 3 upgrade guide](docs/coordinator-upgrade-v3.md) for the rules of a coordinator that supports both versions.
See the [version 2 upgrade guide](docs/coordinator-upgrade-v2.md) for every field number that version 2 changed.

`SetTarget.num_sweeps` can pin the sweep budget.
A `gibbs` solver runs and reports twice this count.
Other algorithms use the pinned count directly.

M is the solver. C is the coordinator.

| Message | Direction | Purpose |
|---|---|---|
| `Hello` | M→C | Identify and advertise capabilities. |
| `Welcome` | C→M | Accept the session. State the protocol version. |
| `Configure` | C→M | Session knobs and this solver's verbatim config. |
| `Topology` | C→M | Current problem graph. |
| `SetTarget` | C→M | Difficulty target and optional parameter pins. |
| `Ready` | M→C | Configured and ready to accept jobs. |
| `JobRequest` | M→C | Grant credits. |
| `Job` | C→M | An Ising problem, a salt lease, or an integer quadratic model. |
| `Result` | M→C | Plain job solutions or the reads a lease backend chose to report for one salt. |
| `LeaseDone` | M→C | Finish a lease and report its counts and lowest energy. |
| `Reject` | M→C | Decline a job, with a reason. |
| `Cancel` | C→M | Abandon stale generations. |
| `Ping` | C→M | Liveness probe. |
| `Status` | M→C | Health, load, liveness state, and completed work count. |
| `Shutdown` | C→M | End the session within a grace window. |
| `Fatal` | M→C | Report a fatal reason before exit. |
| `GetCapabilities` | C→M | Ask for the `Capabilities` message. |
| `Capabilities` | M→C | Reply with what this solver supports. |
| `Calibrate` | C→M | Tune the solver against reference instances before the workload. |
| `CalibrateDone` | M→C | Report the outcome of one `Calibrate`. |

### Coefficients and solutions

`IsingProblem.encoding` names the element type in the little-endian `h` and `j` arrays.
Each node has one field value. Each edge has one coupling value.
Integer encodings `I32`, `I16`, and `I8` require a positive `scale`.
Their unit value is `stored / scale`.
`I32` at scale 1000 is the canonical milli form.
Float encodings `F16`, `F32`, and `F64` require scale zero and store unit values.

Each coefficient needs an exact `i32` milli value.
A float value has one when the value is the nearest `f64` to a whole number of milli.
`536870.91` is 536,870,910 milli, and `0.0005` is a fractional milli value.
The decoder returns `MALFORMED` for these inputs:

- An unknown or unspecified encoding.
- An invalid scale.
- An incomplete element.
- A non-finite float.
- A fractional milli value.
- A value outside the `i32` milli range.

An edge from a node to itself is also `MALFORMED`.

Send a narrow encoding only when every value converts exactly and the solver advertises that encoding.
Otherwise send `I32` at scale 1000.

`Solution.spins` is bit-packed in the same layout as `initial_spins` below.
Its field number is 3. The schema reserves the old `spins_bytes` name and field 1.
`energy_milli` remains field 2.
Plain and mempool jobs keep their credits, rejects, provenance, and warm-start behavior.

`IsingProblem.family` is tag 17.
`miner.proto` defines this field.
A solver session checks the binding only when the solver lists the pair in `accepted_families` (FAM-65).
A solver that does not list the pair, or a binding with no descriptor, gets the plain model (FAM-69).
For a listed pair, the session runs the plain checks first, then the binding checks, then the `max_reads` check.
The binding checks run in FAM-65 order, and each failure code maps to a wire reason through `reject_reason(code, CodePhase::ExplicitJob)`.
An explicit job has no offset in the energy (FAM-64), so the session adds none.
A sampler that returns `true` from `accepts_family_metadata` gets the validated structure as a `FamilyContext`.
Any other solver solves the plain model.
See [Explicit family jobs](docs/problem-families.md#explicit-family-jobs).

### Generated jobs

`ISING_GENERATE` is job kind 3.
Its `Job.generator` carries a topology hash, nonce inputs, generator algorithm, and salt range.
Use `GENERATOR_ALGORITHM_BLAKE3_CHACHA8_V1`.
`last_proof_block_hash`, `miner_account`, and `base_salt` each contain 32 bytes.
`salt_count` must be positive, and `salt_start + salt_count` must fit in `u64`.
Invalid fields produce `MALFORMED` before any draw.

Salt index `i` replaces bytes 0 to 7 of `base_salt` with `(salt_start + i).to_le_bytes()`.
Bytes 8 to 31 stay unchanged.
The nonce is `BLAKE3(last_proof_block_hash || miner_account || salt)`.
ChaCha8 draws fields before couplings, in chain registration order.
Each value is `allowed[next_u32 % allowed.len()]`.

`Topology` carries both `allowed_h_milli` and `allowed_j_milli`.
Its nodes and edges keep chain registration order, with native node identifiers as edge endpoints.
An absent topology produces `TOPOLOGY_MISSING`. A different cached hash produces `TOPOLOGY_MISMATCH`.
A solver that has a native working graph compares each `Topology` with that graph when the message arrives.
When the `Topology` names a qubit or a coupler that the graph lacks, every lease and every `topology_hash` job on it gets `TOPOLOGY_MISMATCH`.
Without a native working graph, the solver skips this check and may clamp a missing part itself.
An inline job is not affected.
An absent target or zero `SetTarget.max_proof_solutions` produces `TARGET_MISSING`.
That limit must equal the runtime's `QuantumPowMaxSolutions`, which is 32 on 2026-09-23.

One lease consumes one credit.
The default session draws salt problems and sends them through the sampler stream.
A session-wide bound keeps at most `stream_width` generated salts in flight.
Plain jobs can interleave with leases and refund their own credits.
Each lease keeps its topology snapshot.

For each completed salt with a non-empty read set, the session sends one `Result` with
32-byte `salt` and `nonce` fields.
`Result.solutions` carries every read for that salt, unfiltered by target.
A lease `Result` is a salt the backend chose to report.
The coordinator decides whether it clears the target.
`quip_protocol::lease::verify_lease_result` verifies a lease, topology, a target, and a selected proof set, not the raw `Result.solutions`.
The coordinator selects that proof set itself before calling it.

After its last result, a completed lease sends one `LeaseDone` with a one-credit refund.
`salts_done` counts successfully completed salt samples, including empty read sets.
Empty reads send no result and do not change the lowest energy.
`best_energy_milli` is the lowest energy observed, or `i64::MAX` if no reads finish.
The stop rules in section 5 bound this completion sequence.

The legacy algorithm stays unchanged, and its leases must not carry `family`.
In `miner.proto`, `GENERATOR_ALGORITHM_FAMILY_CHACHA8_V1` is value 2.
`IsingProblemGenerator` has `family` at field 8 and `topology_order_digest` at field 9.
A legacy lease that sets `family` or `topology_order_digest` gets `MALFORMED`.
A family lease carries a `FamilyDescriptor` and a `topology_order_digest`.
A coordinator sends them only after the solver negotiates the family.
`FAMILY_UNSUPPORTED` covers an unsupported family or revision.
It also covers valid parameters outside the solver's advertised restriction, and a topology the family cannot build on.
A family lease result packs `Solution.spins` in instance node output order, `ceil(n_nodes / 8)` bytes for the instance node count.
The other family codes keep their `MALFORMED`, `TOPOLOGY_MISMATCH`, or `TOO_LARGE` mapping.
See [Stable codes](docs/problem-families.md#stable-codes).

The session admits a family lease in the order of FAM-47.
It checks `EXPIRED`, `TOPOLOGY_MISSING`, and `TARGET_MISSING` first (FAM-47 step 1).
Then it checks the field codes, codes 1 to 10, the topology hash, and codes 11 to 13.
The first failure wins, and the session draws no random word before admission completes.
Each code has the wire reason that FAM-42 gives.
A rejected family lease gets one `Reject` and one credit refund.
The session keeps its legacy and plain work.

A solver that lists no generated family rejects a family lease with `FAMILY_UNSUPPORTED`, code 5.
A session with no cached topology answers `TOPOLOGY_MISSING` first, and a session with no target answers `TARGET_MISSING`.
A family lease also needs a cached `Topology`.
The session builds the base topology when the `Topology` message arrives, and only if the solver lists a generated family.
A base topology that has a self-loop gives code 12.

The session fixes the topology and the descriptor at admission.
A later `Job` or `Topology` message does not change the instances of an admitted lease.
For each salt, the session regenerates the canonical instance from the nonce, as the coordinator does.

A salt that generation skips counts in `salts_done` and sends no `Result`.
This covers code 13 and code 14 during generation.
It also covers a construction that breaks its own contract, which the session logs as an error.
A skipped salt does not change `best_energy_milli`.
`Status.jobs_done` does not count it, because the backend sampled nothing.

Each family read carries the energy of the whole instance, including the instance `offset`.
The default path adds the offset after exact rescoring.
`Result.solutions` and `best_energy_milli` use that energy.
The normative rules are in [docs/problem-families.md](docs/problem-families.md).
See [Wire extension](docs/problem-families.md#wire-extension) and [Lease admission](docs/problem-families.md#lease-admission).

### Integer quadratic models

`IQM_SAMPLE` is job kind 4. Its `Job.iqm`, field 8, carries an `IqmProblem`.
Variable `i` takes an integer value from 0 to `upper_bounds[i]`, inclusive.
The energy of an assignment `x` is the XQMX energy
`E(x) = Σ h_i·x_i + Σ j_k·x_u·x_v`. The second sum runs over the pairs
`(u, v)` in `edges`. No term couples a variable to itself. This kind has no
constraints.

`IqmProblem` uses the coefficient rules of `IsingProblem`: `encoding`,
`scale`, and little-endian `h` and `j`, with an exact `i32` milli value for
each element. `h` has one value per entry of `upper_bounds`. `j` has one
value per pair. `num_reads` and `num_sweeps` override `SetTarget` as they do
in `IsingProblem`.

A solver claims the kind by listing `IQM_SAMPLE` in `supported_kinds`. A
solver that does not list it answers each `IQM_SAMPLE` job with `Reject`
`UNSUPPORTED_KIND`.

A solver that lists it answers with one `Result`, which holds one `Solution`
per read. `Solution.values`, field 4, holds the value of each variable in
`upper_bounds` order, and `Solution.spins` is empty. `energy_milli` is
`E(values)` in milli. The integer sum is exact and saturates at the ends of
the `i64` range. `Solution.values` is empty for the Ising kinds.

The solver rejects an `IQM_SAMPLE` job with these reasons:

| Reason | When |
|---|---|
| `EXPIRED` | The deadline has passed. |
| `MALFORMED` | `iqm` is missing, `upper_bounds` is empty, `edges.u` and `edges.v` differ in length, `h` and `upper_bounds` differ in length, `j` and the pairs differ in length, a pair names a variable outside `upper_bounds`, a pair joins a variable to itself, or a coefficient breaks the coefficient rules of this section. |
| `TOO_LARGE` | The variables exceed `max_nodes`, the pairs exceed `max_edges`, or `num_reads` exceeds the read limit. |

The model limits below do not apply to this kind. A job at generation 0 is
never cancelled. A job at a higher generation follows section 5.

### Model limits

`Capabilities` fields 14 to 16 state which models a solver solves correctly, beyond `max_nodes` and `max_edges`.
Each is measured in milli units on the model as received.
An unset field makes no claim.

| Field | Meaning |
|---|---|
| `max_degree`, 14 | Most edges incident on one node. `0` is unbounded. |
| `max_local_field_milli`, 15 | Largest local field, the maximum over nodes of the node's absolute bias plus the absolute values of its couplings. `0` is unbounded. |
| `exact_resolution_milli`, 16 | The step at which coefficients are represented exactly. `0` makes no claim. |

A solver rejects a plain job beyond `max_degree` or `max_local_field_milli` with `TOO_LARGE`.
These limits do not apply to legacy leases, and only `max_degree` applies to family leases.
The allowed-values check and the topology-size check of a legacy lease do not apply to a family lease.
A family lease checks `max_nodes`, `max_edges`, and `max_degree` against the declared size bounds of the revision, as [Family contracts](docs/problem-families.md#family-contracts) states.

A solver that lists the `exact-coefficients` feature refuses, rather than quantizes, a coefficient it does not represent exactly.
That covers a coefficient off `exact_resolution_milli`.
A solver without the feature may quantize and must still report exact energies.

### Family support

A solver declares family support at one of three tiers for each family revision.
A generic solver does not list that revision and solves a problem that has a family tag as a plain model.
An accepted-family solver lists the revision in `accepted_families`.
A generated-family solver lists it in `generated_families`.
`solver_id` names the solver across releases.
`Capabilities` has fields 17 to 19: `solver_id`, `generated_families`, and `accepted_families`.
A Rust solver declares `solver_id` and both lists through `Sampler::declaration`.
The default declares the generic tier, with an empty `solver_id` and both lists empty.
The session adds `GENERATOR_ALGORITHM_FAMILY_CHACHA8_V1` to the advertised generators exactly when `generated_families` is not empty (FAM-58).
The session admits family leases for the revisions in `generated_families`.
It checks the family binding of an explicit job for the revisions in `accepted_families`.
A pin on `solver_id` never bypasses these compatibility checks.
See [Capabilities](docs/problem-families.md#capabilities) and [Dispatch and pins](docs/problem-families.md#dispatch-and-pins).

### Warm starts

An `IsingProblem` may carry start states in `initial_spins`, field 9. A
solver that uses them lists the feature string `initial-spins` in
`Hello.capabilities.features` and `Capabilities.features`. A solver that does not list
the feature ignores fields 9 to 12 and runs a cold start.

Each `initial_spins` entry is one state, bit-packed in topology node order.
Node `i` is bit `i % 8` of byte `i / 8`, lowest bit first. Bit
`1` is spin +1 and bit `0` is spin –1. An entry is exactly
`ceil(num_nodes / 8)` bytes, and its padding bits are `0`. The entries come in
order of energy, lowest first.

Three fields set where a seeded anneal starts. The value `0` in
`reversal_s_milli` or `reversal_pause_us` means the solver picks. The value
`0` in `start_beta_milli` selects the default start that follows the table.

| Field | Used by | Meaning |
|---|---|---|
| `start_beta_milli`, 10 | Seeded SA | Inverse temperature the anneal starts from, in milli-units. |
| `reversal_s_milli`, 11 | Seeded quantum processing unit | Anneal fraction `s` that the reverse anneal backs off to, in milli-units, from 1 to 999. |
| `reversal_pause_us`, 12 | Seeded quantum processing unit | Pause at the reversal point, in microseconds. |

A seeded SA run with `start_beta_milli` set to `0` starts at the midpoint of
the beta range in the spacing of its own ladder:

| Ladder | Default start |
|---|---|
| Geometric | `sqrt(beta_hot * beta_cold)` |
| Linear | `(beta_hot + beta_cold) / 2` |

The ladder then runs from the start to `beta_cold` over the same number of
rungs as a cold run. A start larger than `beta_cold` holds the ladder at the start.

The solver applies these rules:

| Condition | Solver behavior |
|---|---|
| `initial_spins` is empty. | Run a cold start and ignore fields 10 to 12. |
| The job has fewer states than `num_reads`. | Seed one read per state. Start the remaining reads cold. |
| The job has more states than `num_reads`. | Use the first `num_reads` states. |
| The solver takes one state per job, as a quantum processing unit does. | Use the first state. |
| A state has the wrong length or a padding bit set. | Send `Reject` with `MALFORMED`. |
| `reversal_s_milli` is 1000 or more. | Send `Reject` with `MALFORMED`. |

The Rust session applies the two `MALFORMED` rules to every job, whether or
not the solver lists the feature.

### Beta ladder

In a version 3 session, a coordinator can set the two ends of the beta ladder
and its shape. A version 2 session has none of these fields. `BetaRange` holds `hot`, the first rung, and `cold`, the last rung. Both are
doubles. `BetaSchedule` is `BETA_SCHEDULE_GEOMETRIC`, with log-spaced rungs, or
`BETA_SCHEDULE_LINEAR`, with evenly spaced rungs.

Each setting has a session field and a model field:

| Field | Scope |
|---|---|
| `Configure.beta_range`, 6, and `Configure.beta_schedule`, 7 | The session default. It applies to each plain job that does not set the field and to each model of a lease. |
| `IsingProblem.beta_range`, 18, and `IsingProblem.beta_schedule`, 19 | One model. It overrides the session default. |

The solver resolves the range and the schedule separately. For each one, the
solver uses the first value that it finds, in this order:

1. The `IsingProblem` field.
2. The `Configure` field.
3. For the range, the range that the solver derives from the coefficients of
   the model. For the schedule, geometric.

Each `Configure` resets both session defaults. A field that the `Configure`
does not set returns to the solver default. The new defaults apply to each job
and each lease that the solver receives after that `Configure`. A lease that
the solver already admitted keeps its ladder. A ladder that is not valid ends
the session on a later `Configure` in the same way as on the first.

The beta ladder does not apply to an `IQM_SAMPLE` job. An IQM solver has its
own configuration, which is a placeholder in this release.

Every version 3 solver gets the range. A solver that has no beta ladder, such
as a quantum processing unit, checks the range and the schedule, and then
ignores a valid range. Every version 3 solver then gives the same answer to a
ladder that is not valid.

A linear schedule needs a solver that lists `linear-schedule`, and a geometric
schedule needs no feature.

A range is valid when both ends are finite, `hot` is greater than 0, and `cold`
is at least `hot`. A schedule is not valid when its value is
unknown, or when it is linear and the solver does not list `linear-schedule`.

| Condition | Solver behavior |
|---|---|
| A range or a schedule on an `IsingProblem` is not valid. | Send `Reject` with `MALFORMED`. |
| A range or a schedule on `Configure` is not valid. | Send `Fatal` with exit code 64 and end the session. |

Models that have the same range and schedule can share one ladder. A solver
that batches models by ladder can then run differently weighted models in one
launch.

### Calibration

A solver can tune itself against reference instances before it mines.
Calibration runs outside the workload: at boot, or as an offline tuning run.
This contract carries the exchange only. The coordinator chooses the
instances and when to calibrate. The solver chooses how to tune.

A solver that serves the exchange lists the feature string `calibrate` in
`Capabilities.features`. The coordinator sends `Calibrate` only to a solver
that lists it. It sends `Calibrate` after `Topology` and before the first
`Job`, and waits for `CalibrateDone` before it sends a job.

`Calibrate` is `CoordMsg` field 10. It holds these fields:

| Field | Meaning |
|---|---|
| `family`, 1 | The family parameters, a `FamilyDescriptor` as a job carries it. |
| `instances`, 2 | One `CalibrationInstance` per reference instance. |
| `deadline_ms`, 3 | Unix time in milliseconds, as `Job.deadline_ms`. `0` sets no deadline. |

Each `CalibrationInstance` holds an `id`, the `nonce`, the
`achieved_energy_milli` of a reference run, and the target
`max_energy_milli`. The topology is the latest `Topology` of the session.

The solver answers each `Calibrate` with exactly one `CalibrateDone`,
`MinerMsg` field 10, unless `Shutdown` ends the session first. It holds an
`outcome` and an optional free-text `summary` for the operator:

| Outcome | Meaning |
|---|---|
| `CALIBRATE_OUTCOME_DONE` | The new tuning is in effect. |
| `CALIBRATE_OUTCOME_FAILED` | The calibration failed. The solver keeps its current tuning. |
| `CALIBRATE_OUTCOME_DEADLINE_PASSED` | The deadline passed first. The solver keeps its current tuning. |

The solver enforces the deadline. When the deadline passes, the solver sends
`DEADLINE_PASSED` at once and keeps its current tuning, even if the work
finishes later. A `Calibrate` that arrives after its deadline gets
`DEADLINE_PASSED`. No outcome ends the session.

The Rust session also answers `FAILED` to a `Calibrate` that arrives before
any `Topology`, or that reaches a solver without the feature. Solvers in
other languages need not answer a `Calibrate` that the coordinator must not
send them.

## 4. The sampler contract

This section is the Rust binding of the language-neutral contract. This
section is not the contract itself.

Sections 2, 3, 5, and 6 are normative for every language.
This section is normative only for Rust solvers.

A Rust solver supplies a `Sampler` and calls `run`.

`sample` is the one required method. It takes an `IsingGraph` and
`SampleParams`. It returns `Result<Vec<SamplerResult>, SampleError>`.
`sample` must not panic.

`IsingGraph<C = f64>` stores coefficients in `h` and `j`.
`Sampler<C = f64>`, `StreamJob<C = f64>`, and `WarmStreamJob<C = f64>`
carry the same coefficient type. The default is `f64`.
The session converts each wire coefficient once when it decodes a job.

The sealed `Coefficient` trait supports `f64`, `f32`, `half::f16`, and
`Fixed<T, SCALE>` for `i32`, `i16`, `i8`, and `I4` storage.
`SCALE` is positive. Fixed-point conversion rounds halfway values away
from zero and saturates. `I4` stores values from `-8` through `7` in one byte.
`Milli` is `Fixed<i32, 1000>` and preserves each wire coefficient.

Report the exact energy of the model your solver receives.
The session checks exactness per problem.

A matching encoding and scale permit direct decoding.
The session still checks the bytes.
It keeps no milli copy for that path.

| Solver coefficient type | Direct encoding | Scale |
| --- | --- | --- |
| `Fixed<i32, S>` | `I32` | `S` |
| `Fixed<i16, S>` | `I16` | `S` |
| `Fixed<i8, S>` | `I8` | `S` |
| `half::f16` | `F16` | 0 |
| `f32` | `F32` | 0 |
| `f64` | `F64` | 0 |

Other legal inputs first decode to exact milli values, then convert through `C::from_milli`.
For types without `Coefficient::EXACT`, the session checks whether `to_unit() * 1000` equals each original milli value.
It retains the milli arrays and replaces reported energies only when that check fails.
`f64` and `Milli` are exact types and keep reported energies.
Generated problems use the same conversion check.
The JSON driver applies it to wire-representable inputs and preserves its existing handling of other JSON values.
Use `quip_protocol::scoring::energy_from_milli` to score stored milli integers.

`BackendIdentity.limits` is a `ModelLimits`, and the session advertises and enforces it.
`ModelLimits::UNSTATED` makes no claim.
A solver that lists `exact-coefficients` gets every job refused whose conversion to `C` is not exact.

`SampleParams.beta_range` is the `(hot, cold)` range of the ladder, or `None` when the solver derives it.
The session sets it from the `beta_range` fields.

`SampleParams.schedule` is a `BetaSchedule`, `Geometric` by default.
The session sets it from the `beta_schedule` fields.
`BetaSchedule::build` builds either ladder.
A solver whose ladder honours `Linear` lists `linear-schedule` in `BackendIdentity.features`.

`BackendIdentity.backend` is `quip_proto::v1::Backend`.
`BackendIdentity.algorithm` is `quip_proto::v1::Algorithm`.
Use `Backend::Cpu` and `Algorithm::Sa` for a CPU simulated annealer.
The [migration name table](MIGRATING.md#identity-names) lists all supported names.
The fixed map in `quip_protocol::session` keeps command-line identity strings lowercase.

The twenty-five defaulted methods are:

| Method | Default |
|---|---|
| `sample_stream` | Serial loop over `sample`. Polls the cancel token at dequeue. |
| `beta_ladder` | `None`. `--solve` reports the ladder that the SDK builds from the request, with `reported_by` set to `"sdk"`. A solver that lists `linear-schedule` must override it. |
| `accepts_leases` | `true`. `false` lists only `ISING_SAMPLE`, advertises no generators and no generated families, and rejects every `ISING_GENERATE` job with `UNSUPPORTED_KIND`. |
| `accepts_iqm` | `false`. The session does not list `IQM_SAMPLE` and rejects every `IQM_SAMPLE` job with `UNSUPPORTED_KIND`. `true` lists the kind and sends its jobs to `sample_iqm`. |
| `sample_iqm` | Returns `DeviceFault` if called without an override. |
| `accepts_calibrate` | `false`. The session answers every `Calibrate` with `FAILED`. `true` adds `calibrate` to the advertised features. |
| `calibrate` | Returns `Declined` if called without an override. |
| `solve_options` | None. Lists the `--solve` options the solver accepts, each with a name and a type. The SDK refuses an undeclared option or a value of the wrong type with exit 64 before it samples. The sampler reads the validated values from `SampleParams::options`. |
| `check_option` | `Ok`. Accepts every value of the listed type. An `Err` refuses the value before sampling, with exit 64 and a message that names the option and the value. |
| `accepts_warm_start` | `false`. `true` adds `initial-spins` to the advertised features. |
| `sample_warm` | Ignores the `WarmStart` and calls `sample`. |
| `sample_stream_warm` | Serial loop over `sample_warm` for a seeded job and `sample` for a cold one. |
| `stream_width` | `1` |
| `declared_stream_width` | `1`. `0` declares a device-dependent width, resolved when the device opens. |
| `utilization` | `0.0` |
| `headroom` | `None`. Each `Status` leaves `headroom` unset and sets `limit_reached` to `false`. |
| `should_throttle` | `false` |
| `max_reads` | `u32::MAX` |
| `apply_config` | No action. |
| `generates_locally` | `false`. The session draws lease problems. |
| `accepts_family_metadata` | `false`. `true` makes the session feed `sample_stream_warm` and pass a `FamilyContext` to `sample_family`. |
| `sample_family` | Ignores the `FamilyContext` and calls `sample_warm` for a seeded job and `sample` for a cold one. |
| `sample_lease` | Returns `DeviceFault` if called without an override. |
| `declaration` | `Declaration::GENERIC`: no `solver_id` and no family listed. |
| `native_topology` | `None`. No native graph, so the session advertises no `native_topology_hash` and every `Topology` fits. |

A `Declaration` holds a `solver_id` and two lists of `FamilyClaim`, `generated` and `accepted`.
A `FamilyClaim` names one or more contracts of the same family, one for each revision, and an optional `only_params` list of canonical parameter bytes.
An empty `only_params` claims every valid parameter set of each listed revision.
Each listed parameter set must pass the schema and bounds of every listed revision.
The session validates the declaration before it runs any mode.
An invalid declaration logs an error and exits 70 in every mode, before the device opens.
`capabilities_for::<S, C>(&id)` builds the advertised `Capabilities` and returns `DeclarationError` for an invalid declaration.
A declaration that lists `generated` claims is also invalid for a sampler whose `accepts_leases` returns `false`.
`DeclarationError::GeneratedWithoutLeases` reports it.

A sampler that returns `true` from `accepts_family_metadata` receives every job through `sample_stream_warm`, and never through `sample_stream`.
`WarmStreamJob.family` holds `Some(FamilyContext)` for a job that passed the checks, and `None` for any other job.
A backend that overrides `sample_stream` must also override `sample_stream_warm`. That override must route each job that has a family context to `sample_family`. Without it, all jobs of that backend run through the default serial loop.
`FamilyContext` gives `contract()`, `family_id()`, `revision()`, `params()`, `instance()`, `offset_milli()`, `section(kind)`, and `source()`.
`section(kind)` returns the payload of one metadata section from the validated region.
`FamilySource` is `Lease { salt_index }` or `ExplicitJob`.
Only the session builds a `FamilyContext`.

A backend with a fixed working graph, such as a QPU, returns it from `native_topology` as a `NativeTopology`.
`NativeTopology::new(nodes, edges)` takes the qubits and the couplers in native ids, in any order.
`hash()` is the FAM-19 topology order digest of the graph with the qubits ascending and the couplers `(min, max)` ascending.
The session reads the graph once, after the device opens.
It advertises the hash as `Capabilities.native_topology_hash` in `Hello` and in the `GetCapabilities` reply.
`fit(nodes, edges)` counts the qubits of a `Topology` that the graph lacks, and the couplers between two live qubits that it lacks.
When a `Topology` does not fit, the session logs the two counts and refuses every lease and `topology_hash` job on it with `TOPOLOGY_MISMATCH`.
C solvers have no native graph.

`sample_family` reports the energy of the graph without the offset.
The session adds the offset for a lease salt (FAM-52) and never for an explicit job (FAM-64).

An explicit job reaches the binding checks in this order:

1. The plain checks (G9): parse, shape, size, model limits, warm start, and beta ladder.
2. A binding with no descriptor, or a pair that `support_code` gives code 5 or 6, takes the generic tier (FAM-65, FAM-69).
3. Codes 7, 8, 9, and 10, then the bounds code 13 and the instance codes 15 and 16, in the order of FAM-65.
4. The `max_reads` check.

The `topology_hash` graph form of a bound job gets code 15 (FAM-64).
`ising_generators::InstanceParts::check_bounds` runs the bounds step that `Instance::new` uses.

### Optional local generation

A solver opts in by returning `true` from `generates_locally()` and overriding this method:

```rust
fn sample_lease(
    &self,
    lease: &Lease,
    topology: &TopologyView,
    params: &SampleParams,
    out: &LeaseSink,
) -> Result<(), SampleError>;
```

The session runs it on a dedicated blocking `quip-lease` thread for each lease.
These calls run concurrently with the sampler stream and can overlap other lease calls.
The session joins them within its shutdown grace window.

Use indices in `0..lease.salt_count()` with `lease.salt(i)` and `lease.nonce(i)`.
Those two methods return zero arrays for an out-of-range index.
`TopologyView` holds the node count, dense edges, and allowed values in draw order.
`TopologyView::draw(nonce)` provides the host draw.
`quip_protocol::chacha8::draw_into` draws any range of the draw stream, so threads or devices can split one problem.
The [miner hardware guide](docs/miner-side-generation.md) gives the complete draw for a device that draws its own problems.

A family lease reaches the solver through `Lease::family()`, which returns `Option<&FamilyLease>`.
A legacy lease gives `None`.
`FamilyLease` exposes `contract()`, `family_id()`, `revision()`, `params()`, `descriptor_digest()`, `topology()`, and `size_bounds()`.
`FamilyLease::generate(nonce)` returns the canonical `Instance` of one salt, with its `h`, `j`, `edges`, and `offset_milli`.
It returns `Err(SaltFault)` for a salt to skip or a construction defect.
`sample_lease` receives the base `TopologyView` of the lease.
The instance graph comes from `FamilyLease::generate`.

Call `LeaseSink::skip(salt_index)` for a salt that `generate` skips.
Treat `SaltFault::Defect` the same way, as the default path does. The default path skips the salt and logs an error.
It counts the salt in `salts_done` and sends nothing. The lowest energy stays unchanged.
It ignores a repeated index and returns `Err(LeaseStopped)` on the same conditions as `push`.

A local sampler reports each family read with the FAM-33 energy, including the instance offset.
`push` and `screen` forward that energy unchanged.
The default path adds the offset itself, so only a local sampler must add it.

Call `LeaseSink::push(salt_index, reads)` once for each finished salt, including an empty read set.
It takes `Vec<SamplerResult>` and returns `Result<(), LeaseStopped>`.
Poll `LeaseSink::is_stopped()` before more work.
It covers cancellation, deadlines, shutdown, completion, and a closed writer.
This method has no `CancelToken` parameter.

`LeaseSink::push` packages every non-empty read set into a `Result` and sends it unchanged.
It does not filter by target and does not redraw or rescore the submitted reads.
The backend owns its own device-energy audit.
The coordinator verifies everything it receives.
A sampler panic is still a device fault and ends the run.
C solvers use the default lease path and have no local-generation callback.

### Integer quadratic models

A solver serves `IQM_SAMPLE` by returning `true` from `accepts_iqm()` and
overriding this method:

```rust
fn sample_iqm(
    &self,
    model: &IqmModel,
    params: &SampleParams,
) -> Result<Vec<Vec<u32>>, SampleError>;
```

`accepts_iqm()` defaults to `false`, and the session then lists no
`IQM_SAMPLE` and rejects the kind. `sample_iqm` defaults to a `DeviceFault`.
`IqmModel` holds `upper_bounds`, `h_milli`, `j_milli`, and `edges`.
`sample_iqm` returns exactly one assignment per read. The session and
`--solve` call it on a blocking thread. They check the count, check that
each assignment has one value per variable within its bound, and score it
with `IqmModel::energy_milli`. The SDK reports output that fails a check as
a `DeviceFault`. The session runs at most `stream_width` calls of
`sample_iqm` at once. These calls can overlap the Ising `sample_stream`.
A backend that serves both kinds on one device must serialize its
own device access. After `Shutdown`, a running call delays the session no
longer than the grace deadline. For a
session job, the sweep budget comes from the same sources as for an Ising
job, and the seed from the OS.

### Calibration hook

A solver serves the `Calibrate` exchange by returning `true` from
`accepts_calibrate()` and overriding this method:

```rust
fn calibrate(
    &self,
    request: &Calibrate,
    topology: &Topology,
) -> Result<Calibration<Self>, SampleError>;
```

`accepts_calibrate()` defaults to `false`. The session then removes
`calibrate` from the advertised features and answers each `Calibrate` with
`FAILED`. A `true` value adds `calibrate` to the features.
`calibrate` defaults to `SampleError::Declined`.

The session calls `calibrate` on a blocking thread, one call at a time, with
the latest `Topology`. The hook must not change the tuning itself. It returns
the change as a `Calibration`, which holds a summary and a function that
applies the change. The session applies it only when the hook returns `Ok`
before the deadline, and then answers `DONE`. An `Err` or a panic answers
`FAILED` with the error text. A hook still running at the deadline answers
`DEADLINE_PASSED`, and the session drops its change when it returns. The
session cannot stop the thread, so a long search should check the deadline
itself. After `Shutdown`, a running call delays the session no longer than
the grace deadline.

Jobs are not held while a calibration runs. If a coordinator sends a job
before `CalibrateDone`, the hook and its `apply` run alongside `sample`, so
both must be safe in that case.

### Sampling errors

`SampleError` has four variants. Plain jobs use these wire responses:

| Variant | Meaning | Plain-job response |
|---|---|---|
| `Capacity` | The job exceeds a device bound. An identical job fails again. | `RejectReason::TooLarge` |
| `DeviceBusy` | The device is busy now. An identical job may succeed later. | `RejectReason::Overloaded` |
| `DeviceFault(String)` | The device does not recover without a restart. | `RejectReason::Overloaded`, then `Fatal` |
| `Declined(String)` | The solver ran and has no solution to report for this instance. An identical job fails again. | `RejectReason::NoSolution` |

For a plain job, `DeviceFault` sends a reject and `Fatal` with `exit_code = 70`.
For a lease, a device fault ends the session with `Fatal` without a per-salt reject.
Nonfatal lease sampling errors do not produce results.

The session calls `sample_stream_warm` instead of `sample_stream` only when
`accepts_warm_start` returns `true`. The session then passes each job as a
`WarmStreamJob`. Its `warm_start` holds the decoded states, cut to
`num_reads`, and the start point. A solver that uses warm starts overrides
`accepts_warm_start` and `sample_warm`. A solver that keeps more than one
model in flight overrides `sample_stream_warm` instead of `sample_warm`.

### Per-job cost and budget reporting

`SamplerMeta` reports the device time of one job:

| Field | Meaning |
|---|---|
| `device_access_time_us` | Device time the job used, in microseconds, for any backend. |
| `qpu_access_us` | QPU time only, in microseconds. Zero for every other backend. |

A job that the solver cancels or rejects can still cost money, because a
device may bill the time it ran before it stopped. Such a job has no `Result`
and so has no `SamplerMeta`. The solver reports the cost in `Status`. Every
`Status` carries the `headroom` of that moment. Time billed for a cancelled or
rejected job lowers the `headroom` in the next `Status`. The coordinator reads
it from the `Status` that answers a `Ping`. The protocol has no per-job cost
field in `Status`.

`Status` has two fields for the budget:

| Field | Meaning |
|---|---|
| `headroom` | The fraction of the spending or capacity budget still available, from `0.0` to `1.0`. It is unset when the solver reports none. |
| `limit_reached` | The solver has hit a limit. Default `false`. |

A solver that sends `headroom` keeps it within `0.0` to `1.0`. A solver that
sends `limit_reached` as `true` refuses every new job with `OVERLOADED` until
the limit resets, and then sends `limit_reached` as `false` in a later `Status`.

In the Rust binding, `Sampler::headroom` returns `Option<Headroom>`. The
session copies `Headroom.fraction` and `Headroom.limit_reached` into each
`Status` without change. The default is `None`: `headroom` stays unset and
`limit_reached` stays `false`. The session does not refuse jobs for the solver.
A solver that reports `limit_reached` as `true` returns `SampleError::DeviceBusy`
from `sample` until the limit resets, which sends `OVERLOADED`.

## 5. Cancellation

These wire rules apply to every language. The Rust binding follows.

The coordinator sends `Cancel { max_generation }`. The solver abandons jobs whose nonzero generation is at or below `max_generation`.
It stops work on those jobs and sends no `Result` for them.
It reports the abandoned generation in `Status.abandoned_generation`.

A job carries its own cancellation watermark, and that watermark is
optional. A job with no watermark is never cancelled by this mechanism.
Generation `0` means no watermark.
Mempool jobs use this value and survive every `Cancel`. The watermark
is opaque and monotonic, so repeated or out-of-order `Cancel` messages are
idempotent.

A solver that owns its own sweep loop must check for cancellation at its
checkpoints, not only when it takes a job off the queue. A long sweep that
only checks at dequeue keeps burning device time on work nobody is waiting
for.

In the Rust binding, the watermark reaches the solver as
`StreamJob.watermark: Option<u64>`, and the solver checks it by calling
`CancelToken::is_cancelled(watermark)`. The `CancelToken` itself is never
optional. The `None` belongs to the job's watermark.

### Lease stops

| Event | Default session behavior |
| --- | --- |
| `Cancel` covers a nonzero lease generation | Stop drawing. Send `LeaseDone` and one credit refund at once with the salts finished so far. Drop later outcomes. |
| `Shutdown { grace_ms }` | Stop drawing. Accept outcomes until the lease close deadline, `grace_ms - min(grace_ms / 4, 250 ms)`. Then send `LeaseDone` and one credit refund. Exit within `grace_ms`. |
| A nonzero `deadline_ms` passes | Stop drawing. Send `LeaseDone` and one credit refund at once with the salts finished so far. Drop later outcomes, as for cancellation. |
| Stream closes or the session becomes fatal | Abandon leases without a guaranteed `LeaseDone`. |

`Status.abandoned_generation` reports the cancellation watermark.
The miner commits `LeaseDone` and its credit refund to the outbound queue without an intervening await.
If the connection stays open, the coordinator receives both messages together.
`Status.jobs_done` counts completed plain jobs plus sampled lease salts.
A skipped family salt counts as a finished salt for `LeaseDone`, and a skip is subject to the same stop rules as a completed salt.

For local generation, shutdown makes `LeaseSink::is_stopped()` true immediately, so the sampler starts no new salts.
The sink accepts pushed results from work already running until the lease close deadline.
It forwards them unchanged: it does not filter by target, redraw, or rescore.
`LeaseSink::push` ignores a repeated salt index.
Cancellation and lease expiry reject later pushes and queued results after the summary.
A session task closes cancelled local leases even when the sampler does not return.
A local fatal error or panic sends `Fatal` without `LeaseDone` or a credit refund for that lease.

Live local workers cannot exceed the advertised credit window.
The session removes finished workers before starting another worker.
If stopped workers still fill that window, the session sends a device-fault `Fatal` stating that stopped lease workers did not retire.

`Cancel` remains generation-only. It cannot address one lease by job identifier.
Size the count and absolute Unix deadline for short leases, then renew work.
A zero deadline means no deadline.

## 6. Conformance

A solver is conformant when all of these hold:

- `quip-solver-drive <solver-binary> unix://<socket>` reports a conformant
  session.
- `quip-solver-drive --solve <solver-binary>` reports no failed case.
- A solver that lists `generated_families` passes the family gate, `quip-solver-drive --family <solver-binary> unix://<socket>`, as [Family conformance](docs/family-conformance.md) defines it.
- The adaptive parameters of the solver match the `golden_adapt.json` cases.
- Every `Status.headroom` the solver sends is within `0.0` to `1.0`.
- A solver that lists `calibrate` gets one `Calibrate`, after `Topology` and
  before the first job, with a deadline two seconds ahead. The driver
  expects exactly one `CalibrateDone`. A `DONE` or `FAILED` answer arrives by
  the deadline. A `DEADLINE_PASSED` answer arrives at the deadline. The
  driver allows one second for delivery. A solver that does not list the
  feature gets no `Calibrate` and must send no `CalibrateDone`.
- Every session sends one `IQM_SAMPLE` job at generation 0. When the solver
  lists the kind, the driver requires a `Result` whose values are within the
  bounds and whose energies are the scores of those values. Otherwise the
  solver must reject the job with `UNSUPPORTED_KIND`.
- Every session sends one `ISING_GENERATE` lease. A solver that does not list
  the kind must reject it with `UNSUPPORTED_KIND`.
- A version 3 session gets the beta ladder cases. The driver sends a later
  `Configure` with a range, then five jobs, then one more `Configure` that
  clears the range. A version 2 session gets none of these messages. The
  table shows the answer that each job needs.

  | Job | Required answer |
  |---|---|
  | No ladder field, so the session default applies | `Result` |
  | A valid range and a geometric schedule | `Result` |
  | A linear schedule | `Result` when the solver lists `linear-schedule`. `Reject` with `MALFORMED` otherwise. |
  | A range whose `cold` end is below `hot` | `Reject` with `MALFORMED` |
  | An unknown schedule value | `Reject` with `MALFORMED` |

  A `JobRequest` in answer to a later `Configure` fails the credit count.
- The driver cannot see which ladder a session solver ran, because a `Result`
  does not report it. The `--solve` gate checks the ladder itself.
- A solver whose final `Status` has `limit_reached` set to `true` refuses the
  next job with `OVERLOADED`. The driver sends a `Ping` after every other job
  of its walk. When the answering `Status` has `limit_reached`, the driver sends
  one more job and expects `Reject` with `OVERLOADED` and no `Result`. A solver
  that clears `limit_reached` before that `Ping` gets no probe.

The driver spawns any executable. The driver speaks the proto over the
socket. This definition holds for a solver written in any language.

Every session sends one job that carries `initial_spins`, and every solver
must return a `Result` for it. A solver that lists `initial-spins` gets two
more jobs. It must reject a state of the wrong length with `MALFORMED`. It
must also return the planted ground-state energy of a 4096-spin ring when
that ground state is its seed. A cold anneal of the same sweep budget leaves
domain walls in the ring and does not reach that energy.

The `--solve` gate reads `--capabilities`, then runs one problem per case.
Every solver must pass the base cases:

- An eight-node ring solves, with the output fields that section 2 lists and energies that score correctly.
- The same seed gives the same samples.
- Each malformed input in section 2 exits 64 and writes nothing.
- `option-undeclared`: an option that the solver does not list exits 64.

Other cases run only when the solver advertises the behaviour:

| Advertised | Case |
|---|---|
| `linear-schedule` | A linear schedule solves. Every read reports a `beta_ladder` with `reported_by` set to `"sampler"`, kind `linear`, and the linear ladder of the request. Without the feature, it exits 64. |
| `solveOptions` not empty | `option-valid` sends each listed option alone with a value of its type: `true`, `1`, `1.5`, or `"default"`. The ring must solve, or the solver exits 64 with a message on stderr. `option-wrong-type` sends each listed option with a value of another type, which exits 64. |
| `maxDegree` | A star at the limit solves. One more leaf exits 65. |
| `maxLocalFieldMilli` | A local field at the limit solves. One step more exits 65. |
| `exact-coefficients` and `exactResolutionMilli` | A coefficient on the step solves. One off the step exits 65. |
| `anneal-time` | The ring with an anneal time solves and echoes it. An anneal time of 0 exits 64. Without the feature, any anneal time exits 64. |
| `embed` | A complete graph on 24 nodes solves under `--embed`, with an `embedding` object on every read. Without `--embed`, it exits 65. |
| `IQM_SAMPLE` in `supportedKinds` | The IQM form of a four-variable ring solves. Each value is within its bound, and each energy is the score of its values. One bound short exits 64. Without the kind, the IQM form exits 64. |

No quantum annealer in service has a native degree of 23, so the complete
graph on 24 nodes is off every working graph.

A Rust solver repository may use this convenience form:

```rust
use quip_solver_conformance::driver::drive_miner;
use quip_solver_conformance::families::drive_miner_family;
use quip_solver_conformance::solve::drive_solve;

#[tokio::test]
async fn solver_is_conformant() {
    let report = drive_miner(bin, "unix:///tmp/s.sock").await;
    assert!(report.is_conformant());
    let report = drive_solve(bin).await;
    assert!(report.is_conformant(), "{}", report.summary());
    let report = drive_miner_family(bin, &[], "unix:///tmp/f.sock").await;
    assert!(report.is_conformant(), "{}", report.summary());
}
```

## 7. Versioning

Release `0.0.2-rc3` uses protocol version 2 and breaks the v1 wire contract.
The protobuf package remains `quip.v1`.
The retired field numbers remain reserved.

Release `0.0.18-rc2` uses protocol version 3, which adds the beta ladder fields.
A coordinator supports versions 2 and 3 during the change, so a version 2 solver keeps working.
A version 3 solver needs a coordinator that supports version 3.
Update the coordinator before the solvers.
A later release removes version 2.

Pin a tag. Never a branch, and never a bare revision.

A change to any of these is a major version:

- A field removed or renumbered in `proto/quip/v1/miner.proto`.
- A method added to, or removed from, the `Sampler` trait without a default.
- A change to the type or meaning of `SampleError`, `CancelToken`,
  `StreamJob`, `StreamResult`, `IsingGraph`, `SampleParams`, or
  `SamplerResult`.
- A change to any golden vector.

A change to any of these is a minor version:

- A message, field, or remote procedure call added to the proto.
- A defaulted method added to the `Sampler` trait.
- A golden vector case added.
- A new family revision. Its golden vector case is the added case.

Never change the output of an existing family revision. Publish a new revision instead.
The session version and the family revision are separate.
The chain runtime version is also separate from both.

The contract is close to frozen by design. A solver repository that pins a
tag and never moves it keeps working.

## 8. The `--capabilities` mapping

The `--capabilities` output maps the `Capabilities` message to JSON.
Field names are lowerCamelCase.
Identity enums use the fixed lowercase names, rather than protobuf enum names.
The fields are:

- `backend`
- `algorithm`
- `supportedKinds`
- `maxNodes`
- `maxEdges`
- `features`
- `protocolVersion`
- `streamWidth`
- `encodings`
- `generators`
- `nativeTopologyHash`. Omit it when unset. The value is standard base64
  because protobuf JSON maps `bytes` that way. `--capabilities` never sets it,
  because it runs with the device closed. The session sets it from
  `Sampler::native_topology`.
- `maxDegree`, `maxLocalFieldMilli`, and `exactResolutionMilli`. Omit each
  when unset. A set `0` is printed.
- `solverId`, `generatedFamilies`, and `acceptedFamilies`. Omit each when empty.
  Each family entry omits an empty `paramsDigests`. Digests are standard base64.

`backend` and `algorithm` keep names such as `"cpu"`, `"sa"`, and `"dwave-qpu"`.
Job kinds, encodings, and generators use their protobuf enum names.
For an `f64` CPU sampler, the output has this shape:

```json
{
  "backend": "cpu",
  "algorithm": "sa",
  "supportedKinds": ["ISING_SAMPLE", "ISING_GENERATE"],
  "maxNodes": 100000,
  "maxEdges": 1000000,
  "features": [],
  "protocolVersion": 3,
  "streamWidth": 1,
  "encodings": ["COEFFICIENT_ENCODING_I32", "COEFFICIENT_ENCODING_F64"],
  "generators": ["GENERATOR_ALGORITHM_BLAKE3_CHACHA8_V1"]
}
```

The Rust session advertises `I32` plus the solver's own encoding, without duplicates.
`Fixed<I4, S>` advertises only `I32`.
Rust and C solvers advertise the default generator even without local generation, unless a Rust sampler returns `false` from `accepts_leases`.
The Python and TypeScript examples advertise only `ISING_SAMPLE` and `I32`, with no generators.

`streamWidth: 0` declares a width that is a property of the opened device,
such as a lane count derived from a GPU's multiprocessor count.
`--capabilities` answers with the device closed, so `0` is the honest static
answer. The in-session `Capabilities` reply comes from a session that holds
the device open, and carries the live width instead. `nativeTopologyHash`
follows the same rule: the session sets it when the sampler reports a native
graph. These are the two fields where the two answers can differ.
`solverId`, `generatedFamilies`, and `acceptedFamilies` come from `Sampler::declaration`.
They never differ between `Hello` and the `GetCapabilities` reply.
A binary with an invalid declaration exits 70 before it prints any capabilities.

## 9. Adding a solver in another language

The normative wire contract is `proto/quip/v1/miner.proto`. Section 2 states the session-mode command line.

`quip-solver-dwave` is the working example of a solver built this way today.

### Now

These pieces exist now:

- The proto.
- The `quip-solver-core` wheel: protocol primitives, scoring, wire encoding, and
  exit codes.
- `quip-solver-drive` as the conformance gate for a solver in any language, in session mode, with `--solve`, and with `--family`.
- C and C++ through a C binary interface with a registered callback. `quip_solver_run`
  carries the session loop and calls the sampler callback the solver
  registers. The artifact is `libquip_solver_c` plus `quip_solver.h`, attached
  to each release. `examples/cpp` is a conformant solver built on it.

The `quip-solver-core` wheel carries protocol primitives and handshake helpers. It
does not carry the session loop. A Python solver written today must write
the state machine itself.

The release pipeline builds the C library on `rust:1.97.1`, which links
glibc 2.39. The artifact requires a host with glibc 2.39 or later. A solver on an older distribution must build
the crate itself rather than use the attached artifact. The smoke test
compiles with the released tarball on that same image, so it proves the
header matches the object but not the floor. A smoke image on an older glibc
is future work.

### Next

Next work adds the remaining first-class bindings that carry the session loop.
A solver in that language then supplies only a sampler.

- Python through PyO3.
- Node through a napi-rs addon.

Both wrap the one Rust loop. They do not reimplement the loop.

### Not planned

Browser WebAssembly is not planned. A browser cannot open a Unix or raw TCP socket.

A browser would need a new transport on both the solver and the coordinator.
A new transport is a protocol change.
