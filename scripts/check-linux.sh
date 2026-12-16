#!/usr/bin/env bash
# Blushift Linux build and test checks. Run after building app/dist.
# The standalone server has no desktop runtime dependency. The desktop CLI
# shares its Cargo package with Tauri and needs the system development headers.
# Tests use fixtures and loopback HTTP. They do not certify hardware,
# physical disc reads, tray controls or GUI playback.
# See docs/LINUX-BUILD.md and docs/LINUX-HEADLESS.md.
#
# 环境变量：
#   BLUSHIFT_LINUX_LOG_DIR       日志目录（默认 ${TMPDIR:-/tmp}/blushift-linux-check）
#   BLUSHIFT_L0_STATUS_FILE      结果摘要文件（默认 $LOG_DIR/summary.txt；名称沿用旧调用方）
#   BLUSHIFT_LINUX_TARGET        非 Linux 主机交叉检查的 target（默认 x86_64-unknown-linux-gnu）
#   BLUSHIFT_CHECK_SKIP_PLATFORM 1 = full/ci 跳过重复的 platform 门禁（CI 分步时使用；
#                                调用方必须先单独跑过 platform 模式）
#   CARGO_TARGET_DIR             透传给 cargo（可选）
#   BLUSHIFT_TEST_TMP            透传给 core 单测的临时目录（受限沙箱/Windows 本地需要）

set -uo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
CORE_MANIFEST="$ROOT/crates/blushift-core/Cargo.toml"
ENGINE_MANIFEST="$ROOT/crates/blushift-engine/Cargo.toml"
HEADLESS_MANIFEST="$ROOT/linux-headless/Cargo.toml"
APP_MANIFEST="$ROOT/app/src-tauri/Cargo.toml"
MODE="${1:-platform}"
LOG_DIR="${BLUSHIFT_LINUX_LOG_DIR:-${TMPDIR:-/tmp}/blushift-linux-check}"
STATUS_FILE="${BLUSHIFT_L0_STATUS_FILE:-$LOG_DIR/summary.txt}"
CROSS_TARGET="${BLUSHIFT_LINUX_TARGET:-x86_64-unknown-linux-gnu}"
SKIP_PLATFORM="${BLUSHIFT_CHECK_SKIP_PLATFORM:-0}"
LIVE_WEBUI_TEST_NAME="webui_live_embedded_shell_health_archive_and_events"

RED=''
GREEN=''
YELLOW=''
RESET=''
if [ -t 1 ]; then
  RED=$'\033[31m'
  GREEN=$'\033[32m'
  YELLOW=$'\033[33m'
  RESET=$'\033[0m'
fi

PLATFORM_FAILURES=0
PLATFORM_SKIPS=0
FULL_FAILURES=0
TOTAL_SKIPS=0
declare -a SUMMARY=()

say() { printf '%s\n' "$*"; }

record() {
  local status="$1"
  shift
  local line="$status | $*"
  SUMMARY+=("$line")
  printf '%s\n' "$line" | tee -a "$STATUS_FILE" >/dev/null
  case "$status" in
    PASS) say "${GREEN}[PASS]${RESET} $*" ;;
    FAIL) say "${RED}[FAIL]${RESET} $*" ;;
    SKIP) TOTAL_SKIPS=$((TOTAL_SKIPS + 1)); say "${YELLOW}[SKIP]${RESET} $*" ;;
    INFO) say "${YELLOW}[INFO]${RESET} $*" ;;
    *) say "[$status] $*" ;;
  esac
}

