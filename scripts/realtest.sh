#!/usr/bin/env bash
# realtest.sh — 真机试运行 aicodemem 的一次扫描。
#
# 读取真实机器上的 AI 客户端历史（~/.claude、~/.codex、opencode），
# 但所有输出（db / wiki / logs / 投影文件）只写入 /tmp/aicodemem_test，
# 绝不修改真实的 ~/.aicodemem 或 ~/.claude/CLAUDE.md 等文件。
#
# 依赖环境变量：OPENROUTER_API_KEY
#
# 用法：
#   OPENROUTER_API_KEY=sk-or-... ./scripts/realtest.sh
#   OPENROUTER_API_KEY=sk-or-... ./scripts/realtest.sh --clean   # 先清空沙盒再跑
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"
CONFIG="$SCRIPT_DIR/testconfig.toml"
SANDBOX="/tmp/aicodemem_test"

# ── 环境检查 ────────────────────────────────────────────────────────────────
if [[ -z "${OPENROUTER_API_KEY:-}" ]]; then
    echo "ERROR: 环境变量 OPENROUTER_API_KEY 未设置。" >&2
    echo "  用法: OPENROUTER_API_KEY=sk-or-... ./scripts/realtest.sh" >&2
    exit 1
fi

if [[ ! -f "$CONFIG" ]]; then
    echo "ERROR: 找不到测试配置 $CONFIG" >&2
    exit 1
fi

# ── 可选：清空沙盒 ──────────────────────────────────────────────────────────
for arg in "$@"; do
    if [[ "$arg" == "--clean" ]]; then
        echo "==> 清空沙盒 $SANDBOX"
        rm -rf "$SANDBOX"
    fi
done

# ── 编译 ────────────────────────────────────────────────────────────────────
echo "==> 编译 aicodemem…"
cargo build --manifest-path "$REPO_ROOT/Cargo.toml" --quiet
BIN="$REPO_ROOT/target/debug/aicodemem"

# ── 运行试扫描 ──────────────────────────────────────────────────────────────
echo "==> 真机试运行（输出仅写入 ${SANDBOX}）"
echo ""
"$BIN" scan --testrun "$CONFIG"

# ── 结果概览 ────────────────────────────────────────────────────────────────
echo ""
echo "==> 生成的 wiki 页面："
WIKI="$SANDBOX/wiki"
if [[ -d "$WIKI" ]]; then
    find "$WIKI" -name '*.md' ! -path '*/.archive/*' | sed "s|^|    |"
else
    echo "    (无)"
fi

LOG="$SANDBOX/logs/aicodemem.log"
if [[ -f "$LOG" ]]; then
    echo ""
    echo "==> 日志末尾 30 行："
    tail -30 "$LOG" | sed 's/^/    /'
fi

echo ""
echo "==> 完成。沙盒内容位于 ${SANDBOX}（保留以供检查）。"
