//! Per-toolchain worker provisioning and runtime resolution.
//!
//! `lean-dup` ships the parent CLI Lean-free. `lean-dup install-worker` builds
//! the native `lean-dup-worker` executable on the user's machine under
//! `<install_root>/<toolchain-id>/`. This module owns that
//! install layout and the two operations over it:
//!
//! - **resolution** ([`resolve_installed_worker`]): given an audited workspace,
//!   read its `lean-toolchain` pin and return the matching [`InstalledWorker`],
//!   or a [`ProvisionError`]. The audited project's `.olean` files must match
//!   the version of Lean supported by the packaged worker.
//! - **provenance** ([`WorkerSidecar`]): the `worker.json` record `install-worker`
//!   writes beside the artifacts and resolution reads back, so header drift
//!   (the toolchain's `lean.h` changing under a built worker) and a failed
//!   post-build smoke test become refuse-with-rebuild verdicts.
//!
//! The install side (building the artifacts) lives in the CLI's `install-worker`
//! command; this module provides the primitives it records through.

use std::fmt;
use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// `lean-dup`'s development-pinned toolchain: what `<repo>/lean` builds against
/// and the default when an audited workspace has no `lean-toolchain`.
/// A drift test asserts it equals `<repo>/lean/lean-toolchain`.
pub const PINNED_TOOLCHAIN: &str = "leanprover/lean4:v4.37.0";

/// File name of the per-toolchain worker executable inside an install dir.
pub const WORKER_FILE_NAME: &str = "lean-dup-worker";

/// Developer/CI override pointing the parent at an install dir outside the
/// standard `<data_local>/lean-dup/workers` layout.
pub const WORKERS_DIR_ENV: &str = "LEAN_DUP_WORKERS_DIR";

/// Provenance sidecar file name inside an install dir.
const SIDECAR_FILE_NAME: &str = "worker.json";

/// Canonical short form of a Lean toolchain pin (e.g. `v4.32.0-rc1`).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ToolchainId(String);

