//! 发送受限制的平台请求，向宿主返回脱敏结果。固定地址的平台只走 HTTPS；GitLab 的地址由用户配置，
//! 只有回环地址可以用 HTTP。

use std::future::Future;
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anycon_protocol::integration::IntegrationPluginSendResult as Outcome;
use http::{header, HeaderMap, HeaderValue, Method, Request, StatusCode, Uri};
use http_body_util::{BodyExt, Full, Limited};
use hyper::body::Bytes;
use hyper_rustls::{HttpsConnector, HttpsConnectorBuilder};
use hyper_util::{
    client::legacy::{
        connect::{Connect, HttpConnector},
        Client,
    },
    rt::TokioExecutor,
};
use serde_json::Value;
use tower_service::Service;

/// DNS、TCP 和 TLS 合计的时限。要短于整次请求的时限，连不上才能和发出后失联分开。
const CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
/// GitLab 读取的连接时限。内网 DNS 第一台服务器不通时，换到第二台要 5 秒。
const GITLAB_READ_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// GitLab 读接口的总时限和正文上限。一页 100 条评论可能很长。
const GITLAB_READ: (Duration, usize) = (Duration::from_secs(15), 32 * 1024 * 1024);
/// GitLab 发评论的总时限和响应上限。宿主给一次投递 10 秒。
const GITLAB_SEND: (Duration, usize) = (Duration::from_secs(8), 128 * 1024);

type BoxError = Box<dyn std::error::Error + Send + Sync>;

/// 给建立连接的整个过程加时限。超时作为连接器错误返回，客户端将其归为连接阶段失败。
#[derive(Clone)]
pub(crate) struct Bounded<C>(C, Duration);

impl<C> Service<Uri> for Bounded<C>
where
    C: Service<Uri>,
    C::Future: Send + 'static,
    C::Error: Into<BoxError>,
    C::Response: Send + 'static,
{
    type Response = C::Response;
    type Error = BoxError;
    type Future = Pin<Box<dyn Future<Output = Result<C::Response, BoxError>> + Send>>;

    fn poll_ready(&mut self, context: &mut Context<'_>) -> Poll<Result<(), BoxError>> {
        self.0.poll_ready(context).map_err(Into::into)
    }

    fn call(&mut self, destination: Uri) -> Self::Future {
        let limit = self.1;
        let connecting = self.0.call(destination);
        Box::pin(async move { tokio::time::timeout(limit, connecting).await?.map_err(Into::into) })
    }
}

fn client<C>(connector: C, connect_timeout: Duration) -> Client<Bounded<C>, Full<Bytes>>
where
    Bounded<C>: Connect + Clone + Send + Sync + 'static,
{
    // 不使用代理环境，也不自动重试 POST 或跟随重定向。不复用空闲连接：
    // 电脑休眠后旧连接已经失效，拿它发信只能得到不确定的结果。
    Client::builder(TokioExecutor::new())
        .retry_canceled_requests(false)
        .pool_max_idle_per_host(0)
        .build(Bounded(connector, connect_timeout))
}

#[derive(Debug)]
pub(crate) enum TransportError {
    /// 连接没有建立，请求一个字节都没有发出。
    Connect,
    Other,
}

pub(crate) struct Api<C = HttpsConnector<HttpConnector>> {
    client: Client<Bounded<C>, Full<Bytes>>,
    /// GitLab 的读和发。连接器接受 `http://`，`gitlab` 只对回环地址放行。
    gitlab_read: Client<Bounded<C>, Full<Bytes>>,
    gitlab_send: Client<Bounded<C>, Full<Bytes>>,
    #[cfg(test)]
    fake: Option<FakeApi>,
}

/// 没有解析过的响应，由调用方按自己的结构反序列化。
pub(crate) struct RawResponse {
    pub(crate) status: StatusCode,
    pub(crate) headers: HeaderMap,
    pub(crate) body: Bytes,
}

