#!/usr/bin/env bash
# Build chrome-controller and install the release binary at a stable path
# outside Cargo's target directory:
#
#   ~/.chrome-controller/bin/chrome-controller
#
# MCP clients and Chrome Native Messaging should run that path, never
# target/release/: disk cleanups delete target/ (and this script cleans target/
# after a successful build/install by default unless --keep-target is passed).
# Re-running this script is the reinstall; it is idempotent, never overwrites a
# binary in place, and keeps the replaced one as *.previous.
set -euo pipefail
unset CDPATH

readonly BIN_NAME="chrome-controller"
readonly DEFAULT_PREFIX_NAME=".chrome-controller"
readonly SMOKE_TIMEOUT_VAR="CHROME_CONTROLLER_INSTALL_SMOKE_TIMEOUT"
case $(uname -s) in
  Linux) readonly LOCKF=/usr/bin/flock ;;
  *) readonly LOCKF=/usr/bin/lockf ;;
esac

usage() {
  cat <<EOF
Usage: scripts/install.sh [--skip-build] [--binary PATH] [--prefix DIR] [--keep-target] [--extension-id ID]

Builds the release binary (cargo build --release --locked) and installs it as
  <prefix>/bin/$BIN_NAME   (default prefix: \$HOME/$DEFAULT_PREFIX_NAME)

Re-running reinstalls. An identical binary is left in place; a different one
must pass smoke tests (--version and MCP initialize), then replaces the
installed one atomically, and the replaced one is kept as
<prefix>/bin/$BIN_NAME.previous. After a successful build/install (unless
--keep-target or --binary is passed), Cargo's target/ directory is cleaned so
large build artifacts do not accumulate on disk.

  --skip-build        install the existing release artifact without building
                      (honours CARGO_TARGET_DIR, CARGO_BUILD_TARGET_DIR, CARGO_BUILD_TARGET)
  --binary PATH       install PATH instead of the Cargo artifact (no build, no cargo clean);
                      roll back with --binary <prefix>/bin/$BIN_NAME.previous
  --prefix DIR        absolute install prefix
  --keep-target       skip running cargo clean after install
  --extension-id ID   register Chrome Native Messaging host manifest pointing to <prefix>/bin/$BIN_NAME
  -h, --help          show this help

$SMOKE_TIMEOUT_VAR  smoke-test timeout in seconds (default 10)
EOF
}

die() {
  echo "install: error: $*" >&2
  exit 1
}

log() {
  echo "install: $*"
}

usage_error() {
  echo "install: $*" >&2
  usage >&2
  exit 2
}

STAGED=""
PREV_STAGED=""
SMOKE_PID=""
SMOKE_IN=""
SMOKE_OUT=""
SMOKE_ERR=""
SMOKE_SETSID=0
LOCK_STATE=""
LOCK_HELPER_PID=""
SMOKE_TIMEOUT_SECONDS=10

strip_trailing_slashes() {
  local p=$1
  while [ "$p" != "/" ] && [ "${p%/}" != "$p" ]; do
    p=${p%/}
  done
  printf '%s' "$p"
}

collect_descendants() {
  local root_pid=$1 ps_table
  ps_table=$(ps -eo pid=,ppid= 2>/dev/null || true)
  [ -n "$ps_table" ] || return 0
  printf '%s\n' "$ps_table" | awk -v root="$root_pid" '
    {
      p = $1 + 0; pp = $2 + 0;
      if (p > 0 && pp > 0) {
        children[pp] = (children[pp] ? children[pp] " " : "") p;
      }
    }
    END {
      q_head = 1; q_tail = 1; q[1] = root + 0;
      n = 0;
      while (q_head <= q_tail) {
        cur = q[q_head++];
        split(children[cur], list, " ");
        for (i in list) {
          c = list[i] + 0;
          if (c > 0 && !seen[c]++) {
            q[++q_tail] = c;
            desc[++n] = c;
          }
        }
      }
      for (i = n; i >= 1; i--) {
        print desc[i];
      }
    }
  '
}

