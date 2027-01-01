# testbed

netns と veth で作る MAP-E の検証環境。ホストのネットワーク設定は変更しない。

```
[mx-lan] --veth-- [mx-router] --veth-- [mx-ngn] --veth-- [mx-br] --veth-- [mx-inet]
192.168.1.10       CE                   IPv6 のみ         擬似BR            203.0.113.10
```

## 使い方

Linux（root）:

```sh
testbed/up.sh        # 作成
testbed/verify.sh    # 動作確認
testbed/down.sh      # 完全に削除
```

Mac（Docker Desktop）: 特権コンテナ（`--network none`）の中で同じスクリプトを実行する。Mac 側で sudo は不要。

```sh
testbed/docker-run.sh start    # イメージのビルドとコンテナの起動
testbed/docker-run.sh up
testbed/docker-run.sh verify
testbed/docker-run.sh down
testbed/docker-run.sh stop     # コンテナごと削除
testbed/docker-run.sh cargo build --release   # Rust のビルド（別の一時コンテナ）
testbed/docker-run.sh exec ip netns exec mx-router /target/release/mapex dummy --iface wan0
```

コンテナの名前は作業ツリーごとに分かれる（`worktree` というディレクトリの下に置いた作業ツリーでは `mapex-testbed-<ディレクトリ名>`、それ以外は `mapex-testbed`。`MAPEX_TESTBED_NAME` で変えられる）。`start`・`stop` が削除するのは、その作業ツリーが作ったコンテナだけで、ほかのコンテナは名前が同じでも削除しない。

## ファイル

| ファイル | 内容 |
|---|---|
| `env.sh` | 名前空間・IF 名・アドレス・MAP ルールの定義 |
| `lib/mapcalc.py` | MAP-E のパラメータ計算（参照実装） |
| `lib/gen-ce-nft.sh` | CE の nftables ルール（240 ポートの SNAT、MSS の書き換え） |
| `lib/gen-br-nft.sh` | 擬似BR の nftables ルール（ポート → CE の振り分け、上りの検査。擬似BR 自身が返す ICMP エラーも同じ計算で CE へ送る） |
| `phys-check.sh` | 物理ポートを使う構成で、NIC と XDP の関係を調べて表示する |
| `net-check.sh` | `mapex net`（通常経路とルーター自身宛ての通信の制限の設定）の確認。`MAPEX_NET=1` の構成で使う |
| `pd-check.sh` | プレフィックスの取得（DHCPv6-PD）の確認。`MAPEX_NET=1` の構成で使う。dhcpcd が要る。dhcpcd の設定は、実機に導入する `crates/mapex/systemd/dhcpcd.conf.in` から作る。試験用のサーバーは、実回線と同じく、vendor-class 付きの Solicit には応答しない設定で動かす |
| `svc-check.sh` | systemd の unit（`crates/mapex/systemd/`）のコマンドを、unit の順序で名前空間の中で実行する確認。`MAPEX_NET=1` の構成で使う。dhcpcd が要る |
| `v6-check.sh` | LAN 側へのネイティブ IPv6 の提供（設定 `[lan_ipv6]`）の確認。`MAPEX_NET=1` の構成で使う |
| `lan-check.sh` | LAN 側のサービス（dnsmasq：DHCP・DNS の中継・RA、chrony：時刻）の確認。`MAPEX_NET=1` の構成で使う。dnsmasq・chronyd・dhcpcd が要る |
| `seg-check.sh` | 複数の LAN の IF（2 つ目のセグメント）、セグメント間の転送とフィルター、静的経路（設定 `[[segments]]`・`[[routes]]`・`[[forward_rules]]`）の確認。`MAPEX_NET=1` の構成で使う。名前空間 `mx-seg` と veth を自分で作り、終了時に消す |
| `backup-check.sh` | 予備の回線への切り替え（設定 `[backup]`）の確認。`MAPEX_NET=1` の構成で使う。dhcpcd・dnsmasq が要る。名前空間 `mx-bk` と veth を自分で作り、終了時に消す |
| `mon-check.sh` | ログの転送（設定 `[syslog]`。rsyslog）と SNMP（設定 `[snmp]`。snmpd）の確認。`MAPEX_NET=1` の構成で使う。rsyslogd・snmpd・snmpget・logger が要る |
| `swapauto-check.sh` | 切り替えを実機だけで進めるスクリプト（`crates/mapex/systemd/mapex-swap.sh`）の確認。`MAPEX_NET=1` の構成で使う。「ケーブルを挿す・抜く」は相手の IF の UP・DOWN で行い、unit の起動・停止は `net up`・`mapex run`・`net down` の直接の実行に差し替える |
| `config-check.sh` | 設定の適用の CLI（`mapex config`）の確認。`MAPEX_NET=1` の構成で使う。validate・diff（検査のエラー、差分、秘密の値を出さないこと、影響の判定）と、適用（apply → confirm、時間切れで元に戻る、取り消し、途中の失敗、確認待ちのあいだの 2 回目の拒否、dnsmasq だけの変更で net・run を起動し直さないこと、再起動の後の復旧、データパスの切り替え、履歴、設定の断片だけの変更で unit を起動し直さないこと、ポート開放だけの変更で `mapex-run` に読み直させること（reload）、適用のプロセスが強制終了された場合の検出と片付け、新しい設定で mapex-net が起動に失敗した場合に元の設定で起動し直すこと、戻した後の管理画面の起動、適用の前に仕掛けたタイマーによる自動の戻し、標準出力に書けない場合、`--lock-paths`）。systemd が無いので、systemctl・systemd-run をスクリプトの中の差し替えに置き換える（`mapex config` の隠し引数 `--test-systemctl`・`--test-systemd-run` で渡す。unit の起動・停止は net up・mapex run。dnsmasq・snmpd・console は印だけ） |
| `pf-check.sh` | ポート開放（設定 `[[port_forwards]]`。静的 NAPT）の確認。`MAPEX_NET=1` の構成で使う。設定の検査と差分の影響（`impact.reload`）、外からの TCP・UDP が端末のサービスに届くこと、応答と、端末の同じ (IP, ポート) からの通信が同じ外側ポートから出ること、SIGHUP での読み直し（追加・削除。XDP を載せ直さず、ほかの通信が続くこと）、端末の MAC アドレスが未解決のあいだの破棄と解決、NAT 表が満杯のときも固定の slot が使われないこと、片付けの対象にならないこと、プレフィックスの変更、検証器の命令数の表示。あわせて、`mapex run` が通知するイベントの記録（使い回しの開始、割り当てできずに破棄、LAN のリンクダウンと復旧）の行を確認する |
| `swap-check.sh` | 入れ替えの構成（X540 だけ。管理用のポートのケーブルを抜いた状態）の確認。`MAPEX_NET=1` の構成で使う。dnsmasq・snmpd が要る |
| `tools/lanprobe.py` | DNS・NTP・DHCP の確認用（試験用の DNS サーバー、DNS・SNTP のクエリ、DHCPDISCOVER の送信）。`lan-check.sh` が使う |
| `tools/v6probe.py` | IPv6 の TCP・UDP の確認用のサーバーとクライアント。`v6-check.sh` が使う |
| `tools/fwd-ra-experiment.sh` | 調査用。`net.ipv6.conf.all.forwarding=1` が、RA でアドレスと既定の経路を得ている IF に与える影響を、専用の名前空間で確認する（testbed とは独立） |
| `tools/dhcp6pd.py` | 試験用の DHCPv6-PD サーバー（RA も送る）。`pd-check.sh` が mx-ngn で起動する |
| `tools/flows.py` | 多数のフローを同時に張る確認用ツール |
| `tools/inject.py` | IPv4-in-IPv6 のパケットを 1 個作って送るツール。内側は UDP・TCP（ACK・SYN・RST・FIN）・ICMP echo（reply・request）から選べる（`verify.sh --xdp` が使う） |
| `tools/natcheck.py` | NAT が割り当てた外側ポートを通信ごとに確認するツール。使い回しの詳細、同時の割り当て、片付けと割り当ての重なりの確認用（`verify.sh --xdp` が使う） |
| `tools/eim.py` | 1 つの UDP ソケットから複数の宛先へ送り、届いた応答の送信元を出力するツール（`verify.sh --xdp` が使う） |

