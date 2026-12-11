"""Tests for the Windows Authenticode signing and verification gate in dcc-mcp-cli."""

from __future__ import annotations

import csv
import hashlib
import importlib.util
import io
import json
from pathlib import Path
import struct
import subprocess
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


def _signed_pe_candidates(*names: str) -> list[Path]:
    """Collect real signed-PE candidates from the environment or local host.

    A nonempty Authenticode blob alone does not prove a sample is timestamped:
    a locally built or legacy-signed executable can carry a signature with no
    RFC 3161 token. Callers must still confirm timestamp presence before
    asserting on timestamp-protocol detection.
    """
    import os
    import shutil

    configured = os.environ.get("DCC_MCP_TEST_SIGNED_PE", "").strip()
    if configured:
        return [Path(configured)]
    if sys.platform != "win32":
        return []
    candidates: list[Path] = []
    for name in names:
        found = shutil.which(name)
        if found:
            candidates.append(Path(found))
    return candidates


def _first_signed_pe(candidates: list[Path]) -> Path | None:
    """Pick the first candidate that actually carries an Authenticode blob."""
    return next(
        (p for p in candidates if p.is_file() and auth._authenticode_blob(p)),
        None,
    )


def _probe_payload(
    *,
    status: str = "Valid",
    subject: str = "CN=Example",
    thumbprint: str = "AABB",
    has_timestamp: bool = True,
    protocol: str = auth.RFC3161_PROTOCOL,
    chain: list[str] | None = None,
    verification: str = auth.TIMESTAMP_VERIFICATION_SIGNATURE,
) -> dict:
    """Build a signer-probe payload matching the PowerShell inspection script."""
    return {
        "Status": status,
        "StatusMessage": "OK",
        "SignerSubject": subject,
        "SignerThumbprint": thumbprint,
        "HasTimestamp": has_timestamp,
        "SignerChainThumbprints": chain if chain is not None else [thumbprint],
        "SignerTimestampProtocol": protocol,
        "TimestampVerification": verification,
    }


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
    # The SignPath action downloads a GitHub Actions artifact, so the build
    # job needs read access to Actions in addition to its other permissions.
    assert build["permissions"]["actions"] == "read"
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

    # Each individual verification command must require signatures; the flag
    # must not leak in from another step's sign-pe invocation. Commands use
    # shell line continuations, so split the step into per-command blocks.
    import re

    verify_script = verify_step["run"]
    blocks = re.split(r"(?=python scripts/release/windows_authenticode\.py )", verify_script)
    for command in ("verify-pe", "verify-zip", "verify-wheel"):
        block = next(b for b in blocks if f"windows_authenticode.py {command}" in b)
        assert "--require-signing" in block, f"{command} lacks --require-signing"
        assert "verify_args" in block, f"{command} lacks publisher/thumbprint pin"

    # SignPath's Action consumes an uploaded GitHub artifact ID, not local paths.
    submit = next(
        s for s in build["steps"] if s.get("name") == "Submit Windows CLI binaries to SignPath"
    )
    upload = next(
        s for s in build["steps"] if s.get("name") == "Upload unsigned Windows CLI binaries for SignPath"
    )
    assert upload["uses"].startswith("actions/upload-artifact@")
    assert submit["uses"] == "signpath/github-action-submit-signing-request@v1"
    assert "github-artifact-id" in submit["with"]
    assert "output-artifact-directory" in submit["with"]
    assert "artifact-path" not in submit["with"]

    steps_text = "\n".join(s.get("run", "") for s in build["steps"])
    assert "scripts/release/windows_authenticode.py sign-pe" in steps_text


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
            lambda _script: _probe_payload(
                subject="CN=Example", thumbprint="AABB",
                has_timestamp=True, protocol=auth.LEGACY_TIMESTAMP_PROTOCOL,
            ),
        )
        with pytest.raises(auth.SignatureVerificationError, match="RFC 3161 is required"):
            auth.verify_pe_signature(exe, require_timestamp=True)

    def test_verify_pe_accepts_rfc3161_timestamp(self, monkeypatch: pytest.MonkeyPatch, tmp_path: Path) -> None:
        exe = tmp_path / "dccmcp.exe"
        exe.write_bytes(b"MZ-signed")
        monkeypatch.setattr(
            auth,
            "_run_powershell_json",
            lambda _script: _probe_payload(
                subject="CN=Example", thumbprint="AABB",
                has_timestamp=True, protocol=auth.RFC3161_PROTOCOL,
            ),
        )
        status = auth.verify_pe_signature(exe, require_timestamp=True)
        assert status.timestamp_protocol == auth.RFC3161_PROTOCOL

    def test_verify_pe_rejects_missing_timestamp(self, monkeypatch: pytest.MonkeyPatch, tmp_path: Path) -> None:
        exe = tmp_path / "dccmcp.exe"
        exe.write_bytes(b"MZ-signed")
        monkeypatch.setattr(
            auth,
            "_run_powershell_json",
            lambda _script: _probe_payload(
                subject="CN=Example", thumbprint="AABB",
                has_timestamp=False,
            ),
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


def _der_oid(oid_hex: str) -> bytes:
    """Wrap OID content octets in a DER OBJECT IDENTIFIER TLV."""
    value = bytes.fromhex(oid_hex)
    return bytes((0x06, len(value))) + value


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
        _write_synthetic_signed_pe(pe, _der_oid("2b060104018237030301"))
        assert auth.pe_timestamp_protocol(pe) == auth.RFC3161_PROTOCOL

    def test_pe_protocol_rejects_legacy_timestamp_oid(self, tmp_path: Path) -> None:
        pe = tmp_path / "signed.exe"
        _write_synthetic_signed_pe(pe, _der_oid("2b060104018237030201"))
        assert auth.pe_timestamp_protocol(pe) == auth.LEGACY_TIMESTAMP_PROTOCOL

    def test_pe_protocol_unknown_without_timestamp_oid(self, tmp_path: Path) -> None:
        pe = tmp_path / "signed.exe"
        _write_synthetic_signed_pe(pe, b"\x30\x00")
        assert auth.pe_timestamp_protocol(pe) == auth.UNKNOWN_TIMESTAMP_PROTOCOL

    def test_pe_protocol_non_pe_has_no_authenticode_blob(self, tmp_path: Path) -> None:
        """A non-PE binary cannot carry an Authenticode timestamp blob.

        This reproduces the Linux runner case where auto-discovered ``pwsh``
        is an ELF executable: no certificate table can be parsed from it.
        """
        elf = tmp_path / "python"
        elf.write_bytes(b"\x7fELF-not-a-pe")
        assert auth._authenticode_blob(elf) == b""

    def test_verify_pe_accepts_rfc3161_from_structure(
        self, monkeypatch: pytest.MonkeyPatch, tmp_path: Path
    ) -> None:
        pe = tmp_path / "signed.exe"
        _write_synthetic_signed_pe(pe, _der_oid("2b060104018237030301"))
        monkeypatch.setattr(
            auth,
            "_run_powershell_json",
            lambda _script: _probe_payload(
                subject="CN=Example", thumbprint="AABB",
                has_timestamp=True,
            ),
        )
        # The signer-bound probe reports the token protocol, independent of
        # any signtool textual marker.
        status = auth.verify_pe_signature(pe, require_timestamp=True)
        assert status.timestamp_protocol == auth.RFC3161_PROTOCOL

    def test_real_signed_pe_with_rfc3161_timestamp(self) -> None:
        """A real RFC 3161-signed binary must classify as RFC 3161.

        Opt in with ``DCC_MCP_TEST_SIGNED_PE`` pointing at a signed Windows PE;
        the test skips when no sample is configured (e.g. non-Windows runners).
        """
        candidates = _signed_pe_candidates("pwsh", "python")
        # Select the first candidate that actually carries a signed PE blob;
        # a locally built ``python.exe`` may be unsigned even on Windows.
        sample = _first_signed_pe(candidates)
        if sample is None:
            pytest.skip("no signed PE sample available on this host")
        # Check timestamp presence independently of the protocol parser: a
        # nonempty blob does not imply a timestamp, and ``pe_timestamp_protocol``
        # returns 'unknown' (not 'none') for a signed but untimestamped PE.
        probe = auth._run_powershell_json(auth._signer_probe_script(str(sample)))
        if not probe.get("HasTimestamp"):
            pytest.skip("sample is not timestamped")
        # Keep the assertion for a confirmed timestamped sample so a parser
        # regression still fails the test rather than silently skipping.
        assert auth.pe_timestamp_protocol(sample) == auth.RFC3161_PROTOCOL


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
        self, monkeypatch: pytest.MonkeyPatch, tmp_path: Path, capsys: pytest.CaptureFixture
    ) -> None:
        pe = tmp_path / "dccmcp.exe"
        pe.write_bytes(b"MZ-signed")
        monkeypatch.setattr(auth, "resolve_provider_config", lambda: None)
        monkeypatch.setattr(
            auth, "resolve_verification_identity", lambda: (None, None)
        )

        def fail_if_verified(*_args: object, **_kwargs: object) -> None:
            pytest.fail("verify-pe must stop on missing identity before verifying")

        monkeypatch.setattr(auth, "verify_pe_signature", fail_if_verified)
        assert auth.main(["verify-pe", str(pe), "--require-signing"]) == 1
        assert "publisher identity" in capsys.readouterr().err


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


