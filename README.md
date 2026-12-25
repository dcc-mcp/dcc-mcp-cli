# DCC Buddy CLI

<!-- markdownlint-configure-file
{ "MD033": { "allowed_elements": ["picture", "source", "img"] } } -->
<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/assets/brand/dcc-buddy-dark.svg">
  <img src="docs/assets/brand/dcc-buddy-light.svg" width="252" alt="DCC Buddy">
</picture>

`dccmcp` is the standalone command-line control plane for the DCC-MCP ecosystem. It
discovers DCC installations, connects agents to MCP endpoints, manages gateway
profiles, installs adapter skills, and exposes the generic MCP client surface.

The CLI source and release lifecycle live in this repository. Shared protocol,
gateway, transport, marketplace, and skill APIs remain in
[`dcc-mcp-core`](https://github.com/dcc-mcp/dcc-mcp-core) and are consumed as
versioned Git dependencies.

> **Installing Core does not install `dccmcp`:** `pip install dcc-mcp-core`
> installs only the Core library (`dcc-mcp-core`) and `dcc-mcp-server`. To get
> the `dccmcp` command, install **`dcc-mcp-cli`** separately (from PyPI, the
> standalone installer, Homebrew, or WinGet). There is no `dccmcp` package on
> PyPI, and `dcc-mcp-cli` follows its own version line (`0.23.x` pairs with
> `dcc-mcp-core` `0.22.x`). See [Install](#install) below.

[Website](https://dcc-mcp.github.io/) · [For Agents](https://dcc-mcp.github.io/agents) · [llms.txt](https://dcc-mcp.github.io/llms.txt) · [DCC-MCP Core](https://github.com/dcc-mcp/dcc-mcp-core) · [DCC Buddy](https://github.com/dcc-mcp/dcc-mcp-desktop) · [DCC-CUA](https://github.com/dcc-mcp/dcc-cua)

## Install

Installing `dcc-mcp-core` (for example `pip install dcc-mcp-core==0.22.5`)
installs only `dcc-mcp-core` and `dcc-mcp-server`. Install the CLI separately
using any of the channels below. Every channel provides the primary `dccmcp`
command; PyPI (`dcc-mcp-cli`) and the standalone installers also install the
`dcc-mcp-cli` compatibility alias (Homebrew and WinGet provide `dccmcp` only).

### Python / PyPI (`dcc-mcp-cli`)

There is no `dccmcp` package on PyPI; the PyPI distribution name is
`dcc-mcp-cli`:

```bash
# Install into your active Python environment or virtualenv
pip install dcc-mcp-cli

# Or install into an isolated tool environment / run directly with uv
uv tool install dcc-mcp-cli
uvx dcc-mcp-cli --version
```

Verify the installation with:

```bash
dccmcp --version
```

### Standalone installers (Linux, macOS, Windows)

Linux and macOS

```bash
curl -fL https://raw.githubusercontent.com/dcc-mcp/dcc-mcp-cli/main/scripts/install-cli.sh -o install-cli.sh
cat install-cli.sh
sh ./install-cli.sh
```

Windows PowerShell

```powershell
Invoke-WebRequest https://raw.githubusercontent.com/dcc-mcp/dcc-mcp-cli/main/scripts/install-cli.ps1 -OutFile .\install-cli.ps1
Get-Content -Raw .\install-cli.ps1
& .\install-cli.ps1
```

The installer places `dccmcp` on `PATH` and creates the `dcc-mcp-cli`
compatibility alias beside it. Set `DCC_MCP_VERSION` or pass `--version` to
install a specific release.

If `raw.githubusercontent.com` is unreachable, you can inspect and fetch the
installer script itself from the official jsDelivr GitHub-content CDN (jsDelivr
serves repository files only, not GitHub Release binaries):

- Linux/macOS: `https://cdn.jsdelivr.net/gh/dcc-mcp/dcc-mcp-cli@main/scripts/install-cli.sh`
- Windows: `https://cdn.jsdelivr.net/gh/dcc-mcp/dcc-mcp-cli@main/scripts/install-cli.ps1`

When a GitHub download fails, the installer probes that jsDelivr script line
and reports whether it is reachable without switching silently. No public proxy
mirrors are built in. To fetch release downloads through an explicit HTTPS
mirror (no credentials), set `DCC_MCP_DOWNLOAD_BASE_URL` (or its alias
`DCC_MCP_INSTALL_MIRROR`) or pass `--download-base-url` / `-DownloadBaseUrl`.
By default the manifest is still fetched from official GitHub Releases and the
binary SHA-256 is verified against it. If the manifest must also come from the
mirror, supply an explicit `--version` / `-Version` and the manifest's
`--manifest-sha256` / `-ManifestSha256` obtained independently from GitHub
Releases. Updates continue to use the official update channel unless
`DCC_MCP_UPDATE_MANIFEST_URL` is set explicitly.

#### Recover when GitHub is unavailable

If `dccmcp --version` works, keep that installation. Run `dccmcp doctor` to
check `gateway.status.healthy` and `server_binary` separately. Installing the
CLI does not repair an unreachable gateway.

For a new offline install, use a connected machine to obtain the installer
from this repository and two files from the **same tag** on the
[official releases page](https://github.com/dcc-mcp/dcc-mcp-cli/releases).
Copy the files unchanged into `offline` beside the script.

| Platform | Manifest | Executable |
| --- | --- | --- |
| Windows x64 | `dcc-mcp-update-manifest-windows-x86_64.json` | `dccmcp-windows-x86_64.exe` |
| Linux x64 | `dcc-mcp-update-manifest-linux-x86_64.json` | `dccmcp-linux-x86_64` |
| macOS | `dcc-mcp-update-manifest-macos-universal2.json` | `dccmcp-macos-universal2` |

Read the first 64 hex characters of the manifest's `.json.sha256` file directly
from that official release. Keep this digest independent of the transferred
files. Review the installer and replace `VERSION` and `HEX` below with the tag
and trusted digest. Offline installation rejects `latest`, checks the manifest
before parsing it, then verifies the executable against its SHA-256 entry.

```sh
sh ./install-cli.sh --version VERSION --offline-dir ./offline --manifest-sha256 HEX
```

```powershell
& .\install-cli.ps1 -Version VERSION -OfflineDir .\offline -ManifestSha256 HEX
```

Run `dccmcp --version` after installation. Updates still use the official channel.

### Package managers

Windows users can install the published package with
`winget install --id DccMcp.DccMcpCli --exact` when WinGet has accepted the
package. macOS users can install the maintained formula with
`brew tap dcc-mcp/tap && brew install dccmcp`. Both provide the `dccmcp`
command.

### Version pairing with `dcc-mcp-core`

`dcc-mcp-cli` and `dcc-mcp-core` follow independent version lines, so there is
no `dcc-mcp-cli==0.22.2` release. Pair your `dcc-mcp-core` installation with
the corresponding `dcc-mcp-cli` release line:

| `dcc-mcp-cli` | Pinned `dcc-mcp-core` | Notes |
|---|---|---|
| `0.23.4` | `0.22.5` | Current release line; direct sidecar calls need no gateway override |
| `0.23.2` – `0.23.3` | `0.22.2` | Previous release line |
| `0.23.0` – `0.23.1` | `0.22.1` | Migrated Core CLI surface into standalone CLI |
| `0.21.3` | `0.21.0` | Bundled adapter catalog aligned with Core `0.22.0` |
| `0.21.0` – `0.21.2` | `0.21.0` | Initial standalone CLI split |

## Update

The normal self-update flow is:

```bash
dccmcp update
```

This checks the release manifest, downloads the platform asset, verifies its
SHA-256 digest, and stages the binary for the next launch. Use the explicit
forms when a read-only or operator-controlled step is required:

```bash
dccmcp update check
dccmcp update apply

# Best-effort self-update before an ordinary command.
dccmcp --auto-update list
```

Set `DCC_MCP_CLI_AUTO_UPDATE=true` to enable the same best-effort behavior for
ordinary commands. Existing staged updates are reused. Automatic update
failures are reported as warnings and do not block the current command. The
release workflow publishes platform assets, ZIP archives, SHA-256 sidecars,
and update manifests for each release.

Package-manager upgrades use `winget upgrade --id DccMcp.DccMcpCli --exact` or
`brew upgrade dccmcp`.

Check a companion's installed and published versions with
`dccmcp components check-update dcc-buddy --output json`. Use `dcc-cua` for
the CUA runtime. An available update includes the explicit command to authorize.
This check reads the release manifest and leaves running processes in place.

## DCC UI Control and DCC-CUA

`dccmcp` is the control plane for the stable `ui-control` route. The project
owned DCC-CUA host performs exact-window binding, screenshots, UI Automation,
native input, visible safety effects, user interruption, and audit logging.
MCP-native clients may continue to use the compatibility `app_ui__*` tool
names. Before the first observation or input action, the host must report
`provider=dcc-cua`, its runtime version, and the exact target PID and HWND.
The same route and binding contract applies to an explicit DCC-CUA request for
a browser or another non-DCC application.

Use `dccmcp cua -- manifest` or `dccmcp cua -- ping` when the standalone CUA
runtime is installed. If it is missing, install the official `dcc-cua` release
separately or set `DCC_MCP_CUA_BINARY` to its absolute path. The CLI does not
download or embed the CUA runtime as part of its self-update.

The CLI does not embed the CUA SDK. Use the thin forwarding command when a
shell workflow needs the standalone runtime:

```bash
dccmcp cua -- manifest
dccmcp cua -- host-ensure
```

The `dcc-cua` runtime owns its long-lived Host process, permissions, sessions,
and UI safety boundary. It is released and updated independently. The CLI
resolves it from `DCC_MCP_CUA_BINARY`, beside the current CLI, the standard
installation directories, versioned installs, and then `PATH`. The structured
`ui-control` command remains the DCC-MCP route for scoped DCC calls.

## Quickstart (CLI and Gateway REST)

Use the CLI for shell workflows:

```bash
dccmcp list
dccmcp search --query echo --dcc-type python
dccmcp describe python.a1b2c3d4.test_echo__echo_sphere
dccmcp call python.a1b2c3d4.test_echo__echo_sphere --json '{"message":"hello"}'
```

Tool slugs use `<dcc>.<instance-short-id>.<skill>__<action>` (hyphens `-` in
skill names become `_`, for example `test-echo` -> `test_echo__echo_sphere`).
Copy exact slugs from `dccmcp search` instead of constructing them by hand.

### Gateway REST quickstart (`curl`)

> **Default REST output is compact TOON (not YAML, not JSON):**
> `POST /v1/search`, `POST /v1/describe`, `POST /v1/call`, and
> `POST /v1/call_batch` return compact **TOON** (`Content-Type: application/toon`)
> by default to save agent tokens. In `curl`, TOON text looks like YAML.
>
> Opt out to standard JSON with any of:
> - Request header: `-H "Accept: application/json"`
> - Request body field: `"response_format": "json"`
> - Gateway environment variable: `DCC_MCP_GATEWAY_RESPONSE_FORMAT=json`

```bash
# Default compact TOON response (application/toon)
curl -sS -X POST http://127.0.0.1:9765/v1/search \
  -H "Content-Type: application/json" \
  -d '{"query":"echo","limit":10}'

# Request standard JSON instead of compact TOON
curl -sS -X POST http://127.0.0.1:9765/v1/search \
  -H "Accept: application/json" \
  -H "Content-Type: application/json" \
  -d '{"query":"echo","limit":10}'

curl -sS -X POST http://127.0.0.1:9765/v1/describe \
  -H "Accept: application/json" \
  -H "Content-Type: application/json" \
  -d '{"tool_slug":"python.a1b2c3d4.test_echo__echo_sphere"}'

curl -sS -X POST http://127.0.0.1:9765/v1/call \
  -H "Accept: application/json" \
  -H "Content-Type: application/json" \
  -d '{"tool_slug":"python.a1b2c3d4.test_echo__echo_sphere","arguments":{"message":"hello"}}'
```

## MCP calls

```bash
dccmcp mcp initialize --url http://127.0.0.1:9765/mcp
dccmcp mcp tools list --url http://127.0.0.1:9765/mcp
dccmcp mcp tools call --url http://127.0.0.1:9765/mcp \
  --name create_sphere --json '{"radius": 2.0}'
```

## Build & Development (`vx` + `just`)

Development and CI use the unified `vx` + `just` toolchain (`vx.toml`, `vx.lock`, `justfile`). The Windows target is always explicit MSVC.

```powershell
vx just --list
vx just build-release x86_64-pc-windows-msvc
vx just test-rust x86_64-pc-windows-msvc
vx just clippy x86_64-pc-windows-msvc
```

Linux and macOS use their native targets. The release workflow builds the
Windows artifact with `x86_64-pc-windows-msvc` and does not use the GNU target.

## Package-manager release automation

Each tagged release publishes the standalone CLI assets first, then updates
the package managers from those immutable assets. The CLI repository requires
the following repository secrets for the two cross-repository jobs:

- `WINGET_TOKEN` with permission to read `microsoft/winget-pkgs`, push the
  `loonghao/winget-pkgs` fork, and open the update pull request.
- `HOMEBREW_TAP_TOKEN` with permission to push `dcc-mcp/homebrew-tap`.

Each tagged release automatically checks whether `DccMcp.DccMcpCli` is already
onboarded. The first release uses the three-file manifest renderer in
`winget-first-manifest.yml`, and later tags use the `publish-winget` update job
in `release.yml`. Every tag also regenerates `Formula/dccmcp.rb` in the Homebrew tap from the
published macOS universal2 binary. Missing package-manager credentials skip
the corresponding job with a warning and do not invalidate the CLI release.
The first-manifest workflow remains manually dispatchable for recovery and
stops when the package or an open pull request already exists, which prevents
duplicate WinGet submissions.

## Repository boundary

This repository owns the CLI application, command UX, release artifacts,
installer scripts, and CLI-specific tests. Core owns the reusable MCP client
and DCC runtime contracts. The CLI consumes the published `dcc-mcp-core`
contracts through versioned Git dependencies. `dcc-cua` remains an independent
runtime and release boundary.

## Release history

### 0.23.4

Direct local calls to a sidecar host now receive a full MCP `CallToolResult`, because the sidecar wraps its `tools/call` response in `content` (dcc-mcp/dcc-mcp-core#2998). `DCC_MCP_CLI_REQUIRE_GATEWAY` is no longer needed to route around the bare envelope. The bundled Core also centralizes the registry location and reads the legacy temp registry read-only while the shared `~/.dcc-mcp/registry-live` is in use (dcc-mcp/dcc-mcp-core#3054). The adapter catalog pins `dcc-mcp-nuke` 0.21.1.

### 0.23.3

Resuming a task with an explicit instance ID now returns `instance_unavailable` if that instance has lost its registration. Concurrent requests for the same project share a single host launch. The Python package reports the same version as its wheel metadata.

### 0.23.2

On Unix the updater preserves executable access permissions. After applying a staged update, the CLI restarts the installed executable and forwards the original arguments and exit status. The shared Core 0.22.2 updater tracks the CLI product version so the replacement runs the command once.

On Linux, upgrade standalone installations of 0.23.0 and 0.23.1 using the official install script above. Those updaters can leave the replacement without execute permission and report `No such file or directory` when restarting. Running the installer again restores both command names. Use `--install-dir` to select the existing installation directory.

### 0.23.1

The standard Linux x86-64 binaries, update manifest and Python wheel use the Ubuntu 22.04 build baseline. Both CLI names start on Ubuntu 22.04 with glibc 2.35. Existing standalone installations can run `dccmcp update` to stage the compatible release.

### 0.23.0

The `dcc-mcp-cli` Python distribution follows the standalone CLI release line. Its platform wheels provide both console entry points.

Both `dccmcp` and `dcc-mcp-cli` expose the migrated Core CLI commands, including install, verify, uninstall, host, components, feedback and record/replay. The CLI consumes the shared Core SDK from its pinned release. Use `dccmcp mcp` for direct MCP sessions and `dccmcp cua -- <args>` to forward to an independently installed CUA executable.

The CLI and server follow separate version lines. `dccmcp update` checks the CLI repository, downloads the matching executable and verifies its digest. A subsequent operational invocation applies the staged update. Version, help and read-only inspection preserve pending updates. Use `--no-update-maintenance` to suppress background maintenance in a bundled installation.

### 0.21.3

This release aligns the bundled adapter catalog with Core `0.22.0` and keeps
CLI product discovery and installation plans on the same released versions.
The release validation also exercises the catalog-backed install plan for each
first-party adapter.

### 0.21.2

This release completes the post-boundary CLI maintenance flow.

- `dccmcp update` performs the normal CLI self-update. It checks the official
  release manifest, verifies SHA-256, and stages the next launch.
- `dccmcp --auto-update ...` enables the best-effort update before an ordinary
  command.
- `dccmcp cua -- ...` forwards arguments to the independently released
  `dcc-cua` runtime without embedding its SDK or host lifecycle.

The `dcc-mcp-cli` executable remains a compatibility alias. The DCC-CUA
runtime keeps its own version line and release process.

### 0.21.0 (breaking boundary change)

Version 0.21.0 moved the command-line control plane into this dedicated
repository. This is a breaking product boundary for installations that used
the CLI shipped from `dcc-mcp-core`.

- `dccmcp` is the primary executable name.
- `dcc-mcp-cli` remains as a compatibility binary for existing automation.
- New installations must use the installer and release assets from this
  repository.
- Core remains the source for shared runtime libraries, gateway/server
  contracts, and the `dcc-mcp-server` runtime.
- `dcc-cua` remains an independent runtime. The CLI forwards to it through
  `dccmcp cua --` and does not embed its SDK or host lifecycle.

Existing scripts can keep invoking `dcc-mcp-cli`. Update their installation
source to `https://github.com/dcc-mcp/dcc-mcp-cli` before removing the old Core
CLI package.
