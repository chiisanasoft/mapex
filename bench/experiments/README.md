# 実験用のコード

本体（`crates/`）には入れていない、計測のための変更。

## wanload.patch（WAN 側の受信に負荷をかける計測用のツール）

`bench/wan-load/measure.sh` が使う 2 つを、本体に追加するパッチ。

- `mapex wanload`：フレーム（IPv4、または IPv4-in-IPv6。UDP）を、UDP の送信元ポートと宛先ポートを変えながら IF から送る（`--ports` のファイルの値は「送信元ポート × 65536 + 宛先ポート」、`--offset` は書き換える位置で、IPv4 は 34、IPv4-in-IPv6 は 74）。`bench/fwd/` と `bench/wan-load/` が使う。XDP プログラム `wanload_gen` を `BPF_PROG_TEST_RUN`（`BPF_F_TEST_XDP_LIVE_FRAMES`、カーネル 5.18 以降）で繰り返し実行する。送る IF に XDP プログラムが載っていること
- `mapex dummy --drop`：届いたパケットをすべて破棄する（端末側の受信処理を計測から除く）

```sh
git apply bench/experiments/wanload.patch     # 外すときは git apply -R
cargo build --release
```

パッチは本体の変更に合わせて作り直す（適用できることは `git apply --check bench/experiments/wanload.patch` で確認できる）。

## 経緯

以前の `wan-cpumap.patch` には、WAN の受信を cpumap で別の CPU へ振り分ける試作も入っていた。振り分けは本体に実装した
（`mapex run --wan-spread-cpus`、設定ファイルの `[datapath] wan_spread_cpus`。指定したときだけ有効）ので、パッチには計測用のツールだけを残した。
