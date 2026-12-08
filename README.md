# bilbycast-gateway-sdk

SDK for building 3rd-party device gateway sidecars that integrate with
[bilbycast-manager](../bilbycast-manager).

A **gateway** is a small sidecar binary paired 1:1 with a vendor device
(e.g. an Appear X chassis, a compatible encoder, etc.). The sidecar:

1. Connects outbound to the manager over WSS using the same auth and envelope
   protocol as bilbycast-edge / bilbycast-relay nodes.
2. Polls the vendor device's native API (JSON-RPC, REST, SNMP, …) and reports
   `stats`, `health`, and `event` envelopes to the manager.
3. Translates `command` envelopes from the manager into vendor API calls and
   replies with `command_ack`.

This crate formalises the manager-facing plumbing so vendors only implement
their polling loop and their [`CommandHandler`](src/dispatch.rs).

## What you get

- `GatewayClient` — opinionated WSS client with:
  - Multi-URL failover across `manager_urls`
  - Automatic reconnect with exponential backoff (1 → 2 → 5 → 10 → 30 s)
  - Graceful shutdown via `CancellationToken`
  - Heartbeat every 15 s (configurable)
  - String-based dispatch with a catch-all — new manager message types
    don't break old gateways
  - Every step of the link bounded, so a stalled manager cannot strand the
    sidecar offline: a 30 s dial deadline (DNS, TCP, TLS and the upgrade,
    with Happy-Eyeballs across the manager's addresses), 10 s each to send
    the auth frame and to get the reply, a silence watchdog learned from the
    manager's pings (never under 90 s), a 300 s bound on every write, 2 s
    for the Close at shutdown and up to 30 s for a command already running
    to finish
  - Commands run on a worker task, one at a time, never inside the session
    loop, so a long command does not stop the link answering the manager;
    past 64 queued, or 20 MiB of them, a command is refused at once with
    `gateway_busy`
- `Emitter` — async helpers for `emit_stats`, `emit_event`, `emit_health`,
  `emit_thumbnail`, `emit_config_response`, `emit_command_ack`. Clone freely.
- `CommandHandler` trait — your async fn receives `(command_id, action)` and
  returns `Result<Value, CommandError>`; the SDK packs it into a
  `command_ack` automatically, preserving `error_code`.
- `GatewayEvent` builder with the standard severity + category taxonomy
  (mirrors the edge's `events-and-alarms.md`).
- TLS:
  - Standard mode (system CA roots via `webpki-roots`)
  - Self-signed mode (requires `BILBYCAST_ALLOW_INSECURE=1` env var)
  - SHA-256 fingerprint pinning
- Credential persistence helpers (`PersistedCredentials`, `CredentialStore`).
- `GATEWAY_WS_PROTOCOL_VERSION` constant — deliberately pinned at `1`. The
  manager's `WS_PROTOCOL_VERSION = 4` counts the edge's protocol, whose steps
  2–4 no gateway carries, so the two intentionally do **not** match. The
  manager holds a node to its device type's driver (`ws_protocol_version`), so
  the manager-side driver of an SDK gateway must return `1`, as the Appear X
  driver does; otherwise every login raises a Warning `compatibility` event.
  Managers v0.43.0 to v0.93.0 raised it for every gateway, as "Node WebSocket
  protocol version (1) differs from manager (4). Consider upgrading." (`(2)`
  before v0.49.0, `(3)` before v0.73.0); a later manager acknowledges those
  rows on Appear X gateways at its start. The connection is never refused for a version.

## Minimum viable gateway

```rust
use std::sync::Arc;
use async_trait::async_trait;
use serde_json::Value;
use bilbycast_gateway_sdk::{
    CommandError, CommandHandler, GatewayClient, GatewayConfig,
};

struct MyHandler;

#[async_trait]
impl CommandHandler for MyHandler {
    async fn handle_command(
        &self,
        _command_id: String,
        action: Value,
    ) -> Result<Value, CommandError> {
        match action.get("type").and_then(|t| t.as_str()) {
            Some("ping") => Ok(serde_json::json!({ "pong": true })),
            Some(other) => Err(CommandError::unknown_action(other)),
            None => Err(CommandError::validation("missing action.type")),
        }
    }

    async fn on_config_request(&self) -> Value {
        serde_json::json!({ "status": "hello" })
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let mut cfg = GatewayConfig::minimal(
        "wss://manager.example.com:8443/ws/node",
        "my_device",
        env!("CARGO_PKG_VERSION"),
    );
    cfg.registration_token = Some("token-from-manager".into());

    let client = GatewayClient::connect(cfg, Arc::new(MyHandler)).await?;
    let emitter = client.emitter();

    // spawn your polling task with `emitter` here…

    client.run().await?;
    Ok(())
}
```

See [`docs/writing-a-gateway.md`](docs/writing-a-gateway.md) for the full walkthrough,
including how to integrate with `bilbycast-gateway-template` and how the Appear X
gateway uses this SDK as its WS client.

## Testing against a mock manager

The SDK ships a full mock-manager integration test in
[`tests/integration_mock_manager.rs`](tests/integration_mock_manager.rs). Copy it
as the starting point for your gateway's integration suite. The test exercises:

- register with a token → `register_ack` → persisted credentials
- reconnect with credentials → `auth_ok`
- manager-sent `command` → handler dispatch → `command_ack`
- SDK-emitted `stats` / `event` / `health` / `thumbnail` → server receives
- `get_config` command → SDK emits `config_response` + success ack
- `ping` → `pong`
- server-close → SDK reconnects automatically
- unknown manager message types are ignored (forward-compat)
- a peer that never answers the upgrade → the dial gives up and retries
- a manager that pings, then goes silent → the session is dropped and redialled
- a command that outlasts the silence limit → the session stays up and the ack
  arrives
- a manager that stops reading → dropped at the write bound, not before;
  shutdown stays prompt
- a full command queue, in count or in bytes → `gateway_busy`
- a Ping and a Close read together → a clean close, which resets the backoff
- a command running across a reconnect → it finishes first, and its ack rides
  the next session; reconnects behind a hung command pile up no workers
- shutdown while a command runs → `run()` waits for it, up to 30 s, and starts
  nothing queued behind it
- a command read together with the Close → dropped unrun, on the test's
  current-thread runtime; on a multi-thread one the worker may take it first
- a handler that panics → `handler_panicked`, and the next command runs

The liveness cases run on tokio's paused clock, so the minutes of stall they
exercise take milliseconds.

## Running against a local manager

```bash
cargo build
# point your gateway's config.toml at wss://127.0.0.1:8443/ws/node
BILBYCAST_ALLOW_INSECURE=1 ./my-gateway --config config.toml
```

## Dependencies

No OpenSSL, and no C in the SDK's own code — but not a pure-Rust graph:
rustls's default crypto provider, tough and sigstore all link aws-lc-rs, whose
`aws-lc-sys` compiles the AWS-LC C library from source in its build script.
Pinned to match the Appear X reference gateway's versions:

Minor versions drift as the workspace is swept; `Cargo.toml` is authoritative.

| crate | version |
|---|---|
| tokio | 1.54 |
| tokio-tungstenite | 0.30 (rustls-tls-webpki-roots) |
| rustls | 0.23 |
| webpki-roots | 1.0 |
| serde / serde_json | 1.0 |
| chrono | 0.4 |
| tracing | 0.1 |
| anyhow | 1.0 |
| async-trait | 0.1 |
| tokio-util | 0.7 |
| futures-util | 0.3 |
| thiserror | 2.0 |
| url | 2.5 |
| bytes | 1.12 |
| sha2 | 0.11 |
| hex | 0.4 |
| reqwest | 0.13 (`default-features = false`, rustls + stream) |
| base64 | 0.23 |

Remote-upgrade plumbing (`src/upgrade/`, the mirror of
`bilbycast-edge/src/upgrade/`) pulls in the rest of the graph:

| crate | version |
|---|---|
| tar | 0.4 |
| flate2 | 1.1 (`rust_backend` — no zlib C) |
| semver | 1.0 |
| fs2 | 0.4 |
| sigstore | 0.15 (`default-features = false`, sigstore-trust-root + rustls-tls) |
| x509-cert | 0.3 |

`x509-cert` moves **in lockstep with sigstore**, never ahead of it: sigstore
0.15 requires `^0.3`, and a different minor here would resolve a second X.509
parser into the release-signature verification path — silently, because the
SDK hands sigstore raw bytes, never a shared type.

sigstore 0.15 chooses its signature-verification backend by TLS feature:
`rustls-tls` is aws-lc-rs, already linked through rustls. **Never enable
`sigstore/native-tls` in a gateway built on the SDK** — and note that a plain
`sigstore = "0.15"` does, through sigstore's default features. Cargo unifies
features across the graph, and with `native-tls` on anywhere sigstore compiles
its OpenSSL backend, moving the SDK's release verification to OpenSSL and
linking the system libssl.

## Licensing

Dual-licensed, same as bilbycast-edge:

- **AGPL-3.0-or-later** — see [`LICENSE`](LICENSE). Free for review,
  private deployment, and any use where you're comfortable with
  AGPL's source-disclosure obligations.
- **Commercial licence** — see [`LICENSE.commercial`](LICENSE.commercial).
  For OEMs, hardware integrators, and SaaS providers who need to
  embed this SDK without AGPL's copyleft. Contact
  `contact@bilbycast.com`.

Copyright (c) 2026 Softside Tech Pty Ltd.
