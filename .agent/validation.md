# Validation and review

Choose checks for the affected behavior. Run commands from the repository root unless stated otherwise.

## Fast pre-PR validation (`make agent-check`)

Run `make agent-check` (or `scripts/agent-check --all`) before opening or updating a PR. It inspects changed paths and runs the matching CI gates locally:

- **Rust & architecture**: `cargo fmt --check`, `cargo clippy --all-targets --all-features -- -D warnings`, `cargo test` (default and `--all-features`), and `scripts/overtruss-gate` (`overtruss-rust`).
- **Dependencies & minimal versions**: `cargo deny --locked --all-features check`, `cargo audit --deny warnings`, and `.github/scripts/check-minimal-versions.sh` when `Cargo.toml` changes. Always set explicit minor/patch floors when adding crates or enabling features (for example `petgraph = "0.8.3"`, `tokio-stream = ">=0.1.14"`).
- **Web design system**: `scripts/overtruss-web-gate` (`make web-check`) enforces `overtruss-web.json` (`type-scale`, `type-weight-set`, `tokens-defined`) against `design/tokens.css`.
- **Integration UI & snapshots**: `node --test tools/github-contract/view.test.cjs tools/integration-host/*.test.cjs` verifies `demo.py` snapshot embedding and host views whenever `tools/integration-host/`, `tools/github-contract/`, or `design/tokens.css` changes.
- **Docs & inventory**: `make docs-check`, `make repo-check`, and `make docs-cms-check`.

## Build and validation

Rust uses edition 2021. Normal development uses the stable toolchain. Native builds can require a C/C++ toolchain, libclang, and CMake for RocksDB.

Runtime acceptance requires Python 3.10 or newer and OpenSSL. Integration acceptance requires Node 22.18 or newer and OpenSSL. The docs builder uses the exact Python version in [.python-version](../.python-version), normally through `uv`.

