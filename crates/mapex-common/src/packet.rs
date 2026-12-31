//! パケットのバイト列を、境界を確認しながら読み書きするためのトレイト。
//!
//! ヘッダーの解析（[`crate::wan`]）をユーザー空間のテストと eBPF の両方で同じコードで
//! 動かすために、アクセス方法だけを抽象化する。eBPF 側は `data`・`data_end` との比較、
//! ユーザー空間側はスライスの長さとの比較で実装する。

/// 読み取り。`off` から `N` バイトがパケットの中に収まっていれば、その参照を返す。
pub trait Packet {
    fn bytes<const N: usize>(&self, off: usize) -> Option<&[u8; N]>;
}

/// 書き込み。
pub trait PacketMut: Packet {
    fn bytes_mut<const N: usize>(&mut self, off: usize) -> Option<&mut [u8; N]>;
}

impl Packet for [u8] {
    #[inline]
    fn bytes<const N: usize>(&self, off: usize) -> Option<&[u8; N]> {
        self.get(off..off.checked_add(N)?)?.try_into().ok()
    }
}

impl PacketMut for [u8] {
    #[inline]
    fn bytes_mut<const N: usize>(&mut self, off: usize) -> Option<&mut [u8; N]> {
        self.get_mut(off..off.checked_add(N)?)?.try_into().ok()
    }
}

/// 2 バイトをビッグエンディアンの u16 として読む。
#[inline(always)]
pub const fn be16(b: [u8; 2]) -> u16 {
    u16::from_be_bytes(b)
}
