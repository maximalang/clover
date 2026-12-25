use anthropic_wire::{ContentBlockDelta, MessageDeltaContent, StopReason, StreamEvent};
use async_stream::try_stream;
use axum::response::{IntoResponse, Response, Sse, sse::Event};
use eventsource_stream::{Event as SourceEvent, Eventsource};
use futures::Stream;

use crate::middleware::claude::ClaudeContext;

type EventResult<T> = Result<T, eventsource_stream::EventStreamError<axum::Error>>;

/// Watches a byte stream for any of a set of stop sequences.
///
/// A sequence may straddle two SSE events, so the matcher owns the trailing
/// bytes rather than looking at one event in isolation. It keeps only as many
/// as the longest sequence needs: nothing older than that can begin a match.
struct StopMatcher {
    /// Shortest first, so that when several sequences end on the same byte the
    /// reported one is the shortest.
    sequences: Vec<String>,
    /// The most recent bytes, capped at the longest sequence's length.
    tail: Vec<u8>,
    window: usize,
}

impl StopMatcher {
    fn new(mut sequences: Vec<String>) -> Self {
        // An empty needle is a suffix of everything, so it would stop the
        // response on its first byte. Drop them: they never matched before.
        sequences.retain(|s| !s.is_empty());
        sequences.sort_unstable_by_key(String::len);
        let window = sequences.iter().map(String::len).max().unwrap_or(0);
        Self {
            sequences,
            tail: Vec::with_capacity(window),
            window,
        }
    }

    /// Feeds one byte, returning the sequence that just completed, if any.
    fn push(&mut self, byte: u8) -> Option<&str> {
        self.tail.push(byte);
        if self.tail.len() > self.window {
            self.tail.drain(..self.tail.len() - self.window);
        }
        let tail = &self.tail;
        self.sequences
            .iter()
            .find(|s| tail.ends_with(s.as_bytes()))
            .map(String::as_str)
    }

    // A valid UTF-8 suffix that is a proper prefix of any stop sequence.
    fn pending_len(&self) -> usize {
        self.sequences
            .iter()
            .filter_map(|seq| {
                let max = self.tail.len().min(seq.len().saturating_sub(1));
                (1..=max).rev().find(|&len| {
                    seq.as_bytes()
                        .starts_with(&self.tail[self.tail.len() - len..])
                })
            })
            .max()
            .unwrap_or_default()
    }
}