pub(crate) fn is_loopback(host: &str) -> bool {
    matches!(host, "127.0.0.1" | "[::1]" | "localhost")
}

pub(crate) struct Response {
    pub(crate) status: StatusCode,
    pub(crate) headers: HeaderMap,
    pub(crate) data: Value,
}

impl Api {
    pub(crate) fn new() -> Self {
        let tls = || {
            #[allow(deprecated)]
            let provider = std::sync::Arc::new(rustls::crypto::ring::default_provider());
            HttpsConnectorBuilder::new()
                .with_provider_and_webpki_roots(provider)
                .expect("the ring provider supports the enabled TLS versions")
        };
        let gitlab = || tls().https_or_http().enable_http1().build();
        Self {
            client: client(tls().https_only().enable_http1().build(), CONNECT_TIMEOUT),
            gitlab_read: client(gitlab(), GITLAB_READ_CONNECT_TIMEOUT),
            gitlab_send: client(gitlab(), CONNECT_TIMEOUT),
            #[cfg(test)]
            fake: None,
        }
    }

    pub(crate) async fn request(
        &self,
        host: &'static str,
        path: &str,
        authorization: Option<&str>,
        data: Option<Value>,
        side_effect: bool,
    ) -> Result<Response, Outcome> {
        let method = if data.is_some() { Method::POST } else { Method::GET };
        let mut request = Request::builder()
            .method(method)
            .uri(format!("https://{host}{path}"))
            .header(header::USER_AGENT, "anycon-plugins");
        if host == "api.github.com" {
            request = request
                .header(header::ACCEPT, "application/vnd.github+json")
                .header("x-github-api-version", "2022-11-28");
        } else {
            request = request.header(header::ACCEPT, "application/json");
        }
        if let Some(token) = authorization {
            request = request.header(header::AUTHORIZATION, format!("Bearer {token}"));
        }
        let bytes = match data {
            Some(data) => {
                request = request.header(header::CONTENT_TYPE, "application/json");
                serde_json::to_vec(&data).map_err(|_| Outcome::Failed)?
            }
            None => Vec::new(),
        };
        let request = request.body(Full::new(Bytes::from(bytes))).map_err(|_| Outcome::Failed)?;
        self.execute(host, request, side_effect).await
    }
}

