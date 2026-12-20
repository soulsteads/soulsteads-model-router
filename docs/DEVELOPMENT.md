# Development and release checks

**[Model Router](../README.md)**  /  [All guides](README.md)

## Default checks

```sh
cargo test --locked
cargo fmt --all -- --check
cargo clippy --locked --all-targets -- -D warnings
PYTHONDONTWRITEBYTECODE=1 python3 -m unittest discover -s tests -p 'test_*.py'
```

The Rust suite uses isolated local mocked upstreams. Four audit checks are
explicitly ignored by default: two loopback-HTTP checks and two synthetic
overhead measurements. An ignored test is not a pass. Python parser/report
tests use the standard library.

Tokenizer-dependent Rust tests return early when `SOULSTEADS_ROUTER_TEST_TOKENIZER` is
absent; the test runner can show them as passed without exercising tokenizer
assertions. The optional private-request diagnostic also requires
`SOULSTEADS_ROUTER_TEST_REQUEST`. Do not claim tokenizer qualification from the default
summary. Supply an independently verified, model-compatible tokenizer to run
those assertions; the [optional downloader](INTEGRATIONS.md) has an access
limitation. Keep any real request fixture outside Git.

Unix control-socket tests need short temporary paths. If `TMPDIR` points into a
long report directory, choose a shorter disposable test directory rather than
changing the socket contract.

## Operator dashboard

After `cargo build --locked`, run `python3 -B tests/dashboard_http.py` for the
loopback HTTP fixture. To also exercise the browser, install Playwright and its
Chromium browser, then run `python3 -B tests/dashboard_http.py --browser`.
`SOULSTEADS_PLAYWRIGHT_MODULE` can point to an external Playwright `index.mjs`;
`SOULSTEADS_CHROMIUM` can point to a system Chromium executable. The fixture
creates its own synthetic operator and client keys and needs no live router.

## Real HTTP fixture processes

Build the binary first. Set `SOULSTEADS_ROUTER_TEST_HOST` to a Tailnet IPv4 address
actually assigned to your test host; the default `100.127.255.254` is illustrative,
not an address assumed to exist on your network. The gateway's current listener
restriction applies to fixtures too. Do not change production networking to run
tests. Use an isolated test host if your machine lacks a Tailnet address.

Fixtures use fixed local backend and gateway ports; run them **sequentially**,
and confirm these ports are free before starting. Their policies and credentials
are disposable and separate from an installed service.

```sh
cargo build --release --locked
export SOULSTEADS_ROUTER_TEST_HOST=100.127.255.254  # replace with your own assigned address
export SOULSTEADS_ROUTER_TEST_BINARY="$PWD/target/release/soulsteads-router"
PYTHONDONTWRITEBYTECODE=1 python3 tests/mock_validation.py
PYTHONDONTWRITEBYTECODE=1 python3 tests/key_store_http.py
PYTHONDONTWRITEBYTECODE=1 python3 tests/policy_reload_validation.py
PYTHONDONTWRITEBYTECODE=1 python3 tests/timeout_budget_validation.py
PYTHONDONTWRITEBYTECODE=1 python3 tests/stream_deadline_validation.py
PYTHONDONTWRITEBYTECODE=1 python3 tests/stream_progress_validation.py \
  --binary "$SOULSTEADS_ROUTER_TEST_BINARY" --result /tmp/soulsteads-router-stream-progress-result.json
```

`mock_validation.py` exercises actual HTTP authentication, alias filtering,
capabilities, embeddings, SSE, retries, cancellation, shared physical admission,
affinity, and status CLI behavior. The other fixtures isolate key lifecycle,
restricted policy reload, request deadlines, and stream-progress semantics.

The Headroom failure fixture additionally needs an independently installed Rust
sidecar. It is not built by this repository. Set `SOULSTEADS_ROUTER_HEADROOM_PROXY` to
its executable path, then run `python3 tests/headroom_failure_validation.py` with
the same host and binary settings. Missing this dependency is a blocked optional
integration check, not a reason to substitute simulated output.

## Explicit audit checks and synthetic benchmarks

On a host permitting loopback listeners, opt into the two audit HTTP checks:

```sh
cargo test --locked audit_attempt_timeline_successful_recovery_and_metrics -- --ignored --nocapture
cargo test --locked audit_passthrough_observes_actual_send_without_interpreting_body -- --ignored --nocapture
```

Run the overhead exercises separately in release mode, without parallel test
workers:

```sh
cargo test --locked --release audit_sink_release_overhead_measurement -- --ignored --nocapture --test-threads=1
cargo test --locked --release audit_inprocess_release_overhead_measurement -- --ignored --nocapture --test-threads=1
```

They print seven synthetic samples per mode, warmup/sample counts, source
identity, and sink counters. Comparisons cover formatting/enqueue to a null
writer and in-process admission/lifecycle with logging on/off. They exclude
inference, HTTP networking, and journal durability: they are not production
overhead guarantees or comparisons with historical source. Saturation has
separate tests. Use `--offline` only when dependencies are already cached.

## Local Responses stream diagnosis

