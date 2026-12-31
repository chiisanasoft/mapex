#!/usr/bin/env python3
"""MAP-E のパラメータ計算（testbed 用の参照実装）。

MAPルールと CE のプレフィックスから IPv4・PSID・CEアドレス・ポートセットを求める。
フェーズ2の mapex-core（Rust）とは独立した実装で、突き合わせの基準として使う。

出力は既定でシェル変数の代入（eval 用）。--ports で全ポートを1行ずつ出力する。
"""
import argparse
import ipaddress
import sys


def calc(rule_v6, rule_v4, ea_len, psid_offset, ce_prefix, fmt="rfc7597"):
    r6 = ipaddress.IPv6Network(rule_v6)
    r4 = ipaddress.IPv4Network(rule_v4)
    ce = ipaddress.IPv6Network(ce_prefix)

    v4_suffix_len = 32 - r4.prefixlen
    psid_len = ea_len - v4_suffix_len
    if psid_len < 0:
        raise ValueError("EAビット長が IPv4 サフィックス長より短い")
    if psid_offset + psid_len > 16:
        raise ValueError("PSIDオフセット + PSID長 が 16 を超える")
    if ce.prefixlen != r6.prefixlen + ea_len:
        raise ValueError(
            f"CEプレフィックス長 /{ce.prefixlen} が ルール長+EA長 "
            f"/{r6.prefixlen + ea_len} と一致しない"
        )
    if not ce.subnet_of(r6):
        raise ValueError("CEプレフィックスがルールの IPv6 プレフィックスに含まれない")
    if ce.prefixlen > 64:
        raise ValueError("CEプレフィックスが /64 より長い")

    ce_int = int(ce.network_address)
    ea = (ce_int >> (128 - r6.prefixlen - ea_len)) & ((1 << ea_len) - 1)
    v4_suffix = ea >> psid_len
    psid = ea & ((1 << psid_len) - 1)
    ipv4 = ipaddress.IPv4Address(int(r4.network_address) | v4_suffix)

    if fmt == "rfc7597":
        # IID = 0(16) | IPv4(32) | PSID(16)
        iid = (int(ipv4) << 16) | psid
    elif fmt == "draft03":
        # draft-ietf-softwire-map-03: IID = 0(8) | IPv4(32) | PSID(16) | 0(8)
        iid = (int(ipv4) << 24) | (psid << 8)
    else:
        raise ValueError(f"未知の CE アドレス形式: {fmt}")
    ce_addr = ipaddress.IPv6Address(ce_int | iid)

    m = 16 - psid_offset - psid_len  # ポートセット内の連番のビット数
    a_min = 1 if psid_offset > 0 else 0
    a_max = (1 << psid_offset) - 1
    ranges = []
    for a in range(a_min, a_max + 1):
        lo = (a << (16 - psid_offset)) | (psid << m)
        ranges.append((lo, lo + (1 << m) - 1))

    return {
        "ipv4": ipv4,
        "psid": psid,
        "psid_len": psid_len,
        "ea": ea,
        "ce_addr": ce_addr,
        "ranges": ranges,
        # 自分のポートかどうかの判定: (port & mask) == match かつ port >= min_port
        "port_mask": ((1 << psid_len) - 1) << m,
        "port_match": psid << m,
        "min_port": a_min << (16 - psid_offset),
    }


def main():
    p = argparse.ArgumentParser()
    p.add_argument("--rule-v6", required=True)
    p.add_argument("--rule-v4", required=True)
    p.add_argument("--ea-len", type=int, required=True)
    p.add_argument("--psid-offset", type=int, required=True)
    p.add_argument("--ce-prefix", required=True)
    p.add_argument("--format", default="rfc7597", choices=["rfc7597", "draft03"])
    p.add_argument("--prefix", default="CE_", help="シェル変数名の接頭辞")
    p.add_argument("--ports", action="store_true", help="全ポートを1行ずつ出力")
    a = p.parse_args()

    try:
        r = calc(a.rule_v6, a.rule_v4, a.ea_len, a.psid_offset, a.ce_prefix, a.format)
    except ValueError as e:
        print(f"mapcalc: {e}", file=sys.stderr)
        return 1

    if a.ports:
        for lo, hi in r["ranges"]:
            for port in range(lo, hi + 1):
                print(port)
        return 0

    px = a.prefix
    print(f"{px}IPV4={r['ipv4']}")
    print(f"{px}PSID={r['psid']}")
    print(f"{px}PSID_LEN={r['psid_len']}")
    print(f"{px}EA={r['ea']}")
    print(f"{px}ADDR={r['ce_addr']}")
    print(f"{px}PORT_MASK={r['port_mask']:#06x}")
    print(f"{px}PORT_MATCH={r['port_match']:#06x}")
    print(f"{px}MIN_PORT={r['min_port']}")
    print(f"{px}PORT_COUNT={sum(hi - lo + 1 for lo, hi in r['ranges'])}")
    print(f"{px}PORT_RANGES='{' '.join(f'{lo}-{hi}' for lo, hi in r['ranges'])}'")
    return 0


if __name__ == "__main__":
    sys.exit(main())
