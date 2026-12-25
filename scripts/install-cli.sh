#!/usr/bin/env sh
set -eu

VERSION="${DCC_MCP_VERSION:-latest}"
INSTALL_DIR="${DCC_MCP_INSTALL_DIR:-$HOME/.local/bin}"
OFFICIAL_RELEASES="https://github.com/dcc-mcp/dcc-mcp-cli/releases"
SCRIPT_CDN_URL="https://cdn.jsdelivr.net/gh/dcc-mcp/dcc-mcp-cli@main/scripts/install-cli.sh"
DOWNLOAD_BASE_URL="${DCC_MCP_DOWNLOAD_BASE_URL:-${DCC_MCP_INSTALL_MIRROR:-}}"
OFFLINE_DIR=""
MANIFEST_SHA256=""
MANIFEST_FROM_MIRROR=0

usage() {
    cat <<'EOF'
Install DCCMCP from the official GitHub release manifest.

Usage:
  install-cli.sh [--version VERSION] [--install-dir DIRECTORY] [--download-base-url HTTPS_URL]
  install-cli.sh --version VERSION --offline-dir DIRECTORY --manifest-sha256 HEX [--install-dir DIRECTORY]
  install-cli.sh --version VERSION --download-base-url HTTPS_URL --manifest-sha256 HEX [--install-dir DIRECTORY]

Offline installs and mirror-hosted manifests require the manifest digest obtained independently from GitHub Releases.

Environment:
  DCC_MCP_VERSION            Release version, default latest
  DCC_MCP_INSTALL_DIR        Install directory, default ~/.local/bin
  DCC_MCP_DOWNLOAD_BASE_URL  Explicit HTTPS release mirror base URL override
  DCC_MCP_INSTALL_MIRROR     Alias for DCC_MCP_DOWNLOAD_BASE_URL when unset
EOF
}

fail() {
    echo "Error: $*" >&2
    exit 1
}

while [ "$#" -gt 0 ]; do
    case "$1" in
        --version)
            [ "$#" -ge 2 ] || fail "--version requires a value"
            VERSION="$2"
            shift 2
            ;;
        --install-dir)
            [ "$#" -ge 2 ] || fail "--install-dir requires a value"
            INSTALL_DIR="$2"
            shift 2
            ;;
        --download-base-url)
            [ -n "${2:-}" ] || fail "--download-base-url requires an HTTPS URL"
            DOWNLOAD_BASE_URL="$2"
            shift 2
            ;;
        --offline-dir)
            [ -n "${2:-}" ] || fail "--offline-dir requires a directory"
            OFFLINE_DIR="$2"
            shift 2
            ;;
        --manifest-sha256)
            [ -n "${2:-}" ] || fail "--manifest-sha256 requires a digest"
            MANIFEST_SHA256="$2"
            shift 2
            ;;
        -h|--help)
            usage
            exit 0
            ;;
        *)
            echo "Unknown argument: $1" >&2
            usage >&2
            exit 2
            ;;
    esac
done

OS="$(uname -s)"
ARCH="$(uname -m)"
case "$OS" in
    Linux)
        [ "$ARCH" = "x86_64" ] || [ "$ARCH" = "amd64" ] || fail "unsupported Linux architecture: $ARCH"
        PLATFORM="linux-x86_64"
        ASSET="dccmcp-linux-x86_64"
        ;;
    Darwin)
        PLATFORM="macos-universal2"
        ASSET="dccmcp-macos-universal2"
        ;;
    *)
        fail "unsupported OS: $OS"
        ;;
esac

REQUESTED_VERSION="${VERSION#v}"
MANIFEST="dcc-mcp-update-manifest-$PLATFORM.json"
case "$VERSION" in
    latest)
        MANIFEST_URL="$OFFICIAL_RELEASES/latest/download/$MANIFEST"
        ;;
    *)
        printf '%s' "$REQUESTED_VERSION" \
            | grep -Eq '^[0-9]+\.[0-9]+\.[0-9]+([.+-][0-9A-Za-z.-]+)?$' \
            || fail "invalid release version: $VERSION"
        MANIFEST_URL="$OFFICIAL_RELEASES/download/v$REQUESTED_VERSION/$MANIFEST"
        ;;
