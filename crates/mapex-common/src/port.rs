//! MAP-E のポートセット（RFC 7597 5.1 節）。
//!
//! 16 ビットのポート番号を、上位から次の 3 つの欄に分ける。
//!
//! ```text
//! | A（a ビット） | PSID（k ビット） | j（m ビット） |    a + k + m = 16
//! ```
//!
//! - `a`：PSID オフセット。`a > 0` のとき A = 0 のポート（0 〜 2^(16-a) - 1）は使わない
//! - `k`：PSID 長
//! - `m`：1 つのブロックの中の連番のビット数
//!
//! 使えるポートは `port = A << (16 - a) | PSID << m | j`。
//! A は `a > 0` なら 1 〜 2^a - 1、`a = 0` なら欄そのものが無い（ブロックは 1 つ）。
//!
//! NAT 表の位置（slot）は、使えるポートを小さい順に並べたときの順位と同じ。
//!
//! ```text
//! slot = (A - a_min) << m | j        （a_min は a > 0 なら 1、a = 0 なら 0）
//! ```
//!
//! a = 4、k = 8（m = 4）のときは `slot = ((port >> 12) - 1) * 16 + (port & 0xF)`、
//! ポート数は 15 × 16 = 240 になる。

use core::fmt;
use core::ops::RangeInclusive;

/// ポートセットのパラメータ（PSID オフセット a、PSID 長 k、PSID）。
///
/// [`PortSet::new`] で検査した値だけを保持する。eBPF のマップにそのまま置けるように
/// `repr(C)` で 4 バイト（パディングなし）にしている。
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct PortSet {
    psid_offset: u8,
    psid_len: u8,
    psid: u16,
}

/// [`PortSet::new`] が返すエラー。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PortSetError {
    /// PSID オフセット + PSID 長 が 16 を超える。
    BitsExceedPort { psid_offset: u8, psid_len: u8 },
    /// PSID が PSID 長で表せる範囲（0 〜 2^k - 1）に入っていない。
    PsidOutOfRange { psid: u16, psid_len: u8 },
}

impl fmt::Display for PortSetError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            Self::BitsExceedPort {
                psid_offset,
                psid_len,
            } => write!(
                f,
                "PSID オフセット {psid_offset} + PSID 長 {psid_len} が 16 を超える"
            ),
            Self::PsidOutOfRange { psid, psid_len } => {
                write!(f, "PSID {psid} が PSID 長 {psid_len} ビットに収まらない")
            }
        }
    }
}

impl core::error::Error for PortSetError {}

impl PortSet {
    /// パラメータを検査してポートセットを作る。
    ///
    /// `psid_len = 0` はポートを共有しない設定で、PSID は 0 だけを受け付ける。
    pub const fn new(psid_offset: u8, psid_len: u8, psid: u16) -> Result<Self, PortSetError> {
        if psid_offset as u32 + psid_len as u32 > 16 {
            return Err(PortSetError::BitsExceedPort {
                psid_offset,
                psid_len,
            });
        }
        if (psid as u32) >> psid_len != 0 {
            return Err(PortSetError::PsidOutOfRange { psid, psid_len });
        }
        Ok(Self {
            psid_offset,
            psid_len,
            psid,
        })
    }

    /// PSID オフセット（a）。
    #[inline(always)]
    pub const fn psid_offset(&self) -> u8 {
        self.psid_offset
    }

    /// PSID 長（k）。
    #[inline(always)]
    pub const fn psid_len(&self) -> u8 {
        self.psid_len
    }

    /// PSID。
    #[inline(always)]
    pub const fn psid(&self) -> u16 {
        self.psid
    }

    /// ブロックの中の連番のビット数（m = 16 - a - k）。
    #[inline(always)]
    pub const fn suffix_bits(&self) -> u32 {
        16 - self.psid_offset as u32 - self.psid_len as u32
    }

    /// A の最小値。`a > 0` のとき A = 0 は使わないので 1、`a = 0` なら 0。
    #[inline(always)]
    const fn a_min(&self) -> u32 {
        (self.psid_offset > 0) as u32
    }