def _rewrite_wheel_manifest(wheel: Path, mutate) -> None:
    """Rewrite payload.json in a wheel and refresh RECORD so only the digest check can fail."""
    with zipfile.ZipFile(wheel, "r") as zf:
        members = {info.filename: zf.read(info.filename) for info in zf.infolist()}
    manifest_name = next(n for n in members if n.endswith(f"/{auth.PAYLOAD_MANIFEST}"))
    payload = json.loads(members[manifest_name])
    mutate(payload)
    members[manifest_name] = json.dumps(payload).encode("utf-8")
    record_name = next(n for n in members if n.endswith(".dist-info/RECORD"))
    record = io.StringIO()
    writer = csv.writer(record, lineterminator="\n")
    for name in sorted(n for n in members if n != record_name):
        writer.writerow([name, auth._record_digest(members[name]), len(members[name])])
    writer.writerow([record_name, "", ""])
    members[record_name] = record.getvalue().encode("utf-8")
    with zipfile.ZipFile(wheel, "w", zipfile.ZIP_DEFLATED) as zf:
        for name in sorted(members):
            zf.writestr(name, members[name])


class TestWheelArchiveDigestVerification:
    """The wheel gate must check the digest the launcher verifies before extraction."""

    def test_verify_wheel_rejects_stale_archive_sha256(self, tmp_path: Path) -> None:
        wheel = tmp_path / "dcc_mcp_cli-1.2.3-py3-none-win_amd64.whl"
        _write_wheel(wheel, with_payload=True)
        _rewrite_wheel_manifest(wheel, lambda payload: payload.update(archive_sha256="0" * 64))
        with pytest.raises(auth.SignatureVerificationError, match="sha256 mismatch"):
            auth.verify_wheel(wheel)

    def test_verify_wheel_rejects_missing_archive_sha256(self, tmp_path: Path) -> None:
        wheel = tmp_path / "dcc_mcp_cli-1.2.3-py3-none-win_amd64.whl"
        _write_wheel(wheel, with_payload=True)
        _rewrite_wheel_manifest(wheel, lambda payload: payload.pop("archive_sha256"))
        with pytest.raises(auth.SignatureVerificationError, match="archive_sha256"):
            auth.verify_wheel(wheel)

    @pytest.mark.parametrize(
        "mutate",
        [
            lambda payload: payload.update(
                archive_sha256=payload["archive_sha256"].upper()
            ),
            lambda payload: payload.update(
                archive_sha256=" " + payload["archive_sha256"] + " "
            ),
            lambda payload: payload.update(archive_sha256=123),
        ],
        ids=["uppercase-digest", "padded-digest", "non-string-digest"],
    )
    def test_verify_wheel_uses_launcher_digest_contract(
        self, mutate, tmp_path: Path
    ) -> None:
        """The gate must reject digests the launcher would also reject."""
        wheel = tmp_path / "dcc_mcp_cli-1.2.3-py3-none-win_amd64.whl"
        _write_wheel(wheel, with_payload=True)
        _rewrite_wheel_manifest(wheel, mutate)
        with pytest.raises(auth.SignatureVerificationError):
            auth.verify_wheel(wheel)


