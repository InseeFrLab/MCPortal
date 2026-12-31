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
use monty_proto::{
    MAX_FRAME_LEN,
    grpc::{BytesCodec, Cause, SESSION_PATH},
};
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
};

/// At shutdown, time left to the connections to flush once every session is over.
const FLUSH_GRACE: Duration = Duration::from_secs(5);

/// Relays sessions until `shutdown` completes, then refuses new ones and lets those in progress
/// finish (within the session timeout). On return after a shutdown, no worker is left.
pub async fn serve(
    listener: TcpListener,
    config: Config,
    shutdown: impl Future<Output = ()>,
) -> Result<(), tonic::transport::Error> {
    let keepalive = config.keepalive;
    let max_sessions = config.max_sessions;
    let relay = Arc::new(Relay {
        permits: Arc::new(Semaphore::new(max_sessions as usize)),
        draining: AtomicBool::new(false),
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
        .serve_with_incoming_shutdown(
            service,
            TcpIncoming::from(listener).with_nodelay(Some(true)),
            signal,
        );
    tokio::pin!(server);

    // Every permit is back once every worker is dead.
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
        let mut grpc = Grpc::new(BytesCodec)
            .max_decoding_message_size(MAX_FRAME_LEN as usize)
            .max_encoding_message_size(MAX_FRAME_LEN as usize);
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
        let session = Session::launch(&self.config.monty_bin, permit).map_err(|error| {
            tracing::error!(%error, "cannot launch the worker");
            refuse(Cause::WorkerUnavailable, "worker unavailable")
        })?;
        let limit = Duration::from_secs(self.config.session_timeout_seconds);
        Ok(Response::new(session.start(inbound, limit)))
    }
}
