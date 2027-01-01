# 実機に適用する手順

状態（2026-12-27）：

- **実機のホストに導入済み**：実行ファイル（`/usr/local/bin/mapex`）、設定（`/etc/mapex/`。`mapex.toml` は実回線の値）、unit 3 つ（`/etc/systemd/system/`）、状態を採取するスクリプト（§9）。2026-12-31 に、unit 4 個（`mapex-net`・`mapex-run`・`mapex-dhcpcd@`・`mapex-dnsmasq`）の自動起動を有効にした（下の 2 回目の試験接続の項目）
- X540 の 2 ポートを直結したまま、ホストで unit を手動で起動して動作を確認し、停止した（§6）
- **実回線での試験接続に成功した**（2026-12-27。§6）。実機を実回線に一時的につなぎ、unit を手動で起動して、プレフィックスの取得と端末からの通信を確認した。試験の後は停止し、ONU を現ルーターに戻した。停止後のホストは起動前と同じだった
- **2 回目の試験接続に成功し、実機が家の LAN のルーターとして動いている**（2026-12-31。§10.7）。X540 だけの構成である。同じ日に、netplan の変更（§10.1）と、unit 4 個の自動起動の有効化を行った。unit を有効にした状態での再起動も 1 回確認した（§6）。管理画面（§8。読み取り・診断・ログインと、設定の変更）も導入した。管理用のケーブルを抜くことは未実施である

この文書は、実機（[mapex.md §6](mapex.md)）で `mapex net up`・`mapex run`・dhcpcd を実行する手順と、元に戻す方法をまとめる。常駐させるための systemd の unit は §6 と [crates/mapex/systemd/README.md](../crates/mapex/systemd/README.md) を参照。現ルーターとの入れ替えの手順は §10、設定の変更（`mapex config`）と管理画面は §8 にある。

環境固有の値と契約者固有の値は、この文書にもリポジトリにも書かない（[mapex.md §8](mapex.md)）。

## 1. 使うコマンド

| コマンド | 内容 |
|---|---|
| `mapex net plan --config <path>` | `net up` が実行する内容を表示する。何も変更しない |
| `mapex net up --config <path>` | 通常経路（`ip6tnl` + nftables）、ルーター自身宛ての通信の制限、経路、NIC の設定を入れる。1 回だけ実行する。設定の IF が現れるのを待ってから始める（既定 30 秒。`--iface-wait <秒>`。§6 の「失敗時の動作」） |
| `mapex run --config <path>` | lan_ingress と wan_ingress を載せ、NAT 表の片付けを続ける（常駐） |
| `mapex net down` | `net up` の変更を元に戻す |
| `dhcpcd`（WAN の IF だけ） | DHCPv6-PD でプレフィックスを取得し、フックで `mapex prefix hook` を実行する |
| `mapex prefix hook --config <path>` | dhcpcd のフックから実行する。受け取ったプレフィックスを状態ファイルに書き、通常経路のプレフィックスで決まる設定を作り直す |
| `mapex prefix show` | 状態ファイルの内容、残りの秒数、計算したパラメータを表示する |
| `mapex prefix set <プレフィックス> [--valid-secs <秒>]`・`mapex prefix clear` | 手動で設定する・消す |
| `mapex config validate`・`diff`・`apply`・`confirm`・`rollback`・`status`・`history` | 動いているルーターの設定ファイルを、検査・差分の確認・適用・確定の手順で変更する（§8 の「設定の変更」） |
| `mapex serve` | 管理画面（§8 の「管理画面」） |
| `mapex port-forwards --config <path>` | ポート開放の状態を表示する（§8 の「ポート開放」） |

- `mapex net`・`mapex run`・`mapex prefix` は同じ設定ファイルを読む。XDP が使うポートと通常経路が使うポートは、同じ設定から決まる
- 起動の順序は `net up` → `run` → dhcpcd。停止は逆順（dhcpcd を止める → `run` を止める → `net down`）
- `net up` と `net down` は、`ip`・`nft`・`sysctl`・`ethtool` のコマンドを実行する

## 2. 設定ファイル

- 場所：`/etc/mapex/mapex.toml`（リポジトリの外。root、権限 600）
- 形式の例：[config/mapex.example.toml](../config/mapex.example.toml)
- 書く内容：`[interfaces]`、`[roles]`、`[map]`（実回線の値と、受け取ったプレフィックス）、`[lan] address`、`[datapath]`
- `[map]` の実回線の値（MAP ルール、BR のアドレス、プレフィックス）は契約者固有である。このファイルにだけ書き、リポジトリには置かない
- プレフィックスは DHCPv6-PD で取得する（§4）。この場合、`[map] prefix` は書かない。状態ファイルの場所は `[map] prefix_state`（既定は `/run/mapex/prefix`）
- `[map] prefix` で固定で指定することもできる（dhcpcd を使わない確認用）。固定で指定した場合、状態ファイルは読まれない
- MAP ルールは設定ファイルに書く（DHCPv6 で受け取っているかは未確定のため）
- MAP ルールの候補が 2 通りあり、入れ子の形（違いがルール IPv6 プレフィックスの長さだけで、短いほうが長いほうを含む）の場合は、**ルール IPv6 プレフィックスが長いほうを 1 つだけ書く**。設定ファイルが受け付けるルールは 1 つである。理由は次の 3 点
  - 長いほうのルールの中のプレフィックスでは、どちらのルールで計算しても、IPv4 アドレス・PSID・CE アドレス・ポートが同じになる
  - 長いほうだけを書くと、その外のプレフィックスを受け取った場合はエラーで止まる（転送しない）。短いほうを書くと、外のプレフィックスでも計算するが、実際のルールが長いほうだった場合は、誤った IPv4 アドレス・ポートで送信する。区別できないあいだは、止まるほうが安全である
  - 両方を並べて最長一致で選んだ場合の結果は、短いほうだけを書いた場合と同じで、両方を書く利点は無い
  - この書き方が成り立つのは、候補が入れ子の形の場合だけである。学習用の値でのテスト（`crates/mapex-core/tests/compute.rs` の `nested_rule_candidates`）で確認した。実回線の候補の値は、実機の非公開ファイルにある
- 家の LAN 以外の LAN 側のセグメント、静的経路、セグメント間の転送の規則は、`[[segments]]`・`[[routes]]`・`[[forward_rules]]` に書く（§8 の「家の LAN 以外のセグメント」）。`[roles] lan` に書けるのは、家の LAN の 1 ポートだけである
- ログの転送と SNMP を使う場合は、`[syslog]`・`[snmp]` を書く（既定は無効。§8 の「ログの転送と SNMP」）
- 予備の回線への切り替えを使う場合は、`[backup]` を書く（既定は無効。§8 の「予備の回線への切り替え」）
- LAN 側へのネイティブ IPv6 を使う場合は、`[lan_ipv6]` を書く（既定は無効。§8 の「LAN 側へのネイティブ IPv6」）
- 知らないセクション・キーはエラーになる。エラーにはキー名が表示される

## 3. 事前に決めること・確認すること

| 項目 | 内容 | 状態 |
|---|---|---|
| WAN の IF の IPv6 の既定の経路 | dhcpcd が WAN の RA を受けて入れる（dhcpcd の設定の `ipv6rs`。カーネルの `accept_ra` は使わない）。testbed と実回線の試験接続で確認した。dhcpcd を使わず、プレフィックスを固定で指定する場合は、別に入れる必要がある | 確認済み |
| 管理用のネットワークの既定の経路 | 残すかどうか。残す場合、ルーター自身の通信は管理用のネットワークから出る。消す場合は MAP-E の経路から出る | 未決 |
| 再起動後の動作 | `net up` の設定と状態ファイルは、再起動で消える（永続化していない）。systemd の unit（§6）が起動時に設定し直す | unit は実機に導入済み（無効）。無効のままの再起動は実施した（2026-12-27。mapex は自動起動せず、SSH でつながった）。unit を有効にした状態での再起動は、2026-12-31 に 1 回確認した（§6） |
| WAN の IF の管理 | WAN の IF を systemd-networkd（netplan）の管理に入れないこと。入れると、RA と DHCPv6 を二重に処理する | 実機の設定で未確認 |
| dhcpcd | 実機に導入済み（`dhcpcd-base`）。追加のパッケージは要らない。実回線では、vendor-class を送らない設定が必要（§4） | 試験接続で確認済み |
| LAN 側の端末向けの DHCP・DNS・RA・時刻 | dnsmasq と chrony を、mapex の設定から動かす（§8 の「LAN 側のサービス」）。既定は無効。必要なパッケージは `dnsmasq-base` と `chrony`（`dnsmasq` のパッケージは、導入時にポート 53 を使うので入れない） | パッケージと `mapex-dnsmasq` の unit は実機に導入済み。2026-12-31 の試験接続で、実機のホストで動いた（同じ日に自動起動を有効にした） |
| IOMMU | カーネルの起動オプションに `iommu.passthrough=1` か `intel_iommu=off` を入れること。既定（IOMMU 有効）のままでは、送信のたびの IOMMU の処理で、転送が約 4 分の 1 の速さになる（計測値は [bench/fwd/README.md](../bench/fwd/README.md)）。手順は同じ文書の「IOMMU を無効にする手順」（`iommu.passthrough=1` の場合の起動オプションと確認の方法も書いてある）。どちらの設定でも、1 個の CPU の値は同じだった。変更には再起動が要る | 実機は現在 `iommu.passthrough=1`。本番での設定は、この値を第一候補にして、入れ替えの手順を作るときに決める |
| LRO | WAN・LAN の IF で off であること（on にすると XDP は載らない）。`net up` と `mapex run` は on の場合に警告を出すが、変更しない | 既定は off |
| リンクが落ちる時間 | `mapex run` の起動・停止のたびに、WAN と LAN のリンクが約 4.5 秒落ちる（[mapex.md §6](mapex.md)）。ONU（10G）をつないだ WAN 側では、XDP を載せた後のリンクの復帰に約 9 秒かかった。スイッチでの再リンクの時間は未確認 | ONU は確認済み。スイッチは未確認 |
| 現ルーターとの入れ替え | 配線と、現ルーターを外す時期 | 未決（この文書の対象外） |

## 4. dhcpcd の設定とフック

状態：testbed（`pd-check.sh`・`svc-check.sh`）で確認した形である。実回線の試験接続（2026-12-27）では、vendor-class を送らない設定で取得できた。下の例は、ひな形と同じ内容（コメントを除く）である。設定のひな形（`dhcpcd.conf.in`）とフック（`dhcpcd-hook`）は `crates/mapex/systemd/` にあり、導入先は `/etc/mapex/dhcpcd.conf` と `/etc/mapex/dhcpcd-hook` である。

dhcpcd の設定（IF 名は実機の WAN の IF に置き換える）:

```
allowinterfaces <WAN の IF>
ipv6only
duid ll
noipv6rs
nohook resolv.conf, hostname
script <フックのパス>
define6 20 norequest flag reconfigure_accept
option dhcp6_reconfigure_accept
vendorclassid
option dhcp6_name_servers
interface <WAN の IF>
  ipv6rs
  ia_pd 1 -
```

| 設定 | 意味 |
|---|---|
| `allowinterfaces` | 対象を WAN の IF だけにする。起動時の引数でも WAN の IF だけを指定する。管理用の IF と LAN の IF は扱わない |
| `duid ll` | DUID を WAN の IF の MAC アドレスから作る（DUID-LL）。保存したファイルに依存しない |
| `ia_pd 1 -` | プレフィックスの委任だけを要求する。配下の IF へのアドレスの割り当てはしない。アドレスの割り当て（IA_NA）は要求しない |
| `ipv6rs` | WAN の RA を dhcpcd が受けて、IPv6 の既定の経路を入れる |
| `script` | フックのスクリプト。下の 1 行を実行する |
| `define6 20 …`・`option dhcp6_reconfigure_accept` | reconfigure-accept（オプション 20）を送る（dhcpcd は既定では送らない。現ルーターは送っていた）。`define6` の `norequest` は、option-request にこのオプションの番号を入れないための指定。実回線でも、付けたままで取得できた |
| `vendorclassid`（値なし） | vendor-class（オプション 16）を送らない。**実回線では必要である**。dhcpcd は既定で送り、送るとサーバーは Solicit に応答しない |

- `option dhcp6_name_servers`：DNS サーバー（オプション 23）を要求する。フックは、受け取った値をプレフィックスの状態ファイルに記録する（`mapex prefix show` で表示）。記録した値は、DNS の中継の上流に使う（§8 の「LAN 側のサービス」）。`resolv.conf` は変更しない
- option-request は、dhcpcd の既定（82・83）に 23 を加えたものになる。実回線の試験接続で内容を変えて確認した範囲では、サーバーの応答には関係しなかった。23 を加えた内容でも、実回線でプレフィックスを取得でき、DNS サーバーも受け取れた（2026-12-31 の試験接続）
- testbed の試験用のサーバーも、vendor-class 付きのメッセージに応答しない設定で確認する


フックのスクリプト:

```sh
#!/bin/sh
exec mapex prefix hook --config /etc/mapex/mapex.toml
```

起動（フォアグラウンド。常駐は systemd の unit で行う。§6）:

```sh
sudo dhcpcd -B -f <dhcpcd の設定ファイル> <WAN の IF>
```

- `mapex prefix hook` は、dhcpcd が渡す環境変数を読む。取得・更新・再取得（`BOUND6`・`RENEW6`・`REBIND6`・`REBOOT6`）では、有効期間が 0 でない最初のプレフィックスを設定する。期限切れ・解放（`EXPIRE6`・`RELEASE6`）では消す。それ以外では何もしない
- 状態ファイル（既定は `/run/mapex/prefix`）の権限は 600。`/run/mapex`（権限 700）は `mapex-net.service` が作る。手動で実行する場合は、`mapex` が状態ファイルを書くときに作る
- `mapex run`・`mapex prefix` は、設定・更新のたびに、共有 IPv4 アドレス・PSID・ポート数・CE アドレス・BR アドレスを標準出力に出す。実機では、契約者固有の値が journal に入る

## 5. 手順

管理用の IF（`mgmt0`）から SSH でつないだ状態で行う。

1. 設定ファイルを `/etc/mapex/mapex.toml` に置く（§2）。dhcpcd の設定とフックを置く（§4）
2. 内容を確認する（何も変更しない）

   ```sh
   sudo mapex net plan --config /etc/mapex/mapex.toml
   ```

3. 設定を入れる。途中で失敗した場合は、そこまでの変更が自動で元に戻る。プレフィックスが無い状態では、プレフィックスによらない設定（通信の制限、NIC の確認、IF、LAN のアドレス）だけが入る

   ```sh
   sudo mapex net up --config /etc/mapex/mapex.toml
   ```

4. SSH の新しい接続ができることを、別の端末から確認する。できない場合は、つないだままの接続で `sudo mapex net down` を実行する
5. XDP を載せる。最初は手動で実行する。このとき WAN と LAN のリンクが落ちる（直結で約 4.5 秒。ONU をつないだ WAN 側は約 9 秒）。プレフィックスが無いあいだ、`mapex run` は設定を入れずに待つ

   ```sh
   sudo mapex run --config /etc/mapex/mapex.toml
   ```

6. dhcpcd を起動する（§4）。プレフィックスを取得すると、フックが通常経路のプレフィックスで決まる設定（CE アドレス、`ip6tnl`、経路、`ip rule`、SNAT）を入れ、`mapex run` が片付けの周期（既定 1 秒）のうちに XDP の設定を入れる
7. プレフィックスと状態を確認する

   ```sh
   sudo mapex prefix show --config /etc/mapex/mapex.toml
   sudo mapex stats
   ```

dhcpcd は `mapex run` の後に起動する。XDP を載せるときのリンク断が、DHCPv6 のやり取りに重ならないようにするためである。systemd の unit（§6）も同じ順序である。

手動での動作を確認した後、常駐は systemd の unit で行う（§6）。

## 6. systemd の unit での常駐

unit のファイル、導入の手順、元に戻す手順は [crates/mapex/systemd/README.md](../crates/mapex/systemd/README.md) にある。**実機のホストに導入済みである**。2026-12-31 に、`mapex-net`・`mapex-run`・`mapex-dhcpcd@`・`mapex-dnsmasq` の自動起動を有効にした（unit を有効にした状態での再起動は未確認）。2026-12-30 に、実機の実行ファイル・unit（`mapex-net`・`mapex-run`・`mapex-dhcpcd@`・`mapex-dnsmasq`・`mapex-snmpd`）・dhcpcd の設定とフックを、main の版に更新した。手動で設定した状態が残っている場合は、先に `mapex run` と dhcpcd を止めて `mapex net down` を実行する。

| unit | 内容 |
|---|---|
| `mapex-net.service` | 起動で `mapex net up`、停止で `mapex net down`。`/run/mapex`（権限 700）を作る |
| `mapex-run.service` | `mapex run`（XDP）。`[datapath] mode = "xdp"` のときだけ有効にする |
| `mapex-dhcpcd@<WAN の IF>.service` | WAN の IF だけを対象にした dhcpcd。`[map] prefix` でプレフィックスを固定している場合は有効にしない |
| `mapex-dnsmasq.service` | LAN 側のサービス（DHCP・DNS の中継・RA）。`[dhcp]`・`[dns]`・`[lan_ipv6] ra` のどれも有効でなければ起動しない。実機に導入済み（2026-12-30。無効・停止） |
| `mapex-dhcpcd-backup@<予備の回線の IF>.service` | 予備の回線の IF の dhcpcd（IPv4 だけ）。`[backup]` を使わない場合は有効にしない。実機には未導入 |
| `mapex-snmpd.service` | SNMP。`[snmp]` が有効でなければ起動しない。実機に導入済み（2026-12-30。無効・停止） |
| `mapex-console.service` | 管理画面（`mapex serve`）。`[console]` が有効でなければ起動しない。実機に導入済み（2026-12-31。有効）。§8 の「管理画面」 |

- unit を有効にしたときの全体の起動の順序は、[crates/mapex/systemd/README.md](../crates/mapex/systemd/README.md) の「入れ替えの準備」の「起動の順序」にある。`mapex-dnsmasq` は `mapex-net` と `mapex-run` の後に起動する（`mapex-run` とは順序だけ。XDP を載せるときの LAN のリンク断のあいだに、DHCP の応答が失われないようにするため）。systemd が実際に解決する順序は未確認
- 再起動してからプレフィックスを取得するまでの LAN 側の動作（DHCP は配る、DNS の中継は拒否をすぐに返す、RA は出ない、IPv4 の転送はできない）は、同じ README の「再起動してからプレフィックスを取得するまでの LAN 側の動作」にある（testbed の `lan-check.sh` で確認）
- ルーター自身の名前解決は、`[dns] use_for_router`（既定は無効）で、自分の DNS の中継を使う形にできる（§8 の「LAN 側のサービス」。2026-12-31 の試験接続で、実機の systemd-resolved で断片が働くことを確認した）

### 起動と停止の順序

- 起動：`mapex-net` → `mapex-run`（XDP を載せ終えたら、起動の完了を通知する）→ `mapex-dhcpcd@`
- `mapex-dhcpcd@` を `mapex-run` の後にする理由：XDP を載せるときのリンク断（ixgbe で約 4.5 秒）が、DHCPv6 のやり取りに重ならないようにするため。順序だけの指定で、`mapex-run` が無効・失敗でも `mapex-dhcpcd@` は起動する
- 停止：逆順。`mapex-net` を止める・再起動すると、`mapex-run` と `mapex-dhcpcd@` も止まる・再起動する
- 管理用の IF（systemd-networkd の管理）には依存せず、設定も変更しない
- 導入の手順は、動作を確認してから有効（`systemctl enable`）にする順にしてある。有効にしていなければ、再起動で導入前の状態に戻る（mapex は何も起動しない）