class TestArchiveIntegrityHardening:
    """Ambiguous archives and nested manifests must fail closed."""

    def test_duplicate_wheel_member_is_rejected(self, tmp_path: Path) -> None:
        wheel = tmp_path / "ambiguous.whl"
        with zipfile.ZipFile(wheel, "w", zipfile.ZIP_DEFLATED) as zf:
            zf.writestr("dcc_mcp_cli/__init__.py", "first")
            zf.writestr("dcc_mcp_cli/__init__.py", "second")
            zf.writestr("dcc_mcp_cli-1.2.3.dist-info/RECORD", "dcc_mcp_cli/__init__.py,,\n")
        with pytest.raises(auth.SignatureVerificationError, match="ambiguous archive member"):
            auth.verify_wheel(wheel)

    def test_windows_path_collision_is_rejected(self, tmp_path: Path) -> None:
        wheel = tmp_path / "collision.whl"
        with zipfile.ZipFile(wheel, "w", zipfile.ZIP_DEFLATED) as zf:
            zf.writestr("dcc_mcp_cli/Tool.EXE", "first")
            zf.writestr("dcc_mcp_cli/tool.exe", "second")
        with pytest.raises(auth.SignatureVerificationError, match="ambiguous archive member"):
            auth.verify_wheel(wheel)

    def test_duplicate_payload_archive_member_is_rejected(self, tmp_path: Path) -> None:
        wheel = tmp_path / "payload.whl"
        archive_name = "dcc-mcp-cli-1.2.3-windows-x86_64.zip"
        payload_bytes = io.BytesIO()
        with zipfile.ZipFile(payload_bytes, "w", zipfile.ZIP_DEFLATED) as inner:
            inner.writestr("dcc-mcp-cli.exe", b"MZ-first")
            inner.writestr("dcc-mcp-cli.exe", b"MZ-second")
        manifest_name = (
            f"dcc_mcp_cli-1.2.3.data/purelib/dcc_mcp_cli/{auth.PAYLOAD_DIR_NAME}/"
            f"{auth.PAYLOAD_MANIFEST}"
        )
        archive_member = (
            f"dcc_mcp_cli-1.2.3.data/purelib/dcc_mcp_cli/{auth.PAYLOAD_DIR_NAME}/{archive_name}"
        )
        manifest_bytes = json.dumps(
            {
                "archive": archive_name,
                "member": "dcc-mcp-cli.exe",
                "archive_sha256": hashlib.sha256(payload_bytes.getvalue()).hexdigest(),
            }
        ).encode("utf-8")
        with zipfile.ZipFile(wheel, "w", zipfile.ZIP_DEFLATED) as zf:
            zf.writestr(archive_member, payload_bytes.getvalue())
            zf.writestr(manifest_name, manifest_bytes)
            record = io.StringIO()
            writer = csv.writer(record, lineterminator="\n")
            writer.writerow([archive_member, auth._record_digest(payload_bytes.getvalue()), len(payload_bytes.getvalue())])
            writer.writerow([manifest_name, auth._record_digest(manifest_bytes), len(manifest_bytes)])
            writer.writerow(["dcc_mcp_cli-1.2.3.dist-info/RECORD", "", ""])
            zf.writestr("dcc_mcp_cli-1.2.3.dist-info/RECORD", record.getvalue())
        with pytest.raises(auth.SignatureVerificationError, match="ambiguous archive member"):
            auth.verify_wheel(wheel)

    def test_nested_payload_archive_digest_is_refreshed(
        self, monkeypatch: pytest.MonkeyPatch, tmp_path: Path
    ) -> None:
        """A nested archive reference must refresh the manifest that selected it."""
        wheel = tmp_path / "dcc_mcp_cli-1.2.3-py3-none-win_amd64.whl"
        member = "dcc-mcp-cli.exe"
        sub_dir = f"{auth.PAYLOAD_DIR_NAME}/archives"
        archive_ref = "archives/tool.zip"
        archive_member = (
            f"dcc_mcp_cli-1.2.3.data/purelib/dcc_mcp_cli/{sub_dir}/tool.zip"
        )
        manifest_name = (
            f"dcc_mcp_cli-1.2.3.data/purelib/dcc_mcp_cli/"
            f"{auth.PAYLOAD_DIR_NAME}/{auth.PAYLOAD_MANIFEST}"
        )
        payload_bytes = io.BytesIO()
        with zipfile.ZipFile(payload_bytes, "w", zipfile.ZIP_DEFLATED) as inner:
            inner.writestr(member, b"MZ-embedded")
        manifest = {
            "archive": archive_ref,
            "member": member,
            "archive_sha256": hashlib.sha256(payload_bytes.getvalue()).hexdigest(),
        }
        with zipfile.ZipFile(wheel, "w", zipfile.ZIP_DEFLATED) as zf:
            zf.writestr(archive_member, payload_bytes.getvalue())
            zf.writestr(manifest_name, json.dumps(manifest))
            record = io.StringIO()
            writer = csv.writer(record, lineterminator="\n")
            writer.writerow([archive_member, auth._record_digest(payload_bytes.getvalue()), len(payload_bytes.getvalue())])
            writer.writerow([manifest_name, auth._record_digest(json.dumps(manifest).encode()), len(json.dumps(manifest).encode())])
            writer.writerow(["dcc_mcp_cli-1.2.3.dist-info/RECORD", "", ""])
            zf.writestr("dcc_mcp_cli-1.2.3.dist-info/RECORD", record.getvalue())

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
                path=str(pe), status="Valid", status_message="OK",
                signer_subject=None, signer_thumbprint=None,
                has_timestamp=True, timestamp_protocol=auth.RFC3161_PROTOCOL,
            ),
        )
        auth.sign_and_verify_wheel(wheel, config, require_signing=True)

        with zipfile.ZipFile(wheel) as zf:
            updated = json.loads(zf.read(manifest_name))
            archive_bytes = zf.read(archive_member)
            assert updated["archive_sha256"] == hashlib.sha256(archive_bytes).hexdigest()


