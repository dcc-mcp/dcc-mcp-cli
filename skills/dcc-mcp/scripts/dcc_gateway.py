"""Cross-platform DCCMCP helper with CLI download and Python REST fallback."""

from __future__ import annotations

import argparse
import contextlib
import hashlib
import http.client
import json
import os
from pathlib import Path
import platform
import re
import shutil
import ssl
import stat
import subprocess
import tempfile
from typing import Any
import urllib.error
import urllib.parse
import urllib.request

DEFAULT_BASE_URL = "http://127.0.0.1:9765"
DEFAULT_REPO = "dcc-mcp/dcc-mcp-cli"
DEFAULT_VERSION = "latest"
OFFICIAL_SCRIPT_RAW_BASE = "https://raw.githubusercontent.com"
OFFICIAL_SCRIPT_CDN_BASE = "https://cdn.jsdelivr.net/gh"
_SHA256_RE = re.compile(r"^[0-9a-fA-F]{64}$")
_VERSION_RE = re.compile(r"^[0-9]+\.[0-9]+\.[0-9]+([.+-][0-9A-Za-z.-]+)?$")


def _json_dumps(payload: Any, *, pretty: bool = False) -> str:
    return json.dumps(payload, indent=2 if pretty else None, sort_keys=pretty)


def _run_json(argv: list[str]) -> tuple[bool, dict[str, Any]]:
    try:
        proc = subprocess.run(
            argv,
            capture_output=True,
            text=True,
            timeout=60,
            check=False,
        )
    except OSError as exc:
        return False, {"error": str(exc)}
    except subprocess.TimeoutExpired:
        return False, {"error": "command timed out"}

    if proc.returncode != 0:
        return False, {"returncode": proc.returncode, "stderr": proc.stderr.strip()}

    try:
        payload = json.loads(proc.stdout or "{}")
    except json.JSONDecodeError as exc:
        return False, {"error": f"invalid JSON output: {exc}", "stdout": proc.stdout}
    return True, payload


def _request_json(base_url: str, method: str, path: str, body: dict[str, Any] | None = None) -> dict[str, Any]:
    url = f"{base_url.rstrip('/')}{path}"
    data = None if body is None else json.dumps(body).encode("utf-8")
    request = urllib.request.Request(url, data=data, method=method)
    request.add_header("Accept", "application/json")
    if body is not None:
        request.add_header("Content-Type", "application/json")
    try:
        with urllib.request.urlopen(request, timeout=60) as response:
            text = response.read().decode("utf-8")
    except urllib.error.HTTPError as exc:
        detail = exc.read().decode("utf-8", errors="replace")
        return {"success": False, "error": "http-error", "status": exc.code, "detail": detail}
    except (urllib.error.URLError, OSError) as exc:
        return {"success": False, "error": "connection-error", "detail": str(exc)}
    if not text:
        return {}
    try:
        return json.loads(text)
    except json.JSONDecodeError as exc:
        return {"success": False, "error": "invalid-json", "detail": str(exc), "body": text}


def _platform_bundle() -> tuple[str, str, str] | None:
    system = platform.system().lower()
    machine = platform.machine().lower()
    if system == "windows" and machine in {"amd64", "x86_64"}:
        return "windows-x86_64", "dccmcp-windows-x86_64.exe", "dcc-mcp-update-manifest-windows-x86_64.json"
    if system == "linux" and machine in {"amd64", "x86_64"}:
        return "linux-x86_64", "dccmcp-linux-x86_64", "dcc-mcp-update-manifest-linux-x86_64.json"
    if system == "darwin":
        return "macos-universal2", "dccmcp-macos-universal2", "dcc-mcp-update-manifest-macos-universal2.json"
    return None


def _script_name() -> str:
    return "install-cli.ps1" if platform.system().lower() == "windows" else "install-cli.sh"


def _official_releases_url(repo: str) -> str:
    return f"https://github.com/{repo}/releases"


