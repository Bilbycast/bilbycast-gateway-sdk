// Copyright (c) 2026 Softside Tech Pty Ltd. All rights reserved.
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Remote binary upgrade machinery for gateway sidecars.
//!
//! Mirrors `bilbycast-edge/src/upgrade/` but parameterised by
//! [`UpgradeProfile`] so a single SDK build serves every vendor
//! gateway. Each sidecar pins its own GitHub repo, binary name,
//! and `ALLOWED_SIGNERS` identity allowlist:
//!
//! ```no_run
//! use bilbycast_gateway_sdk::upgrade::{
//!     AllowedSigner, UpgradeConfig, UpgradeCoordinator, UpgradeProfile,
//! };
//!
//! const APPEAR_X_SIGNERS: &[AllowedSigner] = &[
//!     AllowedSigner {
//!         issuer: "https://token.actions.githubusercontent.com",
//!         repo: "https://github.com/Bilbycast/bilbycast-appear-x-api-gateway",
//!         ref_pattern: "refs/tags/v*",
//!         workflow: "https://github.com/Bilbycast/bilbycast-appear-x-api-gateway/.github/workflows/nightly-release.yml",
//!     },
//! ];
//!
//! # async fn run() -> anyhow::Result<()> {
//! let profile = UpgradeProfile {
//!     repo: "Bilbycast/bilbycast-appear-x-api-gateway",
//!     binary_name: "bilbycast-appear-x-api-gateway",
//!     device_type: "appear-x-gateway",
//!     allowed_signers: APPEAR_X_SIGNERS,
//! };
//! let cfg = UpgradeConfig::default(); // or load from gateway TOML
//! let (events_tx, _events_rx) = tokio::sync::mpsc::channel(64);
//! let coord = UpgradeCoordinator::new(profile, cfg, events_tx, env!("CARGO_PKG_VERSION").into());
//! let _ = coord; // pass through to the SDK's CommandHandler dispatch loop
//! # Ok(()) }
//! ```
//!
//! Vendors call [`UpgradeCoordinator::stage`] from their
//! `CommandHandler::handle_command` implementation when they receive
//! a `command { type: "upgrade_binary", ... }` envelope. On success
//! the gateway must exit (`std::process::exit(0)`) so systemd
//! respawns into the new binary via the `current/` symlink. The
//! [`run_boot_watchdog`] entry point should be called from `main`
//! once the command line is parsed and the config is loaded (it takes
//! the upgrade block), before any other init, so a crash-loop on the
//! new binary auto-rolls-back.
//!
//! Before swapping `current`, [`apply::stage_new_version`] runs the new
//! binary once with `--help` and installs it only if that exits 0 within
//! [`apply::PREFLIGHT_TIMEOUT`]. A gateway's binary must therefore answer
//! `--help` with exit 0 and do nothing else first — clap's derive parser
//! does, provided `Cli::parse()` comes before the config load, the boot
//! watchdog and the manager link, as in both in-tree gateways.
//!
//! A binary that does not answer is not installed (`upgrade_preflight_failed`),
//! and since that is found only after the download, when the manager has
//! normally stopped waiting for the ack, it is raised as an `upgrade` event
//! (severity `minor`) as well.
//!
//! A sidecar installs only its own artefact: `stage` refuses a `target_arch`
//! other than [`detect_arch`]'s (`upgrade_arch_mismatch`) and a `variant`
//! other than `"default"` (`upgrade_variant_mismatch`), before anything is
//! downloaded.

#![allow(dead_code)]

pub mod apply;
pub mod download;
pub mod manifest;
pub mod state;
pub mod trust;
pub mod verify;
pub mod watchdog;

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::sync::Mutex;

pub use manifest::{Manifest, ManifestArtefact};
pub use state::{InstallState, UpgradeStatus};
pub use trust::AllowedSigner;
pub use watchdog::{run_boot_watchdog, WatchdogOutcome};

