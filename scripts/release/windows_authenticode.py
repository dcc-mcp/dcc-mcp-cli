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
import uuid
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
TIMESTAMP_VERIFICATION_NONE = "none"
TIMESTAMP_VERIFICATION_SIGNATURE = "signature"
TIMESTAMP_VERIFICATION_EKU = "eku"

# DER-encoded OID content octets for Microsoft's timestamp attributes. These
# live inside the PKCS#7 Authenticode blob of a signed PE; `signtool verify /v`
# does not reliably print the protocol (verified against Windows SDK 10.0.28000
# on several RFC 3161 binaries), so the signature structure is authoritative.
_RFC3161_OID = bytes.fromhex("2b060104018237030301")  # 1.3.6.1.4.1.311.3.3.1
_LEGACY_TIMESTAMP_OID = bytes.fromhex("2b060104018237030201")  # 1.3.6.1.4.1.311.3.2.1
# A raw byte search for the OID content octets can be spoofed by unrelated
# bytes in the certificate table. Timestamp recognition must instead find a
# well-formed DER OBJECT IDENTIFIER inside the PKCS#7 SignedData attribute set.
_OID_TAG = 0x06
_DER_MAX_DEPTH = 16
# Microsoft Authenticode timestamp attributes carried on the validated
# SignerInfo's unsigned attribute set. The RFC 3161 token is a nested SignedData
# whose signer must hold the timeStamping EKU.
_MS_RFC3161_TIMESTAMP_OID = "1.3.6.1.4.1.311.3.3.1"
_MS_LEGACY_TIMESTAMP_OID = "1.3.6.1.4.1.311.3.2.1"
_TIMESTAMPING_EKU_OID = "1.3.6.1.5.5.7.3.8"
_EKU_EXTENSION_OID = "2.5.29.37"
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
    chain_thumbprints: tuple[str, ...] = ()
    timestamp_verification: str = TIMESTAMP_VERIFICATION_NONE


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


def resolve_verification_identity(
    env: Mapping[str, str] | None = None,
) -> tuple[str | None, str | None]:
    """Read verification identity without resolving any signing credentials.

    Verification only needs the approved publisher and an expected signer
    thumbprint; a PFX password, Azure login or SignPath token must not be
    required just to inspect a signature. Falls back to the certificate-store
    thumbprint pin when no explicit verification thumbprint is configured.
    """
    source = os.environ if env is None else env
    publisher = source.get("WINDOWS_SIGNING_PUBLISHER", "").strip() or None
    thumbprint = (
        source.get("WINDOWS_SIGNING_THUMBPRINT", "").strip()
        or source.get("WINDOWS_SIGNING_CERT_THUMBPRINT", "").strip()
        or None
    )
    return publisher, thumbprint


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


def _der_tlv(data: bytes, offset: int) -> tuple[int, bytes, int] | None:
    """Read one DER tag-length-value at ``offset``; return ``(tag, value, next)``.

    DER uses definite lengths only. Returning ``None`` for malformed or
    truncated input keeps signature parsing fail-closed without exceptions.
    """
    if offset + 2 > len(data):
        return None
    tag = data[offset]
    pos = offset + 1
    length = data[pos]
    pos += 1
    if length & 0x80:
        count = length & 0x7F
        if not count or count > 4 or pos + count > len(data):
            return None
        length = int.from_bytes(data[pos : pos + count], "big")
        pos += count
    end = pos + length
    if end > len(data):
        return None
    return tag, data[pos:end], end


def _der_oids(data: bytes) -> set[bytes]:
    """Collect well-formed OBJECT IDENTIFIER values from a DER structure.

    Traversal is bounded by depth and only descends into constructed elements,
    so a hostile certificate blob cannot drive deep recursion or treat random
    bytes as an OID.
    """
    found: set[bytes] = set()

    def visit(blob: bytes, depth: int) -> None:
        if depth > _DER_MAX_DEPTH:
            return
        offset = 0
        while offset < len(blob):
            item = _der_tlv(blob, offset)
            if item is None:
                return
            tag, value, offset = item
            if tag == _OID_TAG:
                found.add(value)
            elif tag & 0x20:  # constructed
                visit(value, depth + 1)

    visit(data, 0)
    return found


