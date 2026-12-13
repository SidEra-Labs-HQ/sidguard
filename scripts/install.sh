#!/bin/sh
# Installs the latest SidGuard release into ~/.local/bin (or $SIDGUARD_INSTALL_DIR).
# Usage: curl -fsSL https://raw.githubusercontent.com/SidEra-Labs-HQ/sidguard/main/scripts/install.sh | sh
set -eu

repo="SidEra-Labs-HQ/sidguard"
dir="${SIDGUARD_INSTALL_DIR:-$HOME/.local/bin}"

case "$(uname -s)" in
  Linux) os="unknown-linux-musl" ;;
  Darwin) os="apple-darwin" ;;
  *) echo "sidguard: unsupported OS $(uname -s). Use 'cargo install sidguard' instead." >&2; exit 1 ;;
esac
case "$(uname -m)" in
  x86_64 | amd64) arch="x86_64" ;;
  arm64 | aarch64) arch="aarch64" ;;
  *) echo "sidguard: unsupported CPU $(uname -m). Use 'cargo install sidguard' instead." >&2; exit 1 ;;
esac

target="$arch-$os"
url="https://github.com/$repo/releases/latest/download/sidguard-$target.tar.gz"
tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT

echo "Downloading $url"
curl -fsSL "$url" -o "$tmp/sidguard.tar.gz"
tar xzf "$tmp/sidguard.tar.gz" -C "$tmp"
mkdir -p "$dir"
install -m 755 "$tmp/sidguard-$target/sidguard" "$dir/sidguard"

echo "Installed sidguard to $dir/sidguard"
case ":$PATH:" in
  *":$dir:"*) ;;
  *) echo "Add $dir to your PATH to use it from anywhere." ;;
esac
echo "Try it:  cd your-project && sidguard init && sidguard run -- claude"
