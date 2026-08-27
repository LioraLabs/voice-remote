//! The deliberately small HTTP client used between ayeaye peers.

use std::fmt;
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

const CONNECT_LIMIT: Duration = Duration::from_secs(5);
const TOTAL_LIMIT: Duration = Duration::from_secs(30);
const MAX_REPLY: usize = 32 << 20;

#[derive(Debug)]
pub struct Reply {
    pub status: u16,
    pub body: Vec<u8>,
}

#[derive(Debug)]
pub struct Unreachable(pub String);

impl fmt::Display for Unreachable {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.write_str(&self.0)
    }
}

pub async fn forward(
    base: &str,
    token: &str,
    method: &str,
    path: &str,
    body: &[u8],
) -> Result<Reply, Unreachable> {
    tokio::time::timeout(TOTAL_LIMIT, exchange(base, token, method, path, body))
        .await
        .map_err(|_| Unreachable(format!("peer did not answer within {TOTAL_LIMIT:?}")))?
}

async fn exchange(
    base: &str,
    token: &str,
    method: &str,
    path: &str,
    body: &[u8],
) -> Result<Reply, Unreachable> {
    if [base, token, method, path]
        .iter()
        .any(|text| text.chars().any(char::is_control))
    {
        return Err(Unreachable(
            "peer request contains a control character".into(),
        ));
    }
    let address = base
        .strip_prefix("http://")
        .ok_or_else(|| Unreachable("peer URL is not plain HTTP".into()))?;
    let (authority, prefix) = address.split_once('/').unwrap_or((address, ""));
    if !prefix.is_empty() {
        return Err(Unreachable("peer URL must not contain a path".into()));
    }
    let mut stream =
        tokio::time::timeout(CONNECT_LIMIT, TcpStream::connect(socket_address(authority)))
            .await
            .map_err(|_| Unreachable(format!("peer connection timed out after {CONNECT_LIMIT:?}")))?
            .map_err(|why| Unreachable(format!("peer connection failed: {why}")))?;
    let head = format!(
        "{method} {path} HTTP/1.1\r\nHost: {authority}\r\nX-Voice-Token: {token}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    stream
        .write_all(head.as_bytes())
        .await
        .map_err(|why| Unreachable(format!("peer request failed: {why}")))?;
    stream
        .write_all(body)
        .await
        .map_err(|why| Unreachable(format!("peer request failed: {why}")))?;
    let mut raw = Vec::new();
    (&mut stream)
        .take(MAX_REPLY as u64 + 1)
        .read_to_end(&mut raw)
        .await
        .map_err(|why| Unreachable(format!("peer response failed: {why}")))?;
    if raw.len() > MAX_REPLY {
        return Err(Unreachable("peer response was too large".into()));
    }
    let split = raw
        .windows(4)
        .position(|part| part == b"\r\n\r\n")
        .ok_or_else(|| Unreachable("peer returned a malformed HTTP response".into()))?;
    let status = String::from_utf8_lossy(&raw[..split])
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse().ok())
        .ok_or_else(|| Unreachable("peer returned a malformed HTTP status".into()))?;
    Ok(Reply {
        status,
        body: raw[split + 4..].to_vec(),
    })
}

fn socket_address(authority: &str) -> String {
    if authority.contains(':') && !authority.ends_with(']') {
        authority.to_string()
    } else {
        format!("{authority}:80")
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn plain_http_uses_its_default_port() {
        assert_eq!(super::socket_address("example.com"), "example.com:80");
        assert_eq!(super::socket_address("[::1]"), "[::1]:80");
        assert_eq!(
            super::socket_address("example.com:8911"),
            "example.com:8911"
        );
    }

    #[tokio::test]
    async fn peer_base_paths_are_refused() {
        let error = super::forward(
            "http://127.0.0.1:1/prefix",
            "token",
            "GET",
            "/api/pane",
            &[],
        )
        .await
        .unwrap_err();
        assert_eq!(error.0, "peer URL must not contain a path");
    }
}
