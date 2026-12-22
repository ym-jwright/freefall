#!/bin/sh
# Install the Freefall brain on a Linux host so Hermes can use it as a tool.
#
#   scripts/install-hermes.sh
#   scripts/install-hermes.sh --host 0.0.0.0 --systemd --register-hermes
#   scripts/install-hermes.sh --dry-run
#
# Creates .venv in this checkout (same method as scripts/install.sh: uv or
# python3 -m venv, then an editable install of the pinned package), writes
# ~/.config/freefall/config.toml and a 0600 env file for API keys, and writes
# a systemd --user unit on this host. Does not start anything that needs an
# API key. Idempotent. See docs/HERMES.md.
set -eu

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"

HOST=127.0.0.1
PORT=8765
RUNS_DIR="$HOME/freefall/runs"
PROVIDER=deepseek:deepseek-flash
DECIDER=structured:deepseek:deepseek-flash
ENV_FILE="$HOME/.config/freefall/brain.env"
CONFIG_FILE="$HOME/.config/freefall/config.toml"
UNIT_NAME=freefall-brain.service
UNIT_DIR="$HOME/.config/systemd/user"
UNIT_FILE="$UNIT_DIR/$UNIT_NAME"
HERMES_CONFIG="$HOME/.hermes/config.yaml"
DO_SYSTEMD=0
DO_REGISTER=0
HERMES_CONFIG_GIVEN=0
DRY_RUN=0
FORCE=0
MAX_TOKENS=600

usage() {
  cat <<'EOF'
Install the Freefall brain for Hermes on this Linux host.

  --host HOST              listen address (default 127.0.0.1; use 0.0.0.0 for a trusted LAN)
  --port PORT              session WebSocket port (default 8765)
  --runs-dir DIR           session logs (default ~/freefall/runs)
  --provider SPEC          planner (default deepseek:deepseek-flash)
  --decider SPEC           decider (default structured:deepseek:deepseek-flash)
  --env-file PATH          API keys file, mode 0600 (default ~/.config/freefall/brain.env)
  --systemd                install, enable and start the systemd --user unit
                           (without this flag the unit is only written)
  --register-hermes        add mcp_servers.freefall to the Hermes config
  --hermes-config PATH     Hermes config.yaml (default ~/.hermes/config.yaml; needs --register-hermes)
  --force                  overwrite an existing config.toml (never rewrites an existing env file's keys)
  --dry-run                print every action; write nothing
  --help                   this text

Needs Python 3.11+ or uv. Pinned dependencies go into .venv in this checkout.
The env file is created empty of values; add keys yourself. Nothing that
needs an API key is started.
EOF
}

step() { printf '\n==> %s\n' "$1"; }
fail() { printf '\nerror: %s\n' "$1" >&2; exit 1; }
say() { printf '    %s\n' "$1"; }
would() { printf '    dry-run: %s\n' "$1"; }

need_value() {
  [ -n "${2-}" ] || fail "$1 needs a value (see --help)"
}

# Expand a leading ~/ against HOME. Other paths stay as given.
expand_path() {
  case "$1" in
    "~") printf '%s\n' "$HOME" ;;
    "~/"*) printf '%s\n' "$HOME/${1#~/}" ;;
    *) printf '%s\n' "$1" ;;
  esac
}

# True when $1 is a decimal integer in $2..$3.
in_range() {
  case "$1" in
    ''|*[!0-9]*) return 1 ;;
  esac
  [ "$1" -ge "$2" ] && [ "$1" -le "$3" ]
}

