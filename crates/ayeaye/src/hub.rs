//! The hub's one long-lived overview subscription per spoke.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use ayeaye_core::http::route::EVENTS;
use ayeaye_core::overview::Host;
use ayeaye_core::peer::{HostName, PaneId, Transport};
use futures_core::Stream;

use crate::config::Settings;

const RETRY_MIN: Duration = Duration::from_secs(1);
const RETRY_MAX: Duration = Duration::from_secs(30);
const HEADER_LIMIT: Duration = Duration::from_secs(5);
const EVENT_LIMIT: Duration = Duration::from_secs(5);
const MAX_EVENT: usize = 1 << 20;

#[derive(Default)]
pub struct Hub {
    started: AtomicBool,
    hosts: Mutex<Vec<Host>>,
}

impl Hub {
    pub fn new() -> Hub {
        Hub::default()
    }

    /// Start exactly one subscriber for every configured spoke.
    pub fn start(self: &Arc<Hub>, settings: Arc<Settings>) {
        if self.started.swap(true, Ordering::AcqRel) {
            return;
        }
        for peer in settings.peers.peers() {
            let (name, Some(Transport::Http(base))) = (peer.name().clone(), peer.transport())
            else {
                continue;
            };
            self.hosts
                .lock()
                .unwrap_or_else(|held| held.into_inner())
                .push(Host {
                    name: name.as_str().to_string(),
                    panes: Vec::new(),
                    error: Some("connecting".into()),
                });
            let hub = Arc::downgrade(self);
            let token = settings.token.clone();
            let base = base.clone();
            tokio::spawn(async move { Hub::watch(hub, name, base, token).await });
        }
    }

    pub fn hosts(&self) -> Vec<Host> {
        self.hosts
            .lock()
            .unwrap_or_else(|held| held.into_inner())
            .clone()
    }

    async fn watch(hub: Weak<Hub>, name: HostName, base: String, token: String) {
        let mut retry = RETRY_MIN;
        loop {
            match Hub::subscribe(&hub, &name, &base, &token).await {
                Ok(fresh) => {
                    if fresh {
                        retry = RETRY_MIN;
                    }
                    if let Some(hub) = hub.upgrade() {
                        hub.failed(name.as_str(), "peer event stream ended");
                    } else {
                        return;
                    }
                }
                Err(why) => {
                    if let Some(hub) = hub.upgrade() {
                        hub.failed(name.as_str(), &why);
                    } else {
                        return;
                    }
                }
            }
            tokio::time::sleep(retry).await;
            retry = (retry * 2).min(RETRY_MAX);
        }
    }

    async fn subscribe(
        hub: &Weak<Hub>,
        name: &HostName,
        base: &str,
        token: &str,
    ) -> Result<bool, String> {
        Self::subscribe_with_limits(hub, name, base, token, HEADER_LIMIT, EVENT_LIMIT).await
    }

    async fn subscribe_with_limits(
        hub: &Weak<Hub>,
        name: &HostName,
        base: &str,
        token: &str,
        header_limit: Duration,
        event_limit: Duration,
    ) -> Result<bool, String> {
        let mut reply = tokio::time::timeout(
            header_limit,
            crate::peers::stream(base, token, "GET", EVENTS),
        )
        .await
        .map_err(|_| "peer response headers timed out".to_string())?
        .map_err(|why| why.to_string())?;
        if reply.status != 200 {
            return Err(format!("peer answered HTTP {}", reply.status));
        }
        let mut pending = Vec::new();
        let mut fresh = false;
        while let Some(chunk) = tokio::time::timeout(
            event_limit,
            std::future::poll_fn(|cx| std::pin::Pin::new(&mut reply.body).poll_next(cx)),
        )
        .await
        .map_err(|_| "peer event stream went quiet".to_string())?
        {
            let chunk = chunk.map_err(|why| format!("peer event stream failed: {why}"))?;
            pending.extend_from_slice(&chunk);
            while let Some(end) = pending.windows(2).position(|part| part == b"\n\n") {
                if end + 2 > MAX_EVENT {
                    return Err("peer event is too large".into());
                }
                let event = pending.drain(..end + 2).collect::<Vec<_>>();
                let event = std::str::from_utf8(&event)
                    .map_err(|_| "peer event is not UTF-8".to_string())?;
                let Some(hub) = hub.upgrade() else {
                    return Ok(fresh);
                };
                fresh |= hub.event(name, event)?;
            }
            if pending.len() > MAX_EVENT {
                return Err("peer event is too large".into());
            }
        }
        Ok(fresh)
    }

