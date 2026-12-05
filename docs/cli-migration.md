# Upgrade to the standalone DCC MCP CLI

The canonical command is `dccmcp`. The standalone GitHub repository and PyPI
distribution retain the name `dcc-mcp-cli`. The standalone installer provides
both command names for existing scripts. The shell and PowerShell installers
place both copies in the same directory. The Homebrew formula is
`dcc-mcp/tap/dccmcp`. The WinGet submission uses `DccMcp.DccMcpCli` and its
availability depends on acceptance in the WinGet catalog.

## Identify what your shell selects

Inspect command resolution before launching an old executable. Some older CLI
builds can apply a previously staged update when they start.

PowerShell:

```powershell
Get-Command dccmcp,dcc-mcp-cli -All -ErrorAction SilentlyContinue |
    Select-Object Name,CommandType,Source,Path
```

Linux and macOS (Bash or Zsh):

```sh
type -a dccmcp dcc-mcp-cli
```

The first result for each name is the command the current shell selects.
Different directories can represent different installation channels or version
lines. Check the application path or package receipt before upgrading.

## Upgrade through the owning channel

- **Standalone GitHub installer:** Follow the [official installation
  instructions](../README.md#install) to download and inspect the script first.
  Run `& .\install-cli.ps1 -InstallDir 'C:\path\to\existing\bin'` or
  `sh ./install-cli.sh --install-dir /path/to/existing/bin` for an existing
  standalone installation. This also covers Linux standalone 0.23.0/0.23.1,
  which should use the installer for the first upgrade. Use the default
  directory for a fresh install. On Windows use `-NoPathUpdate` to install
  both entry points without changing the user PATH.
- **PyPI:** Run `python -m pip install --upgrade dcc-mcp-cli` with the
  interpreter that owns the existing CLI distribution. Activate its environment
  before checking command resolution.
- **Homebrew:** Run `brew upgrade dcc-mcp/tap/dccmcp`.
- **WinGet:** Confirm `winget search --id DccMcp.DccMcpCli --exact` finds an
  upstream catalog entry before using `winget upgrade --id DccMcp.DccMcpCli
  --exact`. Check [the initial submission](https://github.com/microsoft/winget-pkgs/pull/490537)
  for availability.

Open a new terminal and repeat command resolution. If another command wins on
PATH, invoke the intended executable by absolute path while you resolve
precedence. Agents should report the path selected by the shell and avoid
automatically deleting or moving a different installation.

## Verify the CLI and adapter separately

After verifying the selected executable came from your intended channel:

```sh
dccmcp --version
dccmcp --output json update check
dccmcp --output json dcc-types --offline
```

Standalone 0.23.2 and later can stage an update with `dccmcp update`.
The next operational invocation applies it. Verify each command name that
your scripts use. Updating one executable does not update copies in other
directories. Package-managed installations use their package manager.

To return a standalone installation to a known supported standalone release,
pass `-Version vX.Y.Z` or `--version vX.Y.Z` to the reviewed installer with the
same install directory. For a package-managed installation use that channel's
version policy. This replaces the CLI files. It does not reinstall the server,
alter a Maya module, or change gateway profiles and endpoint overrides such
as `DCC_MCP_BASE_URL`.

### Existing Maya installations

[Maya issue #618](https://github.com/dcc-mcp/dcc-mcp-maya/issues/618) tracks a
studio using Maya 2025 with the 0.9.45 adapter and bundled Core 0.20.52.
For that installed release, preserve the studio's known-working module and
Skill pins. Maya
[0.9.46](https://github.com/dcc-mcp/dcc-mcp-maya/releases/tag/v0.9.46) moves to
Core and Server `>=0.22.2,<0.23.0`. Use the adapter's official package and
review its install instructions for that release.

Verify the proposed install with a plan-only command before executing it.

```sh
dccmcp install --dcc-type maya --version 0.9.46 --output json
```

If the catalog rejects the version, use the owning adapter's official release
checklist while the catalog promotion is pending. A successful CLI startup or
offline catalog query only verifies the CLI. In a test environment, verify live
inventory, targeted search and a read-only tool against Maya GUI and mayapy
separately before updating studio deployments.
