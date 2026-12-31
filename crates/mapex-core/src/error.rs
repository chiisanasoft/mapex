use std::fmt;

use mapex_common::PortSetError;

/// mapex-core が返すエラー。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MapError {
    /// プレフィックスの文字列が `アドレス/長さ` の形になっていない。
    PrefixSyntax,
    /// プレフィックス長がアドレス長（IPv6 は 128、IPv4 は 32）を超える。
    PrefixLenOutOfRange { len: u8, max: u8 },
    /// プレフィックス長より下位のビットが 0 でない（例：`2001:db8::1/40`）。
    HostBitsSet,
    /// CE アドレスの形式の名前が `rfc7597`・`draft03` のどちらでもない。
    UnknownCeAddressFormat,

    /// ルール IPv6 プレフィックス長 + EA ビット長 が 64 を超える（interface ID と重なる）。
    EndUserPrefixTooLong { rule_len: u8, ea_bits: u8 },
    /// EA ビット長が IPv4 サフィックス長（32 - ルール IPv4 プレフィックス長）より短い。
    /// CE に IPv4 プレフィックスを割り当てる設定（RFC 7597 5.2 節の 3 番目の場合）で、
    /// mapex は扱わない。
    Ipv4PrefixAssignmentUnsupported { ea_bits: u8, ipv4_suffix_bits: u8 },
    /// PSID オフセット・PSID 長・PSID の組み合わせが不正。
    PortSet(PortSetError),
    /// PSID を明示しているが、EA ビットからも PSID が決まる（PSID 長が 0 にならない）。
    ExplicitPsidConflict { derived_psid_len: u8 },

    /// 受け取ったプレフィックスを含むルールが無い。
    NoMatchingRule,
    /// 受け取ったプレフィックスが、指定したルールの IPv6 プレフィックスに含まれない。
    PrefixNotInRule,
    /// 受け取ったプレフィックスが短く、EA ビットが揃わない。
    PrefixTooShort { len: u8, required: u8 },

    /// LAN 側に割り当てる /64 の番号が、受け取ったプレフィックスの範囲を超える。
    LanSubnetOutOfRange { id: u32, max: u32 },
    /// 受け取ったプレフィックスが /64 以上で、LAN 側に割り当てる /64 が無い。
    LanSubnetNoRoom { len: u8 },
}

impl fmt::Display for MapError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::PrefixSyntax => {
                write!(f, "プレフィックスの書式が不正（アドレス/長さ で指定する）")
            }
            Self::PrefixLenOutOfRange { len, max } => {
                write!(f, "プレフィックス長 /{len} が上限 /{max} を超える")
            }
            Self::HostBitsSet => write!(f, "プレフィックス長より下位のビットが 0 でない"),
            Self::UnknownCeAddressFormat => {
                write!(f, "未知の CE アドレス形式（rfc7597 または draft03）")
            }
            Self::EndUserPrefixTooLong { rule_len, ea_bits } => write!(
                f,
                "ルール IPv6 プレフィックス長 /{rule_len} + EA ビット長 {ea_bits} が 64 を超える"
            ),
            Self::Ipv4PrefixAssignmentUnsupported {
                ea_bits,
                ipv4_suffix_bits,
            } => write!(
                f,
                "EA ビット長 {ea_bits} が IPv4 サフィックス長 {ipv4_suffix_bits} より短い\
                 （IPv4 プレフィックスの割り当ては対象外）"
            ),
            Self::PortSet(e) => write!(f, "{e}"),
            Self::ExplicitPsidConflict { derived_psid_len } => write!(
                f,
                "PSID を明示しているが、EA ビットから決まる PSID 長が {derived_psid_len}（0 でない）"
            ),
            Self::NoMatchingRule => write!(f, "受け取ったプレフィックスを含む MAP ルールが無い"),
            Self::PrefixNotInRule => {
                write!(
                    f,
                    "受け取ったプレフィックスがルールの IPv6 プレフィックスに含まれない"
                )
            }
            Self::PrefixTooShort { len, required } => write!(
                f,
                "受け取ったプレフィックス /{len} が短い（ルール長 + EA ビット長 = /{required} 以上が必要）"
            ),
            Self::LanSubnetOutOfRange { id, max } => {
                write!(f, "LAN 側の /64 の番号 {id} が範囲（1〜{max}）を超える")
            }
            Self::LanSubnetNoRoom { len } => write!(
                f,
                "受け取ったプレフィックス /{len} には、LAN 側に割り当てる /64 が無い（/63 以下が必要）"
            ),
        }
    }
}

impl std::error::Error for MapError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::PortSet(e) => Some(e),
            _ => None,
        }
    }
}

impl From<PortSetError> for MapError {
    fn from(e: PortSetError) -> Self {
        Self::PortSet(e)
    }
}
