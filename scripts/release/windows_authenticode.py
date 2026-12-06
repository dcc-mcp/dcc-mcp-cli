#!/usr/bin/env python3
"""Windows Authenticode signing and verification gate for release artifacts.

Supports signing and post-packaging verification for:
- Standalone Windows PE files (``.exe``, ``.dll``, ``.pyd``)
- Windows Python wheels (``*.whl``), updating ``*.dist-info/RECORD`` after signing
- Deployable Windows ZIP archives (``*.zip``)

When ``--require-signing`` is set (public release jobs), missing publisher
identity / signing provider credentials or invalid/unsigned PEs fail closed.
Ordinary unsigned PR CI runs without ``--require-signing`` and skips signing
without requiring secrets.
"""

from __future__ import annotations

import argparse
import base64
import csv
from dataclasses import dataclass
import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import struct
import subprocess
import sys
import tempfile
from typing import Mapping
from typing import Sequence
import zipfile

PE_EXTENSIONS = (".exe", ".dll", ".pyd")
DEFAULT_TIMESTAMP_URL = "http://timestamp.digicert.com"
AZURE_TIMESTAMP_URL = "http://timestamp.acs.microsoft.com"
PAYLOAD_MANIFEST = "payload.json"
PAYLOAD_DIR_NAME = "_payload"
RFC3161_PROTOCOL = "RFC3161"
LEGACY_TIMESTAMP_PROTOCOL = "Authenticode"
UNKNOWN_TIMESTAMP_PROTOCOL = "unknown"
NO_TIMESTAMP_PROTOCOL = "none"

# DER-encoded OID content octets for Microsoft's timestamp attributes. These
# live inside the PKCS#7 Authenticode blob of a signed PE; `signtool verify /v`
# does not reliably print the protocol (verified against Windows SDK 10.0.28000
# on several RFC 3161 binaries), so the signature structure is authoritative.
_RFC3161_OID = bytes.fromhex("2b060104018237030301")  # 1.3.6.1.4.1.311.3.3.1
_LEGACY_TIMESTAMP_OID = bytes.fromhex("2b060104018237030201")  # 1.3.6.1.4.1.311.3.2.1
_RFC3161_TEXT_RE = re.compile(
    r"timestamp\s+protocol\s*:\s*rfc\s*3161|1\.3\.6\.1\.4\.1\.311\.3\.3\.1",
    re.IGNORECASE,
)
_LEGACY_TEXT_RE = re.compile(
    r"timestamp\s+protocol\s*:\s*authenticode|1\.3\.6\.1\.4\.1\.311\.3\.2\.1",
    re.IGNORECASE,
)


class AuthenticodeError(RuntimeError):
    """Base error for Windows Authenticode signing and verification."""


class MissingSigningIdentityError(AuthenticodeError):
    """Raised when public release signing is required but credentials are absent."""


class SigningConfigurationError(AuthenticodeError):
    """Raised when signing provider configuration is incomplete or invalid."""


class SignatureVerificationError(AuthenticodeError):
    """Raised when a PE signature, timestamp, or archive RECORD check fails."""


@dataclass(frozen=True)
class SigningProviderConfig:
    """Resolved Windows Authenticode signing provider configuration."""

    provider: str
    timestamp_url: str
    publisher: str | None = None
    thumbprint: str | None = None
    settings: dict[str, str] | None = None


@dataclass(frozen=True)
class PeSignatureStatus:
    """Parsed result from Windows Authenticode verification."""

    path: str
    status: str
    status_message: str
    signer_subject: str | None
    signer_thumbprint: str | None
    has_timestamp: bool
    timestamp_protocol: str = UNKNOWN_TIMESTAMP_PROTOCOL


def _is_pe_filename(name: str) -> bool:
    return name.lower().endswith(PE_EXTENSIONS)


def discover_pe_files(root: Path) -> list[Path]:
    """Return sorted PE files (``.exe``, ``.dll``, ``.pyd``) under ``root``."""
    if root.is_file():
        return [root] if _is_pe_filename(root.name) else []
    return sorted(p for p in root.rglob("*") if p.is_file() and _is_pe_filename(p.name))


