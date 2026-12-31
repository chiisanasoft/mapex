//! NAT 表の片付け。一定時間 LAN 側からの通信が無い通信を消して、外側ポートを空ける。
//!
//! XDP は最終利用時刻と TCP の状態（FIN・RST）を記録するだけで、消すのは
//! このモジュール（制御プレーン）が行う。消す処理は 2 回の巡回に分ける。
//!
//! # 配列の通信（1 段目）
//!
//! 1. 期限切れの要素を見つけたら、行き方向の表（内側 → slot）から消し、`NAT_MODE` を
//!    「片付けの途中」にする。これ以降、その通信の新しいパケットは slot を確保し直し、
//!    その slot に新しい使い回しは入らない。戻り方向の要素はまだ残す
//! 2. 次の巡回で、その slot を使い回している通信を数える。0 本なら、戻り方向の要素を
//!    空きにして、`NAT_MODE` と確保の排他（NAT_CLAIM）を外す。1 本以上あれば、持ち主だけを
//!    消して「持ち主のいない使い回し中の slot」にする
//!
//! # 使い回しの通信（2 段目）
//!
//! 1. 期限切れの通信を、行き方向の表（[`FlowKey`]）から消す
//! 2. 次の巡回で、戻り方向の表（[`RevKey`]）から消す
//!
//! 持ち主のいない slot は、使い回している通信が 0 本になったら、1 段目と同じ 2 回の手順で空きにする。
//!
//! 固定の割り当て（ポート開放。`crate::pf`）の slot は、期限切れにならず、ここでは触れない。
//!
//! # 競合しても誤った転送にならない根拠
//!
//! - 1 と 2 の間隔（巡回の間隔。既定は 1 秒）は、XDP プログラム 1 回の実行時間より十分に長い。
//!   1 の直前に行き方向の表を引いたパケットの処理は、2 の前に終わっている
//! - XDP が slot に使い回しの通信を入れるときは、戻り方向の表に入れた**後で** `NAT_MODE` が
//!   「使い回し中」であることを確認し、違えば取り消す。片付けは `NAT_MODE` を「片付けの途中」に
//!   した**後の**巡回で通信を数える。このため、片付けが数えた時点で 0 本なら、それより後に
//!   その slot へ通信が入ることはない（実行時間の仮定に依存しない）

use std::collections::{HashMap, HashSet};

use mapex_common::nat::{
    Conn, FlowKey, Fwd2, MODE_ORPHAN, MODE_PINNED, MODE_RETIRING, MODE_SHARED, NatEntry, NatKey,
    OWNER_FREE, Proto, RevKey, Timeouts,
};

/// NAT 表への操作。BPF マップと、テスト用のメモリ上の表の両方で実装する。
pub trait NatMaps {
    /// 戻り方向の表の要素数（XDP が使う slot の数）。
    fn slots(&self) -> u32;
    fn entry(&self, proto: Proto, slot: u32) -> anyhow::Result<NatEntry>;
    fn set_entry(&mut self, proto: Proto, slot: u32, entry: NatEntry) -> anyhow::Result<()>;
    /// `NAT_MODE` の値を書く（あれば上書き）。
    fn mode_set(&mut self, proto: Proto, slot: u32, mode: u16) -> anyhow::Result<()>;
    fn mode_remove(&mut self, proto: Proto, slot: u32) -> anyhow::Result<()>;
    /// 確保の排他を外す。
    fn claim_remove(&mut self, proto: Proto, slot: u32) -> anyhow::Result<()>;
    /// 確保の排他を「無ければ追加」で取る。取れたら true（すでにあれば false）。
    fn claim_try(&mut self, proto: Proto, slot: u32) -> anyhow::Result<bool>;
    fn fwd_get(&self, key: &NatKey) -> anyhow::Result<Option<u32>>;
    /// 行き方向の表に入れる（あれば上書き）。
    fn fwd_set(&mut self, key: &NatKey, slot: u32) -> anyhow::Result<()>;
    /// 開放ごとのカウンター（`PIN_STATS`）の要素を 0 に戻す。
    fn pin_reset(&mut self, pin: u16) -> anyhow::Result<()>;
    fn fwd_remove(&mut self, key: &NatKey) -> anyhow::Result<()>;
    /// 使い回しの通信の行き方向の表の全要素。
    fn fwd2_all(&self) -> anyhow::Result<Vec<(FlowKey, Fwd2)>>;
    fn fwd2_remove(&mut self, key: &FlowKey) -> anyhow::Result<()>;
    /// 使い回しの通信の戻り方向の表の全要素。
    fn rev2_all(&self) -> anyhow::Result<Vec<(RevKey, Conn)>>;
    fn rev2_remove(&mut self, key: &RevKey) -> anyhow::Result<()>;
}

