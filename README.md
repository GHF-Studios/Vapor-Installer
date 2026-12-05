# Vapor Installer

`vapor-installer` is the precompiled recovery and product-lifecycle command.
`vapor_installer_ui` is the Installer product module hosted by Vapor-GUI; its
legacy app-root status, player setup/repair, and teardown actions call Vapor's
shared operations directly. The standalone setup UI also calls the shared
signed install, update, repair, version-selection, ordinary-uninstall, and
erase-all operations. The website bootstrap runs outside the versioned app
directory, so it remains available for recovery after the installed app is
removed or damaged.

Vapor home is separate from the Loo-Cast Steam app. Steam does not install,
update, or uninstall Vapor; removing Loo-Cast leaves Vapor and its data in place.
The Steam handoff only locates Vapor and passes its own product directory as
context.

## Per-user path roots

Vapor keeps the source home separate from managed runtime and build data.
Source checkouts live under `~/Vapor/sources` on Linux and
`%USERPROFILE%\Vapor\sources` on Windows. Managed data, including installed
releases, toolchains, Cargo state, caches, and generated output, defaults to
`$XDG_DATA_HOME/vapor` when `XDG_DATA_HOME` is absolute, otherwise
`~/.local/share/vapor`; Windows uses `%LOCALAPPDATA%\Vapor`. An absolute
`VAPOR_USER_DATA_ROOT` overrides that managed-data location. `XDG_CONFIG_HOME`
is reserved for configuration that belongs in the XDG config area; it does not
relocate toolchains or build data.

Existing `~/Vapor/user-data` contents are preserved in place. Setup and repair
do not migrate or remove that legacy tree.

Repair and uninstall operate on Vapor-owned files and machine integration.
Uninstall preserves the user's `data`, `sources`, `content`, and cache unless
the user separately chooses to remove them. It never deletes Steam-owned
product files or a locally installed game.

The command-line `vapor-installer` remains the maintenance adapter. Shared
setup and workflow implementations are compiled from
`resources/vapor/tools/` so first-run work does not require Rust or
`rust-script` to already be installed.

## Command mapping

```text
vapor-installer status
  -> in-process app-root status

vapor-installer install [--app-root PATH]
  -> register user VAPOR_HOME/PATH, then prepare player setup

vapor-installer uninstall [--app-root PATH]
  -> remove machine integration while preserving Vapor Home and authored source

vapor-installer erase-all [--app-root PATH] --confirm
  -> preflighted deletion of Vapor User Data and every source repository
     registered in the canonical Superworkspace; existing legacy XDG/AppData
     state and settings roots are listed and removed too, while unrecognized neighboring
     files and the Steam-owned Loo-Cast depot are preserved

vapor-installer dev-env status
  -> in-process app-root status

vapor-installer dev-env install [--app-root PATH]
  -> in-process development provider setup

vapor-installer toolchain install
  -> install Vapor-managed Rust/Cargo and cross-build tools in Vapor User Data

vapor-installer dev-env uninstall [--app-root PATH]
  -> in-process development provider teardown

vapor-installer erase inventory --app-root PATH
  -> list the exact Vapor-owned paths that a full erasure would remove

vapor-installer erase all --app-root PATH --confirm "ERASE VAPOR"
  -> remove command registration, then hand deletion to an external helper
     that waits for the installer process to exit before removing Vapor Home

vapor-installer ide repair [--super-workspace PATH] [--app-root PATH]
  -> in-process RustRover project repair; `patch-rustrover` remains a compatibility alias

vapor-installer ide run --workflow WORKFLOW --super-workspace PATH [--app-root PATH]
  -> in-process RustRover workflow launcher
```

Developer setup repairs RustRover project settings automatically. See
[`../docs/rustrover-setup.md`](../docs/rustrover-setup.md) for one-time IDE
preferences and managed toolchain locations.

`post-install` and `pre-uninstall` are also delegated to the matching lifecycle
anchor scripts.