while [ "$#" -gt 0 ]; do
  case "$1" in
    --host) need_value "$1" "${2-}"; HOST=$2; shift 2 ;;
    --host=*) HOST=${1#--host=}; shift ;;
    --port) need_value "$1" "${2-}"; PORT=$2; shift 2 ;;
    --port=*) PORT=${1#--port=}; shift ;;
    --runs-dir) need_value "$1" "${2-}"; RUNS_DIR=$2; shift 2 ;;
    --runs-dir=*) RUNS_DIR=${1#--runs-dir=}; shift ;;
    --provider) need_value "$1" "${2-}"; PROVIDER=$2; shift 2 ;;
    --provider=*) PROVIDER=${1#--provider=}; shift ;;
    --decider) need_value "$1" "${2-}"; DECIDER=$2; shift 2 ;;
    --decider=*) DECIDER=${1#--decider=}; shift ;;
    --env-file) need_value "$1" "${2-}"; ENV_FILE=$2; shift 2 ;;
    --env-file=*) ENV_FILE=${1#--env-file=}; shift ;;
    --systemd) DO_SYSTEMD=1; shift ;;
    --register-hermes) DO_REGISTER=1; shift ;;
    --hermes-config) need_value "$1" "${2-}"; HERMES_CONFIG=$2; HERMES_CONFIG_GIVEN=1; shift 2 ;;
    --hermes-config=*) HERMES_CONFIG=${1#--hermes-config=}; HERMES_CONFIG_GIVEN=1; shift ;;
    --force) FORCE=1; shift ;;
    --dry-run) DRY_RUN=1; shift ;;
    -h|--help) usage; exit 0 ;;
    *) fail "unknown option: $1 (see --help)" ;;
  esac
done

[ -n "${HOME-}" ] || fail "HOME is not set."
RUNS_DIR=$(expand_path "$RUNS_DIR")
ENV_FILE=$(expand_path "$ENV_FILE")
HERMES_CONFIG=$(expand_path "$HERMES_CONFIG")
CONFIG_FILE=$(expand_path "$CONFIG_FILE")

[ "$HERMES_CONFIG_GIVEN" -eq 0 ] || [ "$DO_REGISTER" -eq 1 ] || fail "--hermes-config needs --register-hermes"

in_range "$PORT" 1 65535 || fail "port must be 1-65535, got $PORT"
[ -n "$HOST" ] || fail "--host cannot be blank"
[ -n "$PROVIDER" ] || fail "--provider cannot be blank"
[ -n "$DECIDER" ] || fail "--decider cannot be blank"
[ -n "$RUNS_DIR" ] || fail "--runs-dir cannot be blank"
case "$HOST$PORT$PROVIDER$DECIDER$RUNS_DIR$ENV_FILE$CONFIG_FILE$UNIT_FILE$HERMES_CONFIG" in
  *'
'*|*'	'*) fail "paths and flags cannot contain newlines or tabs" ;;
esac

# ---------------------------------------------------------------- preflight
step "Preflight"
[ "$(uname -s)" = Linux ] || fail "this installer is for a Linux brain host (this machine is $(uname -s))."
[ -f "$ROOT/pyproject.toml" ] || fail "pyproject.toml is missing; run this script from a Freefall checkout."
command -v mkdir >/dev/null 2>&1 || fail "mkdir is missing (coreutils)."
command -v chmod >/dev/null 2>&1 || fail "chmod is missing (coreutils)."

UV="$(command -v uv || true)"
pick_python() {
  for name in python3.13 python3.12 python3.11 python3; do
    p="$(command -v "$name" || true)"
    [ -n "$p" ] || continue
    if "$p" -c 'import sys; sys.exit(0 if sys.version_info >= (3, 11) else 1)' 2>/dev/null; then
      echo "$p"
      return 0
    fi
  done
  return 1
}

if [ -n "$UV" ]; then
  say "uv found: $UV"
else
  PY="$(pick_python)" || fail "Python 3.11 or newer is missing. Install uv (https://docs.astral.sh/uv/) or Python 3.11+ (on Debian/Ubuntu: python3 python3-venv python3-pip)."
  say "Python: $("$PY" --version) ($PY)"
  if ! "$PY" -c 'import venv, ensurepip' 2>/dev/null; then
    fail "Python venv/ensurepip is missing. Install the venv package for this Python (on Debian/Ubuntu: python3-venv)."
  fi
  if ! "$PY" -m pip --version >/dev/null 2>&1 && ! "$PY" -c 'import ensurepip' 2>/dev/null; then
    fail "pip is missing. Install python3-pip, or install uv (https://docs.astral.sh/uv/)."
  fi
fi

if [ "$DO_SYSTEMD" -eq 1 ]; then
  command -v systemctl >/dev/null 2>&1 || fail "--systemd needs systemctl."
  if ! systemctl --user show-environment >/dev/null 2>&1; then
    fail "systemd --user is not available in this session. Log in as the user who will run the brain, or omit --systemd and start the brain by hand."
  fi
fi

