//! Loopback HTTP proxy forwarder for `centaur-hand`.
//!
//! Binds on loopback (by default `127.0.0.1:8080`) and forwards both `CONNECT`
//! tunnels and absolute-form `http://` requests to the shared multi-tenant
//! `iron-proxy`, stripping any client-supplied `Proxy-Authorization` header and
//! injecting `Proxy-Authorization: Bearer <turn_token>` from the most recent
//! authenticated `POST /tools/{name}` call.

use std::{
    sync::{Arc, RwLock},
    time::Duration,
};

use anyhow::{Context, Result, bail};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::Semaphore,
};
use tracing::{debug, warn};

/// Cap on the incoming HTTP request line plus header block (64 KiB).
const MAX_PROXY_HEADER_BYTES: usize = 64 * 1024;
/// Maximum concurrent proxy connections handled per hand daemon.
const MAX_PROXY_CONNECTIONS: usize = 128;
/// Maximum time to wait for a client to finish sending its proxy request head.
const PROXY_HEADER_READ_TIMEOUT: Duration = Duration::from_secs(30);
/// Maximum time to establish a TCP connection to the upstream proxy.
const PROXY_CONNECT_TIMEOUT: Duration = Duration::from_secs(15);

/// Parsed `host:port` destination for the upstream multi-tenant proxy.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct UpstreamProxy {
    pub(crate) host: String,
    pub(crate) port: u16,
}

impl UpstreamProxy {
    /// Parse an upstream HTTP proxy URL (e.g. `http://codemode-iron-proxy:8080`).
    pub(crate) fn parse(raw: &str) -> Result<Self> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            bail!("egress proxy URL is empty");
        }
        let authority = if let Some(rest) = trimmed.strip_prefix("http://") {
            rest
        } else if trimmed.contains("://") {
            bail!("egress proxy URL must use the http:// scheme: {trimmed}");
        } else {
            trimmed
        };
        let authority = authority.trim_end_matches('/');
        if authority.is_empty()
            || authority.contains('/')
            || authority.contains('?')
            || authority.contains('#')
            || authority.contains('@')
            || authority.chars().any(char::is_whitespace)
        {
            bail!("invalid egress proxy URL: {trimmed}");
        }

        let (host, port_str) = if let Some(rest) = authority.strip_prefix('[') {
            let Some((ipv6, tail)) = rest.split_once(']') else {
                bail!("invalid IPv6 host in egress proxy URL: {trimmed}");
            };
            let port_str = if tail.is_empty() {
                None
            } else if let Some(port) = tail.strip_prefix(':') {
                Some(port)
            } else {
                bail!("invalid IPv6 authority in egress proxy URL: {trimmed}");
            };
            (ipv6, port_str)
        } else if let Some((host, port)) = authority.split_once(':') {
            if port.contains(':') {
                bail!("IPv6 host must be bracketed in egress proxy URL: {trimmed}");
            }
            (host, Some(port))
        } else {
            (authority, None)
        };

        if host.is_empty() {
            bail!("missing host in egress proxy URL: {trimmed}");
        }
        let port = match port_str {
            Some(port_str) => {
                let parsed: u16 = port_str
                    .parse()
                    .with_context(|| format!("invalid port in egress proxy URL: {trimmed}"))?;
                if parsed == 0 {
                    bail!("port must be non-zero in egress proxy URL: {trimmed}");
                }
                parsed
            }
            None => 80,
        };
        Ok(Self {
            host: host.to_owned(),
            port,
        })
    }
}

