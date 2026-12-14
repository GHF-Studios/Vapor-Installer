//! Precompiled command-line front-end for Vapor app-root maintenance and workflows.

use crate::script_bridge::{self, ToolScript};
use std::{
    env,
    path::{Path, PathBuf},
};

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
        "  vapor-installer app install --root DIRECTORY [--channel CHANNEL | --bundle DIRECTORY]",
        "  vapor-installer app select-root --root DIRECTORY",
        "  vapor-installer app relocate-root --source DIRECTORY --destination DIRECTORY [--apply]",
        "  vapor-installer app update [--root DIRECTORY] [--channel CHANNEL | --bundle DIRECTORY]",
        "  vapor-installer app repair [--root DIRECTORY] [--bundle DIRECTORY]",
        "  vapor-installer app versions [--root DIRECTORY]",
        "  vapor-installer app activate VERSION [--root DIRECTORY]",
        "  vapor-installer app uninstall [--root DIRECTORY] --confirm",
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
        "  `app` manages independently versioned Vapor releases under the explicitly selected Vapor root and does not require a Steam app root or developer tools.",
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
        .ok_or_else(|| "usage: vapor-installer app <install|update|repair|select-root|relocate-root|versions|activate|uninstall|erase-all>".to_owned())?;
    match command.as_str() {
        "relocate-root" => {
            if handoff_worker {
                return Err("--handoff-worker is not valid for app relocate-root".to_owned());
            }
            let source = take_required_path_option(&mut args, "--source")?;
            let destination = take_required_path_option(&mut args, "--destination")?;
            let apply_count = args.iter().filter(|arg| arg.as_str() == "--apply").count();
            if apply_count > 1 {
                return Err("--apply may only be specified once".to_owned());
            }
            let apply = apply_count == 1;
            args.retain(|arg| arg != "--apply");
            reject_positionals(&args, "app relocate-root")?;
            let preview = crate::standalone::preview_root_relocation_at(&source, &destination)?;
            println!("Vapor root: {}", preview.source_root.display());
            println!("New root: {}", preview.destination_root.display());
            println!(
                "Copy estimate: {:.2} GiB across {} files and {} folders.",
                preview.required_bytes as f64 / (1024.0 * 1024.0 * 1024.0),
                preview.file_count,
                preview.directory_count
            );
            println!("Ensure the destination has this much free space plus filesystem overhead.");
            if !apply {
                println!(
                    "Preview only; no files or launcher settings changed. Add --apply to copy, verify, and select the new root."
                );
                return Ok(());
            }
            println!(
                "Close Vapor and managed child processes before continuing. The original root will be retained."
            );
            let mut last_reported = 0u64;
            let report = crate::standalone::relocate_root_at_with(
                &source,
                &destination,
                true,
                || false,
                |progress| {
                    if progress.copied_bytes.saturating_sub(last_reported) >= 1024 * 1024 * 1024
                        || progress.copied_bytes == progress.total_bytes
                    {
                        last_reported = progress.copied_bytes;
                        println!(
                            "Copied {:.2} / {:.2} GiB{}",
                            progress.copied_bytes as f64 / (1024.0 * 1024.0 * 1024.0),
                            progress.total_bytes as f64 / (1024.0 * 1024.0 * 1024.0),
                            progress
                                .current_path
                                .as_deref()
                                .map(|path| format!(" — {}", path.display()))
                                .unwrap_or_default()
                        );
                    }
                },
            )?;
            println!(
                "Root copy verified and external launchers now point to {}. Relaunch Vapor from that root; the original remains at {}.",
                report.preview.destination_root.display(),
                report.preview.source_root.display()
            );
            Ok(())
        }
        "select-root" => {
            if handoff_worker {
                return Err("--handoff-worker is not valid for app select-root".to_owned());
            }
            let root = take_vapor_root(&mut args)?.ok_or_else(|| {
                "app select-root requires `--root` with an absolute folder path".to_owned()
            })?;
            reject_positionals(&args, "app select-root")?;
            let report = crate::standalone::select_existing_root_at(&root)?;
            println!(
                "Vapor {} at {} is selected for external launchers. No files were moved or downloaded.",
                report.version,
                report.root.display()
            );
            if let Some(previous) = report.previous_root {
                println!(
                    "Previous root remains intact at {}; select it again to roll back launcher selection.",
                    previous.display()
                );
            }
            Ok(())
        }
        "install" | "update" => {
            if handoff_worker {
                return Err(
                    "--handoff-worker is only valid for app repair or app uninstall".to_owned(),
                );
            }
            let root = take_vapor_root(&mut args)?;
            if command == "install" && root.is_none() {
                return Err(
                    "first install requires `--root` with an absolute folder path".to_owned(),
                );
            }
            let report = match parse_release_source(args)? {
                ReleaseSource::Channel(channel) => match root.as_deref() {
                    Some(root) => crate::standalone::install_latest_at(&channel, root)?,
                    None => crate::standalone::install_latest(&channel)?,
                },
                ReleaseSource::Bundle(path) => match root.as_deref() {
                    Some(root) => crate::standalone::install_bundle_at(&path, root)?,
                    None => crate::standalone::install_bundle(&path)?,
                },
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
            let root = take_vapor_root(&mut args)?;
            let source = parse_release_source(args)?;
            if let ReleaseSource::Channel(channel) = &source {
                if channel != "stable" {
                    return Err("app repair only supports the stable release channel".to_owned());
                }
            }
            if !handoff_worker && root.as_deref().map_or(true, current_process_is_under_root) {
                let bundle = match &source {
                    ReleaseSource::Bundle(path) => Some(path.as_path()),
                    ReleaseSource::Channel(_) => None,
                };
                if let Some(log) = crate::standalone::schedule_maintenance_handoff(
                    crate::standalone::StandaloneMaintenanceAction::Repair,
                    bundle,
                    root.as_deref(),
                )? {
                    println!(
                        "Repair will finish after this Vapor process closes. Result log: {}",
                        log.display()
                    );
                    return Ok(());
                }
            }
            let report = match (source, root.as_deref()) {
                (ReleaseSource::Channel(_), Some(root)) => {
                    crate::standalone::repair_latest_at(root)?
                }
                (ReleaseSource::Bundle(path), Some(root)) => {
                    crate::standalone::repair_bundle_at(&path, root)?
                }
                (ReleaseSource::Channel(_), None) => crate::standalone::repair_latest()?,
                (ReleaseSource::Bundle(path), None) => crate::standalone::repair_bundle(&path)?,
            };
            println!(
                "Vapor {} was repaired and activated at {}.",
                report.version,
                report.release_root.display()
            );
            Ok(())
        }
        "versions" => {
            let root = take_vapor_root(&mut args)?;
            reject_positionals(&args, "app versions")?;
            let active = match root.as_deref() {
                Some(root) => crate::standalone::active_version_at(root)?,
                None => crate::standalone::active_version()?,
            };
            let versions = match root.as_deref() {
                Some(root) => crate::standalone::installed_versions_at(root)?,
                None => crate::standalone::installed_versions()?,
            };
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
            let root = take_vapor_root(&mut args)?;
            let version = single_positional_value(&args)
                .ok_or_else(|| "usage: vapor-installer app activate VERSION".to_owned())?;
            let path = match root.as_deref() {
                Some(root) => crate::standalone::activate_installed_version_at(root, version)?,
                None => crate::standalone::activate_installed_version(version)?,
            };
            println!("Vapor {version} is active: {}", path.display());
            Ok(())
        }
        "uninstall" => {
            let root = take_vapor_root(&mut args)?;
            if handoff_worker {
                if args.as_slice() != ["--confirm"] {
                    return Err("maintenance worker uninstall requires --confirm".to_owned());
                }
                let preserved = crate::standalone::uninstall_app()?;
                println!(
                    "Vapor program versions were removed. User data and source were preserved; legacy shell/PATH integration was cleaned up."
                );
                for path in preserved {
                    println!("Preserved unrecognized app entry: {}", path.display());
                }
                return Ok(());
            }
            if args.as_slice() != ["--confirm"] {
                return Err("No data was removed. Repeat `vapor-installer app uninstall --confirm` to remove Vapor's installed program versions while preserving user data and source.".to_owned());
            }
            if !uninstall_requires_handoff(root.as_deref()) {
                let preserved = match root.as_deref() {
                    Some(root) => crate::standalone::uninstall_app_at(root)?,
                    None => crate::standalone::uninstall_app()?,
                };
                println!(
                    "Vapor program versions were removed. User data and source were preserved; legacy shell/PATH integration was cleaned up."
                );
                for path in preserved {
                    println!("Preserved unrecognized app entry: {}", path.display());
                }
                return Ok(());
            }
            if let Some(log) = crate::standalone::schedule_maintenance_handoff(
                crate::standalone::StandaloneMaintenanceAction::Uninstall,
                None,
                root.as_deref(),
            )? {
                println!(
                    "Removal will finish after this Vapor process closes. Result log: {}",
                    log.display()
                );
                return Ok(());
            }
            let preserved = crate::standalone::uninstall_app()?;
            println!(
                "Vapor program versions were removed. User data and source were preserved; legacy shell/PATH integration was cleaned up."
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

fn current_process_is_under_root(root: &Path) -> bool {
    std::env::current_exe()
        .ok()
        .and_then(|executable| vapor_product_layout::vapor_root_from_executable(&executable))
        .and_then(|running_root| {
            std::fs::canonicalize(root)
                .ok()
                .map(|selected_root| selected_root == running_root)
        })
        .unwrap_or(false)
}

fn uninstall_requires_handoff(root: Option<&Path>) -> bool {
    root.map_or(true, current_process_is_under_root)
}

fn take_vapor_root(args: &mut Vec<String>) -> Result<Option<PathBuf>, String> {
    let mut root = None;
    let mut remaining = Vec::with_capacity(args.len());
    let mut iter = args.drain(..);
    while let Some(arg) = iter.next() {
        if arg == "--root" {
            if root.is_some() {
                return Err("--root may only be specified once".to_owned());
            }
            let value = iter
                .next()
                .ok_or_else(|| "--root requires an absolute folder path".to_owned())?;
            if value.starts_with("--") || value.is_empty() {
                return Err("--root requires an absolute folder path".to_owned());
            }
            let path = PathBuf::from(value);
            if vapor_product_layout::vapor_root_for(
                cfg!(windows),
                None,
                None,
                None,
                None,
                Some(&path),
            )
            .is_none()
            {
                return Err("--root must be an absolute folder path".to_owned());
            }
            root = Some(path);
        } else {
            remaining.push(arg);
        }
    }
    drop(iter);
    *args = remaining;
    Ok(root)
}

fn take_required_path_option(args: &mut Vec<String>, option: &str) -> Result<PathBuf, String> {
    let mut value = None;
    let mut remaining = Vec::with_capacity(args.len());
    let mut iter = args.drain(..);
    while let Some(argument) = iter.next() {
        if argument == option {
            if value.is_some() {
                return Err(format!("{option} may only be specified once"));
            }
            let path = iter
                .next()
                .ok_or_else(|| format!("{option} requires an absolute directory path"))?;
            if path.starts_with("--") || path.is_empty() {
                return Err(format!("{option} requires an absolute directory path"));
            }
            let path = PathBuf::from(path);
            if !path.is_absolute() {
                return Err(format!("{option} must be an absolute directory path"));
            }
            value = Some(path);
        } else {
            remaining.push(argument);
        }
    }
    drop(iter);
    *args = remaining;
    value.ok_or_else(|| format!("missing required {option} DIRECTORY"))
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
    println!("Vapor root: {}", installation.vapor_root().display());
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

fn erase_standalone_vapor_data(mut args: Vec<String>) -> Result<(), String> {
    let root = take_vapor_root(&mut args)?;
    let confirmed = match args.as_slice() {
        [] => false,
        [flag] if flag == "--confirm" => true,
        _ => {
            return Err(
                "usage: vapor-installer app erase-all [--root DIRECTORY] [--confirm]".to_owned(),
            );
        }
    };
    let plan = match root.as_deref() {
        Some(root) => vapor_core::plan_vapor_data_erasure_for_root(root),
        None => vapor_core::plan_vapor_data_erasure(),
    }
    .map_err(|error| error.to_string())?;
    println!("Vapor root to erase: {}", plan.vapor_root.display());
    if let Some(locator) = &plan.root_locator_to_remove {
        println!(
            "External Steam/launcher root locator to remove: {}",
            locator.display()
        );
    }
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
        "Vapor root data and registered source checkouts were erased. Steam-managed Loo-Cast remains installed."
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
            println!(
                "dry-run: would install Rust/Cargo and cross tools in the selected Vapor root"
            );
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
            let root = resolve_superworkspace_create_root(
                &options,
                crate::standalone::selected_vapor_root(),
            )?;
            if options.dry_run {
                println!("dry-run: would create SuperWorkspace at {}", root.display());
                return Ok(());
            }
            script_bridge::create_superworkspace(&root, options.app_root.as_deref())
        }
        other => Err(format!("unknown superworkspace subcommand '{other}'")),
    }
}

fn resolve_superworkspace_create_root(
    options: &WorkspaceOptions,
    selected_vapor_root: Option<PathBuf>,
) -> Result<PathBuf, String> {
    options
        .path
        .clone()
        .or_else(|| single_positional_path(&options.positionals))
        .or(selected_vapor_root)
        .ok_or_else(|| "choose a Vapor root first or pass --path for the Superworkspace".to_owned())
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
            "dry-run: would uninstall the selected Vapor app instance while preserving the Vapor root and authored source"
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
    use super::{
        ReleaseSource, WorkspaceOptions, help_text, parse_release_source,
        resolve_superworkspace_create_root, run_ide, take_required_path_option, take_vapor_root,
        uninstall_requires_handoff,
    };
    use std::path::PathBuf;

    #[test]
    fn ide_help_exposes_status_sync_and_repair() {
        let help = help_text();
        assert!(
            help.contains("app install --root DIRECTORY [--channel CHANNEL | --bundle DIRECTORY]")
        );
        assert!(help.contains("app repair [--root DIRECTORY] [--bundle DIRECTORY]"));
        assert!(help.contains("app select-root --root DIRECTORY"));
        assert!(
            help.contains("app relocate-root --source DIRECTORY --destination DIRECTORY [--apply]")
        );
        assert!(help.contains("vapor-installer ide status"));
        assert!(help.contains("vapor-installer ide sync"));
        assert!(help.contains("vapor-installer ide repair"));
    }

    #[test]
    fn relocation_options_require_unique_absolute_paths() {
        let mut args = vec![
            "--source".to_owned(),
            "/tmp/source".to_owned(),
            "--dry-run".to_owned(),
        ];
        assert_eq!(
            take_required_path_option(&mut args, "--source").unwrap(),
            PathBuf::from("/tmp/source")
        );
        assert_eq!(args, ["--dry-run"]);

        let mut relative = vec!["--destination".to_owned(), "relative".to_owned()];
        assert!(take_required_path_option(&mut relative, "--destination").is_err());

        let mut duplicate = vec![
            "--source".to_owned(),
            "/tmp/one".to_owned(),
            "--source".to_owned(),
            "/tmp/two".to_owned(),
        ];
        assert!(take_required_path_option(&mut duplicate, "--source").is_err());
    }

    #[test]
    fn default_superworkspace_is_the_selected_vapor_root_with_sources_below_it() {
        let selected_root = PathBuf::from("/mnt/storage_alpha/Vapor");
        let superworkspace = resolve_superworkspace_create_root(
            &WorkspaceOptions::default(),
            Some(selected_root.clone()),
        )
        .expect("selected root resolves as the default Superworkspace");

        assert_eq!(superworkspace, selected_root);
        assert_eq!(
            superworkspace.join("sources/Vapor-Client"),
            PathBuf::from("/mnt/storage_alpha/Vapor/sources/Vapor-Client")
        );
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
    fn standalone_install_root_is_required_to_be_absolute_and_is_removed_before_source_parsing() {
        let mut args = vec![
            "--root".to_owned(),
            "/mnt/Big Fat 1TB Storage/Vapor".to_owned(),
            "--channel".to_owned(),
            "stable".to_owned(),
        ];
        assert_eq!(
            take_vapor_root(&mut args).unwrap(),
            Some(PathBuf::from("/mnt/Big Fat 1TB Storage/Vapor"))
        );
        assert_eq!(
            parse_release_source(args).unwrap(),
            ReleaseSource::Channel("stable".to_owned())
        );

        let mut relative = vec!["--root".to_owned(), "Vapor".to_owned()];
        assert!(
            take_vapor_root(&mut relative)
                .unwrap_err()
                .contains("absolute folder path")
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

    #[test]
    fn uninstall_without_explicit_root_uses_detached_handoff() {
        assert!(uninstall_requires_handoff(None));
    }
}
