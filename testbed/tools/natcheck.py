#!/usr/bin/env python3
"""NAT が割り当てた外側ポートを、通信ごとに確認するツール（使い回し・同時の割り当ての確認用）。

  natcheck.py server BIND LOGFILE PORT [PORT...]
      UDP で待ち受け、届いたパケット（内容は "p <番号>"）に "map <相手の IP> <相手のポート> <番号>"
      を返す。LOGFILE には「待ち受けポート 相手の IP 相手のポート 番号」を重複なしで 1 行ずつ残す。

  natcheck.py client
      標準入力から 1 行ずつコマンドを読んで実行する。コマンドが終わるたびに "done <通し番号>" を出力する。
        send SPORT COUNT DST_IP DST_PORT WAIT
            送信元ポート SPORT から COUNT 個のソケットで DST へ送り、WAIT 秒まで応答を待つ
            （応答が無いソケットは 0.3 秒ごとに送り直す）。ソケットごとに次のどちらかを出力する。
              map <送信元ポート> <DST_IP> <DST_PORT> <相手から見えた外側ポート>
              err <送信元ポート> <DST_IP> <DST_PORT> <ICMP の type> <code>   … ICMP エラーが届いた
            最後に "result ok=<n> err=<e> fail=<m>" を出力する。
        keep SPORT COUNT / unkeep SPORT COUNT
            そのソケットが送ったことのある相手すべてへ、1 秒ごとに送り続ける／やめる。
        recv WAIT
            WAIT 秒のあいだ受信を続ける。
        quit
      "map" 以外の内容のパケットが届いたら、いつでも "rx <送信元ポート> <相手の IP> <相手のポート> <内容>"
      を出力する（mx-ngn から送り込んだパケットがどのソケットに届いたかの確認用）。

  natcheck.py burst PROCS PER SPORT WAIT HOLD DST_IP:PORT [DST_IP:PORT ...]
      PROCS 個のプロセスが、それぞれ PER 個のソケット（送信元ポートは SPORT から連番）で、同じ時刻に
      送信を始める。相手は、ソケットの番号の順に DST を巡回して選ぶ。応答が無いソケットは 0.3 秒ごとに
      送り直し、WAIT 秒まで待つ。"ok=<n> fail=<m> resent=<送り直した回数>" を出力した後、HOLD 秒のあいだ
      1 秒ごとに送り続けてから終わる。

  natcheck.py samekey PROCS ROUNDS SPORT NONCE DST_IP:PORT [DST_IP:PORT ...]
      1 つのソケット（同じ内側の IP・ポート）から、PROCS 個のプロセス（CPU を分ける）が同じ時刻に 1 個ずつ
      送る。相手は、プロセスの番号の順に DST を巡回して選ぶ。送り直しはしない。これを ROUNDS 回、送信元
      ポートを SPORT から 1 ずつ変えて繰り返す。番号は NONCE から連番（1 回につき PROCS 個）。
      "sent=<送った数> replied=<届いた応答の数>" を出力する。

  natcheck.py samekey-check LOGFILE NONCE PROCS ROUNDS
      samekey の結果を server の LOGFILE で調べる。1 回分（PROCS 個の番号）がすべて届いていて、相手から
      見えた外側ポートが 1 つなら、その回は成立。"rounds=<回数> complete=<すべて届いた回> same_port=<外側
      ポートが 1 つだった回> missing=<届かなかったパケットの数>" を出力する。

  natcheck.py churn PROCS PER SPORT SECONDS MIN MAX DST_IP:PORT [DST_IP:PORT ...]
      片付けと割り当てが重なる状況を作る。PROCS 個のプロセス（CPU を分ける）が、それぞれ PER 個のソケットで、
      SECONDS 秒のあいだ、ソケットごとに「1 個送って応答を待つ → MIN〜MAX 秒（一様な乱数）休む」を繰り返す。
      休む時間を NAT のタイムアウトの前後にすると、片付けの最中や直後に、同じ通信の次のパケットや
      別の通信の割り当てが重なる。相手は、ソケットの番号の順に DST を巡回して選ぶ。送り直しはしない。
      番号は通信ごと・回ごとに別の値。
      "sent=<送った数> ok=<自分の番号の応答が届いた数> lost=<1 秒以内に応答が無かった数>
       wrong=<別の番号の応答が届いた数>" を出力する。

  natcheck.py dups LOGFILE MIN MAX [MIN MAX ...]
      server の LOGFILE のうち、番号が MIN 以上 MAX 未満（複数の範囲を指定できる）の行を調べる。同じ（待ち受けポート, 相手の IP,
      相手のポート）に番号が 2 つ以上あれば、同じ外側ポートを同じ相手との 2 つの通信に割り当てている。
      "flows=<通信の数> ports=<外側ポートの種類> dup=<重複の数>" を出力する。
"""
import os
import select
import socket
import struct
import sys
import threading
import time

