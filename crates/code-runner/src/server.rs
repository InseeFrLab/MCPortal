//! gRPC server: admission of the sessions and graceful shutdown.
//!
//! A session needs a permit, taken without waiting: past `max_sessions` a stream is refused at
//! once, because the gateway answers the LLM better than a queue would. The permit then belongs
//! to the [`Session`], which gives it back once its worker is dead.

use std::{
    convert::Infallible,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use bytes::Bytes;
use monty_proto::grpc::{BytesCodec, Cause, SESSION_PATH};
use tokio::{
    net::TcpListener,
    sync::{Semaphore, oneshot},
    time::timeout,
};
use tokio_stream::wrappers::ReceiverStream;
use tonic::{
    Request, Response, Status, Streaming,
    body::Body,
    server::Grpc,
    transport::{Server, server::TcpIncoming},
};
use tower::service_fn;

use crate::{
    config::Config,
    session::{self, Session},
    sweep::Workers,
};

/// At shutdown, time left to the connections to flush once every session is over.
const FLUSH_GRACE: Duration = Duration::from_secs(5);

/// Relays sessions until `shutdown` completes, then refuses new ones and lets those in progress
/// finish. It returns at most a session timeout, an end of session (7.5 s) and [`FLUSH_GRACE`]
/// after `shutdown`. Every worker is then dead, and what it started too if [`Config::sweep`] is on,
/// within the limits described in [`crate::session`] and [`crate::sweep`].
pub async fn serve(
    listener: TcpListener,
    config: Config,
    shutdown: impl Future<Output = ()>,
) -> Result<(), tonic::transport::Error> {
    let keepalive = config.keepalive;
    let max_sessions = config.max_sessions;
    let session_timeout = Duration::from_secs(config.session_timeout_seconds);
    let connection_grace = config.connection_grace;
    let relay = Arc::new(Relay {
        permits: Arc::new(Semaphore::new(max_sessions as usize)),
        draining: AtomicBool::new(false),
        workers: Arc::new(Workers::new(config.sweep)),
        config,
    });

    let (drain, draining) = oneshot::channel();
    let signal = {
        let relay = relay.clone();
        async move {
            shutdown.await;
            relay.draining.store(true, Ordering::SeqCst);
            tracing::info!("draining: new sessions refused");
            let _ = drain.send(());
        }
    };
    let service = {
        let relay = relay.clone();
        service_fn(move |request| relay.clone().handle(request))
    };
    let server = Server::builder()
        // Without pings, a gateway pod that vanishes keeps its worker until the session timeout.
        .http2_keepalive_interval(Some(keepalive))
        .http2_keepalive_timeout(Some(keepalive))
        // A client that answers the pings but no longer reads would keep the last messages of its
        // session in memory for ever. With both values set, tonic (0.14) sends no GOAWAY after the
        // age: it only cuts the connection after age + grace, whatever is in progress. So the sum
        // is what counts, from the opening of the connection. It leaves a full session timeout to
        // a session opened, killed and flushed within the grace. Clients open one connection per
        // execution and their session at once, so none comes close to it.
        .max_connection_age(session_timeout)
        .max_connection_age_grace(connection_grace)
        // The default is unlimited. One connection can hold every session, plus the stream that is
        // refused: without that one, a client would wait instead of receiving `Cause::Capacity`.
        .max_concurrent_streams(max_sessions.saturating_add(1))
        .serve_with_incoming_shutdown(
            service,
            TcpIncoming::from(listener).with_nodelay(Some(true)),
            signal,
        );
    tokio::pin!(server);

    // Every permit is back once every session has ended, its sweep included.
    let sessions_over = async {
        let _ = draining.await;
        let _ = relay.permits.acquire_many(max_sessions).await;
    };
    tokio::pin!(sessions_over);

    tokio::select! {
        // The connections are closed; the last workers may still be dying.
        result = &mut server => {
            result?;
            sessions_over.await;
        }
        // The last statuses may still be on their way. A client that stopped reading must not
        // hold the shutdown.
        () = &mut sessions_over => match timeout(FLUSH_GRACE, &mut server).await {
            Ok(result) => result?,
            Err(_) => tracing::warn!("connections still open, closing them"),
        },
    }
    Ok(())
}

/// What the streams share.
struct Relay {
    permits: Arc<Semaphore>,
    draining: AtomicBool,
    workers: Arc<Workers>,
    config: Config,
}

impl Relay {
    /// Routes an HTTP request: the session RPC is the only one.
    async fn handle(
        self: Arc<Self>,
        request: http::Request<Body>,
    ) -> Result<http::Response<Body>, Infallible> {
        if request.uri().path() != SESSION_PATH {
            return Ok(Status::unimplemented("unknown method").into_http());
        }
        // tonic checks the announced length of a message before allocating for it.
        let max_len = self.config.max_message_len() as usize;
        let mut grpc = Grpc::new(BytesCodec)
            .max_decoding_message_size(max_len)
            .max_encoding_message_size(max_len);
        let open = service_fn(move |request: Request<Streaming<Bytes>>| {
            std::future::ready(self.open(request.into_inner()))
        });
        Ok(grpc.streaming(open, request).await)
    }

    /// Admits a stream and starts its session, or refuses it.
    fn open(
        &self,
        inbound: Streaming<Bytes>,
    ) -> Result<Response<ReceiverStream<Result<Bytes, Status>>>, Status> {
        let refuse = |cause: Cause, message: &str| {
            session::log(cause.as_str(), Duration::ZERO, None);
            cause.status(message)
        };
        let permit = self.permits.clone().try_acquire_owned();
        // Checked after the permit: a shutdown that starts later waits for this permit.
        if self.draining.load(Ordering::SeqCst) {
            return Err(refuse(Cause::ServerShutdown, "runner shutting down"));
        }
        let permit = permit.map_err(|_| refuse(Cause::Capacity, "runner at capacity"))?;
        let workers = self.workers.clone();
        let session =
            Session::launch(&self.config.monty_bin, workers, permit).map_err(|error| {
                tracing::error!(%error, "cannot launch the worker");
                // Leftover processes may have used up the pids, and no session may be there to
                // sweep them when it ends.
                self.workers.sweep_in_background();
                refuse(Cause::WorkerUnavailable, "worker unavailable")
            })?;
        let limit = Duration::from_secs(self.config.session_timeout_seconds);
        let max_len = self.config.max_message_len();
        Ok(Response::new(session.start(inbound, limit, max_len)))
    }
}
