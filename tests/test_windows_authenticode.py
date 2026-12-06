"""Tests for the Windows Authenticode signing and verification gate in dcc-mcp-cli."""

from __future__ import annotations

import csv
import hashlib
import importlib.util
import io
import json
from pathlib import Path
import struct
import sys
import zipfile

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
    build = release["jobs"]["build"]
    sign_step = next(s for s in build["steps"] if s.get("name") == "Sign Windows CLI binaries")
    verify_step = next(
        s for s in build["steps"] if s.get("name") == "Verify signed Windows CLI artifacts"
    )

    # Credentials and publisher identity must be wired into both steps.
    for step in (sign_step, verify_step):
        env = step["env"]
        assert "secrets.WINDOWS_SIGNING_PFX_BASE64" in env["WINDOWS_SIGNING_PFX_BASE64"]
        assert "vars.WINDOWS_SIGNING_PUBLISHER" in env["WINDOWS_SIGNING_PUBLISHER"]
        assert "vars.WINDOWS_SIGNING_PROVIDER" in env["WINDOWS_SIGNING_PROVIDER"]
        assert "vars.AZURE_SIGNING_PROFILE" in env["AZURE_SIGNING_PROFILE"]
        assert "secrets.SIGNPATH_API_TOKEN" in env["SIGNPATH_API_TOKEN"]
    assert "--publisher" in sign_step["run"]
    assert "--thumbprint" in sign_step["run"]
    assert "--publisher" in verify_step["run"]
    assert "--thumbprint" in verify_step["run"]

    # Hosted providers need client initialization/login or a submission job.
    step_names = [s.get("name", "") for s in build["steps"]]
    assert "Initialize Azure Trusted Signing client" in step_names
    assert "Submit Windows CLI binaries to SignPath" in step_names

    steps_text = "\n".join(s.get("run", "") for s in build["steps"])
    assert "scripts/release/windows_authenticode.py sign-pe" in steps_text
    assert "scripts/release/windows_authenticode.py verify-pe" in steps_text
    assert "scripts/release/windows_authenticode.py verify-zip" in steps_text
    assert "scripts/release/windows_authenticode.py verify-wheel" in steps_text
    assert "--require-signing" in steps_text


