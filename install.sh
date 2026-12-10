#!/bin/sh
# Install `cx` (MCP bridge) and `cxd` (engine daemon) on Linux or macOS.
#
#   curl -fsSL https://raw.githubusercontent.com/undevable/context-explorer/main/install.sh | sh
#   ./install.sh --from-source              # build from a local checkout / fresh clone
#   ./install.sh --version v1.0.0 --dir /usr/local/bin
#   ./install.sh --uninstall
#
# Environment overrides: CX_VERSION, CX_INSTALL_DIR, CX_REPO, GITHUB_TOKEN (private forks).
set -eu

REPO="${CX_REPO:-undevable/context-explorer}"
VERSION="${CX_VERSION:-latest}"
INSTALL_DIR="${CX_INSTALL_DIR:-$HOME/.local/bin}"
FROM_SOURCE=0
UNINSTALL=0
INIT_CONFIG=1
BINS="cx cxd"

say() { printf '\033[1;32m==>\033[0m %s\n' "$*"; }
warn() { printf '\033[1;33mwarning:\033[0m %s\n' "$*" >&2; }
die() { printf '\033[1;31merror:\033[0m %s\n' "$*" >&2; exit 1; }
has() { command -v "$1" >/dev/null 2>&1; }

usage() {
  sed -n '2,9p' "$0" 2>/dev/null | sed 's/^# \{0,1\}//'
  cat <<EOF

Options:
  --version <tag>   Release tag to install (default: latest)
  --dir <path>      Install directory (default: \$HOME/.local/bin)
  --from-source     Build with cargo instead of downloading a release binary
  --no-config       Do not create ~/.config/cx/config.yaml
  --uninstall       Remove cx and cxd from the install directory
  -h, --help        Show this help
EOF
}

while [ $# -gt 0 ]; do
  case "$1" in
    --version) VERSION="${2:?--version needs a value}"; shift 2 ;;
    --dir) INSTALL_DIR="${2:?--dir needs a value}"; shift 2 ;;
    --from-source) FROM_SOURCE=1; shift ;;
    --no-config) INIT_CONFIG=0; shift ;;
    --uninstall) UNINSTALL=1; shift ;;
    -h|--help) usage; exit 0 ;;
    *) die "unknown option: $1 (see --help)" ;;
  esac
done

if [ "$UNINSTALL" -eq 1 ]; then
  [ -x "$INSTALL_DIR/cx" ] && { "$INSTALL_DIR/cx" shutdown >/dev/null 2>&1 || true; }
  for b in $BINS; do rm -f "$INSTALL_DIR/$b"; done
  say "Removed cx/cxd from $INSTALL_DIR (config in ~/.config/cx was kept)"
  exit 0
fi

detect_target() {
  os="$(uname -s)"
  arch="$(uname -m)"
  case "$arch" in
    x86_64|amd64) arch=x86_64 ;;
    arm64|aarch64) arch=aarch64 ;;
    *) die "unsupported architecture: $arch" ;;
  esac
  case "$os" in
    Linux) echo "$arch-unknown-linux-musl" ;;
    Darwin) echo "$arch-apple-darwin" ;;
    *) die "unsupported OS: $os (cx needs Unix domain sockets; use Linux, macOS, or WSL2)" ;;
  esac
}

fetch() { # fetch <url> <out> [accept]
  if has curl; then
    if [ -n "${GITHUB_TOKEN:-}" ]; then
      curl -fsSL -H "Authorization: Bearer $GITHUB_TOKEN" -H "Accept: ${3:-application/octet-stream}" -o "$2" "$1"
    else
      curl -fsSL -H "Accept: ${3:-application/octet-stream}" -o "$2" "$1"
    fi
  elif has wget; then
    if [ -n "${GITHUB_TOKEN:-}" ]; then
      wget -q --header="Authorization: Bearer $GITHUB_TOKEN" --header="Accept: ${3:-application/octet-stream}" -O "$2" "$1"
    else
      wget -q --header="Accept: ${3:-application/octet-stream}" -O "$2" "$1"
    fi
  else
    die "need curl or wget"
  fi
}

sha256_of() {
  if has sha256sum; then sha256sum "$1" | awk '{print $1}'
  elif has shasum; then shasum -a 256 "$1" | awk '{print $1}'
  else echo ""; fi
}

# Resolve a release asset to a downloadable URL through the GitHub API (works for private repos with GITHUB_TOKEN).
asset_url() { # asset_url <release.json> <asset-name>
  tr ',' '\n' < "$1" | awk -v name="$2" '
    /"url":/ && /\/releases\/assets\// { gsub(/.*"url": *"|".*/, ""); url = $0 }
    /"name":/ { gsub(/.*"name": *"|".*/, ""); if ($0 == name) { print url; exit } }'
}

# Follow github.com/<repo>/releases/latest to its tag without the rate-limited REST API.
latest_tag() {
  if has curl; then
    final="$(curl -fsSLI -o /dev/null -w '%{url_effective}' "https://github.com/$REPO/releases/latest")" || return 1
  else
    final="$(wget -q -S --spider "https://github.com/$REPO/releases/latest" 2>&1 | awk '/^ *[Ll]ocation:/ { url = $2; sub(/\r$/, "", url) } END { print url }')"
  fi
  case "$final" in */releases/tag/*) printf '%s\n' "${final##*/}" ;; *) return 1 ;; esac
}