def resolve_provider_config(
    env: Mapping[str, str] | None = None,
) -> SigningProviderConfig | None:
    """Resolve Windows Authenticode provider settings from environment variables.

    Returns ``None`` when no signing provider is configured so callers can skip
    signing in non-release CI or fail closed when ``require_signing=True``.
    """
    source = os.environ if env is None else env
    provider = source.get("WINDOWS_SIGNING_PROVIDER", "auto").strip().lower()
    publisher = source.get("WINDOWS_SIGNING_PUBLISHER", "").strip() or None
    thumbprint = source.get("WINDOWS_SIGNING_THUMBPRINT", "").strip() or None

    if provider in ("", "auto"):
        if all(
            source.get(key, "").strip()
            for key in (
                "AZURE_SIGNING_ENDPOINT",
                "AZURE_SIGNING_ACCOUNT",
                "AZURE_SIGNING_PROFILE",
            )
        ):
            provider = "azure-trusted-signing"
        elif source.get("WINDOWS_SIGNING_PFX_BASE64", "").strip():
            provider = "pfx"
        elif source.get("WINDOWS_SIGNING_CERT_THUMBPRINT", "").strip():
            provider = "cert-thumbprint"
        elif source.get("SIGNPATH_API_TOKEN", "").strip():
            provider = "signpath"
        else:
            return None

    if provider == "azure-trusted-signing":
        required = (
            "AZURE_SIGNING_ENDPOINT",
            "AZURE_SIGNING_ACCOUNT",
            "AZURE_SIGNING_PROFILE",
        )
        missing = [key for key in required if not source.get(key, "").strip()]
        if missing:
            raise SigningConfigurationError(
                f"azure-trusted-signing provider missing required variables: {', '.join(missing)}"
            )
        ts_url = (
            source.get("WINDOWS_SIGNING_TIMESTAMP_URL", "").strip()
            or AZURE_TIMESTAMP_URL
        )
        return SigningProviderConfig(
            provider="azure-trusted-signing",
            timestamp_url=ts_url,
            publisher=publisher,
            thumbprint=thumbprint,
            settings={
                "endpoint": source["AZURE_SIGNING_ENDPOINT"].strip(),
                "account": source["AZURE_SIGNING_ACCOUNT"].strip(),
                "profile": source["AZURE_SIGNING_PROFILE"].strip(),
                "dlib_path": source.get("AZURE_SIGNING_DLIB", "").strip(),
            },
        )

    if provider in ("pfx", "pkcs12"):
        missing = [
            key
            for key in ("WINDOWS_SIGNING_PFX_BASE64", "WINDOWS_SIGNING_PFX_PASSWORD")
            if not source.get(key, "").strip()
        ]
        if missing:
            raise SigningConfigurationError(
                f"pfx provider missing required variables: {', '.join(missing)}"
            )
        ts_url = (
            source.get("WINDOWS_SIGNING_TIMESTAMP_URL", "").strip()
            or DEFAULT_TIMESTAMP_URL
        )
        return SigningProviderConfig(
            provider="pfx",
            timestamp_url=ts_url,
            publisher=publisher,
            thumbprint=thumbprint,
            settings={
                "pfx_base64": source["WINDOWS_SIGNING_PFX_BASE64"].strip(),
                "pfx_password": source["WINDOWS_SIGNING_PFX_PASSWORD"],
            },
        )

    if provider == "cert-thumbprint":
        cert_sha1 = source.get("WINDOWS_SIGNING_CERT_THUMBPRINT", "").strip()
        if not cert_sha1:
            raise SigningConfigurationError(
                "cert-thumbprint provider missing WINDOWS_SIGNING_CERT_THUMBPRINT"
            )
        ts_url = (
            source.get("WINDOWS_SIGNING_TIMESTAMP_URL", "").strip()
            or DEFAULT_TIMESTAMP_URL
        )
        return SigningProviderConfig(
            provider="cert-thumbprint",
            timestamp_url=ts_url,
            publisher=publisher,
            thumbprint=thumbprint or cert_sha1,
            settings={
                "cert_thumbprint": cert_sha1,
                "use_machine_store": source.get(
                    "WINDOWS_SIGNING_MACHINE_STORE", "0"
                ).strip(),
            },
        )

    if provider == "signpath":
        required = (
            "SIGNPATH_API_TOKEN",
            "SIGNPATH_ORGANIZATION_ID",
            "SIGNPATH_PROJECT_SLUG",
            "SIGNPATH_SIGNING_POLICY_SLUG",
        )
        missing = [key for key in required if not source.get(key, "").strip()]
        if missing:
            raise SigningConfigurationError(
                f"signpath provider missing required variables: {', '.join(missing)}"
            )
        return SigningProviderConfig(
            provider="signpath",
            timestamp_url=source.get("WINDOWS_SIGNING_TIMESTAMP_URL", "").strip()
            or DEFAULT_TIMESTAMP_URL,
            publisher=publisher,
            thumbprint=thumbprint,
            settings={
                "organization_id": source["SIGNPATH_ORGANIZATION_ID"].strip(),
                "project_slug": source["SIGNPATH_PROJECT_SLUG"].strip(),
                "signing_policy_slug": source["SIGNPATH_SIGNING_POLICY_SLUG"].strip(),
            },
        )

    raise SigningConfigurationError(
        f"Unsupported WINDOWS_SIGNING_PROVIDER: {provider!r}"
    )


def find_signtool() -> Path:
    """Locate ``signtool.exe`` on PATH or in the Windows Kits SDK."""
    on_path = shutil.which("signtool.exe") or shutil.which("signtool")
    if on_path:
        return Path(on_path)

    kits_root = (
        Path(os.environ.get("PROGRAMFILES(X86)", r"C:\Program Files (x86)"))
        / "Windows Kits"
        / "10"
        / "bin"
    )
    if kits_root.is_dir():
        candidates = sorted(kits_root.glob("*/x64/signtool.exe"), reverse=True)
        if candidates:
            return candidates[0]
    raise AuthenticodeError("signtool.exe not found on PATH or under Windows Kits 10")