usage() {
  cat <<'EOF'
用法: scripts/check-linux.sh [platform|full|ci]

  platform  硬门禁（前 7 项不需要 Tauri/GTK）：blushift-core 单测/编译 +
            blushift-engine（check --lib、--no-default-features、全量 test --lib）+
            linux-headless（单测/check --all-targets；Linux 主机上 live WebUI
            loopback 为硬门禁，要求完整 app/dist；非 Linux 主机仅跑 host 测试，
            原生 Linux WebUI 记 SKIP/未验证）+
            统一 CLI（app/src-tauri 的 blushift-cli bin；该项需要 Tauri 系统库，
            缺库时记 SKIP 并说明“未验证 ≠ 通过”）
  full      platform 门禁 + Linux app crate（check --all-targets、test --lib）
            + 前端纯函数单测；仅限 Linux 主机，需要 Tauri 系统库与 app/dist
  ci        platform 门禁 + full 门禁，两者都是硬门禁（Ubuntu CI 用）

环境变量：BLUSHIFT_LINUX_LOG_DIR、BLUSHIFT_L0_STATUS_FILE、BLUSHIFT_LINUX_TARGET、
          BLUSHIFT_CHECK_SKIP_PLATFORM=1（跳过重复的 platform 门禁）、CARGO_TARGET_DIR、
          BLUSHIFT_TEST_TMP

边界：只验证编译、纯逻辑单测与 WebUI loopback；物理 BD/UHD/CD 光驱、真实读盘/
      弹仓、GUI 播放需要带光驱的原生 Linux 主机验收，CI 不覆盖。
EOF
}

case "$MODE" in
  platform | full | ci) ;;
  -h | --help | help)
    usage
    exit 0
    ;;
  *)
    usage
    exit 2
    ;;
esac

mkdir -p "$LOG_DIR"
: >"$STATUS_FILE"
printf 'MODE=%s\n' "$MODE" >>"$STATUS_FILE"

_test_result() {
  # cargo 会为 lib / 集成测试 / doc-test 各打印一行 "test result:"（doc-test 常为 0），
  # 这里累加所有目标的 passed/failed，避免把最后一行的 doctest 0 当成总结果。
  if [ ! -f "$1" ]; then
    printf '%s' '日志缺失'
    return 0
  fi
  awk '
    /^test result: / {
      targets++
      for (i = 1; i <= NF; i++) {
        if ($i == "passed;") { passed += $(i - 1) }
        if ($i == "failed;") { failed += $(i - 1) }
      }
    }
    END {
      if (targets == 0) { printf "%s", "未找到 test result 行" }
      else { printf "%d passed / %d failed（%d 个测试目标）", passed, failed, targets }
    }
  ' "$1" 2>/dev/null
}

_tail_log() {
  printf '%s\n' '---- 日志尾部（最多 40 行）----' >&2
  tail -n 40 "$1" >&2 2>/dev/null || true
}

# node_supports_type_stripping 失败时写入准确原因（版本过低 vs 版本够但未编入 amaro）。
NODE_TS_REASON=""
node_supports_type_stripping() {
  NODE_TS_REASON=""
  local raw ver major minor
  raw="$(node --version 2>/dev/null)" || return 1
  ver="${raw#v}"
  major="${ver%%.*}"
  minor="${ver#*.}"
  minor="${minor%%.*}"
  local ver_ok=1
  case "$major" in
    2[4-9] | [3-9][0-9]) ver_ok=0 ;;
    22) [ "${minor:-0}" -ge 18 ] 2>/dev/null && ver_ok=0 ;;
    23) [ "${minor:-0}" -ge 6 ] 2>/dev/null && ver_ok=0 ;;
  esac
  if [ "$ver_ok" -ne 0 ]; then
    NODE_TS_REASON="node $raw 版本过低：不支持 TS type-stripping（需 ≥ 22.18 或 ≥ 23.6）"
    return 1
  fi
  # 发行版打包的 Node（如 Ubuntu 26.04 系统 nodejs）可能以 --without-amaro 编译，
  # 版本号 ≥ 22.18 但未编入 TS type-stripping；以实际运行时特性为准，并如实区分。
  if ! node -e 'process.exit(process.features && process.features.typescript ? 0 : 1)' >/dev/null 2>&1; then
    NODE_TS_REASON="node $raw 未启用 TS type-stripping（需 ≥ 22.18/23.6 且编入 amaro，当前 process.features.typescript=false）"
    return 1
  fi
  return 0
}

say "== Blushift Linux check =="
say "mode=$MODE"
say "repo=$ROOT"
say "logs=$LOG_DIR"
say ""

# ---------------------------------------------------------------------------
# 0) 工具链探测（缺 rustc/cargo 直接失败：没有任何可诚实报告的结果）
# ---------------------------------------------------------------------------
if ! command -v rustc >/dev/null 2>&1; then
  record FAIL "rustc 不存在（请安装 rustup/cargo）"
  printf 'RESULT=FAIL\n' >>"$STATUS_FILE"
  exit 1