IP_RECVERR = 11
MSG_ERRQUEUE = 0x2000
RESEND = 0.3


def server(bind, logfile, ports):
    socks = {}
    for port in ports:
        s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
        # 多数の通信が同時に届く。SO_RCVBUF は上限（rmem_max）で切られるので、root で上限を超えて広げる
        s.setsockopt(socket.SOL_SOCKET, 33, 8 << 20)  # SO_RCVBUFFORCE
        s.bind((bind, port))
        socks[s] = port
    seen = set()
    out = open(logfile, "a", buffering=1)
    while True:
        r, _, _ = select.select(list(socks), [], [])
        for s in r:
            data, addr = s.recvfrom(2048)
            nonce = data.decode(errors="replace").split()[-1] if data else "-"
            item = (socks[s], addr, nonce)
            if item not in seen:
                seen.add(item)
                out.write(f"{socks[s]} {addr[0]} {addr[1]} {nonce}\n")
            s.sendto(f"map {addr[0]} {addr[1]} {nonce}".encode(), addr)


def udp_socket(sport):
    s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    s.bind(("0.0.0.0", sport))
    s.setsockopt(socket.IPPROTO_IP, IP_RECVERR, 1)
    s.setblocking(False)
    return s


def read_error(s):
    """エラーキューから ICMP エラーを 1 つ読む。(元の宛先, type, code) を返す。無ければ None。"""
    try:
        _, anc, _, addr = s.recvmsg(512, 512, MSG_ERRQUEUE)
    except OSError:
        return None
    for level, typ, data in anc:
        if level == socket.IPPROTO_IP and typ == IP_RECVERR and len(data) >= 8:
            # struct sock_extended_err: errno(4) origin(1) type(1) code(1) pad(1) ...
            _, _, etype, ecode = struct.unpack_from("=IBBB", data)
            return addr, etype, ecode
    return None