def _authenticode_blob(path: Path) -> bytes:
    """Return the PKCS#7 Authenticode blob embedded in a signed PE file.

    Reads the certificate table from the PE optional header's data directory
    (index 4) and returns the WIN_CERTIFICATE payload. Returns an empty blob
    when the file is not a PE or is unsigned/malformed; callers treat that as
    an unknown protocol rather than failing outright.
    """
    try:
        data = path.read_bytes()
        if data[:2] != b"MZ":
            return b""
        pe_offset = struct.unpack_from("<I", data, 0x3C)[0]
        if data[pe_offset : pe_offset + 4] != b"PE\0\0":
            return b""
        coff = pe_offset + 4
        magic = struct.unpack_from("<H", data, coff + 20)[0]
        optional = coff + 20
        count_offset = optional + (108 if magic == 0x20B else 92)
        directory_count = struct.unpack_from("<I", data, count_offset)[0]
        if directory_count < 5:
            return b""
        security = count_offset + 4 + 4 * 8
        table_offset, table_size = struct.unpack_from("<II", data, security)
        if not table_offset or not table_size or table_offset + 8 > len(data):
            return b""
        length, revision, cert_type = struct.unpack_from("<IHH", data, table_offset)
        if revision not in (0x0100, 0x0200) or cert_type != 0x0002:
            return b""
        end = min(table_offset + length, table_offset + table_size, len(data))
        if end <= table_offset + 8:
            return b""
        return data[table_offset + 8 : end]
    except (OSError, struct.error, ValueError):
        return b""


def classify_timestamp_protocol(timestamp_text: str | None) -> str:
    """Classify a timestamp protocol from textual signtool/structure output.

    Kept as a text-based helper (for fallback and for callers that already hold
    verbose output). The authoritative check is :func:`pe_timestamp_protocol`,
    which reads the OID directly from the signature structure.
    """
    if not timestamp_text:
        return NO_TIMESTAMP_PROTOCOL
    if _RFC3161_TEXT_RE.search(timestamp_text):
        return RFC3161_PROTOCOL
    if _LEGACY_TEXT_RE.search(timestamp_text):
        return LEGACY_TIMESTAMP_PROTOCOL
    return UNKNOWN_TIMESTAMP_PROTOCOL


def pe_timestamp_protocol(path: Path) -> str:
    """Determine the timestamp protocol from a signed PE's signature structure.

    ``signtool verify /v`` on Windows SDK 10.0.28000 confirms valid RFC 3161
    signatures with messages like "The signature is timestamped" but never
    prints a protocol marker. Reading the Microsoft timestamp OID from the
    Authenticode PKCS#7 blob is therefore the authoritative check; verbose
    output is used only as a fallback when the blob cannot be parsed.
    """
    blob = _authenticode_blob(path)
    if blob:
        if _RFC3161_OID in blob:
            return RFC3161_PROTOCOL
        if _LEGACY_TIMESTAMP_OID in blob:
            return LEGACY_TIMESTAMP_PROTOCOL
        # A parsed blob with no known timestamp OID cannot claim RFC 3161 even
        # if unrelated verbose text happens to mention it.
        return UNKNOWN_TIMESTAMP_PROTOCOL
    return classify_timestamp_protocol(_signtool_timestamp_output(path))


def _signtool_timestamp_output(path: Path) -> str:
    """Return verbose ``signtool verify`` output for timestamp fallback checks."""
    try:
        signtool = find_signtool()
    except AuthenticodeError:
        return ""
    proc = subprocess.run(
        [str(signtool), "verify", "/v", "/pa", str(path)],
        capture_output=True,
        text=True,
        check=False,
    )
    return f"{proc.stdout}\n{proc.stderr}"


def _run_powershell_json(script: str) -> object:
    pwsh = shutil.which("pwsh") or shutil.which("powershell")
    if not pwsh:
        raise AuthenticodeError(
            "PowerShell (pwsh or powershell) is required for Authenticode verification"
        )
    proc = subprocess.run(
        [pwsh, "-NoProfile", "-NonInteractive", "-Command", script],
        capture_output=True,
        text=True,
        check=False,
    )
    if proc.returncode != 0:
        raise AuthenticodeError(
            f"PowerShell failed ({proc.returncode}): {proc.stderr.strip() or proc.stdout.strip()}"
        )
    raw = proc.stdout.strip()
    if not raw:
        raise AuthenticodeError("PowerShell returned empty output")
    return json.loads(raw)


