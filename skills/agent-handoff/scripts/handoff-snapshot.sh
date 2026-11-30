#!/usr/bin/env bash
# Print a draft handoff ledger with the verifiable facts filled in.
set -euo pipefail

usage() {
  echo "usage: handoff-snapshot.sh [--repo <dir>] [--commits <n>]" >&2
  exit 2
}

repo=$PWD
commits=5
while (( $# )); do
  case "$1" in
    --repo) [[ $# -ge 2 ]] || usage; repo=$2; shift 2 ;;
    --commits) [[ $# -ge 2 && "$2" =~ ^[0-9]+$ ]] || usage; commits=$2; shift 2 ;;
    -h|--help) usage ;;
    *) usage ;;
  esac
done
[[ -d "$repo" ]] || { echo "not a directory: $repo" >&2; exit 2; }
cd "$repo"

in_git=0
if top="$(git rev-parse --show-toplevel 2>/dev/null)"; then
  in_git=1
  cd "$top"
fi

reads=()
for file in AGENTS.md CLAUDE.md docs/current.md; do
  [[ -f "$file" ]] && reads+=("\`$file\`")
done
shopt -s nullglob
for file in .local/plan/*.md; do
  reads+=("\`$file\`")
done
shopt -u nullglob

echo "继续 $(basename "$PWD")：<目标名称>。"
if (( ${#reads[@]} )); then
  echo "先读取 ${reads[*]}。"
fi
echo
echo "当前状态："
if (( in_git )); then
  echo "- 分支: $(git branch --show-current 2>/dev/null || echo '(detached)')"
  echo "- Git HEAD: $(git log -1 --format='%h %s' 2>/dev/null || echo '(no commits)')"
  dirty="$(git status --short --untracked-files=normal)"
  if [[ -z "$dirty" ]]; then
    echo "- 工作区: 干净"
  else
    total="$(wc -l <<<"$dirty")"
    echo "- 工作区: ${total} 项未提交 <说明保留原因>"
    head -n 20 <<<"$dirty" | sed 's/^/    /'
    (( total > 20 )) && echo "    ...（其余 $((total - 20)) 项见 git status）"
  fi
  if (( commits > 0 )) && git rev-parse -q --verify HEAD >/dev/null; then
    echo "- 最近提交:"
    git log -"$commits" --format='    %h %s (%cr)'
  fi
else
  echo "- 非 git 仓库: $PWD"
fi

delegate_bin=""
if [[ -n "${DELEGATE_BIN+x}" ]]; then
  if [[ -n "$DELEGATE_BIN" && -x "$DELEGATE_BIN" ]]; then
    delegate_bin="$DELEGATE_BIN"
  fi
elif command -v delegate >/dev/null 2>&1; then
  delegate_bin="$(command -v delegate)"
elif [[ -x "$HOME/.local/bin/delegate" ]]; then
  delegate_bin="$HOME/.local/bin/delegate"
fi

board_resume=""
if [[ -n "$delegate_bin" ]]; then
  board_resume="$("$delegate_bin" board --resume 2>/dev/null || true)"
fi

if [[ -n "$board_resume" ]]; then
  echo "- 委派推进链（delegate board --resume）:"
  sed 's/^/    /' <<<"$board_resume"
else
  runs=()
  declare -A unmerged=()
  shopt -s nullglob
  for meta in .local/run/delegate/*/meta.json .local/run/pi/*/meta.json; do
    dir="$(dirname "$meta")"
    if [[ ! -f "$dir/exit_code" ]]; then
      runs+=("$(basename "$dir") 可能仍在运行")
    elif [[ ! -f "$dir/.delivered" ]]; then
      runs+=("$(basename "$dir") 已结束，结果未读取（exit $(cat "$dir/exit_code")）")
    fi
    # --worktree 的改动留在独立 worktree，直到 `delegate land`；同一对话只报最新一轮。
    # 只读任务的 worktree 只是供阅读的快照，没有可合并的改动。
    if command -v python3 >/dev/null 2>&1; then
      worktree="$(python3 - "$meta" <<'PY'
import json
import sys
try:
    with open(sys.argv[1], encoding='utf-8') as source:
        data = json.load(source)
    if data.get('mode') != 'read-only':
        print(data.get('worktree', {}).get('path') or '')
except (OSError, ValueError, TypeError, AttributeError):
    pass
PY
)"
    else
      # Fallback cannot decode escaped JSON quotes or backslashes in paths.
      worktree="$(grep -oE '"path"[[:space:]]*:[[:space:]]*"[^"]*"' "$meta" | head -1 | sed -E 's/.*:[[:space:]]*"([^"]*)"$/\1/' || true)"
      if grep -qE '"mode"[[:space:]]*:[[:space:]]*"read-only"' "$meta"; then
        worktree=
      fi
    fi
    if [[ -f "$dir/exit_code" && -n "$worktree" && -d "$worktree" ]]; then
      if [[ -f "$dir/.applied" ]]; then
        unset "unmerged[$worktree]"
      else
        unmerged[$worktree]="$(basename "$dir")"
      fi
    fi
  done
  shopt -u nullglob
  for worktree in "${!unmerged[@]}"; do
    runs+=("${unmerged[$worktree]} 的 worktree 改动未合并：$worktree（delegate land 或 clean）")
  done
  if (( ${#runs[@]} )); then
    echo "- 委派任务:"
    printf '    %s\n' "${runs[@]}"
  fi
fi

colab_status_file="${DELEGATE_COLAB_STATUS_FILE:-${XDG_CACHE_HOME:-$HOME/.cache}/delegate/colab-status.json}"
if [[ -f "$colab_status_file" ]]; then
  colab_alert=""
  if command -v python3 >/dev/null 2>&1; then
    colab_alert="$(python3 - "$colab_status_file" 2>/dev/null <<'PY' || true
import json
import math
import sys

def to_int(val, default=0):
    if isinstance(val, bool) or val is None:
        return default
    try:
        return int(val)
    except (TypeError, ValueError):
        return default

def to_float(val):
    if isinstance(val, bool) or val is None:
        return None
    try:
        f = float(val)
        return f if math.isfinite(f) else None
    except (TypeError, ValueError):
        return None

try:
    with open(sys.argv[1], encoding="utf-8") as fh:
        doc = json.load(fh)
    if not isinstance(doc, dict):
        sys.exit(0)

    accounts = doc.get("accounts") if isinstance(doc.get("accounts"), list) else []
    active_top = to_int(doc.get("activeAssignments"), 0)
    active_acc = sum(to_int(a.get("activeAssignments"), 0) for a in accounts if isinstance(a, dict))
    active = max(active_top, active_acc)
    if active <= 0:
        sys.exit(0)

    balance = to_float(doc.get("balance"))
    if balance is None and accounts:
        bal_vals = [to_float(a.get("balance")) for a in accounts if isinstance(a, dict)]
        bal_vals = [v for v in bal_vals if v is not None]
        if bal_vals:
            balance = sum(bal_vals)

    rate = to_float(doc.get("usageRate"))
    if rate is None:
        rate = to_float(doc.get("ratePerHr"))
    if rate is None and accounts:
        rate_vals = [to_float(a.get("usageRate") if a.get("usageRate") is not None else a.get("rate")) for a in accounts if isinstance(a, dict)]
        rate_vals = [v for v in rate_vals if v is not None]
        if rate_vals:
            rate = sum(rate_vals)

    parts = [f"活跃实例 {active} 个"]
    if rate is not None:
        parts.append(f"速率 {rate:.2f} CU/h")
    if balance is not None:
        parts.append(f"余额 {balance:.2f} CU")

    sessions = doc.get("sessions") if isinstance(doc.get("sessions"), list) else []
    sess_tags = []
    for s in sessions:
        if not isinstance(s, dict):
            continue
        name = str(s.get("name") or s.get("session") or "?").strip()
        gpu = str(s.get("gpu") or s.get("hardware") or "GPU").strip()
        run_name = str(s.get("runName") or s.get("run_name") or "").strip()
        tag = f"[{name}] {gpu}" + (f" ({run_name})" if run_name else "")
        sess_tags.append(tag)
    if sess_tags:
        parts.append("会话 " + ", ".join(sess_tags))

    print(" · ".join(parts) + "（交接防漏关机：无需继续训练请立刻执行 `delegate colab stop`）")
except Exception:
    sys.exit(0)
PY
)"
  else
    active_num="$(grep -oE '"activeAssignments"[[:space:]]*:[[:space:]]*[0-9]+' "$colab_status_file" | head -1 | grep -oE '[0-9]+$' || true)"
    if [[ -n "$active_num" && "$active_num" -gt 0 ]]; then
      colab_alert="活跃实例 ${active_num} 个（交接防漏关机：无需继续训练请立刻执行 \`delegate colab stop\`）"
    fi
  fi
  if [[ -n "$colab_alert" ]]; then
    echo "- ⚠ Colab 活跃 GPU: ${colab_alert}"
  fi
fi

cat <<'EOF'
- 已完成:
  - <结果：事实与达成标准>

验证状态：
- 通过的验证: <实际运行过的命令与结果>
- 未运行/待验证: <项目及原因>

卡点与风险：
- <需要决策或阻碍推进的事项；没有写"无">

下一步行动：
1. <立刻可执行的第一个动作>

关键约束：
- <最容易被遗忘或破坏的原则>
EOF
