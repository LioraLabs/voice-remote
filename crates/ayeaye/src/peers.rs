//! The deliberately small HTTP client used between ayeaye peers.

use std::fmt;
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;

use axum::http::HeaderValue;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

const CONNECT_LIMIT: Duration = Duration::from_secs(5);
const TOTAL_LIMIT: Duration = Duration::from_secs(30);
const MAX_REPLY: usize = 32 << 20;
const MAX_HEADERS: usize = 64 << 10;

#[derive(Debug)]
pub struct Reply {
    pub status: u16,
    pub content_type: Option<HeaderValue>,
    pub content_disposition: Option<HeaderValue>,
    pub x_content_type_options: Option<HeaderValue>,
    pub content_security_policy: Option<HeaderValue>,
    pub body: Vec<u8>,
}

pub struct StreamingReply {
    pub status: u16,
    pub content_type: Option<String>,
    pub accel_buffering: Option<String>,
    pub body: PeerBody,
}

pub struct PeerBody {
    stream: TcpStream,
    buffered: Vec<u8>,
    framing: Framing,
}

enum Framing {
    Close,
    Chunked(Chunk),
    Done,
}

enum Chunk {
    Size,
    Data(usize),
    End,
    Trailers,
}

impl futures_core::Stream for PeerBody {
    type Item = Result<Vec<u8>, std::io::Error>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        loop {
            match self.framing {
                Framing::Close if !self.buffered.is_empty() => {
                    return Poll::Ready(Some(Ok(std::mem::take(&mut self.buffered))));
                }
                Framing::Chunked(_) => match self.chunk() {
                    Ok(Some(bytes)) => return Poll::Ready(Some(Ok(bytes))),
                    Err(error) => {
                        self.framing = Framing::Done;
                        return Poll::Ready(Some(Err(error)));
                    }
                    Ok(None) => {}
                },
                Framing::Done => return Poll::Ready(None),
                Framing::Close => {}
            }
            let mut bytes = [0; 8192];
            let mut read = tokio::io::ReadBuf::new(&mut bytes);
            match Pin::new(&mut self.stream).poll_read(cx, &mut read) {
                Poll::Ready(Ok(())) if read.filled().is_empty() => {
                    if matches!(self.framing, Framing::Chunked(_)) {
                        self.framing = Framing::Done;
                        return Poll::Ready(Some(Err(invalid_chunk("incomplete chunked body"))));
                    }
                    self.framing = Framing::Done;
                    return Poll::Ready(None);
                }
                Poll::Ready(Ok(())) => self.buffered.extend_from_slice(read.filled()),
                Poll::Ready(Err(error)) => {
                    self.framing = Framing::Done;
                    return Poll::Ready(Some(Err(error)));
                }
                Poll::Pending => return Poll::Pending,
            }
        }
    }
}

impl PeerBody {
    fn chunk(&mut self) -> std::io::Result<Option<Vec<u8>>> {
        loop {
            match self.framing {
                Framing::Chunked(Chunk::Size) => {
                    let Some(end) = self.buffered.windows(2).position(|part| part == b"\r\n")
                    else {
                        return Ok(None);
                    };
                    let size = std::str::from_utf8(&self.buffered[..end])
                        .ok()
                        .and_then(|line| line.split(';').next())
                        .and_then(|size| usize::from_str_radix(size.trim(), 16).ok())
                        .ok_or_else(|| invalid_chunk("invalid chunk size"))?;
                    self.buffered.drain(..end + 2);
                    self.framing = Framing::Chunked(if size == 0 {
                        Chunk::Trailers
                    } else {
                        Chunk::Data(size)
                    });
                }
                Framing::Chunked(Chunk::Data(remaining)) if !self.buffered.is_empty() => {
                    let take = remaining.min(self.buffered.len());
                    let bytes = self.buffered.drain(..take).collect();
                    self.framing = Framing::Chunked(if take == remaining {
                        Chunk::End
                    } else {
                        Chunk::Data(remaining - take)
                    });
                    return Ok(Some(bytes));
                }
                Framing::Chunked(Chunk::Data(_)) => return Ok(None),
                Framing::Chunked(Chunk::End) => {
                    if self.buffered.len() < 2 {
                        return Ok(None);
                    }
                    if &self.buffered[..2] != b"\r\n" {
                        return Err(invalid_chunk("chunk missing terminator"));
                    }
                    self.buffered.drain(..2);
                    self.framing = Framing::Chunked(Chunk::Size);
                }
                Framing::Chunked(Chunk::Trailers) => {
                    let Some(end) = self.buffered.windows(2).position(|part| part == b"\r\n")
                    else {
                        return Ok(None);
                    };
                    self.buffered.drain(..end + 2);
                    if end == 0 {
                        self.framing = Framing::Done;
                        return Ok(None);
                    }
                }
                _ => return Ok(None),
            }
        }
    }
}

fn invalid_chunk(message: &str) -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::InvalidData, message)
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