    fn event(&self, expected: &HostName, event: &str) -> Result<bool, String> {
        let mut snapshot = false;
        let mut data = String::new();
        for line in event.lines() {
            if line == "event: snapshot" {
                snapshot = true;
            } else if let Some(line) = line.strip_prefix("data: ") {
                data.push_str(line);
            }
        }
        if !snapshot {
            return Ok(false);
        }
        let body: serde_json::Value = serde_json::from_str(&data)
            .map_err(|why| format!("peer sent invalid overview: {why}"))?;
        let host = body
            .get("host")
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| "peer overview has no host".to_string())
            .and_then(|host| {
                HostName::new(host).map_err(|_| "peer overview named an invalid host".to_string())
            })?;
        if !host.as_str().eq_ignore_ascii_case(expected.as_str()) {
            return Err("peer overview named a different host".into());
        }
        let panes = body
            .get("panes")
            .and_then(serde_json::Value::as_array)
            .ok_or_else(|| "peer overview has no pane array".to_string())?
            .iter()
            .map(|pane| {
                pane.get("id")
                    .and_then(serde_json::Value::as_str)
                    .and_then(|id| PaneId::parse(id).ok())
                    .is_some_and(|id| id.host().as_str().eq_ignore_ascii_case(expected.as_str()))
            })
            .collect::<Vec<_>>();
        if panes.iter().any(|valid| !valid) {
            return Err("peer overview carried a pane for a different host".into());
        }
        let panes = body
            .get("panes")
            .and_then(serde_json::Value::as_array)
            .expect("the array was checked above")
            .iter()
            .map(serde_json::Value::to_string)
            .collect();
        let mut hosts = self.hosts.lock().unwrap_or_else(|held| held.into_inner());
        if let Some(host) = hosts
            .iter_mut()
            .find(|host| host.name.eq_ignore_ascii_case(expected.as_str()))
        {
            host.panes = panes;
            host.error = body
                .get("error")
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned);
        }
        Ok(true)
    }

    fn failed(&self, name: &str, why: &str) {
        if let Some(host) = self
            .hosts
            .lock()
            .unwrap_or_else(|held| held.into_inner())
            .iter_mut()
            .find(|host| host.name.eq_ignore_ascii_case(name))
        {
            host.panes.clear();
            host.error = Some(why.to_string());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Host, Hub, MAX_EVENT};
    use ayeaye_core::peer::HostName;
    use std::sync::Arc;
    use std::time::Duration;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    fn spoke_name() -> HostName {
        HostName::new("spoke").unwrap()
    }

    fn hub() -> Hub {
        Hub {
            started: Default::default(),
            hosts: std::sync::Mutex::new(vec![Host {
                name: "spoke".into(),
                panes: Vec::new(),
                error: Some("connecting".into()),
            }]),
        }
    }

    #[test]
    fn a_snapshot_replaces_stale_cards_and_a_disconnect_removes_them() {
        let hub = hub();
        assert!(
            hub.event(
                &spoke_name(),
                "event: snapshot\ndata: {\"host\":\"spoke\",\"panes\":[{\"id\":\"spoke/%1\"}]}\n\n",
            )
            .unwrap()
        );
        assert_eq!(hub.hosts()[0].panes, [r#"{"id":"spoke/%1"}"#]);
        assert_eq!(hub.hosts()[0].error, None);
        hub.failed("spoke", "peer connection failed: refused");
        assert!(hub.hosts()[0].panes.is_empty());
        assert_eq!(
            hub.hosts()[0].error.as_deref(),
            Some("peer connection failed: refused")
        );
        assert!(
            hub.event(
                &spoke_name(),
                "event: snapshot\ndata: {\"host\":\"spoke\",\"panes\":[{\"id\":\"spoke/%2\"}]}\n\n",
            )
            .unwrap()
        );
        assert_eq!(hub.hosts()[0].panes, [r#"{"id":"spoke/%2"}"#]);
        assert_eq!(hub.hosts()[0].error, None);
    }

    #[test]
    fn a_spoke_cannot_claim_another_hosts_pane() {
        let error = hub()
            .event(
                &spoke_name(),
                "event: snapshot\ndata: {\"host\":\"spoke\",\"panes\":[{\"id\":\"hub/%1\"}]}\n\n",
            )
            .unwrap_err();
        assert_eq!(error, "peer overview carried a pane for a different host");
    }

    #[tokio::test]
    async fn a_dropped_hub_ends_its_watch() {
        let hub = Arc::new(hub());
        let watch = Hub::watch(
            Arc::downgrade(&hub),
            spoke_name(),
            "http://127.0.0.1:0".into(),
            "shared-secret".into(),
        );
        drop(hub);
        tokio::time::timeout(Duration::from_secs(1), watch)
            .await
            .expect("a dropped hub ends its watch");
    }

    #[test]
    fn a_snapshot_uses_qualified_case_insensitive_pane_ids() {
        let hub = hub();
        assert!(
            hub.event(
                &spoke_name(),
                "event: snapshot\ndata: {\"host\":\"SPOKE\",\"panes\":[{\"id\":\"SpOkE/%1\"}]}\n\n",
            )
            .unwrap()
        );
        let error = hub
            .event(
                &spoke_name(),
                "event: snapshot\ndata: {\"host\":\"spoke\",\"panes\":[{\"id\":\"spoke/\"}]}\n\n",
            )
            .unwrap_err();
        assert_eq!(error, "peer overview carried a pane for a different host");
    }

    #[tokio::test]
    async fn a_spoke_snapshot_is_an_authenticated_event_subscription() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let spoke = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = [0; 1024];
            let read = stream.read(&mut request).await.unwrap();
            let request = String::from_utf8_lossy(&request[..read]);
            assert!(request.starts_with("GET /api/events HTTP/1.1\r\n"));
            assert!(request.contains("\r\nX-Voice-Token: shared-secret\r\n"));
            let body =
                "event: snapshot\ndata: {\"host\":\"spoke\",\"panes\":[{\"id\":\"spoke/%1\"}]}\n\n";
            stream
                .write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();
        });
        let hub = Arc::new(hub());
        let watch = Arc::downgrade(&hub);
        assert!(
            Hub::subscribe(
                &watch,
                &spoke_name(),
                &format!("http://{address}"),
                "shared-secret"
            )
            .await
            .unwrap()
        );
        spoke.await.unwrap();
        assert_eq!(hub.hosts()[0].panes, [r#"{"id":"spoke/%1"}"#]);
    }

    #[tokio::test]
    async fn split_unicode_event_bytes_are_decoded_only_after_the_frame() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let spoke = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = [0; 1024];
            assert_ne!(stream.read(&mut request).await.unwrap(), 0);
            let body = "event: snapshot\ndata: {\"host\":\"spoke\",\"panes\":[{\"id\":\"spoke/%1\",\"last\":\"café\"}]}\n\n";
            let split = body.find('é').unwrap() + 1;
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n")
                .await
                .unwrap();
            for bytes in [&body.as_bytes()[..split], &body.as_bytes()[split..]] {
                stream
                    .write_all(format!("{:X}\r\n", bytes.len()).as_bytes())
                    .await
                    .unwrap();
                stream.write_all(bytes).await.unwrap();
                stream.write_all(b"\r\n").await.unwrap();
            }
            stream.write_all(b"0\r\n\r\n").await.unwrap();
        });
        let hub = Arc::new(hub());
        let watch = Arc::downgrade(&hub);
        assert!(
            Hub::subscribe(
                &watch,
                &spoke_name(),
                &format!("http://{address}"),
                "shared-secret"
            )
            .await
            .unwrap()
        );
        spoke.await.unwrap();
        assert!(hub.hosts()[0].panes[0].contains("café"));
    }

    #[tokio::test]
    async fn silent_or_oversized_peer_events_fail_bounded_subscription() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let silent_headers = tokio::spawn(async move {
            let (_stream, _) = listener.accept().await.unwrap();
            tokio::time::sleep(Duration::from_millis(50)).await;
        });
        let silent_hub = Arc::new(hub());
        let silent_watch = Arc::downgrade(&silent_hub);
        let error = Hub::subscribe_with_limits(
            &silent_watch,
            &spoke_name(),
            &format!("http://{address}"),
            "shared-secret",
            Duration::from_millis(20),
            Duration::from_millis(20),
        )
        .await
        .unwrap_err();
        assert_eq!(error, "peer response headers timed out");
        silent_headers.await.unwrap();

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let silent = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = [0; 1024];
            assert_ne!(stream.read(&mut request).await.unwrap(), 0);
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n")
                .await
                .unwrap();
            tokio::time::sleep(Duration::from_millis(50)).await;
        });
        let body_hub = Arc::new(hub());
        let body_watch = Arc::downgrade(&body_hub);
        let error = Hub::subscribe_with_limits(
            &body_watch,
            &spoke_name(),
            &format!("http://{address}"),
            "shared-secret",
            Duration::from_millis(20),
            Duration::from_millis(20),
        )
        .await
        .unwrap_err();
        assert_eq!(error, "peer event stream went quiet");
        silent.await.unwrap();

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let oversized = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = [0; 1024];
            assert_ne!(stream.read(&mut request).await.unwrap(), 0);
            let bytes = vec![b'x'; MAX_EVENT + 1];
            stream
                .write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n{:X}\r\n",
                        bytes.len()
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();
            stream.write_all(&bytes).await.unwrap();
        });
        let error = Hub::subscribe_with_limits(
            &body_watch,
            &spoke_name(),
            &format!("http://{address}"),
            "shared-secret",
            Duration::from_secs(1),
            Duration::from_secs(1),
        )
        .await
        .unwrap_err();
        assert_eq!(error, "peer event is too large");
        oversized.await.unwrap();
    }
}
