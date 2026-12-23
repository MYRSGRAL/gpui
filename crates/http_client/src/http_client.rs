#![doc = include_str!("../README.md")]

mod async_body;

pub use async_body::{AsyncBody, Inner, Json};
pub use http::{self, Method, Request, Response, StatusCode, Uri, request::Builder};
use http::{HeaderName, HeaderValue};

use futures::future::BoxFuture;
use parking_lot::Mutex;
#[cfg(feature = "test-support")]
use std::{any::type_name, fmt};
use std::{ops::Deref, sync::Arc, time::Duration};
pub use url::{Host, Url};

#[derive(Default, Debug, Clone, PartialEq, Eq, Hash)]
pub enum RedirectPolicy {
    #[default]
    NoFollow,
    FollowLimit(u32),
    FollowAll,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RequestTimeout(pub Duration);

pub trait HttpRequestExt {
    /// Conditionally modify self with the given closure.
    fn when(self, condition: bool, then: impl FnOnce(Self) -> Self) -> Self
    where
        Self: Sized,
    {
        if condition { then(self) } else { self }
    }

    /// Conditionally unwrap and modify self with the given closure, if the given option is Some.
    fn when_some<T>(self, option: Option<T>, then: impl FnOnce(Self, T) -> Self) -> Self
    where
        Self: Sized,
    {
        match option {
            Some(value) => then(self, value),
            None => self,
        }
    }

    /// Whether or not to follow redirects
    fn follow_redirects(self, follow: RedirectPolicy) -> Self;

    /// Sets a deadline for the complete HTTP request, including its response body.
    ///
    /// The deadline is measured from when the client starts the request, so time
    /// the request spends waiting to be started is not counted.
    fn timeout(self, timeout: Duration) -> Self;
}

impl HttpRequestExt for http::request::Builder {
    fn follow_redirects(self, follow: RedirectPolicy) -> Self {
        self.extension(follow)
    }

    fn timeout(self, timeout: Duration) -> Self {
        debug_assert!(!timeout.is_zero(), "timeout must be positive");
        self.extension(RequestTimeout(timeout))
    }
}

/// A set of pre-validated user-supplied HTTP headers.
///
/// Construction (and the per-name validation that goes with it) happens once
/// at settings load time. Cloning is `Arc`-cheap, so providers can hand a copy
/// to each outgoing request without re-parsing or re-allocating.
#[derive(Default, Clone, Debug)]
pub struct CustomHeaders(Arc<[(HeaderName, HeaderValue)]>);

impl CustomHeaders {
    pub fn new(headers: Vec<(HeaderName, HeaderValue)>) -> Self {
        Self(headers.into())
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn iter(&self) -> impl ExactSizeIterator<Item = (&HeaderName, &HeaderValue)> {
        self.0.iter().map(|(n, v)| (n, v))
    }
}

impl PartialEq for CustomHeaders {
    fn eq(&self, other: &Self) -> bool {
        self.0.len() == other.0.len()
            && self
                .0
                .iter()
                .zip(other.0.iter())
                .all(|(a, b)| a.0 == b.0 && a.1 == b.1)
    }
}

pub trait RequestBuilderExt {
    /// Append every header in `headers` to the request being built.
    fn extra_headers(self, headers: &CustomHeaders) -> Self;
}

impl RequestBuilderExt for http::request::Builder {
    fn extra_headers(mut self, headers: &CustomHeaders) -> Self {
        if headers.is_empty() {
            return self;
        }
        if let Some(map) = self.headers_mut() {
            for (name, value) in headers.iter() {
                map.append(name.clone(), value.clone());
            }
        }
        self
    }
}

pub trait HttpClient: 'static + Send + Sync {
    fn user_agent(&self) -> Option<&HeaderValue>;

    fn proxy(&self) -> Option<&Url>;

    fn send(
        &self,
        req: http::Request<AsyncBody>,
    ) -> BoxFuture<'static, anyhow::Result<Response<AsyncBody>>>;

