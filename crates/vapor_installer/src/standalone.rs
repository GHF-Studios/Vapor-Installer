//! Signed, per-user acquisition and activation of the standalone Vapor app.
//!
//! The Artifact manifest is authenticated before its URL or archive size is
//! trusted. Payloads are downloaded to same-volume staging, checked against
//! their signed size and digest, then extracted into a new immutable version
//! directory. The active pointer changes only after the new entrypoint exists.

use crate::release::{RELEASE_ORIGIN, VerifiedReleaseManifest, verify_artifact, verify_manifest};
use flate2::read::GzDecoder;
use reqwest::blocking::{Client, Response};
use semver::Version;
use std::{
    collections::HashSet,
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::Duration,
};
use tar::{Archive, EntryType};
use vapor_product_layout::{StandaloneProductLayout, current_platform_id, initialize_vapor_root};

pub use vapor_core::root_relocation::{
    VaporRootRelocationPreview, VaporRootRelocationProgress, VaporRootRelocationReport,
};

const MAX_MANIFEST_BYTES: u64 = 64 * 1024;
const MAX_SIGNATURE_BYTES: u64 = 128;
const MAX_ARCHIVE_ENTRIES: usize = 100_000;
const MAX_UNPACKED_BYTES: u64 = 8 * 1024 * 1024 * 1024;
static NEXT_STAGE: AtomicU64 = AtomicU64::new(0);

/// Return the selected root from the running context or executable marker.
pub fn selected_vapor_root() -> Option<PathBuf> {
    vapor_product_layout::vapor_root()
}

pub fn preview_root_relocation_at(
    source: &Path,
    destination: &Path,
) -> Result<VaporRootRelocationPreview, String> {
    vapor_core::root_relocation::preview_vapor_root_relocation(source, destination)
        .map_err(|error| error.to_string())
}

pub fn relocate_root_at_with(
    source: &Path,
    destination: &Path,
    apply: bool,
    is_cancelled: impl FnMut() -> bool,
    report_progress: impl FnMut(VaporRootRelocationProgress),
) -> Result<VaporRootRelocationReport, String> {
    let home = vapor_product_layout::user_home_directory().ok_or_else(|| {
        "could not locate the user home for Vapor launcher registration".to_owned()
    })?;
    vapor_core::root_relocation::relocate_vapor_root_with(
        source,
        destination,
        &home,
        apply,
        is_cancelled,
        report_progress,
    )
    .map_err(|error| error.to_string())
}

/// Resolve the marker-owned root containing an executable.
pub fn vapor_root_for_executable(executable: &Path) -> Option<PathBuf> {
    vapor_product_layout::vapor_root_from_executable(executable)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StandaloneMaintenanceAction {
    Repair,
    Uninstall,
}

impl StandaloneMaintenanceAction {
    #[cfg(any(windows, test))]
    fn command(self) -> &'static str {
        match self {
            Self::Repair => "repair",
            Self::Uninstall => "uninstall",
        }
    }
}

#[derive(Debug, Clone)]
pub struct InstallReport {
    pub version: Version,
    pub channel: String,
    pub platform: String,
    pub release_root: PathBuf,
    pub previous_version: Option<String>,
    pub already_installed: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RootSelectionReport {
    pub root: PathBuf,
    pub version: String,
    pub previous_root: Option<PathBuf>,
}

/// Install the latest signed release for this platform and activate it.
pub fn install_latest(channel: &str) -> Result<InstallReport, String> {
    install_latest_inner(channel, false, None, None)
}

/// Install and activate a signed release beneath an owner-selected Vapor root.
pub fn install_latest_at(channel: &str, root: &Path) -> Result<InstallReport, String> {
    install_latest_inner(channel, false, None, Some(root))
}

/// Install an authenticated stable release from a local immutable bundle.
pub fn install_bundle(bundle: &Path) -> Result<InstallReport, String> {
    install_latest_inner("stable", false, Some(bundle), None)
}

/// Install an authenticated stable release bundle beneath an owner-selected
/// Vapor root.
pub fn install_bundle_at(bundle: &Path, root: &Path) -> Result<InstallReport, String> {
    install_latest_inner("stable", false, Some(bundle), Some(root))
}

pub fn repair_latest() -> Result<InstallReport, String> {
    ensure_maintenance_is_outside_release()?;
    install_latest_inner("stable", true, None, None)
}

pub fn repair_latest_at(root: &Path) -> Result<InstallReport, String> {
    let root = require_existing_vapor_root(root)?;
    ensure_maintenance_is_outside_release_at(Some(&root))?;
    install_latest_inner("stable", true, None, Some(&root))
}

/// Repair from the exact authenticated stable bundle selected by the caller.
pub fn repair_bundle(bundle: &Path) -> Result<InstallReport, String> {
    ensure_maintenance_is_outside_release()?;
    install_latest_inner("stable", true, Some(bundle), None)
}

pub fn repair_bundle_at(bundle: &Path, root: &Path) -> Result<InstallReport, String> {
    let root = require_existing_vapor_root(root)?;
    ensure_maintenance_is_outside_release_at(Some(&root))?;
    install_latest_inner("stable", true, Some(bundle), Some(&root))
}

/// Select an already-installed root for out-of-root launchers without
/// downloading, moving, initializing, or deleting any Vapor data.
pub fn select_existing_root_at(root: &Path) -> Result<RootSelectionReport, String> {
    let home = vapor_product_layout::user_home_directory().ok_or_else(|| {
        "could not locate the user home for Vapor launcher registration".to_owned()
    })?;
    select_existing_root_for_home(root, &home)
}

fn select_existing_root_for_home(root: &Path, home: &Path) -> Result<RootSelectionReport, String> {
    let root =
        vapor_product_layout::vapor_root_for(cfg!(windows), None, None, None, None, Some(root))
            .ok_or_else(|| "Vapor root must be an absolute folder path".to_owned())?;
    let root = fs::canonicalize(&root)
        .map_err(|error| format!("could not open selected Vapor root: {error}"))?;
    if !vapor_product_layout::has_valid_vapor_root_marker(&root) {
        return Err(format!(
            "{} is not a marked Vapor root; no launcher settings were changed",
            root.display()
        ));
    }

    let layout = StandaloneProductLayout::from_vapor_root(root.clone());
    let version = layout
        .active_version()
        .map_err(|error| error.to_string())?
        .ok_or_else(|| "selected Vapor root has no active release".to_owned())?;
    let entrypoint = layout
        .active_entrypoint()
        .map_err(|error| error.to_string())?
        .ok_or_else(|| "selected Vapor root has no usable active entrypoint".to_owned())?;
    let release = layout
        .release_root(&version)
        .map_err(|error| error.to_string())?;
    vapor_core::VaporInstallation::from_explicit_root(release)
        .map_err(|error| format!("selected Vapor root's active release is invalid: {error}"))?;
    if !entrypoint.is_file() {
        return Err("selected Vapor root's active entrypoint is missing".to_owned());
    }

    let previous_root = vapor_product_layout::read_registered_vapor_root_at(home);
    register_root_for_external_launchers_at(home, &root)
        .map_err(|error| format!("could not register the external Vapor launcher: {error}"))?;
    Ok(RootSelectionReport {
        root,
        version,
        previous_root,
    })
}

fn install_latest_inner(
    channel: &str,
    force_repair: bool,
    local_bundle: Option<&Path>,
    selected_root: Option<&Path>,
) -> Result<InstallReport, String> {
    if !safe_segment(channel) {
        return Err("release channel must be a safe ASCII path segment".to_owned());
    }
    let platform = current_platform_id().ok_or_else(|| {
        "standalone Vapor is not released for this OS and architecture".to_owned()
    })?;
    let updater_version =
        Version::parse(env!("CARGO_PKG_VERSION")).expect("package version is valid SemVer");
    let (manifest, client) = if let Some(bundle) = local_bundle {
        let manifest = verify_local_bundle(bundle, channel, platform, &updater_version)?;
        (manifest, None)
    } else {
        let client = Client::builder()
            .connect_timeout(Duration::from_secs(15))
            .timeout(Duration::from_secs(30 * 60))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|error| format!("could not initialize secure release transport: {error}"))?;
        let feed =
            format!("{RELEASE_ORIGIN}/api/updates/v1/vapor/{channel}/{platform}/latest.json");
        let manifest_bytes = get_bounded(&client, &feed, MAX_MANIFEST_BYTES)?;
        let signature_text = get_bounded(&client, &format!("{feed}.sig"), MAX_SIGNATURE_BYTES)?;
        let signature_text = std::str::from_utf8(&signature_text)
            .map_err(|_| "Artifact returned a non-text manifest signature".to_owned())?;
        let manifest = verify_manifest(
            &manifest_bytes,
            signature_text,
            channel,
            platform,
            &updater_version,
        )
        .map_err(|error| format!("release manifest was rejected: {error}"))?;
        (manifest, Some(client))
    };

    let layout = match selected_root {
        Some(root) => {
            let canonical_root = initialize_vapor_root(root).map_err(|error| error.to_string())?;
            StandaloneProductLayout::from_vapor_root(canonical_root)
        }
        None => standalone_layout(None)?,
    };
    ensure_product_root(&layout)?;

