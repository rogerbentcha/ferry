//! Server-Sent Events framing for log streams (DESIGN.md §9); the change
//! feed (`crate::events`) uses the same response headers and keep-alives.
//!
//! Every line is `event: log` + `data: <LogLine JSON>` (the server's own log:
//! `<ServerLogLine JSON>`, and `event: skipped` + `data: {"count": N}` where a
//! follower missed N lines). Finite streams (deploy and job logs, runtime and
//! server logs without `follow`) end with `event: end` and an empty `data:`
//! field — the empty data line matters: browsers only dispatch events that
//! carry a data field. A `:` comment is sent after 15 seconds without output
//! so proxies and clients keep the connection open.
//!
//! The framing is written by hand (instead of `axum::response::Sse`) because
//! axum drops empty data fields, which would make `end` invisible to
//! `EventSource`.
//!
//! Every stream also ends (without `event: end`: the log isn't complete) as
//! soon as the server shuts down, so an open follower can never hold up the
//! HTTP server's graceful shutdown, and as soon as the session or API token
//! that opened it ends ([`StreamEnd`], `crate::auth::stream_end`).

use std::convert::Infallible;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::response::{IntoResponse, Response};
use bytes::Bytes;
use ferry_core::server_logs::{ServerLogEvent, ServerLogStream};
use ferry_core::{CancellationToken, LogLine, LogStream};
use futures::{Stream, StreamExt};
use http::{HeaderValue, header};
use serde::Serialize;
use tokio_util::sync::DropGuard;

/// Interval of keep-alive comments while a stream is idle.
pub const KEEP_ALIVE: Duration = Duration::from_secs(15);

/// The keep-alive comment frame.
pub const KEEP_ALIVE_FRAME: &[u8] = b": keep-alive\n\n";

/// The terminating frame of finite streams.
pub const END_FRAME: &[u8] = b"event: end\ndata: \n\n";

/// Frame one value: `event: {event}\ndata: {json}\n\n`. Compact JSON never
/// contains raw newlines (they are escaped inside strings), so one `data:`
/// field is always enough.
fn json_frame(event: &str, value: &impl Serialize) -> Option<Bytes> {
    match serde_json::to_string(value) {
        Ok(json) => Some(Bytes::from(format!("event: {event}\ndata: {json}\n\n"))),
        Err(e) => {
            tracing::debug!("dropping unserializable log line: {e}");
            None
        }
    }
}

/// Frame one log line: `event: log\ndata: {json}\n\n`.
pub fn log_frame(line: &LogLine) -> Option<Bytes> {
    json_frame("log", line)
}

/// Frame one event of the server's log: `event: log` and the line, or
/// `event: skipped` and `{"count": N}` where the follower missed N lines.
pub fn server_log_frame(event: &ServerLogEvent) -> Option<Bytes> {
    match event {
        ServerLogEvent::Line(line) => json_frame("log", line),
        ServerLogEvent::Skipped(count) => json_frame("skipped", &serde_json::json!({ "count": count })),
    }
}

/// What ends an open stream early: the server's shutdown, or the
/// cancellation of [`StreamEnd::token`] (the session or API token that
/// opened it ended).
/// Its clones share one token, which is also cancelled once the last clone
/// (the stream's) is dropped: whatever watches the credential through
/// [`StreamEnd::token`] stops with the stream.
#[derive(Clone)]
pub struct StreamEnd {
    token: CancellationToken,
    _dropped: Arc<DropGuard>,
}

impl StreamEnd {
    /// An end that comes with `shutdown` at the latest.
    pub fn new(shutdown: &CancellationToken) -> Self {
        let token = shutdown.child_token();
        StreamEnd { _dropped: Arc::new(token.clone().drop_guard()), token }
    }

    /// The token cancelled at the end. Holding it doesn't keep the stream
    /// alive.
    pub fn token(&self) -> CancellationToken {
        self.token.clone()
    }

    /// Wait for the end.
    pub async fn cancelled(&self) {
        self.token.cancelled().await;
    }
}

enum Phase {
    Streaming,
    Done,
}

