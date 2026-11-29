# `quip-solver-core`

This repository is the shared Quip solver contract. A solver binary accepts
Ising problems and returns spin configurations with their energies.

Rust solvers supply a `Sampler` and call `run`.
C and C++ solvers register sampling callbacks with the C library.
The Python wheel and npm package carry consensus primitives and generated gRPC stubs.
Python and TypeScript solvers provide their own session loops.

The full contract is in [SPEC.md](SPEC.md).
[CHANGELOG.md](CHANGELOG.md) lists the 0.0.18-rc1 changes.
[MIGRATING.md](MIGRATING.md) covers solver API changes.
Releases from `0.0.2-rc3` to `0.0.17` use protocol version 2.
The [version 2 upgrade guide](docs/coordinator-upgrade-v2.md) lists those wire changes.
Releases from `0.0.18-rc1` use protocol version 3, which adds the beta ladder fields.
A coordinator supports both versions, and the
[version 3 upgrade guide](docs/coordinator-upgrade-v3.md) gives the rules.
The [family release](docs/family-release.md) lists the families, the package versions, and the upgrade order of the release.
The [miner hardware guide](docs/miner-side-generation.md) describes how a GPU or other device draws lease problems.
The [topology file format](docs/topology-format.md) defines the `.bin.gz` files that hold the family vectors topologies.

## Crates

| Crate | What it holds |
| -- | -- |
| `quip-solver-core` | The `Sampler` trait, Ising and compressed sparse row types, inverse-temperature ladder, adaptive budget, session loop |
| `quip-proto` | Generated tonic and prost stubs for `proto/quip/v1/miner.proto` |
| `quip-protocol` | Wire codec, energy and diversity scoring, handshake, ChaCha8 draw |
| `ising-generators` | Family descriptors, canonical instances, ChaCha8 streams, and nonce derivation, `no_std` |
| `quip-solver-conformance` | Golden vectors and the scripted session driver |
| `quip-protocol-py` | PyO3 bindings exposing `quip-protocol` scoring and wire primitives and the family generator to Python |
| `quip-protocol-wasm` | WebAssembly bindings behind the npm package |
| `quip-solver-c` | C binary interface over the session loop, shipped as a release artifact |

## Install

Every binding ships from its own registry. The C library ships as a release
artifact, because a C consumer wants the compiled object and the header.

### Rust

```toml
[dependencies]
quip-solver-core = "0.0.18-rc1"

[dev-dependencies]
quip-solver-conformance = "0.0.18-rc1"
```

One dependency is enough. `quip-solver-core` re-exports `quip_proto` and
`quip_protocol`. Default `Sampler` implementations use `IsingGraph<f64>`
and `quip_solver_core::quip_protocol::scoring::energy_milli`.

A solver can select `Sampler<Milli>` to receive exact wire coefficients.
Import `Milli` from `quip_solver_core::coefficient`. Its stored integer is
available through `.0`. Score those integers with
`quip_solver_core::quip_protocol::scoring::energy_from_milli`.
The Rust example shows this choice.

### Python

```sh
pip install quip-solver-core
```

The wheel exposes `scoring`, `wire`, `families`, and `lease`. The `families` module
builds the canonical instance of a family lease with `families.generate`. It
takes the descriptor, the topology as node and edge lists, and the nonce.
`families.validate_instance` checks an explicit instance.

A miner that builds many salts of one lease uses `families.Generator`. The
constructor takes the `generate` arguments without the nonce. It runs the
descriptor and topology admission once and keeps the topology work that does
not depend on the nonce. `Generator.generate(nonce)` returns the instance that
`families.generate` returns for the same arguments. It raises the same
`SaltSkipped` and `GeneratorDefect` errors. The constructor raises the
`AdmissionError` that `generate` raises.

`Generator.generate_batch(nonces, threads=0)` builds every nonce on Rust
threads. `threads=0` uses the available parallelism. Element `i` of the result
is the `Instance` of `nonces[i]`, or a `SaltSkipped` exception object when the
salt gives no instance. The call does not raise `SaltSkipped`. A defect raises
`GeneratorDefect` for the first defective nonce, after the call builds every
nonce. `generate`, `Generator.generate`, and `generate_batch` release the
Python global interpreter lock (GIL) while they build, so caller threads run in
parallel.