    let previous_version = layout.active_version().map_err(|error| error.to_string())?;
    let release_root = layout
        .release_root(&manifest.version.to_string())
        .map_err(|error| error.to_string())?;
    match fs::symlink_metadata(&release_root) {
        Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_dir() => {
            return Err(format!(
                "release path exists but is not a managed directory: {}",
                release_root.display()
            ));
        }
        Ok(_) if !force_repair => {
            let entrypoint = layout
                .entrypoint_path(&manifest.version.to_string())
                .map_err(|error| error.to_string())?;
            if !entrypoint.is_file() {
                return Err(format!(
                    "release {} already has an incomplete version directory at {}; it was left untouched",
                    manifest.version,
                    release_root.display()
                ));
            }
            layout
                .activate_version(&manifest.version.to_string())
                .map_err(|error| error.to_string())?;
            register_root_for_current_user(layout.vapor_root())?;
            return Ok(InstallReport {
                version: manifest.version,
                channel: manifest.channel,
                platform: manifest.platform,
                release_root,
                previous_version,
                already_installed: true,
            });
        }
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(format!("could not inspect release path: {error}")),
    }

    let scratch = StageDirectory::create(&layout, &manifest.version.to_string())?;
    let archive_path = scratch.path().join("release.tar.gz");
    if let Some(bundle) = local_bundle {
        copy_verified_bundle_archive(bundle, &archive_path, &manifest)?;
    } else {
        download_artifact(
            client.as_ref().expect("online release has a client"),
            &manifest,
            &archive_path,
        )?;
    }
    let payload_path = scratch.path().join("payload");
    fs::create_dir(&payload_path).map_err(|error| {
        format!("could not create release extraction staging directory: {error}")
    })?;
    extract_release(&archive_path, &payload_path)?;

    validate_release_payload(&payload_path)?;

    // A versioned App Instance may still contain mutable state from the older
    // layout. Move it before activation can make that release replaceable.
    if let Some(previous_version) = previous_version.as_deref() {
        let previous_root = layout
            .release_root(previous_version)
            .map_err(|error| error.to_string())?;
        match fs::symlink_metadata(&previous_root) {
            Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_dir() => {
                return Err(format!(
                    "refusing to migrate state from an unsafe previous release path: {}",
                    previous_root.display()
                ));
            }
            Ok(_) => {
                let previous = vapor_core::VaporInstallation::from_explicit_root(previous_root)
                    .map_err(|error| {
                        format!("could not inspect previous Vapor release state: {error}")
                    })?;
                previous.ensure_state_root().map_err(|error| {
                    format!("could not preserve previous Vapor release state: {error}")
                })?;
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(format!(
                    "could not inspect previous Vapor release path: {error}"
                ));
            }
        }
    }

    create_managed_directory(&layout.releases_root(), "Vapor releases")
        .map_err(|error| format!("could not create the Vapor releases directory: {error}"))?;
    let backup = if release_root.exists() {
        let backup = layout.releases_root().join(format!(
            ".{}.repair.{}.{}",
            manifest.version,
            std::process::id(),
            NEXT_STAGE.fetch_add(1, Ordering::Relaxed)
        ));
        fs::rename(&release_root, &backup).map_err(|error| {
            format!(
                "could not stage the current release for repair; close Vapor and retry: {error}"
            )
        })?;
        Some(backup)
    } else {
        None
    };
    if let Err(error) = fs::rename(&payload_path, &release_root) {
        if let Some(backup) = &backup {
            let _ = fs::rename(backup, &release_root);
        }
        return Err(format!("could not commit staged Vapor release: {error}"));
    }
    if let Err(error) = layout.activate_version(&manifest.version.to_string()) {
        let _ = fs::remove_dir_all(&release_root);
        if let Some(backup) = &backup {
            let _ = fs::rename(backup, &release_root);
        }
        return Err(format!(
            "could not activate the repaired release; the prior release was restored when possible: {error}"
        ));
    }
    if let Some(backup) = backup {
        fs::remove_dir_all(&backup).map_err(|error| {
            format!(
                "release was repaired, but the old backup remains at {}: {error}",
                backup.display()
            )
        })?;
    }
    register_root_for_current_user(layout.vapor_root())?;

    Ok(InstallReport {
        version: manifest.version,
        channel: manifest.channel,
        platform: manifest.platform,
        release_root,
        previous_version,
        already_installed: false,
    })
}

/// Remove the installed program versions while preserving Vapor User Data,
/// configuration, caches, logs, saves, and authored source checkouts.
pub fn uninstall_app() -> Result<Vec<PathBuf>, String> {
    ensure_maintenance_is_outside_release()?;
    uninstall_app_with_layout(standalone_layout(None)?)
}

pub fn uninstall_app_at(root: &Path) -> Result<Vec<PathBuf>, String> {
    ensure_maintenance_is_outside_release_at(Some(root))?;
    uninstall_app_with_layout(standalone_layout(Some(root))?)
}

fn uninstall_app_with_layout(layout: StandaloneProductLayout) -> Result<Vec<PathBuf>, String> {
    let _ = layout.active_version().map_err(|error| error.to_string())?;
    let root = layout.root();
    match fs::symlink_metadata(root) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            vapor_core::remove_standalone_machine_integration_at(layout.vapor_root())
                .map_err(|error| error.to_string())?;
            return Ok(Vec::new());
        }
        Err(error) => {
            return Err(format!(
                "could not inspect the Vapor app directory: {error}"
            ));
        }
        Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_dir() => {
            return Err(format!(
                "refusing to remove unsafe Vapor app path: {}",
                root.display()
            ));
        }
        Ok(_) => {}
    }
    let releases = layout.releases_root();
    let remove_releases = match fs::symlink_metadata(&releases) {
        Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_dir() => {
            return Err(format!(
                "refusing to remove unsafe release path: {}",
                releases.display()
            ));
        }
        Ok(_) => true,
        Err(error) if error.kind() == io::ErrorKind::NotFound => false,
        Err(error) => {
            return Err(format!(
                "could not inspect installed Vapor releases: {error}"
            ));
        }
    };
    let pointer = layout.active_version_path();
    let remove_pointer = match fs::symlink_metadata(&pointer) {
        Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_file() => {
            return Err(format!(
                "refusing to remove unsafe active-version pointer: {}",
                pointer.display()
            ));
        }
        Ok(_) => true,
        Err(error) if error.kind() == io::ErrorKind::NotFound => false,
        Err(error) => return Err(format!("could not inspect active-version pointer: {error}")),
    };
    let staging =
        vapor_product_layout::VaporRootLayout::from_root(layout.root().to_path_buf()).staging();
    match fs::symlink_metadata(&staging) {
        Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_dir() => {
            return Err(format!(
                "refusing to remove unsafe Vapor staging path: {}",
                staging.display()
            ));
        }
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(format!("could not inspect Vapor staging path: {error}")),
    }

    // Normal removal keeps mutable data, so migrate state out of every
    // complete version before deleting the release tree.
    if remove_releases {
        let versions = layout
            .installed_versions()
            .map_err(|error| format!("could not list Vapor releases before removal: {error}"))?;
        for version in versions {
            let release = layout
                .release_root(&version)
                .map_err(|error| error.to_string())?;
            let installation =
                vapor_core::VaporInstallation::from_explicit_root(release).map_err(|error| {
                    format!("could not inspect Vapor release before removal: {error}")
                })?;
            installation.ensure_state_root().map_err(|error| {
                format!("could not preserve Vapor state before removal: {error}")
            })?;
        }
    }
    vapor_core::remove_standalone_machine_integration_at(layout.vapor_root())
        .map_err(|error| format!("could not remove Vapor's shell integration: {error}"))?;
    if remove_releases {
        fs::remove_dir_all(&releases)
            .map_err(|error| format!("could not remove installed Vapor releases: {error}"))?;
    }
    if remove_pointer {
        fs::remove_file(&pointer)
            .map_err(|error| format!("could not remove active-version pointer: {error}"))?;
    }
    remove_empty_staging_directory(&staging)?;
    let mut preserved = Vec::new();
    for entry in fs::read_dir(root)
        .map_err(|error| format!("could not inspect Vapor app directory: {error}"))?
    {
        preserved.push(
            entry
                .map_err(|error| format!("could not inspect Vapor app entry: {error}"))?
                .path(),
        );
    }
    if preserved.is_empty() {
        fs::remove_dir(root)
            .map_err(|error| format!("could not remove empty Vapor app directory: {error}"))?;
    }
    Ok(preserved)
}

/// Arrange for standalone repair or removal to run after the current
/// versioned release process exits. Windows keeps loaded executable files
/// locked, so mutating a release from one of its own processes is not safe.
/// The copied helper lives in a unique temporary directory and reuses the
/// existing signed repair and state-preserving uninstall implementations.
pub fn schedule_maintenance_handoff(
    action: StandaloneMaintenanceAction,
    bundle: Option<&Path>,
    root: Option<&Path>,
) -> Result<Option<PathBuf>, String> {
    #[cfg(windows)]
    {
        schedule_windows_maintenance_handoff(action, bundle, root)
    }
    #[cfg(not(windows))]
    {
        let _ = action;
        let _ = bundle;
        let _ = root;
        Ok(None)
    }
}

#[cfg(any(windows, test))]
fn maintenance_root(explicit_root: Option<&Path>) -> Result<PathBuf, String> {
    let Some(root) = explicit_root else {
        return vapor_product_layout::vapor_root()
            .ok_or_else(|| "could not determine Vapor's selected root".to_owned());
    };
    let selected =
        vapor_product_layout::vapor_root_for(cfg!(windows), None, None, None, None, Some(root))
            .ok_or_else(|| "Vapor root must be an absolute folder path".to_owned())?;
    match fs::canonicalize(&selected) {
        Ok(canonical) => Ok(canonical),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(selected),
        Err(error) => Err(format!("could not resolve Vapor's selected root: {error}")),
    }
}

