"""Tests for the Windows Authenticode signing and verification gate in dcc-mcp-cli."""

from __future__ import annotations

import importlib.util
from pathlib import Path
import sys

import pytest

REPO_ROOT = Path(__file__).resolve().parents[1]
MODULE_PATH = REPO_ROOT / "scripts" / "release" / "windows_authenticode.py"
_SPEC = importlib.util.spec_from_file_location("windows_authenticode_cli", MODULE_PATH)
assert _SPEC is not None and _SPEC.loader is not None
auth = importlib.util.module_from_spec(_SPEC)
sys.modules["windows_authenticode_cli"] = auth
_SPEC.loader.exec_module(auth)


def test_cli_release_fails_closed_without_signing_identity(tmp_path: Path) -> None:
    exe = tmp_path / "dccmcp.exe"
    exe.write_bytes(b"MZ-unsigned")
    assert (
        auth.sign_and_verify_pe(exe, None, require_signing=False)["signed_verified"]
        is False
    )
    with pytest.raises(
        auth.MissingSigningIdentityError, match="no approved Windows publisher identity"
    ):
        auth.sign_and_verify_pe(exe, None, require_signing=True)


def test_cli_release_workflow_wires_authenticode_gate() -> None:
    yaml = pytest.importorskip("yaml")
    release = yaml.safe_load(
        (REPO_ROOT / ".github" / "workflows" / "release.yml").read_text(
            encoding="utf-8"
        )
    )
    steps_text = "\n".join(s.get("run", "") for s in release["jobs"]["build"]["steps"])
    assert "scripts/release/windows_authenticode.py sign-pe" in steps_text
    assert "scripts/release/windows_authenticode.py verify-pe" in steps_text
    assert "scripts/release/windows_authenticode.py verify-zip" in steps_text
    assert (
        "scripts/release/windows_authenticode.py verify-wheel dist/*.whl --require-signing"
        in steps_text
    )
