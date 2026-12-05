//! Precompiled Vapor Vapor-home maintenance and workflow shim.
//!
//! Setup, maintenance, and IDE workflow launch behavior delegates into the
//! shared Vapor-home tool implementation in-process. That keeps bootstrap paths
//! usable before Vapor-managed Rust/Cargo and SteamCMD providers are ready;
//! Git itself is a host-installed Developer prerequisite.

pub mod app_release;
pub mod cli;
pub mod release;
mod script_bridge;
pub mod standalone;

use std::{path::Path, process::Command};

/// Render the single read-only Developer setup summary shared by the CLI and
/// Installer GUI. The Core inventory remains the source of truth for paths,
/// provider readiness, and source diagnostics.
pub fn developer_setup_status_for_installation(
    installation: &vapor_core::VaporInstallation,
) -> Result<String, String> {
    let inventory = vapor_core::inspect_developer_setup(installation)
        .map_err(|error| format!("could not inspect the Vapor Developer setup: {error}"))?;
    let mut lines = vec![
        "Vapor Developer setup".to_owned(),
        format!(
            "  App instance: {}",
            inventory.roots.app_instance_root.display()
        ),
        format!("  User Data: {}", inventory.roots.user_data.display()),
        format!("  Role: {}", inventory.role.role),
        "  Managed tools:".to_owned(),
    ];
    lines.extend(format_managed_tool_status(&inventory.managed_tools));
    if !inventory.diagnostics.is_empty() {
        lines.push("  Diagnostics:".to_owned());
        lines.extend(
            inventory
                .diagnostics
                .into_iter()
                .map(|diagnostic| format!("    - {diagnostic}")),
        );
    }
    Ok(lines.join("\n"))
}

fn format_managed_tool_status(tools: &[vapor_core::ManagedToolInventory]) -> Vec<String> {
    tools
        .iter()
        .map(|tool| {
            let readiness = match tool.installed {
                Some(true) => "ready",
                Some(false) => "missing",
                None => "unknown",
            };
            let mut line = format!("  {}: {readiness}", tool.provider);
            if let Some(version) = &tool.version {
                line.push_str(&format!(" ({version})"));
            }
            if let Some(path) = &tool.managed_path {
                line.push_str(&format!(" [{path}]"));
            }
            if let Some(detail) = &tool.detail {
                line.push_str(&format!(" — {detail}"));
            }
            line
        })
        .collect()
}

/// Establish machine integration and the Player receipt as one idempotent
/// installation operation. CLI and GUI use this same boundary.
pub fn prepare_player_installation(
    installation: &vapor_core::VaporInstallation,
) -> Result<vapor_core::InstallReport, String> {
    let report =
        vapor_core::install_installation_for(installation).map_err(|error| error.to_string())?;
    setup_player_for_app_root(&installation.root)?;
    Ok(report)
}

/// Repair one installation through the same Player preparation and Core
/// reconciliation path used by setup. Existing sources and Cargo build output
/// are outside this operation's ownership and remain untouched.
pub fn repair_installation_for(
    installation: &vapor_core::VaporInstallation,
) -> Result<vapor_core::MaintenanceRepairReport, String> {
    run_installation_repair(
        || prepare_player_installation(installation).map(|_| ()),
        || vapor_core::repair_managed_state_for(installation).map_err(|error| error.to_string()),
    )
}

/// Uninstall the Vapor app instance while preserving user data and authored
/// source according to Core's ordinary-uninstall policy.
pub fn uninstall_installation_for(
    installation: &vapor_core::VaporInstallation,
) -> Result<vapor_core::UninstallReport, String> {
    let runner_registration = installation
        .user_data_root()
        .join("integrations/github-actions/runner.json");
    run_installation_uninstall(
        || {
            run_runner_stop_if_registered(runner_registration.is_file(), || {
                stop_optional_actions_runner(installation)
            })
        },
        || {
            vapor_core::uninstall_installation_for(
                installation,
                vapor_core::UninstallOptions::default(),
            )
            .map_err(|error| error.to_string())
        },
    )
}

fn stop_optional_actions_runner(
    installation: &vapor_core::VaporInstallation,
) -> Result<(), String> {
    let user_data_root = installation.user_data_root();
    let runner_root = user_data_root.join("integrations/github-actions");

    let target = host_target_triple()?;
    let cli = installation
        .root
        .join("bin")
        .join(target)
        .join(format!("vapor{}", std::env::consts::EXE_SUFFIX));
    if !cli.is_file() {
        return Err(format!(
            "Vapor Actions state exists at {}, but its lifecycle CLI is missing at {}; repair Vapor before uninstalling",
            runner_root.display(),
            cli.display()
        ));
    }

    println!("Stopping the optional Vapor Actions runner before uninstall...");
    let status = Command::new(&cli)
        .args(["actions", "disable-runner"])
        .env(vapor_core::VAPOR_HOME_ENV, &installation.root)
        .env(
            vapor_product_layout::VAPOR_USER_DATA_ROOT_ENV,
            &user_data_root,
        )
        .status()
        .map_err(|error| format!("could not stop the Vapor Actions runner: {error}"))?;
    if !status.success() {
        return Err(format!(
            "Vapor Actions runner stop command exited with {status}; uninstall was cancelled and the Vapor runtime was preserved"
        ));
    }
    Ok(())
}

fn host_target_triple() -> Result<&'static str, String> {
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    {
        Ok("x86_64-unknown-linux-gnu")
    }
    #[cfg(all(target_os = "windows", target_arch = "x86_64"))]
    {
        Ok("x86_64-pc-windows-gnullvm")
    }
    #[cfg(not(any(
        all(target_os = "linux", target_arch = "x86_64"),
        all(target_os = "windows", target_arch = "x86_64")
    )))]
    {
        Err("Vapor Actions runner uninstall is unsupported on this host".to_owned())
    }
}