impl ToolchainId {
    /// Parse a `lean-toolchain` line: either the elan-style
    /// `leanprover/lean4:<id>` or the bare `<id>` short form.
    ///
    /// # Errors
    ///
    /// [`ToolchainError::Unparseable`] if empty, whitespace-bearing, or naming a
    /// Lean fork we do not understand.
    pub fn parse(raw: &str) -> Result<Self, ToolchainError> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err(ToolchainError::Unparseable(raw.to_owned()));
        }
        let short = if let Some(rest) = trimmed.strip_prefix("leanprover/lean4:") {
            rest
        } else if trimmed.contains(':') || trimmed.contains('/') {
            return Err(ToolchainError::Unparseable(raw.to_owned()));
        } else {
            trimmed
        };
        if short.is_empty() || short.chars().any(char::is_whitespace) {
            return Err(ToolchainError::Unparseable(raw.to_owned()));
        }
        Ok(Self(short.to_owned()))
    }

    /// Read `<root>/lean-toolchain` and parse it.
    ///
    /// # Errors
    ///
    /// Returns [`ToolchainError::FileMissing`] for an absent pin and
    /// [`ToolchainError::Unreadable`] for a read failure. Propagates parse errors.
    pub fn from_lake_root(root: &Path) -> Result<Self, ToolchainError> {
        let path = root.join("lean-toolchain");
        let contents = std::fs::read_to_string(&path).map_err(|error| {
            if error.kind() == io::ErrorKind::NotFound
                && path
                    .symlink_metadata()
                    .is_err_and(|e| e.kind() == io::ErrorKind::NotFound)
            {
                ToolchainError::FileMissing(path)
            } else {
                ToolchainError::Unreadable(path, error)
            }
        })?;
        Self::parse(&contents)
    }

    /// `lean-dup`'s development pin, used as the resolution fallback. The const
    /// is under our control, so a parse failure is impossible in practice; the
    /// `unwrap_or_else` keeps the function total without a panic.
    #[must_use]
    pub fn pinned() -> Self {
        Self::parse(PINNED_TOOLCHAIN).unwrap_or_else(|_| Self("v4.37.0".to_owned()))
    }

    /// Select the worker toolchain for installation or use. An explicit
    /// label takes precedence. Only an absent workspace pin allows fallback.
    ///
    /// # Errors
    ///
    /// Returns [`ProvisionError::InvalidPin`] for unreadable or malformed pins,
    /// or [`ProvisionError::Unsupported`] for a different Lean version.
    pub fn for_worker(root: &Path, explicit: Option<&str>) -> Result<Self, ProvisionError> {
        let selected = match explicit {
            Some(label) => Self::parse(label),
            None => match Self::from_lake_root(root) {
                Err(ToolchainError::FileMissing(_)) => Ok(Self::pinned()),
                result => result,
            },
        }
        .map_err(ProvisionError::InvalidPin)?;
        if selected != Self::pinned() {
            return Err(ProvisionError::Unsupported(selected));
        }
        Ok(selected)
    }

    /// Resolve the selected toolchain under `ELAN_HOME/toolchains`.
    /// Defaults to `~/.elan/toolchains` when `ELAN_HOME` is unset.
    ///
    /// # Errors
    ///
    /// [`ToolchainError::ElanMissing`] if the directory is absent.
    pub fn elan_dir(&self) -> Result<PathBuf, ToolchainError> {
        let dir = self.elan_dir_path()?;
        if dir.is_dir() {
            Ok(dir)
        } else {
            Err(ToolchainError::ElanMissing {
                toolchain: self.clone(),
                elan_dir: dir,
            })
        }
    }

    fn elan_dir_path(&self) -> Result<PathBuf, ToolchainError> {
        self.elan_dir_path_from(
            std::env::var_os("ELAN_HOME").map(PathBuf::from),
            dirs::home_dir(),
            std::env::current_dir().ok(),
        )
    }

    fn elan_dir_path_from(
        &self,
        elan_home: Option<PathBuf>,
        user_home: Option<PathBuf>,
        current_dir: Option<PathBuf>,
    ) -> Result<PathBuf, ToolchainError> {
        let directory = format!("leanprover--lean4---{}", self.0);
        let root = match elan_home {
            Some(root) if root.is_absolute() => root,
            Some(root) => current_dir
                .map(|cwd| cwd.join(&root))
                .ok_or_else(|| ToolchainError::ElanMissing {
                    toolchain: self.clone(),
                    elan_dir: root.join("toolchains").join(&directory),
                })?,
            None => user_home
                .map(|home| home.join(".elan"))
                .ok_or_else(|| ToolchainError::ElanMissing {
                    toolchain: self.clone(),
                    elan_dir: PathBuf::from(format!("~/.elan/toolchains/{directory}")),
                })?,
        };
        Ok(root.join("toolchains").join(directory))
    }

    /// The elan-style label (`leanprover/lean4:<id>`) Lake and the toolchain
    /// materializers expect.
    #[must_use]
    pub fn elan_label(&self) -> String {
        format!("leanprover/lean4:{}", self.0)
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for ToolchainId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// `<data_local>/lean-dup/workers` — the per-toolchain install root.
///
/// Falls back to the current directory if no data dir can be located; callers
/// then fail soon after with a concrete [`ProvisionError::NotInstalled`].
#[must_use]
pub fn install_root() -> PathBuf {
    dirs::data_local_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("lean-dup")
        .join("workers")
}

/// Install directory for one toolchain, honoring [`WORKERS_DIR_ENV`].
///
/// The override points directly at a single-toolchain install dir (bare layout),
/// used by dev/CI to redirect provisioning out of the user data dir; otherwise
/// the per-toolchain subdir under [`install_root`] is used. Both `install-worker`
/// (write) and [`resolve_installed_worker`] (read) go through here, so they never
/// disagree on where a toolchain's artifacts live.
#[must_use]
pub fn install_dir(id: &ToolchainId) -> PathBuf {
    std::env::var_os(WORKERS_DIR_ENV)
        .map(PathBuf::from)
        .unwrap_or_else(|| install_root().join(id.as_str()))
}

/// `lean-dup install-worker --toolchain <id>` — the command that produces a
/// missing or stale worker for `id`.
fn install_cmd(id: &ToolchainId) -> String {
    format!("lean-dup install-worker --toolchain {}", id.as_str())
}

/// The resolved, ready-to-spawn worker artifacts for one toolchain.
#[derive(Clone, Debug)]
pub struct InstalledWorker {
    /// The native `lean-dup-worker` executable the parent spawns under
    /// `lake env` in the audited workspace.
    pub worker_exe: PathBuf,
    /// The Lean sysroot the worker was built against (diagnostics only: the
    /// executable finds its own toolchain through `lake env`).
    pub lean_sysroot: PathBuf,
}

/// Resolve the installed worker for the toolchain `workspace_root` pins.
///
/// Reads `<workspace_root>/lean-toolchain` (falling back to [`PINNED_TOOLCHAIN`]
/// when absent), then resolves `<install_root>/<id>/` — or the
/// [`WORKERS_DIR_ENV`] override. A missing install, header drift, or a recorded
/// smoke failure each produce a [`ProvisionError`] whose message names the
/// `install-worker` command that fixes it.
///
/// # Errors
///
/// [`ProvisionError`] when no usable worker is installed for the pin.
pub fn resolve_installed_worker(workspace_root: &Path) -> Result<InstalledWorker, ProvisionError> {
    let id = ToolchainId::for_worker(workspace_root, None)?;
    resolve_in(&install_dir(&id), &id)
}

/// Resolution core over a concrete install dir, factored out so tests drive the
/// not-installed/stale/unusable verdicts without mutating the environment.
fn resolve_in(install_dir: &Path, id: &ToolchainId) -> Result<InstalledWorker, ProvisionError> {
    let worker_exe = install_dir.join(WORKER_FILE_NAME);
    let Some(sidecar) = WorkerSidecar::load(install_dir) else {
        return Err(ProvisionError::NotInstalled {
            toolchain: id.clone(),
            install_cmd: install_cmd(id),
        });
    };
    if !worker_exe.is_file() {
        return Err(ProvisionError::NotInstalled {
            toolchain: id.clone(),
            install_cmd: install_cmd(id),
        });
    }
    let lean_sysroot = PathBuf::from(&sidecar.lean_sysroot);
    // Header drift trumps everything: if the toolchain's lean.h moved under the
    // worker, a rebuild is the right move. When the header can't be read (the
    // elan toolchain was removed), skip the check — the child spawn surfaces the
    // real failure with its own diagnostics.
    if let Ok(current) = hash_lean_header(&lean_sysroot)
        && !sidecar.header_matches(&current)
    {
        return Err(ProvisionError::Stale {
            toolchain: id.clone(),
            install_cmd: install_cmd(id),
        });
    }
    if let Some(SmokeOutcome::Failed { detail }) = sidecar.smoke() {
        return Err(ProvisionError::Unusable {
            toolchain: id.clone(),
            detail: detail.clone(),
            install_cmd: install_cmd(id),
        });
    }
    Ok(InstalledWorker {
        worker_exe,
        lean_sysroot,
    })
}

/// Full SHA-256 (lowercase hex) of `<lean_sysroot>/include/lean/lean.h` — the
/// robust toolchain-identity check (a version string can lie; the header digest
/// cannot).
///
/// # Errors
///
/// Forwards the read error if the header is absent or unreadable.
pub fn hash_lean_header(lean_sysroot: &Path) -> io::Result<String> {
    use sha2::{Digest, Sha256};
    let path = lean_sysroot.join("include").join("lean").join("lean.h");
    let bytes = std::fs::read(path)?;
    let digest = Sha256::digest(&bytes);
    use std::fmt::Write as _;
    let mut hex = String::with_capacity(digest.len().saturating_mul(2));
    for byte in &digest {
        let _ = write!(hex, "{byte:02x}");
    }
    Ok(hex)
}

/// Outcome of `install-worker`'s post-build runtime smoke test, recorded in the
/// sidecar: spawn the executable and run the `version` command over the real
/// JSONL transport.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(tag = "result", rename_all = "lowercase")]
pub enum SmokeOutcome {
    /// The built worker answered `version` over JSONL.
    Passed,
    /// The worker built but crashed/failed at spawn. `detail` is the failure
    /// (e.g. `signal: 11 (SIGSEGV)`).
    Failed { detail: String },
}

/// Provenance record written beside an installed worker and read back at
/// resolution time. Records what the worker was built against (for header-drift
/// detection) and where its artifacts landed (absolute paths, so resolution does
/// not recompute the build layout). Fields stay private behind query methods.
#[derive(Serialize, Deserialize, Debug)]
pub struct WorkerSidecar {
    toolchain: String,
    /// SHA-256 of the `lean.h` the worker was built against.
    header_digest: String,
    /// Toolchain id the worker was built against.
    built_against_lean_version: String,
    /// `lean-dup` version (`CARGO_PKG_VERSION`) that built this worker. `""`
    /// (serde default) for a sidecar predating the field.
    #[serde(default)]
    built_by_host_version: String,
    /// Absolute Lean sysroot the worker was built against.
    lean_sysroot: String,
    /// Post-build runtime smoke outcome. `None` for a sidecar predating it or
    /// one written while the smoke test is still pending (resolution treats
    /// `None` as no recorded failure).
    #[serde(default)]
    smoke: Option<SmokeOutcome>,
}

impl WorkerSidecar {
    /// Build a sidecar stamped with this host's build-time context.
    #[must_use]
    pub fn new(id: &ToolchainId, header_digest: String, lean_sysroot: &Path, smoke: SmokeOutcome) -> Self {
        Self {
            toolchain: id.as_str().to_owned(),
            header_digest,
            built_against_lean_version: id.as_str().to_owned(),
            built_by_host_version: env!("CARGO_PKG_VERSION").to_owned(),
            lean_sysroot: lean_sysroot.display().to_string(),
            smoke: Some(smoke),
        }
    }

    /// Build a sidecar with no smoke outcome recorded yet. `install-worker`
    /// writes this *before* running the smoke test: the smoke run resolves the
    /// worker through the same resolution path the parent uses, which
    /// requires the sidecar to exist — a fresh install dir would otherwise fail
    /// its own smoke test with `NotInstalled`. Overwritten with the real
    /// outcome once the smoke run finishes.
    #[must_use]
    pub fn pending(id: &ToolchainId, header_digest: String, lean_sysroot: &Path) -> Self {
        Self {
            toolchain: id.as_str().to_owned(),
            header_digest,
            built_against_lean_version: id.as_str().to_owned(),
            built_by_host_version: env!("CARGO_PKG_VERSION").to_owned(),
            lean_sysroot: lean_sysroot.display().to_string(),
            smoke: None,
        }
    }

    /// Write `<install_dir>/worker.json`, overwriting any existing record.
    ///
    /// # Errors
    ///
    /// Forwards serialization or write failures.
    pub fn write(&self, install_dir: &Path) -> io::Result<()> {
        let json = serde_json::to_string_pretty(self).map_err(io::Error::other)?;
        std::fs::write(install_dir.join(SIDECAR_FILE_NAME), json)
    }

    /// Load `<install_dir>/worker.json`. `None` when absent or unparseable —
    /// unknown provenance, not an error.
    #[must_use]
    pub fn load(install_dir: &Path) -> Option<Self> {
        let bytes = std::fs::read(install_dir.join(SIDECAR_FILE_NAME)).ok()?;
        serde_json::from_slice(&bytes).ok()
    }

    /// Whether the recorded build-time digest still matches the toolchain.
    #[must_use]
    pub fn header_matches(&self, current_digest: &str) -> bool {
        self.header_digest == current_digest
    }

    /// The recorded post-build smoke outcome, if any.
    #[must_use]
    pub fn smoke(&self) -> Option<&SmokeOutcome> {
        self.smoke.as_ref()
    }

    /// The `lean-dup` version that built this worker, or `""` if the sidecar
    /// predates host-version provenance.
    #[must_use]
    pub fn host_version(&self) -> &str {
        &self.built_by_host_version
    }
}

/// Typed failures while parsing or locating a toolchain.
#[derive(Debug)]
pub enum ToolchainError {
    Unparseable(String),
    FileMissing(PathBuf),
    Unreadable(PathBuf, io::Error),
    ElanMissing { toolchain: ToolchainId, elan_dir: PathBuf },
}

impl fmt::Display for ToolchainError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unparseable(raw) => write!(f, "could not parse lean-toolchain string: {raw:?}"),
            Self::Unreadable(path, error) => write!(f, "could not read {}: {error}", path.display()),
            Self::FileMissing(path) => write!(f, "lean-toolchain file not found at {}", path.display()),
            Self::ElanMissing { toolchain, elan_dir } => write!(
                f,
                "elan toolchain {toolchain} is not installed (expected {}); install it with: \
                 elan toolchain install {}",
                elan_dir.display(),
                toolchain.elan_label()
            ),
        }
    }
}

