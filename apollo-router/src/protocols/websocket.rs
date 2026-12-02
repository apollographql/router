//! Implements WebSocket _client_ protocols for GraphQL subscriptions.

use std::pin::Pin;
use std::task::Poll;
use std::time::Duration;

use futures::Future;
use futures::Sink;
use futures::SinkExt;
use futures::Stream;
use futures::StreamExt;
use futures::future;
use futures::stream::SplitStream;
use http::HeaderValue;
use pin_project_lite::pin_project;
use serde::Deserialize;
use serde::Serialize;
use serde_json_bytes::Value;
use tokio::io::AsyncRead;
use tokio::io::AsyncWrite;
use tokio_stream::wrappers::IntervalStream;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::protocol::CloseFrame;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;

use crate::graphql;

const CONNECTION_ACK_TIMEOUT: Duration = Duration::from_secs(5);

/// The WebSocket subprotocol name for the modern graphql-ws protocol.
/// See [`WebSocketProtocol::GraphqlWs`].
const GRAPHQL_WS_SUBPROTOCOL: &str = "graphql-transport-ws";
/// The WebSocket subprotocol name for the legacy subscriptions-transport-ws protocol.
/// See [`WebSocketProtocol::SubscriptionsTransportWs`].
const SUBSCRIPTIONS_TRANSPORT_WS_SUBPROTOCOL: &str = "graphql-ws";

/// Extension code for the synthetic error emitted when the subgraph closes the WebSocket with a
/// non-normal close code.
pub(crate) const WEBSOCKET_CLOSE_ERROR_CODE: &str = "WEBSOCKET_CLOSE_ERROR";
/// Extension code for the synthetic error emitted when reading from the subgraph WebSocket fails.
pub(crate) const WEBSOCKET_MESSAGE_ERROR_CODE: &str = "WEBSOCKET_MESSAGE_ERROR";
/// Extension code for the synthetic error emitted when a subgraph WebSocket message cannot be
/// deserialized.
pub(crate) const INVALID_WEBSOCKET_SERVER_MESSAGE_FORMAT_CODE: &str =
    "INVALID_WEBSOCKET_SERVER_MESSAGE_FORMAT";

/// True if the response is one of the synthetic transport-error items
/// `convert_websocket_stream` emits for an abnormal close or a read failure, rather than a genuine
/// GraphQL error from the subgraph. Used by [`InnerStream`] to classify a terminal `ServerMessage::Error`
/// as a recoverable [`SubscriptionEvent::Disconnected`] instead of a forwardable payload. Keyed on
/// the shared extension-code constants alone (not on `subscribed`).
fn is_transient_transport_error(resp: &graphql::Response) -> bool {
    resp.errors.iter().any(|e| {
        matches!(
            e.extension_code().as_deref(),
            Some(WEBSOCKET_CLOSE_ERROR_CODE)
                | Some(WEBSOCKET_MESSAGE_ERROR_CODE)
                | Some(INVALID_WEBSOCKET_SERVER_MESSAGE_FORMAT_CODE)
        )
    })
}

/// The outcome of polling a subgraph subscription stream, classified by the WebSocket protocol
/// layer so the reconnect machinery in `call_websocket` can match on intent rather than
/// re-deriving it from a side-channel flag and the extension codes of synthetic errors.
///
/// Stream end (`None`) is always a terminal, non-recoverable end: a protocol-level Complete, a
/// genuine subgraph operation error (already delivered as a `Payload`), or a protocol violation.
/// A recoverable connection drop is signalled in-band by [`SubscriptionEvent::Disconnected`], never
/// by `None`.
pub(crate) enum SubscriptionEvent {
    /// A payload to forward to subscribed clients: subscription data, or a genuine subgraph
    /// operation error (which ends the subscription server-side — `None` follows).
    Payload(graphql::Response),
    /// A transport-level error on a connection that is still readable (currently: a message that
    /// failed to deserialize). The connection stays open, so the consumer keeps reading; whether
    /// the error is surfaced to clients is the consumer's reconnect policy.
    TransientError(graphql::Response),
    /// The subgraph connection dropped (abnormal close, read failure, or an EOF with no
    /// protocol-level Complete). Recoverable by reconnecting; carries the synthetic error to
    /// surface to clients if reconnection is ultimately exhausted. The stream yields `None` after
    /// this.
    Disconnected(graphql::Response),
}

/// A boxed subgraph subscription stream yielding [`SubscriptionEvent`]s, used for the dynamic
/// dispatch the reconnect path needs (the initial connect and each reconnect attempt produce
/// differently-typed concrete streams).
pub(crate) type BoxSubscriptionStream = Pin<Box<dyn Stream<Item = SubscriptionEvent> + Send>>;

#[apollo_configuration::configuration]
#[derive(PartialEq, Eq, Hash, Serialize, Copy)]
pub(crate) enum WebSocketProtocol {
    /// The modern graphql-ws protocol. The subprotocol name is "graphql-transport-ws".
    ///
    /// Spec URL: https://github.com/enisdenjo/graphql-ws/blob/0c0eb499c3a0278c6d9cc799064f22c5d24d2f60/PROTOCOL.md
    #[config(default)]
    GraphqlWs,
    #[serde(rename = "graphql_transport_ws")]
    /// The legacy subscriptions-transport-ws protocol. Confusingly, the subprotocol name is
    /// "graphql-ws".
    ///
    /// https://github.com/apollographql/subscriptions-transport-ws/blob/36f3f6f780acc1a458b768db13fd39c65e5e6518/PROTOCOL.md
    SubscriptionsTransportWs,
}

impl From<WebSocketProtocol> for HeaderValue {
    fn from(value: WebSocketProtocol) -> Self {
        match value {
            WebSocketProtocol::GraphqlWs => HeaderValue::from_static(GRAPHQL_WS_SUBPROTOCOL),
            WebSocketProtocol::SubscriptionsTransportWs => {
                HeaderValue::from_static(SUBSCRIPTIONS_TRANSPORT_WS_SUBPROTOCOL)
            }
        }
    }
}

impl WebSocketProtocol {
    /// Returns a subscription start message appropriate for the active protocol.
    fn subscribe(&self, id: String, payload: graphql::Request) -> ClientMessage {
        match self {
            WebSocketProtocol::GraphqlWs => ClientMessage::Subscribe { id, payload },
            WebSocketProtocol::SubscriptionsTransportWs => ClientMessage::OldStart { id, payload },
        }
    }

    /// Returns a subscription completion message appropriate for the active protocol.
    fn complete(&self, id: String) -> ClientMessage {
        match self {
            WebSocketProtocol::GraphqlWs => ClientMessage::Complete { id },
            WebSocketProtocol::SubscriptionsTransportWs => ClientMessage::OldStop { id },
        }
    }
}