def verify_pe_signature(
    path: Path,
    *,
    expected_publisher: str | None = None,
    expected_thumbprint: str | None = None,
    require_timestamp: bool = True,
) -> PeSignatureStatus:
    """Verify a Windows PE file's Authenticode signature and timestamp."""
    if not path.is_file():
        raise FileNotFoundError(f"PE file not found: {path}")
    escaped = str(path.resolve()).replace("'", "''")
    ps_script = (
        f"$sig = Get-AuthenticodeSignature -LiteralPath '{escaped}'; "
        "[PSCustomObject]@{"
        "Status = [string]$sig.Status; "
        "StatusMessage = [string]$sig.StatusMessage; "
        "SignerSubject = if ($sig.SignerCertificate) { [string]$sig.SignerCertificate.Subject } else { $null }; "
        "SignerThumbprint = if ($sig.SignerCertificate) { [string]$sig.SignerCertificate.Thumbprint } else { $null }; "
        "HasTimestamp = ($null -ne $sig.TimeStamperCertificate)"
        "} | ConvertTo-Json -Compress"
    )
    data = _run_powershell_json(ps_script)
    if not isinstance(data, dict):
        raise SignatureVerificationError(f"Unexpected verification payload for {path}")

    has_timestamp = bool(data.get("HasTimestamp"))
    timestamp_protocol = pe_timestamp_protocol(path) if has_timestamp else NO_TIMESTAMP_PROTOCOL
    status = PeSignatureStatus(
        path=str(path),
        status=str(data.get("Status") or ""),
        status_message=str(data.get("StatusMessage") or ""),
        signer_subject=data.get("SignerSubject"),
        signer_thumbprint=data.get("SignerThumbprint"),
        has_timestamp=has_timestamp,
        timestamp_protocol=timestamp_protocol,
    )
    if status.status != "Valid":
        raise SignatureVerificationError(
            f"{path.name}: Authenticode status is {status.status!r} ({status.status_message})"
        )
    if require_timestamp and not status.has_timestamp:
        raise SignatureVerificationError(
            f"{path.name}: Authenticode signature is missing a timestamp"
        )
    if require_timestamp and status.timestamp_protocol != RFC3161_PROTOCOL:
        raise SignatureVerificationError(
            f"{path.name}: timestamp protocol is {status.timestamp_protocol!r}, "
            f"RFC 3161 is required"
        )
    if expected_publisher and expected_publisher not in (status.signer_subject or ""):
        raise SignatureVerificationError(
            f"{path.name}: signer subject {status.signer_subject!r} does not match expected {expected_publisher!r}"
        )
    if expected_thumbprint:
        actual_tp = (status.signer_thumbprint or "").replace(" ", "").upper()
        expected_tp = expected_thumbprint.replace(" ", "").upper()
        if actual_tp != expected_tp:
            raise SignatureVerificationError(
                f"{path.name}: signer thumbprint {actual_tp!r} does not match expected {expected_tp!r}"
            )
    return status


def sign_pe_files(paths: Sequence[Path], config: SigningProviderConfig) -> None:
    """Sign one or more Windows PE files using the resolved provider."""
    pe_paths = [Path(p) for p in paths]
    if not pe_paths:
        raise AuthenticodeError("No PE files provided to sign")

    if config.provider == "pfx":
        settings = config.settings or {}
        signtool = find_signtool()
        pfx_bytes = base64.b64decode(settings["pfx_base64"])
        with tempfile.TemporaryDirectory() as tmp:
            pfx_file = Path(tmp) / "signing.pfx"
            pfx_file.write_bytes(pfx_bytes)
            cmd = [
                str(signtool),
                "sign",
                "/fd",
                "SHA256",
                "/tr",
                config.timestamp_url,
                "/td",
                "SHA256",
                "/f",
                str(pfx_file),
                "/p",
                settings["pfx_password"],
            ] + [str(p) for p in pe_paths]
            proc = subprocess.run(cmd, capture_output=True, text=True, check=False)
            if proc.returncode != 0:
                raise AuthenticodeError(
                    f"signtool failed ({proc.returncode}): {proc.stderr.strip() or proc.stdout.strip()}"
                )
        return

    if config.provider == "cert-thumbprint":
        settings = config.settings or {}
        signtool = find_signtool()
        cmd = [
            str(signtool),
            "sign",
            "/fd",
            "SHA256",
            "/tr",
            config.timestamp_url,
            "/td",
            "SHA256",
            "/sha1",
            settings["cert_thumbprint"],
        ]
        if settings.get("use_machine_store") == "1":
            cmd.append("/sm")
        cmd.extend(str(p) for p in pe_paths)
        proc = subprocess.run(cmd, capture_output=True, text=True, check=False)
        if proc.returncode != 0:
            raise AuthenticodeError(
                f"signtool failed ({proc.returncode}): {proc.stderr.strip() or proc.stdout.strip()}"
            )
        return

    if config.provider == "azure-trusted-signing":
        settings = config.settings or {}
        dlib = settings.get("dlib_path") or os.environ.get("AZURE_SIGNING_DLIB", "")
        if dlib:
            signtool = find_signtool()
            with tempfile.TemporaryDirectory() as tmp:
                meta_path = Path(tmp) / "metadata.json"
                meta_path.write_text(
                    json.dumps(
                        {
                            "Endpoint": settings["endpoint"],
                            "CodeSigningAccountName": settings["account"],
                            "CertificateProfileName": settings["profile"],
                        }
                    ),
                    encoding="utf-8",
                )
                cmd = [
                    str(signtool),
                    "sign",
                    "/v",
                    "/fd",
                    "SHA256",
                    "/tr",
                    config.timestamp_url,
                    "/td",
                    "SHA256",
                    "/dlib",
                    dlib,
                    "/dmdf",
                    str(meta_path),
                ] + [str(p) for p in pe_paths]
                proc = subprocess.run(cmd, capture_output=True, text=True, check=False)
                if proc.returncode != 0:
                    raise AuthenticodeError(
                        f"Azure Trusted Signing signtool failed ({proc.returncode}): "
                        f"{proc.stderr.strip() or proc.stdout.strip()}"
                    )
            return
        pwsh = shutil.which("pwsh") or shutil.which("powershell")
        if not pwsh:
            raise AuthenticodeError("PowerShell is required for Invoke-TrustedSigning")
        files_literal = ", ".join(
            "'" + str(p.resolve()).replace("'", "''") + "'" for p in pe_paths
        )
        ps_script = (
            "Import-Module TrustedSigning -ErrorAction Stop; "
            f"Invoke-TrustedSigning -Endpoint '{settings['endpoint']}' "
            f"-CodeSigningAccountName '{settings['account']}' "
            f"-CertificateProfileName '{settings['profile']}' "
            f"-TimestampRfc3161 '{config.timestamp_url}' "
            f"-Files @({files_literal})"
        )
        proc = subprocess.run(
            [pwsh, "-NoProfile", "-NonInteractive", "-Command", ps_script],
            capture_output=True,
            text=True,
            check=False,
        )
        if proc.returncode != 0:
            raise AuthenticodeError(
                f"Invoke-TrustedSigning failed ({proc.returncode}): {proc.stderr.strip() or proc.stdout.strip()}"
            )
        return

    if config.provider == "signpath":
        raise AuthenticodeError(
            "SignPath signing must run in an isolated SignPath submit-signing-request job; "
            "direct local PE signing is not supported for provider='signpath'."
        )

    raise SigningConfigurationError(
        f"Unsupported signing provider: {config.provider!r}"
    )