### 異常終了時の動作

| 起きたこと | 動作 |
|---|---|
| `mapex net up` の失敗（IF が無い、設定の誤り、同じ名前の nftables のテーブルがある） | `net up` 自身がそこまでの変更を元に戻す。unit は自動では起動し直さない（2026-12-31 に `Restart=on-failure` を外した）。`mapex-run`・`mapex-dhcpcd@` は起動しない。原因を直してから `systemctl start` する |
| 起動時に、NIC のデバイスが現れる前に `mapex-net` が実行された | `net up` が、設定の IF（WAN・家の LAN・セグメント・予備の回線・管理用）が現れるのを待ってから始める（2026-12-31 の追加。既定 30 秒。`net up --iface-wait <秒>`）。必須の IF（管理用以外）が現れなければ、何も変更せずにエラーで終わる。管理用の IF だけが現れない場合は、警告を出して続ける。testbed の `net-check.sh` で確認。実機の再起動（2026-12-31。1 回）では、待たずに起動した |
| `mapex run` の異常終了 | カーネルが XDP を外す。通常経路（残したポートだけ。既定 16 ポート）で通信が続く。プレフィックス、トンネル、NAT は残る。約 30 秒後に起動し直す。起動は 600 秒のあいだに 3 回までである（`StartLimitBurst=3`。最初の起動と手動の起動も数に入る。起動・終了のたびにリンクが落ちるため）。起動の直後から異常終了が続く場合、起動し直しは 2 回まで成功し、3 回目の異常終了で止まる。600 秒より長く動いた後の異常終了では、起動し直しは 3 回までである。その後は通常経路だけで動き続ける（実機のホストで確認。systemd の表示は「Start request repeated too quickly」）。復旧は `systemctl reset-failed mapex-run && systemctl start mapex-run` |
| dhcpcd の異常終了 | プレフィックスは期限まで使い続ける。10 秒後に起動し直す。止まったまま期限が切れると、`mapex run` が転送を止めてトンネルと NAT を外す |
| プレフィックスを取得できない | `mapex run` は XDP を載せたまま待つ。IPv4 の通信はできない。dhcpcd が要求を続ける |

- `mapex run` が異常終了すると、XDP の NAT 表も消える。XDP で転送していた通信は続かない
- 起動し直した `mapex run` は、状態ファイルのプレフィックスで、起動と同時に設定を入れる（dhcpcd の取得を待たない）
- 起動し直すのをやめた状態を知らせる仕組み（通知）は無い。`systemctl status mapex-run` で確認する
- 通常経路だけのあいだに使える外側ポートは 16 個である。同時に扱える通信の数は未計測

### リンクが落ちる回数

WAN 側の ixgbe のポートで計測した（直結した相手も ixgbe）。LAN 側のポートも同じ操作で落ちる。1 回あたりの時間は約 4.5 秒である（[mapex.md §6](mapex.md)）。

| 操作 | リンクが落ちる回数 |
|---|---|
| 起動（XDP を載せる） | 1 回 |
| 異常終了 → 起動し直し（外れる、載せる） | 2 回 |
| プレフィックスの取得・更新・変更 | 0 回（XDP を載せ直さない） |

- 起動の直後から異常終了が続く場合、リンク断は 600 秒のあいだに 6 回である（最初の起動と 2 回の起動し直しの、合計 3 回の起動のそれぞれで、載せる 1 回と外れる 1 回）。XDP を載せる前に失敗する場合（設定の誤りなど）は、リンクは落ちない
- 通常経路だけのあいだに始めた TCP は、veth では XDP を載せ直した後も続いた。物理ポートでは、載せ直すときのリンク断のあいだに、確認用のクライアント（待ち時間 3 秒）が切れた。リンク断より長く待つ通信が続くかどうかは未確認

WAN のリンク断とプレフィックス（2026-12-31 の追加。Docker の testbed の `pd-check.sh` 47 項目で確認。実機に導入済み）:

- `mapex-run` だけを起動し直した場合（設定の適用、異常終了からの起動し直し）は、dhcpcd が動いたまま WAN のリンクが落ちる。dhcpcd（10.0.6）は、リンクが落ちると `NOCARRIER` に続けて `EXPIRE6` を通知し、リンクが戻ると取得し直す（REBIND。応答が無ければ、もう一度 `EXPIRE6` を通知して SOLICIT）
- フック（`mapex prefix hook`）は、`EXPIRE6` を受けても、状態ファイルの期限までの残りが 5 秒を超えていれば、プレフィックスを消さない（記録に「プレフィックスを保持する」と出る）。期限は従来どおり `mapex run` が扱う。取得し直した結果が同じプレフィックスなら、期限が延びるだけで、通常経路と XDP の設定は作り直さない
- 以前は、この `EXPIRE6` でプレフィックスを消し、取得し直すまで IPv4 の転送が止まっていた（実機の `mapex-run` の起動し直しで観測）
- 残る点：リンク断のあいだ、dhcpcd は、RA から入れた IPv6 の既定の経路と、/56 への reject の経路を消す（リンクが戻って RA を受けると入れ直す）。XDP の転送は経路を使わないので影響しないが、通常経路（残したポートの通信、ルーター自身の通信）は、RA を受けるまで出られない
- 制限：`mode = "fallback"`（`mapex run` が動かない）で、期限の前の `EXPIRE6` の後に取得し直せなかった場合、期限を過ぎてもトンネルと NAT が残る（次のフックの通知まで）
- 実機（2026-12-31）：実行ファイルをこの修正の版に更新した。`mapex-run` だけの起動し直し（1 回）で、フックが `EXPIRE6` を受けてもプレフィックスを保持した。家の LAN の端末からの IPv4 の ping が止まったのは約 7 秒（1 回の値。修正の前は、取得し直すまで止まっていた）
- 未確認：実回線のサーバーが REBIND に応答するか（個別に見た記録は無い）、`mode = "fallback"` での制限の動作

### 再起動後の動作

| 項目 | 再起動後 |
|---|---|
| unit の有効化、`/etc/mapex/`（設定、dhcpcd の設定とフック）、`mapex` のバイナリ | 残る |
| nftables のテーブル、アドレス、経路、`ip rule`、トンネル、`ip_forward`、NIC の RSS の設定 | 消える。`mapex-net` が起動時に設定し直す |
| XDP、NAT 表 | 消える。`mapex-run` が載せ直す。通信は引き継がない |
| プレフィックスの状態ファイル（`/run/mapex/prefix`） | 消える。dhcpcd が取得し直すまで、IPv4 の通信はできない |
| DUID | 同じ（WAN の IF の MAC アドレスから作るため） |
| dhcpcd のリース | 残る。dhcpcd が保存したリースの確認から始める場合がある（フックは `REBOOT6` も取得として扱う） |

- `mapex-net` を止めると `/run/mapex`（プレフィックスの状態ファイルを含む）が消える。次の起動では、dhcpcd がプレフィックスを取得し直すまで IPv4 の通信はできない
- `mapex net down` が失敗したまま `mapex-net` が止まると、状態ファイルが消え、設定の一部が残る。その場合は再起動で消える。NIC の RSS の設定だけは、ドライバの読み込み直しか再起動まで残る
- ログは journal に出る（`journalctl -u 'mapex-*'`）。プレフィックス、共有 IPv4 アドレス、PSID、CE アドレスが含まれる

### 確認の範囲と未確認の点

- testbed の `svc-check.sh`（21 項目）で確認した。systemd は使わず、unit のファイルから取り出したコマンドを、名前空間の中で unit の順序で実行する
- 実機のホストで確認した（2026-12-26。X540 の 2 ポートを直結、設定は学習用の仮の値、プレフィックスは固定。`mapex-dhcpcd@` は起動していない）

  | 操作 | 結果 |
  |---|---|
  | `systemctl start mapex-net` | 成功。SSH の新しい接続ができ、管理用のネットワークから外部への ping が通る。nftables のテーブル 2 つ、`ip rule` 2 つ、`map0` が入る。管理用ポートのほかのポート宛て（TCP 8080）への接続は破棄された |
  | `systemctl start mapex-run` | 成功。起動の完了の通知を受けて active になる。X540 の 2 ポートに XDP がネイティブモードで載る |
  | `mapex run` を SIGKILL | XDP は外れ、`mapex-net` の設定は残る。約 30 秒後に起動し直す。起動し直しは 2 回まで成功し、3 回目の異常終了で止まる。`reset-failed` と `start` で復旧する |
  | `systemctl stop mapex-net` | `mapex-run` も連動して止まる。`/run/mapex` は消える。停止後のホスト（アドレス、経路、`ip rule`、nftables、`ip_forward`、RSS の設定、XDP）は起動前と同じ |

- 実回線の試験接続で確認した（2026-12-27。ONU ― 実機の WAN ポート、実機の LAN ポート ― 試験用の端末 1 台。設定は実回線の値、プレフィックスは DHCPv6-PD で取得）

  | 項目 | 結果 |
  |---|---|
  | unit の起動（net → run → dhcpcd） | 成功。`mapex-dhcpcd@` の unit の systemd での動作も確認できた |
  | プレフィックスの取得 | vendor-class を送らない設定で取得できた（§4）。配られたプレフィックスは現ルーターと同じだった（DUID・IAID が違っても同じ）。フックが通常経路の設定を作り、`mapex run` が XDP の設定を入れた。計算結果（PSID・ポート数）は観測値と同じだった |
  | 端末からの通信 | ping、HTTPS（外から見た IPv4 アドレスが共有 IPv4 アドレスと一致）、DNS（UDP）、ダウンロード、アップロードが成功。XDP で転送され（`lan_nat`・`wan_nat` が増えた）、`lan_drop_*` は 0 |
  | MTU | DF 付きの ping は 1460 バイトまで通り、超えると Fragmentation Needed（MTU 1460）が返った |
  | ixgbe から ixgbe への REDIRECT | 動いた（本番の経路）。WAN 側の受信は 1 つの受信キューに集まった |
  | リンクの復帰 | XDP を載せた後、ONU 側（10G）のリンクの復帰に約 9 秒かかった |
  | 停止 | 停止後のホストは起動前と同じ。試験の後、現ルーターも以前と同じ共有 IPv4 アドレスで接続できた |

- 未確認
  - 実機の起動時に、NIC のデバイスを実際に待つ場合の動作（確認した 1 回の再起動では、待たずに起動した）
- 確認済み（2026-12-31。unit を有効にした状態での再起動。1 回）：再起動の指示から、SSH の応答まで 21 秒以内、端末の IPv4 の通信の復帰まで 33 秒（1 回の値）。6 個の unit は active で、失敗した unit は 0。`ip rule` は入っていた。再起動の後に、IPv4・IPv6・DNS・管理画面の応答を確認した

## 7. 元に戻す方法

手動で起動した場合の手順である。unit を導入した場合は、[crates/mapex/systemd/README.md](../crates/mapex/systemd/README.md) の「元に戻す」に従う。

1. dhcpcd を止める。停止（`STOP6`）ではプレフィックスは消えない（期限までは使える）。dhcpcd は終了時に、自分が入れた IPv6 の既定の経路を消す
2. `mapex run` を止める（XDP が外れる。このとき WAN と LAN のリンクが約 4.5 秒落ちる）
3. `net up` の変更を元に戻す

   ```sh
   sudo mapex net down
   ```

- `net up` は、手順ごとに「元に戻すコマンド」を状態ファイル（既定は `/run/mapex/net.state`、権限 600）に書いてから変更する。`net down` はそれを逆順に実行する
- `net up` の前からあった設定（IF が UP、アドレスが設定済み、sysctl が同じ値、RSS が設定済み）は変更せず、戻す対象にもしない
- 同じ名前の nftables のテーブルがすでにある場合、`net up` は失敗する（ほかで作られたものを消さないため）
- `net up` の後で、ほかのプログラムが設定を変えた場合（例：アドレスを消した）、`net down` の該当のコマンドは失敗として表示される。残りのコマンドは続けて実行する
- 再起動すると、`net up` の設定と状態ファイルは消える

## 8. 適用後の状態

### `net up` が入れる内容

`net plan` で表示できる。順序は次のとおり。1〜3 はプレフィックスによらない設定で、4〜5 はプレフィックスで決まる設定である。プレフィックスを DHCPv6-PD で取得する場合、4〜5 は `mapex prefix hook` が入れる。

1. nftables のテーブル `inet mapex_fw`（ルーター自身宛ての通信と転送の制限）。IF を UP にする前に入れる
2. （`mode = "xdp"` の場合）WAN・LAN の LRO の確認（on なら警告。変更しない）、LAN 側の UDP の RSS の対象にポートを加える
3. `net.ipv4.ip_forward=1`、LAN・WAN の IF を UP、LAN のアドレス
4. nftables のテーブル `ip mapex_nat`（SNAT、MSS の書き換え、NAT されなかったパケットの破棄）。トンネルへ転送する設定より先に入れる（後にすると、そのあいだに転送されたパケットが LAN のアドレスのままトンネルへ送られうるため）
5. CE アドレスを WAN の IF に付ける、`ip6tnl`（`map0`）、共有 IPv4 アドレス、経路、`ip rule`

### LAN 側へのネイティブ IPv6（`[lan_ipv6]`。既定は無効）

状態：RA を除く部分を実装した（2026-12-27）。testbed（`v6-check.sh` 41 項目）で確認した。2026-12-31 の試験接続から、実回線と実機のホストで有効にしている。

有効にする手順:

1. 設定ファイルに次を書く

   ```toml
   [lan_ipv6]
   enabled = true
   subnet_id = 1    # 受け取ったプレフィックスの中の /64 の番号。既定 1。0 は未対応（設定のエラー）
   ```

2. `sudo mapex net plan --config /etc/mapex/mapex.toml` で、入る設定を確認する
3. `net down`・`net up` をやり直す（unit の場合は `mapex-net.service` の再起動。`mapex-run`・`mapex-dhcpcd@` も止まるので、起動し直す）
4. **実機のホストで初めて有効にするときは、管理用の IF の IPv6 のアドレスと既定の経路が残ることを確認する**（下の「ホストの設定の変更」）

有効にした場合に `net up` が入れる設定（プレフィックスによらない部分）:

- **ホストの設定の変更：`net.ipv6.conf.all.forwarding=1`**。元の値を記録し、`net down` で戻す。すべての IF の `forwarding` が 1 になる
  - カーネルが RA を処理する IF では、RA から入った IPv6 の既定の経路がその場で消え、その後の RA も無視される（名前空間で確認）。その IF だけ `forwarding=0` に戻すか、`accept_ra=2` にすると、RA を受け付ける
  - WAN の IF は、dhcpcd が RA を処理するので影響しなかった（testbed で確認）
  - 実機の管理用の IF は、systemd-networkd が RA を処理している。この場合の動作は**未確認**である。管理用の SSH が IPv4 であれば、IPv6 が失われても接続は切れない
- `inet mapex_fw` の forward のルール
  - LAN → WAN：送信元が LAN の /64 のものだけ通す。外れは破棄する（カウンター `forward6_spoofed`）
  - WAN → LAN：宛先が LAN の /64 で、応答（established・related。ICMPv6 のエラーを含む）だけ通す。それ以外は破棄する（カウンター `forward6_dropped`。echo request も破棄する。設定での切り替えは無い）
  - 端末が直接送る IPv4-in-IPv6 は破棄する
  - 管理用の IF との間の転送の破棄は従来どおり

プレフィックスで決まる部分（固定のプレフィックスでは `net up`、DHCPv6-PD では `mapex prefix hook` が入れる）:

- LAN の IF に `<LAN の /64>::1/64` を付ける。LAN の /64 は、受け取ったプレフィックスの中の `subnet_id` 番目の /64
- 受け取ったプレフィックス全体への unreachable の経路
- プレフィックスの変更では、古い割り当てを消してから新しいものを入れる。期限切れ・解放では割り当てを消す（転送の設定とフィルターは `net down` まで残るが、LAN の /64 が無いので IPv6 は転送されない）
- /64 以上の長さのプレフィックスを受け取った場合は、警告を出し、IPv6 だけ設定しない

未実装・未確認:

- RA の送信は、下の「LAN 側のサービス」（`[lan_ipv6] ra`）で行う
- 未実装：DHCPv6 での端末へのアドレスの配布、番号 0 の /64（未対応。指定すると設定のエラー）
- 確認済み（2026-12-31 の試験接続）：番号 1 の /64 宛てのパケットは、実回線から実機に届いた
- 未確認：WAN 側から端末の IPv6 アドレスへ始まる通信の破棄（実回線では見ていない）。IPv6 の転送の性能（通常経路を通る）
- WAN 側の受信の振り分けを有効にしている場合、WAN 側のネイティブ IPv6 のパケット数は mapex のカウンターに出ない

### LAN 側のサービス（dnsmasq・chrony。既定はすべて無効）

状態：2026-12-27 に実装した。testbed（`lan-check.sh` 77 項目。veth だけの構成と、実機の物理ポートを使う 2 構成）で確認した。実機のホストには、パッケージと `mapex-dnsmasq` の unit を導入済みである。2026-12-31 の試験接続で、`mapex-dnsmasq` の systemd での動作と、`net up` が実機の `chrony.service` を起動し直して上流と同期することを確認した（同じ日に自動起動を有効にした）。unit の説明は [crates/mapex/systemd/README.md](../crates/mapex/systemd/README.md) の「LAN 側のサービス」を参照。

| サービス | 設定 | 内容 |
|---|---|---|
| dnsmasq | `[dhcp]` | DHCP サーバー（IPv4）。配る範囲、リース時間、既定の経路、DNS サーバー、ドメイン名、固定の割り当て（`[[dhcp.hosts]]`） |
| dnsmasq | `[dns]` | DNS の中継。上流は、`upstream` があればその値、無ければ DHCPv6 で受け取った DNS サーバー（プレフィックスの状態ファイルの値）。`/etc/resolv.conf` は読まない |
| dnsmasq | `[lan_ipv6] ra` | RA の送信（`[lan_ipv6] enabled` が前提）。LAN の IF に付いている /64 を通知する。RA の DNS サーバーは、ルーターの LAN 側の IPv6 アドレス |
| chrony | `[ntp]` | LAN 側への NTP の提供。`servers` は、chrony の既定の上流への追加。ルーター自身の時刻合わせは、`[ntp]` の設定に関係なく、ディストリビューションの `chrony.service` が行う |

必要なパッケージ（Ubuntu 24.04）:

- `dnsmasq-base`（実行ファイルだけ。導入時に起動するものは無い）。`dnsmasq` のパッケージは入れない（導入時に `dnsmasq.service` が起動して、ポート 53 を使う）
- `chrony`。導入すると、`systemd-timesyncd` が削除され（両方は入れられない）、ディストリビューションの `chrony.service` が起動して、ホストの時刻合わせを引き継ぐ。既定の設定では、NTP の提供はしない
- 実機には、どちらも導入済みである（2026-12-27）

有効にする手順:

1. 設定ファイルに、使うサービスのセクションを書く（形式は [config/mapex.example.toml](../config/mapex.example.toml)）。`enabled = true` にしたものだけが動く
2. `sudo mapex svc plan --config /etc/mapex/mapex.toml` で、生成する内容を確認する（何も変更しない）
3. dnsmasq：unit（`mapex-dnsmasq.service`）を導入して起動する。手順は `crates/mapex/systemd/README.md`。`mapex-net` の後に起動し、設定で有効でなければ起動しない（失敗にもならない）。設定ファイルを変えたら、unit を再起動する（設定は起動のたびに生成し直す）
4. chrony：専用の unit は無い。`[ntp]` を有効にして `net down`・`net up` をやり直す（unit の場合は `mapex-net.service` の再起動）。`net up` が設定の断片を置いて、`chrony.service` を起動し直す。断片の内容は `mapex net plan` で確認できる

動作:

- 待ち受けは、どちらも LAN の IF だけである。WAN・管理用の IF では待ち受けない。nftables の変更は無い（LAN 側は制限していない。WAN 側・管理用の側からは、従来の規則で破棄される）
- ルーター自身の名前解決（`[dns] use_for_router`。既定は `false`。`[dns] enabled = true` が要る）：`true` にすると、`mapex net up` が systemd-resolved の設定の断片（`/etc/systemd/resolved.conf.d/mapex.conf`。上流を、ルーターの LAN 側のアドレスにする）を置いて読み直させる。`net down` は断片を消して、もう一度読み直させる。`/etc/resolv.conf` と管理用の IF の設定は変更しない
  - 入れ替えの後に、管理用のネットワークの DNS サーバーが無くなる場合のための設定である。上流は LAN の端末と同じで、プレフィックスの変更と、予備の回線への切り替えにも追従する
  - 制限：`mapex-dnsmasq` が動いていないあいだと、プレフィックスの取得の前は、ルーター自身の名前解決ができない
  - 確認済み（2026-12-31 の試験接続の段階 1）：実機の systemd-resolved で、断片による名前解決。停止の後、ホストは起動前と同じ状態に戻った。見つかった問題と修正：`/etc/systemd/resolved.conf.d` のディレクトリが無いと、`net up` が失敗した。**修正済み**（2026-12-31。Docker の testbed で確認。実機・systemd での動作は未確認）：`net up` が、断片の置き場所のディレクトリを、無ければ作る
  - 未確認：管理用の IF が受け取った DNS サーバーより優先されることを、個別に見た記録は無い。testbed には systemd-resolved が無く、断片が置かれること・消えることだけを確認した。実機での確認の方法は [crates/mapex/systemd/README.md](../crates/mapex/systemd/README.md) の「ルーター自身の名前解決」にある
- DNS の上流：プレフィックスのフック（`mapex prefix hook`・`set`・`clear`）が上流の一覧を書き直し、dnsmasq に読み直させる（起動し直さない）
- DNS リバインディングの対策（2027-01-01 の追加。testbed で確認。実機に導入済み＝下の「ルーター自身宛ての通信の制限」の「実機への導入（2027-01-01）」）：dnsmasq の設定に `stop-dns-rebind`・`rebind-localhost-ok` を入れる。上流がプライベートアドレス（RFC 1918、リンクローカル、ULA など。dnsmasq の判定による）を答える名前は、端末に返さない（dnsmasq の記録に `possible DNS-rebind attack detected` と出る）。`127.0.0.0/8` を指す応答は通す
  - LAN の端末の名前（DHCP で受け取った名前＋`[dhcp] domain`、固定の割り当ての名前）は、dnsmasq 自身が答えるので影響しない
  - 例外：上流（別の DNS サーバー）が LAN の中のアドレスを答える構成では、そのドメインを `[dns] rebind_ok = ["<ドメイン>"]` に書く（既定は無し。`rebind-domain-ok` になる。変更の適用は `mapex-dnsmasq` の起動し直しだけ）
- RA：プレフィックスの変更で mapex が LAN の IF のアドレスを付け替えると、新しい /64 を通知し、古い /64 は非推奨として通知する（testbed で確認）
- DHCP のリースは `/var/lib/mapex/dnsmasq.leases` に残る（再起動後も残る）
- chrony：ディストリビューションの `chrony.service` を常に動かしたままにする。`[ntp]` が有効なら、`net up` が設定の断片 `/etc/chrony/conf.d/mapex.conf`（LAN の IF だけで待ち受ける設定、応答を返す相手の `allow`、上流の追加）を置いて `chrony.service` を起動し直す（chronyd は設定を読み直す機能を持たないため）。`net down` は断片を消して、もう一度起動し直す。`[ntp]` が無効なら、何も置かず、chrony にも触れない
  - 断片の `allow`（2027-01-01 の変更。testbed で確認。実機に導入済み＝下の「ルーター自身宛ての通信の制限」の「実機への導入（2027-01-01）」）：引数なし（全アドレス）をやめ、IPv4 は、家の LAN のネットワーク、`services` に `ntp` を書いたセグメントのネットワーク、それらの IF の先にある静的経路（`[[routes]]`）の宛先に限定した
  - IPv6 は、待ち受けの IF を固定している場合だけ応答する（`[lan_ipv6]` が有効なら `allow ::/0`、無効なら `allow fe80::/10`）。LAN の /64 はプレフィックスで決まり、断片を置く時点では分からないので、アドレスでは限定せず、IF の固定（`binddevice`）で限定する
- `net down` が実行されなかった場合（異常終了、再起動）、断片は残る。次の起動では chrony が断片を読んで LAN の IF で待ち受け、`net up` が断片を書き直す

未実装・未確認:

- 未実装：DHCPv6 での端末へのアドレスの配布
- 確認済み（2026-12-31 の試験接続）：`mapex-dnsmasq` の unit の systemd での動作、実機のホストでの `chrony.service` の起動し直しと上流との同期、実回線の上流の DNS（DHCPv6 で受け取れた）、DNS の中継、家の LAN の端末からの DNS・NTP
- 未確認：実際の端末での DHCP の受け取りの詳細、固定の割り当て。ホスト上で `systemd-resolved` と待ち受けが重ならないことを直接見た記録は無い（両方が動いている状態で、端末からの DNS は通った）

### 家の LAN 以外のセグメント、静的経路、セグメント間の転送（書かなければ、従来と同じ動作）

状態：2026-12-27 に実装した。testbed（`seg-check.sh` 49 項目。veth だけの構成と、実機の X540 のポートを使う 2 構成）で確認した。増設するカードが無いため、増設するポートでは確認していない。

設定（形式と例は [config/mapex.example.toml](../config/mapex.example.toml)）:

| セクション | キー | 内容 |
|---|---|---|
| `[[segments]]` | `name` | セグメントの名前（英数字・`-`・`_`）。`lan`（家の LAN）と `wan` は使えない |
| | `iface` | `[interfaces]` の論理名か、物理 IF の名前。WAN・家の LAN・管理用・ほかのセグメントの IF とは重ねられない |
| | `address` | ルーターのアドレス/長さ。家の LAN・ほかのセグメントのネットワークとは重ねられない |
| | `internet` | 既定 true。false にすると、インターネットへ出さない（トンネルとの間の転送を破棄する） |
| | `xdp` | 既定は `internet` と同じ（`mode = "fallback"` では false）。false にすると、通常経路（残したポート）で転送する |
| | `input` | 既定 `restricted`（ルーター自身宛ては ping と近隣探索だけ）。`open` にすると、家の LAN と同じく制限しない |
| | `services` | 既定は無し。`"dns"`・`"ntp"` を書くと、そのセグメントからルーターの DNS の中継・NTP を使える（`input = "restricted"` のまま）。`dns` は `[dns]` が、`ntp` は `[ntp]` が有効でなければ設定の誤り |
| `[[routes]]` | `to`・`via` | 静的経路。`via` は、家の LAN かセグメントの中のアドレス |
| `[[forward_rules]]` | `from`・`to` | セグメントの名前（家の LAN は `lan`） |
| | `src`・`dst`・`proto`・`dport`・`action` | 省略できる。`proto` は tcp・udp・icmp、`dport` は tcp・udp のときだけ、`action` は accept（既定）か drop |

`net up` が入れる設定:

- セグメントの IF の UP とアドレス
- 経路：接続経路（家の LAN とセグメント）と静的経路を、トンネル用の経路表にも入れる。静的経路は main の経路表にも入れる。main の経路表の既定の経路は変更しない（下の「経路」）
- `internet = true` のセグメントの IF に `ip rule`（プレフィックスで決まる部分と同じときに入る）
- `inet mapex_fw`
  - LAN 側の IF の間（家の LAN を含む）の転送：応答（established・related）を通し、`[[forward_rules]]` を書いた順に評価する。どれにも当たらなければ破棄する（カウンター `segment_dropped`。ICMP のエラーは返さない）。規則は IPv4 だけで、セグメント間の IPv6 は破棄する
  - `input = "restricted"` のセグメントからのルーター自身宛て：ping と近隣探索だけ通す（ほかは、カウンター `segment_input_dropped`）
  - `internet = false` のセグメント：トンネルとの間の転送を破棄する

`mapex run`:

- `lan_ingress` を、家の LAN と `xdp = true` のセグメントの IF に載せる。NAT 表は共有する
- 「NAT せずに通常経路へ渡す宛先」には、家の LAN・セグメントのネットワーク・静的経路の宛先が自動で入る（`--local-prefix` を指定しない場合）。上限は 8 個で、超えると設定のエラーになる

制限・未確認:

- セグメントの間・家の LAN との間で、アドレスが重なる構成は使えない
- LAN 側のサービスのうち DHCP・RA と、IPv6 の提供は、家の LAN だけである。DNS の中継と NTP は、`services` を書いたセグメントにも提供する（dnsmasq がそのセグメントの IF でも DNS だけ待ち受け、nftables が 53 番・123 番を通す。先のネットワークからのクエリにも応答する）。`services` を書いていない `input = "restricted"` のセグメントからは、ルーターの DNS・NTP に届かない
- `ntp` を書いたセグメントがある場合、chrony の設定の断片は待ち受けの IF を固定しない（chronyd が固定できる IF は 1 つだけのため）。届く範囲は、nftables の制限と、断片の `allow` の両方で決まる（2027-01-01 の変更。家の LAN、`ntp` を書いたセグメント、それらの IF の先の静的経路の宛先）。**`input = "open"` のセグメントでも、`services` に `ntp` が無ければ、chronyd は応答しない**（以前は応答していた）。この構成では IPv6 の `allow` を書かないので、**家の LAN の端末への IPv6 での NTP の応答は無くなる**（DHCP で配る NTP サーバーは IPv4 のアドレスで、RA では NTP サーバーを配っていない）。IF を固定しない状態の実物の chronyd で、家の LAN からは応答があり、WAN 側・管理用の側からは応答が無いことを確認した（testbed の `lan-check.sh`。nftables の input の規則を一時的に外しても、管理用の側には応答しない）。セグメントの機器と静的経路の宛先の端末には応答し、設定に無いネットワークの送信元には、経路があって ping が通る状態でも応答しないことも確認した（`seg-check.sh`）
- 同じ IF から入って同じ IF へ出る転送は、フィルターの対象にしていない（従来どおり通す）
- `xdp = false` のセグメントと、XDP が通常経路へ渡す通信（断片化など）は、残した 16 ポートを家の LAN と共有する
- セグメントの IF には、UDP の RSS の設定と LRO の確認を入れていない（LRO は `mapex run` が警告だけ出す）。増設するカードが決まってから対応する
- 未確認：増設するカード（igb・igc）でのネイティブ XDP と、ixgbe との間の REDIRECT
- セグメントのサブネット・静的経路の宛先が、管理用の IF に付いているサブネットと重なる（含む・含まれる）場合、`net up` はエラーにして何も入れない。`mapex net plan` も同じ検査を行い、重なりと、検査できない IF の警告を先頭に表示する。制限：管理用の IF にアドレスが無い・読めないときは検査されない（警告を 1 行出して続ける）。家の LAN のサブネットと、有効な管理用の IF のサブネットの重なりも、`net up` がエラーにする（下の「管理用の IF の ARP の設定と、家の LAN との重なりの検査」）

### プレフィックスの状態ごとの動作

| 状態 | 通常経路 | `mapex run`（XDP） |
|---|---|---|
| プレフィックスが無い（取得できない、取得の前） | プレフィックスで決まる設定は入らない。IPv4 の出口が無い | XDP は載せるが設定を入れず、すべて通常経路へ渡す。LAN からの IPv4 は届かない。dhcpcd が再送を続け、取得できた時点で設定する |
| 取得・再取得 | フックが設定を入れる | 設定を入れる。XDP は載せたまま（リンクは落ちない） |
| 更新（同じプレフィックス） | 変更しない | 変更しない（状態ファイルの期限だけが延びる。NAT 表も変更しない） |
| プレフィックスが変わった | 古い設定を外してから、新しい設定を入れる | 転送を止める → NAT 表をすべて消す → 新しい設定を入れる。通信は引き継がない（共有 IPv4 アドレス・PSID・CE アドレスが変わるため） |
| 期限切れ | トンネルと NAT を外す | 転送を止める。dhcpcd が止まっている場合も、`mapex run` が状態ファイルの期限を見て同じ処理をする |
| dhcpcd の停止 | 変更しない | 変更しない（期限までは使い続ける） |

- `mapex run` は、片付けの周期（既定 1 秒）ごとに状態ファイルを読む。フックが通常経路を作り直してから `mapex run` が設定を更新するまで、最大でその周期だけずれる
- MAP ルールに合わないプレフィックスは、状態ファイルに書かれない（`mapex prefix` がエラーで終わる）
- dhcpcd は、リースの期限が切れると、RA から入れた IPv6 の既定の経路も一度消す（次の RA で入れ直す）
- dhcpcd は、委任されたプレフィックス宛ての unreachable の経路を `lo` に入れる。CE アドレス（/128）はそれより優先される
- 制限
  - `mode = "fallback"`（`mapex run` を動かさない構成）で、dhcpcd が止まったまま期限が切れた場合、通常経路のトンネルと NAT は残る（期限を見る処理が `mapex run` にあるため）
  - プレフィックスが変わったとき、通常経路の conntrack の古い通信は消していない。古い通信のパケットは、古い外側ポートのまま新しいトンネルへ送られうる（testbed では起きていない）
  - プレフィックスの状態は `mapex prefix show` と `mapex run` のログで確認する。`mapex stats` には出ない

### 通常経路が使うポートとフォールバック

| `[datapath] mode` | 通常経路の SNAT が使うポート |
|---|---|
| `"xdp"` | 残したポートだけ（既定は末尾の 16） |
| `"fallback"` | ポートセットの全ポート |

- `mapex run` が止まった、または起動していない状態でも、`net up` の設定は残る。通常経路が、残したポートだけで転送する（testbed で確認）
- 全ポートを通常経路に使わせるには、`mode = "fallback"` にして `net down` → `net up` をやり直す

### 予備の回線への切り替え（書かなければ、従来と同じ動作）

状態：2026-12-28 に実装した。testbed（`backup-check.sh` 39 項目。veth だけの構成と、実機の X540 のポートを使う 2 構成）で確認した。実際の予備の回線の機器と、unit では確認していない。予備の回線につなぐポートは増設するカードのポートなので、使い始めるのはカードが届いてからになる（[mapex.md §6](mapex.md)）。

設定（`[backup]`。`[datapath] mode = "xdp"` のときだけ使える。`fallback` では設定のエラーになる）:

| キー | 内容 |
|---|---|
| `enabled` | 既定は `false` |
| `iface` | 予備の回線の IF（`[interfaces]` の論理名か、物理 IF の名前）。ほかの役割の IF とは別にする |
| `monitor_target` | 監視の宛先の IPv4 アドレス（必須）。主回線のトンネル越しに ICMP echo を送る |
| `interval_secs` | 監視の間隔（既定 10） |
| `timeout_secs` | 応答を待つ時間（既定 2） |
| `fail_count` | 連続してこの回数失敗したら、予備の回線へ切り替える（既定 3） |
| `recover_count` | 連続してこの回数成功したら、主回線へ切り戻す（既定 3） |
| `state` | DHCP で受け取った内容の状態ファイル（既定 `/run/mapex/backup`） |

導入するファイル（[crates/mapex/systemd/README.md](../crates/mapex/systemd/README.md)。実機には未導入）:

- `mapex-dhcpcd-backup@.service`（インスタンス名が予備の回線の IF 名。`mapex-net` の後に起動する）
- `/etc/mapex/dhcpcd-backup.conf`（ひな形は `dhcpcd-backup.conf.in`。IPv4 だけ。既定の経路は dhcpcd に入れさせない）
- `/etc/mapex/dhcpcd-backup-hook`（`mapex backup hook` を実行する）

`mapex net up` が入れる設定:

- 予備の回線の IF の UP と、IPv6 の無効化（`disable_ipv6=1`）
- 予備の回線用の経路表（101）：優先度の低い unreachable の既定の経路を常に置く。セグメント・静的経路があれば、その経路も入れる。DHCP で受け取った既定の経路は、フックがこの経路表に入れる。**main の経路表には既定の経路を入れない**（増えるのは、予備の回線の IF の接続経路だけ）
- 監視の ping 用の `ip rule`（優先度 998。印を付けた通信を、トンネル用の経路表へ送る）
- nftables：予備の回線の IF から出る通信の masquerade（`table ip mapex_backup`）。予備の回線の IF からのルーター自身宛ては、DHCP クライアント宛てだけ通す（カウンター `backup_input_dropped`）。転送は、LAN 側（家の LAN と `internet = true` のセグメント）からの IPv4 と、その応答だけ通す（`backup_dropped`）

動作:

- 監視：`mapex run` が、間隔ごとに、トンネルを指定して ICMP echo を送る（`mapex run` 自身が送る。`ping` コマンドは使わない。ID は動いているあいだ変えない。2026-12-28 の修正。理由：`ping` コマンドを毎回起動していたときは、ID が毎回変わり、監視が通常経路に残した 16 ポートを使い切っていた）。トンネルが無い（プレフィックスが無い）ときは失敗になる。予備の回線に切り替わっているあいだも、監視は主回線を通る
- 切り替え：XDP の転送を止める（XDP は載せたままで、リンクは落ちない）→ NAT 表を消す → `ip rule` を追加する（優先度 999：LAN 側の IF から来た通信。優先度 32799：ほかに経路が無い場合のルーター自身の通信）→ IPv4 の conntrack をすべて消す → DNS の中継の上流を、予備の回線の DNS サーバーに書き直す。通信は引き継がない
- 切り替わっているあいだ、DHCP で受け取った DNS サーバーごとに `ip rule`（優先度 997。その宛先を予備の回線用の経路表へ送る）を入れる。main の経路表に管理用の既定の経路があっても、ルーター自身の DNS の中継は予備の回線の IF から出る。切り替わっているあいだに DNS サーバーが変わると、フックがこの rule を作り直す。切り戻し・`net down` で消える
- 切り戻し：`ip rule` を消す → conntrack を消す → DNS の上流を戻す → XDP の転送を再開する
- 予備の回線が既定の経路を受け取っていないときは、切り替えない（警告を 1 回出す）
- 切り替わった状態は、`net up` の状態ファイルの隣（`<状態ファイル>.backup`）に残る。`mapex run` が止まっても予備の回線での転送は続き、起動し直すとその状態を引き継ぐ。`net down` は、切り替えの `ip rule` も消す
- 確認：`mapex backup show`（現在の回線、IF、監視の宛先、受け取った中継先と DNS）。切り替えと切り戻しは、`mapex run` の標準出力（unit では journal）に出る