class TestTimestampAttributeBinding:
    """Timestamp recognition must bind to a DER OID, not arbitrary bytes."""

    def test_raw_oid_bytes_without_der_are_not_accepted(self, tmp_path: Path) -> None:
        pe = tmp_path / "spoofed.exe"
        # Bare OID content octets with no OBJECT IDENTIFIER tag/length. An
        # earlier implementation scanned for these bytes and was spoofable.
        _write_synthetic_signed_pe(pe, bytes.fromhex("2b060104018237030301"))
        assert auth.pe_timestamp_protocol(pe) == auth.UNKNOWN_TIMESTAMP_PROTOCOL

    def test_der_oid_inside_authenticode_blob_is_accepted(self, tmp_path: Path) -> None:
        pe = tmp_path / "signed.exe"
        _write_synthetic_signed_pe(pe, _der_oid("2b060104018237030301"))
        assert auth.pe_timestamp_protocol(pe) == auth.RFC3161_PROTOCOL

    def test_real_windows_signed_pe_uses_rfc3161(self) -> None:
        """A real timestamped PE must still classify as RFC 3161 with DER."""
        sample = _first_signed_pe(_signed_pe_candidates("pwsh", "git"))
        if sample is None:
            pytest.skip("no signed PE sample available on this host")
        probe = auth._run_powershell_json(auth._signer_probe_script(str(sample)))
        if not probe.get("HasTimestamp"):
            pytest.skip("sample is not timestamped on this host")
        assert auth.pe_timestamp_protocol(sample) == auth.RFC3161_PROTOCOL


class TestSignerIdentityMatching:
    """Identity checks must be exact and tolerate Azure leaf rotation."""

    def test_publisher_substring_is_rejected(self, monkeypatch: pytest.MonkeyPatch, tmp_path: Path) -> None:
        pe = tmp_path / "signed.exe"
        _write_synthetic_signed_pe(pe, _der_oid("2b060104018237030301"))
        monkeypatch.setattr(
            auth,
            "_run_powershell_json",
            lambda _script: _probe_payload(
                subject="CN=Example Labs, O=Contoso", thumbprint="AABB",
                has_timestamp=True,
            ),
        )
        with pytest.raises(auth.SignatureVerificationError, match="does not match expected"):
            auth.verify_pe_signature(pe, expected_publisher="CN=Example")

    def test_publisher_exact_match_ignores_case_and_spacing(self, monkeypatch: pytest.MonkeyPatch, tmp_path: Path) -> None:
        pe = tmp_path / "signed.exe"
        _write_synthetic_signed_pe(pe, _der_oid("2b060104018237030301"))
        monkeypatch.setattr(
            auth,
            "_run_powershell_json",
            lambda _script: _probe_payload(
                subject="CN=Example, O=Contoso", thumbprint="AABB",
                has_timestamp=True,
            ),
        )
        status = auth.verify_pe_signature(pe, expected_publisher="cn = example, o = contoso")
        assert status.status == "Valid"

    def test_internal_subject_space_is_significant(self) -> None:
        """Removing all whitespace made 'Example Labs' equal 'ExampleLabs'."""
        assert not auth._subjects_match("CN=Example Labs", "CN=ExampleLabs")
        assert not auth._subjects_match("O=Example Labs, CN=App", "O=ExampleLabs,CN=App")
        # Cosmetic spacing around separators must still be ignored.
        assert auth._subjects_match("CN=Example Labs, O=Contoso", "cn=example labs,o=contoso")

    def test_comma_inside_quoted_value_is_not_a_separator(self) -> None:
        """A quoted publisher value containing a comma must stay distinct."""
        assert not auth._subjects_match('CN="Example, Labs"', 'CN="Example,Labs"')
        assert not auth._subjects_match(
            'CN="Example, Labs", O=Contoso', 'CN="Example,Labs", O=Contoso'
        )
        # Cosmetic spacing outside quoted values is still ignored, while the
        # exact value inside the quotes is preserved verbatim.
        assert auth._subjects_match('CN = "Example, Labs" , O=Contoso', 'cn="example, labs",o=contoso')
        assert not auth._subjects_match('CN="Example, Labs"', 'CN="example,  labs"')

    def test_escaped_quotes_and_separators_are_not_syntax(self) -> None:
        """Escaped characters in a DN value stay opaque to normalization."""
        assert not auth._subjects_match(
            r'CN="Acme\, Inc"', r'CN=Acme\, Inc'
        )
        assert not auth._subjects_match(
            r'CN="Say \"Hi\""', r'CN=Say \"Hi\"'
        )

    def test_escaped_backslash_keeps_following_space(self) -> None:
        """An escape after a separator must not swallow the value's space."""
        assert not auth._subjects_match(r'CN=\ Labs', r'CN=\Labs')
        assert not auth._subjects_match(r'CN=\ Acme', r'O=\Acme, CN=\Acme')
        # A doubled backslash is one escaped backslash followed by a literal
        # space. Dropping the escape's separator-space reset collapses these
        # distinct publisher names, so keep the space significant here too.
        assert not auth._subjects_match(r'CN=\\ Labs', r'CN=\\Labs')
        assert not auth._subjects_match(r'CN=\L abs', r'CN=\Labs')

    def test_thumbprint_may_match_certificate_chain(self, monkeypatch: pytest.MonkeyPatch, tmp_path: Path) -> None:
        pe = tmp_path / "signed.exe"
        _write_synthetic_signed_pe(pe, _der_oid("2b060104018237030301"))
        # A stable Azure root/intermediate appears in the signer's X509Chain.
        root = "A1" * 20
        monkeypatch.setattr(
            auth,
            "_run_powershell_json",
            lambda _script: _probe_payload(
                subject="CN=Rotated Leaf", thumbprint="DEADBEEF",
                has_timestamp=True,
                chain=["DEADBEEF", root],
            ),
        )
        status = auth.verify_pe_signature(pe, expected_thumbprint=root)
        assert status.status == "Valid"
        assert root in status.chain_thumbprints

    def test_unrelated_thumbprint_is_rejected(self, monkeypatch: pytest.MonkeyPatch, tmp_path: Path) -> None:
        pe = tmp_path / "signed.exe"
        _write_synthetic_signed_pe(pe, _der_oid("2b060104018237030301"))
        monkeypatch.setattr(
            auth,
            "_run_powershell_json",
            lambda _script: _probe_payload(
                subject="CN=Rotated Leaf", thumbprint="DEADBEEF",
                has_timestamp=True,
            ),
        )
        with pytest.raises(auth.SignatureVerificationError, match="thumbprint"):
            auth.verify_pe_signature(pe, expected_thumbprint="BB" * 20)


