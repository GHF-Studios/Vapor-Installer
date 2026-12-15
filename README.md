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

## Explicit movable root

Every Vapor-owned persistent and operational file belongs beneath one absolute
folder explicitly selected at setup. Linux and Windows share these relative
paths: `apps/vapor/releases`, `bin`, `cache`, `config`, `content`, `data/state`,
`logs`, `output`, `sources`, `targets`, `tmp`, and `tools`. Cargo and Rustup
homes, downloaded tool archives, extraction/staging work, and managed compiler
state also remain under this root; production operations must not silently spill
them into XDG, LocalAppData, or OS temporary directories.

The root is recorded by `Vapor-Root.toml`; a running Vapor binary can find it
above its executable, and managed child processes receive `VAPOR_ROOT`. First
install requires an absolute selected directory; there is no HOME, XDG,
LocalAppData, or `~/Vapor` default. For example, a chosen root might be
`/mnt/storage_alpha/Vapor` on Linux or `E:\Vapor` on Windows. Those are examples,
not assumed defaults. Setup refuses to adopt an unrelated nonempty directory.

The canonical Vapor Superworkspace and Vapor-cloned first-party checkouts live
under `<root>/sources`. A user may explicitly open an authored project elsewhere;
that project remains user-owned and is not included in the root's move/restore
guarantee. Installing Vapor creates a stable launcher at `<root>/bin/vapor` (or
`vapor.cmd` on Windows) and registers that launcher for the current user: Linux
shell profiles prepend `<root>/bin`, while Windows user PATH points to the same
directory. These OS-owned entries are only command-discovery pointers; Vapor's
apps and mutable data remain under the selected root. Repair re-establishes the
registration, root relocation repoints it after verifying the copy, and ordinary
uninstall removes it. Player/Developer setup is a separate lifecycle and does
not control whether Vapor itself is available as `vapor`.
Host dependencies, Steam-owned product payloads, and the downloaded setup
bootstrap remain separately owned and are not Vapor data roots.

To copy and verify an entire Vapor root to another drive, preview the required
space first, close Vapor and its managed child processes, then explicitly apply
the operation:

```text
vapor-installer app relocate-root --source "/mnt/Old Drive/Vapor" --destination "/mnt/New Drive/Vapor"
vapor-installer app relocate-root --source "/mnt/Old Drive/Vapor" --destination "/mnt/New Drive/Vapor" --apply
```

This retains the old root and verifies the copy. Launch Vapor from the new
root's `bin` directory. Cargo may rebuild
artifacts that contain the old absolute path; portable permission bits do not
preserve full OS ACLs, and directory timestamps are not preserved. To repair
the root-local launcher and command registration for an existing installation,
use `app ensure-launcher`:

```text
vapor-installer app ensure-launcher --root "/mnt/Big Fat Storage/Vapor"
```

The Installer GUI exposes the same operation as **Ensure this root has a Vapor
launcher**. It does not move or delete files; it repoints the current user's
command registration to the selected root.

The selected root used by the current Linux development installation has not
been migrated. Existing files are preserved until an explicit copy/verify/
activate migration is performed. Ordinary uninstall preserves the selected
root's tools, settings, caches, and sources; explicit erase-all is the separate
reviewable operation that removes Vapor-owned data and registered source trees.

The command-line `vapor-installer` remains the maintenance adapter. Shared
setup and workflow implementations are compiled from
`resources/vapor/tools/` so first-run work does not require Rust or
`rust-script` to already be installed.

The standalone `vapor-setup install` command requires `--root DIRECTORY` for
the first install. `repair` and `uninstall` accept the selected root explicitly
and retain marker discovery for existing installs.

## Command mapping