## XDP を載せた確認（フェーズ4）

`verify.sh --xdp` は、`mapex run`（`lan_ingress` を `lan0`、`wan_ingress` を `wan0`）を動かした状態で通常経路と同じ項目を確認し、続けて XDP の確認を行う（合計 85 項目）。先に `cargo build --release` で `mapex` をビルドしておく。

```sh
testbed/docker-run.sh cargo build --release
testbed/docker-run.sh up
testbed/docker-run.sh verify --xdp
```

`--xdp` では、ポートセットの末尾の 1 ブロック（16 ポート）を通常経路（ip6tnl + nftables）に残し、XDP の NAT 表は残りの 224 ポートを使う。このため [6]・[7] のフロー数は 224 になる。

| 項目 | 内容 |
|---|---|
| [1]〜[9] | 通常経路と同じ確認。[7] では、表が埋まった分の破棄を `lan_drop_full_udp` で確認する |
| [10] | `lan_nat`・`wan_nat` が増え、`map0`（ip6tnl）の送受信パケット数が増えておらず、conntrack が 0 件であること。SYN+ACK の MSS の書き換え |
| [11] | 同じ内側の (IP, ポート) から 2 つの宛先へ送ると外側ポートが同じであること（EIM）。送っていない相手からのパケットが届くこと。`tools/inject.py` で mx-ngn から送り込んだパケットの破棄・PASS |
| [12] | ルーター自身の通信が、残したポートで通常経路を通ること |
| [13] | タイムアウト後に slot が空き、再利用されること。終了した TCP 接続が早めに片付くこと |
| [14] | 使い回し：224 ポートがすべて使用中でも、別の相手（宛先の IP・ポート）への通信が成立すること。同じ相手へは 224 本を超えると破棄して数えること。片付け後に再利用されること。UDP・TCP・ICMP echo |
| [15] | 使い回しの詳細。相手が返した ICMP エラー（port unreachable）が、配列の通信・使い回しの通信それぞれの端末のソケットに届くこと。使い回し中の外側ポート宛てのパケットの届け先（使い回しの通信の相手からはその通信の端末、一致しない相手・持ち主の最初の相手からは持ち主）。持ち主が別の相手へ送ると成立すること（外側ポートが同じになる場合と別になる場合）。持ち主がいない外側ポートでは、一致しない相手からのパケットを破棄して数えること |
| [15b] | TCP・ICMP echo の通信に対する ICMP エラーとフィルタリング。相手が返した host unreachable が、TCP の接続（connect が EHOSTUNREACH）と ping に届くこと。途中のルーター（擬似BR）が返した TTL 切れが ping に届くこと。Fragmentation Needed の往復：擬似BR の inet 側の MTU を 1400 にして、トンネルより先で返る Fragmentation Needed が端末に届くこと（ping、TCP の 300000 バイトの送信、DF 付きの UDP）。フィルタリング：TCP の割り当て済みのポート宛てに、送っていない相手から送り込んだ ACK は端末に届き、SYN は破棄すること。送っていない相手からの RST・FIN では割り当てが消えないこと。ping の外側の ID 宛ての echo reply は届き、echo request は破棄すること |
| [16] | 複数 CPU からの同時の割り当て。`lan0` の受信キューを CPU の数（最大 8）に増やして `mapex` を起動し直し、CPU ごとのプロセスから同時に通信を始める。すべて成立すること、同じ外側ポートを同じ相手との 2 つの通信に割り当てていないこと（相手側の記録で確認）、割り当てが重なっても破棄していないこと（`lan_drop_race` が増えない）。続けて、1 つのソケット（同じ内側の IP・ポート）から CPU ごとのプロセスが同時に 1 個ずつ送り、送り直しなしですべて届くことを、空きがある状態（外側ポートが 1 つになること）と空きが無い状態で確認する。最後に、使い回せる slot を 16 個前後に絞った状態で、CPU ごとのプロセスから別々の通信を同時に始め、すべて成立すること・やり直しが起きていること（`lan_race_retry` が 1 以上）・破棄と重複が無いことを確認する。割り当てを行った CPU の数と、やり直した回数（`lan_race_retry`）を表示する。最後に、片付けと割り当ての重なり：通信ごとに「1 個送って応答を待つ → タイムアウトの前後の時間だけ休む」を 16 秒繰り返し（配列の半分の数の通信と、配列の数を超える通信の 2 通り）、別の通信の応答が届かないこと、応答が無かった数が表が埋まって破棄した数と一致すること |
| [17] | `mapex` を止めると XDP が外れ、通常経路（ip6tnl）だけで通信できること |