esac

TMP_DIR="$(mktemp -d)"
cleanup() {
    rm -rf "$TMP_DIR"
}
trap cleanup EXIT INT TERM

download_to() {
    url="$1"
    destination="$2"
    if command -v curl >/dev/null 2>&1; then
        curl --fail --location --proto '=https' --tlsv1.2 --proto-redir '=https' "$url" -o "$destination"
    elif command -v wget >/dev/null 2>&1; then
        wget --https-only --secure-protocol=TLSv1_2 -O "$destination" "$url"
    else
        fail "curl or wget is required to download the release"
    fi
}

manifest_field() {
    entry="$1"
    field="$2"
    awk -v entry="$entry" -v field="$field" '
        $0 ~ "^[[:space:]]*\"" entry "\"[[:space:]]*:[[:space:]]*\\{" {
            in_entry = 1
            next
        }
        in_entry && /^[[:space:]]*}[,]?[[:space:]]*$/ { exit }
        in_entry && $0 ~ "^[[:space:]]*\"" field "\"[[:space:]]*:" {
            value = $0
            sub("^[^:]*:[[:space:]]*\"", "", value)
            sub("\"[[:space:]]*,?[[:space:]]*$", "", value)
            print value
            exit
        }
    ' "$MANIFEST_FILE"
}

calculate_sha256() {
    path="$1"
    if command -v sha256sum >/dev/null 2>&1; then
        sha256sum "$path" | awk '{print tolower($1)}'
    elif command -v shasum >/dev/null 2>&1; then
        shasum -a 256 "$path" | awk '{print tolower($1)}'
    elif command -v openssl >/dev/null 2>&1; then
        openssl dgst -sha256 "$path" | awk '{print tolower($NF)}'
    else
        fail "sha256sum, shasum, or openssl is required to verify the release"
    fi
}

validate_mirror_url() {
    raw="$1"
    while [ "${raw%/}" != "$raw" ]; do
        raw="${raw%/}"
    done
    case "$raw" in
        https://?*) ;;
        *) fail "mirror URL must use https://" ;;
    esac
    rest="${raw#https://}"
    case "$rest" in
        *[[:space:]?#]*) fail "mirror URL must not contain whitespace, query, or fragment" ;;
    esac
    authority="${rest%%/*}"
    case "$authority" in
        ""|:*|*@*) fail "mirror URL must not be empty or contain credentials" ;;
    esac
    printf '%s' "$raw"
}

probe_script_cdn() {
    if command -v curl >/dev/null 2>&1; then
        curl --fail --silent --show-error --head --location --max-time 5 --proto '=https' --tlsv1.2 --proto-redir '=https' "$SCRIPT_CDN_URL" -o /dev/null >/dev/null 2>&1
    elif command -v wget >/dev/null 2>&1; then
        wget --quiet --spider --timeout=5 --https-only --secure-protocol=TLSv1_2 "$SCRIPT_CDN_URL" >/dev/null 2>&1
    else
        return 1
    fi
}

fail_download() {
    name="$1"
    source_label="$2"
    extra="${3:-}"
    cdn_note="Installer script CDN probe ($SCRIPT_CDN_URL): unreachable."
    if probe_script_cdn; then
        cdn_note="Installer script CDN probe ($SCRIPT_CDN_URL): reachable (script only; jsDelivr does not host release binaries)."
    fi
    msg="download failed for $name from $source_label."
    if [ -n "$extra" ]; then
        msg="$msg $extra"
    fi
    fail "$msg
$cdn_note
No public proxy mirror is built in and the installer will not switch silently.
To override the release download host explicitly, set DCC_MCP_DOWNLOAD_BASE_URL (or DCC_MCP_INSTALL_MIRROR) to an HTTPS mirror URL (no credentials).
For offline recovery, copy $MANIFEST and $ASSET from the same official release, obtain the manifest SHA-256 independently from GitHub Releases, then run:
sh ./install-cli.sh --version VERSION --offline-dir DIR --manifest-sha256 HEX"
}

