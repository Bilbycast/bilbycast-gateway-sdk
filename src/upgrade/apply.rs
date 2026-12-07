// Copyright (c) 2026 Softside Tech Pty Ltd. All rights reserved.
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Tarball extraction + atomic symlink swap (gateway-sdk variant).
//!
//! Mirrors `bilbycast-edge/src/upgrade/apply.rs` with one
//! parameterisation change: [`stage_new_version`] takes the binary
//! filename (`profile.binary_name`) so the same flow serves every
//! sidecar, not just the edge.
//!
//! Like the edge's, it runs the new binary once from the staging directory
//! ([`preflight`]) before anything touches the live layout, and installs it
//! only if it starts.

use std::fs;
use std::io::{ErrorKind, Read};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};

use super::manifest::Manifest;

/// What the staged binary is run with before `current` is swapped to it.
///
/// `--help`, because a gateway answers it with exit 0 and does nothing else:
/// clap's derive parser provides it, and both in-tree gateways call
/// `Cli::parse()` before the config load, the boot watchdog and the manager
/// link — `bilbycast-appear-x-api-gateway` in every release from v0.3.1, with
/// only a log-subscriber init before it. `--version` is not: neither declares
/// `#[command(version)]`, so clap answers it as an unknown argument, with
/// exit 2 — a status this check cannot accept, because a binary for another
/// CPU run through `/bin/sh` (glibc's `execvp` falls back to the shell on
/// `ENOEXEC`) fails with exactly that: dash exits 2 on the syntax error. The
/// edge runs the same check with the same argument.
const PREFLIGHT_ARGS: &[&str] = &["--help"];

/// How long the staged binary has to answer [`PREFLIGHT_ARGS`]. A release
/// answers in well under a second; this is room for a cold page cache on an
/// SD card, not a figure anything waits out in the normal case.
pub const PREFLIGHT_TIMEOUT: Duration = Duration::from_secs(30);

/// How often the preflight polls the staged binary for its exit.
const PREFLIGHT_POLL: Duration = Duration::from_millis(20);

/// The staged binary's stderr during the preflight, inside the staging
/// directory. Removed before that directory is renamed into place.
const PREFLIGHT_STDERR: &str = ".preflight-stderr";

/// The most of that stderr a refusal quotes.
const PREFLIGHT_STDERR_QUOTE: usize = 512;

/// `ETXTBSY` retries. Another thread forking while the tarball's binary was
/// still open for writing leaves the child a copy of that descriptor until it
/// execs, and the kernel refuses to execute a file open for writing; the copy
/// is gone within milliseconds.
const PREFLIGHT_TXTBSY_RETRIES: u32 = 5;

/// `ENOEXEC`, which `std::io::ErrorKind` does not name: 8 on Linux on every
/// architecture (`asm-generic/errno-base.h`) and on macOS.
const ENOEXEC: i32 = 8;

/// The staged binary did not start on this host, so it was not installed.
/// `upgrade::map_apply_error` turns it into `upgrade_preflight_failed`.
#[derive(Debug)]
pub struct PreflightRefused {
    /// The binary's file name (`UpgradeProfile::binary_name`).
    pub binary_name: String,
    /// The version that was being staged.
    pub version: String,
    /// Why, in words an operator can act on.
    pub reason: String,
}

impl std::fmt::Display for PreflightRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} {} does not start on this host, so it was not installed and the gateway \
             stays on the version it runs: {}",
            self.binary_name, self.version, self.reason
        )
    }
}

impl std::error::Error for PreflightRefused {}

/// Why a preflight did not pass.
#[derive(Debug)]
pub(super) enum PreflightFailure {
    /// The staged binary was run, or the kernel would not run it: it does not
    /// start on this host. Why, in words an operator can act on.
    Refused(String),
    /// The check itself could not be made — its stderr file could not be
    /// created, or the child could not be waited on. That says nothing about
    /// the binary, so it is not reported as one that does not start.
    Setup(String),
}