def _normalized_subject(subject: str) -> str:
    """Normalize a certificate subject for exact comparison.

    PowerShell renders subjects as ``CN=Name, O=Org`` with cosmetic spacing
    around separators and mixed case. Only whitespace *around* unquoted
    separators and leading/trailing whitespace is cosmetic. Separators inside
    quoted values are data: ``CN="Example, Labs"`` must never compare equal to
    ``CN="Example,Labs"``. Escaped characters stay opaque so an escaped
    separator or quote can never be parsed as syntax. Whitespace inside a
    value (``Example Labs``) is meaningful and is preserved verbatim. Keys and
    values are lowercased; empty RDNs from trailing separators are dropped.
    """
    result = []
    in_quotes = False
    escaped = False
    skip_separator_space = False
    for char in subject.strip():
        if escaped:
            result.append(char)
            escaped = False
            continue
        if char == "\\":
            result.append(char)
            escaped = True
            # An escape is part of the value, not cosmetic separator space.
            # Without this the following space would be swallowed, making
            # ``CN=\ Labs`` normalize equal to ``CN=\Labs``.
            skip_separator_space = False
            continue
        if char == '"':
            in_quotes = not in_quotes
            result.append(char)
            skip_separator_space = False
            continue
        if not in_quotes and char in "=,":
            while result and result[-1].isspace():
                result.pop()
            result.append(char)
            skip_separator_space = True
            continue
        if skip_separator_space and char.isspace():
            continue
        skip_separator_space = False
        result.append(char)
    return "".join(result).lower().rstrip(",;")


def _subjects_match(expected: str, actual: str) -> bool:
    return _normalized_subject(expected) == _normalized_subject(actual)


# PowerShell helpers used by the Windows PowerShell 5.1 timestamp fallback.
# 5.1 lacks Rfc3161TimestampToken.VerifySignatureForSignerInfo, so the token's
# DER MessageImprint must be checked against the code signature directly. The
# helpers are kept fail-closed: malformed or unsupported DER returns false.
_PS_DER_HELPERS = r"""
function Read-DerTlv([byte[]]$data, [int]$offset) {
  if ($null -eq $data -or $offset + 2 -gt $data.Length) { return $null }
  $tag = $data[$offset]
  $pos = $offset + 1
  $len = $data[$pos]; $pos++
  if (($len -band 0x80) -ne 0) {
    $count = $len -band 0x7F
    if ($count -eq 0 -or $count -gt 4 -or ($pos + $count) -gt $data.Length) { return $null }
    $len = 0
    for ($i = 0; $i -lt $count; $i++) { $len = ($len * 256) + $data[$pos + $i] }
    $pos += $count
  }
  $end = $pos + $len
  if ($end -gt $data.Length -or $len -lt 0) { return $null }
  $value = New-Object byte[] $len
  if ($len -gt 0) { [Array]::Copy($data, $pos, $value, 0, $len) }
  return @{ Tag = $tag; Value = $value; Next = $end }
}

function Test-TokenBinding([byte[]]$content, [byte[]]$signature) {
  if ($null -eq $content -or $null -eq $signature) { return $false }
  $top = Read-DerTlv $content 0
  if ($null -eq $top -or $top.Tag -ne 0x30) { return $false }
  $seq = $top.Value
  $p = 0
  $version = Read-DerTlv $seq $p
  if ($null -eq $version) { return $false }
  $p = [int]$version.Next
  $policy = Read-DerTlv $seq $p
  if ($null -eq $policy) { return $false }
  $p = [int]$policy.Next
  $imprint = Read-DerTlv $seq $p
  if ($null -eq $imprint -or $imprint.Tag -ne 0x30) { return $false }
  $imp = $imprint.Value
  $q = 0
  $algId = Read-DerTlv $imp $q
  if ($null -eq $algId -or $algId.Tag -ne 0x30) { return $false }
  $q = [int]$algId.Next
  $hashed = Read-DerTlv $imp $q
  if ($null -eq $hashed -or $hashed.Tag -ne 0x04) { return $false }
  $oidTlv = Read-DerTlv $algId.Value 0
  if ($null -eq $oidTlv -or $oidTlv.Tag -ne 0x06) { return $false }
  $oidHex = [BitConverter]::ToString($oidTlv.Value).Replace('-', '')
  $hashName = switch -CaseSensitive ($oidHex) {
    '2B0E03021A' { 'SHA1' }
    '608648016503040201' { 'SHA256' }
    '608648016503040202' { 'SHA384' }
    '608648016503040203' { 'SHA512' }
    default { $null }
  }
  if ($null -eq $hashName) { return $false }
  $hasher = [System.Security.Cryptography.HashAlgorithm]::Create($hashName)
  if ($null -eq $hasher) { return $false }
  $computed = $hasher.ComputeHash($signature)
  # Compare digest bytes exactly. PowerShell's -eq is case-insensitive on
  # strings, so comparing Base64 text would accept two digests that differ
  # only in letter case. Byte-wise comparison has no such ambiguity.
  if ($computed.Length -ne $hashed.Value.Length) { return $false }
  for ($i = 0; $i -lt $computed.Length; $i++) {
    if ($computed[$i] -ne $hashed.Value[$i]) { return $false }
  }
  return $true
}
"""