class TestVerificationIdentityWithoutCredentials:
    """verify-* commands must not need signing credentials."""

    def test_verify_pe_does_not_resolve_signing_provider(self, monkeypatch: pytest.MonkeyPatch, tmp_path: Path) -> None:
        pe = tmp_path / "signed.exe"
        _write_synthetic_signed_pe(pe, _der_oid("2b060104018237030301"))
        monkeypatch.setattr(
            auth, "resolve_provider_config", lambda: (_ for _ in ()).throw(
                AssertionError("verification must not resolve signing credentials")
            )
        )
        monkeypatch.setattr(auth, "resolve_verification_identity", lambda: ("CN=Example", "AABB"))
        monkeypatch.setattr(
            auth,
            "_run_powershell_json",
            lambda _script: _probe_payload(
                subject="CN=Example", thumbprint="AABB",
                has_timestamp=True,
            ),
        )
        assert auth.main(["verify-pe", str(pe), "--require-signing"]) == 0

    def test_resolve_verification_identity_from_env(self) -> None:
        env = {
            "WINDOWS_SIGNING_PUBLISHER": "CN=Example",
            "WINDOWS_SIGNING_THUMBPRINT": "AABB",
        }
        assert auth.resolve_verification_identity(env) == ("CN=Example", "AABB")

    def test_resolve_verification_identity_uses_cert_pins(self) -> None:
        env = {"WINDOWS_SIGNING_CERT_THUMBPRINT": "CCDD"}
        assert auth.resolve_verification_identity(env) == (None, "CCDD")


class TestWheelPayloadContainment:
    """Payload archives must stay inside the wheel and be RECORD-covered."""

    def _write_wheel_with_manifest(self, wheel: Path, manifest: dict, *, with_record: bool) -> None:
        manifest_name = (
            f"dcc_mcp_cli-1.2.3.data/purelib/dcc_mcp_cli/"
            f"{auth.PAYLOAD_DIR_NAME}/{auth.PAYLOAD_MANIFEST}"
        )
        manifest_bytes = json.dumps(manifest).encode("utf-8")
        with zipfile.ZipFile(wheel, "w", zipfile.ZIP_DEFLATED) as zf:
            zf.writestr(manifest_name, manifest_bytes)
            if with_record:
                record = io.StringIO()
                writer = csv.writer(record, lineterminator="\n")
                writer.writerow([manifest_name, auth._record_digest(manifest_bytes), len(manifest_bytes)])
                writer.writerow(["dcc_mcp_cli-1.2.3.dist-info/RECORD", "", ""])
                zf.writestr("dcc_mcp_cli-1.2.3.dist-info/RECORD", record.getvalue())

    def test_absolute_archive_path_is_rejected(self, tmp_path: Path) -> None:
        wheel = tmp_path / "bad.whl"
        self._write_wheel_with_manifest(
            wheel,
            {"archive": str(tmp_path / "outside.zip"), "member": "dccmcp.exe"},
            with_record=True,
        )
        with pytest.raises(auth.SignatureVerificationError, match="inside the wheel"):
            auth.verify_wheel(wheel, require_signing=False)

    def test_uncovered_archive_is_rejected(self, tmp_path: Path) -> None:
        """A contained ZIP omitted from RECORD must fail the payload check.

        RECORD exists and covers the manifest; only the referenced archive is
        missing from it. This exercises ``_wheel_payload_archive``'s own RECORD
        membership guard rather than the generic "no RECORD" rejection.
        """
        wheel = tmp_path / "bad.whl"
        manifest_name = (
            f"dcc_mcp_cli-1.2.3.data/purelib/dcc_mcp_cli/"
            f"{auth.PAYLOAD_DIR_NAME}/{auth.PAYLOAD_MANIFEST}"
        )
        archive_name = (
            f"dcc_mcp_cli-1.2.3.data/purelib/dcc_mcp_cli/"
            f"{auth.PAYLOAD_DIR_NAME}/inside.zip"
        )
        manifest_bytes = json.dumps(
            {"archive": "inside.zip", "member": "dccmcp.exe"}
        ).encode("utf-8")
        with zipfile.ZipFile(wheel, "w", zipfile.ZIP_DEFLATED) as zf:
            zf.writestr(archive_name, b"PK-not-a-real-zip")
            zf.writestr(manifest_name, manifest_bytes)
            record = io.StringIO()
            writer = csv.writer(record, lineterminator="\n")
            # Cover the manifest but deliberately omit the archive from RECORD.
            writer.writerow([manifest_name, auth._record_digest(manifest_bytes), len(manifest_bytes)])
            writer.writerow(["dcc_mcp_cli-1.2.3.dist-info/RECORD", "", ""])
            zf.writestr("dcc_mcp_cli-1.2.3.dist-info/RECORD", record.getvalue())
        # Exercise the payload-specific RECORD guard directly: a RECORD that
        # exists but omits only the contained ZIP must still be rejected.
        unpacked = tmp_path / "unpacked"
        with zipfile.ZipFile(wheel) as zf:
            zf.extractall(unpacked)
        with pytest.raises(auth.SignatureVerificationError, match="RECORD"):
            auth._wheel_payload_archive(unpacked)

    def test_flat_and_embedded_same_name_are_both_verified(self, monkeypatch: pytest.MonkeyPatch, tmp_path: Path) -> None:
        wheel = tmp_path / "wheel.whl"
        # Rebuild the wheel from the base fixture, adding a flat PE with the
        # same name as the embedded member, covered by a single RECORD.
        base = tmp_path / "base.whl"
        member = _write_wheel(base, with_payload=True)
        flat = b"MZ-flat-unsigned"
        with zipfile.ZipFile(base, "r") as src, zipfile.ZipFile(wheel, "w", zipfile.ZIP_DEFLATED) as dst:
            for name in src.namelist():
                if name == "dcc_mcp_cli-1.2.3.dist-info/RECORD":
                    continue
                dst.writestr(name, src.read(name))
            # Put the flat PE at the wheel root with the *same* member name as
            # the embedded one. Without the distinct "_payload:" identity the
            # embedded entry would overwrite the flat one and only one would be
            # verified; this fixture makes that regression observable.
            dst.writestr("dcc-mcp-cli.exe", flat)
            record_name = "dcc_mcp_cli-1.2.3.dist-info/RECORD"
            rows = list(csv.reader(src.read(record_name).decode("utf-8").splitlines()))
            rows.insert(-1, ["dcc-mcp-cli.exe", auth._record_digest(flat), str(len(flat))])
            dst.writestr(record_name, "\n".join(",".join(row) for row in rows) + "\n")

        seen: list[bytes] = []

        def fake_verify(pe: Path, **_kwargs: object) -> auth.PeSignatureStatus:
            seen.append(pe.read_bytes())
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
        assert result["pe_count"] == 2
        assert sorted(seen) == sorted([b"MZ-flat-unsigned", b"MZ-embedded"])


