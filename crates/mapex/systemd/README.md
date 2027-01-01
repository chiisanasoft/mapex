# systemd の unit

実機で mapex を常駐させるための unit と、dhcpcd の設定・フック。testbed では、unit のコマンドを名前空間の中で同じ順序で実行して確認している（`testbed/svc-check.sh`）。

## 実機の状態と確認の範囲（2026-12-26）

- **実機のホストに導入済み**：実行ファイル、設定、unit。unit は無効・停止で、自動起動は有効にしていない（再起動すると mapex は起動しない）。設定は学習用の仮の値（プレフィックスは固定）
- systemd での動作を、実機のホストで確認済みの項目
  - `mapex-net`・`mapex-run` の起動（`Type=notify` の通知を受けて active になる）
  - `mapex-net` の停止に `mapex-run` が連動すること、停止でホストが起動前の状態に戻ること（`/run/mapex` も消える）
  - `mapex run` を SIGKILL した後の起動し直し（約 30 秒後）と、起動の回数の制限（下の「失敗時の動作」）
- 未確認の項目
  - `mapex-dhcpcd@` の systemd での動作（プレフィックスが固定の設定で確認したため、起動していない）
  - 実際の再起動後の動作（有効化していないため）
  - 起動時に NIC のデバイスが現れる前に `mapex-net` が実行された場合：`net up` が、設定の IF（WAN・家の LAN・セグメント・予備の回線・管理用）が現れるのを待ってから始める（既定 30 秒。`net up --iface-wait <秒>`。unit の `TimeoutStartSec=60` の内側）。必須の IF（管理用以外）が現れなければ、何も変更せずにエラーで終わる（`mapex-net` は自動では起動し直さないので、失敗のままになり、`mapex-run`・`mapex-dhcpcd@` も起動しない）。管理用の IF だけが現れない場合は、警告を出して続ける。testbed の `net-check.sh` で確認。**実機の起動時に実際に待つことがあるか、30 秒で足りるかは、unit を有効にした再起動で確認する**

## ファイル

| ファイル | 導入先 | 内容 |
|---|---|---|
| `mapex-net.service` | `/etc/systemd/system/` | 起動で `mapex net up`、停止で `mapex net down`（起動の前の状態に戻す）。`/run/mapex`（権限 700）を作る |
| `mapex-run.service` | `/etc/systemd/system/` | XDP のデータプレーン（`mapex run`）。`[datapath] mode = "xdp"` のときだけ有効にする。`systemctl reload mapex-run`（`ExecReload`。SIGHUP）で、ポート開放（`[[port_forwards]]`）だけを読み直す（下の「ポート開放」） |
| `mapex-dhcpcd@.service` | `/etc/systemd/system/` | WAN の IF だけを対象にした dhcpcd（DHCPv6-PD）。インスタンス名が WAN の IF 名。`[map] prefix` でプレフィックスを固定している場合は有効にしない |
| `mapex-dnsmasq.service` | 導入済み（無効・停止。2026-12-30） | LAN 側のサービス：DHCP（IPv4）、DNS の中継、RA。dnsmasq を、mapex が生成した設定（`mapex svc gen dnsmasq`）で動かす。設定の `[dhcp]`・`[dns]`・`[lan_ipv6] ra` のどれも有効でなければ起動しない |
| `mapex-snmpd.service` | 導入済み（無効・停止。2026-12-30） | SNMP（v2c、読み取り専用）。snmpd を、mapex が生成した設定（`mapex svc gen snmpd`）だけで動かす。設定の `[snmp]` が有効でなければ起動しない |
| `dhcpcd.conf.in` | `/etc/mapex/dhcpcd.conf` | dhcpcd の設定。`@WAN@` を WAN の IF 名に置き換える。reconfigure-accept を送り、vendor-class は送らない（実回線のサーバーは、vendor-class 付きの Solicit に応答しなかった） |
| `dhcpcd-hook` | `/etc/mapex/dhcpcd-hook`（実行権限） | dhcpcd のフック。`mapex prefix hook` を実行する |
| `mapex-dhcpcd-backup@.service` | `/etc/systemd/system/` | 予備の回線（設定の `[backup]`）の IF の DHCP クライアント（dhcpcd。IPv4 だけ）。インスタンス名が予備の回線の IF 名。`[backup]` を使わない場合は有効にしない。**実機には未導入。systemd での動作は未確認** |
| `dhcpcd-backup.conf.in` | `/etc/mapex/dhcpcd-backup.conf` | 上の dhcpcd の設定。`@BACKUP@` を予備の回線の IF 名に置き換える。既定の経路は dhcpcd に入れさせない（main の経路表を変更しない） |
| `dhcpcd-backup-hook` | `/etc/mapex/dhcpcd-backup-hook`（実行権限） | 上の dhcpcd のフック。`mapex backup hook` を実行する（状態ファイル `/run/mapex/backup` と、予備の回線の経路表の既定の経路を更新する） |
| `mapex-swap.sh` | 未導入（提案：`/usr/local/sbin/mapex-swap`） | 現ルーターからの切り替えを、ケーブルの作業の後は実機だけで進めるスクリプト（下の「切り替えの自動化」）。Docker と実機の名前空間の testbed で確認（`testbed/swapauto-check.sh`。unit の起動・停止は差し替え）。**実機のホスト（systemd、systemd-networkd）では未実行** |
| `collect-state.sh` | 未導入（提案：`/usr/local/sbin/mapex-collect-state`） | 実機の状態（unit、ログ、`mapex prefix show`・`stats`、dhcpcd のリース、経路、nftables のカウンター、NIC）を採取して、1 つのディレクトリ（既定 `/var/log/mapex-trial/<日時>-<ラベル>`、root だけが読める）に残す。設定は変更しない。`-a` でルーター自身からの ping、`-p <秒>` で WAN の DHCPv6・ICMPv6 のパケットの取得を加える。出力には契約者固有の値が入るので、リポジトリ・handoff に貼らない。Docker の testbed で実行を確認（実機では未実行） |

前提：`mapex` のバイナリが `/usr/local/bin/mapex`、設定ファイルが `/etc/mapex/mapex.toml`（権限 600）、dhcpcd が `/usr/sbin/dhcpcd`（Ubuntu の `dhcpcd-base`）。

## 依存と順序

```
mapex-net.service ──┬── mapex-run.service ──（順序だけ）── mapex-dhcpcd@<WAN>.service
                    └───────────────────────────────────── mapex-dhcpcd@<WAN>.service
```

- 起動：`mapex-net`（通信の制限、NIC の設定、IF、LAN のアドレス）→ `mapex-run`（XDP を載せ終えたら起動の完了を通知する。`Type=notify`）→ `mapex-dhcpcd@`（プレフィックスを取得し、フックがトンネルと NAT を設定する）
- `mapex-dhcpcd@` を `mapex-run` の後にするのは、XDP を載せるときのリンク断（ixgbe で約 4.5 秒）が DHCPv6 のやり取りに重ならないようにするため。順序だけの指定で、`mapex-run` が無効・失敗でも `mapex-dhcpcd@` は起動する
- **WAN のリンク断とプレフィックス**（2026-12-31 の追加。Docker の testbed で確認。実機では未確認）：`mapex-run` だけを起動し直した場合（設定の適用、異常終了からの起動し直し）は、dhcpcd が動いたまま WAN のリンクが落ちる。dhcpcd（10.0.6）は、リンクが落ちると `NOCARRIER` に続けて `EXPIRE6` を通知し、リンクが戻ると取得し直す（REBIND。応答が無ければ、もう一度 `EXPIRE6` を通知して SOLICIT）。フック（`mapex prefix hook`）は、`EXPIRE6` を受けても、状態ファイルの期限までの残りが 5 秒を超えていれば、プレフィックスを消さない（記録に「プレフィックスを保持する」と出る）。期限は従来どおり `mapex run` が扱う。取得し直した結果が同じプレフィックスなら、期限が延びるだけで、通常経路と XDP の設定は作り直さない
  - 以前は、この `EXPIRE6` でプレフィックスを消し、取得し直すまで IPv4 の転送が止まっていた（実機の `mapex-run` の起動し直しで観測）
  - 残り：リンク断のあいだ、dhcpcd は RA から入れた IPv6 の既定の経路と、/56 への reject の経路を消す（リンクが戻って RA を受けると入れ直す）。XDP の転送は経路を使わないので影響しないが、通常経路（残したポートの通信、ルーター自身の通信）は、RA を受けるまで出られない
  - 制限：`mode = "fallback"`（`mapex run` が動かない）で、期限の前の `EXPIRE6` の後に取得し直せなかった場合、期限を過ぎてもトンネルと NAT が残る（次のフックの通知まで）
  - 採用しなかった方法：dhcpcd の `nolink`（リンクの状態を見ない）。リンクが戻ったときの取得し直しも行われなくなり、実回線での動作を確認できていないため
- 停止：逆順。`mapex-net` を止める・再起動すると、`mapex-run` と `mapex-dhcpcd@` も止まる・再起動する（`Requires=`・`PartOf=`）
- 管理用の IF（systemd-networkd の管理）には依存しない。管理用の IF の設定は変更しない

## LAN 側のサービス（`mapex-dnsmasq` と、chrony の設定の断片。2026-12-27 に追加。実機には未導入。systemd での動作は未確認）

testbed では、`mapex-dnsmasq` の `ExecCondition`・`ExecStartPre`・`ExecStart` のコマンドを名前空間の中で実行して確認している（`testbed/lan-check.sh`）。systemd 自身の動作（`RuntimeDirectory=`・`StateDirectory=`）と、`mapex net up` が実機の `chrony.service` を起動し直す動作は未確認。

- 必要なパッケージ（Ubuntu 24.04）：`dnsmasq-base`（実行ファイルだけ。unit と既定の設定は含まれない。`dnsmasq` のパッケージは、導入時に `dnsmasq.service` が起動してポート 53 を使うので入れない）、`chrony`
- `chrony` の導入で起きること：`systemd-timesyncd` が削除され（両方は入れられない）、ディストリビューションの `chrony.service` が有効になって起動する（既定の設定は、時刻合わせだけで、NTP の提供はしない）
- `mapex-dnsmasq` の起動の条件：`mapex svc needed dnsmasq` の終了コード（0：動かす、1：動かさない設定＝unit は起動せず、失敗にもならない、255：設定の誤り＝unit は失敗）
- 依存：`mapex-dnsmasq` は `mapex-net` の後（`Requires=`・`PartOf=`。LAN の IF のアドレスは `mapex-net` が付ける）。`mapex-run` の後に起動する（`After=` の順序だけ）。`mapex-run`・`mapex-dhcpcd@` には依存しない
- 設定の生成：起動のたびに `mapex svc gen` が作り直す。設定ファイル（`/etc/mapex/mapex.toml`）を変えたら、unit を再起動する
- dnsmasq
  - 待ち受けは LAN の IF だけ（`interface=`・`except-interface=lo`・`bind-dynamic`）。WAN・管理用の IF・ループバックでは待ち受けない。ホストの systemd-resolved（ループバックの 53）とは重ならない
  - ファイル：設定・DNS の上流の一覧・PID は `/run/mapex-dnsmasq/`（`RuntimeDirectory=`）、DHCP のリースは `/var/lib/mapex/dnsmasq.leases`（`StateDirectory=`。再起動後も残る）
  - DNS の上流：`[dns] upstream` があればその値。無ければ、DHCPv6 で受け取った DNS サーバー（プレフィックスの状態ファイルの値）。プレフィックスのフック（`mapex prefix hook`・`set`・`clear`）が一覧を書き直し、dnsmasq に SIGHUP で読み直させる（起動し直さない）。`/etc/resolv.conf` は読まない
  - DNS リバインディングの対策（2027-01-01）：設定に `stop-dns-rebind`・`rebind-localhost-ok` を入れる。上流の応答のうち、プライベートアドレス（RFC 1918、リンクローカル、ULA など。dnsmasq の判定による）を指すものは、端末に返さない（記録に `possible DNS-rebind attack detected` と出る）。`127.0.0.0/8` を指す応答は通す。LAN の端末の名前（DHCP で受け取った名前＋`[dhcp] domain`、固定の割り当ての名前）は dnsmasq 自身が答えるので、対象にならない。上流（別の DNS サーバー）が LAN の中のアドレスを答える構成では、そのドメインを `[dns] rebind_ok = ["<ドメイン>"]` に書く（`rebind-domain-ok=/<ドメイン>/` になる。既定は無し。変更の適用は `mapex-dnsmasq` の起動し直しだけ）。dnsmasq は、ドキュメント用のアドレス（`192.0.2.0/24` など）もプライベートとして扱うので、testbed の設定は、確認用の名前のドメインを `rebind_ok` に入れている
  - RA：LAN の IF に付いている /64 を、dnsmasq が見つけて通知する（`constructor:`）。プレフィックスの変更で mapex が LAN の IF のアドレスを付け替えると、新しい /64 を通知し、古い /64 は非推奨（preferred 0）として通知する（testbed で確認）。RA の DNS サーバー（RDNSS）は、ルーターの LAN 側の IPv6 アドレス
