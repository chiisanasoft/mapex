//! IPv6・IPv4 のプレフィックス（アドレス + 長さ）。

use std::fmt;
use std::net::{Ipv4Addr, Ipv6Addr};
use std::str::FromStr;

use crate::MapError;

/// 上位 `len` ビットが 1 のマスク（128 ビット）。
fn mask128(len: u8) -> u128 {
    if len == 0 {
        0
    } else {
        u128::MAX << (128 - len as u32)
    }
}

/// 上位 `len` ビットが 1 のマスク（32 ビット）。
fn mask32(len: u8) -> u32 {
    if len == 0 {
        0
    } else {
        u32::MAX << (32 - len as u32)
    }
}

/// IPv6 プレフィックス。プレフィックス長より下位のビットは必ず 0。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Ipv6Prefix {
    bits: u128,
    len: u8,
}

impl Ipv6Prefix {
    /// 下位のビットが 0 でなければエラーにする。
    pub fn new(addr: Ipv6Addr, len: u8) -> Result<Self, MapError> {
        if len > 128 {
            return Err(MapError::PrefixLenOutOfRange { len, max: 128 });
        }
        let bits = u128::from(addr);
        if bits & !mask128(len) != 0 {
            return Err(MapError::HostBitsSet);
        }
        Ok(Self { bits, len })
    }

    /// 下位のビットを 0 にして作る（IF に付いたアドレスからプレフィックスを得る場合など）。
    pub fn new_truncated(addr: Ipv6Addr, len: u8) -> Result<Self, MapError> {
        if len > 128 {
            return Err(MapError::PrefixLenOutOfRange { len, max: 128 });
        }
        Ok(Self {
            bits: u128::from(addr) & mask128(len),
            len,
        })
    }

    pub fn addr(&self) -> Ipv6Addr {
        Ipv6Addr::from(self.bits)
    }

    pub fn len(&self) -> u8 {
        self.len
    }

    /// 長さ 0（`::/0`）かどうか。
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub(crate) fn bits(&self) -> u128 {
        self.bits
    }

    /// `other` がこのプレフィックスの範囲に含まれるか（同じプレフィックスも含む）。
    pub fn contains(&self, other: &Ipv6Prefix) -> bool {
        self.len <= other.len && other.bits & mask128(self.len) == self.bits
    }

    /// 先頭 `len` ビットだけを残す。`len` が現在の長さ以上なら何も変えない。
    pub fn truncate(&self, len: u8) -> Ipv6Prefix {
        if len >= self.len {
            *self
        } else {
            Self {
                bits: self.bits & mask128(len),
                len,
            }
        }
    }
}

impl fmt::Display for Ipv6Prefix {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.addr(), self.len)
    }
}

impl FromStr for Ipv6Prefix {
    type Err = MapError;

    fn from_str(s: &str) -> Result<Self, MapError> {
        let (addr, len) = s.split_once('/').ok_or(MapError::PrefixSyntax)?;
        let addr: Ipv6Addr = addr.parse().map_err(|_| MapError::PrefixSyntax)?;
        let len: u8 = parse_len(len)?;
        Self::new(addr, len)
    }
}

/// IPv4 プレフィックス。プレフィックス長より下位のビットは必ず 0。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Ipv4Prefix {
    bits: u32,
    len: u8,
}

impl Ipv4Prefix {
    /// 下位のビットが 0 でなければエラーにする。
    pub fn new(addr: Ipv4Addr, len: u8) -> Result<Self, MapError> {
        if len > 32 {
            return Err(MapError::PrefixLenOutOfRange { len, max: 32 });
        }
        let bits = u32::from(addr);
        if bits & !mask32(len) != 0 {
            return Err(MapError::HostBitsSet);
        }
        Ok(Self { bits, len })
    }

    pub fn addr(&self) -> Ipv4Addr {
        Ipv4Addr::from(self.bits)
    }

    pub fn len(&self) -> u8 {
        self.len
    }

    /// 長さ 0（`0.0.0.0/0`）かどうか。
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub(crate) fn bits(&self) -> u32 {
        self.bits
    }
}

impl fmt::Display for Ipv4Prefix {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.addr(), self.len)
    }
}

impl FromStr for Ipv4Prefix {
    type Err = MapError;

    fn from_str(s: &str) -> Result<Self, MapError> {
        let (addr, len) = s.split_once('/').ok_or(MapError::PrefixSyntax)?;
        let addr: Ipv4Addr = addr.parse().map_err(|_| MapError::PrefixSyntax)?;
        let len: u8 = parse_len(len)?;
        Self::new(addr, len)
    }
}