def _signer_probe_script(path_text: str) -> str:
    """Build a PowerShell script that inspects the validated signer only.

    The signer chain is built from ``Get-AuthenticodeSignature.SignerCertificate``
    via ``X509Chain`` so it contains only the code-signing chain. Parsing
    ``signtool verify /v`` text is unsafe: it mixes the signer chain with the
    time-stamping authority chain, which would let a TSA certificate satisfy an
    approved-publisher pin. The RFC 3161 token is read from the signer's own
    unsigned attribute ``1.3.6.1.4.1.311.3.3.1`` and then verified with the
    platform's RFC 3161 API where available, binding the token to the exact
    signer info and to the signed digest. On runtimes without that API
    (Windows PowerShell 5.1 lacks ``Rfc3161TimestampToken``), the token's
    nested signer must hold the timeStamping EKU, its signature must verify,
    and its DER MessageImprint must match the validated code signature. The
    probe reports which of these paths was taken so verification can fail
    closed accordingly.
    """
    escaped = path_text.replace("'", "''")
    return f"""
$ErrorActionPreference = 'Stop'
# Windows PowerShell 5.1 can inherit a PSModulePath from a hosting PowerShell 7
# process (for example CI steps whose shell is pwsh). That path puts the PowerShell
# 7 copy of Microsoft.PowerShell.Security first, which 5.1 cannot load, so
# Get-AuthenticodeSignature fails to autoload. Restrict 5.1 to its own module
# directory and import the module explicitly before any signature inspection.
if ($PSVersionTable.PSVersion.Major -lt 6) {{
  $env:PSModulePath = Join-Path $PSHOME 'Modules'
  Import-Module Microsoft.PowerShell.Security -ErrorAction Stop
}}
{_PS_DER_HELPERS}
$sig = Get-AuthenticodeSignature -LiteralPath '{escaped}'
$signer = $sig.SignerCertificate
$chainThumbprints = @()
$signerTimestampProtocol = 'none'
$timestampVerification = 'none'
if ($null -ne $signer) {{
  try {{
    $chain = New-Object System.Security.Cryptography.X509Certificates.X509Chain
    $chain.ChainPolicy.RevocationMode = [System.Security.Cryptography.X509Certificates.X509RevocationMode]::NoCheck
    # Build the signer's own chain (never the TSA chain) so a rotating leaf can
    # be matched against a stable intermediate/root pin. AllowUnknownCertificateAuthority
    # keeps private-CA chains enumerable; trust itself is established separately
    # by Get-AuthenticodeSignature.Status == 'Valid', which respects the timestamp.
    $chain.ChainPolicy.VerificationFlags = [System.Security.Cryptography.X509Certificates.X509VerificationFlags]::AllowUnknownCertificateAuthority
    [void]$chain.Build($signer)
    foreach ($element in $chain.ChainElements) {{ $chainThumbprints += [string]$element.Certificate.Thumbprint }}
  }} catch {{ $chainThumbprints = @() }}
  try {{
    Add-Type -AssemblyName System.Security -ErrorAction Stop
    $bytes = [System.IO.File]::ReadAllBytes('{escaped}')
    $peOffset = [BitConverter]::ToInt32($bytes, 0x3c)
    $optional = $peOffset + 24
    $magic = [BitConverter]::ToUInt16($bytes, $optional)
    $dataDirs = if ($magic -eq 0x20b) {{ $optional + 112 }} else {{ $optional + 96 }}
    $securityRva = [BitConverter]::ToInt32($bytes, $dataDirs + 32)
    $securitySize = [BitConverter]::ToInt32($bytes, $dataDirs + 36)
    if ($securityRva -gt 0 -and $securitySize -gt 8 -and ($securityRva + $securitySize) -le $bytes.Length) {{
      $certLength = [BitConverter]::ToUInt32($bytes, $securityRva)
      $certRevision = [BitConverter]::ToUInt16($bytes, $securityRva + 4)
      $certType = [BitConverter]::ToUInt16($bytes, $securityRva + 6)
      if ($certRevision -in @(0x100, 0x200) -and $certType -eq 2 -and $certLength -gt 8) {{
        $blob = New-Object byte[] ($certLength - 8)
        [Array]::Copy($bytes, $securityRva + 8, $blob, 0, $certLength - 8)
        $cms = New-Object System.Security.Cryptography.Pkcs.SignedCms
        $cms.Decode($blob)
        $signerThumb = [string]$signer.Thumbprint
        $canVerifyToken = $null -ne ('System.Security.Cryptography.Pkcs.Rfc3161TimestampToken' -as [type])
        foreach ($info in $cms.SignerInfos) {{
          if ([string]$info.Certificate.Thumbprint -ne $signerThumb) {{ continue }}
          foreach ($attr in $info.UnsignedAttributes) {{
            if ($attr.Oid.Value -eq '{_MS_RFC3161_TIMESTAMP_OID}') {{
              $raw = $attr.Values[0].RawData
              if ($canVerifyToken) {{
                # Strong path: VerifySignatureForSignerInfo proves the token
                # was created over this exact SignerInfo's signature digest.
                try {{
                  $token = $null
                  $consumed = 0
                  if ([System.Security.Cryptography.Pkcs.Rfc3161TimestampToken]::TryDecode($raw, [ref]$token, [ref]$consumed) -and $consumed -eq $raw.Length) {{
                    $tsaCert = $null
                    # Carry the token's own certificates into both signature
                    # verification and chain building. A TSA intermediate that
                    # is shipped inside the token but not installed on the
                    # runner must still be usable; the 5.1 fallback already
                    # builds trust from the token's SignedCms certificates.
                    $tsaExtra = New-Object System.Security.Cryptography.X509Certificates.X509Certificate2Collection
                    try {{
                      foreach ($c in $token.AsSignedCms().Certificates) {{ [void]$tsaExtra.Add($c) }}
                    }} catch {{}}
                    if ($token.VerifySignatureForSignerInfo($info, [ref]$tsaCert, $tsaExtra)) {{
                      # VerifySignatureForSignerInfo checks the token signature,
                      # EKU, ESSCertID and validity but does not build a chain
                      # to a trusted root. Require the same TSA chain trust as
                      # the Windows PowerShell 5.1 fallback so a self-signed
                      # TSA cannot satisfy the timestamp gate on PS 7. Build at
                      # the token's own time so a long-expired leaf that was
                      # valid when the timestamp was issued is not rejected,
                      # and add the token's intermediates via ExtraStore.
                      $tsaChain = New-Object System.Security.Cryptography.X509Certificates.X509Chain
                      $tsaChain.ChainPolicy.RevocationMode = [System.Security.Cryptography.X509Certificates.X509RevocationMode]::NoCheck
                      foreach ($c in $tsaExtra) {{ [void]$tsaChain.ChainPolicy.ExtraStore.Add($c) }}
                      # Build at the timestamp's own time so a long-expired
                      # leaf that was valid when signed is not falsely rejected.
                      try {{ $tsaChain.ChainPolicy.VerificationTime = $token.TokenInfo.Timestamp.UtcDateTime }} catch {{}}
                      if ($tsaChain.Build($tsaCert)) {{
                        $signerTimestampProtocol = '{RFC3161_PROTOCOL}'
                        $timestampVerification = 'signature'
                      }} else {{
                        $timestampVerification = 'none'
                      }}
                    }}
                  }}
                }} catch {{ $timestampVerification = 'none' }}
              }} else {{
                # Compatibility path for Windows PowerShell 5.1, which has no
                # Rfc3161TimestampToken type. Attribute presence alone is not
                # enough: verify the token signer's signature and chain trust,
                # require the timeStamping EKU, and prove the token's DER
                # MessageImprint binds to the validated code signature. Only
                # then may the timestamp be treated as trusted.
                try {{
                  $token = New-Object System.Security.Cryptography.Pkcs.SignedCms
                  $token.Decode($raw)
                  $emptyTrustStore = New-Object System.Security.Cryptography.X509Certificates.X509Certificate2Collection
                  $content = $token.ContentInfo.Content
                  $codeSignature = $info.GetSignature()
                  foreach ($tsaInfo in $token.SignerInfos) {{
                    $isTimeStamping = $false
                    foreach ($ext in $tsaInfo.Certificate.Extensions) {{
                      if ($ext.Oid.Value -eq '{_EKU_EXTENSION_OID}') {{
                        $eku = [System.Security.Cryptography.X509Certificates.X509EnhancedKeyUsageExtension]$ext
                        foreach ($usage in $eku.EnhancedKeyUsages) {{
                          if ($usage.Value -eq '{_TIMESTAMPING_EKU_OID}') {{ $isTimeStamping = $true }}
                        }}
                      }}
                    }}
                    if (-not $isTimeStamping) {{ continue }}
                    $tokenSignatureValid = $false
                    try {{
                      $tsaInfo.CheckSignature($true)
                      $tsaInfo.CheckSignature($emptyTrustStore, $false)
                      $tokenSignatureValid = $true
                    }} catch {{ $tokenSignatureValid = $false }}
                    if (-not $tokenSignatureValid) {{ continue }}
                    $tokenBindingValid = Test-TokenBinding $content $codeSignature
                    if ($tokenBindingValid) {{
                      $signerTimestampProtocol = '{RFC3161_PROTOCOL}'
                      $timestampVerification = 'eku'
                    }}
                  }}
                }} catch {{ $timestampVerification = 'none' }}
              }}
            }} elseif ($attr.Oid.Value -eq '{_MS_LEGACY_TIMESTAMP_OID}' -and $signerTimestampProtocol -eq 'none') {{
              $signerTimestampProtocol = '{LEGACY_TIMESTAMP_PROTOCOL}'
            }}
          }}
        }}
      }}
    }}
  }} catch {{ $signerTimestampProtocol = '{UNKNOWN_TIMESTAMP_PROTOCOL}' }}
}}
[PSCustomObject]@{{
  Status = [string]$sig.Status
  StatusMessage = [string]$sig.StatusMessage
  SignerSubject = if ($null -ne $signer) {{ [string]$signer.Subject }} else {{ $null }}
  SignerThumbprint = if ($null -ne $signer) {{ [string]$signer.Thumbprint }} else {{ $null }}
  HasTimestamp = ($null -ne $sig.TimeStamperCertificate)
  SignerChainThumbprints = @($chainThumbprints)
  SignerTimestampProtocol = $signerTimestampProtocol
  TimestampVerification = $timestampVerification
}} | ConvertTo-Json -Compress
"""