kill_smoke_target() {
  local sig=$1 desc=""
  [ -n "$SMOKE_PID" ] || return 0
  if [ "$SMOKE_SETSID" -eq 1 ]; then
    /bin/kill "-$sig" -- "-$SMOKE_PID" 2>/dev/null || true
  else
    desc=$(collect_descendants "$SMOKE_PID")
    if [ -n "$desc" ]; then
      kill "-$sig" $desc 2>/dev/null || true
    fi
    if command -v pkill >/dev/null 2>&1; then
      pkill "-$sig" -P "$SMOKE_PID" 2>/dev/null || true
    fi
    kill "-$sig" "$SMOKE_PID" 2>/dev/null || true
  fi
}

cleanup() {
  if [ -n "$SMOKE_PID" ]; then
    kill_smoke_target KILL
    wait "$SMOKE_PID" 2>/dev/null || true
    SMOKE_PID=""
  fi
  if [ -n "$LOCK_HELPER_PID" ]; then
    local lock_desc=""
    lock_desc=$(collect_descendants "$LOCK_HELPER_PID")
    if [ -n "$lock_desc" ]; then
      kill -KILL $lock_desc 2>/dev/null || true
    fi
    if command -v pkill >/dev/null 2>&1; then
      pkill -KILL -P "$LOCK_HELPER_PID" 2>/dev/null || true
    fi
    kill -KILL "$LOCK_HELPER_PID" 2>/dev/null || true
    wait "$LOCK_HELPER_PID" 2>/dev/null || true
    LOCK_HELPER_PID=""
  fi
  for tmpf in "$SMOKE_IN" "$SMOKE_OUT" "$SMOKE_ERR" "$STAGED" "$PREV_STAGED"; do
    if [ -n "$tmpf" ]; then
      rm -f "$tmpf"
    fi
  done
  SMOKE_IN=""
  SMOKE_OUT=""
  SMOKE_ERR=""
  STAGED=""
  PREV_STAGED=""
  if [ -n "$LOCK_STATE" ]; then
    # Closing the holder's pipe ends it, which releases the kernel lock.
    exec 9>&-
    rm -f "$LOCK_STATE" "$LOCK_STATE.fifo"
    LOCK_STATE=""
  fi
}

# Runs "$@" with $1 as smoke dir and $2 on stdin, stdout in $SMOKE_OUT, stderr
# in $SMOKE_ERR, bounded by the smoke timeout. Returns the command's status, or
# 124 after killing the process tree on timeout (SIGTERM, then SIGKILL).
run_bounded() {
  local smoke_dir=$1 input=$2 ticks=0 max status=0 descendants=""
  shift 2
  max=$((SMOKE_TIMEOUT_SECONDS * 5))
  SMOKE_IN=$(mktemp "$smoke_dir/.$BIN_NAME.smoke-in.XXXXXX") || return 1
  SMOKE_OUT=$(mktemp "$smoke_dir/.$BIN_NAME.smoke-out.XXXXXX") || return 1
  SMOKE_ERR=$(mktemp "$smoke_dir/.$BIN_NAME.smoke-err.XXXXXX") || return 1
  printf '%s' "$input" >"$SMOKE_IN" || return 1
  SMOKE_SETSID=0
  if [ "$(uname -s)" = "Linux" ] && command -v setsid >/dev/null 2>&1; then
    SMOKE_SETSID=1
    setsid "$@" <"$SMOKE_IN" >"$SMOKE_OUT" 2>"$SMOKE_ERR" 9>&- &
  else
    "$@" <"$SMOKE_IN" >"$SMOKE_OUT" 2>"$SMOKE_ERR" 9>&- &
  fi
  SMOKE_PID=$!
  while kill -0 "$SMOKE_PID" 2>/dev/null; do
    if [ "$ticks" -ge "$max" ]; then
      descendants=$(collect_descendants "$SMOKE_PID")
      kill_smoke_target TERM
      ticks=0
      while kill -0 "$SMOKE_PID" 2>/dev/null && [ "$ticks" -lt 5 ]; do
        sleep 0.2
        ticks=$((ticks + 1))
      done
      kill_smoke_target KILL
      if [ -n "$descendants" ]; then
        kill -KILL $descendants 2>/dev/null || true
      fi
      wait "$SMOKE_PID" 2>/dev/null || true
      SMOKE_PID=""
      SMOKE_SETSID=0
      rm -f "$SMOKE_IN"
      SMOKE_IN=""
      return 124
    fi
    sleep 0.2
    ticks=$((ticks + 1))
  done
  wait "$SMOKE_PID" || status=$?
  SMOKE_PID=""
  SMOKE_SETSID=0
  rm -f "$SMOKE_IN"
  SMOKE_IN=""
  return "$status"
}