impl std::error::Error for ToolchainError {}

/// Why a usable worker could not be resolved for an audited workspace.
#[derive(Debug)]
pub enum ProvisionError {
    /// The project declared a malformed or unreadable toolchain pin.
    InvalidPin(ToolchainError),
    /// The project's Lean version is incompatible with this worker.
    Unsupported(ToolchainId),
    /// No worker is installed for this toolchain.
    NotInstalled {
        toolchain: ToolchainId,
        install_cmd: String,
    },
    /// The toolchain's `lean.h` changed since the worker was built: rebuild it.
    Stale {
        toolchain: ToolchainId,
        install_cmd: String,
    },
    /// The worker built and matched its header digest but failed its post-build
    /// smoke test — its toolchain's `libleanshared` is ABI-incompatible and the
    /// worker crashes on load.
    Unusable {
        toolchain: ToolchainId,
        detail: String,
        install_cmd: String,
    },
}

impl fmt::Display for ProvisionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidPin(error) => error.fmt(f),
            Self::Unsupported(toolchain) => write!(
                f,
                "unsupported Lean toolchain {toolchain}. This version of lean-dup requires {PINNED_TOOLCHAIN}"
            ),
            Self::NotInstalled { toolchain, install_cmd } => write!(
                f,
                "no lean-dup worker is installed for toolchain {toolchain}; run: {install_cmd}"
            ),
            Self::Stale { toolchain, install_cmd } => write!(
                f,
                "the lean-dup worker for toolchain {toolchain} is stale (its lean.h changed since it was built); \
                 rebuild it: {install_cmd}"
            ),
            Self::Unusable {
                toolchain,
                detail,
                install_cmd,
            } => write!(
                f,
                "the lean-dup worker for toolchain {toolchain} failed its smoke test ({detail}); rebuild it: {install_cmd}"
            ),
        }
    }
}