class Client:
    def __init__(self):
        self.socks = {}       # 送信元ポート -> ソケット
        self.dsts = {}        # 送信元ポート -> 送ったことのある相手
        self.keep = set()     # 送り続ける送信元ポート
        self.lock = threading.Lock()
        threading.Thread(target=self.keepalive, daemon=True).start()

    def keepalive(self):
        while True:
            time.sleep(1.0)
            with self.lock:
                targets = [(self.socks[p], d, p) for p in self.keep for d in self.dsts.get(p, ())]
            for s, dst, sport in targets:
                try:
                    s.sendto(f"p {sport}".encode(), dst)
                except OSError:
                    pass

    def sock(self, sport):
        with self.lock:
            if sport not in self.socks:
                self.socks[sport] = udp_socket(sport)
                self.dsts[sport] = []
            return self.socks[sport]

    def poll(self, timeout, want=None):
        """timeout 秒まで受信する。want（送信元ポート -> 相手）の応答・エラーを返す。"""
        got = {}
        by_fd = {s: p for p, s in self.socks.items()}
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            if want is not None and len(got) == len(want):
                break
            r, _, _ = select.select(list(by_fd), [], [], max(0, deadline - time.monotonic()))
            for s in r:
                sport = by_fd[s]
                try:
                    data, addr = s.recvfrom(2048)
                except BlockingIOError:
                    continue
                except OSError:
                    e = read_error(s)
                    if e and want is not None and want.get(sport) == e[0] and sport not in got:
                        got[sport] = ("err", e[1], e[2])
                    continue
                text = data.decode(errors="replace")
                if not text.startswith("map "):
                    print(f"rx {sport} {addr[0]} {addr[1]} {text}", flush=True)
                elif want is not None and want.get(sport) == addr and sport not in got:
                    got[sport] = ("map", text.split()[2])
            if want is None:
                continue
        return got

    def send(self, sport, count, dst, wait):
        want = {}
        for p in range(sport, sport + count):
            s = self.sock(p)
            with self.lock:
                if dst not in self.dsts[p]:
                    self.dsts[p].append(dst)
            want[p] = dst
        got = {}
        deadline = time.monotonic() + wait
        while len(got) < len(want) and time.monotonic() < deadline:
            rest = {p: d for p, d in want.items() if p not in got}
            for p in rest:
                try:
                    self.socks[p].sendto(f"p {p}".encode(), dst)
                except OSError:
                    pass
            got.update(self.poll(min(RESEND, max(0, deadline - time.monotonic())), rest))
        ok = err = 0
        for p in sorted(want):
            g = got.get(p)
            if g is None:
                continue
            if g[0] == "map":
                ok += 1
                print(f"map {p} {dst[0]} {dst[1]} {g[1]}")
            else:
                err += 1
                print(f"err {p} {dst[0]} {dst[1]} {g[1]} {g[2]}")
        print(f"result ok={ok} err={err} fail={len(want) - ok - err}", flush=True)

    def run(self):
        n = 0
        for line in sys.stdin:
            a = line.split()
            if not a:
                continue
            n += 1
            if a[0] == "send":
                self.send(int(a[1]), int(a[2]), (a[3], int(a[4])), float(a[5]))
            elif a[0] in ("keep", "unkeep"):
                ports = set(range(int(a[1]), int(a[1]) + int(a[2])))
                with self.lock:
                    self.keep = self.keep | ports if a[0] == "keep" else self.keep - ports
            elif a[0] == "recv":
                self.poll(float(a[1]))
            elif a[0] == "quit":
                print(f"done {n}", flush=True)
                break
            print(f"done {n}", flush=True)


def burst_child(index, per, sport, dsts, start, wait, hold, out):
    base = sport + index * per
    socks = {}
    for j in range(per):
        p = base + j
        s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
        s.bind(("0.0.0.0", p))
        s.setblocking(False)
        socks[s] = (p, dsts[(index * per + j) % len(dsts)])
    while time.monotonic() < start:
        pass
    pending = dict(socks)
    resent = -len(pending)
    deadline = start + wait
    while pending and time.monotonic() < deadline:
        for s, (p, dst) in pending.items():
            try:
                s.sendto(f"p {p}".encode(), dst)
                resent += 1
            except OSError:
                pass
        until = min(deadline, time.monotonic() + RESEND)
        while pending and time.monotonic() < until:
            r, _, _ = select.select(list(pending), [], [], max(0, until - time.monotonic()))
            for s in r:
                try:
                    if s.recv(2048).startswith(b"map "):
                        pending.pop(s, None)
                except OSError:
                    pass
    os.write(out, f"{len(socks) - len(pending)} {len(pending)} {max(resent, 0)}\n".encode())
    os.close(out)
    end = time.monotonic() + hold
    while time.monotonic() < end:
        time.sleep(1.0)
        for s, (p, dst) in socks.items():
            try:
                s.sendto(f"p {p}".encode(), dst)
            except OSError:
                pass
    os._exit(0)