stage_release_file() {
    name="$1"
    url="$2"
    destination="$3"
    source_label="${4:-official GitHub}"
    extra="${5:-}"
    if [ -n "$OFFLINE_DIR" ]; then
        cp -- "$OFFLINE_DIR/$name" "$destination" || fail "cannot read offline $name"
    else
        download_to "$url" "$destination" || fail_download "$name" "$source_label" "$extra"
    fi
}

if [ -n "$DOWNLOAD_BASE_URL" ] && [ -z "$OFFLINE_DIR" ]; then
    DOWNLOAD_BASE_URL="$(validate_mirror_url "$DOWNLOAD_BASE_URL")"
fi
if [ -n "$OFFLINE_DIR$MANIFEST_SHA256" ]; then
    if [ -n "$OFFLINE_DIR" ]; then
        [ "$VERSION" != latest ] && [ "${#MANIFEST_SHA256}" -eq 64 ] &&
            printf '%s' "$MANIFEST_SHA256" | grep -Eq '^[0-9a-fA-F]{64}$' ||
            fail "offline installation requires --offline-dir, an explicit --version and --manifest-sha256 (64 hex digits)"
    elif [ -n "$DOWNLOAD_BASE_URL" ]; then
        [ "$VERSION" != latest ] && [ "${#MANIFEST_SHA256}" -eq 64 ] &&
            printf '%s' "$MANIFEST_SHA256" | grep -Eq '^[0-9a-fA-F]{64}$' ||
            fail "mirror manifest verification requires an explicit --version and --manifest-sha256 (64 hex digits)"
        MANIFEST_FROM_MIRROR=1
        MANIFEST_URL="$DOWNLOAD_BASE_URL/download/v$REQUESTED_VERSION/$MANIFEST"
    else
        fail "offline installation requires --offline-dir, an explicit --version and --manifest-sha256 (64 hex digits)"
    fi
fi
MANIFEST_FILE="$TMP_DIR/manifest.json"
MANIFEST_SOURCE="official GitHub"
MANIFEST_EXTRA=""
if [ "$MANIFEST_FROM_MIRROR" -eq 1 ]; then
    MANIFEST_SOURCE="configured mirror"
    MANIFEST_EXTRA="Change or unset DCC_MCP_DOWNLOAD_BASE_URL / DCC_MCP_INSTALL_MIRROR to use a different source."
elif [ -n "$DOWNLOAD_BASE_URL" ] && [ -z "$OFFLINE_DIR" ]; then
    MANIFEST_EXTRA="To fetch the manifest from the configured mirror, pass --version VERSION and --manifest-sha256 HEX obtained independently from GitHub Releases."
fi
stage_release_file "$MANIFEST" "$MANIFEST_URL" "$MANIFEST_FILE" "$MANIFEST_SOURCE" "$MANIFEST_EXTRA"
if [ -n "$OFFLINE_DIR" ] || [ "$MANIFEST_FROM_MIRROR" -eq 1 ]; then
    [ "$(calculate_sha256 "$MANIFEST_FILE")" = "$(printf '%s' "$MANIFEST_SHA256" | tr '[:upper:]' '[:lower:]')" ] ||
        fail "manifest SHA-256 mismatch"
fi

ENTRY="dccmcp"
ASSET_URL="$(manifest_field "$ENTRY" url)"
if [ -z "$ASSET_URL" ]; then
    ENTRY="dcc-mcp-cli"
    ASSET_URL="$(manifest_field "$ENTRY" url)"
