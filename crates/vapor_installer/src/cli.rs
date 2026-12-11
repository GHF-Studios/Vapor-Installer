//! Precompiled command-line front-end for Vapor app-root maintenance and workflows.

use crate::script_bridge::{self, ToolScript};
use std::{env, path::PathBuf};

#[derive(Debug, Default)]
struct ToolOptions {
    app_root: Option<PathBuf>,
    dry_run: bool,
}

#[derive(Debug, Default)]
struct WorkspaceOptions {
    app_root: Option<PathBuf>,
    super_workspace: Option<PathBuf>,
    path: Option<PathBuf>,
    revision: Option<String>,
    dry_run: bool,
    positionals: Vec<String>,
}

#[derive(Debug, PartialEq, Eq)]
enum ReleaseSource {
    Channel(String),
    Bundle(PathBuf),
}

/// Run the installer shim using process arguments from the current environment.
///
/// # Errors
///
/// Returns a user-facing error when command parsing fails, when the matching
/// script cannot be found, or when the delegated script exits unsuccessfully.
pub fn run_from_env() -> Result<(), String> {
    let mut args = env::args().skip(1).collect::<Vec<_>>();
    let quiet = remove_flag(&mut args, "--quiet");
    let handoff_worker = remove_flag(&mut args, "--handoff-worker");
    if args.is_empty() {
        print_help();
        println!();
        return script_bridge::developer_status(None, quiet);
    }
    if args.iter().any(|arg| arg == "-h" || arg == "--help") {
        print_help();
        return Ok(());
    }

    let command = args.remove(0);
    match command.as_str() {
        "status" => {
            let options = parse_options(args)?;
            script_bridge::developer_status(options.app_root.as_deref(), quiet)
        }
        "app" => run_standalone_app(args, handoff_worker),
        "install" => install(parse_options(args)?),
        "repair" => repair(parse_options(args)?),
        "uninstall" => uninstall(parse_options(args)?),
        "erase-all" => erase_all(args),
        "dev-env" => run_dev_env(args, quiet),
        "role" => run_role(args),
        "toolchain" => run_toolchain(args),
        "superworkspace" => run_superworkspace(args),
        "source" => run_source(args),
        "ide" => run_ide(args),
        "post-install" => run_tool(ToolScript::PostInstall, parse_options(args)?, quiet),
        "pre-uninstall" => run_tool(ToolScript::PreUninstall, parse_options(args)?, quiet),
        other => Err(format!(
            "unknown command '{other}'\nhelp: run `vapor-installer --help`"
        )),
    }
}

/// Help text used by the binary and by lightweight compatibility tests.
pub fn help_text() -> String {
    [
        "Vapor App Maintenance",
        "",
        "Precompiled setup, teardown, maintenance, and IDE workflow launch for the installed Vapor app.",
        "Vapor manages Rust, Cargo, and SteamCMD; compatible system Git remains an operating-system prerequisite for Developer workflows.",
        "",
        "Usage",
        "  vapor-installer status [--app-root PATH]",
        "  vapor-installer app install [--channel CHANNEL | --bundle DIRECTORY]",
        "  vapor-installer app update [--channel CHANNEL | --bundle DIRECTORY]",
        "  vapor-installer app repair [--bundle DIRECTORY]",
        "  vapor-installer app versions",
        "  vapor-installer app activate VERSION",
        "  vapor-installer app uninstall --confirm",
        "  vapor-installer app erase-all [--confirm]",
        "  vapor-installer install [--app-root PATH] [--dry-run]",
        "  vapor-installer repair [--app-root PATH] [--dry-run]",
        "  vapor-installer uninstall [--app-root PATH] [--dry-run]",
        "  vapor-installer erase-all [--app-root PATH] [--confirm]",
        "  vapor-installer dev-env status [--app-root PATH]",
        "  vapor-installer dev-env install [--app-root PATH] [--dry-run]",
        "  vapor-installer dev-env uninstall [--app-root PATH] [--dry-run]",
        "  vapor-installer role status",
        "  vapor-installer role promote <player|developer>",
        "  vapor-installer role demote <player|developer>",
        "  vapor-installer toolchain install [--dry-run]",
        "  vapor-installer superworkspace create [--path PATH] [--app-root PATH] [--dry-run]",
        "  vapor-installer source status --super-workspace PATH [--app-root PATH]",
        "  vapor-installer source clone SOURCE_NAME [--super-workspace PATH] [--revision COMMIT] [--app-root PATH] [--dry-run]",
        "  vapor-installer ide status [--app-root PATH]",
        "  vapor-installer ide sync [--app-root PATH]",
        "  vapor-installer ide repair [--super-workspace PATH] [--app-root PATH]",
        "  vapor-installer ide patch-rustrover [--super-workspace PATH] [--app-root PATH] (compatibility alias)",
        "  vapor-installer ide run --workflow WORKFLOW --super-workspace PATH [--app-root PATH]",
        "  vapor-installer post-install [--app-root PATH]",
        "  vapor-installer pre-uninstall",
        "",
        "Runtime shape",
        "  `app` manages independently versioned Vapor releases in canonical Vapor User Data and does not require a Steam app root or developer tools.",
        "  `dev-env install` reconciles the full Developer role; `toolchain install` prepares only Vapor-managed Rust/Cargo and declared cross-target linkers without changing role.",
    ]
    .join("\n")
}

