//! eBPF 側とユーザー空間側で共有する型と、パケットの判定・書き換え。
//!
//! `no_std` で動く。判定と書き換えは [`packet::Packet`] 越しにパケットを読むので、
//! 同じコードを eBPF（XDP）とユーザー空間のテストの両方で使う。
//!
//! - [`port`]：ポートセット（[`PortSet`]）
//! - [`nat`]：NAT 表のエントリ、データプレーンの設定、カウンター
//! - [`xlat`]：LAN・WAN からの受信の判定と、ヘッダーの書き換え
//! - [`csum`]：チェックサムの差分更新
#![no_std]

pub mod csum;
pub mod nat;
pub mod packet;
pub mod port;
pub mod xlat;

pub use port::{PortSet, PortSetError};