/// Turn a log stream into an SSE HTTP response. `finite` streams get a final
/// `event: end` frame when the log stream completes. The response body ends
/// at `end`.
pub fn log_response(stream: LogStream, finite: bool, end: StreamEnd) -> Response {
    frames_response(stream, log_frame, finite, end)
}

/// [`log_response`] for the server's own log.
pub fn server_log_response(stream: ServerLogStream, finite: bool, end: StreamEnd) -> Response {
    frames_response(stream, server_log_frame, finite, end)
}

/// An SSE response that sends each item of `stream` as `frame` makes it
/// (items it makes nothing of are left out), with the keep-alives, the
/// `event: end` of `finite` streams and the `end` of [`log_response`].
fn frames_response<S, F>(stream: S, frame: F, finite: bool, end: StreamEnd) -> Response
where
    S: Stream + Unpin + Send + 'static,
    F: Fn(&S::Item) -> Option<Bytes> + Send + 'static,
{
    let state = (stream, frame, Phase::Streaming, end);
    let frames = futures::stream::unfold(state, move |(mut stream, frame, phase, end)| async move {
        if matches!(phase, Phase::Done) {
            return None;
        }
        loop {
            tokio::select! {
                biased;
                _ = end.cancelled() => return None,
                item = stream.next() => match item {
                    Some(item) => {
                        if let Some(bytes) = frame(&item) {
                            return Some((Ok::<Bytes, Infallible>(bytes), (stream, frame, Phase::Streaming, end)));
                        }
                    }
                    None if finite => {
                        return Some((Ok(Bytes::from_static(END_FRAME)), (stream, frame, Phase::Done, end)));
                    }
                    None => return None,
                },
                _ = tokio::time::sleep(KEEP_ALIVE) => {
                    let state = (stream, frame, Phase::Streaming, end);
                    return Some((Ok(Bytes::from_static(KEEP_ALIVE_FRAME)), state));
                }
            }
        }
    });
    stream_response(frames)
}

/// An SSE response streaming already framed events.
pub fn stream_response<S>(frames: S) -> Response
where
    S: futures::Stream<Item = Result<Bytes, Infallible>> + Send + 'static,
{
    let mut resp = Body::from_stream(frames).into_response();
    let headers = resp.headers_mut();
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static("text/event-stream"));
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    // Ask reverse proxies (nginx) not to buffer the stream.
    headers.insert("x-accel-buffering", HeaderValue::from_static("no"));
    resp
}

#[cfg(test)]
mod tests {
    use super::*;
    use ferry_core::LogStreamKind;
    use http_body_util::BodyExt;