    /// ブロックの数（a > 0 なら 2^a - 1、a = 0 なら 1）。
    #[inline(always)]
    pub const fn block_count(&self) -> u32 {
        (1u32 << self.psid_offset) - self.a_min()
    }

    /// 1 ブロックのポート数（2^m）。
    #[inline(always)]
    pub const fn block_size(&self) -> u32 {
        1u32 << self.suffix_bits()
    }

    /// 使えるポートの総数。NAT 表に必要な slot の数でもある。
    #[inline(always)]
    pub const fn count(&self) -> u32 {
        self.block_count() * self.block_size()
    }

    /// ポート番号のうち PSID の欄を取り出すマスク。
    #[inline(always)]
    pub const fn port_mask(&self) -> u16 {
        (((1u32 << self.psid_len) - 1) << self.suffix_bits()) as u16
    }

    /// 自分のポートなら `port & port_mask()` がこの値になる。
    #[inline(always)]
    pub const fn port_match(&self) -> u16 {
        ((self.psid as u32) << self.suffix_bits()) as u16
    }

    /// 使えるポートの下限（A = a_min、PSID = 0、j = 0 のポート）。これ未満は A = 0 の範囲。
    #[inline(always)]
    pub const fn min_port(&self) -> u16 {
        (self.a_min() << (16 - self.psid_offset as u32)) as u16
    }

    /// 自分のポートセットに含まれるポートかどうか。
    #[inline(always)]
    pub const fn contains(&self, port: u16) -> bool {
        port & self.port_mask() == self.port_match() && port >= self.min_port()
    }

    /// ポート番号から NAT 表の位置を求める。自分のポートでなければ `None`。
    #[inline(always)]
    pub const fn slot(&self, port: u16) -> Option<u32> {
        if !self.contains(port) {
            return None;
        }
        let m = self.suffix_bits();
        let p = port as u32;
        // a = 0 のとき p >> 16 は 0（u32 で計算するのでシフト量 16 でも問題ない）
        let a = p >> (16 - self.psid_offset as u32);
        Some(((a - self.a_min()) << m) | (p & ((1u32 << m) - 1)))
    }

    /// NAT 表の位置からポート番号を求める。`slot >= count()` なら `None`。
    #[inline(always)]
    pub const fn port(&self, slot: u32) -> Option<u16> {
        if slot >= self.count() {
            return None;
        }
        let m = self.suffix_bits();
        let a = (slot >> m) + self.a_min();
        let j = slot & ((1u32 << m) - 1);
        Some(((a << (16 - self.psid_offset as u32)) | ((self.psid as u32) << m) | j) as u16)
    }

    /// 連続するポートの範囲（ブロック）を小さい順に返す。
    pub fn ranges(&self) -> Ranges {
        Ranges {
            set: *self,
            block: 0,
        }
    }

    /// 使えるポートを小さい順（slot の順）にすべて返す。
    pub fn ports(&self) -> Ports {
        Ports {
            set: *self,
            slot: 0,
        }
    }
}

/// [`PortSet::ranges`] のイテレーター。
#[derive(Clone, Debug)]
pub struct Ranges {
    set: PortSet,
    block: u32,
}

impl Iterator for Ranges {
    type Item = RangeInclusive<u16>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.block >= self.set.block_count() {
            return None;
        }
        let size = self.set.block_size();
        let first = self.block * size;
        self.block += 1;
        // first と first + size - 1 は count() 未満なので、port() は必ず Some を返す
        match (self.set.port(first), self.set.port(first + size - 1)) {
            (Some(lo), Some(hi)) => Some(lo..=hi),
            _ => None,
        }
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        let n = (self.set.block_count() - self.block.min(self.set.block_count())) as usize;
        (n, Some(n))
    }
}

impl ExactSizeIterator for Ranges {}

/// [`PortSet::ports`] のイテレーター。
#[derive(Clone, Debug)]
pub struct Ports {
    set: PortSet,
    slot: u32,
}