fn ensure_maintenance_is_outside_release() -> Result<(), String> {
    ensure_maintenance_is_outside_release_at(None)
}

fn ensure_maintenance_is_outside_release_at(root: Option<&Path>) -> Result<(), String> {
    #[cfg(windows)]
    {
        let layout = match root {
            Some(root) => StandaloneProductLayout::from_vapor_root(root.to_path_buf()),
            None => StandaloneProductLayout::discover()
                .ok_or_else(|| "could not determine Vapor's selected root".to_owned())?,
        };
        let executable = std::env::current_exe()
            .map_err(|error| format!("could not identify the running Vapor executable: {error}"))?;
        if managed_release_bin_for_executable(&layout.releases_root(), &executable)?.is_some() {
            return Err(
                "Vapor repair and removal must run from outside the installed release; use the detached setup handoff".to_owned(),
            );
        }
    }
    #[cfg(not(windows))]
    let _ = root;
    Ok(())
}

#[cfg(windows)]
fn schedule_windows_maintenance_handoff(
    action: StandaloneMaintenanceAction,
    bundle: Option<&Path>,
    explicit_root: Option<&Path>,
) -> Result<Option<PathBuf>, String> {
    use std::os::windows::process::CommandExt;

    let bundle = absolute_bundle_path(bundle)?;
    let vapor_root = maintenance_root(explicit_root)?;
    let layout = StandaloneProductLayout::from_vapor_root(vapor_root.clone());
    let _ = layout.active_version().map_err(|error| error.to_string())?;
    let executable = std::env::current_exe()
        .map_err(|error| format!("could not identify the running Vapor executable: {error}"))?;
    let Some(bin_directory) =
        managed_release_bin_for_executable(&layout.releases_root(), &executable)?
    else {
        return Ok(None);
    };
    let payload = maintenance_helper_payload(&bin_directory)?;
    assert_helper_payload_is_safe(&payload, &bin_directory)?;
    let root_layout = vapor_product_layout::VaporRootLayout::from_root(vapor_root.clone());
    let logs = root_layout.logs();
    let vapor_root_metadata = fs::symlink_metadata(&vapor_root)
        .map_err(|error| format!("could not inspect Vapor User Data: {error}"))?;
    if vapor_root_metadata.file_type().is_symlink() || !vapor_root_metadata.is_dir() {
        return Err("Vapor User Data is not a real directory".to_owned());
    }
    create_managed_directory(&logs, "Vapor maintenance logs")?;
    let handoff_root = root_layout.temporary();
    create_managed_directory(&handoff_root, "Vapor maintenance staging")?;

    let (stage, log_path) = create_maintenance_handoff_directory(&handoff_root, &logs)?;
    let result = (|| {
        for source in payload {
            let destination = stage.join(source.file_name().expect("validated helper filename"));
            fs::copy(&source, &destination).map_err(|error| {
                format!("could not stage the Vapor maintenance helper: {error}")
            })?;
        }
        let helper = stage.join(format!("vapor-setup{}", std::env::consts::EXE_SUFFIX));
        let ready = stage.join("worker-ready");
        let script_path = stage.join("wait-and-run.ps1");
        let script = windows_maintenance_script(
            std::process::id(),
            &helper,
            action,
            &ready,
            &stage,
            &log_path,
            &vapor_root,
            bundle.as_deref(),
        );
        fs::write(&script_path, script)
            .map_err(|error| format!("could not stage the maintenance handoff: {error}"))?;

        let mut child = std::process::Command::new("powershell.exe");
        child
            .args([
                "-NoLogo",
                "-NoProfile",
                "-NonInteractive",
                "-ExecutionPolicy",
                "Bypass",
                "-WindowStyle",
                "Hidden",
                "-File",
            ])
            .arg(&script_path)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .creation_flags(0x0800_0000);
        let mut child = child.spawn().map_err(|error| {
            format!("could not start the detached maintenance handoff: {error}")
        })?;

        let deadline = std::time::Instant::now() + Duration::from_secs(15);
        loop {
            if ready.is_file() {
                return Ok(Some(log_path.clone()));
            }
            if let Some(status) = child
                .try_wait()
                .map_err(|error| format!("could not verify maintenance handoff startup: {error}"))?
            {
                return Err(format!(
                    "detached maintenance handoff exited before it acquired the parent process handle (status {status})"
                ));
            }
            if std::time::Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                return Err(
                    "detached maintenance handoff did not become ready within 15 seconds"
                        .to_owned(),
                );
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    })();

    if result.is_err() {
        let _ = fs::remove_dir_all(&stage);
    }
    result
}

#[cfg(any(windows, test))]
fn absolute_bundle_path(bundle: Option<&Path>) -> Result<Option<PathBuf>, String> {
    bundle
        .map(|path| {
            if path.is_absolute() {
                Ok(path.to_path_buf())
            } else {
                std::env::current_dir()
                    .map(|current_dir| current_dir.join(path))
                    .map_err(|error| {
                        format!(
                            "could not resolve the current directory for the signed release bundle: {error}"
                        )
                    })
            }
        })
        .transpose()
}

#[cfg(windows)]
fn create_maintenance_handoff_directory(
    temp_root: &Path,
    logs: &Path,
) -> Result<(PathBuf, PathBuf), String> {
    for _ in 0..32 {
        let sequence = NEXT_STAGE.fetch_add(1, Ordering::Relaxed);
        let stem = format!("vapor-maintenance-{}-{sequence}", std::process::id());
        let stage = temp_root.join(&stem);
        match fs::create_dir(&stage) {
            Ok(()) => {
                let log_path = logs.join(format!("{stem}.log"));
                match OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&log_path)
                {
                    Ok(_) => return Ok((stage, log_path)),
                    Err(error) => {
                        let _ = fs::remove_dir(&stage);
                        return Err(format!(
                            "could not create the maintenance result log: {error}"
                        ));
                    }
                }
            }
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => {
                return Err(format!(
                    "could not create the maintenance staging directory: {error}"
                ));
            }
        }
    }
    Err("could not allocate a unique maintenance staging directory".to_owned())
}

#[cfg(any(windows, test))]
fn windows_maintenance_script(
    parent_pid: u32,
    helper: &Path,
    action: StandaloneMaintenanceAction,
    ready: &Path,
    stage: &Path,
    log: &Path,
    vapor_root: &Path,
    bundle: Option<&Path>,
) -> String {
    format!(
        r#"$ErrorActionPreference = 'Stop'
$parentId = {parent_pid}
$helper = {helper}
$operation = {operation}
$ready = {ready}
$stage = {stage}
$log = {log}
$bundle = {bundle}
$exitCode = 1
try {{
    $parent = [Diagnostics.Process]::GetProcessById($parentId)
    [IO.File]::WriteAllText($ready, 'ready')
    $parent.WaitForExit()
    Set-Location -LiteralPath $stage
    $env:VAPOR_HOME = $null
    $env:VAPOR_ROOT = {vapor_root}
    $arguments = @($operation, '--handoff-worker')
    if ($operation -eq 'repair' -and $bundle) {{ $arguments += @('--bundle', $bundle) }}
    if ($operation -eq 'uninstall') {{ $arguments += '--confirm' }}
    & $helper @arguments 2>&1 | ForEach-Object {{
        [IO.File]::AppendAllText($log, "$_`r`n", [Text.UTF8Encoding]::new($false))
    }}
    $exitCode = $LASTEXITCODE
    [IO.File]::AppendAllText($log, "`r`nVapor maintenance worker exit code: $exitCode")
}} catch {{
    [IO.File]::AppendAllText($log, "Vapor maintenance handoff failed: $($_.Exception.Message)", [Text.UTF8Encoding]::new($false))
    $exitCode = 1
}} finally {{
    Set-Location -LiteralPath (Split-Path -Parent $stage)
    Remove-Item -LiteralPath $stage -Recurse -Force -ErrorAction SilentlyContinue
}}
exit $exitCode
"#,
        helper = powershell_literal(&helper.to_string_lossy()),
        operation = powershell_literal(action.command()),
        ready = powershell_literal(&ready.to_string_lossy()),
        stage = powershell_literal(&stage.to_string_lossy()),
        log = powershell_literal(&log.to_string_lossy()),
        vapor_root = powershell_literal(&vapor_root.to_string_lossy()),
        bundle = bundle
            .map(|path| powershell_literal(&path.to_string_lossy()))
            .unwrap_or_else(|| "$null".to_owned()),
    )
}

#[cfg(any(windows, test))]
fn powershell_literal(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

#[cfg(any(windows, test))]
fn managed_release_bin_for_executable(
    releases_root: &Path,
    executable: &Path,
) -> Result<Option<PathBuf>, String> {
    let releases_root = match fs::canonicalize(releases_root) {
        Ok(path) => path,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(format!(
                "could not resolve Vapor releases directory: {error}"
            ));
        }
    };
    let executable = match fs::canonicalize(executable) {
        Ok(path) => path,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(format!(
                "could not resolve the running Vapor executable: {error}"
            ));
        }
    };
    let Ok(relative) = executable.strip_prefix(&releases_root) else {
        return Ok(None);
    };
    let components = relative.components().collect::<Vec<_>>();
    if components.len() != 4
        || !safe_segment(&components[0].as_os_str().to_string_lossy())
        || components[1].as_os_str() != "bin"
        || components[2].as_os_str().is_empty()
        || !executable.is_file()
    {
        return Ok(None);
    }
    Ok(executable.parent().map(Path::to_path_buf))
}