制限・未確認:

- **`mapex run` が止まっているあいだは、監視も切り替えも行わない**
- IPv6 は切り替えない。主回線の IPv6 が使えないあいだ、端末の IPv6 の通信は失敗してから IPv4 に切り替わる（RA は変更しない）
- 切り替えの対象は、家の LAN と `internet = true` のセグメント。`internet = false` のセグメントは、予備の回線へも出さない
- conntrack は IPv4 の全体を消す。管理用の IF の SSH など、ルーター自身の通信の項目も消える（確立済みの TCP は、次のパケットで項目が作り直される）。セグメント間の通信は、許可した向きのパケットが次に流れるまで、逆向きが破棄される
- ルーター自身の通信：予備の回線の DNS サーバー宛ては、上の `ip rule`（優先度 997）で予備の回線の IF から出る。それ以外の宛先は、実機のホストでは main の経路表に管理用の既定の経路があるので、優先度 32799 の rule には届かず、管理用の既定の経路へ出る
- 未確認：切り替わっているあいだに DNS サーバーが変わった場合の動作（testbed では確認していない）
- 予備の回線へ出る通信の MSS の書き換えは入れていない（MTU 1500 を前提）。通信量の制限は入れていない
- 断の判定までの時間は、最大で（`interval_secs`＋`timeout_secs`）×`fail_count` である。既定（10 秒・2 秒・3 回）では最大 36 秒（計算値）。**testbed の値**（監視の修正の後。間隔 1 秒・応答を待つ時間 1 秒・失敗 3 回の設定。Docker の veth）では、主回線の断から切り替わった状態になるまで約 6.8〜7.1 秒だった。既定の設定での時間と、実機での時間は未計測
- 通常経路で転送する ICMP（ルーター自身の ping を含む）は、同時に 16 個の ID まで（conntrack の項目は 30 秒残る）
- 未確認：実際の予備の回線の機器での DHCP の取得、`mapex-dhcpcd-backup@` の systemd での動作、実機のホストの `rp_filter` での動作（testbed は `rp_filter=0`）

### ログの転送と SNMP（書かなければ、従来と同じ動作）

状態：2026-12-28 に実装した。testbed（`mon-check.sh` 24 項目）で確認した。Docker と、実機の名前空間（2026-12-30。物理ポートを使う 2 構成）で確認済みである。実機での実行には `MAPEX_MON_RSYSLOG_DIR` の指定が要る（rsyslogd の AppArmor のため。[testbed/README.md](../testbed/README.md)）。実機のホスト（unit）では確認していない。unit と導入時の注意は [crates/mapex/systemd/README.md](../crates/mapex/systemd/README.md) の「ログの転送と SNMP」を参照。

ログの転送（`[syslog]`。rsyslog）:

| キー | 内容 |
|---|---|
| `enabled` | 既定は `false` |
| `server` | 送り先のアドレス（UDP）。必須 |
| `port` | 既定 514 |
| `min_level` | この優先度以上を送る（既定 `notice`） |

- 専用の unit は無い。ディストリビューションの `rsyslog.service` を使い、`mapex net up` が設定の断片（`/etc/rsyslog.d/60-mapex.conf`）を置いてサービスを起動し直す。`net down` は断片を消して、もう一度起動し直す
- 対象は、ホストの syslog 全体である（mapex 以外のサービスの記録も送る）
- `mapex run` は、journald の下で動かしたときだけ、記録に優先度を付ける。notice：XDP を載せた、プレフィックスの取得・変更・期限切れ、回線の切り替え・切り戻し。warning：警告の行（要約だけ）。それ以外は info で、契約者固有の値を含むことがある。**notice 以上の転送には、mapex の記録からは契約者固有の値が出ない**。`min_level` を info 以下にすると、契約者固有の値が送り先へ出る。dhcpcd・dnsmasq が notice 以上で出す記録に固有の値が入るかは未確認

SNMP（`[snmp]`。snmpd）:

| キー | 内容 |
|---|---|
| `enabled` | 既定は `false` |
| `community` | 必須。設定ファイル（権限 600）にだけ書く |
| `allow_from` | 必須。読み出し元（監視する機器のアドレスか、サブネット） |
| `listen` | 待ち受けるアドレス（UDP 161）。既定はルーターの LAN 側のアドレス。管理用の IF で受ける場合は、そのアドレスを足す。`0.0.0.0`・`::` は設定のエラー |

- 専用の unit `mapex-snmpd.service` が、mapex の生成した設定（`/run/mapex-snmpd/snmpd.conf`。権限 600）だけを読む snmpd を動かす。**ディストリビューションの `/etc/snmp/snmpd.conf` と `snmpd.service` は使わない**
- 必要なパッケージは `snmpd`（実機に導入済み。2026-12-30）。導入すると既定の `snmpd.service` が有効になって起動するので、導入の後に停止して無効にする（`systemctl disable --now snmpd.service`。実機では停止・無効化済み）。確認用のクライアント（パッケージ `snmp`）は、実機に導入していない
- v2c、読み出しだけである。trap・v3・mapex のカウンターの公開は入れていない
- 読み出せる範囲は、system、IF-MIB（ifTable・ifXTable）、HOST-RESOURCES-MIB、UCD（負荷・メモリー・ディスク）だけである。アドレスや経路の表は入れていない（v2c は暗号化されず、表には契約者固有の値が入るため）
- nftables：`[snmp]` が有効なとき、管理用の IF で UDP 161 を通す。LAN 側は制限が無いので、読み出し元は `allow_from` で限定する。WAN・予備の回線・制限つきのセグメントからは届かない
- 設定を変えたときは、`systemctl restart mapex-snmpd.service`。内容の確認は `mapex svc plan`（community は伏せて表示する）

確認済み（実機の名前空間）：AppArmor が有効な rsyslogd が、mapex の置いた断片を読んで UDP で送れること。

未確認：ホストの `/etc/rsyslog.d` に置く断片そのものと、`rsyslog.service` を `net up`・`net down` が起動し直す動作、journald が優先度の印を読むこと、`mapex-snmpd` の systemd での動作、既定の `snmpd.service` と同時に動かした場合、IPv6 での SNMP

### 管理用の IF の ARP の設定と、家の LAN との重なりの検査（2026-12-30）

- `mapex net up` は、管理用の IF に `arp_ignore=1`・`arp_announce=2`（`net.ipv4.conf.<IF>.…`）を入れる。`net down` で元の値に戻す。IF が無ければ何もしない
  - 理由：管理用のポートを家の LAN と同じスイッチにつなぐと、カーネルの既定では、ルーターの LAN 側のアドレスへの ARP に管理用の IF も応答する。端末が管理用の IF の MAC アドレスを覚えると、端末からルーター宛て・インターネット宛ての通信が管理用の IF に届き、破棄される。**サブネットが違っても、同じスイッチにつながっていれば起きる**（testbed で確認。§10.2）
  - 予備の口を誤って同じスイッチにつないだ場合の保護にもなる
- 家の LAN のサブネットが、有効（管理上の UP）な管理用の IF のサブネットと重なる場合、`net up` はエラーにして何も変更しない。`mapex net plan` も同じ結果を表示する。管理用の IF が無効（down）か、アドレスが無い場合は、エラーにしない
  - 理由：ARP の設定があれば端末の通信は通るが、ルーター自身から LAN への通信が管理用の IF から出る状態は残り、管理用のケーブルを抜いたときに、ルーター自身から LAN の端末へ届かなくなる

### gratuitous ARP（2026-12-30）

- `mapex net up`：家の LAN とセグメントの IF にアドレスを付けた直後に送る（`net plan` にも出る）。要求の形と応答の形を 1 個ずつ、0.2 秒の間隔で 3 回。リンクが上がるまで最大 3 秒待ち、上がらなければ送らずに続ける（`net up` は失敗にしない）
- `mapex run`：XDP を載せた後、LAN 側の IF（家の LAN と `xdp = true` のセグメント）ごとに送る。1 秒の間隔で 3 回。リンクが戻るまで最大 30 秒待つ。送った後でリンクが落ちた場合は、戻ってから送り直す
  - `mapex run` も送る理由：`net up` は IF を UP にした直後にアドレスを付けるので、その時点ではリンクが上がっていないことがある。さらに、XDP を載せるとリンクが落ちる
- 目的：入れ替えの直後、端末が前のルーターの MAC アドレスを覚えているあいだ通信できない時間を短くする
- IPv6 の側（unsolicited NA）は実装していない。入れ替えでは、ルーターのリンクローカルアドレスも LAN の /64 も前のルーターと違う値になり、「同じアドレスに古い MAC アドレス」の状態が起きないためである。前のルーターの RA で入った既定の経路とアドレスは、端末に期限まで残る（mapex からは消せない。端末の再接続で消える）
- testbed の値（`mapex run` の起動から、端末の側で MAC アドレスが置き換わるまで）：LAN 側が ixgbe の直結の構成（実機の名前空間）で 5.6 秒、veth の構成で 1.0 秒。直結の構成では、XDP を載せるときのリンク断で端末の側のリンクも落ちるので、端末の側を gratuitous ARP から新しい項目を作る設定にして確認した
- 制限：`mode = "fallback"` では `net up` の分だけ送る。端末が gratuitous ARP を受け付けるかは端末による
- 未確認：gratuitous ARP で端末が切り替わるまでの時間（2026-12-31 の切り替えでは、家の LAN の端末から通信できた。時間は計測していない）、リンクが上がっていない状態での `net up` の動作

### ポート開放（静的 NAPT。`[[port_forwards]]`。書かなければ、従来と同じ動作）

状態：2026-12-31 の実装。Docker の testbed で確認。実機に導入済みで、管理画面の API 経由で、追加・適用・確定・削除を確認した（下の「実機での確認」）。**インターネットの側から始まる接続が届くことは未確認である**。testbed は `pf-check.sh`（55 項目。うちポート開放は 50。Docker、veth だけの構成）。仕様の正本は [crates/mapex/systemd/README.md](../crates/mapex/systemd/README.md) の「ポート開放」。

外（インターネット）から、自分の外側ポート宛てに始まる通信を、LAN の端末の決まったポートへ転送する。XDP の NAT 表の slot を固定で確保する。

```toml
[[port_forwards]]
name = "web"            # 任意
proto = "tcp"           # "tcp" か "udp"
external_port = 6770    # 自分のポートセットのうち、XDP の NAT 表が使うポート（学習用の値）
internal_ip = "192.168.1.10"
internal_port = 8080
enabled = true          # 既定 true
```

- **外側ポートは、自分のポートセットのうち、XDP の NAT 表が使うポートからしか選べない**（MAP-E では、ほかのポートは自分に届かない。通常経路に残したポートも使えない）。使えるポートの一覧は `mapex port-forwards --json` の `xdp_ports` に出る（契約者固有の値なので、リポジトリと記録に書かない）
- 32 件まで

検査（`mapex config validate`・`mapex run`・`net up` の読み込み）:

- エラー：`proto` が tcp・udp 以外、ポートが 0、32 件を超える、同じ (proto, external_port) の重複（無効の行を含む）、有効な行どうしで同じ (proto, internal_ip, internal_port)、`internal_ip` が家の LAN と `xdp = true` のセグメントのネットワークの外（ルーター自身・ネットワーク・ブロードキャストのアドレスも不可）、`external_port` が割り当ての範囲の外・通常経路に残したポート、プレフィックスが分かっているときに自分のポートセットに無い
- 警告：プレフィックスをまだ受け取っていない（自分のポートセットかどうかを判定できない）、`mode = "fallback"`（ポート開放は効かない）
- プレフィックスが変わって PSID が変わると、それまでの外側ポートは自分のポートセットから外れる。`mapex run` は、外れている行を入れずに、警告を 1 回記録する

動作:

- 戻り方向：固定の slot 宛てなら、外から始まる通信（TCP の SYN を含む）を通し、宛先を `internal_ip:internal_port` に書き換えて LAN へ送る。送信元は制限しない
- 行き方向：端末が `internal_ip:internal_port` から外へ送る通信は、相手に関係なく、開放した外側ポートを使う
- 固定の slot は、タイムアウトの片付け・通常の割り当て・使い回しの対象にならない。XDP が使える外側ポートは、プロトコルごとに、開放の件数だけ減る
- 端末の MAC アドレスは、`mapex run` が近隣の表から読んで NAT 表に入れる。未解決のあいだは ARP を起こし（間隔は 1 秒から 2 倍ずつ延ばし、30 秒まで）、外からのパケットは破棄して数える（`wan_drop_pin_no_l2`）。解決した後は 30 秒ごとに読み直す。解決済みの値を、近隣の表の確認済みでない値（STALE）では書き直さない（端末を入れ替えた後、近隣の表に古い値が残っていることがあるため）。値が違うときは ARP を起こし、確認済みになってから書き直す
- 開放する `internal_ip:internal_port` が、通常の割り当てで別の外側ポートを使っていた場合、その外側ポートは期限を待たずに空きに戻す（その外側ポート宛ての戻りは届かなくなる）
- `name` だけの変更では、入れ直さない（通信もカウンターもそのまま）
- NAT 表の操作に失敗しても、`mapex run` は終了しない。失敗した開放は、警告を記録して次の周期にやり直す

反映と表示:

```sh
# 設定ファイルの [[port_forwards]] を変えた後、mapex run に読み直させる（XDP は載せたまま。リンクは落ちない。NAT 表も消さない）
sudo systemctl reload mapex-run.service
# 状態と、開放ごとのカウンターを表示する（何も変更しない）
sudo mapex port-forwards --config /etc/mapex/mapex.toml
```

- `mapex config apply`（下の「設定の変更」）は、`[[port_forwards]]` だけの変更なら、この読み直しで適用する。動いているルーターでは、`mapex config` を使う。`systemctl reload` はシグナルを送った時点で成功を返すので、`apply` は、動いている NAT 表の固定の割り当てが新しい設定と合うまで待つ（0.2 秒ごとに 5 秒まで）。合わなければ、適用の失敗として元の設定に戻す。確認しない場合：予備の回線に切り替わっているあいだ、プレフィックスが無いあいだ、`mapex run` の表を開けないとき
- 開放を入れる外側ポートを、そのとき使っていた通信は切れる。ほかの通信は続く。外した開放の slot は、空きに戻る
- 設定が読めない・誤りがあるときは、警告を記録して、現在の開放のまま続ける
- **unit（`mapex-run.service` の `ExecReload`）と実行ファイルは、同じ版に更新する**。`ExecReload` の無い unit では `systemctl reload` が失敗する。SIGHUP を扱わない古い実行ファイルに SIGHUP を送ると、`mapex run` が終了する
- 開放ごとの状態：`active`（入っていて、端末の MAC アドレスも解決済み）、`mac_unresolved`、`disabled`、`no_prefix`、`not_in_port_set`、`not_installed`（`mapex run` が動いていない・まだ読み直していない）
- カウンター：開放ごとのパケット数（外から端末へ、端末から外へ、MAC アドレスが未解決で破棄。開放を入れ直すと 0 に戻る）。`mapex stats` には、`nat_pinned_<proto>`（固定の slot の数。`nat_used_<proto>` に含まれる）と `wan_drop_pin_no_l2`

制限:

- TCP と UDP だけ。外側ポートの範囲の指定は無い。送信元の制限は無い
- LAN の端末から、自分の共有 IPv4 アドレスの開放したポート宛ての通信（ヘアピン）は届かない
- 予備の回線に切り替わっているあいだは効かない（XDP の転送を止めているため。切り戻しの後に入れ直す。切り替え・切り戻しとの組み合わせは、testbed で確認していない）
- `xdp = true` のセグメントの端末も指定できるが、確認したのは家の LAN の端末だけである

実機での確認（2026-12-31。管理画面の API 経由）:

- ポート開放 1 件（TCP。転送先は家の LAN の端末）を追加した。差分の影響は読み直しだけで、適用の後、状態は `active`（MAC アドレスも解決済み）になり、確定できた。`mapex-run` は起動し直されず、リンク断は無かった
- 開放した内側のポートから外へ TCP で接続し、固定の slot で往復した（開放ごとのカウンターが増えた）
- 削除 → 適用 → 確定で、固定の slot は 0 に戻った
- 制限つきの unit（管理画面）の中から `mapex port-forwards` が動いた
- 検証器の命令数（実機。カーネル 6.8）：ポート開放の追加の後も、最大は `lan_alloc` の 124,923（上限の約 12.5%）。`wan_ingress` は 63,675

未確認・既知の点:

- **インターネットの側から始まる接続が、開放先に届くこと**（家の LAN の中からは試せない。外の回線の端末が要る）
- UDP の開放の、実機での動作
- 性能への影響（計測していない）
- 既知の点：`pf-check.sh` の [5]（NAT 表が満杯の状態の確認）が、8 回のうち 1 回失敗した（`lan_drop_race` が増えた）。原因は確定した：ポート開放の追加によるものではなく、既存の動作である（期限の切れた slot が片付けの 1 周期のあいだ「片付けの途中」になり、そのあいだに満杯であふれた通信の破棄が、`lan_drop_full_<proto>` ではなく `lan_drop_race` に数えられる。[mapex.md §3](mapex.md) の「既知の制限：片付けの途中の slot」）。本体は変更していない

### 設定の変更（`mapex config`。SSH から）

状態：2026-12-31 に実装した。testbed（`config-check.sh` 74 項目。Docker。systemctl・systemd-run は差し替え）で確認した。実機では、管理画面の API 経由で、適用・確定・自動の戻しを確認した（`mapex-net` 以下すべてを起動し直す適用を含む。下の「管理画面」）。**SSH からの実行は、実機では未確認である**。仕様の正本（JSON の形を含む）は [crates/mapex/systemd/README.md](../crates/mapex/systemd/README.md) の「設定の検査・比較・適用」。

動いているルーターの設定ファイル（`/etc/mapex/mapex.toml`）を変更するときは、ファイルを直接書き換えて unit を起動し直すのではなく、`mapex config` を使う。適用の後、確認時間のうちに確定しなければ、自動で元の設定に戻る（誤った設定で SSH と管理画面に届かなくなった場合のため）。管理画面の「設定の変更」も、同じコマンドを呼ぶ。

| コマンド | 動作 |
|---|---|
| `mapex config validate --file <新しい toml>` | 検査する（何も変更しない）。`mapex run`・`net up` と同じ読み込みの検査と、`net plan` 相当の検査 |
| `mapex config diff --file <新しい toml>` | 現在の設定との差分と、適用の影響（何も変更しない） |
| `mapex config apply --file <新しい toml> [--timeout <秒>]` | 検査 → 現在の設定を控える → 新しい設定を書く → 影響に応じて unit を起動し直す → 確認待ちに入って終了する。`--timeout`（既定 60 秒）のうちに `confirm` が無ければ、自動で元の設定に戻し、同じ方法で起動し直す |
| `mapex config confirm` | 確認待ちの適用を確定する（適用の前の設定を履歴に足す） |
| `mapex config rollback` | 確認待ちの適用を取り消して、元の設定に戻す |
| `mapex config status` | 状態（`idle`・`pending`＝確認待ち・`applying`・`interrupted`＝適用が中断された）と、直近の結果 |
| `mapex config history`・`restore-from-history <n>` | 履歴の一覧（5 世代。1 番が最も新しい）／履歴の設定を適用する（apply と同じく、確認待ちに入る） |
| `mapex config recover` | 確認待ちのまま再起動された場合に、元の設定へ戻す。`mapex-net.service` の `ExecStartPre` が実行する（手で実行する必要は無い） |

