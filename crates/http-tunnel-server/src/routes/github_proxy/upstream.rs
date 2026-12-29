use super::{matcher, plain_response, redirect_response, rewrite, GithubProxyResponse};
use crate::state::GithubProxyActivityGuard;
use axum::{
    body::Body,
    http::{header, HeaderMap, Method, Request, StatusCode},
    response::Response,
};
use bytes::Bytes;
use futures_util::{stream, Stream, StreamExt, TryStreamExt};
use http_tunnel_common::headers::filtered_headers;
use reqwest::Url;
use std::{io, time::Duration};

const MAX_DOWNLOAD_REDIRECTS: usize = 5;

/// `timeout` bounds the wait for response headers and for each further piece of
/// the body, not the whole download.
pub(crate) async fn proxy_request(
    client: &reqwest::Client,
    req: Request<Body>,
    upstream_url: Url,
    route_prefix: &str,
    size_limit_bytes: u64,
    timeout: Duration,
    activity: GithubProxyActivityGuard,
) -> Response {
    let (parts, body) = req.into_parts();
    let method = parts.method;
    let mut request_headers = filtered_headers(&parts.headers);
    request_headers.remove(header::HOST);
    // Cookies belong to this server's origin and may hold an admin session.
    request_headers.remove(header::COOKIE);

    let has_body = method != Method::GET && method != Method::HEAD;
    let mut request = client
        .request(method.clone(), upstream_url.clone())
        .headers(request_headers.clone());
    if has_body {
        let traffic = activity.traffic().clone();
        request = request.body(reqwest::Body::wrap_stream(
            body.into_data_stream().inspect_ok(move |chunk| {
                traffic.add_bytes_in(chunk.len());
            }),
        ));
    }
    let mut upstream = match send(request, &upstream_url, timeout).await {
        Ok(response) => response,
        Err(response) => return response,
    };

    // GitHub answers downloads with a redirect to a storage host. Follow it here,
    // otherwise the client would fetch the file without going through the proxy.
    let mut current_url = upstream_url.clone();
    if !has_body {
        // Storage URLs carry their own signature and reject other credentials.
        request_headers.remove(header::AUTHORIZATION);
        for _ in 0..MAX_DOWNLOAD_REDIRECTS {
            let Some(next_url) = download_redirect(&upstream, &current_url) else {
                break;
            };
            let request = client
                .request(method.clone(), next_url.clone())
                .headers(request_headers.clone());
            upstream = match send(request, &next_url, timeout).await {
                Ok(response) => response,
                Err(response) => return response,
            };
            current_url = next_url;
        }
    }

    let status = upstream.status();
    let mut response_headers = filtered_headers(upstream.headers());
    if content_length(&response_headers).is_some_and(|length| length > size_limit_bytes) {
        return redirect_response(StatusCode::FOUND, upstream_url.as_str());
    }
    response_headers.remove(header::SET_COOKIE);
    rewrite_location(&mut response_headers, &current_url, route_prefix);

    let mut response = Response::new(Body::from_stream(metered_body(
        upstream.bytes_stream(),
        timeout,
        activity,
    )));
    *response.status_mut() = status;
    *response.headers_mut() = response_headers;
    response.extensions_mut().insert(GithubProxyResponse);
    response
}

async fn send(
    request: reqwest::RequestBuilder,
    url: &Url,
    timeout: Duration,
) -> Result<reqwest::Response, Response> {
    // Leave out the query: storage URLs are signed.
    let host = url.host_str().unwrap_or_default();
    let path = url.path();
    match tokio::time::timeout(timeout, request.send()).await {
        Ok(Ok(response)) => Ok(response),
        Ok(Err(error)) => {
            let error = error.without_url();
            tracing::warn!(%error, host, path, "github proxy upstream request failed");
            Err(plain_response(
                StatusCode::BAD_GATEWAY,
                "github proxy upstream request failed",
            ))
        }
        Err(_) => {
            tracing::warn!(host, path, "github proxy upstream request timed out");
            Err(plain_response(
                StatusCode::GATEWAY_TIMEOUT,
                "github proxy upstream request timed out",
            ))
        }
    }
}

fn download_redirect(response: &reqwest::Response, current_url: &Url) -> Option<Url> {
    if !response.status().is_redirection() {
        return None;
    }
    let location = response.headers().get(header::LOCATION)?.to_str().ok()?;
    let url = current_url.join(location).ok()?;
    matcher::is_download_host(&url).then_some(url)
}