fn run_role(args: Vec<String>) -> Result<(), String> {
    let mut args = args.into_iter();
    let action = args
        .next()
        .ok_or_else(|| "role requires status, promote, or demote".to_owned())?;
    match action.as_str() {
        "status" => {
            if args.next().is_some() {
                return Err("role status takes no arguments".to_owned());
            }
            let installation =
                vapor_core::VaporInstallation::discover().map_err(|error| error.to_string())?;
            let status =
                vapor_core::role_status(&installation).map_err(|error| error.to_string())?;
            println!("Installed role: {}", status.installed_role);
            println!("Role state: {}", status.state_path.display());
            Ok(())
        }
        "promote" | "demote" => {
            let target = args
                .next()
                .ok_or_else(|| format!("role {action} requires a target role"))?;
            if args.next().is_some() {
                return Err(format!("role {action} accepts one target role"));
            }
            let target = target
                .parse::<vapor_core::VaporRole>()
                .map_err(|error| error.to_string())?;
            let installation =
                vapor_core::VaporInstallation::discover().map_err(|error| error.to_string())?;
            if action == "promote" && target == vapor_core::VaporRole::Developer {
                crate::setup_development_for_app_root_with_progress(
                    &installation.root,
                    |message| {
                        println!("{message}");
                    },
                )?;
                println!("Installation role is Developer.");
                return Ok(());
            }
            let report = if action == "promote" {
                vapor_core::promote_role(&installation, target)
            } else {
                vapor_core::demote_role(&installation, target)
            }
            .map_err(|error| error.to_string())?;
            println!(
                "Installation role changed from {} to {}.{}",
                report.previous_role,
                report.installed_role,
                if report.developer_environment_changed {
                    " Developer tools were installed or repaired."
                } else {
                    " Required tools were already ready."
                }
            );
            Ok(())
        }
        other => Err(format!(
            "unknown role action '{other}'\nhelp: run `vapor-installer role status`"
        )),
    }
}