/// Identity card for one downstream binary. Each gateway provides its
/// own `&'static UpgradeProfile` constant — there is no global
/// fallback.
#[derive(Debug, Clone, Copy)]
pub struct UpgradeProfile {
    /// `Bilbycast/<repo>` GitHub repo. Drives the deterministic URL
    /// the edge / gateway constructs at staging time. The host part
    /// is enforced separately via the URL whitelist.
    pub repo: &'static str,
    /// Filename of the binary inside the release tarball
    /// (e.g. `bilbycast-appear-x-api-gateway`).
    pub binary_name: &'static str,
    /// `device_type` string the manifest must declare (matches the
    /// driver name in `bilbycast-manager`).
    pub device_type: &'static str,
    /// Identity allowlist for Sigstore cert verification. Every entry
    /// pins (issuer, repo, ref_pattern, workflow). One mismatch and
    /// the staging is rejected with `upgrade_identity_not_allowed`.
    pub allowed_signers: &'static [AllowedSigner],
}

/// Operator-controlled upgrade policy. Mirrors
/// `bilbycast-edge/src/config/models.rs::UpgradeConfig`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UpgradeConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_allowed_channels")]
    pub allowed_channels: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_version: Option<String>,
    #[serde(default = "default_rollback_grace")]
    pub rollback_grace: u32,
    #[serde(default = "default_install_root")]
    pub install_root: PathBuf,
    #[serde(default = "default_boot_health_window_secs")]
    pub boot_health_window_secs: u32,
    #[serde(default = "default_max_boot_attempts")]
    pub max_boot_attempts: u32,
    #[serde(default)]
    pub manual_only: bool,
}

impl Default for UpgradeConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            allowed_channels: default_allowed_channels(),
            min_version: None,
            rollback_grace: default_rollback_grace(),
            install_root: default_install_root(),
            boot_health_window_secs: default_boot_health_window_secs(),
            max_boot_attempts: default_max_boot_attempts(),
            manual_only: false,
        }
    }
}

fn default_allowed_channels() -> Vec<String> {
    vec!["stable".to_string()]
}
fn default_rollback_grace() -> u32 { 1 }
fn default_install_root() -> PathBuf {
    PathBuf::from("/opt/bilbycast/gateway")
}
fn default_boot_health_window_secs() -> u32 { 120 }
fn default_max_boot_attempts() -> u32 { 3 }

pub mod error_codes {
    pub const UPGRADE_DISABLED: &str = "upgrade_disabled";
    pub const UPGRADE_CHANNEL_NOT_ALLOWED: &str = "upgrade_channel_not_allowed";
    pub const UPGRADE_VERSION_TOO_OLD: &str = "upgrade_version_too_old";
    pub const UPGRADE_VERSION_INVALID: &str = "upgrade_version_invalid";
    pub const UPGRADE_SEQUENCE_TOO_OLD: &str = "upgrade_sequence_too_old";
    pub const UPGRADE_SIGNATURE_INVALID: &str = "upgrade_signature_invalid";
    pub const UPGRADE_IDENTITY_NOT_ALLOWED: &str = "upgrade_identity_not_allowed";
    pub const UPGRADE_REKOR_INVALID: &str = "upgrade_rekor_invalid";
    pub const UPGRADE_IN_PROGRESS: &str = "upgrade_in_progress";
    pub const UPGRADE_URL_INVALID: &str = "upgrade_url_invalid";
    pub const UPGRADE_CHECKSUM_MISMATCH: &str = "upgrade_checksum_mismatch";
    pub const UPGRADE_EXTRACT_FAILED: &str = "upgrade_extract_failed";
    pub const UPGRADE_DISK_FULL: &str = "upgrade_disk_full";
    pub const UPGRADE_NETWORK_ERROR: &str = "upgrade_network_error";
    pub const UPGRADE_MANIFEST_INVALID: &str = "upgrade_manifest_invalid";
    pub const UPGRADE_VARIANT_MISMATCH: &str = "upgrade_variant_mismatch";
    pub const UPGRADE_ARCH_MISMATCH: &str = "upgrade_arch_mismatch";
    pub const UPGRADE_PREFLIGHT_FAILED: &str = "upgrade_preflight_failed";
}

