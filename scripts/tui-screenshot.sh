#!/usr/bin/env bash
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"

SIZES_RAW="120x38"
TABS_RAW="work"
SNAPSHOT_PATH=""
OUT_DIR=""
BIN_PATH=""

usage() {
  cat <<'EOF'
Usage: scripts/tui-screenshot.sh [OPTIONS]

Render delegate-tui via `delegate-tui --dump-html` and headless Chromium (Playwright)
to real PNG screenshots, printing one absolute PNG path per line on stdout.

Options:
  --size <SIZES>       Terminal size(s), comma-separated (default: 120x38)
                       e.g. --size 80x24,120x38,160x45
  --tab <TABS>         Tab(s) to capture: work|overview|quota|events|all
                       (default: work; also accepts comma-separated list)
  --snapshot <JSON>    Read snapshot JSON file instead of live delegate snapshot
  --out-dir <DIR>      Output directory for PNGs (default: temp dir under /tmp)
  --bin <PATH>         Path to delegate-tui binary (auto-detected if omitted)
  -h, --help           Show this help and exit

Examples:
  scripts/tui-screenshot.sh --size 120x38 --tab work --out-dir /tmp/tui-shots
  scripts/tui-screenshot.sh --size 80x24,120x38,160x45 --tab all --out-dir /tmp/tui-shots
EOF
}

while [ $# -gt 0 ]; do
  case "$1" in
    -h|--help)
      usage
      exit 0
      ;;
    --size)
      [ $# -ge 2 ] || { echo "tui-screenshot: --size requires a value" >&2; exit 2; }
      SIZES_RAW="$2"
      shift 2
      ;;
    --size=*)
      SIZES_RAW="${1#*=}"
      shift
      ;;
    --tab)
      [ $# -ge 2 ] || { echo "tui-screenshot: --tab requires a value" >&2; exit 2; }
      TABS_RAW="$2"
      shift 2
      ;;
    --tab=*)
      TABS_RAW="${1#*=}"
      shift
      ;;
    --snapshot)
      [ $# -ge 2 ] || { echo "tui-screenshot: --snapshot requires a file path" >&2; exit 2; }
      SNAPSHOT_PATH="$2"
      shift 2
      ;;
    --snapshot=*)
      SNAPSHOT_PATH="${1#*=}"
      shift
      ;;
    --out-dir)
      [ $# -ge 2 ] || { echo "tui-screenshot: --out-dir requires a directory path" >&2; exit 2; }
      OUT_DIR="$2"
      shift 2
      ;;
    --out-dir=*)
      OUT_DIR="${1#*=}"
      shift
      ;;
    --bin)
      [ $# -ge 2 ] || { echo "tui-screenshot: --bin requires a binary path" >&2; exit 2; }
      BIN_PATH="$2"
      shift 2
      ;;
    --bin=*)
      BIN_PATH="${1#*=}"
      shift
      ;;
    *)
      echo "tui-screenshot: unknown option: $1 (try --help)" >&2
      exit 2
      ;;
  esac
done

resolve_bin() {
  if [ -n "$BIN_PATH" ]; then
    if [ ! -x "$BIN_PATH" ]; then
      echo "tui-screenshot: --bin is not executable: $BIN_PATH" >&2
      exit 1
    fi
    printf '%s\n' "$BIN_PATH"
    return
  fi

  local candidates=()
  local rel="$REPO_ROOT/crates/delegate-tui/target/release/delegate-tui"
  local dbg="$REPO_ROOT/crates/delegate-tui/target/debug/delegate-tui"
  [ -x "$rel" ] && candidates+=("$rel")
  [ -x "$dbg" ] && candidates+=("$dbg")
  if [ -n "${CARGO_TARGET_DIR:-}" ]; then
    [ -x "$CARGO_TARGET_DIR/release/delegate-tui" ] && candidates+=("$CARGO_TARGET_DIR/release/delegate-tui")
    [ -x "$CARGO_TARGET_DIR/debug/delegate-tui" ] && candidates+=("$CARGO_TARGET_DIR/debug/delegate-tui")
  fi

  local best=""
  local cand
  for cand in "${candidates[@]}"; do
    if [ -z "$best" ] || [ "$cand" -nt "$best" ]; then
      best="$cand"
    fi
  done
  if [ -n "$best" ]; then
    printf '%s\n' "$best"
    return
  fi

  if command -v delegate-tui >/dev/null 2>&1; then
    command -v delegate-tui
    return
  fi

  if command -v cargo >/dev/null 2>&1; then
    echo "tui-screenshot: building delegate-tui (debug)..." >&2
    cargo build --manifest-path "$REPO_ROOT/crates/delegate-tui/Cargo.toml" >&2
    if [ -x "$dbg" ]; then
      printf '%s\n' "$dbg"
      return
    fi
  fi

  echo "tui-screenshot: delegate-tui binary not found; pass --bin <path> or build crates/delegate-tui first" >&2
  exit 1
}

if [ -n "$SNAPSHOT_PATH" ] && [ ! -f "$SNAPSHOT_PATH" ]; then
  echo "tui-screenshot: snapshot file not found: $SNAPSHOT_PATH" >&2
  exit 1
fi

TUI_BIN="$(resolve_bin)"

PLAYWRIGHT_BIN="$(command -v playwright || true)"
if [ -z "$PLAYWRIGHT_BIN" ]; then
  echo "tui-screenshot: playwright not found in PATH; install Playwright + Chromium first" >&2
  exit 1
