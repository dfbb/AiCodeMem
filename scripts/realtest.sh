#!/usr/bin/env bash
# realtest.sh — 真机试运行 aicodemem 的一次扫描。
#
# 读取真实机器上的 AI 客户端历史（~/.claude、~/.codex、opencode），
# 但所有输出（db / wiki / logs / 投影文件）只写入 ~/.aicodemem-test，
# 绝不修改真实的 ~/.aicodemem 或 ~/.claude/CLAUDE.md 等文件。
#
# 依赖环境变量：OPENROUTER_API_KEY
#
# 用法：
#   OPENROUTER_API_KEY=sk-or-... ./scripts/realtest.sh
#   OPENROUTER_API_KEY=sk-or-... ./scripts/realtest.sh --clean   # 先清空沙盒再跑
#   # 只复现日志里报错的某个会话（--session 取日志中的 client:session_id 或裸 id）：
#   OPENROUTER_API_KEY=sk-or-... ./scripts/realtest.sh --clean --session claude_code:fd25abd8-1078-486c-b332-88590ad2c24c
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"
CONFIG="$SCRIPT_DIR/testconfig.toml"
SANDBOX="$HOME/.aicodemem-test"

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

# ── 参数解析：--clean 清空沙盒；--session <filter> 只复现指定会话 ──────────────
SESSION_ARGS=()
while [[ $# -gt 0 ]]; do
    case "$1" in
        --clean)
            echo "==> 清空沙盒 $SANDBOX"
            rm -rf "$SANDBOX"
            shift
            ;;
        --session)
            if [[ -z "${2:-}" ]]; then
                echo "ERROR: --session 需要一个过滤值（日志里的 client:session_id 或裸 id）" >&2
                exit 1
            fi
            SESSION_ARGS=(--session "$2")
            shift 2
            ;;
        *)
            echo "ERROR: 未知参数 '$1'（支持 --clean / --session <filter>）" >&2
            exit 1
            ;;
    esac
done

# ── 编译 ────────────────────────────────────────────────────────────────────
echo "==> 编译 aicodemem…"
cargo build --manifest-path "$REPO_ROOT/Cargo.toml" --quiet
BIN="$REPO_ROOT/target/debug/aicodemem"

# ── 运行试扫描 ──────────────────────────────────────────────────────────────
echo "==> 真机试运行（输出仅写入 ${SANDBOX}）"
echo ""
# bash 3.2（macOS 默认）在 `set -u` 下展开空数组会报 unbound；用 ${arr[@]+"${arr[@]}"} 规避。
"$BIN" scan --testrun "$CONFIG" ${SESSION_ARGS[@]+"${SESSION_ARGS[@]}"}

# ── 结果概览 ────────────────────────────────────────────────────────────────
echo ""
echo "==> 沙盒 wiki 现有全部页面（累计，非本次新增；本次新增见上方 scan 输出）："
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