impl<C> Api<C>
where
    Bounded<C>: Connect + Clone + Send + Sync + 'static,
{
    async fn execute(&self, host: &str, request: Request<Full<Bytes>>, side_effect: bool) -> Result<Response, Outcome> {
        let network_failure = || {
            if side_effect {
                Outcome::Uncertain
            } else {
                Outcome::Retry { retry_after_ms: Some(5000) }
            }
        };
        // 即使一次投递先取平台令牌，两次调用也在宿主的总时限内完成。
        let response = tokio::time::timeout(Duration::from_secs(4), self.transport(request))
            .await
            .map_err(|_| network_failure())?
            .map_err(|error| match error {
                TransportError::Connect => Outcome::Retry { retry_after_ms: Some(5000) },
                TransportError::Other => network_failure(),
            })?;
        if response.status.is_success() {
            return Ok(response);
        }
        let retry_seconds = response
            .headers
            .get(header::RETRY_AFTER)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.parse::<u64>().ok())
            .or_else(|| response.data.pointer("/parameters/retry_after").and_then(Value::as_u64))
            .or_else(|| (host == "api.github.com").then(|| github_rate_limit(&response.headers)).flatten());
        match response.status {
            StatusCode::TOO_MANY_REQUESTS => Err(retry_after(retry_seconds)),
            StatusCode::FORBIDDEN if retry_seconds.is_some() => Err(retry_after(retry_seconds)),
            // GitHub 的发评论请求遇到锁定的 Issue 或归档仓库也返回 403，只让这一条失败。
            StatusCode::FORBIDDEN if host == "api.github.com" && side_effect => {
                let secondary = response.data["message"]
                    .as_str()
                    .is_some_and(|message| message.to_ascii_lowercase().contains("secondary rate limit"));
                Err(if secondary { retry_after(Some(60)) } else { Outcome::Failed })
            }
            StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => Err(Outcome::Unauthorized),
            // 飞书在 HTTP 400 返回应用权限、目标范围以及限流等具体错误。
            StatusCode::BAD_REQUEST
                if host == "open.feishu.cn" && response.data["code"].as_i64().is_some_and(|code| code != 0) =>
            {
                Ok(response)
            }
            status if status.is_server_error() => Err(network_failure()),
            _ => Err(Outcome::Failed),
        }
    }

    async fn transport(&self, request: Request<Full<Bytes>>) -> Result<Response, TransportError> {
        #[cfg(test)]
        if let Some(fake) = &self.fake {
            return fake.respond(request).await.map_err(|()| TransportError::Other);
        }
        let response = exchange(&self.client, request, 128 * 1024).await?;
        let data = serde_json::from_slice(&response.body).unwrap_or(Value::Null);
        Ok(Response { status: response.status, headers: response.headers, data })
    }

    /// 向 GitLab 发一次请求：有正文是 POST，没有是 GET。状态码不在这里判断。
    pub(crate) async fn gitlab(
        &self,
        url: &str,
        token: &str,
        body: Option<Vec<u8>>,
    ) -> Result<RawResponse, TransportError> {
        // 这两步失败时一个字节都没发出。
        let uri: Uri = url.parse().map_err(|_| TransportError::Connect)?;
        let mut token = HeaderValue::from_str(token).map_err(|_| TransportError::Connect)?;
        token.set_sensitive(true);
        let loopback_http = uri.scheme_str() == Some("http") && uri.host().is_some_and(is_loopback);
        if uri.scheme_str() != Some("https") && !loopback_http {
            return Err(TransportError::Connect);
        }
        let (method, client, (limit, size)) = if body.is_some() {
            (Method::POST, &self.gitlab_send, GITLAB_SEND)
        } else {
            (Method::GET, &self.gitlab_read, GITLAB_READ)
        };
        let mut request = Request::builder()
            .method(method)
            .uri(uri)
            .header(header::USER_AGENT, "anycon-plugins")
            .header(header::ACCEPT, "application/json")
            .header("private-token", token);
        if body.is_some() {
            request = request.header(header::CONTENT_TYPE, "application/json");
        }
        let request =
            request.body(Full::new(Bytes::from(body.unwrap_or_default()))).map_err(|_| TransportError::Connect)?;
        tokio::time::timeout(limit, async {
            #[cfg(test)]
            if let Some(fake) = &self.fake {
                return fake.respond_raw(request).await;
            }
            exchange(client, request, size).await
        })
        .await
        .map_err(|_| TransportError::Other)?
    }
}

async fn exchange<C>(
    client: &Client<Bounded<C>, Full<Bytes>>,
    request: Request<Full<Bytes>>,
    limit: usize,
) -> Result<RawResponse, TransportError>
where
    Bounded<C>: Connect + Clone + Send + Sync + 'static,
{
    let response = client.request(request).await.map_err(|error| {
        if error.is_connect() {
            TransportError::Connect
        } else {
            TransportError::Other
        }
    })?;
    let (parts, body) = response.into_parts();
    let body = Limited::new(body, limit).collect().await.map_err(|_| TransportError::Other)?.to_bytes();
    Ok(RawResponse { status: parts.status, headers: parts.headers, body })
}

fn github_rate_limit(headers: &HeaderMap) -> Option<u64> {
    if headers.get("x-ratelimit-remaining")? != "0" {
        return None;
    }
    let reset = headers.get("x-ratelimit-reset")?.to_str().ok()?.parse::<u64>().ok()?;
    let now = SystemTime::now().duration_since(UNIX_EPOCH).ok()?.as_secs();
    Some(reset.saturating_sub(now))
}

