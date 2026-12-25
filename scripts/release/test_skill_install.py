"""Unit tests for Skill CLI installer verification and CDN channel probing."""

from __future__ import annotations

import argparse
import hashlib
import http.client
import io
import json
import os
from pathlib import Path
import sys
import tempfile
import unittest
from unittest import mock
import urllib.error

SKILL_SCRIPTS = Path(__file__).resolve().parents[2] / "skills" / "dcc-mcp" / "scripts"
if str(SKILL_SCRIPTS) not in sys.path:
    sys.path.insert(0, str(SKILL_SCRIPTS))

import check_cli  # noqa: E402
import dcc_gateway  # noqa: E402

PAYLOAD = b"skill-installer-stand-in"


class _FakeResponse(io.BytesIO):
    def __init__(self, data: bytes, status: int = 200):
        super().__init__(data)
        self.status = status

    def getcode(self) -> int:
        return self.status

    def __enter__(self):
        return self

    def __exit__(self, exc_type, exc, tb):
        self.close()
        return False


class _FakeOpener:
    def __init__(self, routes: dict[str, bytes | Exception]):
        self.routes = routes
        self.requested: list[tuple[str, str]] = []

    def open(self, request, timeout=None):
        url = request.full_url if hasattr(request, "full_url") else str(request)
        method = request.get_method() if hasattr(request, "get_method") else "GET"
        self.requested.append((method, url))
        if url not in self.routes:
            raise urllib.error.URLError(f"blocked: {url}")
        outcome = self.routes[url]
        if isinstance(outcome, Exception):
            raise outcome
        return _FakeResponse(outcome)