    fn get(
        &self,
        uri: &str,
        body: AsyncBody,
        follow_redirects: bool,
    ) -> BoxFuture<'static, anyhow::Result<Response<AsyncBody>>> {
        let request = Builder::new()
            .uri(uri)
            .follow_redirects(if follow_redirects {
                RedirectPolicy::FollowAll
            } else {
                RedirectPolicy::NoFollow
            })
            .body(body);

        match request {
            Ok(request) => self.send(request),
            Err(e) => Box::pin(async move { Err(e.into()) }),
        }
    }

    fn post_json(
        &self,
        uri: &str,
        body: AsyncBody,
    ) -> BoxFuture<'static, anyhow::Result<Response<AsyncBody>>> {
        let request = Builder::new()
            .uri(uri)
            .method(Method::POST)
            .header("Content-Type", "application/json")
            .body(body);

        match request {
            Ok(request) => self.send(request),
            Err(e) => Box::pin(async move { Err(e.into()) }),
        }
    }

    #[cfg(feature = "test-support")]
    fn as_fake(&self) -> &FakeHttpClient {
        panic!("called as_fake on {}", type_name::<Self>())
    }
}

/// An [`HttpClient`] that may have a proxy.
pub struct HttpClientWithProxy {
    client: Arc<dyn HttpClient>,
    proxy: Option<Url>,
}

impl HttpClientWithProxy {
    /// Returns a new [`HttpClientWithProxy`] with the given proxy URL.
    /// Proxy addresses without a scheme use HTTP, as they do in proxy environment variables.
    pub fn new(client: Arc<dyn HttpClient>, proxy_url: Option<String>) -> Self {
        let proxy_url = proxy_url
            .as_deref()
            .and_then(parse_proxy_url)
            .or_else(read_proxy_from_env);

        Self::new_url(client, proxy_url)
    }
    pub fn new_url(client: Arc<dyn HttpClient>, proxy_url: Option<Url>) -> Self {
        Self {
            client,
            proxy: proxy_url,
        }
    }
}

impl Deref for HttpClientWithProxy {
    type Target = Arc<dyn HttpClient>;

    #[inline]
    fn deref(&self) -> &Self::Target {
        &self.client
    }
}

impl HttpClient for HttpClientWithProxy {
    fn send(
        &self,
        req: Request<AsyncBody>,
    ) -> BoxFuture<'static, anyhow::Result<Response<AsyncBody>>> {
        self.client.send(req)
    }

    fn user_agent(&self) -> Option<&HeaderValue> {
        self.client.user_agent()
    }

    fn proxy(&self) -> Option<&Url> {
        self.proxy.as_ref()
    }

    #[cfg(feature = "test-support")]
    fn as_fake(&self) -> &FakeHttpClient {
        self.client.as_fake()
    }
}

/// An [`HttpClient`] that has a base URL.
pub struct HttpClientWithUrl {
    base_url: Mutex<String>,
    client: HttpClientWithProxy,
}

impl HttpClientWithUrl {
    /// Returns a new [`HttpClientWithUrl`] with the given base URL.
    pub fn new(
        client: Arc<dyn HttpClient>,
        base_url: impl Into<String>,
        proxy_url: Option<String>,
    ) -> Self {
        let client = HttpClientWithProxy::new(client, proxy_url);

        Self {
            base_url: Mutex::new(base_url.into()),
            client,
        }
    }

    pub fn new_url(
        client: Arc<dyn HttpClient>,
        base_url: impl Into<String>,
        proxy_url: Option<Url>,
    ) -> Self {
        let client = HttpClientWithProxy::new_url(client, proxy_url);

        Self {
            base_url: Mutex::new(base_url.into()),
            client,
        }
    }

    /// Returns the base URL.
    pub fn base_url(&self) -> String {
        self.base_url.lock().clone()
    }

    /// Sets the base URL.
    pub fn set_base_url(&self, base_url: impl Into<String>) {
        let base_url = base_url.into();
        *self.base_url.lock() = base_url;
    }