def burst(procs, per, sport, wait, hold, dsts):
    start = time.monotonic() + 0.5
    pipes = []
    for i in range(procs):
        r, w = os.pipe()
        if os.fork() == 0:
            os.close(r)
            # CPU を分ける（使える CPU が少なければ巡回する）
            cpus = sorted(os.sched_getaffinity(0))
            os.sched_setaffinity(0, {cpus[i % len(cpus)]})
            burst_child(i, per, sport, dsts, start, wait, hold, w)
        os.close(w)
        pipes.append(r)
    ok = fail = resent = 0
    for r in pipes:
        data = b""
        while True:
            chunk = os.read(r, 256)
            if not chunk:
                break
            data += chunk
        a = data.split()
        if len(a) == 3:
            ok, fail, resent = ok + int(a[0]), fail + int(a[1]), resent + int(a[2])
        else:
            fail += per
    print(f"ok={ok} fail={fail} resent={resent}", flush=True)
    for _ in range(procs):
        os.wait()


def churn_child(index, per, sport, seconds, lo, hi, dsts, out):
    import random
    rnd = random.Random(index)
    base = sport + index * per
    # ソケットごとの状態：[次に送る時刻, 応答を待つ期限（待っていなければ 0）, 待っている番号, 回数]
    socks = {}
    for j in range(per):
        s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
        s.bind(("0.0.0.0", base + j))
        s.setblocking(False)
        socks[s] = [time.monotonic() + rnd.uniform(0, hi), 0.0, 0, 0, dsts[(index * per + j) % len(dsts)]]
    sent = ok = lost = wrong = 0
    end = time.monotonic() + seconds
    while True:
        now = time.monotonic()
        waiting = False
        wake = now + 0.2
        for s, st in socks.items():
            if st[1]:
                if now >= st[1]:
                    lost += 1
                    st[1] = 0.0
                    st[0] = now + rnd.uniform(lo, hi)
                else:
                    waiting = True
                    wake = min(wake, st[1])
            if not st[1] and now < end and now >= st[0]:
                st[3] += 1
                st[2] = s.getsockname()[1] * 10000 + st[3]
                try:
                    s.sendto(f"p {st[2]}".encode(), st[4])
                    sent += 1
                    st[1] = now + 1.0
                    waiting = True
                except OSError:
                    st[0] = now + rnd.uniform(lo, hi)
            elif not st[1]:
                wake = min(wake, st[0])
        if now >= end and not waiting:
            break
        r, _, _ = select.select(list(socks), [], [], max(0, wake - time.monotonic()))
        for s in r:
            try:
                data = s.recv(2048)
            except OSError:
                continue
            st = socks[s]
            a = data.split()
            if st[1] and len(a) == 4 and a[0] == b"map" and a[3] == str(st[2]).encode():
                ok += 1
                st[1] = 0.0
                st[0] = time.monotonic() + rnd.uniform(lo, hi)
            else:
                wrong += 1
    os.write(out, f"{sent} {ok} {lost} {wrong}\n".encode())
    os.close(out)
    os._exit(0)


def churn(procs, per, sport, seconds, lo, hi, dsts):
    pipes = []
    for i in range(procs):
        r, w = os.pipe()
        if os.fork() == 0:
            os.close(r)
            cpus = sorted(os.sched_getaffinity(0))
            os.sched_setaffinity(0, {cpus[i % len(cpus)]})
            churn_child(i, per, sport, seconds, lo, hi, dsts, w)
        os.close(w)
        pipes.append(r)
    total = [0, 0, 0, 0]
    for r in pipes:
        data = b""
        while True:
            chunk = os.read(r, 256)
            if not chunk:
                break
            data += chunk
        a = data.split()
        if len(a) == 4:
            total = [t + int(x) for t, x in zip(total, a)]
    print(f"sent={total[0]} ok={total[1]} lost={total[2]} wrong={total[3]}", flush=True)
    for _ in range(procs):
        os.wait()


