# Security Policy

## Reporting a vulnerability

Please do **not** report security vulnerabilities in public issues, pull requests or discussions.

Report them privately through GitHub: open the **Security** tab of this repository and choose **Report a vulnerability** (https://github.com/chiisanasoft/mapex/security/advisories/new).

Please include:

- what the problem is and what an attacker could do with it,
- the version (commit) you tested and the relevant part of your configuration,
- steps to reproduce, if you have them.

Do not include values specific to your line or network (delegated prefix, shared IPv4 address, port ranges, MAC addresses, passwords, SNMP community strings). Replace them with documentation addresses such as `2001:db8::/32` and `192.0.2.0/24`.

mapex is a personal project maintained on a best-effort basis; there is no guaranteed response time. Only the latest state of the `main` branch is supported.

## 脆弱性の報告

脆弱性は、公開の Issue・Pull Request・Discussions には**書かないでください**。

GitHub の非公開の報告で知らせてください：このリポジトリの **Security** タブの **Report a vulnerability**（https://github.com/chiisanasoft/mapex/security/advisories/new）。

報告には、次を書いてください。

- 問題の内容と、攻撃者に何ができるか
- 確認した版（コミット）と、関係する設定の部分
- 再現の手順（分かる場合）

回線・ネットワークの固有の値（受け取ったプレフィックス、共有の IPv4 アドレス、ポートの範囲、MAC アドレス、パスワード、SNMP の community）は書かず、ドキュメント用のアドレス（`2001:db8::/32`、`192.0.2.0/24` など）に置き換えてください。

mapex は個人のプロジェクトで、対応は可能な範囲で行います。回答までの時間は約束できません。対象は `main` ブランチの最新の状態だけです。