    /// Appends the endpoint to the base URL, keeping any deployment path prefix.
    pub fn build_url(&self, path: &str) -> String {
        let mut base = self.base_url();
        if base.ends_with('/')
            && let Some(suffix) = path.strip_prefix('/')
            && Url::parse(&base).is_ok_and(|url| {
                url.has_host() && url.query().is_none() && url.fragment().is_none()
            })
        {
            base.push_str(suffix);
        } else {
            base.push_str(path);
        }
        base
    }
}

impl Deref for HttpClientWithUrl {
    type Target = HttpClientWithProxy;

    #[inline]
    fn deref(&self) -> &Self::Target {
        &self.client
    }
}

impl HttpClient for HttpClientWithUrl {
    fn send(
        &self,
        req: Request<AsyncBody>,
    ) -> BoxFuture<'static, anyhow::Result<Response<AsyncBody>>> {
        self.client.send(req)
    }

    fn user_agent(&self) -> Option<&HeaderValue> {
        self.client.user_agent()
    }

    fn proxy(&self) -> Option<&Url> {
        self.client.proxy.as_ref()
    }

    #[cfg(feature = "test-support")]
    fn as_fake(&self) -> &FakeHttpClient {
        self.client.as_fake()
    }
}

pub fn read_proxy_from_env() -> Option<Url> {
    proxy_from_vars(|name| std::env::var(name).ok())
}

fn proxy_from_vars(var: impl Fn(&str) -> Option<String>) -> Option<Url> {
    const ENV_VARS: &[&str] = &[
        "ALL_PROXY",
        "all_proxy",
        "HTTPS_PROXY",
        "https_proxy",
        "HTTP_PROXY",
        "http_proxy",
    ];

    ENV_VARS
        .iter()
        .find_map(|name| var(name).as_deref().and_then(parse_proxy_url))
}

fn parse_proxy_url(value: &str) -> Option<Url> {
    let value = value.trim();
    if value.is_empty() {
        return None;
    }
    if value.contains("://") {
        value.parse().ok()
    } else {
        format!("http://{value}").parse().ok()
    }
}

pub fn read_no_proxy_from_env() -> Option<String> {
    no_proxy_from_vars(|name| std::env::var(name).ok())
}

fn no_proxy_from_vars(var: impl Fn(&str) -> Option<String>) -> Option<String> {
    const ENV_VARS: &[&str] = &["NO_PROXY", "no_proxy"];

    ENV_VARS.iter().find_map(|name| {
        let value = var(name)?;
        let trimmed = value.trim();
        if trimmed.is_empty() {
            None
        } else if trimmed.len() == value.len() {
            Some(value)
        } else {
            Some(trimmed.to_owned())
        }
    })
}

pub struct BlockedHttpClient;

impl BlockedHttpClient {
    pub fn new() -> Self {
        BlockedHttpClient
    }
}

impl HttpClient for BlockedHttpClient {
    fn send(
        &self,
        _req: Request<AsyncBody>,
    ) -> BoxFuture<'static, anyhow::Result<Response<AsyncBody>>> {
        Box::pin(async {
            Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "BlockedHttpClient disallowed request",
            )
            .into())
        })
    }

    fn user_agent(&self) -> Option<&HeaderValue> {
        None
    }

    fn proxy(&self) -> Option<&Url> {
        None
    }

    #[cfg(feature = "test-support")]
    fn as_fake(&self) -> &FakeHttpClient {
        panic!("called as_fake on {}", type_name::<Self>())
    }
}

#[cfg(feature = "test-support")]
type FakeHttpHandler = Arc<
    dyn Fn(Request<AsyncBody>) -> BoxFuture<'static, anyhow::Result<Response<AsyncBody>>>
        + Send
        + Sync
        + 'static,
>;

#[cfg(feature = "test-support")]
pub struct FakeHttpClient {
    handler: Mutex<Option<FakeHttpHandler>>,
    user_agent: HeaderValue,
}