impl PreflightFailure {
    /// The staging error: a [`PreflightRefused`] for a binary that does not
    /// start, else an ordinary I/O failure in the error's own words, which
    /// `upgrade::map_apply_error` reports like any other step's.
    pub(super) fn into_error(self, binary_name: &str, version: &str) -> anyhow::Error {
        match self {
            Self::Refused(reason) => PreflightRefused {
                binary_name: binary_name.to_string(),
                version: version.to_string(),
                reason,
            }
            .into(),
            Self::Setup(why) => anyhow!("the upgrade preflight could not run: {why}"),
        }
    }
}

pub fn stage_new_version(
    install_root: &Path,
    new_version: &str,
    binary_name: &str,
    tarball_bytes: &[u8],
    manifest: &Manifest,
) -> Result<PathBuf> {
    if new_version != manifest.version {
        bail!(
            "internal error: stage_new_version called with new_version={new_version} but manifest.version={}",
            manifest.version
        );
    }
    fs::create_dir_all(install_root.join("versions"))
        .with_context(|| format!("creating {}/versions", install_root.display()))?;

    let final_dir = install_root.join("versions").join(new_version);
    let partial_dir = install_root
        .join("versions")
        .join(format!("{new_version}.partial"));
    if partial_dir.exists() {
        fs::remove_dir_all(&partial_dir)?;
    }
    if final_dir.exists() {
        let current_link = install_root.join("current");
        if current_link.read_link().ok().as_deref() != Some(final_dir.as_path()) {
            fs::remove_dir_all(&final_dir)?;
        } else {
            return Ok(final_dir);
        }
    }
    fs::create_dir(&partial_dir)?;
    extract_tarball(tarball_bytes, &partial_dir)?;

    let binary_src = locate_binary(&partial_dir, binary_name)
        .ok_or_else(|| anyhow!("binary {binary_name:?} not found in extracted tarball"))?;
    let mut perms = fs::metadata(&binary_src)?.permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&binary_src, perms)?;
    let binary = partial_dir.join(binary_name);
    if binary_src.parent() != Some(&partial_dir) && binary != binary_src {
        fs::rename(&binary_src, &binary)?;
    }

    // Run it once before it can become `current`. The boot watchdog that
    // rolls a bad upgrade back runs inside the new binary, so a binary the
    // kernel or the dynamic loader refuses never reaches it, and systemd gives
    // up on the unit with `current` still pointing at it (bilbycast-edge#216).
    let stderr_capture = partial_dir.join(PREFLIGHT_STDERR);
    if let Err(failure) = preflight(&binary, binary_name, &stderr_capture, PREFLIGHT_TIMEOUT) {
        if let Err(e) = fs::remove_dir_all(&partial_dir) {
            tracing::warn!(
                "upgrade preflight: could not remove {}: {e} (the next upgrade that stages removes it)",
                partial_dir.display()
            );
        }
        return Err(failure.into_error(binary_name, new_version));
    }
    fs::remove_file(&stderr_capture)
        .with_context(|| format!("removing {}", stderr_capture.display()))?;
    if let Ok(d) = fs::File::open(&partial_dir) {
        let _ = d.sync_all();
    }
    fs::rename(&partial_dir, &final_dir)?;
    swap_current_symlink(install_root, &final_dir)?;
    let _ = gc_versions(install_root, new_version, 3);
    Ok(final_dir)
}