/// WebSocket messages sent from the client.
///
/// Branches prefixed with "Old" are specific to the subscriptions-transport-ws protocol, other
/// branches are either part of the graphql-ws protocol or shared by both protocols.
#[derive(Deserialize, Serialize, Debug)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(crate) enum ClientMessage {
    /// A new connection
    ConnectionInit {
        /// Optional init payload from the client
        payload: Option<serde_json_bytes::Value>,
    },
    /// The start of a Websocket subscription in the graphql-ws protocol
    Subscribe {
        /// Message ID
        id: String,
        /// The GraphQL Request - this can be modified by protocol implementors
        /// to add files uploads.
        payload: graphql::Request,
    },
    /// The start of a Websocket subscription in the subscriptions-transport-ws protocol
    #[serde(rename = "start")]
    OldStart {
        /// Message ID
        id: String,
        /// The GraphQL Request - this can be modified by protocol implementors
        /// to add files uploads.
        payload: graphql::Request,
    },
    /// The end of a Websocket subscription in the graphql-ws protocol
    Complete {
        /// Message ID
        id: String,
    },
    /// The end of a Websocket subscription in the subscriptions-transport-ws protocol
    #[serde(rename = "stop")]
    OldStop {
        /// Message ID
        id: String,
    },
    /// Connection terminated by the client, only used in the subscriptions-transport-ws protocol.
    #[serde(rename = "connection_terminate")]
    OldConnectionTerminate,
    /// Close the websocket connection. This is a router-internal message, not part of the protocol
    CloseWebsocket,
    /// Useful for detecting failed connections, displaying latency metrics or
    /// other types of network probing.
    ///
    /// Reference: <https://github.com/enisdenjo/graphql-ws/blob/0c0eb499c3a0278c6d9cc799064f22c5d24d2f60/PROTOCOL.md#ping>
    Ping {
        /// Additional details about the ping.
        #[serde(skip_serializing_if = "Option::is_none")]
        payload: Option<serde_json_bytes::Value>,
    },
    /// The response to the Ping message.
    ///
    /// Reference: <https://github.com/enisdenjo/graphql-ws/blob/0c0eb499c3a0278c6d9cc799064f22c5d24d2f60/PROTOCOL.md#pong>
    Pong {
        /// Additional details about the pong.
        #[serde(skip_serializing_if = "Option::is_none")]
        payload: Option<serde_json_bytes::Value>,
    },
}

/// WebSocket messages received from the server.
#[derive(Deserialize, Serialize, Debug)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(crate) enum ServerMessage {
    ConnectionAck,
    /// The payload message has type "next" in the graphql-ws protocol, and type "data" in the
    /// subscriptions-transport-ws protocol.
    #[serde(alias = "data")]
    Next {
        id: String,
        payload: graphql::Response,
    },
    #[serde(alias = "connection_error")]
    Error {
        id: Option<String>,
        payload: ServerError,
    },
    Complete {
        id: String,
    },
    #[serde(alias = "ka")]
    KeepAlive,
    /// The response to the Ping message.
    ///
    /// Reference: <https://github.com/enisdenjo/graphql-ws/blob/0c0eb499c3a0278c6d9cc799064f22c5d24d2f60/PROTOCOL.md#pong>
    Pong {
        payload: Option<serde_json::Value>,
    },
    Ping {
        payload: Option<serde_json::Value>,
    },
}

#[derive(Deserialize, Serialize, Debug, Clone)]
#[serde(untagged)]
pub(crate) enum ServerError {
    Error(graphql::Error),
    Errors(Vec<graphql::Error>),
}

impl From<ServerError> for Vec<graphql::Error> {
    fn from(value: ServerError) -> Self {
        match value {
            ServerError::Error(e) => vec![e],
            ServerError::Errors(e) => e,
        }
    }
}

impl ServerMessage {
    fn into_graphql_response(self) -> (Option<graphql::Response>, bool) {
        match self {
            ServerMessage::Next { id: _, mut payload } => {
                payload.subscribed = Some(true);
                (Some(payload), false)
            }
            ServerMessage::Error { id: _, payload } => (
                Some(
                    graphql::Response::unchecked_builder()
                        .errors(payload.into())
                        .subscribed(false)
                        .build(),
                ),
                true,
            ),
            ServerMessage::Complete { .. } => (None, true),
            ServerMessage::ConnectionAck | ServerMessage::Pong { .. } => (None, false),
            ServerMessage::Ping { .. } => (None, false),
            ServerMessage::KeepAlive => (None, false),
        }
    }

    fn id(&self) -> Option<String> {
        match self {
            ServerMessage::ConnectionAck
            | ServerMessage::KeepAlive
            | ServerMessage::Ping { .. }
            | ServerMessage::Pong { .. } => None,
            ServerMessage::Next { id, .. } | ServerMessage::Complete { id } => Some(id.to_string()),
            ServerMessage::Error { id, .. } => id.clone(),
        }
    }
}

pub(crate) struct GraphqlWebSocket<S> {
    stream: S,
    id: String,
    protocol: WebSocketProtocol,
}

impl<S> GraphqlWebSocket<S>
where
    S: Stream<Item = serde_json::Result<ServerMessage>>
        + Sink<ClientMessage>
        + std::marker::Unpin
        + std::marker::Send
        + 'static,
{
    #[expect(
        clippy::result_large_err,
        reason = "in practice the generic Self and error are not significantly different in size"
    )]
    pub(crate) async fn new(
        mut stream: S,
        id: String,
        protocol: WebSocketProtocol,
        connection_params: Option<Value>,
    ) -> Result<Self, graphql::Error> {
        let connection_init_msg = match connection_params {
            Some(connection_params) => ClientMessage::ConnectionInit {
                payload: Some(serde_json_bytes::json!({
                    "connectionParams": connection_params
                })),
            },
            None => ClientMessage::ConnectionInit { payload: None },
        };
        stream.send(connection_init_msg).await.map_err(|_err| {
            graphql::Error::request_error_builder()
                .message("cannot send connection init through websocket connection")
                .extension_code("WEBSOCKET_INIT_ERROR")
                .build()
        })?;

        let first_non_ping_payload = async {
            loop {
                match stream.next().await {
                    Some(Ok(ServerMessage::Ping { .. })) => {
                        // tungstenite will send a pong automatically when it receives a ping,
                        // we just need to call flush - see:
                        // https://docs.rs/tungstenite/latest/tungstenite/protocol/struct.WebSocket.html#method.flush
                        // we don't mind an error here
                        // because it will fall through the error below
                        // if we haven't been able to properly get a ConnectionAck within the `CONNECTION_ACK_TIMEOUT`
                        let _ = stream.flush().await;
                    }
                    other => {
                        return other;
                    }
                }
            }
        };

        let resp = tokio::time::timeout(CONNECTION_ACK_TIMEOUT, first_non_ping_payload)
            .await
            .map_err(|_| {
                graphql::Error::request_error_builder()
                    .message("cannot receive connection ack from websocket connection")
                    .extension_code("WEBSOCKET_ACK_ERROR_TIMEOUT")
                    .build()
            })?;
        if !matches!(resp, Some(Ok(ServerMessage::ConnectionAck))) {
            return Err(graphql::Error::request_error_builder()
                .message(format!("didn't receive the connection ack from websocket connection but instead got: {resp:?}"))
                .extension_code("WEBSOCKET_ACK_ERROR")
                .build());
        }

        Ok(Self {
            stream,
            id,
            protocol,
        })
    }

    #[expect(
        clippy::result_large_err,
        reason = "function is infrequently used, ergonomics more important"
    )]
    pub(crate) async fn into_subscription(
        mut self,
        request: graphql::Request,
        heartbeat_interval: Option<tokio::time::Duration>,
    ) -> Result<SubscriptionStream<S>, graphql::Error> {
        self.stream
            .send(self.protocol.subscribe(self.id.to_string(), request))
            .await
            .map(|_| {
                SubscriptionStream::new(self.stream, self.id, self.protocol, heartbeat_interval)
            })
            .map_err(|_err| {
                graphql::Error::request_error_builder()
                    .message("cannot send to websocket connection")
                    .extension_code("WEBSOCKET_CONNECTION_ERROR")
                    .build()
            })
    }
}