An `Instance` gives its arrays as lists (`node_ids`, `edges`, `h`, `j`) and as
little-endian `int64` bytes (`node_ids_i64`, `edges_i64`, `h_i64`, `j_i64`).
`edges_i64` is flat: `u0, v0, u1, v1, ...`. Read the bytes without a copy:

```python
import numpy as np

gen = families.Generator(family_id, revision, params, params_digest, nodes, edges)
instance = gen.generate(nonce)
h = np.frombuffer(instance.h_i64, dtype="<i8")
positions = np.frombuffer(instance.edges_i64, dtype="<i8").reshape(-1, 2)
```

NumPy marks these arrays read-only. Each read of a `*_i64` property builds new
bytes. Each read of `digest` or `canonical_bytes()` computes the value again,
with the GIL released. For an explicit
family job, compute its `descriptor_digest` argument with
`families.descriptor_digest`, because the job does not carry that digest.

The `lease` module gives the salts and nonces of a lease. `lease.Lease` takes
the serialized `IsingProblemGenerator` and checks it. Its `salt`, `nonce`,
and `index_of` methods give the values that the Rust session and the chain
compute. `lease.derive_nonce` gives the nonce of one salt. `lease.draw` gives
the `GENERATOR_ALGORITHM_BLAKE3_CHACHA8_V1` fields and couplings of a nonce.
It takes the topology as node and edge lists. A fault raises `LeaseError`. Its
`name` attribute holds a stable name for the fault.

### Node packages

```sh
npm install @quip.network/quip-solver-core
```

### Native libraries

Download `quip-solver-clib-<tag>-linux-amd64.tar.gz` from the release page. It
holds `libquip_solver_c.so`, `libquip_solver_c.a`, and `include/quip_solver.h`.

## Samples

`examples/` holds a conformant mock solver in four languages. Rust, C++,
Python, and TypeScript each consume the published artifact and pass
`quip-solver-drive`. Start there rather than from this README.

## Conformance

A solver is conformant when `quip-solver-drive` reports a conformant session
and a conformant `--solve` run.
The `--family` gate applies to a solver that lists generated families.

```sh
cargo build -p quip-solver-conformance --bin quip-solver-drive --release
./target/release/quip-solver-drive <solver-binary> unix:///tmp/quip-check.sock
./target/release/quip-solver-drive --solve <solver-binary>
./target/release/quip-solver-drive --family <solver-binary> unix:///tmp/quip-family.sock
```

Exit code 0 means conformant. With `--family`, a revision that the solver
lists in `generated_families` but the driver cannot drive fails the gate. The
driver spawns any executable, so this works for a solver in any language.

## Build toolchain image

CI jobs on linux/amd64 run on a prebuilt image, so no job installs system
packages or toolchains at run time. `.gitlab/ci-toolchain.Dockerfile` defines
it. The image holds the Rust toolchain from `rust-toolchain.toml` with clippy,
rustfmt, and the `wasm32-unknown-unknown` target, plus protoc, Node.js 24, npm,
wasm-pack, shellcheck, shfmt, and a Python virtual environment in `/opt/venv`.
The environment holds maturin, twine, grpcio-tools, and ruff. The Dockerfile
carries every version pin and checksum. Repository source, npm packages, and the
cargo registry stay out of the image.

The `build-toolchain-image` job builds the image with kaniko. It runs
automatically on a branch pipeline whose Dockerfile differs from `main`. In a merge
request pipeline, you start it by hand. It never runs on a tag pipeline.

Jobs reference the image by digest in `TOOLCHAIN_IMAGE` in `.gitlab-ci.yml`. A
rebuild does not change what jobs run until you update that digest. To change
the toolchain:

1. Edit the Dockerfile and push. A branch pipeline builds the image. If the
   branch has an open merge request, start the job in the merge request
   pipeline.
2. Copy the `TOOLCHAIN_IMAGE=` line from the end of the job log into
   `.gitlab-ci.yml`.

Run the job by hand when a pinned tool changes without a Dockerfile edit. Run it
to pick up a security update to the Debian packages, or to
rebuild after the registry deletes the image.

## Licence

Apache-2.0. See [LICENSE](LICENSE) and [NOTICE](NOTICE).