`--xdp` のあいだだけ、次の設定を変える。どれも名前空間の中だけで、終了時に元へ戻す。

- mx-router の nftables を、SNAT が残した 1 ブロックだけを使うもの（`CE_KERNEL_BLOCKS=1 lib/gen-ce-nft.sh`）に入れ替える
- mx-lan と mx-inet の `eth0` で送信側のチェックサムのオフロードを切る（`ethtool -K eth0 tx off`）。veth では、送信側が計算を省略したパケットがそのまま XDP に届くため。実機の NIC では起きない
- mx-lan の `eth0` と mx-ngn の `to-ce` に `mapex dummy` を載せる。veth への XDP_REDIRECT は、受け取る側の veth にも XDP プログラムが必要なため
- [16] で、mx-router の `lan0` の受信キューと mx-lan の `eth0` の送信キューを増やす（`ethtool -L`）。veth の受信キューは既定で 1 本で、そのままでは `lan_ingress` が同時に 1 個の CPU でしか動かないため。XDP を載せた後で増やしたキューでは XDP が動かなかった（パケットが通常経路を通った）ので、`mapex` を止めてから増やし、起動し直す

rp_filter は変更しない（XDP が書き換えたパケットを通常経路へ渡すことが無くなったため、フェーズ3 の制約は無い）。

擬似BR は先頭以外の断片を破棄する（上りの検査 `bad_src` に数えられる）ので、断片化が要るパケットの往復はこの testbed では確認できない。

失敗した項目があるときは、出力（`verify.log`）、取得したパケット、失敗した時点の状態（`fail-state.txt`：IF の統計、近隣表、nftables のカウンターなど）を `/tmp/mapex-verify/<日時>-XXXX/` に残し、その場所を最後に表示する（`MAPEX_VERIFY_LOG_DIR` で変えられる。Docker ではコンテナの中）。失敗が無ければ残さない。

引数なしの `verify.sh` は従来どおり通常経路だけを確認する（24 項目）。`mapex` のバイナリの場所は `MAPEX_BIN` で変えられる。

作業ツリーごとに別のコンテナを使うときは `MAPEX_TESTBED_NAME=<名前> testbed/docker-run.sh ...` とする。

CE アドレスの形式の既定は `draft03`（実回線の形式）。`rfc7597` で確認するときは、`CE_ADDR_FORMAT=rfc7597` を `up.sh` と `verify.sh` の両方に付ける（Docker では `docker-run.sh` がコンテナを起動するときの環境変数を引き継がないので、`testbed/docker-run.sh exec env CE_ADDR_FORMAT=rfc7597 testbed/up.sh` のように指定する）。

## 物理ポートを使う構成（実機）

veth の一部を物理ポートに置き換えて、NIC のネイティブ XDP と XDP_REDIRECT を確認する。2 つの物理ポートを LAN ケーブルで直結しておく。既定は veth だけの構成のまま。

```sh
# 構成 W：router の WAN 側を物理ポートにする（<router 側の IF>:<mx-ngn 側の IF>）
sudo PHYS_WAN=enp1s0f0:enp1s0f1 testbed/up.sh
# 構成 L：router の LAN 側を物理ポートにする（<router 側の IF>:<mx-lan 側の IF>）
sudo PHYS_LAN=enp1s0f1:enp1s0f0 testbed/up.sh

sudo testbed/verify.sh          # 通常経路
sudo testbed/verify.sh --xdp    # XDP
sudo testbed/phys-check.sh      # NIC と XDP の関係を調べて表示する（合否の判定ではない）
sudo testbed/down.sh            # 物理ポートをホストへ戻す
```