pub async fn stream(
    base: &str,
    token: &str,
    method: &str,
    path: &str,
) -> Result<StreamingReply, Unreachable> {
    let mut stream = connect(base, token, method, path, &[]).await?;
    let mut raw = Vec::new();
    let split = loop {
        if let Some(split) = raw.windows(4).position(|part| part == b"\r\n\r\n") {
            break split;
        }
        if raw.len() > MAX_HEADERS {
            return Err(Unreachable("peer returned oversized HTTP headers".into()));
        }
        let read = stream
            .read_buf(&mut raw)
            .await
            .map_err(|why| Unreachable(format!("peer response failed: {why}")))?;
        if read == 0 {
            return Err(Unreachable(
                "peer returned a malformed HTTP response".into(),
            ));
        }
    };
    let head = String::from_utf8_lossy(&raw[..split]);
    let status = status(&head)?;
    let header = |name: &str| {
        head.lines().skip(1).find_map(|line| {
            let (key, value) = line.split_once(':')?;
            key.eq_ignore_ascii_case(name)
                .then(|| value.trim().to_owned())
        })
    };
    let chunked = header("transfer-encoding").is_some_and(|value| {
        value
            .split(',')
            .any(|coding| coding.trim().eq_ignore_ascii_case("chunked"))
    });
    Ok(StreamingReply {
        status,
        content_type: header("content-type"),
        accel_buffering: header("x-accel-buffering"),
        body: PeerBody {
            stream,
            buffered: raw[split + 4..].to_vec(),
            framing: if chunked {
                Framing::Chunked(Chunk::Size)
            } else {
                Framing::Close
            },
        },
    })
}

async fn exchange(
    base: &str,
    token: &str,
    method: &str,
    path: &str,
    body: &[u8],
) -> Result<Reply, Unreachable> {
    let mut stream = connect(base, token, method, path, body).await?;
    let mut raw = Vec::new();
    (&mut stream)
        .take(MAX_REPLY as u64 + 1)
        .read_to_end(&mut raw)
        .await
        .map_err(|why| Unreachable(format!("peer response failed: {why}")))?;
    if raw.len() > MAX_REPLY {
        return Err(Unreachable("peer response was too large".into()));
    }
    reply(&raw)
}

fn reply(raw: &[u8]) -> Result<Reply, Unreachable> {
    let split = raw
        .windows(4)
        .position(|part| part == b"\r\n\r\n")
        .ok_or_else(|| Unreachable("peer returned a malformed HTTP response".into()))?;
    if split > MAX_HEADERS {
        return Err(Unreachable("peer returned oversized HTTP headers".into()));
    }
    let head = &raw[..split];
    let mut reply = Reply {
        status: status(&String::from_utf8_lossy(head))?,
        content_type: None,
        content_disposition: None,
        x_content_type_options: None,
        content_security_policy: None,
        body: raw[split + 4..].to_vec(),
    };
    for line in head.split(|byte| *byte == b'\n').skip(1) {
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        let Some(split) = line.iter().position(|byte| *byte == b':') else {
            continue;
        };
        let (name, value) = (&line[..split], line[split + 1..].trim_ascii());
        let target = if name.eq_ignore_ascii_case(b"content-type") {
            &mut reply.content_type
        } else if name.eq_ignore_ascii_case(b"content-disposition") {
            &mut reply.content_disposition
        } else if name.eq_ignore_ascii_case(b"x-content-type-options") {
            &mut reply.x_content_type_options
        } else if name.eq_ignore_ascii_case(b"content-security-policy") {
            &mut reply.content_security_policy
        } else {
            continue;
        };
        if target.is_none() {
            *target = Some(
                HeaderValue::from_bytes(value)
                    .map_err(|_| Unreachable("peer returned invalid HTTP headers".into()))?,
            );
        }
    }
    Ok(reply)
}

async fn connect(
    base: &str,
    token: &str,
    method: &str,
    path: &str,
    body: &[u8],
) -> Result<TcpStream, Unreachable> {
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
    Ok(stream)
}

fn status(head: &str) -> Result<u16, Unreachable> {
    head.lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse().ok())
        .ok_or_else(|| Unreachable("peer returned a malformed HTTP status".into()))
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

    #[test]
    fn reply_keeps_only_valid_preview_headers() {
        let reply = super::reply(
            b"HTTP/1.1 200 OK\r\nContent-Type: image/png\r\nContent-Disposition: inline\r\nX-Content-Type-Options: nosniff\r\nContent-Security-Policy: sandbox; default-src 'none'\r\nSet-Cookie: nope\r\n\r\nbytes",
        )
        .unwrap();
        assert_eq!(reply.content_type.unwrap(), "image/png");
        assert_eq!(reply.content_disposition.unwrap(), "inline");
        assert_eq!(reply.x_content_type_options.unwrap(), "nosniff");
        assert_eq!(
            reply.content_security_policy.unwrap(),
            "sandbox; default-src 'none'"
        );
        assert_eq!(reply.body, b"bytes");

        let error =
            super::reply(b"HTTP/1.1 200 OK\r\nContent-Type: image/png\x01\r\n\r\n").unwrap_err();
        assert_eq!(error.0, "peer returned invalid HTTP headers");

        let mut oversized = b"HTTP/1.1 200 OK\r\nX: ".to_vec();
        oversized.extend(std::iter::repeat_n(b'x', super::MAX_HEADERS));
        oversized.extend(b"\r\n\r\n");
        let error = super::reply(&oversized).unwrap_err();
        assert_eq!(error.0, "peer returned oversized HTTP headers");
    }
}