// `try_stream!` is this function's return value, but the lint reads the macro's
// expansion and asks for a `;` that would make the body return `()`.
#[expect(
    clippy::semicolon_if_nothing_returned,
    reason = "false positive inside the try_stream! expansion"
)]
fn stop_stream(
    sequences: Vec<String>,
    stream: impl Stream<Item = EventResult<SourceEvent>>,
) -> impl Stream<Item = EventResult<Event>> {
    try_stream!({
        let mut matcher = StopMatcher::new(sequences);
        // Never send text that could be the start of a stop sequence. Retain
        // only that suffix, not an entire response or an arbitrary window.
        let mut pending: Option<(usize, String)> = None;
        for await event in stream {
            let eventsource_stream::Event {
                data,
                id,
                event,
                retry,
            } = event?;
            let source_event = |payload: &str| {
                let event = Event::default().event(&event).id(&id).data(payload);
                if let Some(retry) = retry {
                    event.retry(retry)
                } else {
                    event
                }
            };
            let (index, text, original_delta) = match serde_json::from_str::<StreamEvent>(&data) {
                Ok(StreamEvent::ContentBlockDelta {
                    delta: ContentBlockDelta::TextDelta { text },
                    index,
                }) => (index, text, true),
                // The native API may send text inside the opening frame.
                // Normalise it to an empty start and feed that text through
                // the same matcher, preserving the block metadata.
                Ok(StreamEvent::ContentBlockStart {
                    index,
                    content_block:
                        anthropic_wire::ContentBlock::Text {
                            text,
                            cache_control,
                            citations,
                        },
                }) if !text.is_empty() => {
                    if let Some((previous, suffix)) = pending.take() {
                        yield text_event(previous, suffix);
                    }
                    matcher.tail.clear();
                    let start = StreamEvent::ContentBlockStart {
                        index,
                        content_block: anthropic_wire::ContentBlock::Text {
                            text: String::new(),
                            cache_control,
                            citations,
                        },
                    };
                    yield source_event(
                        &serde_json::to_string(&start).expect("text block is serializable"),
                    );
                    (index, text, false)
                }
                parsed => {
                    // A pending prefix belongs to the text block, and must precede
                    // its closing frame. Pings do not interrupt a text block.
                    if !matches!(parsed, Ok(StreamEvent::Ping)) {
                        if let Some((index, suffix)) = pending.take() {
                            yield text_event(index, suffix);
                        }
                        matcher.tail.clear();
                    }
                    yield source_event(&data);
                    continue;
                }
            };
            if pending
                .as_ref()
                .is_some_and(|(previous, _)| *previous != index)
            {
                if let Some((previous, suffix)) = pending.take() {
                    yield text_event(previous, suffix);
                }
                matcher.tail.clear();
            }
            let mut input = pending.take().map(|(_, suffix)| suffix).unwrap_or_default();
            let prefix_len = input.len();
            input.push_str(&text);
            for (i, &byte) in text.as_bytes().iter().enumerate() {
                let Some(seq) = matcher.push(byte) else {
                    continue;
                };
                // The matched bytes are all still in `input`: the previous
                // event retained every suffix that could complete a sequence.
                let cut = prefix_len + i + 1 - seq.len();
                if cut > 0 {
                    yield text_event(index, input[..cut].to_owned());
                }
                for (kind, e) in [
                    (
                        "content_block_stop",
                        StreamEvent::ContentBlockStop { index },
                    ),
                    (
                        "message_delta",
                        StreamEvent::MessageDelta {
                            delta: MessageDeltaContent {
                                stop_reason: Some(StopReason::StopSequence),
                                stop_sequence: Some(seq.to_owned()),
                            },
                            usage: None,
                        },
                    ),
                    ("message_stop", StreamEvent::MessageStop),
                ] {
                    yield Event::default().event(kind).json_data(e).unwrap();
                }
                return;
            }
            let retain = matcher.pending_len();
            if retain == 0 && prefix_len == 0 && original_delta {
                yield source_event(&data);
                continue;
            }
            if retain > 0 {
                let suffix = input.split_off(input.len() - retain);
                pending = Some((index, suffix));
            }
            if !input.is_empty() {
                yield text_event(index, input);
            }
        }
        if let Some((index, suffix)) = pending {
            yield text_event(index, suffix);
        }
    })
}

fn text_event(index: usize, text: String) -> Event {
    Event::default()
        .event("content_block_delta")
        .json_data(StreamEvent::ContentBlockDelta {
            index,
            delta: ContentBlockDelta::TextDelta { text },
        })
        .expect("text delta is serializable")
}

pub async fn apply_stop_sequences(resp: Response) -> Response {
    let Some(f) = resp.extensions().get::<ClaudeContext>() else {
        return resp;
    };
    if !resp.status().is_success() || !f.is_stream() || f.stop_sequences().is_empty() {
        return resp;
    }
    let sequences = f.stop_sequences().to_owned();
    let (mut parts, body) = resp.into_parts();
    let stream = stop_stream(sequences, body.into_data_stream().eventsource());
    let replacement = Sse::new(stream)
        .keep_alive(axum::response::sse::KeepAlive::default())
        .into_response();
    // Preserve the request's model, stream_options and unrelated metadata.
    parts.headers.remove(http::header::CONTENT_LENGTH);
    parts.headers.remove(http::header::CONTENT_ENCODING);
    parts.headers.remove(http::header::TRANSFER_ENCODING);
    Response::from_parts(parts, replacement.into_body())
}
#[cfg(test)]
mod tests {
    use super::*;