def _normalized_thumbprints(values: object) -> set[str]:
    """Normalize thumbprints from the signer probe payload into uppercase hex."""
    if not isinstance(values, list):
        return set()
    return {
        str(value).replace(" ", "").upper()
        for value in values
        if isinstance(value, str) and str(value).replace(" ", "").upper()
    }


def classify_timestamp_protocol(timestamp_text: str | None) -> str:
    """Classify a timestamp protocol from textual signtool/structure output.

    Kept as a text-based helper for callers that already hold verbose output.
    The authoritative release gate is :func:`verify_pe_signature`, which reads
    the signer-bound token from the signer probe; this helper is not used to
    decide whether a release signature is accepted.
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
        oids = _der_oids(blob)
        if _RFC3161_OID in oids:
            return RFC3161_PROTOCOL
        if _LEGACY_TIMESTAMP_OID in oids:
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
    """Verify a Windows PE file's Authenticode signature and timestamp.

    The approved thumbprint is matched against the validated signer's X509Chain
    only, and the RFC 3161 token must be the signer's own unsigned attribute
    with a timeStamping-EKU token signer. Never infer either from signtool text:
    verbose output mixes the TSA chain into the thumbprint lines.
    """
    if not path.is_file():
        raise FileNotFoundError(f"PE file not found: {path}")
    data = _run_powershell_json(_signer_probe_script(str(path.resolve())))
    if not isinstance(data, dict):
        raise SignatureVerificationError(f"Unexpected verification payload for {path}")

    has_timestamp = bool(data.get("HasTimestamp"))
    timestamp_protocol = (
        str(data.get("SignerTimestampProtocol") or UNKNOWN_TIMESTAMP_PROTOCOL)
        if has_timestamp
        else NO_TIMESTAMP_PROTOCOL
    )
    timestamp_verification = str(
        data.get("TimestampVerification") or TIMESTAMP_VERIFICATION_NONE
    )
    # The signer leaf may rotate (Azure Trusted Signing rotates daily), so the
    # expected thumbprint may match any certificate in the signer's validated
    # chain. The TSA chain is deliberately excluded from this set.
    chain = _normalized_thumbprints(data.get("SignerChainThumbprints"))
    status = PeSignatureStatus(
        path=str(path),
        status=str(data.get("Status") or ""),
        status_message=str(data.get("StatusMessage") or ""),
        signer_subject=data.get("SignerSubject"),
        signer_thumbprint=data.get("SignerThumbprint"),
        has_timestamp=has_timestamp,
        timestamp_protocol=timestamp_protocol,
        chain_thumbprints=tuple(sorted(chain)),
        timestamp_verification=timestamp_verification,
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
    if (
        require_timestamp
        and status.timestamp_verification
        not in (TIMESTAMP_VERIFICATION_SIGNATURE, TIMESTAMP_VERIFICATION_EKU)
    ):
        raise SignatureVerificationError(
            f"{path.name}: RFC 3161 timestamp is not bound to the validated "
            f"signer (verification={status.timestamp_verification!r})"
        )
    if expected_publisher and not _subjects_match(
        expected_publisher, status.signer_subject or ""
    ):
        raise SignatureVerificationError(
            f"{path.name}: signer subject {status.signer_subject!r} does not match expected {expected_publisher!r}"
        )
    if expected_thumbprint:
        expected_tp = expected_thumbprint.replace(" ", "").upper()
        actual_tp = (status.signer_thumbprint or "").replace(" ", "").upper()
        # Accept the leaf thumbprint or any thumbprint in the validated chain.
        if actual_tp != expected_tp and expected_tp not in chain:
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
        # TrustedSigning 0.5.8 declares Files as [string], not an array, and
        # requires an explicit file digest. Pass a comma-delimited scalar and
        # pin both digests so noninteractive PowerShell cannot reject the call.
        files_literal = ",".join(
            str(p.resolve()).replace("'", "''") for p in pe_paths
        )
        ps_script = (
            "Import-Module TrustedSigning -ErrorAction Stop; "
            f"Invoke-TrustedSigning -Endpoint '{settings['endpoint']}' "
            f"-CodeSigningAccountName '{settings['account']}' "
            f"-CertificateProfileName '{settings['profile']}' "
            f"-TimestampRfc3161 '{config.timestamp_url}' "
            "-TimestampDigest SHA256 -FileDigest SHA256 "
            f"-Files '{files_literal}'"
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


def _reject_ambiguous_zip_members(zf: zipfile.ZipFile, label: str) -> None:
    """Reject archives whose member names are not unambiguous.

    ``zipfile`` resolves ``zf.read(name)``/``zf.open(name)`` to the *last*
    entry with a given name. A wheel or ZIP that contains a duplicate member
    name (or two names that collapse to the same Windows extraction path) can
    therefore make the RECORD check read different bytes from the PE check, or
    hide an earlier unsigned/signed entry. Fail closed before any verification
    or extraction when names are ambiguous.
    """
    seen: set[str] = set()
    for info in zf.infolist():
        if info.is_dir():
            continue
        # Windows extraction treats '/' and '\\' as the same separator and is
        # case-insensitive; normalize both so colliding names cannot shadow.
        # An exact duplicate is ambiguous too: zf.read(name) resolves to the
        # last entry, so an earlier signed/unsigned PE with that name is hidden.
        key = info.filename.replace("\\", "/").lower()
        if key in seen:
            raise SignatureVerificationError(
                f"{label}: ambiguous archive member {info.filename!r}"
            )
        seen.add(key)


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
        try:
            _reject_ambiguous_zip_members(zf, wheel_path.name)
        except SignatureVerificationError as exc:
            return [str(exc)]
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
        archive, member_name, _manifest = payload
        extract_dir.mkdir(parents=True, exist_ok=True)
        target = extract_dir / Path(member_name).name
        with zipfile.ZipFile(str(archive), "r") as zf:
            _reject_ambiguous_zip_members(zf, archive.name)
            try:
                with zf.open(member_name) as source, target.open("wb") as out:
                    shutil.copyfileobj(source, out)
            except KeyError as exc:
                raise SignatureVerificationError(
                    f"wheel payload archive {archive.name!r} does not contain "
                    f"member {member_name!r}"
                ) from exc
        # Use a distinct identity for the embedded PE so a flat wheel member
        # with the same name cannot be shadowed (and left unsigned/unverified).
        members[f"{_PAYLOAD_MEMBER_PREFIX}{member_name}"] = target
    return sorted(members.items())


_PAYLOAD_MEMBER_PREFIX = "_payload:"


def _member_label(identity: str) -> str:
    """Return the display name for a wheel PE identity."""
    if identity.startswith(_PAYLOAD_MEMBER_PREFIX):
        return identity[len(_PAYLOAD_MEMBER_PREFIX) :]
    return identity


def _wheel_recorded_members(unpack_dir: Path) -> set[str]:
    """Return the member paths covered by an unpacked wheel's ``RECORD``."""
    records = list(unpack_dir.glob("*.dist-info/RECORD"))
    if len(records) != 1:
        return set()
    recorded: set[str] = set()
    for row in csv.reader(records[0].read_text(encoding="utf-8").splitlines()):
        if row and row[0]:
            recorded.add(row[0])
    return recorded


