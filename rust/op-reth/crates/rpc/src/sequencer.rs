//! Helpers for optimism specific RPC implementations.

use crate::{SequencerClientError, SequencerMetrics};
use alloy_json_rpc::{RpcError, RpcRecv, RpcSend};
use alloy_primitives::{B256, hex};
use alloy_rpc_client::{BuiltInConnectionString, ClientBuilder, RpcClient as Client};
use alloy_rpc_types_eth::erc4337::TransactionConditional;
use alloy_transport::TransportErrorKind;
use alloy_transport_http::{Http, reqwest as alloy_reqwest};
use std::{
    str::FromStr,
    sync::Arc,
    time::{Duration, Instant},
};
use thiserror::Error;
use tracing::warn;

/// Time a sequencer has to answer a request, connection setup included.
const SEQUENCER_REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

/// Sequencer client error
#[derive(Error, Debug)]
pub enum Error {
    /// Invalid header or value provided.
    #[error("Invalid header: {0}")]
    InvalidHeader(String),
    /// Invalid url
    #[error("Invalid sequencer url: {0}")]
    InvalidUrl(String),
    /// Establishing a connection to the sequencer endpoint resulted in an error.
    #[error("Failed to connect to sequencer: {0}")]
    TransportError(
        #[from]
        #[source]
        alloy_transport::TransportError,
    ),
    /// Reqwest failed to init client
    #[error("Failed to init reqwest client for sequencer: {0}")]
    ReqwestError(
        #[from]
        #[source]
        alloy_transport_http::reqwest::Error,
    ),
}

/// A client to interact with a Sequencer
#[derive(Debug, Clone)]
pub struct SequencerClient {
    inner: Arc<SequencerClientInner>,
}

impl SequencerClientInner {
    /// Creates a new instance with the given endpoint and client.
    pub(crate) fn new(sequencer_endpoint: String, client: Client) -> Self {
        let metrics = SequencerMetrics::default();
        Self { sequencer_endpoint, client, metrics }
    }
}

impl SequencerClient {
    /// Creates a new [`SequencerClient`] for the given URL.
    ///
    /// If the URL is a websocket endpoint we connect a websocket instance.
    pub async fn new(sequencer_endpoint: impl Into<String>) -> Result<Self, Error> {
        Self::new_with_headers(sequencer_endpoint, Default::default()).await
    }

    /// Creates a new `SequencerClient` for the given URL with the given headers
    ///
    /// This expects headers in the form: `header=value`
    pub async fn new_with_headers(
        sequencer_endpoint: impl Into<String>,
        headers: Vec<String>,
    ) -> Result<Self, Error> {
        let sequencer_endpoint = sequencer_endpoint.into();
        let endpoint = BuiltInConnectionString::from_str(&sequencer_endpoint)?;
        if let BuiltInConnectionString::Http(url) = endpoint {
            let mut builder = alloy_reqwest::Client::builder()
                // we force use tls to prevent native issues
                .use_rustls_tls();

            if !headers.is_empty() {
                let mut header_map = alloy_reqwest::header::HeaderMap::new();
                for header in headers {
                    if let Some((key, value)) = header.split_once('=') {
                        header_map.insert(
                            key.trim()
                                .parse::<alloy_reqwest::header::HeaderName>()
                                .map_err(|err| Error::InvalidHeader(err.to_string()))?,
                            value
                                .trim()
                                .parse::<alloy_reqwest::header::HeaderValue>()
                                .map_err(|err| Error::InvalidHeader(err.to_string()))?,
                        );
                    }
                }
                builder = builder.default_headers(header_map);
            }

            let client = builder.build()?;
            Self::with_http_client(url, client)
        } else {
            let client = ClientBuilder::default().connect_with(endpoint).await?;
            let inner = SequencerClientInner::new(sequencer_endpoint, client);
            Ok(Self { inner: Arc::new(inner) })
        }
    }

    /// Creates a new [`SequencerClient`] with http transport with the given http client.
    pub fn with_http_client(
        sequencer_endpoint: impl Into<String>,
        client: alloy_reqwest::Client,
    ) -> Result<Self, Error> {
        let sequencer_endpoint: String = sequencer_endpoint.into();
        let url = sequencer_endpoint
            .parse()
            .map_err(|_| Error::InvalidUrl(sequencer_endpoint.clone()))?;

        let http_client = Http::with_client(client, url);
        let is_local = http_client.guess_local();
        let client = ClientBuilder::default().transport(http_client, is_local);

        let inner = SequencerClientInner::new(sequencer_endpoint, client);
        Ok(Self { inner: Arc::new(inner) })
    }