if [ "$DO_REGISTER" -eq 1 ]; then
  if [ -z "$UV" ]; then
    : # python3 is enough to edit YAML as text after venv exists; preflight python already passed
  fi
  command -v python3 >/dev/null 2>&1 || [ -n "$UV" ] || fail "--register-hermes needs python3 (or uv) to edit the Hermes config."
fi

say "host=$HOST port=$PORT runs-dir=$RUNS_DIR"
say "provider=$PROVIDER decider=$DECIDER"
say "env file=$ENV_FILE"

VENV="$ROOT/.venv"
FREEFALL_BIN="$VENV/bin/freefall"

# ---------------------------------------------------------------- venv + package
step "Python brain (.venv)"
need_new_venv=0
if [ ! -x "$VENV/bin/python" ] || ! "$VENV/bin/python" -c 'import sys; sys.exit(0 if sys.version_info >= (3, 11) else 1)' 2>/dev/null; then
  need_new_venv=1
fi

if [ "$DRY_RUN" -eq 1 ]; then
  if [ "$need_new_venv" -eq 1 ]; then
    would "recreate $VENV with Python 3.11+"
  else
    would "keep existing $VENV"
  fi
  if [ -n "$UV" ]; then
    would "$UV pip install --python $VENV/bin/python -e $ROOT"
  else
    would "$VENV/bin/python -m pip install --disable-pip-version-check -e $ROOT"
  fi
else
  if [ "$need_new_venv" -eq 1 ]; then
    rm -rf "$VENV"
    if [ -n "$UV" ]; then
      "$UV" venv --quiet --no-python-downloads --python ">=3.12,<3.14" "$VENV" 2>/dev/null \
        || "$UV" venv --quiet --python ">=3.11" "$VENV"
    else
      PY="$(pick_python)" || fail "Python 3.11 or newer is missing. Install uv (https://docs.astral.sh/uv/) or Python from your distribution."
      "$PY" -m venv "$VENV" || fail "python -m venv failed. Install python3-venv (Debian/Ubuntu) and retry."
    fi
  fi
  [ -x "$VENV/bin/python" ] || fail "the virtualenv has no python: $VENV"
  say "$("$VENV/bin/python" --version) at $VENV"
  if [ -n "$UV" ]; then
    "$UV" pip install --quiet --python "$VENV/bin/python" -e "$ROOT"
  else
    "$VENV/bin/python" -m pip install --quiet --disable-pip-version-check -e "$ROOT" \
      || fail "pip install failed. Check network access to PyPI and that pip works in $VENV."
  fi
  "$VENV/bin/python" -m freefall.cli --version >/dev/null || fail "the brain did not import; see the pip output above"
  say "brain installed (pinned dependencies)"
fi

# ---------------------------------------------------------------- directories, config, env
step "Config and keys"

key_env_for() {
  spec=$1
  vendor=${spec%%:*}
  case "$vendor" in
    structured) rest=${spec#structured:}; vendor=${rest%%:*} ;;
    jev)
      rest=${spec#jev:}
      case "$rest" in
        openrouter:*) vendor=openrouter ;;
        *) vendor=typesafe ;;
      esac
      ;;
  esac
  case "$vendor" in
    openai) echo OPENAI_API_KEY ;;
    anthropic) echo ANTHROPIC_API_KEY ;;
    gemini) echo GEMINI_API_KEY ;;
    openrouter) echo OPENROUTER_API_KEY ;;
    deepseek) echo DEEPSEEK_API_KEY ;;
    vercel) echo AI_GATEWAY_API_KEY ;;
    openai-compatible) echo OPENAI_COMPATIBLE_API_KEY ;;
    ollama) echo OLLAMA_API_KEY ;;
    typesafe) echo TYPESAFE_API_KEY ;;
    *) echo "" ;;
  esac
}

toml_escape() {
  # Escape backslash and double quote for a TOML basic string.
  printf '%s' "$1" | sed 's/\\/\\\\/g; s/"/\\"/g'
}

write_config_body() {
  printf '%s\n' "# Freefall brain settings for Hermes. API keys live in the env file, never here."
  printf 'provider = "%s"\n' "$(toml_escape "$PROVIDER")"
  printf 'decider = "%s"\n' "$(toml_escape "$DECIDER")"
  printf 'max_tokens = %s\n' "$MAX_TOKENS"
  printf 'log_sessions = true\n'
}

if [ "$DRY_RUN" -eq 1 ]; then
  would "mkdir -p $(dirname "$CONFIG_FILE") $(dirname "$ENV_FILE") $RUNS_DIR"