/// Accept loop for the loopback HTTP proxy forwarder.
pub(crate) async fn serve_proxy(
    listener: TcpListener,
    upstream: UpstreamProxy,
    egress_token: Arc<RwLock<Option<String>>>,
) {
    let permits = Arc::new(Semaphore::new(MAX_PROXY_CONNECTIONS));
    loop {
        match listener.accept().await {
            Ok((mut client, _)) => {
                let Ok(permit) = Arc::clone(&permits).try_acquire_owned() else {
                    warn!("loopback proxy concurrency limit reached");
                    tokio::spawn(async move {
                        write_error_response(
                            &mut client,
                            "503 Service Unavailable",
                            "too many proxy connections",
                        )
                        .await;
                    });
                    continue;
                };
                let upstream = upstream.clone();
                let egress_token = Arc::clone(&egress_token);
                tokio::spawn(async move {
                    let _permit = permit;
                    handle_connection(client, upstream, egress_token).await;
                });
            }
            Err(error) => {
                warn!(%error, "loopback proxy accept failed");
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }
    }
}

enum ReadHead {
    Ok { head: Vec<u8>, rest: Vec<u8> },
    Eof,
    TooLarge,
    Malformed,
    IoError,
}

async fn read_request_head(stream: &mut TcpStream) -> ReadHead {
    let mut buf = Vec::with_capacity(4096);
    let mut chunk = [0u8; 4096];
    loop {
        let search_start = buf.len().saturating_sub(3);
        let n = match stream.read(&mut chunk).await {
            Ok(0) => {
                return if buf.is_empty() {
                    ReadHead::Eof
                } else {
                    ReadHead::Malformed
                };
            }
            Ok(n) => n,
            Err(_) => return ReadHead::IoError,
        };
        buf.extend_from_slice(&chunk[..n]);
        if let Some(pos) = find_header_end(&buf[search_start..]) {
            let header_end = search_start + pos + 4;
            if header_end > MAX_PROXY_HEADER_BYTES {
                return ReadHead::TooLarge;
            }
            let rest = buf.split_off(header_end);
            // Drop trailing `\r\n\r\n` from the header block.
            buf.truncate(header_end - 4);
            return ReadHead::Ok { head: buf, rest };
        }
        if buf.len() >= MAX_PROXY_HEADER_BYTES {
            return ReadHead::TooLarge;
        }
    }
}

fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|window| window == b"\r\n\r\n")
}

async fn handle_connection(
    mut client: TcpStream,
    upstream: UpstreamProxy,
    egress_token: Arc<RwLock<Option<String>>>,
) {
    let (head, rest) =
        match tokio::time::timeout(PROXY_HEADER_READ_TIMEOUT, read_request_head(&mut client)).await
        {
            Ok(ReadHead::Ok { head, rest }) => (head, rest),
            Ok(ReadHead::Eof | ReadHead::IoError) => return,
            Ok(ReadHead::TooLarge) => {
                write_error_response(
                    &mut client,
                    "431 Request Header Fields Too Large",
                    "request headers exceed limit",
                )
                .await;
                return;
            }
            Ok(ReadHead::Malformed) => {
                write_error_response(&mut client, "400 Bad Request", "malformed proxy request")
                    .await;
                return;
            }
            Err(_) => {
                write_error_response(&mut client, "408 Request Timeout", "request header timeout")
                    .await;
                return;
            }
        };

    let Ok(head_text) = std::str::from_utf8(&head) else {
        write_error_response(&mut client, "400 Bad Request", "non-UTF-8 request headers").await;
        return;
    };

    let token = egress_token.read().expect("egress token lock").clone();
    let Some(token) = token else {
        write_error_response(
            &mut client,
            "503 Service Unavailable",
            "no egress token available",
        )
        .await;
        return;
    };

    let Ok(forwarded_head) = rewrite_request_head(head_text, &token) else {
        write_error_response(&mut client, "400 Bad Request", "malformed proxy request").await;
        return;
    };

    let mut upstream_stream = match tokio::time::timeout(
        PROXY_CONNECT_TIMEOUT,
        TcpStream::connect((upstream.host.as_str(), upstream.port)),
    )
    .await
    {
        Ok(Ok(stream)) => stream,
        Ok(Err(error)) => {
            debug!(%error, host = %upstream.host, port = upstream.port, "upstream proxy connect failed");
            write_error_response(&mut client, "502 Bad Gateway", "upstream proxy unavailable")
                .await;
            return;
        }
        Err(_) => {
            debug!(host = %upstream.host, port = upstream.port, "upstream proxy connect timed out");
            write_error_response(&mut client, "504 Gateway Timeout", "upstream proxy timeout")
                .await;
            return;
        }
    };

    if upstream_stream.write_all(&forwarded_head).await.is_err() {
        write_error_response(
            &mut client,
            "502 Bad Gateway",
            "upstream proxy write failed",
        )
        .await;
        return;
    }
    if !rest.is_empty() && upstream_stream.write_all(&rest).await.is_err() {
        return;
    }
    if upstream_stream.flush().await.is_err() {
        return;
    }

    let _ = tokio::io::copy_bidirectional(&mut client, &mut upstream_stream).await;
}