    /// Returns the network of the client
    pub fn endpoint(&self) -> &str {
        &self.inner.sequencer_endpoint
    }

    /// Returns the client
    pub fn client(&self) -> &Client {
        &self.inner.client
    }

    /// Returns a reference to the [`SequencerMetrics`] for tracking client metrics.
    fn metrics(&self) -> &SequencerMetrics {
        &self.inner.metrics
    }

    /// Sends a [`alloy_rpc_client::RpcCall`] request to the sequencer endpoint.
    pub async fn request<Params: RpcSend, Resp: RpcRecv>(
        &self,
        method: &str,
        params: Params,
    ) -> Result<Resp, SequencerClientError> {
        let request = self.client().request::<Params, Resp>(method.to_string(), params);
        let resp = tokio::time::timeout(SEQUENCER_REQUEST_TIMEOUT, request)
            .await
            .map_err(|_| SequencerClientError::Timeout(SEQUENCER_REQUEST_TIMEOUT))
            .and_then(|resp| resp.map_err(|err| SequencerClientError::from(without_url(err))))
            .inspect_err(|err| {
                warn!(
                    target: "rpc::sequencer",
                    %err,
                    "HTTP request to sequencer failed",
                );
            })?;
        Ok(resp)
    }

    /// Forwards a transaction to the sequencer endpoint.
    pub async fn forward_raw_transaction(&self, tx: &[u8]) -> Result<B256, SequencerClientError> {
        let start = Instant::now();
        let rlp_hex = hex::encode_prefixed(tx);
        let tx_hash =
            self.request("eth_sendRawTransaction", (rlp_hex,)).await.inspect_err(|err| {
                warn!(
                    target: "rpc::eth",
                    %err,
                    "Failed to forward transaction to sequencer",
                );
            })?;
        self.metrics().record_forward_latency(start.elapsed());
        Ok(tx_hash)
    }

    /// Forwards a transaction conditional to the sequencer endpoint.
    pub async fn forward_raw_transaction_conditional(
        &self,
        tx: &[u8],
        condition: TransactionConditional,
    ) -> Result<B256, SequencerClientError> {
        let start = Instant::now();
        let rlp_hex = hex::encode_prefixed(tx);
        let tx_hash = self
            .request("eth_sendRawTransactionConditional", (rlp_hex, condition))
            .await
            .inspect_err(|err| {
                warn!(
                    target: "rpc::eth",
                    %err,
                    "Failed to forward transaction conditional for sequencer",
                );
            })?;
        self.metrics().record_forward_latency(start.elapsed());
        Ok(tx_hash)
    }
}

/// Strips the endpoint url from an error raised by the http transport.
fn without_url(err: RpcError<TransportErrorKind>) -> RpcError<TransportErrorKind> {
    match err {
        RpcError::Transport(TransportErrorKind::Custom(err)) => {
            match err.downcast::<alloy_reqwest::Error>() {
                Ok(err) => TransportErrorKind::custom(err.without_url()),
                Err(err) => RpcError::Transport(TransportErrorKind::Custom(err)),
            }
        }
        err => err,
    }
}

#[derive(Debug)]
struct SequencerClientInner {
    /// The endpoint of the sequencer
    sequencer_endpoint: String,
    /// The client
    client: Client,
    // Metrics for tracking sequencer forwarding
    metrics: SequencerMetrics,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::OpEthApiError;
    use alloy_primitives::U64;
    use jsonrpsee_types::error::{ErrorObject, INTERNAL_ERROR_CODE};
    use std::{
        io::{Read, Write},
        net::TcpListener,
    };

    #[tokio::test]
    async fn test_http_body_str() {
        let client = SequencerClient::new("http://localhost:8545").await.unwrap();

        let request = client
            .client()
            .make_request("eth_getBlockByNumber", (U64::from(10),))
            .serialize()
            .unwrap()
            .take_request();
        let body = request.get();

        assert_eq!(
            body,
            r#"{"method":"eth_getBlockByNumber","params":["0xa"],"id":0,"jsonrpc":"2.0"}"#
        );

        let condition = TransactionConditional::default();

        let request = client
            .client()
            .make_request(
                "eth_sendRawTransactionConditional",
                (format!("0x{}", hex::encode("abcd")), condition),
            )
            .serialize()
            .unwrap()
            .take_request();
        let body = request.get();

        assert_eq!(
            body,
            r#"{"method":"eth_sendRawTransactionConditional","params":["0x61626364",{"knownAccounts":{}}],"id":1,"jsonrpc":"2.0"}"#
        );
    }