- 終了コードは、0＝成功、1＝検査や適用の失敗、2＝使い方の誤り。`--json` を付けると、結果を JSON の 1 行で出力する
- 共通の引数：`--config <現在の設定ファイル>`（既定は `/etc/mapex/mapex.toml`）、`--state-dir <置き場所>`（既定は `/etc/mapex/config-state`）

手順（root で行う。新しい設定のファイルは、ほかの利用者が読めない場所に置く。設定ファイルには契約者固有の値が入るため）:

```sh
# 1. 現在の設定を写して、編集する
sudo install -m 600 /etc/mapex/mapex.toml /root/mapex.new.toml
sudoedit /root/mapex.new.toml
# 2. 検査する（何も変更しない）
sudo mapex config validate --file /root/mapex.new.toml
# 3. 差分と影響を確認する（何も変更しない）。起動し直す unit、リンク断、LAN 側のアドレスの変更、NAT 表の消去が出る
sudo mapex config diff --file /root/mapex.new.toml
# 4. 適用する（確認待ちに入る）。mapex-net 以下すべてを起動し直す変更では、時間を長めにする（管理画面の既定は 180 秒）
sudo mapex config apply --file /root/mapex.new.toml --timeout 180
# 5. 通信と SSH を確認して、時間のうちに確定する（確定しなければ、自動で元に戻る）
sudo mapex config status
sudo mapex config confirm
# すぐに取り消す場合
sudo mapex config rollback
```

- 確認待ちの時間は、unit の起動し直しが終わってから数える
- SSH から実行した場合は、途中で SSH が切れても、適用は最後まで進む。LAN 側のアドレスを変えた場合は、SSH の接続先も変わる。時間のうちに新しいアドレスでつなぎ直して `confirm` を実行する（つなげなければ、自動で元に戻る）
- 確認待ちのあいだは、2 回目の apply を拒否する。確認待ちのあいだに設定ファイルを手で書き換えない（戻すと、控えた設定になる）

どの変更が何を伴うか（影響の判定。変更のあった節・キーごとに範囲を決め、いちばん広いものを使う。判断がつかないものは `mapex-net` 以下すべて）:

| 変更した節・キー | 起動し直すもの | リンク断 | NAT 表の消去 |
|---|---|---|---|
| `[dhcp]`（固定の割り当てを含む）、`[dns] upstream`・`rebind_ok`、`[lan_ipv6] ra` | `mapex-dnsmasq` | 無し | 無し |
| `[ntp]`、`[syslog]` | 設定の断片を置き直して、サービス（chrony・rsyslog）に読み直させる。mapex の unit は起動し直さない | 無し | 無し |
| `[dns] enabled`・`use_for_router` | systemd-resolved の断片の置き直し（変わる場合）と、`mapex-dnsmasq` | 無し | 無し |
| `[snmp] community`・`allow_from` | `mapex-snmpd` | 無し | 無し |
| `[console]` | `mapex-console` | 無し | 無し |
| `[timeouts]`、`[datapath]` の `xdp_mode`・`max_shared_conns`・`wan_spread_cpus`・`wan_spread_queue`・`gc_interval_ms` | `mapex-run` | あり | あり |
| `[notify]` | 無し | 無し | 無し |
| `[[port_forwards]]`（ポート開放） | 無し。`mapex-run` に読み直させる（`systemctl reload mapex-run`） | 無し | 無し（開放する外側ポートを、そのとき使っていた通信だけが切れる） |
| 上のどれでもないもの：`[interfaces]`・`[roles]`・`[map]`・`[lan]`・`[lan_ipv6]`（`ra` 以外）・`[services]`・`[[segments]]`・`[[routes]]`・`[[forward_rules]]`・`[backup]`・`[snmp]`（上の 2 つ以外）・`[datapath]` の `mode`・`reserved_ports`・`mss`・`tunnel_mtu` | `mapex-net` 以下すべて（`mapex-run`・`mapex-dhcpcd@`・`mapex-dnsmasq`・`mapex-snmpd`・`mapex-console` などのうち、新しい設定で使うもの） | あり（変更の前後のどちらかが `mode = "xdp"` のとき） | あり |

- `[ntp]`・`[syslog]`・`[dns] enabled`・`use_for_router` を断片の置き直しだけで適用するのは、断片のほかの `net up` の手順（アドレス、経路、nftables など）が、変更の前後で同じ場合だけである。違う場合は `mapex-net` 以下すべてになる
- `mapex-run` の起動し直しでは、WAN と LAN のリンクが落ちる（§6 の「リンクが落ちる回数」）。実機では、WAN のリンクが落ちるとプレフィックスが一度無くなり、取得し直すまで転送が止まった（2026-12-31）。対応として、フックがプレフィックスを保持する修正を入れた（§6 の「リンクが落ちる回数」の下。実機に導入済み。起動し直し 1 回で、通信の停止は約 7 秒＝1 回の値）
- `mapex-net` を止めると、その下の unit（`mapex-console` を含む）も止まる
- データパスの切り替え（`[datapath] mode`）も、この経路で行う（`mapex-net` 以下すべて）

適用の動作:

- 確認待ちのタイマーは、`systemd-run` の一時的な timer unit（`mapex-config-rollback`）で、呼び出し元（SSH、管理画面）が終わっても動き続ける。**タイマーは、unit を操作する前に「確認待ちの時間＋180 秒」で仕掛け**、適用が終わったら確認待ちの時間で仕掛け直す。適用のプロセスが途中で終わっても、最初のタイマーが元の設定に戻す。タイマーを仕掛けられなければ、何も変更せずにエラーで終わる
- 途中の失敗（unit の起動の失敗など）：その場で元の設定に戻し、同じ方法で起動し直す。確認待ちにはしない（終了コード 1）
- 元の設定に戻すとき：unit は、適用の前の状態へ戻す。適用の前に `mapex-net` が動いていたなら、いま止まっていても起動する。適用の前に `mapex-console` が動いていたなら、戻した後に必ず起動する
- `mapex-net` が動いていないときは、設定ファイルだけを置き換える（確認待ちには入る）
- 再起動：確認待ちのタイマーは再起動で消える。起動時に `mapex-net.service` の `ExecStartPre`（`mapex config recover`）が、元の設定へ戻してから `net up` を始める
- 適用のプロセスが強制終了された場合：`status` は `interrupted` を返す。`mapex config rollback` で、控えた設定に戻す（`confirm` はできない。次の `apply` と、起動時の `recover` も、先に元へ戻す）
- 状態の置き場所は `/etc/mapex/config-state`（権限 700、中のファイルは 600）：確認待ちの印、控えた設定、直近の結果、履歴、ロック。履歴は、確定のたびに、適用の前の設定を足す（取り消し・時間切れ・失敗では増えない）

`--lock-paths`（`apply`・`restore-from-history`・`diff`）:

- 付けると、下のキーが現在の設定ファイルと違う（追加・削除・変更のどれか）場合に、何も変更せずにエラーにする。これらの値は、`net up`・unit が root でそのまま実行するコマンドと、root で書き込み・削除・読み取りを行うファイルの場所になるためである
- 対象のキー：`[services]` のすべて、`[syslog] fragment`・`restart`、`[snmp] dir`、`[map] prefix_state`、`[backup] state`
- 管理画面からの適用は、常に付けて呼ぶ（管理画面にログインできる人が、設定の置き換えで、任意のコマンドの実行・任意のファイルの上書きを行えないようにするため）。SSH からの適用（付けない場合）は、これらのキーも変更できる。**これらのキーは、SSH から変更する**

制限:

- WAN の IF 名を変えた場合、`mapex-dhcpcd@<IF>` の自動起動（enable）の付け替えは行わない（起動・停止だけ。再起動の後も使うには、手で `systemctl disable`・`enable` する）
- 戻す処理も失敗した場合：unit が止まっていることがある。`systemctl status 'mapex-*'` で確認して、手で起動する。設定ファイルを書けなかった場合は、`status` が `interrupted` になる（原因を除いてから `mapex config rollback` をやり直す）
- 差分は設定ファイルの文字の比較で、既定値と同じ値を書き足した場合も差分になる

未確認:

- SSH からの `mapex config` の実機での実行
- LAN 側のアドレスの変更、適用の失敗時（unit の起動の失敗）の戻し、適用の途中での中断
- `ExecStartPre` の `recover`（確認待ちのままの再起動）の、実機の systemd での動作

### 管理画面（mapex console。`[console]`。既定は無効）

状態：2026-12-31 に、読み取り・診断・ログインと、設定の変更（保留・適用・確定）を実装した。2027-01-01 に、システム診断（下の「システム診断」）を加えた。testbed（`console-check.sh` 170 項目。Docker、veth だけの構成）で確認した。セグメント・静的経路・セグメント間の規則・ポート開放の編集も、実機に導入済みである（2026-12-31）。実機に導入済みで、自動起動を有効にしている。実機では、管理画面の API 経由で、設定の適用・確定・自動の戻しを確認した（下の「実機での確認」）。ブラウザーでの表示は確認中である。設計は [docs/design/webui.md](design/webui.md)。

- `mapex serve` が、HTTPS（自己署名証明書）の API サーバーと画面を提供する。`mapex run` とは別のプロセスで、`mapex run` が止まっていても動く（その状態を表示する）
- 設定（`[console]`。`/etc/mapex/mapex.toml` と `/etc/mapex/console.toml` のどちらにも書ける。`mapex run`・`mapex net` は `[console]` を読み飛ばす）

  | キー | 内容 | 既定 |
  |---|---|---|
  | `enabled` | 管理画面を動かす | `false` |
  | `listen` | 待ち受けるアドレス（複数書ける） | ルーターの LAN 側のアドレス |
  | `port` | 待ち受けるポート | 8443 |
  | `hostnames` | アドレス以外の名前で画面を開く場合に、許可する名前 | なし（アドレスでだけ開ける） |
  | `check_ipv4` | システム診断の、IPv4 の疎通の宛先 | `[backup] monitor_target`（あれば）。無ければ `8.8.8.8` |
  | `check_ipv6` | システム診断の、IPv6 の疎通の宛先 | `2001:4860:4860::8888` |
  | `check_name` | システム診断の、名前解決で引く名前 | `example.com` |

- unit：`mapex-console.service`。`mapex-net` の後に起動する。`[console]` が有効でなければ起動しない（失敗にもならない）

導入の手順（`[console]` を書いた後。root で行う）:

```sh
# 1. 置き場所を作る（証明書・鍵・パスワード・保留中の設定・セッションの保存。無いと、unit が起動に失敗する）
sudo install -d -m 700 /etc/mapex/console
# 2. 管理者パスワードを設定する（/etc/mapex/console/passwd、権限 600。10 文字以上）
sudo mapex serve passwd
# 3. unit を置いて起動する
sudo install -m 644 crates/mapex/systemd/mapex-console.service /etc/systemd/system/
sudo systemctl daemon-reload
sudo systemctl start mapex-console.service
# 動作を確認した後、再起動後も起動するようにする
sudo systemctl enable mapex-console.service
```

- 証明書は、最初の起動で `/etc/mapex/console/` に生成する（自己署名。期限が近づいたときと、待ち受けるアドレスを変えたときに作り直す）。ブラウザーでは、最初に証明書の警告が出る
- パスワードを設定していなくても unit は起動するが、ログインできない
- パスワードの以前の置き場所（`/etc/mapex/console.passwd`）のファイルは、新しい置き場所に一度も書いていないあいだだけ読む（以前に導入した環境は、そのままで動く）。画面か `mapex serve passwd` で変更すると、新しい置き場所に書き、以後は以前のファイルを読まない。`mapex serve passwd` は以前のファイルも消す。**画面から変更した場合は、以前のファイルが残るので、手で消す**：`sudo rm -f /etc/mapex/console.passwd`
- 画面は `https://<ルーターの LAN 側のアドレス>:8443/` で開く
- 設定の変更を使うには、`mapex-net.service` も、`ExecStartPre`（`mapex config recover`）の入った版にする

読み取り・診断:

- ログイン、13 画面の読み取り（概要、NAT テーブル、接続機器、統計、インターフェース、MAP-E 設定、LAN、ファイアウォール、ポート開放、通知、システム診断、通信の診断、システム）
- 状態の更新の配信（SSE）、通信の診断（ping・traceroute・DNS を手で実行する。2027-01-01 に、画面の名前を「診断」から変えた）、ログの表示、設定ファイルのダウンロード（秘密の値は伏せる）

システム診断（2027-01-01 の追加）:

- ルーターが正常に、安全に動いているかを、画面（「ツール」の「システム診断」）から点検する。何も変更しない
- 項目は 26 個で、動作（13）・ホスト（7）・セキュリティ（6）の 3 区分に分かれる。設定に応じて出す（NAT 表・NIC の設定・起動オプションは `mode = "xdp"` のときだけ、予備の回線は `[backup]` が有効なときだけ）。`mode = "xdp"` で `[backup]` が無ければ 25 項目、`mode = "fallback"` で `[backup]` が無ければ 22 項目になる

  | 区分 | 項目 |
  |---|---|
  | 動作 | mapex のサービス（unit）、データパス（XDP）、プレフィックス、IPv4 の疎通（トンネル越し）、IPv6 の疎通、名前解決、時刻の同期、ip rule と nftables のテーブル、WAN・LAN のリンク、NAT 表、NIC の設定（LRO・RSS）、予備の回線、設定の適用の状態 |
  | ホスト | ディスクの空き、メモリー・負荷、OS の更新、自動更新、再起動の要否、起動オプション（IOMMU）、管理画面の証明書 |
  | セキュリティ | WAN 側から届く待ち受け、SSH の設定、管理画面の待ち受けとパスワード、秘密の値を持つファイルの権限、カーネルの設定（sysctl）、トンネルから入る転送の制限（nftables） |

- 「トンネルから入る転送の制限（nftables）」は、2027-01-01 に足した項目である（それまでは 25 項目で、セキュリティは 5）。nftables の forward に、トンネルの IF だけを条件にした破棄の規則（`forward_tunnel_dropped` に数える規則。下の「ルーター自身宛ての通信の制限」の「トンネルから届く転送」）が無ければ異常になる。その規則より前に、トンネルから入る転送を通す、設計に無い規則があっても異常になる（応答だけを通す規則は設計どおり）。正常のときは、`forward_tunnel_dropped` の値を出す。異常のときの対処は、`mapex-net` の起動し直し（実行ファイルが古い場合は、更新してから）
- 項目ごとに、状態（正常・注意・異常・確認できない）、判断の理由、対処を出す。判断の基準の表は [crates/mapex/systemd/README.md](../crates/mapex/systemd/README.md) の「システム診断」
- 実行：画面を開くと 1 回実行する。「もう一度実行」で実行し直す。全体の上限は 15 秒で、終わらなかった項目は「確認できない」になる。同時の実行は 1 つである（実行中の 2 回目は断る）
- API：`POST /api/v1/selfcheck`（実行して結果を返す）、`GET /api/v1/selfcheck`（直近の結果と、実行中かどうか）、`GET /api/v1/selfcheck/report?format=text|json`（結果のダウンロード）
- 直近の結果は、管理画面のプロセスのメモリーに持つ（管理画面を起動し直すと消える）。概要の画面に、直近の結果の要約を 1 行で出す
- 結果に、契約者固有の値（プレフィックス、CE アドレス、共有 IPv4 アドレス、WAN 側のアドレス）と、秘密の値（パスワードのハッシュ、community）を入れない（結果をダウンロードして人に渡すことがあるため）
- 疎通の宛先は、上の表の `check_ipv4`・`check_ipv6`・`check_name` で変えられる
- 「導入時のままの管理者パスワード」は判定できない（既定のパスワードが無く、最初も `mapex serve passwd` で設定するため）。パスワードのファイルが 365 日より古ければ、注意にする

設定の変更（保留・適用・確定）:

- 管理画面は、設定ファイルを自分で書かない。unit も自分で起動し直さない。画面で変更した内容は保留（`/etc/mapex/console/pending.toml`、権限 600）に置き、上の `mapex config` を呼ぶ。適用・確定・戻しは `systemd-run` 経由で実行する（unit の制限の外で動き、管理画面が止まっても続く）
- 操作の流れ
  1. 画面の編集欄で値を変え、「変更を適用」を押す。変更が保留に登録される（検査の誤りは、項目ごとに画面に出る）
  2. 差分と影響（起動し直す unit、リンク断、LAN 側のアドレスの変更、NAT 表の消去）のダイアログを確認し、確認時間を選んで適用する
  3. 画面の上部に、残りの秒数と「確定」「元に戻す」が出る。通信を確認して「確定」を押す
  4. 確定しないまま時間が過ぎると、自動で元の設定に戻る。変更の内容は保留に残る
- **確認時間は、60・120・180・300 秒から選ぶ。既定は 60 秒で、`mapex-net` 以下すべてを起動し直す適用は 180 秒**
- 編集できる範囲と、表示だけの範囲

  | 範囲 | 内容 |
  |---|---|
  | 画面から編集できる | `[lan] address`、`[dhcp]`（固定の割り当てを含む）、`[dns]`（DNS リバインディングの対策の例外のドメイン `rebind_ok` を含む＝2027-01-01 の追加。「LAN」の画面の DNS の中継の編集。使える文字は英数字と `-` `.` `_` だけ）、`[lan_ipv6]`、`[ntp]`、`[datapath] mode`（データパスの切り替え）、`[timeouts]`、`[syslog]`、`[snmp]`（community は書き込みだけで、画面にも差分にも出ない） |
  | 画面から編集できる（2026-12-31 の追加。実機に導入済み） | `[[segments]]`・`[[routes]]`（「インターフェース」の画面）、`[[forward_rules]]`（「ファイアウォール」の画面。並べ替えができる）、`[[port_forwards]]`（「ポート開放」の画面）。一覧の全体を置き換える（その節の中のコメントは残らない） |
  | 画面から編集できない（SSH から `mapex config` で変更する） | `[roles]`、`[map]`（MAP ルール）、`[backup]`（予備の回線）、`[console]` |
  | 未実装（画面では「未実装」と表示する） | DHCPv6、通知のうち SNMP の trap・メール・Webhook、管理用の IF での待ち受け |

- 保留は 1 つである。2 つの画面から同時に編集した場合は、後からの変更・適用を断る。確認待ちのあいだは、変更・適用・復元を受け付けない
- 適用で `mapex-net` が起動し直されると、管理画面も一度止まる。ログイン中のセッションは保存してあるので、起動し直した後も、ログインし直さずに同じ画面から確定できる。**LAN 側のアドレスを変えた場合は、新しいアドレスで開いてログインし直してから確定する**
- 確認待ちのあいだは、ログインの前の画面にも、確認待ちであることと残りの秒数が出る
- 適用のプロセスが強制終了された状態では、画面は「適用が中断された」と「元に戻す」だけを出す
- **復元（設定ファイルのアップロード、履歴からの復元）**は、保留に登録するだけで、ほかの変更と同じ流れ（差分の確認 → 適用 → 確定）で適用する。設定の全体の置き換えなので、次の制限がある
  - **登録に、現在のパスワードの入力が要る。その保留の適用にも、現在のパスワードの入力が要る**（保留を編集した後・元に戻した後も、保留を破棄するまで同じ）
  - root が実行するコマンドと、読み書きするパスのキー（上の `--lock-paths` の対象）と `[console]` は、現在の設定の値のままにする（アップロード・履歴の値は捨て、警告を差分の画面に出す）
