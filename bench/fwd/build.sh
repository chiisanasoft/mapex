#!/usr/bin/env bash
# 計測用の mapex をビルドする（bench/experiments/wanload.patch を適用したもの。送信ツール mapex wanload を含む）。
# 出力は target/bench/release/mapex。本体のビルド（target/）とソースは変更しない（パッチはビルドの後で外す）。
#   bench/fwd/build.sh        root では実行しない（cargo を使う）
set -euo pipefail
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
cd "$ROOT"
[ -z "$(git status --porcelain -- crates)" ] || { echo "error: crates/ に未コミットの変更があります" >&2; exit 1; }
git apply bench/experiments/wanload.patch
trap 'git apply -R bench/experiments/wanload.patch' EXIT
CARGO_TARGET_DIR="$ROOT/target/bench" cargo build --release
echo "ビルドしました: $ROOT/target/bench/release/mapex"