def samekey(procs, rounds, sport, nonce, dsts):
    cpus = sorted(os.sched_getaffinity(0))
    sent = replied = 0
    for rnd in range(rounds):
        s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
        s.bind(("0.0.0.0", sport + rnd))
        start = time.monotonic() + 0.05
        for i in range(procs):
            if os.fork() == 0:
                os.sched_setaffinity(0, {cpus[i % len(cpus)]})
                while time.monotonic() < start:
                    pass
                try:
                    s.sendto(f"p {nonce + rnd * procs + i}".encode(), dsts[i % len(dsts)])
                except OSError:
                    os._exit(1)
                os._exit(0)
        for _ in range(procs):
            _, status = os.wait()
            sent += status == 0
        deadline = time.monotonic() + 0.5
        got = 0
        while got < procs and time.monotonic() < deadline:
            r, _, _ = select.select([s], [], [], max(0, deadline - time.monotonic()))
            if r and s.recv(2048).startswith(b"map "):
                got += 1
        replied += got
        s.close()
    print(f"sent={sent} replied={replied}")


def samekey_check(logfile, nonce, procs, rounds):
    seen = {}
    for line in open(logfile):
        a = line.split()
        if len(a) == 4 and a[3].isdigit() and nonce <= int(a[3]) < nonce + procs * rounds:
            seen.setdefault((int(a[3]) - nonce) // procs, {})[int(a[3])] = (a[1], a[2])
    complete = sum(1 for r in range(rounds) if len(seen.get(r, {})) == procs)
    same = sum(1 for r in range(rounds) if len(set(seen.get(r, {}).values())) == 1)
    missing = procs * rounds - sum(len(v) for v in seen.values())
    print(f"rounds={rounds} complete={complete} same_port={same} missing={missing}")


def dups(logfile, ranges):
    by_port = {}
    flows = 0
    for line in open(logfile):
        a = line.split()
        if len(a) != 4 or not a[3].isdigit() or not any(lo <= int(a[3]) < hi for lo, hi in ranges):
            continue
        flows += 1
        by_port.setdefault((a[0], a[1], a[2]), set()).add(a[3])
    dup = sum(1 for v in by_port.values() if len(v) > 1)
    print(f"flows={flows} ports={len({(k[1], k[2]) for k in by_port})} dup={dup}")


def main():
    a = sys.argv[1:]
    if len(a) >= 4 and a[0] == "server":
        server(a[1], a[2], [int(p) for p in a[3:]])
    elif a[:1] == ["client"]:
        Client().run()
    elif len(a) >= 7 and a[0] == "burst":
        dsts = [(d.rsplit(":", 1)[0], int(d.rsplit(":", 1)[1])) for d in a[6:]]
        burst(int(a[1]), int(a[2]), int(a[3]), float(a[4]), float(a[5]), dsts)
    elif len(a) >= 8 and a[0] == "churn":
        dsts = [(d.rsplit(":", 1)[0], int(d.rsplit(":", 1)[1])) for d in a[7:]]
        churn(int(a[1]), int(a[2]), int(a[3]), float(a[4]), float(a[5]), float(a[6]), dsts)
    elif len(a) >= 6 and a[0] == "samekey":
        dsts = [(d.rsplit(":", 1)[0], int(d.rsplit(":", 1)[1])) for d in a[5:]]
        samekey(int(a[1]), int(a[2]), int(a[3]), int(a[4]), dsts)
    elif len(a) == 5 and a[0] == "samekey-check":
        samekey_check(a[1], int(a[2]), int(a[3]), int(a[4]))
    elif len(a) >= 4 and len(a) % 2 == 0 and a[0] == "dups":
        dups(a[1], [(int(a[i]), int(a[i + 1])) for i in range(2, len(a), 2)])
    else:
        print(__doc__, file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    try:
        sys.exit(main())
    except KeyboardInterrupt:
        os._exit(0)