#[cfg(windows)]
fn maintenance_helper_payload(bin_directory: &Path) -> Result<Vec<PathBuf>, String> {
    let setup = bin_directory.join(format!("vapor-setup{}", std::env::consts::EXE_SUFFIX));
    let mut payload = vec![setup];
    for entry in fs::read_dir(bin_directory)
        .map_err(|error| format!("could not inspect the installed helper directory: {error}"))?
    {
        let entry = entry
            .map_err(|error| format!("could not inspect an installed helper file: {error}"))?;
        if !entry
            .file_name()
            .to_string_lossy()
            .to_ascii_lowercase()
            .ends_with(".dll")
        {
            continue;
        }
        payload.push(entry.path());
    }
    payload.sort();
    for path in &payload {
        let metadata = fs::symlink_metadata(path)
            .map_err(|error| format!("required maintenance helper file is missing: {error}"))?;
        if metadata.file_type().is_symlink() || !metadata.is_file() {
            return Err(format!(
                "maintenance helper payload is not a regular file: {}",
                path.display()
            ));
        }
    }
    let setup_name = format!("vapor-setup{}", std::env::consts::EXE_SUFFIX);
    if !payload.iter().any(|path| {
        path.file_name()
            .is_some_and(|name| name.to_string_lossy() == setup_name)
    }) {
        return Err("the installed release has no standalone vapor-setup helper".to_owned());
    }
    Ok(payload)
}

#[cfg(windows)]
fn assert_helper_payload_is_safe(payload: &[PathBuf], bin_directory: &Path) -> Result<(), String> {
    let bin_directory = fs::canonicalize(bin_directory)
        .map_err(|error| format!("could not resolve the installed helper directory: {error}"))?;
    for source in payload {
        let canonical = fs::canonicalize(source)
            .map_err(|error| format!("could not resolve maintenance helper file: {error}"))?;
        if !canonical.starts_with(&bin_directory) {
            return Err(format!(
                "maintenance helper escaped the installed release: {}",
                source.display()
            ));
        }
    }
    Ok(())
}

pub fn installed_versions() -> Result<Vec<String>, String> {
    installed_versions_at_root(None)
}

pub fn installed_versions_at(root: &Path) -> Result<Vec<String>, String> {
    installed_versions_at_root(Some(root))
}

fn installed_versions_at_root(root: Option<&Path>) -> Result<Vec<String>, String> {
    let layout = standalone_layout(root)?;
    layout
        .installed_versions()
        .map_err(|error| error.to_string())
}

pub fn active_version() -> Result<Option<String>, String> {
    active_version_at_root(None)
}

pub fn active_version_at(root: &Path) -> Result<Option<String>, String> {
    active_version_at_root(Some(root))
}

fn active_version_at_root(root: Option<&Path>) -> Result<Option<String>, String> {
    let layout = standalone_layout(root)?;
    layout.active_version().map_err(|error| error.to_string())
}

pub fn active_entrypoint() -> Result<PathBuf, String> {
    active_entrypoint_at_root(None)
}

pub fn active_entrypoint_at(root: &Path) -> Result<PathBuf, String> {
    active_entrypoint_at_root(Some(root))
}

fn active_entrypoint_at_root(root: Option<&Path>) -> Result<PathBuf, String> {
    let layout = standalone_layout(root)?;
    let version = layout
        .active_version()
        .map_err(|error| error.to_string())?
        .ok_or_else(|| "Vapor is not installed yet.".to_owned())?;
    let entrypoint = layout
        .entrypoint_path(&version)
        .map_err(|error| error.to_string())?;
    if !entrypoint.is_file() {
        return Err(format!(
            "Vapor {version} is incomplete; its entrypoint is missing."
        ));
    }
    Ok(entrypoint)
}

pub fn activate_installed_version(version: &str) -> Result<PathBuf, String> {
    activate_installed_version_at_root(None, version)
}

pub fn activate_installed_version_at(root: &Path, version: &str) -> Result<PathBuf, String> {
    activate_installed_version_at_root(Some(root), version)
}

fn activate_installed_version_at_root(
    root: Option<&Path>,
    version: &str,
) -> Result<PathBuf, String> {
    let layout = standalone_layout(root)?;
    let entrypoint = layout
        .entrypoint_path(version)
        .map_err(|error| error.to_string())?;
    if !entrypoint.is_file() {
        return Err(format!(
            "Vapor release {version} is not installed on this device"
        ));
    }
    layout
        .activate_version(version)
        .map_err(|error| error.to_string())?;
    Ok(entrypoint)
}

/// Resolve an explicit root or the already installed root discoverable from
/// the running executable. No platform default is consulted.
fn standalone_layout(root: Option<&Path>) -> Result<StandaloneProductLayout, String> {
    match root {
        Some(root) => Ok(StandaloneProductLayout::from_vapor_root(
            require_existing_vapor_root(root)?,
        )),
        None => StandaloneProductLayout::discover().ok_or_else(|| {
            "Vapor has no selected root. Choose an absolute folder with `app install --root <folder>` or set VAPOR_ROOT.".to_owned()
        }),
    }
}

/// Resolve an explicit root for an operation that reads or changes an
/// existing install. Only first install may initialize an unmarked directory.
fn require_existing_vapor_root(root: &Path) -> Result<PathBuf, String> {
    let absolute =
        vapor_product_layout::vapor_root_for(cfg!(windows), None, None, None, None, Some(root))
            .ok_or_else(|| "Vapor root must be an absolute folder path".to_owned())?;
    match fs::symlink_metadata(&absolute) {
        Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_dir() => {
            return Err(format!(
                "{} is not a marked Vapor root; no installed files were changed",
                absolute.display()
            ));
        }
        Ok(_) => {}
        Err(error) => {
            return Err(format!("could not open selected Vapor root: {error}"));
        }
    }
    let canonical = fs::canonicalize(&absolute)
        .map_err(|error| format!("could not open selected Vapor root: {error}"))?;
    if !vapor_product_layout::has_valid_vapor_root_marker(&canonical) {
        return Err(format!(
            "{} is not a marked Vapor root; no installed files were changed",
            canonical.display()
        ));
    }
    Ok(canonical)
}

fn register_root_for_current_user(root: &Path) -> Result<(), String> {
    let home = vapor_product_layout::user_home_directory().ok_or_else(|| {
            "Vapor installed successfully, but no user home was available to register its external launcher path".to_owned()
        })?;
    register_root_for_external_launchers_at(&home, root)
}

fn register_root_for_external_launchers_at(home: &Path, root: &Path) -> Result<(), String> {
    register_stable_launcher(home)?;
    vapor_product_layout::write_registered_vapor_root_at(home, root).map_err(|error| {
        format!(
            "Vapor installed successfully, but its external launcher root pointer could not be updated: {error}"
        )
    })
}

/// Register one stable user command which resolves the currently selected root
/// at launch time. Never pin PATH to a particular drive or Vapor release.
fn register_stable_launcher(home: &Path) -> Result<(), String> {
    #[cfg(target_os = "linux")]
    {
        const LAUNCHER: &str =
            include_str!("../../../../resources/vapor/shell-scripts/linux/vapor-launch.sh");
        let destination = home.join(".local/bin/vapor");
        write_managed_launcher(
            &destination,
            LAUNCHER,
            "#!/bin/sh\n# Vapor managed launcher",
        )?;
        update_unix_profile(home.join(".profile"))?;
        let bash_profile = home.join(".bash_profile");
        if bash_profile.exists() {
            update_unix_profile(bash_profile)?;
        }
        let bashrc = home.join(".bashrc");
        if bashrc.exists() {
            update_unix_profile(bashrc)?;
        }
    }

    #[cfg(windows)]
    {
        const LAUNCHER: &str =
            include_str!("../../../../resources/vapor/shell-scripts/windows/vapor-launch.cmd");
        let destination = home.join(".local/bin/vapor.cmd");
        write_managed_launcher(
            &destination,
            LAUNCHER,
            "@echo off\r\nREM Vapor managed launcher",
        )?;
        if register_windows_user_path(&home.join(".local/bin"))? {
            let registration = home.join(".local/bin/.vapor-path-owned");
            if let Err(error) = write_managed_launcher(
                &registration,
                "Vapor owns this PATH entry.\n",
                "Vapor owns this PATH entry.",
            ) {
                let rollback = remove_windows_user_path_entry(&home.join(".local/bin"));
                return Err(match rollback {
                    Ok(()) => format!(
                        "could not record Vapor PATH ownership; the new PATH entry was rolled back: {error}"
                    ),
                    Err(rollback) => format!(
                        "could not record Vapor PATH ownership: {error}; rollback also failed: {rollback}"
                    ),
                });
            }
        }
    }

    Ok(())
}