def _wheel_payload_archive(unpack_dir: Path) -> tuple[Path, str, Path] | None:
    """Return ``(archive_path, member_name, manifest_path)`` for the payload.

    The referenced ZIP must be a contained, RECORD-covered member of the wheel.
    An absolute or ``..`` path that points outside the unpacked wheel is
    rejected so a malicious wheel cannot borrow a signed PE from the host. The
    manifest that selected the archive is returned so digest refresh can update
    the exact file the bootstrap reads even for nested archive references.
    """
    manifests = sorted(
        p for p in unpack_dir.rglob(PAYLOAD_MANIFEST) if p.parent.name == PAYLOAD_DIR_NAME
    )
    recorded = _wheel_recorded_members(unpack_dir)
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
        archive_ref = Path(archive_name)
        if archive_ref.is_absolute() or ".." in archive_ref.parts:
            raise SignatureVerificationError(
                f"wheel payload archive {archive_name!r} must be inside the wheel"
            )
        archive = (manifest.parent / archive_ref).resolve()
        try:
            rel = archive.relative_to(unpack_dir.resolve()).as_posix()
        except ValueError as exc:
            raise SignatureVerificationError(
                f"wheel payload archive {archive_name!r} is outside the wheel"
            ) from exc
        if rel not in recorded:
            raise SignatureVerificationError(
                f"wheel payload archive {archive_name!r} is not covered by RECORD"
            )
        if not archive.is_file():
            raise SignatureVerificationError(
                f"wheel payload archive {archive_name!r} referenced by "
                f"{manifest.name} is missing"
            )
        # The launcher verifies this digest before extracting the executable.
        # A stale or missing digest would let a wheel pass the release gate and
        # then fail on first launch.
        _verify_payload_archive_digest(manifest, payload, archive)
        return archive, member_name, manifest
    return None


