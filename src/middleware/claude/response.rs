use anthropic_wire::{CreateMessageResponse, StreamEvent};
use axum::{
    Json,
    body::{self, Body},
    response::{IntoResponse, Response, Sse},
};
use eventsource_stream::Eventsource;
use futures::TryStreamExt;
use http::header::CONTENT_TYPE;
use tracing::warn;

use super::{ClaudeApiFormat, transform_stream};
use crate::middleware::claude::{ClaudeContext, transforms_json};

async fn parse_response<T>(resp: Response) -> Result<T, Box<Response>>
where
    T: serde::de::DeserializeOwned,
{
    let body = body::to_bytes(resp.into_body(), 32 * 1024 * 1024)
        .await
        .inspect_err(|err| {
            warn!("Failed to read response body: {}", err);
        })
        .unwrap_or_default();
    let Ok(parsed) = serde_json::from_slice::<T>(&body) else {
        return Err(Response::builder()
            .header(CONTENT_TYPE, "application/json")
            .status(http::StatusCode::BAD_GATEWAY)
            .body(Body::from(
                r#"{"error":{"message":"invalid Claude response"}}"#,
            ))
            .unwrap()
            .into());
    };
    Ok(parsed)
}

/// Transforms responses to ensure compatibility with the OpenAI API format
///
/// This middleware function analyzes responses and transforms them when necessary
/// to ensure compatibility between Claude and OpenAI API formats, particularly
/// for streaming responses. If the response is:
///
/// - From the Claude API format: No transformation needed
/// - Not streaming: No transformation needed
/// - Has a non-200 status code: No transformation needed
/// - OpenAI format and streaming: Transforms the stream to match OpenAI event format
///
/// # Arguments
///
/// * `resp` - The original response to be potentially transformed
///
/// # Returns
///
/// The original or transformed response as appropriate
pub async fn to_oai(resp: Response) -> impl IntoResponse {
    if !resp.status().is_success() {
        return resp;
    }
    let Some(cx) = resp.extensions().get::<ClaudeContext>() else {
        return resp;
    };
    if ClaudeApiFormat::Claude == cx.api_format() {
        return resp;
    }
    if !cx.is_stream() {
        match parse_response::<CreateMessageResponse>(resp).await {
            Ok(response) => return match transforms_json(&response) {
                Ok(value)=>Json(value).into_response(),
                Err(message)=>(http::StatusCode::BAD_GATEWAY,Json(serde_json::json!({"error":{"message":message,"type":"upstream_error","code":"incomplete_response"}}))).into_response(),
            },
            Err(resp) => return *resp,
        }
    }
    let (model, usage) = resp
        .extensions()
        .get::<(String, bool)>()
        .cloned()
        .unwrap_or_default();
    let stream = resp.into_body().into_data_stream().eventsource();
    let stream = transform_stream(stream, model, usage);
    Sse::new(stream)
        .keep_alive(axum::response::sse::KeepAlive::default())
        .into_response()
}

/// Attach the recorded token usage to an outgoing response.
///
/// Responses carrying no [`ClaudeContext`] are passed through untouched.
///
/// # Panics
/// If a rewritten stream event fails to serialize back to JSON. The events
/// were just deserialized from the same shape, so this cannot happen in
/// practice.
pub async fn add_usage_info(resp: Response) -> impl IntoResponse {
    if !resp.status().is_success() {
        return resp;
    }
    let Some(cx) = resp.extensions().get::<ClaudeContext>() else {
        return resp;
    };
    let (mut usage, stream) = (cx.usage().to_owned(), cx.is_stream());
    if !stream {
        let mut response = match parse_response::<CreateMessageResponse>(resp).await {
            Ok(response) => response,
            Err(resp) => return *resp,
        };
        let output_tokens = response.count_tokens();
        usage.output_tokens = output_tokens;
        response.usage = Some(usage);
        return Json(response).into_response();
    }
    let stream = resp
        .into_body()
        .into_data_stream()
        .eventsource()
        .map_ok(move |event| {
            let new_event = axum::response::sse::Event::default()
                .event(event.event)
                .id(event.id);
            let new_event = if let Some(retry) = event.retry {
                new_event.retry(retry)
            } else {
                new_event
            };
            let Ok(parsed) = serde_json::from_str::<StreamEvent>(&event.data) else {
                return new_event.data(event.data);
            };
            match parsed {
                StreamEvent::MessageStart { mut message } => {
                    message.usage.get_or_insert(usage.clone());
                    new_event
                        .json_data(StreamEvent::MessageStart { message })
                        .unwrap()
                }
                StreamEvent::MessageDelta { delta, usage } => {
                    let usage = usage.unwrap_or_default();
                    new_event
                        .json_data(StreamEvent::MessageDelta {
                            delta,
                            usage: Some(usage),
                        })
                        .unwrap()
                }
                _ => new_event.data(event.data),
            }
        });

    Sse::new(stream)
        .keep_alive(axum::response::sse::KeepAlive::default())
        .into_response()
}

pub async fn check_overloaded(mut resp: Response) -> Response {
    if !resp.status().is_success() {
        return resp;
    }
    let Some(cx) = resp.extensions().get::<ClaudeContext>() else {
        return resp;
    };
    if !cx.is_stream() {
        return resp;
    }
    let is_event_stream = resp
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| {
            v.split(';')
                .next()
                .is_some_and(|m| m.trim().eq_ignore_ascii_case("text/event-stream"))
        });
    if !is_event_stream {
        if cx.api_format() == ClaudeApiFormat::OpenAI {
            return (http::StatusCode::BAD_GATEWAY, Json(serde_json::json!({"error":{"message":"Claude returned a non-streaming response for a streaming request","type":"upstream_error","code":"incomplete_response"}}))).into_response();
        }
        resp.extensions_mut().remove::<ClaudeContext>();
    }
    resp
}
