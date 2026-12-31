//! 同時の接続の数の上限。
//!
//! 接続を受け付けたときに枠を 1 つ取り、接続が閉じるまで持つ。枠が無ければ、TLS の処理の前に接続を切る
//! （応答しない接続を大量に開いて、ファイルディスクリプターとメモリーを使い切る攻撃への対策）。
//! 送信元のアドレスごとの上限も持つ（1 台の端末が全体の枠を使い切って、ほかの端末が開けなくなるのを防ぐ）。

use std::collections::HashMap;
use std::future::Future;
use std::io;
use std::net::IpAddr;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};

use axum_server::accept::Accept;
use axum_server::tls_rustls::{RustlsAcceptor, RustlsConfig};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::TcpStream;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

#[derive(Clone)]
pub struct LimitAcceptor {
    inner: RustlsAcceptor,
    limits: Arc<Limits>,
}

/// 待ち受けるアドレスの全体で共有する、接続の数。
pub struct Limits {
    total: Arc<Semaphore>,
    per_source: usize,
    by_source: Mutex<HashMap<IpAddr, usize>>,
}

impl Limits {
    pub fn new(total: usize, per_source: usize) -> Arc<Self> {
        Arc::new(Self {
            total: Arc::new(Semaphore::new(total)),
            per_source,
            by_source: Mutex::new(HashMap::new()),
        })
    }

    fn acquire(self: &Arc<Self>, source: IpAddr) -> Option<Permit> {
        let total = self.total.clone().try_acquire_owned().ok()?;
        let mut by_source = self.by_source.lock().unwrap();
        let count = by_source.entry(source).or_insert(0);
        if *count >= self.per_source {
            return None;
        }
        *count += 1;
        Some(Permit {
            limits: self.clone(),
            source,
            _total: total,
        })
    }
}

struct Permit {
    limits: Arc<Limits>,
    source: IpAddr,
    _total: OwnedSemaphorePermit,
}

impl Drop for Permit {
    fn drop(&mut self) {
        let mut by_source = self.limits.by_source.lock().unwrap();
        if let Some(count) = by_source.get_mut(&self.source) {
            *count -= 1;
            if *count == 0 {
                by_source.remove(&self.source);
            }
        }
    }
}

impl LimitAcceptor {
    pub fn new(config: RustlsConfig, limits: Arc<Limits>) -> Self {
        Self {
            inner: RustlsAcceptor::new(config),
            limits,
        }
    }
}

/// 枠を持ったままの接続。
pub struct Limited<T> {
    inner: T,
    _permit: Permit,
}

impl<T: AsyncRead + Unpin> AsyncRead for Limited<T> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl<T: AsyncWrite + Unpin> AsyncWrite for Limited<T> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write_vectored(cx, bufs)
    }

    fn is_write_vectored(&self) -> bool {
        self.inner.is_write_vectored()
    }
}

type TlsStream<S> = <RustlsAcceptor as Accept<TcpStream, S>>::Stream;

impl<S: Send + 'static> Accept<TcpStream, S> for LimitAcceptor {
    type Stream = Limited<TlsStream<S>>;
    type Service = <RustlsAcceptor as Accept<TcpStream, S>>::Service;
    type Future = Pin<Box<dyn Future<Output = io::Result<(Self::Stream, Self::Service)>> + Send>>;

    fn accept(&self, stream: TcpStream, service: S) -> Self::Future {
        let inner = self.inner.clone();
        let limits = self.limits.clone();
        Box::pin(async move {
            // 枠が無ければ、ここで接続を閉じる（stream が破棄される）
            let source = stream.peer_addr()?.ip().to_canonical();
            let permit = limits
                .acquire(source)
                .ok_or_else(|| io::Error::other("同時の接続の数が上限に達している"))?;
            let (stream, service) = inner.accept(stream, service).await?;
            Ok((
                Limited {
                    inner: stream,
                    _permit: permit,
                },
                service,
            ))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn limits_total_and_per_source() {
        let limits = Limits::new(5, 2);
        let a: IpAddr = "192.0.2.1".parse().unwrap();
        let ip = |n: u8| IpAddr::from([192, 0, 2, n]);
        let (p1, _p2) = (limits.acquire(a).unwrap(), limits.acquire(a).unwrap());
        assert!(limits.acquire(a).is_none());
        // 閉じると、枠が戻る
        drop(p1);
        let _p3 = limits.acquire(a).unwrap();
        // 全体の上限
        let _others: Vec<Permit> = (10..13).map(|n| limits.acquire(ip(n)).unwrap()).collect();
        assert!(limits.acquire(ip(20)).is_none());
        // 送信元ごとの上限で断ったときに、全体の枠を使ったままにしない
        drop(_others);
        assert!(limits.acquire(a).is_none());
        assert_eq!(limits.total.available_permits(), 3);
    }
}