fn run_standalone_app(mut args: Vec<String>, handoff_worker: bool) -> Result<(), String> {
    let command = take_subcommand(&mut args)
        .ok_or_else(|| "usage: vapor-installer app <install|update|repair|versions|activate|uninstall|erase-all>".to_owned())?;
    match command.as_str() {
        "install" | "update" => {
            if handoff_worker {
                return Err(
                    "--handoff-worker is only valid for app repair or app uninstall".to_owned(),
                );
            }
            let report = match parse_release_source(args)? {
                ReleaseSource::Channel(channel) => crate::standalone::install_latest(&channel)?,
                ReleaseSource::Bundle(path) => crate::standalone::install_bundle(&path)?,
            };
            println!(
                "Vapor {} is active from {} ({} / {}).{}",
                report.version,
                report.release_root.display(),
                report.channel,
                report.platform,
                if report.already_installed {
                    " The verified version was already installed."
                } else {
                    ""
                }
            );
            Ok(())
        }
        "repair" => {
            let source = parse_release_source(args)?;
            if let ReleaseSource::Channel(channel) = &source {
                if channel != "stable" {
                    return Err("app repair only supports the stable release channel".to_owned());
                }
            }
            if !handoff_worker {
                let bundle = match &source {
                    ReleaseSource::Bundle(path) => Some(path.as_path()),
                    ReleaseSource::Channel(_) => None,
                };
                if let Some(log) = crate::standalone::schedule_maintenance_handoff(
                    crate::standalone::StandaloneMaintenanceAction::Repair,
                    bundle,
                )? {
                    println!(
                        "Repair will finish after this Vapor process closes. Result log: {}",
                        log.display()
                    );
                    return Ok(());
                }
            }
            let report = match source {
                ReleaseSource::Channel(_) => crate::standalone::repair_latest()?,
                ReleaseSource::Bundle(path) => crate::standalone::repair_bundle(&path)?,
            };
            println!(
                "Vapor {} was repaired and activated at {}.",
                report.version,
                report.release_root.display()
            );
            Ok(())
        }
        "versions" => {
            reject_positionals(&args, "app versions")?;
            let active = crate::standalone::active_version()?;
            let versions = crate::standalone::installed_versions()?;
            if versions.is_empty() {
                println!("No standalone Vapor releases are installed.");
            } else {
                for version in versions {
                    println!(
                        "{}{}",
                        if active.as_deref() == Some(version.as_str()) {
                            "* "
                        } else {
                            "  "
                        },
                        version
                    );
                }
            }
            Ok(())
        }
        "activate" => {
            let version = single_positional_value(&args)
                .ok_or_else(|| "usage: vapor-installer app activate VERSION".to_owned())?;
            let path = crate::standalone::activate_installed_version(version)?;
            println!("Vapor {version} is active: {}", path.display());
            Ok(())
        }
        "uninstall" => {
            if handoff_worker {
                if args.as_slice() != ["--confirm"] {
                    return Err("maintenance worker uninstall requires --confirm".to_owned());
                }
                let preserved = crate::standalone::uninstall_app()?;
                println!(
                    "Vapor program versions and shell integration were removed. User data and source were preserved."
                );
                for path in preserved {
                    println!("Preserved unrecognized app entry: {}", path.display());
                }
                return Ok(());
            }
            if args.as_slice() != ["--confirm"] {
                return Err("No data was removed. Repeat `vapor-installer app uninstall --confirm` to remove Vapor's installed program versions while preserving user data and source.".to_owned());
            }
            if let Some(log) = crate::standalone::schedule_maintenance_handoff(
                crate::standalone::StandaloneMaintenanceAction::Uninstall,
                None,
            )? {
                println!(
                    "Removal will finish after this Vapor process closes. Result log: {}",
                    log.display()
                );
                return Ok(());
            }
            let preserved = crate::standalone::uninstall_app()?;
            println!(
                "Vapor program versions and shell integration were removed. User data and source were preserved."
            );
            for path in preserved {
                println!("Preserved unrecognized app entry: {}", path.display());
            }
            Ok(())
        }
        "erase-all" => erase_standalone_vapor_data(args),
        other => Err(format!(
            "unknown app subcommand '{other}'; use install, update, repair, versions, activate, uninstall, or erase-all"
        )),
    }
}

fn parse_release_source(args: Vec<String>) -> Result<ReleaseSource, String> {
    let mut channel = None;
    let mut bundle = None;
    let mut iter = args.into_iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--channel" => {
                if channel.is_some() {
                    return Err("--channel may only be specified once".to_owned());
                }
                let value = iter
                    .next()
                    .ok_or_else(|| "--channel requires a name".to_owned())?;
                if value.starts_with("--") || value.is_empty() {
                    return Err("--channel requires a name".to_owned());
                }
                channel = Some(value);
            }
            "--bundle" => {
                if bundle.is_some() {
                    return Err("--bundle may only be specified once".to_owned());
                }
                let value = iter
                    .next()
                    .ok_or_else(|| "--bundle requires a directory".to_owned())?;
                if value.starts_with("--") || value.is_empty() {
                    return Err("--bundle requires a directory".to_owned());
                }
                bundle = Some(PathBuf::from(value));
            }
            other => return Err(format!("unknown standalone release option '{other}'")),
        }
    }
    match (channel, bundle) {
        (Some(_), Some(_)) => Err("choose either --channel or --bundle, not both".to_owned()),
        (Some(channel), None) => Ok(ReleaseSource::Channel(channel)),
        (None, Some(bundle)) => Ok(ReleaseSource::Bundle(bundle)),
        (None, None) => Ok(ReleaseSource::Channel("stable".to_owned())),
    }
}