- 時刻（chrony。専用の unit は無い。ディストリビューションの `chrony.service` を常に動かしたままにする）
  - `[ntp]` が有効なら、`mapex net up`（`mapex-net`）が、設定の断片 `/etc/chrony/conf.d/mapex.conf` を置き、`systemctl try-restart chrony.service` で読み直させる（chronyd は設定ファイルを読み直す機能を持たない）。`net down` は断片を消して、もう一度起動し直す。`[ntp]` が無効なら、何も置かず、chrony にも触れない
  - 断片の内容：`binddevice <LAN の IF>`（NTP の待ち受けを LAN の IF だけで開く）と `allow <ネットワーク>`（応答を返す相手。2027-01-01 に、引数なしの `allow`＝全アドレスから変更）、`[ntp] servers` の上流の追加、`serve_unsynced` のときの `local stratum 10`。上流のプール・driftfile などは、既定の `/etc/chrony/chrony.conf` のまま。断片の場所は、chronyd の AppArmor のプロファイルが読み取りを許している
  - Docker で確認したこと（既定の `chrony.conf`＋断片で chronyd を起動）：待ち受けは `<LAN の IF>:123` だけになり、nftables の制限を外しても WAN・管理用の側からは応答しない。`binddevice` の IF が無い場合、chronyd は待ち受けを開けないだけで動き続ける。断片が無ければ、123 番は開かない
  - 異常終了や再起動で `net down` が実行されなかった場合、断片は残る（`/etc` にあるため）。次の起動では chrony が断片を読んで LAN の IF で待ち受け、`net up` が断片を書き直す
  - 上流の NTP サーバーへは、ルーター自身の通信として出る（経路は、管理用のネットワークの既定の経路があればそちら、無ければトンネル）
- セグメントへの提供（`[[segments]] services = ["dns", "ntp"]`。既定は無し）：書いたセグメントの IF からの DNS（53 番）・NTP（123 番）を nftables が通し、dnsmasq はその IF でも待ち受ける（DNS だけ。DHCP と RA は家の LAN だけ）。`ntp` を書いたセグメントがある場合、chrony の断片は待ち受けの IF を固定しない（`binddevice` を書かない。chronyd が固定できる IF は 1 つだけのため）。届く範囲は、nftables の制限と、断片の `allow` の両方で決まる（WAN 側・管理用の側から応答が無いことは、`lan-check.sh` が chronyd で確認している）
  - 断片の `allow`（2027-01-01）：IPv4 は、家の LAN のネットワーク、`services` に `ntp` を書いたセグメントのネットワーク、それらの IF の先にある静的経路（`[[routes]]`）の宛先。**`input = "open"` のセグメントでも、`services` に `ntp` が無ければ、chronyd は応答しない**（以前は応答していた）。IPv6 は、待ち受けを LAN の IF に固定している場合だけ応答する（`[lan_ipv6]` が有効なら `allow ::/0`、無効ならリンクローカルの `allow fe80::/10`。LAN の /64 はプレフィックスで決まり、断片を置く時点では分からないので、アドレスでは限定せず、IF の固定で限定する）。`ntp` を書いたセグメントがある場合（IF を固定しない）は、IPv6 の `allow` を書かない（**家の LAN の端末への IPv6 での NTP の応答は無くなる**。DHCP で配る NTP サーバーは IPv4 のアドレスで、RA では NTP サーバーを配っていない）。`[lan] address` が無い設定（LAN の IF のアドレスを mapex が付けない）では、ネットワークが分からないので、IF を固定した上で `allow 0.0.0.0/0` にする
  - testbed での確認：`lan-check.sh`（nftables の input の規則を一時的に外しても、`allow` に無い管理用の側には応答しない）、`seg-check.sh`（セグメントの機器と、静的経路の宛先の端末には応答し、設定に無いネットワークの送信元には、経路があって ping が通る状態でも応答しない）
- 管理用の IF の ARP の設定（2026-12-30）：`net up` は、管理用の IF に `net.ipv4.conf.<IF>.arp_ignore=1`・`arp_announce=2` を入れる（`net down` で元の値に戻す）。カーネルの既定では、管理用のポートを家の LAN と同じスイッチにつなぐと、ルーターの LAN 側のアドレスへの ARP に管理用の IF も応答し、端末がそちらへ送った通信が管理用の IF の制限で破棄される（サブネットが違っても起きる。testbed で確認）
- gratuitous ARP（2026-12-30）：ルーターを入れ替えると、LAN の端末は、同じアドレスに対して前のルーターの MAC アドレスを覚えたままになる（Linux は、アドレスを付けたときに gratuitous ARP を送らない）。そのため、mapex が LAN 側の IF（家の LAN と、セグメントの IF）に付いている IPv4 アドレスの gratuitous ARP を送る（外部コマンドは使わない。要求の形と応答の形を 1 個ずつ、3 回）
  - `net up`：アドレスを付けた後に、0.2 秒の間隔で送る。リンクが上がっていなければ最大 3 秒待ち、上がらなければ送らずに続ける（結果を 1 行表示する）
  - `mapex run`：XDP を載せた後に、1 秒の間隔で送る。リンクが戻るまで最大 30 秒待つ。送った後でリンクが落ちた場合は、戻ってから送り直す（ixgbe は、XDP を載せるときにリンクが落ちるため）。結果を標準出力に 1 行記録する
  - `mode = "fallback"`（`mapex run` を動かさない）では、送るのは `net up` だけ。リンクが 3 秒以内に上がらなければ送られない
  - IPv6 は送らない。カーネルは、既定（`ndisc_notify=0`）では、アドレスを付けたときに重複検出の NS だけを送り、unsolicited NA を送らない（testbed で確認。`ndisc_notify=1` にすると、重複検出の後に 1 個送る）。入れ替えでは、ルーターのリンクローカルアドレスも LAN の /64 も前のルーターと違う値になるので、「同じアドレスに古い MAC アドレス」の状態は起きない。前のルーターの RA で入った既定の経路とアドレスは、端末の側で期限まで残る（mapex からは消せない）
- 家の LAN と管理用の IF のサブネットの重なりの検査（2026-12-30）：`net up` は、家の LAN のサブネットが、有効（管理上の UP）な管理用の IF に付いているサブネットと重なる場合に、エラーにして何も変更しない（`net plan` も表示する）。管理用の IF を別のサブネットにするか、`ip link set <IF> down` で無効にしてから実行する。無効な IF・アドレスの無い IF は対象にしない
- 管理用のネットワークとの重なりの検査：`net up` は、セグメントのサブネット・静的経路の宛先が、管理用の IF に付いているサブネットと重なる場合に、エラーにして何も変更しない（`net plan` も同じ結果を表示する）。制限：検査は `net up` の時点で管理用の IF に付いているアドレスで行う。アドレスが無い（起動の直後で DHCP の取得の前、ケーブルが抜かれているなど）ときは検査できず、警告を 1 行出して続ける
- ルーター自身宛ての通信の制限（nftables）の変更は無い。LAN 側は制限していないので、DHCP・DNS・NTP は届く。WAN 側・管理用の側からは、従来の規則で破棄される（testbed で確認）

導入（提案。パッケージを導入した後）：

```sh
sudo install -m 644 crates/mapex/systemd/mapex-dnsmasq.service /etc/systemd/system/
sudo systemctl daemon-reload
sudo mapex svc plan --config /etc/mapex/mapex.toml      # dnsmasq の設定の表示だけ（chrony の断片は mapex net plan）
sudo systemctl start mapex-dnsmasq.service
```

## 失敗時の動作

| 起きたこと | 動作 |
|---|---|
| `mapex net up` の失敗（IF が待っても現れない、設定の誤り、同じ名前の nftables のテーブルがある） | `net up` 自身がそこまでの変更を元に戻す。**unit は自動では起動し直さない**（2026-12-31 に `Restart=on-failure` を外した）。`mapex-run`・`mapex-dhcpcd@` は起動しない。原因を直してから `systemctl start` する |
| `mapex-net` の起動の途中での停止（`systemctl stop`、起動の時間切れ） | `net up` は SIGTERM を受けても途中で終わらず、手順の区切りで、そこまでの変更を元に戻してから失敗で終わる（testbed の `net-check.sh` で確認）。シグナルは `net up` の本体にだけ送る（`KillMode=mixed`）。強制終了（SIGKILL）された場合は、`ExecStopPost` の `net down` が、残った状態ファイルから元に戻す（`/run/mapex` が消される前に実行される。**systemd での動作は未確認**） |
| `mapex run` の異常終了 | カーネルが XDP を外す。通常経路（残したポートだけ。既定 16 ポート）で通信が続く。30 秒後に起動し直す。**起動は 600 秒のあいだに 3 回まで**（`StartLimitBurst=3`。最初の起動と手動の起動も数に入る。起動・終了のたびにリンクが落ちるため）。起動の直後から異常終了が続く場合は、起動し直しは 2 回まで成功し、3 回目の異常終了で起動し直すのをやめる（実機で確認。`Start request repeated too quickly`）。600 秒より長く動いた後の異常終了では、起動し直しは 3 回まで。その後は通常経路だけで動き続ける。復旧は `systemctl reset-failed mapex-run && systemctl start mapex-run` |
| dhcpcd の異常終了 | プレフィックスは期限まで使い続ける。10 秒後に起動し直す。止まったまま期限が切れると、`mapex run` が転送を止めてトンネルと NAT を外す |
| プレフィックスを取得できない | `mapex run` は XDP を載せたまま待つ。IPv4 の通信はできない。dhcpcd が要求を続ける |

## 予備の回線（`[backup]`。既定は無効）

- `mapex-net`（`net up`）：予備の回線の IF を UP にし（IPv6 は無効にする）、予備の回線の経路表（101）、masquerade、予備の回線の IF からの通信の制限（DHCP クライアント宛てと、応答だけ）、監視の ping 用の `ip rule` を入れる
- `mapex-dhcpcd-backup@<IF>`：DHCP でアドレスと既定の経路を受け取る。フックが、既定の経路を予備の回線の経路表に入れる
- 切り替わっているあいだ、予備の回線の DNS サーバー（DHCP で受け取った値）宛ての通信には、`ip rule`（pref 997）で予備の回線の経路表を引かせる。ルーター自身の DNS の中継が、main の経路表の既定の経路（管理用のネットワーク）ではなく、予備の回線の IF から出る。切り替わっているあいだに DNS サーバーが変わった場合は、フックが入れ直す
- `mapex-run`：主回線のトンネル越しに ICMP echo で監視し、切り替えと切り戻しを行う。監視の ICMP echo は `mapex run` 自身が送る（`ping` コマンドは使わない。ICMP の ID を変えないので、通常経路に残したポートを 1 つだけ使う）。断の判定までの時間は、最大で（`interval_secs`＋`timeout_secs`）×`fail_count`。**`mapex-run` が止まっているあいだは、監視も切り替えも行わない**（切り替わった後に止まった場合は、予備の回線のまま転送が続く。起動し直すと、その状態を引き継ぐ）
- 現在の回線の確認：`mapex backup show`。切り替えと切り戻しは、`mapex-run` の記録（journal）に出る
- 起動の順序：`mapex-dhcpcd-backup@` は `mapex-net` の後（`mapex-run` との順序は指定していない）。testbed では、コマンドを名前空間の中で実行して確認している（`testbed/backup-check.sh`）

## ログの転送と SNMP（`[syslog]`・`[snmp]`。既定は無効）

testbed では、rsyslog の断片を testbed 用の場所に置かせて確認用の rsyslogd で、SNMP は `mapex-snmpd` の `ExecCondition`・`ExecStartPre`・`ExecStart` のコマンドを名前空間の中で実行して確認している（`testbed/mon-check.sh`）。**実機の `rsyslog.service` を起動し直す動作、AppArmor の下での rsyslog の UDP の送信、`mapex-snmpd` の systemd での動作は未確認**（実機には `snmpd` が未導入）。

### ログの転送（rsyslog）

