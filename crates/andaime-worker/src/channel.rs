//! The connection to the controller's worker port, and the messages on it.

use crate::WorkerError;
use crate::config::Address;
use andaime_pki::PkiError;
use andaime_proto::{CONTROL_PATH, ControllerMsg, WorkerMsg};
use futures::{SinkExt, StreamExt};
use std::sync::Arc;
use std::time::Duration;
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const ANSWER_TIMEOUT: Duration = Duration::from_secs(30);
type Tls = tokio_rustls::client::TlsStream<TcpStream>;
pub(crate) type Ws = tokio_tungstenite::WebSocketStream<Tls>;

/// A TLS connection to the controller's worker port.
pub(crate) async fn connect(controller: &str, tls: Arc<rustls::ClientConfig>) -> Result<Tls, WorkerError> {
    let addr = Address::parse(controller)?;
    let authority = addr.authority();
    let connect_err = |source| WorkerError::Connect { addr: authority.clone(), source };
    let tcp = tokio::time::timeout(CONNECT_TIMEOUT, TcpStream::connect((addr.host.as_str(), addr.port)))
        .await
        .map_err(|_| WorkerError::Timeout("connecting to the controller"))?
        .map_err(connect_err)?;
    if let Err(e) = tcp.set_nodelay(true) {
        tracing::debug!(error = %e, "could not set TCP_NODELAY");
    }
    let server_name = andaime_pki::controller_server_name().map_err(PkiError::Tls)?;
    tokio::time::timeout(CONNECT_TIMEOUT, TlsConnector::from(tls).connect(server_name, tcp))
        .await
        .map_err(|_| WorkerError::Timeout("the TLS handshake"))?
        .map_err(connect_err)
}

pub(crate) async fn dial(controller: &str, tls: Arc<rustls::ClientConfig>) -> Result<Ws, WorkerError> {
    let authority = Address::parse(controller)?.authority();
    let tls = connect(controller, tls).await?;
    let max = andaime_proto::MAX_MESSAGE_BYTES;
    let config = WebSocketConfig::default().max_message_size(Some(max)).max_frame_size(Some(max));
    let url = format!("wss://{authority}{CONTROL_PATH}");
    let (ws, _) = tokio_tungstenite::client_async_with_config(url, tls, Some(config)).await.map_err(Box::new)?;
    Ok(ws)
}

pub(crate) async fn send(ws: &mut Ws, msg: &WorkerMsg) -> Result<(), WorkerError> {
    ws.send(Message::text(msg.to_json()?)).await.map_err(|e| Box::new(e).into())
}

/// The next controller message, or `None` when the channel closed.
pub(crate) async fn recv(ws: &mut Ws) -> Result<Option<ControllerMsg>, WorkerError> {
    while let Some(m) = ws.next().await {
        match m.map_err(Box::new)? {
            Message::Text(t) => return Ok(Some(ControllerMsg::from_json(t.as_str())?)),
            Message::Close(_) => return Ok(None),
            Message::Binary(_) | Message::Ping(_) | Message::Pong(_) | Message::Frame(_) => {}
        }
    }
    Ok(None)
}

pub(crate) async fn recv_answer(ws: &mut Ws, what: &'static str) -> Result<ControllerMsg, WorkerError> {
    tokio::time::timeout(ANSWER_TIMEOUT, recv(ws))
        .await
        .map_err(|_| WorkerError::Timeout(what))??
        .ok_or(WorkerError::Unexpected("the channel closed before an answer"))
}
