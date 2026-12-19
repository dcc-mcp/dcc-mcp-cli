"""Exercise standalone installers with inert files and no live downloads."""

import hashlib
import json
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest


SCRIPTS = Path(__file__).resolve().parents[1]
PAYLOAD = b"stand-in for the CLI"
RELEASE = "https://github.com/dcc-mcp/dcc-mcp-cli/releases/download/v1.2.3"


class InstallerTests(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        self.bundle = self.root / "offline files"
        self.bundle.mkdir()
        self.bin = self.root / "bin"
        self.bin.mkdir()

    def exercise(self, platform, command, flags):
        version, directory, digest = flags
        suffix = ".exe" if platform == "windows-x86_64" else ""
        targets = [self.bin / (name + suffix) for name in ("dccmcp", "dcc-mcp-cli")]
        for target in targets:
            target.write_bytes(b"existing")
        asset = self.bundle / f"dccmcp-{platform}{suffix}"
        asset.write_bytes(PAYLOAD)
        manifest = self.bundle / f"dcc-mcp-update-manifest-{platform}.json"
        entry = {"url": f"{RELEASE}/{asset.name}", "sha256": hashlib.sha256(PAYLOAD).hexdigest()}
        manifest.write_text(json.dumps({"dccmcp": entry}, indent=2), encoding="utf-8")
        pin = hashlib.sha256(manifest.read_bytes()).hexdigest()
        offline = [directory, self.bundle.name]

        def check(args, error=None):
            result = subprocess.run(
                command + args, cwd=self.root, text=True, stdout=subprocess.PIPE,
                stderr=subprocess.STDOUT, timeout=30,
                env={**os.environ, "DCC_MCP_VERSION": "latest", "NO_COLOR": "1"},
            )
            self.assertEqual(result.returncode == 0, error is None, result.stdout)
            if error:
                self.assertIn(error.lower(), " ".join(result.stdout.lower().split()))
            for target in targets:
                self.assertEqual(target.read_bytes(), b"existing" if error else PAYLOAD)

        check([], directory)
        self.assertTrue((self.root / "requested").is_file())
        (self.root / "serve-manifest").write_bytes(manifest.read_bytes())
        check([], f"download failed for {asset.name}")
        (self.root / "requested").unlink()
        check([version, "1.2.3", digest, pin], directory)
        check(offline + [version, "1.2.3"], digest)
        check(offline + [digest, pin], version)
        check(offline + [version, "1.2.4", digest, pin], "requested release")
        args = offline + [version, "1.2.3", digest, pin]
        original = manifest.read_bytes()
        manifest.write_bytes(b"{}")
        check(args, "manifest SHA-256 mismatch")
        manifest.write_bytes(original.replace(b"github.com", b"example.invalid"))
        check(args[:-1] + [hashlib.sha256(manifest.read_bytes()).hexdigest()], "non-official")
        manifest.write_bytes(original)
        asset.write_bytes(b"tampered")
        check(args, "SHA-256 mismatch")
        asset.write_bytes(PAYLOAD)
        check(args)
        self.assertFalse((self.root / "requested").exists())

    @unittest.skipUnless(shutil.which("sh"), "requires POSIX sh")
    def test_shell(self):
        script = (SCRIPTS / "install-cli.sh").read_text(encoding="utf-8")
        (self.root / "install.sh").write_bytes(script.encode())
        wrapper = """
            PATH="$PWD/bin:/usr/bin:/bin"
            uname() { if [ "$1" = -s ]; then echo Linux; else echo x86_64; fi; }
            curl() {
                touch requested
                while [ "$#" -gt 0 ] && [ "$1" != -o ]; do shift; done
                [ -f serve-manifest ] && [ "${2##*/}" = manifest.json ] || return 22
                cp serve-manifest "$2"
            }
            . ./install.sh
        """
        self.exercise("linux-x86_64", ["sh", "-c", wrapper, "sh", "--install-dir", "bin"],
                      ("--version", "--offline-dir", "--manifest-sha256"))

    @unittest.skipUnless(shutil.which("pwsh"), "requires PowerShell")
    def test_powershell(self):
        shutil.copy(SCRIPTS / "install-cli.ps1", self.root)
        (self.root / "test.ps1").write_text("""
            $ErrorActionPreference = "Stop"
            function Invoke-WebRequest($Uri, $OutFile) {
                Set-Content requested yes
                if ($Uri -like '*.json' -and (Test-Path serve-manifest)) {
                    Copy-Item serve-manifest $OutFile
                } else { throw "offline" }
            }
            & ./install-cli.ps1 -NoPathUpdate -InstallDir ./bin @args
        """, encoding="utf-8")
        self.exercise("windows-x86_64", ["pwsh", "-NoProfile", "-File", "test.ps1"],
                      ("-Version", "-OfflineDir", "-ManifestSha256"))