fn write_managed_launcher(
    path: &Path,
    contents: &str,
    ownership_header: &str,
) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|error| format!("could not create {}: {error}", parent.display()))?;
    }
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_file() => {
            return Err(format!(
                "refusing to replace non-regular launcher path {}",
                path.display()
            ));
        }
        Ok(_) => {
            let existing = fs::read_to_string(path)
                .map_err(|error| format!("could not read {}: {error}", path.display()))?;
            if existing != contents && !existing.starts_with(ownership_header) {
                return Err(format!(
                    "{} already exists and is not a Vapor-managed launcher; it was preserved",
                    path.display()
                ));
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(format!("could not inspect {}: {error}", path.display())),
    }
    fs::write(path, contents)
        .map_err(|error| format!("could not write {}: {error}", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o755))
            .map_err(|error| format!("could not make {} executable: {error}", path.display()))?;
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn update_unix_profile(path: PathBuf) -> Result<(), String> {
    const START: &str = "# >>> Vapor managed PATH >>>";
    const END: &str = "# <<< Vapor managed PATH <<<";
    const BLOCK: &str = "# >>> Vapor managed PATH >>>\ncase \":$PATH:\" in *\":$HOME/.local/bin:\"*) ;; *) export PATH=\"$HOME/.local/bin:$PATH\" ;; esac\n# <<< Vapor managed PATH <<<";
    let mut contents = match fs::symlink_metadata(&path) {
        Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_file() => {
            return Err(format!(
                "refusing to edit non-regular shell profile {}",
                path.display()
            ));
        }
        Ok(_) => fs::read_to_string(&path)
            .map_err(|error| format!("could not read {}: {error}", path.display()))?,
        Err(error) if error.kind() == io::ErrorKind::NotFound => String::new(),
        Err(error) => return Err(format!("could not inspect {}: {error}", path.display())),
    };

    let lines = contents.lines().collect::<Vec<_>>();
    let mut filtered = Vec::with_capacity(lines.len());
    let mut inside = false;
    for line in lines {
        if line == START {
            if inside {
                return Err(format!("nested Vapor PATH markers in {}", path.display()));
            }
            inside = true;
            continue;
        }
        if inside {
            if line == END {
                inside = false;
            }
            continue;
        }
        filtered.push(line);
    }
    if inside {
        return Err(format!(
            "unterminated Vapor PATH block in {}",
            path.display()
        ));
    }
    contents = filtered.join("\n");
    while contents.ends_with('\n') {
        contents.pop();
    }
    if !contents.is_empty() {
        contents.push_str("\n");
    }
    contents.push_str(BLOCK);
    contents.push('\n');
    fs::write(&path, contents)
        .map_err(|error| format!("could not update {}: {error}", path.display()))
}

#[cfg(windows)]
fn register_windows_user_path(bin: &Path) -> Result<bool, String> {
    use std::process::Command;
    let script = "$bin = $env:VAPOR_USER_BIN; $old = [Environment]::GetEnvironmentVariable('Path', 'User'); $parts = @($old -split ';' | Where-Object { $_ -ne '' }); if (-not ($parts | Where-Object { [string]::Equals($_.TrimEnd('\\'), $bin.TrimEnd('\\'), [StringComparison]::OrdinalIgnoreCase) })) { $parts = @($bin) + $parts; [Environment]::SetEnvironmentVariable('Path', ($parts -join ';'), 'User'); Write-Output 'added' } else { Write-Output 'existing' }";
    let output = Command::new("powershell.exe")
        .args(["-NoProfile", "-NonInteractive", "-Command", script])
        .env("VAPOR_USER_BIN", bin)
        .output()
        .map_err(|error| format!("could not update the current user's PATH: {error}"))?;
    if !output.status.success() {
        return Err("could not update the current user's PATH".to_owned());
    }
    Ok(windows_path_entry_was_added(&String::from_utf8_lossy(
        &output.stdout,
    )))
}

#[cfg(windows)]
fn remove_windows_user_path_entry(bin: &Path) -> Result<(), String> {
    use std::process::Command;
    let script = "$bin = [IO.Path]::GetFullPath($env:VAPOR_USER_BIN).TrimEnd([char[]]@([IO.Path]::DirectorySeparatorChar, [IO.Path]::AltDirectorySeparatorChar)); $old = [Environment]::GetEnvironmentVariable('Path', 'User'); $parts = @($old -split ';' | Where-Object { -not [string]::IsNullOrWhiteSpace($_) }); $kept = @($parts | Where-Object { $entry = $_; try { $entry = [IO.Path]::GetFullPath($_).TrimEnd([char[]]@([IO.Path]::DirectorySeparatorChar, [IO.Path]::AltDirectorySeparatorChar)) } catch { }; -not [string]::Equals($entry, $bin, [StringComparison]::OrdinalIgnoreCase) }); [Environment]::SetEnvironmentVariable('Path', ($kept -join ';'), 'User')";
    let output = Command::new("powershell.exe")
        .args(["-NoProfile", "-NonInteractive", "-Command", script])
        .env("VAPOR_USER_BIN", bin)
        .output()
        .map_err(|error| format!("could not roll back the current user's PATH entry: {error}"))?;
    if !output.status.success() {
        return Err("PowerShell could not roll back the current user's PATH entry".to_owned());
    }
    Ok(())
}

#[cfg(any(windows, test))]
fn windows_path_entry_was_added(output: &str) -> bool {
    output.lines().any(|line| line.trim() == "added")
}

fn get_bounded(client: &Client, url: &str, limit: u64) -> Result<Vec<u8>, String> {
    let mut response = successful_response(client.get(url).send(), url)?;
    if response
        .content_length()
        .is_some_and(|length| length > limit)
    {
        return Err(format!(
            "Artifact response exceeded the {limit}-byte metadata limit"
        ));
    }
    let mut bytes = Vec::new();
    response
        .by_ref()
        .take(limit + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| format!("could not read Artifact metadata: {error}"))?;
    if bytes.len() as u64 > limit {
        return Err(format!(
            "Artifact response exceeded the {limit}-byte metadata limit"
        ));
    }
    Ok(bytes)
}

fn download_artifact(
    client: &Client,
    manifest: &VerifiedReleaseManifest,
    destination: &Path,
) -> Result<(), String> {
    let response = successful_response(
        client.get(&manifest.artifact.url).send(),
        &manifest.artifact.url,
    )?;
    if response
        .content_length()
        .is_some_and(|length| length != manifest.artifact.size)
    {
        return Err("Artifact's Content-Length does not match the signed release size".to_owned());
    }
    let mut output = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(destination)
        .map_err(|error| format!("could not create staged release archive: {error}"))?;
    let copied = io::copy(
        &mut response.take(manifest.artifact.size.saturating_add(1)),
        &mut output,
    )
    .map_err(|error| format!("could not download the signed release archive: {error}"))?;
    output
        .flush()
        .and_then(|_| output.sync_all())
        .map_err(|error| format!("could not flush staged release archive: {error}"))?;
    if copied != manifest.artifact.size {
        return Err("downloaded release size does not match the signed manifest".to_owned());
    }
    verify_artifact(
        File::open(destination)
            .map_err(|error| format!("could not reopen staged release archive: {error}"))?,
        &manifest.artifact,
    )
    .map_err(|error| format!("release archive failed integrity verification: {error}"))
}

fn verify_local_bundle(
    bundle: &Path,
    channel: &str,
    platform: &str,
    updater_version: &Version,
) -> Result<VerifiedReleaseManifest, String> {
    let metadata = fs::symlink_metadata(bundle)
        .map_err(|error| format!("could not inspect signed release bundle: {error}"))?;
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Err("signed release bundle must be a real directory".to_owned());
    }

    let manifest_path = bundle.join("manifest.json");
    let signature_path = bundle.join("manifest.json.sig");
    let archive_path = bundle.join("vapor.tar.gz");
    let manifest_bytes = read_regular_bundle_file(&manifest_path, MAX_MANIFEST_BYTES)?;
    let signature_bytes = read_regular_bundle_file(&signature_path, MAX_SIGNATURE_BYTES)?;
    let signature_text = std::str::from_utf8(&signature_bytes)
        .map_err(|_| "release bundle signature is not lowercase hexadecimal text".to_owned())?;
    let manifest = verify_manifest(
        &manifest_bytes,
        signature_text,
        channel,
        platform,
        updater_version,
    )
    .map_err(|error| format!("release bundle manifest was rejected: {error}"))?;
    let archive_metadata = fs::symlink_metadata(&archive_path)
        .map_err(|error| format!("could not inspect signed release archive: {error}"))?;
    if archive_metadata.file_type().is_symlink() || !archive_metadata.is_file() {
        return Err("signed release archive must be a regular file".to_owned());
    }
    verify_artifact(
        File::open(&archive_path)
            .map_err(|error| format!("could not open signed release archive: {error}"))?,
        &manifest.artifact,
    )
    .map_err(|error| format!("release archive failed integrity verification: {error}"))?;
    Ok(manifest)
}

fn read_regular_bundle_file(path: &Path, limit: u64) -> Result<Vec<u8>, String> {
    let metadata = fs::symlink_metadata(path).map_err(|error| {
        format!(
            "could not inspect release bundle file {}: {error}",
            path.display()
        )
    })?;
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return Err(format!(
            "release bundle entry is not a regular file: {}",
            path.display()
        ));
    }
    if metadata.len() > limit {
        return Err(format!(
            "release bundle entry exceeds the {limit}-byte limit"
        ));
    }
    let mut bytes = Vec::with_capacity(metadata.len() as usize);
    File::open(path)
        .and_then(|file| file.take(limit.saturating_add(1)).read_to_end(&mut bytes))
        .map_err(|error| format!("could not read release bundle entry: {error}"))?;
    if bytes.len() as u64 > limit {
        return Err(format!(
            "release bundle entry exceeds the {limit}-byte limit"
        ));
    }
    Ok(bytes)
}

