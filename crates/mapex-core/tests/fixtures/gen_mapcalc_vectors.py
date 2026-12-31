#!/usr/bin/env python3
"""testbed/lib/mapcalc.py（Python の参照実装）の計算結果を、照合用のファイルに書き出す。

    python3 crates/mapex-core/tests/fixtures/gen_mapcalc_vectors.py \
        > crates/mapex-core/tests/fixtures/mapcalc_vectors.txt

mapex-core の tests/mapcalc_parity.rs がこのファイルを読み、同じ入力で結果が一致することを確認する。
mapcalc.py を変更したときは再生成する。アドレスはすべてドキュメント用。
"""
import ipaddress
import pathlib
import sys

ROOT = pathlib.Path(__file__).resolve().parents[4]
sys.path.insert(0, str(ROOT / "testbed" / "lib"))
sys.dont_write_bytecode = True
import mapcalc  # noqa: E402

# (ルール IPv6, ルール IPv4, EA ビット長, PSID オフセット, EA ビットの値の一覧)
CASES = [
    # 学習用の仮ルール（a=4, k=8, m=4）
    ("2001:db8::/40", "192.0.2.0/24", 16, 4, [0x42A7, 0x42A8, 0x0000, 0xFFFF, 0x0100, 0x80FF, 0x7F01]),
    # a=6, k=8, m=2
    ("2001:db8::/40", "192.0.2.0/24", 16, 6, [0x42A7, 0x0001, 0xFFFF]),
    # a=0（A の欄が無い）, k=8, m=8
    ("2001:db8::/40", "192.0.2.0/24", 16, 0, [0x42A7, 0x0000, 0xFFFF]),
    # k=0（ポートを共有しない）, a=4
    ("2001:db8::/48", "203.0.113.0/24", 8, 4, [0x00, 0x0A, 0xFF]),
    # a=0, k=0（全ポート）
    ("2001:db8::/48", "203.0.113.0/24", 8, 0, [0x0A]),
    # IPv4 プレフィックス /25, k=6, m=6
    ("2001:db8:8000::/35", "192.0.2.128/25", 13, 4, [0x0000, 0x1FFF, 0x0A95]),
    # k=4, m=8
    ("2001:db8:1000::/44", "203.0.113.0/24", 12, 4, [0x000, 0xFFF, 0x42A]),
    # a=1, k=15, m=0（1 ポート）
    ("2001:db8::/33", "192.0.2.0/24", 23, 1, [0x000000, 0x7FFFFF, 0x21D3A7]),
    # a=8, k=8, m=0
    ("2001:db8::/40", "192.0.2.0/24", 16, 8, [0x42A7, 0x00FF]),
    # エンドユーザープレフィックスが /64
    ("2001:db8::/48", "192.0.2.0/24", 16, 4, [0x42A7, 0xC3FE]),
]

print("# gen_mapcalc_vectors.py の出力。手で編集しない。")
print("# rule_v6 rule_v4 ea_len psid_offset ce_prefix format ipv4 psid psid_len ea ce_addr"
      " port_mask port_match min_port port_count ranges")
for rule_v6, rule_v4, ea_len, offset, eas in CASES:
    r6 = ipaddress.IPv6Network(rule_v6)
    plen = r6.prefixlen + ea_len
    for ea in eas:
        ce_int = int(r6.network_address) | (ea << (128 - plen))
        ce_prefix = f"{ipaddress.IPv6Address(ce_int)}/{plen}"
        for fmt in ("rfc7597", "draft03"):
            r = mapcalc.calc(rule_v6, rule_v4, ea_len, offset, ce_prefix, fmt)
            count = sum(hi - lo + 1 for lo, hi in r["ranges"])
            ranges = ",".join(f"{lo}-{hi}" for lo, hi in r["ranges"])
            print(rule_v6, rule_v4, ea_len, offset, ce_prefix, fmt, r["ipv4"], r["psid"],
                  r["psid_len"], r["ea"], r["ce_addr"], r["port_mask"], r["port_match"],
                  r["min_port"], count, ranges)