#[cfg(feature = "test-support")]
impl FakeHttpClient {
    pub fn create<Fut, F>(handler: F) -> Arc<HttpClientWithUrl>
    where
        Fut: futures::Future<Output = anyhow::Result<Response<AsyncBody>>> + Send + 'static,
        F: Fn(Request<AsyncBody>) -> Fut + Send + Sync + 'static,
    {
        Arc::new(HttpClientWithUrl {
            base_url: Mutex::new("http://test.example".into()),
            client: HttpClientWithProxy {
                client: Arc::new(Self {
                    handler: Mutex::new(Some(Arc::new(move |req| Box::pin(handler(req))))),
                    user_agent: HeaderValue::from_static(type_name::<Self>()),
                }),
                proxy: None,
            },
        })
    }

    pub fn with_404_response() -> Arc<HttpClientWithUrl> {
        log::warn!("Using fake HTTP client with 404 response");
        Self::create(|_| async move {
            Ok(Response::builder()
                .status(404)
                .body(Default::default())
                .unwrap())
        })
    }

    pub fn with_200_response() -> Arc<HttpClientWithUrl> {
        log::warn!("Using fake HTTP client with 200 response");
        Self::create(|_| async move {
            Ok(Response::builder()
                .status(200)
                .body(Default::default())
                .unwrap())
        })
    }

    pub fn replace_handler<Fut, F>(&self, new_handler: F)
    where
        Fut: futures::Future<Output = anyhow::Result<Response<AsyncBody>>> + Send + 'static,
        F: Fn(FakeHttpHandler, Request<AsyncBody>) -> Fut + Send + Sync + 'static,
    {
        let mut handler = self.handler.lock();
        let old_handler = handler.take().unwrap();
        *handler = Some(Arc::new(move |req| {
            Box::pin(new_handler(old_handler.clone(), req))
        }));
    }
}

#[cfg(feature = "test-support")]
impl fmt::Debug for FakeHttpClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FakeHttpClient").finish()
    }
}