fn run_installation_uninstall<T>(
    stop_runner: impl FnOnce() -> Result<(), String>,
    uninstall: impl FnOnce() -> Result<T, String>,
) -> Result<T, String> {
    stop_runner()?;
    uninstall()
}

fn run_runner_stop_if_registered(
    registration_exists: bool,
    stop_runner: impl FnOnce() -> Result<(), String>,
) -> Result<(), String> {
    if registration_exists {
        stop_runner()?;
    }
    Ok(())
}

fn run_installation_repair<T>(
    prepare_player: impl FnOnce() -> Result<(), String>,
    repair_managed_state: impl FnOnce() -> Result<T, String>,
) -> Result<T, String> {
    prepare_player()?;
    repair_managed_state()
}

/// Install app-local player prerequisites for the selected Steam installation.
pub fn setup_player_for_app_root(app_root: &Path) -> Result<(), String> {
    script_bridge::setup_player_for(app_root)
}

/// Prepare Player state and reconcile the Core-owned Developer capabilities
/// used by this Vapor Installation. GUI and CLI entrypoints share this boundary.
pub fn setup_development_for_app_root_with_progress(
    app_root: &Path,
    report_progress: impl FnMut(&str),
) -> Result<(), String> {
    script_bridge::setup_development_for_with_progress(app_root, report_progress)
}

/// Remove Vapor-managed developer tools from the selected Vapor Home.
pub fn teardown_development_for_app_root(app_root: &Path) -> Result<(), String> {
    script_bridge::teardown_development_for(app_root)
}

#[cfg(test)]
mod developer_status_tests {
    use super::format_managed_tool_status;
    use vapor_core::ManagedToolInventory;

    #[test]
    fn developer_status_renders_the_canonical_managed_tool_inventory() {
        let tools = vec![
            ManagedToolInventory {
                provider: "system Git".to_owned(),
                installed: Some(true),
                version: Some("2.56.0".to_owned()),
                managed_path: None,
                detail: None,
            },
            ManagedToolInventory {
                provider: "openssh".to_owned(),
                installed: Some(false),
                version: None,
                managed_path: None,
                detail: Some("managed OpenSSH is missing".to_owned()),
            },
        ];

        assert_eq!(
            format_managed_tool_status(&tools),
            [
                "  system Git: ready (2.56.0)",
                "  openssh: missing — managed OpenSSH is missing",
            ]
        );
    }
}

#[cfg(test)]
mod lifecycle_order_tests {
    use super::{
        run_installation_repair, run_installation_uninstall, run_runner_stop_if_registered,
    };
    use std::{cell::RefCell, rc::Rc};

    #[test]
    fn installation_repair_prepares_player_state_before_reconciling_health() {
        let events = Rc::new(RefCell::new(Vec::new()));
        let prepare_events = Rc::clone(&events);
        let repair_events = Rc::clone(&events);

        let result = run_installation_repair(
            || {
                prepare_events.borrow_mut().push("player setup");
                Ok(())
            },
            || {
                repair_events.borrow_mut().push("managed repair");
                Ok("healthy")
            },
        )
        .unwrap();

        assert_eq!(result, "healthy");
        assert_eq!(&*events.borrow(), &["player setup", "managed repair"]);
    }

    #[test]
    fn installation_repair_does_not_continue_after_player_setup_fails() {
        let repair_called = Rc::new(RefCell::new(false));
        let repair_called_in_step = Rc::clone(&repair_called);

        let error = run_installation_repair(
            || Err("player setup failed".to_owned()),
            || {
                *repair_called_in_step.borrow_mut() = true;
                Ok(())
            },
        )
        .unwrap_err();

        assert_eq!(error, "player setup failed");
        assert!(!*repair_called.borrow());
    }

    #[test]
    fn installation_uninstall_stops_the_runner_before_removing_the_app() {
        let events = Rc::new(RefCell::new(Vec::new()));
        let stop_events = Rc::clone(&events);
        let uninstall_events = Rc::clone(&events);

        let result = run_installation_uninstall(
            || {
                stop_events.borrow_mut().push("runner stopped");
                Ok(())
            },
            || {
                uninstall_events.borrow_mut().push("app removed");
                Ok("removed")
            },
        )
        .unwrap();

        assert_eq!(result, "removed");
        assert_eq!(&*events.borrow(), &["runner stopped", "app removed"]);
    }

    #[test]
    fn installation_uninstall_keeps_the_app_when_the_runner_cannot_be_stopped() {
        let uninstall_called = Rc::new(RefCell::new(false));
        let uninstall_called_in_step = Rc::clone(&uninstall_called);

        let error = run_installation_uninstall::<()>(
            || Err("runner stop failed".to_owned()),
            || {
                *uninstall_called_in_step.borrow_mut() = true;
                Ok(())
            },
        )
        .unwrap_err();

        assert_eq!(error, "runner stop failed");
        assert!(!*uninstall_called.borrow());
    }

    #[test]
    fn installation_uninstall_skips_runner_stop_when_no_runner_registration_exists() {
        let stop_called = Rc::new(RefCell::new(false));
        let stop_called_in_step = Rc::clone(&stop_called);

        run_runner_stop_if_registered(false, || {
            *stop_called_in_step.borrow_mut() = true;
            Ok(())
        })
        .unwrap();

        assert!(!*stop_called.borrow());
    }
}