- 専用の unit は無い。ディストリビューションの `rsyslog.service`（Ubuntu Server の標準。実機に導入済み）をそのまま使い、`mapex-net`（`net up`）が設定の断片を置いてサービスを起動し直す（`net down` で消して起動し直す。`[ntp]` と同じ形）
- AppArmor（実機では rsyslogd のプロファイルが enforce）：プロファイルは `/etc/rsyslog.d/**` の読み取りと、UDP の送信（`abstractions/nameservice`）を許している。実機の名前空間の testbed で、プロファイルが有効なままの rsyslogd が、mapex の置いた断片を読んで UDP で送り、送り先に届くことを確認した（2026-12-30。断片の場所は、プロファイルが許す別の場所。拒否の記録は無い）。`/etc/rsyslog.d` に置いた断片と、`rsyslog.service` の起動し直しは、ホストでは未確認
- 断片は `/etc/rsyslog.d/60-mapex.conf`（`*.<min_level> action(type="omfwd" …)`。UDP）。既定は notice 以上。対象は、ホストの syslog 全体（mapex 以外のサービスの記録も含む）
- mapex の記録の優先度：`mapex run` は、journald の下では、行の先頭に優先度の印を付ける。notice＝XDP を載せた、プレフィックスの取得・変更・期限切れ、回線の切り替え・切り戻し。warning＝警告の行（要約だけ。エラーの詳細は、続く info の行に出す）。印の無い行（計算したパラメータ、`net up` の手順など）は info で、契約者固有の値を含むことがある。**notice 以上の転送には、mapex の記録からは契約者固有の値が出ない**（dhcpcd・dnsmasq の記録は、それぞれが付ける優先度による）

### 通知するイベントの記録（`mapex run`。2026-12-31。Docker の testbed で確認。実機・journald では未確認）

`mapex run` が自分で判定できるイベントを、優先度つきの 1 行で記録する。`[syslog]` が有効なら、rsyslog がその行を転送する（設定は要らない。SNMP の trap・メール・Webhook は入れていない）。

| イベント | 優先度 | 判定 |
|---|---|---|
| NAT のポートの使い回しが始まった（プロトコルごと） | warning | `lan_new_shared_<proto>` が増えたとき。使い回しでの割り当てが続いているあいだは記録せず、5 分のあいだ増えなければ終わったとみなす（次に増えたら、また記録する） |
| NAT の割り当てができず、新しい通信のパケットを破棄した（プロトコルごと） | warning | `lan_drop_full_<proto>` の増加。行に個数を書く。5 分に 1 回にまとめる（そのあいだの分は、次の行の個数に入る） |
| NAT の割り当てのやり直しが上限（4 回）を超え、新しい通信のパケットを破棄した | warning | `lan_drop_race` の増加（プロトコルの区別は無い）。行に個数を書く。5 分に 1 回にまとめる。片付けの途中の slot と満杯が重なった場合の破棄は、こちらに数える（下の注） |
| WAN の IF のリンクダウン | crit | `/sys/class/net/<IF>/carrier`。片付けの周期（既定 1 秒）ごとに見る |
| LAN の IF（家の LAN）のリンクダウン | warning | 同上。セグメントの IF は対象にしていない |
| リンクの復旧 | notice | リンクダウンを記録した IF だけ |
| プレフィックスの取得・変更・期限切れ、回線の切り替え・切り戻し | notice | 以前からある記録 |

- 行に書くのは、プロトコル、個数、IF 名だけ。アドレス・ポート・プレフィックスは書かない
- **満杯の破棄の数え方**（既存の動作。ポート開放を入れる前の版でも同じ値）：期限の切れた slot は、片付けの 1 周期（既定 1 秒）のあいだ「片付けの途中」になる。そのあいだに、満杯であふれた通信が来ると、使い回せる slot を探してこの slot を選び、やり直しを繰り返して、4 回を超えたところで `lan_drop_race` で破棄する。`lan_drop_full_<proto>` には数えない
  - 計測値（Docker の testbed、veth。各 1 回。片付けの周期 8 秒・UDP のタイムアウト 5 秒で起動し、片付けの途中の slot を K 本作って、そのあいだに別の相手へ UDP を 240 本、1 個ずつ送った）

    | K | 応答のあった本数 | `lan_drop_full_udp` | `lan_drop_race` | `lan_race_retry` |
    |---|---|---|---|---|
    | 0 | 224 | +16 | 0 | 0 |
    | 1 | 223 | 0 | +17 | +68 |
    | 3 | 221 | 0 | +19 | +76 |
    | 5 | 219 | 0 | +21 | +84 |

  - 再現の手順：`mapex run --gc-interval-ms 8000 --udp-timeout 5` で起動する→通信を 1 本張り、`nat_used_udp` が 0 に戻った時刻を片付けの時刻の基準にする→片付けの直後に K 本張る→次の片付けの 1.5 秒後（K 本が片付けの途中のあいだ）に、別の相手へ 240 本（`testbed/tools/flows.py client udp`）を送り、前後の `mapex stats` の差を見る。スクリプトは testbed に入れていない
  - 未確認：片付けの途中の slot が、探す順で 4 個以上続いた先に使い回せる slot がある場合（割り当てられるはずのパケット 1 個を破棄するはず。コードの読みによる）
- 同じ IF のリンクダウンは、5 分に 1 回まで（そのあいだの 2 回目以降は、復旧も記録しない）。前の記録から 5 分が過ぎた時点でまだ落ちていれば、その時点でリンクダウンを記録する（その後の復旧も記録する）
- 起動から 30 秒のあいだは、リンクの変化を記録しない（XDP を載せるときにリンクが落ちるため）。30 秒の時点で落ちていれば、リンクダウンとして記録する
- 設計（`docs/design/notifications.md` §2）との違い：使い回しの開始は、使い回しの接続数（`nat_shared_conn_<proto>`）が 0 から 1 以上になったときではなく、上の判定にしている（接続数を数えるには、片付けの周期ごとに 2 段目の表をすべて読む必要があるため）。トンネルの不通・復旧は、`[backup]` の監視が無い場合の判定を入れていない。使用中のポート数の割合、時刻同期の失敗、起動と再起動は入れていない
- 優先度の印は、journald の下で動かしたときだけ付く（上の「ログの転送」）。crit（`<2>`）は、この追加で使い始めた
- 確認：`cargo test`（`events`）、testbed の `pf-check.sh` の [7]（使い回しの開始、破棄、LAN のリンクダウンと復旧の行が出ること。優先度の印と転送は見ていない）

### SNMP（`mapex-snmpd`）

- **ディストリビューションの `/etc/snmp/snmpd.conf` と `snmpd.service` は使わない**。`mapex-snmpd` が、mapex の生成した設定だけを読む snmpd を動かす（`snmpd -C -c /run/mapex-snmpd/snmpd.conf`。ほかの引数はパッケージの unit と同じ）。パッケージの既定の設定にある community `public` は効かない（testbed で確認）
- 必要なパッケージ（Ubuntu 24.04）：`snmpd`。導入すると、既定の `snmpd.service` が有効になって起動する（127.0.0.1 と ::1 の UDP 161 で待ち受け、community `public` を持つ）。**導入の後、既定の `snmpd.service` を停止して無効にする**（`systemctl disable --now snmpd.service`）
- 起動の条件：`mapex svc needed snmpd` の終了コード（0：動かす、1：`[snmp]` が無効＝unit は起動せず、失敗にもならない、255：設定の誤り＝unit は失敗）
- 依存：`mapex-net` の後（`Requires=`・`PartOf=`。待ち受けるアドレスは `mapex-net` が付ける）。管理用の IF のアドレスで待ち受ける場合、そのアドレスが付いていないと snmpd は起動に失敗する
- 設定の生成：`ExecStartPre` の `mapex svc gen snmpd` が `/run/mapex-snmpd/snmpd.conf`（権限 600、root。community を含む）を書く。snmpd は、権限を落とす（`Debian-snmp`）前に読む。`mapex svc plan` は、community を伏せて内容を表示する
- `[snmp]` の項目
  - `community`：必須。設定ファイル（`/etc/mapex/mapex.toml`。権限 600）だけに書く
  - `allow_from`：**必須**（無ければ設定の誤り）。読み出し元（監視する機器のアドレスか、サブネット）。LAN 側はルーター自身宛ての通信を制限していないので、snmpd の設定（`rocommunity <community> <読み出し元>`）で限定する
  - `listen`：待ち受けるアドレス（UDP 161）。既定はルーターの LAN 側のアドレス。管理用の IF で受ける場合は、そのアドレスを足す。`0.0.0.0`・`::` は使えない（WAN 側のアドレスでも待ち受けることになるため、設定のエラーにしている）
- v2c の読み取り専用。**読み出せる範囲は、system、IF-MIB（ifTable・ifXTable）、HOST-RESOURCES-MIB、UCD（負荷・メモリー・ディスク）だけ**。アドレスや経路の表（IP-MIB など）は入れていない（v2c は暗号化されず、表には契約者固有の値が入るため）
- nftables：`[snmp]` が有効なとき、管理用の IF で UDP 161 を通す。LAN 側は制限が無い。WAN・予備の回線・制限つきのセグメントからは届かない
- 設定を変えたときは、`systemctl restart mapex-snmpd.service`

## 入れ替えの準備：unit を有効にしたときの全体の順序と、再起動の後の LAN 側の動作（2026-12-28。testbed での確認と、unit の指定の整理。systemd での動作は未確認）

### 起動の順序

| 順 | unit | 順序の指定 | 行うこと |
|---|---|---|---|
| 1 | `mapex-net` | `network-pre.target` の後 | `net up`：LAN の IF のアドレス、nftables、経路、chrony・rsyslog の断片 |
| 2 | `mapex-run` | `mapex-net` の後（`Requires=`） | XDP を載せる（WAN・LAN のリンクが数秒落ちる）。プレフィックスが無いあいだは、すべて通常経路へ渡す |
| 3 | `mapex-dhcpcd@<WAN>` | `mapex-net`・`mapex-run` の後 | DHCPv6-PD。取得するとフックが、トンネル・NAT・LAN の /64・DNS の上流を入れる |
| 3 | `mapex-dnsmasq` | `mapex-net` の後（`Requires=`）、`mapex-run` の後（順序だけ） | DHCP・DNS の中継・RA |
| ― | `mapex-snmpd` | `mapex-net` の後（`Requires=`） | SNMP |

- `mapex-dnsmasq` と `mapex-dhcpcd@` のあいだに順序の指定は無い（どちらが先でも動作は同じ。DNS の上流と RA は、プレフィックスの取得のときにフックが入れるため）。`mapex-dnsmasq` を `mapex-run` の後にしたのは、XDP を載せるときのリンク断のあいだに DHCP の応答が失われないようにするため
- `mapex-run` が起動に失敗しても（または `mode = "fallback"` で使わなくても）、`mapex-dnsmasq` は起動する
- testbed での確認：`svc-check.sh`（unit の指定と、net → run → dhcpcd の順のコマンドの実行）、`lan-check.sh`（run → dnsmasq → プレフィックスの取得の順）。**systemd が実際に解決する順序と、再起動の後の動作は未確認**（実機のホストで unit を有効にして確認する）

### 再起動してからプレフィックスを取得するまでの LAN 側の動作（`lan-check.sh` の [1b] で確認）

| 機能 | 取得の前 | 取得の後（dnsmasq は起動し直さない） |
|---|---|---|
| DHCP（IPv4） | 配る（アドレス・既定の経路・DNS・NTP は設定ファイルの値で決まる。リースは `/var/lib/mapex` に残っている） | 同じ |
| DNS の中継 | 上流が無いので、拒否（REFUSED）をすぐに返す（待たせない）。`[dns] upstream` を設定で指定している場合は、最初から中継する（ただし、IPv4 の上流へはトンネルが要る） | フックが上流の一覧を書き、dnsmasq に読み直させる |
| RA | 出ない（LAN の IF に /64 のアドレスが無いため。端末は IPv6 のアドレスも既定の経路も作らない） | フックが LAN の IF に /64 を付け、dnsmasq が RA を出し始める |
| IPv4 の転送 | できない（トンネルが無い。LAN の端末からルーター自身へは届く） | XDP で転送 |
| NTP の提供 | 未確認（chrony が上流と同期するまでの応答。`[ntp] serve_unsynced` を有効にしていれば `local stratum 10` で応答する設定になる） | 上流へ届くようになる（管理用のネットワークに既定の経路が無い場合） |

- プレフィックスの状態ファイル（`/run/mapex/prefix`）は再起動で消えるので、再起動のたびに「取得の前」の状態を通る。時間は、XDP を載せた後のリンクの復帰（ONU 側で約 9 秒）と、DHCPv6-PD の 4 回のやり取りの分
- 端末の側：IPv4 のアドレスはすぐ受け取れるが、名前解決と IPv4 の通信は、取得が済むまで失敗する

### systemd-resolved と dnsmasq の待ち受け（確認の方法）