def _download_url(repo: str, version: str, asset: str) -> str:
    base = _official_releases_url(repo)
    if version == "latest":
        return f"{base}/latest/download/{asset}"
    normalized = version.lstrip("v")
    return f"{base}/download/v{normalized}/{asset}"


def resolve_download_base_url(override: str | None = None) -> str | None:
    """Resolve and validate an explicit HTTPS mirror base URL override."""
    raw = (
        override
        or os.environ.get("DCC_MCP_DOWNLOAD_BASE_URL")
        or os.environ.get("DCC_MCP_INSTALL_MIRROR")
        or ""
    ).strip()
    if not raw:
        return None
    trimmed = raw.rstrip("/")
    if any(ch.isspace() for ch in trimmed):
        raise ValueError("mirror URL must not contain whitespace")
    parts = urllib.parse.urlsplit(trimmed)
    if parts.scheme.lower() != "https" or not parts.hostname:
        raise ValueError("mirror URL must use https://")
    if parts.username is not None or parts.password is not None or "@" in parts.netloc:
        raise ValueError("mirror URL must not contain credentials")
    if parts.query or parts.fragment:
        raise ValueError("mirror URL must not contain query or fragment")
    return trimmed


class _HttpsOnlyRedirectHandler(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, req, fp, code, msg, headers, newurl):
        if urllib.parse.urlsplit(newurl).scheme.lower() != "https":
            raise urllib.error.URLError(f"refusing non-HTTPS redirect to {newurl}")
        return super().redirect_request(req, fp, code, msg, headers, newurl)


def _https_opener() -> urllib.request.OpenerDirector:
    ctx = ssl.create_default_context()
    if hasattr(ssl, "TLSVersion"):
        ctx.minimum_version = ssl.TLSVersion.TLSv1_2
    return urllib.request.build_opener(
        urllib.request.HTTPSHandler(context=ctx),
        _HttpsOnlyRedirectHandler(),
    )


def _download_https_file(url: str, destination: Path, timeout: float = 60.0) -> None:
    if urllib.parse.urlsplit(url).scheme.lower() != "https":
        raise ValueError("download URL must use https://")
    request = urllib.request.Request(url, method="GET")
    opener = _https_opener()
    with opener.open(request, timeout=timeout) as response, destination.open("wb") as handle:
        shutil.copyfileobj(response, handle)


def _probe_url(url: str, scope: str, timeout: float = 5.0) -> dict[str, Any]:
    request = urllib.request.Request(url, method="HEAD")
    opener = _https_opener()
    try:
        with opener.open(request, timeout=timeout) as response:
            status = getattr(response, "status", None)
            if status is None:
                status = response.getcode()
            return {"url": url, "scope": scope, "reachable": 200 <= int(status or 200) < 400, "status": status}
    except urllib.error.HTTPError as exc:
        return {"url": url, "scope": scope, "reachable": False, "status": exc.code, "error": str(exc)}
    except (urllib.error.URLError, OSError, http.client.HTTPException) as exc:
        return {"url": url, "scope": scope, "reachable": False, "status": None, "error": str(exc)}


def probe_download_channels(repo: str = DEFAULT_REPO, timeout: float = 5.0) -> dict[str, Any]:
    """Probe official GitHub endpoints and the jsDelivr script CDN without switching."""
    script = _script_name()
    return {
        "github_raw": _probe_url(
            f"{OFFICIAL_SCRIPT_RAW_BASE}/{repo}/main/scripts/{script}",
            "installer_script",
            timeout=timeout,
        ),
        "jsdelivr_script_cdn": _probe_url(
            f"{OFFICIAL_SCRIPT_CDN_BASE}/{repo}@main/scripts/{script}",
            "installer_script",
            timeout=timeout,
        ),
        "github_releases": _probe_url(
            f"{_official_releases_url(repo)}/latest",
            "release_assets",
            timeout=timeout,
        ),
    }