def _verify_payload_archive_digest(
    manifest: Path, payload: Mapping[str, object], archive: Path
) -> None:
    """Check the embedded archive against the digest the launcher verifies.

    The bootstrap reads ``archive_sha256`` from ``payload.json`` and refuses to
    extract the bundled executable when it does not match the archive. Wheel
    verification must apply the same check, otherwise a wheel whose archive was
    modified after signing (or whose manifest digest is stale) would pass the
    gate and then fail on first launch. Called only after the archive has been
    confirmed to be a contained, RECORD-covered member of the wheel.

    Args:
        manifest: Path of the payload manifest (for error context).
        payload: Parsed payload manifest.
        archive: Path of the embedded release ZIP.

    Raises:
        SignatureVerificationError: if the manifest digest is missing or does
            not match the embedded archive.

    """
    if "archive_sha256" not in payload:
        raise SignatureVerificationError(
            f"{manifest.name} is missing archive_sha256; the launcher would "
            f"refuse to extract the bundled binary"
        )
    # Match the launcher's contract exactly: _bootstrap._archive_digest compares
    # the lowercase hex digest with the manifest value verbatim (no strip or
    # case folding). Accepting an uppercase or padded digest here would let a
    # wheel pass the gate and then fail on first launch.
    expected = payload["archive_sha256"]
    if not isinstance(expected, str) or not expected:
        raise SignatureVerificationError(
            f"wheel payload archive {archive.name} has an invalid archive_sha256 "
            f"(launcher would refuse to extract)"
        )
    actual = hashlib.sha256(archive.read_bytes()).hexdigest()
    if expected != actual:
        raise SignatureVerificationError(
            f"wheel payload archive {archive.name} sha256 mismatch: expected "
            f"{expected!r}, got {actual!r} (launcher would refuse to extract)"
        )