/// The variant every gateway built on this SDK runs and installs: sidecars
/// publish one build per arch, which `build-manifest.sh` tags `default`.
const OWN_VARIANT: &str = "default";

#[derive(Debug, Clone)]
pub struct UpgradeError {
    pub message: String,
    pub code: &'static str,
}

impl UpgradeError {
    pub fn new(code: &'static str, msg: impl Into<String>) -> Self {
        Self { message: msg.into(), code }
    }
}

impl std::fmt::Display for UpgradeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "[{}] {}", self.code, self.message)
    }
}

impl std::error::Error for UpgradeError {}

#[derive(Debug, Clone)]
pub struct StagedUpgrade {
    pub from_version: String,
    pub to_version: String,
    pub channel: String,
    pub variant: String,
    pub arch: String,
    pub install_dir: PathBuf,
}

/// Lifecycle event emitted to the SDK's `Emitter` so the gateway's
/// existing manager-event pipeline carries the upgrade events without
/// any extra plumbing.
#[derive(Debug, Clone, Serialize)]
pub struct UpgradeEvent {
    pub severity: &'static str,
    pub error_code: &'static str,
    pub from_version: Option<String>,
    pub to_version: Option<String>,
    pub channel: Option<String>,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size_bytes: Option<u64>,
}

/// Process-wide coordinator. Cheap to clone; the single-flight guard
/// is `Arc<Mutex<bool>>`.
#[derive(Clone)]
pub struct UpgradeCoordinator {
    profile: UpgradeProfile,
    config: Arc<tokio::sync::RwLock<UpgradeConfig>>,
    events: tokio::sync::mpsc::Sender<UpgradeEvent>,
    current_version: String,
    in_flight: Arc<Mutex<bool>>,
}

impl UpgradeCoordinator {
    pub fn new(
        profile: UpgradeProfile,
        config: UpgradeConfig,
        events: tokio::sync::mpsc::Sender<UpgradeEvent>,
        current_version: String,
    ) -> Self {
        Self {
            profile,
            config: Arc::new(tokio::sync::RwLock::new(config)),
            events,
            current_version,
            in_flight: Arc::new(Mutex::new(false)),
        }
    }

    pub fn profile(&self) -> &UpgradeProfile { &self.profile }
    pub async fn enabled(&self) -> bool { self.config.read().await.enabled }
    pub async fn set_config(&self, cfg: UpgradeConfig) {
        let mut g = self.config.write().await;
        *g = cfg;
    }

