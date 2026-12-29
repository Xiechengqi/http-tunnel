//! Path based tunnel routing, used when no `domain` is configured.
//!
//! Without a domain there is no wildcard DNS to route on, so tunnels are served
//! as `http://<ip>:<port>/t/<name>/...`. The prefix is stripped before the
//! request reaches the tunnel client, and response headers that carry root
//! relative paths are mapped back under the prefix.

use super::TunnelResponse;
use axum::{
    body::Body,
    http::{header, uri::PathAndQuery, HeaderMap, HeaderValue, Request, StatusCode, Uri},
    response::{IntoResponse, Response},
};
use http_tunnel_common::{config::PATH_ROUTE_PREFIX, subdomain::normalize_subdomain};

const FORWARDED_PREFIX: &str = "x-forwarded-prefix";
const SERVER_COOKIES: [&str; 2] = ["http_tunnel_session", "http_tunnel_csrf"];

pub(super) enum PathRoute {
    /// The request was rewritten in place and can be proxied to `subdomain`.
    Tunnel {
        subdomain: String,
        prefix: String,
    },
    Redirect(Response),
    NotFound,
}

pub(super) fn route(req: &mut Request<Body>, is_ws_upgrade: bool) -> PathRoute {
    let path = req.uri().path().to_string();
    let Some((prefix, rest)) = split_tunnel_path(&path) else {
        // Pages served under the prefix still link to root-absolute URLs such as
        // `/assets/app.js`; the referrer tells which tunnel they belong to.
        return match referring_tunnel_prefix(req.headers()) {
            Some(prefix) => PathRoute::Redirect(redirect(&prefix, req.uri(), &path)),
            None => PathRoute::NotFound,
        };
    };

    // Relative links only resolve below the prefix with a trailing slash.
    if rest.is_empty() && !is_ws_upgrade && matches!(req.method().as_str(), "GET" | "HEAD") {
        return PathRoute::Redirect(redirect(prefix, req.uri(), "/"));
    }

    let rest = if rest.is_empty() { "/" } else { rest };
    let Some(uri) = path_and_query(req.uri(), rest).map(Uri::from) else {
        return PathRoute::NotFound;
    };
    let Ok(prefix_value) = HeaderValue::from_str(prefix) else {
        return PathRoute::NotFound;
    };
    *req.uri_mut() = uri;
    strip_server_cookies(req.headers_mut());
    req.headers_mut().insert(FORWARDED_PREFIX, prefix_value);

    PathRoute::Tunnel {
        subdomain: normalize_subdomain(&prefix[PATH_ROUTE_PREFIX.len() + 1..]),
        prefix: prefix.to_string(),
    }
}

/// Maps `Location` and cookie paths emitted by the tunnel target below `prefix`.
pub(super) fn finish_response(mut response: Response, prefix: &str, host: &str) -> Response {
    let headers = response.headers_mut();
    if let Some(location) = headers
        .get(header::LOCATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| prefixed_location(value, prefix, host))
        .and_then(|value| HeaderValue::from_str(&value).ok())
    {
        headers.insert(header::LOCATION, location);
    }
    let cookies = headers
        .get_all(header::SET_COOKIE)
        .iter()
        .map(|value| {
            value
                .to_str()
                .ok()
                .and_then(|value| HeaderValue::from_str(&prefixed_cookie(value, prefix)).ok())
                .unwrap_or_else(|| value.clone())
        })
        .collect::<Vec<_>>();
    headers.remove(header::SET_COOKIE);
    for cookie in cookies {
        headers.append(header::SET_COOKIE, cookie);
    }
    if let Some(policy) = headers
        .get(header::REFERRER_POLICY)
        .and_then(|value| value.to_str().ok())
        .and_then(path_keeping_referrer_policy)
    {
        headers.insert(header::REFERRER_POLICY, HeaderValue::from_static(policy));
    }
    response
}

/// Root-absolute links are resolved by the referrer path, so policies that hide
/// it from the same origin are replaced. Other origins still learn no more than
/// the app allowed. Browsers' default policy already keeps the path.
fn path_keeping_referrer_policy(policy: &str) -> Option<&'static str> {
    // The last listed policy wins, earlier ones are fallbacks for old browsers.
    match policy
        .rsplit(',')
        .next()?
        .trim()
        .to_ascii_lowercase()
        .as_str()
    {
        "no-referrer" => Some("same-origin"),
        "origin" => Some("origin-when-cross-origin"),
        "strict-origin" => Some("strict-origin-when-cross-origin"),
        _ => None,
    }
}