/// 片付けの状態（前回の巡回で 1 の手順まで進めたもの）。
#[derive(Debug, Default)]
pub struct Gc {
    /// 行き方向から消し、`NAT_MODE` を「片付けの途中」にした slot。
    pending_slots: Vec<(Proto, u32)>,
    /// 行き方向から消した使い回しの通信。
    pending_conns: Vec<RevKey>,
    /// 前回の巡回で、対応する行き方向の要素が無かった戻り方向の要素
    /// （確保の途中かもしれないので、2 回続けて見つけたら消す）。
    stranded: HashSet<RevKey>,
}

/// 1 回の巡回の結果。
#[derive(Debug, Default, PartialEq, Eq)]
pub struct GcReport {
    /// 期限切れとして行き方向の表から消した、配列の通信の数。
    pub expired: u32,
    /// 空きにした slot の数。
    pub freed: u32,
    /// 持ち主だけを消して、使い回しの通信を残した slot の数。
    pub orphaned: u32,
    /// 期限切れとして行き方向の表から消した、使い回しの通信の数。
    pub expired_shared: u32,
    /// 戻り方向の表から消した、使い回しの通信の数。
    pub freed_shared: u32,
}

impl Gc {
    /// ほかの処理（ポート開放）が行き方向から消し、`NAT_MODE` を「片付けの途中」にした slot を引き受ける。
    /// 次の巡回で、空きにする（使い回しの通信が残っていれば、持ち主だけを消す）。
    /// 呼ぶ側は、`NAT_MODE` を変えた後、処理の途中のパケットが終わるのを待ってから渡す。
    pub fn adopt(&mut self, slots: &[(Proto, u32)]) {
        for at in slots {
            if !self.pending_slots.contains(at) {
                self.pending_slots.push(*at);
            }
        }
    }