fn erase_all(args: Vec<String>) -> Result<(), String> {
    let mut app_root = None;
    let mut confirmed = false;
    let mut iter = args.into_iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--app-root" => {
                app_root = Some(PathBuf::from(
                    iter.next()
                        .ok_or_else(|| "--app-root requires a path".to_owned())?,
                ));
            }
            "--confirm" => confirmed = true,
            other => return Err(format!("unknown erase-all option '{other}'")),
        }
    }
    if app_root.is_none() {
        return erase_standalone_vapor_data(if confirmed {
            vec!["--confirm".to_owned()]
        } else {
            Vec::new()
        });
    }
    let installation = match app_root {
        Some(root) => vapor_core::VaporInstallation::from_explicit_root(root),
        None => vapor_core::VaporInstallation::discover(),
    }
    .map_err(|error| error.to_string())?;
    println!(
        "Vapor User Data: {}",
        installation.user_data_root().display()
    );
    if let Ok(state) = vapor_core::source_state(&installation) {
        let registered_root = state
            .superworkspace
            .or(state.active)
            .or_else(|| (state.known.len() == 1).then(|| state.known[0].clone()));
        if let Some(root) = registered_root {
            println!("Registered source workspace: {}", root.display());
            for name in [".idea", ".run"] {
                let generated = root.join(name);
                if generated.exists() {
                    println!("  generated IDE state: {}", generated.display());
                }
            }
            if let Ok(workspace) = vapor_core::VaporSuperworkspace::discover_from(&root) {
                for repository in workspace.repositories {
                    println!("  source checkout: {}", repository.root.display());
                }
            }
            println!("Unrecognized neighboring files in this workspace are preserved.");
        }
    }
    for name in ["state", "rustup-home", "cargo-home", "development"] {
        let legacy = installation.root.join(name);
        if legacy.exists() {
            println!("Legacy Vapor state: {}", legacy.display());
        }
    }
    if !confirmed {
        return Err("No data was removed. Review the paths above, then repeat with --confirm to permanently erase Vapor data.".to_owned());
    }
    let report = vapor_core::uninstall_installation_for(
        &installation,
        vapor_core::UninstallOptions {
            erase_all: true,
            ..Default::default()
        },
    )
    .map_err(|error| error.to_string())?;
    println!("Vapor data erased. Machine integration removed.");
    for path in report.preserved_superworkspace_entries {
        println!("Preserved: {}", path.display());
    }
    Ok(())
}

fn erase_standalone_vapor_data(args: Vec<String>) -> Result<(), String> {
    let confirmed = match args.as_slice() {
        [] => false,
        [flag] if flag == "--confirm" => true,
        _ => return Err("usage: vapor-installer app erase-all [--confirm]".to_owned()),
    };
    let plan = vapor_core::plan_vapor_data_erasure().map_err(|error| error.to_string())?;
    println!(
        "Vapor User Data to erase: {}",
        plan.user_data_root.display()
    );
    for path in &plan.legacy_vapor_roots {
        println!("Verified legacy Vapor home to erase: {}", path.display());
    }
    for path in &plan.preserved_legacy_vapor_roots {
        println!(
            "Preserved unverified legacy Vapor-named folder: {}",
            path.display()
        );
    }
    if let Some(root) = &plan.superworkspace_root {
        println!("Registered source workspace: {}", root.display());
    }
    for path in &plan.source_repositories {
        println!("  source checkout: {}", path.display());
    }
    for path in &plan.superworkspace_data {
        println!("  Vapor-managed workspace data: {}", path.display());
    }
    for path in &plan.preserved_superworkspace_entries {
        println!("  preserved neighboring entry: {}", path.display());
    }
    if !confirmed {
        return Err("No data was removed. Review the paths above, then repeat with `--confirm` to permanently erase Vapor data.".to_owned());
    }
    let report =
        vapor_core::erase_all_vapor_data_from_plan(&plan).map_err(|error| error.to_string())?;
    println!(
        "Vapor User Data and registered source checkouts were erased. Steam-managed Loo-Cast remains installed."
    );
    for path in report.preserved_superworkspace_entries {
        println!("Preserved neighboring entry: {}", path.display());
    }
    for path in report.preserved_legacy_vapor_roots {
        println!("Preserved unverified legacy folder: {}", path.display());
    }
    Ok(())
}