pub(crate) fn retry_after(seconds: Option<u64>) -> Outcome {
    Outcome::Retry { retry_after_ms: Some(seconds.unwrap_or(5).max(1).saturating_mul(1000)) }
}

pub(crate) fn sent(id: impl Into<String>) -> Outcome {
    Outcome::Sent { external_id: Some(id.into()) }
}

#[cfg(test)]
pub(crate) use fake::{FakeResponse, RecordedRequests};

#[cfg(test)]
use fake::FakeApi;

#[cfg(test)]
mod fake {
    use std::{
        collections::VecDeque,
        sync::{Arc, Mutex},
    };

    use super::*;

    pub(crate) type RecordedRequests = Arc<Mutex<Vec<RecordedRequest>>>;

    pub(crate) struct RecordedRequest {
        pub(crate) method: Method,
        pub(crate) uri: http::Uri,
        pub(crate) headers: HeaderMap,
        pub(crate) data: Value,
    }

    pub(crate) enum FakeResponse {
        Reply(Response),
        Timeout,
        /// 连上之后连接中断。
        Dropped,
        /// 原始响应，`delay` 之后返回。
        Raw {
            status: StatusCode,
            headers: HeaderMap,
            body: Vec<u8>,
            delay: Duration,
        },
        /// 连接没有建立。
        Refused,
    }

    impl FakeResponse {
        pub(crate) fn json(status: StatusCode, data: Value) -> Self {
            Self::Reply(Response { status, headers: HeaderMap::new(), data })
        }
    }

    pub(super) struct FakeApi {
        pub(super) requests: RecordedRequests,
        pub(super) responses: Mutex<VecDeque<FakeResponse>>,
    }

    impl FakeApi {
        async fn next(&self, request: Request<Full<Bytes>>) -> FakeResponse {
            let (parts, body) = request.into_parts();
            let bytes = body.collect().await.unwrap().to_bytes();
            self.requests.lock().unwrap().push(RecordedRequest {
                method: parts.method,
                uri: parts.uri,
                headers: parts.headers,
                data: serde_json::from_slice(&bytes).unwrap_or(Value::Null),
            });
            self.responses.lock().unwrap().pop_front().expect("unexpected platform request")
        }

        pub(super) async fn respond(&self, request: Request<Full<Bytes>>) -> Result<Response, ()> {
            match self.next(request).await {
                FakeResponse::Reply(response) => Ok(response),
                FakeResponse::Timeout => std::future::pending().await,
                _ => panic!("a raw response was queued for a JSON request"),
            }
        }

        pub(super) async fn respond_raw(&self, request: Request<Full<Bytes>>) -> Result<RawResponse, TransportError> {
            match self.next(request).await {
                FakeResponse::Raw { status, headers, body, delay } => {
                    tokio::time::sleep(delay).await;
                    Ok(RawResponse { status, headers, body: body.into() })
                }
                FakeResponse::Timeout => std::future::pending().await,
                FakeResponse::Refused => Err(TransportError::Connect),
                FakeResponse::Dropped => Err(TransportError::Other),
                FakeResponse::Reply(_) => panic!("a JSON response was queued for a raw request"),
            }
        }
    }