class TestTimestampProtocol:
    """RFC 3161 timestamp protocol detection (P2 review finding)."""

    @pytest.mark.parametrize(
        ("text", "expected"),
        [
            ("Timestamp Protocol: RFC3161", auth.RFC3161_PROTOCOL),
            ("Timestamp Protocol : RFC 3161", auth.RFC3161_PROTOCOL),
            ("1.3.6.1.4.1.311.3.3.1", auth.RFC3161_PROTOCOL),
            ("Timestamp Protocol: Authenticode", auth.LEGACY_TIMESTAMP_PROTOCOL),
            ("1.3.6.1.4.1.311.3.2.1", auth.LEGACY_TIMESTAMP_PROTOCOL),
            ("unrecognized output", auth.UNKNOWN_TIMESTAMP_PROTOCOL),
            (None, auth.NO_TIMESTAMP_PROTOCOL),
            ("", auth.NO_TIMESTAMP_PROTOCOL),
        ],
    )
    def test_classify_timestamp_protocol(self, text: str | None, expected: str) -> None:
        assert auth.classify_timestamp_protocol(text) == expected

    def test_rfc3161_timestamp_oid_is_not_misclassified_as_legacy(self) -> None:
        # The legacy OID is a prefix of the RFC 3161 OID; RFC 3161 must win.
        assert (
            auth.classify_timestamp_protocol("1.3.6.1.4.1.311.3.3.1")
            == auth.RFC3161_PROTOCOL
        )

    def test_verify_pe_rejects_legacy_timestamp(self, monkeypatch: pytest.MonkeyPatch, tmp_path: Path) -> None:
        exe = tmp_path / "dccmcp.exe"
        exe.write_bytes(b"MZ-signed")
        monkeypatch.setattr(
            auth,
            "_run_powershell_json",
            lambda _script: {
                "Status": "Valid",
                "StatusMessage": "OK",
                "SignerSubject": "CN=Example",
                "SignerThumbprint": "AABB",
                "HasTimestamp": True,
            },
        )
        monkeypatch.setattr(
            auth, "_signtool_timestamp_output", lambda _path: "Timestamp Protocol: Authenticode"
        )
        with pytest.raises(auth.SignatureVerificationError, match="RFC 3161 is required"):
            auth.verify_pe_signature(exe, require_timestamp=True)

    def test_verify_pe_accepts_rfc3161_timestamp(self, monkeypatch: pytest.MonkeyPatch, tmp_path: Path) -> None:
        exe = tmp_path / "dccmcp.exe"
        exe.write_bytes(b"MZ-signed")
        monkeypatch.setattr(
            auth,
            "_run_powershell_json",
            lambda _script: {
                "Status": "Valid",
                "StatusMessage": "OK",
                "SignerSubject": "CN=Example",
                "SignerThumbprint": "AABB",
                "HasTimestamp": True,
            },
        )
        monkeypatch.setattr(
            auth, "_signtool_timestamp_output", lambda _path: "Timestamp Protocol: RFC3161"
        )
        status = auth.verify_pe_signature(exe, require_timestamp=True)
        assert status.timestamp_protocol == auth.RFC3161_PROTOCOL

    def test_verify_pe_rejects_missing_timestamp(self, monkeypatch: pytest.MonkeyPatch, tmp_path: Path) -> None:
        exe = tmp_path / "dccmcp.exe"
        exe.write_bytes(b"MZ-signed")
        monkeypatch.setattr(
            auth,
            "_run_powershell_json",
            lambda _script: {
                "Status": "Valid",
                "StatusMessage": "OK",
                "SignerSubject": "CN=Example",
                "SignerThumbprint": "AABB",
                "HasTimestamp": False,
            },
        )
        with pytest.raises(auth.SignatureVerificationError, match="missing a timestamp"):
            auth.verify_pe_signature(exe, require_timestamp=True)


def _write_wheel(path: Path, *, with_payload: bool) -> str:
    """Build a synthetic wrapper wheel; return the embedded member name."""
    member = "dcc-mcp-cli.exe"
    with zipfile.ZipFile(path, "w", zipfile.ZIP_DEFLATED) as zf:
        if with_payload:
            # The EXE exists only inside the nested payload archive.
            payload_bytes = io.BytesIO()
            with zipfile.ZipFile(payload_bytes, "w", zipfile.ZIP_DEFLATED) as inner:
                inner.writestr(member, b"MZ-embedded")
            archive = "dcc-mcp-cli-1.2.3-windows-x86_64.zip"
            zf.writestr(
                f"dcc_mcp_cli-1.2.3.data/purelib/dcc_mcp_cli/{auth.PAYLOAD_DIR_NAME}/{archive}",
                payload_bytes.getvalue(),
            )
            manifest = {
                "schema_version": 1,
                "distribution": "dcc-mcp-cli",
                "version": "1.2.3",
                "platform": "windows-x86_64",
                "archive": archive,
                "archive_sha256": hashlib.sha256(payload_bytes.getvalue()).hexdigest(),
                "member": member,
            }
            zf.writestr(
                f"dcc_mcp_cli-1.2.3.data/purelib/dcc_mcp_cli/{auth.PAYLOAD_DIR_NAME}/{auth.PAYLOAD_MANIFEST}",
                json.dumps(manifest),
            )
        else:
            zf.writestr("dcc_mcp_cli/__init__.py", "")
        record = io.StringIO()
        writer = csv.writer(record, lineterminator="\n")
        for info in zf.infolist():
            if info.filename.endswith(".dist-info/RECORD"):
                continue
            digest = auth._record_digest(zf.read(info.filename))
            writer.writerow([info.filename, digest, info.file_size])
        writer.writerow(["dcc_mcp_cli-1.2.3.dist-info/RECORD", "", ""])
        zf.writestr("dcc_mcp_cli-1.2.3.dist-info/RECORD", record.getvalue())
    return member