fi
EXPECTED_SHA256="$(manifest_field "$ENTRY" sha256)"
[ -n "$ASSET_URL" ] || fail "official release manifest has no CLI asset"
[ -n "$EXPECTED_SHA256" ] || fail "official release manifest has no CLI SHA-256"
printf '%s' "$EXPECTED_SHA256" | grep -Eq '^[0-9a-fA-F]{64}$' \
    || fail "official release manifest contains an invalid SHA-256"
case "$ASSET_URL" in
    "https://github.com/dcc-mcp/dcc-mcp-cli/releases/download/"*"/$ASSET") ;;
    *) fail "official release manifest contains a non-official asset URL" ;;
esac
if { [ -n "$OFFLINE_DIR" ] || [ "$MANIFEST_FROM_MIRROR" -eq 1 ]; } && [ "$ASSET_URL" != "$OFFICIAL_RELEASES/download/v$REQUESTED_VERSION/$ASSET" ]; then
    fail "manifest does not match the requested release"
fi

ASSET_DOWNLOAD_URL="$ASSET_URL"
ASSET_SOURCE="official GitHub"
ASSET_EXTRA=""
if [ -n "$DOWNLOAD_BASE_URL" ] && [ -z "$OFFLINE_DIR" ]; then
    ASSET_REL="${ASSET_URL#"$OFFICIAL_RELEASES/"}"
    ASSET_DOWNLOAD_URL="$DOWNLOAD_BASE_URL/$ASSET_REL"
    ASSET_SOURCE="configured mirror"
    ASSET_EXTRA="Change or unset DCC_MCP_DOWNLOAD_BASE_URL / DCC_MCP_INSTALL_MIRROR to use a different source."
fi

DOWNLOAD_FILE="$TMP_DIR/dccmcp"
stage_release_file "$ASSET" "$ASSET_DOWNLOAD_URL" "$DOWNLOAD_FILE" "$ASSET_SOURCE" "$ASSET_EXTRA"
ACTUAL_SHA256="$(calculate_sha256 "$DOWNLOAD_FILE")"
NORMALIZED_SHA256="$(printf '%s' "$EXPECTED_SHA256" | tr '[:upper:]' '[:lower:]')"
[ "$ACTUAL_SHA256" = "$NORMALIZED_SHA256" ] || fail "SHA-256 mismatch for the DCCMCP release"

physical_directory() (
    unset CDPATH
    cd -P -- "$1" && pwd -P
)

mkdir -p "$INSTALL_DIR"
INSTALL_DIR="$(physical_directory "$INSTALL_DIR")"
chmod 0755 "$DOWNLOAD_FILE"
mv -f "$DOWNLOAD_FILE" "$INSTALL_DIR/dccmcp"
cp -f "$INSTALL_DIR/dccmcp" "$INSTALL_DIR/dcc-mcp-cli"

echo "Installed dccmcp to $INSTALL_DIR/dccmcp"
echo "Installed compatibility alias to $INSTALL_DIR/dcc-mcp-cli"
remaining_path="$PATH:"
while [ -n "$remaining_path" ]; do
    directory=${remaining_path%%:*}
    remaining_path=${remaining_path#*:}
    if [ "$(physical_directory "${directory:-.}" 2>/dev/null || :)" = "$INSTALL_DIR" ]; then
        break
    fi
    if [ -z "$remaining_path" ]; then
        echo "Add $INSTALL_DIR to PATH to run dccmcp from any shell."
    fi
done

for name in dccmcp dcc-mcp-cli; do
    resolved="$(command -v "$name" || :)"
    if [ -n "$resolved" ] && ! [ "$resolved" -ef "$INSTALL_DIR/$name" ]; then
        printf 'Warning: %s currently resolves to %s. Run %s directly or inspect your PATH order.\n' \
            "$name" "$resolved" "$INSTALL_DIR/$name" >&2
    fi
done