    pub async fn stage(
        &self,
        version: &str,
        channel: &str,
        target_arch: Option<&str>,
        variant_override: Option<&str>,
    ) -> Result<StagedUpgrade, UpgradeError> {
        let mut g = match self.in_flight.try_lock() {
            Ok(g) => g,
            Err(_) => {
                return Err(UpgradeError::new(
                    error_codes::UPGRADE_IN_PROGRESS,
                    "another upgrade is already staging",
                ));
            }
        };
        *g = true;

        let cfg = self.config.read().await.clone();
        if !cfg.enabled {
            return Err(UpgradeError::new(
                error_codes::UPGRADE_DISABLED,
                "upgrades.enabled = false on this gateway",
            ));
        }
        if !cfg.allowed_channels.iter().any(|c| c == channel) {
            return Err(UpgradeError::new(
                error_codes::UPGRADE_CHANNEL_NOT_ALLOWED,
                format!("channel {channel:?} not in allowed_channels {:?}", cfg.allowed_channels),
            ));
        }
        let target_v = semver::Version::parse(version).map_err(|e| {
            UpgradeError::new(
                error_codes::UPGRADE_VERSION_INVALID,
                format!("requested version {version:?} is not valid semver: {e}"),
            )
        })?;
        let current_v = semver::Version::parse(&self.current_version).map_err(|e| {
            UpgradeError::new(
                error_codes::UPGRADE_VERSION_INVALID,
                format!("current version {:?} is not valid semver: {e}", self.current_version),
            )
        })?;
        manifest::check_version_window(&target_v, &current_v, &cfg)
            .map_err(|e| UpgradeError::new(error_codes::UPGRADE_VERSION_TOO_OLD, e.to_string()))?;

        // The gateway installs only the artefact it runs, before anything is
        // fetched: an override naming another one is refused, one naming its
        // own changes nothing.
        let arch = detect_arch();
        let variant = OWN_VARIANT.to_string();
        check_requested_artefact(target_arch, variant_override, &arch, &variant)?;

        let release_base = manifest::derive_release_base_url(self.profile.repo, version)
            .map_err(|e| UpgradeError::new(error_codes::UPGRADE_URL_INVALID, e.to_string()))?;
        let manifest_url = format!("{release_base}/manifest.json");
        let bundle_url = format!("{release_base}/manifest.sig.bundle");

        let _ = self.events.send(UpgradeEvent {
            severity: "info",
            error_code: "upgrade_started",
            from_version: Some(self.current_version.clone()),
            to_version: Some(version.to_string()),
            channel: Some(channel.to_string()),
            message: format!("Staging upgrade to {version} ({channel}/{arch}/{variant})"),
            size_bytes: None,
        }).await;

        let manifest_bytes = download::fetch_text(&manifest_url, MANIFEST_FETCH_TIMEOUT)
            .await
            .map_err(|e| UpgradeError::new(error_codes::UPGRADE_NETWORK_ERROR, format!("manifest fetch failed: {e}")))?;
        let bundle_bytes = download::fetch_text(&bundle_url, MANIFEST_FETCH_TIMEOUT)
            .await
            .map_err(|e| UpgradeError::new(error_codes::UPGRADE_NETWORK_ERROR, format!("bundle fetch failed: {e}")))?;

        verify::verify_manifest_bundle(
            manifest_bytes.as_bytes(),
            bundle_bytes.as_bytes(),
            self.profile.allowed_signers,
        )
        .await
        .map_err(map_verify_error)?;

        let manifest: Manifest = serde_json::from_slice(manifest_bytes.as_bytes()).map_err(|e| {
            UpgradeError::new(
                error_codes::UPGRADE_MANIFEST_INVALID,
                format!("manifest is not valid JSON: {e}"),
            )
        })?;
        manifest
            .validate_request(version, channel, self.profile.device_type)
            .map_err(|e| UpgradeError::new(error_codes::UPGRADE_MANIFEST_INVALID, e.to_string()))?;

        let state_path = state::path(&cfg.install_root);
        if let Some(s) = state::try_load(&cfg.install_root) {
            if manifest.sequence <= s.last_sequence {
                return Err(UpgradeError::new(
                    error_codes::UPGRADE_SEQUENCE_TOO_OLD,
                    format!("manifest sequence {} ≤ last installed sequence {}", manifest.sequence, s.last_sequence),
                ));
            }
        }

        let artefact = manifest
            .pick_artefact(&arch, &variant)
            .ok_or_else(|| UpgradeError::new(
                error_codes::UPGRADE_ARCH_MISMATCH,
                format!("manifest has no artefact for arch={arch} variant={variant}"),
            ))?;

        let tarball_bytes = download::fetch_with_sha256(&artefact.url, &artefact.sha256, TARBALL_FETCH_TIMEOUT)
            .await
            .map_err(|e| {
                let s = e.to_string();
                let code = if s.contains("checksum") { error_codes::UPGRADE_CHECKSUM_MISMATCH } else { error_codes::UPGRADE_NETWORK_ERROR };
                UpgradeError::new(code, s)
            })?;

        let _ = self.events.send(UpgradeEvent {
            severity: "info",
            error_code: "upgrade_downloaded",
            from_version: Some(self.current_version.clone()),
            to_version: Some(version.to_string()),
            channel: Some(channel.to_string()),
            message: format!("Downloaded upgrade tarball ({} bytes)", tarball_bytes.len()),
            size_bytes: Some(tarball_bytes.len() as u64),
        }).await;

        if cfg.manual_only {
            return Err(UpgradeError::new(
                "upgrade_staged_manual",
                "staged successfully; manual_only is set and the symlink swap is deferred until SIGUSR1",
            ));
        }

        // Off the async workers: extraction is blocking file I/O, and the
        // preflight waits up to `apply::PREFLIGHT_TIMEOUT` for the new binary
        // to answer.
        let staged = {
            let install_root = cfg.install_root.clone();
            let new_version = version.to_string();
            let binary_name = self.profile.binary_name;
            let manifest = manifest.clone();
            tokio::task::spawn_blocking(move || {
                apply::stage_new_version(
                    &install_root,
                    &new_version,
                    binary_name,
                    &tarball_bytes,
                    &manifest,
                )
            })
            .await
            .map_err(|e| {
                UpgradeError::new(
                    error_codes::UPGRADE_EXTRACT_FAILED,
                    format!("staging task did not finish: {e}"),
                )
            })?
        };
        let install_dir = match staged {
            Ok(dir) => dir,
            Err(e) => return Err(self.staging_failed(e, version, channel).await),
        };

        let prev_state = state::try_load(&cfg.install_root);
        let prev_version = prev_state
            .as_ref()
            .map(|s| s.current_version.clone())
            .unwrap_or_else(|| self.current_version.clone());
        let new_state = InstallState {
            current_version: version.to_string(),
            previous_version: Some(prev_version),
            channel: channel.to_string(),
            variant: variant.clone(),
            arch: arch.clone(),
            status: UpgradeStatus::PendingHealth,
            boot_attempts: 0,
            staged_at: chrono::Utc::now(),
            last_health_at: None,
            last_sequence: manifest.sequence,
        };
        state::save(&state_path, &new_state).map_err(|e| {
            UpgradeError::new(
                error_codes::UPGRADE_EXTRACT_FAILED,
                format!("state.json write failed: {e}"),
            )
        })?;

        let _ = self.events.send(UpgradeEvent {
            severity: "info",
            error_code: "upgrade_staged",
            from_version: Some(self.current_version.clone()),
            to_version: Some(version.to_string()),
            channel: Some(channel.to_string()),
            message: format!("Upgrade staged to {version} — exiting for systemd respawn"),
            size_bytes: None,
        }).await;

        Ok(StagedUpgrade {
            from_version: self.current_version.clone(),
            to_version: version.to_string(),
            channel: channel.to_string(),
            variant,
            arch,
            install_dir,
        })
    }