fn run_dev_env(mut args: Vec<String>, quiet: bool) -> Result<(), String> {
    let Some(command) = take_subcommand(&mut args) else {
        return Err("missing dev-env subcommand: status, install, or uninstall".to_owned());
    };
    match command.as_str() {
        "status" => {
            let options = parse_options(args)?;
            if options.dry_run {
                return Err("ide status is read-only and does not accept --dry-run".to_owned());
            }
            script_bridge::developer_status(options.app_root.as_deref(), quiet)
        }
        "install" => run_tool(ToolScript::SetupDevelopment, parse_options(args)?, quiet),
        "uninstall" => run_tool(ToolScript::TeardownDevelopment, parse_options(args)?, quiet),
        other => Err(format!("unknown dev-env subcommand '{other}'")),
    }
}

fn run_toolchain(mut args: Vec<String>) -> Result<(), String> {
    let Some(command) = take_subcommand(&mut args) else {
        return Err("missing toolchain subcommand: install".to_owned());
    };
    match command.as_str() {
        "install" if args.as_slice() == ["--dry-run"] => {
            println!("dry-run: would install Rust/Cargo and cross tools in Vapor User Data");
            Ok(())
        }
        "install" if args.is_empty() => script_bridge::install_managed_toolchain(),
        "install" => Err("usage: vapor-installer toolchain install [--dry-run]".to_owned()),
        other => Err(format!(
            "unknown toolchain subcommand '{other}'; use install"
        )),
    }
}

fn run_superworkspace(mut args: Vec<String>) -> Result<(), String> {
    let Some(command) = take_subcommand(&mut args) else {
        return Err("missing superworkspace subcommand: create".to_owned());
    };
    match command.as_str() {
        "create" => {
            let options = parse_workspace_options(args)?;
            let root = options
                .path
                .or_else(|| single_positional_path(&options.positionals))
                .unwrap_or_else(canonical_superworkspace_root);
            if options.dry_run {
                println!("dry-run: would create SuperWorkspace at {}", root.display());
                return Ok(());
            }
            script_bridge::create_superworkspace(&root, options.app_root.as_deref())
        }
        other => Err(format!("unknown superworkspace subcommand '{other}'")),
    }
}

fn run_source(mut args: Vec<String>) -> Result<(), String> {
    let Some(command) = take_subcommand(&mut args) else {
        return Err("missing source subcommand: status or clone".to_owned());
    };
    match command.as_str() {
        "status" => {
            let options = parse_workspace_options(args)?;
            if options.revision.is_some() {
                return Err("--revision is only valid for source clone".to_owned());
            }
            reject_positionals(&options.positionals, "source status")?;
            script_bridge::source_status(
                options.super_workspace.as_deref(),
                options.app_root.as_deref(),
            )
        }
        "clone" => {
            let options = parse_workspace_options(args)?;
            let source_name = single_positional_value(&options.positionals).ok_or_else(|| {
                "usage: vapor-installer source clone SOURCE_NAME [--super-workspace PATH] [--revision COMMIT] [--app-root PATH]"
                    .to_owned()
            })?;
            if options.dry_run {
                println!("dry-run: would clone source {source_name}");
                if let Some(super_workspace) = &options.super_workspace {
                    println!("  super-workspace: {}", super_workspace.display());
                }
                if let Some(app_root) = &options.app_root {
                    println!("  app-root: {}", app_root.display());
                }
                if let Some(revision) = &options.revision {
                    println!("  revision: {revision}");
                }
                return Ok(());
            }
            script_bridge::clone_source(
                options.super_workspace.as_deref(),
                options.app_root.as_deref(),
                source_name,
                options.revision.as_deref(),
            )
        }
        other => Err(format!("unknown source subcommand '{other}'")),
    }
}

