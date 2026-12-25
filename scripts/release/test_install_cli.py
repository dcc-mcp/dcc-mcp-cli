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

    def exercise(self, platform, command, flags, env_extra=None):
        version, directory, digest, mirror_flag = flags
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
        base_env = {**os.environ, "DCC_MCP_VERSION": "latest", "NO_COLOR": "1"}
        base_env.pop("DCC_MCP_DOWNLOAD_BASE_URL", None)
        base_env.pop("DCC_MCP_INSTALL_MIRROR", None)
        if env_extra:
            base_env.update(env_extra)

        def check(args, error=None, extra_env=None):
            env = dict(base_env)
            if extra_env:
                env.update(extra_env)
            result = subprocess.run(
                command + args, cwd=self.root, text=True, stdout=subprocess.PIPE,
                stderr=subprocess.STDOUT, timeout=30,
                env=env,
            )
            self.assertEqual(result.returncode == 0, error is None, result.stdout)
            if error:
                self.assertIn(error.lower(), " ".join(result.stdout.lower().split()))
            for target in targets:
                self.assertEqual(target.read_bytes(), b"existing" if error else PAYLOAD)
            return result.stdout

        check([], directory)
        self.assertTrue((self.root / "requested").is_file())
        (self.root / "serve-manifest").write_bytes(manifest.read_bytes())
        out = check([], f"download failed for {asset.name}")
        self.assertIn("unreachable", out.lower())
        (self.root / "cdn-ok").write_text("yes", encoding="utf-8")
        out = check([], "reachable (script only")
        self.assertIn("will not switch silently", out.lower())
        (self.root / "cdn-ok").unlink()

        # Explicit mirror URL validation.
        check([mirror_flag, "http://mirror.invalid/releases"], "https://")
        check([mirror_flag, "https://user:pass@mirror.invalid/releases"], "credentials")
        check([mirror_flag, "https://@mirror.invalid/releases"], "credentials")
        check([mirror_flag, "https://mirror.invalid/releases?token=1"], "query")
        check([mirror_flag, "https://mirror.invalid/releases#frag"], "fragment")

        # Mirror override with official GitHub manifest + mirror asset.
        (self.root / "mirror-asset").write_bytes(b"tampered")
        check([], "sha-256 mismatch", {"DCC_MCP_DOWNLOAD_BASE_URL": "https://mirror.invalid/releases///"})
        (self.root / "mirror-asset").write_bytes(PAYLOAD)
        out = check([], None, {"DCC_MCP_INSTALL_MIRROR": "https://mirror.invalid/releases///"})
        reqs = (self.root / "urls.log").read_text(encoding="utf-8").splitlines()
        self.assertIn(f"https://mirror.invalid/releases/download/v1.2.3/{asset.name}", reqs)
        self.assertNotIn(f"https://mirror.invalid/releases//download/v1.2.3/{asset.name}", reqs)

        # Mirror manifest requires explicit version and SHA-256 pin when GitHub manifest is unreachable.
        for target in targets:
            target.write_bytes(b"existing")
        (self.root / "serve-manifest").unlink()
        (self.root / "mirror-manifest").write_bytes(manifest.read_bytes())
        check([], "manifest-sha256" if mirror_flag.startswith("--") else "manifestsha256",
              {"DCC_MCP_DOWNLOAD_BASE_URL": "https://mirror.invalid/releases"})
        check([version, "1.2.3", digest, "0" * 64], "manifest sha-256 mismatch",
              {"DCC_MCP_DOWNLOAD_BASE_URL": "https://mirror.invalid/releases"})
        check([version, "1.2.3", digest, pin], None,
              {"DCC_MCP_DOWNLOAD_BASE_URL": "https://mirror.invalid/releases"})
        for target in targets:
            target.write_bytes(b"existing")
        (self.root / "mirror-manifest").unlink()
        (self.root / "mirror-asset").unlink()
        (self.root / "urls.log").unlink()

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
                is_head=0
                has_fail=0
                url=""
                dest=""
                while [ "$#" -gt 0 ]; do
                    case "$1" in
                        --head|-I) is_head=1; shift ;;
                        --fail|-f) has_fail=1; shift ;;
                        -o) dest="$2"; shift 2 ;;
                        https://*) url="$1"; shift ;;
                        *) shift ;;
                    esac
                done
                printf '%s\n' "$url" >> urls.log
                if [ "$is_head" -eq 1 ]; then
                    if [ "$has_fail" -eq 0 ]; then
                        return 0
                    fi
                    case "$url" in
                        https://cdn.jsdelivr.net/*) [ -f cdn-ok ] && return 0 || return 22 ;;
                    esac
                    return 22
                fi
                case "$url" in
                    https://github.com/*.json)
                        [ -f serve-manifest ] && cp serve-manifest "$dest" && return 0
                        return 22
                        ;;
                    https://mirror.invalid/*.json)
                        [ -f mirror-manifest ] && cp mirror-manifest "$dest" && return 0
                        return 22
                        ;;
                    https://mirror.invalid/*)
                        [ -f mirror-asset ] && cp mirror-asset "$dest" && return 0
                        return 22
                        ;;
                esac
                return 22
            }
            . ./install.sh
        """
        self.exercise("linux-x86_64", ["sh", "-c", wrapper, "sh", "--install-dir", "bin"],
                      ("--version", "--offline-dir", "--manifest-sha256", "--download-base-url"))

    @unittest.skipUnless(shutil.which("pwsh"), "requires PowerShell")
    def test_powershell(self):
        shutil.copy(SCRIPTS / "install-cli.ps1", self.root)
        (self.root / "test.ps1").write_text("""
            $ErrorActionPreference = "Stop"
            function Invoke-WebRequest($Uri, $OutFile, $Method, $TimeoutSec) {
                Set-Content requested yes
                Add-Content -Path urls.log -Value $Uri
                if ($Method -eq "Head") {
                    if ($Uri -like 'https://cdn.jsdelivr.net/*' -and (Test-Path cdn-ok)) {
                        return
                    }
                    throw "unreachable"
                }
                if ($Uri -like 'https://github.com/*.json' -and (Test-Path serve-manifest)) {
                    Copy-Item serve-manifest $OutFile
                    return
                }
                if ($Uri -like 'https://mirror.invalid/*.json' -and (Test-Path mirror-manifest)) {
                    Copy-Item mirror-manifest $OutFile
                    return
                }
                if ($Uri -like 'https://mirror.invalid/*' -and $Uri -notlike '*.json' -and (Test-Path mirror-asset)) {
                    Copy-Item mirror-asset $OutFile
                    return
                }
                throw "offline"
            }
            & ./install-cli.ps1 -NoPathUpdate -InstallDir ./bin @args
        """, encoding="utf-8")
        self.exercise("windows-x86_64", ["pwsh", "-NoProfile", "-File", "test.ps1"],
                      ("-Version", "-OfflineDir", "-ManifestSha256", "-DownloadBaseUrl"))
