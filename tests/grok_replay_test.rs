//! Offline replay of recorded mgw frames.
//!
//! These tests drive the real parser and the real assembler over fixture frames,
//! so a change to either has to keep producing the same OpenAI view of the same
//! upstream stream. They are the closest thing to an end-to-end test that does
//! not need a grok.com session.
//!
//! What they do *not* cover: the socket. Everything above `Turn::next` is
//! exercised; the handshake, heartbeat and frame framing are not, and cannot be
//! without a live account.

use std::path::PathBuf;

use clover::{
    providers::grok::{
        error::GrokError,
        stream::{Assembler, Emission, parse_frame},
        tools::ToolConfig,
    },
    types::openai::{FunctionDefinition, Tool},
};

/// Loads a fixture, one frame per line.
fn frames(name: &str) -> Vec<String> {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/grok")
        .join(name);
    let text = std::fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("fixture {} unreadable: {error}", path.display()));
    text.lines()
        .filter(|line| !line.trim().is_empty())
        .map(str::to_string)
        .collect()
}

/// A tool surface with one function, matching the fixtures.
fn weather_tools() -> ToolConfig {
    ToolConfig::from_request(
        Some(&vec![Tool {
            r#type: Some("function".into()),
            function: FunctionDefinition {
                name: "get_weather".into(),
                description: Some("Weather for a city".into()),
                parameters: Some(serde_json::json!({
                    "type": "object",
                    "properties": {"city": {"type": "string"}},
                    "required": ["city"]
                })),
            },
        }]),
        None,
        None,
    )
    .expect("tool configuration must validate")
}

/// Runs a fixture through the assembler and returns everything it emitted.
fn replay(name: &str, tools: &ToolConfig) -> (Assembler, Vec<Emission>) {
    let mut assembler = Assembler::new("grok-chat-fast", tools);
    let mut emitted = Vec::new();
    for line in frames(name) {
        let frame = parse_frame(&line);
        assert!(
            !matches!(frame, clover::providers::grok::stream::Frame::Ignored),
            "fixture frame must be understood: {line}"
        );
        emitted.extend(assembler.feed(frame));
    }
    emitted.extend(assembler.finish());
    (assembler, emitted)
}

fn text_of(emitted: &[Emission]) -> String {
    emitted
        .iter()
        .filter_map(|emission| match emission {
            Emission::Text(text) => Some(text.as_str()),
            _ => None,
        })
        .collect()
}

fn calls_of(emitted: &[Emission]) -> Vec<&clover::types::openai::ToolCall> {
    emitted
        .iter()
        .filter_map(|emission| match emission {
            Emission::Calls(calls) => Some(calls.iter()),
            _ => None,
        })
        .flatten()
        .collect()
}

fn finish_of(emitted: &[Emission]) -> Option<&'static str> {
    emitted.iter().find_map(|emission| match emission {
        Emission::Finish(reason) => Some(*reason),
        _ => None,
    })
}

#[test]
fn plain_answer_replays_to_the_same_text_without_doubling_it() {
    let (assembler, emitted) = replay("stream-text.jsonl", &ToolConfig::default());
    // The aggregate frame carries the same text as the deltas; if both were used
    // the answer would read "Perm is coldPerm is cold".
    assert_eq!(text_of(&emitted), "Perm is cold");
    assert_eq!(assembler.text(), "Perm is cold");
    assert!(calls_of(&emitted).is_empty());
    assert_eq!(finish_of(&emitted), Some("stop"));
    assert!(
        emitted.contains(&Emission::Role),
        "the first chunk must open the role"
    );
}

#[test]
fn tool_call_replays_to_a_call_and_never_leaks_the_xml() {
    let tools = weather_tools();
    let (assembler, emitted) = replay("stream-toolcall.jsonl", &tools);
    let calls = calls_of(&emitted);
    assert_eq!(calls.len(), 1, "expected exactly one call, got {calls:?}");
    assert_eq!(calls[0].function.name, "get_weather");
    assert_eq!(calls[0].function.arguments, r#"{"city":"Perm"}"#);
    assert_eq!(calls[0].r#type.as_deref(), Some("function"));
    assert!(
        calls[0]
            .id
            .as_deref()
            .is_some_and(|id| id.starts_with("call_")),
        "calls need an id a tool result can quote"
    );

    let streamed = text_of(&emitted);
    assert_eq!(streamed, "Checking the forecast.");
    assert!(
        !streamed.contains("<tool_call"),
        "markup must never reach the client: {streamed}"
    );
    assert!(!assembler.text().contains("<tool_call"));

    assert_eq!(finish_of(&emitted), Some("tool_calls"));
}

#[test]
fn quota_error_frame_replays_to_a_quota_error() {
    let mut assembler = Assembler::new("grok-chat-fast", &ToolConfig::default());
    let mut failure = None;
    for line in frames("stream-error.jsonl") {
        match parse_frame(&line) {
            clover::providers::grok::stream::Frame::Failed(error) => {
                failure = Some(error);
                break;
            }
            frame => {
                assembler.feed(frame);
            }
        }
    }
    match failure {
        Some(GrokError::Quota { .. }) => {}
        other => panic!("expected a quota error, got {other:?}"),
    }
}

#[test]
fn fixtures_start_with_a_session_and_end_with_done() {
    // A fixture that silently loses its terminal frame would make the replay
    // tests pass while covering less than they claim.
    for name in ["stream-text.jsonl", "stream-toolcall.jsonl"] {
        let lines = frames(name);
        assert!(
            lines
                .first()
                .is_some_and(|line| line.contains("session.created")),
            "{name} must open with session.created"
        );
        assert!(
            lines
                .last()
                .is_some_and(|line| line.contains("response.done")),
            "{name} must end with response.done"
        );
    }
}