def _record_digest(data: bytes) -> str:
    digest = hashlib.sha256(data).digest()
    encoded = base64.urlsafe_b64encode(digest).rstrip(b"=").decode("ascii")
    return f"sha256={encoded}"


def recompute_wheel_record(wheel_dir: Path) -> Path:
    """Recompute ``*.dist-info/RECORD`` for an unpacked wheel directory."""
    records = list(wheel_dir.glob("*.dist-info/RECORD"))
    if len(records) != 1:
        raise SignatureVerificationError(
            f"Expected exactly one *.dist-info/RECORD in {wheel_dir}, found {len(records)}"
        )
    record_path = records[0]
    record_rel = record_path.relative_to(wheel_dir).as_posix()

    rows: list[str] = []
    for file_path in sorted(p for p in wheel_dir.rglob("*") if p.is_file()):
        rel = file_path.relative_to(wheel_dir).as_posix()
        if rel == record_rel:
            continue
        payload = file_path.read_bytes()
        rows.append(f"{rel},{_record_digest(payload)},{len(payload)}")
    rows.append(f"{record_rel},,")
    record_path.write_bytes(("\n".join(rows) + "\n").encode("utf-8"))
    return record_path


def verify_wheel_record(wheel_path: Path) -> list[str]:
    """Verify ``*.dist-info/RECORD`` hashes and byte sizes against wheel contents."""
    errors: list[str] = []
    with zipfile.ZipFile(str(wheel_path), "r") as zf:
        names = [info.filename for info in zf.infolist() if not info.is_dir()]
        record_names = [name for name in names if name.endswith(".dist-info/RECORD")]
        if len(record_names) != 1:
            return [
                f"{wheel_path.name}: expected exactly one *.dist-info/RECORD, found {len(record_names)}"
            ]
        record_name = record_names[0]
        raw_record = zf.read(record_name).decode("utf-8")
        recorded: dict[str, tuple] = {}
        for row in csv.reader(raw_record.splitlines()):
            if not row:
                continue
            if len(row) != 3:
                errors.append(f"{wheel_path.name}: malformed RECORD row {row!r}")
                continue
            member, digest, size_str = row
            recorded[member] = (digest, size_str)

        for member in names:
            if member not in recorded:
                errors.append(
                    f"{wheel_path.name}: member {member!r} missing from RECORD"
                )
                continue
            digest, size_str = recorded[member]
            if member == record_name:
                if digest or size_str:
                    errors.append(
                        f"{wheel_path.name}: RECORD self-entry must have empty digest and size"
                    )
                continue
            payload = zf.read(member)
            expected_digest = _record_digest(payload)
            if digest != expected_digest:
                errors.append(
                    f"{wheel_path.name}: {member} digest {digest!r} != {expected_digest!r}"
                )
            if size_str != str(len(payload)):
                errors.append(
                    f"{wheel_path.name}: {member} size {size_str!r} != {len(payload)!r}"
                )

        extra = sorted(set(recorded) - set(names))
        for member in extra:
            errors.append(
                f"{wheel_path.name}: RECORD references missing member {member!r}"
            )
    return errors


