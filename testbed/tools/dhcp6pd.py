#!/usr/bin/env python3
"""testbed 用の小さな DHCPv6-PD サーバー（標準ライブラリだけ）。上流のルーターの RA も送る。

    dhcp6pd.py IF 制御ファイル ログファイル [--t1 秒] [--t2 秒] [--valid 秒] [--ra-interval 秒]

実回線で観測した動作に合わせている：
  - Solicit → Advertise → Request → Reply の 4 回のやり取り（rapid-commit には応じない）
  - IA_PD にプレフィックスを 1 つ入れて返す（T1・T2・valid は引数。preferred は valid と同じ）
  - RA は M・O フラグあり、プレフィックス情報なし

制御ファイル（1 行に 1 項目。要求を受けるたびに読み直す）で動作を切り替える：
  prefix=2001:db8:42:a700::/56   配るプレフィックス。変えると、次の Renew・Rebind で、古いプレフィックスを
                                 有効期間 0 で返し、新しいプレフィックスを配る
  silent=1                       応答しない（サーバーに届かない状態の確認用）
  no_vendor_class=1              vendor-class（オプション 16）付きのメッセージには応答しない
                                 （実回線のサーバーは、vendor-class 付きの Solicit に応答しなかった）

ログファイルには、受信・送信したメッセージを 1 行ずつ書く（確認用）：
  rx SOLICIT duid_type=3 rapid_commit=0 reconf_accept=1 ia_pd=1 oro=23,24 prefix=- vendor_class=0
  tx ADVERTISE prefix=2001:db8:42:a700::/56 t1=... t2=... valid=...

実際の網の動作の再現ではない（再送の制御、複数のクライアント、認証、Reconfigure は扱わない）。
"""
import argparse
import ipaddress
import os
import select
import socket
import struct
import time

SOLICIT, ADVERTISE, REQUEST, CONFIRM, RENEW, REBIND, REPLY, RELEASE, DECLINE = range(1, 10)
NAMES = {1: "SOLICIT", 2: "ADVERTISE", 3: "REQUEST", 4: "CONFIRM", 5: "RENEW", 6: "REBIND", 7: "REPLY",
         8: "RELEASE", 9: "DECLINE", 11: "INFORMATION-REQUEST"}
OPT_CLIENTID, OPT_SERVERID, OPT_ORO, OPT_STATUS, OPT_RAPID_COMMIT, OPT_VENDOR_CLASS = 1, 2, 6, 13, 14, 16
OPT_RECONF_ACCEPT, OPT_DNS, OPT_IA_PD, OPT_IAPREFIX = 20, 23, 25, 26
SERVER_DUID = bytes.fromhex("00030001") + bytes.fromhex("020000000001")  # DUID-LL（testbed 用の固定値）


def parse_options(data):
    opts = []
    while len(data) >= 4:
        code, length = struct.unpack("!HH", data[:4])
        opts.append((code, data[4:4 + length]))
        data = data[4 + length:]
    return opts


def option(code, body):
    return struct.pack("!HH", code, len(body)) + body