    /// 1 回巡回する。`now` は表の時刻の単位（`mapex_common::nat::time_units`）。
    pub fn tick<M: NatMaps>(
        &mut self,
        maps: &mut M,
        now: u32,
        timeouts: &Timeouts,
    ) -> anyhow::Result<GcReport> {
        let mut report = GcReport::default();

        // ---- 2 の手順：前回の巡回の続き ----
        for rkey in std::mem::take(&mut self.pending_conns) {
            maps.rev2_remove(&rkey)?;
            report.freed_shared += 1;
        }
        // ここで数える。前回の巡回で NAT_MODE を「片付けの途中」にした後なので、
        // その slot に入った使い回しの通信はすべてこの中にある
        let rev2: HashMap<RevKey, Conn> = maps.rev2_all()?.into_iter().collect();
        let mut conns: HashMap<(u8, u32), u32> = HashMap::new();
        for rkey in rev2.keys() {
            *conns.entry((rkey.proto, u32::from(rkey.slot))).or_default() += 1;
        }
        let shared =
            |proto: Proto, slot: u32| conns.get(&(proto as u8, slot)).copied().unwrap_or(0);

        for (proto, slot) in std::mem::take(&mut self.pending_slots) {
            // 前回の巡回の後で、固定の割り当て（ポート開放）になった slot には触れない
            if maps.entry(proto, slot)?.mode == MODE_PINNED {
                continue;
            }
            if shared(proto, slot) == 0 {
                // 戻り方向を空きにしてから、NAT_MODE と確保の排他を外す
                maps.set_entry(proto, slot, NatEntry::FREE)?;
                maps.mode_remove(proto, slot)?;
                maps.claim_remove(proto, slot)?;
                report.freed += 1;
            } else {
                if maps.entry(proto, slot)?.owner != OWNER_FREE {
                    maps.set_entry(proto, slot, NatEntry::ORPHAN)?;
                    report.orphaned += 1;
                }
                maps.mode_set(proto, slot, MODE_SHARED)?;
            }
        }

        // ---- 1 の手順：使い回しの通信 ----
        let mut live: HashSet<RevKey> = HashSet::new();
        for (fkey, fwd) in maps.fwd2_all()? {
            let Some(proto) = Proto::from_u8(fkey.proto) else {
                continue;
            };
            let rkey = fkey.rev(fwd.slot);
            // TCP の状態は、LAN 側で見た分（行き方向）と WAN 側で見た分（戻り方向）を合わせる
            let flags = fwd.flags | rev2.get(&rkey).map_or(0, |c| c.flags);
            if timeouts.expired(proto, flags, fwd.last_seen, now) {
                maps.fwd2_remove(&fkey)?;
                self.pending_conns.push(rkey);
                report.expired_shared += 1;
            } else {
                live.insert(rkey);
            }
        }
        // 行き方向の要素が無い戻り方向の要素（行き方向への追加に失敗した残りなど）
        let mut stranded = HashSet::new();
        for rkey in rev2.keys() {
            if live.contains(rkey) || self.pending_conns.contains(rkey) {
                continue;
            }
            if self.stranded.contains(rkey) {
                self.pending_conns.push(*rkey);
            } else {
                stranded.insert(*rkey);
            }
        }
        self.stranded = stranded;

        // ---- 1 の手順：配列の通信と、持ち主のいない slot ----
        for proto in Proto::ALL {
            for slot in 0..maps.slots() {
                let entry = maps.entry(proto, slot)?;
                if entry.owner != OWNER_FREE {
                    if !entry.expired(proto, now, timeouts) {
                        continue;
                    }
                    if let Some((ip, port)) = NatEntry::inner(entry.owner) {
                        let key = NatKey::new(ip, port, proto);
                        // 行き方向がこの slot を指しているときだけ消す
                        if maps.fwd_get(&key)? == Some(slot) {
                            maps.fwd_remove(&key)?;
                        }
                    }
                    report.expired += 1;
                } else if entry.mode != MODE_ORPHAN || shared(proto, slot) != 0 {
                    continue;
                }
                maps.mode_set(proto, slot, MODE_RETIRING)?;
                self.pending_slots.push((proto, slot));
            }
        }
        Ok(report)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::collections::{HashMap, HashSet};

    use mapex_common::nat::{FLAG_ESTABLISHED, FLAG_RST, MODE_SINGLE};

    use super::*;

    /// メモリ上の NAT 表。
    #[derive(Default)]
    pub(crate) struct Mem {
        pub slots: u32,
        pub rev: HashMap<(u8, u32), NatEntry>,
        pub fwd: HashMap<NatKey, u32>,
        pub claim: HashSet<(u8, u32)>,
        pub mode: HashMap<(u8, u32), u16>,
        pub fwd2: HashMap<FlowKey, Fwd2>,
        pub rev2: HashMap<RevKey, Conn>,
        /// 0 に戻したカウンターの添字（順に）
        pub pin_resets: Vec<u16>,
        /// 失敗の差し込み：この名前の操作の、残り N 回目を失敗させる（ポート開放のテスト用）
        pub fail: std::cell::Cell<Option<(&'static str, u32)>>,
    }

    const HOST: [u8; 4] = [192, 168, 1, 10];
    const PEER: [u8; 4] = [203, 0, 113, 10];

    impl Mem {
        /// 失敗の差し込みに当たれば、エラーを返す。
        fn hit(&self, op: &'static str) -> anyhow::Result<()> {
            if let Some((name, left)) = self.fail.get()
                && name == op
            {
                if left <= 1 {
                    self.fail.set(None);
                    anyhow::bail!("差し込んだ失敗: {op}");
                }
                self.fail.set(Some((name, left - 1)));
            }
            Ok(())
        }

        pub fn new(slots: u32) -> Self {
            Self {
                slots,
                ..Self::default()
            }
        }

        /// 配列の通信を 1 本入れる（相手は PEER:53）。
        pub fn insert(
            &mut self,
            proto: Proto,
            slot: u32,
            port: u16,
            last_seen: u32,
            flags: u16,
        ) -> NatKey {
            let key = NatKey::new(HOST, port, proto);
            let entry = NatEntry {
                owner: key.owner(),
                last_seen,
                flags,
                remote_ip: PEER,
                remote_port: 53,
                ..NatEntry::FREE
            };
            self.rev.insert((proto as u8, slot), entry);
            self.fwd.insert(key, slot);
            self.claim.insert((proto as u8, slot));
            key
        }

        /// 使い回しの通信を 1 本入れる（XDP の確保と同じ順序で書いた結果）。
        pub fn share(
            &mut self,
            proto: Proto,
            slot: u32,
            port: u16,
            remote_port: u16,
            last_seen: u32,
        ) -> (FlowKey, RevKey) {
            let fkey = FlowKey::new(&NatKey::new(HOST, port, proto), PEER, remote_port);
            let rkey = fkey.rev(slot);
            self.mode.insert((proto as u8, slot), MODE_SHARED);
            if let Some(e) = self.rev.get_mut(&(proto as u8, slot))
                && e.owner != OWNER_FREE
            {
                e.mode = MODE_SHARED;
            }
            let conn = Conn {
                ip: HOST,
                port,
                flags: 0,
                eth: [0; 12],
                ifindex: 1,
            };
            self.rev2.insert(rkey, conn);
            self.fwd2.insert(
                fkey,
                Fwd2 {
                    slot,
                    last_seen,
                    flags: 0,
                    pad: 0,
                },
            );
            (fkey, rkey)
        }

        fn used(&self, proto: Proto) -> usize {
            self.rev
                .iter()
                .filter(|((p, _), e)| *p == proto as u8 && e.in_use())
                .count()
        }
    }

    impl NatMaps for Mem {
        fn slots(&self) -> u32 {
            self.slots
        }
        fn entry(&self, proto: Proto, slot: u32) -> anyhow::Result<NatEntry> {
            Ok(self
                .rev
                .get(&(proto as u8, slot))
                .copied()
                .unwrap_or(NatEntry::FREE))
        }
        fn set_entry(&mut self, proto: Proto, slot: u32, entry: NatEntry) -> anyhow::Result<()> {
            self.hit("set_entry")?;
            self.rev.insert((proto as u8, slot), entry);
            Ok(())
        }
        fn mode_set(&mut self, proto: Proto, slot: u32, mode: u16) -> anyhow::Result<()> {
            self.hit("mode_set")?;
            self.mode.insert((proto as u8, slot), mode);
            Ok(())
        }
        fn mode_remove(&mut self, proto: Proto, slot: u32) -> anyhow::Result<()> {
            self.mode.remove(&(proto as u8, slot));
            Ok(())
        }
        fn claim_remove(&mut self, proto: Proto, slot: u32) -> anyhow::Result<()> {
            self.hit("claim_remove")?;
            self.claim.remove(&(proto as u8, slot));
            Ok(())
        }
        fn claim_try(&mut self, proto: Proto, slot: u32) -> anyhow::Result<bool> {
            self.hit("claim_try")?;
            Ok(self.claim.insert((proto as u8, slot)))
        }
        fn fwd_get(&self, key: &NatKey) -> anyhow::Result<Option<u32>> {
            Ok(self.fwd.get(key).copied())
        }
        fn fwd_set(&mut self, key: &NatKey, slot: u32) -> anyhow::Result<()> {
            self.hit("fwd_set")?;
            self.fwd.insert(*key, slot);
            Ok(())
        }
        fn pin_reset(&mut self, pin: u16) -> anyhow::Result<()> {
            self.hit("pin_reset")?;
            self.pin_resets.push(pin);
            Ok(())
        }
        fn fwd_remove(&mut self, key: &NatKey) -> anyhow::Result<()> {
            self.fwd.remove(key);
            Ok(())
        }
        fn fwd2_all(&self) -> anyhow::Result<Vec<(FlowKey, Fwd2)>> {
            self.hit("fwd2_all")?;
            Ok(self.fwd2.iter().map(|(k, v)| (*k, *v)).collect())
        }
        fn fwd2_remove(&mut self, key: &FlowKey) -> anyhow::Result<()> {
            self.fwd2.remove(key);
            Ok(())
        }
        fn rev2_all(&self) -> anyhow::Result<Vec<(RevKey, Conn)>> {
            Ok(self.rev2.iter().map(|(k, v)| (*k, *v)).collect())
        }
        fn rev2_remove(&mut self, key: &RevKey) -> anyhow::Result<()> {
            self.rev2.remove(key);
            Ok(())
        }
    }

    const T: Timeouts = Timeouts {
        udp: 10,
        icmp: 5,
        tcp_established: 100,
        tcp_transitory: 20,
        tcp_closed: 2,
    };

    fn report(expired: u32, freed: u32) -> GcReport {
        GcReport {
            expired,
            freed,
            ..GcReport::default()
        }
    }

    #[test]
    fn expired_entry_is_removed_in_two_steps() {
        let mut m = Mem::new(8);
        let old = m.insert(Proto::Udp, 3, 5000, 100, 0);
        let fresh = m.insert(Proto::Udp, 4, 5001, 108, 0);
        let mut gc = Gc::default();

        // 期限内は何もしない
        assert_eq!(gc.tick(&mut m, 110, &T).unwrap(), report(0, 0));
        assert_eq!(m.fwd.len(), 2);
        assert!(m.mode.is_empty());

        // 1 回目：行き方向だけ消える。戻り方向と確保は残り、新しい使い回しは入らなくなる
        assert_eq!(gc.tick(&mut m, 111, &T).unwrap(), report(1, 0));
        assert!(!m.fwd.contains_key(&old));
        assert!(m.fwd.contains_key(&fresh));
        assert_eq!(m.entry(Proto::Udp, 3).unwrap().owner, old.owner());
        assert!(m.claim.contains(&(17, 3)));
        assert_eq!(m.mode.get(&(17, 3)), Some(&MODE_RETIRING));

        // 2 回目：戻り方向が空きになり、NAT_MODE と確保が外れる
        // （1 回目で行き方向から消した要素は、2 回目の走査でも期限切れに見えるので、
        //   空きにした後に数え直さないことを確認する）
        assert_eq!(gc.tick(&mut m, 112, &T).unwrap(), report(0, 1));
        assert_eq!(m.entry(Proto::Udp, 3).unwrap(), NatEntry::FREE);
        assert!(!m.claim.contains(&(17, 3)));
        assert!(m.mode.is_empty());
        assert_eq!(m.used(Proto::Udp), 1);

        assert_eq!(gc.tick(&mut m, 113, &T).unwrap(), GcReport::default());
    }

    #[test]
    fn timeouts_depend_on_protocol_and_tcp_state() {
        let mut m = Mem::new(8);
        m.insert(Proto::Icmp, 0, 1, 100, 0);
        m.insert(Proto::Udp, 0, 1, 100, 0);
        m.insert(Proto::Tcp, 0, 1, 100, 0);
        m.insert(Proto::Tcp, 1, 2, 100, FLAG_ESTABLISHED);
        m.insert(Proto::Tcp, 2, 3, 100, FLAG_ESTABLISHED | FLAG_RST);
        let mut gc = Gc::default();
        // RST を見た TCP（2）→ ICMP（5）→ UDP（10）→ 成立前の TCP（20）→ 成立した TCP（100）の順に消える
        assert_eq!(gc.tick(&mut m, 103, &T).unwrap().expired, 1);
        assert_eq!(gc.tick(&mut m, 106, &T).unwrap(), report(1, 1));
        assert_eq!(gc.tick(&mut m, 111, &T).unwrap(), report(1, 1));
        assert_eq!(gc.tick(&mut m, 121, &T).unwrap(), report(1, 1));
        assert_eq!(gc.tick(&mut m, 200, &T).unwrap(), report(0, 1));
        assert_eq!(gc.tick(&mut m, 201, &T).unwrap(), report(1, 0));
        assert_eq!(gc.tick(&mut m, 202, &T).unwrap(), report(0, 1));
        assert_eq!(
            m.used(Proto::Tcp) + m.used(Proto::Udp) + m.used(Proto::Icmp),
            0
        );
        assert!(m.fwd.is_empty() && m.claim.is_empty() && m.mode.is_empty());
    }

    #[test]
    fn forward_entry_of_a_newer_mapping_is_kept() {
        // 行き方向の表が別の slot を指している（古い要素だけが残っていた）場合、
        // 行き方向は消さずに、古い要素だけを空きにする
        let mut m = Mem::new(8);
        let key = m.insert(Proto::Udp, 1, 5000, 100, 0);
        m.insert(Proto::Udp, 6, 5000, 500, 0); // 同じキーが slot 6 を指す
        let mut gc = Gc::default();
        assert_eq!(gc.tick(&mut m, 505, &T).unwrap().expired, 1);
        assert_eq!(m.fwd.get(&key), Some(&6));
        assert_eq!(gc.tick(&mut m, 506, &T).unwrap().freed, 1);
        assert_eq!(m.entry(Proto::Udp, 1).unwrap(), NatEntry::FREE);
        assert_eq!(m.entry(Proto::Udp, 6).unwrap().owner, key.owner());
    }

    #[test]
    fn shared_conn_is_removed_in_two_steps() {
        let mut m = Mem::new(8);
        m.insert(Proto::Udp, 2, 5000, 100, 0);
        let (fkey, rkey) = m.share(Proto::Udp, 2, 6000, 54, 100);
        let (fkey2, rkey2) = m.share(Proto::Udp, 2, 6001, 55, 109);
        let mut gc = Gc::default();
        // 持ち主を生かしたまま、使い回しの 1 本だけが期限切れになる
        m.rev.get_mut(&(17, 2)).unwrap().last_seen = 1000;

        let r = gc.tick(&mut m, 111, &T).unwrap();
        assert_eq!((r.expired_shared, r.freed_shared), (1, 0));
        assert!(!m.fwd2.contains_key(&fkey));
        assert!(m.rev2.contains_key(&rkey), "戻り方向は次の巡回まで残す");

        let r = gc.tick(&mut m, 112, &T).unwrap();
        assert_eq!((r.expired_shared, r.freed_shared), (0, 1));
        assert!(!m.rev2.contains_key(&rkey));
        assert!(m.fwd2.contains_key(&fkey2) && m.rev2.contains_key(&rkey2));
        // slot と持ち主はそのまま
        assert_eq!(m.entry(Proto::Udp, 2).unwrap().mode, MODE_SHARED);
        assert_eq!(m.mode.get(&(17, 2)), Some(&MODE_SHARED));
        assert_eq!(gc.tick(&mut m, 113, &T).unwrap(), GcReport::default());
    }

    #[test]
    fn shared_tcp_state_combines_both_directions() {
        let mut m = Mem::new(8);
        m.insert(Proto::Tcp, 0, 5000, 1000, FLAG_ESTABLISHED);
        // 成立前（20）：LAN 側の記録だけ
        let (_, r1) = m.share(Proto::Tcp, 0, 6000, 443, 100);
        // 成立（100）：WAN 側で ACK を見た
        let (_, r2) = m.share(Proto::Tcp, 0, 6001, 444, 100);
        m.rev2.get_mut(&r2).unwrap().flags = FLAG_ESTABLISHED;
        // 終了（2）：LAN 側で RST を見た
        let (f3, r3) = m.share(Proto::Tcp, 0, 6002, 445, 100);
        m.fwd2.get_mut(&f3).unwrap().flags = FLAG_RST;
        let mut gc = Gc::default();
        assert_eq!(gc.tick(&mut m, 103, &T).unwrap().expired_shared, 1);
        assert_eq!(gc.pending_conns, vec![r3]);
        assert_eq!(gc.tick(&mut m, 121, &T).unwrap().expired_shared, 1);
        assert_eq!(gc.pending_conns, vec![r1]);
        assert_eq!(gc.tick(&mut m, 200, &T).unwrap().expired_shared, 0);
        assert_eq!(gc.tick(&mut m, 201, &T).unwrap().expired_shared, 1);
        assert_eq!(gc.pending_conns, vec![r2]);
    }

    #[test]
    fn expired_owner_of_a_shared_slot_leaves_an_orphan() {
        let mut m = Mem::new(8);
        let owner = m.insert(Proto::Udp, 5, 5000, 100, 0);
        let (fkey, rkey) = m.share(Proto::Udp, 5, 6000, 54, 200);
        let mut gc = Gc::default();

        // 1 回目：持ち主の行き方向を消し、新しい使い回しを止める
        assert_eq!(gc.tick(&mut m, 205, &T).unwrap(), report(1, 0));
        assert!(!m.fwd.contains_key(&owner));
        assert_eq!(m.mode.get(&(17, 5)), Some(&MODE_RETIRING));

        // 2 回目：使い回しの通信が残っているので、持ち主だけを消す。外側ポートは使用中のまま
        let r = gc.tick(&mut m, 206, &T).unwrap();
        assert_eq!((r.freed, r.orphaned), (0, 1));
        assert_eq!(m.entry(Proto::Udp, 5).unwrap(), NatEntry::ORPHAN);
        assert!(m.claim.contains(&(17, 5)));
        assert_eq!(m.mode.get(&(17, 5)), Some(&MODE_SHARED));
        assert!(m.fwd2.contains_key(&fkey) && m.rev2.contains_key(&rkey));
        assert_eq!(m.used(Proto::Udp), 1);

        // 使い回しの通信が期限切れ → 戻り方向が消えた次の巡回から、slot の片付けが始まる
        assert_eq!(gc.tick(&mut m, 211, &T).unwrap().expired_shared, 1);
        assert_eq!(gc.tick(&mut m, 212, &T).unwrap().freed_shared, 1);
        assert_eq!(m.mode.get(&(17, 5)), Some(&MODE_RETIRING));
        assert_eq!(gc.tick(&mut m, 213, &T).unwrap().freed, 1);
        assert_eq!(m.entry(Proto::Udp, 5).unwrap(), NatEntry::FREE);
        assert!(m.claim.is_empty() && m.mode.is_empty());
        assert!(m.fwd2.is_empty() && m.rev2.is_empty());
        assert_eq!(m.used(Proto::Udp), 0);
    }

    #[test]
    fn conn_added_while_retiring_keeps_the_slot() {
        // 「片付けの途中」にする直前に確認を通った XDP が、その後で通信を入れた場合
        let mut m = Mem::new(8);
        m.insert(Proto::Udp, 1, 5000, 100, 0);
        let mut gc = Gc::default();
        assert_eq!(gc.tick(&mut m, 111, &T).unwrap(), report(1, 0));
        let (_, rkey) = m.share(Proto::Udp, 1, 6000, 54, 111);
        m.mode.insert((17, 1), MODE_RETIRING);

        let r = gc.tick(&mut m, 112, &T).unwrap();
        assert_eq!((r.freed, r.orphaned), (0, 1));
        assert_eq!(m.entry(Proto::Udp, 1).unwrap(), NatEntry::ORPHAN);
        assert_eq!(m.mode.get(&(17, 1)), Some(&MODE_SHARED));
        assert!(m.rev2.contains_key(&rkey) && m.claim.contains(&(17, 1)));

        // 持ち主のいない slot でも同じ：0 本になって片付けを始めた後に通信が入れば、空きにしない
        assert_eq!(gc.tick(&mut m, 122, &T).unwrap().expired_shared, 1);
        assert_eq!(gc.tick(&mut m, 123, &T).unwrap().freed_shared, 1);
        assert_eq!(m.mode.get(&(17, 1)), Some(&MODE_RETIRING));
        let (_, rkey) = m.share(Proto::Udp, 1, 6001, 55, 123);
        m.mode.insert((17, 1), MODE_RETIRING);
        let r = gc.tick(&mut m, 124, &T).unwrap();
        assert_eq!((r.freed, r.orphaned), (0, 0));
        assert_eq!(m.mode.get(&(17, 1)), Some(&MODE_SHARED));
        assert!(m.rev2.contains_key(&rkey));
    }

    #[test]
    fn stranded_reverse_conn_is_removed_after_two_ticks() {
        // 行き方向の要素が無い戻り方向の要素。確保の途中かもしれないので、1 回目は消さない
        let mut m = Mem::new(8);
        m.insert(Proto::Udp, 0, 5000, 1000, 0);
        let (fkey, rkey) = m.share(Proto::Udp, 0, 6000, 54, 1000);
        m.fwd2.remove(&fkey);
        let mut gc = Gc::default();
        gc.tick(&mut m, 1000, &T).unwrap();
        assert!(m.rev2.contains_key(&rkey));
        gc.tick(&mut m, 1001, &T).unwrap();
        assert!(m.rev2.contains_key(&rkey));
        assert_eq!(gc.tick(&mut m, 1002, &T).unwrap().freed_shared, 1);
        assert!(m.rev2.is_empty());

        // 確保が終わって行き方向に入れば、消さない
        let (fkey, rkey) = m.share(Proto::Udp, 0, 6001, 55, 1002);
        let fwd = m.fwd2.remove(&fkey).unwrap();
        gc.tick(&mut m, 1003, &T).unwrap();
        m.fwd2.insert(fkey, fwd);
        gc.tick(&mut m, 1004, &T).unwrap();
        gc.tick(&mut m, 1005, &T).unwrap();
        assert!(m.rev2.contains_key(&rkey));
    }

    #[test]
    fn free_entry_with_default_mode_is_untouched() {
        let mut m = Mem::new(4);
        let mut gc = Gc::default();
        assert_eq!(gc.tick(&mut m, 1_000_000, &T).unwrap(), GcReport::default());
        assert!(m.mode.is_empty());
        assert_eq!(m.entry(Proto::Tcp, 0).unwrap().mode, MODE_SINGLE);
    }
}