- 保守：管理者パスワードの変更、`mapex run` の起動し直し、本体の再起動。どれも現在のパスワードの入力が要る
- 危険な操作（適用・確定・戻し・復元・パスワードの変更・起動し直し・再起動）は、journald に記録する（操作の種類と送信元。値は書かない）

セキュリティ:

- 認証：管理者パスワード 1 つ（argon2id）。セッションは Cookie で、操作が無いまま 30 分、またはログインから 12 時間で切れる。変更系の API は、CSRF トークンと Origin を検査する。パスワードのファイルが変わると、全セッションを破棄する
- 試行の制限：同じ送信元から 10 分のうちに 5 回失敗すると、5 分のあいだ受け付けない。全体の失敗が 20 回に達すると、応答を 2 秒遅らせる
- Host の許可リスト：待ち受けるアドレス:ポートと、`hostnames` の名前以外で届いたリクエストは拒否する（421）
- 接続数の上限：同時の接続は全体で 64、送信元ごとに 16。HTTP/1 のヘッダーの読み取りは 10 秒まで
- 待ち受けは LAN 側だけ：全アドレス（`0.0.0.0`・`::`）と、WAN 側の IF（WAN・トンネル・予備の回線）のアドレスは、設定のエラーにする。nftables は、管理用の IF では管理画面のポートを通していない
- unit は、書き込める場所を `/etc/mapex/console` だけに制限している（`ProtectSystem=strict`）。画面からの入力を引数に渡すのは、診断だけである（設定の変更は、検査を通したファイルの場所を `mapex config` に渡す）
- 管理画面からの差分と適用は、`mapex config` に常に `--lock-paths` を付けて呼ぶ

実機での確認（2026-12-31）:

- `mapex-console.service` を導入し、有効にした（LAN 側のアドレスの 8443 番。設定は `/etc/mapex/console.toml`）。家の LAN の端末から HTTP/2 でログインし、すべての API が 200 を返した。再起動の後も応答した
- 設定の変更（管理画面の API 経由）
  - 制限つきの unit の中から、`systemd-run` 経由で適用・確定を呼べた。`/etc/mapex/config-state` を読めた
  - DHCP のリース時間の変更：適用して確定せずに待つと、58 秒後に自動で元に戻った（1 回の値。起動し直されたのは `mapex-dnsmasq` だけ）。適用 → 確定と、元の値に戻す適用 → 確定も成功した。履歴は 2 世代、操作の記録あり、失敗した unit は 0
  - ICMP のタイムアウトの変更（`mapex-run` の起動し直し。リンク断と NAT 表の消去を伴う）：適用して確定せずに待つと、59 秒後に自動で元に戻った（1 回の値）。戻した後に、IPv4・IPv6 の通信が復帰した
  - データパスの切り替え（`mapex-net` 以下すべての起動し直し。各 1 回の値。通信の停止は、家の LAN の端末からの IPv4 の ping で計測）
    - xdp → fallback を適用して確定しない：確認時間 180 秒の後に、自動で xdp に戻った。通信が止まったのは、適用で約 18 秒、戻しで約 10 秒。戻した後、unit はすべて active、失敗は 0、XDP が載り、`ip rule` があった
    - xdp → fallback を適用 → 管理画面が起動し直された後に、同じセッション（ログインし直さない）で確定できた。通信が止まったのは約 14 秒
    - fallback → xdp を適用 → 確定。通信が止まったのは約 16 秒
    - 通常経路（fallback）だけの状態でも、端末の IPv4 の通信が通った
  - ポート開放の追加・削除（`mapex-run` の読み直しだけ。リンク断なし）：上の「ポート開放」の「実機での確認」
- システム診断（2027-01-01。1 回。項目を足した版を導入し、`mapex-console` だけを起動し直した後）：制限つきの unit の中から、すべての項目を点検できた（「確認できない」は 0）。25 項目（`mode = "xdp"`、`[backup]` なし）で、所要は 1.0 秒。結果は、異常 0・注意 2・正常 23 だった。注意の 2 つは、未適用のセキュリティの更新と、以前の置き場所に残っているパスワードのファイルである。足した項目（トンネルから入る転送の制限）は正常だった。実機でのビルドでは、単体テスト 199 件が成功した。項目を足す前の版（24 項目）でも 1 回実行し、異常 0・注意 2（同じ 2 件）・正常 22 だった
- 管理者パスワードの値は、リポジトリに書かない

未確認:

- LAN 側のアドレスの変更の後の、新しいアドレスでの確定。待ち受けの変更での起動し直し
- 適用の失敗時（`mapex-net` の起動の失敗）の戻し、適用の途中での中断と、再起動時の `recover`
- セグメント・静的経路・セグメント間の規則の編集の適用（実機では、増設するカードが無いため未確認。testbed でも保留と差分までである）
- ブラウザーでの表示・ログイン・編集（実際のバックエンドにつないだ状態。確認中）
- 画面からの `mapex run` の起動し直しと、本体の再起動（実物）
- `[ntp]`・`[syslog]`・`[dns]` の変更（設定の断片の置き直しだけになる適用）
- HTTP/2 の keep-alive と、ヘッダーの読み取りのタイムアウトで接続が切れること（設定を入れただけ）
- traceroute の実行（実機にあるのは tracepath。tracepath は待つ時間を指定できない）
- セグメント・予備の回線・`[syslog]`・`[snmp]` を有効にした設定での API の内容、IPv6 のアドレスでの待ち受け、物理ポートを使う構成の testbed

### 経路

- main の経路表の既定の経路は変更しない（管理用のネットワーク向けの既定の経路を変えないため）
- `[[segments]]`・`[[routes]]` を書いた場合は、セグメントの接続経路と静的経路が main の経路表にも入る（上の「家の LAN 以外のセグメント、静的経路、セグメント間の転送」の節）。セグメントのサブネット・静的経路の宛先が、管理用の IF に付いているサブネットと重なる設定は、`net up` がエラーにする（同じ節）
- 専用の経路表（100）に `default dev map0` を入れ、`ip rule` を 2 つ追加する
  - LAN の IF から来た通信（優先度 1000）
  - ほかに経路が無い場合の、ルーター自身の通信（優先度 32800。main の後）
- LAN から管理用のネットワークへは届かない

### ルーター自身宛ての通信の制限（`inet mapex_fw`）

| 対象 | 通す通信 | それ以外 |
|---|---|---|
| WAN の IF | 近隣探索、RA、ICMPv6 のエラー、DHCPv6 クライアント宛て（UDP 546）、BR からの IPv4-in-IPv6 | 破棄。SSH も破棄する。ping（echo request）にも応答しない（設定での切り替えは未実装） |
| トンネルから届く、ルーター自身宛ての新しい通信 | なし | 破棄 |
| 管理用の IF | SSH（TCP 22）、ping、近隣探索など、DHCP クライアント宛て（UDP 68・546） | 破棄。`[snmp]` が有効なときは、UDP 161 も通す。管理画面（TCP 8443）は通していない（管理画面の待ち受けは LAN 側だけ） |
| LAN 側 | 制限しない | — |

- 確立済みの通信の戻りは、どの IF でも通す。BR とのトンネルの外側のパケットは conntrack の対象にしない
- 転送：管理用の IF との間、WAN の IF との間（トンネルを通らないもの）は破棄する
- **トンネルから届く転送（2027-01-01 の追加。testbed で確認。実機に導入済み）**：応答（established・related）だけ通し、それ以外は破棄する（カウンター `forward_tunnel_dropped`）。LAN から始まった通信の戻りは通る
  - 理由：XDP を載せていないあいだ（`mode = "fallback"`、`mapex run` の停止中・起動の前）に、外から LAN の端末宛てに始まる通信が、通常経路でそのまま転送されていた（セキュリティの点検での指摘）
  - 確認：testbed の `net-check.sh`（49 項目）で、BR のアドレスを送信元にした IPv4-in-IPv6 の UDP と TCP の SYN が端末に届かず、カウンターに数えられること、LAN から始まった UDP・TCP の戻りは通ることを見た（修正の前は届いていた）
- **実機への導入（2027-01-01。トンネルから届く転送の制限、DNS リバインディングの対策、chrony の断片の `allow` の限定。1 回の値）**
  - 実機でのビルドで、単体テスト 197 件が成功した。実行ファイルを更新し、`mapex-net` を起動し直した（ほかの unit も一緒に起動し直る）。家の LAN の端末の IPv4 の通信が止まったのは約 17 秒
  - 起動し直しの後：6 個の unit（net・run・dhcpcd@・dnsmasq・console・chrony）が active で、失敗した unit は 0
  - nftables の forward に `forward_tunnel_dropped` の規則が入った（カウンターは 0）
  - chrony の断片は、`binddevice` と、家の LAN のネットワークの `allow` と、`allow ::/0`（セグメントなし・`[lan_ipv6]` が有効の形）。`chrony.service` は、起動し直しから約 45 秒で上流と同期した（起動し直しの直後は未同期）
  - dnsmasq の設定に `stop-dns-rebind`・`rebind-localhost-ok` が入った
  - 端末からの IPv4・IPv6、DNS の解決、家の LAN の端末からの NTP の応答、管理画面の応答を確認した。NAT の破棄（`lan_drop_full_*`・`lan_drop_race`）は 0
  - 未確認：実機で、外から始まる通信が破棄されること（`forward_tunnel_dropped` が増えること）。理由：実機は XDP で動いていて、外から届くパケットは XDP が先に処理する。通常経路の forward の規則に届くのは、`mode = "fallback"` のときと、`mapex run` の停止中だけである
  - 未確認：実回線の上流がプライベートアドレスを答える名前への影響（家の LAN の端末で問題が出たという報告は無い）

## 9. 未確認・未対応の点

- プレフィックスの取得で、実回線では未確認の点
  - DNS サーバー（オプション 23）の要求を加えた option-request での取得（§4）
  - 更新（T1 は 7200 秒で、試験接続の時間内には来なかった）
  - Reconfigure（サーバーからの再設定の要求）が来るかどうかと、dhcpcd が受けたときの動作
  - プレフィックスが変わった場合の動作（試験接続では、現ルーターと同じプレフィックスが配られた）
- LAN 側のサービス（§8）：unit の systemd での動作、実機のホストでの `chrony.service` の起動し直しと上流との同期、ホスト上での `systemd-resolved` との同居、実回線の上流の DNS、実際の端末での受け取り
- 予備の回線への切り替え（§8）：実際の予備の回線の機器、unit の systemd での動作は未確認
- ログの転送と SNMP（§8）：実機のホスト（unit、`rsyslog.service` の起動し直し）では未確認
- 入れ替えの後の管理用ポート（2026-12-30 決定）：ケーブルを抜き、SSH は家の LAN の側から行う。管理用ポートは、固定のアドレスを付けた予備の口として残す。家の LAN のネットワーク・ルーターのアドレス・DHCP の範囲と固定の割り当ては、現ルーターと同じ値にする（値は実機の設定ファイルにだけ書く）。手順の詳細は作成中
- 入れ替えの手順、戻す手順、2 回目の試験接続の確認事項は §10 にある（実施は未）
- 管理用の IF の ARP の設定と gratuitous ARP（§8）：端末が切り替わるまでの時間は未確認
- 完全な入れ替えに必要なこと：引き継ぐ機能のうち入れ替えの条件のもの（機能 1〜4。どれも実装済み）の実機での確認（[mapex.md §7](mapex.md)。2 回目の試験接続で行う）、入れ替えの実施、自動起動の有効化。LAN 側のアドレスは、現ルーターと同じ値にする（2026-12-30 決定）。入れ替えは、増設するカードの到着を待たず、X540 だけ（WAN・家の LAN・管理用）で行う（2026-12-28 決定）。家の LAN 以外のセグメント・静的経路・予備の回線は、カードが届いてから加える

### 状態を採取するスクリプト

- `crates/mapex/systemd/collect-state.sh` は、実機の状態（unit とログ、`mapex prefix show`・`mapex stats`、dhcpcd のリース、経路、nftables のカウンター、NIC）を採取し、1 つのディレクトリ（既定は `/var/log/mapex-trial/<日時>-<ラベル>`。root だけが読める権限）に残す。実回線での試験接続の記録用である
- 既定では表示コマンドだけを実行し、設定を変更しない。`-a` でルーター自身からの ping、`-p <秒>` で WAN の IF の DHCPv6・ICMPv6 のパケットの取得を加える。出力には契約者固有の値と環境固有の値が入るので、リポジトリ・handoff に貼らない
- testbed で実行を確認した。実機に導入済みで、試験接続の記録に使った。記録は実機に残してあり、リポジトリには入れない
- 既知の制限：使い回しの通信が無くなった slot の「使い回し中」の印は、持ち主の通信が片付くまで残る（[mapex.md §3](mapex.md)）。EIM と使い回しには影響しない
- WAN 側の受信の振り分け（`[datapath] wan_spread_cpus`）は、指定したときだけ有効である。既定は振り分けなしである。指定する場合は、振り分け先を 2 個以上にし、受信の CPU を含めない（振り分け先 2 個で、戻り方向は約 330 万から約 565 万パケット/秒になった。条件と値は [bench/fwd/README.md](../bench/fwd/README.md)）。cpumap のキューが満杯でカーネルが破棄した数は `wan_spread_drop_queue` に数える（キューの長さは `[datapath] wan_spread_queue`、既定 2048）。渡した先の CPU でカーネルが処理できずに破棄した数は数えていない
- ネイティブ IPv6 の転送（LAN の端末の IPv6）は、`[lan_ipv6]` を有効にしたときだけ行う（§8）。既定では、`net up` は IPv6 の転送を有効にしない。RA の送信と DNS の中継は、LAN 側のサービス（§8）で行う
- 家の LAN 以外のセグメント（§8）：増設するカード（igb・igc）でのネイティブ XDP と REDIRECT、LAN 側が物理ポートの構成での確認は未実施
- 管理用の IF で管理画面を受けるルール（管理画面の待ち受けは LAN 側だけ）、WAN 側の ping への応答の設定
- 2 回目の試験接続で見つかった問題 3 点の修正と、`ip rule` の入れ直し（§10.7・§10.1）：Docker の testbed で確認した。実機・systemd での動作（`ExecStopPost`、`KillMode=mixed` を含む）は未確認
- IPv6 の conntrack が有効になる（`inet` のテーブルのため）。通常経路の性能への影響は未計測
- §3 の表の「未確認」「未決」の項目

## 10. 現ルーターとの入れ替え（X540 だけで先に行う。2026-12-30 の手順）

状態（2026-12-31）：**`mapex-swap` での切り替えまで実施し、実機が家の LAN のルーターとして動いている**（結果は §10.7）。netplan の変更（§10.1）と自動起動の有効化も、同じ日に実施した。unit を有効にした状態での再起動も 1 回確認した。管理用のケーブルを抜くことは未実施である。以下の §10.1〜§10.6 は、準備の段階（2026-12-30）に書いた内容である。testbed の `swap-check.sh`（33 項目）で入れ替えの後の構成に当たる状態を、`swapauto-check.sh`（24 項目）で切り替えを自動で進めるスクリプトを確認した（§10.3）。現在の `/etc/mapex/mapex.toml` は、入れ替え用の設定（§10.4 の形）の内容である。実機の実行ファイルは、この節の内容が入った版に更新済みである（2026-12-30）。

入れ替えの構成（2026-12-28・30 の決定。[mapex.md §6・§7](mapex.md)）:

- 増設するカードの到着を待たず、X540 だけ（WAN・家の LAN・管理用）で行う。条件は機能 1〜4。別のルーターの先のセグメントへの経路と、予備の回線は、カードが届くまで使えない。機能 8（ログの転送と SNMP）も、送り先・読み出し元が別のルーターの先のセグメントにあるため、カードが届いてから使う
- 入れ替えの後は、管理用のポートのケーブルを抜く。SSH は家の LAN の側（ルーターの LAN 側のアドレス）から行う。管理用のポートは、固定のアドレスを付けた予備の口として残す
- 家の LAN のネットワーク・ルーターのアドレス・DHCP の範囲と固定の割り当ては、現ルーターと同じ値にする（値はリポジトリに書かない。実機の設定ファイルにだけ書く）
- この節では、作業を 2 つの役割に分けて書く：「操作する人」は SSH で実機を操作し、「ケーブルの作業をする人」はケーブルをつなぎ替える

手順の要点（2026-12-30 の見直しの結果）:

- 実機の管理用の IF の固定アドレスは、現在、家の LAN と同じサブネットにある。管理用の IF と LAN の IF を、同じサブネットで同時に有効にしない（`mapex net up` がエラーにする。§10.2）
- 操作する人の端末は家の LAN の中にあり、家の LAN のケーブルを現ルーターから抜くと、mapex が転送を始めるまで操作する人は操作できない。そのため、ケーブルの作業の前に操作する人が実機に仕掛けておき（`mapex-swap arm`）、ケーブルをつなぎ替えた後は実機だけで進む。スクリプトは、管理用の IF を無効にして mapex を起動し、インターネットへの到達を判定する。成功しなければ、実機が自動で元の状態に戻る。成功した後も、家の LAN のケーブルを現ルーターへ戻せば、自動で戻る（§10.5）
- ケーブルの作業をする人が行うのは、ケーブルのつなぎ替えと、10 分待って判断すること（使えなければケーブルを戻す）だけである（§10.5 の B）
- 管理用の IF のアドレスは、切り替えが済んだ後に、家の LAN と重ならない別のサブネットへ変える（§10.1）

### 10.1 管理用の IF の固定のアドレス：ホストの netplan で付ける（決定。2026-12-31 に実施済み）

- mapex の設定には入れず、ホストの netplan（systemd-networkd）で付ける
- 理由
  - 管理用のポートは、mapex が動いていないときの復旧の口である。家の LAN の IF のアドレスは `mapex net up` が付けるので、`mapex-net` が失敗・停止していると、家の LAN の側からは SSH でつながらない。そのときに使えるのは管理用のポートだけなので、そのアドレスが mapex に依存しない形である必要がある
  - 「ホストのネットワーク設定を mapex が変更しない」という今の境界を変えずに済む
- **実施の結果（2026-12-31）**：下の 4 点を適用した。管理用の IF は、別のサブネットの固定のアドレスだけになり、適用の後は有効である
- **注意（2026-12-31 に分かったこと）**：`netplan apply`（systemd-networkd の再設定）で、systemd-networkd が mapex の `ip rule` を消した（既定で、ほかのソフトウェアが入れた rule を消すため）。XDP の転送は続くが、ルーター自身の IPv4 と通常経路の転送が止まる。実機では、systemd-networkd の設定の断片（`ManageForeignRoutingPolicyRules=no`・`ManageForeignRoutes=no`）を置いて解決し、再適用しても `ip rule` が残ることを確認した
  - **断片の導入**（mapex の unit を起動する前に行う。ホストのネットワークを systemd-networkd（netplan）が設定している場合。実機に導入済み）

    ```sh
    sudo install -D -m 644 crates/mapex/systemd/networkd-mapex.conf /etc/systemd/networkd.conf.d/10-mapex.conf
    sudo systemctl restart systemd-networkd
    ```

    元に戻す手順は [crates/mapex/systemd/README.md](../crates/mapex/systemd/README.md) の「導入の手順」にある
  - **`mapex run` の確認**（2026-12-31 の追加。Docker の testbed で確認）：`mapex run` は 10 秒ごとに、mapex の `ip rule`（`net up`・プレフィックス・予備の回線の分）が残っているかを確認し、消えていれば入れ直して、警告を 1 行記録する。断片が無い場合や、ほかの原因で消えた場合の備えである。止まる時間は最大で約 10 秒
  - 制限：`mapex run` が止まっているあいだと、`mode = "fallback"` では、確認も入れ直しも行わない（断片が要る）。入れ直すのは `ip rule` だけで、経路・トンネル・nftables は確認しない。systemd-networkd が消す動作そのものは、testbed では再現していない（`pd-check.sh` は、rule を消して、入れ直しと警告を見る）
