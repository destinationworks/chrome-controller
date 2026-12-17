//! HTTP loopback client for relay fallback and explicit HTTP_PORT / CHROME_CONTROLLER_URL routing.

use crate::discovery::{normalize_instance_name, read_discovery, validate_relay_api_key};
use crate::error::ControllerError;
use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper::{Method, Request, StatusCode};
use hyper_util::rt::TokioIo;
use serde_json::{Map, Value};
use std::net::SocketAddr;
use std::time::Duration;
use tokio::net::TcpStream;
use url::Url;

pub const DEFAULT_HTTP_PORT: u16 = 8898;
pub const DEFAULT_BASE_URL: &str = "http://127.0.0.1:8898";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RelayClientConfig {
    pub base_url: String,
    pub http_port: u16,
    pub api_key: String,
}

fn non_empty_env(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

pub fn parse_relay_port(value: Option<&str>, fallback: u16) -> Result<u16, ControllerError> {
    let Some(raw) = value else {
        return Ok(fallback);
    };
    let port: u16 = raw.trim().parse().map_err(|_| {
        ControllerError::InvalidInput(
            "Chrome Controller relay HTTP port must be an integer from 1 to 65535".to_string(),
        )
    })?;
    if port == 0 {
        return Err(ControllerError::InvalidInput(
            "Chrome Controller relay HTTP port must be an integer from 1 to 65535".to_string(),
        ));
    }
    Ok(port)
}

/// Validates that an explicit relay URL is unauthenticated HTTP pointing to loopback.
pub fn validate_loopback_relay_url(value: &str) -> Result<(String, u16), ControllerError> {
    let parsed = Url::parse(value).map_err(|e| {
        ControllerError::InvalidInput(format!("Invalid Chrome Controller relay URL: {e}"))
    })?;
    let host = parsed.host_str().unwrap_or("").to_ascii_lowercase();
    let loopback = matches!(host.as_str(), "127.0.0.1" | "localhost" | "[::1]" | "::1");
    if parsed.scheme() != "http"
        || !loopback
        || !parsed.username().is_empty()
        || parsed.password().is_some()
    {
        return Err(ControllerError::InvalidInput(
            "Chrome Controller relay URL must be an unauthenticated HTTP loopback URL".to_string(),
        ));
    }
    let port = parsed.port_or_known_default().unwrap_or(80);
    let normalized = parsed.as_str().trim_end_matches('/').to_string();
    Ok((normalized, port))
}

/// Resolves relay config for MCP (`HTTP_PORT`, `API_KEY`, private discovery file).
pub fn resolve_mcp_relay_config() -> Result<RelayClientConfig, ControllerError> {
    let instance_raw =
        non_empty_env("CHROME_CONTROLLER_INSTANCE").unwrap_or_else(|| "default".into());
    let instance = normalize_instance_name(&instance_raw).map_err(ControllerError::InvalidInput)?;
    let discovery = read_discovery(&instance);

    if let Some(raw_key) = non_empty_env("API_KEY") {
        let http_port = parse_relay_port(
            non_empty_env("HTTP_PORT").as_deref(),
            discovery
                .as_ref()
                .map_or(DEFAULT_HTTP_PORT, |d| d.http_port),
        )?;
        let api_key = validate_relay_api_key(&raw_key).map_err(ControllerError::InvalidInput)?;
        return Ok(RelayClientConfig {
            base_url: format!("http://127.0.0.1:{http_port}"),
            http_port,
            api_key,
        });
    }

    if let Some(raw_port) = non_empty_env("HTTP_PORT") {
        let http_port = parse_relay_port(Some(&raw_port), DEFAULT_HTTP_PORT)?;
        if let Some(d) = discovery {
            if d.http_port == http_port {
                return Ok(RelayClientConfig {
                    base_url: format!("http://127.0.0.1:{http_port}"),
                    http_port,
                    api_key: d.api_key,
                });
            }
        }
        return Err(ControllerError::Relay(
            "RELAY_CONFIG_UNAVAILABLE: HTTP_PORT requires API_KEY or a matching private discovery file"
                .to_string(),
        ));
    }

    if let Some(d) = discovery {
        return Ok(RelayClientConfig {
            base_url: format!("http://127.0.0.1:{}", d.http_port),
            http_port: d.http_port,
            api_key: d.api_key,
        });
    }

    Err(ControllerError::Relay(
        "RELAY_CONFIG_UNAVAILABLE: no private Chrome Controller discovery file or explicit API_KEY is available"
            .to_string(),
    ))
}

/// Resolves relay config for the Pi bridge (`CHROME_CONTROLLER_URL`, `CHROME_CONTROLLER_API_KEY`, `HTTP_PORT`, `API_KEY`, discovery).
pub fn resolve_pi_relay_config() -> Result<RelayClientConfig, ControllerError> {
    let instance_raw =
        non_empty_env("CHROME_CONTROLLER_INSTANCE").unwrap_or_else(|| "default".into());
    let instance = normalize_instance_name(&instance_raw).map_err(ControllerError::InvalidInput)?;
    let discovery = read_discovery(&instance);

    let explicit_url = non_empty_env("CHROME_CONTROLLER_URL")
        .or_else(|| non_empty_env("HTTP_PORT").map(|p| format!("http://127.0.0.1:{p}")));
    let explicit_key =
        non_empty_env("CHROME_CONTROLLER_API_KEY").or_else(|| non_empty_env("API_KEY"));

    if explicit_url.is_some() || explicit_key.is_some() {
        let target_url = explicit_url.as_deref().unwrap_or(DEFAULT_BASE_URL);
        let (normalized_url, port) = validate_loopback_relay_url(target_url)?;
        if let Some(key) = explicit_key {
            let valid_key = validate_relay_api_key(&key).map_err(ControllerError::InvalidInput)?;
            return Ok(RelayClientConfig {
                base_url: normalized_url,
                http_port: port,
                api_key: valid_key,
            });
        }
        if let Some(d) = discovery {
            if normalized_url == format!("http://127.0.0.1:{}", d.http_port) {
                return Ok(RelayClientConfig {
                    base_url: normalized_url,
                    http_port: d.http_port,
                    api_key: d.api_key,
                });
            }
        }
        return Err(ControllerError::Relay(
            "RELAY_CONFIG_UNAVAILABLE: an explicit relay URL requires CHROME_CONTROLLER_API_KEY"
                .to_string(),
        ));
    }

    if let Some(d) = discovery {
        return Ok(RelayClientConfig {
            base_url: format!("http://127.0.0.1:{}", d.http_port),
            http_port: d.http_port,
            api_key: d.api_key,
        });
    }

    Err(ControllerError::Relay(
        "RELAY_CONFIG_UNAVAILABLE: no private Chrome Controller discovery file or explicit relay credentials are available"
            .to_string(),
    ))
}

/// Sends a POST JSON command to the local HTTP relay and returns the raw JSON body object.
pub async fn send_relay_http_request(
    config: &RelayClientConfig,
    payload: &Value,
    timeout_ms: u64,
) -> Result<(StatusCode, Map<String, Value>), ControllerError> {
    let parsed_url = Url::parse(&config.base_url).map_err(|e| {
        ControllerError::InvalidInput(format!("Invalid relay URL {}: {e}", config.base_url))
    })?;
    let path_and_query = match parsed_url.query() {
        Some(q) => format!("{}?{q}", parsed_url.path()),
        None => parsed_url.path().to_string(),
    };
    let uri = if path_and_query.is_empty() {
        "/".to_string()
    } else {
        path_and_query
    };
    let body_bytes = serde_json::to_vec(payload)?;
    send_loopback_http_json(
        config,
        &parsed_url,
        Method::POST,
        &uri,
        Some(body_bytes),
        timeout_ms,
    )
    .await
}

/// Sends a GET request to `/health` on the local HTTP relay.
pub async fn get_relay_health(
    config: &RelayClientConfig,
    timeout_ms: u64,
) -> Result<(StatusCode, Map<String, Value>), ControllerError> {
    let parsed_url = Url::parse(&config.base_url).map_err(|e| {
        ControllerError::InvalidInput(format!("Invalid relay URL {}: {e}", config.base_url))
    })?;
    send_loopback_http_json(
        config,
        &parsed_url,
        Method::GET,
        "/health",
        None,
        timeout_ms,
    )
    .await
}

async fn send_loopback_http_json(
    config: &RelayClientConfig,
    parsed_url: &Url,
    method: Method,
    uri: &str,
    body_bytes: Option<Vec<u8>>,
    timeout_ms: u64,
) -> Result<(StatusCode, Map<String, Value>), ControllerError> {
    let host = parsed_url.host_str().unwrap_or("127.0.0.1");
    let port = parsed_url
        .port_or_known_default()
        .unwrap_or(config.http_port);
    let addr = resolve_loopback_addr(host, port)?;

    let io_future = async {
        let stream = TcpStream::connect(addr)
            .await
            .map_err(|e| ControllerError::Relay(format!("HTTP relay connect error: {e}")))?;
        let io = TokioIo::new(stream);
        let (mut sender, conn) = hyper::client::conn::http1::handshake(io)
            .await
            .map_err(|e| ControllerError::Relay(format!("HTTP relay handshake error: {e}")))?;
        tokio::spawn(async move {
            let _ = conn.await;
        });

        let authority = if host.contains(':') && !host.starts_with('[') {
            format!("[{host}]:{port}")
        } else {
            format!("{host}:{port}")
        };
        let mut builder = Request::builder()
            .method(method)
            .uri(uri)
            .header(hyper::header::HOST, &authority)
            .header("x-api-key", &config.api_key);
        let body = if let Some(bytes) = body_bytes {
            builder = builder.header(hyper::header::CONTENT_TYPE, "application/json");
            Full::new(Bytes::from(bytes))
        } else {
            Full::new(Bytes::new())
        };
        let req = builder.body(body).map_err(|e| {
            ControllerError::Relay(format!("Failed building relay HTTP request: {e}"))
        })?;

        let resp = sender
            .send_request(req)
            .await
            .map_err(|e| ControllerError::Relay(format!("HTTP relay request error: {e}")))?;
        let status = resp.status();
        let bytes = resp
            .into_body()
            .collect()
            .await
            .map_err(|e| ControllerError::Relay(format!("HTTP relay body error: {e}")))?
            .to_bytes();
        let parsed: Value = serde_json::from_slice(&bytes)
            .map_err(|e| ControllerError::Relay(format!("Failed to parse response: {e}")))?;
        let Value::Object(map) = parsed else {
            return Err(ControllerError::Relay(
                "Relay returned malformed non-object JSON".to_string(),
            ));
        };
        Ok((status, map))
    };

    tokio::time::timeout(Duration::from_millis(timeout_ms), io_future)
        .await
        .map_err(|_| {
            ControllerError::Relay(format!("HTTP relay request timed out after {timeout_ms}ms"))
        })?
}

fn resolve_loopback_addr(host: &str, port: u16) -> Result<SocketAddr, ControllerError> {
    let clean = host.trim_matches(['[', ']']);
    if clean == "127.0.0.1" || clean.eq_ignore_ascii_case("localhost") {
        Ok(SocketAddr::from(([127, 0, 0, 1], port)))
    } else if clean == "::1" {
        Ok(SocketAddr::from(([0, 0, 0, 0, 0, 0, 0, 1], port)))
    } else {
        Err(ControllerError::InvalidInput(
            "Chrome Controller relay URL must be an unauthenticated HTTP loopback URL".to_string(),
        ))
    }
}
