//! SSE body streaming and byte framing, independent of HTTP retry policy.
use super::{http_error, timeout_error};
use bytes::{Buf, Bytes};
use futures_util::stream::{self, BoxStream};
use reqwest::Response;
use skyhook_display::provider::{ProviderError, ProviderErrorKind::Protocol};
use std::time::Duration;

const MAX_EVENT_BYTES: usize = 8 * 1024 * 1024;
pub(crate) type SseStream = BoxStream<'static, Result<SseEvent, ProviderError>>;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SseEvent {
    pub event: Option<String>,
    pub data: String,
}

pub(super) fn response_stream(response: Response, read_idle: Duration) -> SseStream {
    let state = Some((response, SseParser::default(), Bytes::new()));
    Box::pin(stream::try_unfold(state, move |state| async move {
        let Some((mut response, mut parser, mut chunk)) = state else {
            return Ok(None);
        };
        loop {
            // Yield before reading the next frame: it may be invalid, or this
            // one may already end the response, even within a single chunk.
            if let Some(event) = parser.next(&mut chunk)? {
                return Ok(Some((event, Some((response, parser, chunk)))));
            }
            let next = tokio::time::timeout(read_idle, response.chunk())
                .await
                .map_err(|_| timeout_error("read"))?
                .map_err(http_error)?;
            match next {
                Some(bytes) => chunk = bytes,
                None => return Ok(parser.finish()?.map(|event| (event, None))),
            }
        }
    }))
}

/// Byte framing before UTF-8 decoding supports codepoints and CRLF split across
/// arbitrary network chunks. Comments and unknown SSE metadata are harmless.
#[derive(Default)]
struct SseParser {
    line: Vec<u8>,
    event: Option<String>,
    data: Option<String>,
    size: usize,
    skip_lf: bool,
    started: bool,
}

impl SseParser {
    fn next(&mut self, chunk: &mut Bytes) -> Result<Option<SseEvent>, ProviderError> {
        while chunk.has_remaining() {
            let byte = chunk.get_u8();
            if std::mem::take(&mut self.skip_lf) && byte == b'\n' {
                continue;
            }
            match byte {
                b'\r' | b'\n' => {
                    self.skip_lf = byte == b'\r';
                    let event = self.consume_line()?;
                    self.line.clear();
                    if event.is_some() {
                        return Ok(event);
                    }
                }
                _ => {
                    self.line.push(byte);
                    if self.line.len() + self.size > MAX_EVENT_BYTES {
                        return Err(Protocol.error("SSE event exceeds size limit"));
                    }
                }
            }
        }
        Ok(None)
    }

    fn consume_line(&mut self) -> Result<Option<SseEvent>, ProviderError> {
        let line = std::str::from_utf8(&self.line)
            .map_err(|_| Protocol.error("invalid UTF-8 in SSE stream"))?;
        let line = if !self.started {
            self.started = true;
            line.trim_start_matches('\u{feff}')
        } else {
            line
        };
        if line.is_empty() {
            return Ok(self.dispatch());
        }
        if line.starts_with(':') {
            return Ok(None);
        }
        let (field, value) = line.split_once(':').unwrap_or((line, ""));
        let value = value.trim_prefix(' ');
        // Count framing too, including empty data fields.
        self.size += line.len() + 1;
        if self.size > MAX_EVENT_BYTES {
            return Err(Protocol.error("SSE event exceeds size limit"));
        }
        match field {
            "event" => self.event = Some(value.to_owned()),
            "data" => match &mut self.data {
                Some(data) => {
                    data.push('\n');
                    data.push_str(value);
                }
                None => self.data = Some(value.to_owned()),
            },
            _ => {}
        }
        Ok(None)
    }

    fn dispatch(&mut self) -> Option<SseEvent> {
        self.size = 0;
        let event = self.event.take();
        self.data.take().map(|data| SseEvent { event, data })
    }

    // Providers sometimes omit the terminal blank line. Preserve the final
    // payload; protocol decoders still require their own terminal event.
    fn finish(mut self) -> Result<Option<SseEvent>, ProviderError> {
        if !self.line.is_empty() {
            self.consume_line()?;
        }
        Ok(self.dispatch())
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::stalled_response;
    use super::super::{client, post_sse};
    use super::*;
    use crate::provider::http::Timeouts;
    use crate::tests::bounded;
    use crate::tests::{Plan, Server};
    use futures_util::StreamExt;
    use reqwest::header::HeaderMap;
    use skyhook_display::provider::ProviderErrorKind;

    #[tokio::test]
    async fn frames_before_eof_or_a_bad_frame_survive_every_chunk_boundary() {
        let prefix =
            "\u{feff}:comment\r\nevent: update\r\ndata: hé\r\ndata: world\r\n\r\ndata: tail";
        for suffix in [&b""[..], b"\n\n\xff\n"] {
            let wire = Bytes::from([prefix.as_bytes(), suffix].concat());
            for split in 0..=wire.len() {
                let chunks = [wire.slice(..split), wire.slice(split..)];
                let body =
                    reqwest::Body::wrap_stream(stream::iter(chunks.map(Ok::<_, std::io::Error>)));
                let mut events =
                    response_stream(http::Response::new(body).into(), Duration::from_secs(1));
                let update = events.next().await.unwrap().unwrap();
                assert_eq!(update.event.as_deref(), Some("update"));
                assert_eq!(update.data, "hé\nworld");
                let tail = events.next().await.unwrap().unwrap();
                assert_eq!(tail.event, None);
                assert_eq!(tail.data, "tail");
                if !suffix.is_empty() {
                    assert_eq!(events.next().await.unwrap().unwrap_err().kind(), Protocol);
                }
                assert!(events.next().await.is_none());
            }
        }
    }

    #[test]
    fn oversize_is_an_error() {
        // Resume an unfinished line one byte below the event limit.
        let mut parser = SseParser {
            line: vec![b'x'; MAX_EVENT_BYTES - 1],
            ..Default::default()
        };
        let mut last = Bytes::from_static(b"x");
        assert!(parser.next(&mut last).unwrap().is_none());
        let error = parser.next(&mut Bytes::from_static(b"x")).unwrap_err();
        assert_eq!(error.kind(), Protocol);
    }

    #[tokio::test]
    async fn a_body_failure_ends_the_stream_with_an_error() {
        let wire = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: 999\r\n\r\ndata: first\n\n";
        let server = Server::start(vec![Plan::reply(wire)]).await;
        let client = client().unwrap();
        let post = post_sse(
            &client,
            &server.url,
            HeaderMap::new(),
            "null",
            Timeouts::default(),
        );
        let (_, mut stream) = bounded(post).await.unwrap();
        assert_eq!(stream.next().await.unwrap().unwrap().data, "first");
        assert!(stream.next().await.unwrap().is_err());
        assert!(stream.next().await.is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn a_stalled_body_times_out_after_the_idle_limit() {
        let idle = Duration::from_secs(1);
        for prefix in ["data: first\n\n", ""] {
            let start = tokio::time::Instant::now();
            let mut stream = response_stream(stalled_response(200, prefix), idle);
            if !prefix.is_empty() {
                assert_eq!(stream.next().await.unwrap().unwrap().data, "first");
            }
            let error = stream.next().await.unwrap().unwrap_err();
            assert_eq!(error.kind(), ProviderErrorKind::Timeout);
            assert_eq!(start.elapsed(), idle);
            assert!(stream.next().await.is_none());
        }
    }
}
