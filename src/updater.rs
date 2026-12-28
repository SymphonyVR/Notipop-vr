//! Notipop-VR integration around the reusable `github-auto-updater` crate.
//!
//! Security & architecture invariants:
//! - Enforces **hybrid classical + post-quantum** signature verification over `SHA256SUMS.txt`:
//!   **both** RFC 8032 Ed25519 (`SHA256SUMS.txt.sig`) **and** NIST FIPS 205 `SLH-DSA-SHA2-128s`
//!   (`SHA256SUMS.txt.slhdsa`) must verify against the offline maintainer public keys pinned below.
//! - Fails closed whenever either pinned key is unset, missing from a release, or fails checks.
//! - Zero idle polling: background work runs on a one-shot thread and reports state over the
//!   existing `mpsc::SyncSender<PlatformEvent>` channel.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;

use github_auto_updater::{
    ApplyAuthPolicy, CheckOutcome, DEFAULT_ALLOWED_HOSTS, PendingUpdate, ReleaseInfo,
    UpdaterConfig, check_latest_release, check_pending_update_verified, cleanup_old_backups,
    download_and_stage_release, show_update_popup, verify_pending_manifest,
};

use crate::config::UpdateInstallTiming;
use crate::platform::PlatformEvent;

/// Canonical GitHub repository slug tracked by the updater.
pub const GITHUB_REPO: &str = "SymphonyVR/Notipop-vr";

/// Pinned offline maintainer Ed25519 public key (32 bytes, raw RFC 8032).
pub const PINNED_ED25519_PUBKEY: Option<[u8; 32]> = Some([
    0x0f, 0xd1, 0xf1, 0xe8, 0x66, 0xe2, 0x06, 0x6d,
    0x06, 0xaa, 0xbb, 0xce, 0xd9, 0xda, 0x3f, 0x10,
    0x27, 0xb3, 0xa1, 0x1e, 0xa4, 0x13, 0x74, 0xa8,
    0xbd, 0xb1, 0x0f, 0x3a, 0x9d, 0x5c, 0x58, 0xd8,
]);

/// Pinned offline maintainer FIPS 205 `SLH-DSA-SHA2-128s` post-quantum public key
/// (`PK.seed[16] || PK.root[16]`, 32 bytes).
pub const PINNED_SLH_DSA_PUBKEY: Option<[u8; 32]> = Some([
    0x5e, 0x5e, 0xba, 0x2a, 0x5b, 0xc4, 0x6b, 0xa2,
    0xd6, 0x3f, 0x95, 0xbd, 0xb0, 0x0e, 0xe3, 0x9e,
    0x82, 0xf9, 0xcb, 0x6f, 0x1f, 0x2d, 0x16, 0x67,
    0x66, 0xfa, 0xe5, 0x57, 0xe8, 0xf1, 0xd0, 0xfd,
]);

/// Auto-dismiss timeout for the native topmost update popup (ms) so VR headset users are
/// never blocked waiting to dismiss a desktop dialog.
pub const UPDATE_POPUP_TIMEOUT_MS: u32 = 2_500;

static UPDATE_TASK_RUNNING: AtomicBool = AtomicBool::new(false);

/// Build Notipop-VR's hardened [`UpdaterConfig`].
pub fn updater_config(current_version: &str) -> UpdaterConfig {
    UpdaterConfig {
        repo: GITHUB_REPO.to_owned(),
        current_version: current_version.to_owned(),
        asset_prefix: "notipop-vr-v".to_owned(),
        asset_suffix: "-win64.zip".to_owned(),
        checksums_asset_name: "SHA256SUMS.txt".to_owned(),
        signature_asset_name: "SHA256SUMS.txt.sig".to_owned(),
        pq_signature_asset_name: "SHA256SUMS.txt.slhdsa".to_owned(),
        pinned_ed25519_pubkey: PINNED_ED25519_PUBKEY,
        pinned_slh_dsa_pubkey: PINNED_SLH_DSA_PUBKEY,
        require_signature: true,
        require_pq_signature: true,
        require_exe_checksum: true,
        exe_name: "notipop-vr.exe".to_owned(),
        user_agent: format!("notipop-vr/{current_version} (+https://github.com/{GITHUB_REPO})"),
        allowed_hosts: DEFAULT_ALLOWED_HOSTS.to_vec(),
    }
}