class TestWheelPayloadScanning:
    """Wheel verification must follow the staged payload archive (P1 finding)."""

    def test_flat_wheel_without_pe_still_fails(self, tmp_path: Path) -> None:
        wheel = tmp_path / "dcc_mcp_cli-1.2.3-py3-none-win_amd64.whl"
        _write_wheel(wheel, with_payload=False)
        with pytest.raises(
            auth.SignatureVerificationError, match="expected at least one Windows PE file"
        ):
            auth.verify_wheel(wheel, require_signing=False, expect_pe=True)

    def test_payload_manifest_points_to_exact_member(self, monkeypatch: pytest.MonkeyPatch, tmp_path: Path) -> None:
        wheel = tmp_path / "dcc_mcp_cli-1.2.3-py3-none-win_amd64.whl"
        member = _write_wheel(wheel, with_payload=True)
        seen: list[str] = []

        def fake_verify(pe: Path, **_kwargs: object) -> auth.PeSignatureStatus:
            seen.append(pe.read_bytes().decode("ascii"))
            return auth.PeSignatureStatus(
                path=str(pe),
                status="Valid",
                status_message="OK",
                signer_subject=None,
                signer_thumbprint=None,
                has_timestamp=True,
                timestamp_protocol=auth.RFC3161_PROTOCOL,
            )

        monkeypatch.setattr(auth, "verify_pe_signature", fake_verify)
        result = auth.verify_wheel(wheel, require_signing=True)
        assert result["pe_count"] == 1
        assert result["verified_pes"][0]["member"] == member
        assert seen == ["MZ-embedded"]

    def test_sign_and_verify_wheel_signs_embedded_payload(self, monkeypatch: pytest.MonkeyPatch, tmp_path: Path) -> None:
        wheel = tmp_path / "dcc_mcp_cli-1.2.3-py3-none-win_amd64.whl"
        member = _write_wheel(wheel, with_payload=True)
        config = auth.SigningProviderConfig(provider="pfx", timestamp_url="http://example.invalid")

        signed: list[str] = []

        def fake_sign(paths: list[Path], _config: object) -> None:
            signed.extend(p.read_bytes().decode("ascii") for p in paths)
            for path in paths:
                path.write_bytes(b"MZ-signed")

        monkeypatch.setattr(auth, "sign_pe_files", fake_sign)
        monkeypatch.setattr(
            auth,
            "verify_pe_signature",
            lambda pe, **_kwargs: auth.PeSignatureStatus(
                path=str(pe),
                status="Valid",
                status_message="OK",
                signer_subject=None,
                signer_thumbprint=None,
                has_timestamp=True,
                timestamp_protocol=auth.RFC3161_PROTOCOL,
            ),
        )
        result = auth.sign_and_verify_wheel(wheel, config, require_signing=True)
        assert signed == ["MZ-embedded"]
        assert result["pe_count"] == 1
        # The signed bytes must be written back into the nested archive.
        with zipfile.ZipFile(wheel) as zf:
            names = [n for n in zf.namelist() if n.endswith(".zip")]
            assert len(names) == 1
            with zipfile.ZipFile(io.BytesIO(zf.read(names[0]))) as inner:
                assert inner.read(member) == b"MZ-signed"

    def test_missing_payload_archive_fails_closed(self, tmp_path: Path) -> None:
        wheel = tmp_path / "dcc_mcp_cli-1.2.3-py3-none-win_amd64.whl"
        manifest_name = (
            f"dcc_mcp_cli-1.2.3.data/purelib/dcc_mcp_cli/"
            f"{auth.PAYLOAD_DIR_NAME}/{auth.PAYLOAD_MANIFEST}"
        )
        manifest_bytes = json.dumps(
            {"archive": "missing.zip", "member": "dcc-mcp-cli.exe"}
        ).encode("utf-8")
        with zipfile.ZipFile(wheel, "w", zipfile.ZIP_DEFLATED) as zf:
            zf.writestr(manifest_name, manifest_bytes)
            record = io.StringIO()
            writer = csv.writer(record, lineterminator="\n")
            writer.writerow(
                [manifest_name, auth._record_digest(manifest_bytes), len(manifest_bytes)]
            )
            writer.writerow(["dcc_mcp_cli-1.2.3.dist-info/RECORD", "", ""])
            zf.writestr("dcc_mcp_cli-1.2.3.dist-info/RECORD", record.getvalue())
        with pytest.raises(auth.SignatureVerificationError, match="payload archive"):
            auth.verify_wheel(wheel, require_signing=True)