impl std::error::Error for ProvisionError {}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "test code uses unwrap/expect/panic to surface failure paths concisely"
)]
mod tests {
    use std::fs;

    use super::*;

    fn sidecar(id: &ToolchainId, digest: &str, sysroot: &Path, smoke: SmokeOutcome) -> WorkerSidecar {
        WorkerSidecar::new(id, digest.to_owned(), sysroot, smoke)
    }

    #[test]
    fn parse_accepts_elan_prefix_and_bare_short_form() {
        assert_eq!(
            ToolchainId::parse("leanprover/lean4:v4.32.0-rc1").unwrap().as_str(),
            "v4.32.0-rc1"
        );
        assert_eq!(ToolchainId::parse("  v4.31.0\n").unwrap().as_str(), "v4.31.0");
    }

    #[test]
    fn parse_rejects_garbage() {
        assert!(matches!(ToolchainId::parse(""), Err(ToolchainError::Unparseable(_))));
        assert!(matches!(
            ToolchainId::parse("acme/lean5:v6"),
            Err(ToolchainError::Unparseable(_))
        ));
    }

    #[test]
    fn pinned_matches_the_constant() {
        assert_eq!(ToolchainId::pinned().as_str(), "v4.37.0");
        assert_eq!(ToolchainId::pinned().elan_label(), PINNED_TOOLCHAIN);
        for project in [
            "",
            "lean",
            "tests/fixtures/tiny",
            "tests/fixtures/external",
            "tests/fixtures/source-backed",
            "tests/fixtures/large-type",
        ] {
            let root = lean_dup_test_support::repo_root().join(project);
            assert_eq!(
                ToolchainId::from_lake_root(&root).unwrap(),
                ToolchainId::pinned(),
                "{project}"
            );
        }
    }

