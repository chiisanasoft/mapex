//! MAP ルールの照合と、IPv4・PSID・CE アドレス・ポートセットの計算（純粋関数）。
//!
//! I/O を持たない。入力は MAP ルール（[`MapRule`]）と受け取った IPv6 プレフィックス
//! （[`Ipv6Prefix`]）、出力は [`MapParams`]。`testbed/lib/mapcalc.py` が独立した参照実装で、
//! `tests/mapcalc_parity.rs` で結果を突き合わせている。
//!
//! ```
//! use mapex_core::{CeAddressFormat, MapRule, resolve};
//!
//! // 学習用の仮ルール（ドキュメント用アドレス）
//! let rule = MapRule {
//!     ipv6_prefix: "2001:db8::/40".parse().unwrap(),
//!     ipv4_prefix: "192.0.2.0/24".parse().unwrap(),
//!     ea_bits: 16,
//!     psid_offset: 4,
//!     explicit_psid: None,
//!     br_address: "2001:db8:ffff::1".parse().unwrap(),
//!     ce_address_format: CeAddressFormat::Rfc7597,
//! };
//! let p = resolve(&[rule], &"2001:db8:42:a700::/56".parse().unwrap()).unwrap();
//! assert_eq!(p.ipv4.to_string(), "192.0.2.66");
//! assert_eq!(p.ports.psid(), 167);
//! assert_eq!(p.ports.count(), 240);
//! assert_eq!(p.ports.port(0), Some(6768));
//! assert_eq!(p.ce_address.to_string(), "2001:db8:42:a700:0:c000:242:a7");
//! ```

mod error;
mod prefix;
mod rule;

pub use error::MapError;
pub use mapex_common::{PortSet, PortSetError};
pub use prefix::{Ipv4Prefix, Ipv6Prefix, lan_router_address, lan_subnet};
pub use rule::{CeAddressFormat, ExplicitPsid, MapParams, MapRule, compute, resolve, select_rule};