/// Run `binary` once with [`PREFLIGHT_ARGS`], its stderr in `stderr_path`, and
/// say whether it started: `Ok` on exit status 0 within `timeout`, else why
/// not. `name` is how the refusal names the command.
///
/// What it catches is everything that stops a binary before `main`: the
/// kernel refusing to execute it (`ENOEXEC` for another CPU's binary, `ENOENT`
/// for a missing ELF program interpreter — a build for another arch or C
/// library), and the dynamic loader refusing to run it (exit 127 for a missing
/// shared library, exit 1 for a missing symbol version such as a newer
/// `GLIBC_2.x`). Only 0 is accepted (see [`PREFLIGHT_ARGS`]). A binary that
/// has not exited by `timeout` is killed and refused. The check failing to be
/// made is [`PreflightFailure::Setup`].
fn preflight(
    binary: &Path,
    name: &str,
    stderr_path: &Path,
    timeout: Duration,
) -> Result<(), PreflightFailure> {
    let command = format!("`{name} {}`", PREFLIGHT_ARGS.join(" "));
    let mut child = spawn_preflight(binary, stderr_path)?;
    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(PreflightFailure::Refused(format!(
                    "{command} did not finish within {} s, so it was stopped",
                    timeout.as_secs_f32()
                )));
            }
            Ok(None) => std::thread::sleep(PREFLIGHT_POLL),
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(PreflightFailure::Setup(format!("could not wait for {command}: {e}")));
            }
        }
    };
    if status.success() {
        return Ok(());
    }
    let outcome = match (status.code(), status.signal()) {
        (Some(code), _) => format!("{command} exited with status {code}"),
        (None, Some(signal)) => format!("{command} was killed by signal {signal}"),
        (None, None) => format!("{command} failed: {status}"),
    };
    Err(PreflightFailure::Refused(match stderr_quote(stderr_path) {
        Some(said) => format!("{outcome}: {said}"),
        None => format!("{outcome}, writing nothing to stderr"),
    }))
}

