//! MAP ルールと、ルールから決まるパラメータの計算（RFC 7597 5 節・6 節）。

use std::fmt;
use std::net::{Ipv4Addr, Ipv6Addr};
use std::str::FromStr;

use mapex_common::PortSet;

use crate::{Ipv4Prefix, Ipv6Prefix, MapError};

/// CE アドレス（トンネルの送信元 IPv6 アドレス）の interface ID の形式。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum CeAddressFormat {
    /// RFC 7597 6 節：interface ID = 0（16 ビット）+ IPv4（32 ビット）+ PSID（16 ビット）。
    Rfc7597,
    /// draft-ietf-softwire-map-03：interface ID = 0（8 ビット）+ IPv4（32 ビット）+
    /// PSID（16 ビット）+ 0（8 ビット）。OpenWrt の `legacymap` に相当する。
    Draft03,
}

impl CeAddressFormat {
    /// 設定ファイルと testbed（`CE_ADDR_FORMAT`）で使う名前。
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Rfc7597 => "rfc7597",
            Self::Draft03 => "draft03",
        }
    }

    /// interface ID（下位 64 ビット）を組み立てる。
    fn interface_id(&self, ipv4: u32, psid: u16) -> u64 {
        match self {
            Self::Rfc7597 => (u64::from(ipv4) << 16) | u64::from(psid),
            Self::Draft03 => (u64::from(ipv4) << 24) | (u64::from(psid) << 8),
        }
    }
}

impl fmt::Display for CeAddressFormat {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for CeAddressFormat {
    type Err = MapError;

    fn from_str(s: &str) -> Result<Self, MapError> {
        match s {
            "rfc7597" => Ok(Self::Rfc7597),
            "draft03" => Ok(Self::Draft03),
            _ => Err(MapError::UnknownCeAddressFormat),
        }
    }
}

/// EA ビットに PSID が含まれないルールで、PSID を設定で直接与える場合の値
/// （RFC 7597 5.2 節：EA ビットから PSID が決まらないときは PSID を別に与える）。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ExplicitPsid {
    /// PSID 長（k）。
    pub len: u8,
    /// PSID。
    pub psid: u16,
}

/// MAP ルール（Basic Mapping Rule）と、あわせて設定する BR アドレス・CE アドレス形式。
///
/// 設定ファイルの `[map]` の 1 ルール分に対応する。PSID 長は
/// `ea_bits - (32 - ipv4_prefix.len())` で決まる。これが 0 のときだけ
/// `explicit_psid` で PSID を与えられる。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MapRule {
    /// ルール IPv6 プレフィックス。
    pub ipv6_prefix: Ipv6Prefix,
    /// ルール IPv4 プレフィックス。
    pub ipv4_prefix: Ipv4Prefix,
    /// EA ビット長。
    pub ea_bits: u8,
    /// PSID オフセット（a）。
    pub psid_offset: u8,
    /// PSID を明示する場合の値。通常は `None`（EA ビットから求める）。
    pub explicit_psid: Option<ExplicitPsid>,
    /// BR の IPv6 アドレス（トンネルの宛先）。
    pub br_address: Ipv6Addr,
    /// CE アドレスの形式。
    pub ce_address_format: CeAddressFormat,
}

/// ルールだけから決まる長さ（[`MapRule::validate`] の結果）。
#[derive(Clone, Copy, Debug)]
struct Lengths {
    /// エンドユーザープレフィックス長（ルール IPv6 プレフィックス長 + EA ビット長）。
    end_user_len: u8,
    /// EA ビットのうち PSID に使うビット数。
    ea_psid_len: u8,
    /// ポートセットの PSID 長（明示した場合はその長さ）。
    psid_len: u8,
}

impl MapRule {
    /// ルール単体の整合性を検査する（受け取ったプレフィックスには依存しない）。
    pub fn validate(&self) -> Result<(), MapError> {
        self.lengths().map(|_| ())
    }

    /// エンドユーザープレフィックス長（ルール IPv6 プレフィックス長 + EA ビット長）。
    pub fn end_user_prefix_len(&self) -> Result<u8, MapError> {
        self.lengths().map(|l| l.end_user_len)
    }

    /// ポートセットの PSID 長（k）。
    pub fn psid_len(&self) -> Result<u8, MapError> {
        self.lengths().map(|l| l.psid_len)
    }

    fn lengths(&self) -> Result<Lengths, MapError> {
        let rule_len = self.ipv6_prefix.len();
        let end_user_len = u16::from(rule_len) + u16::from(self.ea_bits);
        if end_user_len > 64 {
            return Err(MapError::EndUserPrefixTooLong {
                rule_len,
                ea_bits: self.ea_bits,
            });
        }
        let ipv4_suffix_bits = 32 - self.ipv4_prefix.len();
        if self.ea_bits < ipv4_suffix_bits {
            return Err(MapError::Ipv4PrefixAssignmentUnsupported {
                ea_bits: self.ea_bits,
                ipv4_suffix_bits,
            });
        }
        let ea_psid_len = self.ea_bits - ipv4_suffix_bits;
        let (psid_len, psid) = match self.explicit_psid {
            Some(_) if ea_psid_len != 0 => {
                return Err(MapError::ExplicitPsidConflict {
                    derived_psid_len: ea_psid_len,
                });
            }
            Some(e) => (e.len, e.psid),
            None => (ea_psid_len, 0),
        };
        // PSID オフセット + PSID 長 <= 16 と、明示した PSID の範囲を検査する
        PortSet::new(self.psid_offset, psid_len, psid)?;
        Ok(Lengths {
            end_user_len: end_user_len as u8,
            ea_psid_len,
            psid_len,
        })
    }
}