def build_acceleration_prompt(probe_result: dict[str, Any]) -> str | None:
    """Return a user-consent prompt when a CDN line is reachable and GitHub is not."""
    cdn = probe_result.get("jsdelivr_script_cdn") or {}
    raw = probe_result.get("github_raw") or {}
    releases = probe_result.get("github_releases") or {}
    if not cdn.get("reachable"):
        return None
    if raw.get("reachable") and releases.get("reachable"):
        return None
    return (
        f"GitHub download is unreachable, but the official jsDelivr script CDN ({cdn.get('url')}) is reachable. "
        "Ask the user before switching (jsDelivr serves the installer script only, not release binaries). "
        "For release binaries, supply an explicit HTTPS mirror via DCC_MCP_DOWNLOAD_BASE_URL / DCC_MCP_INSTALL_MIRROR "
        "or use verified offline recovery; no public proxy mirror is built in."
    )


def _sha256_file(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as handle:
        for chunk in iter(lambda: handle.read(65536), b""):
            digest.update(chunk)
    return digest.hexdigest().lower()


def _unlink_quietly(path: Path) -> None:
    with contextlib.suppress(OSError):
        if path.exists():
            path.unlink()


def install_cli(
    *,
    install_dir: Path,
    repo: str = DEFAULT_REPO,
    version: str = DEFAULT_VERSION,
    download_base_url: str | None = None,
    manifest_sha256: str | None = None,
) -> tuple[bool, str, str | None]:
    """Download DCCMCP, verify SHA-256 against the official manifest, and install."""
    bundle = _platform_bundle()
    if bundle is None:
        return False, "unsupported platform for release asset", None
    _platform_name, asset, manifest_name = bundle

    try:
        mirror_base = resolve_download_base_url(download_base_url)
    except ValueError as exc:
        return False, f"invalid mirror configuration: {exc}", None

    requested_version = version.lstrip("v")
    if version != "latest" and not _VERSION_RE.match(requested_version):
        return False, f"invalid release version: {version}", None

    pinned_digest = (manifest_sha256 or "").strip().lower()
    if pinned_digest:
        if not mirror_base or version == "latest" or not _SHA256_RE.match(pinned_digest):
            return (
                False,
                "mirror manifest verification requires an explicit version, download base URL, and 64-hex manifest SHA-256",
                None,
            )

    official_releases = _official_releases_url(repo)
    manifest_from_mirror = bool(mirror_base and pinned_digest)
    if manifest_from_mirror:
        manifest_url = f"{mirror_base}/download/v{requested_version}/{manifest_name}"
    else:
        manifest_url = _download_url(repo, version, manifest_name)

    install_dir.mkdir(parents=True, exist_ok=True)
    windows = platform.system().lower() == "windows"
    suffix = ".exe" if windows else ""
    target = install_dir / f"dccmcp{suffix}"
    compatibility_target = install_dir / f"dcc-mcp-cli{suffix}"

    fd_manifest, manifest_tmp_name = tempfile.mkstemp(prefix="dccmcp-manifest-", suffix=".json")
    os.close(fd_manifest)
    manifest_tmp = Path(manifest_tmp_name)
    fd_asset, asset_tmp_name = tempfile.mkstemp(prefix="dccmcp-", suffix=suffix)
    os.close(fd_asset)
    asset_tmp = Path(asset_tmp_name)

    try:
        try:
            _download_https_file(manifest_url, manifest_tmp)
        except (urllib.error.URLError, OSError, ValueError, http.client.HTTPException) as exc:
            extra = ""
            if mirror_base and not manifest_from_mirror:
                extra = " (fetching a manifest from the mirror requires an explicit --version and --manifest-sha256)"
            return False, f"download failed for {manifest_name}: {exc}{extra}", manifest_url

        if manifest_from_mirror and _sha256_file(manifest_tmp) != pinned_digest:
            return False, "manifest SHA-256 mismatch", manifest_url

        try:
            manifest_data = json.loads(manifest_tmp.read_text(encoding="utf-8"))
        except (OSError, ValueError) as exc:
            return False, f"invalid release manifest: {exc}", manifest_url

        entry = manifest_data.get("dccmcp") or manifest_data.get("dcc-mcp-cli")
        if not isinstance(entry, dict):
            return False, "official release manifest has no CLI entry", manifest_url
        asset_url = str(entry.get("url") or "")
        expected_sha256 = str(entry.get("sha256") or "").lower()
        if not asset_url or not _SHA256_RE.match(expected_sha256):
            return False, "official release manifest has an incomplete or invalid CLI entry", manifest_url

        official_prefix = f"{official_releases}/download/"
        if not asset_url.startswith(official_prefix) or not asset_url.endswith(f"/{asset}"):
            return False, "official release manifest contains a non-official asset URL", manifest_url
        if manifest_from_mirror and asset_url != f"{official_releases}/download/v{requested_version}/{asset}":
            return False, "manifest does not match the requested release", manifest_url

        if mirror_base:
            asset_rel = asset_url[len(official_releases) + 1 :]
            asset_download_url = f"{mirror_base}/{asset_rel}"
        else:
            asset_download_url = asset_url

        try:
            _download_https_file(asset_download_url, asset_tmp)
        except (urllib.error.URLError, OSError, ValueError, http.client.HTTPException) as exc:
            return False, f"download failed for {asset}: {exc}", asset_download_url

        actual_sha256 = _sha256_file(asset_tmp)
        if actual_sha256 != expected_sha256:
            return False, f"SHA-256 mismatch for {asset}", asset_download_url

        if not windows:
            asset_tmp.chmod(asset_tmp.stat().st_mode | stat.S_IXUSR | stat.S_IXGRP | stat.S_IXOTH)
        shutil.move(str(asset_tmp), str(target))
        shutil.copyfile(str(target), str(compatibility_target))
        return True, str(target), asset_download_url
    finally:
        _unlink_quietly(manifest_tmp)
        _unlink_quietly(asset_tmp)


def resolve_cli(args: argparse.Namespace) -> tuple[str | None, dict[str, Any]]:
    """Find the CLI; optionally install it from official releases or an explicit mirror."""
    requested = args.cli
    candidates = [requested]
    if requested == "dccmcp":
        candidates.append("dcc-mcp-cli")
    found = None
    for candidate in candidates:
        found = shutil.which(candidate)
        if found:
            break
    details: dict[str, Any] = {"cli": args.cli, "cli_path": found, "installed": False}
    if found:
        return found, details

    if not args.ensure_cli:
        return None, details

    install_dir = Path(args.install_dir).expanduser()
    ok, message, url = install_cli(
        install_dir=install_dir,
        repo=args.repo,
        version=args.version,
        download_base_url=getattr(args, "download_base_url", None),
        manifest_sha256=getattr(args, "manifest_sha256", None),
    )
    details.update({"install_attempted": True, "install_ok": ok, "install_message": message, "download_url": url})
    if not ok:
        if message.startswith("download failed"):
            probe_result = probe_download_channels(repo=args.repo)
            details["channel_probe"] = probe_result
            prompt = build_acceleration_prompt(probe_result)
            if prompt:
                details["acceleration_prompt"] = prompt
        return None, details
    details["installed"] = True
    return message, details


def cli_args_for(command: str, args: argparse.Namespace) -> list[str]:
    """Build DCCMCP argv for a command."""
    argv = [args.cli_path, "--base-url", args.base_url, command]
    if command == "search":
        if args.query:
            argv.extend(["--query", args.query])
        if args.dcc_type:
            argv.extend(["--dcc-type", args.dcc_type])
        if args.limit is not None:
            argv.extend(["--limit", str(args.limit)])
    elif command == "describe":
        argv.append(args.tool_slug)
    elif command == "call":
        argv.extend([args.tool_slug, "--json", args.json])
        if args.meta_json:
            argv.extend(["--meta-json", args.meta_json])
    return argv


def python_fallback(command: str, args: argparse.Namespace) -> dict[str, Any]:
    """Execute the gateway workflow via Python stdlib REST calls."""
    if command == "health":
        return _request_json(args.base_url, "GET", "/v1/healthz")
    if command == "list":
        return _request_json(args.base_url, "GET", "/v1/instances")
    if command == "search":
        body: dict[str, Any] = {}
        if args.query:
            body["query"] = args.query
        if args.dcc_type:
            body["dcc_type"] = args.dcc_type
        if args.limit is not None:
            body["limit"] = args.limit
        return _request_json(args.base_url, "POST", "/v1/search", body)
    if command == "describe":
        return _request_json(
            args.base_url,
            "POST",
            "/v1/describe",
            {"tool_slug": args.tool_slug, "include_schema": True},
        )
    if command == "call":
        try:
            arguments = json.loads(args.json)
        except json.JSONDecodeError as exc:
            return {"success": False, "error": "--json must be valid JSON", "detail": str(exc)}
        body = {"tool_slug": args.tool_slug, "arguments": arguments}
        if args.meta_json:
            try:
                body["meta"] = json.loads(args.meta_json)
            except json.JSONDecodeError as exc:
                return {"success": False, "error": "--meta-json must be valid JSON", "detail": str(exc)}
        return _request_json(args.base_url, "POST", "/v1/call", body)
    raise ValueError(f"unsupported command: {command}")


def run_command(command: str, args: argparse.Namespace) -> dict[str, Any]:
    """Prefer DCCMCP, optionally install it, then fall back to Python REST."""
    cli_path, cli_details = resolve_cli(args)
    if cli_path:
        args.cli_path = cli_path
        ok, payload = _run_json(cli_args_for(command, args))
        if ok:
            return payload
        cli_details["cli_error"] = payload

    fallback_payload = python_fallback(command, args)
    if isinstance(fallback_payload, dict):
        fallback_payload.setdefault("_transport", "python-stdlib-rest")
        fallback_payload.setdefault("_cli", cli_details)
    return fallback_payload


def build_parser() -> argparse.ArgumentParser:
    """Create the helper CLI parser."""
    parser = argparse.ArgumentParser(description="DCCMCP gateway helper with CLI-first execution.")
    parser.add_argument("--base-url", default=os.environ.get("DCC_MCP_BASE_URL") or DEFAULT_BASE_URL)
    parser.add_argument("--cli", default="dccmcp")
    parser.add_argument("--ensure-cli", action="store_true", help="Download DCCMCP from GitHub if it is missing")
    parser.add_argument(
        "--install-dir",
        default=os.environ.get("DCC_MCP_INSTALL_DIR") or str(Path.home() / ".local" / "bin"),
    )
    parser.add_argument("--repo", default=os.environ.get("DCC_MCP_REPO") or DEFAULT_REPO)
    parser.add_argument("--version", default=os.environ.get("DCC_MCP_VERSION") or DEFAULT_VERSION)
    parser.add_argument(
        "--download-base-url",
        default=os.environ.get("DCC_MCP_DOWNLOAD_BASE_URL") or os.environ.get("DCC_MCP_INSTALL_MIRROR"),
        help="Explicit HTTPS release mirror base URL override",
    )
    parser.add_argument(
        "--manifest-sha256",
        default=None,
        help="64-hex SHA-256 of the official release manifest (required when fetching manifest from a mirror)",
    )
    parser.add_argument("--pretty", action="store_true")
    sub = parser.add_subparsers(dest="command", required=True)

    sub.add_parser("health")
    sub.add_parser("list")

    search = sub.add_parser("search")
    search.add_argument("--query")
    search.add_argument("--dcc-type")
    search.add_argument("--limit", type=int)

    describe = sub.add_parser("describe")
    describe.add_argument("tool_slug")

    call = sub.add_parser("call")
    call.add_argument("tool_slug")
    call.add_argument("--json", default="{}")
    call.add_argument("--meta-json")
    return parser


def main() -> int:
    """CLI entry point."""
    args = build_parser().parse_args()
    payload = run_command(args.command, args)
    print(_json_dumps(payload, pretty=args.pretty))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