/// Start the preflight, retrying a transient `ETXTBSY`
/// ([`PREFLIGHT_TXTBSY_RETRIES`]). An error that is the kernel refusing the
/// file is put in an operator's words.
fn spawn_preflight(binary: &Path, stderr_path: &Path) -> Result<Child, PreflightFailure> {
    let mut attempt = 0;
    loop {
        let stderr = fs::File::create(stderr_path).map_err(|e| {
            PreflightFailure::Setup(format!("could not create {}: {e}", stderr_path.display()))
        })?;
        match Command::new(binary)
            .args(PREFLIGHT_ARGS)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(stderr)
            .spawn()
        {
            Ok(child) => return Ok(child),
            Err(e)
                if e.kind() == ErrorKind::ExecutableFileBusy
                    && attempt < PREFLIGHT_TXTBSY_RETRIES =>
            {
                attempt += 1;
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(e) => {
                let why = if e.raw_os_error() == Some(ENOEXEC) {
                    " — it is not a program this CPU runs"
                } else if e.kind() == ErrorKind::NotFound {
                    " — the program interpreter it names (its dynamic loader) does not \
                     exist here, as for a build for another architecture or C library"
                } else {
                    ""
                };
                return Err(PreflightFailure::Refused(format!(
                    "the kernel would not execute it: {e}{why}"
                )));
            }
        }
    }
}

/// The start of what the preflight wrote to stderr, on one line, or `None`
/// when it wrote nothing.
fn stderr_quote(path: &Path) -> Option<String> {
    let mut raw = Vec::new();
    fs::File::open(path)
        .ok()?
        .take(4 * PREFLIGHT_STDERR_QUOTE as u64)
        .read_to_end(&mut raw)
        .ok()?;
    let text = String::from_utf8_lossy(&raw);
    let joined = text
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join(" / ");
    if joined.is_empty() {
        return None;
    }
    Some(match joined.char_indices().nth(PREFLIGHT_STDERR_QUOTE) {
        Some((cut, _)) => format!("{}…", &joined[..cut]),
        None => joined,
    })
}

fn extract_tarball(tarball_bytes: &[u8], dest: &Path) -> Result<()> {
    use flate2::read::GzDecoder;
    use std::io::Cursor;
    let cursor = Cursor::new(tarball_bytes);
    let gz = GzDecoder::new(cursor);
    let mut archive = tar::Archive::new(gz);
    archive.set_preserve_permissions(true);
    archive.set_overwrite(true);
    let entries = archive.entries()?;
    for entry in entries {
        let mut entry = entry?;
        let path = entry.path()?.into_owned();
        if path.is_absolute() {
            bail!("tar entry has absolute path {:?} — refusing", path);
        }
        if path.components().any(|c| matches!(c, std::path::Component::ParentDir)) {
            bail!("tar entry has '..' segment {:?} — refusing", path);
        }
        let target = dest.join(&path);
        if !target.starts_with(dest) {
            bail!("tar entry would escape extraction root: {:?}", path);
        }
        entry.unpack(&target)?;
    }
    Ok(())
}

fn locate_binary(root: &Path, name: &str) -> Option<PathBuf> {
    let direct = root.join(name);
    if direct.is_file() { return Some(direct); }
    for entry in fs::read_dir(root).ok()?.flatten() {
        let p = entry.path();
        if p.is_dir() {
            let nested = p.join(name);
            if nested.is_file() { return Some(nested); }
        }
    }
    None
}

fn swap_current_symlink(install_root: &Path, new_target: &Path) -> Result<()> {
    let current = install_root.join("current");
    let previous = install_root.join("previous");
    let tmp = install_root.join("current.tmp");
    if let Ok(existing_target) = current.read_link() {
        let _ = fs::remove_file(&previous);
        std::os::unix::fs::symlink(&existing_target, &previous)?;
    }
    let _ = fs::remove_file(&tmp);
    std::os::unix::fs::symlink(new_target, &tmp)?;
    fs::rename(&tmp, &current)?;
    if let Ok(d) = fs::File::open(install_root) {
        let _ = d.sync_all();
    }
    Ok(())
}

pub fn gc_versions(install_root: &Path, current_version: &str, keep: usize) -> Result<()> {
    let versions_dir = install_root.join("versions");
    let entries: Vec<(PathBuf, std::time::SystemTime)> = fs::read_dir(&versions_dir)?
        .filter_map(|r| r.ok())
        .filter_map(|e| {
            let path = e.path();
            let name = path.file_name()?.to_string_lossy().into_owned();
            if name == current_version { return None; }
            if name.ends_with(".partial") {
                let _ = fs::remove_dir_all(&path);
                return None;
            }
            let mtime = e.metadata().ok()?.modified().ok()?;
            Some((path, mtime))
        })
        .collect();
    let mut sorted = entries;
    sorted.sort_by_key(|(_, mtime)| std::cmp::Reverse(*mtime));
    for (path, _) in sorted.into_iter().skip(keep) {
        let _ = fs::remove_dir_all(&path);
    }
    Ok(())
}

pub fn manual_apply_pending(install_root: &Path) -> Result<()> {
    let state_path = super::state::path(install_root);
    let mut state = super::state::load(&state_path)?;
    if state.status != super::state::UpgradeStatus::StagedManual {
        bail!("no manual-staged upgrade pending (state.status = {:?})", state.status);
    }
    let target = install_root.join("versions").join(&state.current_version);
    if !target.is_dir() {
        bail!("staged version directory missing: {}", target.display());
    }
    swap_current_symlink(install_root, &target)?;
    state.status = super::state::UpgradeStatus::PendingHealth;
    state.boot_attempts = 0;
    super::state::save(&state_path, &state)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    const NAME: &str = "bilbycast-test-gateway";
    const ENOENT: i32 = 2;

    /// Write `body` to `dir/name`, mode 0755.
    fn executable(dir: &Path, name: &str, body: &[u8]) -> PathBuf {
        let path = dir.join(name);
        fs::write(&path, body).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    /// The refusal, if any; a check that could not be made fails the test.
    fn refusal(outcome: Result<(), PreflightFailure>) -> Result<(), String> {
        outcome.map_err(|failure| match failure {
            PreflightFailure::Refused(reason) => reason,
            PreflightFailure::Setup(why) => panic!("the check could not be made: {why}"),
        })
    }

    fn run(body: &[u8]) -> Result<(), String> {
        let dir = tempdir().unwrap();
        let binary = executable(dir.path(), NAME, body);
        refusal(preflight(&binary, NAME, &dir.path().join(PREFLIGHT_STDERR), Duration::from_secs(10)))
    }

    #[test]
    fn preflight_accepts_a_binary_that_exits_zero() {
        assert_eq!(run(b"#!/bin/sh\nexit 0\n"), Ok(()));
    }

    /// Only 0: clap's exit for an unknown argument is 2, and so is dash's for
    /// a binary of another CPU it was handed through glibc's `ENOEXEC` shell
    /// fallback.
    #[test]
    fn preflight_refuses_any_other_exit_status() {
        for code in [1, 2, 126, 127] {
            let refused = run(format!("#!/bin/sh\nexit {code}\n").as_bytes()).unwrap_err();
            assert!(
                refused.contains(&format!("`{NAME} --help` exited with status {code}")),
                "{code}: {refused}"
            );
            assert!(refused.contains("writing nothing to stderr"), "{code}: {refused}");
        }
    }

    /// The dynamic loader's own words reach the operator.
    #[test]
    fn preflight_quotes_the_loader() {
        let refused = run(b"#!/bin/sh\n\
            echo \"./gw: /lib/aarch64-linux-gnu/libc.so.6: version \
            \\`GLIBC_2.39' not found (required by ./gw)\" >&2\n\
            echo second line >&2\n\
            exit 1\n")
        .unwrap_err();
        assert!(refused.contains("exited with status 1:"), "{refused}");
        assert!(refused.contains("GLIBC_2.39' not found"), "{refused}");
        assert!(refused.contains(" / second line"), "lines are joined: {refused}");

        let refused = run(format!(
            "#!/bin/sh\nprintf '%s' '{}' >&2\nexit 127\n",
            "x".repeat(10_000)
        )
        .as_bytes())
        .unwrap_err();
        assert!(refused.ends_with('…'), "{refused}");
        assert!(refused.len() < PREFLIGHT_STDERR_QUOTE + 200, "{}", refused.len());
    }

    /// Not a program at all: the kernel answers `ENOEXEC`, as it does for a
    /// binary built for another CPU.
    #[test]
    fn preflight_refuses_a_file_the_kernel_cannot_execute() {
        let refused = run(b"\x7fELF\x02\x01\x01\0\0\0\0\0\0\0\0\0 not a program").unwrap_err();
        assert!(refused.contains("the kernel would not execute it"), "{refused}");
        assert!(refused.contains(&format!("os error {ENOEXEC}")), "{refused}");
        assert!(refused.contains("not a program this CPU runs"), "{refused}");
    }

    /// A real dynamically linked ELF whose program interpreter does not exist,
    /// as a binary for another libc or architecture names one: `execve`
    /// fails with `ENOENT` although the file is there.
    #[test]
    fn preflight_refuses_a_binary_whose_interpreter_is_missing() {
        let source = ["/bin/true", "/usr/bin/true"]
            .into_iter()
            .map(Path::new)
            .find(|p| p.is_file())
            .expect("a `true` binary to copy");
        let mut elf = fs::read(source).unwrap();
        assert_eq!(&elf[..4], b"\x7fELF", "{} is an ELF", source.display());
        assert_eq!(elf[4], 2, "{} is ELF64", source.display());
        assert_eq!(elf[5], 1, "{} is little-endian", source.display());

        // The unpatched copy starts, so what follows is the interpreter alone.
        assert_eq!(run(&elf), Ok(()), "the unpatched copy of {}", source.display());

        let u16_at = |b: &[u8], at: usize| u16::from_le_bytes(b[at..at + 2].try_into().unwrap());
        let u32_at = |b: &[u8], at: usize| u32::from_le_bytes(b[at..at + 4].try_into().unwrap());
        let u64_at = |b: &[u8], at: usize| u64::from_le_bytes(b[at..at + 8].try_into().unwrap());
        let phoff = u64_at(&elf, 0x20) as usize;
        let phentsize = u16_at(&elf, 0x36) as usize;
        let phnum = u16_at(&elf, 0x38) as usize;
        let interp = (0..phnum)
            .map(|i| phoff + i * phentsize)
            .find(|&ph| u32_at(&elf, ph) == 3) // PT_INTERP
            .expect("a dynamically linked `true`");
        let (offset, size) = (u64_at(&elf, interp + 8) as usize, u64_at(&elf, interp + 32) as usize);
        let missing = b"/nonexistent-interpreter";
        let keep = (size - 1).min(missing.len());
        elf[offset..offset + size].fill(0);
        elf[offset..offset + keep].copy_from_slice(&missing[..keep]);

        let refused = run(&elf).unwrap_err();
        assert!(refused.contains(&format!("os error {ENOENT}")), "{refused}");
        assert!(refused.contains("dynamic loader"), "{refused}");
    }

    /// A binary that never answers is stopped and refused, within the bound.
    #[test]
    fn preflight_refuses_a_binary_that_hangs() {
        let dir = tempdir().unwrap();
        let binary = executable(dir.path(), NAME, b"#!/bin/sh\nexec sleep 60\n");
        let started = Instant::now();
        let refused = refusal(preflight(
            &binary,
            NAME,
            &dir.path().join(PREFLIGHT_STDERR),
            Duration::from_millis(300),
        ))
        .unwrap_err();
        assert!(refused.contains("did not finish within 0.3 s"), "{refused}");
        assert!(started.elapsed() < Duration::from_secs(10), "{:?}", started.elapsed());
    }

    /// The check failing to be made says nothing about the binary: no stderr
    /// file (on a full disk, `ENOSPC`) is not a release that cannot start.
    #[test]
    fn a_preflight_that_cannot_be_made_is_not_a_refusal() {
        let dir = tempdir().unwrap();
        let binary = executable(dir.path(), NAME, b"#!/bin/sh\nexit 0\n");
        let stderr_path = dir.path().join("missing").join(PREFLIGHT_STDERR);
        match preflight(&binary, NAME, &stderr_path, Duration::from_secs(10)) {
            Err(PreflightFailure::Setup(why)) => {
                assert!(why.contains("could not create"), "{why}");
                assert!(why.contains(&format!("os error {ENOENT}")), "{why}");
            }
            other => panic!("expected a check that could not be made, got {other:?}"),
        }
    }

    /// A release tarball holding `body` as the binary, nested one level (the
    /// directory entry first) the way the release workflows pack it, after
    /// the directories `extra_dirs`.
    fn tarball(version: &str, body: &[u8], extra_dirs: &[&str]) -> Vec<u8> {
        let mut builder = tar::Builder::new(flate2::write::GzEncoder::new(
            Vec::new(),
            flate2::Compression::fast(),
        ));
        let dir = format!("{NAME}-{version}-x86_64-linux/");
        for path in extra_dirs.iter().copied().chain([dir.as_str()]) {
            let mut header = tar::Header::new_gnu();
            header.set_entry_type(tar::EntryType::Directory);
            header.set_size(0);
            header.set_mode(0o755);
            header.set_cksum();
            builder.append_data(&mut header, path, std::io::empty()).unwrap();
        }
        let mut header = tar::Header::new_gnu();
        header.set_size(body.len() as u64);
        header.set_mode(0o755);
        header.set_cksum();
        builder
            .append_data(&mut header, format!("{dir}{NAME}"), body)
            .unwrap();
        builder.into_inner().unwrap().finish().unwrap()
    }

    fn manifest(version: &str) -> Manifest {
        serde_json::from_value(serde_json::json!({
            "version": version,
            "device_type": "test-gateway",
            "channel": "stable",
            "released_at": "2026-12-07T00:00:00Z",
            "sequence": 1,
            "artefacts": [],
        }))
        .unwrap()
    }

    /// A gateway with 0.1.0 live, being staged 0.2.0 holding `body`.
    fn stage(body: &[u8]) -> (tempfile::TempDir, PathBuf, Result<PathBuf>) {
        stage_with(body, &[])
    }

    /// [`stage`], the tarball also holding the directories `extra_dirs`.
    fn stage_with(body: &[u8], extra_dirs: &[&str]) -> (tempfile::TempDir, PathBuf, Result<PathBuf>) {
        let root = tempdir().unwrap();
        let live = root.path().join("versions").join("0.1.0");
        fs::create_dir_all(&live).unwrap();
        swap_current_symlink(root.path(), &live).unwrap();
        let staged = stage_new_version(
            root.path(),
            "0.2.0",
            NAME,
            &tarball("0.2.0", body, extra_dirs),
            &manifest("0.2.0"),
        );
        (root, live, staged)
    }

    /// What is left under `versions/` after staging.
    fn versions_left(root: &Path) -> Vec<std::ffi::OsString> {
        fs::read_dir(root.join("versions"))
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect()
    }

    /// The binary the host cannot start never becomes `current`: the live
    /// version stays, nothing of the new one is left, and the refusal names
    /// itself for `map_apply_error`.
    #[test]
    fn a_binary_that_does_not_start_is_not_swapped_in() {
        let (root, live, staged) =
            stage(b"#!/bin/sh\necho 'cannot open shared object file' >&2\nexit 127\n");
        let refused = staged.unwrap_err();
        let refused = refused.downcast_ref::<PreflightRefused>().expect("a PreflightRefused");
        assert_eq!(refused.version, "0.2.0");
        assert!(
            refused
                .to_string()
                .contains("exited with status 127: cannot open shared object file"),
            "{refused}"
        );
        assert_eq!(fs::read_link(root.path().join("current")).unwrap(), live);
        assert!(!root.path().join("previous").exists(), "nothing was rotated");
        assert_eq!(versions_left(root.path()), ["0.1.0"], "the staging dir is gone");
    }

    /// A preflight that cannot be made (here its stderr file cannot be
    /// created, the name being taken by a directory) is not installed either,
    /// but is not called a binary that does not start: it is an ordinary
    /// staging failure, in the I/O error's own words.
    #[test]
    fn a_preflight_that_cannot_be_made_does_not_install_or_blame_the_binary() {
        let (root, live, staged) = stage_with(b"#!/bin/sh\nexit 0\n", &[PREFLIGHT_STDERR]);
        let failed = staged.unwrap_err();
        assert!(failed.downcast_ref::<PreflightRefused>().is_none(), "{failed:#}");
        let said = failed.to_string();
        assert!(said.contains("the upgrade preflight could not run: could not create"), "{said}");
        assert!(said.contains(PREFLIGHT_STDERR), "{said}");
        assert_eq!(fs::read_link(root.path().join("current")).unwrap(), live);
        assert_eq!(versions_left(root.path()), ["0.1.0"], "the staging dir is gone");
    }

    #[test]
    fn a_binary_that_starts_is_swapped_in() {
        let (root, live, staged) = stage(b"#!/bin/sh\nexit 0\n");
        let installed = staged.unwrap();
        assert_eq!(installed, root.path().join("versions").join("0.2.0"));
        assert_eq!(fs::read_link(root.path().join("current")).unwrap(), installed);
        assert_eq!(fs::read_link(root.path().join("previous")).unwrap(), live);
        assert!(installed.join(NAME).is_file());
        assert!(!installed.join(PREFLIGHT_STDERR).exists(), "the capture is removed");
    }
}