/// Whether both hybrid signing keys are pinned in this build.
pub const fn hybrid_signing_keys_configured() -> bool {
    PINNED_ED25519_PUBKEY.is_some() && PINNED_SLH_DSA_PUBKEY.is_some()
}

/// Hardened apply-time cryptographic verification policy enforced at startup, before showing
/// the update popup, and immediately before in-place replacement.
pub const fn apply_auth_policy() -> ApplyAuthPolicy<'static> {
    ApplyAuthPolicy {
        ed25519_pubkey: PINNED_ED25519_PUBKEY.as_ref(),
        slh_dsa_pubkey: PINNED_SLH_DSA_PUBKEY.as_ref(),
        require_ed25519: true,
        require_slh_dsa: true,
        require_exe_checksum: true,
        expected_exe_name: Some("notipop-vr.exe"),
        asset_prefix: Some("notipop-vr-v"),
        asset_suffix: Some("-win64.zip"),
        current_version: Some(env!("CARGO_PKG_VERSION")),
    }
}

/// Live updater state displayed on the SteamVR Dashboard **Updates** tab.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum UpdateStatus {
    #[default]
    Idle,
    Disabled,
    Checking,
    UpToDate {
        latest: String,
    },
    Available {
        version: String,
    },
    Downloading {
        version: String,
        percent: u8,
    },
    ReadyNextStartup {
        version: String,
    },
    ReadyToInstall {
        version: String,
    },
    Installing {
        version: String,
    },
    Error {
        message: String,
    },
}

impl UpdateStatus {
    pub fn is_busy(&self) -> bool {
        matches!(
            self,
            Self::Checking | Self::Downloading { .. } | Self::Installing { .. }
        )
    }

    pub fn can_install(&self) -> bool {
        matches!(
            self,
            Self::Available { .. } | Self::ReadyNextStartup { .. } | Self::ReadyToInstall { .. }
        )
    }

    pub fn short_label(&self) -> String {
        let mut out = String::new();
        self.write_short_label(&mut out);
        out
    }

    /// Format concise status text into a caller-owned scratch buffer (zero heap allocation).
    pub fn write_short_label(&self, out: &mut String) {
        use std::fmt::Write as _;
        out.clear();
        match self {
            Self::Idle => out.push_str("Not checked yet"),
            Self::Disabled => out.push_str("Auto-update disabled"),
            Self::Checking => out.push_str("Checking GitHub Releases..."),
            Self::UpToDate { latest } => {
                let _ = write!(out, "Up to date (v{latest})");
            }
            Self::Available { version } => {
                let _ = write!(out, "Update v{version} available");
            }
            Self::Downloading { version, percent } => {
                let _ = write!(out, "Downloading v{version}... {percent}%");
            }
            Self::ReadyNextStartup { version } => {
                let _ = write!(out, "v{version} ready — installs next startup");
            }
            Self::ReadyToInstall { version } => {
                let _ = write!(out, "v{version} verified — ready to install");
            }
            Self::Installing { version } => {
                let _ = write!(out, "Updating to v{version} & restarting...");
            }
            Self::Error { message } => write_truncated(out, message, 62),
        }
    }
}

fn write_truncated(out: &mut String, msg: &str, max_chars: usize) {
    for (idx, ch) in msg.chars().enumerate() {
        if idx >= max_chars {
            out.push('…');
            break;
        }
        out.push(ch);
    }
}