readonly INITIALIZE_REQUEST='{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05","capabilities":{},"clientInfo":{"name":"install-smoke-test","version":"1"}}}'

verify_mcp_initialize_output() {
  local out_file=$1
  if command -v node >/dev/null 2>&1; then
    node -e '
      const fs = require("fs");
      const lines = fs.readFileSync(process.argv[1], "utf8").split(/\r?\n/).filter(Boolean);
      for (const line of lines) {
        try {
          const msg = JSON.parse(line);
          if (
            msg &&
            typeof msg === "object" &&
            !Array.isArray(msg) &&
            msg.id === 1 &&
            !msg.error &&
            msg.result &&
            typeof msg.result === "object" &&
            msg.result.serverInfo &&
            msg.result.serverInfo.name === process.argv[2]
          ) {
            process.exit(0);
          }
        } catch {}
      }
      process.exit(1);
    ' "$out_file" "$BIN_NAME" 9>&- 2>/dev/null
    return $?
  fi
  ! grep -q '"error"' "$out_file" &&
    grep -q '"result"' "$out_file" &&
    grep -q "\"name\":\"$BIN_NAME\"" "$out_file"
}

# Verifies both `--version` output on stdout and a real MCP `initialize` stdio
# handshake on stdout (with clean exit on EOF) before promoting the candidate.
smoke_test() {
  local candidate=$1 smoke_dir=$2 ok=1
  if run_bounded "$smoke_dir" "" "$candidate" --version; then
    if grep -Eq "^$BIN_NAME " "$SMOKE_OUT"; then
      rm -f "$SMOKE_OUT" "$SMOKE_ERR"
      SMOKE_OUT=""
      SMOKE_ERR=""
      if run_bounded "$smoke_dir" "$INITIALIZE_REQUEST"$'\n' "$candidate" mcp; then
        if verify_mcp_initialize_output "$SMOKE_OUT"; then
          ok=0
        fi
      fi
    fi
  fi
  rm -f "$SMOKE_OUT" "$SMOKE_ERR"
  SMOKE_OUT=""
  SMOKE_ERR=""
  return "$ok"
}

parse_smoke_timeout() {
  local value=${!SMOKE_TIMEOUT_VAR:-10}
  case $value in
    '' | 0* | *[!0-9]* | ?????*) die "$SMOKE_TIMEOUT_VAR must be a whole number of seconds from 1 to 9999: $value" ;;
  esac
  SMOKE_TIMEOUT_SECONDS=$value
}

dir_uid_and_mode() {
  local dir=$1
  case $(uname -s) in
    Darwin) stat -f '%u %p' "$dir" ;;
    *) stat -c '%u %a' "$dir" ;;
  esac
}

