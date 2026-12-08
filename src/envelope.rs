// Copyright (c) 2026 Softside Tech Pty Ltd. All rights reserved.
// SPDX-License-Identifier: AGPL-3.0-or-later

//! WebSocket envelope format + protocol-version constant.
//!
//! The manager-facing protocol uses a JSON envelope:
//!
//! ```json
//! { "type": "stats", "timestamp": "2026-04-23T...Z", "payload": { ... } }
//! ```
//!
//! Authentication as the first frame uses `"type": "auth"` with a payload
//! containing either `registration_token` (new nodes) or `node_id`+`node_secret`
//! (reconnecting nodes). See `bilbycast-manager/crates/manager-core/src/models/ws_protocol.rs`
//! — the wire types match those `serde` shapes.

use chrono::Utc;
use serde_json::{json, Value};

/// WebSocket protocol version understood by this SDK, sent in every `auth`.
/// Intentionally pinned at 1 although the manager's `WS_PROTOCOL_VERSION` is 4:
/// that constant is the edge's count, and its steps 2–4 added edge surfaces
/// (the VAAPI resource-budget block, interface binding, the binary
/// media-upload frame) that no gateway carries.
///
/// The manager holds a node to the version its device type's driver declares
/// (`DeviceDriver::ws_protocol_version`), so the manager-side driver of a
/// gateway built on this SDK must return 1, as the Appear X driver does. With
/// the default (the edge's number) the manager raises a Warning
/// `compatibility` event at every login of the gateway. It never rejects the
/// connection for a version, and unknown message types and fields are handled
/// gracefully on both sides. Managers v0.43.0 to v0.93.0 held every node to
/// their own `WS_PROTOCOL_VERSION` (2, 3 from v0.49.0, 4 from v0.73.0) and
/// raised that event for every gateway, as "Node WebSocket protocol version
/// (1) differs from manager (4). Consider upgrading." (`(2)` before v0.49.0,
/// `(3)` before v0.73.0); a later manager acknowledges those rows on Appear X
/// gateways at its start.
pub const GATEWAY_WS_PROTOCOL_VERSION: u32 = 1;

/// Build a JSON envelope string ready for the wire.
pub fn envelope(msg_type: &str, payload: Value) -> String {
    let env = json!({
        "type": msg_type,
        "timestamp": Utc::now().to_rfc3339(),
        "payload": payload,
    });
    // Serialisation of a JSON Value of known shape never fails.
    serde_json::to_string(&env).unwrap_or_default()
}

/// Build the first-frame `auth` envelope for a new registration.
pub fn auth_register(
    registration_token: &str,
    software_version: &str,
    device_type: &str,
) -> String {
    envelope(
        "auth",
        json!({
            "registration_token": registration_token,
            "software_version": software_version,
            "device_type": device_type,
            "protocol_version": GATEWAY_WS_PROTOCOL_VERSION,
        }),
    )
}

/// Build the first-frame `auth` envelope for a reconnecting node.
pub fn auth_reconnect(
    node_id: &str,
    node_secret: &str,
    software_version: &str,
    device_type: &str,
) -> String {
    envelope(
        "auth",
        json!({
            "node_id": node_id,
            "node_secret": node_secret,
            "software_version": software_version,
            "device_type": device_type,
            "protocol_version": GATEWAY_WS_PROTOCOL_VERSION,
        }),
    )
}

/// Decoded manager → gateway message shape (after resilient parsing).
#[derive(Debug, Clone)]
pub struct IncomingMessage {
    pub msg_type: String,
    pub payload: Value,
}

impl IncomingMessage {
    /// Parse an inbound JSON envelope into `(msg_type, payload)`. Returns
    /// `None` on malformed JSON — callers should log and drop, never panic.
    pub fn parse(text: &str) -> Option<Self> {
        let v: Value = serde_json::from_str(text).ok()?;
        let msg_type = v.get("type").and_then(|t| t.as_str())?.to_string();
        let payload = v.get("payload").cloned().unwrap_or(Value::Null);
        Some(Self { msg_type, payload })
    }
}