#[cfg(feature = "test-support")]
impl HttpClient for FakeHttpClient {
    fn send(
        &self,
        req: Request<AsyncBody>,
    ) -> BoxFuture<'static, anyhow::Result<Response<AsyncBody>>> {
        let handler = self
            .handler
            .lock()
            .clone()
            .expect("missing fake HTTP handler");
        handler(req)
    }

    fn user_agent(&self) -> Option<&HeaderValue> {
        Some(&self.user_agent)
    }

    fn proxy(&self) -> Option<&Url> {
        None
    }

    fn as_fake(&self) -> &FakeHttpClient {
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(feature = "test-support")]
    #[test]
    fn fake_handler_can_replace_itself_for_the_next_request() {
        let client = FakeHttpClient::with_200_response();
        let weak_client = Arc::downgrade(&client);
        client.as_fake().replace_handler(move |previous, request| {
            let client = weak_client.upgrade().expect("client is still in use");
            let fake = client.as_fake();
            assert!(
                fake.handler.try_lock().is_some(),
                "replace_handler would deadlock"
            );
            fake.replace_handler(|_, _| async {
                Ok(Response::builder()
                    .status(StatusCode::NOT_FOUND)
                    .body(AsyncBody::empty())?)
            });
            previous(request)
        });

        let status = || {
            futures::executor::block_on(client.get("/", AsyncBody::empty(), false))
                .expect("fake request failed")
                .status()
        };
        assert_eq!(status(), StatusCode::OK);
        assert_eq!(status(), StatusCode::NOT_FOUND);
    }

    #[test]
    fn joins_endpoint_paths_without_duplicating_the_base_separator() {
        let client = HttpClientWithUrl::new_url(Arc::new(BlockedHttpClient), "", None);
        for (base, path, expected) in [
            ("https://api.test/", "/rpc", "https://api.test/rpc"),
            ("https://api.test", "/rpc", "https://api.test/rpc"),
            (
                "https://api.test/tenant/",
                "/rpc",
                "https://api.test/tenant/rpc",
            ),
            (
                "https://api.test/tenant/",
                "rpc",
                "https://api.test/tenant/rpc",
            ),
            (
                "https://api.test/tenant/",
                "/items//a%2Fb?next=//a#part",
                "https://api.test/tenant/items//a%2Fb?next=//a#part",
            ),
            (
                "https://api.test/tenant/",
                "?next=/rpc",
                "https://api.test/tenant/?next=/rpc",
            ),
            ("https://api.test/tenant/", "", "https://api.test/tenant/"),
            (
                "https://api.test/?next=/",
                "/rpc",
                "https://api.test/?next=//rpc",
            ),
            (
                "https://api.test/#view/",
                "/rpc",
                "https://api.test/#view//rpc",
            ),
            ("", "/rpc", "/rpc"),
            ("not a URL/", "/rpc", "not a URL//rpc"),
            ("https://api.test/", "//status", "https://api.test//status"),
        ] {
            client.set_base_url(base);
            assert_eq!(client.build_url(path), expected, "{base} + {path}");
        }
    }

    #[test]
    fn explicit_proxy_addresses_default_to_http() {
        let transport = Arc::new(BlockedHttpClient);
        for (address, expected) in [
            ("proxy.test:3128", "http://proxy.test:3128/"),
            ("127.0.0.1:3128", "http://127.0.0.1:3128/"),
            ("[::1]:3128", "http://[::1]:3128/"),
            ("socks5://proxy.test:1080", "socks5://proxy.test:1080"),
        ] {
            let client = HttpClientWithProxy::new(transport.clone(), Some(address.into()));
            assert_eq!(client.proxy().map(Url::as_str), Some(expected), "{address}");
            let client =
                HttpClientWithUrl::new(transport.clone(), "https://api.test", Some(address.into()));
            assert_eq!(client.proxy().map(Url::as_str), Some(expected), "{address}");
        }
    }

    #[test]
    fn proxy_from_vars_skips_empty_values_and_defaults_to_http() {
        let cases: [(&[(&str, &str)], Option<&str>); 9] = [
            (&[], None),
            (&[("HTTPS_PROXY", "")], None),
            (
                &[("ALL_PROXY", ""), ("HTTPS_PROXY", "http://proxy.test:3128")],
                Some("http://proxy.test:3128/"),
            ),
            (
                &[("ALL_PROXY", "socks5://proxy.test:1080")],
                Some("socks5://proxy.test:1080"),
            ),
            (
                &[("HTTPS_PROXY", "proxy.test:3128")],
                Some("http://proxy.test:3128/"),
            ),
            (
                &[("HTTPS_PROXY", "127.0.0.1:3128")],
                Some("http://127.0.0.1:3128/"),
            ),
            (&[("HTTPS_PROXY", "[::1]:3128")], Some("http://[::1]:3128/")),
            (&[("HTTP_PROXY", "proxy.test")], Some("http://proxy.test/")),
            (
                &[("HTTP_PROXY", "user@proxy.test:3128")],
                Some("http://user@proxy.test:3128/"),
            ),
        ];
        for (vars, expected) in cases {
            let proxy = proxy_from_vars(|name| {
                vars.iter()
                    .find(|(var, _)| *var == name)
                    .map(|(_, value)| value.to_string())
            });
            assert_eq!(proxy.as_ref().map(Url::as_str), expected, "{vars:?}");
        }
    }

    #[test]
    fn parse_proxy_url_trims_whitespace_and_rejects_blank_or_invalid_values() {
        for (value, expected) in [
            ("", None),
            ("   ", None),
            ("\t\n ", None),
            ("://bad", None),
            ("  ://bad  ", None),
            ("http://", None),
            ("http://proxy.test:notaport", None),
            ("  proxy.test:3128  ", Some("http://proxy.test:3128/")),
            (
                "\thttps://proxy.test:8443\n",
                Some("https://proxy.test:8443/"),
            ),
            (
                "  socks5://proxy.test:1080  ",
                Some("socks5://proxy.test:1080"),
            ),
        ] {
            assert_eq!(
                parse_proxy_url(value).as_ref().map(Url::as_str),
                expected,
                "{value:?}"
            );
        }

        let transport = Arc::new(BlockedHttpClient);
        for (address, expected) in [
            ("  proxy.test:3128  ", "http://proxy.test:3128/"),
            ("\tsocks5://proxy.test:1080\n", "socks5://proxy.test:1080"),
        ] {
            let client = HttpClientWithProxy::new(transport.clone(), Some(address.into()));
            assert_eq!(
                client.proxy().map(Url::as_str),
                Some(expected),
                "{address:?}"
            );
            let client =
                HttpClientWithUrl::new(transport.clone(), "https://api.test", Some(address.into()));
            assert_eq!(
                client.proxy().map(Url::as_str),
                Some(expected),
                "{address:?}"
            );
        }

        let env_proxy = read_proxy_from_env();
        let client = HttpClientWithProxy::new(transport.clone(), Some("   ".into()));
        assert_eq!(client.proxy(), env_proxy.as_ref());
        let client = HttpClientWithUrl::new(transport, "https://api.test", Some("   ".into()));
        assert_eq!(client.proxy(), env_proxy.as_ref());
    }

    #[test]
    fn proxy_from_vars_skips_whitespace_and_invalid_values() {
        let cases: [(&[(&str, &str)], Option<&str>); 8] = [
            (&[("ALL_PROXY", "   ")], None),
            (&[("ALL_PROXY", "://bad")], None),
            (
                &[
                    ("ALL_PROXY", "   "),
                    ("HTTPS_PROXY", "http://proxy.test:3128"),
                ],
                Some("http://proxy.test:3128/"),
            ),
            (
                &[
                    ("ALL_PROXY", "://bad"),
                    ("HTTPS_PROXY", "https://proxy.test:8443"),
                ],
                Some("https://proxy.test:8443/"),
            ),
            (
                &[
                    ("ALL_PROXY", "\t\n"),
                    ("all_proxy", "http://"),
                    ("HTTPS_PROXY", "://bad"),
                    ("HTTP_PROXY", "  proxy.test:3128  "),
                ],
                Some("http://proxy.test:3128/"),
            ),
            (
                &[
                    ("ALL_PROXY", "   "),
                    ("all_proxy", "://bad"),
                    ("HTTPS_PROXY", "http://proxy.test:notaport"),
                ],
                None,
            ),
            (
                &[("HTTPS_PROXY", "  socks5://proxy.test:1080  ")],
                Some("socks5://proxy.test:1080"),
            ),
            (
                &[
                    ("ALL_PROXY", "  http://first.test:3128  "),
                    ("HTTPS_PROXY", "http://second.test:3128"),
                ],
                Some("http://first.test:3128/"),
            ),
        ];
        for (vars, expected) in cases {
            let proxy = proxy_from_vars(|name| {
                vars.iter()
                    .find(|(var, _)| *var == name)
                    .map(|(_, value)| value.to_string())
            });
            assert_eq!(proxy.as_ref().map(Url::as_str), expected, "{vars:?}");
        }
    }

    #[test]
    fn no_proxy_from_vars_skips_empty_and_whitespace_values() {
        let cases: [(&[(&str, &str)], Option<&str>); 8] = [
            (&[], None),
            (&[("NO_PROXY", "")], None),
            (&[("NO_PROXY", "   \t\n")], None),
            (&[("NO_PROXY", "   "), ("no_proxy", "\t")], None),
            (
                &[("NO_PROXY", ""), ("no_proxy", "localhost,127.0.0.1")],
                Some("localhost,127.0.0.1"),
            ),
            (
                &[("NO_PROXY", "   "), ("no_proxy", "  .internal,localhost  ")],
                Some(".internal,localhost"),
            ),
            (
                &[("NO_PROXY", "  localhost,127.0.0.1  ")],
                Some("localhost,127.0.0.1"),
            ),
            (
                &[("NO_PROXY", "localhost,127.0.0.1"), ("no_proxy", ".other")],
                Some("localhost,127.0.0.1"),
            ),
        ];
        for (vars, expected) in cases {
            let no_proxy = no_proxy_from_vars(|name| {
                vars.iter()
                    .find(|(var, _)| *var == name)
                    .map(|(_, value)| value.to_string())
            });
            assert_eq!(no_proxy.as_deref(), expected, "{vars:?}");
        }
    }
}