    #[tokio::test]
    async fn frames_finite_stream() {
        let lines = vec![LogLine::system("==> hi"), LogLine::new(LogStreamKind::Stdout, "a\nb")];
        let resp =
            log_response(Box::pin(futures::stream::iter(lines)), true, StreamEnd::new(&CancellationToken::new()));
        assert_eq!(resp.headers()[header::CONTENT_TYPE], "text/event-stream");
        let body = resp.into_body().collect().await.unwrap().to_bytes();
        let text = String::from_utf8(body.to_vec()).unwrap();
        let events: Vec<&str> = text.split("\n\n").filter(|s| !s.is_empty()).collect();
        assert_eq!(events.len(), 3, "{text}");
        assert!(events[0].starts_with("event: log\ndata: {"));
        assert!(events[1].contains(r#""line":"a\nb""#));
        assert_eq!(events[2], "event: end\ndata: ");
    }

    #[tokio::test]
    async fn frames_the_server_log() {
        use ferry_core::server_logs::{ServerLogLevel, ServerLogLine};
        let line = ServerLogLine::new(ServerLogLevel::Warn, "ferry_tls", "no certificate").with_field("host", "a.b");
        let events = vec![ServerLogEvent::Line(line), ServerLogEvent::Skipped(1500)];
        let resp = server_log_response(
            Box::pin(futures::stream::iter(events)),
            true,
            StreamEnd::new(&CancellationToken::new()),
        );
        let body = resp.into_body().collect().await.unwrap().to_bytes();
        let text = String::from_utf8(body.to_vec()).unwrap();
        let events: Vec<&str> = text.split("\n\n").filter(|s| !s.is_empty()).collect();
        assert_eq!(events.len(), 3, "{text}");
        assert!(events[0].starts_with("event: log\ndata: {"), "{text}");
        assert!(events[0].contains(r#""level":"warn""#) && events[0].contains(r#""fields":{"host":"a.b"}"#), "{text}");
        assert_eq!(
            events[1],
            r#"event: skipped
data: {"count":1500}"#
        );
        assert_eq!(events[2], "event: end\ndata: ");
    }

    #[tokio::test]
    async fn infinite_stream_has_no_end() {
        let resp = log_response(
            Box::pin(futures::stream::iter(vec![LogLine::system("x")])),
            false,
            StreamEnd::new(&CancellationToken::new()),
        );
        let body = resp.into_body().collect().await.unwrap().to_bytes();
        let text = String::from_utf8(body.to_vec()).unwrap();
        assert!(!text.contains("event: end"));
        assert!(text.starts_with("event: log\n"));
    }

    #[tokio::test(start_paused = true)]
    async fn keep_alive_while_idle() {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<LogLine>();
        let stream = tokio_stream::wrappers::UnboundedReceiverStream::new(rx);
        let resp = log_response(Box::pin(stream), true, StreamEnd::new(&CancellationToken::new()));
        let mut body = resp.into_body().into_data_stream();
        let first = body.next().await.unwrap().unwrap();
        assert_eq!(&first[..], KEEP_ALIVE_FRAME);
        tx.send(LogLine::system("late")).unwrap();
        let second = body.next().await.unwrap().unwrap();
        assert!(second.starts_with(b"event: log\n"));
        drop(tx);
        let end = body.next().await.unwrap().unwrap();
        assert_eq!(&end[..], END_FRAME);
        assert!(body.next().await.is_none());
    }

    #[tokio::test]
    async fn shutdown_ends_an_open_stream() {
        // A followed log that never ends on its own (e.g. a queued deploy).
        let stream = futures::stream::iter(vec![LogLine::system("first")]).chain(futures::stream::pending());
        let token = CancellationToken::new();
        let resp = log_response(Box::pin(stream), true, StreamEnd::new(&token));
        let mut body = resp.into_body().into_data_stream();
        let first = body.next().await.unwrap().unwrap();
        assert!(first.starts_with(b"event: log\n"));
        token.cancel();
        let rest = tokio::time::timeout(Duration::from_secs(1), body.next()).await.expect("the stream must end");
        assert!(rest.is_none(), "no end frame: the log isn't complete");

        // Cancelled before the first poll: nothing at all.
        let resp = log_response(Box::pin(futures::stream::pending()), false, StreamEnd::new(&token));
        let mut body = resp.into_body().into_data_stream();
        assert!(tokio::time::timeout(Duration::from_secs(1), body.next()).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn a_stream_ends_when_told_and_its_end_when_dropped() {
        let shutdown = CancellationToken::new();
        let end = StreamEnd::new(&shutdown);
        let watcher = end.token();
        let stream = futures::stream::iter(vec![LogLine::system("first")]).chain(futures::stream::pending());
        let resp = log_response(Box::pin(stream), false, end.clone());
        let mut body = resp.into_body().into_data_stream();
        assert!(body.next().await.unwrap().unwrap().starts_with(b"event: log\n"));
        watcher.cancel();
        let rest = tokio::time::timeout(Duration::from_secs(1), body.next()).await.expect("the stream must end");
        assert!(rest.is_none());
        assert!(!shutdown.is_cancelled(), "the server goes on");

        // Dropping the stream (the client left) cancels what watches it.
        let end = StreamEnd::new(&shutdown);
        let watcher_2 = end.token();
        let resp = log_response(Box::pin(futures::stream::pending()), false, end);
        assert!(!watcher_2.is_cancelled());
        drop(resp);
        assert!(watcher_2.is_cancelled() && watcher.is_cancelled());
        assert!(!shutdown.is_cancelled());
    }
}
