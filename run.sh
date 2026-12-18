#!/bin/bash
# 一键跑: 读 holdings.csv → 预测 → 输出
# 用法:
#   ./run.sh                        # CLI: 跑预测出 .md/.csv (默认 days=10 mc=20000 seed=42)
#   ./run.sh server [--port 8090]   # 浏览器版: 起本地网页, 看 10 日走势曲线
#   ./run.sh --days 5 --mc 50000    # CLI 覆盖参数
set -e
cd "$(dirname "$0")"

if [ ! -f target/release/stock_forecast ]; then
  echo "[run] 编译中..."
  cargo build --release 2>&1 | grep -E "error|Finished"
fi

# ---- 浏览器版 ----
if [ "$1" = "server" ]; then
  PORT=8090
  for arg in "$@"; do
    case "$arg" in
      --port=*) PORT="${arg#*=}" ;;
    esac
  done
  echo "[run] 起本地 Web 应用, 浏览器开 http://127.0.0.1:$PORT"
  exec ./target/release/stock_forecast server --port "$PORT"
fi

# ---- CLI 版 ----
CODES=$(tail -q -n +2 holdings.csv | cut -d',' -f1 | paste -sd',' -)
if [ -z "$CODES" ]; then echo "❌ holdings.csv 里没有数据"; exit 1; fi

DAYS=10; MC=20000; SEED=42
for arg in "$@"; do
  case "$arg" in
    --days=*) DAYS="${arg#*=}" ;;
    --mc=*)   MC="${arg#*=}" ;;
    --seed=*) SEED="${arg#*=}" ;;
  esac
done
echo "[run] codes=$CODES days=$DAYS mc=$MC seed=$SEED"
./target/release/stock_forecast \
  --codes "$CODES" --holdings holdings.csv --outdir out \
  --days "$DAYS" --mc "$MC" --seed "$SEED" 2>&1
LATEST_MD=$(ls -t out/forecast_*.md 2>/dev/null | head -1)
[ -n "$LATEST_MD" ] && echo "" && echo "✅ 结果: $LATEST_MD"