- dnsmasq の設定は `interface=<LAN の IF>`・`except-interface=lo`・`bind-dynamic` で、53 番を LAN の IF のアドレスだけで開く。systemd-resolved（`127.0.0.53`・`127.0.0.54` の 53 番）とは重ならない
- testbed での確認（`lan-check.sh`）：router の名前空間のループバック `127.0.0.53` の 53 番（UDP・TCP）に待ち受けを先に置いた状態で dnsmasq を起動し、dnsmasq のソケットが LAN の IF のアドレスだけであること、ループバックの待ち受けが残っていることを見ている
- 実機のホストでの確認（`mapex-dnsmasq` を起動した後。読み取りだけ）

```sh
# 53 番の待ち受けを、プロセスごとに見る。dnsmasq は LAN の IF のアドレスだけ、systemd-resolve は 127.0.0.53・127.0.0.54 だけ
sudo ss -lntup 'sport = :53'
# 67 番（DHCP）は dnsmasq だけ（0.0.0.0:67 で開く。応答するのは LAN の IF に届いた要求だけ。WAN・管理用の側からの要求に
# 応答しないことは testbed で確認済み）
sudo ss -lnup 'sport = :67'
# ルーター自身の名前解決が、これまでどおり動く
resolvectl query example.com
systemctl is-active systemd-resolved mapex-dnsmasq
# 管理用のネットワークの端末から、ルーターの管理用のアドレスの 53 番へは応答が無い（nftables が破棄し、待ち受けも無い）
```

- DHCP の 67 番：ホストでは systemd-networkd が管理用の IF の DHCP クライアント（68 番）を動かしているが、67 番は使わないので重ならない

### ルーター自身の名前解決（`[dns] use_for_router`。既定は無効）

現在は、systemd-resolved が、管理用のネットワークの DHCP で受け取った DNS サーバーを使っている。そのサーバーが入れ替えの後に無くなる場合、ルーター自身の名前解決（chrony の上流の名前、apt）ができなくなる。`[dns] use_for_router = true` にすると、ルーター自身の名前解決も、自分の DNS の中継（dnsmasq）を使う（2026-12-28 決定）。

- `mapex net up` が、systemd-resolved の設定の断片 `/etc/systemd/resolved.conf.d/mapex.conf`（`DNS=<LAN の IF のアドレス>` と `Domains=~.`）を置き、`systemctl try-reload-or-restart systemd-resolved.service` で読み直させる。`net down` は断片を消して、もう一度読み直させる（chrony の断片と同じ形。`net down` が実行されなかった場合、断片は残り、次の `net up` が書き直す）。`/etc/resolv.conf` は変更しない
- `[dns] enabled = true` が要る（無効なら、`use_for_router` は効かない）。場所とコマンドは `[services] resolved_fragment`・`resolved_reload` で変えられる（testbed 用）
- 上流は LAN の端末と同じ（`[dns] upstream`、無ければ DHCPv6 で受け取った値）で、プレフィックスの変更と、予備の回線への切り替えにも追従する
- `Domains=~.` は、IF ごとの DNS サーバー（管理用の IF が DHCP で受け取ったものなど）より、この断片の DNS サーバーを優先させるための指定。管理用の IF が DHCP のままでも（`UseDNS` を変えなくても）、ケーブルが抜かれていても、同じ断片で動く想定（systemd-resolved の文書の記述による。**実機の systemd-resolved では未確認**）
- 制限：`mapex-dnsmasq` が動いていないあいだと、プレフィックスの取得の前は、ルーター自身の名前解決ができない（起動の順序は net → run → dnsmasq なので、`net up` から dnsmasq の起動までのあいだも同じ）。chrony の上流の名前は、chrony が後で解決し直す
- 確認：testbed（`lan-check.sh`）では、`net up` が断片を置き、`net down` で消えることと、ルーター自身から LAN の IF のアドレスの DNS で解決できることを見ている。testbed には systemd-resolved が無いので、読み直しと、解決の経路は見ていない
- 実機での確認の方法（導入の後）：`resolvectl status` の Global に `DNS Servers: <LAN の IF のアドレス>` と `DNS Domain: ~.` が出ること、`resolvectl query example.com` の応答に、管理用の IF を示す `-- link:` が付かないこと（Global のサーバーで解決している）、`net down` の後に元の表示に戻ること
- 採用しなかった提案：b（フックが、受け取った DNS サーバーを `resolvectl dns` で渡す）、c（固定の DNS サーバーを書く）
- 入れ替えの後の管理用のポート（2026-12-30 決定）：ケーブルを抜き、SSH は家の LAN の側（ルーターの LAN 側のアドレス）から行う。管理用のポートは、固定のアドレスの予備の口にする（既定の経路・DNS サーバーは持たせない）。そのため、ルーター自身の名前解決は `use_for_router` で自分の DNS の中継を使い、ルーター自身の IPv4 の通信（chrony の上流、apt）はトンネル（残した 16 ポート）を通る

## 切り替えの自動化（`mapex-swap.sh`。2026-12-30。testbed で確認。実機のホストでは未実行）

現ルーターから実機への切り替えでは、家の LAN のケーブルを現ルーターから抜いた時点で、作業者の端末（SSH の接続元）はインターネットに出られなくなり、mapex が転送を始めるまで実機を操作できない。そこで、ケーブルの作業の前に仕掛けておき、ケーブルをつなぎ替えた後は実機だけで進む形にした。

```sh
sudo systemd-run --unit=mapex-swap --collect /usr/local/sbin/mapex-swap arm \
    --lan <LAN の IF> --wan <WAN の IF> --mgmt <管理用の IF> --target <到達を確認する IPv4 アドレス>
```

| 段階（`status` の先頭） | 動作 | 次へ進む条件 | 進めない場合 |
|---|---|---|---|
| `armed`（待機） | LAN の IF を UP にして、リンクを待つ。ほかは何も変えない（WAN の IF には触れない） | LAN のリンクが 5 秒続けて上がる | `--wait` 秒（既定 3600）を過ぎたら、UP にした IF を戻して終わる（何も変更しない） |
| `switching`（切り替え） | 管理用の IF のアドレスと経路を控える → 管理用の IF を無効にする → `mapex-net`・`mapex-run`・`mapex-dhcpcd@<WAN の IF>`・`mapex-dnsmasq` を順に起動する | 起動がすべて成功する | 戻す |
| `judging`（判定） | ルーター自身から `--target` へ ping（5 秒ごと） | 3 回続けて通る | `--judge` 秒（既定 300）のうちに通らなければ、戻す |
| `watching`（監視） | LAN の IF のリンクを見る | `mapex-swap confirm` で監視を終える（切り替えた状態のまま） | LAN のリンクが `--down-secs` 秒（既定 60）続けて落ちたら、戻す（＝**LAN のケーブルを現ルーターへ戻せば、自動で戻る**） |

- 戻す（`rolled-back`）：`systemctl stop mapex-net`（`mapex-run`・`mapex-dhcpcd@`・`mapex-dnsmasq` も止まる）→ 管理用の IF を有効にする → `networkctl reconfigure` → 控えたアドレスが 15 秒のうちに戻らなければ、控えた値を直接付ける（経路も同じ）→ 待機のときに UP にした IF を戻す
- 仕掛けた時点（20 秒待つ）で LAN のリンクが上がっていれば、何も変えずにエラーで終わる（X540 の 2 ポートを直結したケーブルが残っている場合など）
- WAN の IF は、待機では見ないし、UP にもしない（2026-12-31 の変更）。回線のケーブルは、仕掛ける前からつないであってよい（試験接続の段階 1 からつないだままにする場合）。WAN の IF を UP にするのは `net up` で、ルーター自身宛ての通信の制限（nftables）を入れた後になる。回線のケーブルを LAN より後に挿す場合は、判定の時間（既定 300 秒）のうちに挿す
- 成功の判定を、スクリプト自身の判定（到達）と「ケーブルを戻せば自動で戻る」監視の組み合わせにした理由
  - 作業者が LAN 側の SSH から取り消す形（一定時間で必ず戻す）にすると、切り替えに成功して家の通信が戻っていても、作業者がつなげなかっただけで通信が止まる。しかも、戻した後もケーブルを戻すまで、作業者はインターネットに出られない
  - 到達の判定だけでは、LAN 側の端末が通信できているかは分からない。その場合は、利用者がケーブルを戻せば、実機は自動で切り替えの前の状態（管理用の SSH が使える状態）に戻る
- `confirm` は、LAN 側の SSH がつながった後に実行する。実行するまで監視は続く（再起動で消える）
- `rollback`：arm が動いていれば、その段階から戻させる（待機中なら、何も変えずに終わらせる）。arm が動いていなければ（`confirm` の後など）、このコマンドが unit を止めて管理用の IF を有効にする。LAN 側の SSH から実行する場合は、途中で SSH が切れるので `systemd-run` で実行する
- 状態と記録：`mapex-swap status`（`/run/mapex-swap/status`・`log`）。記録は journal（`journalctl -u mapex-swap`）にも出る
- スクリプトが止められた場合（`systemctl stop mapex-swap`、再起動）：切り替えの後なら、戻してから終わる
- 判定の ping は、通常経路に残したポート（ICMP の ID。同時に 16 個まで）を使う。5 秒ごとなので、同時に使うのは 7 個以下
- gratuitous ARP：この形では、`mapex-net` の起動の時点で LAN のリンクが上がっているので、`net up` の分が送られる（testbed で確認）。`mapex run` の分は、XDP を載せてリンクが戻った後に送られる
- **未確認**：実機の systemd-networkd の下で、管理用の IF を無効→有効にしたときにアドレスと経路が戻るか（戻らない場合に備えて、控えた値を付ける処理を入れた）。systemd-run の unit としての動作。実際の unit の起動にかかる時間（判定の時間の既定 300 秒で足りるか）

## 管理画面（`mapex-console`。`[console]`。既定は無効）

`mapex serve` を動かす unit。HTTPS（自己署名証明書）で、LAN 側のアドレスだけで待ち受ける（既定は TCP 8443）。
読み取り・診断・ログインと、設定の変更（下の「設定の変更」）。`mapex run` とは別のプロセスで、`mapex run` が止まっていても動く。

- 設定：`[console]`（`enabled`・`listen`・`port`・`hostnames`。システム診断の疎通の宛先の `check_ipv4`・`check_ipv6`・`check_name`）。`/etc/mapex/mapex.toml` か `/etc/mapex/console.toml` に書く
  （`mapex.toml` を先に探す）。無い、または `enabled = false` なら、unit は起動しない（失敗にもならない。`mapex serve needed` の終了コードで判定）
  - `listen` の既定は、ルーターの LAN 側のアドレス。全アドレス（`0.0.0.0`・`::`）と、WAN 側の IF のアドレスは設定のエラー
  - `hostnames`：アドレス以外の名前で画面を開く場合に書く。待ち受けるアドレスと、ここに書いた名前以外の Host で届いたリクエストは 421 で断る
- 順序：`mapex-net` の後（待ち受けるアドレスを `mapex-net` が付けるため）。`mapex-net` を止めると、一緒に止まる
- 異常終了：5 秒後に起動し直す

### 導入の手順

1. 証明書のディレクトリを作る：`sudo install -d -m 700 /etc/mapex/console`
   （unit が書き込めるのはここだけ。**無いと、unit は起動に失敗する**。証明書と鍵は、初回の起動で生成する）
2. 管理者パスワードを設定する：`sudo mapex serve passwd`（`/etc/mapex/console/passwd`、権限 600。10 文字以上）。
   未設定でも起動はするが、ログインできない。動いているあいだに変更すると、ログイン中のセッションはすべて切れる。
   以前の置き場所（`/etc/mapex/console.passwd`）のファイルは、新しい置き場所に一度も書いていないあいだだけ読む（導入済みの環境は、そのままで動く）。
   画面か `mapex serve passwd` で変更すると、新しい置き場所に書き、印（`/etc/mapex/console/passwd.migrated`）を置く。以後は、以前のファイルを読まない
   （新しいファイルが消えても、以前のパスワードは有効に戻らない）。`mapex serve passwd` は以前のファイルも消す。
   **画面から変更した場合は、以前のファイルが残る（unit からは消せない）ので、手で消す：`sudo rm -f /etc/mapex/console.passwd`**
3. 設定に `[console]`（`enabled = true`）を書く
4. `mapex-console.service` を `/etc/systemd/system/` に置き、`systemctl daemon-reload`、`systemctl enable --now mapex-console`
5. 診断の traceroute を使う場合は、パッケージ `traceroute`（または `iputils-tracepath`）を入れる（無ければ、画面はその旨を表示する）

画面は `https://<ルーターの LAN 側のアドレス>:8443/` で開く。自己署名証明書なので、ブラウザーは警告を出す。
証明書の指紋（SHA-256）は、`mapex serve` の起動の記録と、ログインの後の「システム」で確認できる。
証明書は、期限の 30 日前と、待ち受けるアドレス・ホスト名が変わったときに、起動のときに作り直す。