/// Asynchronous events emitted by the one-shot updater thread onto the main reactive channel.
#[derive(Debug, Clone)]
pub enum UpdateEvent {
    Checking,
    UpToDate {
        latest: String,
    },
    Available {
        release: Box<ReleaseInfo>,
    },
    DownloadProgress {
        version: String,
        percent: u8,
    },
    Staged {
        pending: PendingUpdate,
        /// `true` when triggered by an explicit click or `SameStartup` automatic flow.
        auto_install_now: bool,
    },
    Error {
        message: String,
    },
}

/// Run startup housekeeping: remove stale `.old` / temp files from a prior update and,
/// if a verified staged update newer than `current_version` is already waiting on disk
/// (and was not just applied in this exact relaunch), show the popup and apply it in-place.
///
/// Returns `Ok(true)` if the caller should exit immediately because the new binary was launched.
pub fn maybe_apply_pending_on_startup(
    current_exe: &Path,
    current_version: &str,
    just_applied_version: Option<&str>,
) -> Result<bool, String> {
    cleanup_old_backups(current_exe);
    if !hybrid_signing_keys_configured() {
        return Ok(false);
    }
    let Some(pending) =
        check_pending_update_verified(current_exe, current_version, &apply_auth_policy())
    else {
        return Ok(false);
    };
    if just_applied_version == Some(pending.version.as_str()) {
        return Ok(false);
    }
    install_and_restart_with_popup(current_exe, &pending)?;
    Ok(true)
}

/// Show a topmost auto-closing Windows popup informing the user, then atomically replace the
/// running executable in-process via NTFS rename-in-place (`exe -> .old`, `.new -> exe`) and
/// launch the new binary normally (zero helper copy, zero `DETACHED_PROCESS`, zero `OpenProcess`).
pub fn install_and_restart_with_popup(
    current_exe: &Path,
    pending: &PendingUpdate,
) -> Result<(), String> {
    install_and_restart_with_popup_before_relaunch(current_exe, pending, || {})
}

/// Same as [`install_and_restart_with_popup`], invoking `before_relaunch` immediately before
/// spawning the updated executable so callers can hold their single-instance mutex through the
/// popup, extraction, and NTFS swap.
pub fn install_and_restart_with_popup_before_relaunch<F>(
    current_exe: &Path,
    pending: &PendingUpdate,
    before_relaunch: F,
) -> Result<(), String>
where
    F: FnOnce(),
{
    let policy = apply_auth_policy();
    let target_dir = current_exe
        .parent()
        .ok_or_else(|| "current executable has no parent directory".to_owned())?;
    github_auto_updater::apply::ensure_dir_writable(target_dir)?;
    let update_dir = github_auto_updater::apply::update_dir_for_exe(current_exe)?;
    verify_pending_manifest(&update_dir, pending, &policy)?;
    let title = format!("Notipop-VR Update v{}", pending.version);
    let msg = format!(
        "A verified update to Notipop-VR v{} is ready.\n\
         Notipop-VR will close and restart now to install it.",
        pending.version
    );
    show_update_popup(&title, &msg, UPDATE_POPUP_TIMEOUT_MS);
    github_auto_updater::apply::apply_pending_update_in_place_with_hook(
        current_exe,
        pending,
        Some(&policy),
        true,
        before_relaunch,
    )
}