    #[test]
    fn from_lake_root_reads_workspace_pin() {
        let tmp = tempfile::tempdir().unwrap();
        fs::write(tmp.path().join("lean-toolchain"), "leanprover/lean4:v4.31.0\n").unwrap();
        assert_eq!(ToolchainId::from_lake_root(tmp.path()).unwrap().as_str(), "v4.31.0");
        assert!(matches!(
            super::resolve_installed_worker(tmp.path()),
            Err(ProvisionError::Unsupported(_))
        ));
    }

    #[test]
    fn only_an_absent_pin_allows_fallback() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("lean-toolchain");
        assert_eq!(
            ToolchainId::for_worker(dir.path(), None).unwrap(),
            ToolchainId::pinned()
        );
        for bad in ["", "leanprover/lean4:v4.37.0 invalid", "other/lean:v4.37.0"] {
            fs::write(&file, bad).unwrap();
            assert!(matches!(
                resolve_installed_worker(dir.path()),
                Err(ProvisionError::InvalidPin(_))
            ));
            assert!(matches!(
                ToolchainId::for_worker(dir.path(), Some(bad)),
                Err(ProvisionError::InvalidPin(_))
            ));
        }
        fs::write(&file, [0xff]).unwrap();
        assert!(matches!(
            resolve_installed_worker(dir.path()),
            Err(ProvisionError::InvalidPin(ToolchainError::Unreadable(..)))
        ));
    }

    #[test]
    fn sidecar_round_trips() {
        let tmp = tempfile::tempdir().unwrap();
        let id = ToolchainId::pinned();
        sidecar(&id, "abc123", tmp.path(), SmokeOutcome::Passed)
            .write(tmp.path())
            .unwrap();
        let loaded = WorkerSidecar::load(tmp.path()).expect("sidecar loads");
        assert!(loaded.header_matches("abc123"));
        assert!(!loaded.header_matches("other"));
        assert_eq!(loaded.smoke(), Some(&SmokeOutcome::Passed));
        assert_eq!(loaded.host_version(), env!("CARGO_PKG_VERSION"));
    }

    #[test]
    fn resolve_missing_sidecar_is_not_installed() {
        let tmp = tempfile::tempdir().unwrap();
        let id = ToolchainId::pinned();
        let err = resolve_in(tmp.path(), &id).unwrap_err();
        let ProvisionError::NotInstalled { install_cmd, .. } = err else {
            panic!("expected NotInstalled, got {err:?}");
        };
        assert!(install_cmd.contains("install-worker --toolchain v4.37.0"));
    }

    #[test]
    fn resolve_failed_smoke_is_unusable() {
        let tmp = tempfile::tempdir().unwrap();
        let id = ToolchainId::pinned();
        fs::write(tmp.path().join(WORKER_FILE_NAME), b"#!/bin/sh\n").unwrap();
        // A digest the resolver cannot recompute (no real lean.h under tmp), so
        // drift is skipped and the smoke verdict is what bites.
        sidecar(
            &id,
            "digest",
            tmp.path(),
            SmokeOutcome::Failed {
                detail: "SIGSEGV".to_owned(),
            },
        )
        .write(tmp.path())
        .unwrap();
        let err = resolve_in(tmp.path(), &id).unwrap_err();
        let ProvisionError::Unusable { detail, .. } = err else {
            panic!("expected Unusable, got {err:?}");
        };
        assert!(detail.contains("SIGSEGV"));
    }

    #[test]
    fn resolve_ready_returns_artifacts() {
        let tmp = tempfile::tempdir().unwrap();
        let id = ToolchainId::pinned();
        fs::write(tmp.path().join(WORKER_FILE_NAME), b"#!/bin/sh\n").unwrap();
        sidecar(&id, "digest", tmp.path(), SmokeOutcome::Passed)
            .write(tmp.path())
            .unwrap();
        let installed = resolve_in(tmp.path(), &id).expect("resolves");
        assert_eq!(installed.worker_exe, tmp.path().join(WORKER_FILE_NAME));
        assert_eq!(installed.lean_sysroot, tmp.path());
    }
    #[test]
    fn elan_home_absolute_override_wins_without_a_user_home() {
        let root = tempfile::tempdir().unwrap();
        let id = ToolchainId::pinned();
        let actual = id
            .elan_dir_path_from(Some(root.path().to_path_buf()), None, None)
            .unwrap();
        assert_eq!(actual, root.path().join("toolchains/leanprover--lean4---v4.37.0"));
    }

    #[test]
    fn elan_home_unset_preserves_the_default_location() {
        let home = tempfile::tempdir().unwrap();
        let id = ToolchainId::pinned();
        let actual = id
            .elan_dir_path_from(None, Some(home.path().to_path_buf()), None)
            .unwrap();
        assert_eq!(actual, home.path().join(".elan/toolchains/leanprover--lean4---v4.37.0"));
    }

    #[test]
    fn elan_home_relative_override_is_resolved_from_the_current_directory() {
        let cwd = tempfile::tempdir().unwrap();
        let id = ToolchainId::pinned();
        let actual = id
            .elan_dir_path_from(
                Some(PathBuf::from("private-elan")),
                None,
                Some(cwd.path().to_path_buf()),
            )
            .unwrap();
        assert_eq!(
            actual,
            cwd.path().join("private-elan/toolchains/leanprover--lean4---v4.37.0")
        );
    }

    #[test]
    fn elan_home_empty_override_matches_elans_current_directory_semantics() {
        let cwd = tempfile::tempdir().unwrap();
        let id = ToolchainId::pinned();
        let actual = id
            .elan_dir_path_from(Some(PathBuf::new()), None, Some(cwd.path().to_path_buf()))
            .unwrap();
        assert_eq!(actual, cwd.path().join("toolchains/leanprover--lean4---v4.37.0"));
    }

    #[test]
    fn elan_home_missing_override_does_not_fall_back_to_the_default() {
        let root = tempfile::tempdir().unwrap();
        let configured = root.path().join("missing-elan");
        let default = root.path().join("user-home");
        std::fs::create_dir_all(default.join(".elan/toolchains/leanprover--lean4---v4.37.0")).unwrap();
        let id = ToolchainId::pinned();
        let actual = id
            .elan_dir_path_from(Some(configured.clone()), Some(default), None)
            .unwrap();
        assert_eq!(actual, configured.join("toolchains/leanprover--lean4---v4.37.0"));
        assert!(!actual.is_dir());
    }

    #[test]
    fn elan_home_relative_override_without_a_current_directory_fails() {
        let home = tempfile::tempdir().unwrap();
        let id = ToolchainId::pinned();
        let result = id.elan_dir_path_from(
            Some(PathBuf::from("private-elan")),
            Some(home.path().to_path_buf()),
            None,
        );
        assert!(matches!(result, Err(ToolchainError::ElanMissing { .. })));
    }

    #[test]
    fn elan_home_unset_without_a_user_home_fails() {
        let id = ToolchainId::pinned();
        assert!(matches!(
            id.elan_dir_path_from(None, None, None),
            Err(ToolchainError::ElanMissing { .. })
        ));
    }
}