- 物理ポートは名前空間に移して使う。IF 名は物理ポートの名前のまま（`lan0`・`wan0` などには変えない）。指定は `up.sh` が `/run/mapex-testbed.phys` に書き、`verify.sh`・`phys-check.sh`・`down.sh` はそこから読む（環境変数を付け直す必要は無い）
- `up.sh` は、ホストで UP になっている IF と、アドレスが付いている IF を移さない（使用中の IF を誤って指定した場合の保護）。管理用の IF は指定しない
- `down.sh` は、物理ポートの XDP を外し、DOWN にしてからホストへ戻す。`up.sh` が途中で失敗した場合も `down.sh` を呼ぶ。名前空間が消えた場合は、カーネルが物理ポートをホストへ戻す
- `verify.sh --xdp` は、物理ポートでは次の点が veth と違う
  - 端末側の物理ポートでは、チェックサムのオフロードを切らない（NIC が計算してから送る）
  - 物理ポートの相手側には `mapex dummy` を載せない
  - XDP を載せた・外した後は、リンクが上がって到達性が戻るまで待つ
  - [16] は、LAN 側が物理ポートのときは NIC の受信キュー（RSS）のままで確認する。UDP のポートを RSS のハッシュの対象に入れ、確認後に戻す
- `phys-check.sh` の内容：XDP を載せる・外すときにリンクが落ちる時間、REDIRECT の送り先に XDP プログラムが必要か、XDP を載せた後でキューの数を変えた場合、LRO を有効にした状態で XDP が載るか。物理ポートの XDP プログラムを外すのに `bpftool` を使う。変更した設定は終了時に戻す。`MAPEX_PHYS_SECTIONS="D"` のように項目を絞れる
- 2 ポートを直結した構成では、物理ポートから物理ポートへの REDIRECT は確認できない（片側は必ず veth になる）

## 二重の実行の防止と、作成者の記録

testbed は 1 台に 1 つだけ作れる（名前空間の名前と `/run/mapex-testbed.*` が共通）。複数の利用者（別々の clone）が同じ機械を使うときに互いの testbed を壊さないよう、すべてのスクリプト（`up.sh`・`down.sh`・`verify.sh`・`net-check.sh`・`pd-check.sh`・`svc-check.sh`・`v6-check.sh`・`lan-check.sh`・`seg-check.sh`・`backup-check.sh`・`mon-check.sh`・`swap-check.sh`・`phys-check.sh`・`bench/wan-load/measure.sh`）が最初に次を確認する。

- **実行中の印**（`/run/mapex-testbed.lock`）：ほかのスクリプトが実行中なら、何もせずにエラーで終わる。印は実行中のプロセスの pid と開始時刻で、プロセスが終われば無効になる（消し忘れで止まることは無い）
- **作成者の印**（`/run/mapex-testbed.owner`）：`up.sh` が書く。既定は clone のパス（`MAPEX_TESTBED_OWNER` で変えられる）。別の作成者の testbed に対しては、どのスクリプトも何もせずにエラーで終わる。`down.sh` も削除しない
  - 残ってしまった testbed（作成者の印が無いものを含む）を人が確認して消すときだけ、`MAPEX_TESTBED_FORCE_DOWN=1 testbed/down.sh` を使う
- 確認のスクリプト（`verify.sh`・`net-check.sh`・`pd-check.sh`・`svc-check.sh`・`v6-check.sh`・`lan-check.sh`・`seg-check.sh`・`backup-check.sh`・`mon-check.sh`・`swap-check.sh`）は、次の場合に失敗（終了コード 1）で終わる
  - 実行した項目数が期待（`verify.sh` 24、`--xdp` 85（`MAPEX_WAN_SPREAD` を付けると 90）、`net-check.sh` 49、`pd-check.sh` 47、`svc-check.sh` 21、`v6-check.sh` 41、`lan-check.sh` 77、`seg-check.sh` 49、`backup-check.sh` 39、`mon-check.sh` 24、`swap-check.sh` 33、`swapauto-check.sh` 25、`config-check.sh` 74、`pf-check.sh` 55）と違う。項目を増減したときは、スクリプトの期待する数も変える
  - testbed の名前空間が途中で消えた、作成者が途中で変わった
  - 最後まで実行されなかった

## mapex net で通常経路を設定する構成（フェーズ6a）

実機で使う起動の手順（設定ファイル → `mapex net up` → `mapex run --config`）を、testbed の中で確認する構成。