else
  mkdir -p "$(dirname "$CONFIG_FILE")" "$(dirname "$ENV_FILE")" "$RUNS_DIR"
  chmod 700 "$(dirname "$CONFIG_FILE")" 2>/dev/null || true
fi

if [ -f "$CONFIG_FILE" ]; then
  if [ "$DRY_RUN" -eq 1 ]; then
    if [ "$FORCE" -eq 1 ]; then
      would "overwrite $CONFIG_FILE (--force)"
    else
      would "keep existing $CONFIG_FILE (pass --force to overwrite)"
    fi
  elif [ "$FORCE" -eq 1 ]; then
    write_config_body >"$CONFIG_FILE"
    chmod 600 "$CONFIG_FILE"
    say "rewrote $CONFIG_FILE (--force)"
  else
    say "kept existing $CONFIG_FILE (pass --force to overwrite)"
  fi
else
  if [ "$DRY_RUN" -eq 1 ]; then
    would "write $CONFIG_FILE"
    would "  provider=$PROVIDER decider=$DECIDER max_tokens=$MAX_TOKENS log_sessions=true"
  else
    write_config_body >"$CONFIG_FILE"
    chmod 600 "$CONFIG_FILE"
    say "wrote $CONFIG_FILE"
  fi
fi

write_env_template() {
  k1=$(key_env_for "$PROVIDER")
  k2=$(key_env_for "$DECIDER")
  printf '%s\n' "# Freefall brain API keys. Mode 0600. Never commit this file. Never put keys in config.toml."
  printf '%s\n' "# systemd loads this file via EnvironmentFile=. A brain started by hand needs:"
  printf '%s\n' "#   set -a; . $ENV_FILE; set +a"
  if [ -n "$k1" ]; then
    printf '%s=\n' "$k1"
  fi
  if [ -n "$k2" ] && [ "$k2" != "$k1" ]; then
    printf '%s=\n' "$k2"
  fi
  if [ -z "$k1" ] && [ -z "$k2" ]; then
    printf '%s\n' "# This provider/decider needs no hosted API key (local or demo)."
  fi
}

if [ -f "$ENV_FILE" ]; then
  if [ "$DRY_RUN" -eq 1 ]; then
    would "keep existing $ENV_FILE and set mode 0600 (key values are not read or printed)"
  else
    chmod 600 "$ENV_FILE"
    say "kept existing $ENV_FILE (mode 0600; key values not shown)"
  fi
else
  if [ "$DRY_RUN" -eq 1 ]; then
    would "write $ENV_FILE mode 0600 with empty key slots (no values)"
  else
    umask 077
    write_env_template >"$ENV_FILE"
    chmod 600 "$ENV_FILE"
    umask 022
    say "wrote $ENV_FILE (mode 0600). Add the API key values; they are not printed here."
  fi
fi

# Report whether a required key line looks filled, without printing values.
check_key_filled() {
  name=$1
  [ -n "$name" ] || return 0
  [ -f "$ENV_FILE" ] || return 0
  if awk -F= -v n="$name" '$1 == n && length($2) > 0 { found = 1 } END { exit found ? 0 : 1 }' "$ENV_FILE"; then
    say "$name is set in the env file"
  else
    say "$name is empty in the env file (tasks need it before they can call the model)"
  fi
}

if [ "$DRY_RUN" -eq 0 ] && [ -f "$ENV_FILE" ]; then
  check_key_filled "$(key_env_for "$PROVIDER")"
  k2=$(key_env_for "$DECIDER")
  k1=$(key_env_for "$PROVIDER")
  if [ -n "$k2" ] && [ "$k2" != "$k1" ]; then
    check_key_filled "$k2"
  fi
fi

# ---------------------------------------------------------------- systemd user unit (this host only)
step "systemd user unit (this host)"

write_unit_body() {
  cat <<EOF
[Unit]
Description=Freefall brain for Hermes
After=network-online.target
Wants=network-online.target

[Service]
Type=simple
WorkingDirectory=$HOME
Environment=FREEFALL_PORT=$PORT
EnvironmentFile=$ENV_FILE
ExecStart=$FREEFALL_BIN serve --host $HOST --port $PORT --runs-dir $RUNS_DIR
Restart=on-failure
RestartSec=3

[Install]
WantedBy=default.target
EOF
}