fn run_ide(mut args: Vec<String>) -> Result<(), String> {
    let Some(command) = take_subcommand(&mut args) else {
        return Err("missing ide subcommand: status, sync, repair, or run".to_owned());
    };
    match command.as_str() {
        "status" => {
            let options = parse_options(args)?;
            let installation = match options.app_root {
                Some(root) => vapor_core::VaporInstallation::from_explicit_root(root),
                None => vapor_core::VaporInstallation::discover(),
            }
            .map_err(|error| error.to_string())?;
            let status = crate::rustrover_status_for_installation(&installation)?;
            println!("{}", crate::format_rustrover_status(&status));
            Ok(())
        }
        "sync" => {
            let options = parse_options(args)?;
            if options.dry_run {
                return Err(
                    "ide sync does not support --dry-run; use ide status to inspect first"
                        .to_owned(),
                );
            }
            let installation = match options.app_root {
                Some(root) => vapor_core::VaporInstallation::from_explicit_root(root),
                None => vapor_core::VaporInstallation::discover(),
            }
            .map_err(|error| error.to_string())?;
            let report = crate::sync_rustrover_for_installation(&installation)?;
            println!("{}", crate::format_rustrover_status(&report.status));
            if !report.reload_required {
                println!("No generated RustRover files needed changes.");
            } else {
                println!("Updated {} generated file(s):", report.changed_files.len());
                for path in report.changed_files {
                    println!("  {}", path.display());
                }
                println!("Reopen or reload the project in RustRover to apply the changes.");
            }
            Ok(())
        }
        "repair" | "patch-rustrover" => {
            let options = parse_workspace_options(args)?;
            reject_positionals(&options.positionals, "ide repair")?;
            script_bridge::patch_rustrover_for(
                options.super_workspace.as_deref(),
                options.app_root.as_deref(),
            )
        }
        "run" => script_bridge::run_ide_workflow(),
        other => Err(format!("unknown ide subcommand '{other}'")),
    }
}

fn run_tool(script: ToolScript, options: ToolOptions, quiet: bool) -> Result<(), String> {
    if options.dry_run {
        script_bridge::print_dry_run(script, options.app_root.as_deref(), &[]);
        return Ok(());
    }
    script_bridge::run(script, options.app_root.as_deref(), &[], quiet)
}

fn install(options: ToolOptions) -> Result<(), String> {
    if options.dry_run {
        println!("dry-run: would establish Vapor integration and Player setup");
        return Ok(());
    }
    let installation = match options.app_root {
        Some(root) => vapor_core::VaporInstallation::from_explicit_root(root),
        None => vapor_core::VaporInstallation::discover(),
    }
    .map_err(|error| error.to_string())?;
    let report = crate::prepare_player_installation(&installation)?;
    println!("Vapor ready at {}", report.installation_root.display());
    Ok(())
}

fn repair(options: ToolOptions) -> Result<(), String> {
    if options.dry_run {
        println!("dry-run: would prepare Player state and repair the selected Vapor installation");
        return Ok(());
    }
    let installation = match options.app_root {
        Some(root) => vapor_core::VaporInstallation::from_explicit_root(root),
        None => vapor_core::VaporInstallation::discover(),
    }
    .map_err(|error| error.to_string())?;
    let report = crate::repair_installation_for(&installation)?;
    println!(
        "Repair complete. Installation: {}\nHealthy: {}",
        report.status.installation_root.display(),
        report.status.is_healthy(),
    );
    Ok(())
}

fn uninstall(options: ToolOptions) -> Result<(), String> {
    if options.dry_run {
        println!(
            "dry-run: would uninstall the selected Vapor app instance while preserving User Data and authored source"
        );
        return Ok(());
    }
    let installation = match options.app_root {
        Some(root) => vapor_core::VaporInstallation::from_explicit_root(root),
        None => vapor_core::VaporInstallation::discover(),
    }
    .map_err(|error| error.to_string())?;
    let report = crate::uninstall_installation_for(&installation)?;
    println!(
        "Vapor was removed from {}. User data and authored source were preserved.",
        report.installation_root.display(),
    );
    Ok(())
}

fn remove_flag(args: &mut Vec<String>, flag: &str) -> bool {
    let mut found = false;
    args.retain(|arg| {
        if arg == flag {
            found = true;
            false
        } else {
            true
        }
    });
    found
}

fn take_subcommand(args: &mut Vec<String>) -> Option<String> {
    if args.is_empty() {
        None
    } else {
        Some(args.remove(0))
    }
}

fn parse_options(args: Vec<String>) -> Result<ToolOptions, String> {
    let mut options = ToolOptions::default();
    let mut iter = args.into_iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--app-root" => {
                let value = iter
                    .next()
                    .ok_or_else(|| "--app-root requires a path".to_owned())?;
                options.app_root = Some(PathBuf::from(value));
            }
            "--dry-run" => options.dry_run = true,
            other => return Err(format!("unknown option '{other}'")),
        }
    }
    Ok(options)
}