### 設定の変更（2026-12-31。testbed で、実物の `mapex config` につないで確認。実機・systemd では未実行）

管理画面は、設定ファイル（`mapex.toml`）を自分で書かない。unit も自分で起動し直さない。

- 画面で変更した内容は、保留（`/etc/mapex/console/pending.toml`、権限 600。設定ファイルの全文）に置く。登録のときに
  `mapex config validate` を通し、誤りは項目ごとに画面へ返す。保留は 1 つで、版の番号（設定ファイルと保留の内容から計算）が
  違う変更・適用は断る（2 つの画面からの同時の編集の検出）
- 適用の前に、`mapex config diff` の差分と影響（起動し直す unit、リンク断、LAN 側のアドレスの変更、NAT 表の消去）を画面に出す。
  秘密の値（community）は、API にも差分にも出さない
- 適用・確定・戻しは、`systemd-run --wait --collect --pipe -- mapex config apply --timeout <秒>｜confirm｜rollback` で実行する
  （一時的な unit。この unit の制限の外で動き、管理画面が止まっても続く）。確認待ちのタイマーは `mapex config` の側が持つ。
  結果は、標準出力の JSON が読めればそれで、読めなければ（管理画面が途中で止まった場合など）`mapex config status` で判断する。
  **管理画面そのものが起動し直される適用（`impact.restart` に `mapex-net` か `mapex-console` がある）は、`--pipe` を付けずに実行し**
  （CLI の出力は journal に出る。管理画面が先に終わっても、出力の書き込み先が無くならない）、結果は常に `mapex config status` で読む
- 状態の取得（`mapex config status` の起動）：確認待ち・適用の途中・中断のあいだは 2 秒ごと、それ以外は、画面を開いている接続があるときだけ 5 秒ごと。
  誰も開いていないあいだは起動しない（起動の直後の 1 回と、ログインの画面を開いたときの 5 秒に 1 回までを除く）。同時に起動するのは 1 つ。
  画面からの差分・履歴の読み取りは、同時に 2 つまで。確認待ちの残りの秒数は、読んだ値から経過の分を引いて画面へ渡す
- 確認待ちの時間は、適用のダイアログで 60・120・180・300 秒から選ぶ。既定は 60 秒、`mapex-net` 以下すべてを起動し直す適用は 180 秒
- 適用のプロセスが強制終了された状態（`interrupted`）では、画面は「適用が中断された」と「元に戻す」だけを出す
- 確認待ちのあいだは、ログインの前の画面にも「確認待ちであること」と残りの秒数だけを出す（`GET /api/v1/session` の `confirm`）
- 履歴（`mapex config history`。5 世代）の一覧を「システム」に出す。履歴からの復元は、履歴のファイル
  （`/etc/mapex/config-state/history/mapex.toml.<n>`）を保留に登録し、ほかの変更と同じ経路（差分の確認→適用→確定）で適用する
  （`mapex config restore-from-history` は使っていない）
- 設定ファイルからの復元と、履歴からの復元は、設定の全体の置き換えなので、次の制限を入れる
  - 登録（保留に入れる操作）に、現在のパスワードの入力が要る。それが出どころの保留の適用にも、現在のパスワードが要る
    （保留を編集した後・元に戻した後も、保留を破棄するまで同じ）
  - root が実行するコマンドと、読み書きするパスのキーは、現在の設定の値のままにする（アップロード・履歴の値は捨て、警告を差分の画面に出す）：
    `[services]` の全体、`[syslog] restart`・`fragment`、`[snmp] dir`、`[map] prefix_state`、`[backup] state`。`[console]` も現在のまま。
    これらのキーは、ルーターの上で設定ファイルを直接編集して変える
  - 管理画面からの差分と適用は、`mapex config diff`・`apply` に常に `--lock-paths` を付けて呼ぶ（上のキーが現在の設定と違えば、CLI が何も変更せずに断る。
    キーの一覧は `cfgcmd::LOCKED_KEYS` と同じ。`[console]` は CLI の対象外で、管理画面の側で現在のままにする）
- 「元に戻す」は、確認のダイアログを 1 段はさむ（適用した変更がリンク断を伴う場合は、戻すときにもリンクが落ちる旨を出す）
- 適用で `mapex-net` が起動し直されると、管理画面も一度止まる。ログイン中のセッションは `/etc/mapex/console/sessions.json`
  （権限 600。保存するのは、トークンの SHA-256 と時刻だけ。CSRF トークンは、セッションの値から計算するので保存しない）に残るので、起動し直した後も、ログインし直さずに同じ画面から確定できる。LAN 側のアドレスを変えた場合は、
  新しいアドレスで開いてログインし直す（Cookie がホストごとのため）。待ち受けるアドレスが変わると、`mapex serve` は終了し、
  unit の起動し直しで、新しいアドレスの待ち受け・証明書・Host の許可リストになる
- 画面から編集できる範囲：`[lan] address`、`[dhcp]`（固定の割り当てを含む）、`[dns]`（DNS リバインディングの対策の例外のドメイン `rebind_ok` を含む。使える文字は英数字と `-` `.` `_` だけ）、`[lan_ipv6]`、`[ntp]`、`[datapath] mode`、
  `[timeouts]`、`[syslog]`、`[snmp]`、`[[segments]]`・`[[routes]]`（「インターフェース」の画面）、`[[forward_rules]]`（「ファイアウォール」の画面。並べ替えができる）。
  表の配列（`[[segments]]`・`[[routes]]`・`[[forward_rules]]`）は、一覧の全体を置き換える（その節の中のコメントは残らない）。セグメントの IF は、本体にある IF のうち、
  役割（WAN・家の LAN・管理用・予備の回線・トンネル）の無いものから選ぶ（`GET /api/v1/interfaces/choices`）。値の形（名前に使える文字、IPv4 アドレスとして読めること、決まった値）は
  管理画面の側でも検査し、意味の検査（重なり、無いセグメントの指定など）は `mapex config validate` に任せる。エラーは、行と項目（`segments[0].iface` の形）に対応づけて表示する。
  `[roles]`・`[map]`・`[backup]`・`[console]` は編集できない。ほかの節は表示だけ。設定ファイルからの復元（アップロード）は、保留に登録するだけ
- 保守：管理者パスワードの変更、`mapex run` の起動し直し（`systemctl restart mapex-run.service`）、本体の再起動（`systemctl reboot`）。
  どれも現在のパスワードの入力が要る。起動し直しと再起動は、`systemd-run --on-active=2` で決まったコマンドだけを実行する
- 危険な操作（適用・確定・戻し・復元・パスワードの変更・起動し直し・再起動）は、journald に記録する（操作の種類と送信元。値は書かない）

### システム診断（2027-01-01。Docker の testbed で確認。実機に導入済みで、制限つきの unit の中から 1 回実行して確認した）

ルーターが正常に、安全に動いているかを、画面（「ツール」の「システム診断」）から点検する。項目ごとに、状態（正常・注意・異常・確認できない）、
判断の理由、対処を出す。ping・traceroute・DNS を手で実行する画面は、「通信の診断」に名前を変えた。

- 実行：画面を開くと 1 回実行する。「もう一度実行」で実行し直す。全体の上限は 15 秒（超えた項目は「確認できない」）。同時の実行は 1 つ（実行中の 2 回目は 429）
- API：`POST /api/v1/selfcheck`（実行して結果を返す）、`GET /api/v1/selfcheck`（直近の結果と、実行中かどうか）、
  `GET /api/v1/selfcheck/report?format=text|json`（結果のダウンロード）
- 直近の結果は、管理画面のプロセスのメモリーに持つ（管理画面を起動し直すと消える）。概要の画面に、直近の結果の要約を 1 行で出す
- 何も変更しない。実行するコマンドは、`systemctl show`・`systemctl list-units --failed`、`ip`、`nft list`、`ss`、`ping`、`chronyc tracking`、`ethtool`、
  `apt-get -s dist-upgrade`（`-o Debug::NoLocking=true`。変更もロックもしない）、`apt-config dump`、`sshd -T`。引数は、設定ファイルの値だけ（画面からの入力は渡さない）
- 結果に、契約者固有の値（プレフィックス、CE アドレス、共有 IPv4 アドレス、WAN 側のアドレス）と、秘密の値（パスワードのハッシュ、community）を入れない
  （結果をダウンロードして人に渡すことがあるため）。nftables の、設計に無い規則を表示するときは、アドレスを伏せる
- 疎通の宛先：`[console] check_ipv4`・`check_ipv6`・`check_name`（どれも省略できる）。既定は、IPv4 が `[backup] monitor_target`（あれば）か `8.8.8.8`、
  IPv6 が `2001:4860:4860::8888`、名前が `example.com`
- NAT の破棄（`lan_drop_full_*`・`lan_drop_race`）の「直近の増加」は、管理画面が 1 秒ごとに読んだ値の履歴（最大 10 分）から求める

項目は全部で 26（2027-01-01 に、トンネルから入る転送の制限を足した）。次の 4 項目は、設定に応じて出す（出さない項目は、件数にも数えない）：NAT 表・NIC の設定（LRO・RSS）・起動オプション（IOMMU）は
`mode = "xdp"` のときだけ、予備の回線は `[backup]` が有効なときだけ。`mode = "xdp"` で `[backup]` が無ければ 25 項目、`mode = "fallback"` で `[backup]` が無ければ 22 項目になる。

判断の基準

| 区分 | 項目 | 異常 | 注意 | 確認できない |
|---|---|---|---|---|
| 動作 | mapex のサービス（unit） | 設定で使う `mapex-net`・`mapex-run`・`mapex-dhcpcd@`・`mapex-dnsmasq` が active でない・導入されていない。失敗した unit に `mapex-*` がある | `mapex-snmpd`・`mapex-dhcpcd-backup@`・`mapex-console`・`chrony` が active でない。自動起動が無効。mapex 以外の unit が失敗している | `systemctl` を実行できない |
| 動作 | データパス（XDP） | `mode = "xdp"` で `mapex run` が止まっている、IF に XDP が載っていない | XDP が native 以外で載っている。転送を止めている（予備の回線・プレフィックスなし以外の理由）。`fallback` なのに XDP が載っている | IF の状態を読めない |
| 動作 | プレフィックス | 未取得。MAP の計算のエラー。期限までの残りが 10 分未満 | 残りが 1 時間未満 | — |
| 動作 | IPv4 の疎通（トンネル越し） | トンネルの IF が無い。ping（2 回）の応答が 0（予備の回線に切り替え中は注意） | 応答が一部だけ | ping を実行できない |
| 動作 | IPv6 の疎通 | 応答が 0（`[lan_ipv6]` が有効なとき） | 応答が 0（`[lan_ipv6]` が無効なとき）。応答が一部だけ | ping を実行できない |
| 動作 | 名前解決 | 応答が無い。NOERROR 以外（クエリ先は、DNS の中継が有効ならルーターの LAN 側のアドレス、無効なら `/etc/resolv.conf`） | 応答が空 | クエリ先が無い |
| 動作 | 時刻の同期 | 同期していない | ずれが 1 秒以上 | `chronyc` を読めない |
| 動作 | ip rule と nftables のテーブル | `inet mapex_fw` が無い。プレフィックスがあるのに `ip mapex_nat`・ip rule（優先度 1000・32800）が無い | — | `ip`・`nft` を実行できない |
| 動作 | WAN・LAN のリンク | WAN・LAN のリンク断 | セグメント・予備の回線の IF のリンク断。1 Gbps 未満 | 状態を読めない |
| 動作 | NAT 表 | 直近に `lan_drop_full_*` が増えた | 直近に `lan_drop_race` が増えた。使い回しの通信が上限の 80% 以上 | `mapex run` の表を読めない |
| 動作 | NIC の設定（LRO・RSS） | — | `mapex run` と同じ確認（LRO が on、LAN の UDP の RSS がアドレスだけ） | — |
| 動作 | 予備の回線 | — | 予備の回線に切り替え中。`mapex run` が止まっている（監視しない）。予備の回線が既定の経路を受け取っていない | — |
| 動作 | 設定の適用の状態 | 適用が中断されたまま。設定ファイルを読み直せない | 確認待ち・適用中 | `mapex config status` を読めない |
| ホスト | ディスクの空き（`/`・`/var`・`/var/log`・`/boot`） | 空きが 3% 未満 | 空きが 10% 未満。inode の空きが 5% 未満 | 読めない |
| ホスト | メモリー・負荷（起動からの時間も表示） | 使えるメモリーが 5% 未満。5 分の負荷が CPU の数の 2 倍を超える | 使えるメモリーが 10% 未満。5 分の負荷が CPU の数を超える | 読めない |
| ホスト | OS の更新 | — | セキュリティの更新が未適用。パッケージの一覧が 7 日より古い | 一覧が無い。`apt-get -s` を実行できない |
| ホスト | 自動更新 | — | unattended-upgrades が導入されていない・無効。`apt-daily-upgrade.timer` が動いていない。更新の後の自動の再起動が有効 | `apt-config` を実行できない |
| ホスト | 再起動の要否 | — | `/run/reboot-required` がある | — |
| ホスト | 起動オプション（IOMMU） | — | IOMMU が有効で、`iommu.passthrough=1`・`intel_iommu=off` などが無い | — |
| ホスト | 管理画面の証明書 | 期限切れ | 期限まで 30 日未満 | 期限を読めない |
| セキュリティ | WAN 側から届く待ち受け | `inet mapex_fw` が無い。input の規則が設計と違う（WAN・トンネル・予備の回線の IF の規則が無い、最後に破棄していない、設計に無い許可がある） | 規則は設計どおりで、WAN 側の IF のアドレスで待ち受けるサービスがある（DHCPv6 クライアントなどを除く） | `ss`・`nft` を実行できない |
| セキュリティ | トンネルから入る転送の制限（nftables） | `inet mapex_fw` が無い。forward に、トンネルの IF から入る転送を破棄する規則（`forward_tunnel_dropped` に数える規則）が無い。その規則より前に、トンネルから入る転送を通す、設計に無い規則がある（応答だけを通す規則は設計どおり）。対処は、`mapex-net` を起動し直す（実行ファイルが古い場合は、更新してから起動し直す） | ― | `nft` を実行できない |
| セキュリティ | SSH の設定 | パスワード認証が有効。空のパスワードを許可 | キーボード対話の認証が有効。`PermitRootLogin yes`。WAN 側のアドレスで待ち受け | `sshd -T` を実行できない |
| セキュリティ | 管理画面の待ち受けとパスワード | 全アドレス・WAN 側のアドレスで待ち受け | 管理用の IF のアドレスで待ち受け。パスワードのファイルが 365 日より古い。以前の置き場所にファイルが残っている | 待ち受けを読めない |
| セキュリティ | 秘密の値を持つファイルの権限 | パスワード・鍵のファイルを、ほかの利用者が読める。設定ファイルをほかの利用者が書ける | そのほかのファイル・ディレクトリの権限が設計より広い。持ち主が root 以外 | 読めない |
| セキュリティ | カーネルの設定（sysctl） | `net.ipv4.ip_forward` が 1 でない。`[lan_ipv6]` が有効で `net.ipv6.conf.all.forwarding` が 1 でない | 管理用の IF の `arp_ignore`・`arp_announce`、予備の回線の IF の `disable_ipv6` などが設計と違う | 読めない |