if [ "$DRY_RUN" -eq 1 ]; then
  would "mkdir -p $UNIT_DIR"
  would "write $UNIT_FILE for this host ($HOST:$PORT)"
  if command -v systemd-analyze >/dev/null 2>&1; then
    would "systemd-analyze --user verify $UNIT_FILE"
  else
    would "skip systemd-analyze (not installed)"
  fi
  if [ "$DO_SYSTEMD" -eq 1 ]; then
    would "systemctl --user daemon-reload"
    would "systemctl --user enable --now $UNIT_NAME"
  else
    would "not enable or start the unit (pass --systemd to do that)"
  fi
else
  mkdir -p "$UNIT_DIR"
  write_unit_body >"$UNIT_FILE"
  chmod 644 "$UNIT_FILE"
  say "wrote $UNIT_FILE"
  if command -v systemd-analyze >/dev/null 2>&1; then
    if systemd-analyze --user verify "$UNIT_FILE"; then
      say "systemd-analyze --user verify: ok"
    else
      fail "systemd-analyze --user verify failed for $UNIT_FILE"
    fi
  else
    say "systemd-analyze not installed; skipped unit verify"
  fi
  if [ "$DO_SYSTEMD" -eq 1 ]; then
    systemctl --user daemon-reload
    systemctl --user enable --now "$UNIT_NAME"
    say "enabled and started $UNIT_NAME"
    systemctl --user --no-pager --full status "$UNIT_NAME" || true
  else
    say "unit written only. Enable later with: systemctl --user enable --now $UNIT_NAME"
    say "or re-run with --systemd"
  fi
fi