```sh
cargo build --release
sudo MAPEX_NET=1 testbed/up.sh      # PHYS_WAN・PHYS_LAN とも組み合わせられる
sudo testbed/verify.sh              # 通常経路だけ（[datapath] mode = "fallback"）
sudo testbed/verify.sh --xdp        # mapex net up（mode = "xdp"）＋ mapex run --config
sudo MAPEX_WAN_SPREAD=2,3 testbed/verify.sh --xdp   # WAN の受信を CPU 2・3 へ振り分けて同じ確認（90 項目）
sudo testbed/net-check.sh           # 設定を元に戻せること、失敗時の動作、通信の制限
sudo testbed/pd-check.sh            # プレフィックスの取得（DHCPv6-PD）。2〜3 分かかる
sudo testbed/svc-check.sh           # unit の起動・停止の順序、異常終了時の動作
sudo testbed/v6-check.sh            # LAN 側へのネイティブ IPv6 の提供（[lan_ipv6]）
sudo testbed/lan-check.sh           # LAN 側のサービス（DHCP・DNS の中継・RA・時刻）
sudo testbed/seg-check.sh           # 複数の LAN の IF、セグメント間のフィルター、静的経路
sudo testbed/backup-check.sh        # 予備の回線への切り替えと切り戻し。約 1 分かかる
sudo testbed/mon-check.sh           # ログの転送（rsyslog）と SNMP（snmpd）
sudo testbed/swap-check.sh          # 入れ替えの構成（管理用のポートのケーブルを抜いた状態）
sudo testbed/swapauto-check.sh      # 切り替えの自動化（mapex-swap.sh）
sudo testbed/down.sh
```

- 既定の構成との違い
  - router の通常経路（LAN のアドレス、CE アドレス、`ip6tnl`、経路、nftables）を `up.sh` が直接作らず、設定ファイル（`/run/mapex-testbed.toml`。`up.sh` が testbed の値で生成する）を書いて `mapex net up` に設定させる
  - 管理用の IF（router の `mgmt0`）と、その先の端末（名前空間 `mx-mgmt`、198.51.100.0/24）を作る
  - IPv4 の既定の経路は main の経路表に入れない（専用の経路表 100 と `ip rule` を使う。実機で、管理用のネットワーク向けの経路を変更しないため）
  - router の IPv6 の転送は有効にしない
- `verify.sh` は、構成に合わせて `mapex net down`・`mapex net up` で通常経路を切り替える。確認する項目は同じ（24 項目、`--xdp` は 85 項目）
- `net-check.sh`（49 項目。XDP を載せていない状態で、トンネルから LAN の端末宛てに始まる通信（BR のアドレスを送信元にした IPv4-in-IPv6 の UDP と TCP の SYN）が端末に届かず、`forward_tunnel_dropped` に数えられること、LAN から始まった UDP・TCP の戻りは通ることも見る。設定の IF がまだ無い場合に、現れるのを待つこと・現れなければ何も変更せずにエラーにすることも見る。途中で失敗した場合のほかに、`net up` の実行中に SIGTERM を送った場合に、元に戻してから失敗で終わること・その後に `net up` をやり直せることも見る）：`net down` で `net up` の前の状態に戻ること、二重の `net up` の拒否、`net plan` が何も変更しないこと、途中で失敗した場合に元に戻ること、XDP を載せていない状態で残したポートだけで通信できること、ルーター自身宛ての通信の制限（WAN 側・トンネル・管理用の IF・LAN 側）と転送の制限。終了時は `up.sh` の直後と同じ状態に戻す
- `MAPEX_WAN_SPREAD=<CPU,...>`（`verify.sh --xdp` だけ。既定の構成でも使える）：`mapex run` に `--wan-spread-cpus` を付けて、WAN の受信を cpumap で指定した CPU へ振り分ける。`--xdp` の 85 項目を振り分けありで実行し、5 項目を追加する（振り分けた状態での ping、受信キューの CPU が別の CPU へ渡していること、戻り方向の処理（`wan_nat`・`wan_nat_shared`）を数えた CPU が指定した CPU だけで、指定した CPU がすべて使われていること、ここまでにキューが満杯での破棄が無いこと（`wan_spread_drop_queue` が 0）、キューの長さを 1 にして起動し直して UDP を流すと破棄が起き、「渡した数 − `wan_spread_drop_queue` ＝ 渡した先で処理した数」が成り立つこと）。CPU は存在する番号で指定する
- `svc-check.sh`（21 項目）：systemd は使わない（ホストには何も導入しない）。unit のファイルから `ExecStart`・`ExecStop` のコマンドを取り出し、パスを testbed のものに置き換えて、net → run → dhcpcd の順に起動し、逆順に止める。確認するのは、unit の依存の指定、`mapex run` の起動の完了の通知、`mapex run` を SIGKILL で止めたときに XDP が外れて通常経路で通信が続くこと、起動し直すと状態ファイルのプレフィックスですぐに設定が入ること、dhcpcd を SIGKILL で止めても通信が続くこと、停止で起動の前の状態に戻ること。systemd 自身の動作（`Restart=`、起動回数の制限、`RuntimeDirectory=`）は対象外
- `pd-check.sh`（47 項目）：mx-ngn で試験用の DHCPv6-PD サーバー（`tools/dhcp6pd.py`）、router で dhcpcd を動かし、dhcpcd のフックから `mapex prefix hook` を実行する。確認するのは、プレフィックスが無い状態での起動、取得（状態ファイル、DHCPv6 で受け取った DNS サーバーの記録、通常経路、XDP での通信、dhcpcd が WAN の IF だけを扱うこと）、`ip rule` が外から消された場合に `mapex run` が入れ直すこと、同じプレフィックスでの更新（通信中の TCP が続く）、プレフィックスの変更（NAT 表を消し、XDP を載せたまま設定を更新する）、期限切れと再取得、dhcpcd が止まったまま期限が切れた場合、切り替えのあいだに BR へ届く送信元。終了時は `up.sh` の直後と同じ状態に戻す
  - dhcpcd が書くファイル（リース、pid、制御用ソケット）は、その実行だけのマウント（tmpfs）に置く。ホストの `/var/lib/dhcpcd` には書かない
  - 同じホストでほかの dhcpcd が動いている場合は実行しない（スクリプトが止まる）
  - 試験用のサーバーは、実際の網の動作の再現ではない（再送の制御、複数のクライアント、Reconfigure は扱わない）