ensure_dir() {
  local dir uid mode my_uid meta perm_octal
  dir=$(strip_trailing_slashes "$1")
  if [ -L "$dir" ]; then
    die "refusing to use a symlink: $dir"
  fi
  if [ -e "$dir" ] && [ ! -d "$dir" ]; then
    die "not a directory: $dir"
  fi
  if [ ! -d "$dir" ]; then
    (umask 077 && mkdir -p "$dir") || die "cannot create $dir"
    return 0
  fi
  my_uid=$(id -u)
  meta=$(dir_uid_and_mode "$dir") || die "cannot inspect directory permissions: $dir"
  uid=""
  mode=""
  read -r uid mode <<EOF
$meta
EOF
  [ -n "$uid" ] && [ -n "$mode" ] || die "cannot parse directory permissions for $dir: $meta"
  [ "$uid" = "$my_uid" ] || die "directory is not owned by current user ($my_uid): $dir (owned by $uid)"
  case $mode in
    '' | *[!0-7]*) die "unexpected directory mode for $dir: $mode" ;;
  esac
  perm_octal=$(printf '%o' "$(( (8#$mode) & 07777 ))")
  if [ $(( (8#$mode) & 07022 )) -ne 0 ]; then
    die "refusing group-, world-writable, or special-mode directory: $dir (mode $perm_octal)"
  fi
  if [ $(( (8#$mode) & 07777 )) -ne $(( 8#700 )) ]; then
    chmod u=rwx,go=,u-s,g-s,o-t "$dir" || die "cannot set private permissions (0700) on $dir"
  fi
}

# Takes an exclusive kernel lock (lockf(1) on macOS, flock(1) on Linux) held by
# a helper that lives exactly as long as this script's fd 9: any exit,
# including SIGKILL, releases it, so a lock is never stale.
acquire_lock() {
  local prefix=$1 lock="$1/.install.lock" fifo state ticks=0
  if [ -L "$lock" ]; then
    die "refusing to use a symlink: $lock"
  fi
  if [ -e "$lock" ] && [ ! -f "$lock" ]; then
    die "not a regular file: $lock"
  fi
  LOCK_STATE=$(mktemp "$prefix/.install.state.XXXXXX") || die "cannot create lock state in $prefix"
  fifo="$LOCK_STATE.fifo"
  mkfifo -m 600 "$fifo" || die "cannot create $fifo"
  if [ -x "$LOCKF" ]; then
    if [ "$LOCKF" = "/usr/bin/flock" ]; then
      /bin/sh -c '"$1" -E 75 -x -n "$2" /bin/sh -c "echo locked >\"\$1\"; exec cat >/dev/null" sh "$3" || echo "exit $?" >>"$3"' \
        sh "$LOCKF" "$lock" "$LOCK_STATE" <"$fifo" &
    else
      /bin/sh -c '"$1" -s -t 0 "$2" /bin/sh -c "echo locked >\"\$1\"; exec cat >/dev/null" sh "$3" || echo "exit $?" >>"$3"' \
        sh "$LOCKF" "$lock" "$LOCK_STATE" <"$fifo" &
    fi
  elif command -v flock >/dev/null 2>&1; then
    /bin/sh -c 'flock -E 75 -x -n "$1" /bin/sh -c "echo locked >\"\$1\"; exec cat >/dev/null" sh "$2" || echo "exit $?" >>"$2"' \
      sh "$lock" "$LOCK_STATE" <"$fifo" &
  else
    die "neither $LOCKF nor flock is available to acquire $lock"
  fi
  LOCK_HELPER_PID=$!
  exec 9>"$fifo"
  rm -f "$fifo"
  while [ "$ticks" -lt 100 ]; do
    state=$(cat "$LOCK_STATE")
    case $state in
      locked*)
        LOCK_HELPER_PID=""
        return 0
        ;;
      "exit 75"*)
        LOCK_HELPER_PID=""
        die "another install is running (lock: $lock)"
        ;;
      exit*)
        LOCK_HELPER_PID=""
        die "cannot take the install lock $lock ($state)"
        ;;
    esac
    sleep 0.1
    ticks=$((ticks + 1))
  done
  die "timed out taking the install lock $lock"
}

# Holding the lock, any staged/smoke file under prefix is an orphan of a killed install.
sweep_orphans() {
  local prefix=$1 bin_dir=$2
  find "$bin_dir" -maxdepth 1 -type f \( -name ".$BIN_NAME.install.*" -o -name ".$BIN_NAME.previous.*" -o -name ".$BIN_NAME.smoke-*" \) -exec rm -f {} + 2>/dev/null || true
  find "$prefix" -maxdepth 1 \( -type f -o -type p \) \( -name '.install.state.*' -o -name ".$BIN_NAME.smoke-*" \) -mmin +1 -exec rm -f {} + 2>/dev/null || true
}

resolve_target_dir() {
  local repo_root=$1 meta dir=""
  if meta=$(cd "$repo_root" && "${CARGO:-cargo}" metadata --format-version 1 --no-deps 9>&- 2>/dev/null); then
    if command -v node >/dev/null 2>&1; then
      dir=$(printf '%s' "$meta" | node -e '
        const fs = require("fs");
        try {
          const m = JSON.parse(fs.readFileSync(0, "utf8"));
          if (m && typeof m.target_directory === "string") process.stdout.write(m.target_directory);
        } catch {}
      ' 9>&- 2>/dev/null || true)
    else
      dir=$(printf '%s' "$meta" | sed -n 's/.*"target_directory":"\([^"]*\)".*/\1/p')
    fi
  fi
  if [ -z "$dir" ]; then
    dir=${CARGO_BUILD_TARGET_DIR:-${CARGO_TARGET_DIR:-$repo_root/target}}
    case $dir in
      /*) ;;
      *) dir="$repo_root/$dir" ;;
    esac
  fi
  printf '%s' "$dir"
}

build_artifact() {
  local repo_root=$1 json exe=""
  log "building $BIN_NAME (cargo build --release --locked)" >&2
  json=$(cd "$repo_root" && "${CARGO:-cargo}" build --release --locked --bin "$BIN_NAME" --message-format=json-render-diagnostics 9>&-) ||
    die "cargo build failed; the installed binary is unchanged"
  if command -v node >/dev/null 2>&1; then
    exe=$(printf '%s\n' "$json" | node -e '
      const fs = require("fs");
      const path = require("path");
      const target = process.argv[1];
      let found = "";
      for (const line of fs.readFileSync(0, "utf8").split(/\r?\n/)) {
        if (!line) continue;
        try {
          const msg = JSON.parse(line);
          if (msg && typeof msg.executable === "string" && path.basename(msg.executable) === target) {
            found = msg.executable;
          }
        } catch {}
      }
      if (found) process.stdout.write(found);
    ' "$BIN_NAME" 9>&- 2>/dev/null || true)
  else
    exe=$(printf '%s\n' "$json" | sed -n 's/.*"executable":"\([^"]*\)".*/\1/p' | grep "/$BIN_NAME\$" | tail -n 1 || true)
  fi
  [ -n "$exe" ] || die "cargo build did not report the $BIN_NAME executable"
  echo "$exe"
}

# The artifact of a previous build, found the way cargo would place it.
existing_artifact() {
  local repo_root=$1 dir
  dir=$(resolve_target_dir "$repo_root")
  echo "$dir/${CARGO_BUILD_TARGET:+$CARGO_BUILD_TARGET/}release/$BIN_NAME"
}

clean_target_dir() {
  local repo_root=$1 target_dir size=""
  target_dir=$(resolve_target_dir "$repo_root")
  if [ ! -e "$target_dir" ]; then
    return 0
  fi
  if [ -d "$target_dir" ] && command -v du >/dev/null 2>&1; then
    size=$(du -sh "$target_dir" 2>/dev/null | awk '{print $1}' || true)
  fi
  if (cd "$repo_root" && "${CARGO:-cargo}" clean --manifest-path "$repo_root/Cargo.toml" 9>&- >/dev/null); then
    if [ -n "$size" ]; then
      log "cleaned Cargo target directory $target_dir (freed $size)"
    else
      log "cleaned Cargo target directory $target_dir"
    fi
  else
    log "warning: cargo clean failed for $target_dir; the installed binary is intact"
  fi
}

escape_ere() {
  printf '%s' "$1" | sed 's/[][\.^$*+?(){}|]/\\&/g'
}

warn_running() {
  local dest=$1 escaped_dest pids=""
  escaped_dest=$(escape_ere "$dest")
  pids=$(pgrep -f -- "^($escaped_dest|/bin/(ba)?sh[[:space:]]+$escaped_dest)( |\$)" 2>/dev/null || true)
  # Deduplicate and exclude our own PID and parent wrapper PID.
  pids=$(printf '%s\n' $pids | awk -v self="$$" -v parent="$PPID" '$1 != "" && $1 != self && $1 != parent && !seen[$1]++ { out = (out ? out " " : "") $1 } END { print out }')
  if [ -n "$pids" ]; then
    log "note: running $BIN_NAME processes keep the old binary until restarted (pids: $pids); toggle the extension in chrome://extensions if Native Host is running"
  fi
}

native_manifest_path() {
  if [ -z "${HOME:-}" ]; then
    return 1
  fi
  case $(uname -s) in
    Darwin)
      printf '%s\n' "$HOME/Library/Application Support/Google/Chrome/NativeMessagingHosts/com.dst.chrome_controller.json"
      ;;
    *)
      local config_home="$HOME/.config"
      case ${XDG_CONFIG_HOME:-} in
        /*)
          config_home=$(strip_trailing_slashes "$XDG_CONFIG_HOME")
          if [ "$config_home" = "/" ]; then
            config_home=""
          fi
          ;;
      esac
      printf '%s\n' "$config_home/google-chrome/NativeMessagingHosts/com.dst.chrome_controller.json"
      ;;
  esac
}

manifest_points_to() {
  local manifest=$1 expected=$2
  node -e '
    const fs = require("fs");
    try {
      const parsed = JSON.parse(fs.readFileSync(process.argv[1], "utf8"));
      process.exit(parsed && parsed.path === process.argv[2] ? 0 : 1);
    } catch {
      process.exit(1);
    }
  ' "$manifest" "$expected" 9>&- 2>/dev/null
}

warn_stale_configs() {
  local dest=$1 repo_root=${2:-} file existing dup manifest list=""
  local -a candidates=() stale=()
  if [ -n "${HOME:-}" ]; then
    candidates=(
      "$HOME/.claude.json"
      "${CLAUDE_CONFIG_DIR:-$HOME/.claude}/.claude.json"
      "$HOME"/.claude*/.claude.json
      "$HOME/.codex/config.toml"
      "$HOME/.cursor/mcp.json"
      "$HOME/.gemini/config/mcp_config.json"
      "$HOME/.gemini/antigravity/mcp_config.json"
      "$HOME/.gemini/antigravity-ide/mcp_config.json"
    )
  fi
  if [ -n "$repo_root" ]; then
    candidates+=("$repo_root/.agents/mcp_config.json")
  elif [ -f ".agents/mcp_config.json" ]; then
    candidates+=(".agents/mcp_config.json")
  fi
  if [ "${#candidates[@]}" -gt 0 ]; then
    for file in "${candidates[@]}"; do
      if [ -f "$file" ] && grep -Eq "(/target/(release|debug)/$BIN_NAME[\"']|chrome-controller[^\"']*/dist/mcp\\.js[\"'])" "$file" 2>/dev/null; then
        dup=0
        if [ "${#stale[@]}" -gt 0 ]; then
          for existing in "${stale[@]}"; do
            if [ "$existing" = "$file" ]; then
              dup=1
              break
            fi
          done
        fi
        if [ "$dup" -eq 0 ]; then
          stale+=("$file")
        fi
      fi
    done
  fi
  if [ "${#stale[@]}" -gt 0 ]; then
    for file in "${stale[@]}"; do
      list="$list $file"
    done
    log "warning: these MCP configs still reference target/ or dist/mcp.js; point them at $dest:$list"
  fi

  if manifest=$(native_manifest_path) && [ -f "$manifest" ]; then
    local matched=0
    if command -v node >/dev/null 2>&1; then
      if manifest_points_to "$manifest" "$dest"; then
        matched=1
      fi
    elif grep -Fq "\"$dest\"" "$manifest" 2>/dev/null; then
      matched=1
    fi
    if [ "$matched" -eq 0 ]; then
      log "warning: Chrome Native Messaging manifest ($manifest) does not point to $dest; re-run with --extension-id <ID> or run npm run install-host <ID>"
    fi
  fi
}

install_binary() {
  local src=$1 bin_dir=$2 dest previous
  dest="$bin_dir/$BIN_NAME"
  previous="$dest.previous"
  if [ -L "$dest" ]; then
    die "refusing to replace a symlink: $dest"
  fi
  if [ -e "$dest" ] && [ ! -f "$dest" ]; then
    die "not a regular file: $dest"
  fi

  if [ -f "$dest" ] && cmp -s "$src" "$dest"; then
    chmod 0755 "$dest" || die "cannot ensure executable permissions on $dest"
    smoke_test "$dest" "$bin_dir" || die "$dest matches the source but fails its smoke test"
    log "$dest is already up to date"
    warn_running "$dest"
    return 0
  fi

  if [ -f "$dest" ] && { [ -L "$previous" ] || { [ -e "$previous" ] && [ ! -f "$previous" ]; }; }; then
    die "cannot keep the previous binary: $previous is not a regular file"
  fi

  STAGED=$(mktemp "$bin_dir/.$BIN_NAME.install.XXXXXX") || die "cannot stage a copy in $bin_dir"
  cp "$src" "$STAGED" || die "copy failed (disk full?): $src -> $STAGED"
  chmod 0755 "$STAGED"
  smoke_test "$STAGED" "$bin_dir" || die "new binary failed its smoke test; the installed one is unchanged: $src"

  if [ -f "$dest" ]; then
    PREV_STAGED=$(mktemp -u "$bin_dir/.$BIN_NAME.previous.XXXXXX")
    ln "$dest" "$PREV_STAGED" || die "cannot keep the previous binary"
  fi
  # rename(2): running processes keep their inode, and a signed Mach-O is never
  # rewritten in place (macOS kills those on their next launch).
  mv -f "$STAGED" "$dest" || die "cannot move the new binary into place: $dest"
  STAGED=""
  if [ -n "$PREV_STAGED" ]; then
    if mv -f "$PREV_STAGED" "$previous"; then
      PREV_STAGED=""
    else
      log "warning: installed, but could not update $previous"
    fi
  fi
  local digest
  if command -v shasum >/dev/null 2>&1; then
    digest=$(shasum -a 256 "$dest" | cut -d' ' -f1)
  else
    digest=$(sha256sum "$dest" | cut -d' ' -f1)
  fi
  log "installed $dest (sha256 $digest)"
  warn_running "$dest"
}

validate_extension_id() {
  local ext_id=$1
  case $ext_id in
    *[!abcdefghijklmnop]* | '')
      die "--extension-id must be a 32-character Chrome extension ID using characters a-p: $ext_id"
      ;;
  esac
  if [ "${#ext_id}" -ne 32 ]; then
    die "--extension-id must be a 32-character Chrome extension ID using characters a-p: $ext_id"
  fi
}

main() {
  local skip_build=0 binary="" binary_given=0 prefix="" keep_target=0 extension_id="" repo_root=""
  while [ $# -gt 0 ]; do
    case $1 in
      --skip-build) skip_build=1 ;;
      --keep-target) keep_target=1 ;;
      --binary)
        [ $# -ge 2 ] && [ -n "$2" ] || usage_error "--binary needs a path"
        binary=$2
        binary_given=1
        shift
        ;;
      --prefix)
        [ $# -ge 2 ] && [ -n "$2" ] || usage_error "--prefix needs a directory"
        prefix=$(strip_trailing_slashes "$2")
        shift
        ;;
      --extension-id)
        [ $# -ge 2 ] && [ -n "$2" ] || usage_error "--extension-id needs an extension ID"
        extension_id=$2
        shift
        ;;
      -h | --help)
        usage
        exit 0
        ;;
      *) usage_error "unknown argument: $1" ;;
    esac
    shift
  done

  if [ -n "$extension_id" ]; then
    validate_extension_id "$extension_id"
  fi

  if [ -z "$prefix" ]; then
    [ -n "${HOME:-}" ] || die "HOME is not set; pass --prefix"
    prefix=$(strip_trailing_slashes "$HOME/$DEFAULT_PREFIX_NAME")
  fi
  case $prefix in
    /*) ;;
    *) die "--prefix must be an absolute path: $prefix" ;;
  esac
  parse_smoke_timeout

  trap cleanup EXIT
  trap 'exit 129' HUP
  trap 'exit 130' INT
  trap 'exit 131' QUIT
  trap 'exit 143' TERM

  ensure_dir "$prefix"
  acquire_lock "$prefix"

  repo_root=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd -P)
  if [ "$binary_given" -eq 0 ]; then
    if [ "$skip_build" -eq 0 ]; then
      binary=$(build_artifact "$repo_root") || exit 1
    else
      binary=$(existing_artifact "$repo_root")
      [ -e "$binary" ] || die "binary not found: $binary (run without --skip-build to build it)"
    fi
  fi
  [ -e "$binary" ] || die "binary not found: $binary"
  [ -f "$binary" ] || die "not a regular file: $binary"
  [ -x "$binary" ] || die "not executable: $binary"

  ensure_dir "$prefix/bin"
  sweep_orphans "$prefix" "$prefix/bin"
  install_binary "$binary" "$prefix/bin"

  if [ -n "$extension_id" ]; then
    "$prefix/bin/$BIN_NAME" install-host "$extension_id" --launcher "$prefix/bin/$BIN_NAME" 9>&- ||
      die "installed $prefix/bin/$BIN_NAME, but install-host failed"
  fi

  if [ "$binary_given" -eq 0 ] && [ "$keep_target" -eq 0 ]; then
    clean_target_dir "$repo_root"
  fi

  warn_stale_configs "$prefix/bin/$BIN_NAME" "$repo_root"
}

main "$@"