fi
if ! command -v cargo >/dev/null 2>&1; then
  record FAIL "cargo 不存在（请安装 rustup/cargo）"
  printf 'RESULT=FAIL\n' >>"$STATUS_FILE"
  exit 1
fi
record INFO "rustc: $(rustc --version 2>&1)"
record INFO "cargo: $(cargo --version 2>&1)"

HOST_TARGET="$(rustc -vV 2>/dev/null | sed -n 's/^host: //p')"
if [ -z "$HOST_TARGET" ]; then
  HOST_TARGET="unknown"
fi

IS_LINUX_HOST=0
if [ "$(uname -s 2>/dev/null)" = "Linux" ]; then
  IS_LINUX_HOST=1
fi

if [ "$IS_LINUX_HOST" -eq 1 ]; then
  CHECK_TARGET="$HOST_TARGET"
  CROSS_ARGS=()
  record INFO "host=$HOST_TARGET（Linux 原生检查；core/headless 用本机 target）"
else
  CHECK_TARGET="$CROSS_TARGET"
  CROSS_ARGS=(--target "$CHECK_TARGET")
  record INFO "host=$HOST_TARGET（非 Linux 主机；core/headless 用 --target $CHECK_TARGET 交叉检查）"
  if ! command -v rustup >/dev/null 2>&1; then
    record FAIL "host=$HOST_TARGET 且无 rustup；无法交叉检查 $CHECK_TARGET"
    printf 'RESULT=FAIL\n' >>"$STATUS_FILE"
    exit 1
  fi
  if ! rustup target list --installed 2>/dev/null | grep -qx "$CHECK_TARGET"; then
    record FAIL "缺少 rustup target $CHECK_TARGET（请运行：rustup target add $CHECK_TARGET）"
    printf 'RESULT=FAIL\n' >>"$STATUS_FILE"
    exit 1
  fi
  record INFO "rustup target 已安装：$CHECK_TARGET（单测仍在本机 host 执行，非 Linux 运行证据）"
fi
printf 'HOST_TARGET=%s\nCHECK_TARGET=%s\n' "$HOST_TARGET" "$CHECK_TARGET" >>"$STATUS_FILE"

# ---------------------------------------------------------------------------
# Tauri Linux 系统库探测（平台门禁前 7 项不需要；CLI/app 检查需要）
# ---------------------------------------------------------------------------
TAURI_PKGS="webkit2gtk-4.1 gtk+-3.0 libsoup-3.0 javascriptcoregtk-4.1"
TAURI_LIBS_OK=0
if [ "$IS_LINUX_HOST" -eq 1 ]; then
  if command -v pkg-config >/dev/null 2>&1 && command -v cc >/dev/null 2>&1; then
    missing=""
    for pkg in $TAURI_PKGS; do
      if ! pkg-config --exists "$pkg" 2>/dev/null; then
        missing="$missing $pkg"
      fi
    done
    if [ -n "$missing" ]; then
      record INFO "缺少 Tauri Linux 系统库:$missing（CLI/app 检查需要；Ubuntu 安装命令见 docs/LINUX-BUILD.md）"
    else
      TAURI_LIBS_OK=1
      record INFO "Tauri Linux 系统库 pkg-config 检查通过（$TAURI_PKGS）"
    fi
  else
    record INFO "pkg-config 或 cc 不存在：无法编译 Tauri 依赖（apt install build-essential pkg-config 等）"
  fi
else
  record INFO "host 非 Linux：跳过 Tauri 系统库检查（交叉环境没有 GTK sysroot）"
fi
printf 'TAURI_LIBS_OK=%s\n' "$TAURI_LIBS_OK" >>"$STATUS_FILE"