    #[tokio::test(start_paused = true)]
    async fn test_request_times_out_on_unresponsive_sequencer() {
        // The kernel completes the handshake for a bound listener, but nothing ever reads the
        // request or replies.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let client = SequencerClient::new(url).await.unwrap();

        let result = tokio::time::timeout(
            SEQUENCER_REQUEST_TIMEOUT * 2,
            client.forward_raw_transaction(&[0x01]),
        )
        .await
        .expect("forwarding to an unresponsive sequencer must not hang");

        assert!(matches!(result, Err(SequencerClientError::Timeout(_))), "{result:?}");
    }

    #[tokio::test]
    async fn test_forward_error_without_url() {
        let client = SequencerClient::new("http://127.0.0.1:1/api-key/FOO123").await.unwrap();

        let err = client.forward_raw_transaction(&[0x01]).await.unwrap_err();
        let err = ErrorObject::from(OpEthApiError::from(err));
        assert_eq!(err.code(), INTERNAL_ERROR_CODE);
        assert_eq!(err.message(), "error sending request");

        let err = client
            .forward_raw_transaction_conditional(&[0x01], TransactionConditional::default())
            .await
            .unwrap_err();
        let err = ErrorObject::from(OpEthApiError::from(err));
        assert_eq!(err.code(), INTERNAL_ERROR_CODE);
        assert!(!err.message().contains("FOO123"), "{}", err.message());
        assert!(!err.message().contains("127.0.0.1"), "{}", err.message());
    }

    fn serve(status: &'static str, body: &'static str) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            for mut stream in listener.incoming().flatten() {
                let mut buf = [0u8; 8192];
                let _ = stream.read(&mut buf);
                let _ = write!(
                    stream,
                    "HTTP/1.1 {status}\r\ncontent-type: text/plain\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len(),
                );
            }
        });
        format!("http://{addr}/api-key/FOO123")
    }

    async fn forward_error(status: &'static str, body: &'static str) -> ErrorObject<'static> {
        let client = SequencerClient::new(serve(status, body)).await.unwrap();
        let err = client.forward_raw_transaction(&[0x01]).await.unwrap_err();
        ErrorObject::from(OpEthApiError::from(err))
    }

    #[tokio::test]
    async fn test_forward_http_error_without_body() {
        let err = forward_error("404 Not Found", "Cannot POST /api-key/FOO123").await;
        assert_eq!(err.code(), INTERNAL_ERROR_CODE);
        assert_eq!(err.message(), "sequencer returned HTTP status 404");

        let err = forward_error(
            "502 Bad Gateway",
            "<html>upstream http://127.0.0.1:1/api-key/FOO123 failed</html>",
        )
        .await;
        assert_eq!(err.code(), INTERNAL_ERROR_CODE);
        assert_eq!(err.message(), "sequencer returned HTTP status 502");
    }

    #[tokio::test]
    async fn test_forward_deser_error_without_body() {
        let err = forward_error("200 OK", "not json for /api-key/FOO123").await;
        assert_eq!(err.code(), INTERNAL_ERROR_CODE);
        assert!(err.message().starts_with("deserialization error"), "{}", err.message());
        assert!(!err.message().contains("FOO123"), "{}", err.message());
    }

    #[tokio::test]
    async fn test_forward_error_resp() {
        let body = r#"{"jsonrpc":"2.0","id":0,"error":{"code":-32000,"message":"nonce too low"}}"#;
        for status in ["200 OK", "400 Bad Request"] {
            let err = forward_error(status, body).await;
            assert_eq!(err.code(), -32000);
            assert_eq!(err.message(), "nonce too low");
        }
    }

    #[tokio::test]
    #[ignore = "Start if WS is reachable at ws://localhost:8546"]
    async fn test_ws_body_str() {
        let client = SequencerClient::new("ws://localhost:8546").await.unwrap();

        let request = client
            .client()
            .make_request("eth_getBlockByNumber", (U64::from(10),))
            .serialize()
            .unwrap()
            .take_request();
        let body = request.get();

        assert_eq!(
            body,
            r#"{"method":"eth_getBlockByNumber","params":["0xa"],"id":0,"jsonrpc":"2.0"}"#
        );

        let condition = TransactionConditional::default();

        let request = client
            .client()
            .make_request(
                "eth_sendRawTransactionConditional",
                (format!("0x{}", hex::encode("abcd")), condition),
            )
            .serialize()
            .unwrap()
            .take_request();
        let body = request.get();

        assert_eq!(
            body,
            r#"{"method":"eth_sendRawTransactionConditional","params":["0x61626364",{"knownAccounts":{}}],"id":1,"jsonrpc":"2.0"}"#
        );
    }
}