- 変更の前の実機の netplan（読み取りだけで確認。値は書かない）：管理用の IF は固定のアドレスで、既定の経路と DNS サーバーの指定がある。**アドレスは、家の LAN と同じサブネットの中にある**
- 入れ替えのときに変える点（4 点。操作する人が行う）
  1. **アドレスを、家の LAN と重ならない別のサブネットの固定のアドレスに変える**。理由：同じサブネットのまま IF が有効だと、`mapex net up` がエラーにする（§10.2）。変えた後は、家の LAN の端末（操作する人の端末を含む）から管理用のアドレスへは届かない。予備の口を使うときは、そのサブネットのアドレスを付けた機器を直接つなぐ
  2. 既定の経路（`routes`）と DNS サーバー（`nameservers`）を消す。理由：残すと、予備の口のリンクが上がったときに、main の経路表に「届かない中継先への既定の経路」が入り、ルーター自身の IPv4 の通信（chrony の上流、apt）がそちらへ向かって失敗する
  3. `optional: true` を足す（ケーブルを抜いた状態で、起動時に systemd-networkd-wait-online がこの IF を待たないように。netplan の文書による。実機では未確認）
  4. `accept-ra: false` を足す（`[lan_ipv6]` を有効にすると `net.ipv6.conf.all.forwarding=1` になる。RA に頼らない設定にしておく）
  - `ignore-carrier: true` は足さない
- 変える時期：切り替えが済み、家の LAN の側の SSH がつながってから（§10.5 の C の 4）。`netplan try` を使う。**unit を有効にして再起動する前に済ませる**（同じサブネットのままで再起動すると、`mapex-net` がエラーで起動しない。その場合も管理用のポートの SSH は残る）
- 注意
  - `[snmp] listen` に管理用のアドレスを足さない
  - netplan に書いてあるのは管理用の IF だけで、X540 の 2 ポートは systemd-networkd の対象外。`netplan try`・`apply` が、mapex の付けた LAN の IF のアドレスに触れないことは、実機では未確認

### 10.2 管理用の IF と家の LAN を、同じスイッチにつないだときの動作（testbed で確認）

Docker の testbed で、LAN の IF と管理用の IF の両方を「家の LAN のスイッチ」に見立てたブリッジにつなぎ、XDP を載せた状態で確認した結果である。

| 構成 | ARP の応答（端末がルーターの LAN 側のアドレスを引いたとき） | 端末→LAN 側のアドレスの SSH | 端末→DNS の中継 | 端末→インターネット（XDP） | 端末→管理用のアドレスの SSH | 破棄の数 |
|---|---|---|---|---|---|---|
| 同じサブネット、両方有効、カーネルの既定 | **LAN の IF と管理用の IF の両方が応答**。端末は後に届いたほうを覚える（この実行では管理用の IF） | 通る | **応答なし** | **通らない** | 通る | `mgmt_dropped` +1、`forward_dropped` +3、`lan_nat` +0 |
| 別のサブネット、両方有効、カーネルの既定 | 同じく両方が応答 | 通る | **応答なし** | **通らない** | 通る | 同じ |
| 同じサブネット、両方有効、管理用の IF に `arp_ignore=1`・`arp_announce=2` | LAN の IF だけ | 通る | 通る | 通る | 通る | 0 |
| 別のサブネット、両方有効、同じ設定 | LAN の IF だけ | 通る | 通る | 通る | 通る | 0 |
| 同じサブネット、管理用の IF を無効（down。アドレスは残る） | LAN の IF だけ（管理用のアドレスへの ARP にも、LAN の IF が応答する） | 通る | 通る | 通る | 通る（LAN の IF 経由） | 0 |

- 壊れる理由：カーネルの既定では、どの IF も、ホストの持つすべてのアドレスへの ARP に応答する。端末が管理用の IF の MAC アドレスを覚えると、ルーター宛て・インターネット宛ての通信が管理用の IF に届く。管理用の IF には XDP が無く、nftables の「管理用の IF の入力の制限」（SSH・ping だけ）と「管理用の IF との間の転送は破棄」に当たる。**サブネットが違っても、同じスイッチにつながっていれば起きる**
- どちらが応答するかは、届く順で決まるので、端末ごと・時刻ごとに変わる（不定）
- 経路：同じサブネットで両方有効のとき、main の経路表に同じ宛先の接続経路が 2 つ入り、先に入ったほう（管理用の IF）が使われる。ルーター自身から LAN の端末への通信（応答を含む）は、管理用の IF から、送信元が管理用のアドレスで出る（`ip route get` で確認）。同じスイッチにつながっていれば届くが、管理用の IF が別の L2 につながっている・リンクが無い場合は届かない（確認の途中で、管理用の IF の相手を別の名前空間に残した状態になり、端末からルーターの LAN 側のアドレスへの ping・SSH・DNS がすべて通らなかった。インターネットへの通信は XDP で通った）
- 見ていないもの：DHCP の取得（両方有効の構成で）、IPv6、実機、実際のスイッチ

この結果による本体の変更（§8 の「管理用の IF の ARP の設定と、家の LAN との重なりの検査」）:

- `mapex net up` が、管理用の IF に `arp_ignore=1`・`arp_announce=2` を入れる（`net down` で元の値に戻す）。管理用のポートを家の LAN のスイッチにつないでも、ルーターの LAN 側のアドレスへの ARP に、管理用の IF が応答しなくなる
- 家の LAN のサブネットが、有効な管理用の IF のサブネットと重なる場合、`mapex net up` はエラーにして何も変更しない。エラーにする理由：ARP の設定があれば端末の通信は通るが、ルーター自身から LAN への通信が管理用の IF から出る状態は残り、管理用のケーブルを抜いたときに、ルーター自身から LAN の端末へ届かなくなるため

切り替えの方法:

- 採用した方法：切り替えの時点で、管理用の IF を無効（down）にしてから mapex を起動する。ケーブルは抜かなくてよい。操作する人の端末の設定と、ホストの netplan は、この時点では変えない（IF の無効化は、再起動で消える一時の操作である）。この操作と、失敗したときに戻す操作は、スクリプト（`mapex-swap`）が実機だけで行う（§10.5）
- 採用しなかった方法
  - 両方つないだまま起動する：経路が管理用の IF を向く状態が残る。上の検査でエラーにした
  - 管理用の IF を、切り替えの前に別のサブネットへ変える：操作する人の端末から届かなくなる
  - 操作する人が SSH で切り替えを操作し、一定時間で必ず戻すタイマーを置く：操作する人の端末が家の LAN の中にあり、ケーブルの作業の後は操作できない。切り替えに成功していても、操作する人がつなげなかっただけで通信が止まる
- 残る危険と対応
  - 切り替えに失敗する（起動の失敗、到達の判定が通らない）：スクリプトが mapex を止めて、管理用の IF を有効に戻す。それでも管理用の SSH が戻らない場合は、ケーブルの作業をする人が実機を再起動する（unit は有効にしていないので、netplan の設定で元に戻る）
  - 実機で確認済み（2026-12-31）：管理用の IF は、有効に戻すだけでアドレスと経路が元に戻った（スクリプトは、戻らない場合に備えて、控えた値を付ける処理も持つ）
  - 切り替えの直後、家の LAN の端末は、現ルーターの MAC アドレスを覚えている。mapex は、`net up` と `mapex run` で gratuitous ARP を送る（§8）。実際のスイッチと端末で、つながるまでにかかる時間は未確認

### 10.3 testbed での確認（`swap-check.sh`。33 項目。Docker と、実機の名前空間（物理ポートを使う 2 構成。2026-12-30）で確認）

- 管理用の IF がリンクなし・main の経路表に既定の経路なし（固定のアドレスは付いたまま）：`net up`、`mapex run`（XDP を LAN・WAN に載せる）、dnsmasq・snmpd の unit のコマンドが動く。systemd-resolved・chrony・rsyslog の断片が置かれる。LAN の端末は XDP でインターネットへ出られる。**家の LAN の側から、ルーターの TCP 22（確認用の待ち受け）に IPv4・IPv6 でつながる**（XDP を載せた状態）。DNS の中継に届く。snmpd の待ち受けは LAN 側のアドレスだけ。ルーター自身の通信はトンネルを通る。WAN 側からの TCP 22 は破棄して数える
- 管理用の IF にアドレスも無い状態：同じく起動し、通信と SSH が通る
- `net down` で、断片がすべて消える
- 見ていないもの：実物の sshd、systemd（起動の順序、`RuntimeDirectory`、wait-online）、netplan、実物の chronyd・rsyslogd・systemd-resolved（断片を置くところまで）
- 実機のホストの sshd（読み取りだけで確認）：TCP 22 を全アドレス（IPv4・IPv6）で待ち受けている。待ち受けるアドレスを限定する設定は無い。nftables は LAN 側を制限しない。入れ替えの後、LAN 側のアドレスが付けば、そのアドレスでつながる（2026-12-31 に、家の LAN の側からの SSH を確認した）
- 同じスイッチにつないだ状態（§10.2）：同じサブネットで管理用の IF が有効だと `net up` がエラーになる。無効にすると動き、管理用のアドレス宛ての SSH も LAN の IF 経由でつながる。別のサブネットで有効な場合は、ARP の設定が入り、LAN 側のアドレスへの ARP に応答するのは LAN の IF だけ。`net down` で ARP の設定が戻る
- gratuitous ARP：`net up` と `mapex run` が送り、端末の側で、覚えていた MAC アドレスが置き換わる（§8 の「gratuitous ARP」）

切り替えを自動で進めるスクリプトの確認（`swapauto-check.sh`。25 項目。24 項目のときに、Docker と、実機の名前空間（物理ポートを使う 2 構成）で確認。25 項目にした後は Docker だけ）:

- `crates/mapex/systemd/mapex-swap.sh` の、待機・切り替え・判定・監視・戻す、の各段階を確認する。「ケーブルを挿す・抜く」は相手の IF の UP・DOWN で行い、unit の起動・停止は差し替えている
- 見ていないもの：実機のホストでの `mapex-swap`（systemd-run・systemctl・networkctl）、実際の起動にかかる時間（判定の時間の既定 5 分で足りるか）、管理用の IF を無効→有効にしたときにアドレスと経路が戻るか

### 10.4 入れ替え用の設定の形（`/etc/mapex/mapex.toml` への差分。値は実機でだけ書く）

`[interfaces]`・`[roles]`・`[map]`・`[datapath]` は、試験接続のときのまま。足す・変える節：

```toml
[lan]
address = "<現ルーターと同じ、ルーターのアドレス>/<長さ>"

[lan_ipv6]
enabled = true
subnet_id = 1
ra = true

[dhcp]
enabled = true
range_start = "<現ルーターと同じ範囲の最初>"
range_end = "<現ルーターと同じ範囲の最後>"
# lease_secs・domain は、現ルーターに合わせる場合だけ書く

[[dhcp.hosts]]            # 固定の割り当ての数だけ並べる
mac = "<MAC アドレス>"
address = "<アドレス>"
name = "<名前>"

[dns]
enabled = true
use_for_router = true     # ルーター自身の名前解決も、自分の DNS の中継を使う
# upstream は書かない（DHCPv6 で受け取った DNS サーバーを使う）

[ntp]
enabled = true            # serve_lan は既定の true

# [syslog]・[snmp] は書かない（カードが届いてから。下の説明）
```

- ファイルの権限は 600
- `[syslog]`・`[snmp]` は、**カードが届くまで書かない**（2026-12-30 決定）。現ルーターの syslog の送り先と SNMP の読み出し元は、別のルーターの先のセグメント（静的経路の宛先）にあり、カードが届くまで経路が無い。書くと、プライベートアドレス宛ての記録がトンネルへ出る。カードが届いて `[[segments]]`・`[[routes]]` を足すときに、`[syslog]`（`server`）と `[snmp]`（`community`・`allow_from`。`listen` は書かない）を足す。そのとき、ファイルの権限は 600 のままにする
- `[dns] upstream` を書かない形は、実回線で DNS サーバーを DHCPv6 で受け取れることが前提（2026-12-31 の試験接続で、受け取れることを確認した）
- `[backup]`・`[[segments]]`・`[[routes]]`・`[[forward_rules]]` は書かない（カードが届いてから）

### 10.5 入れ替えの手順（ケーブルの作業の後は、実機だけで自動で進む）

前提：操作する人の端末は家の LAN の中にあり、インターネットへの経路は現ルーターだけ。家の LAN のケーブルを現ルーターから抜くと、mapex が転送を始めるまで、操作する人は操作できない。そのため、**ケーブルの作業の前に操作する人が実機に仕掛けておき（`mapex-swap arm`）、ケーブルをつなぎ替えた後は実機だけで進む**。成功しなければ、実機が自動で元の状態に戻る。ケーブルの作業をする人は、操作する人がいなくても、下の「ケーブルの作業」だけで判断できる。

2 回目の試験接続（§10.6）は、この手順の A・B を、戻す前提で行うものである。スクリプト（`mapex-swap`）の動作は [crates/mapex/systemd/README.md](../crates/mapex/systemd/README.md) の「切り替えの自動化」にある。`mapex-swap` は、testbed（`swapauto-check.sh`。24 項目。§10.3）で確認した後、2026-12-31 に実機のホストで実際の切り替えに使い、成功した（§10.7）。

#### A. 準備（回線につなぐ前。操作する人。ケーブルの作業は 1 つだけ）

1. 実機の `/usr/local/bin/mapex`・unit・dhcpcd の設定とフックを main の版に更新する。`crates/mapex/systemd/mapex-swap.sh` を `/usr/local/sbin/mapex-swap`（root、755）に置く
2. `/etc/mapex/mapex.toml` を §10.4 の形（入れ替え用）にする（権限 600）。`mapex net plan` で内容を確認する。この時点では、先頭に「家の LAN のサブネットが、管理用の IF（有効）のサブネットと重なる」のエラーが出る（管理用の IF が有効なため。想定どおり）
3. 起動オプション（`iommu.passthrough=1`）、パッケージ（dnsmasq-base・chrony）を確認する。現在の状態を採取する（`mapex-collect-state`）。netplan のファイルの控えを取る
4. **ケーブルの作業をする人：実機の X540 の 2 つの口を直結しているケーブルを外す**（testbed 用のケーブル。残っていると、仕掛けた時点でリンクが上がり、スクリプトはエラーで終わる）
5. 仕掛ける（管理用の SSH から）

   ```sh
   sudo systemd-run --unit=mapex-swap --collect /usr/local/sbin/mapex-swap arm \
       --lan <LAN の IF> --wan <WAN の IF> --mgmt <管理用の IF> --target <到達を確認する IPv4 アドレス>
   sleep 25; mapex-swap status     # 「armed: … のリンクを待っている」になっていること
   ```

   - `--target` は、インターネットの側の、ping に応答するアドレス（`[backup] monitor_target` に使う予定の値と同じでよい）。複数書ける
   - 既定の時間：リンクを待つのは 60 分（`--wait`）、到達の判定は 5 分（`--judge`）、ケーブルを戻したと判断するのは LAN のリンク断 60 秒（`--down-secs`）
   - 待機中は、X540 の 2 ポートが UP になるだけで、ほかは何も変わらない。60 分のうちにケーブルの作業が無ければ、何も変えずに終わる。取り消すときは `sudo mapex-swap rollback`
6. 操作する人：ケーブルの作業をする人に「ケーブルの作業を始めてよい」と伝える（時刻と、60 分以内に行うことも伝える）

#### B. 切り替え（ケーブルの作業をする人。操作する人は操作しない）

**ケーブルの作業（これだけで判断できる）**

1. ケーブルを、次の表のとおりにつなぎ替える（上から順に。ケーブルは、今使っているものをそのまま使う。家の LAN のケーブルを挿すまで、実機は何もしない）

   | 順 | ケーブル | 抜く口（今つながっている口） | 挿す口（つなぎ替えた後の口） | 反対側の口（動かさない） |
   |---|---|---|---|---|
   | 1 | 回線のケーブル（段階 1 からつないだままなら、作業なし） | 現ルーターの WAN の口 | 実機の X540 の 1 ポート目（`enp1s0f0`。WAN） | ONU の口 |
   | 2 | 家の LAN のケーブル | 現ルーターの LAN の口 | 実機の X540 の 2 ポート目（`enp1s0f1`。LAN） | 家の LAN のスイッチの口 |
   | 3 | 管理用のケーブル | 動かさない | 動かさない（実機のオンボードの口 `enp3s0`） | 家の LAN のスイッチの口 |

   - 順番は、回線を先、家の LAN を後にする（2026-12-31 の変更）。実機は、家の LAN のケーブルが挿さった時点で動き始める

   - X540 の 2 つの口のどちらが 1 ポート目かは、実機の口に付けた印に従う
   - 現ルーターに、家の LAN のスイッチ以外の機器（別のルーター、予備の回線の機器など）がつながっている場合、それらはつなぎ替えない
   - 現ルーターの電源は、入れたままにする
2. **家の LAN のケーブルを挿してから 10 分待つ**。そのあいだに、端末（PC・スマートフォン）でインターネットが使えるかを見る。使えない端末は、Wi-Fi を入れ直す（または LAN ケーブルを挿し直す）
3. 判断
   - **インターネットが使える**：そのままにする。作業は終わり（操作する人が、家の LAN の側から確認を続ける）
   - **10 分たっても使えない**：下の「戻す表」のとおりに、ケーブルを戻す。戻すと、現ルーター経由のインターネットが戻る（端末によっては、Wi-Fi の入れ直しが要る）。実機は、家の LAN のケーブルが抜かれてから約 1 分で、自動で元の状態に戻る。ほかの操作は要らない

   戻す表（上から順に）

   | 順 | ケーブル | 抜く口（今つながっている口） | 挿す口（戻した後の口） | 反対側の口（動かさない） |
   |---|---|---|---|---|
   | 1 | 家の LAN のケーブル | 実機の X540 の 2 ポート目（`enp1s0f1`。LAN） | 現ルーターの LAN の口（元の口） | 家の LAN のスイッチの口 |
   | 2 | 回線のケーブル | 実機の X540 の 1 ポート目（`enp1s0f0`。WAN） | 現ルーターの WAN の口 | ONU の口 |
   | 3 | 管理用のケーブル | 動かさない | 動かさない | ― |

   - 戻してから 5 分たっても、現ルーター経由のインターネットが使えない場合：現ルーターの電源を入れ直す（現ルーターの側の再接続のため）
   - 「10 分」の根拠：到達の判定の時間（5 分）を過ぎると、実機は自動で元に戻る。その後は待っても変わらないので、判定の時間に余裕を足した値にした

**そのあいだの実機の動作**（スクリプト。操作する人は操作できない）