    /// Feed a whole string and report the first sequence to complete, with the
    /// byte offset it completed at.
    fn first_match(sequences: &[&str], text: &str) -> Option<(String, usize)> {
        let mut matcher = StopMatcher::new(sequences.iter().map(|s| (*s).to_string()).collect());
        for (i, &byte) in text.as_bytes().iter().enumerate() {
            if let Some(seq) = matcher.push(byte) {
                return Some((seq.to_owned(), i));
            }
        }
        None
    }

    #[test]
    fn a_sequence_is_found_where_it_ends() {
        assert_eq!(
            first_match(&["STOP"], "hello STOP world"),
            Some(("STOP".to_string(), 9))
        );
    }

    #[test]
    fn text_without_the_sequence_never_matches() {
        assert_eq!(first_match(&["STOP"], "hello world"), None);
    }

    /// The whole point of holding bytes across events: upstream chunks the text
    /// wherever it likes, including in the middle of a stop sequence.
    #[test]
    fn a_sequence_split_across_chunks_still_matches() {
        let mut matcher = StopMatcher::new(vec!["STOP".to_string()]);
        for byte in b"hello ST" {
            assert_eq!(matcher.push(*byte), None);
        }
        // second chunk
        assert_eq!(matcher.push(b'O'), None);
        assert_eq!(matcher.push(b'P'), Some("STOP"));
    }

    /// A partial match that turns out not to be one must not poison the bytes
    /// after it.
    #[test]
    fn a_false_start_does_not_prevent_a_later_match() {
        assert_eq!(
            first_match(&["STOP"], "STO-STOP"),
            Some(("STOP".to_string(), 7))
        );
    }

    /// Two sequences completing on the very same byte: the shortest is
    /// reported, matching the incremental trie search this replaced, which
    /// kept its candidates newest-start-first and so reached that one first.
    #[test]
    fn the_shortest_of_two_matches_ending_together_is_reported() {
        // Both "END" and "THE END" are suffixes at the final byte.
        assert_eq!(
            first_match(&["THE END", "END"], "THE END"),
            Some(("END".to_string(), 6))
        );
        // Same tie, with the sequences supplied in the other order.
        assert_eq!(
            first_match(&["END", "THE END"], "THE END"),
            Some(("END".to_string(), 6))
        );
    }

    /// A short sequence that completes earlier wins on position, before any
    /// longer one has had the chance to finish.
    #[test]
    fn the_earliest_match_wins_over_a_longer_later_one() {
        assert_eq!(
            first_match(&["aaa", "a"], "aaa"),
            Some(("a".to_string(), 0))
        );
    }

    /// A longer sequence still wins if it is the only one that completes.
    #[test]
    fn a_longer_sequence_matches_when_no_shorter_one_does() {
        assert_eq!(
            first_match(&["xyz", "END"], "the END"),
            Some(("END".to_string(), 6))
        );
    }

    /// An empty sequence is a suffix of every string, so honouring it would
    /// truncate the response at its first byte.
    #[test]
    fn an_empty_sequence_is_ignored() {
        assert_eq!(first_match(&[""], "anything"), None);
        assert_eq!(
            first_match(&["", "END"], "the END"),
            Some(("END".to_string(), 6))
        );
    }

    #[test]
    fn no_sequences_means_nothing_ever_matches() {
        assert_eq!(first_match(&[], "whatever text"), None);
    }

    /// The retained tail is bounded by the longest sequence, so a long response
    /// with a short needle must not accumulate the whole body.
    #[test]
    fn the_retained_tail_stays_bounded() {
        let mut matcher = StopMatcher::new(vec!["END".to_string()]);
        for byte in "x".repeat(10_000).as_bytes() {
            assert_eq!(matcher.push(*byte), None);
        }
        assert_eq!(matcher.tail.len(), 3);
    }

