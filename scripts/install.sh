#!/usr/bin/env bash
set -euo pipefail
unset CDPATH

usage() {
  cat <<'EOF'
Usage:
  ./scripts/install.sh [options]

Options:
  --prefix <dir>      Install directory for macc and macc-uninstall (default: ~/.local/bin)
  --no-path           Do not modify shell profile files
  --release           Build with --release
  --system            Install to /usr/local/bin (requires sudo)
  --repo <url>        Git repository URL (default: https://github.com/Brand201/macc.git)
  --ref <ref>         Git ref (branch/tag/commit) when source must be fetched (default: master)
  --keep-src          Keep temporary fetched source directory
  --skip-tests        Install a build with uncommitted changes without running `make test` (not recommended)
  -h, --help          Show this help

Examples:
  ./scripts/install.sh --release
  ./scripts/install.sh --repo https://github.com/Brand201/macc.git --ref v0.1.0 --release
  curl -sSL https://raw.githubusercontent.com/Brand201/macc/master/scripts/install.sh | bash -s -- --release
EOF
}

need_cmd() {
  command -v "$1" >/dev/null 2>&1 || {
    echo "Error: missing required command '$1'" >&2
    exit 1
  }
}

append_path_if_missing() {
  local profile="$1"
  local install_dir="$2"
  [[ -f "$profile" ]] || touch "$profile"
  if grep -Fq "export PATH=\"$install_dir:\$PATH\"" "$profile"; then
    return 0
  fi
  {
    echo ""
    echo "# Added by MACC installer"
    echo "export PATH=\"$install_dir:\$PATH\""
  } >>"$profile"
}

update_shell_path() {
  local install_dir="$1"
  local updated=0
  if [[ ":$PATH:" != *":$install_dir:"* ]]; then
    append_path_if_missing "${HOME}/.bashrc" "$install_dir"
    append_path_if_missing "${HOME}/.zshrc" "$install_dir"
    updated=1
  fi
  if [[ "$updated" -eq 1 ]]; then
    echo "Updated PATH in ~/.bashrc and ~/.zshrc"
    echo "Open a new shell or run: export PATH=\"$install_dir:\$PATH\""
  fi
}

local_source() {
  # bash -s (including curl | bash) has no installer file to locate.
  [[ -n "$1" ]] || return 1
  local script_dir root
  script_dir="$(cd -- "$(dirname -- "$1")" && pwd -P)" || return 1
  root="$(git -C "$script_dir" rev-parse --show-toplevel 2>/dev/null)" || return 1
  [[ "$script_dir" == "$root/scripts" && -f "$root/cli/Cargo.toml" && -f "$root/Cargo.toml" ]] || return 1
  printf '%s\n' "$root"
}

INSTALL_DIR="${HOME}/.local/bin"
UPDATE_PATH=1
BUILD_PROFILE="debug"
USE_SYSTEM=0
REPO_URL="https://github.com/Brand201/macc.git"
REPO_REF="master"
KEEP_SRC=0
SKIP_TESTS=0

while [[ $# -gt 0 ]]; do
  case "$1" in
    --prefix)
      [[ $# -ge 2 && -n "${2:-}" ]] || { echo "Error: --prefix requires a value" >&2; exit 1; }
      INSTALL_DIR="$2"
      shift 2
      ;;
    --no-path)
      UPDATE_PATH=0
      shift
      ;;
    --release)
      BUILD_PROFILE="release"
      shift
      ;;
    --system)
      USE_SYSTEM=1
      INSTALL_DIR="/usr/local/bin"
      shift
      ;;
    --repo)
      [[ $# -ge 2 ]] || { echo "Error: --repo requires a value" >&2; exit 1; }
      REPO_URL="$2"
      shift 2
      ;;
    --ref)
      [[ $# -ge 2 ]] || { echo "Error: --ref requires a value" >&2; exit 1; }
      REPO_REF="$2"
      shift 2
      ;;
    --keep-src)
      KEEP_SRC=1
      shift
      ;;
    --skip-tests)
      SKIP_TESTS=1
      shift
      ;;
    -h|--help)
      usage
      exit 0
      ;;
    *)
      echo "Error: unknown argument '$1'" >&2
      usage
      exit 1
      ;;
  esac
done

need_cmd cargo
need_cmd git
need_cmd mktemp