`toolchain install` is the standalone and automation path for a build host. It
does not write into a versioned Vapor App Instance and does not install
SteamCMD. Cargo, Rustup, Zig, LLVM-MinGW, and Vapor's cross-linker wrappers are
kept under the canonical Vapor User Data root. `source clone` remains the
Vapor-owned repository acquisition operation and accepts `--revision` with a
full commit SHA; submodules are initialized at the exact gitlinks recorded by
that revision. Without an explicit workspace path, source operations use the
canonical `~/Vapor` source home.

The signed standalone product lifecycle has one Installer owner:

```text
vapor-installer app install [--channel stable]
vapor-installer app update [--channel stable]
vapor-installer app versions
vapor-installer app activate VERSION
vapor-installer app repair
vapor-installer app uninstall --confirm
vapor-installer app erase-all [--confirm]
```

It reads the signed Artifact manifest from the fixed Vapor HTTPS origin,
verifies exact manifest bytes with the public Ed25519 key pinned in this
binary, checks the downloaded archive's signed size and SHA-256, rejects
unsafe archive entries and game payload roots, and stages immutable versions
under canonical Vapor User Data before changing `active.version`. Installed
versions live under `releases/`; the active-version file selects what the
Steam creator handoff opens next. Version swaps do not modify the Steam app or
authored source checkouts.

The UI also lists locally installed versions and can select one for the next
launch. Artifact exposes a signed-release history index for older published
versions, but the UI does not yet use it for remote version selection.

The website bootstrap is a standalone `vapor-setup` binary. With no arguments
it opens the full install/update/repair/version/uninstall UI;
`vapor-setup install [--channel stable] [--print-root]` performs the same
signed install headlessly for managed bootstrap automation. It does not
require Steam or another Vapor installation and is excluded from Steam depots.
`--print-root-file PATH` writes the installed release root for automation
launched from a Windows GUI-subsystem executable, where captured stdout is
unavailable.
The release bundle publishes it as a separate immutable asset whose size and
SHA-256 are covered by the signed release manifest. Client CI is being extended
to download that detached executable by its signed manifest digest and exercise
it on a clean Windows runner with an isolated Local App Data root and no DLL
sidecar. Until that Windows job passes for a published release, packaging and
static import checks are not runtime proof.

The standalone release archive has its own App Instance manifest. Its source
template is `Standalone-App.vapor.toml`; the release assembler places it in the
archive as `App.vapor.toml` with the release version. It must not reuse the
Steam-owned root `App.vapor.toml`, which contains Loo-Cast product metadata.

On Linux the product path is `$XDG_DATA_HOME/vapor/apps/vapor` when
`XDG_DATA_HOME` is absolute, otherwise `~/.local/share/vapor/apps/vapor`; on
Windows it is `%LOCALAPPDATA%\Vapor\apps\vapor`. An absolute
`VAPOR_USER_DATA_ROOT` changes the managed-data root. Releases are stored under
`releases/` and the active version is an atomically replaced pointer. The current stable feed,
rather than this source checkout, determines which signed setup release is
downloadable.

Erase-all is an explicit permanent-data-removal path. The standalone form
(`vapor-installer app erase-all`) works even after the Vapor program has been
removed. Without `--confirm`, it prints the exact Vapor User Data, existing
legacy state/configuration roots, registered source checkout, and workspace metadata paths
and performs no deletion. The Installer UI offers the same path with a
reviewable confirmation. It preserves unrecognized neighboring files and
leaves Steam-managed Loo-Cast installed.
Ordinary standalone uninstall stops a registered local Actions runner before
removing the app, then removes the program and its shell/environment
integration while preserving source, runner registration/payload, and other
User Data. If the runner cannot be stopped, uninstall is cancelled and the
runtime remains available for repair. The Windows CI smoke is a
post-publication check: it can detect a broken release, but cannot prevent the
stable pointer from advancing before that check runs.

## Runtime shape

The versioned app still ships a precompiled `vapor-installer` adapter. The
separate `vapor-setup` target is the website bootstrap download. For local
development, Rust scripts expose the same app-root implementation when Rust
is available.