def read_control(path):
    conf = {}
    try:
        with open(path) as f:
            for line in f:
                if "=" in line:
                    k, v = line.strip().split("=", 1)
                    conf[k] = v
    except OSError:
        pass
    return conf


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("iface")
    ap.add_argument("control")
    ap.add_argument("log")
    ap.add_argument("--t1", type=int, default=7200)
    ap.add_argument("--t2", type=int, default=10800)
    ap.add_argument("--valid", type=int, default=14400)
    ap.add_argument("--ra-interval", type=float, default=2.0)
    args = ap.parse_args()
    ifindex = socket.if_nametoindex(args.iface)
    log = open(args.log, "a", buffering=1)

    udp = socket.socket(socket.AF_INET6, socket.SOCK_DGRAM)
    udp.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
    udp.setsockopt(socket.SOL_SOCKET, socket.SO_BINDTODEVICE, args.iface.encode())
    udp.bind(("::", 547))
    group = socket.inet_pton(socket.AF_INET6, "ff02::1:2") + struct.pack("@I", ifindex)
    udp.setsockopt(socket.IPPROTO_IPV6, socket.IPV6_JOIN_GROUP, group)

    # RA：M・O フラグあり、プレフィックス情報なし。送信元リンク層アドレスのオプションを付ける
    icmp = socket.socket(socket.AF_INET6, socket.SOCK_RAW, socket.IPPROTO_ICMPV6)
    icmp.setsockopt(socket.SOL_SOCKET, socket.SO_BINDTODEVICE, args.iface.encode())
    icmp.setsockopt(socket.IPPROTO_IPV6, socket.IPV6_MULTICAST_HOPS, 255)
    icmp.setsockopt(socket.IPPROTO_IPV6, socket.IPV6_MULTICAST_IF, ifindex)
    with open(f"/sys/class/net/{args.iface}/address") as f:
        mac = bytes.fromhex(f.read().strip().replace(":", ""))
    ra = struct.pack("!BBHBBHII", 134, 0, 0, 64, 0xC0, 1800, 0, 0) + bytes([1, 1]) + mac

    next_ra = 0.0
    while True:
        now = time.monotonic()
        if now >= next_ra:
            if read_control(args.control).get("silent") != "1":
                try:
                    icmp.sendto(ra, ("ff02::1", 0, 0, ifindex))
                except OSError:
                    pass
            next_ra = now + args.ra_interval
        ready, _, _ = select.select([udp], [], [], max(0.0, next_ra - now))
        if not ready:
            continue
        data, addr = udp.recvfrom(4096)
        if len(data) < 4:
            continue
        mtype, xid = data[0], data[1:4]
        opts = parse_options(data[4:])
        get = lambda code: next((b for c, b in opts if c == code), None)
        client = get(OPT_CLIENTID)
        ia = get(OPT_IA_PD)
        asked = "-"
        iaid = b"\0\0\0\1"
        if ia is not None and len(ia) >= 12:
            iaid = ia[:4]
            for code, body in parse_options(ia[12:]):
                if code == OPT_IAPREFIX and len(body) >= 25:
                    asked = f"{ipaddress.IPv6Address(body[9:25])}/{body[8]}"
        oro = get(OPT_ORO) or b""
        oro_list = ",".join(str(struct.unpack("!H", oro[i:i + 2])[0]) for i in range(0, len(oro) - 1, 2))
        duid_type = struct.unpack("!H", client[:2])[0] if client and len(client) >= 2 else 0
        log.write(f"rx {NAMES.get(mtype, mtype)} duid_type={duid_type} "
                  f"rapid_commit={int(get(OPT_RAPID_COMMIT) is not None)} "
                  f"reconf_accept={int(get(OPT_RECONF_ACCEPT) is not None)} ia_pd={int(ia is not None)} "
                  f"oro={oro_list or '-'} prefix={asked} vendor_class={int(get(OPT_VENDOR_CLASS) is not None)}\n")

        conf = read_control(args.control)
        if conf.get("no_vendor_class") == "1" and get(OPT_VENDOR_CLASS) is not None:
            continue
        if conf.get("silent") == "1" or client is None:
            continue
        # 別のサーバー宛て（server-ID が違う）の要求には応答しない
        server = get(OPT_SERVERID)
        if server is not None and server != SERVER_DUID:
            continue
        if mtype == SOLICIT:
            rtype = ADVERTISE
        elif mtype in (REQUEST, RENEW, REBIND, RELEASE, CONFIRM):
            rtype = REPLY
        else:
            continue
        out = bytes([rtype]) + xid + option(OPT_CLIENTID, client) + option(OPT_SERVERID, SERVER_DUID)
        sent = "-"
        if mtype == RELEASE:
            out += option(OPT_STATUS, struct.pack("!H", 0))
        elif ia is not None and "prefix" in conf:
            net = ipaddress.IPv6Network(conf["prefix"])
            sent = str(net)
            body = b""
            # 配っているものと違うプレフィックスを持っている場合は、有効期間 0 で返す（使用をやめさせる）
            if asked not in ("-", sent) and mtype in (RENEW, REBIND):
                old = ipaddress.IPv6Network(asked)
                body += option(OPT_IAPREFIX, struct.pack("!IIB", 0, 0, old.prefixlen) + old.network_address.packed)
            body += option(OPT_IAPREFIX,
                           struct.pack("!IIB", args.valid, args.valid, net.prefixlen) + net.network_address.packed)
            out += option(OPT_IA_PD, iaid + struct.pack("!II", args.t1, args.t2) + body)
            # DNS サーバー（制御ファイルの dns=<アドレス>,<アドレス>）。要求（option-request の 23）があるときだけ返す
            if "dns" in conf and str(OPT_DNS) in oro_list.split(","):
                out += option(OPT_DNS, b"".join(ipaddress.IPv6Address(a).packed for a in conf["dns"].split(",")))
        try:
            udp.sendto(out, addr)
        except OSError as e:
            # IF のリンクが落ちた直後など。応答できなくても動き続ける（クライアントが送り直す）
            log.write(f"tx 失敗 {NAMES[rtype]}: {e}\n")
            continue
        log.write(f"tx {NAMES[rtype]} prefix={sent} t1={args.t1} t2={args.t2} valid={args.valid}\n")


if __name__ == "__main__":
    try:
        main()
    except KeyboardInterrupt:
        os._exit(0)