def _wheel_pe_members(unpack_dir: Path, extract_dir: Path) -> list[tuple[str, Path]]:
    """Return signed PE members of a wheel, following staged payload archives.

    The CLI wrapper wheel embeds a release ZIP under ``_payload`` and records
    the executable member name in ``payload.json``. A flat scan of the unpacked
    wheel finds no PE file because the executable only exists inside that ZIP;
    verifying the wrong layer would let an unsigned binary pass a release gate.
    The referenced member is extracted to ``extract_dir`` (outside the wheel
    tree) so it can be checked like a standalone binary without contaminating
    RECORD recomputation or wheel repacking.

    Args:
        unpack_dir: Directory holding the unpacked wheel.
        extract_dir: Directory to receive PEs extracted from payload archives.

    Returns:
        Sorted ``(member_name, path)`` pairs for each PE that must be signed.

    """
    members: dict[str, Path] = {
        pe.relative_to(unpack_dir).as_posix(): pe
        for pe in discover_pe_files(unpack_dir)
    }
    payload = _wheel_payload_archive(unpack_dir)
    if payload is not None:
        archive, member_name = payload
        extract_dir.mkdir(parents=True, exist_ok=True)
        target = extract_dir / Path(member_name).name
        with zipfile.ZipFile(str(archive), "r") as zf:
            try:
                with zf.open(member_name) as source, target.open("wb") as out:
                    shutil.copyfileobj(source, out)
            except KeyError as exc:
                raise SignatureVerificationError(
                    f"wheel payload archive {archive.name!r} does not contain "
                    f"member {member_name!r}"
                ) from exc
        members[member_name] = target
    return sorted(members.items())


def _wheel_payload_archive(unpack_dir: Path) -> tuple[Path, str] | None:
    """Return ``(archive_path, member_name)`` for an embedded wheel payload."""
    manifests = sorted(
        p for p in unpack_dir.rglob(PAYLOAD_MANIFEST) if p.parent.name == PAYLOAD_DIR_NAME
    )
    for manifest in manifests:
        try:
            payload = json.loads(manifest.read_text(encoding="utf-8"))
        except (OSError, ValueError) as exc:
            raise SignatureVerificationError(
                f"cannot read wheel payload manifest {manifest.name}: {exc}"
            ) from exc
        archive_name = payload.get("archive")
        member_name = payload.get("member")
        if not isinstance(archive_name, str) or not isinstance(member_name, str):
            continue
        if not _is_pe_filename(member_name):
            continue
        archive = manifest.parent / archive_name
        if not archive.is_file():
            raise SignatureVerificationError(
                f"wheel payload archive {archive_name!r} referenced by "
                f"{manifest.name} is missing"
            )
        return archive, member_name
    return None


def _refresh_payload_digest(archive: Path) -> None:
    """Refresh ``archive_sha256`` in the payload manifest next to ``archive``.

    Re-signing a PE rewrites the embedded release ZIP; the bootstrap verifies
    the ZIP against the digest recorded in ``payload.json`` before extraction,
    so leaving the old digest would make the first launch fail. The manifest is
    rewritten in place (with sorted keys and a trailing newline) to match the
    wheel builder's format.
    """
    manifest = archive.parent / PAYLOAD_MANIFEST
    if not manifest.is_file():
        return
    try:
        payload = json.loads(manifest.read_text(encoding="utf-8"))
    except (OSError, ValueError) as exc:
        raise SignatureVerificationError(
            f"cannot read wheel payload manifest {manifest.name}: {exc}"
        ) from exc
    if not isinstance(payload, dict) or "archive_sha256" not in payload:
        return
    digest = hashlib.sha256(archive.read_bytes()).hexdigest()
    payload["archive_sha256"] = digest
    manifest.write_text(
        json.dumps(payload, indent=2, sort_keys=True) + "\n", encoding="utf-8"
    )


def _replace_zip_member(archive: Path, member: str, data: bytes) -> None:
    """Replace one member of a ZIP archive while preserving the others."""
    tmp_archive = archive.with_suffix(archive.suffix + ".tmp")
    with zipfile.ZipFile(str(archive), "r") as src:
        infos = src.infolist()
        payload = {info.filename: src.read(info.filename) for info in infos}
    if member not in payload:
        raise SignatureVerificationError(
            f"wheel payload archive {archive.name!r} does not contain member {member!r}"
        )
    payload[member] = data
    with zipfile.ZipFile(str(tmp_archive), "w", zipfile.ZIP_DEFLATED) as dst:
        for info in infos:
            dst.writestr(info, payload[info.filename])
    tmp_archive.replace(archive)


def _repack_zip_from_dir(source_dir: Path, archive_path: Path) -> None:
    tmp_archive = archive_path.with_suffix(archive_path.suffix + ".tmp")
    with zipfile.ZipFile(str(tmp_archive), "w", compression=zipfile.ZIP_DEFLATED) as zf:
        for file_path in sorted(p for p in source_dir.rglob("*") if p.is_file()):
            arcname = file_path.relative_to(source_dir).as_posix()
            zf.write(str(file_path), arcname=arcname)
    tmp_archive.replace(archive_path)


def _missing_identity_message(artifact: str) -> str:
    return (
        f"Windows Authenticode signing is required for public release artifact {artifact}, "
        "but no approved Windows publisher identity or signing provider credentials are configured "
        "(expected WINDOWS_SIGNING_PROVIDER with AZURE_SIGNING_*, WINDOWS_SIGNING_PFX_BASE64, "
        "WINDOWS_SIGNING_CERT_THUMBPRINT, or SIGNPATH_API_TOKEN)."
    )


