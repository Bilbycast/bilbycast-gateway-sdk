# Changelog

All notable changes to `bilbycast-gateway-sdk` are recorded here. The format is
based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/) and this
project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [0.12.0] - 2026-12-08

### Changed

- **A gateway installs only its own build, and runs it once before switching
  to it** (bilbycast-edge#216). `UpgradeCoordinator::stage` refuses a
  `target_arch` or `variant` naming another artefact than the gateway's own
  (its arch and `default`) with `upgrade_arch_mismatch` /
  `upgrade_variant_mismatch`, before anything is fetched; one naming its own
  changes nothing. Up to 0.11.0 an arch or variant override was matched
  against the manifest as given and installed, with no event, and
  `upgrade_variant_mismatch` had no producer. The manager no longer sends
  either.
- **Preflight.** After extracting a release and before `current` moves, the
  new binary is run once as `<binary> --help` (stdin and stdout
  `/dev/null`, stderr to a file in the staging directory, 30 s,
  `apply::PREFLIGHT_TIMEOUT`); anything but exit 0 refuses the upgrade with
  the new code `upgrade_preflight_failed`, removes the staging directory and
  leaves `current` alone. The message names the failure (the kernel would
  not execute it, an exit status or signal, a hang) and quotes the first 512
  characters of stderr, where the dynamic loader says what it is missing.
  Since that comes after the download, when the manager has normally
  stopped waiting for the ack (10 s), the refusal is also sent as an
  `UpgradeEvent` with `severity: "minor"` (stored as a Warning by the
  manager, whose ingest then marks the gateway's upgrade failed); a
  forwarder that maps only `critical` and `major` delivers it as Info, so
  map `minor` too (`writing-a-gateway.md` §9a step 4). A check that could
  not be made at all (its stderr file not created, the child not waited
  on) is reported as `upgrade_extract_failed`, not as a binary that does
  not start. The boot watchdog cannot catch such a binary: it runs inside it. **Vendor
  contract**: a gateway binary must answer `--help` with exit 0 before it
  touches anything — clap's derive does, as long as the command line is
  parsed first; see `writing-a-gateway.md` §9a step 8. `--version` is not
  used, because a `#[command]` without `version` answers it with exit 2.
- `apply::stage_new_version` returns an `apply::PreflightRefused` error for a
  refused binary (downcast it to tell it apart), and staging now runs on a
  blocking thread instead of an async worker.
- **Documentation only: a gateway's protocol version is judged against its
  manager driver.** No code changed; `GATEWAY_WS_PROTOCOL_VERSION` stays `1`.
  A manager after v0.93.0 holds each node to the version its device type's
  driver declares (`DeviceDriver::ws_protocol_version`, the edge's `4` by
  default) instead of to its own `WS_PROTOCOL_VERSION`, which is the edge's
  count. The constant's doc comment, the README and `writing-a-gateway.md`
  now say so: **the manager-side driver of a gateway built on this SDK must
  return `1`**, as the Appear X driver does, or that manager raises a
  Warning `compatibility` event at every login of the gateway. Managers
  v0.43.0 to v0.93.0 raised that event at every gateway login, as "Node
  WebSocket protocol version (1) differs from manager (4). Consider
  upgrading." (`(2)` before v0.49.0, `(3)` before v0.73.0); a later manager
  acknowledges those rows on Appear X gateways at its start. The connection
  was never refused for a version.

## [0.11.0] - 2026-11-23

### Changed

- **`sigstore` 0.14 → 0.15.1 and `x509-cert` 0.2 → 0.3.1, together.** The
  `x509-cert` hold recorded under 0.8.0 and 0.10.1 is lifted: sigstore 0.15
  requires `^0.3`, so moving both keeps the graph on a single X.509 stack,
  now x509-cert 0.3, der 0.8, spki 0.8 and const-oid 0.10. The two still
  move in lockstep. The TUF client underneath, `tough`, moves 0.22 → 0.24
  with them.
- sigstore's features are now `sigstore-trust-root` + `rustls-tls`. 0.15
  chooses its crypto backend by TLS feature and refuses to compile with
  neither; `rustls-tls` is aws-lc-rs, the backend 0.14 hard-wired, so
  signature verification is unchanged. `cached-client` is dropped: it only
  ever cached the cosign OCI registry client, which the SDK never compiles.
  **A gateway must never turn on `sigstore/native-tls`** (a plain
  `sigstore = "0.15"` does, through sigstore's defaults): Cargo unifies
  features, and sigstore then compiles its OpenSSL backend and moves the
  SDK's release verification onto it. See `writing-a-gateway.md` §9a.
- The Fulcio chain check now verifies the leaf's TBSCertificate bytes as
  received, not a re-encoding of the parsed certificate. x509-cert 0.3
  rewrites a pre-2050 GeneralizedTime validity as UTCTime when it encodes, so
  a re-encoding would have refused, closed, a genuine leaf whose CA writes
  GeneralizedTime. Fulcio writes UTCTime, so no release was at risk; a test
  with such a leaf now pins it, beside one that chains a real Fulcio release
  certificate to the real Sigstore intermediate — the P-384 /
  ecdsa-with-SHA384 path every release takes, which no offline test ran
  before.
- `tokio-stream` and `toml` are no longer dependencies. Neither was used
  (`tokio-stream` not since the web-ui-proxy module was removed in 0.6.0,
  `toml` never) and neither was re-exported; Cargo 1.100's
  `unused_dependencies` lint reported both. A gateway that parses TOML
  declares `toml` itself, as both in-tree consumers already do.
- Version strings refreshed to the newest patch releases: tokio 1.54.1,
  rustls 0.23.46, webpki-roots 1.0.12, serde_json 1.0.154, tokio-util 0.7.20,
  url 2.5.9, bytes 1.12.2 and sha2 0.11.1.

### Fixed

- **A refused upgrade reported the wrong `error_code`.** The code was picked
  by matching words in the error's outermost context, which for every
  trust-root, certificate-chain and Rekor failure was the same "Sigstore
  Fulcio + Rekor verification failed". All of them reported
  `upgrade_signature_invalid`, `upgrade_rekor_invalid` was never reported,
  and a gateway with no route to Sigstore's TUF repository was told the
  release had a bad signature. Each verification step now names the kind of
  check that failed in the error itself, and the code follows from that: a
  trust root that cannot be loaded is `upgrade_network_error`; a Rekor entry
  that is missing, was logged outside the certificate's validity, does not
  bind the manifest and certificate, or carries a Signed Entry Timestamp no
  trusted Rekor key verifies is `upgrade_rekor_invalid`; the signer identity
  is `upgrade_identity_not_allowed`; the bundle, the certificate chain and
  the manifest signature are `upgrade_signature_invalid`. The ack's message
  now carries the whole cause, not only the outermost context. Each mapping
  is pinned offline against the published bilbycast-edge v0.117.0 release
  and the trust root sigstore 0.15.1 embeds.
- NOTICE said no C library is linked. AWS-LC is, through aws-lc-rs, the
  crypto backend of rustls, tough and sigstore; the SDK's own code is the
  part that is pure Rust.

## [0.10.7] - 2026-11-01

### Changed

- Requires tokio 1.53.3, so no consumer resolves a tokio inside
  RUSTSEC-2026-0386 through the SDK. No lockfile is committed here, so the
  manifest floor is the fix.

## [0.10.6] - 2026-10-23

### Fixed

- **A stalled manager could strand a gateway offline until it was
  restarted.** The reconnect loop is one task, and every step of a
  connection had an await that could wait for ever: the dial was raced only
  against shutdown, the auth frame write had no deadline, nothing noticed a
  session gone quiet, and no write in the session had a bound. A peer that
  completes TCP and never sends the 101, or a manager that stops reading
  while its kernel keeps ACKing, left the sidecar offline in the manager
  with nothing logged after "connecting to …" — the failure that stranded
  three edges in bilbycast-edge#180. Every step is now bounded, on the model
  the edge and the relay share: a 30 s dial deadline over DNS, TCP, TLS and
  the upgrade, with Happy-Eyeballs across the manager's addresses (one that
  silently drops SYNs no longer holds the dial past its deadline); 10 s to
  write the auth frame; a silence watchdog, armed by the first ping, that
  takes the manager for dead after four times the median of its last eight
  ping gaps (each capped at 300 s), never under 90 s; 300 s on every write;
  2 s for the Close at shutdown, which no longer waits on a stuck write. The
  frames are read beside the writes, so a gateway whose own writes are slow
  is not mistaken for one whose manager has gone. All constants: no
  `GatewayConfig` field and no `SdkError` variant was added.
- **A long command silenced the link and could deadlock it.** Commands ran
  inline in the session loop, so a long one (an `upgrade_binary` staging a
  tarball) left the manager's pings unread for its whole run; and if the
  vendor's frames filled the outbound channel meanwhile, the command's
  `command_ack` waited on a channel only that parked loop drains. Commands
  now run on a worker task, still one at a time and in order, across
  reconnects too. Past 64 waiting, or 20 MiB of them, a command is answered
  at once with `error_code = "gateway_busy"` and not run. A command running
  when its session ends completes and is acked on the next session; queued
  ones are dropped, and no command starts once its session has ended. One
  that arrives in the same read as the manager's Close or the end of the
  stream, which the old inline loop always ran, can go either way on a
  multi-thread runtime: the worker may take it before the session loop
  reaches the end, and then it runs and is acked on the next session like
  any other that has started. At shutdown, `run()` waits up to 30 s for a
  command that has started, so stopping the sidecar does not cut it off
  part-way through a change; its ack is not sent. A handler that panics now
  costs that one command, acked `handler_panicked`, where the panic used to
  unwind out of `run()`.

## [0.10.5] - 2026-10-09

### Fixed

- **`upgrade::verify` refused every genuine release.** The identity check read
  the repository from Fulcio's deprecated `GitHub Workflow Repository`
  extension (OID `1.3.6.1.4.1.57264.1.5`), which holds bare `owner/repo`, and
  compared it with an `AllowedSigner.repo` that holds
  `https://github.com/owner/repo` — the form the field's own documentation asks
  for. No real certificate could match, so every manager-driven
  `upgrade_binary` failed with `upgrade_identity_not_allowed`. It failed
  closed. Claims are now read from the current extensions (`.1.8` issuer,
  `.1.12` source repository URI, `.1.14` ref — DER `UTF8String`), falling back
  to the deprecated `.1.1` / `.1.5` / `.1.6` (with `https://github.com/` put in
  front of `.1.5`). No consumer's allowlist changes. A sidecar built on 0.10.0
  to 0.10.4 carries the broken check (earlier SDKs failed before it, on
  cosign's base64-of-PEM cert), so it has to be moved to a fixed release once
  by hand: its installer's `--upgrade-installer`, then a service restart.
- The SAN workflow match now requires `@` straight after the allowlisted
  workflow path, so `nightly-release.yml.evil.yml@…` no longer passes as
  `nightly-release.yml`.
- Tests now feed real Fulcio certificates (`src/upgrade/testdata/`) through
  `extract_identity_claims`; every earlier test built a `CertIdentity` by hand,
  already in URL form, which is how the defect went unseen.

## [0.10.1] - 2026-08-21

### Changed

- Dependency freshness pass, no API change. Every version string that had
  fallen behind its newest release moves to it: tokio 1.53.1, rustls 0.23.43,
  webpki-roots 1.0.9, serde 1.0.229, serde_json 1.0.151, chrono 0.4.45, anyhow
  1.0.104, async-trait 0.1.92, tokio-util 0.7.19, tokio-stream 0.1.19,
  futures-util 0.3.34, thiserror 2.0.20, bytes 1.12.1, base64 0.23.1, toml
  1.1.4 and reqwest 0.13.4. Every one of these was already the resolved
  version; the manifest was the thing behind.
- `x509-cert` stays held at 0.2 and the reason was re-checked rather than
  assumed. sigstore 0.14.0 is still the latest release, still requires `^0.2`,
  and its git main is still on `^0.2`; the upstream dependabot PR attempting
  0.3 has been open a month with red CI. x509-cert 0.3 also made the
  certificate structs opaque, so it is a hard break for `upgrade::verify`
  independently of sigstore.

The 0.10.0 guidance below is unchanged and still applies: a consumer pinning
`0.9.0` gets a Sigstore verifier that does nothing and a TLS pin that never
checks `CertificateVerify`.

## [0.10.0] - 2026-08-21

Cut so that the version distinguishes the working checks from the no-ops: a
consumer pinning `0.9.0` gets a Sigstore verifier that does nothing and a TLS
pin that never checks `CertificateVerify`. Pin `0.10.0` or later.

**Breaking:** `GatewayConfig` gains the required field `allow_plaintext_ws`.
Both in-tree consumers set it (`bilbycast-appear-x-api-gateway`,
`bilbycast-gateway-template`); a vendor sidecar constructing the struct as an
exhaustive literal must add it. `false` is the production value.

### Security

- **Sigstore verification of the upgrade manifest was a no-op and is now
  implemented.** `verify_cert_and_rekor` loaded the trust root and discarded
  it, leaving only a signature check against the public key embedded in the
  certificate the *upgrade server* supplied — and the `ALLOWED_SIGNERS`
  identity allowlist read its issuer / repo / ref OID extensions out of that
  same unauthenticated certificate. Minting a keypair, self-signing a
  certificate carrying the allowlisted strings and signing your own manifest
  passed every check: arbitrary code execution as the gateway service user,
  which is precisely the actor Sigstore keyless is deployed to defeat. The
  edge's working implementation is now ported over — Fulcio chain validation,
  the leaf's validity window checked against the Rekor integrated time, the
  Rekor body bound to *this* manifest and *this* certificate, and the Rekor
  SET signature. Rekor inclusion is mandatory; a bundle without it is refused.
- **`pem_to_der` now accepts the encoding `cosign` actually writes.**
  `cosign sign-blob --bundle` emits the `cert` field as base64-of-PEM, and the
  raw-PEM-only reader rejected every genuine bundle before a signature was
  checked. Both encodings are accepted; a corrupt PEM block is still an error
  rather than a silent base64 retry.
- **The pinned-certificate TLS verifier never checked CertificateVerify.**
  `verify_tls12_signature` and `verify_tls13_signature` returned
  `HandshakeSignatureValid::assertion()` without looking. Certificates are
  public, so an on-path attacker could replay the real manager's leaf: chain
  validation passes, the fingerprint pin matches, and the one step that proves
  possession of the private key was never evaluated — after which the sidecar
  sends its node secret to the attacker. `PinnedCertVerifier` now holds a
  `WebPkiServerVerifier`, built once in `build_pinned_config`, and delegates
  chain validation, both signature callbacks and `supported_verify_schemes` to
  it, keeping only the fingerprint comparison as this crate's own logic.
  Delegation rather than a hand-rolled check because correct verification is
  scheme-dependent and TLS 1.3 has curve-binding semantics rustls does not
  enforce for you. `InsecureCertVerifier` is untouched — asserting everything
  is the intended behaviour of the double-keyed `accept_self_signed_cert`
  escape hatch.

## [0.9.0]

### Changed — SOURCE BREAKING

- **`GatewayConfig` gained a required field, `allow_plaintext_ws: bool`.** The
  struct has all-public fields, no `#[non_exhaustive]` and no `Default`, so
  every exhaustive struct literal must add it. Both in-repo consumers
  (`bilbycast-appear-x-api-gateway`, `bilbycast-gateway-template`) set it to
  `false`; a production sidecar carrying a node secret should do the same.

  The break is deliberate rather than accidental: the field exists so a
  sidecar has to *consent in its own configuration* to plaintext, and a
  `Default` would have let the consent be skipped silently — which is the
  defect being fixed. Migration is one line:

  ```rust
  let cfg = GatewayConfig {
      // …
      allow_plaintext_ws: false,
      // …
  };
  ```

### Security

- **Plaintext `ws://` to the manager now requires BOTH the config field
  `allow_plaintext_ws = true` AND `BILBYCAST_SDK_ALLOW_PLAINTEXT_WS=1`.**
  Previously the environment variable alone was enough, so one variable set
  anywhere — a unit file, a shell profile, a container spec — silently
  downgraded a vendor sidecar's manager link from TLS to cleartext while it
  was carrying its node secret, with nothing in the sidecar's own
  configuration recording or consenting to it. This now matches the shape of
  the sibling escape hatch (`accept_self_signed_cert` +
  `BILBYCAST_ALLOW_INSECURE=1`). Either key alone is refused, and the error
  names which half is missing.

### Added

- **CI** (`.github/workflows/ci.yml`) — check, test and `clippy -D warnings`,
  plus a `consumers` job that builds `bilbycast-gateway-template` and
  `bilbycast-appear-x-api-gateway` against the SDK checkout under test. The
  crate previously had no automation of any kind, which is how the
  source-breaking change above reached `main` with both consumers left
  uncompilable.

## [0.8.0]

### Changed
- **Dependency currency sweep.** `tokio-tungstenite` 0.29 → 0.30 (matches
  bilbycast-relay, which was already there) and `base64` 0.22 → 0.23. Both
  are drop-in at every call site in this crate.
- `sigstore` 0.13 → 0.14, which pulls `tough` 0.22 and clears
  RUSTSEC GHSA-4v58-8p28-2rq3 / GHSA-8m7c-8m39-rv4x.
- **`x509-cert` deliberately held at 0.2** even though 0.3.0 is published:
  `sigstore` 0.14 still requires `^0.2`, and bumping ours alone resolves both
  majors into the graph — a second X.509 parser in the release-signature
  verification path for no functional gain. Move it in lockstep with sigstore.

### Added
- **Shared canonical-manifest builder** at `scripts/build-manifest.sh`.
  Generalises the edge's per-binary script with `<binary_prefix>` +
  `<device_type>` arguments, so every vendor sidecar uses the same
  canonicalisation logic for the Sigstore-signed `manifest.json`.
- `writing-a-gateway.md` §9a (Remote upgrade) rewritten as a complete
  step-by-step wiring guide pointing at `bilbycast-appear-x-api-gateway`
  as the canonical reference implementation.
- `writing-a-gateway.md` §9b (Packaging — install bundle + systemd unit)
  with the canonical `/opt/bilbycast/<name>-gateway/` layout and
  service-account conventions.

## [0.7.1]

### Added
- Shared release-pipeline + docs + sidecar reference wiring that make the
  `upgrade::*` machinery usable end-to-end (the shared canonical-manifest
  builder and the `writing-a-gateway.md` §9a/§9b guides previously tracked
  under Unreleased land here).

## [0.6.0]

### Added
- **`upgrade::*` machinery** — the manager-driven, Sigstore-keyless remote
  binary upgrade stack mirroring bilbycast-edge: manifest fetch + bundle
  verification against a per-binary `ALLOWED_SIGNERS` allowlist, SHA-256
  pinning, boot watchdog. Parameterised by `UpgradeProfile { repo,
  binary_name, device_type, allowed_signers }` so each vendor sidecar
  accepts only its own release workflow's signatures.

## [0.2.0] – [0.5.0]

Intermediate releases between the initial 0.1.0 and the upgrade machinery
in 0.6.0. These versions were not captured here at the time; consult the
git history for per-release detail.

## [0.1.0] - 2026-04-23

### Added
- Initial public release.
- `GatewayClient`: WSS connect, auth (register OR reconnect via `node_id` + `node_secret`), heartbeat, exponential reconnect backoff (1/2/5/10/30s), graceful shutdown via `CancellationToken`.
- `Emitter`: stats, events (typed `GatewayEvent` with severity taxonomy), health, thumbnails, `config_response`, `command_ack` with `error_code`.
- `CommandHandler` trait for vendor command dispatch; string-keyed with catch-all arms for backwards-compatible protocol evolution.
- Standard envelope shape `{type, timestamp, payload}` matching `bilbycast-manager` WS protocol v1.
- Multi-URL failover (`manager.urls[]`, up to 16).
- Cert pinning via SHA-256 fingerprint; `accept_self_signed_cert` gated by `BILBYCAST_ALLOW_INSECURE=1`.
- `CredentialStore` helper (0600 JSON) + `on_register` callback for credential persistence.
- Mock-manager integration test harness.
- `bilbycast-gateway-template` sibling crate: runnable starter for new vendor gateways.

### Known gaps (tracked for 0.2.x)
- No built-in event rate-limiter (gateways self-gate — Appear X ships its own 950/min `EventGate`).
- No on-reconnect callback (callers poll `current_credentials()` today).
- No `GatewayConfig::from_persisted()` helper.