    /// The [`UpgradeError`] for a failed extract-preflight-swap
    /// ([`map_apply_error`]), raised as an `upgrade` event as well when the new
    /// binary did not start (`upgrade_preflight_failed`).
    ///
    /// That refusal comes after the download, and the manager waits 10 s for
    /// the `command_ack`, which a download outlasts on most links: it has
    /// answered the operator `requested` and only logs an ack that comes
    /// later. The event is what reaches it — its ingest records the gateway's
    /// upgrade as `failed` with this code, and a group rollout pauses on it —
    /// with the loader's words in the message. Severity `minor`, which the
    /// manager stores as a Warning, as the edge raises it: the gateway is up
    /// on the version it runs.
    async fn staging_failed(&self, e: anyhow::Error, to_version: &str, channel: &str) -> UpgradeError {
        let failed = map_apply_error(e);
        if failed.code == error_codes::UPGRADE_PREFLIGHT_FAILED {
            let _ = self
                .events
                .send(UpgradeEvent {
                    severity: "minor",
                    error_code: failed.code,
                    from_version: Some(self.current_version.clone()),
                    to_version: Some(to_version.to_string()),
                    channel: Some(channel.to_string()),
                    message: failed.message.clone(),
                    size_bytes: None,
                })
                .await;
        }
        failed
    }
}