def sign_and_verify_wheel(
    wheel_path: Path,
    config: SigningProviderConfig | None,
    *,
    require_signing: bool = False,
    expect_pe: bool = True,
    expected_publisher: str | None = None,
    expected_thumbprint: str | None = None,
) -> dict[str, object]:
    """Sign Windows PE files inside ``wheel_path``, update RECORD, and verify."""
    if not wheel_path.is_file():
        raise FileNotFoundError(f"Wheel not found: {wheel_path}")

    with tempfile.TemporaryDirectory() as tmp:
        unpack_dir = Path(tmp) / "wheel"
        with zipfile.ZipFile(str(wheel_path), "r") as zf:
            zf.extractall(str(unpack_dir))
        pe_members = _wheel_pe_members(unpack_dir, Path(tmp) / "embedded")
        if expect_pe and not pe_members:
            raise SignatureVerificationError(
                f"{wheel_path.name}: expected at least one Windows PE file, found none"
            )

        if pe_members:
            if config is None:
                if require_signing:
                    raise MissingSigningIdentityError(
                        _missing_identity_message(wheel_path.name)
                    )
            else:
                pe_paths = [path for _member, path in pe_members]
                sign_pe_files(pe_paths, config)
                payload = _wheel_payload_archive(unpack_dir)
                if payload is not None:
                    archive, member_name = payload
                    for member, path in pe_members:
                        if member == member_name:
                            _replace_zip_member(archive, member, path.read_bytes())
                    # The bootstrap checks archive_sha256 before extracting the
                    # embedded binary; refresh it after the archive changed.
                    _refresh_payload_digest(archive)
                recompute_wheel_record(unpack_dir)
                _repack_zip_from_dir(unpack_dir, wheel_path)

    return verify_wheel(
        wheel_path,
        require_signing=require_signing,
        expect_pe=expect_pe,
        expected_publisher=expected_publisher or (config.publisher if config else None),
        expected_thumbprint=expected_thumbprint
        or (config.thumbprint if config else None),
    )


def verify_wheel(
    wheel_path: Path,
    *,
    require_signing: bool = False,
    expect_pe: bool = True,
    expected_publisher: str | None = None,
    expected_thumbprint: str | None = None,
) -> dict[str, object]:
    """Verify wheel ``RECORD`` integrity and (when required) PE Authenticode signatures."""
    record_errors = verify_wheel_record(wheel_path)
    if record_errors:
        raise SignatureVerificationError("; ".join(record_errors))

    verified: list[dict[str, object]] = []
    with tempfile.TemporaryDirectory() as tmp:
        unpack_dir = Path(tmp) / "wheel"
        with zipfile.ZipFile(str(wheel_path), "r") as zf:
            zf.extractall(str(unpack_dir))
        pe_members = _wheel_pe_members(unpack_dir, Path(tmp) / "embedded")
        if expect_pe and not pe_members:
            raise SignatureVerificationError(
                f"{wheel_path.name}: expected at least one Windows PE file, found none"
            )
        if require_signing:
            for member, pe in pe_members:
                status = verify_pe_signature(
                    pe,
                    expected_publisher=expected_publisher,
                    expected_thumbprint=expected_thumbprint,
                    require_timestamp=True,
                )
                verified.append(
                    {
                        "member": member,
                        "status": status.status,
                        "signer_subject": status.signer_subject,
                        "signer_thumbprint": status.signer_thumbprint,
                        "has_timestamp": status.has_timestamp,
                        "timestamp_protocol": status.timestamp_protocol,
                    }
                )
    return {
        "artifact": wheel_path.name,
        "pe_count": len(pe_members),
        "signed_verified": require_signing,
        "verified_pes": verified,
    }


def sign_and_verify_pe(
    pe_path: Path,
    config: SigningProviderConfig | None,
    *,
    require_signing: bool = False,
    expected_publisher: str | None = None,
    expected_thumbprint: str | None = None,
) -> dict[str, object]:
    """Sign a standalone Windows PE file (if configured) and verify it."""
    if not pe_path.is_file():
        raise FileNotFoundError(f"PE file not found: {pe_path}")
    if config is None:
        if require_signing:
            raise MissingSigningIdentityError(_missing_identity_message(pe_path.name))
        return {"artifact": pe_path.name, "signed_verified": False}

    sign_pe_files([pe_path], config)
    status = verify_pe_signature(
        pe_path,
        expected_publisher=expected_publisher or config.publisher,
        expected_thumbprint=expected_thumbprint or config.thumbprint,
        require_timestamp=True,
    )
    return {
        "artifact": pe_path.name,
        "signed_verified": True,
        "signer_subject": status.signer_subject,
        "signer_thumbprint": status.signer_thumbprint,
        "has_timestamp": status.has_timestamp,
        "timestamp_protocol": status.timestamp_protocol,
    }