#[derive(thiserror::Error, Debug)]
pub(crate) enum Error {
    #[error("websocket error")]
    WebSocketError(#[from] tokio_tungstenite::tungstenite::Error),
    #[error("deserialization/serialization error")]
    SerdeError(#[from] serde_json::Error),
}

/// Record a subscription event received from the subgraph over the WebSocket. Skips the connection
/// acknowledgement — a handshake artifact, not a subscription event — so that reconnects, which
/// each perform a fresh handshake, don't re-count it. A message that fails to deserialize (`Err`)
/// is still counted, matching the pre-existing per-frame accounting.
fn count_received_subscription_event(parsed: &serde_json::Result<ServerMessage>) {
    if matches!(parsed, Ok(ServerMessage::ConnectionAck)) {
        return;
    }
    u64_counter!(
        "apollo.router.operations.subscriptions.events",
        "Number of subscription events",
        1,
        subscriptions.mode = "passthrough"
    );
}

/// Convert a bidirectional stream of untyped websocket packets to a [Stream] + [Sink] that speaks the
/// GraphQL WebSocket protocol ([`ServerMessage`] and [`ClientMessage`]).
pub(crate) fn convert_websocket_stream<T>(
    stream: WebSocketStream<T>,
    id: String,
) -> impl Stream<Item = serde_json::Result<ServerMessage>> + Sink<ClientMessage, Error = Error>
where
    T: AsyncRead + AsyncWrite + Unpin,
{
    stream
        // Serialize messages being written into the `Sink`
        .with(|client_message: ClientMessage| {
            match client_message {
                ClientMessage::CloseWebsocket => {
                    future::ready(Ok(Message::Close(Some(CloseFrame{
                        code: CloseCode::Normal,
                        reason: Default::default(),
                    }))))
                },
                message => {
                    future::ready(match serde_json::to_string(&message) {
                        Ok(client_message_str) => Ok(Message::text(client_message_str)),
                        Err(err) => Err(Error::SerdeError(err)),
                    })
                },
            }
        })
        // Parse messages received from the `Stream`, counting each application message as a
        // subscription event. Counting happens here (on the parsed text/binary frames) rather than
        // on raw frames so the connection acknowledgement — a handshake artifact re-sent on every
        // reconnect — is not counted as an event (see `count_received_subscription_event`).
        .map(move |msg| match msg {
            Ok(Message::Text(text)) => {
                let parsed = serde_json::from_str(&text);
                count_received_subscription_event(&parsed);
                parsed
            }
            Ok(Message::Binary(bin)) => {
                let parsed = serde_json::from_slice(&bin);
                count_received_subscription_event(&parsed);
                parsed
            }
            Ok(Message::Ping(payload)) => Ok(ServerMessage::Ping {
                payload: serde_json::from_slice(&payload).ok(),
            }),
            Ok(Message::Pong(payload)) => Ok(ServerMessage::Pong {
                payload: serde_json::from_slice(&payload).ok(),
            }),
            Ok(Message::Close(None)) => Ok(ServerMessage::Complete { id: id.to_string() }),
            Ok(Message::Close(Some(CloseFrame{ code, reason }))) => {
                if code == CloseCode::Normal {
                    Ok(ServerMessage::Complete { id: id.to_string() })
                } else {
                    Ok(ServerMessage::Error {
                        id: Some(id.to_string()),
                        payload: ServerError::Error(
                            graphql::Error::request_error_builder()
                                .message(format!("websocket connection has been closed with error code '{code}' and reason '{reason}'"))
                                .extension_code(WEBSOCKET_CLOSE_ERROR_CODE)
                                .build(),
                        ),
                    })
                }
            }
            Ok(Message::Frame(frame)) => serde_json::from_slice(frame.payload()),
            Err(err) => {
                tracing::trace!("cannot consume more message on websocket stream: {err:?}");

                Ok(ServerMessage::Error {
                    id: Some(id.to_string()),
                    payload: ServerError::Error(
                        graphql::Error::request_error_builder()
                            .message("cannot read message from websocket")
                            .extension_code(WEBSOCKET_MESSAGE_ERROR_CODE)
                            .build(),
                    ),
                })
            }
        })
}

pub(crate) struct SubscriptionStream<S> {
    inner_stream: SplitStream<InnerStream<S>>,
    close_signal: Option<tokio::sync::oneshot::Sender<()>>,
}

impl<S> SubscriptionStream<S>
where
    S: Stream<Item = serde_json::Result<ServerMessage>>
        + Sink<ClientMessage>
        + std::marker::Unpin
        + std::marker::Send
        + 'static,
{
    pub(crate) fn new(
        stream: S,
        id: String,
        protocol: WebSocketProtocol,
        heartbeat_interval: Option<tokio::time::Duration>,
    ) -> Self {
        let (mut sink, inner_stream) = InnerStream::new(stream, id, protocol).split();
        let (close_signal, close_sentinel) = tokio::sync::oneshot::channel::<()>();

        tokio::task::spawn(async move {
            if let (WebSocketProtocol::GraphqlWs, Some(duration)) = (protocol, heartbeat_interval) {
                let mut interval =
                    tokio::time::interval_at(tokio::time::Instant::now() + duration, duration);
                interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                // the error type must match the sink
                #[allow(clippy::result_large_err)]
                let mut heartbeat_stream = IntervalStream::new(interval)
                    .map(|_| Ok(ClientMessage::Ping { payload: None }))
                    .take_until(close_sentinel);
                if let Err(err) = sink.send_all(&mut heartbeat_stream).await {
                    tracing::trace!("cannot send heartbeat: {err:?}");
                    if let Some(close_sentinel) = heartbeat_stream.take_future()
                        && let Err(err) = close_sentinel.await
                    {
                        tracing::trace!("cannot shutdown sink: {err:?}");
                    }
                }
            } else if let Err(err) = close_sentinel.await {
                tracing::trace!("cannot shutdown sink: {err:?}");
            };

            // Note: the `subscriptions.events{complete=true}` counter is intentionally NOT
            // emitted here. This task runs once per physical WebSocket connection, and a
            // reconnecting subscription opens several, which would over-count completions. The
            // subgraph forwarding loop emits a single completion event per logical subscription
            // instead (see `call_websocket`).

            if let Err(err) = sink.close().await {
                tracing::trace!("cannot close the websocket stream: {err:?}");
            }
        });

        Self {
            inner_stream,
            close_signal: Some(close_signal),
        }
    }
}

impl<S> Drop for SubscriptionStream<S> {
    fn drop(&mut self) {
        if let Some(close_signal) = self.close_signal.take()
            && let Err(err) = close_signal.send(())
        {
            tracing::trace!("cannot close the websocket stream: {err:?}");
        }
    }
}

impl<S> Stream for SubscriptionStream<S>
where
    S: Stream<Item = serde_json::Result<ServerMessage>> + Sink<ClientMessage> + std::marker::Unpin,
{
    type Item = SubscriptionEvent;

    fn poll_next(
        mut self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> Poll<Option<Self::Item>> {
        self.inner_stream.poll_next_unpin(cx)
    }
}

pin_project! {
    /// A wrapper over a stream + sink speaking a GraphQL websocket protocol that:
    /// - turns internal errors into GraphQL errors
    /// - filters out messages not related to this stream's subscription ID
    /// - handles connection shutdown according to the GraphQL websocket protocols
    struct InnerStream<S> {
        #[pin]
        stream: S,
        id: String,
        protocol: WebSocketProtocol,
        // Booleans for state machine when closing the stream
        completed: bool,
        terminated: bool,
        // When the websocket stream is closed (!= graphql sub protocol)
        closed: bool,
        // Set once the server has ended the subscription with a terminal message (a protocol-level
        // Complete or a genuine operation Error). A subsequent transport EOF is then the expected
        // teardown rather than an unexpected drop, so it ends the stream with `None` instead of a
        // recoverable `Disconnected`.
        server_ended: bool,
        // Set once this stream has yielded its terminal item (a terminal `None` or a
        // `Disconnected`). Guards against polling the underlying stream past its end and against
        // re-emitting a terminal event.
        stream_ended: bool,
    }
}

impl<S> InnerStream<S>
where
    S: Stream<Item = serde_json::Result<ServerMessage>> + Sink<ClientMessage> + std::marker::Unpin,
{
    fn new(stream: S, id: String, protocol: WebSocketProtocol) -> Self {
        Self {
            stream,
            id,
            protocol,
            completed: false,
            terminated: false,
            closed: false,
            server_ended: false,
            stream_ended: false,
        }
    }
}

impl<S> Stream for InnerStream<S>
where
    S: Stream<Item = serde_json::Result<ServerMessage>> + Sink<ClientMessage>,
{
    type Item = SubscriptionEvent;

    fn poll_next(
        mut self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> Poll<Option<Self::Item>> {
        let mut this = self.as_mut().project();

        // Once we've yielded a terminal item, stay ended — and don't poll the underlying stream
        // again (honoring the `Stream` fuse contract for the EOF case).
        if *this.stream_ended {
            return Poll::Ready(None);
        }

        match Pin::new(&mut this.stream).poll_next(cx) {
            Poll::Ready(Some(server_message)) => match server_message {
                Ok(server_message) => {
                    if let Some(id) = &server_message.id()
                        && this.id != id
                    {
                        // A frame for a different subscription is a protocol violation, not a
                        // connection drop: end the stream terminally so the consumer does not
                        // reconnect.
                        tracing::error!(
                            "we should not receive data from other subscriptions, closing the stream"
                        );
                        *this.stream_ended = true;
                        return Poll::Ready(None);
                    }
                    if let ServerMessage::Ping { .. } = server_message {
                        // Send pong asynchronously
                        // XXX(@goto-bus-stop): We have to pull_flush() to ensure this thing
                        // finishes, not sure if we're doing that right now?
                        let _ = Pin::new(
                            &mut Pin::new(&mut this.stream)
                                .send(ClientMessage::Pong { payload: None }),
                        )
                        .poll(cx);
                    }
                    match server_message.into_graphql_response() {
                        (None, true) => {
                            // Protocol-level Complete: a normal, terminal end.
                            *this.stream_ended = true;
                            Poll::Ready(None)
                        }
                        // For ignored messages like ACK, Ping, Pong, etc...
                        (None, false) => self.poll_next(cx),
                        (Some(resp), terminal) => {
                            // `terminal` is true for any `ServerMessage::Error` — but that includes
                            // the *synthetic* transport errors `convert_websocket_stream` emits for
                            // an abnormal close or read failure, which are a recoverable connection
                            // drop rather than a payload to forward.
                            if is_transient_transport_error(&resp) {
                                *this.stream_ended = true;
                                if *this.server_ended {
                                    // The subgraph already ended the subscription with a terminal
                                    // operation error; a following transport close is the expected
                                    // teardown, not a recoverable drop.
                                    Poll::Ready(None)
                                } else {
                                    Poll::Ready(Some(SubscriptionEvent::Disconnected(resp)))
                                }
                            } else {
                                // Subscription data, or a genuine subgraph operation error. A
                                // terminal operation error ends the subscription server-side, so a
                                // later transport close or EOF is the expected teardown, not a drop
                                // to recover from.
                                if terminal {
                                    *this.server_ended = true;
                                }
                                Poll::Ready(Some(SubscriptionEvent::Payload(resp)))
                            }
                        }
                    }
                }
                Err(err) => {
                    // A message we cannot deserialize. The connection itself is still readable, so
                    // this is a transient error on a live stream, not a drop — keep the stream open.
                    Poll::Ready(Some(SubscriptionEvent::TransientError(
                        graphql::Response::request_error_builder()
                            .message(format!(
                                "cannot deserialize websocket server message: {err:?}"
                            ))
                            .extension_code(INVALID_WEBSOCKET_SERVER_MESSAGE_FORMAT_CODE)
                            .build(),
                    )))
                }
            },
            Poll::Ready(None) => {
                *this.stream_ended = true;
                if *this.server_ended {
                    // The subgraph already ended the subscription (Complete or operation error);
                    // the connection closing is the expected teardown.
                    Poll::Ready(None)
                } else {
                    // The connection ended without a protocol-level Complete — an unexpected drop
                    // the reconnect machinery can recover from.
                    Poll::Ready(Some(SubscriptionEvent::Disconnected(
                        graphql::Response::unchecked_builder()
                            .error(
                                graphql::Error::request_error_builder()
                                    .message("websocket connection closed unexpectedly")
                                    .extension_code(WEBSOCKET_CLOSE_ERROR_CODE)
                                    .build(),
                            )
                            .subscribed(false)
                            .build(),
                    )))
                }
            }
            Poll::Pending => Poll::Pending,
        }
    }
}

impl<S> Sink<ClientMessage> for InnerStream<S>
where
    S: Stream<Item = serde_json::Result<ServerMessage>> + Sink<ClientMessage>,
{
    type Error = graphql::Error;

    fn poll_ready(
        self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> Poll<Result<(), Self::Error>> {
        let mut this = self.project();

        match Pin::new(&mut this.stream).poll_ready(cx) {
            Poll::Ready(Ok(_)) => Poll::Ready(Ok(())),
            Poll::Ready(Err(_err)) => Poll::Ready(Err("websocket connection error")),
            Poll::Pending => Poll::Pending,
        }
        .map_err(|err| {
            graphql::Error::request_error_builder()
                .message(format!("cannot establish websocket connection: {err}"))
                .extension_code("WEBSOCKET_CONNECTION_ERROR")
                .build()
        })
    }

    fn start_send(self: Pin<&mut Self>, item: ClientMessage) -> Result<(), Self::Error> {
        let mut this = self.project();

        Pin::new(&mut this.stream).start_send(item).map_err(|_err| {
            graphql::Error::request_error_builder()
                .message("cannot send to websocket connection")
                .extension_code("WEBSOCKET_CONNECTION_ERROR")
                .build()
        })
    }

    fn poll_flush(
        self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> Poll<Result<(), Self::Error>> {
        let mut this = self.project();
        Pin::new(&mut this.stream).poll_flush(cx).map_err(|_err| {
            graphql::Error::request_error_builder()
                .message("cannot flush to websocket connection")
                .extension_code("WEBSOCKET_CONNECTION_ERROR")
                .build()
        })
    }

    fn poll_close(
        self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> Poll<Result<(), Self::Error>> {
        let mut this = self.project();
        if !*this.completed {
            // XXX(@goto-bus-stop): We have to pull_flush() to ensure this thing
            // finishes, not sure if we're doing that right now?
            match Pin::new(
                &mut Pin::new(&mut this.stream).send(this.protocol.complete(this.id.to_string())),
            )
            .poll(cx)
            {
                Poll::Ready(_) => {
                    *this.completed = true;
                }
                Poll::Pending => {
                    return Poll::Pending;
                }
            }
        }
        if let WebSocketProtocol::SubscriptionsTransportWs = this.protocol
            && !*this.terminated
        {
            // XXX(@goto-bus-stop): We have to pull_flush() to ensure this thing
            // finishes, not sure if we're doing that right now?
            match Pin::new(
                &mut Pin::new(&mut this.stream).send(ClientMessage::OldConnectionTerminate),
            )
            .poll(cx)
            {
                Poll::Ready(_) => {
                    *this.terminated = true;
                }
                Poll::Pending => {
                    return Poll::Pending;
                }
            }
        }

        if !*this.closed {
            // instead of just calling poll_close we also send a proper CloseWebsocket event to indicate it's a normal close, not an error
            // XXX(@goto-bus-stop): We have to pull_flush() to ensure this thing
            // finishes, not sure if we're doing that right now?
            match Pin::new(&mut Pin::new(&mut this.stream).send(ClientMessage::CloseWebsocket))
                .poll(cx)
            {
                Poll::Ready(_) => {
                    *this.closed = true;
                }
                Poll::Pending => {
                    return Poll::Pending;
                }
            }
        }

        Pin::new(&mut this.stream).poll_close(cx).map_err(|_err| {
            graphql::Error::request_error_builder()
                .message("cannot close websocket connection")
                .extension_code("WEBSOCKET_CONNECTION_ERROR")
                .build()
        })
    }
}

#[cfg(test)]
mod tests {
    use std::convert::Infallible;
    use std::net::SocketAddr;

    use axum::Router;
    use axum::extract::WebSocketUpgrade;
    use axum::extract::ws::Message as AxumWsMessage;
    use axum::routing::get;
    use bytes::Bytes;
    use futures::FutureExt;
    use http::HeaderValue;
    use tokio_tungstenite::connect_async;
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;
    use uuid::Uuid;

    use super::*;
    use crate::assert_response_eq_ignoring_error_id;
    use crate::graphql::Request;
    use crate::metrics::FutureMetricsExt;

    async fn emulate_correct_websocket_server_new_protocol(
        send_ping: bool,
        heartbeat_interval: Option<tokio::time::Duration>,
        port: Option<u16>,
    ) -> SocketAddr {
        let ws_handler = move |ws: WebSocketUpgrade| async move {
            let res =
                ws.protocols([GRAPHQL_WS_SUBPROTOCOL])
                    .on_upgrade(move |mut socket| async move {
                        let connection_init =
                            socket.recv().await.unwrap().unwrap().into_text().unwrap();
                        let init_msg: ClientMessage =
                            serde_json::from_str(&connection_init).unwrap();
                        if let ClientMessage::ConnectionInit { payload } = init_msg {
                            assert_eq!(
                                payload,
                                Some(serde_json_bytes::json!({"connectionParams": {
                                    "token": "XXX"
                                }}))
                            );
                        } else {
                            panic!("it should be a connection init message");
                        }

                        if send_ping {
                            // It turns out some servers may send Pings before they even ack the connection.
                            socket
                                .send(AxumWsMessage::Ping(Bytes::new()))
                                .await
                                .unwrap();

                            let pong_message = socket.recv().await.unwrap().unwrap();
                            assert_eq!(pong_message, AxumWsMessage::Pong(Bytes::new()));
                        }

                        socket
                            .send(AxumWsMessage::text(
                                serde_json::to_string(&ServerMessage::ConnectionAck).unwrap(),
                            ))
                            .await
                            .unwrap();
                        let new_message =
                            socket.recv().await.unwrap().unwrap().into_text().unwrap();
                        let subscribe_msg: ClientMessage =
                            serde_json::from_str(&new_message).unwrap();
                        assert!(matches!(subscribe_msg, ClientMessage::Subscribe { .. }));
                        #[allow(unused_assignments)]
                        let mut client_id = None;
                        if let ClientMessage::Subscribe { payload, id } = subscribe_msg {
                            client_id = Some(id);
                            assert_eq!(
                                payload,
                                Request::builder()
                                    .query(
                                        "subscription {\n  userWasCreated {\n    username\n  }\n}"
                                    )
                                    .build()
                            );
                        } else {
                            panic!("we should receive a subscribe message");
                        }

                        socket.send(AxumWsMessage::text("coucou")).await.unwrap();

                        if let Some(duration) = heartbeat_interval {
                            tokio::time::pause();
                            assert!(
                                socket.next().now_or_never().is_none(),
                                "It should be no pending messages"
                            );

                            // Use `advance` (deterministic) rather than `sleep` (which can auto-advance
                            // further while we await network I/O below, firing extra heartbeat ticks
                            // and racing the "no pending messages" assertion that follows).
                            tokio::time::advance(duration).await;

                            // Resume real time BEFORE awaiting the network read of the heartbeat ping.
                            // While paused, awaiting I/O can trigger tokio's idle auto-advance, which
                            // would cause the client's heartbeat interval to tick again (every 60s of
                            // virtual time) and produce additional pending messages. Once resumed, the
                            // next interval tick is 60s of real time away, well past the test lifetime.
                            tokio::time::resume();

                            let ping_message = socket.next().await.unwrap().unwrap();
                            assert_eq!(
                                ping_message,
                                AxumWsMessage::text(
                                    serde_json::to_string(&ClientMessage::Ping { payload: None })
                                        .unwrap(),
                                )
                            );

                            assert!(
                                socket.next().now_or_never().is_none(),
                                "It should be no pending messages"
                            );
                        }

                        socket
                            .send(AxumWsMessage::text(
                                serde_json::to_string(&ServerMessage::Next {
                                    id: client_id.clone().unwrap(),
                                    payload: graphql::Response::data_builder()
                                        .data(serde_json_bytes::json!({
                                            "userWasCreated": {
                                                "username": "ada_lovelace",
                                            },
                                        }))
                                        .build(),
                                })
                                .unwrap(),
                            ))
                            .await
                            .unwrap();

                        socket
                            .send(AxumWsMessage::Ping(Bytes::new()))
                            .await
                            .unwrap();

                        let pong_message = socket.next().await.unwrap().unwrap();
                        assert_eq!(pong_message, AxumWsMessage::Pong(Bytes::new()));

                        socket
                            .send(AxumWsMessage::Ping(Bytes::new()))
                            .await
                            .unwrap();

                        let pong_message = socket.next().await.unwrap().unwrap();
                        assert_eq!(pong_message, AxumWsMessage::Pong(Bytes::new()));

                        socket
                            .send(AxumWsMessage::text(
                                serde_json::to_string(&ServerMessage::Complete {
                                    id: client_id.unwrap(),
                                })
                                .unwrap(),
                            ))
                            .await
                            .unwrap();

                        let terminate_sub =
                            socket.recv().await.unwrap().unwrap().into_text().unwrap();
                        let terminate_msg: ClientMessage =
                            serde_json::from_str(&terminate_sub).unwrap();
                        assert!(matches!(
                            terminate_msg,
                            ClientMessage::OldConnectionTerminate
                        ));
                        socket.close().await.unwrap();
                    });

            Ok::<_, Infallible>(res)
        };

        let app = Router::new().route("/ws", get(ws_handler));
        let listener =
            tokio::net::TcpListener::bind(format!("127.0.0.1:{}", port.unwrap_or_default()))
                .await
                .unwrap();
        let server = axum::serve(listener, app);
        let local_addr = server.local_addr().unwrap();
        tokio::spawn(async { server.await.unwrap() });
        local_addr
    }

    async fn emulate_correct_websocket_server_old_protocol(
        send_ping: bool,
        port: Option<u16>,
    ) -> SocketAddr {
        let ws_handler = move |ws: WebSocketUpgrade| async move {
            let res = ws
                .protocols([SUBSCRIPTIONS_TRANSPORT_WS_SUBPROTOCOL])
                .on_upgrade(move |mut socket| async move {
                    let init_connection =
                        socket.recv().await.unwrap().unwrap().into_text().unwrap();
                    let init_msg: ClientMessage = serde_json::from_str(&init_connection).unwrap();
                    assert!(matches!(init_msg, ClientMessage::ConnectionInit { .. }));

                    if send_ping {
                        // It turns out some servers may send Pings before they even ack the connection.
                        socket
                            .send(AxumWsMessage::Ping(Bytes::new()))
                            .await
                            .unwrap();
                        let pong_message = socket.recv().await.unwrap().unwrap();
                        assert_eq!(pong_message, AxumWsMessage::Pong(Bytes::new()));
                    }
                    socket
                        .send(AxumWsMessage::text(
                            serde_json::to_string(&ServerMessage::ConnectionAck).unwrap(),
                        ))
                        .await
                        .unwrap();
                    socket
                        .send(AxumWsMessage::text(
                            serde_json::to_string(&ServerMessage::KeepAlive).unwrap(),
                        ))
                        .await
                        .unwrap();
                    let new_message = socket.recv().await.unwrap().unwrap().into_text().unwrap();
                    let subscribe_msg: ClientMessage = serde_json::from_str(&new_message).unwrap();
                    assert!(matches!(subscribe_msg, ClientMessage::OldStart { .. }));
                    #[allow(unused_assignments)]
                    let mut client_id = None;
                    if let ClientMessage::OldStart { payload, id } = subscribe_msg {
                        client_id = Some(id);
                        assert_eq!(
                            payload,
                            Request::builder()
                                .query("subscription {\n  userWasCreated {\n    username\n  }\n}")
                                .build()
                        );
                    } else {
                        panic!("we should receive a subscribe message");
                    }

                    socket.send(AxumWsMessage::text("coucou")).await.unwrap();

                    socket
                        .send(AxumWsMessage::text(
                            serde_json::to_string(&ServerMessage::Next {
                                id: client_id.clone().unwrap(),
                                payload: graphql::Response::data_builder()
                                    .data(serde_json_bytes::json!({
                                        "userWasCreated": {
                                            "username": "ada_lovelace",
                                        },
                                    }))
                                    .build(),
                            })
                            .unwrap(),
                        ))
                        .await
                        .unwrap();
                    socket
                        .send(AxumWsMessage::text(
                            serde_json::to_string(&ServerMessage::KeepAlive).unwrap(),
                        ))
                        .await
                        .unwrap();

                    let stop_sub = socket.recv().await.unwrap().unwrap().into_text().unwrap();
                    let stop_msg: ClientMessage = serde_json::from_str(&stop_sub).unwrap();
                    assert!(matches!(stop_msg, ClientMessage::OldStop { .. }));

                    let terminate_sub = socket.recv().await.unwrap().unwrap().into_text().unwrap();
                    let terminate_msg: ClientMessage =
                        serde_json::from_str(&terminate_sub).unwrap();
                    assert!(matches!(
                        terminate_msg,
                        ClientMessage::OldConnectionTerminate
                    ));

                    socket.close().await.unwrap();
                });

            Ok::<_, Infallible>(res)
        };

        let app = Router::new().route("/ws", get(ws_handler));
        let listener =
            tokio::net::TcpListener::bind(format!("127.0.0.1:{}", port.unwrap_or_default()))
                .await
                .unwrap();
        let server = axum::serve(listener, app);
        let local_addr = server.local_addr().unwrap();
        tokio::spawn(async { server.await.unwrap() });
        local_addr
    }

    #[tokio::test]
    async fn test_ws_connection_new_proto_with_ping() {
        test_ws_connection_new_proto(true, None, None).await
    }

    #[tokio::test]
    async fn test_ws_connection_new_proto_without_ping() {
        test_ws_connection_new_proto(false, None, None).await
    }

    #[tokio::test]
    async fn test_ws_connection_new_proto_with_heartbeat() {
        test_ws_connection_new_proto(false, Some(tokio::time::Duration::from_secs(60)), None).await
    }

    async fn test_ws_connection_new_proto(
        send_ping: bool,
        heartbeat_interval: Option<tokio::time::Duration>,
        port: Option<u16>,
    ) {
        let socket_addr =
            emulate_correct_websocket_server_new_protocol(send_ping, heartbeat_interval, port)
                .await;
        let url = format!("ws://{socket_addr}/ws");
        let mut request = url.into_client_request().unwrap();
        request.headers_mut().insert(
            http::header::SEC_WEBSOCKET_PROTOCOL,
            HeaderValue::from_static(GRAPHQL_WS_SUBPROTOCOL),
        );
        let (ws_stream, _resp) = connect_async(request).await.unwrap();

        async move {
            let sub_uuid = Uuid::new_v4();
            let gql_socket = GraphqlWebSocket::new(
                convert_websocket_stream(ws_stream, sub_uuid.to_string()),
                sub_uuid.to_string(),
                WebSocketProtocol::GraphqlWs,
                Some(serde_json_bytes::json!({
                    "token": "XXX"
                })),
            )
            .await
            .unwrap();

            let sub = "subscription {\n  userWasCreated {\n    username\n  }\n}";
            let mut gql_read_stream = gql_socket
                .into_subscription(
                    graphql::Request::builder().query(sub).build(),
                    heartbeat_interval,
                )
                .await
                .unwrap();

            // The connection ack is not counted as a subscription event.
            let next_payload = response_of(gql_read_stream.next().await.unwrap());
            assert_response_eq_ignoring_error_id!(
                next_payload,
                graphql::Response::request_error_builder()
                    .message(r#"cannot deserialize websocket server message: Error("expected value", line: 1, column: 1)"#.to_string())
                    .extension_code("INVALID_WEBSOCKET_SERVER_MESSAGE_FORMAT")
                    .build()
            );
            // Counts 1 for the invalid message
            assert_counter!(
                "apollo.router.operations.subscriptions.events",
                1,
                subscriptions.mode = "passthrough"
            );

            let next_payload = response_of(gql_read_stream.next().await.unwrap());
            assert_eq!(
                next_payload,
                graphql::Response::unchecked_builder()
                    .subscribed(true)
                    .data(serde_json_bytes::json!({"userWasCreated": {"username": "ada_lovelace"}}))
                    .build()
            );
            // Increments to 2 for the next message
            assert_counter!(
                "apollo.router.operations.subscriptions.events",
                2,
                subscriptions.mode = "passthrough"
            );

            assert!(
                gql_read_stream.next().now_or_never().is_none(),
                "It should be completed"
            );
        }
        .with_metrics()
        .await;
    }

    #[tokio::test]
    async fn test_ws_connection_new_proto_error_on_init() {
        let ws_handler = move |ws: WebSocketUpgrade| async move {
            let res =
                ws.protocols(["graphql-transport-ws"])
                    .on_upgrade(move |mut socket| async move {
                        let connection_ack =
                            socket.recv().await.unwrap().unwrap().into_text().unwrap();
                        let ack_msg: ClientMessage = serde_json::from_str(&connection_ack).unwrap();
                        if let ClientMessage::ConnectionInit { payload } = ack_msg {
                            assert_eq!(
                                payload,
                                Some(serde_json_bytes::json!({"connectionParams": {
                                    "token": "XXX"
                                }}))
                            );
                        } else {
                            panic!("it should be a connection init message");
                        }

                        socket
                            .send(AxumWsMessage::text(
                                r#"{"type": "connection_error", "payload": {"message": "PAYLOAD_MESSAGE_ERROR"}}"#,
                            ))
                            .await
                            .unwrap();

                        socket.close().await.unwrap();
                    });

            Ok::<_, Infallible>(res)
        };

        let app = Router::new().route("/ws", get(ws_handler));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let server = axum::serve(listener, app);
        let socket_addr = server.local_addr().unwrap();
        tokio::spawn(async { server.await.unwrap() });

        let url = format!("ws://{socket_addr}/ws");
        let mut request = url.into_client_request().unwrap();
        request.headers_mut().insert(
            http::header::SEC_WEBSOCKET_PROTOCOL,
            HeaderValue::from_static("graphql-transport-ws"),
        );
        let (ws_stream, _resp) = connect_async(request).await.unwrap();

        let sub_uuid = Uuid::new_v4();
        let res = GraphqlWebSocket::new(
            convert_websocket_stream(ws_stream, sub_uuid.to_string()),
            sub_uuid.to_string(),
            WebSocketProtocol::GraphqlWs,
            Some(serde_json_bytes::json!({
                "token": "XXX"
            })),
        )
        .await;

        assert!(res.is_err());
        let err = res.err().unwrap();
        println!("err: {err:?}");
        assert!(
            err.message
                .as_str()
                .starts_with("didn't receive the connection ack from websocket connection")
        );
        assert!(
            err.message
                .as_str()
                .contains(r#"Error(Error { message: "PAYLOAD_MESSAGE_ERROR"#)
        );
        assert_eq!(err.extensions.get("code").unwrap(), "WEBSOCKET_ACK_ERROR");
    }

    #[tokio::test]
    async fn test_ws_connection_old_proto_with_ping() {
        test_ws_connection_old_proto(true, None).await
    }

    #[tokio::test]
    async fn test_ws_connection_old_proto_without_ping() {
        test_ws_connection_old_proto(false, None).await
    }

    async fn test_ws_connection_old_proto(send_ping: bool, port: Option<u16>) {
        let socket_addr = emulate_correct_websocket_server_old_protocol(send_ping, port).await;
        let url = format!("ws://{socket_addr}/ws");
        let mut request = url.into_client_request().unwrap();
        request.headers_mut().insert(
            http::header::SEC_WEBSOCKET_PROTOCOL,
            HeaderValue::from_static(SUBSCRIPTIONS_TRANSPORT_WS_SUBPROTOCOL),
        );
        let (ws_stream, _resp) = connect_async(request).await.unwrap();

        async move {
            let sub_uuid = Uuid::new_v4();
            let gql_socket = GraphqlWebSocket::new(
                convert_websocket_stream(ws_stream, sub_uuid.to_string()),
                sub_uuid.to_string(),
                WebSocketProtocol::SubscriptionsTransportWs,
                None,
            )
            .await
            .unwrap();

            let sub = "subscription {\n  userWasCreated {\n    username\n  }\n}";
            let mut gql_read_stream = gql_socket
                .into_subscription(graphql::Request::builder().query(sub).build(), None)
                .await
                .unwrap();

            // The connection ack is not counted as a subscription event.
            let next_payload = response_of(gql_read_stream.next().await.unwrap());
            assert_response_eq_ignoring_error_id!(
                next_payload,
                graphql::Response::request_error_builder()
                    .message(r#"cannot deserialize websocket server message: Error("expected value", line: 1, column: 1)"#.to_string())
                    .extension_code("INVALID_WEBSOCKET_SERVER_MESSAGE_FORMAT")
                    .build()
            );
            // Counts 2 for the keepalive and invalid message
            assert_counter!(
                "apollo.router.operations.subscriptions.events",
                2,
                subscriptions.mode = "passthrough"
            );

            let next_payload = response_of(gql_read_stream.next().await.unwrap());
            assert_eq!(
                next_payload,
                graphql::Response::unchecked_builder()
                    .subscribed(true)
                    .data(serde_json_bytes::json!({"userWasCreated": {"username": "ada_lovelace"}}))
                    .build()
            );
            // Increments to 3 for the next message
            assert_counter!(
                "apollo.router.operations.subscriptions.events",
                3,
                subscriptions.mode = "passthrough"
            );

            assert!(
                gql_read_stream.next().now_or_never().is_none(),
                "It should be completed"
            );
        }
        .with_metrics()
        .await;
    }

    /// Test that WebSocket connections can be established with non-ASCII header values.
    /// This validates the fix for the issue where tungstenite could not serialize
    /// headers containing non-ASCII (UTF-8) characters like "Montréal".
    #[tokio::test]
    async fn test_ws_connection_with_non_ascii_header() {
        let (captured_tx, captured_rx) = tokio::sync::oneshot::channel::<http::HeaderMap>();
        let captured_tx = std::sync::Arc::new(std::sync::Mutex::new(Some(captured_tx)));

        let ws_handler = move |ws: WebSocketUpgrade, headers: axum::http::HeaderMap| {
            let tx = captured_tx.clone();
            async move {
                // Capture the headers from the upgrade request
                if let Some(sender) = tx.lock().unwrap().take() {
                    let _ = sender.send(headers);
                }

                let res = ws.protocols([GRAPHQL_WS_SUBPROTOCOL]).on_upgrade(
                    move |mut socket| async move {
                        let _init = socket.recv().await;

                        socket
                            .send(AxumWsMessage::text(
                                serde_json::to_string(&ServerMessage::ConnectionAck).unwrap(),
                            ))
                            .await
                            .unwrap();

                        socket.close().await.ok();
                    },
                );

                Ok::<_, Infallible>(res)
            }
        };

        let app = Router::new().route("/ws", get(ws_handler));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let server = axum::serve(listener, app);
        let socket_addr = server.local_addr().unwrap();
        tokio::spawn(async { server.await.unwrap() });

        let url = format!("ws://{socket_addr}/ws");
        let mut request = url.into_client_request().unwrap();
        request.headers_mut().insert(
            http::header::SEC_WEBSOCKET_PROTOCOL,
            HeaderValue::from_static(GRAPHQL_WS_SUBPROTOCOL),
        );

        // Add a header with non-ASCII UTF-8 value: "Montréal"
        // The "é" character is encoded as bytes 0xC3 0xA9 in UTF-8
        let non_ascii_value = "Montr\u{00e9}al";
        request.headers_mut().insert(
            http::HeaderName::from_static("x-custom-location"),
            HeaderValue::from_bytes(non_ascii_value.as_bytes())
                .expect("HeaderValue should accept UTF-8 bytes"),
        );

        // This is the critical test: connect_async should succeed with the non-ASCII header.
        // Before the tungstenite fix, this would fail during request serialization.
        let (ws_stream, _resp) = connect_async(request).await.unwrap();

        let sub_uuid = Uuid::new_v4();
        let gql_socket = GraphqlWebSocket::new(
            convert_websocket_stream(ws_stream, sub_uuid.to_string()),
            sub_uuid.to_string(),
            WebSocketProtocol::GraphqlWs,
            None,
        )
        .await
        .unwrap();

        // Verify the connection works
        assert!(gql_socket.id == sub_uuid.to_string());

        // Verify the server received the non-ASCII header correctly
        let headers = captured_rx.await.expect("should receive captured headers");
        let received_value = headers
            .get("x-custom-location")
            .expect("server should have received x-custom-location header");
        assert_eq!(
            received_value.as_bytes(),
            non_ascii_value.as_bytes(),
            "Header value should match the original non-ASCII value 'Montréal'"
        );
    }

    fn transport_error_response(code: &str) -> graphql::Response {
        graphql::Response::unchecked_builder()
            .subscribed(false)
            .error(
                graphql::Error::request_error_builder()
                    .message("transport error")
                    .extension_code(code)
                    .build(),
            )
            .build()
    }

    /// Unwrap the `graphql::Response` carried by any [`SubscriptionEvent`] variant, for assertions
    /// that only care about the payload, not the classification.
    fn response_of(event: SubscriptionEvent) -> graphql::Response {
        match event {
            SubscriptionEvent::Payload(resp)
            | SubscriptionEvent::TransientError(resp)
            | SubscriptionEvent::Disconnected(resp) => resp,
        }
    }

    #[test]
    fn transient_transport_error_matches_close_and_read_errors() {
        assert!(is_transient_transport_error(&transport_error_response(
            WEBSOCKET_CLOSE_ERROR_CODE
        )));
        assert!(is_transient_transport_error(&transport_error_response(
            WEBSOCKET_MESSAGE_ERROR_CODE
        )));
    }

    #[test]
    fn transient_transport_error_matches_deserialize_error_with_subscribed_none() {
        // The deserialize error is built without `subscribed(false)`, so `subscribed` is None.
        // It must still be recognized so it is suppressed during a reconnect window rather than
        // tearing down HTTP-multipart clients (where `subscribed.unwrap_or(false)` is false).
        let parse = graphql::Response::unchecked_builder()
            .error(
                graphql::Error::request_error_builder()
                    .message("cannot deserialize")
                    .extension_code(INVALID_WEBSOCKET_SERVER_MESSAGE_FORMAT_CODE)
                    .build(),
            )
            .build();
        assert_eq!(parse.subscribed, None);
        assert!(is_transient_transport_error(&parse));
    }

    #[test]
    fn transient_transport_error_ignores_data_and_application_errors() {
        let data = graphql::Response::unchecked_builder()
            .subscribed(true)
            .build();
        assert!(!is_transient_transport_error(&data));

        // A genuine subgraph application error (different code) is not a transport error.
        assert!(!is_transient_transport_error(&transport_error_response(
            "SOME_SUBGRAPH_ERROR"
        )));
    }
}