1. LAN のリンクが 5 秒続けて上がるのを待つ（WAN の IF には、次の `mapex-net` の起動まで触れない）
2. 管理用の IF を無効にして、`mapex-net`・`mapex-run`・`mapex-dhcpcd@<WAN の IF>`・`mapex-dnsmasq` を順に起動する（`net up` と `mapex run` が gratuitous ARP を送る）
3. ルーター自身から `--target` への ping が 3 回続けて通れば「成功」として、監視に入る。5 分のうちに通らなければ、自動で戻す（unit を止め、管理用の IF を有効にする）
4. 監視：LAN のリンクが 60 秒続けて落ちたら（＝ケーブルが戻された）、自動で戻す
- testbed の値（実機の名前空間。修正の前。2 本目を挿してから監視に入るまで）：LAN 側が ixgbe の直結の構成で 13 秒、WAN 側が ixgbe の構成で 17 秒。実機のホストでの実際の切り替え（2026-12-31）では、起動の開始から監視に入るまで 22 秒だった（1 回の値。§10.7）

#### C. 成功した後（操作する人。自分の端末から、インターネットが戻っている状態で）

1. 操作する人の端末から、ルーターの LAN 側のアドレス（現ルーターと同じアドレス）へ SSH でつなぐ（管理用のアドレス宛てでも、LAN の IF 経由でつながる。testbed で確認）。`mapex-swap status` と `journalctl -u mapex-swap` で経過を確認する
2. §10.6 の確認事項を確認する
3. 2 回目の試験接続の場合：確認が済んだら、戻す（D）
4. 本番の利用を始める場合：`sudo mapex-swap confirm`（監視を終える）→ unit を有効にする（`systemctl enable mapex-net mapex-run mapex-dhcpcd@<WAN の IF> mapex-dnsmasq`）→ **再起動の前に**、家の LAN の利用者の了解を得て netplan を変える（§10.1 の 4 点。LAN 側の SSH から `netplan try`）→ 再起動して、§10.6 の D を確認する → ケーブルの作業をする人：管理用のケーブルを抜く（実機のオンボードの口と、家の LAN のスイッチの口の両方から外す）→ もう一度再起動して確認する
   - `confirm` の前に再起動すると、監視は消える（unit を有効にしていなければ、mapex は起動せず、管理用の IF は netplan の設定で戻る）

#### D. 戻す（どの段階からでも）

- **ケーブルの作業だけで戻す**（操作する人が操作できない場合を含む）：上の「戻す表」のとおりにケーブルを戻す。`confirm` の前なら、実機は自動で元に戻り、管理用の SSH が使えるようになる
- 操作する人が戻す（LAN 側の SSH から。`confirm` の前でも後でも）：`sudo systemd-run --unit=mapex-swap-back --collect /usr/local/sbin/mapex-swap rollback --mgmt <管理用の IF>`（途中で LAN 側の SSH は切れる）。その後、ケーブルの作業をする人が「戻す表」のとおりにケーブルを戻す。**この順にすると、ケーブルを戻すまで家のインターネットが止まる**ので、通常は、ケーブルの作業をする人がケーブルを戻す方法を使う
- `confirm` の後は、ケーブルを戻しても自動では戻らない。操作する人が操作できない場合は、ケーブルを戻した後で、ケーブルの作業をする人が実機を再起動する（unit を有効にする前なら、netplan の設定で管理用の SSH が戻る。unit を有効にした後は、`mapex-net` が起動して LAN の IF にアドレスが付くが、X540 にケーブルがつながっていないので、家の LAN には影響しない。netplan を変える前なら、管理用の IF が有効で同じサブネットなので、`mapex-net` はエラーで起動せず、管理用の SSH が使える）
- netplan を変えた後に戻す場合：控えに戻して `netplan try` で適用してから、上の手順で戻す
- 戻した後：端末は、DHCP の更新か再接続で現ルーターから受け取り直す（IPv4 のアドレスの範囲は同じ。IPv6 は、実機が配った /64 と既定の経路が、端末に期限まで残る）

#### E. 事前に実機で確認しておくこと（2026-12-31 に実施済み。結果：有効に戻すだけで、アドレスと経路が元に戻った）

管理用の IF を無効→有効にしたとき、systemd-networkd の下でアドレスと経路が戻るかを確認する（スクリプトは、戻らない場合に備えて、控えた値を付ける）。回線につながない状態で、短時間で自動的に戻る形で確認する。下は、確認の方法である。

```sh
# (1) 予備：3 分後に、管理用の IF を有効にして netplan を適用し直す
sudo systemd-run --unit=mgmt-updown-backstop --on-active=3min /bin/sh -c 'ip link set <管理用の IF> up; netplan apply'
# (2) 本体：無効にして 20 秒待ち、有効にして、各時点のアドレスと経路を記録する（SSH は 20〜40 秒切れる）
sudo systemd-run --unit=mgmt-updown --collect /bin/sh -c '
  d=/var/tmp/mgmt-updown; mkdir -p $d; i=<管理用の IF>
  snap() { ip -4 addr show dev $i >$d/$1.addr; ip -4 route show >$d/$1.route; }
  snap before; ip link set $i down; sleep 20; snap down
  ip link set $i up; sleep 10; snap up
  networkctl reconfigure $i; sleep 10; snap reconf'
```

- 見るもの：`down`（無効のあいだ、アドレスが残るか＝残れば、管理用のアドレス宛ての SSH が LAN の IF 経由でつながる）、`up`（有効にしただけで、アドレスと既定の経路が戻るか）、`reconf`（`networkctl reconfigure` の後に戻るか）。`before` と同じになる時点が分かればよい
- SSH が戻らない場合：3 分後に (1) が動く。それでも戻らなければ、ケーブルの作業をする人が実機を再起動する
- 記録には環境固有の値が入るので、リポジトリに書かない。確認の後、(1) の unit が残っていれば止める（`systemctl stop mgmt-updown-backstop.timer`）
- 同じ機会に、`mapex-swap arm` を「ケーブルをつながずに」仕掛けて、待機（`armed`）→ `rollback` で何も変わらずに終わることも確認できる（X540 の直結のケーブルを外した状態で。`--wait 60` を付ける）

### 10.6 2 回目の試験接続の確認事項（[mapex.md](mapex.md) の「未確認」を拾ったもの）

**進め方（2026-12-31 に実施。結果は §10.7）**：2 回目の試験接続を、2 段階で行う。試験接続のあいだは、自動起動は有効にせず、ホストの netplan も変更しない。段階 1 の後は元へ戻した。段階 2 の後は戻さず、そのまま利用を始め、netplan の変更と自動起動の有効化を行った。

| 段階 | 回線のケーブル（ONU の口は動かさない） | 家の LAN のケーブル（スイッチの口は動かさない） | 操作する人の SSH での操作 | 確認するもの |
|---|---|---|---|---|
| 段階 1 | 実機の X540 の 1 ポート目（`enp1s0f0`。WAN）へ | 現ルーターの LAN の口のまま | できる（家の LAN は現ルーターに残る） | 回線の側：DNS サーバー（オプション 23）の要求を加えた設定でのプレフィックスの取得、上流の DNS を受け取れるか、chrony・systemd-resolved（A と、C の大半） |
| 段階 2 | 実機の X540 の 1 ポート目（WAN） | 実機の X540 の 2 ポート目（`enp1s0f1`。LAN）へ | mapex が転送を始めるまで、できない（`mapex-swap` で切り替える。§10.5） | 端末・LAN 側：DHCP・DNS・NTP・IPv4・IPv6、LAN 側が 1G のスイッチでの XDP、端末が新しいルーターへ切り替わるまでの時間、家の LAN の側からの SSH（B と、C の LAN 側の項目） |

- 管理用のケーブルは、どちらの段階でも動かさない
- 2 段階にする理由：操作する人が操作できる構成で、回線の側の未確認の項目を先に確認しておくと、段階 2 が回線の側の理由で失敗する可能性を下げられる
- 段階 1 の手順（実機での起動のしかた）は、この文書には無い。§10.5 は段階 2（と本番の切り替え）の手順である
- 下の各項目の先頭の［段階 1］［段階 2］は、どちらの段階で確認するかを示す（準備の段階の割り当てである）

**A. プレフィックスの取得（操作する人）**

1. ［段階 1］option-request に DNS サーバー（23）を加えた設定（23・82・83）で、プレフィックスを取得できる
2. ［段階 1］`mapex prefix show` に DNS サーバーが出る（DHCPv6 で受け取れるか。受け取れなければ `[dns] upstream` を書く）
3. ［段階 1（PSID・ポート数）と段階 2（`lan_drop_*`）］計算結果（PSID・ポート数）が観測値と同じ。`mapex stats` の `lan_drop_*` が 0

**B. LAN 側（家の LAN の端末と、操作する人）**

1. ［段階 2］端末が DHCP でアドレス・既定の経路・DNS・NTP を受け取る（固定の割り当ての端末は、そのアドレスになる）
2. ［段階 2］端末が RA で番号 1 の /64 のアドレスと既定の経路、DNS サーバーを受け取る
3. ［段階 2］端末から名前解決ができる（IPv4・IPv6 のどちらのアドレスの DNS でも）
4. ［段階 2］端末から IPv4 で通信できる（XDP。`lan_nat`・`wan_nat` が増える）
5. ［段階 2］**端末から IPv6 で通信できる（番号 1 の /64 宛てのパケットが、実回線から実機に届くか）**。届かない場合、IPv6 の提供は使えない（`[lan_ipv6]` を無効にして IPv4 だけにするかを判断する）
   - 現ルーターの RA で入った既定の経路とアドレスは、端末の側に期限まで残る（mapex からは消せない）。**端末の再接続の前後で確認する**：再接続の前に、端末の IPv6 の既定の経路（現ルーターのリンクローカルアドレスが残っているか）とアドレス（現ルーターの /64 のものが残っているか）、その状態で IPv6 の通信ができるか。再接続の後に、実機の RA の既定の経路と番号 1 の /64 のアドレスだけになり、IPv6 で通信できるか。戻す手順でも同じことが起きる（実機が配った /64 と既定の経路が、端末に期限まで残る）
6. ［段階 2］端末が NTP で時刻を取得できる
7. ［段階 2］WAN 側から、端末の IPv6 アドレスへ始まる通信が届かない（`forward6_dropped`）

**C. ホストのサービス（操作する人）**

1. ［段階 1］chrony：`net up` の後に `chrony.service` が起動し直され、断片（`/etc/chrony/conf.d/mapex.conf`）を読み、上流と同期する（`chronyc tracking`・`chronyc sources`）。待ち受けは LAN の IF だけ
2. ［段階 1］journald が `mapex run` の優先度の印を読んでいる（`journalctl -u mapex-run -p notice`）。ログの転送（`[syslog]`）は設定に書かないので、rsyslog の断片は置かれない。`rsyslog.service` の起動し直しと、送り先に届くことの確認は、カードが届いてから行う
3. ［段階 1］systemd-resolved：断片を読み直す。`resolvectl status` の Global に LAN 側のアドレスと `~.` が出る。`resolvectl query` が、管理用の IF の DNS ではなく自分の DNS の中継で解決する。dnsmasq が 53 番を LAN の IF のアドレスだけで開き、systemd-resolved（127.0.0.53）と重ならない（`ss -lntup`）
4. snmpd：この試験では確認しない（`[snmp]` は設定に書かない）。`mapex-snmpd` の起動、待ち受けが LAN 側のアドレスだけであること、監視する機器から読めること、パッケージの既定の community では読めないことの確認は、カードが届いてから行う
5. ［段階 1］dnsmasq：`mapex-dnsmasq` が `mapex-run` の後に起動する（`systemctl show -p After`、起動の時刻）
6. ［段階 1］`[lan_ipv6]` を有効にした状態（`all.forwarding=1`）で、管理用のポートの IPv6 と SSH が変わらない（netplan を変える前の状態で見る）
7. ［段階 2］家の LAN の側から、ルーターの LAN 側のアドレスへ SSH でつながる。WAN 側からはつながらない
8. ［段階 2］切り替えの直後、操作する人の端末と家の LAN の端末が、新しいルーター（実機）と通信できるようになるまでの時間（現ルーターの MAC アドレスを覚えているため。mapex は、`net up` と `mapex run` で gratuitous ARP を送る。`journalctl -u mapex-net -u mapex-run` に「gratuitous ARP：… を 3 回送った」が出ること）
9. ［段階 2］`mapex-swap` の経過（`mapex-swap status`・`journalctl -u mapex-swap`）：2 本目のケーブルを挿してから監視に入るまでの時間、判定の ping が通るまでの時間。戻したときに、管理用の IF のアドレスと経路が戻ること（「控えた値を付ける」の記録が出たかどうか）
10. ［段階 1］`mapex net up` の後、管理用の IF の `arp_ignore` が 1、`arp_announce` が 2 になり、`net down` で元の値に戻る

**D. 再起動（本番の利用の開始のときだけ。試験接続では確認しない。操作する人）**

1. unit を有効にした状態で再起動し、net → run → dhcpcd・dnsmasq の順に起動する。失敗した unit が無い
2. 再起動からプレフィックスの取得までのあいだ：端末は DHCP でアドレスを受け取れる。DNS は拒否が返る。取得の後、dnsmasq を起動し直さずに DNS と RA が入る
3. 再起動の後、家の LAN の側から SSH でつながる
4. 管理用のポートのケーブルを抜いた状態での再起動で、起動が待たされない（`systemd-analyze blame` の systemd-networkd-wait-online）

**E. 試験の後（操作する人・ケーブルの作業をする人）**

1. ［段階 1・段階 2 のそれぞれの後］`systemctl stop mapex-net` の後、ホストが起動の前と同じ状態（アドレス、経路、`ip rule`、nftables、sysctl、断片なし、chrony・systemd-resolved が元の設定で動いている）
2. ［段階 1・段階 2 のそれぞれの後］現ルーターに戻して、以前と同じ共有 IPv4 アドレスで接続できる

この試験では確認できないもの：プレフィックスの更新（T1。2 時間後）・Reconfigure・プレフィックスの変更、スイッチでの再リンクの時間（10G スイッチが無いあいだは 1G）、LAN 側が 1G でリンクした状態での XDP の動作は、確認した記録が無い。今回の構成は LAN 側が 1G のスイッチなので、この試験接続の段階 2 で確認する。

### 10.7 2 回目の試験接続の結果と、現在の状態（2026-12-31）

2 回目の試験接続を 2 段階で行い、どちらも成功した。段階 2 の後は戻さず、`mapex-swap confirm` を実行して、**実機が家の LAN のルーターとして動いている**（X540 だけ）。

- 事前の確認（§10.5 の E）：管理用の IF は、有効に戻すだけでアドレスと経路が元に戻った
- 段階 1（回線のケーブルだけを実機へ）：option-request に 23 を加えた設定でプレフィックスを取得できた（A-1）。DHCPv6 で DNS サーバーを受け取れた（A-2）。DNS の中継、systemd-resolved の断片（C-3）、chrony の起動し直しと同期（C-1）、トンネル越しの ping を確認した。停止の後、ホストは起動前と同じだった（E-1）
- 段階 2（`mapex-swap`。§10.5 の B）：家の LAN のケーブルを実機へつなぎ替えた後、リンクの確認・起動・判定（成功）まで自動で進んだ。起動の開始から監視に入るまで 22 秒（1 回の値）。LAN 側は 1G でリンクし、XDP で転送した（`lan_nat`・`wan_nat` が増え、`lan_drop_full_*` は 0）。家の LAN の端末から、IPv4（B-4）、IPv6（B-5。番号 1 の /64 が実回線で届いた）、DNS（B-3）、NTP（B-6）、家の LAN の側からの SSH（C-7）が通った
- 切り替えの後（同じ日に実施）：netplan の変更 4 点（§10.1。管理用の IF は、別のサブネットの固定のアドレスだけ。適用の後、管理用の IF は有効）。unit 4 個（`mapex-net`・`mapex-run`・`mapex-dhcpcd@`・`mapex-dnsmasq`）の自動起動の有効化。現在の `/etc/mapex/mapex.toml` は、入れ替え用の設定の内容である
- netplan の適用で分かったこと：systemd-networkd が mapex の `ip rule` を消した。実機では設定の断片を置いて解決した（§10.1 の注意。本体の側の対応は、断片の同梱と、`mapex run` による入れ直し）
- netplan の適用の後に確認したもの：端末からの IPv4・IPv6、断片化される大きさの ping（通常経路）、ルーター自身の IPv4・IPv6・名前解決・時刻の同期

見つかった問題（3 点）と修正（**修正済み**（2026-12-31。Docker の testbed で確認。実機・systemd での動作は未確認））:

- `/etc/systemd/resolved.conf.d` のディレクトリが無いと、`net up` が失敗した。修正：`net up` が、設定の断片（systemd-resolved・chrony・rsyslog）の置き場所のディレクトリを、無ければ作る（`net down` では残す）
- `mapex-net` の起動し直しの繰り返しと、途中で止めたときに設定が残った。修正：
  - unit から、自動の起動し直し（`Restart=on-failure`）を外した（失敗は設定や環境の誤りで、繰り返しても直らないため）。失敗したときは、原因を直してから `systemctl start` する
  - `net up`・`net down` は、SIGTERM を受けても途中で終わらない。`net up` は、手順の区切りで、そこまでの変更を元に戻してから失敗で終わる。`net down` は最後まで実行する（testbed の `net-check.sh` で確認）
  - unit の `ExecStopPost` に `net down` を足した（強制終了などで状態ファイルが残った場合に、元に戻す）。`ExecStopPost` と `KillMode=mixed` の systemd での動作は未確認
- `mapex-swap arm` の開始時の確認。修正：待機は LAN の IF だけを見る。WAN の IF には、`net up` まで触れない（UP にもしない）。理由：回線のケーブルを先につないだ状態で WAN の IF を UP にすると、待機のあいだ、ルーター自身宛ての通信の制限が無い状態で、IF が回線に出るため。このため、§10.5 のケーブルの表を、回線を先・家の LAN を後の順に直した（回線のケーブルを後に挿す場合は、判定の時間（既定 5 分）のうちに挿す必要がある）

unit を有効にした状態での再起動（2026-12-31。1 回。§10.6 の D-1・D-3）:

- 再起動の指示から、SSH の応答まで 21 秒以内、端末の IPv4 の通信の復帰まで 33 秒（1 回の値）
- 6 個の unit は active で、失敗した unit は 0。`ip rule` は入っていた。IF を待った記録は無い（待たずに起動した）
- 再起動の後に、IPv4・IPv6・DNS・管理画面の応答を確認した
- 管理用のケーブルを抜いた状態での再起動（D-4）は未実施

その後の追加（2026-12-31）：管理画面の実装と実機への導入（§8 の「管理画面」）、起動時に IF を待つ処理（`net up --iface-wait`。§6）、設定の変更（`mapex config` と、管理画面の保留・適用・確定。§8 の「設定の変更」「管理画面」）

残り（未実施。§10.5 の C の 4 の後半）:

- 管理用のケーブルを抜くこと（その後の再起動の確認を含む。§10.6 の D-4）

確認していないこと:

- 実際の端末での DHCP の受け取りの詳細（B-1）、固定の割り当て
- WAN 側から、端末の IPv6 アドレスへ始まる通信の破棄（B-7）
- gratuitous ARP で端末が切り替わるまでの時間（C-8）
- 失敗したとき・ケーブルを戻したときの、`mapex-swap` の自動の戻し（実機のホストでは起きていない）
- §10.6 のそのほかの項目（B-2 の RA の内容、B-5 の再接続の前後の確認、C-2・C-5・C-6・C-9 の戻したときの動作・C-10）は、結果の記録が無い