    impl Api {
        pub(crate) fn with_fake(responses: impl IntoIterator<Item = FakeResponse>) -> (Self, RecordedRequests) {
            let requests = RecordedRequests::default();
            let mut api = Self::new();
            api.fake =
                Some(FakeApi { requests: requests.clone(), responses: Mutex::new(responses.into_iter().collect()) });
            (api, requests)
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    use super::*;

    /// 永远连不上的连接器，模拟没有回应的 DNS、TCP 或 TLS。
    #[derive(Clone)]
    struct Hanging;

    impl Service<Uri> for Hanging {
        type Response = <HttpConnector as Service<Uri>>::Response;
        type Error = BoxError;
        type Future = std::future::Pending<Result<Self::Response, BoxError>>;

        fn poll_ready(&mut self, _: &mut Context<'_>) -> Poll<Result<(), BoxError>> {
            Poll::Ready(Ok(()))
        }

        fn call(&mut self, _: Uri) -> Self::Future {
            std::future::pending()
        }
    }

    fn plain<C: Clone>(connector: C) -> Api<C>
    where
        Bounded<C>: Connect + Clone + Send + Sync + 'static,
    {
        Api {
            client: client(connector.clone(), CONNECT_TIMEOUT),
            gitlab_read: client(connector.clone(), GITLAB_READ_CONNECT_TIMEOUT),
            gitlab_send: client(connector, CONNECT_TIMEOUT),
            fake: None,
        }
    }

    fn post(address: std::net::SocketAddr) -> Request<Full<Bytes>> {
        Request::post(format!("http://{address}/")).body(Full::new(Bytes::from_static(b"{}"))).unwrap()
    }

    fn is_retry(result: Result<Response, Outcome>) -> bool {
        matches!(result, Err(Outcome::Retry { retry_after_ms: Some(5000) }))
    }

    #[tokio::test]
    async fn refused_connection_is_retried_even_for_a_send() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let host: &'static str = Box::leak(listener.local_addr().unwrap().to_string().into_boxed_str());
        drop(listener);
        assert!(is_retry(Api::new().request(host, "/", None, Some(json!({})), true).await));
    }

    #[tokio::test(start_paused = true)]
    async fn hanging_connect_is_retried_even_for_a_send() {
        let address = "127.0.0.1:9".parse().unwrap();
        assert!(is_retry(plain(Hanging).execute("synthetic", post(address), true).await));
    }