fn copy_verified_bundle_archive(
    bundle: &Path,
    destination: &Path,
    manifest: &VerifiedReleaseManifest,
) -> Result<(), String> {
    let source = bundle.join("vapor.tar.gz");
    let metadata = fs::symlink_metadata(&source)
        .map_err(|error| format!("could not inspect signed release archive: {error}"))?;
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return Err("signed release archive must be a regular file".to_owned());
    }
    let input = File::open(&source)
        .map_err(|error| format!("could not open signed release archive: {error}"))?;
    let mut output = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(destination)
        .map_err(|error| format!("could not create staged release archive: {error}"))?;
    let copied = io::copy(
        &mut input.take(manifest.artifact.size.saturating_add(1)),
        &mut output,
    )
    .map_err(|error| format!("could not stage signed release archive: {error}"))?;
    output
        .flush()
        .and_then(|_| output.sync_all())
        .map_err(|error| format!("could not flush staged release archive: {error}"))?;
    if copied != manifest.artifact.size {
        return Err("staged release size does not match the signed manifest".to_owned());
    }
    verify_artifact(
        File::open(destination)
            .map_err(|error| format!("could not reopen staged release archive: {error}"))?,
        &manifest.artifact,
    )
    .map_err(|error| format!("staged release archive failed integrity verification: {error}"))
}

fn successful_response(
    response: Result<Response, reqwest::Error>,
    url: &str,
) -> Result<Response, String> {
    let response =
        response.map_err(|error| format!("could not contact Artifact at {url}: {error}"))?;
    if !response.status().is_success() {
        return Err(format!(
            "Artifact returned HTTP {} for {url}",
            response.status()
        ));
    }
    Ok(response)
}

fn extract_release(archive_path: &Path, destination: &Path) -> Result<(), String> {
    let archive = File::open(archive_path)
        .map_err(|error| format!("could not open verified release archive: {error}"))?;
    let decoder = GzDecoder::new(archive);
    let mut archive = Archive::new(decoder);
    let entries = archive
        .entries()
        .map_err(|error| format!("release archive is not a valid gzip tar package: {error}"))?;
    let mut seen = HashSet::new();
    let mut count = 0_usize;
    let mut unpacked = 0_u64;
    let mut has_file = false;
    for entry in entries {
        let mut entry =
            entry.map_err(|error| format!("could not read release archive entry: {error}"))?;
        count += 1;
        if count > MAX_ARCHIVE_ENTRIES {
            return Err("release archive contains too many entries".to_owned());
        }
        let entry_type = entry.header().entry_type();
        if entry_type != EntryType::Regular && entry_type != EntryType::Directory {
            return Err(
                "release archive contains a link or unsupported filesystem entry".to_owned(),
            );
        }
        let path = entry
            .path()
            .map_err(|error| format!("release archive contains an invalid path: {error}"))?;
        let Some(relative) = safe_archive_path(&path)? else {
            if entry_type == EntryType::Directory {
                continue;
            }
            return Err("release archive contains a file with an empty path".to_owned());
        };
        if !seen.insert(relative.to_string_lossy().to_lowercase()) {
            return Err("release archive contains duplicate or case-colliding paths".to_owned());
        }
        if contains_game_payload(&relative) {
            return Err(
                "release archive contains game files outside the Vapor application boundary"
                    .to_owned(),
            );
        }
        let size = entry
            .header()
            .size()
            .map_err(|error| format!("release archive contains an invalid file size: {error}"))?;
        unpacked = unpacked
            .checked_add(size)
            .filter(|total| *total <= MAX_UNPACKED_BYTES)
            .ok_or_else(|| "release archive expands beyond the 8 GiB package limit".to_owned())?;
        if entry_type == EntryType::Regular {
            has_file = true;
        }
        let unpacked_safely = entry
            .unpack_in(destination)
            .map_err(|error| format!("could not extract a verified release entry: {error}"))?;
        if !unpacked_safely {
            return Err(
                "release archive contains a path that escapes its staging directory".to_owned(),
            );
        }
    }
    if count == 0 || !has_file {
        return Err("release archive contains no application files".to_owned());
    }
    Ok(())
}

fn validate_release_payload(root: &Path) -> Result<(), String> {
    let target = target_triple()?;
    let bin = root.join("bin").join(target);
    let mut required = vec![
        format!("vapor-entrypoint{}", std::env::consts::EXE_SUFFIX),
        format!("vapor{}", std::env::consts::EXE_SUFFIX),
        format!("vapor-installer{}", std::env::consts::EXE_SUFFIX),
        format!("vapor-gui{}", std::env::consts::EXE_SUFFIX),
        format!("vapor-client-service{}", std::env::consts::EXE_SUFFIX),
        format!("vapor-steam-provider{}", std::env::consts::EXE_SUFFIX),
        format!("vapor-ide-host{}", std::env::consts::EXE_SUFFIX),
    ];
    #[cfg(target_os = "linux")]
    required.push("libsteam_api.so".to_owned());
    #[cfg(target_os = "windows")]
    required.extend(["steam_api64.dll".to_owned(), "libunwind.dll".to_owned()]);

    let missing = required
        .into_iter()
        .filter(|name| !bin.join(name).is_file())
        .collect::<Vec<_>>();
    if !missing.is_empty() {
        return Err(format!(
            "signed release is incomplete for {target}; required runtime files are missing: {}",
            missing.join(", ")
        ));
    }
    let app_manifest = root.join("App.vapor.toml");
    let source = fs::read_to_string(&app_manifest).map_err(|error| {
        format!("standalone release is missing its Vapor App Instance manifest: {error}")
    })?;
    let manifest: toml::Value = toml::from_str(&source)
        .map_err(|error| format!("standalone App.vapor.toml is invalid: {error}"))?;
    let root_manifest = manifest
        .get("root")
        .and_then(toml::Value::as_table)
        .ok_or_else(|| "standalone App.vapor.toml does not declare [root]".to_owned())?;
    if root_manifest.get("name").and_then(toml::Value::as_str) != Some("vapor-client")
        || root_manifest
            .get("organization")
            .and_then(toml::Value::as_str)
            != Some("ghf-studios")
        || root_manifest.contains_key("steam")
        || manifest.get("content").is_some()
    {
        return Err(
            "standalone App.vapor.toml must identify Vapor and must not contain Steam or game content metadata"
                .to_owned(),
        );
    }
    Ok(())
}

fn safe_archive_path(path: &Path) -> Result<Option<PathBuf>, String> {
    let text = path
        .to_str()
        .ok_or_else(|| "release archive contains a non-UTF-8 path".to_owned())?;
    if text.is_empty()
        || text.contains('\\')
        || text.starts_with('/')
        || text.as_bytes().get(1) == Some(&b':')
    {
        return Err("release archive contains an absolute or non-portable path".to_owned());
    }
    let mut relative = PathBuf::new();
    for part in text.split('/') {
        match part {
            "" | "." => {}
            ".." => return Err("release archive contains a parent-directory path".to_owned()),
            value if value.ends_with('.') || value.ends_with(' ') || value.contains(':') => {
                return Err("release archive contains a non-portable Windows path".to_owned());
            }
            value => relative.push(value),
        }
    }
    if relative.as_os_str().is_empty() {
        Ok(None)
    } else {
        Ok(Some(relative))
    }
}

fn contains_game_payload(path: &Path) -> bool {
    let components = path
        .components()
        .map(|component| component.as_os_str().to_string_lossy().to_lowercase())
        .collect::<Vec<_>>();
    components.iter().any(|part| {
        matches!(
            part.as_str(),
            "madmax" | "mad max" | "madmaxmodding" | "steamapps"
        )
    }) || (components.first().is_some_and(|part| part == "content")
        && components
            .get(1)
            .is_some_and(|part| matches!(part.as_str(), "default" | "installed" | "packages")))
        || matches!(
            path.file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .to_lowercase()
                .as_str(),
            "madmax.exe" | "madmax_dx11.exe" | "madmaxmodding.asi"
        )
}

fn ensure_product_root(layout: &StandaloneProductLayout) -> Result<(), String> {
    let root = layout.root();
    let parent = root
        .parent()
        .ok_or_else(|| "Vapor product path has no parent".to_owned())?;
    let vapor_root = parent
        .parent()
        .ok_or_else(|| "Vapor User Data path has no parent".to_owned())?;
    fs::create_dir_all(vapor_root).map_err(|error| {
        format!(
            "could not create Vapor User Data directory {}: {error}",
            vapor_root.display()
        )
    })?;
    let metadata = fs::symlink_metadata(vapor_root).map_err(|error| {
        format!(
            "could not inspect Vapor User Data directory {}: {error}",
            vapor_root.display()
        )
    })?;
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Err(format!(
            "Vapor User Data path is not a real directory: {}",
            vapor_root.display()
        ));
    }
    create_managed_directory(parent, "Vapor apps")?;
    create_managed_directory(root, "Vapor product root")
}