impl Iterator for Ports {
    type Item = u16;

    fn next(&mut self) -> Option<u16> {
        let port = self.set.port(self.slot)?;
        self.slot += 1;
        Some(port)
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        let n = (self.set.count() - self.slot.min(self.set.count())) as usize;
        (n, Some(n))
    }
}

impl ExactSizeIterator for Ports {}

#[cfg(feature = "user")]
// SAFETY: repr(C) で u8・u8・u16 の 4 バイト。パディングが無く、どのビット列も有効な値として読める
// （検査済みでない値がマップから読めることはあるが、未定義動作にはならない）。
unsafe impl aya::Pod for PortSet {}

#[cfg(test)]
mod tests {
    use super::*;

    /// v6プラス系の典型値（a=4, k=8, m=4）。PSID 167 は学習用の仮ルールの例。
    fn typical() -> PortSet {
        PortSet::new(4, 8, 167).unwrap()
    }

    #[test]
    fn typical_counts() {
        let s = typical();
        assert_eq!(s.suffix_bits(), 4);
        assert_eq!(s.block_count(), 15);
        assert_eq!(s.block_size(), 16);
        assert_eq!(s.count(), 240);
        assert_eq!(s.port_mask(), 0x0FF0);
        assert_eq!(s.port_match(), 167 << 4);
        assert_eq!(s.min_port(), 4096);
    }

    #[test]
    fn typical_port_formula() {
        // port = A * 4096 + PSID * 16 + j
        let s = typical();
        let mut slot = 0;
        for a in 1u32..=15 {
            for j in 0u32..16 {
                let port = (a * 4096 + 167 * 16 + j) as u16;
                assert!(s.contains(port), "port {port}");
                assert_eq!(s.slot(port), Some(slot));
                assert_eq!(s.port(slot), Some(port));
                // docs/mapex.md §2 の式
                assert_eq!(slot, ((port as u32 >> 12) - 1) * 16 + (port as u32 & 0xF));
                slot += 1;
            }
        }
        assert_eq!(slot, 240);
        assert_eq!(s.port(0), Some(6768));
        assert_eq!(s.port(239), Some(64127));
        assert_eq!(s.port(240), None);
        assert_eq!(s.port(u32::MAX), None);
    }

    #[test]
    fn typical_rejects_foreign_ports() {
        let s = typical();
        // A = 0 の範囲（PSID の欄は一致する）
        assert!(!s.contains(167 * 16));
        assert_eq!(s.slot(167 * 16 + 3), None);
        // 隣の PSID（166、168）
        assert!(!s.contains(4096 + 166 * 16 + 15));
        assert!(!s.contains(4096 + 168 * 16));
        assert_eq!(s.slot(4096 + 168 * 16), None);
        assert!(!s.contains(0));
        assert!(!s.contains(80));
        assert!(!s.contains(65535));
    }

    #[test]
    fn typical_ranges() {
        let s = typical();
        let mut n = 0;
        for (i, r) in s.ranges().enumerate() {
            let lo = ((i as u32 + 1) * 4096 + 167 * 16) as u16;
            assert_eq!(r, lo..=lo + 15);
            n += 1;
        }
        assert_eq!(n, 15);
        assert_eq!(s.ranges().len(), 15);
        assert_eq!(s.ports().len(), 240);
        assert_eq!(s.ports().next(), Some(6768));
        assert_eq!(s.ports().last(), Some(64127));
    }

    /// 取りうるすべての (a, k) で、全ポートを走査して定義どおりかを確認する。
    /// PSID は 0、最大値、中間の値を使う。
    #[test]
    fn exhaustive_all_parameters() {
        for a in 0u8..=16 {
            for k in 0u8..=(16 - a) {
                let max = ((1u32 << k) - 1) as u16;
                for psid in [0, max / 2, max] {
                    check_exhaustive(PortSet::new(a, k, psid).unwrap());
                }
            }
        }
    }