# ---------------------------------------------------------------- optional Hermes registration
if [ "$DO_REGISTER" -eq 1 ]; then
  step "Hermes MCP registration"
  HERMES_PY=python3
  if [ "$DRY_RUN" -eq 0 ] && [ -x "$VENV/bin/python" ]; then
    HERMES_PY="$VENV/bin/python"
  elif [ -x "$VENV/bin/python" ]; then
    HERMES_PY="$VENV/bin/python"
  fi
  command -v "$HERMES_PY" >/dev/null 2>&1 || HERMES_PY="$(command -v python3 || true)"
  [ -n "$HERMES_PY" ] || fail "python3 is needed to edit $HERMES_CONFIG"

  register_hermes() {
    # Stdlib only: insert or replace mcp_servers.freefall. No PyYAML.
    "$HERMES_PY" - "$HERMES_CONFIG" "$FREEFALL_BIN" "$PORT" "$FORCE" "$DRY_RUN" <<'PY'
import os, sys, tempfile

path, command, port, force, dry = sys.argv[1], sys.argv[2], sys.argv[3], sys.argv[4] == "1", sys.argv[5] == "1"

def yaml_quote(s):
    return '"' + s.replace("\\", "\\\\").replace('"', '\\"') + '"'

block_lines = [
    "  freefall:",
    f"    command: {yaml_quote(command)}",
    "    args: [mcp]",
    "    env:",
    f'      FREEFALL_PORT: "{port}"',
]
block = "\n".join(block_lines) + "\n"
wanted_cmd = command

def indent_of(line):
    return len(line) - len(line.lstrip(" "))

def find_mcp_servers(lines):
    for i, line in enumerate(lines):
        stripped = line.strip()
        if stripped.startswith("#") or not stripped:
            continue
        if indent_of(line) == 0 and stripped.split("#", 1)[0].strip() in ("mcp_servers:", "mcp_servers: {}"):
            return i
    return None

def find_freefall(lines, mcp_i):
    i = mcp_i + 1
    while i < len(lines):
        line = lines[i]
        stripped = line.strip()
        if stripped and not stripped.startswith("#") and indent_of(line) == 0:
            break
        if stripped.split("#", 1)[0].strip() == "freefall:" and indent_of(line) == 2:
            return i
        i += 1
    return None

def block_end(lines, start, min_indent):
    i = start + 1
    while i < len(lines):
        line = lines[i]
        stripped = line.strip()
        if stripped and not stripped.startswith("#") and indent_of(line) <= min_indent:
            break
        i += 1
    return i

def current_command(lines, start, end):
    for line in lines[start:end]:
        s = line.strip()
        if s.startswith("command:"):
            val = s.split(":", 1)[1].strip().strip('"').strip("'")
            return val
    return None

existing = ""
if os.path.exists(path):
    with open(path, encoding="utf-8") as fh:
        existing = fh.read()

lines = existing.splitlines(keepends=True)
# Normalize to lines without keepends for editing, restore later.
raw = [ln[:-1] if ln.endswith("\n") else ln for ln in existing.splitlines()]
if existing.endswith("\n") or existing == "":
    trailing_nl = True
else:
    trailing_nl = True

mcp_i = find_mcp_servers(raw) if raw else None
action = "add"
new_raw = list(raw)

if mcp_i is None:
    if raw and raw[-1].strip():
        new_raw.append("")
    new_raw.append("mcp_servers:")
    new_raw.extend(block_lines)
    action = "append mcp_servers.freefall"
else:
    ff = find_freefall(raw, mcp_i)
    if ff is None:
        insert_at = mcp_i + 1
        new_raw[insert_at:insert_at] = block_lines
        action = "insert mcp_servers.freefall"
    else:
        end = block_end(raw, ff, 2)
        have = current_command(raw, ff, end)
        same = have == wanted_cmd and any(
            ln.strip() == f'FREEFALL_PORT: "{port}"' or ln.strip() == f"FREEFALL_PORT: '{port}'" or ln.strip() == f"FREEFALL_PORT: {port}"
            for ln in raw[ff:end]
        )
        if same:
            action = "keep existing mcp_servers.freefall"
            new_raw = raw
        elif not force:
            sys.stderr.write(
                f"error: {path} already has mcp_servers.freefall with a different command or port. "
                "Pass --force to replace that block.\n"
            )
            sys.exit(1)
        else:
            new_raw[ff:end] = block_lines
            action = "replace mcp_servers.freefall (--force)"

text = "\n".join(new_raw) + "\n"
print(f"    Hermes config: {action} in {path}")
if dry:
    print("    dry-run: would write the Hermes config (no change on disk)")
    sys.exit(0)
if action.startswith("keep"):
    sys.exit(0)

directory = os.path.dirname(path) or "."
os.makedirs(directory, exist_ok=True)
fd, tmp = tempfile.mkstemp(prefix=".hermes-config.", dir=directory)
try:
    with os.fdopen(fd, "w", encoding="utf-8") as fh:
        fh.write(text)
    os.replace(tmp, path)
except Exception:
    try:
        os.unlink(tmp)
    except OSError:
        pass
    raise
PY
  }

  if [ "$DRY_RUN" -eq 1 ]; then
    would "ensure directory $(dirname "$HERMES_CONFIG")"
  else
    mkdir -p "$(dirname "$HERMES_CONFIG")"
  fi
  register_hermes
  say "Hermes reads MCP servers per session. Restart the gateway (or /reload mcp) if it was already running."
fi

# ---------------------------------------------------------------- verify
step "Verify"
if [ "$DRY_RUN" -eq 1 ]; then
  would "run $FREEFALL_BIN --help"
else
  [ -x "$FREEFALL_BIN" ] || fail "freefall is missing from $VENV after install"
  "$FREEFALL_BIN" --help >/dev/null || fail "$FREEFALL_BIN --help failed"
  say "$FREEFALL_BIN --help: ok"
fi

step "Ready"
echo "    MCP (stdio, Hermes starts this):"
echo "      FREEFALL_PORT=$PORT $FREEFALL_BIN mcp"
echo "    Hermes config.yaml:"
echo "      mcp_servers:"
echo "        freefall:"
echo "          command: $FREEFALL_BIN"
echo "          args: [mcp]"
echo "          env:"
echo "            FREEFALL_PORT: \"$PORT\""
echo "    Desktop client (replace HOST, APP, EXE):"
echo "      freefall-windows --listen --mode background --private EXE --brain ws://HOST:$PORT/v1/session --yes"
echo "      freefall-linux   --listen --mode background --private APP --brain ws://HOST:$PORT/v1/session --yes"
echo "    Brain by hand (load keys first; values are never printed by this installer):"
echo "      set -a; . $ENV_FILE; set +a"
echo "      $FREEFALL_BIN serve --host $HOST --port $PORT --runs-dir $RUNS_DIR"
if [ "$DRY_RUN" -eq 1 ]; then
  echo "    dry-run: nothing was written."
fi
echo "    docs: docs/HERMES.md"
