//! Small in-process bridge from `vapor-installer` to Vapor's tool layer.
//!
//! The shipped binary cannot assume Rust, Cargo, Git, or SteamCMD already exist
//! on a tester machine, so the Installer compiles the shared tool
//! implementation and dispatches to it directly.

#[path = "../../../../resources/vapor/tools/_shared/vapor_tools.rs"]
mod vapor_tools;

use std::path::Path;

#[derive(Debug, Clone, Copy)]
pub(crate) enum ToolScript {
    Status,
    TeardownPlayer,
    SetupDevelopment,
    TeardownDevelopment,
    PostInstall,
    PreUninstall,
}

impl ToolScript {
    fn label(self) -> &'static str {
        match self {
            Self::Status => "app-root status",
            Self::TeardownPlayer => "player teardown",
            Self::SetupDevelopment => "development setup",
            Self::TeardownDevelopment => "development teardown",
            Self::PostInstall => "post-install anchor",
            Self::PreUninstall => "pre-uninstall cleanup",
        }
    }
}

pub(crate) fn run(
    script: ToolScript,
    app_root: Option<&Path>,
    _extra_args: &[String],
    _quiet: bool,
) -> Result<(), String> {
    match script {
        ToolScript::Status => vapor_tools::status_main(),
        ToolScript::TeardownPlayer => vapor_tools::teardown_player_main(),
        ToolScript::SetupDevelopment => {
            let installation = match app_root {
                Some(root) => vapor_core::VaporInstallation::from_explicit_root(root.to_path_buf()),
                None => vapor_core::VaporInstallation::discover(),
            }
            .map_err(|error| error.to_string())?;
            setup_development_for_with_progress(&installation.root, |_| {})
        }
        ToolScript::TeardownDevelopment => vapor_tools::teardown_development_main(),
        ToolScript::PostInstall => vapor_tools::post_install_main(),
        ToolScript::PreUninstall => vapor_tools::pre_uninstall_main(),
    }
}

pub(crate) fn install(app_root: Option<&Path>, quiet: bool) -> Result<(), String> {
    let installation = match app_root {
        Some(root) => vapor_core::VaporInstallation::from_explicit_root(root.to_path_buf()),
        None => vapor_core::VaporInstallation::discover(),
    }
    .map_err(|error| error.to_string())?;
    let report =
        vapor_core::install_installation_for(&installation).map_err(|error| error.to_string())?;
    if !quiet {
        println!("Vapor installed for this user");
        println!("  Home: {}", report.installation_root.display());
        println!("  Superworkspace: {}", report.superworkspace_root.display());
        for item in report.integration {
            println!("  {item}");
        }
    }
    vapor_tools::setup_player_for(&installation.root)
}

pub(crate) fn uninstall(app_root: Option<&Path>, quiet: bool) -> Result<(), String> {
    let installation = match app_root {
        Some(root) => vapor_core::VaporInstallation::from_explicit_root(root.to_path_buf()),
        None => vapor_core::VaporInstallation::discover(),
    }
    .map_err(|error| error.to_string())?;
    let report = vapor_core::uninstall_installation_for(
        &installation,
        vapor_core::UninstallOptions::default(),
    )
    .map_err(|error| error.to_string())?;
    if !quiet {
        println!("Vapor was uninstalled from this user account");
        println!("  Home preserved: {}", report.installation_root.display());
        println!("  User data preserved: {}", report.user_data_root.display());
        for item in report.integration {
            println!("  {item}");
        }
    }
    Ok(())
}

pub(crate) fn run_ide_workflow() -> Result<(), String> {
    vapor_tools::ide_run_main()
}

pub(crate) fn install_managed_toolchain() -> Result<(), String> {
    let mut toolchain = vapor_core::BuildToolchain::discover().map_err(|error| error.to_string())?;
    let repair = toolchain.reconcile().map_err(|error| error.to_string())?;
    if !repair.status.is_ready() {
        return Err(
            "Vapor build toolchain setup completed without all declared targets being ready"
                .to_owned(),
        );
    }
    if repair.changed() {
        println!("Vapor-managed build toolchain was installed or repaired.");
    } else {
        println!("Vapor-managed build toolchain is already ready.");
    }
    Ok(())
}

pub(crate) fn patch_rustrover() -> Result<(), String> {
    vapor_tools::patch_rustrover_main()
}

pub(crate) fn setup_player_for(app_root: &Path) -> Result<(), String> {
    vapor_tools::setup_player_for(app_root)
}

pub(crate) fn setup_development_for_with_progress(
    app_root: &Path,
    mut report_progress: impl FnMut(&str),
) -> Result<(), String> {
    let installation = vapor_core::VaporInstallation::from_explicit_root(app_root.to_path_buf())
        .map_err(|error| error.to_string())?;
    report_progress("Preparing Player prerequisites");
    vapor_tools::setup_player_for(&installation.root)?;
    report_progress("Reconciling the Vapor Developer environment");
    let repair = reconcile_developer_environment(&installation)?;
    report_progress("Vapor Developer environment ready");
    if repair.changed() {
        println!("Vapor Developer environment was installed or repaired.");
    } else {
        println!("Vapor Developer environment is already ready.");
    }
    Ok(())
}

fn reconcile_developer_environment(
    installation: &vapor_core::VaporInstallation,
) -> Result<vapor_core::DeveloperEnvironmentRepair, String> {
    let mut environment =
        vapor_core::DeveloperEnvironment::discover_for_installation(installation)
            .map_err(|error| error.to_string())?;
    environment
        .reconcile()
        .map_err(|error| error.to_string())
}

pub(crate) fn teardown_development_for(app_root: &Path) -> Result<(), String> {
    vapor_tools::teardown_development_for(app_root)
}

pub(crate) fn create_superworkspace(root: &Path, app_root: Option<&Path>) -> Result<(), String> {
    vapor_tools::create_superworkspace_at(root, app_root)
}

pub(crate) fn source_status(
    super_workspace: Option<&Path>,
    app_root: Option<&Path>,
) -> Result<(), String> {
    vapor_tools::source_status_at(super_workspace, app_root)
}

pub(crate) fn clone_source(
    super_workspace: Option<&Path>,
    app_root: Option<&Path>,
    source_name: &str,
    revision: Option<&str>,
) -> Result<(), String> {
    vapor_tools::clone_source_into_superworkspace(super_workspace, app_root, source_name, revision)
}

pub(crate) fn print_dry_run(script: ToolScript, app_root: Option<&Path>, extra_args: &[String]) {
    let mut parts = vec![script.label().to_owned()];
    if let Some(app_root) = app_root {
        parts.push(format!("Vapor-home={}", shell_quote_path(app_root)));
    }
    parts.extend(extra_args.iter().map(|arg| shell_quote(arg)));
    println!("dry-run: would run precompiled Vapor maintenance operation");
    println!("  {}", parts.join(" "));
}

pub(crate) fn shell_quote(value: &str) -> String {
    let safe = !value.is_empty()
        && value.bytes().all(|byte| {
            matches!(
                byte,
                b'a'..=b'z'
                    | b'A'..=b'Z'
                    | b'0'..=b'9'
                    | b'_'
                    | b'@'
                    | b'%'
                    | b'+'
                    | b'='
                    | b':'
                    | b','
                    | b'.'
                    | b'/'
                    | b'-'
            )
        });
    if safe {
        value.to_owned()
    } else {
        format!("'{}'", value.replace('\'', "'\\''"))
    }
}

fn shell_quote_path(path: &Path) -> String {
    shell_quote(&path.display().to_string())
}