    fn check_exhaustive(s: PortSet) {
        let (a, k) = (s.psid_offset() as u32, s.psid_len() as u32);
        let m = 16 - a - k;
        let mut next_slot = 0u32;
        for p in 0u32..=65535 {
            // 定義どおりに欄を取り出す（u64 で計算してシフト量の境界を避ける）
            let field_a = ((p as u64) >> (16 - a)) as u32;
            let field_psid = (p >> m) & ((1u32 << k) - 1);
            let mine = field_psid == s.psid() as u32 && (a == 0 || field_a >= 1);
            let port = p as u16;
            assert_eq!(s.contains(port), mine, "{s:?} port {p}");
            if mine {
                // slot は使えるポートの小さい順の順位
                assert_eq!(s.slot(port), Some(next_slot), "{s:?} port {p}");
                assert_eq!(s.port(next_slot), Some(port), "{s:?} slot {next_slot}");
                next_slot += 1;
            } else {
                assert_eq!(s.slot(port), None, "{s:?} port {p}");
            }
        }
        assert_eq!(next_slot, s.count(), "{s:?}");
        assert_eq!(s.port(s.count()), None);
        let expected = if a == 0 {
            1u32 << m
        } else {
            ((1u32 << a) - 1) << m
        };
        assert_eq!(s.count(), expected, "{s:?}");

        // ranges() はすべてのポートを重複なく小さい順に覆う
        let mut total = 0u32;
        let mut prev_hi: Option<u16> = None;
        for r in s.ranges() {
            assert!(r.start() <= r.end());
            if let Some(h) = prev_hi {
                assert!(*r.start() > h);
            }
            assert_eq!(*r.end() as u32 - *r.start() as u32 + 1, s.block_size());
            assert!(s.contains(*r.start()) && s.contains(*r.end()));
            total += s.block_size();
            prev_hi = Some(*r.end());
        }
        assert_eq!(total, s.count());
    }

    #[test]
    fn boundaries() {
        // a = 0, k = 0：全ポート
        let s = PortSet::new(0, 0, 0).unwrap();
        assert_eq!(s.count(), 65536);
        assert_eq!(s.slot(0), Some(0));
        assert_eq!(s.port(65535), Some(65535));
        assert_eq!(s.ranges().next(), Some(0..=65535));

        // a = 4, k = 0：ポートを共有しない。0 〜 4095 だけ除く
        let s = PortSet::new(4, 0, 0).unwrap();
        assert_eq!(s.count(), 61440);
        assert!(!s.contains(4095));
        assert_eq!(s.slot(4096), Some(0));

        // a = 0, k = 16：1 ポート
        let s = PortSet::new(0, 16, 12345).unwrap();
        assert_eq!(s.count(), 1);
        assert_eq!(s.port(0), Some(12345));

        // a = 16, k = 0：ポート 0 だけ除く
        let s = PortSet::new(16, 0, 0).unwrap();
        assert_eq!(s.count(), 65535);
        assert_eq!(s.slot(0), None);
        assert_eq!(s.slot(1), Some(0));
    }

    #[test]
    fn invalid_parameters() {
        assert_eq!(
            PortSet::new(9, 8, 0),
            Err(PortSetError::BitsExceedPort {
                psid_offset: 9,
                psid_len: 8
            })
        );
        assert_eq!(
            PortSet::new(200, 200, 0),
            Err(PortSetError::BitsExceedPort {
                psid_offset: 200,
                psid_len: 200
            })
        );
        assert_eq!(
            PortSet::new(4, 8, 256),
            Err(PortSetError::PsidOutOfRange {
                psid: 256,
                psid_len: 8
            })
        );
        assert_eq!(
            PortSet::new(4, 0, 1),
            Err(PortSetError::PsidOutOfRange {
                psid: 1,
                psid_len: 0
            })
        );
        assert!(PortSet::new(0, 16, 65535).is_ok());
    }

    #[test]
    fn layout() {
        assert_eq!(core::mem::size_of::<PortSet>(), 4);
        assert_eq!(core::mem::align_of::<PortSet>(), 2);
    }
}