fn create_managed_directory(path: &Path, label: &str) -> Result<(), String> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_dir() => Err(format!(
            "{label} path is not a real directory: {}",
            path.display()
        )),
        Ok(_) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            fs::create_dir(path)
                .or_else(|error| {
                    if error.kind() == io::ErrorKind::AlreadyExists {
                        Ok(())
                    } else {
                        Err(error)
                    }
                })
                .map_err(|error| {
                    format!(
                        "could not create {label} directory {}: {error}",
                        path.display()
                    )
                })?;
            let metadata = fs::symlink_metadata(path).map_err(|error| {
                format!(
                    "could not inspect {label} directory {}: {error}",
                    path.display()
                )
            })?;
            if metadata.file_type().is_symlink() || !metadata.is_dir() {
                Err(format!(
                    "{label} path is not a real directory: {}",
                    path.display()
                ))
            } else {
                Ok(())
            }
        }
        Err(error) => Err(format!(
            "could not inspect {label} path {}: {error}",
            path.display()
        )),
    }
}

/// Remove the owned staging parent only when it has no active or partial
/// transaction directories. A concurrent installer may keep using it.
fn remove_empty_staging_directory(path: &Path) -> Result<(), String> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_dir() => {
            return Err(format!(
                "Vapor staging path is not a real directory: {}",
                path.display()
            ));
        }
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => {
            return Err(format!(
                "could not inspect Vapor staging directory: {error}"
            ));
        }
    }

    let mut entries = fs::read_dir(path)
        .map_err(|error| format!("could not inspect Vapor staging directory: {error}"))?;
    if entries.next().is_some() {
        return Ok(());
    }
    match fs::remove_dir(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => {
            // Another install may have started after the empty check. Preserve
            // the shared parent if that operation created a child meanwhile.
            match fs::read_dir(path) {
                Ok(mut entries) => {
                    if entries.next().is_some() {
                        Ok(())
                    } else {
                        Err(format!(
                            "could not remove empty Vapor staging directory: {error}"
                        ))
                    }
                }
                Err(inspect) if inspect.kind() == io::ErrorKind::NotFound => Ok(()),
                Err(inspect) => Err(format!(
                    "could not remove empty Vapor staging directory: {error}; could not recheck it: {inspect}"
                )),
            }
        }
    }
}

fn target_triple() -> Result<&'static str, String> {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("windows", "x86_64") => Ok("x86_64-pc-windows-gnullvm"),
        ("linux", "x86_64") => Ok("x86_64-unknown-linux-gnu"),
        _ => Err("standalone Vapor is not released for this OS and architecture".to_owned()),
    }
}

fn safe_segment(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 100
        && value.as_bytes()[0].is_ascii_alphanumeric()
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'+'))
}

struct StageDirectory {
    path: PathBuf,
}

impl StageDirectory {
    fn create(layout: &StandaloneProductLayout, version: &str) -> Result<Self, String> {
        let parent =
            vapor_product_layout::VaporRootLayout::from_root(layout.root().to_path_buf()).staging();
        match fs::symlink_metadata(&parent) {
            Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_dir() => {
                return Err(format!(
                    "Vapor staging path is not a real directory: {}",
                    parent.display()
                ));
            }
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                create_managed_directory(&parent, "Vapor staging")?;
            }
            Err(error) => {
                return Err(format!(
                    "could not inspect Vapor staging directory: {error}"
                ));
            }
        }
        for _ in 0..32 {
            let sequence = NEXT_STAGE.fetch_add(1, Ordering::Relaxed);
            let path = parent.join(format!("{version}.{}.{}", std::process::id(), sequence));
            match fs::create_dir(&path) {
                Ok(()) => return Ok(Self { path }),
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(error) => {
                    return Err(format!(
                        "could not create release staging directory: {error}"
                    ));
                }
            }
        }
        Err("could not allocate a unique release staging directory".to_owned())
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for StageDirectory {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
        if let Some(parent) = self.path.parent() {
            let _ = remove_empty_staging_directory(parent);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        StandaloneMaintenanceAction, absolute_bundle_path, activate_installed_version_at,
        active_entrypoint_at, active_version_at, installed_versions_at, maintenance_root,
        managed_release_bin_for_executable, powershell_literal,
        register_root_for_external_launchers_at, repair_bundle_at, select_existing_root_for_home,
        uninstall_app_at, verify_local_bundle, windows_maintenance_script,
        windows_path_entry_was_added,
    };
    use semver::Version;
    use std::fs;
    use std::path::Path;

    #[test]
    fn windows_path_ownership_is_recorded_only_when_installer_added_the_entry() {
        assert!(windows_path_entry_was_added("added\r\n"));
        assert!(!windows_path_entry_was_added("existing\r\n"));
        assert!(!windows_path_entry_was_added(
            "warning: added elsewhere\r\n"
        ));
    }

    #[test]
    fn setup_registers_the_selected_root_for_launchers_outside_that_root() {
        let parent = std::env::temp_dir().join(format!(
            "vapor-launch-root-registration-test-{}-{}",
            std::process::id(),
            NEXT_TEST_ROOT.fetch_add(1, Ordering::Relaxed)
        ));
        let home = parent.join("home");
        let root = parent.join("external-drive/Vapor");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&root).unwrap();
        fs::write(
            home.join(".profile"),
            "# preserve this line\n# >>> Vapor managed PATH >>>\nexport VAPOR_HOME='/old/root/release'\nexport PATH=\"$VAPOR_HOME/bin:$PATH\"\n# <<< Vapor managed PATH <<<\n",
        )
        .unwrap();
        fs::write(
            home.join(".bash_profile"),
            "# preserve login setup\n# >>> Vapor managed PATH >>>\nexport VAPOR_HOME='/old/root/release'\n# <<< Vapor managed PATH <<<\n",
        )
        .unwrap();
        fs::write(
            root.join(vapor_product_layout::VAPOR_ROOT_MARKER_FILE_NAME),
            vapor_product_layout::VAPOR_ROOT_MARKER_CONTENT,
        )
        .unwrap();

        register_root_for_external_launchers_at(&home, &root).unwrap();
        assert_eq!(
            vapor_product_layout::read_registered_vapor_root_at(&home),
            Some(root.clone())
        );

        #[cfg(target_os = "linux")]
        {
            let launcher = fs::read_to_string(home.join(".local/bin/vapor")).unwrap();
            let profile = fs::read_to_string(home.join(".profile")).unwrap();
            assert!(launcher.contains("$HOME/.vapor-root"));
            assert!(profile.contains("# preserve this line"));
            assert!(profile.contains("$HOME/.local/bin"));
            assert!(!profile.contains("/old/root/release"));
            let bash_profile = fs::read_to_string(home.join(".bash_profile")).unwrap();
            assert!(bash_profile.contains("# preserve login setup"));
            assert!(bash_profile.contains("$HOME/.local/bin"));
            assert!(!bash_profile.contains("/old/root/release"));
        }

        fs::remove_dir_all(parent).unwrap();
    }

    #[test]
    fn selecting_a_moved_root_validates_it_then_refreshes_only_the_locator() {
        let parent = std::env::temp_dir().join(format!(
            "vapor-reselect-root-test-{}-{}",
            std::process::id(),
            NEXT_TEST_ROOT.fetch_add(1, Ordering::Relaxed)
        ));
        let home = parent.join("home");
        let previous = parent.join("old-drive/Vapor");
        let selected = parent.join("new-drive/Big Fat Storage/Vapor");
        fs::create_dir_all(&home).unwrap();
        create_installed_root(&previous);
        create_installed_root(&selected);
        register_root_for_external_launchers_at(&home, &previous).unwrap();

        let report = select_existing_root_for_home(&selected, &home).unwrap();

        assert_eq!(report.root, fs::canonicalize(&selected).unwrap());
        assert_eq!(report.version, "0.5.0-pre-alpha-0.1.6");
        assert_eq!(
            vapor_product_layout::read_registered_vapor_root_at(&home),
            Some(fs::canonicalize(&selected).unwrap())
        );
        assert!(previous.join("Vapor-Root.toml").is_file());
        assert!(selected.join("Vapor-Root.toml").is_file());

        fs::remove_dir_all(parent).unwrap();
    }

    #[test]
    fn selecting_an_unmarked_root_preserves_the_existing_locator() {
        let parent = std::env::temp_dir().join(format!(
            "vapor-reselect-invalid-root-test-{}-{}",
            std::process::id(),
            NEXT_TEST_ROOT.fetch_add(1, Ordering::Relaxed)
        ));
        let home = parent.join("home");
        let previous = parent.join("existing/Vapor");
        let unrelated = parent.join("unrelated");
        let incomplete = parent.join("incomplete/Vapor");
        fs::create_dir_all(&home).unwrap();
        create_installed_root(&previous);
        fs::create_dir_all(&unrelated).unwrap();
        fs::write(unrelated.join("keep.txt"), "preserve me").unwrap();
        fs::create_dir_all(&incomplete).unwrap();
        fs::write(
            incomplete.join(vapor_product_layout::VAPOR_ROOT_MARKER_FILE_NAME),
            vapor_product_layout::VAPOR_ROOT_MARKER_CONTENT,
        )
        .unwrap();
        register_root_for_external_launchers_at(&home, &previous).unwrap();

        assert!(select_existing_root_for_home(&unrelated, &home).is_err());
        assert!(select_existing_root_for_home(&incomplete, &home).is_err());

        assert_eq!(
            vapor_product_layout::read_registered_vapor_root_at(&home),
            Some(fs::canonicalize(&previous).unwrap())
        );
        assert_eq!(
            fs::read_to_string(unrelated.join("keep.txt")).unwrap(),
            "preserve me"
        );

        fs::remove_dir_all(parent).unwrap();
    }

