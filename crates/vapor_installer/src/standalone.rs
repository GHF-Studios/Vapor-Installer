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
use vapor_product_layout::{StandaloneProductLayout, current_platform_id};

const MAX_MANIFEST_BYTES: u64 = 64 * 1024;
const MAX_SIGNATURE_BYTES: u64 = 128;
const MAX_ARCHIVE_ENTRIES: usize = 100_000;
const MAX_UNPACKED_BYTES: u64 = 8 * 1024 * 1024 * 1024;
static NEXT_STAGE: AtomicU64 = AtomicU64::new(0);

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

/// Install the latest signed release for this platform and activate it.
pub fn install_latest(channel: &str) -> Result<InstallReport, String> {
    install_latest_inner(channel, false, None)
}

/// Install an authenticated stable release from a local immutable bundle.
pub fn install_bundle(bundle: &Path) -> Result<InstallReport, String> {
    install_latest_inner("stable", false, Some(bundle))
}

pub fn repair_latest() -> Result<InstallReport, String> {
    ensure_maintenance_is_outside_release()?;
    install_latest_inner("stable", true, None)
}

/// Repair from the exact authenticated stable bundle selected by the caller.
pub fn repair_bundle(bundle: &Path) -> Result<InstallReport, String> {
    ensure_maintenance_is_outside_release()?;
    install_latest_inner("stable", true, Some(bundle))
}

fn install_latest_inner(
    channel: &str,
    force_repair: bool,
    local_bundle: Option<&Path>,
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

    let layout = StandaloneProductLayout::discover()
        .ok_or_else(|| "could not determine Vapor's canonical user-data location".to_owned())?;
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
    let layout = StandaloneProductLayout::discover()
        .ok_or_else(|| "could not determine Vapor's canonical user-data location".to_owned())?;
    let _ = layout.active_version().map_err(|error| error.to_string())?;
    let root = layout.root();
    match fs::symlink_metadata(root) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            vapor_core::remove_standalone_machine_integration()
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
    let staging = layout.root().join("staging");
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
    vapor_core::remove_standalone_machine_integration()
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
) -> Result<Option<PathBuf>, String> {
    #[cfg(windows)]
    {
        schedule_windows_maintenance_handoff(action, bundle)
    }
    #[cfg(not(windows))]
    {
        let _ = action;
        let _ = bundle;
        Ok(None)
    }
}

fn ensure_maintenance_is_outside_release() -> Result<(), String> {
    #[cfg(windows)]
    {
        let layout = StandaloneProductLayout::discover()
            .ok_or_else(|| "could not determine Vapor's canonical user-data location".to_owned())?;
        let executable = std::env::current_exe()
            .map_err(|error| format!("could not identify the running Vapor executable: {error}"))?;
        if managed_release_bin_for_executable(&layout.releases_root(), &executable)?.is_some() {
            return Err(
                "Vapor repair and removal must run from outside the installed release; use the detached setup handoff".to_owned(),
            );
        }
    }
    Ok(())
}

#[cfg(windows)]
fn schedule_windows_maintenance_handoff(
    action: StandaloneMaintenanceAction,
    bundle: Option<&Path>,
) -> Result<Option<PathBuf>, String> {
    use std::os::windows::process::CommandExt;

    let bundle = absolute_bundle_path(bundle)?;
    let user_data_root = vapor_product_layout::user_data_root()
        .ok_or_else(|| "could not determine Vapor's canonical user-data location".to_owned())?;
    let layout = StandaloneProductLayout::from_user_data_root(user_data_root.clone());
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
    let logs = user_data_root.join("logs");
    let user_data_metadata = fs::symlink_metadata(&user_data_root)
        .map_err(|error| format!("could not inspect Vapor User Data: {error}"))?;
    if user_data_metadata.file_type().is_symlink() || !user_data_metadata.is_dir() {
        return Err("Vapor User Data is not a real directory".to_owned());
    }
    create_managed_directory(&logs, "Vapor maintenance logs")?;
    let handoff_root = user_data_root.join("tmp");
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
            &user_data_root,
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
    user_data_root: &Path,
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
    $env:VAPOR_USER_DATA_ROOT = {user_data_root}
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
        user_data_root = powershell_literal(&user_data_root.to_string_lossy()),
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
    let layout = StandaloneProductLayout::discover()
        .ok_or_else(|| "could not determine Vapor's canonical user-data location".to_owned())?;
    layout
        .installed_versions()
        .map_err(|error| error.to_string())
}

pub fn active_version() -> Result<Option<String>, String> {
    let layout = StandaloneProductLayout::discover()
        .ok_or_else(|| "could not determine Vapor's canonical user-data location".to_owned())?;
    layout.active_version().map_err(|error| error.to_string())
}

pub fn active_entrypoint() -> Result<PathBuf, String> {
    let layout = StandaloneProductLayout::discover()
        .ok_or_else(|| "could not determine Vapor's canonical user-data location".to_owned())?;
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
    let layout = StandaloneProductLayout::discover()
        .ok_or_else(|| "could not determine Vapor's canonical user-data location".to_owned())?;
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
    let user_data_root = parent
        .parent()
        .ok_or_else(|| "Vapor User Data path has no parent".to_owned())?;
    fs::create_dir_all(user_data_root).map_err(|error| {
        format!(
            "could not create Vapor User Data directory {}: {error}",
            user_data_root.display()
        )
    })?;
    let metadata = fs::symlink_metadata(user_data_root).map_err(|error| {
        format!(
            "could not inspect Vapor User Data directory {}: {error}",
            user_data_root.display()
        )
    })?;
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Err(format!(
            "Vapor User Data path is not a real directory: {}",
            user_data_root.display()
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
        let parent = layout.root().join("staging");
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
        StandaloneMaintenanceAction, absolute_bundle_path, managed_release_bin_for_executable,
        powershell_literal, verify_local_bundle, windows_maintenance_script,
    };
    use semver::Version;
    use std::fs;
    use std::path::Path;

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
            Path::new("C:\\Users\\test\\Vapor\\user-data\\logs\\maintenance.log"),
            Path::new("C:\\Users\\test\\Vapor\\user-data"),
            None,
        );

        assert!(script.contains("[Diagnostics.Process]::GetProcessById($parentId)"));
        assert!(script.contains("$parent.WaitForExit()"));
        assert!(script.contains("$arguments = @($operation, '--handoff-worker')"));
        assert!(script.contains("$arguments += '--confirm'"));
        assert!(script.contains("$env:VAPOR_HOME = $null"));
        assert!(script.contains("$env:VAPOR_USER_DATA_ROOT = 'C:\\Users\\test\\Vapor\\user-data'"));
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
            Path::new("C:\\Users\\test\\Vapor\\user-data"),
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
