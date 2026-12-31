use super::settings::TelemetrySettings;
use crate::BootstrapResult;
use crate::addr::ListenAddr;
use crate::telemetry::log;
use anyhow::Context as _;
use futures_util::future::FutureExt;
use futures_util::{pin_mut, ready};
use hyper_util::rt::TokioIo;
use socket2::{Domain, SockAddr, Socket, Type};
use std::convert::Infallible;
use std::future::{Future, poll_fn};
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::{TcpListener, TcpStream};
#[cfg(unix)]
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::watch;
use tokio::time::{Sleep, sleep};

mod router;

#[cfg(feature = "memory-profiling")]
mod pprof_symbol;

use router::Router;

/// How long to wait before accepting connections again after a failure.
const ACCEPT_BACKOFF: Duration = Duration::from_secs(1);

enum TelemetryStream {
    Tcp(TcpStream),
    #[cfg(unix)]
    Unix(UnixStream),
}

impl AsyncRead for TelemetryStream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            TelemetryStream::Tcp(stream) => Pin::new(stream).poll_read(cx, buf),
            #[cfg(unix)]
            TelemetryStream::Unix(stream) => Pin::new(stream).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for TelemetryStream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<Result<usize, std::io::Error>> {
        match self.get_mut() {
            TelemetryStream::Tcp(stream) => Pin::new(stream).poll_write(cx, buf),
            #[cfg(unix)]
            TelemetryStream::Unix(stream) => Pin::new(stream).poll_write(cx, buf),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), std::io::Error>> {
        match self.get_mut() {
            TelemetryStream::Tcp(stream) => Pin::new(stream).poll_flush(cx),
            #[cfg(unix)]
            TelemetryStream::Unix(stream) => Pin::new(stream).poll_flush(cx),
        }
    }

    fn poll_shutdown(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Result<(), std::io::Error>> {
        match self.get_mut() {
            TelemetryStream::Tcp(stream) => Pin::new(stream).poll_shutdown(cx),
            #[cfg(unix)]
            TelemetryStream::Unix(stream) => Pin::new(stream).poll_shutdown(cx),
        }
    }
}

enum TelemetryListener {
    Tcp(TcpListener),
    #[cfg(unix)]
    Unix(UnixListener),
}

impl TelemetryListener {
    pub(crate) fn local_addr(&self) -> BootstrapResult<ListenAddr> {
        match self {
            TelemetryListener::Tcp(listener) => Ok(listener.local_addr()?.into()),
            #[cfg(unix)]
            TelemetryListener::Unix(listener) => match listener.local_addr()?.as_pathname() {
                Some(path) => Ok(path.to_path_buf().into()),
                None => Err(anyhow::anyhow!("unix socket listener has no pathname")),
            },
        }
    }

    pub(crate) fn poll_accept(
        &mut self,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<TelemetryStream>> {
        match self {
            TelemetryListener::Tcp(listener) => match std::task::ready!(listener.poll_accept(cx)) {
                Ok((conn, _)) => std::task::Poll::Ready(Ok(TelemetryStream::Tcp(conn))),
                Err(e) => std::task::Poll::Ready(Err(e)),
            },
            #[cfg(unix)]
            TelemetryListener::Unix(listener) => {
                match std::task::ready!(listener.poll_accept(cx)) {
                    Ok((conn, _)) => std::task::Poll::Ready(Ok(TelemetryStream::Unix(conn))),
                    Err(e) => std::task::Poll::Ready(Err(e)),
                }
            }
        }
    }
}

pub use router::{
    TelemetryRouteBody, TelemetryRouteHandler, TelemetryRouteHandlerFuture, TelemetryServerRoute,
};

pub(super) struct TelemetryServerFuture {
    listener: TelemetryListener,
    router: Router,
    accept_backoff: Option<Pin<Box<Sleep>>>,
}

impl TelemetryServerFuture {
    pub(super) fn new(
        settings: TelemetrySettings,
        custom_routes: Vec<TelemetryServerRoute>,
    ) -> BootstrapResult<Option<TelemetryServerFuture>> {
        if !settings.server.enabled {
            return Ok(None);
        }

        let settings = Arc::new(settings);

        let router = Router::new(custom_routes, Arc::clone(&settings))
            .context("building telemetry server router")?;

        let listener = match &settings.server.addr {
            ListenAddr::Tcp(addr) => {
                let std_listener = std::net::TcpListener::from(
                    bind_socket(*addr)
                        .with_context(|| format!("binding to TCP socket {addr:?}"))?,
                );
                std_listener.set_nonblocking(true)?;
                let tokio_listener = tokio::net::TcpListener::from_std(std_listener)?;
                TelemetryListener::Tcp(tokio_listener)
            }
            #[cfg(unix)]
            ListenAddr::Unix(path) => {
                // Remove existing socket file if it exists to avoid bind errors
                if path.exists()
                    && let Err(e) = std::fs::remove_file(path)
                {
                    log::warn!("failed to remove existing Unix socket file"; "path" => %path.display(), "error" => e);
                }

                let unix_listener = UnixListener::bind(path)
                    .with_context(|| format!("binding to Unix socket {path:?}"))?;
                TelemetryListener::Unix(unix_listener)
            }
        };

        Ok(Some(TelemetryServerFuture {
            listener,
            router,
            accept_backoff: None,
        }))
    }

    pub(super) fn local_addr(&self) -> BootstrapResult<ListenAddr> {
        self.listener.local_addr()
    }

    /// Accepts the next connection, logging any errors on the way.
    ///
    /// When the process is out of file descriptors, a pending connection stays in the queue and
    /// `accept` fails right away every time. We have to wait before the next attempt then, or we
    /// would use up a CPU core and flood the log until descriptors are available again. Hyper 0.14
    /// and `axum::serve` do the same.
    fn poll_accept(&mut self, cx: &mut Context<'_>) -> Poll<TelemetryStream> {
        loop {
            if let Some(backoff) = &mut self.accept_backoff {
                ready!(backoff.as_mut().poll(cx));
                self.accept_backoff = None;
            }

            match ready!(self.listener.poll_accept(cx)) {
                Ok(conn) => return Poll::Ready(conn),
                Err(e) => {
                    log::warn!("failed to accept connection"; "error" => &e);

                    if !is_connection_error(&e) {
                        self.accept_backoff = Some(Box::pin(sleep(ACCEPT_BACKOFF)));
                    }
                }
            }
        }
    }

    // Adapted from Hyper 0.14 Server stuff and axum::serve::serve.
    pub(super) async fn with_graceful_shutdown(
        mut self,
        shutdown_signal: impl Future<Output = ()> + Send + Sync + 'static,
    ) {
        let (signal_tx, signal_rx) = watch::channel(());
        let signal_tx = Arc::new(signal_tx);
        pin_mut!(shutdown_signal);

        let (close_tx, close_rx) = watch::channel(());

        loop {
            let socket = tokio::select! {
                conn = poll_fn(|cx| self.poll_accept(cx)) => TokioIo::new(conn),
                _ = &mut shutdown_signal => { break },
            };

            let router = self.router.clone();
            let signal_tx = Arc::clone(&signal_tx);
            let close_rx = close_rx.clone();

            tokio::spawn(async move {
                let conn = hyper::server::conn::http1::Builder::new()
                    .serve_connection(socket, router)
                    .with_upgrades();

                let signal_closed = signal_tx.closed().fuse();

                pin_mut!(conn);
                pin_mut!(signal_closed);

                loop {
                    tokio::select! {
                        _ = conn.as_mut() => break,
                        _ = &mut signal_closed => conn.as_mut().graceful_shutdown(),
                    }
                }

                drop(close_rx);
            });
        }

        // Signal shutdown to connection tasks and close listener socket
        drop(self.listener);
        drop(signal_rx);
        drop(close_rx);

        // Wait for connection tasks to exit
        close_tx.closed().await;
    }
}

impl Future for TelemetryServerFuture {
    type Output = Infallible;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context) -> Poll<Self::Output> {
        let this = &mut *self;

        loop {
            let socket = TokioIo::new(ready!(this.poll_accept(cx)));

            let router = this.router.clone();

            tokio::spawn(
                hyper::server::conn::http1::Builder::new()
                    // upgrades needed for websockets
                    .serve_connection(socket, router)
                    .with_upgrades(),
            );
        }
    }
}

/// Returns `true` for errors of a single connection, after which `accept` can be retried at once.
fn is_connection_error(e: &std::io::Error) -> bool {
    use std::io::ErrorKind::*;

    matches!(
        e.kind(),
        ConnectionRefused | ConnectionAborted | ConnectionReset
    )
}

fn bind_socket(addr: SocketAddr) -> BootstrapResult<Socket> {
    let socket = Socket::new(
        if addr.is_ipv4() {
            Domain::IPV4
        } else {
            Domain::IPV6
        },
        Type::STREAM,
        None,
    )?;

    socket.set_reuse_address(true)?;
    #[cfg(unix)]
    socket.set_reuse_port(true)?;
    socket.bind(&SockAddr::from(addr))?;
    socket.listen(1024)?;

    Ok(socket)
}

#[cfg(all(target_os = "linux", feature = "memory-profiling"))]
mod memory_profiling {
    use super::*;
    use crate::Result;
    use crate::telemetry::MemoryProfiler;

    pub(super) fn profiler(settings: Arc<TelemetrySettings>) -> Result<MemoryProfiler> {
        MemoryProfiler::get_or_init_with(&settings.memory_profiler)?.ok_or_else(|| {
            "profiling should be enabled via `_RJEM_MALLOC_CONF=prof:true` env var".into()
        })
    }

    /// Returns the heap profile and its content type, in [pprof] format if `pprof` is `true` and
    /// in jemalloc format otherwise.
    ///
    /// [pprof]: https://github.com/google/pprof
    pub(super) async fn heap_profile(
        pprof: bool,
        settings: Arc<TelemetrySettings>,
    ) -> Result<(&'static str, Vec<u8>)> {
        let profiler = profiler(settings)?;

        if pprof {
            Ok((
                "application/octet-stream",
                profiler.heap_profile_pprof().await?,
            ))
        } else {
            Ok((
                "application/x-gperftools-profile",
                profiler.heap_profile().await?.into_bytes(),
            ))
        }
    }

    pub(super) async fn heap_stats(settings: Arc<TelemetrySettings>) -> Result<String> {
        profiler(settings)?.heap_stats()
    }
}