    #[test]
    fn maintenance_and_release_inspection_reject_unmarked_roots_without_touching_them() {
        let parent = std::env::temp_dir().join(format!(
            "vapor-unmarked-maintenance-root-test-{}-{}",
            std::process::id(),
            NEXT_TEST_ROOT.fetch_add(1, Ordering::Relaxed)
        ));
        let root = parent.join("unrelated folder");
        let releases = root.join("apps/vapor/releases");
        fs::create_dir_all(&releases).unwrap();
        let sentinel = releases.join("keep.txt");
        fs::write(&sentinel, "unrelated data").unwrap();

        let expected = "not a marked Vapor root";
        assert!(
            repair_bundle_at(Path::new("missing-bundle"), &root)
                .unwrap_err()
                .contains(expected)
        );
        assert!(uninstall_app_at(&root).unwrap_err().contains(expected));
        assert!(installed_versions_at(&root).unwrap_err().contains(expected));
        assert!(active_version_at(&root).unwrap_err().contains(expected));
        assert!(active_entrypoint_at(&root).unwrap_err().contains(expected));
        assert!(
            activate_installed_version_at(&root, "0.5.0-pre-alpha-0.1.0")
                .unwrap_err()
                .contains(expected)
        );

        assert!(
            !root
                .join(vapor_product_layout::VAPOR_ROOT_MARKER_FILE_NAME)
                .exists()
        );
        assert_eq!(fs::read_to_string(sentinel).unwrap(), "unrelated data");

        fs::remove_dir_all(parent).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn explicit_maintenance_root_rejects_a_symlink_to_a_marked_root() {
        let parent = std::env::temp_dir().join(format!(
            "vapor-symlink-maintenance-root-test-{}-{}",
            std::process::id(),
            NEXT_TEST_ROOT.fetch_add(1, Ordering::Relaxed)
        ));
        let real_root = parent.join("real-root");
        let link = parent.join("selected-root");
        fs::create_dir_all(&real_root).unwrap();
        fs::write(
            real_root.join(vapor_product_layout::VAPOR_ROOT_MARKER_FILE_NAME),
            vapor_product_layout::VAPOR_ROOT_MARKER_CONTENT,
        )
        .unwrap();
        std::os::unix::fs::symlink(&real_root, &link).unwrap();

        assert!(
            installed_versions_at(&link)
                .unwrap_err()
                .contains("not a marked Vapor root")
        );

        fs::remove_dir_all(parent).unwrap();
    }

    fn create_installed_root(root: &Path) {
        let root = root.to_path_buf();
        fs::create_dir_all(&root).unwrap();
        fs::write(
            root.join(vapor_product_layout::VAPOR_ROOT_MARKER_FILE_NAME),
            vapor_product_layout::VAPOR_ROOT_MARKER_CONTENT,
        )
        .unwrap();
        let products = vapor_product_layout::StandaloneProductLayout::from_vapor_root(root);
        let version = "0.5.0-pre-alpha-0.1.6";
        let release = products.release_root(version).unwrap();
        let entrypoint = products.entrypoint_path(version).unwrap();
        fs::create_dir_all(entrypoint.parent().unwrap()).unwrap();
        fs::write(entrypoint, b"entrypoint fixture").unwrap();
        fs::write(
            release.join("Vapor-Home.toml"),
            "schema = 1\n\n[vapor]\nid = \"ghf-studios/vapor\"\n",
        )
        .unwrap();
        fs::write(products.active_version_path(), format!("{version}\n")).unwrap();
    }

    #[test]
    fn maintenance_uses_the_explicit_root_instead_of_ambient_discovery() {
        let parent = std::env::temp_dir().join(format!(
            "vapor-maintenance-root-test-{}-{}",
            std::process::id(),
            NEXT_TEST_ROOT.fetch_add(1, Ordering::Relaxed)
        ));
        let selected = parent.join("selected-root");
        fs::create_dir_all(&selected).expect("create explicit root");

        let resolved = maintenance_root(Some(&selected)).expect("resolve explicit root");

        assert_eq!(
            resolved,
            fs::canonicalize(&selected).expect("canonicalize root")
        );
        fs::remove_dir_all(parent).expect("remove fixture");
    }

    #[test]
    fn identifies_only_executables_inside_a_managed_release() {
        let root = std::env::temp_dir().join(format!(
            "vapor-release-owner-test-{}-{}",
            std::process::id(),
            NEXT_TEST_ROOT.fetch_add(1, Ordering::Relaxed)
        ));
        let releases = root.join("apps/vapor/releases");
        let bin = releases.join("0.5.0-pre-alpha-0.1.2/bin/x86_64-test");
        let executable = bin.join(format!("vapor-installer{}", std::env::consts::EXE_SUFFIX));
        fs::create_dir_all(&bin).expect("create managed release fixture");
        fs::write(&executable, b"fixture").expect("write executable fixture");

        let managed = managed_release_bin_for_executable(&releases, &executable)
            .expect("inspect executable")
            .expect("recognize managed release");
        assert_eq!(managed, fs::canonicalize(&bin).expect("canonicalize bin"));

        let external = root.join(format!("vapor-setup{}", std::env::consts::EXE_SUFFIX));
        fs::write(&external, b"fixture").expect("write external executable fixture");
        assert!(
            managed_release_bin_for_executable(&releases, &external)
                .expect("inspect external executable")
                .is_none()
        );

        fs::remove_dir_all(root).expect("remove fixture");
    }

    #[test]
    fn detached_windows_worker_waits_for_the_parent_and_uses_persistent_roots() {
        let script = windows_maintenance_script(
            42,
            Path::new("C:\\Temp\\vapor\\vapor-setup.exe"),
            StandaloneMaintenanceAction::Uninstall,
            Path::new("C:\\Temp\\vapor\\worker-ready"),
            Path::new("C:\\Temp\\vapor"),
            Path::new("D:\\Vapor\\logs\\maintenance.log"),
            Path::new("D:\\Vapor"),
            None,
        );

        assert!(script.contains("[Diagnostics.Process]::GetProcessById($parentId)"));
        assert!(script.contains("$parent.WaitForExit()"));
        assert!(script.contains("$arguments = @($operation, '--handoff-worker')"));
        assert!(script.contains("$arguments += '--confirm'"));
        assert!(script.contains("$env:VAPOR_HOME = $null"));
        assert!(script.contains("$env:VAPOR_ROOT = 'D:\\Vapor'"));
        assert!(script.contains("[Text.UTF8Encoding]::new($false)"));
        assert!(script.contains("Remove-Item -LiteralPath $stage"));
    }

    #[test]
    fn detached_windows_repair_worker_receives_the_selected_signed_bundle() {
        let script = windows_maintenance_script(
            42,
            Path::new("C:\\Temp\\vapor\\vapor-setup.exe"),
            StandaloneMaintenanceAction::Repair,
            Path::new("C:\\Temp\\vapor\\worker-ready"),
            Path::new("C:\\Temp\\vapor"),
            Path::new("C:\\Temp\\vapor\\maintenance.log"),
            Path::new("D:\\Vapor"),
            Some(Path::new("C:\\Temp\\release's bundle")),
        );

        assert!(script.contains("$arguments = @($operation, '--handoff-worker')"));
        assert!(script.contains("$arguments += @('--bundle', $bundle)"));
        assert!(script.contains("$bundle = 'C:\\Temp\\release''s bundle'"));
    }

    #[test]
    fn relative_repair_bundle_is_resolved_before_the_worker_changes_directory() {
        let bundle = Path::new("release-bundle");
        let resolved = absolute_bundle_path(Some(bundle))
            .expect("resolve relative bundle")
            .expect("selected bundle");

        assert!(resolved.is_absolute());
        assert_eq!(resolved, std::env::current_dir().unwrap().join(bundle));
    }

    #[test]
    fn local_bundle_rejects_non_directories_before_creating_install_state() {
        let root = std::env::temp_dir().join(format!(
            "vapor-release-bundle-test-{}-{}",
            std::process::id(),
            NEXT_TEST_ROOT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&root).expect("create bundle fixture");
        let archive = root.join("not-a-bundle.tar.gz");
        fs::write(&archive, b"fixture").expect("write non-bundle file");

        let result =
            verify_local_bundle(&archive, "stable", "linux-x86_64", &Version::new(0, 5, 0));

        assert!(result.unwrap_err().contains("must be a real directory"));
        assert_eq!(fs::read_dir(&root).expect("inspect fixture").count(), 1);
        fs::remove_dir_all(root).expect("remove fixture");
    }

    #[test]
    fn local_bundle_rejects_missing_signed_metadata() {
        let root = std::env::temp_dir().join(format!(
            "vapor-release-bundle-test-{}-{}",
            std::process::id(),
            NEXT_TEST_ROOT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&root).expect("create empty bundle fixture");

        let result = verify_local_bundle(&root, "stable", "linux-x86_64", &Version::new(0, 5, 0));

        assert!(result.unwrap_err().contains("manifest.json"));
        assert_eq!(fs::read_dir(&root).expect("inspect fixture").count(), 0);
        fs::remove_dir_all(root).expect("remove fixture");
    }

    #[test]
    fn powershell_path_literals_escape_single_quotes() {
        assert_eq!(
            powershell_literal("C:\\Users\\Leslie's Vapor"),
            "'C:\\Users\\Leslie''s Vapor'"
        );
    }

    static NEXT_TEST_ROOT: AtomicU64 = AtomicU64::new(0);
    use std::sync::atomic::{AtomicU64, Ordering};
}
