<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/logo-dark.svg">
  <img src="docs/logo-light.svg" alt="mapex" width="96">
</picture>

# mapex

mapex は、MAP-E 方式の回線で IPv4 通信を行うための Linux ルーター用ソフトウェアです。BIGLOBE の「IPv6 オプション」で動作を確認しています。名前は **MAP-E** と **X**DP に由来します。

> [!WARNING]
> mapex は個人で開発している実験的なソフトウェアです。動作の保証はありません。設定ミスや不具合によって、家庭内のネットワークからインターネットに接続できなくなるおそれがあります。導入前に[制限事項と注意点](#制限事項と注意点)と[免責事項](#免責事項)をご確認ください。

> **English summary**
>
> mapex is a home-router implementation of the MAP-E CE (customer edge) for Japanese "v6 plus"-style IPv4-over-IPv6 services, tested on a BIGLOBE line.
> The IPv4 data path (NAPT + IPv4-in-IPv6 encapsulation, both directions) runs entirely in XDP (eBPF, written in Rust with aya); the control plane is a Rust CLI/daemon.
> Because a MAP-E subscriber only owns a small port set (typically 240 ports), the NAT state is kept in a small array indexed directly by the outer port, with per-destination port reuse when the array is full.
> It also drives standard Linux components (nftables, dnsmasq, chrony, dhcpcd) for IPv6, DHCP, DNS, NTP, segments, a backup uplink, and ships a web console with confirm-or-rollback configuration changes.
> It has been tested on one machine (Intel X540 / ixgbe, Ubuntu 24.04, kernel 6.8). Measured forwarding is about 3.0–3.3 Mpps per core for minimum-size frames on that machine; 10G line rate has **not** been measured.
> This is a personal project, not affiliated with any ISP, and comes with no warranty. Documentation is in Japanese.
> Licensed under `MIT OR Apache-2.0` (the eBPF programs: `MIT OR GPL-2.0-only`).

## MAP-E の仕組みと mapex の実装

MAP-E では、複数の契約者が 1 つの IPv4 アドレスを共有します。各契約者が使用できるポートの集合を「ポートセット」と呼びます。v6 プラス系のサービスでは、一般に 1 契約あたり 240 ポートが割り当てられます。

宅内ルーター（CE）は、LAN から届いた IPv4 パケットの送信元アドレスとポートを、共有 IPv4 アドレスと割り当て範囲内のポートに変換します（NAPT）。次に、パケットを IPv6 でカプセル化し、事業者の BR（Border Relay）に送信します。受信時は逆の処理を行います。

mapex は、これらの処理を XDP（eBPF）で実行し、Linux の通常の転送経路（`sk_buff`、netfilter、conntrack）を迂回します。制御には Rust で実装した CLI とデーモンを使用します。

- **NAT テーブルの検索**　ポートセットのサイズに合わせた配列を使います。戻りのパケットでは、宛先ポートから配列のインデックスを計算できるため、ハッシュ検索は不要です。
- **ポートの割り当て**　配列に空きがある間は、同じ内部アドレスとポートの組み合わせに対し、宛先にかかわらず同じ外部ポートを割り当てます（EIM）。空きがなくなると、宛先ごとに既存の外部ポートを再利用します。それでも割り当てられない場合は、パケットを破棄し、破棄数を記録します。
- **ポートの配分**　240 ポートのうち、224 ポートを XDP に割り当てます。残りの 16 ポートは、断片化されたパケットやルーター自身の通信などを処理する Linux の通常経路（`ip6tnl` + nftables）用に確保します。
- **Linux との役割分担**　XDP が処理するのは MAP-E の IPv4 転送のみです。IPv6 転送、DHCP、DNS、NTP などには Linux の標準機能や nftables、dnsmasq、chrony、dhcpcd を使います。これらは mapex の設定ファイルで構成できます。

```
            ┌──────────── 制御プレーン（Rust, ユーザー空間）────────────┐
            │ プレフィックス取得 → MAPルール照合 → IPv4/PSID/CE計算      │
            │ XDPプログラムとBPFマップの読み込み・設定                    │
            │ 期限切れエントリーの削除（タイムアウト）・統計・ログ        │
            └───────────────┬─────────────────────────────┘
                            │ BPFマップ
   LAN NIC ──XDP(lan_ingress)─┼─ NAT＋IPv6カプセル化 ─XDP_REDIRECT→ WAN NIC
   WAN NIC ──XDP(wan_ingress)─┴─ デカプセル化＋逆 NAPT ─XDP_REDIRECT→ LAN NIC
            （RA / DHCPv6 / ND / ICMPv6 など制御系は XDP_PASS で通常経路へ）
```

設計の前提と詳しい仕様は [docs/mapex.md](docs/mapex.md) をご覧ください。

## 開発の背景と設計方針

mapex を開発したきっかけは、家庭向けプロバイダーの MAP-E サービスで使える 10G 対応ルーターの価格が高かったことです。

一方、PC 用の 10G 対応ネットワークカード（PCIe）を調べてみると、思いのほか安く手に入りました。そこで、自宅で余っていた HP ProDesk 400 G5 にこのカードを取り付け、ルーターを自作することにしました。

設計上の課題の一つは、MAP-E で利用できるポート数の制約です。自宅のネットワークでは、同時セッション数が回線に割り当てられたポート数（240）を超えることがありました。

OpenWrt の `map` パッケージでは、標準設定で使用するのは最初の 16 ポートのみです。mapex では、16 ポートずつに分かれた 15 ブロックすべてを活用し、さらに宛先ごとに外部ポートを再利用できるようにしました。

また、MAP-E のポート割り当て規則を利用し、XDP から NAT テーブルを直接参照できるようにしました。

通常経路（`ip6tnl` + nftables）や他の実装との性能比較は行っていません。[性能測定結果](#性能測定結果)には、測定条件と実測値を掲載しています。

## 主な機能

| 分類 | 内容 |
|---|---|
| MAP-E | MAP ルールの照合と、IPv4 アドレス・PSID・CE アドレス・ポートセットの計算。CE アドレスは、draft-ietf-softwire-map-03 の形式（v6 プラス系）と RFC 7597 の形式に対応 |
| プレフィックスの取得 | DHCPv6-PD（dhcpcd とフック）。プレフィックスの更新・変更に、XDP を停止せずに追従する。固定値も指定可能 |
| XDP のデータ転送 | TCP・UDP・ICMP echo の NAPT、IPv4-in-IPv6 のカプセル化とデカプセル化、チェックサムの差分更新、TCP MSS の書き換え、ICMP エラーの変換、MTU を超えるパケットに対する Fragmentation Needed の応答 |
| NAT | ポートセットの配列（EIM）と、宛先ごとのポートの再利用。タイムアウトはプロトコルごとに設定できる |
| ポート開放 | 静的 NAPT（TCP・UDP）。外部ポートは割り当てられたポートセットの中から選ぶ。XDP を停止せずに反映する |
| WAN 側の受信処理の分散 | BR からのパケットは NIC の RSS では 1 つの CPU に集まるため、XDP の cpumap で複数の CPU へ振り分けられる（指定したときだけ有効） |
| IPv6 | LAN 側へのネイティブ IPv6 の提供（/64 の割り当て、RA、転送、フィルター）。通常経路で転送する |
| LAN 側のサービス | DHCP（IPv4。固定割り当てを含む）、DNS の中継、RA（dnsmasq）。NTP（chrony） |
| セグメント | 追加の LAN セグメント、静的経路、セグメント間のフィルター |
| 予備回線 | 主回線の監視と、予備回線（IPv4）への自動切り替え・自動復帰 |
| 設定の適用 | `mapex config`：検査 → 差分と影響の確認 → 適用 → 確定。確定しなければ、自動で元の設定に戻る |
| 管理画面 | 状態の表示（NAT テーブル、接続機器、統計など）、システム診断（動作・ホスト・セキュリティの点検）、通信の診断、設定の変更。HTTPS で、LAN 側だけで待ち受ける |
| 監視 | syslog の転送（rsyslog）、SNMP（snmpd。v2c、読み取り専用）、イベントの記録（リンクダウン、NAT の再利用の開始と破棄など） |
| フォールバック | XDP が止まっても、通常経路（残した 16 ポート）で通信が続く。全ポートを通常経路で使う設定にもできる |

表の「IPv6」「LAN 側のサービス」「予備回線」「管理画面」の各機能と、「監視」のうち syslog の転送と SNMP は、初期設定では無効です。「ポート開放」「WAN 側の受信処理の分散」「セグメント」は、設定ファイルに記述した場合にのみ有効になります。

## 動作確認の範囲と未検証の項目

実機での検証には、[検証環境](#検証環境)に記載した 1 台のルーターと BIGLOBE の回線を使用しました。他の回線や機器での動作は未確認です。

- **実機で確認済み**　DHCPv6-PD によるプレフィックスの取得、XDP による IPv4 転送、LAN 側への IPv6・DHCP・DNS・NTP の提供、systemd による自動起動と再起動、管理画面からの設定の適用・確定・自動ロールバック、ポート開放ルールの追加と削除
- **仮想環境（testbed）でのみ確認済み**　追加の LAN セグメント、静的経路、予備回線への切り替え、syslog 転送、SNMP
- **未検証**　10 Gbps 相当の負荷での動作、開放したポートへのインターネット側からの接続、実回線でのプレフィックス変更、ixgbe 以外のドライバーを使う NIC での動作

テストには `cargo test` と testbed の検証スクリプト（`testbed/*-check.sh`、`verify.sh`）を使用しています。機能ごとの検証状況、既知の制限事項、開発の経緯は [docs/status.md](docs/status.md) にまとめています。

## 性能測定結果

### 最小フレームでのパケット転送性能

2026 年 12 月 27 日に実機 1 台で測定しました。測定方法と全結果は [bench/fwd/README.md](bench/fwd/README.md) と [docs/status.md](docs/status.md) をご覧ください。

| 転送方向と CPU 構成 | 転送レート（パケット/秒） |
|---|---|
| LAN → WAN（1 コア） | 約 303 万 |
| WAN → LAN（1 コア） | 約 328 万 |
| LAN → WAN（2 コア） | 約 532 万 |
| WAN → LAN（cpumap で 2 コアに分散） | 約 565 万 |

Core i5-8500 搭載機で X540 の 2 ポートを直結し、LAN 側で FCS を含めて 64 バイトのフレームを使用しました。Linux カーネルは 6.8 で、IOMMU は無効です。負荷生成ツールも同じ機器で実行したため、別の機器から送信した場合よりも測定値が低い可能性があります。

- IOMMU が有効な場合（Linux カーネルの既定値）、1 コアあたりの転送レートは約 71〜72 万パケット/秒でした。
- **最小フレームでの 10 Gbps 相当の負荷（約 1,488 万パケット/秒）は未検証です。** 必要なコア数は計算上の見積もりです。遅延分布も測定していません。
- testbed（veth）での測定値は動作確認用です。

### 実回線での速度テスト（参考値）

2026 年 12 月 31 日に、10GBASE-T 対応端末を LAN ポートに直結し、ブラウザーで各測定先に対して 1 回ずつ測定しました。LAN・WAN ともにリンク速度は 10 Gbps です。IPv4 転送には XDP を使用し、WAN 側の受信処理を複数の CPU に分散する設定は指定していません（既定のまま）。

| サイト・サーバー | 経路 | 下り | 上り | ping |
|---|---|---|---|---|
| Speedtest（Ookla、マルチ接続）、IPA CyberLab 400G（東京） | IPv4（MAP-E） | 7,085.43 Mbps | 3,069.41 Mbps | 5 ms |
| Speedtest（Ookla、マルチ接続）、OneProvider（東京） | IPv4（MAP-E） | 7,508.82 Mbps | 549.56 Mbps | 18 ms |
| FAST.com（東京） | IPv6 | 5.3 Gbps | 2.8 Gbps | 3 ms（負荷時 4 ms） |

- 測定サイトに表示されたクライアントの IP アドレスから、IPv4 は MAP-E（XDP）、IPv6 は Linux の通常経路を使用したと推定しています。XDP のカウンターでは確認していません。
- 測定結果は接続先のサーバー、時間帯、端末によって変動します。**この値は mapex の処理性能の上限を示すものではありません。**
- 1 パケットを 1,500 バイトと仮定すると、7.5 Gbps は約 62 万パケット/秒に相当します。最小フレームで測定した 1 コアあたりの転送レート（約 303〜328 万パケット/秒）とは、パケットサイズも測定条件も異なります。

## 検証環境

| 項目 | 内容 |
|---|---|
| 本体 | HP ProDesk 400 G5 SFF（Core i5-8500、メモリ 8 GB） |
| NIC | Intel X540-AT2（10GBASE-T × 2、ixgbe）。1 ポート目を WAN、2 ポート目を LAN に使う。オンボードの 1G は管理用（XDP は使用しない） |
| OS | Ubuntu Server 24.04 LTS（カーネル 6.8） |
| 回線 | BIGLOBE の IPv6 オプション（MAP-E。CE アドレスは draft03 の形式、ポートセットは 240 ポート、プレフィックスは DHCPv6-PD の /56） |

LAN 側のリンク速度が 1 Gbps の場合も、XDP による転送を確認しました。

## 動作要件

- Linux カーネル 5.17 以降（`bpf_loop` を使う）
- ネイティブ XDP と `XDP_REDIRECT` に対応した NIC ポート（WAN 用と LAN 用に各 1 ポート）。動作確認済みのドライバーは ixgbe のみです。
- dhcpcd（DHCPv6-PD で取得する場合）、nftables、iproute2。使う機能に応じて dnsmasq、chrony、rsyslog、snmpd
- ビルドに必要なツールは[ビルド手順](#ビルド手順)をご覧ください。

### ixgbe 使用時の注意点

- **IOMMU**　検証環境では、IOMMU が有効な場合の転送レートは無効時の約 4 分の 1 でした。関連するカーネル起動オプションは `iommu.passthrough=1` と `intel_iommu=off` です。
- **LRO**　有効にすると XDP プログラムをアタッチできないため、無効のままにしてください。
- **転送先ポート**　`XDP_REDIRECT` の転送先にも XDP プログラムが必要です。mapex は WAN と LAN の両方にアタッチします。
- **リンクの一時切断**　XDP プログラムのアタッチ時とデタッチ時にリンクが一時的に切断されます。検証環境では直結時に約 4.5 秒、ONU 接続時に約 9 秒かかりました。mapex の起動時と停止時には、WAN と LAN の通信が一時的に中断します。

## ビルド手順

Linux 環境でビルドします。以下は Ubuntu 24.04 での例です（`testbed/Dockerfile` と同じ構成）。

```sh
sudo apt-get install -y build-essential curl zstd ca-certificates

# Rust：stable と nightly（eBPF のプログラムは nightly と rust-src でビルドする）
curl -sSf https://sh.rustup.rs | sh -s -- -y --profile minimal --default-toolchain stable
. "$HOME/.cargo/env"
rustup toolchain install nightly --profile minimal --component rust-src

# bpf-linker（配布されているバイナリを使う）
curl -sSfL "https://github.com/aya-rs/bpf-linker/releases/latest/download/bpf-linker-$(uname -m)-unknown-linux-musl.tar.zst" -o /tmp/bpf-linker.tar.zst
sudo tar --zstd -xpf /tmp/bpf-linker.tar.zst -C /usr/local/bin

git clone https://github.com/chiisanasoft/mapex.git
cd mapex
cargo build --release      # 実行ファイルは target/release/mapex
```

- `crates/mapex` の `build.rs` が eBPF プログラム（`crates/mapex-ebpf`）をビルドし、実行ファイルに埋め込みます。eBPF プログラムを別途ビルドする必要はありません。
- Rust 2024 Edition を使用するため、Rust 1.85 以降が必要です。
- **通常のビルドに Node.js は不要です。** リポジトリに含まれるビルド済みの管理画面（`web/dist/`）が実行ファイルに埋め込まれます。管理画面を再ビルドする場合のみ、`cd web && npm ci && npm run build` を実行し、リポジトリのルートに戻って `cargo build --release` を再実行してください。
- macOS では `testbed/docker-run.sh cargo build --release` を実行します。開発用コンテナ内でビルドした実行ファイルは Docker ボリュームに保存され、testbed コンテナから利用できます。Mac に Rust をインストールする必要はありません。

## 仮想環境（testbed）での動作確認

専用のルーターや実回線がなくても、ネットワーク名前空間と veth を使った仮想環境で mapex を試せます。環境には BR の動作を模擬する仕組みも含まれます。ホストのネットワーク設定は変更しません。

検証用の MAP ルールとアドレスは検証用に設定した仮の値です。たとえば、プレフィックス `2001:db8:42:a700::/56` から IPv4 アドレス `192.0.2.66` と PSID 167 を算出します。

### Linux（root 権限で実行）

```sh
cargo build --release
sudo testbed/up.sh              # 検証環境を作る
sudo testbed/verify.sh          # 通常経路（ip6tnl + nftables）での確認
sudo testbed/verify.sh --xdp    # mapex run（XDP）を動かした状態での確認
sudo testbed/down.sh            # 完全に削除する
```

### macOS（Docker Desktop）

特権コンテナ内で Linux と同じ検証スクリプトを実行します。

```sh
testbed/docker-run.sh start                    # イメージのビルドとコンテナの起動
testbed/docker-run.sh cargo build --release
testbed/docker-run.sh up
testbed/docker-run.sh verify --xdp
testbed/docker-run.sh down
testbed/docker-run.sh stop                     # コンテナごと削除する
```

機能ごとの検証スクリプト（`net-check.sh`、`pd-check.sh`、`lan-check.sh`、`pf-check.sh` など）と、実機の物理ポートを使う構成は [testbed/README.md](testbed/README.md) をご覧ください。

## 実機への導入手順

詳しい手順は [docs/deploy.md](docs/deploy.md)、systemd ユニットの設定は [crates/mapex/systemd/README.md](crates/mapex/systemd/README.md) をご覧ください。

1. 設定ファイル `/etc/mapex/mapex.toml` を作成します。**MAP ルールと BR のアドレスは、契約回線に対応する値をご自身で確認して指定してください。** 詳しくは[制限事項と注意点](#制限事項と注意点)をご覧ください。
   - MAP ルール（IPv6・IPv4 プレフィックス、EA ビット長、PSID オフセット）、BR の IPv6 アドレス、CE アドレスの形式を指定します。記述例は [docs/deploy.md](docs/deploy.md) の第 2 節にあります。既存ルーターの表示や ONU とルーター間のパケットから値を確認した方法は、[docs/status.md](docs/status.md) の「実回線で確認したこと」をご覧ください。
   - 値の検算には、参照実装の `testbed/lib/mapcalc.py`（`--rule-v6`・`--rule-v4`・`--ea-len`・`--psid-offset`・`--ce-prefix <受け取ったプレフィックス>`・`--format draft03`）を使用できます。IPv4 アドレス、PSID、CE アドレス、ポートの範囲を表示します。観測値と照合してください。起動後は、`mapex prefix show --config <path>` で、受け取ったプレフィックスと計算したパラメータを確認できます
2. `mapex net plan --config <path>` で、通常経路の設定、ルーター宛ての通信制限、ルーティング設定を確認します。
3. `mapex net up` → `mapex run` → dhcpcd の順に起動します。対応する systemd ユニットは `mapex-net`、`mapex-run`、`mapex-dhcpcd@<WAN の IF>` です。停止時は逆の順序で停止し、`mapex net down` で変更を元に戻します。
4. 稼働中の設定変更には `mapex config`（validate・diff・apply・confirm）または Web 管理画面を使用します。

### 主なコマンド

| コマンド | 内容 |
|---|---|
| `mapex run` | XDP プログラムをアタッチし、期限切れの NAT エントリーの削除、プレフィックス変更への追従、予備回線の監視を行う常駐プロセスを起動 |
| `mapex net plan`・`up`・`down` | 通常経路、通信制限、ルーティング、NIC の設定内容を確認・適用・復元 |
| `mapex prefix`・`backup` | プレフィックス・予備回線の状態の表示と、dhcpcd のフックからの設定 |
| `mapex config` | 設定の検査、差分と影響の表示、適用、確定、取り消し、履歴 |
| `mapex port-forwards`・`stats` | ポート開放の状態／カウンターと NAT エントリー数 |
| `mapex serve` | 管理画面 |

## 設定ファイルと優先順位

設定ファイルは TOML 形式です。設定例と各キーの説明は [config/mapex.example.toml](config/mapex.example.toml) にあります。インターフェース名は検証機のものです。MAP ルールとアドレスには説明用の値を使用しています。

同じ項目を複数の方法で指定した場合は、**コマンドライン引数 → 設定ファイル → 既定値**の順で優先されます。

## Web 管理画面

Web 管理画面は既定で無効です。有効にすると、`mapex serve`（systemd ユニットは `mapex-console`）がルーターの LAN 側アドレスでのみ HTTPS 接続を受け付けます。既定のポートは 8443 です。自己署名証明書を使用し、管理者パスワードで認証します。

設定変更は一旦保留されます。差分と影響を確認してから適用し、制限時間内に確定してください。**時間内に確定しなかった場合は、変更前の設定に自動的に戻ります。**

導入手順は [docs/deploy.md](docs/deploy.md) の第 8 節、設計の詳細は [docs/design/webui.md](docs/design/webui.md) をご覧ください。

## テストの実行方法

```sh
cargo test                                    # Linux
testbed/docker-run.sh cargo test --release    # macOS（開発用のコンテナの中で実行する）
```

- `cargo test` では単体テストのみを実行します。XDP を有効にした状態での動作確認には、testbed の `verify.sh --xdp` と各機能の `*-check.sh` を使用します。使い方は [testbed/README.md](testbed/README.md)、検証範囲は [docs/status.md](docs/status.md) をご覧ください。
- 性能測定の手順とスクリプトは [bench/fwd/README.md](bench/fwd/README.md) をご覧ください。

## リポジトリの構成

| 場所 | 内容 |
|---|---|
| `crates/mapex/` | 制御プレーンの CLI／デーモンと、管理画面のサーバー。`systemd/` に unit と dhcpcd の設定・フックがある |
| `crates/mapex-ebpf/` | XDP プログラム（eBPF）。`crates/mapex` の `build.rs` がビルドする |
| `crates/mapex-core/` | MAP ルールの照合とパラメータの計算（純粋関数） |
| `crates/mapex-common/` | ユーザー空間と eBPF で共有する型（no_std） |
| `web/` | 管理画面のフロントエンド（React + TypeScript）。ビルドした結果（`web/dist/`）を実行ファイルに埋め込む |
| `testbed/` | 名前空間と veth の検証環境と、検証スクリプト |
| `bench/` | 性能測定スクリプトと結果 |
| `config/` | 設定ファイルの例 |
| `docs/` | [mapex.md](docs/mapex.md)（設計の前提と仕様の詳細）、[status.md](docs/status.md)（検証状況と測定結果）、[deploy.md](docs/deploy.md)（導入の手順）、`design/`（管理画面・ルーター機能・通知・インターフェースの設計書） |

## 制限事項と注意点

- **事業者の実際の MAP ルール、BR のアドレス、契約者固有の情報はリポジトリに含まれていません。** 設定例にはドキュメント用のアドレスを使用しています。契約回線の設定値はご自身で確認してください。
- BIGLOBE の 1 回線で得られた観測値には、2 通りの MAP ルールが合致しました。そのため、ルールのプレフィックスと EA ビット長は一意に特定できていません。検証回線での接続に支障はありませんでした。DHCPv6 による MAP ルールの取得可否は未確認のため、設定ファイルに明記してください。
- MAP-E の仕組み上、外部からの接続を受け付けられるのは、割り当てられたポートセットの範囲内に限られます。**80 番や 443 番など、任意のポートを自由に開放することはできません。**
- ポート開放は TCP と UDP にのみ対応し、送信元の制限はありません。LAN 内の端末から自身の共有 IPv4 アドレスの開放ポートに接続するヘアピン NAT には対応していません。
- 断片化されたパケット、IP オプション付きのパケット、トンネルの MTU（1,460 バイト）を超えるパケットは通常経路で処理します。通常経路で使える外部ポートは 16 個です。
- LAN 端末の IPv6 アドレス設定には RA のみを使用します。DHCPv6 によるアドレス配布は未実装です。WAN 側から LAN 端末の IPv6 アドレス宛てに開始される通信は破棄します。
- VLAN タグの処理、UPnP、NAT-PMP、PPPoE は未実装です。
- NAT テーブルに空きがない場合の制限など、詳細は [docs/status.md](docs/status.md) と [docs/mapex.md](docs/mapex.md) をご覧ください。
- 実機への導入前に、`mapex net plan` の出力とルーター宛ての通信を制限する nftables のルールを確認してください。

## 免責事項

- mapex は個人で開発しているプロジェクトです。BIGLOBE を含む通信事業者や機器メーカーとは関係がなく、各社からの承認や支援も受けていません。
- 本ソフトウェアは無保証で提供されます。利用に伴う通信の停止、機器・回線の不具合、その他の損害について、作者は責任を負いません。詳しい条件は各ライセンスの条文をご確認ください。
- 事業者が提供する機器以外のルーターを接続できるかどうかは、ご契約内容や利用規約をご確認ください。事業者のサポート対象外となる場合があります。

## 脆弱性の報告方法

脆弱性を発見した場合は、**公開の Issue に詳細を記載しないでください。** [リポジトリ](https://github.com/chiisanasoft/mapex)の「Security」タブから「Report a vulnerability」を選び、非公開でご報告ください。詳細は [SECURITY.md](SECURITY.md) をご覧ください。

## ライセンス

| 対象 | ライセンス | 文面 |
|---|---|---|
| 以下の eBPF 関連ファイルを除くすべて（`crates/mapex`、`crates/mapex-core`、`crates/mapex-common`、`web/`、スクリプト、文書） | `MIT OR Apache-2.0`（どちらかを選べる） | [LICENSE-MIT](LICENSE-MIT)、[LICENSE-APACHE](LICENSE-APACHE) |
| eBPF のプログラム（`crates/mapex-ebpf`）と、eBPF プログラム用パッチ（`bench/experiments/wanload.patch`） | `MIT OR GPL-2.0-only`（どちらかを選べる） | [LICENSE-MIT](LICENSE-MIT)、[crates/mapex-ebpf/LICENSE-GPL-2.0](crates/mapex-ebpf/LICENSE-GPL-2.0) |

eBPF プログラムのライセンスは、カーネルへの読み込み時に指定する文字列（`Dual MIT/GPL`）に合わせています。各クレートの `Cargo.toml` にも対応するライセンスを記載しています。

### 同梱ライブラリとフォント
管理画面のビルド成果物（`web/dist/`）には、React、React DOM、Scheduler、uPlot（MIT）と、IBM Plex Sans、IBM Plex Mono（SIL Open Font License 1.1）が含まれます。これらは実行ファイルにも埋め込まれます。6 件の著作権表示とライセンス全文は [THIRD-PARTY-NOTICES.md](THIRD-PARTY-NOTICES.md) と管理画面の「システム」で確認できます。

プロジェクトのひな形には [aya-template](https://github.com/aya-rs/aya-template) を使用しました。対象はワークスペース構成、ビルドスクリプト、eBPF の panic ハンドラーとライセンス定義です。

ビルド時に Cargo が取得する Rust の依存クレートには、MIT、Apache-2.0、BSD、ISC などの許容型ライセンスが適用されます。

## 開発への参加方法

Issue や Pull Request を歓迎します。投稿する際は、プレフィックス、IP アドレス、MAC アドレスなど、回線や機器に固有の情報を削除してください。

コントリビューションには、変更対象と同じライセンス条件が適用されます。詳しくは[ライセンス](#ライセンス)をご確認ください。

> Unless you explicitly state otherwise, any contribution intentionally submitted for inclusion in this project by you, as defined in the Apache-2.0 license, shall be dual licensed as above (`MIT OR Apache-2.0`, or `MIT OR GPL-2.0-only` for `crates/mapex-ebpf`), without any additional terms or conditions.