- `v6-check.sh`（41 項目）：設定に `[lan_ipv6]`（`enabled = true`、`subnet_id = 1`）を足して `net up` をやり直し、確認する。RA を送るソフトウェアは未実装なので、LAN の端末のアドレスと既定の経路はスクリプトが手動で設定する。IPv6 のインターネットの代わりに、mx-inet に IPv6 アドレス（`2001:db8:f00d::10`）を持たせ、mx-br が IPv6 を転送する（`up.sh` が常に設定する。IPv4 の確認には影響しない）。確認するのは、`net plan`・`net up` の内容（IPv6 の転送、LAN の IF の /64、受け取ったプレフィックス全体への unreachable の経路、フィルターの集合）、XDP を載せた状態での端末から mx-inet への ping・TCP・UDP（送信元は端末のアドレスのまま。同時に IPv4 の MAP-E も XDP で通る）、WAN から LAN への新しい通信の破棄、LAN からの不正なパケット（送信元が LAN の /64 の外、IPv4-in-IPv6 を直接送る）の破棄、割り当てていない /64 宛てが上流と往復しないこと、プレフィックスの取得・更新・変更・解放での割り当ての変化、/64 を受け取った場合の警告、`net down` で `net up` の前の状態（IPv6 の転送の値を含む）に戻ること。`MAPEX_WAN_SPREAD=<CPU,...>` を付けると、振り分けを有効にして確認する（項目数は同じ）。終了時は `up.sh` の直後と同じ状態に戻す
- `seg-check.sh`（49 項目。`net plan` が管理用のネットワークとの重なりを表示することと、管理用の IF にアドレスが無いときの警告も見る。[5b] は、セグメントへ提供するサービス：`services = ["dns", "ntp"]` を足した設定で dnsmasq を動かし、セグメントから DNS（UDP・TCP の 53 番）と NTP（UDP 123。確認用の chronyd が、`net up` の置いた断片を読んで応答する。セグメントの機器と、静的経路の宛先の端末から応答があること、設定に無いネットワークの送信元には、経路があって ping が通る状態でも応答しないこと＝断片の `allow`。chronyd に AppArmor のプロファイルが有効な機械では、`lan-check.sh` と同じ `MAPEX_SVC_CHRONY_DIR`・`MAPEX_SVC_CHRONY_DRIFT` の指定が要る）に届くこと、DHCP には応答しないこと、ほかのポートは破棄のままであることを見る）：名前空間 `mx-seg`（別のルーターに当たる。/30 のアドレスと、その先のネットワーク 2 つのアドレスを持つ）と、router との間の veth（router 側は `lan1`）を作り、設定に `[[segments]]`・`[[routes]]`・`[[forward_rules]]` を足して `net up` をやり直す。確認するのは、既定の設定にはセグメントの規則が無いこと、`net up` の内容（アドレス、main とトンネルの経路表の経路、`ip rule`、nftables）、管理用の IF のサブネットと重なる静的経路を `net up` がエラーにして何も入れないこと、`lan_ingress` が 2 つの IF に載ること、先のネットワークの端末から XDP の NAT でインターネットへ出られること（家の LAN と同時に）、セグメント間で許可した通信だけが通り、ほかは破棄して数えること（`segment_dropped`）、セグメント間の通信を XDP が NAT しないこと、セグメントからのルーター自身宛ては ping だけ通ること（`segment_input_dropped`）、`xdp = false`（セグメントの通信は通常経路の残したポートで出る）、`internet = false`（インターネットへ出られない）、`net down` で元の状態に戻ること。終了時は `mx-seg` を消し、`up.sh` の直後と同じ状態に戻す（途中で止まって `mx-seg` が残った場合は、`down.sh` が消す）。物理ポートは使わない（増設するカードが無いため、2 つ目の IF は veth だけ）
- `backup-check.sh`（39 項目。監視を繰り返した後、監視の宛先への conntrack の ICMP の項目が 1 つであることも見る）：名前空間 `mx-bk`（予備の回線のルーターに当たる。dnsmasq の DHCP サーバーと masquerade。自分の配下のアドレス以外の送信元は破棄する）と、router との間の veth（router 側は `bk0`）、mx-inet との間の veth を作り、設定に `[backup]`（監視は 1 秒ごと、失敗 3 回で切り替え、成功 2 回で切り戻し）を足して `net up` をやり直す。dhcpcd は、実機に導入する設定（`crates/mapex/systemd/dhcpcd-backup.conf.in`）で動かす。主回線の断は、mx-ngn で転送を破棄して作る。相手（mx-inet）から見た送信元（主回線は共有 IPv4 アドレス、予備の回線は mx-bk のアドレス）で経路を見分ける。確認するのは、既定の設定には予備の回線の規則が無いこと、`net up` の内容、DHCP での取得（状態ファイル、予備の回線の経路表の既定の経路。main の経路表には既定の経路を入れない）、監視が成功しているあいだは切り替わらないこと、主回線の断での切り替え（`ip rule`、通常経路での転送、XDP は載ったままで転送は止まる、切り替えの前から続く通常経路の通信（IP オプション付きの ping）も通る、DNS の中継の上流の切り替え）、予備の回線の IF からの通信の制限、切り替わった状態で `mapex run` を起動し直しても予備の回線のままであること、主回線の復旧での切り戻し、予備の回線が既定の経路を受け取っていないときは切り替えないこと、`net down` で元の状態に戻ること。終了時は `mx-bk` を消し、`up.sh` の直後と同じ状態に戻す（途中で止まって `mx-bk` が残った場合は、`down.sh` が消す）。物理ポートは使わない
- 既知の制限：擬似BR は、上りの 2 個目以降の断片（ポートを読めない）を `bad_src` で破棄する。そのため、断片化される大きさの通信（例：`ping -s 2000`）は、通常経路だけの構成でも testbed では通らない（実回線の BR の動作は未確認）
- `swap-check.sh`（33 項目。[4] では、端末に、ルーターのアドレスに対する別の MAC アドレスを覚えさせ（`ip neigh replace … nud reachable`）、端末からは何も送らずに、`net up` と `mapex run` の gratuitous ARP で置き換わることを確認する。LAN 側が物理ポートの構成では、`net up` の時点でリンクが上がっていなければ「送れなかった」の表示を確認する。[3] では、管理用の IF の相手を mx-lan へ移し、LAN の端末の IF とブリッジにまとめて「管理用のポートを家の LAN と同じスイッチにつないだ状態」を作る。確認するのは、管理用の IF が家の LAN と同じサブネットで有効なら `net up` がエラーにして何も入れないこと、管理用の IF を無効にすると起動でき、管理用のアドレス宛ての SSH も LAN の IF 経由でつながること、管理用の IF が別のサブネットで有効なら `net up` が ARP の設定（`arp_ignore=1`・`arp_announce=2`）を入れ、ルーターの LAN 側のアドレスへの ARP に応答するのが LAN の IF だけになること、管理用の IF の制限で破棄される通信が無いこと、`net down` で ARP の設定が戻ること）：入れ替え用の設定の形（`[lan_ipv6]`・`[dhcp]`・`[dns]`（`use_for_router`）・`[ntp]`・`[syslog]`・`[snmp]`（待ち受けは LAN 側のアドレスだけ））で `net up` をやり直し、`mapex run` と、`mapex-dnsmasq`・`mapex-snmpd` の unit のコマンドを router の名前空間で実行する。「管理用のポートのケーブルを抜いた状態」は、管理用の IF の相手（mx-mgmt の側）を down にして作る。確認するのは、管理用の IF がリンクなし・既定の経路なしの状態（固定のアドレスが付いたままの場合と、アドレスも無い場合）で、`net up`・`mapex run`・dnsmasq・snmpd が動くこと、LAN の端末が XDP でインターネットへ出られること、家の LAN の側からルーターの SSH（TCP 22。確認用の待ち受け）に IPv4・IPv6 でつながること（XDP を載せた状態）、DNS の中継に届くこと、snmpd の待ち受けが LAN 側のアドレスだけであること、ルーター自身の通信がトンネルを通ること、WAN 側からの SSH を破棄すること、`net down` で設定の断片が消えること。chrony・rsyslog・systemd-resolved の断片は testbed 用の場所に置かせ、chronyd・rsyslogd は動かさない（`MAPEX_SVC_CHRONY_DIR`・`MAPEX_MON_RSYSLOG_DIR` は指定しない）。終了時は、管理用の IF を元に戻し、`up.sh` の直後と同じ状態に戻す
- `mon-check.sh`（24 項目。rsyslogd に AppArmor のプロファイルが有効な機械（実機）では、確認用の rsyslogd のファイル（設定、入力のソケット、`net up` が置く断片）の場所を、プロファイルが読み書きを許す場所にする：`MAPEX_MON_RSYSLOG_DIR=/var/spool/rsyslog/mapex-testbed` を付ける（スクリプトが作り、終了時に消す。付けないと、rsyslogd が設定を読めずに [3] の項目が失敗する）。snmpget などのクライアント（パッケージ `snmp`）を導入していない機械では、パッケージを展開した場所を `PATH` で渡す：`sudo env PATH=<展開した場所>/usr/bin:/usr/sbin:/usr/bin:/sbin:/bin MAPEX_NET=1 … testbed/mon-check.sh`。クライアントが無ければ、何もせずに終わる）：設定に `[syslog]`（送り先は LAN の端末）と `[snmp]`（読み出し元は LAN の端末と管理用の側の端末）を足す。ホストの `/etc/rsyslog.d`・`/etc/snmp` と、ホストの `rsyslog.service`・`snmpd.service` は変更しない。ログの転送：`net up` に断片を testbed 用の場所（`/run/mapex-testbed-mon`）へ置かせ（サービスを起動し直すコマンドは空）、その断片を読む確認用の rsyslogd（入力は専用のソケットだけ）を router の名前空間で動かす。SNMP：unit（`mapex-snmpd.service`）の `ExecCondition`・`ExecStartPre`・`ExecStart` のコマンドを、パスだけ testbed 用に置き換えて router の名前空間で実行する（mapex が生成した設定だけを読む）。確認するのは、既定の設定には断片も SNMP の規則も無いこと、rsyslog の断片の内容、`net up` が SNMP の設定を置かず表示に community が出ないこと、notice 以上の記録だけが送り先に届くこと、`mapex run` の記録が優先度の印で分かれること（起動の行は notice で転送され、計算したパラメータの行は info で転送されない。testbed には journald が無いので、印を読んで同じ優先度で rsyslogd に渡す）、`[snmp]` が無ければ unit が起動しないことと `allow_from` の無い設定が誤りになること、生成した設定（権限 600）、`svc plan` が community を伏せること、待ち受けが設定したアドレスだけ（ループバックも無い）で専用のユーザーで動くこと、設定した読み出し元（LAN 側・管理用の側）から設定した community で読めること、違う community とパッケージの既定の `public` に応答しないこと、読み出し元に無いアドレスからは community が合っていても応答しないこと、アドレスの表（IP-MIB）を読めないこと、WAN 側からのクエリを破棄すること、`net down` で断片が消えて元の状態に戻ること。**snmpd が入っていない機械（実機。2026-12-28 時点）では実行できない**。AppArmor のプロファイルが rsyslogd に有効な機械では、確認用の rsyslogd が testbed 用の場所の設定を読めない可能性がある（未確認）
- `lan-check.sh`（77 項目。DNS リバインディングの対策（上流がプライベートアドレスを答えた名前は返さない、127.0.0.1 の応答は通す、`[dns] rebind_ok` のドメインは通す、DHCP で受け取った LAN の端末の名前は答える）と、chrony の断片の `allow`（家の LAN・セグメント・静的経路の宛先だけ。nftables の input の規則を一時的に外しても、管理用の側には応答しない）も見る。testbed の上流はドキュメント用のアドレスを答え、dnsmasq はそれもプライベートとして扱うので、設定の `[dns] rebind_ok` に確認用の名前のドメインを入れている。`[dns] use_for_router` で `net up` が systemd-resolved の設定の断片を testbed 用の場所に置き、`net down` で消えることを見る（読み直しのコマンドは空にする。ホストの systemd-resolved は変更しない）。最後の節では、確認用の dummy の IF をセグメントにして `services = ["ntp"]` を足し、chrony の断片が待ち受けの IF を固定しない状態の chronyd で、家の LAN からは応答があり、WAN 側・管理用の側からは応答が無いことを見る。dnsmasq をプレフィックスより先に起動し、取得の前（DHCP は配る、DNS は拒否をすぐ返す、RA は出ない）と取得の後を見る。ループバックの 53 番に systemd-resolved に当たる待ち受けを置いた状態で、dnsmasq の待ち受けが LAN の IF のアドレスだけであることも見る）：設定に `[lan_ipv6]`（`ra = true`）・`[dhcp]`・`[dns]`・`[ntp]`・`[services]`（ファイルの場所を `/run/mapex-testbed-svc` にする）を足して `net up` をやり直し、unit（`mapex-dnsmasq`）の `ExecCondition`・`ExecStartPre`・`ExecStart` のコマンドを router の名前空間で実行する（systemd は使わない）。時刻は、`net up` に chrony の設定の断片を testbed 用の場所へ置かせ（`[services] chrony_fragment`。起動し直すコマンドは空にする）、その断片を読む確認用の chronyd を router の名前空間で動かす（`-x` を付け、時計を変更させない。ホストの `chrony.service` と `/etc/chrony` は変更しない）。chronyd に AppArmor のプロファイルが有効な機械（実機）では、chronyd のファイルの場所をプロファイルが許す場所にする（`MAPEX_SVC_CHRONY_DIR=/run/chrony MAPEX_SVC_CHRONY_DRIFT=/var/lib/chrony/mapex-testbed.drift` を付ける。ホストの chrony が使っている `/run/chrony` に `mapex-testbed*` のファイルを置き、終了時に消す。付けないと、chronyd の項目が失敗する。**この指定での実行は、ホストの chrony のディレクトリにファイルを置くので、その機械の管理者の了解を得てから行う**）。LAN の端末（mx-lan）は、固定のアドレスを外して dhcpcd で DHCP と RA を受け取る（`resolv.conf` は変更させない）。上流の DNS は、mx-inet と mx-br で動かす試験用のサーバー（`tools/lanprobe.py`）で、`mapex prefix set --dns` で渡す。確認するのは、既定の設定ではサービスが無効であること、設定の生成、端末が DHCP で受け取る内容（アドレス、既定の経路、DNS、NTP、ドメイン名、リース時間）と RA で受け取る内容（/64 のアドレス、既定の経路、RDNSS）、DNS の待ち受けが LAN の IF のアドレスだけであること、IPv4・IPv6 の両方での名前解決と通信（IPv4 は XDP で転送）、上流へのクエリの送信元が CE アドレスであること、LAN 側からの NTP の応答と、NTP の待ち受けが LAN の IF に限られること、WAN 側・管理用の側から DNS・NTP・DHCP に届かないこと、プレフィックスの変更（RA が新しい /64 を通知し、古い /64 は非推奨になる。DNS の上流が切り替わる。dnsmasq は起動し直さない）と解放、`net down` で chrony の断片が消えること。終了時は `up.sh` の直後と同じ状態に戻す
- ほかの確認のスクリプトを `[lan_ipv6]` を有効にした設定で実行するには、環境変数 `NET_LAN6=1` を付ける（`up.sh` にも同じ変数を付ける）。この場合、`pd-check.sh` の「dhcpcd は WAN の IF だけを扱う」の項目は、LAN の IF に増えるのが、フックが割り当てた /64 のアドレスとその経路だけであることを確認する

## 対象外

断片化されたパケット、ヘアピン（同じ IPv4 を共有する CE どうしの通信）、ネイティブ IPv6 の転送。