    /// Sequences are matched as bytes, so a multi-byte needle must match on its
    /// final byte and not on a partial code point.
    #[test]
    fn a_multibyte_sequence_matches_whole() {
        assert_eq!(
            first_match(&["。"], "文章。続き"),
            Some(("。".to_string(), 8))
        );
    }

    #[tokio::test]
    async fn stop_delimiter_never_reaches_openai_client_and_usage_survives() {
        use axum::{
            body::{Body, to_bytes},
            http::header::CONTENT_TYPE,
        };
        use serde_json::{Value, json};

        use crate::middleware::claude::{ClaudeApiFormat, ClaudeWebContext};
        let fixture = [
            json!({"type":"message_start","message":{"id":"fixture","model":"fixture","usage":{"input_tokens":7}}}),
            json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
            json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"hello ST"}}),
            json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"OP world"}}),
        ];
        let raw: String = fixture.iter().map(|v| format!("data: {v}\n\n")).collect();
        let mut resp = Response::builder()
            .header(CONTENT_TYPE, "text/event-stream")
            .body(Body::from(raw))
            .unwrap();
        resp.extensions_mut()
            .insert(ClaudeContext::Web(ClaudeWebContext {
                stream: true,
                api_format: ClaudeApiFormat::OpenAI,
                stop_sequences: vec!["STOP".into()],
                usage: Default::default(),
            }));
        resp.extensions_mut()
            .insert(("requested-fixture".to_owned(), true));
        let resp = apply_stop_sequences(resp).await;
        let metadata = resp.extensions().get::<(String, bool)>().cloned();
        let out = crate::middleware::claude::to_oai(resp)
            .await
            .into_response();
        let raw =
            String::from_utf8(to_bytes(out.into_body(), 8192).await.unwrap().to_vec()).unwrap();
        let frames: Vec<Value> = raw
            .lines()
            .filter_map(|line| serde_json::from_str(line.strip_prefix("data: ")?).ok())
            .collect();
        let text: String = frames
            .iter()
            .filter_map(|v| v.pointer("/choices/0/delta/content")?.as_str())
            .collect();
        assert_eq!(text, "hello ");
        assert_eq!(metadata, Some(("requested-fixture".to_owned(), true)));
        assert_eq!(
            frames
                .iter()
                .filter(|v| v
                    .pointer("/choices/0/finish_reason")
                    .and_then(Value::as_str)
                    == Some("stop"))
                .count(),
            1
        );
        assert_eq!(
            frames
                .iter()
                .filter(|v| v["choices"] == json!([]) && v["usage"].is_object())
                .count(),
            1
        );
        assert_eq!(raw.matches("[DONE]").count(), 1);
    }

    #[tokio::test]
    async fn normal_end_releases_partial_stop_prefix() {
        use axum::{
            body::{Body, to_bytes},
            http::header::CONTENT_TYPE,
        };
        use serde_json::{Value, json};

        use crate::middleware::claude::{ClaudeApiFormat, ClaudeWebContext};
        let fixture = [
            json!({"type":"message_start","message":{"id":"fixture","model":"fixture","usage":{"input_tokens":7}}}),
            json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"hello ST"}}),
            json!({"type":"content_block_stop","index":0}),
            json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":2}}),
            json!({"type":"message_stop"}),
        ];
        let raw: String = fixture.iter().map(|v| format!("data: {v}\n\n")).collect();
        let mut resp = Response::builder()
            .header(CONTENT_TYPE, "text/event-stream")
            .body(Body::from(raw))
            .unwrap();
        resp.extensions_mut()
            .insert(ClaudeContext::Web(ClaudeWebContext {
                stream: true,
                api_format: ClaudeApiFormat::OpenAI,
                stop_sequences: vec!["STOP".into()],
                usage: Default::default(),
            }));
        let resp = crate::middleware::claude::to_oai(apply_stop_sequences(resp).await)
            .await
            .into_response();
        let raw =
            String::from_utf8(to_bytes(resp.into_body(), 8192).await.unwrap().to_vec()).unwrap();
        let frames: Vec<Value> = raw
            .lines()
            .filter_map(|line| serde_json::from_str(line.strip_prefix("data: ")?).ok())
            .collect();
        let text: String = frames
            .iter()
            .filter_map(|v| v.pointer("/choices/0/delta/content")?.as_str())
            .collect();
        assert_eq!(text, "hello ST");
        assert_eq!(raw.matches("[DONE]").count(), 1);
    }

    #[tokio::test]
    async fn unexpected_success_json_is_not_a_successful_openai_stream() {
        use axum::{
            body::{Body, to_bytes},
            http::{StatusCode, header::CONTENT_TYPE},
        };
        use serde_json::Value;

        use crate::middleware::claude::{ClaudeApiFormat, ClaudeWebContext};
        let mut resp = Response::builder()
            .header(CONTENT_TYPE, "application/json")
            .body(Body::from(
                r#"{"type":"error","error":{"type":"overloaded_error"}}"#,
            ))
            .unwrap();
        resp.extensions_mut()
            .insert(ClaudeContext::Web(ClaudeWebContext {
                stream: true,
                api_format: ClaudeApiFormat::OpenAI,
                stop_sequences: vec![],
                usage: Default::default(),
            }));
        let resp = crate::middleware::claude::check_overloaded(resp).await;
        assert_eq!(resp.status(), StatusCode::BAD_GATEWAY);
        let value: Value =
            serde_json::from_slice(&to_bytes(resp.into_body(), 8192).await.unwrap()).unwrap();
        assert_eq!(value["error"]["code"], "incomplete_response");
    }

    #[tokio::test]
    async fn stop_prefix_in_nonempty_start_survives_ping_without_leaking() {
        use axum::{
            body::{Body, to_bytes},
            http::header::CONTENT_TYPE,
        };
        use serde_json::{Value, json};

        use crate::middleware::claude::{ClaudeApiFormat, ClaudeWebContext};
        let stop = "\u{51ac}\u{96ea}";
        let fixture = [
            json!({"type":"message_start","message":{"id":"fixture","model":"fixture","usage":{"input_tokens":7}}}),
            json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":format!("hello {}",'\u{51ac}')}}),
            json!({"type":"ping"}),
            json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":format!("{} world",'\u{96ea}')}}),
        ];
        let raw: String = fixture.iter().map(|v| format!("data: {v}\n\n")).collect();
        let mut resp = Response::builder()
            .header(CONTENT_TYPE, "text/event-stream")
            .body(Body::from(raw))
            .unwrap();
        resp.extensions_mut()
            .insert(ClaudeContext::Web(ClaudeWebContext {
                stream: true,
                api_format: ClaudeApiFormat::OpenAI,
                stop_sequences: vec![stop.into()],
                usage: Default::default(),
            }));
        let resp = crate::middleware::claude::to_oai(apply_stop_sequences(resp).await)
            .await
            .into_response();
        let raw =
            String::from_utf8(to_bytes(resp.into_body(), 8192).await.unwrap().to_vec()).unwrap();
        let frames: Vec<Value> = raw
            .lines()
            .filter_map(|line| serde_json::from_str(line.strip_prefix("data: ")?).ok())
            .collect();
        let text: String = frames
            .iter()
            .filter_map(|v| v.pointer("/choices/0/delta/content")?.as_str())
            .collect();
        assert_eq!(text, "hello ");
        assert_eq!(
            frames
                .iter()
                .filter(|v| v
                    .pointer("/choices/0/finish_reason")
                    .and_then(Value::as_str)
                    == Some("stop"))
                .count(),
            1
        );
        assert_eq!(raw.matches("[DONE]").count(), 1);
    }
}