install_from_release() {
  target="$(detect_target)"
  if [ -n "${GITHUB_TOKEN:-}" ]; then
    if [ "$VERSION" = "latest" ]; then api="https://api.github.com/repos/$REPO/releases/latest"
    else api="https://api.github.com/repos/$REPO/releases/tags/$VERSION"; fi
    fetch "$api" "$TMP/release.json" "application/vnd.github+json" || return 1
    tag="$(tr ',' '\n' < "$TMP/release.json" | awk '/"tag_name":/ { gsub(/.*"tag_name": *"|".*/, ""); print; exit }')"
    [ -n "$tag" ] || return 1
    archive="cx-$tag-$target.tar.gz"
    url="$(asset_url "$TMP/release.json" "$archive")"
    sum_url="$(asset_url "$TMP/release.json" "$archive.sha256")"
  else
    if [ "$VERSION" = "latest" ]; then tag="$(latest_tag)" || return 1
    else tag="$VERSION"; fi
    archive="cx-$tag-$target.tar.gz"
    url="https://github.com/$REPO/releases/download/$tag/$archive"
    sum_url="$url.sha256"
  fi
  [ -n "$url" ] || { warn "release $tag has no asset for $target"; return 1; }
  say "Downloading $archive ($tag)"
  fetch "$url" "$TMP/$archive" || return 1

  if [ -n "$sum_url" ] && fetch "$sum_url" "$TMP/$archive.sha256"; then
    expected="$(awk '{print $1}' "$TMP/$archive.sha256")"
    actual="$(sha256_of "$TMP/$archive")"
    if [ -n "$actual" ]; then
      [ "$expected" = "$actual" ] || die "checksum mismatch for $archive"
      say "Checksum OK"
    fi
  fi

  tar -xzf "$TMP/$archive" -C "$TMP"
  mkdir -p "$INSTALL_DIR"
  for b in $BINS; do
    src="$(find "$TMP" -type f -name "$b" -perm -u+x | head -n 1)"
    [ -n "$src" ] || die "archive is missing $b"
    install -m 0755 "$src" "$INSTALL_DIR/$b"
  done
}

install_from_source() {
  has cargo || die "cargo not found; install Rust from https://rustup.rs then re-run with --from-source"
  script_dir="$(cd "$(dirname "$0")" 2>/dev/null && pwd || echo "")"
  if [ -n "$script_dir" ] && [ -f "$script_dir/Cargo.toml" ] && [ -d "$script_dir/crates/cx-cli" ]; then
    src="$script_dir"
  else
    has git || die "git not found"
    say "Cloning $REPO"
    ref=""
    [ "$VERSION" != "latest" ] && ref="--branch $VERSION"
    # shellcheck disable=SC2086
    git clone --depth 1 $ref "https://github.com/$REPO.git" "$TMP/src"
    src="$TMP/src"
  fi
  say "Building cx and cxd (release)"
  cargo build --release --locked --manifest-path "$src/Cargo.toml" -p cx-cli -p cx-daemon
  target_dir="$(cd "$src" && cargo metadata --format-version 1 --no-deps 2>/dev/null \
    | tr ',' '\n' | awk '/"target_directory":/ { gsub(/.*"target_directory": *"|".*/, ""); print; exit }')"
  [ -n "$target_dir" ] || target_dir="$src/target"
  mkdir -p "$INSTALL_DIR"
  for b in $BINS; do install -m 0755 "$target_dir/release/$b" "$INSTALL_DIR/$b"; done
}

TMP="$(mktemp -d 2>/dev/null || mktemp -d -t cx-install)"
trap 'rm -rf "$TMP"' EXIT INT TERM

if [ "$FROM_SOURCE" -eq 1 ]; then
  install_from_source
elif ! install_from_release; then
  warn "no prebuilt binary available; falling back to building from source"
  install_from_source
fi

# Restart a running daemon so the new cxd binary takes over.
"$INSTALL_DIR/cx" shutdown >/dev/null 2>&1 || true

say "Installed $("$INSTALL_DIR/cx" --version 2>/dev/null || echo cx) to $INSTALL_DIR"

config_path="$HOME/.config/cx/config.yaml"
if [ "$INIT_CONFIG" -eq 1 ] && [ ! -f "$config_path" ]; then
  "$INSTALL_DIR/cx" config-init --output "$config_path" >/dev/null && say "Created $config_path"
fi

case ":$PATH:" in
  *":$INSTALL_DIR:"*) ;;
  *) warn "$INSTALL_DIR is not on PATH; add: export PATH=\"$INSTALL_DIR:\$PATH\"" ;;
esac

cat <<EOF

Next steps:
  1. Allow a repo and pick a model backend (applies live, no restart):
       cx add ~/code/my-repo
       cx config set model.backend ollama   # or remote / sglang / vllm
  2. Register the MCP server in your agent, e.g.:
       claude mcp add cx -- cx mcp
     (Zed / other clients: stdio command "cx", args ["mcp"])
EOF
