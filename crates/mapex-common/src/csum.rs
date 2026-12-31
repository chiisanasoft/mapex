//! インターネットチェックサムの差分更新（RFC 1624 の式 3：HC' = ~(~HC + ~m + m')）。

/// チェックサムの対象の 16 ビット値が変わった分を積算する。
///
/// 変更をすべて [`CsumDelta::replace`] で積んでから [`CsumDelta::apply`] で反映する。
#[derive(Clone, Copy, Debug, Default)]
pub struct CsumDelta(u32);

impl CsumDelta {
    #[inline(always)]
    pub const fn new() -> Self {
        Self(0)
    }

    /// 16 ビットの値が `old` から `new` に変わった。
    #[inline(always)]
    pub const fn replace(self, old: u16, new: u16) -> Self {
        Self(self.0 + (!old as u32) + new as u32)
    }

    /// 2 バイト × 2（IPv4 アドレスなど）が `old` から `new` に変わった。
    #[inline(always)]
    pub const fn replace4(self, old: [u8; 4], new: [u8; 4]) -> Self {
        self.replace(
            u16::from_be_bytes([old[0], old[1]]),
            u16::from_be_bytes([new[0], new[1]]),
        )
        .replace(
            u16::from_be_bytes([old[2], old[3]]),
            u16::from_be_bytes([new[2], new[3]]),
        )
    }

    /// 積算した変更を、既存のチェックサムに反映する。
    #[inline(always)]
    pub const fn apply(self, csum: u16) -> u16 {
        // 積算は最大でも数十回なので u32 に収まる
        let mut sum = (!csum as u32) + self.0;
        sum = (sum & 0xFFFF) + (sum >> 16);
        sum = (sum & 0xFFFF) + (sum >> 16);
        !(sum as u16)
    }
}

/// 16 ビットの値を `old` から `new` に変えたときのチェックサム。
#[inline(always)]
pub const fn csum_replace16(csum: u16, old: u16, new: u16) -> u16 {
    CsumDelta::new().replace(old, new).apply(csum)
}

#[cfg(test)]
pub(crate) mod testutil {
    extern crate std;
    use std::vec::Vec;

    /// 1 の補数和（検算用の参照実装。全体を足し直す）。
    pub fn ones_sum(data: &[u8]) -> u16 {
        let mut sum = 0u32;
        for c in data.chunks(2) {
            sum += u32::from(c[0]) << 8 | u32::from(*c.get(1).unwrap_or(&0));
        }
        while sum >> 16 != 0 {
            sum = (sum & 0xFFFF) + (sum >> 16);
        }
        sum as u16
    }

    /// IPv4 ヘッダー（20 バイト）のチェックサムが正しいか。
    pub fn ipv4_header_ok(ip: &[u8]) -> bool {
        ones_sum(&ip[..20]) == 0xFFFF
    }

    /// IPv4 パケット（オプションなし）の TCP・UDP・ICMP のチェックサムが正しいか。
    /// UDP のチェックサム 0（計算なし）は正しいものとして扱う。
    pub fn l4_ok(ip: &[u8]) -> bool {
        let total = usize::from(u16::from_be_bytes([ip[2], ip[3]]));
        let seg = &ip[20..total];
        match ip[9] {
            1 => ones_sum(seg) == 0xFFFF,
            17 if seg[6] == 0 && seg[7] == 0 => true,
            6 | 17 => {
                let mut v = Vec::new();
                v.extend_from_slice(&ip[12..20]);
                v.extend_from_slice(&[0, ip[9]]);
                v.extend_from_slice(&(seg.len() as u16).to_be_bytes());
                v.extend_from_slice(seg);
                ones_sum(&v) == 0xFFFF
            }
            _ => panic!("未対応のプロトコル"),
        }
    }

    /// IPv4 ヘッダーと L4 のチェックサムを全体から計算して書き込む。
    pub fn fill_checksums(ip: &mut [u8]) {
        ip[10..12].copy_from_slice(&[0, 0]);
        let c = !ones_sum(&ip[..20]);
        ip[10..12].copy_from_slice(&c.to_be_bytes());
        let total = usize::from(u16::from_be_bytes([ip[2], ip[3]]));
        let at = match ip[9] {
            1 => 22,
            6 => 36,
            17 => 26,
            _ => return,
        };
        ip[at..at + 2].copy_from_slice(&[0, 0]);
        let c = if ip[9] == 1 {
            !ones_sum(&ip[20..total])
        } else {
            let mut v = Vec::new();
            v.extend_from_slice(&ip[12..20]);
            v.extend_from_slice(&[0, ip[9]]);
            v.extend_from_slice(&((total - 20) as u16).to_be_bytes());
            v.extend_from_slice(&ip[20..total]);
            let c = !ones_sum(&v);
            // UDP では 0 は「計算なし」を表すので、結果が 0 なら 0xFFFF を書く
            if ip[9] == 17 && c == 0 { 0xFFFF } else { c }
        };
        ip[at..at + 2].copy_from_slice(&c.to_be_bytes());
    }
}

#[cfg(test)]
mod tests {
    extern crate std;
    use std::vec;

    use super::testutil::ones_sum;
    use super::*;

    #[test]
    fn replace_matches_full_recalculation() {
        for (old, new) in [
            (1460u16, 1420u16),
            (0xFFFF, 0),
            (0, 0xFFFF),
            (9000, 1420),
            (1, 1),
        ] {
            // 全体が 0 のデータは +0 と -0 の区別が付かないので使わない（実際のヘッダーは 0 にならない）
            for fill in [0x01u8, 0x5A, 0xFF] {
                let mut data = vec![fill; 10];
                data[4..6].copy_from_slice(&old.to_be_bytes());
                let csum = !ones_sum(&data);
                data[4..6].copy_from_slice(&new.to_be_bytes());
                let updated = csum_replace16(csum, old, new);
                let mut with = data.clone();
                with.extend_from_slice(&updated.to_be_bytes());
                assert_eq!(ones_sum(&with), 0xFFFF, "old={old} new={new} fill={fill}");
            }
        }
    }

    #[test]
    fn delta_accumulates_many_changes() {
        let mut data = vec![
            0x12u8, 0x34, 0xAB, 0xCD, 0xFF, 0xFF, 0x00, 0x01, 0x80, 0x00, 0x7F, 0xFF,
        ];
        let csum = !ones_sum(&data);
        let old4 = [data[0], data[1], data[2], data[3]];
        let new4 = [192, 0, 2, 66];
        let (old_a, new_a) = (u16::from_be_bytes([data[8], data[9]]), 0xFFFFu16);
        let (old_b, new_b) = (u16::from_be_bytes([data[10], data[11]]), 0u16);
        data[0..4].copy_from_slice(&new4);
        data[8..10].copy_from_slice(&new_a.to_be_bytes());
        data[10..12].copy_from_slice(&new_b.to_be_bytes());
        let updated = CsumDelta::new()
            .replace4(old4, new4)
            .replace(old_a, new_a)
            .replace(old_b, new_b)
            .apply(csum);
        data.extend_from_slice(&updated.to_be_bytes());
        assert_eq!(ones_sum(&data), 0xFFFF);
    }
}