/// ルールと受け取ったプレフィックスから決まる MAP-E のパラメータ。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MapParams {
    /// 自分の IPv4 アドレス（PSID 長が 0 でなければ他の契約者と共有）。
    pub ipv4: Ipv4Addr,
    /// EA ビットの値。
    pub ea: u64,
    /// CE アドレス（トンネルの送信元 IPv6 アドレス）。
    pub ce_address: Ipv6Addr,
    /// BR の IPv6 アドレス（トンネルの宛先）。ルールの値をそのまま返す。
    pub br_address: Ipv6Addr,
    /// エンドユーザープレフィックス（受け取ったプレフィックスの先頭「ルール長 + EA ビット長」ビット）。
    pub end_user_prefix: Ipv6Prefix,
    /// 使えるポートの集合。PSID、個数、ポート ↔ slot の変換、判定を持つ。
    pub ports: PortSet,
}

/// 1 つのルールと受け取ったプレフィックスからパラメータを計算する。
///
/// 受け取ったプレフィックスが「ルール長 + EA ビット長」より長い場合（例：/56 が必要な
/// ルールに対して /64 を受け取った場合）は、先頭の必要なビットだけを使う。
pub fn compute(rule: &MapRule, received: &Ipv6Prefix) -> Result<MapParams, MapError> {
    let lengths = rule.lengths()?;
    if !rule.ipv6_prefix.contains(received) {
        return Err(MapError::PrefixNotInRule);
    }
    if received.len() < lengths.end_user_len {
        return Err(MapError::PrefixTooShort {
            len: received.len(),
            required: lengths.end_user_len,
        });
    }
    let end_user_prefix = received.truncate(lengths.end_user_len);

    // EA ビット：エンドユーザープレフィックスのうち、ルールのプレフィックスに続く ea_bits ビット。
    // end_user_len <= 64 なので、上位 64 ビットだけで計算できる。
    let high = (end_user_prefix.bits() >> 64) as u64;
    let ea = if rule.ea_bits == 0 {
        0
    } else {
        (high >> (64 - u32::from(lengths.end_user_len))) & low_mask(rule.ea_bits)
    };

    // EA ビットの上位が IPv4 サフィックス、下位が PSID
    let ipv4_suffix = (ea >> lengths.ea_psid_len) as u32;
    let ipv4_bits = rule.ipv4_prefix.bits() | ipv4_suffix;
    let psid = match rule.explicit_psid {
        Some(e) => e.psid,
        None => (ea & low_mask(lengths.ea_psid_len)) as u16,
    };
    let ports = PortSet::new(rule.psid_offset, lengths.psid_len, psid)?;

    let iid = rule.ce_address_format.interface_id(ipv4_bits, psid);
    let ce_address = Ipv6Addr::from(end_user_prefix.bits() | u128::from(iid));

    Ok(MapParams {
        ipv4: Ipv4Addr::from(ipv4_bits),
        ea,
        ce_address,
        br_address: rule.br_address,
        end_user_prefix,
        ports,
    })
}

/// 下位 `bits` ビットが 1 のマスク（`bits` は 64 未満）。
fn low_mask(bits: u8) -> u64 {
    (1u64 << bits) - 1
}

/// 受け取ったプレフィックスを含むルールのうち、ルール IPv6 プレフィックスが最も長いものを選ぶ。
/// 同じ長さのルールが複数一致する場合（同じプレフィックスの重複）は、先に書かれたものを選ぶ。
pub fn select_rule<'a>(
    rules: &'a [MapRule],
    received: &Ipv6Prefix,
) -> Result<&'a MapRule, MapError> {
    let mut best: Option<&MapRule> = None;
    for rule in rules {
        if !rule.ipv6_prefix.contains(received) {
            continue;
        }
        if best.is_none_or(|b| rule.ipv6_prefix.len() > b.ipv6_prefix.len()) {
            best = Some(rule);
        }
    }
    best.ok_or(MapError::NoMatchingRule)
}

/// ルールの一覧から最長一致で 1 つ選び、パラメータを計算する。
///
/// 選んだルールで計算できない場合（プレフィックスが短いなど）は、より短いルールでは
/// 再試行せずにエラーを返す。
pub fn resolve(rules: &[MapRule], received: &Ipv6Prefix) -> Result<MapParams, MapError> {
    compute(select_rule(rules, received)?, received)
}
