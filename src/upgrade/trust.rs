// Copyright (c) 2026 Softside Tech Pty Ltd. All rights reserved.
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Trust roots for upgrade verification.
//!
//! Layered defence:
//!
//! 1. **Sigstore Fulcio CA certificates** — from Sigstore's
//!    `trusted_root.json`, which the `sigstore` crate's
//!    `SigstoreTrustRoot` checks at every verification against TUF
//!    metadata fetched from Sigstore's TUF repository
//!    (`tuf-repo-cdn.sigstore.dev`). The TUF root is compiled in,
//!    embedded in the crate, beside a copy of `trusted_root.json` that is
//!    trusted only once its hash matches the TUF-signed one; a Fulcio or
//!    Rekor key rotation reaches a running binary through TUF, without a
//!    rebuild. No network at
//!    verification time, no trust root: the upgrade fails closed.
//! 2. **Rekor public key** — same provenance, same `trusted_root.json`.
//! 3. **Identity allowlist (this file)** — Bilbycast-specific. Pins
//!    which GitHub Actions workflow runs may produce a manifest that
//!    this binary will trust. The allowlist names the OIDC issuer
//!    (`token.actions.githubusercontent.com`), the source repo, the
//!    workflow path, and the ref pattern (release tags only). All
//!    four claims must match for a Sigstore-signed manifest to be
//!    accepted.
//!
//! Updates to this file land only when the release workflow path
//! itself changes — which is approximately never.

/// One row of the identity allowlist. Each field is matched against the
/// corresponding claim on the Fulcio-issued certificate's SAN extensions.
#[derive(Debug, Clone, Copy)]
pub struct AllowedSigner {
    /// Required OIDC issuer: the `Issuer (V2)` extension (OID
    /// 1.3.6.1.4.1.57264.1.8), or the deprecated `Issuer` (.1.1) when the
    /// certificate has no .1.8. Matched as exact string equality.
    pub issuer: &'static str,
    /// Required repository, as `https://github.com/<owner>/<repo>`: the
    /// `Source Repository URI` extension (OID 1.3.6.1.4.1.57264.1.12), or the
    /// deprecated `GitHub Workflow Repository` (.1.5, bare `<owner>/<repo>`,
    /// read with `https://github.com/` put in front) when the certificate has
    /// no .1.12. Matched as exact string equality.
    pub repo: &'static str,
    /// Required ref: the `Source Repository Ref` extension (OID
    /// 1.3.6.1.4.1.57264.1.14), or the deprecated `GitHub Workflow Ref` (.1.6).
    /// Glob-matched: `refs/tags/v*` accepts any release tag, `refs/tags/v0.45.*`
    /// would scope to the 0.45.x line. Today every entry is `refs/tags/v*`.
    pub ref_pattern: &'static str,
    /// Required `build-config-uri` / workflow path. Matched against the
    /// `Subject Alternative Name` URI claim
    /// `https://github.com/<repo>/<workflow>@<ref>`, which must continue with
    /// `@` straight after it. Today this is the nightly-release workflow.
    pub workflow: &'static str,
}

// In the SDK, `ALLOWED_SIGNERS` is **not** a global constant — every
// gateway sidecar provides its own `&'static [AllowedSigner]` array
// via `UpgradeProfile.allowed_signers` so vendors can't accidentally
// accept signatures from a sibling binary's release workflow. See
// the docstring on `UpgradeProfile` for the recommended pattern.

/// Glob match used by the verifier when checking the cert's `ref` SAN
/// against the allowlist's `ref_pattern`. We deliberately do not pull in
/// a regex crate for this — `*` is the only wildcard the patterns use.
pub fn ref_matches(pattern: &str, actual: &str) -> bool {
    if let Some(prefix) = pattern.strip_suffix('*') {
        actual.starts_with(prefix)
    } else {
        pattern == actual
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ref_matches_glob_suffix() {
        assert!(ref_matches("refs/tags/v*", "refs/tags/v0.45.4"));
        assert!(ref_matches("refs/tags/v*", "refs/tags/v1.0.0"));
        assert!(!ref_matches("refs/tags/v*", "refs/heads/main"));
        assert!(!ref_matches("refs/tags/v*", "refs/tags/foo"));
    }

    #[test]
    fn ref_matches_exact() {
        assert!(ref_matches("refs/tags/v0.45.4", "refs/tags/v0.45.4"));
        assert!(!ref_matches("refs/tags/v0.45.4", "refs/tags/v0.45.5"));
    }

}