    #[tokio::test]
    async fn silence_after_connecting_leaves_a_send_uncertain() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (_socket, _) = listener.accept().await.unwrap();
            std::future::pending::<()>().await;
        });
        let result = plain(HttpConnector::new()).execute("synthetic", post(address), true).await;
        assert!(matches!(result, Err(Outcome::Uncertain)));
        server.abort();
    }

    #[tokio::test]
    async fn each_request_opens_its_own_connection() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        // 每条连接只应答一次，之后保持打开。复用连接的第二个请求得不到回应。
        let server = tokio::spawn(async move {
            let mut open = Vec::new();
            loop {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut request = [0; 1024];
                assert!(socket.read(&mut request).await.unwrap() > 0);
                socket.write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\n{}").await.unwrap();
                open.push(socket);
            }
        });
        let api = plain(HttpConnector::new());
        for _ in 0..2 {
            assert!(api.execute("synthetic", post(address), true).await.is_ok());
        }
        server.abort();
    }

    #[tokio::test]
    async fn github_forbidden_pauses_only_when_the_credentials_are_refused() {
        let reply = |status, message: &str| FakeResponse::json(status, json!({ "message": message }));
        let (api, _) = Api::with_fake([
            reply(StatusCode::FORBIDDEN, "Unable to create comment because issue is locked."),
            reply(StatusCode::FORBIDDEN, "You have exceeded a Secondary Rate Limit."),
            reply(StatusCode::UNAUTHORIZED, "Bad credentials"),
            reply(StatusCode::FORBIDDEN, "Resource not accessible by integration"),
        ]);
        let send = |side_effect| api.request("api.github.com", "/synthetic", None, Some(json!({})), side_effect);
        assert!(matches!(send(true).await, Err(Outcome::Failed)));
        assert!(matches!(send(true).await, Err(Outcome::Retry { retry_after_ms: Some(60_000) })));
        assert!(matches!(send(true).await, Err(Outcome::Unauthorized)));
        assert!(matches!(send(false).await, Err(Outcome::Unauthorized)));
    }

    async fn serve_once(listener: TcpListener, response: &'static str) -> String {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut request = Vec::new();
        while !request.windows(4).any(|window| window == b"\r\n\r\n") {
            let mut chunk = [0; 1024];
            let count = socket.read(&mut chunk).await.unwrap();
            assert!(count > 0);
            request.extend_from_slice(&chunk[..count]);
        }
        socket.write_all(response.as_bytes()).await.unwrap();
        String::from_utf8(request).unwrap()
    }

    #[tokio::test]
    async fn gitlab_allows_plain_http_on_loopback_and_does_not_follow_redirects() {
        for bind in ["127.0.0.1:0", "[::1]:0"] {
            let listener = TcpListener::bind(bind).await.unwrap();
            let address = listener.local_addr().unwrap();
            let server = tokio::spawn(serve_once(
                listener,
                "HTTP/1.1 302 Found\r\nlocation: http://127.0.0.1:9/\r\ncontent-length: 5\r\n\r\nmoved",
            ));
            let response = Api::new().gitlab(&format!("http://{address}/x"), "glpat-synthetic", None).await.unwrap();
            assert_eq!(response.status, StatusCode::FOUND);
            assert_eq!(&response.body[..], b"moved");
            let request = server.await.unwrap().to_ascii_lowercase();
            assert!(request.starts_with("get /x http/1.1\r\n"));
            assert!(request.contains("\r\nprivate-token: glpat-synthetic\r\n"));
            assert!(request.contains("\r\nuser-agent: anycon-plugins\r\n"));
        }
    }

    #[tokio::test]
    async fn gitlab_refuses_plain_http_away_from_loopback_before_connecting() {
        let result = Api::new().gitlab("http://gitlab.example.com/x", "glpat-synthetic", None).await;
        assert!(matches!(result, Err(TransportError::Connect)));
    }

    #[tokio::test]
    async fn gitlab_tells_a_refused_connection_from_a_dropped_one() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let url = format!("http://{address}/x");
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            drop(socket);
        });
        let api = Api::new();
        let dropped = api.gitlab(&url, "glpat-synthetic", Some(b"{}".to_vec())).await;
        assert!(matches!(dropped, Err(TransportError::Other)));
        server.await.unwrap();
        let refused = api.gitlab(&url, "glpat-synthetic", Some(b"{}".to_vec())).await;
        assert!(matches!(refused, Err(TransportError::Connect)));
    }

    #[tokio::test]
    async fn gitlab_bounds_the_response_to_a_send() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = [0; 1024];
            assert!(socket.read(&mut request).await.unwrap() > 0);
            let head = b"HTTP/1.1 201 Created\r\ncontent-length: 200000\r\n\r\n";
            socket.write_all(head).await.unwrap();
            let _ = socket.write_all(&vec![b'a'; 200_000]).await;
        });
        let result = Api::new().gitlab(&format!("http://{address}/x"), "glpat-synthetic", Some(b"{}".to_vec())).await;
        assert!(matches!(result, Err(TransportError::Other)));
        server.abort();
    }

    #[tokio::test(start_paused = true)]
    async fn gitlab_waits_longer_to_connect_for_a_read_than_for_a_send() {
        for (body, seconds) in [(None, 10), (Some(b"{}".to_vec()), 3)] {
            let began = tokio::time::Instant::now();
            let result = plain(Hanging).gitlab("https://gitlab.example.com/x", "glpat-synthetic", body).await;
            assert!(matches!(result, Err(TransportError::Connect)));
            assert_eq!(began.elapsed(), Duration::from_secs(seconds));
        }
    }

    #[tokio::test]
    async fn gitlab_reads_a_large_page() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = [0; 1024];
            assert!(socket.read(&mut request).await.unwrap() > 0);
            socket.write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 300000\r\n\r\n").await.unwrap();
            socket.write_all(&vec![b'a'; 300_000]).await.unwrap();
            socket
        });
        let response = Api::new().gitlab(&format!("http://{address}/x"), "glpat-synthetic", None).await.unwrap();
        assert_eq!(response.body.len(), 300_000);
        drop(server.await.unwrap());
    }
}
