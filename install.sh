#!/usr/bin/env bash
set -euo pipefail

approve() {
  local answer
  if ! { printf '%s [y/N] ' "$1" >/dev/tty && read -r answer </dev/tty; } 2>/dev/null; then
    echo "No interactive terminal. Install the requested prerequisites manually and retry." >&2
    return 1
  fi
  case "$answer" in y|Y|yes|YES) return 0 ;; *) echo "Declined. No installation attempted for this step." >&2; return 1 ;; esac
}

resolve_tool() {
  local path="$1" link count=0
  while [ -L "$path" ]; do
    count=$((count + 1))
    if [ "$count" -gt 32 ]; then echo "Too many symlinks: $1" >&2; return 1; fi
    link="$(readlink "$path")"
    case "$link" in /*) path="$link" ;; *) path="$(dirname "$path")/$link" ;; esac
  done
  printf '%s/%s\n' "$(cd -P "$(dirname "$path")" && pwd)" "$(basename "$path")"
}

resolve_rust() {
  local root candidate chosen="" default="" host
  if [ -n "${ROSTER_CARGO:-}" ] && [ -x "$ROSTER_CARGO" ]; then
    RESOLVED_CARGO="$ROSTER_CARGO"
  fi
  case "$(uname -s)-$(uname -m)" in
    Linux-x86_64) host=x86_64-unknown-linux-gnu ;;
    Linux-aarch64|Linux-arm64) host=aarch64-unknown-linux-gnu ;;
    Darwin-x86_64) host=x86_64-apple-darwin ;;
    Darwin-arm64|Darwin-aarch64) host=aarch64-apple-darwin ;;
    *) host="" ;;
  esac
  for root in "${RUSTUP_HOME:-}" "$HOME/.rustup" "$HOME/rustup"; do
    [ -n "$root" ] && [ -d "$root/toolchains" ] || continue
    if [ -n "${RUSTUP_TOOLCHAIN:-}" ] && [ -x "$root/toolchains/$RUSTUP_TOOLCHAIN/bin/cargo" ] && [ -x "$root/toolchains/$RUSTUP_TOOLCHAIN/bin/rustc" ]; then
      chosen="$root/toolchains/$RUSTUP_TOOLCHAIN"; break
    fi
    if [ -f "$root/settings.toml" ]; then
      while IFS='=' read -r key value; do
        key="$(printf '%s' "$key" | tr -d '[:space:]')"
        if [ "$key" = default_toolchain ]; then
          default="$(printf '%s' "$value" | tr -d '[:space:]' | tr -d '"\047')"
          break
        fi
      done < "$root/settings.toml"
      if [ -n "$default" ] && [ -x "$root/toolchains/$default/bin/cargo" ] && [ -x "$root/toolchains/$default/bin/rustc" ]; then
        chosen="$root/toolchains/$default"; break
      fi
    fi
    if [ -n "$host" ] && [ -x "$root/toolchains/stable-$host/bin/cargo" ] && [ -x "$root/toolchains/stable-$host/bin/rustc" ]; then
      chosen="$root/toolchains/stable-$host"; break
    fi
    for candidate in "$root"/toolchains/stable-*; do
      if [ -x "$candidate/bin/cargo" ] && [ -x "$candidate/bin/rustc" ]; then chosen="$candidate"; break; fi
    done
    [ -n "$chosen" ] && break
  done
  if [ -n "$chosen" ]; then
    root="$(dirname "$(dirname "$chosen")")"
    export RUSTUP_HOME="$root"
    export RUSTUP_TOOLCHAIN="$(basename "$chosen")"
    if [ -d "$(dirname "$root")/.cargo" ]; then export CARGO_HOME="$(dirname "$root")/.cargo"; fi
    if [ -n "${CARGO_HOME:-}" ] && [[ "$CARGO_HOME" == *session-state* ]] && [ ! -x "$CARGO_HOME/bin/cargo" ]; then unset CARGO_HOME; fi
    export RUSTC="$chosen/bin/rustc"
    export PATH="$chosen/bin:$PATH"
    RESOLVED_CARGO="$chosen/bin/cargo"
  else
    if [[ "${RUSTUP_HOME:-}" == *session-state* ]]; then unset RUSTUP_HOME; fi
    if [[ "${CARGO_HOME:-}" == *session-state* ]] && [ ! -x "$CARGO_HOME/bin/cargo" ]; then unset CARGO_HOME; fi
  fi
}

main() {
  umask 077
  ROSTER_HOME="${ROSTER_MACHINE_HOME:-$HOME}/.roster"
  INSTALL_DIR="${ROSTER_INSTALLATION_ROOT:-$ROSTER_HOME/installation}"
  BIN_DIR="$HOME/.local/bin"
  ROSTER_BIN_DIR="$ROSTER_HOME/bin"
  REPO_URL="https://github.com/R4yHarris/github-agent-roster.git"

  OS_NAME="$(uname -s)"
  echo "=== github-agent-roster installer ($OS_NAME $(uname -m)) ==="
  if [ -n "${ROSTER_PREBUILT_BIN:-}" ] && [ ! -x "$ROSTER_PREBUILT_BIN" ]; then
    echo "ROSTER_PREBUILT_BIN must name an executable file." >&2
    return 1
  fi
  if [ -z "${ROSTER_PREBUILT_BIN:-}" ] && [ "$OS_NAME" = "Linux" ] && command -v apt-get >/dev/null 2>&1; then
    NEED_APT=0
    command -v pkg-config >/dev/null 2>&1 || NEED_APT=1
    command -v cc >/dev/null 2>&1 || NEED_APT=1
    command -v git >/dev/null 2>&1 || NEED_APT=1
    command -v curl >/dev/null 2>&1 || NEED_APT=1
    if [ ! -f /usr/include/openssl/ssl.h ] && [ ! -f /usr/include/x86_64-linux-gnu/openssl/opensslconf.h ] && [ ! -f /usr/include/aarch64-linux-gnu/openssl/opensslconf.h ]; then
      NEED_APT=1
    fi
    if [ "$NEED_APT" -eq 1 ]; then
      approve "Install build-essential, pkg-config, libssl-dev, git, curl and ca-certificates using apt with administrator privileges?"
      run_root() {
        if [ "$(id -u)" -eq 0 ]; then
          "$@" </dev/null
        elif command -v sudo >/dev/null 2>&1; then
          sudo "$@" </dev/tty
        else
          echo "sudo is not installed. Ask your administrator to install the prerequisites." >&2
          return 1
        fi
      }
      run_root apt-get update -qq
      run_root env DEBIAN_FRONTEND=noninteractive apt-get install -y -qq build-essential pkg-config libssl-dev git curl ca-certificates
    fi
  fi

  if [ -f "$HOME/.cargo/env" ]; then
    # shellcheck disable=SC1091
    . "$HOME/.cargo/env"
  fi
  RESOLVED_CARGO=""
  resolve_rust
  if ! command -v git >/dev/null 2>&1; then
    echo "Install Git first (on macOS run xcode-select --install) and retry." >&2
    return 1
  fi
  if [ -z "${ROSTER_PREBUILT_BIN:-}" ] && { ! command -v cargo >/dev/null 2>&1 || ! cargo --version >/dev/null 2>&1; }; then
    approve "Install the native Rust toolchain in your account with rustup?"
    if command -v rustup >/dev/null 2>&1; then
      rustup default stable
    else
      echo "-> Installing Rust toolchain via rustup..."
      curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y
      # shellcheck disable=SC1091
      . "$HOME/.cargo/env"
    fi
    resolve_rust
  fi

  NVM_DIR="${NVM_DIR:-$HOME/.nvm}"

  mkdir -p "$ROSTER_HOME" "$ROSTER_HOME/vault" "$ROSTER_BIN_DIR" "$BIN_DIR"
  chmod 700 "$ROSTER_HOME" "$ROSTER_HOME/vault"

  SCRIPT_SOURCE_DIR="${ROSTER_INSTALL_SOURCE:-}"
  if [ -z "$SCRIPT_SOURCE_DIR" ] && [ -n "${BASH_SOURCE[0]:-}" ] && [ -f "${BASH_SOURCE[0]}" ]; then
    CANDIDATE_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
    if [ -f "$CANDIDATE_DIR/Cargo.toml" ] && [ -d "$CANDIDATE_DIR/rust" ]; then
      SCRIPT_SOURCE_DIR="$CANDIDATE_DIR"
    fi
  fi

  if [ -n "$SCRIPT_SOURCE_DIR" ] && [ "$SCRIPT_SOURCE_DIR" = "$INSTALL_DIR" ]; then
    echo "-> Using existing installation at $INSTALL_DIR..."
    git -c core.autocrlf=false -C "$INSTALL_DIR" submodule update --init --recursive </dev/null
  elif [ -e "$INSTALL_DIR/.git" ]; then
    echo "-> Updating installation at $INSTALL_DIR..."
    branch="$(git -C "$INSTALL_DIR" branch --show-current)"
    changes="$(git -C "$INSTALL_DIR" status --porcelain --ignore-submodules=none)"
    if [ "$branch" != main ] || [ -n "$changes" ] || [ ! -d "$INSTALL_DIR/.git" ]; then
      echo "Expected a clean standalone main installation. Preserve your edits and select a separate ROSTER_INSTALLATION_ROOT." >&2
      return 1
    fi
    git -c core.autocrlf=false -C "$INSTALL_DIR" fetch --prune origin main </dev/null
    git -C "$INSTALL_DIR" merge-base --is-ancestor HEAD FETCH_HEAD || { echo 'Local commits found; refusing to reset.' >&2; return 1; }
    git -c core.autocrlf=false -C "$INSTALL_DIR" merge --ff-only FETCH_HEAD </dev/null
    git -c core.autocrlf=false -C "$INSTALL_DIR" submodule update --init --recursive </dev/null
  elif [ -n "${ROSTER_INSTALL_SOURCE:-}" ]; then
    echo "-> Cloning local source checkout $SCRIPT_SOURCE_DIR into $INSTALL_DIR..."
    git -c core.autocrlf=false clone --branch main --recurse-submodules "$SCRIPT_SOURCE_DIR" "$INSTALL_DIR" </dev/null
    git -C "$INSTALL_DIR" remote set-url origin "$REPO_URL"
  else
    echo "-> Cloning $REPO_URL into $INSTALL_DIR..."
    git -c core.autocrlf=false clone --branch main --recurse-submodules "$REPO_URL" "$INSTALL_DIR" </dev/null
  fi
  contracts="$INSTALL_DIR/vendor/github-agent-contracts"
  expected="$(git -C "$INSTALL_DIR" rev-parse HEAD:vendor/github-agent-contracts)"
  if [ ! -f "$contracts/scripts/agent-pr.mjs" ] || [ "$(git -C "$contracts" rev-parse HEAD)" != "$expected" ]; then
    echo "Contracts checkout is incomplete or does not match its pin. Check the submodule and retry." >&2
    return 1
  fi

  if [ -n "${ROSTER_PREBUILT_BIN:-}" ] && [ -f "$ROSTER_PREBUILT_BIN" ]; then
    echo "-> Installing prebuilt binary from $ROSTER_PREBUILT_BIN..."
    built="$ROSTER_PREBUILT_BIN"
  else
    echo "-> Building native Rust release binary (roster)..."
    (cd "$INSTALL_DIR" && "${RESOLVED_CARGO:-cargo}" build --release --locked --target-dir target </dev/null)
    built="$INSTALL_DIR/target/release/roster"
  fi
  "$built" --version | grep -q '^roster ' || { echo 'Binary version check failed.' >&2; return 1; }
  for dir in "$ROSTER_BIN_DIR" "$BIN_DIR"; do
    staged="$(mktemp "$dir/.roster.XXXXXXXX")"
    trap 'rm -f "$staged"' EXIT
    cp "$built" "$staged"
    chmod 755 "$staged"
    mv -f "$staged" "$dir/roster"
    trap - EXIT
  done

  staged="$(mktemp "$ROSTER_HOME/.revision.XXXXXXXX")"
  trap 'rm -f "$staged"' EXIT
  git -C "$INSTALL_DIR" rev-parse HEAD > "$staged"
  chmod 600 "$staged"
  mv -f "$staged" "$ROSTER_HOME/installed-revision"
  trap - EXIT

  SEED_SOURCE_DIR="${ROSTER_SEED_DIR:-}"
  if [ -z "$SEED_SOURCE_DIR" ] && [ -n "$SCRIPT_SOURCE_DIR" ] && [ -d "$SCRIPT_SOURCE_DIR/.roster" ]; then
    SEED_SOURCE_DIR="$SCRIPT_SOURCE_DIR/.roster"
  fi

  if [ ! -f "$ROSTER_HOME/config.yml" ]; then
    if [ -n "$SEED_SOURCE_DIR" ] && [ -f "$SEED_SOURCE_DIR/config.yml" ]; then
      cp "$SEED_SOURCE_DIR/config.yml" "$ROSTER_HOME/config.yml"
    else
      cp "$INSTALL_DIR/roster.config.example.yml" "$ROSTER_HOME/config.yml"
    fi
  fi
  chmod 600 "$ROSTER_HOME/config.yml"

  if [ ! -f "$ROSTER_HOME/fleet.yml" ]; then
    if [ -n "$SEED_SOURCE_DIR" ] && [ -f "$SEED_SOURCE_DIR/fleet.yml" ]; then
      cp "$SEED_SOURCE_DIR/fleet.yml" "$ROSTER_HOME/fleet.yml"
    else
      printf "profiles: []\n" > "$ROSTER_HOME/fleet.yml"
    fi
  fi
  chmod 600 "$ROSTER_HOME/fleet.yml"

  if [ ! -f "$ROSTER_HOME/capabilities.yml" ]; then
    if [ -n "$SEED_SOURCE_DIR" ] && [ -f "$SEED_SOURCE_DIR/capabilities.yml" ]; then
      cp "$SEED_SOURCE_DIR/capabilities.yml" "$ROSTER_HOME/capabilities.yml"
    else
      printf "capabilities: []\n" > "$ROSTER_HOME/capabilities.yml"
    fi
  fi
  chmod 600 "$ROSTER_HOME/capabilities.yml"

  GIT_REAL="$(resolve_tool "$(command -v git)")"
  CARGO_REAL=""
  if [ -n "$RESOLVED_CARGO" ]; then
    CARGO_REAL="$(resolve_tool "$RESOLVED_CARGO")"
  elif command -v rustup >/dev/null 2>&1 && rustup which cargo >/dev/null 2>&1; then
    CARGO_REAL="$(resolve_tool "$(rustup which cargo)")"
  elif command -v cargo >/dev/null 2>&1; then
    CARGO_REAL="$(resolve_tool "$(command -v cargo)")"
    if [ "${CARGO_REAL##*/}" = rustup ]; then CARGO_REAL=""; fi
  fi
  NODE20_REAL=""
  if [ -d "$NVM_DIR/versions/node" ]; then
    V20_DIR="$(ls "$NVM_DIR/versions/node" 2>/dev/null | grep '^v20\.' | tail -n 1 || true)"
    if [ -n "$V20_DIR" ] && [ -x "$NVM_DIR/versions/node/$V20_DIR/bin/node" ]; then
      NODE20_REAL="$(resolve_tool "$NVM_DIR/versions/node/$V20_DIR/bin/node")"
    fi
  fi
  if [ -z "$NODE20_REAL" ] && command -v node >/dev/null 2>&1; then
    if node --version 2>/dev/null | grep -q '^v20\.'; then
      NODE20_REAL="$(resolve_tool "$(command -v node)")"
    fi
  fi

  {
    printf 'export PATH=%q:"$PATH"\n' "$BIN_DIR:$ROSTER_BIN_DIR:$HOME/.cargo/bin"
    printf 'export ROSTER_MACHINE_HOME=%q\n' "${ROSTER_MACHINE_HOME:-$HOME}"
    printf 'export ROSTER_INSTALLATION_ROOT=%q\n' "$INSTALL_DIR"
    printf 'export ROSTER_GIT=%q\n' "$GIT_REAL"
    if [ -n "$CARGO_REAL" ]; then printf 'export ROSTER_CARGO=%q\n' "$CARGO_REAL"; fi
    if [ -n "$NODE20_REAL" ]; then printf 'export ROSTER_NODE20=%q\n' "$NODE20_REAL"; fi
  } > "$ROSTER_HOME/env.sh"
  chmod 600 "$ROSTER_HOME/env.sh"

  printf -v SOURCE_LINE '[ -f %q ] && . %q' "$ROSTER_HOME/env.sh" "$ROSTER_HOME/env.sh"
  if [ "${ROSTER_NO_PROFILE:-}" != 1 ]; then
    for rc in "$HOME/.bashrc" "$HOME/.profile" "$HOME/.zshrc" "$HOME/.bash_profile"; do
      if [ ! -f "$rc" ] && [ "$rc" = "$HOME/.bash_profile" ]; then continue; fi
      if [ ! -f "$rc" ] || ! grep -Fq '.roster/env.sh' "$rc"; then
        printf '\n%s\n' "$SOURCE_LINE" >> "$rc"
      fi
    done
  fi

  # shellcheck disable=SC1090
  . "$ROSTER_HOME/env.sh"

  echo ""
  echo "=== Machine-scoped configuration initialized in $ROSTER_HOME ==="
  echo "  Binary:        $BIN_DIR/roster"
  echo "  Installation:  $INSTALL_DIR"
  echo "  Config:        $ROSTER_HOME/config.yml"
  echo "  Fleet:         $ROSTER_HOME/fleet.yml"
  echo "  Capabilities:  $ROSTER_HOME/capabilities.yml"
  echo "  Vault:         $ROSTER_HOME/vault"
  echo "  Environment:   $ROSTER_HOME/env.sh"
  echo ""
  (
    cd "$INSTALL_DIR"
    "$BIN_DIR/roster" doctor
    echo ""
    "$BIN_DIR/roster" fleet list
  )
  echo ""
  printf "Next: source %q (or open a new shell), then 'roster onboard --discover', 'roster' or 'roster update --check'.\n" "$ROSTER_HOME/env.sh"
}

main "$@"