```text
vapor-installer status
  -> in-process app-root status

vapor-installer app install --root DIRECTORY [--channel CHANNEL | --bundle DIRECTORY]
  -> install a signed standalone release under the explicitly selected root

vapor-installer app ensure-launcher --root DIRECTORY
  -> validate an existing install and create its root-local launcher

vapor-installer app relocate-root --source DIRECTORY --destination DIRECTORY [--apply]
  -> estimate then copy and verify the full root, retaining the original

vapor-installer install [--app-root PATH]
  -> legacy installed-app/player setup adapter; not first-time root selection

vapor-installer uninstall [--app-root PATH]
  -> remove machine integration while preserving Vapor Home and authored source

vapor-installer erase-all [--app-root PATH] --confirm
  -> preflighted deletion of the selected Vapor root and every source repository
     registered in the canonical Superworkspace; discoverable legacy XDG/AppData
     state is listed for cleanup, while unrecognized neighboring files and the
     Steam-owned Loo-Cast depot are preserved

vapor-installer dev-env status
  -> in-process app-root status

vapor-installer dev-env install [--app-root PATH]
  -> in-process development provider setup

vapor-installer toolchain install
  -> install Vapor-managed Rust/Cargo and cross-build tools under the selected root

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
does not write into a versioned Vapor App Instance. Cargo, Rustup, Zig,
LLVM-MinGW, SteamCMD, and Vapor's cross-linker wrappers are kept under the
selected root. `source clone` remains the
Vapor-owned repository acquisition operation and accepts `--revision` with a
full commit SHA; submodules are initialized at the exact gitlinks recorded by
that revision. Without an explicit workspace path, source operations use the
selected root's `sources` home.

The signed standalone product lifecycle has one Installer owner:

```text
vapor-installer app install --root DIRECTORY [--channel stable] [--bundle PATH]
vapor-installer app update [--root DIRECTORY] [--channel stable] [--bundle PATH]
vapor-installer app repair [--root DIRECTORY] [--bundle PATH]
vapor-installer app versions [--root DIRECTORY]
vapor-installer app activate VERSION [--root DIRECTORY]
vapor-installer app uninstall [--root DIRECTORY] --confirm
vapor-installer app erase-all [--confirm]
```

It reads the signed Artifact manifest from the fixed Vapor HTTPS origin,
verifies exact manifest bytes with the public Ed25519 key pinned in this
binary, checks the downloaded archive's signed size and SHA-256, rejects
unsafe archive entries and game payload roots, and stages immutable versions
under `<root>/apps/vapor` before changing `active.version`. Installed
versions live under `releases/`; the active-version file selects what the
Steam creator handoff opens next. Version swaps do not modify the Steam app or
authored source checkouts.

The UI also lists locally installed versions and can select one for the next
launch. Artifact exposes a signed-release history index for older published
versions, but the UI does not yet use it for remote version selection.

The website bootstrap is a standalone `vapor-setup` binary. With no arguments
it opens the full install/update/repair/version/uninstall UI;
`vapor-setup install --root DIRECTORY [--channel stable] [--print-root]`
performs the same signed install headlessly for managed bootstrap automation. It does not
require Steam or another Vapor installation and is excluded from Steam depots.
`--print-root-file PATH` writes the installed release root for automation
launched from a Windows GUI-subsystem executable, where captured stdout is
unavailable.
The release bundle publishes it as a separate immutable asset whose size and
SHA-256 are covered by the signed release manifest. Client CI is being extended
to download that detached executable by its signed manifest digest and exercise
it on a clean Windows runner with an isolated explicitly selected Vapor root and no DLL
sidecar. Until that Windows job passes for a published release, packaging and
static import checks are not runtime proof.

The standalone release archive carries a generated `Vapor-Instance.vapor.toml`
receipt with its product, release version, and runtime target. The source
checkout identity, product identity, release policy, and installed-home marker
remain separate manifests. `App.vapor.toml` keeps its app/depot-root role and is
not used as Vapor's instance receipt.

On both Linux and Windows the product path is `<selected-root>/apps/vapor`.
Releases are stored under `releases/` and the active version is an atomically
replaced pointer. `VAPOR_ROOT` is the only explicit root environment variable.
The current stable feed,
rather than this source checkout, determines which signed setup release is
downloadable.

Erase-all is an explicit permanent-data-removal path. The standalone form
(`vapor-installer app erase-all`) works even after the Vapor program has been
removed. Without `--confirm`, it prints the exact selected Vapor root, legacy
OS-derived locations eligible for legacy cleanup, registered source checkout,
and workspace metadata paths and performs no deletion. The Installer UI offers the same path with a
reviewable confirmation. It preserves unrecognized neighboring files and
leaves Steam-managed Loo-Cast installed.
Ordinary standalone uninstall removes the program and its shell/environment
integration while preserving the selected root's mutable data and sources. The Windows CI smoke is a
post-publication check: it can detect a broken release, but cannot prevent the
stable pointer from advancing before that check runs.

## Runtime shape

The versioned app still ships a precompiled `vapor-installer` adapter. The
separate `vapor-setup` target is the website bootstrap download. For local
development, Rust scripts expose the same app-root implementation when Rust
is available.