/// Rewrite the incoming HTTP proxy request head:
/// - Validates the request line and header syntax.
/// - Strips any client-supplied `Proxy-Authorization` header.
/// - For non-`CONNECT` requests, forces `Connection: close` and
///   `Proxy-Connection: close` so subsequent HTTP requests open a new
///   connection and receive fresh token injection.
/// - Injects `Proxy-Authorization: Bearer <token>`.
fn rewrite_request_head(head: &str, token: &str) -> Result<Vec<u8>> {
    if token.is_empty() || token.bytes().any(|b| b.is_ascii_control()) {
        bail!("invalid egress token");
    }
    let mut lines = head.split("\r\n");
    let request_line = lines.next().context("missing request line")?;
    if request_line.bytes().any(|b| b.is_ascii_control()) {
        bail!("control character in request line");
    }
    let mut parts = request_line.split(' ');
    let method = parts.next().filter(|s| !s.is_empty());
    let target = parts.next().filter(|s| !s.is_empty());
    let version = parts
        .next()
        .filter(|s| matches!(*s, "HTTP/1.0" | "HTTP/1.1"));
    if method.is_none() || target.is_none() || version.is_none() || parts.next().is_some() {
        bail!("invalid request line");
    }
    let is_connect = method == Some("CONNECT");

    let mut out = Vec::with_capacity(head.len() + token.len() + 96);
    out.extend_from_slice(request_line.as_bytes());
    out.extend_from_slice(b"\r\n");

    for line in lines {
        if line.bytes().any(|b| b.is_ascii_control() && b != b'\t') {
            bail!("invalid header line");
        }
        let Some((name, _)) = line.split_once(':') else {
            bail!("malformed header line");
        };
        let trimmed = name.trim();
        if trimmed.is_empty() {
            bail!("empty header name");
        }
        if trimmed.eq_ignore_ascii_case("proxy-authorization") {
            continue;
        }
        if !is_connect
            && (trimmed.eq_ignore_ascii_case("connection")
                || trimmed.eq_ignore_ascii_case("proxy-connection"))
        {
            continue;
        }
        out.extend_from_slice(line.as_bytes());
        out.extend_from_slice(b"\r\n");
    }

    if !is_connect {
        out.extend_from_slice(b"Connection: close\r\nProxy-Connection: close\r\n");
    }
    out.extend_from_slice(b"Proxy-Authorization: Bearer ");
    out.extend_from_slice(token.as_bytes());
    out.extend_from_slice(b"\r\n\r\n");
    Ok(out)
}