/// Splits `/t/demo/a/b` into `("/t/demo", "/a/b")`.
fn split_tunnel_path(path: &str) -> Option<(&str, &str)> {
    let tail = path.strip_prefix(PATH_ROUTE_PREFIX)?.strip_prefix('/')?;
    let name_len = tail.find('/').unwrap_or(tail.len());
    let name = &tail[..name_len];
    if name.is_empty()
        || !name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
    {
        return None;
    }
    Some(path.split_at(PATH_ROUTE_PREFIX.len() + 1 + name_len))
}

fn referring_tunnel_prefix(headers: &HeaderMap) -> Option<String> {
    let referer = headers
        .get(header::REFERER)?
        .to_str()
        .ok()?
        .parse::<Uri>()
        .ok()?;
    let host = headers.get(header::HOST)?.to_str().ok()?;
    if !referer.authority()?.as_str().eq_ignore_ascii_case(host) {
        return None;
    }
    split_tunnel_path(referer.path()).map(|(prefix, _)| prefix.to_string())
}

fn path_and_query(uri: &Uri, path: &str) -> Option<PathAndQuery> {
    match uri.query() {
        Some(query) => format!("{path}?{query}").parse().ok(),
        None => path.parse().ok(),
    }
}

fn redirect(prefix: &str, uri: &Uri, path: &str) -> Response {
    let query = uri
        .query()
        .map(|query| format!("?{query}"))
        .unwrap_or_default();
    let Ok(location) = HeaderValue::from_str(&format!("{prefix}{path}{query}")) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    // 307 keeps the method and body, so root-absolute form posts work too. The
    // target depends on the referrer, so it must not be cached.
    let mut response = (
        StatusCode::TEMPORARY_REDIRECT,
        [
            (header::LOCATION, location),
            (header::CACHE_CONTROL, HeaderValue::from_static("no-store")),
        ],
    )
        .into_response();
    // The server's own `no-referrer` would hide the page from later requests.
    response.extensions_mut().insert(TunnelResponse);
    response
}

/// Tunnels share the server's origin in path mode, so browsers attach the admin
/// cookies to tunnel requests. They must never reach a tunnel client.
fn strip_server_cookies(headers: &mut HeaderMap) {
    let kept = headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(';'))
        .map(str::trim)
        .filter(|pair| {
            let name = pair.split('=').next().unwrap_or_default().trim();
            !pair.is_empty() && !SERVER_COOKIES.contains(&name)
        })
        .collect::<Vec<_>>()
        .join("; ");
    headers.remove(header::COOKIE);
    if !kept.is_empty() {
        if let Ok(value) = HeaderValue::from_str(&kept) {
            headers.insert(header::COOKIE, value);
        }
    }
}

fn prefixed_location(location: &str, prefix: &str, host: &str) -> Option<String> {
    let path = if location.starts_with('/') {
        if location.starts_with("//") {
            return None;
        }
        location
    } else {
        let rest = location
            .strip_prefix("http://")
            .or_else(|| location.strip_prefix("https://"))?;
        let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
        let (authority, path) = rest.split_at(end);
        if host.is_empty() || !authority.eq_ignore_ascii_case(host) {
            return None;
        }
        path
    };
    if under_prefix(path, prefix) {
        return None;
    }
    let slash = if path.starts_with('/') { "" } else { "/" };
    Some(format!("{prefix}{slash}{path}"))
}

fn prefixed_cookie(cookie: &str, prefix: &str) -> String {
    cookie
        .split(';')
        .enumerate()
        .map(|(index, part)| {
            let Some((name, value)) = part.split_once('=') else {
                return part.to_string();
            };
            let value = value.trim();
            if index == 0
                || !name.trim().eq_ignore_ascii_case("path")
                || !value.starts_with('/')
                || under_prefix(value, prefix)
            {
                return part.to_string();
            }
            format!(" Path={prefix}{}", value.trim_end_matches('/'))
        })
        .collect::<Vec<_>>()
        .join(";")
}