class SkillInstallTests(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        self.bin = self.root / "bin"
        self.bin.mkdir()
        self.bundle = ("linux-x86_64", "dccmcp-linux-x86_64", "dcc-mcp-update-manifest-linux-x86_64.json")
        self.asset = self.bundle[1]
        self.manifest_name = self.bundle[2]
        self.official_asset_url = (
            f"https://github.com/dcc-mcp/dcc-mcp-cli/releases/download/v1.2.3/{self.asset}"
        )
        self.official_manifest_url = (
            f"https://github.com/dcc-mcp/dcc-mcp-cli/releases/latest/download/{self.manifest_name}"
        )
        self.manifest_bytes = json.dumps(
            {"dccmcp": {"url": self.official_asset_url, "sha256": hashlib.sha256(PAYLOAD).hexdigest()}}
        ).encode("utf-8")
        self.manifest_pin = hashlib.sha256(self.manifest_bytes).hexdigest()

    def _clear_mirror_env(self):
        env = dict(os.environ)
        env.pop("DCC_MCP_DOWNLOAD_BASE_URL", None)
        env.pop("DCC_MCP_INSTALL_MIRROR", None)
        return env

    def test_resolve_download_base_url_validation_and_precedence(self):
        with mock.patch.dict(os.environ, self._clear_mirror_env(), clear=True):
            self.assertIsNone(dcc_gateway.resolve_download_base_url())
            with mock.patch.dict(os.environ, {"DCC_MCP_INSTALL_MIRROR": "https://a.example/rel/"}):
                self.assertEqual(dcc_gateway.resolve_download_base_url(), "https://a.example/rel")
                with mock.patch.dict(os.environ, {"DCC_MCP_DOWNLOAD_BASE_URL": "https://b.example/rel/"}):
                    self.assertEqual(dcc_gateway.resolve_download_base_url(), "https://b.example/rel")
                    self.assertEqual(
                        dcc_gateway.resolve_download_base_url("https://c.example/rel/"),
                        "https://c.example/rel",
                    )
        for bad in (
            "http://mirror.example/rel",
            "https://user:pass@mirror.example/rel",
            "https://@mirror.example/rel",
            "https://mirror.example/rel?token=1",
            "https://mirror.example/rel#frag",
            "https://mirror.example/has space",
        ):
            with self.assertRaises(ValueError):
                dcc_gateway.resolve_download_base_url(bad)

    def test_https_only_redirect_handler_rejects_downgrade(self):
        handler = dcc_gateway._HttpsOnlyRedirectHandler()
        with self.assertRaises(urllib.error.URLError):
            handler.redirect_request(None, None, 302, "Found", {}, "http://downgrade.example/file")

    def test_install_cli_verifies_official_manifest_and_asset(self):
        opener = _FakeOpener({
            self.official_manifest_url: self.manifest_bytes,
            self.official_asset_url: PAYLOAD,
        })
        with mock.patch.object(dcc_gateway, "_platform_bundle", return_value=self.bundle), \
             mock.patch.object(dcc_gateway, "_https_opener", return_value=opener), \
             mock.patch.object(dcc_gateway.platform, "system", return_value="Linux"), \
             mock.patch.dict(os.environ, self._clear_mirror_env(), clear=True):
            ok, message, url = dcc_gateway.install_cli(install_dir=self.bin)
        self.assertTrue(ok, message)
        self.assertEqual(url, self.official_asset_url)
        self.assertEqual((self.bin / "dccmcp").read_bytes(), PAYLOAD)
        self.assertEqual((self.bin / "dcc-mcp-cli").read_bytes(), PAYLOAD)

    def test_install_cli_rejects_tampered_asset_and_non_official_url(self):
        (self.bin / "dccmcp").write_bytes(b"existing")
        tampered = _FakeOpener({
            self.official_manifest_url: self.manifest_bytes,
            self.official_asset_url: b"tampered",
        })
        with mock.patch.object(dcc_gateway, "_platform_bundle", return_value=self.bundle), \
             mock.patch.object(dcc_gateway, "_https_opener", return_value=tampered), \
             mock.patch.object(dcc_gateway.platform, "system", return_value="Linux"), \
             mock.patch.dict(os.environ, self._clear_mirror_env(), clear=True):
            ok, message, _ = dcc_gateway.install_cli(install_dir=self.bin)
        self.assertFalse(ok)
        self.assertIn("SHA-256 mismatch", message)
        self.assertEqual((self.bin / "dccmcp").read_bytes(), b"existing")

        bad_manifest = self.manifest_bytes.replace(b"github.com", b"example.invalid")
        bad_opener = _FakeOpener({self.official_manifest_url: bad_manifest})
        with mock.patch.object(dcc_gateway, "_platform_bundle", return_value=self.bundle), \
             mock.patch.object(dcc_gateway, "_https_opener", return_value=bad_opener), \
             mock.patch.object(dcc_gateway.platform, "system", return_value="Linux"), \
             mock.patch.dict(os.environ, self._clear_mirror_env(), clear=True):
            ok, message, _ = dcc_gateway.install_cli(install_dir=self.bin)
        self.assertFalse(ok)
        self.assertIn("non-official", message)

    def test_install_cli_mirror_modes(self):
        mirror = "https://mirror.example/releases"
        mirror_asset = f"{mirror}/download/v1.2.3/{self.asset}"
        mirror_manifest = f"{mirror}/download/v1.2.3/{self.manifest_name}"

        # Official manifest + mirror asset.
        opener = _FakeOpener({
            self.official_manifest_url: self.manifest_bytes,
            mirror_asset: PAYLOAD,
        })
        with mock.patch.object(dcc_gateway, "_platform_bundle", return_value=self.bundle), \
             mock.patch.object(dcc_gateway, "_https_opener", return_value=opener), \
             mock.patch.object(dcc_gateway.platform, "system", return_value="Linux"), \
             mock.patch.dict(os.environ, {**self._clear_mirror_env(), "DCC_MCP_INSTALL_MIRROR": mirror}, clear=True):
            ok, message, url = dcc_gateway.install_cli(install_dir=self.bin)
        self.assertTrue(ok, message)
        self.assertEqual(url, mirror_asset)

        # Mirror manifest with bad pin rejected before parsing.
        opener_pin = _FakeOpener({mirror_manifest: self.manifest_bytes, mirror_asset: PAYLOAD})
        with mock.patch.object(dcc_gateway, "_platform_bundle", return_value=self.bundle), \
             mock.patch.object(dcc_gateway, "_https_opener", return_value=opener_pin), \
             mock.patch.object(dcc_gateway.platform, "system", return_value="Linux"), \
             mock.patch.dict(os.environ, self._clear_mirror_env(), clear=True):
            ok, message, _ = dcc_gateway.install_cli(
                install_dir=self.bin,
                version="1.2.3",
                download_base_url=mirror,
                manifest_sha256="0" * 64,
            )
            self.assertFalse(ok)
            self.assertIn("manifest SHA-256 mismatch", message)

            ok, message, url = dcc_gateway.install_cli(
                install_dir=self.bin,
                version="1.2.3",
                download_base_url=mirror,
                manifest_sha256=self.manifest_pin,
            )
            self.assertTrue(ok, message)
            self.assertEqual(url, mirror_asset)

        # Mirror without pin when official manifest fails gives clear guidance.
        opener_fail = _FakeOpener({})
        with mock.patch.object(dcc_gateway, "_platform_bundle", return_value=self.bundle), \
             mock.patch.object(dcc_gateway, "_https_opener", return_value=opener_fail), \
             mock.patch.object(dcc_gateway.platform, "system", return_value="Linux"), \
             mock.patch.dict(os.environ, self._clear_mirror_env(), clear=True):
            ok, message, _ = dcc_gateway.install_cli(install_dir=self.bin, download_base_url=mirror)
        self.assertFalse(ok)
        self.assertIn("--manifest-sha256", message)

    def test_resolve_cli_and_check_cli_probe_without_switching(self):
        fake_probe = {
            "github_raw": {"url": "https://raw.githubusercontent.com/...", "scope": "installer_script", "reachable": False, "status": None},
            "jsdelivr_script_cdn": {"url": "https://cdn.jsdelivr.net/gh/dcc-mcp/dcc-mcp-cli@main/scripts/install-cli.sh", "scope": "installer_script", "reachable": True, "status": 200},
            "github_releases": {"url": "https://github.com/dcc-mcp/dcc-mcp-cli/releases/latest", "scope": "release_assets", "reachable": False, "status": None},
        }
        ns = argparse.Namespace(
            cli="dccmcp",
            ensure_cli=True,
            install_dir=str(self.bin),
            repo=dcc_gateway.DEFAULT_REPO,
            version="latest",
            download_base_url=None,
            manifest_sha256=None,
        )
        with mock.patch.object(dcc_gateway.shutil, "which", return_value=None), \
             mock.patch.object(dcc_gateway, "install_cli", return_value=(False, "download failed for manifest: offline", "https://github.com/...")), \
             mock.patch.object(dcc_gateway, "probe_download_channels", return_value=fake_probe):
            found, details = dcc_gateway.resolve_cli(ns)
        self.assertIsNone(found)
        self.assertEqual(details["channel_probe"], fake_probe)
        self.assertIn("Ask the user before switching", details["acceleration_prompt"])

        # check_cli.probe probes when CLI missing, and skips when CLI present.
        with mock.patch.object(check_cli.shutil, "which", return_value=None), \
             mock.patch.object(dcc_gateway, "probe_download_channels", return_value=fake_probe) as probe_mock, \
             mock.patch.object(dcc_gateway, "python_fallback", return_value={"instances": [], "total": 0}):
            res = check_cli.probe()
            probe_mock.assert_called_once()
            self.assertEqual(res["channel_probe"], fake_probe)
            self.assertIn("Ask the user before switching", res["acceleration_prompt"])

        with mock.patch.object(check_cli.shutil, "which", return_value="/usr/bin/dccmcp"), \
             mock.patch.object(dcc_gateway, "probe_download_channels") as probe_mock, \
             mock.patch.object(check_cli, "_run_json", return_value=(True, {"instances": [], "total": 0})):
            res = check_cli.probe()
            probe_mock.assert_not_called()
            self.assertNotIn("channel_probe", res)

        # build_acceleration_prompt stays silent when GitHub is healthy.
        healthy = {
            "github_raw": {"reachable": True},
            "jsdelivr_script_cdn": {"reachable": True},
            "github_releases": {"reachable": True},
        }
        self.assertIsNone(dcc_gateway.build_acceleration_prompt(healthy))

    def test_http_exceptions_are_handled_in_probe_and_install(self):
        probe_url = "https://cdn.jsdelivr.net/gh/dcc-mcp/dcc-mcp-cli@main/scripts/install-cli.sh"
        for exc in (http.client.BadStatusLine("bad"), http.client.IncompleteRead(b"partial")):
            opener = _FakeOpener({probe_url: exc})
            with mock.patch.object(dcc_gateway, "_https_opener", return_value=opener):
                result = dcc_gateway._probe_url(probe_url, "installer_script")
            self.assertFalse(result["reachable"])
            self.assertIsNone(result["status"])

        (self.bin / "dccmcp").write_bytes(b"existing")
        manifest_opener = _FakeOpener({self.official_manifest_url: http.client.BadStatusLine("reset")})
        with mock.patch.object(dcc_gateway, "_platform_bundle", return_value=self.bundle), \
             mock.patch.object(dcc_gateway, "_https_opener", return_value=manifest_opener), \
             mock.patch.object(dcc_gateway.platform, "system", return_value="Linux"), \
             mock.patch.dict(os.environ, self._clear_mirror_env(), clear=True):
            ok, message, _ = dcc_gateway.install_cli(install_dir=self.bin)
        self.assertFalse(ok)
        self.assertTrue(message.startswith("download failed for "))
        self.assertEqual((self.bin / "dccmcp").read_bytes(), b"existing")

        asset_opener = _FakeOpener({
            self.official_manifest_url: self.manifest_bytes,
            self.official_asset_url: http.client.IncompleteRead(b"partial"),
        })
        with mock.patch.object(dcc_gateway, "_platform_bundle", return_value=self.bundle), \
             mock.patch.object(dcc_gateway, "_https_opener", return_value=asset_opener), \
             mock.patch.object(dcc_gateway.platform, "system", return_value="Linux"), \
             mock.patch.dict(os.environ, self._clear_mirror_env(), clear=True):
            ok, message, _ = dcc_gateway.install_cli(install_dir=self.bin)
        self.assertFalse(ok)
        self.assertTrue(message.startswith("download failed for "))
        self.assertEqual((self.bin / "dccmcp").read_bytes(), b"existing")


if __name__ == "__main__":
    unittest.main()