def _write_synthetic_signed_pe(path: Path, blob: bytes) -> None:
    """Write a minimal PE32+ file whose certificate table holds ``blob``.

    Only the header fields used by ``_authenticode_blob`` are populated; that
    keeps the timestamp-protocol tests independent of signtool/PowerShell.
    """
    header = bytearray(0x400)
    header[0:2] = b"MZ"
    struct.pack_into("<I", header, 0x3C, 0x80)  # e_lfanew
    header[0x80:0x84] = b"PE\0\0"
    coff = 0x84
    struct.pack_into("<H", header, coff + 4, 1)  # NumberOfSections
    struct.pack_into("<H", header, coff + 16, 240)  # SizeOfOptionalHeader
    optional = coff + 20
    struct.pack_into("<H", header, optional, 0x20B)  # PE32+ magic
    count_offset = optional + 108
    struct.pack_into("<I", header, count_offset, 16)  # NumberOfRvaAndSizes
    table_offset = 0x400
    cert = struct.pack("<IHH", 8 + len(blob), 0x0200, 0x0002) + blob
    struct.pack_into("<II", header, count_offset + 4 + 4 * 8, table_offset, len(cert))
    path.write_bytes(bytes(header) + cert)


class TestTimestampProtocolFromStructure:
    """RFC 3161 detection must read the OID from the signature blob, not signtool text."""

    def test_pe_protocol_reads_rfc3161_oid_from_authenticode_blob(
        self, tmp_path: Path
    ) -> None:
        pe = tmp_path / "signed.exe"
        # DER OID content octets for 1.3.6.1.4.1.311.3.3.1 (no textual marker).
        _write_synthetic_signed_pe(pe, bytes.fromhex("2b060104018237030301"))
        assert auth.pe_timestamp_protocol(pe) == auth.RFC3161_PROTOCOL

    def test_pe_protocol_rejects_legacy_timestamp_oid(self, tmp_path: Path) -> None:
        pe = tmp_path / "signed.exe"
        _write_synthetic_signed_pe(pe, bytes.fromhex("2b060104018237030201"))
        assert auth.pe_timestamp_protocol(pe) == auth.LEGACY_TIMESTAMP_PROTOCOL

    def test_pe_protocol_unknown_without_timestamp_oid(self, tmp_path: Path) -> None:
        pe = tmp_path / "signed.exe"
        _write_synthetic_signed_pe(pe, b"\x30\x00")
        assert auth.pe_timestamp_protocol(pe) == auth.UNKNOWN_TIMESTAMP_PROTOCOL

    def test_verify_pe_accepts_rfc3161_from_structure(
        self, monkeypatch: pytest.MonkeyPatch, tmp_path: Path
    ) -> None:
        pe = tmp_path / "signed.exe"
        _write_synthetic_signed_pe(pe, bytes.fromhex("2b060104018237030301"))
        monkeypatch.setattr(
            auth,
            "_run_powershell_json",
            lambda _script: {
                "Status": "Valid",
                "StatusMessage": "OK",
                "SignerSubject": "CN=Example",
                "SignerThumbprint": "AABB",
                "HasTimestamp": True,
            },
        )
        # signtool text has no RFC 3161 marker; the blob must still be accepted.
        monkeypatch.setattr(auth, "_signtool_timestamp_output", lambda _path: "The signature is timestamped")
        status = auth.verify_pe_signature(pe, require_timestamp=True)
        assert status.timestamp_protocol == auth.RFC3161_PROTOCOL

    def test_real_signed_pe_with_rfc3161_timestamp(self) -> None:
        """A real RFC 3161-signed binary must classify as RFC 3161.

        Opt in with ``DCC_MCP_TEST_SIGNED_PE`` pointing at a signed Windows PE;
        the test skips when no sample is configured (e.g. non-Windows runners).
        """
        import os
        import shutil

        configured = os.environ.get("DCC_MCP_TEST_SIGNED_PE", "").strip()
        sample = Path(configured) if configured else None
        if sample is None:
            for executable in ("pwsh", "python"):
                found = shutil.which(executable)
                if found:
                    sample = Path(found)
                    break
        if sample is None or not sample.is_file():
            pytest.skip("no signed PE sample configured for this host")
        protocol = auth.pe_timestamp_protocol(sample)
        if protocol == auth.NO_TIMESTAMP_PROTOCOL:
            pytest.skip("sample is not timestamped")
        assert protocol == auth.RFC3161_PROTOCOL