fn under_prefix(path: &str, prefix: &str) -> bool {
    path.strip_prefix(prefix)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with(['/', '?', '#']))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(uri: &str, headers: &[(&str, &str)]) -> Request<Body> {
        let mut builder = Request::builder().uri(uri);
        for (name, value) in headers {
            builder = builder.header(*name, *value);
        }
        builder.body(Body::empty()).unwrap()
    }

    fn redirect_location(route: PathRoute) -> String {
        let PathRoute::Redirect(response) = route else {
            panic!("expected redirect");
        };
        assert!(response.extensions().get::<TunnelResponse>().is_some());
        response.headers()[header::LOCATION]
            .to_str()
            .unwrap()
            .to_string()
    }

    #[test]
    fn tunnel_request_is_rewritten_without_prefix_or_admin_cookies() {
        let mut req = request(
            "/t/Demo/a//b?x=1",
            &[
                (
                    "cookie",
                    "app=1; http_tunnel_session=secret; http_tunnel_csrf=c; b=2",
                ),
                ("x-forwarded-prefix", "/spoofed"),
            ],
        );
        let PathRoute::Tunnel { subdomain, prefix } = route(&mut req, false) else {
            panic!("expected tunnel");
        };
        assert_eq!(subdomain, "demo");
        assert_eq!(prefix, "/t/Demo");
        assert_eq!(req.uri(), "/a//b?x=1");
        assert_eq!(req.headers()["cookie"], "app=1; b=2");
        assert_eq!(req.headers()["x-forwarded-prefix"], "/t/Demo");
    }

    #[test]
    fn missing_trailing_slash_redirects_except_for_websocket() {
        let mut req = request("/t/demo?x=1", &[]);
        assert_eq!(redirect_location(route(&mut req, false)), "/t/demo/?x=1");

        let mut req = request("/t/demo?x=1", &[]);
        assert!(matches!(route(&mut req, true), PathRoute::Tunnel { .. }));
        assert_eq!(req.uri(), "/?x=1");
    }

    #[test]
    fn root_absolute_request_follows_same_host_referrer_only() {
        let referer = ("referer", "http://1.2.3.4:8080/t/demo/page");
        let mut req = request("/assets/a.js?v=2", &[("host", "1.2.3.4:8080"), referer]);
        assert_eq!(
            redirect_location(route(&mut req, false)),
            "/t/demo/assets/a.js?v=2"
        );

        for headers in [
            vec![("host", "5.6.7.8:8080"), referer],
            vec![("host", "1.2.3.4:8080")],
            vec![
                ("host", "1.2.3.4:8080"),
                ("referer", "http://1.2.3.4:8080/admin"),
            ],
        ] {
            let mut req = request("/assets/a.js", &headers);
            assert!(matches!(route(&mut req, false), PathRoute::NotFound));
        }
    }

    #[test]
    fn invalid_names_are_not_tunnel_paths() {
        for path in ["/t", "/t/", "/t//x", "/t/a_b/x", "/tx/demo/", "/t/a;b/"] {
            assert!(split_tunnel_path(path).is_none(), "{path}");
        }
    }

    #[test]
    fn locations_are_mapped_below_prefix() {
        let map = |value| prefixed_location(value, "/t/demo", "1.2.3.4:8080");
        assert_eq!(map("/login?n=1").as_deref(), Some("/t/demo/login?n=1"));
        assert_eq!(map("http://1.2.3.4:8080/x").as_deref(), Some("/t/demo/x"));
        assert_eq!(map("http://1.2.3.4:8080").as_deref(), Some("/t/demo/"));
        assert_eq!(map("/t/demo2/x").as_deref(), Some("/t/demo/t/demo2/x"));
        assert_eq!(map("/t/demo/x"), None);
        assert_eq!(map("next"), None);
        assert_eq!(map("//cdn.example.com/x"), None);
        assert_eq!(map("https://example.com/x"), None);
    }

    #[test]
    fn referrer_policies_keep_the_path_on_the_same_origin() {
        for (policy, expected) in [
            ("no-referrer", Some("same-origin")),
            ("same-origin, No-Referrer", Some("same-origin")),
            ("strict-origin", Some("strict-origin-when-cross-origin")),
            ("origin", Some("origin-when-cross-origin")),
            ("no-referrer, same-origin", None),
            ("strict-origin-when-cross-origin", None),
        ] {
            assert_eq!(path_keeping_referrer_policy(policy), expected, "{policy}");
        }
    }

    #[test]
    fn cookie_paths_are_scoped_to_tunnel() {
        let map = |value| prefixed_cookie(value, "/t/demo");
        assert_eq!(
            map("sid=a=b; Path=/; HttpOnly"),
            "sid=a=b; Path=/t/demo; HttpOnly"
        );
        assert_eq!(map("sid=1; path=/app"), "sid=1; Path=/t/demo/app");
        assert_eq!(map("path=/; Secure"), "path=/; Secure");
        assert_eq!(map("sid=1; Path=/t/demo/x"), "sid=1; Path=/t/demo/x");
        assert_eq!(map("sid=1"), "sid=1");
    }
}
