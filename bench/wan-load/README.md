# WAN 側の受信に負荷をかける簡易な計測

`measure.sh`：構成 W（`PHYS_WAN`）の testbed で、mx-ngn の物理ポートから BR → CE のパケットを送り、CPU ごとの使用率、NIC の取りこぼし、`mapex` が処理した数を表示する。

- `bench/experiments/wanload.patch` を適用してビルドした `mapex` が要る（送信ツール `mapex wanload`、破棄用の `mapex dummy --drop`）
- 使い方と環境変数は、スクリプトの先頭のコメントを参照

```sh
git apply bench/experiments/wanload.patch && cargo build --release
sudo PHYS_WAN=<router 側の IF>:<ngn 側の IF> testbed/up.sh
sudo bench/wan-load/measure.sh 0,1,2 8                          # 振り分けなし
sudo bench/wan-load/measure.sh 0,1,2 8 --wan-spread-cpus 3,4    # cpumap で振り分け
sudo testbed/down.sh
```

送信ツール・mapex が 1 台の中で動き、LAN 側は veth（届いたパケットは XDP で破棄）なので、結果は参考値（性能の主張には使わない）。
送信ツールの CPU、受信キューの CPU、振り分け先の CPU が重ならないように指定する（受信キューの CPU は出力の `wan_nat` の CPU で分かる）。
フェーズ5 の計測（別の PC から TRex・pktgen）の代わりにはならない。