def _refresh_payload_digest(archive: Path, manifest: Path) -> None:
    """Refresh ``archive_sha256`` in the manifest that selected ``archive``.

    Re-signing a PE rewrites the embedded release ZIP; the bootstrap verifies
    the ZIP against the digest recorded in ``payload.json`` before extraction,
    so leaving the old digest would make the first launch fail. The manifest is
    passed in explicitly by ``_wheel_payload_archive`` rather than derived from
    the archive's parent, so nested archive references update the right file.
    """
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
    with zipfile.ZipFile(str(archive), "r") as src:
        infos = src.infolist()
        payload = {info.filename: src.read(info.filename) for info in infos}
    if member not in payload:
        raise SignatureVerificationError(
            f"wheel payload archive {archive.name!r} does not contain member {member!r}"
        )
    payload[member] = data
    # Stage outside the unpacked wheel tree: a sibling ``<member>.tmp`` could
    # itself be a RECORD-covered wheel member that this rewrite would clobber.
    with tempfile.TemporaryDirectory() as staging_dir:
        tmp_archive = Path(staging_dir) / archive.name
        with zipfile.ZipFile(str(tmp_archive), "w", zipfile.ZIP_DEFLATED) as dst:
            for info in infos:
                dst.writestr(info, payload[info.filename])
        tmp_archive.replace(archive)