fi

IFS=',' read -r -a SIZES <<< "$SIZES_RAW"
if [ "${#SIZES[@]}" -eq 0 ]; then
  echo "tui-screenshot: --size must not be empty" >&2
  exit 2
fi
for sz in "${SIZES[@]}"; do
  if [[ ! "$sz" =~ ^[0-9]+[xX][0-9]+$ ]]; then
    echo "tui-screenshot: invalid size '$sz' (expected <COLS>x<ROWS>, e.g. 120x38)" >&2
    exit 2
  fi
done

TABS=()
IFS=',' read -r -a RAW_TAB_LIST <<< "$TABS_RAW"
for t in "${RAW_TAB_LIST[@]}"; do
  case "${t,,}" in
    all)
      TABS+=(work overview quota events)
      ;;
    work|overview|quota|events)
      TABS+=("${t,,}")
      ;;
    *)
      echo "tui-screenshot: invalid --tab '$t' (expected work|overview|quota|events|all)" >&2
      exit 2
      ;;
  esac
done

if [ -z "$OUT_DIR" ]; then
  OUT_DIR="$(mktemp -d "${TMPDIR:-/tmp}/delegate-tui-shots-XXXXXX")"
else
  mkdir -p "$OUT_DIR"
fi
OUT_DIR_ABS="$(cd "$OUT_DIR" && pwd)"

TMP_HTML_DIR="$(mktemp -d "${TMPDIR:-/tmp}/delegate-tui-html-XXXXXX")"
trap 'rm -rf "$TMP_HTML_DIR"' EXIT

# Generate HTML files via `delegate-tui --dump-html` and build a TSV manifest (html\tpng\tcols\trows).
MANIFEST="$TMP_HTML_DIR/manifest.tsv"
: > "$MANIFEST"

for tab in "${TABS[@]}"; do
  for sz in "${SIZES[@]}"; do
    norm_sz="${sz,,}"
    cols="${norm_sz%x*}"
    rows="${norm_sz#*x}"
    html_file="$TMP_HTML_DIR/tui-${tab}-${norm_sz}.html"
    png_file="$OUT_DIR_ABS/tui-${tab}-${norm_sz}.png"

    dump_args=(--dump-html "$norm_sz" --tab "$tab" --out "$html_file")
    if [ -n "$SNAPSHOT_PATH" ]; then
      dump_args+=(--snapshot "$SNAPSHOT_PATH")
    fi
    "$TUI_BIN" "${dump_args[@]}"
    printf '%s\t%s\t%s\t%s\n' "$html_file" "$png_file" "$cols" "$rows" >> "$MANIFEST"
  done
done

# Prefer Node Playwright API (single Chromium launch + exact element screenshot on `pre.tui-screen`);
# fall back to `playwright screenshot` CLI if Node module resolution is unavailable.
PW_REAL="$(readlink -f "$PLAYWRIGHT_BIN" 2>/dev/null || printf '%s' "$PLAYWRIGHT_BIN")"
PW_PKG_DIR="$(dirname "$PW_REAL")"

if command -v node >/dev/null 2>&1 && [ -f "$PW_PKG_DIR/package.json" ]; then
  PLAYWRIGHT_PKG="$PW_PKG_DIR" MANIFEST_PATH="$MANIFEST" node - <<'NODE'
const fs = require('fs');
const { pathToFileURL } = require('url');
const { chromium } = require(process.env.PLAYWRIGHT_PKG);

(async () => {
  const lines = fs
    .readFileSync(process.env.MANIFEST_PATH, 'utf8')
    .split('\n')
    .map((l) => l.trim())
    .filter(Boolean);

  const browser = await chromium.launch({ headless: true });
  try {
    const context = await browser.newContext({
      colorScheme: 'dark',
      deviceScaleFactor: 2,
      viewport: { width: 1600, height: 1200 },
    });
    const page = await context.newPage();

    for (const line of lines) {
      const [htmlPath, pngPath, colsStr, rowsStr] = line.split('\t');
      const cols = Number(colsStr) || 120;
      const rows = Number(rowsStr) || 38;
      // Ensure viewport is comfortably larger than the terminal grid before measuring element box.
      const vw = Math.max(800, Math.ceil(cols * 11 + 80));
      const vh = Math.max(600, Math.ceil(rows * 22 + 80));
      await page.setViewportSize({ width: vw, height: vh });
      await page.goto(pathToFileURL(htmlPath).href, { waitUntil: 'load' });
      await page.evaluate(() => document.fonts.ready);
      const loc = page.locator('pre.tui-screen');
      await loc.screenshot({ path: pngPath, type: 'png' });
      process.stdout.write(`${pngPath}\n`);
    }
  } finally {
    await browser.close();
  }
})().catch((err) => {
  console.error(`tui-screenshot: playwright render failed: ${err && err.stack ? err.stack : err}`);
  process.exit(1);
});
NODE
else
  while IFS=$'\t' read -r html_file png_file cols rows; do
    vw=$(( cols * 9 + 40 ))
    vh=$(( rows * 20 + 40 ))
    "$PLAYWRIGHT_BIN" screenshot \
      --browser chromium \
      --color-scheme dark \
      --viewport-size "${vw},${vh}" \
      --full-page \
      "file://${html_file}" \
      "$png_file" >/dev/null
    printf '%s\n' "$png_file"
  done < "$MANIFEST"
fi