const MANIFEST_FETCH_TIMEOUT: Duration = Duration::from_secs(30);
const TARBALL_FETCH_TIMEOUT: Duration = Duration::from_secs(600);

pub fn detect_arch() -> String {
    if cfg!(all(target_arch = "x86_64", target_os = "linux")) {
        "x86_64-linux".to_string()
    } else if cfg!(all(target_arch = "aarch64", target_os = "linux")) {
        "aarch64-linux".to_string()
    } else {
        format!("{}-{}", std::env::consts::ARCH, std::env::consts::OS)
    }
}

/// Refuse a `target_arch` or `variant` the command names when it is not the
/// gateway's own (`host_arch` from [`detect_arch`], `host_variant`
/// [`OWN_VARIANT`]), before anything is downloaded.
///
/// A gateway can run only the artefact it was built as: another arch is not a
/// program its CPU runs. Obeying such an override installed a binary the
/// kernel or the dynamic loader refuses, and the boot watchdog that would roll
/// it back runs inside that binary, so the sidecar stayed down until someone
/// repointed `current` by hand (bilbycast-edge#216). An override naming the
/// gateway's own arch or variant is accepted: it asks for what the gateway
/// picks anyway. There is no way to ask for another artefact.
fn check_requested_artefact(
    target_arch: Option<&str>,
    variant: Option<&str>,
    host_arch: &str,
    host_variant: &str,
) -> Result<(), UpgradeError> {
    if let Some(requested) = target_arch.filter(|requested| *requested != host_arch) {
        return Err(UpgradeError::new(
            error_codes::UPGRADE_ARCH_MISMATCH,
            format!(
                "the upgrade asked for the {requested:?} build, but this gateway is \
                 {host_arch:?} and installs only its own build; send the upgrade without \
                 target_arch — the gateway picks its own artefact"
            ),
        ));
    }
    if let Some(requested) = variant.filter(|requested| *requested != host_variant) {
        return Err(UpgradeError::new(
            error_codes::UPGRADE_VARIANT_MISMATCH,
            format!(
                "the upgrade asked for the {requested:?} variant, but this gateway runs the \
                 {host_variant:?} build and installs only that; send the upgrade without \
                 variant — the gateway picks its own artefact"
            ),
        ));
    }
    Ok(())
}

/// The `error_code` for a failed extract-preflight-swap: a binary the host
/// cannot start is named by its type ([`apply::PreflightRefused`]), anything
/// else is `upgrade_extract_failed`, as before.
fn map_apply_error(e: anyhow::Error) -> UpgradeError {
    if let Some(refused) = e.downcast_ref::<apply::PreflightRefused>() {
        return UpgradeError::new(error_codes::UPGRADE_PREFLIGHT_FAILED, refused.to_string());
    }
    UpgradeError::new(error_codes::UPGRADE_EXTRACT_FAILED, e.to_string())
}

