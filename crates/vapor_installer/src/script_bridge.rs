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
    SetupDevelopment,
    TeardownDevelopment,
    PostInstall,
    PreUninstall,
}

impl ToolScript {
    fn label(self) -> &'static str {
        match self {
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
        ToolScript::SetupDevelopment => {
            let installation = match app_root {
                Some(root) => vapor_core::VaporInstallation::from_explicit_root(root.to_path_buf()),
                None => vapor_core::VaporInstallation::discover(),
            }
            .map_err(|error| error.to_string())?;
            setup_development_for_with_progress(&installation.root, |_| {})
        }
        ToolScript::TeardownDevelopment => {
            let installation = match app_root {
                Some(root) => vapor_core::VaporInstallation::from_explicit_root(root.to_path_buf()),
                None => vapor_core::VaporInstallation::discover(),
            }
            .map_err(|error| error.to_string())?;
            teardown_development_for_installation(&installation)
        }
        ToolScript::PostInstall => vapor_tools::post_install_main(),
        ToolScript::PreUninstall => vapor_tools::pre_uninstall_main(),
    }
}

/// Show the canonical setup inventory rather than the legacy app-root tool
/// checklist. The selected installation determines the Vapor root and all managed
/// provider roots, so this stays truthful for standalone releases as well as
/// older app-root installations.
pub(crate) fn developer_status(app_root: Option<&Path>, quiet: bool) -> Result<(), String> {
    let installation = match app_root {
        Some(root) => vapor_core::VaporInstallation::from_explicit_root(root.to_path_buf()),
        None => vapor_core::VaporInstallation::discover(),
    }
    .map_err(|error| error.to_string())?;
    if quiet {
        return Ok(());
    }
    println!(
        "{}",
        crate::developer_setup_status_for_installation(&installation)?
    );
    Ok(())
}

pub(crate) fn run_ide_workflow() -> Result<(), String> {
    vapor_tools::ide_run_main()
}