def verify_zip_pes(
    zip_path: Path,
    *,
    require_signing: bool = False,
    expect_pe: bool = True,
    expected_publisher: str | None = None,
    expected_thumbprint: str | None = None,
) -> dict[str, object]:
    """Verify every Windows PE inside a ZIP archive."""
    if not zip_path.is_file():
        raise FileNotFoundError(f"ZIP archive not found: {zip_path}")
    verified: list[dict[str, object]] = []
    with tempfile.TemporaryDirectory() as tmp:
        unpack_dir = Path(tmp) / "zip"
        with zipfile.ZipFile(str(zip_path), "r") as zf:
            zf.extractall(str(unpack_dir))
        pe_files = discover_pe_files(unpack_dir)
        if expect_pe and not pe_files:
            raise SignatureVerificationError(
                f"{zip_path.name}: expected at least one Windows PE file, found none"
            )
        if require_signing:
            for pe in pe_files:
                status = verify_pe_signature(
                    pe,
                    expected_publisher=expected_publisher,
                    expected_thumbprint=expected_thumbprint,
                    require_timestamp=True,
                )
                verified.append(
                    {
                        "member": pe.relative_to(unpack_dir).as_posix(),
                        "status": status.status,
                        "signer_subject": status.signer_subject,
                        "signer_thumbprint": status.signer_thumbprint,
                        "has_timestamp": status.has_timestamp,
                        "timestamp_protocol": status.timestamp_protocol,
                    }
                )
    return {
        "artifact": zip_path.name,
        "pe_count": len(pe_files),
        "signed_verified": require_signing,
        "verified_pes": verified,
    }


def require_identity(
    *,
    publisher: str | None,
    thumbprint: str | None,
    config: SigningProviderConfig | None,
) -> tuple[str, str]:
    """Return the approved publisher and verification thumbprint for a release.

    A signing credential alone is not permission to publish: the approved
    publisher identity and the expected signer thumbprint must both be
    configured explicitly. This closes the gap where ``--require-signing``
    could pass with credentials present but no identity check at all.
    """
    resolved_publisher = (publisher or (config.publisher if config else None) or "").strip()
    resolved_thumbprint = (
        thumbprint or (config.thumbprint if config else None) or ""
    ).strip()
    missing = []
    if not resolved_publisher:
        missing.append("--publisher / WINDOWS_SIGNING_PUBLISHER")
    if not resolved_thumbprint:
        missing.append("--thumbprint / WINDOWS_SIGNING_THUMBPRINT")
    if missing:
        raise SigningConfigurationError(
            "release signing requires an approved publisher identity and signer "
            f"thumbprint; missing: {', '.join(missing)}"
        )
    return resolved_publisher, resolved_thumbprint


def _parse_args(argv: Sequence[str] | None = None) -> argparse.Namespace:
    parser = argparse.ArgumentParser(
        description="Windows Authenticode signing and verification gate."
    )
    subparsers = parser.add_subparsers(dest="command", required=True)

    for cmd_name in (
        "sign-wheel",
        "verify-wheel",
        "sign-pe",
        "verify-pe",
        "verify-zip",
    ):
        sub = subparsers.add_parser(cmd_name)
        sub.add_argument("targets", nargs="+", type=Path)
        sub.add_argument("--require-signing", action="store_true")
        sub.add_argument("--allow-no-pe", action="store_true")
        sub.add_argument("--publisher", default=None)
        sub.add_argument("--thumbprint", default=None)

    return parser.parse_args(argv)


def main(argv: Sequence[str] | None = None) -> int:
    """CLI entrypoint for Windows Authenticode signing and verification."""
    args = _parse_args(argv)
    try:
        config = resolve_provider_config()
        if args.require_signing:
            publisher, thumbprint = require_identity(
                publisher=args.publisher, thumbprint=args.thumbprint, config=config
            )
        else:
            publisher = args.publisher
            thumbprint = args.thumbprint
        results = []
        for target in args.targets:
            if args.command == "sign-wheel":
                results.append(
                    sign_and_verify_wheel(
                        target,
                        config,
                        require_signing=args.require_signing,
                        expect_pe=not args.allow_no_pe,
                        expected_publisher=publisher,
                        expected_thumbprint=thumbprint,
                    )
                )
            elif args.command == "verify-wheel":
                results.append(
                    verify_wheel(
                        target,
                        require_signing=args.require_signing,
                        expect_pe=not args.allow_no_pe,
                        expected_publisher=publisher,
                        expected_thumbprint=thumbprint,
                    )
                )
            elif args.command == "sign-pe":
                results.append(
                    sign_and_verify_pe(
                        target,
                        config,
                        require_signing=args.require_signing,
                        expected_publisher=publisher,
                        expected_thumbprint=thumbprint,
                    )
                )
            elif args.command == "verify-pe":
                if args.require_signing:
                    status = verify_pe_signature(
                        target,
                        expected_publisher=publisher,
                        expected_thumbprint=thumbprint,
                        require_timestamp=True,
                    )
                    results.append(
                        {
                            "artifact": target.name,
                            "status": status.status,
                            "has_timestamp": status.has_timestamp,
                            "timestamp_protocol": status.timestamp_protocol,
                        }
                    )
                else:
                    results.append({"artifact": target.name, "signed_verified": False})
            elif args.command == "verify-zip":
                results.append(
                    verify_zip_pes(
                        target,
                        require_signing=args.require_signing,
                        expect_pe=not args.allow_no_pe,
                        expected_publisher=publisher,
                        expected_thumbprint=thumbprint,
                    )
                )
        print(json.dumps(results, indent=2))
        return 0
    except AuthenticodeError as exc:
        print(f"::error::{exc}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    raise SystemExit(main())