def _repack_zip_from_dir(source_dir: Path, archive_path: Path) -> None:
    # Stage at a fresh, exclusive path outside the unpacked wheel tree so the
    # temporary name can never collide with a wheel member.
    with tempfile.TemporaryDirectory() as staging_dir:
        tmp_archive = Path(staging_dir) / archive_path.name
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

    # A per-invocation sibling keeps concurrent signers from reusing or
    # overwriting each other's candidate, and prevents a stale candidate from
    # a previous invocation being verified in place of this one's output.
    candidate = wheel_path.with_name(
        f"{wheel_path.stem}.{os.getpid()}.{uuid.uuid4().hex[:8]}.signed.whl"
    )
    signed_candidate = False
    with tempfile.TemporaryDirectory() as tmp:
        unpack_dir = Path(tmp) / "wheel"
        with zipfile.ZipFile(str(wheel_path), "r") as zf:
            _reject_ambiguous_zip_members(zf, wheel_path.name)
            zf.extractall(str(unpack_dir))
        pe_members = _wheel_pe_members(unpack_dir, Path(tmp) / "embedded")
        if expect_pe and not pe_members:
            raise SignatureVerificationError(
                f"{wheel_path.name}: expected at least one Windows PE file, found none"
            )

        if pe_members and config is not None:
            pe_paths = [path for _member, path in pe_members]
            sign_pe_files(pe_paths, config)
            payload = _wheel_payload_archive(unpack_dir)
            if payload is not None:
                archive, member_name, manifest = payload
                embedded_id = f"{_PAYLOAD_MEMBER_PREFIX}{member_name}"
                for member, path in pe_members:
                    if member == embedded_id:
                        _replace_zip_member(archive, member_name, path.read_bytes())
                # The bootstrap checks archive_sha256 before extracting the
                # embedded binary; refresh it after the archive changed.
                _refresh_payload_digest(archive, manifest)
            recompute_wheel_record(unpack_dir)
            # Write a separate candidate and verify it before replacing the
            # input, so a bad signature cannot destroy the original wheel.
            _repack_zip_from_dir(unpack_dir, candidate)
            signed_candidate = True
        elif pe_members and config is None and require_signing:
            raise MissingSigningIdentityError(_missing_identity_message(wheel_path.name))

    # Verification runs on a separate candidate when signing repacked the wheel,
    # so a bad signature cannot destroy the input before the gate rejects it.
    verify_target = candidate if signed_candidate else wheel_path
    try:
        result = verify_wheel(
            verify_target,
            # If signing ran, verification must run even without --require-signing
            # (a signing command must not report success with an unusable signature).
            require_signing=require_signing or config is not None,
            expect_pe=expect_pe,
            expected_publisher=expected_publisher or (config.publisher if config else None),
            expected_thumbprint=expected_thumbprint
            or (config.thumbprint if config else None),
        )
    except Exception:
        if signed_candidate:
            candidate.unlink(missing_ok=True)
        raise
    if signed_candidate:
        candidate.replace(wheel_path)
    return result


def verify_wheel(
    wheel_path: Path,
    *,
    require_signing: bool = False,
    expect_pe: bool = True,
    expected_publisher: str | None = None,
    expected_thumbprint: str | None = None,
) -> dict[str, object]:
    """Verify wheel ``RECORD`` integrity and (when required) PE Authenticode signatures."""
    # Snapshot the wheel once so the RECORD check and PE extraction operate on
    # the same bytes. Two independent opens could let a concurrent replacement
    # make the success result cover two different file generations.
    with tempfile.TemporaryDirectory() as snap_tmp:
        snapshot = Path(snap_tmp) / wheel_path.name
        shutil.copyfile(wheel_path, snapshot)
        record_errors = verify_wheel_record(snapshot)
        if record_errors:
            raise SignatureVerificationError("; ".join(record_errors))

        verified: list[dict[str, object]] = []
        with tempfile.TemporaryDirectory() as tmp:
            unpack_dir = Path(tmp) / "wheel"
            with zipfile.ZipFile(str(snapshot), "r") as zf:
                _reject_ambiguous_zip_members(zf, wheel_path.name)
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
                            "member": _member_label(member),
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
            _reject_ambiguous_zip_members(zf, zip_path.name)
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
        is_signing = args.command in ("sign-wheel", "sign-pe")
        # Verification-only commands must not resolve signing credentials: a
        # verifier with an explicit thumbprint needs no PFX password, Azure
        # login or SignPath token. Read the identity from env separately.
        config = resolve_provider_config() if is_signing else None
        if is_signing:
            env_publisher, env_thumbprint = None, None
        else:
            env_publisher, env_thumbprint = resolve_verification_identity()
        if args.require_signing:
            publisher, thumbprint = require_identity(
                publisher=args.publisher or env_publisher,
                thumbprint=args.thumbprint or env_thumbprint,
                config=config,
            )
        else:
            publisher = args.publisher or env_publisher
            thumbprint = args.thumbprint or env_thumbprint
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
