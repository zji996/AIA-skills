#!/usr/bin/env bash
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
SKILLS_SRC="$REPO_ROOT/skills"
MARKER=".aia-skills-install"

# Shared directories and the agents that scan each of them.
PRIMARY_DIRS=(
  "$HOME/.agents/skills"
  "$HOME/.claude/skills"
  "$HOME/.gemini/config/skills"
  "$HOME/.rpi/agent/skills"
)
declare -A READERS=(
  ["$HOME/.agents/skills"]="pi codex cursor kilo"
  ["$HOME/.claude/skills"]="claude"
  ["$HOME/.gemini/config/skills"]="agy"
  ["$HOME/.rpi/agent/skills"]="pi"
)
# Agent-specific directories, used only when a skill must skip a shared directory.
declare -A OWN_DIR=(
  [codex]="$HOME/.codex/skills"
  [cursor]="$HOME/.cursor/skills"
  [kilo]="$HOME/.kilo/skills"
)
MANAGED_DIRS=("${PRIMARY_DIRS[@]}" "$HOME/.codex/skills" "$HOME/.cursor/skills" "$HOME/.kilo/skills")

usage() {
  cat >&2 <<'EOF'
usage: install.sh [--copy] [--force] [<skill>...]   install (default: all skills, as symlinks)
       install.sh --uninstall [<skill>...]         remove entries installed from this repository
       install.sh --status                         list installed entries and outdated copies

  --copy   copy skill directories instead of linking them (for machines without this checkout)
  --force  replace same-named symlinks that point to another source
EOF
  exit 2
}

ACTION=install
MODE=link
FORCE=0
SELECTED_SKILLS=()
for arg in "$@"; do
  case "$arg" in
    --force) FORCE=1 ;;
    --copy) MODE=copy ;;
    --uninstall) ACTION=uninstall ;;
    --status) ACTION=status ;;
    -h|--help) usage ;;
    -*) echo "Unknown option: $arg" >&2; usage ;;
    *) SELECTED_SKILLS+=("$arg") ;;
  esac
done