async fn write_error_response(stream: &mut TcpStream, status: &str, body: &str) {
    let response = format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(response.as_bytes()).await;
    let _ = stream.flush().await;
    let _ = stream.shutdown().await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn upstream_proxy_parses_urls() {
        assert_eq!(
            UpstreamProxy::parse("http://codemode-iron-proxy:8080").unwrap(),
            UpstreamProxy {
                host: "codemode-iron-proxy".to_owned(),
                port: 8080,
            }
        );
        assert_eq!(
            UpstreamProxy::parse("http://127.0.0.1:8080/").unwrap(),
            UpstreamProxy {
                host: "127.0.0.1".to_owned(),
                port: 8080,
            }
        );
        assert_eq!(
            UpstreamProxy::parse("http://proxy.internal").unwrap(),
            UpstreamProxy {
                host: "proxy.internal".to_owned(),
                port: 80,
            }
        );
        assert_eq!(
            UpstreamProxy::parse("http://[::1]:8080").unwrap(),
            UpstreamProxy {
                host: "::1".to_owned(),
                port: 8080,
            }
        );
        assert!(UpstreamProxy::parse("").is_err());
        assert!(UpstreamProxy::parse("https://proxy:8080").is_err());
        assert!(UpstreamProxy::parse("http://user:pass@proxy:8080").is_err());
        assert!(UpstreamProxy::parse("http://proxy:0").is_err());
        assert!(UpstreamProxy::parse("http://proxy:8080/path").is_err());
    }

    #[test]
    fn rewrite_strips_client_proxy_auth_and_injects_bearer() {
        let connect = rewrite_request_head(
            "CONNECT example.com:443 HTTP/1.1\r\nHost: example.com:443\r\nProxy-Authorization: Basic evil\r\nUser-Agent: curl/8",
            "tok-123",
        )
        .unwrap();
        let text = String::from_utf8(connect).unwrap();
        assert!(!text.contains("Basic evil"), "{text}");
        assert!(
            text.contains("Proxy-Authorization: Bearer tok-123\r\n\r\n"),
            "{text}"
        );
        assert!(!text.contains("Connection: close"), "{text}");

        let plain = rewrite_request_head(
            "GET http://example.com/a HTTP/1.1\r\nHost: example.com\r\nProxy-Connection: keep-alive\r\nConnection: keep-alive\r\nproxy-authorization: Bearer forged",
            "tok-456",
        )
        .unwrap();
        let text = String::from_utf8(plain).unwrap();
        assert!(!text.contains("forged"), "{text}");
        assert!(!text.contains("keep-alive"), "{text}");
        assert!(text.contains("Connection: close\r\n"), "{text}");
        assert!(text.contains("Proxy-Connection: close\r\n"), "{text}");
        assert!(
            text.contains("Proxy-Authorization: Bearer tok-456\r\n\r\n"),
            "{text}"
        );
    }

    #[test]
    fn rewrite_rejects_bare_cr_lf_and_control_chars_in_request_line() {
        for bad in [
            "GET http://example.com/a\rHTTP/1.1\r\nHost: example.com",
            "GET http://example.com/a\nHTTP/1.1\r\nHost: example.com",
            "GET http://example.com/a HTTP/1.1\rX-Injected: 1\r\nHost: example.com",
            "GET http://example.com/a HTTP/1.1\nX-Injected: 1\r\nHost: example.com",
            "GET http://example.com/a\x00 HTTP/1.1\r\nHost: example.com",
            "GET\thttp://example.com/a HTTP/1.1\r\nHost: example.com",
            "GET http://example.com/a\x7f HTTP/1.1\r\nHost: example.com",
        ] {
            assert!(
                rewrite_request_head(bad, "tok-1").is_err(),
                "expected rejection for {bad:?}"
            );
        }
    }

    #[test]
    fn rewrite_requires_exact_http_1_0_or_1_1_and_case_sensitive_connect() {
        for bad_version in [
            "GET http://example.com/a HTTP/2.0\r\nHost: example.com",
            "GET http://example.com/a HTTP/1.2\r\nHost: example.com",
            "GET http://example.com/a HTTP/1.10\r\nHost: example.com",
            "GET http://example.com/a HTTP/1.\r\nHost: example.com",
            "GET http://example.com/a HTTP/0.9\r\nHost: example.com",
            "GET http://example.com/a HTTP/1.1extra\r\nHost: example.com",
        ] {
            assert!(
                rewrite_request_head(bad_version, "tok-1").is_err(),
                "expected version rejection for {bad_version:?}"
            );
        }

        // HTTP/1.0 and HTTP/1.1 are accepted.
        assert!(
            rewrite_request_head(
                "GET http://example.com/a HTTP/1.0\r\nHost: example.com",
                "tok-1"
            )
            .is_ok()
        );
        assert!(
            rewrite_request_head(
                "CONNECT example.com:443 HTTP/1.0\r\nHost: example.com:443",
                "tok-1"
            )
            .is_ok()
        );

        // Lowercase "connect" is NOT matched as CONNECT, so Connection: close is forced.
        let lower = rewrite_request_head(
            "connect example.com:443 HTTP/1.1\r\nHost: example.com:443",
            "tok-1",
        )
        .unwrap();
        let text = String::from_utf8(lower).unwrap();
        assert!(text.contains("Connection: close\r\n"), "{text}");
        assert!(text.contains("Proxy-Connection: close\r\n"), "{text}");
    }
}
