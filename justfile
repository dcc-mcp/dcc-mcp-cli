# dcc-mcp-cli unified VX + just development & CI entry point
# Usage: vx just <recipe>  (or: vx just --list)

set shell := ["sh", "-cu"]
set windows-shell := ["powershell.exe", "-NoLogo", "-Command"]

default:
    @vx just --list

# Verify the pinned VX and just toolchain (org-wide contract).
toolchain-ci:
    vx just --version
    vx lock --check

# Format Rust workspace
fmt:
    vx cargo fmt --all

# Check Rust formatting (CI mode — no writes)
fmt-check:
    vx cargo fmt --all -- --check

# Check CLI compiles
check:
    vx cargo check -p dcc-mcp-cli --all-targets

# Run Clippy on CLI crate
clippy target="":
    {{ if target == "" { "vx cargo clippy -p dcc-mcp-cli --all-targets --locked -- -D warnings" } else { "vx cargo clippy -p dcc-mcp-cli --all-targets --locked --target " + target + " -- -D warnings" } }}

# Run CLI unit and integration tests
test-rust target="":
    {{ if target == "" { "vx cargo test -p dcc-mcp-cli --tests --locked -- --test-threads=1" } else { "vx cargo test -p dcc-mcp-cli --tests --locked --target " + target + " -- --test-threads=1" } }}

# Test release tooling scripts
test-release-scripts:
    vx python -m unittest discover -s scripts/release -p "test_*.py"

# Smoke-check both CLI executable names
smoke target="":
    {{ if target == "" { "vx cargo run -p dcc-mcp-cli --locked --bin dccmcp -- --help" } else { "vx cargo run -p dcc-mcp-cli --locked --target " + target + " --bin dccmcp -- --help" } }}
    {{ if target == "" { "vx cargo run -p dcc-mcp-cli --locked --bin dcc-mcp-cli -- --help" } else { "vx cargo run -p dcc-mcp-cli --locked --target " + target + " --bin dcc-mcp-cli -- --help" } }}

# Build release binaries
build-release target="":
    {{ if target == "" { "vx cargo build --release --locked -p dcc-mcp-cli --bin dccmcp --bin dcc-mcp-cli" } else { "vx rustup target add " + target } }}
    {{ if target == "" { "" } else { "vx cargo build --release --locked --target " + target + " -p dcc-mcp-cli --bin dccmcp --bin dcc-mcp-cli" } }}

# Full local verification suite
test: fmt-check test-release-scripts clippy test-rust