class TestRequiredSigningIdentity:
    """Signing credentials alone must not satisfy --require-signing."""

    def test_require_identity_accepts_full_identity(self) -> None:
        config = auth.SigningProviderConfig(
            provider="pfx",
            timestamp_url="http://example.invalid",
            publisher="CN=Example",
            thumbprint="AABB",
        )
        assert auth.require_identity(
            publisher=None, thumbprint=None, config=config
        ) == ("CN=Example", "AABB")

    def test_require_identity_rejects_missing_publisher(self) -> None:
        config = auth.SigningProviderConfig(
            provider="pfx",
            timestamp_url="http://example.invalid",
            thumbprint="AABB",
        )
        with pytest.raises(auth.SigningConfigurationError, match="publisher identity"):
            auth.require_identity(publisher=None, thumbprint=None, config=config)

    def test_require_identity_rejects_missing_thumbprint(self) -> None:
        config = auth.SigningProviderConfig(
            provider="pfx",
            timestamp_url="http://example.invalid",
            publisher="CN=Example",
        )
        with pytest.raises(auth.SigningConfigurationError, match="thumbprint"):
            auth.require_identity(publisher=None, thumbprint=None, config=config)

    def test_main_fails_closed_when_identity_absent(
        self, monkeypatch: pytest.MonkeyPatch, tmp_path: Path
    ) -> None:
        pe = tmp_path / "dccmcp.exe"
        pe.write_bytes(b"MZ-signed")
        monkeypatch.setattr(auth, "resolve_provider_config", lambda: None)
        assert (
            auth.main(["verify-pe", str(pe), "--require-signing"]) == 1
        )


class TestWheelPayloadDigestRefresh:
    """Re-signing a wheel must refresh the embedded archive digest."""

    def test_sign_wheel_refreshes_archive_sha256(
        self, monkeypatch: pytest.MonkeyPatch, tmp_path: Path
    ) -> None:
        wheel = tmp_path / "dcc_mcp_cli-1.2.3-py3-none-win_amd64.whl"
        member = _write_wheel(wheel, with_payload=True)
        config = auth.SigningProviderConfig(
            provider="pfx", timestamp_url="http://example.invalid"
        )

        def fake_sign(paths: list[Path], _config: object) -> None:
            for path in paths:
                path.write_bytes(b"MZ-newly-signed")

        monkeypatch.setattr(auth, "sign_pe_files", fake_sign)
        monkeypatch.setattr(
            auth,
            "verify_pe_signature",
            lambda pe, **_kwargs: auth.PeSignatureStatus(
                path=str(pe),
                status="Valid",
                status_message="OK",
                signer_subject=None,
                signer_thumbprint=None,
                has_timestamp=True,
                timestamp_protocol=auth.RFC3161_PROTOCOL,
            ),
        )
        auth.sign_and_verify_wheel(wheel, config, require_signing=True)

        with zipfile.ZipFile(wheel) as zf:
            archive_name = next(n for n in zf.namelist() if n.endswith(".zip"))
            manifest_name = next(n for n in zf.namelist() if n.endswith("/payload.json"))
            archive_bytes = zf.read(archive_name)
            payload = json.loads(zf.read(manifest_name))
            assert payload["archive_sha256"] == hashlib.sha256(archive_bytes).hexdigest()
            with zipfile.ZipFile(io.BytesIO(archive_bytes)) as inner:
                assert inner.read(member) == b"MZ-newly-signed"
