#!/usr/bin/env bash
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
INSTALL_DIR="${SEMANTIC_INSTALL_DIR:-$HOME/.local/bin}"
CONFIG="${1:-Release}"

echo "Building Rust hub (release) from $REPO_ROOT/rust/Cargo.toml"
cargo build --release --manifest-path "$REPO_ROOT/rust/Cargo.toml" --bin semantic

mkdir -p "$INSTALL_DIR"
cp "$REPO_ROOT/rust/target/release/semantic" "$INSTALL_DIR/semantic"
chmod +x "$INSTALL_DIR/semantic"
echo "Installed semantic binary: $INSTALL_DIR/semantic"

if command -v dotnet >/dev/null 2>&1; then
  DAEMON_DIR="$INSTALL_DIR/daemon"
  STAGING="$(mktemp -d)"
  trap 'rm -rf "$STAGING"' EXIT
  echo "Publishing C# Semantic.Daemon ($CONFIG)"
  dotnet publish "$REPO_ROOT/src/Semantic.Daemon/Semantic.Daemon.csproj" -c "$CONFIG" -o "$STAGING/daemon" --nologo -v q
  rm -rf "$DAEMON_DIR"
  mv "$STAGING/daemon" "$DAEMON_DIR"
  echo "Installed C# daemon: $DAEMON_DIR"
else
  echo "Note: dotnet not found; skipping Semantic.Daemon (Rust and TypeScript/Angular backends work without .NET)."
fi

echo "Ensure $INSTALL_DIR is on your PATH."
echo "MCP config: { \"command\": \"$INSTALL_DIR/semantic\" }"