```sh
python3 tests/responses_projection_validation.py \
  --binary "$SOULSTEADS_ROUTER_TEST_BINARY" --result /tmp/responses-projection.json
```

This isolated loopback HTTP fixture uses synthetic upstreams and disposable
credentials, with no model or cloud calls. It verifies a valid namespaced custom
call, undeclared names, unsupported native custom output, malformed or excess
custom argument fields, and a stream ending without a terminal event. Rejected
items must not reach the client; permits must be released; diagnostics must
contain the static reason without tool arguments or credentials. An immediate
retry must receive 503 during route cooldown without another upstream request.
The result retains partial cases on failure. Keep it outside the source tree.

For a real incident, correlate `upstream stream failed` and its
`validation_reason` with the request ID. A transport disconnect followed by 503
may be one validation failure followed by cooldown, not multiple model failures.
If rejection happens before HTTP headers are flushed, the client may receive a
disconnect without a status. Preserve the first failed attempt and bounded,
private event-shape evidence; do not log request headers, prompts or tool input.
Do not weaken tool identity checks or retry repeatedly to obtain a passing run.
Synthetic fault injection distinguishes these paths but cannot determine the
cause of a historical failure whose original event bytes were not captured.

## Integration-test prerequisites

HTTP acceptance requires an assigned test listener, free fixture ports and
upstreams that pass both health and serving qualification. Verify those
prerequisites before interpreting an initial qualification timeout. Do not
weaken qualification assertions or production listener restrictions for a test.
Default Rust/Python summaries do not replace compiled HTTP fixture acceptance.
Tokenizer checks need verified, compatible assets and any required download
access; see [optional integrations](INTEGRATIONS.md).

Routing selection adds compiled fixtures with generated named manifests:

```sh
python3 tests/routing_offline_cli.py --manifest routing-offline-results.json
python3 tests/routing_http_acceptance.py --manifest routing-http-results.json
```

Set `SOULSTEADS_ROUTER_TEST_BINARY` explicitly, plus `SOULSTEADS_ROUTER_TEST_HOST` for HTTP. Use a
private `TMPDIR` suitable for credential readers and short Unix socket paths.
Offline checks include positive network-denial and file-metadata tracing controls,
including `stat`/`statx` account ancestor probes and a synthetic positive control.
The fixture enumerates every account ancestor `.git` path, including parents above
the private fixture directory. Missing
seccomp/ptrace/listener access is blocked coverage, not a passing runtime check.

## Source boundaries

- `src/config.rs`: policy schema, credential loading and validation.
- `src/routing.rs`, `src/state.rs`: selection, shared capacity and route state.
- `src/handlers.rs`, `src/request_validation.rs`, `src/validation.rs`: managed APIs.
- `src/sse.rs`, `src/upstream.rs`: streaming and upstream lifecycle.
- `src/passthrough.rs`: explicitly enabled passthrough mode.
- `src/key_manager.rs`, `src/auth_control.rs`: verifier store and local control.
- `src/backend_telemetry.rs`, `src/status*.rs`, `src/audit*.rs`: operator evidence.
- `tests/`: Python HTTP fixtures and report/parser tests.
- `integrations/`: optional external-project patches, not automatic setup.

Keep behavior changes separate from public-release redaction. Do not silently
relax bind, authentication, capability, capacity, retry, or reload restrictions
to make a walkthrough appear easier.

## GitHub release builds

The release-preparation pull request and the matching main push build native
archives on Intel and ARM Linux and macOS. The two Linux jobs also build Debian
packages. An explicit manual run on main requires the exact main commit SHA.
Each build tests the extracted tarball and the packaged CLI version and
retains its payload with a platform checksum.

After the exact main build, collect the four platform artifacts from that
single first-attempt run. Verify each platform checksum before staging the
six payloads in one clean directory, then run:

```sh
python3 scripts/release-manifest.py checksums v0.4.0 /absolute/staged-release
```

Use an exact tag on the reviewed main commit. Attach those six files and
`SHA256SUMS` to a draft and verify the uploaded digests before publication.
The published-event workflow checks the existing assets and the tag target.
It never adds or replaces release files. macOS archives exercise native
binaries and do not include Developer ID signatures or notarization.

## Before publishing

1. Retain the [Apache License 2.0](../LICENSE) and package license metadata.
   Review third-party dependency and external-patch notices before distribution;
   this repository's license does not relicense external projects.
2. Review all tracked files for credentials, personal data, private topology,
   and host-specific paths. Scan both the current tree and the proposed public
   Git history with a maintained secret scanner. Fixture keys are deliberately
   fake and must never be deployed.
3. Choose whether to publish a fresh sanitized history or rewrite a separate
   release copy. Existing commits and author metadata are not cleaned by a new
   branch. Do not force-push or rewrite the private repository without authority.
4. Check Markdown links, SVG assets, example policy validation, and the setup
   commands against the exact release candidate. Qualification claims belong
   to the tested backend/version, not every compatible-looking implementation.
5. Run the default checks and applicable HTTP fixtures. Record skipped,
   ignored, blocked, and pre-existing failures separately.
6. Review the final diff independently. Do not publish private runtime config,
   raw keys, verifier stores, reports containing caller data, or build artifacts.