/// Spawn a one-shot background thread to check GitHub Releases and optionally download/verify/stage.
/// Returns `false` if another update operation is already running.
pub fn spawn_update_check(
    tx: mpsc::SyncSender<PlatformEvent>,
    current_version: String,
    current_exe: PathBuf,
    install_timing: UpdateInstallTiming,
    auto_download: bool,
    auto_install_now: bool,
) -> bool {
    if UPDATE_TASK_RUNNING
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Relaxed)
        .is_err()
    {
        return false;
    }

    // Non-blocking on the caller (main event-loop) thread to prevent self-deadlock when full.
    let _ = tx.try_send(PlatformEvent::Update(UpdateEvent::Checking));
    std::thread::Builder::new()
        .name("notipop-updater".to_owned())
        .spawn(move || {
            let _guard = TaskFlagGuard;
            let cfg = updater_config(&current_version);
            match check_latest_release(&cfg) {
                Ok(CheckOutcome::UpToDate { latest }) => {
                    let _ = tx.send(PlatformEvent::Update(UpdateEvent::UpToDate {
                        latest: latest.to_string(),
                    }));
                }
                Ok(CheckOutcome::UpdateAvailable(release)) => {
                    if (cfg.require_signature && cfg.pinned_ed25519_pubkey.is_none())
                        || (cfg.require_pq_signature && cfg.pinned_slh_dsa_pubkey.is_none())
                    {
                        let _ = tx.send(PlatformEvent::Update(UpdateEvent::Error {
                            message: "Signing keys not pinned — update blocked".to_owned(),
                        }));
                        return;
                    }
                    if !auto_download {
                        let _ = tx.send(PlatformEvent::Update(UpdateEvent::Available {
                            release,
                        }));
                        return;
                    }
                    let version_str = release.version.to_string();
                    let progress_tx = tx.clone();
                    let ver_prog = version_str.clone();
                    match download_and_stage_release(&cfg, &current_exe, &release, |percent| {
                        let _ = progress_tx.try_send(PlatformEvent::Update(
                            UpdateEvent::DownloadProgress {
                                version: ver_prog.clone(),
                                percent,
                            },
                        ));
                    }) {
                        Ok(pending) => {
                            let install_now = auto_install_now
                                || install_timing == UpdateInstallTiming::SameStartup;
                            let _ = tx.send(PlatformEvent::Update(UpdateEvent::Staged {
                                pending,
                                auto_install_now: install_now,
                            }));
                        }
                        Err(message) => {
                            let _ = tx.send(PlatformEvent::Update(UpdateEvent::Error {
                                message,
                            }));
                        }
                    }
                }
                Err(message) => {
                    let _ = tx.send(PlatformEvent::Update(UpdateEvent::Error { message }));
                }
            }
        })
        .map_err(|_| {
            UPDATE_TASK_RUNNING.store(false, Ordering::Release);
        })
        .is_ok()
}

/// Download, cryptographically verify, and stage an already-discovered release on a background
/// thread, requesting immediate popup + restart on success.
pub fn spawn_download_and_install(
    tx: mpsc::SyncSender<PlatformEvent>,
    current_version: String,
    current_exe: PathBuf,
    release: ReleaseInfo,
) -> bool {
    if UPDATE_TASK_RUNNING
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Relaxed)
        .is_err()
    {
        return false;
    }

    let version_str = release.version.to_string();
    let _ = tx.try_send(PlatformEvent::Update(UpdateEvent::DownloadProgress {
        version: version_str.clone(),
        percent: 0,
    }));
    std::thread::Builder::new()
        .name("notipop-updater-dl".to_owned())
        .spawn(move || {
            let _guard = TaskFlagGuard;
            let cfg = updater_config(&current_version);
            let progress_tx = tx.clone();
            let ver_prog = version_str.clone();
            match download_and_stage_release(&cfg, &current_exe, &release, |percent| {
                let _ = progress_tx.try_send(PlatformEvent::Update(
                    UpdateEvent::DownloadProgress {
                        version: ver_prog.clone(),
                        percent,
                    },
                ));
            }) {
                Ok(pending) => {
                    let _ = tx.send(PlatformEvent::Update(UpdateEvent::Staged {
                        pending,
                        auto_install_now: true,
                    }));
                }
                Err(message) => {
                    let _ = tx.send(PlatformEvent::Update(UpdateEvent::Error { message }));
                }
            }
        })
        .map_err(|_| {
            UPDATE_TASK_RUNNING.store(false, Ordering::Release);
        })
        .is_ok()
}

struct TaskFlagGuard;

impl Drop for TaskFlagGuard {
    fn drop(&mut self) {
        UPDATE_TASK_RUNNING.store(false, Ordering::Release);
    }
}