# Relative prefixes refer to the invocation directory, including after a fetch.
[[ "$INSTALL_DIR" == /* ]] || INSTALL_DIR="$PWD/$INSTALL_DIR"

if PROJECT_ROOT="$(local_source "${BASH_SOURCE[0]:-}")"; then
  echo "Using local source: $PROJECT_ROOT" >&2
else
  clone_dir="$(cd -- "${TMPDIR:-/tmp}" && mktemp -d "$PWD/macc-install.XXXXXX")"
  PROJECT_ROOT="$clone_dir/repo"
  if [[ "$KEEP_SRC" -eq 1 ]]; then
    echo "Using fetched source (kept): $PROJECT_ROOT" >&2
  else
    trap 'rm -rf -- "$clone_dir"' EXIT
  fi
  echo "Fetching source from $REPO_URL ($REPO_REF)..." >&2
  if ! git clone --quiet --depth 1 --branch "$REPO_REF" -- "$REPO_URL" "$PROJECT_ROOT" 2>/dev/null; then
    git clone --quiet -- "$REPO_URL" "$PROJECT_ROOT"
    git -C "$PROJECT_ROOT" checkout --quiet "$REPO_REF"
  fi
fi

cd "$PROJECT_ROOT"

BUILD_SHA="$(git rev-parse --short HEAD 2>/dev/null || echo "unknown")"
BUILD_DIRTY=""
# New untracked source files change the build as much as edits do.
if ! git diff --quiet HEAD -- 2>/dev/null || [[ -n "$(git status --porcelain --untracked-files=normal 2>/dev/null)" ]]; then
  BUILD_DIRTY="-dirty"
fi
export MACC_BUILD_SHA="${BUILD_SHA}${BUILD_DIRTY}"

# A committed revision is covered by CI; uncommitted changes are not. Never
# install them without the full test suite passing first.
if [[ -n "$BUILD_DIRTY" ]]; then
  if [[ "$SKIP_TESTS" -eq 1 ]]; then
    echo "Warning: installing ${MACC_BUILD_SHA} without running the test suite (--skip-tests)." >&2
  else
    need_cmd make
    echo "Uncommitted changes: running \`make test\` before installing ${MACC_BUILD_SHA}..." >&2
    if ! make test >&2; then
      echo "Error: refusing to install ${MACC_BUILD_SHA}: \`make test\` failed. Fix the failures, commit, or pass --skip-tests to install anyway (not recommended)." >&2
      exit 1
    fi
  fi
fi

if [[ "$BUILD_PROFILE" == "release" ]]; then
  need_cmd npm
  if [[ -d "$PROJECT_ROOT/web" ]]; then
    echo "Building web assets..." >&2
    (
      cd "$PROJECT_ROOT/web"
      if [[ ! -d node_modules ]]; then
        npm ci --include=dev
      fi
      npm run build
    ) >&2
  fi
  echo "Building macc (release) [${MACC_BUILD_SHA}]..." >&2
  cargo build --release
  BIN_PATH="$PROJECT_ROOT/target/release/macc"
else
  echo "Building macc (debug) [${MACC_BUILD_SHA}]..." >&2
  cargo build
  BIN_PATH="$PROJECT_ROOT/target/debug/macc"
fi

[[ -f "$BIN_PATH" ]] || {
  echo "Error: built binary not found at $BIN_PATH" >&2
  exit 1
}

UNINSTALL_SRC="$PROJECT_ROOT/scripts/uninstall.sh"
if [[ ! -f "$UNINSTALL_SRC" ]]; then
  echo "Error: uninstall script not found at $UNINSTALL_SRC" >&2
  exit 1
fi

if [[ "$USE_SYSTEM" -eq 1 ]]; then
  need_cmd sudo
  echo "Installing to $INSTALL_DIR (sudo required)..." >&2
  sudo install -d "$INSTALL_DIR"
  sudo install -m 0755 "$BIN_PATH" "$INSTALL_DIR/macc"
  sudo install -m 0755 "$UNINSTALL_SRC" "$INSTALL_DIR/macc-uninstall"
else
  install -d "$INSTALL_DIR"
  install -m 0755 "$BIN_PATH" "$INSTALL_DIR/macc"
  install -m 0755 "$UNINSTALL_SRC" "$INSTALL_DIR/macc-uninstall"
fi

if [[ "$UPDATE_PATH" -eq 1 && "$USE_SYSTEM" -eq 0 ]]; then
  update_shell_path "$INSTALL_DIR"
fi

echo "Installed:"
echo "  - $INSTALL_DIR/macc"
echo "  - $INSTALL_DIR/macc-uninstall"

INSTALLED_VERSION=""
if INSTALLED_VERSION="$("$INSTALL_DIR/macc" --version 2>/dev/null)"; then
  echo "  - version: $INSTALLED_VERSION"
else
  echo "Warning: post-install verification failed — '$INSTALL_DIR/macc --version' returned non-zero" >&2
fi

echo "Uninstall with: macc-uninstall"
echo "Then in a new project: macc init && macc"