/// プレフィックス長の文字列を読む。符号や空白を含むもの、数字以外は書式エラーにする。
fn parse_len(s: &str) -> Result<u8, MapError> {
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
        return Err(MapError::PrefixSyntax);
    }
    s.parse().map_err(|_| MapError::PrefixSyntax)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_and_display() {
        let p: Ipv6Prefix = "2001:db8:42:a700::/56".parse().unwrap();
        assert_eq!(p.len(), 56);
        assert_eq!(p.to_string(), "2001:db8:42:a700::/56");
        let p: Ipv4Prefix = "192.0.2.0/24".parse().unwrap();
        assert_eq!(p.len(), 24);
        assert_eq!(p.to_string(), "192.0.2.0/24");
        assert_eq!("::/0".parse::<Ipv6Prefix>().unwrap().len(), 0);
        assert_eq!("2001:db8::1/128".parse::<Ipv6Prefix>().unwrap().len(), 128);
        assert_eq!("0.0.0.0/0".parse::<Ipv4Prefix>().unwrap().len(), 0);
        assert_eq!("203.0.113.7/32".parse::<Ipv4Prefix>().unwrap().len(), 32);
    }

    #[test]
    fn parse_errors() {
        for s in [
            "",
            "2001:db8::",
            "2001:db8::/",
            "2001:db8::/+40",
            "2001:db8::/ 40",
            "2001:db8::/4x",
            "xyz/40",
            "2001:db8::/999",
            "192.0.2.0/24",
        ] {
            assert_eq!(
                s.parse::<Ipv6Prefix>(),
                Err(MapError::PrefixSyntax),
                "{s:?}"
            );
        }
        for s in [
            "",
            "192.0.2.0",
            "192.0.2.0/",
            "192.0.2/24",
            "192.0.2.0/-1",
            "2001:db8::/40",
        ] {
            assert_eq!(
                s.parse::<Ipv4Prefix>(),
                Err(MapError::PrefixSyntax),
                "{s:?}"
            );
        }
        assert_eq!(
            "2001:db8::/129".parse::<Ipv6Prefix>(),
            Err(MapError::PrefixLenOutOfRange { len: 129, max: 128 })
        );
        assert_eq!(
            "192.0.2.0/33".parse::<Ipv4Prefix>(),
            Err(MapError::PrefixLenOutOfRange { len: 33, max: 32 })
        );
        assert_eq!(
            "2001:db8::1/40".parse::<Ipv6Prefix>(),
            Err(MapError::HostBitsSet)
        );
        assert_eq!(
            "192.0.2.1/24".parse::<Ipv4Prefix>(),
            Err(MapError::HostBitsSet)
        );
        assert_eq!(
            "2001:db8::/0".parse::<Ipv6Prefix>(),
            Err(MapError::HostBitsSet)
        );
    }

    #[test]
    fn truncated_and_contains() {
        let addr: Ipv6Addr = "2001:db8:42:a7ff::1".parse().unwrap();
        let p = Ipv6Prefix::new_truncated(addr, 56).unwrap();
        assert_eq!(p.to_string(), "2001:db8:42:a700::/56");
        assert!(Ipv6Prefix::new_truncated(addr, 129).is_err());

        let rule: Ipv6Prefix = "2001:db8::/40".parse().unwrap();
        assert!(rule.contains(&p));
        assert!(rule.contains(&rule));
        assert!(!p.contains(&rule));
        assert!(!rule.contains(&"2001:db8:100::/56".parse().unwrap()));
        assert!(!rule.contains(&"2001:db8::/32".parse().unwrap()));
        assert!("::/0".parse::<Ipv6Prefix>().unwrap().contains(&p));

        assert_eq!(p.truncate(40), rule);
        assert_eq!(p.truncate(56), p);
        assert_eq!(p.truncate(64), p);
        assert_eq!(p.truncate(0).to_string(), "::/0");
    }
}

/// 受け取ったプレフィックスの中から、LAN 側に割り当てる /64 を返す（ネイティブ IPv6 用）。
///
/// `subnet_id` は、プレフィックスの中の /64 の番号。番号 0 の /64 には CE アドレスが入る
/// （CE アドレスは、プレフィックス + interface ID で、プレフィックス長より下の上位ビットが 0）。
/// この関数は番号 0 も計算する。番号 0 を LAN 側に使えるかどうかは、呼び出し側が決める
/// （制御プログラムの設定は、現在は番号 0 を未対応として受け付けない）。
/// 受け取ったプレフィックスが /64 以上の場合は、割り当てる /64 が無い。
pub fn lan_subnet(prefix: &Ipv6Prefix, subnet_id: u32) -> Result<Ipv6Prefix, MapError> {
    if prefix.len >= 64 {
        return Err(MapError::LanSubnetNoRoom { len: prefix.len });
    }
    let id_bits = 64 - u32::from(prefix.len);
    // u32 に収まらない範囲（/32 より短いプレフィックス）は、u32 の上限まで
    let max = if id_bits >= 32 {
        u32::MAX
    } else {
        (1u32 << id_bits) - 1
    };
    if subnet_id > max {
        return Err(MapError::LanSubnetOutOfRange { id: subnet_id, max });
    }
    Ok(Ipv6Prefix {
        bits: prefix.bits | (u128::from(subnet_id) << 64),
        len: 64,
    })
}

/// LAN 側の IF に付けるアドレス（割り当てた /64 の `::1`）。
pub fn lan_router_address(subnet: &Ipv6Prefix) -> Ipv6Addr {
    Ipv6Addr::from(subnet.bits | 1)
}