| Change | Commands |
| --- | --- |
| Release automation | `python3 -m unittest discover -s scripts/tests -p 'test_draft_release.py' -v`; `actionlint .github/workflows/release.yml` |
| Format Rust | `cargo fmt --all -- --check` |
| Lint Rust | `cargo clippy --locked --workspace --all-targets --all-features -- -D warnings` |
| Test default features | `cargo test --locked --workspace` |
| Test all features | `cargo test --locked --workspace --all-features` |
| Runtime storage and policies | `cargo test --locked -p ipe-core --features approvals` |
| Server boundaries | `cargo test --locked -p ipe-server` |
| Shared JSON and integration | `cargo test --locked -p ipe-json -p ipe-integration` |
| Runtime HTTP acceptance | `make runtime-acceptance` |
| Policy documents and imports | `make policy-acceptance` |
| Integration acceptance | `cargo build --locked -p ipe-integration --bins`, then `cargo test --locked -p ipe-integration --test discovery_acceptance -- --ignored` |
| TypeScript provider | In `testing/integration`: `npm ci`, `npm run check`, and `npm test` |
| Integration package cache | `npm ci --ignore-scripts --prefix tools/integration-packages`, then `npm test --prefix tools/integration-packages` |
| Hosted integrations | `cargo test --locked -p ipe-integration host --lib`; `node --test tools/integration-host/*.test.cjs`; see [live proof](../docs/integration-host.md) |
| GitHub contract capture | `cargo test --locked -p ipe-integration github_contract --lib`; see the [live proof and view checks](../docs/github-contract-spike.md#proof-and-next-questions) |
| Runtime performance | `cargo bench --locked -p ipe-core --features approvals --bench v2_evaluation` |
| Rust module structure or imports | `scripts/overtruss-gate` |

The `approvals` feature enables the runtime modules in `ipe-core`. Default-feature tests alone do not exercise them. Test both feature configurations when changing feature gates or dependencies.

For script adapter or SDK changes, run the shared JSON/integration tests and integration acceptance checks above. After `npm ci --prefix testing/integration`, check the typed adapter example:

```sh
testing/integration/node_modules/.bin/tsc --noEmit --strict --target ES2022 --module NodeNext --moduleResolution NodeNext --types node testing/integration/adapters/read-step.ts testing/integration/hosted/typed-observation.ts testing/integration/hosted/domain-types.ts testing/integration/hosted/governance-types.ts --typeRoots testing/integration/node_modules/@types
```

For Rust changes, run formatting, lint, and the affected tests. Before handoff, run workspace tests when shared behavior or dependencies change. Run acceptance checks when API or trust-boundary behavior changes. For documentation-only changes, check links and examples; Rust tests are not normally needed.

Measure performance changes against the same workload and environment. Do not reuse historical latency or coverage claims as new results.

For structured design documents, run `make docs-cms-check`.
This uses pinned Docuchango 1.20.0 with read-only metadata, link, and requirement-traceability checks.
It scans the folders in [docs-project.yaml](../docs-cms/docs-project.yaml), not all existing documentation.
Use `uvx docuchango==1.20.0 validate --skip-build` only when applying reviewed automatic repairs.

For documentation-site changes:

```sh
npm ci --prefix docs --ignore-scripts
make docs-check
```

## Structural architecture checks

OverTruss measures the structure of the Rust workspace. The enforced check set
is listed in [scripts/overtruss-gate](../scripts/overtruss-gate). The
pre-commit hook and the CI job "Structural checks" run that script. Run it
before you hand off Rust changes that move modules, add crates, or change
imports.

The architecture is declared in the root [Cargo.toml](../Cargo.toml) under
`[workspace.metadata.overtruss]`:

- Layers, outermost first: `adapters` (ipe-server, ipe-integration, and their
  bins), `runtime` (ipe-core, ipe-parser), and `shared` (ipe-json). Inner
  layers do not name items of outer layers.
- Effect limits: `runtime` forbids env, fs, net, process, and terminal effects;
  it reads the clock for evidence expiry. `shared` forbids all six effects.
- API vocabulary: `owned-api-types` allows `serde_json` and `axum` in public
  APIs. Evidence is JSON, and the host mounts on axum.

The unsafe budget baseline lives in `truss/baselines/`. A recorded baseline may
only shrink.

To run the checks yourself, install `overtruss-rust` (see the
[OverTruss README](https://github.com/jrepp/overtruss#readme)) and the
`rust-src` component, then run `overtruss-rust audit` for the full inventory.
Some codes carry recorded debt that the tool cannot baseline yet; the gate
script lists them with reasons. Do not add a code to the gate until its
findings reach zero and `overtruss-rust check <code>` passes.

See the [Makefile](../Makefile) and the [runtime](../.github/workflows/runtime-data.yml), [integration](../.github/workflows/integration.yml), and [general CI](../.github/workflows/ci.yml) workflows for exact automation. `justfile` delegates to Make. Run `make repo-check` after changing repository structure or contributor entry points.

Acceptance guides explain prerequisites, cleanup, and report paths: [runtime](../acceptance/runtime-data/README.md) and [integration](../acceptance/integration-discovery/README.md). Keep generated credentials temporary. Stop processes started for a test or preview.

## Merge automation

Read the [Mergify queue guide](../docs/merge-queue.md) before changing required checks or PR triggers.
Run `actionlint`, `mergify config validate`, and the queue regression tests listed in that guide.
Required workflows must run on ordinary PRs and Mergify batch PRs, including workflow-only changes.

## Commits and review

Use Conventional Commits, such as `fix(runtime): reject expired evidence`. Keep messages technical. Omit emoji, tool branding, and attribution tags.

[Commit validation](../scripts/check-commit-msg) and [pre-commit hooks](../.pre-commit-config.yaml) define the local checks. Do not weaken checks to make a change pass. Report existing failures separately.

A PR description should state the problem, the resulting behavior, and the verification performed. Include compatibility changes and material limitations. Distinguish proposed designs from implemented behavior.

Release notes come from merged PRs. Use clear titles, release labels, and explicit migration notes.
Do not add manual changelog entries. Follow the [release guide](../docs/release-guide.md).

## Native compilation and bounded guest tests

The pinned RocksDB headers need an explicit `cstdint` include with newer Linux C++ toolchains.
Cargo target flags provide it; sanitizer overrides must preserve it.
Development and test profiles use optimization level 1 so guest tests exercise the unchanged 100 ms execution limit.
Sanitizer builds use optimization level 2 for Rust and native code and retain native sanitizer instrumentation.
They run two test cases concurrently, except macOS ThreadSanitizer runs one at a time to limit hosted-runner contention.
Each test retains its own threads and tasks. All tests and the guest deadline remain unchanged.
Do not extend guest deadlines or skip failure tests to compensate for instrumentation.