# ---------------------------------------------------------------------------
# platform 门禁（1-8）
# ---------------------------------------------------------------------------
platform_gate() {
  say ""
  say "== platform 门禁（统一 core + engine + headless + CLI）=="

  say ""
  say "-- 1/8 blushift-core 单测 --"
  if (cd "$ROOT" && cargo test --manifest-path "$CORE_MANIFEST") >"$LOG_DIR/core-test.log" 2>&1; then
    record PASS "blushift-core 单测通过（$(_test_result "$LOG_DIR/core-test.log")）"
  else
    record FAIL "blushift-core 单测失败（见 $LOG_DIR/core-test.log）"
    _tail_log "$LOG_DIR/core-test.log"
    PLATFORM_FAILURES=$((PLATFORM_FAILURES + 1))
  fi

  say ""
  say "-- 2/8 blushift-core: cargo check --all-targets（$CHECK_TARGET）--"
  if (cd "$ROOT" && cargo check --manifest-path "$CORE_MANIFEST" ${CROSS_ARGS[@]+"${CROSS_ARGS[@]}"} --all-targets) \
    >"$LOG_DIR/core-check.log" 2>&1; then
    record PASS "blushift-core 可按 $CHECK_TARGET 编译（cargo check --all-targets）"
  else
    record FAIL "blushift-core $CHECK_TARGET 编译失败（见 $LOG_DIR/core-check.log）"
    _tail_log "$LOG_DIR/core-check.log"
    PLATFORM_FAILURES=$((PLATFORM_FAILURES + 1))
  fi

  say ""
  say "-- 3/8 blushift-engine: cargo check --lib（$CHECK_TARGET；零 Tauri/GTK/WebKit/Archive）--"
  if (cd "$ROOT" && cargo check --manifest-path "$ENGINE_MANIFEST" ${CROSS_ARGS[@]+"${CROSS_ARGS[@]}"} --lib) \
    >"$LOG_DIR/engine-check-lib.log" 2>&1; then
    record PASS "blushift-engine 可按 $CHECK_TARGET 编译（cargo check --lib）"
  else
    record FAIL "blushift-engine $CHECK_TARGET 编译失败（见 $LOG_DIR/engine-check-lib.log）"
    _tail_log "$LOG_DIR/engine-check-lib.log"
    PLATFORM_FAILURES=$((PLATFORM_FAILURES + 1))
  fi

  say ""
  say "-- 4/8 blushift-engine: cargo check --lib --no-default-features（$CHECK_TARGET）--"
  if (cd "$ROOT" && cargo check --manifest-path "$ENGINE_MANIFEST" ${CROSS_ARGS[@]+"${CROSS_ARGS[@]}"} --lib --no-default-features) \
    >"$LOG_DIR/engine-check-no-default.log" 2>&1; then
    record PASS "blushift-engine 在 --no-default-features 下可编译（服务端可关闭可选 OCR 依赖）"
  else
    record FAIL "blushift-engine --no-default-features 编译失败（见 $LOG_DIR/engine-check-no-default.log）"
    _tail_log "$LOG_DIR/engine-check-no-default.log"
    PLATFORM_FAILURES=$((PLATFORM_FAILURES + 1))
  fi

  say ""
  say "-- 5/8 blushift-engine: cargo test --lib（全量统一引擎单测）--"
  if (cd "$ROOT" && cargo test --manifest-path "$ENGINE_MANIFEST" --lib) >"$LOG_DIR/engine-test.log" 2>&1; then
    record PASS "blushift-engine 全量 lib 单测通过（$(_test_result "$LOG_DIR/engine-test.log")）"
  else
    record FAIL "blushift-engine 全量 lib 单测失败（见 $LOG_DIR/engine-test.log）"
    _tail_log "$LOG_DIR/engine-test.log"
    PLATFORM_FAILURES=$((PLATFORM_FAILURES + 1))
  fi

  say ""
  say "-- 6/8 linux-headless: cargo test（live WebUI loopback；Linux 硬门禁）--"
  if [ "$IS_LINUX_HOST" -eq 1 ]; then
    # Linux 上 live WebUI 是硬门禁：要求完整 app/dist。BLUSHIFT_REQUIRE_DIST 让
    # build.rs 校验 index.html + 引用的 JS/CSS，BLUSHIFT_REQUIRE_WEBUI_ASSETS 让测试
    # 在缺资源时 FAIL 而不是 SKIP；随后再确认测试确实执行过，防止 cfg 静默剔除。
    if [ ! -s "$ROOT/app/dist/index.html" ]; then
      record FAIL "缺少 app/dist/index.html：live WebUI 资产是硬门禁，不能跳过（先 (cd app && npm ci && npm run build)）"
      printf 'LIVE_WEBUI_CHECK=failed-missing-assets\n' >>"$STATUS_FILE"
      PLATFORM_FAILURES=$((PLATFORM_FAILURES + 1))
    elif (cd "$ROOT" && BLUSHIFT_REQUIRE_DIST=1 BLUSHIFT_REQUIRE_WEBUI_ASSETS=1 \
      cargo test --manifest-path "$HEADLESS_MANIFEST") >"$LOG_DIR/headless-test.log" 2>&1; then
      if grep -Fq "test $LIVE_WEBUI_TEST_NAME ... ok" "$LOG_DIR/headless-test.log"; then
        record PASS "linux-headless 单测通过（live WebUI loopback 已实际执行；$(_test_result "$LOG_DIR/headless-test.log")）"
        printf 'LIVE_WEBUI_CHECK=passed\n' >>"$STATUS_FILE"
      else
        record FAIL "linux-headless 单测通过但未发现 live WebUI 测试执行记录（严禁跳过；见 $LOG_DIR/headless-test.log）"
        _tail_log "$LOG_DIR/headless-test.log"
        printf 'LIVE_WEBUI_CHECK=failed-not-executed\n' >>"$STATUS_FILE"
        PLATFORM_FAILURES=$((PLATFORM_FAILURES + 1))
      fi
    else
      record FAIL "linux-headless 单测失败（见 $LOG_DIR/headless-test.log；live WebUI 需要完整 app/dist，先 (cd app && npm ci && npm run build)）"
      _tail_log "$LOG_DIR/headless-test.log"
      printf 'LIVE_WEBUI_CHECK=failed\n' >>"$STATUS_FILE"
      PLATFORM_FAILURES=$((PLATFORM_FAILURES + 1))
    fi
  else
    # 非 Linux 主机：cargo test 只在本机 target 上跑 host 测试；webui_live.rs 在非
    # Unix 上不编译，macOS 上的 loopback 也不等于原生 Linux 验收。因此只记 SKIP，
    # 不把“host 测试通过”写成 live WebUI PASS。
    if (cd "$ROOT" && cargo test --manifest-path "$HEADLESS_MANIFEST") >"$LOG_DIR/headless-test.log" 2>&1; then
      record SKIP "host=$HOST_TARGET 非 Linux：linux-headless host 测试通过（$(_test_result "$LOG_DIR/headless-test.log")），但原生 Linux live WebUI 未验证（未验证 ≠ 通过）"
      printf 'LIVE_WEBUI_CHECK=skipped-non-linux-host\n' >>"$STATUS_FILE"
      PLATFORM_SKIPS=$((PLATFORM_SKIPS + 1))
    else
      record FAIL "linux-headless 单测失败（host=$HOST_TARGET；见 $LOG_DIR/headless-test.log）"
      _tail_log "$LOG_DIR/headless-test.log"
      printf 'LIVE_WEBUI_CHECK=failed\n' >>"$STATUS_FILE"
      PLATFORM_FAILURES=$((PLATFORM_FAILURES + 1))
    fi
  fi

  say ""
  say "-- 7/8 linux-headless: cargo check --all-targets（$CHECK_TARGET）--"
  if (cd "$ROOT" && cargo check --manifest-path "$HEADLESS_MANIFEST" ${CROSS_ARGS[@]+"${CROSS_ARGS[@]}"} --all-targets) \
    >"$LOG_DIR/headless-check.log" 2>&1; then
    record PASS "linux-headless 可按 $CHECK_TARGET 编译（cargo check --all-targets）"
  else
    record FAIL "linux-headless $CHECK_TARGET 编译失败（见 $LOG_DIR/headless-check.log）"
    _tail_log "$LOG_DIR/headless-check.log"
    PLATFORM_FAILURES=$((PLATFORM_FAILURES + 1))
  fi

  say ""
  say "-- 8/8 统一 CLI: cargo check --bin blushift-cli（app/src-tauri）--"
  if [ "$IS_LINUX_HOST" -ne 1 ]; then
    record SKIP "host 非 Linux（$HOST_TARGET）：未验证 blushift-cli 的 Linux 构建（未验证 ≠ 通过）"
    printf 'CLI_BIN_LINUX_CHECK=skipped-non-linux-host\n' >>"$STATUS_FILE"
    PLATFORM_SKIPS=$((PLATFORM_SKIPS + 1))
  elif [ "$TAURI_LIBS_OK" -ne 1 ]; then
    record SKIP "缺 Tauri 系统库/cc：未验证 blushift-cli 的 Linux 构建（未验证 ≠ 通过；安装见 docs/LINUX-BUILD.md）"
    printf 'CLI_BIN_LINUX_CHECK=skipped-missing-tauri-libs\n' >>"$STATUS_FILE"
    PLATFORM_SKIPS=$((PLATFORM_SKIPS + 1))
  else
    if (cd "$ROOT" && cargo check --manifest-path "$APP_MANIFEST" --bin blushift-cli) \
      >"$LOG_DIR/cli-check.log" 2>&1; then
      record PASS "统一 CLI（blushift-cli）在 Linux 上编译通过（调用 blushift-engine::cli，不注册 Tauri）"
      printf 'CLI_BIN_LINUX_CHECK=passed\n' >>"$STATUS_FILE"
    else
      record FAIL "统一 CLI（blushift-cli）编译失败（见 $LOG_DIR/cli-check.log）"
      _tail_log "$LOG_DIR/cli-check.log"
      PLATFORM_FAILURES=$((PLATFORM_FAILURES + 1))
      printf 'CLI_BIN_LINUX_CHECK=failed\n' >>"$STATUS_FILE"
    fi
  fi
}