class TestRealSignerChainParsing:
    """Optional real Windows PE checks for chain pinning (Windows hosts only)."""

    def test_real_signed_pe_chain_and_identity(self) -> None:
        """A real timestamped PE verifies with a stable chain cert and subject."""
        sample = _first_signed_pe(_signed_pe_candidates("pwsh", "git"))
        if sample is None:
            pytest.skip("no signed PE sample available on this host")

        data = auth._run_powershell_json(auth._signer_probe_script(str(sample)))
        chain = auth._normalized_thumbprints(data.get("SignerChainThumbprints"))
        # A signed but untimestamped binary cannot exercise the RFC 3161 gate;
        # skip rather than fail the verifier for a sample that never claimed one.
        if not data.get("HasTimestamp"):
            pytest.skip("sample is not timestamped on this host")
        # Pin a non-leaf chain certificate so the test actually exercises
        # intermediate/root matching instead of passing through the leaf check.
        leaf = auth._normalized_thumbprints([data.get("SignerThumbprint")])
        stable = sorted(chain - leaf)
        if not stable:
            pytest.skip("no non-leaf chain certificate on this host")
        pin = stable[0]
        status = auth.verify_pe_signature(
            sample,
            expected_publisher=data["SignerSubject"],
            expected_thumbprint=pin,
            require_timestamp=True,
        )
        assert status.status == "Valid"
        assert status.timestamp_protocol == auth.RFC3161_PROTOCOL
        assert pin in status.chain_thumbprints