fn parse_workspace_options(args: Vec<String>) -> Result<WorkspaceOptions, String> {
    let mut options = WorkspaceOptions::default();
    let mut iter = args.into_iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--app-root" => {
                let value = iter
                    .next()
                    .ok_or_else(|| "--app-root requires a path".to_owned())?;
                options.app_root = Some(PathBuf::from(value));
            }
            "--super-workspace" => {
                let value = iter
                    .next()
                    .ok_or_else(|| "--super-workspace requires a path".to_owned())?;
                options.super_workspace = Some(PathBuf::from(value));
            }
            "--path" => {
                let value = iter
                    .next()
                    .ok_or_else(|| "--path requires a path".to_owned())?;
                options.path = Some(PathBuf::from(value));
            }
            "--revision" => {
                options.revision = Some(
                    iter.next()
                        .ok_or_else(|| "--revision requires a commit SHA".to_owned())?,
                );
            }
            "--dry-run" => options.dry_run = true,
            other if other.starts_with("--") => return Err(format!("unknown option '{other}'")),
            positional => options.positionals.push(positional.to_owned()),
        }
    }
    Ok(options)
}

fn canonical_superworkspace_root() -> PathBuf {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .map(|home| home.join("Vapor"))
        .unwrap_or_else(|| PathBuf::from("Vapor"))
}

fn single_positional_path(positionals: &[String]) -> Option<PathBuf> {
    single_positional_value(positionals).map(PathBuf::from)
}

fn single_positional_value(positionals: &[String]) -> Option<&str> {
    if positionals.len() == 1 {
        positionals.first().map(String::as_str)
    } else {
        None
    }
}

fn reject_positionals(positionals: &[String], command: &str) -> Result<(), String> {
    if positionals.is_empty() {
        Ok(())
    } else {
        Err(format!("{command} does not accept positional arguments"))
    }
}

fn print_help() {
    println!("{}", help_text());
}

#[cfg(test)]
mod ide_command_tests {
    use super::{ReleaseSource, help_text, parse_release_source, run_ide};
    use std::path::PathBuf;

    #[test]
    fn ide_help_exposes_status_sync_and_repair() {
        let help = help_text();
        assert!(help.contains("app install [--channel CHANNEL | --bundle DIRECTORY]"));
        assert!(help.contains("app repair [--bundle DIRECTORY]"));
        assert!(help.contains("vapor-installer ide status"));
        assert!(help.contains("vapor-installer ide sync"));
        assert!(help.contains("vapor-installer ide repair"));
    }

    #[test]
    fn ide_requires_an_explicit_operation() {
        assert_eq!(
            run_ide(Vec::new()).unwrap_err(),
            "missing ide subcommand: status, sync, repair, or run"
        );
    }

    #[test]
    fn standalone_release_install_defaults_to_the_stable_feed() {
        assert_eq!(
            parse_release_source(Vec::new()).expect("parse default source"),
            ReleaseSource::Channel("stable".to_owned())
        );
    }

    #[test]
    fn standalone_release_install_accepts_an_explicit_local_bundle() {
        assert_eq!(
            parse_release_source(vec![
                "--bundle".to_owned(),
                "/tmp/signed-release".to_owned()
            ])
            .expect("parse local bundle"),
            ReleaseSource::Bundle(PathBuf::from("/tmp/signed-release"))
        );
    }

    #[test]
    fn standalone_release_install_rejects_mixed_feed_and_bundle_sources() {
        assert!(
            parse_release_source(vec![
                "--channel".to_owned(),
                "stable".to_owned(),
                "--bundle".to_owned(),
                "/tmp/signed-release".to_owned(),
            ])
            .unwrap_err()
            .contains("choose either --channel or --bundle")
        );
    }

    #[test]
    fn standalone_release_install_rejects_repeated_sources_and_missing_values() {
        assert_eq!(
            parse_release_source(vec![
                "--channel".to_owned(),
                "stable".to_owned(),
                "--channel".to_owned(),
                "preview".to_owned(),
            ])
            .unwrap_err(),
            "--channel may only be specified once"
        );
        assert_eq!(
            parse_release_source(vec![
                "--bundle".to_owned(),
                "/tmp/a".to_owned(),
                "--bundle".to_owned(),
                "/tmp/b".to_owned(),
            ])
            .unwrap_err(),
            "--bundle may only be specified once"
        );
        assert_eq!(
            parse_release_source(vec!["--bundle".to_owned(), "--channel".to_owned()]).unwrap_err(),
            "--bundle requires a directory"
        );
    }
}