pub(crate) fn install_managed_toolchain() -> Result<(), String> {
    let mut toolchain =
        vapor_core::BuildToolchain::discover().map_err(|error| error.to_string())?;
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

pub(crate) fn patch_rustrover_for(
    super_workspace: Option<&Path>,
    app_root: Option<&Path>,
) -> Result<(), String> {
    let installation = match app_root {
        Some(root) => vapor_core::VaporInstallation::from_explicit_root(root.to_path_buf()),
        None => vapor_core::VaporInstallation::discover(),
    }
    .map_err(|error| error.to_string())?;
    let super_workspace = match super_workspace {
        Some(root) => root.to_path_buf(),
        None => installation
            .superworkspace_root()
            .map_err(|error| error.to_string())?,
    };
    let toolchain = vapor_core::ManagedToolchain::discover_for_installation(&installation)
        .map_err(|error| error.to_string())?;
    if !toolchain.is_installed() {
        return Err(format!(
            "Vapor-managed Rust/Cargo is not ready at {}\nrun: vapor-installer setup developer install",
            toolchain.rustc_path.display()
        ));
    }
    let changed =
        vapor_core::reconcile_existing_development_environment_for(&installation, &super_workspace)
            .map_err(|error| error.to_string())?;
    println!(
        "RustRover is current for the Vapor Superworkspace at {} ({} file(s) updated).",
        super_workspace.display(),
        changed.len()
    );
    Ok(())
}

pub(crate) fn setup_player_for(app_root: &Path) -> Result<(), String> {
    vapor_tools::setup_player_for(app_root)
}

pub(crate) fn setup_development_for_with_progress(
    app_root: &Path,
    report_progress: impl FnMut(&str),
) -> Result<(), String> {
    let installation = vapor_core::VaporInstallation::from_explicit_root(app_root.to_path_buf())
        .map_err(|error| error.to_string())?;
    let changed = run_developer_setup_steps(
        report_progress,
        || vapor_tools::setup_player_for(&installation.root),
        || {
            vapor_core::ensure_developer_role(&installation)
                .map(|report| report.developer_environment_changed)
                .map_err(|error| error.to_string())
        },
        || {
            let superworkspace = installation
                .superworkspace_root()
                .map_err(|error| error.to_string())?;
            vapor_core::reconcile_existing_development_environment_for(
                &installation,
                &superworkspace,
            )
            .map(|changes| !changes.is_empty())
            .map_err(|error| error.to_string())
        },
    )?;
    if changed {
        println!("Vapor Developer environment was installed or repaired.");
    } else {
        println!("Vapor Developer environment is already ready.");
    }
    Ok(())
}

fn run_developer_setup_steps(
    mut report_progress: impl FnMut(&str),
    prepare_player: impl FnOnce() -> Result<(), String>,
    reconcile_developer: impl FnOnce() -> Result<bool, String>,
    configure_rustrover: impl FnOnce() -> Result<bool, String>,
) -> Result<bool, String> {
    report_progress("Preparing Player prerequisites");
    prepare_player()?;
    report_progress("Reconciling the Vapor Developer environment");
    let developer_changed = reconcile_developer()?;
    report_progress("Configuring RustRover for the Vapor Superworkspace");
    let rustrover_changed = configure_rustrover()?;
    report_progress("Vapor Developer environment ready");
    Ok(developer_changed || rustrover_changed)
}

pub(crate) fn teardown_development_for(app_root: &Path) -> Result<(), String> {
    let installation = vapor_core::VaporInstallation::from_explicit_root(app_root.to_path_buf())
        .map_err(|error| error.to_string())?;
    teardown_development_for_installation(&installation)
}

fn teardown_development_for_installation(
    installation: &vapor_core::VaporInstallation,
) -> Result<(), String> {
    vapor_core::ensure_player_role(installation).map_err(|error| error.to_string())?;
    vapor_tools::teardown_development_for(&installation.root)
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
    let installation = match app_root {
        Some(root) => vapor_core::VaporInstallation::from_explicit_root(root.to_path_buf()),
        None => vapor_core::VaporInstallation::discover(),
    }
    .map_err(|error| error.to_string())?;
    let super_workspace = match super_workspace {
        Some(root) => root.to_path_buf(),
        None => installation
            .superworkspace_root()
            .map_err(|error| error.to_string())?,
    };
    let developer_setup = vapor_core::installed_role(&installation)
        .map_err(|error| error.to_string())?
        .requires_developer_environment();
    vapor_tools::clone_source_into_superworkspace(
        Some(&super_workspace),
        Some(&installation.root),
        source_name,
        revision,
    )?;
    if developer_setup {
        let changed = vapor_core::reconcile_existing_development_environment_for(
            &installation,
            &super_workspace,
        )
        .map_err(|error| error.to_string())?;
        println!(
            "RustRover workspace settings reconciled ({} file(s) updated).",
            changed.len()
        );
    }
    Ok(())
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

#[cfg(test)]
mod developer_setup_order_tests {
    use super::run_developer_setup_steps;
    use std::cell::RefCell;

    #[test]
    fn player_prerequisites_precede_developer_reconciliation() {
        let events = RefCell::new(Vec::new());
        let changed = run_developer_setup_steps(
            |message| events.borrow_mut().push(format!("progress:{message}")),
            || {
                events.borrow_mut().push("player".to_owned());
                Ok(())
            },
            || {
                events.borrow_mut().push("developer".to_owned());
                Ok(true)
            },
            || {
                events.borrow_mut().push("rustrover".to_owned());
                Ok(true)
            },
        )
        .expect("setup should complete");

        assert!(changed);
        assert_eq!(
            *events.borrow(),
            [
                "progress:Preparing Player prerequisites",
                "player",
                "progress:Reconciling the Vapor Developer environment",
                "developer",
                "progress:Configuring RustRover for the Vapor Superworkspace",
                "rustrover",
                "progress:Vapor Developer environment ready",
            ]
        );
    }

    #[test]
    fn failed_player_prerequisites_stop_before_developer_reconciliation() {
        let events = RefCell::new(Vec::new());
        let result = run_developer_setup_steps(
            |_| {},
            || {
                events.borrow_mut().push("player".to_owned());
                Err("player setup failed".to_owned())
            },
            || {
                events.borrow_mut().push("developer".to_owned());
                Ok(false)
            },
            || {
                events.borrow_mut().push("rustrover".to_owned());
                Ok(false)
            },
        );

        assert_eq!(result, Err("player setup failed".to_owned()));
        assert_eq!(*events.borrow(), ["player"]);
    }

    #[test]
    fn failed_developer_setup_stops_before_rustrover_configuration() {
        let events = RefCell::new(Vec::new());
        let result = run_developer_setup_steps(
            |_| {},
            || Ok(()),
            || {
                events.borrow_mut().push("developer".to_owned());
                Err("developer setup failed".to_owned())
            },
            || {
                events.borrow_mut().push("rustrover".to_owned());
                Ok(false)
            },
        );

        assert_eq!(result, Err("developer setup failed".to_owned()));
        assert_eq!(*events.borrow(), ["developer"]);
    }
}