class TestSignerBoundVerification:
    """Thumbprint pinning and timestamp binding must use the validated signer."""

    def test_signer_probe_builds_chain_from_signer_certificate(self) -> None:
        script = auth._signer_probe_script(r"C:\signed.exe")
        assert "X509Chain" in script
        assert "$chain.Build($signer)" in script
        assert "$sig.SignerCertificate" in script
        # Must not derive the chain from signtool text.
        assert "signtool" not in script.lower()

    def test_signer_probe_binds_rfc3161_to_signer_unsigned_attribute(self) -> None:
        script = auth._signer_probe_script(r"C:\signed.exe")
        assert auth._MS_RFC3161_TIMESTAMP_OID in script
        assert "$info.UnsignedAttributes" in script
        assert "$info.Certificate.Thumbprint -ne $signerThumb" in script
        assert auth._TIMESTAMPING_EKU_OID in script
        assert "SignedCms" in script
        assert "Rfc3161TimestampToken" in script
        assert "VerifySignatureForSignerInfo" in script
        assert "TimestampVerification" in script

    def test_signer_probe_ps7_requires_trusted_tsa_chain(self) -> None:
        """The PS 7 strong path must not accept an untrusted TSA certificate.

        VerifySignatureForSignerInfo proves the token signature and ESSCertID
        but does not chain the TSA to a trusted root; the probe must build and
        check that chain before marking the timestamp verified.
        """
        script = auth._signer_probe_script(r"C:\signed.exe")
        assert "VerifySignatureForSignerInfo($info, [ref]$tsaCert" in script
        assert "X509Chain" in script
        assert "$tsaChain.Build($tsaCert)" in script
        # Rejection must fail closed; an accepted token still reports 'signature'.
        assert "if ($tsaChain.Build($tsaCert))" in script
        assert "$timestampVerification = 'none'" in script
        # The TSA chain must use certificates carried in the token itself, not
        # rely on the runner's local store, and must build at the token's time
        # so a long-expired-but-valid-at-signing leaf is not falsely rejected.
        assert "$token.AsSignedCms().Certificates" in script
        assert "$tsaChain.ChainPolicy.ExtraStore.Add($c)" in script
        assert "$token.TokenInfo.Timestamp.UtcDateTime" in script

    def test_signer_probe_51_fallback_verifies_token_signature_and_binding(self) -> None:
        """The 5.1 path must not accept an EKU-bearing token on attribute presence alone."""
        script = auth._signer_probe_script(r"C:\signed.exe")
        # The token signer's signature must be verified (with chain trust), not
        # just its EKU, and the imprint must be bound to the code signature.
        assert "$tsaInfo.CheckSignature($true)" in script
        assert "$tsaInfo.CheckSignature($emptyTrustStore, $false)" in script
        assert "$info.GetSignature()" in script
        assert "Test-TokenBinding" in script
        assert "$tokenBindingValid = Test-TokenBinding" in script
        assert "if (-not $tokenSignatureValid) { continue }" in script
        assert "if ($tokenBindingValid)" in script
        # Digest comparison must be byte-wise; PowerShell -eq folds case on
        # Base64 text, which would accept a different digest as a match.
        assert "$computed[$i] -ne $hashed.Value[$i]" in script
        assert "-eq [Convert]::ToBase64String($hashed.Value)" not in script

    def test_windows_powershell_51_binds_token_to_real_signed_pe(self) -> None:
        """Exercise the 5.1 fallback against a real signed PE on Windows hosts."""
        import os
        import shutil

        configured = os.environ.get("DCC_MCP_TEST_SIGNED_PE", "").strip()
        candidates = [Path(configured)] if configured else []
        if not candidates and sys.platform == "win32":
            for name in ("pwsh", "git"):
                found = shutil.which(name)
                if found:
                    candidates.append(Path(found))
        samples = [
            path
            for path in candidates
            if path.is_file() and auth._authenticode_blob(path)
        ]
        powershell = shutil.which("powershell")
        if not samples or not powershell:
            pytest.skip("no signed PE sample or Windows PowerShell 5.1 on this host")
        # Some samples carry an authenticode timestamp whose TSA certificate has
        # expired; those are legitimately rejected by the strict probe. Try each
        # signed candidate so a stale sample does not mask a real probe crash.
        last_failure = ""
        for sample in samples:
            proc = subprocess.run(
                [
                    powershell,
                    "-NoProfile",
                    "-NonInteractive",
                    "-Command",
                    auth._signer_probe_script(str(sample.resolve())),
                ],
                capture_output=True,
                text=True,
                check=False,
            )
            if proc.returncode != 0:
                last_failure = f"probe failed for {sample.name}: {proc.stderr}"
                continue
            data = json.loads(proc.stdout.strip())
            if data["TimestampVerification"] == auth.TIMESTAMP_VERIFICATION_EKU:
                assert data["SignerTimestampProtocol"] == auth.RFC3161_PROTOCOL
                return
            last_failure = (
                f"sample {sample.name} reported TimestampVerification="
                f"{data['TimestampVerification']}"
            )
        pytest.fail(last_failure)

    def test_unverified_timestamp_token_is_rejected(
        self, monkeypatch: pytest.MonkeyPatch, tmp_path: Path
    ) -> None:
        """A raw RFC 3161 attribute without an EKU/signature binding fails closed."""
        pe = tmp_path / "signed.exe"
        _write_synthetic_signed_pe(pe, _der_oid("2b060104018237030301"))
        monkeypatch.setattr(
            auth,
            "_run_powershell_json",
            lambda _script: _probe_payload(
                subject="CN=Publisher", thumbprint="DEADBEEF",
                has_timestamp=True, protocol=auth.RFC3161_PROTOCOL,
                verification=auth.TIMESTAMP_VERIFICATION_NONE,
            ),
        )
        with pytest.raises(auth.SignatureVerificationError, match="not bound"):
            auth.verify_pe_signature(pe, require_timestamp=True)

    @pytest.mark.parametrize(
        "verification",
        [auth.TIMESTAMP_VERIFICATION_SIGNATURE, auth.TIMESTAMP_VERIFICATION_EKU],
    )
    def test_bound_timestamp_token_is_accepted(
        self, monkeypatch: pytest.MonkeyPatch, tmp_path: Path, verification: str
    ) -> None:
        """Both the strong signature check and the 5.1 EKU fallback are valid."""
        pe = tmp_path / "signed.exe"
        _write_synthetic_signed_pe(pe, _der_oid("2b060104018237030301"))
        monkeypatch.setattr(
            auth,
            "_run_powershell_json",
            lambda _script: _probe_payload(
                subject="CN=Publisher", thumbprint="DEADBEEF",
                has_timestamp=True, protocol=auth.RFC3161_PROTOCOL,
                verification=verification,
            ),
        )
        status = auth.verify_pe_signature(pe, require_timestamp=True)
        assert status.timestamp_verification == verification

    def test_tsa_thumbprint_cannot_satisfy_publisher_pin(
        self, monkeypatch: pytest.MonkeyPatch, tmp_path: Path
    ) -> None:
        """A thumbprint outside the signer's own chain is rejected.

        signtool verbose text used to mix the TSA chain into the pin set, so
        an approved TSA certificate could pass as the publisher. The probe now
        exposes only the validated signer's X509Chain thumbprints.
        """
        pe = tmp_path / "signed.exe"
        _write_synthetic_signed_pe(pe, _der_oid("2b060104018237030301"))
        signer_chain = ["DEADBEEF", "A1" * 20]
        tsa_thumb = "B2" * 20
        monkeypatch.setattr(
            auth,
            "_run_powershell_json",
            lambda _script: _probe_payload(
                subject="CN=Publisher", thumbprint="DEADBEEF",
                has_timestamp=True, chain=signer_chain,
            ),
        )
        with pytest.raises(auth.SignatureVerificationError, match="thumbprint"):
            auth.verify_pe_signature(pe, expected_thumbprint=tsa_thumb)

    def test_timestamp_token_from_other_signer_is_not_bound(
        self, monkeypatch: pytest.MonkeyPatch, tmp_path: Path
    ) -> None:
        """An unknown signer-bound protocol is rejected under --require-signing."""
        pe = tmp_path / "signed.exe"
        _write_synthetic_signed_pe(pe, b"\x30\x00")
        monkeypatch.setattr(
            auth,
            "_run_powershell_json",
            lambda _script: _probe_payload(
                subject="CN=Publisher", thumbprint="DEADBEEF",
                has_timestamp=True, protocol=auth.UNKNOWN_TIMESTAMP_PROTOCOL,
            ),
        )
        with pytest.raises(auth.SignatureVerificationError, match="RFC 3161 is required"):
            auth.verify_pe_signature(pe, require_timestamp=True)

    def test_real_signed_pe_timestamp_is_bound_to_signer(self) -> None:
        """A real signed PE's RFC 3161 token must be bound to its signer.

        Opt in with ``DCC_MCP_TEST_SIGNED_PE`` or run on Windows, where signed
        system binaries are available. Skips when no valid sample exists.
        """
        import os
        import shutil

        configured = os.environ.get("DCC_MCP_TEST_SIGNED_PE", "").strip()
        candidates = [Path(configured)] if configured else []
        if not candidates and sys.platform == "win32":
            for name in ("pwsh", "git"):
                found = shutil.which(name)
                if found:
                    candidates.append(Path(found))
        sample = next(
            (path for path in candidates if path.is_file() and auth._authenticode_blob(path)),
            None,
        )
        if sample is None:
            pytest.skip("no signed PE sample available on this host")
        # Probe the signer independently to confirm the sample actually carries
        # a timestamp. A signed-but-untimestamped binary must skip rather than
        # fail the verifier, which correctly rejects it under require_timestamp.
        data = auth._run_powershell_json(auth._signer_probe_script(str(sample)))
        if not data.get("HasTimestamp"):
            pytest.skip("sample is not timestamped on this host")
        status = auth.verify_pe_signature(sample, require_timestamp=True)
        assert status.timestamp_protocol == auth.RFC3161_PROTOCOL
        # The probe reports the concrete binding path that succeeded; both
        # the signature check (PowerShell 7+) and the EKU fallback (5.1) prove
        # the timestamp belongs to the validated signer.
        assert status.timestamp_verification in (
            auth.TIMESTAMP_VERIFICATION_SIGNATURE,
            auth.TIMESTAMP_VERIFICATION_EKU,
        )


