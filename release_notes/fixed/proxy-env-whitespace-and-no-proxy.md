http_client: Trim proxy addresses in `read_proxy_from_env`,
`HttpClientWithProxy::new`, and `HttpClientWithUrl::new`, and continue to later
proxy environment variables when an earlier value is blank or unparseable.
`read_no_proxy_from_env` also trims values and ignores empty or whitespace-only
`NO_PROXY` and `no_proxy` variables.
