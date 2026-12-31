#!/usr/bin/env bash
# Mac（Docker Desktop）で testbed を動かすためのラッパー。
#
# testbed 用の特権コンテナを 1 つ起動し、その中で up.sh / verify.sh / down.sh を
# 実行する。コンテナは --network none で起動するので、Mac にも Docker の
# ネットワークにも何も追加しない。Mac 側で sudo は不要。
#
#   testbed/docker-run.sh start     イメージをビルドしてコンテナを起動
#   testbed/docker-run.sh cargo ... 一時コンテナ（特権なし・ネットワークあり）で cargo を実行
#                                   成果物は Docker ボリューム mapex-target（/target）に入る
#   testbed/docker-run.sh up        testbed を作成
#   testbed/docker-run.sh verify    動作確認
#   testbed/docker-run.sh down      testbed を削除
#   testbed/docker-run.sh shell     コンテナに入る
#   testbed/docker-run.sh exec ...  コンテナ内で任意のコマンドを実行
#   testbed/docker-run.sh stop      コンテナを削除（testbed も消える。この作業ツリーが作ったコンテナだけ）
set -euo pipefail
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
IMAGE=mapex-testbed:local
# コンテナの名前は、作業ツリーごとに分ける：リポジトリの下の worktree/<名前>（git worktree で作った作業ツリー）では
# mapex-testbed-<名前>、それ以外は mapex-testbed。
# MAPEX_TESTBED_NAME で変えられる。
case "$ROOT" in
*/worktree/*) DEFAULT_NAME=mapex-testbed-${ROOT##*/} ;;
*) DEFAULT_NAME=mapex-testbed ;;
esac
NAME=${MAPEX_TESTBED_NAME:-$DEFAULT_NAME}
# コンテナには、作った作業ツリーのパスを印（ラベル）として付ける。削除するのは、この作業ツリーが作った
# コンテナだけ（別の作業ツリーや別の利用者のコンテナを、名前の指定の間違いで消さないため）
LABEL=mapex.testbed.root
remove_own() {
    local owner
    docker inspect "$NAME" >/dev/null 2>&1 || return 0
    owner=$(docker inspect -f "{{ index .Config.Labels \"$LABEL\" }}" "$NAME" 2>/dev/null)
    if [ "$owner" != "$ROOT" ]; then
        echo "error: コンテナ $NAME は、この作業ツリーが作ったものではありません（作成元: ${owner:-不明}）。削除しません" >&2
        return 1
    fi
    docker rm -f "$NAME" >/dev/null
}

running() { [ "$(docker inspect -f '{{.State.Running}}' "$NAME" 2>/dev/null)" = true ]; }
need() { running || { echo "コンテナが起動していません: testbed/docker-run.sh start" >&2; exit 1; }; }

cmd=${1:-}; shift || true
case "$cmd" in
start)
    docker build -q -t "$IMAGE" "$ROOT/testbed" >/dev/null
    if running; then echo "起動済み: $NAME"; exit 0; fi
    remove_own
    docker run -d --name "$NAME" --label "$LABEL=$ROOT" --privileged --network none \
        -v "$ROOT":/work -v mapex-target:/target -w /work "$IMAGE" >/dev/null
    echo "起動: $NAME (kernel $(docker exec "$NAME" uname -r))"
    ;;
up|down|verify)
    need; docker exec "$NAME" "testbed/$cmd.sh" "$@" ;;
cargo)
    # crates.io からの取得があるので、testbed とは別のコンテナで実行する
    docker image inspect "$IMAGE" >/dev/null 2>&1 || docker build -q -t "$IMAGE" "$ROOT/testbed" >/dev/null
    docker run --rm -v "$ROOT":/work -v mapex-target:/target \
        -v mapex-cargo-registry:/opt/cargo/registry -w /work "$IMAGE" cargo "$@" ;;
shell)
    need; docker exec -it "$NAME" bash ;;
exec)
    need; docker exec "$NAME" "$@" ;;
stop)
    remove_own
    echo "削除: $NAME" ;;
*)
    sed -n '2,15p' "${BASH_SOURCE[0]}" | sed 's/^# \{0,1\}//'; exit 1 ;;
esac
