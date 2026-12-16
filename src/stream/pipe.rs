//! End-to-end streaming pipe with bounded backpressure, stall watchdog and client-disconnect cancellation
//! (reference: `open-sse/utils/streamHandler.js`, `open-sse/handlers/chatCore/streamingHandler.js`).

use crate::formats::Format;
use crate::stream::sse::{build_aborted_responses_terminal_bytes, build_stream_error_bytes};
use crate::stream::transform::{SseTransformer, StreamSummary};
use axum::body::Body;
use bytes::Bytes;
use futures_util::StreamExt;
use std::convert::Infallible;
use std::time::Duration;
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;

/// Pipe an upstream `reqwest::Response` byte stream through [`SseTransformer`] into
/// a streaming [`axum::body::Body`].
///
/// * Backpressure: bounded channel (`32` frames).
/// * Stall watchdog: if no upstream bytes arrive for `stall_timeout`, emits a
///   client-appropriate terminal error frame and closes cleanly.
/// * Client disconnect: dropping the response body closes the receiver, which
///   cancels the spawned upstream reader task immediately.
/// * Completion: invokes `on_complete(summary)` once the stream terminates.
pub fn pipe_sse_response<F>(
    upstream: reqwest::Response,
    mut transformer: SseTransformer,
    source_format: Format,
    target_format: Format,
    stall_timeout: Duration,
    on_complete: F,
) -> Body
where
    F: FnOnce(StreamSummary) + Send + 'static,
{
    let (tx, rx) = mpsc::channel::<Result<Bytes, Infallible>>(32);
    let is_responses_passthrough =
        source_format == Format::OpenAiResponses && target_format == Format::OpenAiResponses;

    tokio::spawn(async move {
        let mut byte_stream = upstream.bytes_stream();
        loop {
            let next = tokio::select! {
                biased;
                _ = tx.closed() => {
                    tracing::debug!("client disconnected; aborting upstream stream");
                    break;
                }
                chunk = tokio::time::timeout(stall_timeout, byte_stream.next()) => chunk,
            };

            match next {
                Ok(Some(Ok(bytes))) => {
                    for frame in transformer.push_bytes(&bytes) {
                        if tx.send(Ok(frame)).await.is_err() {
                            break;
                        }
                    }
                    if tx.is_closed() {
                        break;
                    }
                }
                Ok(Some(Err(err))) => {
                    tracing::warn!(error = %err, "upstream stream error");
                    let terminal = if is_responses_passthrough {
                        build_aborted_responses_terminal_bytes()
                    } else {
                        build_stream_error_bytes(504, "upstream connection lost", source_format)
                    };
                    let _ = tx.send(Ok(terminal)).await;
                    break;
                }
                Ok(None) => {
                    for frame in transformer.finish() {
                        if tx.send(Ok(frame)).await.is_err() {
                            break;
                        }
                    }
                    break;
                }
                Err(_) => {
                    tracing::warn!(
                        timeout_ms = stall_timeout.as_millis() as u64,
                        "upstream stream stall timeout"
                    );
                    let terminal = if is_responses_passthrough {
                        build_aborted_responses_terminal_bytes()
                    } else {
                        build_stream_error_bytes(504, "stream stall timeout", source_format)
                    };
                    let _ = tx.send(Ok(terminal)).await;
                    break;
                }
            }
        }
        on_complete(transformer.summary());
    });

    Body::from_stream(ReceiverStream::new(rx))
}