- 「導入時のままの管理者パスワード」は判定できない（既定のパスワードが無く、最初も `mapex serve passwd` で設定するため）。パスワードのファイルの更新日時で判断する
- `rp_filter` は、mapex が設定しないので、値の表示だけ
- 実機（2027-01-01。管理画面の API 経由で 1 回実行）：所要 1.0 秒。25 項目（`mode = "xdp"`、`[backup]` なし）のうち、正常 23・注意 2・異常 0・確認できない 0。
  トンネルから入る転送の制限の項目は正常で、設計に無い規則の誤検知は無かった。注意の 2 件は、未適用のセキュリティの更新と、以前の置き場所に残っているパスワードのファイル
  （この項目を足す前の版でも、24 項目のうち正常 22・注意 2 で、注意は同じ 2 件）。
  制限つきの unit（`ProtectSystem=strict` など）の中から、`systemctl`・`chronyc`・`apt-get -s`・`apt-config`・`sshd -T`・`ss -p`・`nft` をすべて実行できた。unit の制限は変更していない
- コマンドを実行できない項目は「確認できない」になり、理由（コマンドのエラー）が出る
- 未確認：`mode = "fallback"`・`[backup]` を有効にした設定での実機の結果、異常の検出の実機での動作（testbed では、ip rule の削除・forward の規則の削除・WAN 側のアドレスでの待ち受け・`mapex run` の停止で確認した）

### unit の制限

- root で動かす（BPF マップと nftables を読むため）。画面からの入力を引数に渡すのは、診断（ping・traceroute）だけ
  （設定の変更は、検査を通したファイルの場所を `mapex config` に渡す）
- 書き込める場所は `/etc/mapex/console` だけ（証明書、パスワード、保留中の設定、セッションの保存）（`ProtectSystem=strict`・`ReadWritePaths`）。`ProtectHome`・`PrivateTmp`・`NoNewPrivileges`
- `ProtectKernelModules`・`ProtectKernelLogs`・`ProtectControlGroups`・`ProtectClock`・`ProtectHostname`・`RestrictSUIDSGID`・
  `RestrictRealtime`・`LockPersonality`・`SystemCallArchitectures=native`・`LimitNOFILE=1024`
- capability の絞り込みは入れていない（実機での確認が要る）
- `mapex serve` の側の制限：同時の接続は全体で 64・送信元ごとに 16、ログインの失敗は送信元ごとに 10 分で 5 回まで（5 分受け付けない）

### 確認の範囲

- testbed：`console-check.sh`（170 項目。うちシステム診断は 21。Docker、veth だけの構成）。systemd は通していない。設定の変更は、実物の `mapex config` を使い、
  systemctl・systemd-run を差し替える（`mapex config` の隠し引数 `--test-systemctl`・`--test-systemd-run` を付けて呼ぶスクリプトを、`mapex serve --config-cli` に渡す。`mapex serve` は、`mapex config` へ環境変数を渡さない）。unit の起動・停止は記録するだけ。
  `mapex serve` 自身は、`systemd-run` を使わずに `mapex config` を実行する（testbed 用の引数 `--no-systemd-run`・`--config-state-dir`・`--maint-cmd`）
- 実機（2026-12-31）：制限つきの unit が systemd で起動し、HTTP/2 でログインして API が応答すること、再起動の後に自動で起動すること
- 未確認：制限つきの unit の中から `systemd-run` を実行できること、制限つきの unit の中から `mapex config status`・`history`
  （`/etc/mapex/config-state`）を読めること、適用で管理画面が起動し直された後の確定（testbed では管理画面は止まらない）、管理用の IF での待ち受け（nftables の `in_mgmt` に TCP 8443 を通す規則が無い）、IPv6 のアドレスでの待ち受け

## 設定の検査・比較・適用（`mapex config`。2026-12-31。testbed で確認。実機では、管理画面の API 経由で一部を確認）

管理画面と SSH から、同じ手順で設定ファイル（`/etc/mapex/mapex.toml`）を変更するためのコマンド。終了コードは、0＝成功、1＝検査や適用の失敗、2＝使い方の誤り。`--json` を付けると、結果を JSON の 1 行で出力する。

| コマンド | 動作 |
|---|---|
| `mapex config validate --file <新しい toml> [--json]` | 新しい設定ファイルを検査する（何も変更しない）。`mapex run`・`net up` と同じ読み込みの検査、`net plan` 相当の検査（ポートの分担、プレフィックスで決まる手順、管理用の IF のサブネットとの重なり）。JSON：`{"ok", "errors": [{"section", "key", "message"}], "warnings": [文]}` |
| `mapex config diff --file <新> [--config <現在>] [--lock-paths] [--json]` | 現在の設定ファイルとの差分と、適用の影響（何も変更しない）。新しい設定に誤りがあれば、validate と同じ形のエラー（終了コード 1）。JSON：`{"ok", "warnings", "changes": [{"section", "key", "change", "old", "new", "secret"}], "impact": {"restart": [unit 名], "link_down", "lan_address_change", "nat_reset"}}` |

| `mapex config apply --file <新> [--timeout 60] [--lock-paths] [--json]` | 検査 → 現在の設定を控える → 新しい設定を書く（一時ファイルに書いてから置き換える。権限 600）→ 影響に応じて unit を起動し直す → **確認待ち**に入って終了する。`--timeout` 秒のうちに `confirm` が無ければ、自動で元の設定に戻し、同じ方法で起動し直す。JSON：`{"ok": true, "state": "pending", "timeout", "deadline", "units_restarted", "warnings", "changes", "impact"}`。差分が無ければ `"state": "idle"`（何もしない）。検査の誤りは validate と同じ形。途中の失敗は `{"ok": false, "error", "rolled_back", "detail"}` |
| `mapex config confirm [--json]` | 確認待ちの適用を確定する（タイマーを止め、適用の前の設定を履歴に足す）。`{"ok": true, "result": "confirmed"}` |
| `mapex config rollback [--json]` | 確認待ちの適用を取り消して、元の設定に戻す（同じ方法で起動し直す）。`{"ok": true, "result": "rolled_back"}` |
| `mapex config status [--json]` | `{"ok": true, "state": "idle"｜"pending"｜"applying"｜"interrupted", "pending": {"remaining_secs", "started", "deadline", "timeout", "changes", "impact"}｜null, "last": {"result", "reason", "time"}｜null}`。`last.result` は `confirmed`・`rolled_back`（取り消し）・`rolled_back_auto`（時間切れ）・`rolled_back_boot`（再起動）・`failed`。時刻は UNIX 時刻（秒） |
| `mapex config history [--json]` | 履歴の一覧。`{"ok": true, "history": [{"n", "time", "bytes"}]}`。1 番が最も新しい。5 世代まで |
| `mapex config restore-from-history <n> [--timeout 60] [--lock-paths] [--json]` | 履歴の設定を適用する（apply と同じく、確認待ちに入る） |
| `mapex config recover` | 確認待ちのまま再起動された場合に、元の設定へ戻す。`mapex-net.service` の `ExecStartPre` が実行する（手で実行する必要は無い） |

共通の引数：`--config <現在の設定ファイル>`（既定は `/etc/mapex/mapex.toml`）、`--state-dir <置き場所>`（既定は `/etc/mapex/config-state`）、`--net-state <net up の状態ファイル>`（既定は `/run/mapex/net.state`）。

### 適用の動作

- **呼び出し方**：`apply`・`rollback` は unit を止める・起動するので、root で、サンドボックスの外で実行する。管理画面からは `systemd-run` 経由で呼ぶ（`mapex-net` 以下すべての適用では `mapex-console` も止まるため、管理画面のプロセスの子として実行すると、途中で止められる）。SSH から実行した場合は、途中で SSH が切れても最後まで実行する（SIGHUP・SIGTERM で途中で終わらない）
- **確認待ちのタイマー**：`systemd-run --unit=mapex-config-rollback --on-active=<秒>s` の一時的な timer unit が、`mapex config rollback --auto` を実行する。呼び出し元（管理画面、SSH）が終わっても動き続ける。確認待ちの時間は、unit の起動し直しが終わってから数える
  - タイマーは、unit を操作する前に「確認待ちの時間＋180 秒」で仕掛け、適用が終わったら確認待ちの時間で仕掛け直す。適用のプロセスが途中で終わっても（強制終了など）、最初のタイマーが元の設定に戻す（直近の結果は `rolled_back_auto`）。適用の前にタイマーを仕掛けられなければ、何も変更せずにエラーで終わる
  - 標準出力に書けない場合（呼び出し元が先に終わってパイプが切れた場合）も、適用・取り消しは最後まで進む
- **起動し直しの方法**（影響の表の範囲ごと）
  - `mapex-net` 以下すべて：`systemctl stop mapex-net`（その下の unit もすべて止まる）→ 設定を書く → `start mapex-net` → `mapex-run`（`mode = "xdp"` のとき）→ `mapex-dhcpcd@<WAN の IF>`（プレフィックスを固定していないとき）→ `mapex-dnsmasq`・`mapex-dhcpcd-backup@<IF>`・`mapex-snmpd`（新しい設定で使うとき）→ `mapex-console`（適用の前に動いていたとき）
  - それ以外：設定を書く → 対象の unit を `systemctl restart`（新しい設定で使わなくなった `mapex-dnsmasq`・`mapex-snmpd` は stop）
  - `mapex-net` が動いていないときは、設定ファイルだけを置き換える（`units_restarted` が false）。確認待ちには入る
- **元の設定に戻すとき**（途中の失敗、取り消し、時間切れ、止まった適用の片付け）：unit は、適用の前の状態（確認待ちの印に控える）へ戻す
  - 適用の前に `mapex-net` が動いていたなら、いま止まっていても（新しい設定で `mapex-net` の起動に失敗した後など）、「`stop mapex-net` → 設定を書く → 起動する」を行う。途中の unit の起動に失敗しても、残りの unit の起動を続ける（最初の失敗を結果に出す）
  - 適用の前に `mapex-console` が動いていたなら、戻した後に必ず `start mapex-console` を実行する（新しい設定で管理画面が起動に失敗していた場合も、元の設定で起動する）