/// Counts the body as it is sent and keeps `activity` alive until it ends.
fn metered_body<S>(
    stream: S,
    idle_timeout: Duration,
    activity: GithubProxyActivityGuard,
) -> impl Stream<Item = io::Result<Bytes>>
where
    S: Stream<Item = reqwest::Result<Bytes>> + Send + 'static,
{
    stream::try_unfold(
        (Box::pin(stream), activity),
        move |(mut stream, activity)| async move {
            match tokio::time::timeout(idle_timeout, stream.next()).await {
                Ok(Some(Ok(chunk))) => {
                    activity.traffic().add_bytes_out(chunk.len());
                    Ok(Some((chunk, (stream, activity))))
                }
                Ok(Some(Err(error))) => Err(io::Error::other(error.without_url())),
                Ok(None) => Ok(None),
                Err(_) => Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "github proxy upstream stalled",
                )),
            }
        },
    )
}

fn rewrite_location(headers: &mut HeaderMap, upstream_url: &Url, route_prefix: &str) {
    let Some(location) = headers
        .get(header::LOCATION)
        .and_then(|value| value.to_str().ok())
    else {
        return;
    };
    let Some(rewritten) = rewrite::proxied_location(location, upstream_url, route_prefix) else {
        return;
    };
    if let Ok(value) = rewritten.parse() {
        headers.insert(header::LOCATION, value);
    }
}

