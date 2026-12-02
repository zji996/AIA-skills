#!/usr/bin/env bash
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$REPO_ROOT"
check_args=()
case "${AIA_SKILLS_STRICT_BUDGET:-0}" in
  1|true|TRUE|yes|YES) check_args=(--strict) ;;
esac
for arg in "$@"; do
  case "$arg" in
    --strict|--strict-budget) check_args=(--strict) ;;
    *)
      echo "Unknown option: $arg (supported: --strict)" >&2
      exit 2
      ;;
  esac
done
# Each step is skipped when its inputs match the last pass (iteration-speed step); a push right
# after a local verify reuses it. ITERATION_SPEED_FORCE=1 reruns everything.
STEP="$REPO_ROOT/skills/iteration-speed/scripts/iteration-speed"
step() {
  local name=$1
  shift
  if [ ! -x "$STEP" ]; then
    "$@"
    return
  fi
  "$STEP" step --name "aia-skills $name" --key "python3 --version" -- "$@"
}
step check scripts/check.sh "${check_args[@]}"
step tests python3 scripts/run-tests.py