- **途中の失敗**（unit の起動の失敗、タイマーを仕掛けられない）：その場で元の設定に戻し、同じ方法で起動し直す。確認待ちにはしない（終了コード 1）。直近の結果は `failed`
- **確認待ちのあいだの 2 回目の apply は拒否する**（終了コード 1）。ほかの apply・confirm・rollback の実行中も同じ
- **再起動**：確認待ちのタイマーは再起動で消える。起動時に `mapex-net.service` の `ExecStartPre`（`mapex config recover`）が、確認待ちの印の起動の ID（boot_id）が現在と違う場合に、元の設定へ戻してから `net up` を始める（直近の結果は `rolled_back_boot`）
- **置き場所**（`/etc/mapex/config-state`。権限 700、中のファイルは 600）：`pending.json`（確認待ちの印。差分＝秘密の値は入らない、影響、期限）、`rollback.toml`（控えた設定）、`last.json`（直近の結果）、`history/mapex.toml.<n>`（履歴）、`lock`
- **履歴**：確定（confirm）のたびに、適用の前の設定を 1 番に足す（5 世代を超えた分は消える）。取り消し・時間切れ・失敗では増えない
- **適用のプロセスが強制終了された場合**（2026-12-31 の追加）：適用の途中の印が残る。`status` は、適用のプロセスが動いていれば `applying`、動いていなければ `interrupted` を返す（適用のプロセスは、動いているあいだロックを持つ。ロックが取れるかどうかで判定する）。`interrupted` のときの片付け：
  - `mapex config rollback`：控えた設定に戻し、同じ方法で unit を起動し直す
  - 次の `mapex config apply`：先に控えた設定に戻して（unit の起動し直しを含む）から、今回の適用を始める（直近の結果に `failed` を記録する）
  - `mapex-net` の起動（`ExecStartPre` の `recover`）：設定ファイルだけを控えた設定に戻す（直近の結果は `failed`）
  - `confirm` はできない（終了コード 1）
- **実行するコマンドとファイルの場所のキーを変えさせない（`--lock-paths`）**：`apply`・`restore-from-history`・`diff` に付けると、下のキーが現在の設定ファイルと違う（追加・削除・変更のどれか）場合に、何も変更せずにエラーにする（終了コード 1。validate と同じ形で、`errors` にキーごとの項目が入る）。管理画面からの適用（設定の全体の置き換え・復元を含む）は、常に付けて呼ぶ。SSH からの適用（付けない場合）は、従来どおり変更できる
  - 理由：これらの値は、`net up`・unit が root でそのまま実行するコマンド（argv）と、root で書き込み・削除・読み取りを行うファイルの場所になる。管理画面にログインできる人が、設定の置き換えで任意のコマンドの実行・任意のファイルの上書きを行えないようにする
  - 対象のキー：`[services]` のすべて（`dnsmasq_dir`・`lease_file`・`dnsmasq_user`・`chrony_fragment`・`chrony_restart`・`resolved_fragment`・`resolved_reload`）、`[syslog] fragment`・`restart`、`[snmp] dir`、`[map] prefix_state`、`[backup] state`
  - 比較は設定ファイルの文字（値）で行う。既定値と同じ値を書き足した場合も、違いとして扱う
  - `[console]` のキーは、対象に入れていない（内容は管理画面の側が扱う）
- `recover` は、適用の実行中（適用が `mapex-net` を起動し直している途中）に呼ばれた場合、待たずに何もしないで終わる
- 制限
  - 確認待ちのあいだに、設定ファイルを手で書き換えた場合は考慮していない（戻すと、控えた設定になる）
  - WAN の IF 名を変えた場合、`mapex-dhcpcd@<IF>` の自動起動（enable）の付け替えは行わない（起動・停止だけ。再起動の後も使うには、手で `systemctl disable`・`enable` する）
  - 戻す処理も失敗した場合（`rolled_back` が false）：設定ファイルが元の内容に戻っていれば、控えと確認待ちの印は消える（unit が止まっていることがある。`systemctl status 'mapex-*'` で確認して、手で起動する）。設定ファイルを書けなかった場合は、控えと印を残す（`status` は `interrupted`。原因を除いてから `mapex config rollback` をやり直す。次の apply と、起動時の recover も、もう一度戻す）
  - `confirm` は、確認待ちの印を消してから、タイマーを止める（印を消した時点で確定）
  - ロック（`lock`）を開けない・取れない場合、`confirm`・`rollback` は何もせずにエラーで終わる（ロックなしでは進まない）
- **実機で確認済み**（2026-12-31。管理画面の API 経由。各 1 回）：`systemd-run` の一時的な timer unit による自動の戻し（`mapex-dnsmasq` だけの変更、`mapex-run` の起動し直し、`mapex-net` 以下すべて＝データパスの切り替え）、適用→確定、`mapex-net` 以下すべての適用で管理画面が起動し直された後の確定
- **実機で未確認**：SSH からの `mapex config` の実行、LAN 側のアドレスの変更、適用の失敗時（unit の起動の失敗）の戻し、適用の途中での中断、`ExecStartPre` の `recover`（確認待ちのままの再起動）、`mapex-run` の読み直し（`reload`。ポート開放）
- testbed では、systemctl・systemd-run を差し替えて確認した（`mapex config` の隠し引数 `--test-systemctl <コマンド>`・`--test-systemd-run <コマンド>`。再起動は `--test-boot-id <文字列>` で作る。どのサブコマンドの後にも書ける。タイマーから実行する `rollback --auto` にも、同じ引数が渡る）。環境変数（`MAPEX_CONFIG_*`）での差し替えは廃止した（root で動く適用が、呼び出し元の環境から実行するコマンドを受け取らないようにするため）

### JSON の補足

- `errors` の `section`・`key` は、エラーの文から分かる範囲で入れる（分からなければ空の文字列）。検査は最初の誤りで止まるので、`errors` は通常 1 件
- `changes`：節・キーの単位。`change` は `added`・`removed`・`changed`。入れ子の表は `notify.syslog`、表の配列は `segments[0]`・`dhcp.hosts[1]` の形の節になる。`old`・`new` は JSON の値（無ければ null）
- 秘密の値（キーの名前に `community`・`password`・`secret`・`token` を含むもの）は、`secret` が true になり、`old`・`new` を出さない
- 差分は設定ファイルの文字の比較で、既定値と同じ値を書き足した場合も差分になる

### どの変更が何を伴うか（影響の判定）

変更のあった節・キーごとに範囲を決め、いちばん広いものを使う。`mapex-net` 以下すべてになる変更が 1 つでもあれば、全体がそれになる。判断がつかないものは `mapex-net` 以下すべて（安全な側）にしている。

| 変更した節・キー | 起動し直す unit（`impact.restart`） | リンク断（`link_down`） | NAT 表の消去（`nat_reset`） |
|---|---|---|---|
| `[dhcp]`（`[[dhcp.hosts]]` を含む）、`[dns] upstream`・`rebind_ok`、`[lan_ipv6] ra` | `mapex-dnsmasq` | 無し | 無し |
| `[ntp]`、`[syslog]` | 設定の断片を置き直して、サービスに読み直させる（`impact.restart` には `chrony`・`rsyslog` と出る。mapex の unit は起動し直さない） | 無し | 無し |
| `[dns] enabled`・`use_for_router` | systemd-resolved の断片の置き直し（変わる場合。`systemd-resolved` と出る）と、`mapex-dnsmasq` | 無し | 無し |
| `[snmp] community`・`allow_from` | `mapex-snmpd` | 無し | 無し |
| `[console]` | `mapex-console` | 無し | 無し |
| `[timeouts]`、`[datapath]` の `xdp_mode`・`max_shared_conns`・`wan_spread_cpus`・`wan_spread_queue`・`gc_interval_ms` | `mapex-run` | あり | あり |
| `[[port_forwards]]`（ポート開放） | 無し。`mapex-run` に読み直させる（`systemctl reload mapex-run`。**`impact.reload` に `mapex-run` と出る**。`impact.restart` は空） | 無し | 無し（開放する外側ポートを、そのとき使っていた通信だけが切れる） |
| `[notify]` | 無し | 無し | 無し |
| 上のどれでもないもの：`[interfaces]`・`[roles]`・`[map]`・`[lan]`・`[lan_ipv6]`（`ra` 以外）・`[services]`・`[[segments]]`・`[[routes]]`・`[[forward_rules]]`・`[backup]`・`[snmp]`（上の 2 つ以外）・`[datapath]` の `mode`・`reserved_ports`・`mss`・`tunnel_mtu` | `mapex-net`、`mapex-run`（新しい設定が `mode = "xdp"` のとき）、`mapex-dhcpcd@<WAN の IF>`（プレフィックスを固定していないとき）、`mapex-dnsmasq`・`mapex-dhcpcd-backup@<IF>`・`mapex-snmpd`（新しい設定で使うとき）、`mapex-console` | あり（変更の前後のどちらかが `mode = "xdp"` のとき） | あり |

- `impact.reload`（2026-12-31 の追加）：起動し直さずに読み直させる unit。`[[port_forwards]]` の変更が含まれ、`mapex-run` を起動し直さない適用のときに `["mapex-run"]`、それ以外は空。`mapex-run` を起動し直す適用（`[timeouts]` など、`mapex-net` 以下すべて）では空（起動のときに読むため）。新しい設定が `mode = "fallback"` のときも空。適用のときに `mapex-run` が動いていなければ、何もしない（次の起動のときに読む）
- `lan_address_change`：`[lan] address` か、家の LAN の IF が変わるとき true（管理画面・SSH の到達先が変わる）
- 設定の断片（chrony・rsyslog・systemd-resolved。`net up` が置くもの）だけの変更は、断片の置き直しで適用する（2026-12-31 の追加）：変わった断片を消し、新しい断片を置いて、そのサービスに読み直させる。`net up` の状態ファイルの「元に戻すコマンド」も合わせて書き直すので、後の `net down` は新しい断片を消す。`impact.restart` の `chrony`・`rsyslog`・`systemd-resolved` は、mapex の unit ではなく、読み直させるサービスの名前
  - この形にするのは、断片のほかの `net up` の手順（アドレス、経路、nftables など）が、変更の前後で同じ場合だけ。違う場合は `mapex-net` 以下すべてにする
  - `net up` の状態ファイルの場所は `--net-state`（既定は `/run/mapex/net.state`）
- `mapex-net` を止めると、その下の unit（`mapex-console` を含む）も止まる。管理画面から適用した場合、画面は一度切れる
- データパスの切り替え（`[datapath] mode`）も、この経路で扱う（`mapex-net` 以下すべて。`fallback` では `mapex-run` を起動しない）
- 現在の設定ファイルが読めない・誤りがある場合は、`mapex-net` 以下すべてにする
- 確認：`cargo test`（`cfgcmd`）と、testbed の `config-check.sh`（74 項目）

### IF 名に使える文字（2026-12-31）

設定の IF 名（`[interfaces]` の物理 IF 名、`--wan-iface`・`--lan-iface`、`[[segments]] iface`、`[backup] iface`）は、1〜15 文字で、使える文字は英数字と `-` `_` `.` `@` `:` だけ（`.` と `..` は不可）。ほかの文字（引用符・空白・`/`・`;`・`{` など）を含むと、設定のエラーにする。理由：IF 名を、nftables の規則とコマンドの引数にそのまま入れるため。`cargo test`（`config`）で確認。

## ポート開放（静的 NAPT。`[[port_forwards]]`。2026-12-31。Docker の testbed で確認。実機に導入済みで、TCP の 1 件の追加・削除を確認した）

外（インターネット）から、自分の外側ポート宛てに始まる通信を、LAN の端末の決まったポートへ転送する。XDP の NAT 表の slot を固定で確保する。

```toml
[[port_forwards]]
name = "web"            # 任意
proto = "tcp"           # "tcp" か "udp"
external_port = 6770    # 自分のポートセットのうち、XDP の NAT 表が使うポート
internal_ip = "192.168.1.10"
internal_port = 8080
enabled = true          # 既定 true
```