/// The `error_code` for a refused bundle, chosen by the [`verify::Check`] the
/// verifier attached to the failing step, not by the words of the message.
/// The message is the whole chain (`{e:#}`): the outermost context alone
/// names the step that failed but not why.
fn map_verify_error(e: anyhow::Error) -> UpgradeError {
    use verify::{Check, Refused};
    let code = match e.downcast_ref::<Refused>().map(|r| r.check) {
        // Sigstore's TUF repository could not be reached, or what it served
        // did not verify: the release itself was never checked, so this is
        // not a bad signature. The two causes cannot be told apart reliably —
        // tough takes a next root it cannot fetch for the end of the root
        // chain, so with no route it can report the embedded TUF root as
        // expired rather than the fetch — and both point at the path to
        // Sigstore's TUF repository (tuf-repo-cdn.sigstore.dev).
        Some(Check::TrustRoot) => error_codes::UPGRADE_NETWORK_ERROR,
        Some(Check::Identity) => error_codes::UPGRADE_IDENTITY_NOT_ALLOWED,
        Some(Check::Rekor) => error_codes::UPGRADE_REKOR_INVALID,
        // Every failing step attaches a `Refused`; an error without one is
        // still a refusal, and fails closed as one.
        Some(Check::Signature) | None => error_codes::UPGRADE_SIGNATURE_INVALID,
    };
    UpgradeError::new(code, format!("{e:#}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// No override, or one naming what the gateway runs, is the ordinary
    /// request; anything else is refused with the code for the field — the
    /// first producer of `upgrade_variant_mismatch`, declared since the
    /// upgrader was added.
    #[test]
    fn only_the_gateways_own_arch_and_variant_are_accepted() {
        let ok = |arch, variant| check_requested_artefact(arch, variant, "aarch64-linux", OWN_VARIANT);
        assert!(ok(None, None).is_ok());
        assert!(ok(Some("aarch64-linux"), None).is_ok());
        assert!(ok(None, Some("default")).is_ok());
        assert!(ok(Some("aarch64-linux"), Some("default")).is_ok());

        let code = |arch, variant| ok(arch, variant).unwrap_err().code;
        assert_eq!(code(None, Some("full")), error_codes::UPGRADE_VARIANT_MISMATCH);
        assert_eq!(code(None, Some("distribution")), error_codes::UPGRADE_VARIANT_MISMATCH);
        assert_eq!(code(None, Some("")), error_codes::UPGRADE_VARIANT_MISMATCH);
        assert_eq!(code(Some("x86_64-linux"), None), error_codes::UPGRADE_ARCH_MISMATCH);
        assert_eq!(code(Some("x86_64-linux"), Some("full")), error_codes::UPGRADE_ARCH_MISMATCH);
        assert_eq!(code(Some(""), None), error_codes::UPGRADE_ARCH_MISMATCH);

        let refused = ok(None, Some("full")).unwrap_err().message;
        assert!(refused.contains("\"full\""), "{refused}");
        assert!(refused.contains("\"default\""), "{refused}");
        assert!(refused.contains("picks its own artefact"), "{refused}");
        let refused = ok(Some("x86_64-linux"), None).unwrap_err().message;
        assert!(refused.contains("\"x86_64-linux\""), "{refused}");
        assert!(refused.contains("\"aarch64-linux\""), "{refused}");
    }

    fn not_starting() -> apply::PreflightRefused {
        apply::PreflightRefused {
            binary_name: "bilbycast-test-gateway".into(),
            version: "0.12.0".into(),
            reason: "`bilbycast-test-gateway --help` exited with status 1: version \
                     `GLIBC_2.39' not found"
                .into(),
        }
    }

    fn coordinator(install_root: PathBuf) -> (UpgradeCoordinator, tokio::sync::mpsc::Receiver<UpgradeEvent>) {
        let (events, emitted) = tokio::sync::mpsc::channel(8);
        let coordinator = UpgradeCoordinator::new(
            UpgradeProfile {
                repo: "Bilbycast/bilbycast-test-gateway",
                binary_name: "bilbycast-test-gateway",
                device_type: "test-gateway",
                allowed_signers: &[],
            },
            UpgradeConfig {
                enabled: true,
                install_root,
                ..UpgradeConfig::default()
            },
            events,
            "0.11.0".into(),
        );
        (coordinator, emitted)
    }

    /// A binary that does not start reaches the ack as
    /// `upgrade_preflight_failed`, in the refusal's words, also when the error
    /// carries context; the manager's messages and docs key on that code.
    #[test]
    fn a_binary_that_does_not_start_is_named_on_the_ack() {
        for e in [anyhow::Error::from(not_starting()), anyhow::Error::from(not_starting()).context("staging")] {
            let refused = map_apply_error(e);
            assert_eq!(refused.code, error_codes::UPGRADE_PREFLIGHT_FAILED, "{refused}");
            assert!(
                refused.message.contains("bilbycast-test-gateway 0.12.0 does not start on this host"),
                "{refused}"
            );
            assert!(refused.message.contains("GLIBC_2.39' not found"), "{refused}");
        }
    }

    /// A preflight that could not be made is an ordinary staging failure, not
    /// a release that cannot start.
    #[test]
    fn a_preflight_that_cannot_be_made_is_not_named_a_binary_that_does_not_start() {
        let setup = apply::PreflightFailure::Setup(format!(
            "could not create /opt/bilbycast/gateway/versions/0.12.0.partial/.preflight-stderr: {}",
            std::io::Error::from(std::io::ErrorKind::StorageFull)
        ));
        let failed = map_apply_error(setup.into_error("bilbycast-test-gateway", "0.12.0"));
        assert_eq!(failed.code, error_codes::UPGRADE_EXTRACT_FAILED, "{failed}");
        let refused = apply::PreflightFailure::Refused("exited with status 127".into());
        assert_eq!(
            map_apply_error(refused.into_error("bilbycast-test-gateway", "0.12.0")).code,
            error_codes::UPGRADE_PREFLIGHT_FAILED
        );
    }

    /// A binary that does not start is refused after the download, when the
    /// manager has normally stopped waiting for the ack, so it is raised as an
    /// event too — exactly one, at a severity both in-tree forwarders map
    /// (`minor`, stored as a Warning). Any other staging failure stays on the
    /// ack.
    #[tokio::test]
    async fn a_binary_that_does_not_start_is_raised_as_an_event() {
        let root = tempfile::tempdir().unwrap();
        let (coordinator, mut emitted) = coordinator(root.path().to_path_buf());

        let refused = coordinator.staging_failed(not_starting().into(), "0.12.0", "stable").await;
        assert_eq!(refused.code, error_codes::UPGRADE_PREFLIGHT_FAILED);
        let event = emitted.try_recv().expect("the refusal is raised");
        assert_eq!(event.severity, "minor");
        assert_eq!(event.error_code, "upgrade_preflight_failed");
        assert_eq!(event.from_version.as_deref(), Some("0.11.0"));
        assert_eq!(event.to_version.as_deref(), Some("0.12.0"));
        assert_eq!(event.channel.as_deref(), Some("stable"));
        assert_eq!(event.message, refused.message);
        assert_eq!(event.size_bytes, None);
        assert!(emitted.try_recv().is_err(), "one event");

        let other = coordinator
            .staging_failed(anyhow::anyhow!("tar entry has '..' segment"), "0.12.0", "stable")
            .await;
        assert_eq!(other.code, error_codes::UPGRADE_EXTRACT_FAILED);
        assert!(emitted.try_recv().is_err(), "no event for another staging failure");
    }

    /// Through the coordinator: the refusal comes before anything is fetched,
    /// so not even `upgrade_started` is raised.
    #[tokio::test]
    async fn stage_refuses_another_artefact_before_any_download() {
        let root = tempfile::tempdir().unwrap();
        let (coordinator, mut emitted) = coordinator(root.path().to_path_buf());
        let other_arch = if detect_arch() == "x86_64-linux" { "aarch64-linux" } else { "x86_64-linux" };
        for (arch, variant, code) in [
            (Some(other_arch), None, error_codes::UPGRADE_ARCH_MISMATCH),
            (None, Some("full"), error_codes::UPGRADE_VARIANT_MISMATCH),
        ] {
            let refused = coordinator
                .stage("0.12.0", "stable", arch, variant)
                .await
                .expect_err("another artefact is refused");
            assert_eq!(refused.code, code, "{refused}");
        }
        assert!(emitted.try_recv().is_err(), "no upgrade_started: nothing was fetched");
        assert_eq!(
            std::fs::read_dir(root.path()).unwrap().count(),
            0,
            "nothing was written under the install root"
        );
    }
}