frontmatter_value() {
  awk -v key="$2" '/^---[[:space:]]*$/ { if (++fence == 2) exit; next }
       fence == 1 && $0 ~ "^[[:space:]]*" key ":" {
         sub(/^[^:]*:[[:space:]]*/, ""); gsub(/[][,"]/, " "); gsub(/\047/, " "); print; exit }' "$1"
}

source_commit() {
  local commit
  commit="$(git -C "$REPO_ROOT" rev-parse --short HEAD 2>/dev/null)" || { echo unknown; return; }
  if [ -n "$(git -C "$REPO_ROOT" status --porcelain -- "skills/$1" 2>/dev/null)" ]; then
    commit="$commit-dirty"
  fi
  echo "$commit"
}

# An entry is ours if it links into this repository or is a copy carrying our marker.
owned() {
  local entry=$1
  if [ -L "$entry" ]; then
    [[ "$(readlink "$entry")" == "$SKILLS_SRC/"* ]]
  else
    [ -f "$entry/$MARKER" ] && grep -qxF "source=$SKILLS_SRC" "$entry/$MARKER"
  fi
}

remove_entry() {
  if [ -L "$1" ]; then rm -f -- "$1"; else rm -rf -- "$1"; fi
}

marker_field() {
  sed -n "s/^$2=//p" "$1/$MARKER" | head -n 1
}

owned_entries() {
  local dir entry
  for dir in "${MANAGED_DIRS[@]}"; do
    [ -d "$dir" ] || continue
    for entry in "$dir"/* "$dir"/.[!.]*; do
      { [ -L "$entry" ] || [ -d "$entry" ]; } && owned "$entry" && printf '%s\n' "$entry"
    done
  done
  return 0
}

find_rway_bin() {
  if [ -x "$HOME/.local/bin/rway" ]; then
    printf '%s\n' "$HOME/.local/bin/rway"
    return 0
  fi
  command -v rway 2>/dev/null || return 1
}

# Only delegate to `rway install-hooks --host <host>` when that host's rway skill hooks exist;
# otherwise `rway install-hooks` would write hook commands pointing at missing skills/rway/ files.
host_rway_hooks_ready() {
  case "$1" in
    agy)
      [ -f "$HOME/.gemini/config/skills/rway/hooks/claude-code-background.py" ] &&
        [ -f "$HOME/.gemini/config/skills/rway/bin/rway" ] &&
        [ -x "$HOME/.gemini/config/skills/rway/bin/rway" ]
      ;;
    claude)
      [ -f "$HOME/.claude/skills/rway/hooks/claude-code-background.py" ] &&
        [ -f "$HOME/.claude/skills/rway/hooks/claude-code-stop.py" ]
      ;;
    codex)
      [ -f "$HOME/.agents/skills/rway/hooks/claude-code-background.py" ] &&
        [ -f "$HOME/.agents/skills/rway/bin/rway" ] &&
        [ -x "$HOME/.agents/skills/rway/bin/rway" ]
      ;;
    *) return 1 ;;
  esac
}

# Mode: "check" (exit 0 if stale legacy delegate hooks exist, 1 if clean, 2 on invalid JSON)
# or "clean" (back up and remove stale legacy delegate hooks, exit 0 on success, 2 on invalid JSON).
legacy_delegate_hooks_helper() {
  local mode=$1 host=$2 config_path=$3
  python3 - "$mode" "$host" "$config_path" <<'PY'
import json
import os
import re
import shlex
import shutil
import stat
import sys
import tempfile
from datetime import datetime
from pathlib import Path

mode, host, path_str = sys.argv[1], sys.argv[2], sys.argv[3]
path = Path(path_str)
home = os.environ.get("HOME", "")
LEGACY_PATH_RE = re.compile(r"(?:^|/)skills/delegate/(?:hooks/.+|bin/delegate)$")


def expand_home(token: str) -> str:
    s = token.replace("${HOME}", home).replace("$HOME", home)
    if s == "~":
        return home
    if s.startswith("~/"):
        return home + s[1:]
    return s


def is_dead_legacy_delegate_command(cmd: str) -> bool:
    if "skills/delegate/" not in cmd:
        return False
    try:
        tokens = shlex.split(cmd)
    except ValueError:
        tokens = cmd.split()
    queue = list(tokens)
    seen = set()
    while queue:
        raw = queue.pop(0)
        tok = raw.rstrip(";&|")
        if tok in seen:
            continue
        seen.add(tok)
        expanded = expand_home(tok)
        if expanded.startswith("/") and LEGACY_PATH_RE.search(expanded):
            if not os.path.isfile(expanded):
                return True
        elif "skills/delegate/" in tok and any(ch.isspace() for ch in tok):
            try:
                queue.extend(shlex.split(tok))
            except ValueError:
                queue.extend(tok.split())
    return False


def prune_sections(data: dict) -> tuple[dict, int]:
    section_keys = ("delegate", "hooks") if host == "agy" else ("hooks",)
    new_data = dict(data)
    total_removed = 0
    for section_key in section_keys:
        section = new_data.get(section_key)
        if not isinstance(section, dict):
            continue
        new_section = dict(section)
        section_removed = 0
        for event_key, entries in list(section.items()):
            if not isinstance(entries, list):
                continue
            kept_entries = []
            event_removed = 0
            for entry in entries:
                if not isinstance(entry, dict):
                    kept_entries.append(entry)
                    continue
                cmd = entry.get("command")
                if isinstance(cmd, str) and is_dead_legacy_delegate_command(cmd):
                    event_removed += 1
                    continue
                subhooks = entry.get("hooks")
                if isinstance(subhooks, list):
                    kept_sub = []
                    sub_removed = 0
                    for h in subhooks:
                        h_cmd = h.get("command") if isinstance(h, dict) else None
                        if isinstance(h_cmd, str) and is_dead_legacy_delegate_command(h_cmd):
                            sub_removed += 1
                        else:
                            kept_sub.append(h)
                    if sub_removed > 0:
                        event_removed += sub_removed
                        if kept_sub:
                            updated = dict(entry)
                            updated["hooks"] = kept_sub
                            kept_entries.append(updated)
                    else:
                        kept_entries.append(entry)
                else:
                    kept_entries.append(entry)
            if event_removed > 0:
                section_removed += event_removed
                if kept_entries:
                    new_section[event_key] = kept_entries
                else:
                    del new_section[event_key]
        if section_removed > 0:
            total_removed += section_removed
            if new_section:
                new_data[section_key] = new_section
            else:
                del new_data[section_key]
    return new_data, total_removed


def make_backup_path(target: Path) -> Path:
    base = Path(f"{target}.bak")
    if not base.exists() and not base.is_symlink():
        return base
    ts = datetime.now().strftime("%Y%m%d%H%M%S")
    candidate = Path(f"{target}.bak.{ts}")
    idx = 1
    while candidate.exists() or candidate.is_symlink():
        candidate = Path(f"{target}.bak.{ts}.{idx}")
        idx += 1
    return candidate


try:
    raw = path.read_text(encoding="utf-8")
    parsed = json.loads(raw) if raw.strip() else {}
except (OSError, json.JSONDecodeError) as exc:
    print(f"  [Warn] Skipping {path} (invalid JSON: {exc})", file=sys.stderr)
    sys.exit(2)

if not isinstance(parsed, dict):
    print(f"  [Warn] Skipping {path} (expected top-level JSON object)", file=sys.stderr)
    sys.exit(2)

updated, removed = prune_sections(parsed)
if mode == "check":
    sys.exit(0 if removed > 0 else 1)

if removed == 0:
    sys.exit(0)

backup_path = make_backup_path(path)
shutil.copy2(path, backup_path)
new_raw = json.dumps(updated, indent=2, ensure_ascii=False) + "\n"
file_mode = stat.S_IMODE(path.stat().st_mode)
fd, tmp_name = tempfile.mkstemp(prefix=f".{path.name}.", suffix=".tmp", dir=str(path.parent))
try:
    with os.fdopen(fd, "w", encoding="utf-8") as fh:
        fh.write(new_raw)
    os.chmod(tmp_name, file_mode)
    os.replace(tmp_name, path)
except Exception:
    try:
        os.unlink(tmp_name)
    except OSError:
        pass
    raise

print(f"  [Cleaned] {path} (removed {removed} stale delegate hook(s); backup: {backup_path})")
PY
}

cleanup_legacy_delegate_hooks() {
  local rway_bin="" host config_path check_rc clean_rc
  local -a host_configs=(
    "claude:$HOME/.claude/settings.json"
    "codex:$HOME/.codex/hooks.json"
    "agy:$HOME/.gemini/config/hooks.json"
  )
  local item
  for item in "${host_configs[@]}"; do
    host="${item%%:*}"
    config_path="${item#*:}"
    [ -f "$config_path" ] || continue
    grep -qE 'skills\\?/delegate\\?/' "$config_path" 2>/dev/null || continue
    if ! command -v python3 >/dev/null 2>&1; then
      echo "  [Warn] python3 not found; please remove stale skills/delegate hooks from $config_path" >&2
      continue
    fi
    check_rc=0
    legacy_delegate_hooks_helper check "$host" "$config_path" || check_rc=$?
    [ "$check_rc" -eq 0 ] || continue

    if [ -z "$rway_bin" ]; then
      rway_bin="$(find_rway_bin || true)"
    fi
    local migrated=0
    if [ -n "$rway_bin" ] && host_rway_hooks_ready "$host"; then
      if "$rway_bin" install-hooks --host "$host" >/dev/null 2>&1; then
        migrated=1
        echo "  [Migrated] $config_path via $rway_bin install-hooks --host $host"
      else
        echo "  [Warn] $rway_bin install-hooks --host $host failed; removing stale delegate hooks instead" >&2
      fi
    fi

    clean_rc=0
    legacy_delegate_hooks_helper clean "$host" "$config_path" || clean_rc=$?
    if [ "$clean_rc" -eq 0 ] && [ "$migrated" -eq 0 ] && [ -n "$rway_bin" ]; then
      echo "  [Hint] rway found at $rway_bin; once rway skills are installed for $host, run: rway install-hooks --host $host"
    fi
  done
}

cleanup_dangling_delegate_bins() {
  local bin_path
  for bin_path in "$HOME/.local/bin/delegate" "$HOME/.local/bin/delegate-tui"; do
    if [ -L "$bin_path" ] && [ ! -e "$bin_path" ]; then
      rm -f -- "$bin_path"
      echo "  [Removed] $bin_path (dangling symlink)"
    fi
  done
}

if [ "$ACTION" = status ]; then
  found=0
  while IFS= read -r entry; do
    found=1
    name="$(basename "$entry")"
    if [ -L "$entry" ]; then
      state="link"
      [ -e "$entry" ] || state="link (broken)"
    elif [ ! -f "$SKILLS_SRC/$name/SKILL.md" ]; then
      state="copy (source removed)"
    else
      installed="$(marker_field "$entry" version) @ $(marker_field "$entry" commit)"
      current="$(frontmatter_value "$SKILLS_SRC/$name/SKILL.md" version | xargs) @ $(source_commit "$name")"
      state="copy $installed"
      [ "$installed" = "$current" ] || state="$state (outdated; source is $current)"
    fi
    echo "$entry: $state"
  done < <(owned_entries)
  [ "$found" -eq 1 ] || echo "No entries installed from $SKILLS_SRC"
  exit 0
fi

if [ "$ACTION" = uninstall ]; then
  removed=0
  removed_delegate=0
  while IFS= read -r entry; do
    name="$(basename "$entry")"
    if [ ${#SELECTED_SKILLS[@]} -gt 0 ] && [[ " ${SELECTED_SKILLS[*]} " != *" $name "* ]]; then
      continue
    fi
    remove_entry "$entry"
    removed=$((removed + 1))
    [ "$name" = delegate ] && removed_delegate=1
    echo "  [Removed] $entry"
  done < <(owned_entries)
  if [ ${#SELECTED_SKILLS[@]} -eq 0 ] || [ "$removed_delegate" -eq 1 ] || [[ " ${SELECTED_SKILLS[*]} " == *" delegate "* ]]; then
    cleanup_legacy_delegate_hooks
    cleanup_dangling_delegate_bins
  fi
  echo "Done! Removed $removed entries."
  exit 0
fi

if [ ${#SELECTED_SKILLS[@]} -eq 0 ]; then
  for skill_path in "$SKILLS_SRC"/*; do
    [ -f "$skill_path/SKILL.md" ] && SELECTED_SKILLS+=("$(basename "$skill_path")")
  done
fi
if [ ${#SELECTED_SKILLS[@]} -eq 0 ]; then
  echo "No skills found in $SKILLS_SRC" >&2
  exit 1
fi
for skill in "${SELECTED_SKILLS[@]}"; do
  if [[ ! "$skill" =~ ^[a-z0-9]+(-[a-z0-9]+)*$ ]] || [ ! -f "$SKILLS_SRC/$skill/SKILL.md" ]; then
    echo "Invalid or missing skill: $skill" >&2
    exit 2
  fi
done

# Fills PLAN_INSTALL with the directories that should contain the skill.
plan_skill() {
  local skill=$1 dir agent excluded blocked
  PLAN_INSTALL=()
  excluded=" $(frontmatter_value "$SKILLS_SRC/$skill/SKILL.md" exclude-agents) "
  for dir in "${PRIMARY_DIRS[@]}"; do
    blocked=0
    for agent in ${READERS[$dir]}; do
      [[ "$excluded" == *" $agent "* ]] && blocked=1
    done
    if (( ! blocked )); then
      PLAN_INSTALL+=("$dir")
      continue
    fi
    for agent in ${READERS[$dir]}; do
      if [[ "$excluded" != *" $agent "* && -n "${OWN_DIR[$agent]:-}" ]]; then
        PLAN_INSTALL+=("${OWN_DIR[$agent]}")
      fi
    done
  done
}

# Validate every destination before touching anything.
for skill in "${SELECTED_SKILLS[@]}"; do
  plan_skill "$skill"
  for dir in "${PLAN_INSTALL[@]}"; do
    dest="$dir/$skill"
    if owned "$dest"; then
      continue
    elif [ -L "$dest" ]; then
      if [ "$FORCE" -ne 1 ]; then
        echo "Existing link belongs to another source: $dest (use --force to replace it)" >&2
        exit 1
      fi
    elif [ -e "$dest" ]; then
      echo "Existing entry was not installed from this repository: $dest" >&2
      exit 1
    fi
  done
done

replace_entry() {
  local skill=$1 src=$2 dest=$3 mode=$4 staging
  staging="$(mktemp -d "$(dirname "$dest")/.$skill.stage.XXXXXX")" || return 1
  if [ "$mode" = copy ]; then
    if ! cp -R -- "$src" "$staging/new" ||
       ! find "$staging/new" -name __pycache__ -type d -prune -exec rm -rf {} + ||
       ! printf 'source=%s\nversion=%s\ncommit=%s\n' "$SKILLS_SRC" \
         "$(frontmatter_value "$src/SKILL.md" version | xargs)" "$(source_commit "$skill")" > "$staging/new/$MARKER"; then
      rm -rf -- "$staging"
      return 1
    fi
  elif ! ln -s -- "$src" "$staging/new"; then
    rm -rf -- "$staging"
    return 1
  fi
  if [ -L "$dest" ] || [ -e "$dest" ]; then
    if ! mv -- "$dest" "$staging/old"; then
      rm -rf -- "$staging"
      return 1
    fi
  fi
  # Test-only fault injection checks the rollback after the old entry is moved.
  if { [ "${AIA_SKILLS_TEST_FAIL_REPLACE:-}" != after_backup ] && mv -- "$staging/new" "$dest"; }; then
    rm -rf -- "$staging"
    return 0
  fi
  if [ -L "$staging/old" ] || [ -e "$staging/old" ]; then
    mv -- "$staging/old" "$dest" || { echo "Restore failed: $staging/old -> $dest" >&2; return 1; }
  fi
  rm -rf -- "$staging"
  return 1
}

echo "=== Installing AIA-skills ($MODE) ==="
for skill in "${SELECTED_SKILLS[@]}"; do
  plan_skill "$skill"
  src="$SKILLS_SRC/$skill"
  for dir in "${MANAGED_DIRS[@]}"; do
    dest="$dir/$skill"
    if [[ " ${PLAN_INSTALL[*]} " != *" $dir "* ]]; then
      if { [ -L "$dest" ] || [ -d "$dest" ]; } && owned "$dest"; then
        remove_entry "$dest"
        echo "  [Removed] $dest (not needed for this skill)"
      fi
      continue
    fi
    mkdir -p "$dir"
    if [ "$MODE" = link ]; then
      if [ -L "$dest" ] && [ "$(readlink "$dest")" = "$src" ]; then
        echo "  [Already linked] $dest"
        continue
      fi
      replace_entry "$skill" "$src" "$dest" link
      echo "  [Linked] $dest"
    else
      replace_entry "$skill" "$src" "$dest" copy
      echo "  [Copied] $dest"
    fi
  done
done

while IFS= read -r entry; do
  if [ -L "$entry" ]; then
    [ -f "$entry/SKILL.md" ] && continue  # a renamed skill may leave a directory of caches behind
  elif [ -f "$SKILLS_SRC/$(basename "$entry")/SKILL.md" ]; then
    continue
  fi
  remove_entry "$entry"
  echo "  [Pruned] $entry (source skill no longer exists)"
done < <(owned_entries)

cleanup_legacy_delegate_hooks
cleanup_dangling_delegate_bins

echo "Done! Installed ${#SELECTED_SKILLS[@]} skills."