- **外側ポートは、自分のポートセットの中からしか選べない**（MAP-E では、ほかのポートは自分に届かない）。通常経路に残したポート（末尾の `reserved_ports` 個）も使えない。使えるポートの一覧は `mapex port-forwards --json` の `xdp_ports`
- 検査（`mapex config validate`・`mapex run`・`net up` の読み込み）
  - エラー：`proto` が tcp・udp 以外、ポートが 0、32 件を超える、同じ (proto, external_port) の重複（無効の行を含む）、有効な行どうしで同じ (proto, internal_ip, internal_port)、`internal_ip` が家の LAN と `xdp = true` のセグメントのネットワークの外（ルーター自身・ネットワーク・ブロードキャストのアドレスも不可）、`external_port` が割り当ての範囲の外・通常経路に残したポート、プレフィックスが分かっているときに自分のポートセットに無い
  - 警告（`validate`）：プレフィックスをまだ受け取っていないので、自分のポートセットかどうかを判定できない。`mode = "fallback"`（ポート開放は効かない）
  - プレフィックスが変わって PSID が変わると、それまでの外側ポートは自分のポートセットから外れる。`mapex run` は、外れている行を入れずに、警告を 1 回記録する（warning の行には件数だけ。ポートとアドレスは、続く info の行）
- 動作
  - 戻り方向：固定の slot 宛てなら、外から始まる通信（TCP の SYN を含む）を通し、宛先を `internal_ip:internal_port` に書き換えて LAN へ送る。送信元は制限しない
  - 行き方向：端末が `internal_ip:internal_port` から外へ送る通信は、相手に関係なく、開放した外側ポートを使う（応答が、開放した外側ポートから出る）
  - 固定の slot は、タイムアウトの片付け・通常の割り当て・使い回しの対象にならない。XDP が使える外側ポートは、プロトコルごとに、開放の件数だけ減る
  - 端末の MAC アドレスは、`mapex run` が近隣の表（`ip neigh`）から読んで NAT 表に入れる。未解決のあいだは ARP を起こし（UDP の 9 番へ空のパケットを送る。間隔は 1 秒から 2 倍ずつ延ばし、30 秒まで）、外からのパケットは破棄して数える（`wan_drop_pin_no_l2`）。解決した後は 30 秒ごとに読み直す。端末がパケットを送れば、XDP もその場で覚える
    - 解決済みの値を、近隣の表の確認済みでない値（STALE）では書き直さない（端末を入れ替えた後、近隣の表に古い値が残っていることがあるため）。値が違うときは ARP を起こし、確認済み（REACHABLE など）になってから書き直す
  - ICMP エラーは、ほかの通信と同じに扱う
- 反映：`mapex run` は、起動のときと、SIGHUP（`systemctl reload mapex-run`）を受けたときに、設定ファイルの `[[port_forwards]]` だけを読み直す。XDP は載せたままで、リンクは落ちない。NAT 表も消さない
  - 開放を入れる外側ポートを、そのとき使っていた通信（その slot の持ち主と、その slot を使い回していた通信）は切れる。ほかの通信は続く
  - 開放する `internal_ip:internal_port` が、通常の割り当てで別の外側ポートを使っていた場合、その外側ポートは期限を待たずに空きに戻す（その外側ポート宛ての戻りは届かなくなる。使い回しの通信が残っていれば、持ち主だけを外す）
  - 外した開放の slot は、空きに戻る
  - `name` だけの変更では、入れ直さない（通信もカウンターもそのまま）
  - NAT 表の操作に失敗しても、`mapex run` は終了しない。失敗した開放は警告を記録して次の周期（既定 1 秒）にやり直し、途中まで触れた slot は空きに戻してから入れ直す。LAN 側の IF の情報を読めない開放は、表に触れずに（通信を切らずに）やり直す
  - SIGHUP は、起動の完了の通知（`READY=1`）の前から受け付ける
  - 設定が読めない・誤りがあるときは、警告を記録して、現在の開放のまま続ける
  - `mapex config apply` は、`[[port_forwards]]` だけの変更なら、この読み直しで適用する（上の「どの変更が何を伴うか」）。`systemctl reload` はシグナルを送った時点で成功を返すので、`apply` は、動いている NAT 表の固定の割り当てが新しい設定と合うまで待つ（0.2 秒ごとに 5 秒まで）。合わなければ適用の失敗として、元の設定に戻す。unit は `Type=notify` のまま（`notify-reload` にはしていない）。確認しない場合：予備の回線に切り替わっているあいだ、プレフィックスが無いあいだ、`mapex run` の表を開けないとき
  - **unit（`ExecReload`）と実行ファイルは、同じ版に更新する**。`ExecReload` の無い unit では `systemctl reload` が失敗する。SIGHUP を扱わない古い実行ファイルに SIGHUP を送ると、`mapex run` が終了する
- 検査のエラーの文は、ほかの表の配列と同じ「`[[port_forwards]] の N 番目 <キー> = …`」の形（JSON の `section` は `port_forwards`、`key` はそのキー）
- 表示：`mapex port-forwards --config <toml> [--json]`（何も変更しない。読むのは、設定ファイル、プレフィックスの状態ファイル、BPF のマップだけで、書き込みは無い。設定に誤りがあるときは、エラーで終わる）

  ```json
  {"running":true,"prefix":true,"xdp_ports":[4096, ...],
   "forwards":[{"name":"web","proto":"tcp","external_port":6770,"internal_ip":"192.168.1.10","internal_port":8080,
                "enabled":true,"state":"active","mac_resolved":true,"in_packets":0,"out_packets":0,"drop_no_l2":0}]}
  ```

  - `running`：動いている `mapex run` の NAT 表を読めた。`prefix`：プレフィックスが分かっている。`xdp_ports`：開放に使える外側ポート（プレフィックスが無ければ空）
  - `state`：`active`（入っていて、端末の MAC アドレスも解決済み）、`mac_unresolved`（入っているが未解決）、`disabled`、`no_prefix`、`not_in_port_set`、`not_installed`（`mapex run` が動いていない・まだ読み直していない）
  - `in_packets`・`out_packets`・`drop_no_l2`：開放ごとのパケット数（外から端末へ、端末から外へ、MAC アドレスが未解決で破棄）。開放を入れ直すと 0 に戻る
  - `mapex stats`：`nat_pinned_<proto>`（固定の slot の数。`nat_used_<proto>` に含まれる）、`wan_drop_pin_no_l2`
- 制限
  - TCP と UDP だけ。外側ポートの範囲の指定、送信元の制限は無い
  - LAN の端末から、自分の共有 IPv4 アドレスの開放したポート宛ての通信（ヘアピン）は届かない
  - 予備の回線に切り替わっているあいだは効かない（XDP の転送を止めているため。切り戻しの後に入れ直す。切り替え・切り戻しとの組み合わせは、testbed で確認していない）
  - 開放は 32 件まで
  - `xdp = true` のセグメントの端末も指定できるが、確認したのは家の LAN の端末だけ
- 確認：testbed の `pf-check.sh`（55 項目。うちポート開放は 50。Docker、veth だけの構成）、`config-check.sh` の [17]、`cargo test`（`pf`）
- 実機での確認（2026-12-31）：管理画面の API から TCP の開放を 1 件追加→適用（`mapex-run` は reload。起動し直し・リンク断なし）→ `active`・MAC アドレス解決済み→開放した内側のポートから外への TCP が固定の slot で往復→削除して固定の slot が 0 に戻る。実機で見ていないもの：外から始まる通信が端末に届くこと、UDP、通信を切る場合、MAC アドレスが未解決の場合
- 検証器が調べた命令数（Docker の testbed のカーネルでの値。`mapex verifier`）：最大は `lan_alloc` の 126,844（上限の約 12.7%）。`wan_ingress` は 59,013
- 性能への影響は計測していない。経路の変更は次のとおり：戻り方向は、要素の mode の比較が 1 回増える（固定の slot 宛てのときは、加えて、CPU ごとの配列を 1 回引いて数える）。行き方向は、配列の通信で、mode の比較が 1 回増える

## 導入の手順（実機のホストで行う。管理用の IF から SSH でつないだ状態で。実機では、`mapex-dhcpcd@` の起動と最後の enable を除いて実施済み）

`docs/deploy.md` の手順で、手動の `mapex net up`・`mapex run` での動作を確認した後に行う。手動で設定した状態が残っている場合は、先に `mapex run` を止めて `mapex net down` を実行する。

```sh
WAN=<WAN の IF 名>
sudo install -m 755 target/release/mapex /usr/local/bin/mapex
sudo install -d -m 700 /etc/mapex                      # mapex.toml（権限 600）は docs/deploy.md の手順で置く
sed "s/@WAN@/$WAN/g" crates/mapex/systemd/dhcpcd.conf.in | sudo install -m 644 /dev/stdin /etc/mapex/dhcpcd.conf
sudo install -m 755 crates/mapex/systemd/dhcpcd-hook /etc/mapex/dhcpcd-hook
sudo install -m 644 crates/mapex/systemd/mapex-net.service crates/mapex/systemd/mapex-run.service \
    'crates/mapex/systemd/mapex-dhcpcd@.service' /etc/systemd/system/
sudo systemctl daemon-reload
systemd-analyze verify /etc/systemd/system/mapex-net.service /etc/systemd/system/mapex-run.service "/etc/systemd/system/mapex-dhcpcd@$WAN.service"

# 起動（まだ enable しない。再起動すれば mapex は起動せず、導入前の状態で立ち上がる）
sudo systemctl start mapex-net.service                 # SSH の新しい接続ができることを確認する
sudo systemctl start mapex-run.service
sudo systemctl start "mapex-dhcpcd@$WAN.service"
systemctl status 'mapex-*'; sudo mapex prefix show; sudo mapex stats

# 動作を確認した後、再起動後も起動するようにする
sudo systemctl enable mapex-net.service mapex-run.service "mapex-dhcpcd@$WAN.service"
```

### systemd-networkd の設定の断片（`networkd-mapex.conf`。実機に導入済み。2026-12-31）

ホストのネットワークを systemd-networkd（netplan）が設定している場合は、mapex の unit を起動する前に、次の断片を置く。

```sh
sudo install -D -m 644 crates/mapex/systemd/networkd-mapex.conf /etc/systemd/networkd.conf.d/10-mapex.conf
sudo systemctl restart systemd-networkd                # mapex の unit を起動する前に行う
```

- 理由：systemd-networkd は、既定（`ManageForeignRoutingPolicyRules=yes`）では、再起動・再設定（`netplan apply` など）のときに、自分が入れていない `ip rule` を消す。実機で `netplan apply` を行うと、mapex の `ip rule`（LAN の IF から来た通信をトンネルの経路表へ送るものと、ルーター自身の通信のもの）が消えた（トンネルの経路表の経路は残った）。XDP の転送は続くが、ルーター自身の IPv4 と通常経路の転送（残したポートの通信、予備の回線）が止まる
- 断片は、`ip rule`（`ManageForeignRoutingPolicyRules=no`）と経路（`ManageForeignRoutes=no`）の両方を、networkd が消さない設定にする。実機では、断片を置いた後に再適用しても rule が残ることを確認した（2026-12-31）
- **`mapex run` の確認**：`mapex run` は 10 秒ごとに、状態ファイルにある `ip rule`（`net up`・プレフィックス・予備の回線の分）が残っているかを確認し、消えていれば入れ直して、警告（warning）を 1 行記録する（「mapex の ip rule が消えていたので、N 件を入れ直した」）。断片が無い場合や、ほかの原因で消えた場合の備え。止まる時間は最大で約 10 秒
  - 確認は、番号（pref）ごとの件数で行う。入れ直すのは `ip rule` だけで、経路・トンネル・nftables は確認しない
  - `mapex run` が止まっているあいだと、`mode = "fallback"` では、確認も入れ直しも行わない（断片が要る）
  - 確認：testbed の `pd-check.sh`（rule を消して、入れ直しと警告、その後のルーター自身の通信を見る）。networkd が消す動作そのものは、testbed では再現していない

元に戻す：

```sh
sudo systemctl disable --now "mapex-dhcpcd@$WAN.service" mapex-run.service mapex-net.service
sudo rm /etc/systemd/system/mapex-net.service /etc/systemd/system/mapex-run.service '/etc/systemd/system/mapex-dhcpcd@.service'
sudo rm /etc/systemd/networkd.conf.d/10-mapex.conf && sudo systemctl restart systemd-networkd
sudo systemctl daemon-reload
```

## 注意

- WAN の IF を systemd-networkd（netplan）の管理に入れない。入れると、RA と DHCPv6 を networkd と dhcpcd が二重に処理する
- `mapex-net` を止めると `/run/mapex`（プレフィックスの状態ファイルを含む）が消える。次の起動では、dhcpcd がプレフィックスを取得し直すまで IPv4 の通信はできない
- `mapex net down` が失敗したまま `mapex-net` が止まると、状態ファイルが消え、設定の一部が残る。その場合は再起動で消える（nftables・経路・アドレスは永続化していない）。NIC の RSS の設定だけは、ドライバの読み込み直しか再起動まで残る
- ログは journal に出る（`journalctl -u 'mapex-*'`）。プレフィックス、共有 IPv4 アドレス、PSID、CE アドレスが含まれる