class TestPerInvocationWheelCandidate:
    """A signing invocation must verify only the candidate it produced."""

    def test_candidate_name_is_unique_per_invocation(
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

        def fake_verify(pe: Path, **_kwargs: object) -> auth.PeSignatureStatus:
            return auth.PeSignatureStatus(
                path=str(pe), status="Valid", status_message="OK",
                signer_subject=None, signer_thumbprint=None,
                has_timestamp=True, timestamp_protocol=auth.RFC3161_PROTOCOL,
            )

        monkeypatch.setattr(auth, "sign_pe_files", fake_sign)
        monkeypatch.setattr(auth, "verify_pe_signature", fake_verify)

        # Observe the exact candidate passed to verification while retaining
        # the real wheel checks, so a fixed hard-coded candidate cannot pass.
        real_verify_wheel = auth.verify_wheel
        verified_paths: list[Path] = []

        def recording_verify_wheel(path: Path, **kwargs: object) -> dict:
            verified_paths.append(path)
            return real_verify_wheel(path, **kwargs)

        monkeypatch.setattr(auth, "verify_wheel", recording_verify_wheel)

        # A stale candidate from an earlier run must not be verified/reused.
        stale = wheel.with_name(wheel.stem + ".99999.deadbeef.signed.whl")
        stale.write_bytes(b"STALE")

        auth.sign_and_verify_wheel(wheel, config, require_signing=True)
        # Rebuild the source wheel for a second independent invocation.
        _write_wheel(wheel, with_payload=True)
        auth.sign_and_verify_wheel(wheel, config, require_signing=True)

        with zipfile.ZipFile(wheel) as zf:
            archive_name = next(n for n in zf.namelist() if n.endswith(".zip"))
            with zipfile.ZipFile(io.BytesIO(zf.read(archive_name))) as inner:
                assert inner.read(member) == b"MZ-newly-signed"
        # Each invocation verified its own fresh candidate: two distinct paths,
        # neither the original wheel nor the pre-existing stale candidate.
        assert len(verified_paths) == 2
        assert verified_paths[0] != verified_paths[1]
        assert all(p != wheel and p != stale for p in verified_paths)
        assert stale.read_bytes() == b"STALE"


class TestSigningContractGuardrails:
    """Regression guards for the production signing/staging contracts.

    These tests exercise the real production functions instead of mocking
    ``sign_pe_files`` wholesale. Without them the digest/scalar-``-Files``
    flags, the PowerShell requirement and the out-of-tree staging paths could
    be removed without failing any test.
    """

    @staticmethod
    def _azure_config() -> auth.SigningProviderConfig:
        return auth.SigningProviderConfig(
            provider="azure-trusted-signing",
            timestamp_url="http://timestamp.example.invalid",
            settings={
                "endpoint": "https://example.codesigning.azure.net",
                "account": "account",
                "profile": "profile",
                "dlib_path": "",
            },
        )

    def test_azure_powershell_script_pins_digests_and_scalar_files(
        self, monkeypatch: pytest.MonkeyPatch, tmp_path: Path
    ) -> None:
        """The noninteractive Azure path must send a scalar, digest-pinned call."""
        pe = tmp_path / "dccmcp.exe"
        pe.write_bytes(b"MZ-signed-input")
        config = self._azure_config()
        monkeypatch.delenv("AZURE_SIGNING_DLIB", raising=False)
        pwsh_stub = "pwsh-stub"
        monkeypatch.setattr(
            auth.shutil,
            "which",
            lambda name: pwsh_stub if name == "pwsh" else None,
        )
        captured: dict = {}

        def fake_run(cmd, **_kwargs):
            captured["cmd"] = cmd
            return auth.subprocess.CompletedProcess(cmd, 0, stdout="", stderr="")

        monkeypatch.setattr(auth.subprocess, "run", fake_run)
        auth.sign_pe_files([pe], config)

        cmd = captured["cmd"]
        assert cmd[0] == pwsh_stub
        script = cmd[-1]
        assert "-FileDigest SHA256" in script
        assert "-TimestampDigest SHA256" in script
        # TrustedSigning declares Files as a scalar string, not an array.
        assert "-Files '" in script
        assert "@(" not in script
        assert str(pe.resolve()) in script

    def test_azure_signing_requires_powershell(
        self, monkeypatch: pytest.MonkeyPatch, tmp_path: Path
    ) -> None:
        """Without PowerShell the signer must fail closed, not silently pass."""
        pe = tmp_path / "dccmcp.exe"
        pe.write_bytes(b"MZ-signed-input")
        config = self._azure_config()
        monkeypatch.delenv("AZURE_SIGNING_DLIB", raising=False)
        monkeypatch.setattr(auth.shutil, "which", lambda _name: None)
        calls: list = []
        monkeypatch.setattr(
            auth.subprocess, "run", lambda *args, **kwargs: calls.append(args)
        )
        with pytest.raises(auth.AuthenticodeError, match="PowerShell is required"):
            auth.sign_pe_files([pe], config)
        assert not calls

    def test_replace_zip_member_does_not_clobber_sibling(
        self, tmp_path: Path
    ) -> None:
        """Staging a rewritten ZIP must never truncate a sibling wheel member."""
        archive = tmp_path / "tool.zip"
        with zipfile.ZipFile(archive, "w") as zf:
            zf.writestr("dcc-mcp-cli.exe", b"MZ-original")
        # A wheel that also carries a ``tool.zip.tmp`` member extracts it as
        # this sibling; the old ``archive.with_suffix(...+'.tmp')`` staging
        # path would truncate and replace it.
        sibling = tmp_path / "tool.zip.tmp"
        sibling.write_bytes(b"SENTINEL")
        auth._replace_zip_member(archive, "dcc-mcp-cli.exe", b"MZ-new")
        assert sibling.read_bytes() == b"SENTINEL"
        with zipfile.ZipFile(archive) as zf:
            assert zf.read("dcc-mcp-cli.exe") == b"MZ-new"

    def test_repack_zip_does_not_clobber_sibling(
        self, tmp_path: Path
    ) -> None:
        """Repacking a candidate wheel must stage outside its directory."""
        source = tmp_path / "unpacked"
        source.mkdir()
        (source / "payload.txt").write_bytes(b"data")
        target = tmp_path / "candidate.whl"
        sentinel = tmp_path / "candidate.whl.tmp"
        sentinel.write_bytes(b"SENTINEL")
        auth._repack_zip_from_dir(source, target)
        assert sentinel.read_bytes() == b"SENTINEL"
        with zipfile.ZipFile(target) as zf:
            assert zf.read("payload.txt") == b"data"