# ---------------------------------------------------------------------------
# full 门禁（9-11）：Linux app crate + 前端纯函数单测
# ---------------------------------------------------------------------------
full_gate() {
  say ""
  say "== full 门禁（Linux app crate + 前端）=="

  if [ "$IS_LINUX_HOST" -ne 1 ]; then
    record FAIL "full/ci 门禁必须在 Linux 主机运行（当前 host=$HOST_TARGET）；app crate 检查未执行"
    printf 'FULL_APP_CHECK=blocked-non-linux-host\n' >>"$STATUS_FILE"
    FULL_FAILURES=$((FULL_FAILURES + 1))
    return 1
  fi

  if [ "$TAURI_LIBS_OK" -ne 1 ]; then
    record FAIL "缺 Tauri 系统库或 cc：无法编译 app/src-tauri（Ubuntu 安装命令见 docs/LINUX-BUILD.md）"
    printf 'FULL_APP_CHECK=blocked-missing-tauri-libs\n' >>"$STATUS_FILE"
    FULL_FAILURES=$((FULL_FAILURES + 1))
    return 1
  fi

  if [ ! -d "$ROOT/app/dist" ]; then
    record FAIL "缺少 app/dist：Tauri 的 generate_context! 需要 frontendDist 已构建；先执行 (cd app && npm ci && npm run build)"
    printf 'FULL_APP_CHECK=blocked-missing-frontend-dist\n' >>"$STATUS_FILE"
    FULL_FAILURES=$((FULL_FAILURES + 1))
    return 1
  fi

  say ""
  say "-- 9/11 app/src-tauri: cargo check --all-targets --"
  if (cd "$ROOT" && cargo check --manifest-path "$APP_MANIFEST" --all-targets) \
    >"$LOG_DIR/app-check.log" 2>&1; then
    record PASS "app/src-tauri 的 Linux cargo check --all-targets 通过"
  else
    record FAIL "app/src-tauri 的 Linux cargo check --all-targets 失败（见 $LOG_DIR/app-check.log）"
    _tail_log "$LOG_DIR/app-check.log"
    FULL_FAILURES=$((FULL_FAILURES + 1))
  fi

  say ""
  say "-- 10/11 app/src-tauri: cargo test --lib --"
  if (cd "$ROOT" && cargo test --manifest-path "$APP_MANIFEST" --lib) \
    >"$LOG_DIR/app-lib-test.log" 2>&1; then
    record PASS "app/src-tauri 的 Linux lib 单测通过（$(_test_result "$LOG_DIR/app-lib-test.log")）"
  else
    record FAIL "app/src-tauri 的 Linux lib 单测失败（见 $LOG_DIR/app-lib-test.log）"
    _tail_log "$LOG_DIR/app-lib-test.log"
    FULL_FAILURES=$((FULL_FAILURES + 1))
  fi

  say ""
  say "-- 11/11 前端单测（app/src/lib/*.test.ts 和 *.test.mjs）--"
  if ! command -v node >/dev/null 2>&1; then
    record SKIP "node 未安装：跳过前端纯函数单测（未验证 ≠ 通过）"
    printf 'FRONTEND_UNIT_CHECK=skipped-no-node\n' >>"$STATUS_FILE"
  elif ! node_supports_type_stripping; then
    record SKIP "${NODE_TS_REASON:-node $(node --version 2>/dev/null) 不支持 TS type-stripping}：跳过前端单测"
    printf 'FRONTEND_UNIT_CHECK=skipped-unsupported-node\n' >>"$STATUS_FILE"
  else
    local f base files=0 failed=0
    for f in "$ROOT"/app/src/lib/*.test.ts "$ROOT"/app/src/lib/*.test.mjs; do
      [ -f "$f" ] || continue
      base="$(basename "$f")"
      files=$((files + 1))
      if (cd "$ROOT" && node "$f") >"$LOG_DIR/frontend-$base.log" 2>&1; then
        :
      else
        failed=$((failed + 1))
        _tail_log "$LOG_DIR/frontend-$base.log"
      fi
    done
    if [ "$files" -eq 0 ]; then
      record SKIP "未发现 app/src/lib 下的前端单测"
      printf 'FRONTEND_UNIT_CHECK=skipped-no-files\n' >>"$STATUS_FILE"
    elif [ "$failed" -eq 0 ]; then
      record PASS "前端单测通过（$files 个文件；app/src/lib/*.test.ts 和 *.test.mjs）"
      printf 'FRONTEND_UNIT_CHECK=passed\nFRONTEND_TEST_FILES=%s\n' "$files" >>"$STATUS_FILE"
    else
      record FAIL "前端纯函数单测失败（$failed/$files 个文件；见 $LOG_DIR/frontend-*.log）"
      printf 'FRONTEND_UNIT_CHECK=failed\n' >>"$STATUS_FILE"
      FULL_FAILURES=$((FULL_FAILURES + 1))
    fi
  fi
  return 0
}

if [ "$MODE" = "platform" ]; then
  platform_gate
else
  if [ "$SKIP_PLATFORM" = "1" ]; then
    record INFO "BLUSHIFT_CHECK_SKIP_PLATFORM=1：跳过重复的 platform 门禁（调用方须已单独跑过 platform 模式）"
    printf 'PLATFORM_GATE=skipped-by-env\n' >>"$STATUS_FILE"
  else
    platform_gate
  fi
  full_gate
fi

# ---------------------------------------------------------------------------
# 汇总
# ---------------------------------------------------------------------------
say ""
say "== 汇总 =="
if [ "${#SUMMARY[@]}" -gt 0 ]; then
  for line in "${SUMMARY[@]}"; do
    say "  $line"
  done
fi
say ""

printf 'PLATFORM_FAILURES=%s\nPLATFORM_SKIPS=%s\nFULL_FAILURES=%s\n' \
  "$PLATFORM_FAILURES" "$PLATFORM_SKIPS" "$FULL_FAILURES" >>"$STATUS_FILE"

if [ "$PLATFORM_FAILURES" -gt 0 ]; then
  say "${RED}platform 门禁失败：$PLATFORM_FAILURES 项${RESET}"
  say "结果：FAILED（platform）"
  printf 'RESULT=FAIL\n' >>"$STATUS_FILE"
  exit 1
fi
if [ "$MODE" != "platform" ] && [ "$FULL_FAILURES" -gt 0 ]; then
  say "${RED}full 门禁失败：$FULL_FAILURES 项${RESET}"
  say "结果：FAILED（full）"
  printf 'RESULT=FAIL\n' >>"$STATUS_FILE"
  exit 1
fi
if [ "$TOTAL_SKIPS" -gt 0 ]; then
  say "${YELLOW}注意：本次门禁有 $TOTAL_SKIPS 项 SKIP（未验证 ≠ 通过），原因见上方记录。${RESET}"
  printf 'RESULT=PASS\n' >>"$STATUS_FILE"
  say "${GREEN}已执行门禁通过（mode=$MODE）；其中 $TOTAL_SKIPS 项 SKIP 仍未验证。${RESET}"
else
  printf 'RESULT=PASS\n' >>"$STATUS_FILE"
  say "${GREEN}全部门禁通过（mode=$MODE）。${RESET}"
fi
say "边界：只验证编译、纯逻辑单测与 WebUI loopback；物理 BD/UHD/CD 光驱、真实读盘/弹仓、GUI 播放需原生 Linux 主机验收。"
exit 0
