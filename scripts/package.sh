#!/usr/bin/env bash
# Builds the release binary and packages it for local installation.
#
# Produces dist/acp-harness-v<version>-<target>.tar.gz containing:
#   acp-harness/           the binary, an install script, the example config,
#                          the project README, and the LICENSE
#
# The package is verified before the script reports success: it is extracted
# to a temporary prefix, installed there, and the installed binary must run.
#
# Usage: scripts/package.sh [--no-verify]

set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

# rustup does not live on the default PATH here; see knowledge/operations.
export PATH="$HOME/.cargo/bin:$PATH"

VERIFY=1
[[ "${1:-}" == "--no-verify" ]] && VERIFY=0

command -v cargo >/dev/null || { echo "cargo not found; install rustup" >&2; exit 1; }
command -v tar >/dev/null || { echo "tar not found" >&2; exit 1; }

VERSION="$(sed -n 's/^version[[:space:]]*=[[:space:]]*"\(.*\)"/\1/p' Cargo.toml | head -1)"
[[ -n "$VERSION" ]] || { echo "cannot read the version from Cargo.toml" >&2; exit 1; }
TARGET="$(rustc -vV | awk '/^host:/ {print $2}')"
PACKAGE="acp-harness-v${VERSION}-${TARGET}"

echo "==> building release binary"
cargo build --release

BINARY="target/release/acp-harness"
[[ -x "$BINARY" ]] || { echo "release binary missing after build: $BINARY" >&2; exit 1; }

STAGE="$(mktemp -d)"
trap 'rm -rf "$STAGE"' EXIT
PKG_DIR="$STAGE/$PACKAGE"
mkdir -p "$PKG_DIR"

echo "==> staging $PACKAGE"
install -m 0755 "$BINARY" "$PKG_DIR/acp-harness"
cp README.md "$PKG_DIR/README.md"
cp LICENSE "$PKG_DIR/LICENSE"

# The example config comes from the binary itself, so the package can never
# drift from what --init-config would write.
XDG_CONFIG_HOME="$STAGE/xdg" "$BINARY" --init-config >/dev/null
mv "$STAGE/xdg/acp-harness/config.toml" "$PKG_DIR/config.example.toml"

cat > "$PKG_DIR/install.sh" <<'INSTALL'
#!/usr/bin/env bash
# Installs acp-harness into your user prefix.
#
# Usage: ./install.sh [--prefix DIR]     (default: $HOME/.local)
set -euo pipefail

PREFIX="${HOME}/.local"
if [[ "${1:-}" == "--prefix" ]]; then
    PREFIX="${2:?usage: install.sh [--prefix DIR]}"
fi

BIN_DIR="$PREFIX/bin"
CONFIG_DIR="${XDG_CONFIG_HOME:-$HOME/.config}/acp-harness"

mkdir -p "$BIN_DIR"
install -m 0755 acp-harness "$BIN_DIR/acp-harness"
echo "installed $BIN_DIR/acp-harness"

mkdir -p "$CONFIG_DIR"
if [[ ! -e "$CONFIG_DIR/config.toml" ]]; then
    install -m 0644 config.example.toml "$CONFIG_DIR/config.toml"
    echo "wrote    $CONFIG_DIR/config.toml (edit base_url and model as needed)"
else
    echo "kept     $CONFIG_DIR/config.toml (already present)"
fi

if ! command -v bwrap >/dev/null; then
    echo
    echo "note: bubblewrap is not installed. The harness works without it, but"
    echo "      run_command refuses to run until it is present:"
    echo "        sudo apt install bubblewrap   # or: pacman -S bubblewrap"
fi

case ":$PATH:" in
    *":$BIN_DIR:"*) ;;
    *) echo; echo "note: $BIN_DIR is not on your PATH" ;;
esac

echo
echo "next: $BIN_DIR/acp-harness --check   # probe the endpoint and model"
INSTALL
chmod 0755 "$PKG_DIR/install.sh"

mkdir -p dist
TARBALL="dist/$PACKAGE.tar.gz"
echo "==> packaging $TARBALL"
tar -czf "$TARBALL" -C "$STAGE" "$PACKAGE"
( cd dist && sha256sum "$(basename "$TARBALL")" > "$(basename "$TARBALL").sha256" )

if [[ "$VERIFY" == 1 ]]; then
    echo "==> verifying the package"
    VERIFY_DIR="$(mktemp -d)"
    trap 'rm -rf "$STAGE" "$VERIFY_DIR"' EXIT
    tar -xzf "$TARBALL" -C "$VERIFY_DIR"
    (
        cd "$VERIFY_DIR/$PACKAGE"
        # install.sh writes a config if there is none; not into the real home.
        export XDG_CONFIG_HOME="$VERIFY_DIR/config"
        unset HARNESS_CONFIG
        ./install.sh --prefix "$VERIFY_DIR/prefix" >/dev/null
        "$VERIFY_DIR/prefix/bin/acp-harness" --version >/dev/null
        "$VERIFY_DIR/prefix/bin/acp-harness" --print-config >/dev/null
    )
    echo "    extracted, installed to a scratch prefix, and runs"
fi

SIZE="$(du -h "$TARBALL" | cut -f1)"
echo "==> done: $TARBALL ($SIZE)"
echo "    sha256: $(cat "$TARBALL.sha256" | cut -d' ' -f1)"