fn content_length(headers: &HeaderMap) -> Option<u64> {
    headers
        .get(header::CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<u64>().ok())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::AppState;
    use axum::{routing::any, Router};
    use tokio::net::TcpListener;

    #[tokio::test]
    async fn proxies_get_and_filters_headers() {
        let mock = Mock::start().await;
        let request = Request::builder()
            .uri("/")
            .header("connection", "x-hop")
            .header("x-hop", "remove")
            .header("cookie", "http_tunnel_session=secret")
            .body(Body::empty())
            .unwrap();

        let response = mock.proxy(request, "/owner/repo/archive/main.zip").await;

        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()["x-upstream"], "ok");
        assert!(response.headers().get("set-cookie").is_none());
        assert_eq!(
            read_body(response).await,
            "host=github.com method=GET x-hop= cookie= authorization= body="
        );
    }

    #[tokio::test]
    async fn redirects_when_content_length_exceeds_limit() {
        let mut mock = Mock::start().await;
        mock.size_limit = 4;

        for path in [
            "/owner/repo/releases/download/v1/large",
            "/owner/repo/releases/download/v1/to-large",
        ] {
            let response = mock.proxy(get("/"), path).await;
            assert_eq!(response.status(), StatusCode::FOUND);
            assert_eq!(
                response.headers()["location"],
                mock.url("github.com", path).as_str()
            );
        }
    }

    #[tokio::test]
    async fn rewrites_allowed_location() {
        let mock = Mock::start().await;

        let response = mock.proxy(get("/"), "/owner/repo/archive/redirect").await;

        assert_eq!(response.status(), StatusCode::FOUND);
        let expected = mock.url("github.com", "/owner/repo/archive/main.zip");
        assert_eq!(response.headers()["location"], format!("/gh/{expected}"));
    }

    #[tokio::test]
    async fn follows_download_redirects_without_credentials() {
        let mock = Mock::start().await;
        let request = Request::builder()
            .uri("/")
            .header("authorization", "Bearer secret")
            .body(Body::empty())
            .unwrap();

        let response = mock
            .proxy(request, "/owner/repo/releases/download/v1/app")
            .await;

        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            read_body(response).await,
            "host=release-assets.githubusercontent.com method=GET x-hop= cookie= authorization= body="
        );
    }

    #[tokio::test]
    async fn does_not_follow_redirects_to_other_hosts() {
        let mock = Mock::start().await;

        let response = mock
            .proxy(get("/"), "/owner/repo/releases/download/v1/elsewhere")
            .await;

        assert_eq!(response.status(), StatusCode::FOUND);
        assert_eq!(
            response.headers()["location"],
            "http://internal.example.com/file"
        );
    }

    #[tokio::test]
    async fn counts_traffic_in_both_directions() {
        let mock = Mock::start().await;
        let request = Request::builder()
            .method(Method::POST)
            .uri("/")
            .body(Body::from("abc123"))
            .unwrap();

        let response = mock.proxy(request, "/owner/repo/git-upload-pack").await;
        assert_eq!(mock.active_streams(), 1);
        let body = read_body(response).await;

        assert!(body.ends_with("body=abc123"));
        assert_eq!(mock.active_streams(), 0);
        let traffic = mock.state.github_proxy_traffic.snapshot();
        assert_eq!(traffic.bytes_in, 6);
        assert_eq!(traffic.bytes_out, body.len() as u64);
    }

    #[tokio::test]
    async fn timeout_applies_to_stalls_not_to_the_whole_download() {
        let mut mock = Mock::start().await;
        mock.timeout = Duration::from_millis(600);

        // Six pieces, 200ms apart: slower than the timeout overall, never stalled.
        let response = mock.proxy(get("/"), "/owner/repo/archive/slow").await;
        assert_eq!(read_body(response).await, "xxxxxx");

        let response = mock.proxy(get("/"), "/owner/repo/archive/stalled").await;
        assert_eq!(response.status(), StatusCode::OK);
        assert!(axum::body::to_bytes(response.into_body(), 1024)
            .await
            .is_err());
        assert_eq!(mock.active_streams(), 0);
    }

    fn get(uri: &str) -> Request<Body> {
        Request::builder().uri(uri).body(Body::empty()).unwrap()
    }

    async fn read_body(response: Response) -> String {
        let body = axum::body::to_bytes(response.into_body(), 64 * 1024)
            .await
            .unwrap();
        String::from_utf8(body.to_vec()).unwrap()
    }

    struct Mock {
        addr: std::net::SocketAddr,
        client: reqwest::Client,
        state: AppState,
        size_limit: u64,
        timeout: Duration,
    }

    impl Mock {
        async fn start() -> Self {
            let app = Router::new().fallback(any(mock_handler));
            let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
            let addr = listener.local_addr().unwrap();
            tokio::spawn(async move { axum::serve(listener, app).await });
            let client = reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .resolve("github.com", addr)
                .resolve("release-assets.githubusercontent.com", addr)
                .build()
                .unwrap();
            Self {
                addr,
                client,
                state: AppState::for_tests(),
                size_limit: 1024,
                timeout: Duration::from_secs(5),
            }
        }

        fn url(&self, host: &str, path: &str) -> Url {
            Url::parse(&format!("http://{host}:{}{path}", self.addr.port())).unwrap()
        }

        fn active_streams(&self) -> usize {
            self.state
                .github_proxy_active_streams
                .load(std::sync::atomic::Ordering::Relaxed)
        }

        async fn proxy(&self, request: Request<Body>, path: &str) -> Response {
            proxy_request(
                &self.client,
                request,
                self.url("github.com", path),
                "/gh",
                self.size_limit,
                self.timeout,
                self.state.start_github_proxy_activity(),
            )
            .await
        }
    }

    async fn mock_handler(req: Request<Body>) -> Response {
        let (parts, body) = req.into_parts();
        let header = |name: &str| {
            parts
                .headers
                .get(name)
                .and_then(|value| value.to_str().ok())
                .unwrap_or_default()
                .to_string()
        };
        let host = header("host");
        let (host, port) = host.split_once(':').unwrap();
        let assets = format!("http://release-assets.githubusercontent.com:{port}");
        let redirect = |location: String| redirect_response(StatusCode::FOUND, &location);
        let path = parts.uri.path();
        match path.rsplit('/').next().unwrap() {
            "large" => return Response::new(Body::from("0123456789abcdef")),
            "redirect" => return redirect("/owner/repo/archive/main.zip".to_string()),
            "app" => return redirect(format!("{assets}/asset?sig=1")),
            "to-large" => return redirect(format!("{assets}/large")),
            "elsewhere" => return redirect("http://internal.example.com/file".to_string()),
            "slow" => {
                return Response::new(Body::from_stream(stream::unfold(0, |sent| async move {
                    tokio::time::sleep(Duration::from_millis(200)).await;
                    (sent < 6).then(|| (Ok::<_, io::Error>("x"), sent + 1))
                })))
            }
            "stalled" => {
                return Response::new(Body::from_stream(
                    stream::iter([Ok::<_, io::Error>("x")]).chain(stream::pending()),
                ))
            }
            _ => {}
        }
        let body = axum::body::to_bytes(body, 1024).await.unwrap();
        Response::builder()
            .header("x-upstream", "ok")
            .header("set-cookie", "session=upstream")
            .body(Body::from(format!(
                "host={host} method={} x-hop={} cookie={} authorization={} body={}",
                parts.method,
                header("x-hop"),
                header("cookie"),
                header("authorization"),
                String::from_utf8_lossy(&body),
            )))
            .unwrap()
    }
}
