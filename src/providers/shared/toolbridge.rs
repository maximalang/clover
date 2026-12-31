//! The tool bridge: how a leaf serves OpenAI `tools` on a site that has none.
//!
//! Written for grok.com first and used by every web leaf since — Gemini and
//! `ChatGPT` has no `tools` field either.
//!
//! grok.com has no `tools` field anywhere in its web protocol. The reference
//! gateway (`chenyme/grok2api`, MIT) therefore *teaches* the model an XML
//! convention in a system block prepended to the prompt, and reads the calls
//! back out of the generated text. That is the whole bridge, and it is worth
//! being explicit about what it costs: nothing here is a protocol guarantee.
//! The model may ignore the block, may wrap it in a code fence, may emit half a
//! call, or may answer in plain text instead — all of which are normal outcomes
//! that the parser has to survive without losing the user's answer.
//!
//! Three consequences shape this module:
//!
//! * The instruction text is *load-bearing*. Wording changes change how often
//!   calls appear, so it is kept byte-identical to the reference: swapping in a
//!   "nicer" phrasing would silently change behaviour with nothing to point at.
//! * Parsing is a scan of the visible text, so whatever reads a call must also
//!   remove it. A conversation that ends up with raw `<tool_calls>` blocks in
//!   the assistant's answer is worse than a missed call.
//! * Only functions the caller declared survive parsing. grok.com happily
//!   invents `<tool_name>run_shell</tool_name>` when a prompt suggests it, and a
//!   gateway that forwards invented names hands a client a call it never
//!   offered — on a client that dispatches by name, that is remote code
//!   execution upstream of the model.

use std::{collections::BTreeSet, sync::LazyLock};

use regex::Regex;
use serde::Deserialize;
use serde_json::Value;
use uuid::Uuid;

use crate::types::openai::{
    ChatMessage, FunctionCall, FunctionDefinition, MessageContent, Tool, ToolCall, ToolChoice,
};

/// What the caller asked for regarding tool use.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Choice {
    /// The model decides.
    Auto,
    /// No tools at all; the definitions are not even injected.
    None,
    /// At least one call is required.
    Required,
    /// A specific function must be called.
    Named(String),
}

/// Tools one request may use, already validated.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ToolConfig {
    definitions: Vec<FunctionDefinition>,
    /// `None` when the caller sent no `tool_choice`; treated as [`Choice::Auto`].
    choice: Option<Choice>,
    /// Whether more than one call per turn is acceptable.
    parallel: bool,
}

/// Why a `tools`/`tool_choice` pair was rejected.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ToolConfigError {
    /// A tool entry was not `{"type":"function", ...}`.
    UnsupportedToolType(String),
    /// Two tools shared one name.
    DuplicateName(String),
    /// A name broke `^[A-Za-z0-9_-]{1,64}$`.
    InvalidName(String),
    /// `tool_choice` used a `type` we cannot honour.
    UnsupportedChoice(String),
    /// `{"type":"function"}` without a function name.
    MissingForcedName,
    /// A mandatory call cannot be fulfilled without declared functions.
    RequiredWithoutTools,
}

impl std::fmt::Display for ToolConfigError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::UnsupportedToolType(kind) => {
                write!(
                    f,
                    "tool of type {kind:?} is not supported; only \"function\" is"
                )
            }
            Self::DuplicateName(name) => write!(f, "duplicate tool name {name:?}"),
            Self::InvalidName(name) => write!(
                f,
                "tool name {name:?} must be 1-64 characters of letters, digits, underscore or hyphen"
            ),
            Self::UnsupportedChoice(kind) => {
                write!(f, "tool_choice type {kind:?} is not supported")
            }
            Self::RequiredWithoutTools => write!(
                f,
                "tool_choice required needs at least one declared function"
            ),
            Self::MissingForcedName => {
                write!(
                    f,
                    "tool_choice of type \"function\" must carry function.name"
                )
            }
        }
    }
}

impl std::error::Error for ToolConfigError {}

/// Result of scanning model output for calls.
#[derive(Debug, Clone, Default)]
pub struct ParsedCalls {
    /// Calls that survived validation, in the order they appeared.
    pub calls: Vec<ToolCall>,
    /// The visible answer: the original text minus the call block.
    pub text: String,
    /// Whether any tool syntax was seen at all, valid or not.
    ///
    /// Used to tell "the model answered in prose" from "the model tried to call
    /// a tool and we dropped it", which are different things to report.
    pub saw_syntax: bool,
}

impl ToolConfig {
    /// Validates and stores the caller's tool surface.
    ///
    /// # Errors
    /// Returns [`ToolConfigError`] when a tool is not a function, a name is
    /// invalid or duplicated, or `tool_choice` asks for something undeclared.
    pub fn from_request(
        tools: Option<&Vec<Tool>>,
        choice: Option<&ToolChoice>,
        parallel: Option<bool>,
    ) -> Result<Self, ToolConfigError> {
        let mut definitions: Vec<FunctionDefinition> = Vec::new();
        let mut seen: BTreeSet<&str> = BTreeSet::new();
        for tool in tools.map(Vec::as_slice).unwrap_or_default() {
            if let Some(kind) = tool.r#type.as_deref()
                && !kind.eq_ignore_ascii_case("function")
            {
                return Err(ToolConfigError::UnsupportedToolType(kind.to_string()));
            }
            let name = tool.function.name.as_str();
            if !NAME_OK.is_match(name) {
                return Err(ToolConfigError::InvalidName(name.to_string()));
            }
            if !seen.insert(name) {
                return Err(ToolConfigError::DuplicateName(name.to_string()));
            }
            definitions.push(tool.function.clone());
        }

        let choice = match choice {
            None => None,
            Some(ToolChoice::Mode(mode)) => match mode.trim().to_ascii_lowercase().as_str() {
                "auto" => Some(Choice::Auto),
                "none" => Some(Choice::None),
                "required" | "any" => Some(Choice::Required),
                other => return Err(ToolConfigError::UnsupportedChoice(other.to_string())),
            },
            Some(ToolChoice::Named { r#type, function }) => {
                if r#type != "function" {
                    return Err(ToolConfigError::UnsupportedChoice(r#type.clone()));
                }
                let name = function.name.as_str();
                if name.is_empty() {
                    return Err(ToolConfigError::MissingForcedName);
                }
                // A forced name that was not declared is the caller's mistake and
                // cannot be honoured: the injected block only lists declared
                // tools, so the model has no way to call this one correctly.
                if !definitions.iter().any(|d| d.name == name) {
                    return Err(ToolConfigError::InvalidName(name.to_string()));
                }
                Some(Choice::Named(name.to_string()))
            }
        };

        if definitions.is_empty() && matches!(&choice, Some(Choice::Required)) {
            return Err(ToolConfigError::RequiredWithoutTools);
        }
        Ok(Self {
            definitions,
            choice,
            parallel: parallel.unwrap_or(true),
        })
    }

    /// Whether the model has anything to call.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.definitions.is_empty()
    }

    /// Whether tool use was explicitly switched off.
    #[must_use]
    pub fn disabled(&self) -> bool {
        matches!(self.choice, Some(Choice::None))
    }

    /// Whether more than one call per turn is acceptable.
    #[must_use]
    pub fn parallel(&self) -> bool {
        self.parallel
    }

    /// Declared names, which is also the allow-list for parsing.
    fn available(&self) -> BTreeSet<&str> {
        if self.disabled() {
            return BTreeSet::new();
        }
        self.definitions
            .iter()
            .filter(|d| !matches!(&self.choice,Some(Choice::Named(name)) if name!=&d.name))
            .map(|d| d.name.as_str())
            .collect()
    }

    /// Prepends the tool instructions to the flattened prompt.
    ///
    /// Returns the prompt untouched when nothing is declared or tool use is
    /// switched off — an empty "you have no tools" block is a hint to the model
    /// that someone expected calls.
    #[must_use]
    pub fn inject(&self, prompt: &str) -> String {
        if self.definitions.is_empty() || self.disabled() {
            return prompt.to_string();
        }
        let mut definitions = String::new();
        for (index, function) in self.definitions.iter().enumerate() {
            if index > 0 {
                definitions.push_str("\n\n");
            }
            definitions.push_str("Tool: ");
            definitions.push_str(&function.name);
            if let Some(description) = function.description.as_deref()
                && !description.trim().is_empty()
            {
                definitions.push_str("\nDescription: ");
                definitions.push_str(description);
            }
            definitions.push_str("\nParameters: ");
            definitions.push_str(&schema_text(function.parameters.as_ref()));
        }

        let reminder = if self.definitions.is_empty() {
            String::new()
        } else {
            let names: Vec<&str> = self.definitions.iter().map(|d| d.name.as_str()).collect();
            format!(
                "if this request needs any of [{}], your entire reply must be the \
<tool_calls> XML block and nothing else. Do not describe the call, do not claim to \
have run anything, do not invent its result.",
                names.join(", ")
            )
        };
        let choice_instruction = match &self.choice {
            Some(Choice::Named(name)) => format!(
                "You MUST call the tool named \"{name}\" and must not write a plain-text reply."
            ),
            Some(Choice::Required) => result_required_instruction(),
            _ => "Call a tool when it is clearly needed. Otherwise respond in plain text."
                .to_string(),
        };

        let system = format!(
            "You have access to the following tools.\n\nAVAILABLE TOOLS:\n{definitions}\n\n\
TOOL CALL FORMAT - follow these rules exactly:\n\
- When calling a tool, output only the XML block below, with no text before or after it.\n\
- <parameters> must contain one valid JSON object.\n\
- Put multiple calls inside one <tool_calls> element.\n\
- Do not use Markdown code fences.\n\n\
<tool_calls>\n  <tool_call>\n    <tool_name>TOOL_NAME</tool_name>\n    \
<parameters>{{\"key\":\"value\"}}</parameters>\n  </tool_call>\n</tool_calls>\n\n\
Never claim to have used a tool and never invent a tool result. If the task needs \
a tool, the whole reply is that XML block and nothing else; the tool is executed \
for you and its result comes back in the next turn.\n\n\
WHEN TO CALL: {choice_instruction}"
        );
        // The instruction goes both before and after the prompt. Models weight the
        // end of a long prompt much more heavily, and a single leading block is
        // routinely ignored at the exact moment a tool is needed — observed live:
        // the model narrated "Running the command now" instead of emitting a call.
        format!("[system]\n{system}\n\n{prompt}\n\n[system]\nTOOL REMINDER: {reminder}")
    }

    /// Prepends the tool instructions as a *request generator* brief.
    ///
    /// Some models refuse the first-person bridge above outright: asked to use a tool
    /// they believe they do not have, they answer "that function is unavailable in
    /// this chat" no matter how the block is phrased — measured live against
    /// chatgpt.com, including a few-shot example and a mandatory-call instruction.
    /// What they will do is write a request for somebody else to run, which is the
    /// same information on the wire and none of the claim. The reply is
    /// `{"name": …, "arguments": {…}}`, and `parse` understands it.
    ///
    /// Returns the prompt untouched when nothing is declared or tool use is off.
    #[must_use]
    pub fn inject_requests(&self, prompt: &str) -> String {
        if self.definitions.is_empty() || self.disabled() {
            return prompt.to_string();
        }
        let mut functions = String::new();
        for function in &self.definitions {
            functions.push_str("- ");
            functions.push_str(&function.name);
            if let Some(description) = function
                .description
                .as_deref()
                .filter(|description| !description.trim().is_empty())
            {
                functions.push_str(": ");
                functions.push_str(description.trim());
            }
            functions.push_str(" — arguments: ");
            functions.push_str(&schema_text(function.parameters.as_ref()));
            functions.push('\n');
        }
        let names: Vec<&str> = self.definitions.iter().map(|d| d.name.as_str()).collect();

        // A forced choice gets its own brief, and it is measured rather than invented:
        // on gpt-5-auto the generator brief below answered a greeting in prose 4 times
        // out of 4 even with "MUST be a request" in its last line, while this strict
        // framing produced the JSON call 6 times out of 6 and still picked the right
        // function for a weather or a door question.
        if self.forces_a_call() {
            let demand = match &self.choice {
                Some(Choice::Named(name)) => {
                    format!("The client requires a call to the function \"{name}\" this turn.")
                }
                _ => "The client requires a tool call this turn.".to_string(),
            };
            let format_line = match &self.choice {
                Some(Choice::Named(name)) => format!(
                    "Answer format — exactly this and nothing else:\n\
{{\"name\": \"{name}\", \"arguments\": {{<arguments>}}}}"
                ),
                _ => "Pick the most fitting function. Answer format — exactly this and nothing \
else:\n{\"name\": \"<function>\", \"arguments\": {<arguments>}}"
                    .to_string(),
            };
            return format!(
                "[system]\n{demand} A worded answer is not allowed, even for a greeting: reply \
only with one JSON function call.\n\nFunctions:\n{functions}\n{prompt}\n\n[system]\n{format_line}"
            );
        }

        // Only the free-choice case reaches this point: a forced `tool_choice` left
        // through its own brief above.
        let system = format!(
            "You write requests for an external executor. You have no tools and no data \
of your own: your whole job is to put the request into the shape the executor runs.\
\n\nReply with one JSON object and nothing else:\n\
{{\"name\": \"<function>\", \"arguments\": {{<arguments>}}}}\n\n\
Functions the executor can run:\n{functions}\n\
No prose, no markdown fences, no explanation — the executor reads the JSON, not you.\
\n\nWHEN TO WRITE A REQUEST: Write a request when the task needs one of the functions; \
otherwise answer the question in plain text.",
        );
        // The reminder is the last thing the model reads, and for a forced choice it
        // has to say so itself: a generic "if this request needs..." was followed
        // only some of the time when the client sent `tool_choice: required`.
        let reminder = match &self.choice {
            Some(Choice::Named(name)) => format!(
                "this turn MUST be a request for \"{name}\" — your entire reply is that \
one JSON object, with no prose before it or after it."
            ),
            Some(Choice::Required) => format!(
                "this turn MUST be a request for one of [{}] — your entire reply is that \
one JSON object, with no prose before it or after it.",
                names.join(", ")
            ),
            _ => format!(
                "if this request needs any of [{}], your entire reply must be that one JSON \
object and nothing else.",
                names.join(", ")
            ),
        };
        format!("[system]\n{system}\n\n{prompt}\n\n[system]\nREMINDER: {reminder}")
    }

    /// Does the client demand a call this turn (`required` or a named function)?
    #[must_use]
    pub fn forces_a_call(&self) -> bool {
        matches!(self.choice, Some(Choice::Required | Choice::Named(_)))
    }

    /// Scans an answer for calls, returning the calls and the text without them.
    #[must_use]
    pub fn parse(&self, raw: &str) -> ParsedCalls {
        parse_with(&self.available(), raw)
    }

    /// Validate the complete answer before any model-generated call can leave the gateway.
    pub(crate) fn resolve_answer(&self, raw: &str) -> Result<ParsedCalls, &'static str> {
        if self.disabled() || self.is_empty() {
            return Ok(ParsedCalls {
                text: raw.to_owned(),
                ..Default::default()
            });
        }
        let mut parsed = self.parse(raw);
        if parsed.calls.is_empty() && self.forces_a_call() {
            return Err("required tool call missing");
        }
        if !self.parallel() && parsed.calls.len() > 1 {
            return Err("unexpected parallel tool calls");
        }
        // A second/unclosed explicit block is not ordinary prose and is never executable.
        let remaining = parsed.text.to_ascii_lowercase();
        if ["<tool_call", "<function_call", "<invoke "]
            .iter()
            .any(|tag| remaining.contains(*tag))
        {
            return Err("incomplete or multiple tool control blocks");
        }
        if parsed.calls.is_empty() {
            if parsed.text.trim().is_empty() {
                return Err("upstream returned no usable text or tool call");
            }
            if !parsed.saw_syntax || parsed.text == raw.trim() {
                parsed.text = ESCAPE_TAG.replace_all(raw, "").into_owned();
            }
        }
        Ok(parsed)
    }
}

/// The first JSON value of `text`, ignoring anything after it.
///
/// The site model sometimes closes its JSON object and then adds stray trailing
/// brackets (`...}}]}` — seen live on chatgpt.com); `serde_json::from_str` rejects
/// the whole text for the extra data and the call is lost as prose. Reading just
/// the first value recovers it.
fn first_value(text: &str) -> Result<Value, serde_json::Error> {
    Value::deserialize(&mut serde_json::Deserializer::from_str(text))
}

/// Scanning core, shared by the whole-answer and streaming paths.
///
/// Takes the allow-list rather than `&self` so [`StreamSieve`] can parse a
/// captured block without owning a [`ToolConfig`].
#[allow(clippy::too_many_lines)] // one scanner, four accepted spellings, in order
fn parse_with(available: &BTreeSet<&str>, raw: &str) -> ParsedCalls {
    // chatgpt.com wraps literal output in `<escape>`; a call inside one is still a
    // call, and the tags are not something the caller ever asked to see.
    let unwrapped = ESCAPE_TAG.replace_all(raw, "");
    let raw = unwrapped.trim();
    {
        let mut parsed = ParsedCalls {
            calls: Vec::new(),
            text: raw.to_string(),
            saw_syntax: SYNTAX.is_match(raw),
        };
        // Nothing was declared, so nothing in this answer can be a call. Returning the
        // text as it is keeps real JSON (or prose with braces in it) from being scanned
        // away by a matcher that has nothing to match against.
        if available.is_empty() {
            return parsed;
        }
        if !parsed.saw_syntax {
            return parsed;
        }

        // 1. The format we ask for.
        if let Some(root) = ROOT.captures(raw) {
            let whole = root.get(0).expect("group 0 always matches");
            let inner = root.get(1).map(|m| m.as_str()).unwrap_or_default();
            for call in CALL.captures_iter(inner) {
                let body = call.get(1).map(|m| m.as_str()).unwrap_or_default();
                let Some(name) = NAME_TAG
                    .captures(body)
                    .and_then(|c| c.get(1))
                    .map(|m| m.as_str())
                else {
                    continue;
                };
                let arguments = PARAMS_TAG
                    .captures(body)
                    .and_then(|c| c.get(1))
                    .map_or("{}", |m| m.as_str());
                push_call(&mut parsed.calls, name, arguments, available);
            }
            let mut start = whole.start();
            let mut end = whole.end();
            // A fence around the block is part of the call, not of the answer.
            if let Some(found) = FENCE_OPEN_TAIL.find(&parsed.text[..start])
                && found.end() == start
            {
                start = found.start();
            }
            if let Some(found) = FENCE_CLOSE_HEAD.find(&parsed.text[end..])
                && found.start() == 0
            {
                end += found.end();
            }
            remove_block(&mut parsed.text, start, end);
            return parsed;
        }

        // 2. The `<function_call><name>/<arguments>` spelling some models prefer.
        if let Some(found) = FUNCTION_CALL.captures(raw) {
            let whole = found.get(0).expect("group 0 always matches");
            let inner = found.get(1).map(|m| m.as_str()).unwrap_or_default();
            let name = NAME_TAG_F
                .captures(inner)
                .and_then(|c| c.get(1))
                .map(|m| m.as_str())
                .unwrap_or_default();
            let arguments = ARGS_TAG
                .captures(inner)
                .and_then(|c| c.get(1))
                .map_or("{}", |m| m.as_str());
            push_call(&mut parsed.calls, name, arguments, available);
            let mut start = whole.start();
            let mut end = whole.end();
            // A fence around the block is part of the call, not of the answer.
            if let Some(found) = FENCE_OPEN_TAIL.find(&parsed.text[..start])
                && found.end() == start
            {
                start = found.start();
            }
            if let Some(found) = FENCE_CLOSE_HEAD.find(&parsed.text[end..])
                && found.start() == 0
            {
                end += found.end();
            }
            remove_block(&mut parsed.text, start, end);
            return parsed;
        }

        // 3. One generated call object: `{"name": "…", "arguments": {…}}`. This is the
        // shape chatgpt.com is asked for — see `inject_requests` — and it is a *single*
        // call, not an envelope, so it is tried before the envelope case: that case
        // trims the text at the first `{` whether or not it parses as calls.
        if let Some(start) = raw.find('{') {
            let before = raw[..start].trim_end();
            let fence = FENCE_OPEN_TAIL.find(before);
            let prose = fence
                .as_ref()
                .map_or(before, |m| before[..m.start()].trim_end());
            let tail = if fence.is_some() {
                raw[start..]
                    .strip_suffix("```")
                    .unwrap_or(&raw[start..])
                    .trim_end()
            } else {
                &raw[start..]
            };
            if let Ok(value) = first_value(tail) {
                let name = value
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                if !name.is_empty() {
                    let arguments = value
                        .get("arguments")
                        .or_else(|| value.get("parameters"))
                        .or_else(|| value.get("args"));
                    let rendered = match arguments {
                        Some(Value::String(text)) => text.clone(),
                        Some(other) => other.to_string(),
                        None => "{}".to_string(),
                    };
                    let before = parsed.calls.len();
                    push_call(&mut parsed.calls, name, &rendered, available);
                    if parsed.calls.len() > before {
                        // Whatever prose preceded the object stays the answer; the call
                        // itself is removed from it.
                        prose.clone_into(&mut parsed.text);
                        return parsed;
                    }
                }
            }

            // 4. A JSON envelope must consume the entire payload.
            let before = parsed.calls.len();
            if let Ok(envelope) = serde_json::from_str::<Value>(tail)
                && let Some(list) = envelope.get("tool_calls").and_then(Value::as_array)
            {
                for entry in list {
                    let name = entry
                        .get("function")
                        .and_then(|f| f.get("name"))
                        .or_else(|| entry.get("name"))
                        .or_else(|| entry.get("tool_name"))
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    let arguments = entry
                        .get("function")
                        .and_then(|f| f.get("arguments"))
                        .or_else(|| entry.get("arguments"))
                        .or_else(|| entry.get("parameters"));
                    let rendered = match arguments {
                        Some(Value::String(text)) => text.clone(),
                        Some(other) => other.to_string(),
                        None => "{}".to_string(),
                    };
                    push_call(&mut parsed.calls, name, &rendered, available);
                }
            }
            // Cutting the text at the brace is only right when a call actually came
            // out of the envelope; otherwise an ordinary JSON-shaped answer would lose
            // its whole body.
            if parsed.calls.len() > before {
                prose.clone_into(&mut parsed.text);
            }
        }
        parsed
    }
}

/// Instruction used when a call is mandatory but no name was forced.
///
/// A separate function only because the reference gates it on a hosted-tool
/// flag we do not implement; keeping the string in one place makes that visible.
fn result_required_instruction() -> String {
    "You MUST call at least one available tool and must not write a plain-text reply.".to_string()
}

/// JSON text of a schema, defaulting to a permissive object.
fn schema_text(schema: Option<&Value>) -> String {
    match schema {
        Some(value) => value.to_string(),
        // The site has no schema channel, so an absent schema is expressed to the
        // model as "any object", which is what a client sending no `parameters`
        // means by the OpenAI default.
        None => "{\"type\":\"object\"}".to_string(),
    }
}

/// Validates one parsed call and appends it.
fn push_call(calls: &mut Vec<ToolCall>, name: &str, arguments: &str, available: &BTreeSet<&str>) {
    let name = unescape_html(name.trim());
    if !available.contains(name.as_str()) {
        return;
    }
    // The OpenAI field is a JSON *string*, and clients parse it. A call whose
    // arguments are not a JSON object is dropped rather than forwarded: the
    // reference does the same, and a client that gets `not json` back cannot do
    // anything useful with it.
    let arguments = normalize_arguments(arguments);
    let Ok(parsed) = serde_json::from_str::<Value>(&arguments) else {
        return;
    };
    if !parsed.is_object() {
        return;
    }
    calls.push(ToolCall {
        id: Some(format!("call_{}", Uuid::new_v4().simple())),
        r#type: Some("function".to_string()),
        function: FunctionCall { name, arguments },
        index: Some(u32::try_from(calls.len()).unwrap_or(u32::MAX)),
    });
}

/// Normalises the argument text: empty becomes `{}`, valid JSON is re-encoded
/// compactly, anything else is passed through so the caller can see it failed.
fn normalize_arguments(value: &str) -> String {
    let value = unescape_html(value.trim());
    if value.is_empty() {
        return "{}".to_string();
    }
    match serde_json::from_str::<Value>(&value) {
        Ok(parsed) => parsed.to_string(),
        Err(_) => value,
    }
}

/// Renders previous calls back into the transcript as the XML convention.
///
/// Used when a client re-sends history (`assistant.tool_calls` + `role: "tool"`)
/// in a fresh conversation: the site only ever sees one prompt, so the pair has
/// to be expressed in the text the model reads.
pub fn render_calls_xml(calls: &[ToolCall]) -> String {
    if calls.is_empty() {
        return String::new();
    }
    let mut out = String::from("<tool_calls>");
    for call in calls {
        let name = call.function.name.trim();
        if !NAME_OK.is_match(name) {
            continue;
        }
        out.push_str("\n  <tool_call>");
        if let Some(id) = call.id.as_deref().filter(|id| !id.is_empty()) {
            out.push_str("\n    <tool_call_id>");
            out.push_str(&escape_html(id));
            out.push_str("</tool_call_id>");
        }
        out.push_str("\n    <tool_name>");
        out.push_str(&escape_html(name));
        out.push_str("</tool_name>\n    <parameters>");
        out.push_str(&normalize_arguments(&call.function.arguments));
        out.push_str("</parameters>\n  </tool_call>");
    }
    out.push_str("\n</tool_calls>");
    out
}

/// Removes a matched block and trims what is left.
fn remove_block(text: &mut String, start: usize, end: usize) {
    if start < end && end <= text.len() {
        *text = format!("{}{}", &text[..start], &text[end..])
            .trim()
            .to_string();
    }
}

/// The `&`-entities a model may emit inside `<parameters>`.
///
/// Hand-rolled instead of pulling a dependency for five replacements; anything
/// that is not one of these is left alone, which is what the reference does too.
fn unescape_html(value: &str) -> String {
    if !value.contains('&') {
        return value.to_string();
    }
    value
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&amp;", "&")
}

/// Escapes a name for XML output. Names are restricted to a safe alphabet, so
/// this only ever fires for values we generated ourselves.
fn escape_html(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// Buffers a streamed answer so an in-progress `<tool_calls>` block never
/// reaches the client.
///
/// Without this, a streaming caller sees raw XML arrive as content deltas and
/// then a `tool_calls` payload duplicating what it already received — the worst
/// of both worlds: an assistant message with markup in it, and a call the client
/// may or may not dispatch. The sieve holds back only what could still turn out
/// to be a call: everything before the opening tag streams immediately, the
/// block itself is withheld, and if the block turns out to be unusable (bad
/// arguments, an undeclared tool) its text is released verbatim so the user
/// still sees whatever the model actually wrote.
#[derive(Debug)]
pub struct StreamSieve {
    available: BTreeSet<String>,
    buffer: String,
    capturing: bool,
    /// The answer opened with `{`: it may be the one-object request the generator
    /// brief asks for, so it is held until it either parses into calls or the stream
    /// ends. Without this the JSON would be released to the client as prose and
    /// nothing would be left to parse.
    json_hold: bool,
    done: bool,
}

/// What one [`StreamSieve::feed`] call produced.
#[derive(Debug, Default)]
pub struct SieveOutput {
    /// Text safe to send to the client now.
    pub safe_text: String,
    /// Calls that were completed and validated by this chunk.
    pub calls: Vec<ToolCall>,
    /// Whether a candidate block ended here (so the caller knows to check
    /// `calls` before treating `safe_text` as the full remainder).
    pub complete: bool,
}

const OPEN_TAG: &str = "<tool_calls";
const CLOSE_TAG: &str = "</tool_calls>";

impl StreamSieve {
    /// Builds a sieve for the tools this request declared.
    #[must_use]
    pub fn new(config: &ToolConfig) -> Self {
        Self {
            available: config.available().into_iter().map(str::to_owned).collect(),
            buffer: String::new(),
            capturing: false,
            json_hold: false,
            done: false,
        }
    }

    /// The declared names as a borrowed allow-list, which is what the scanner
    /// takes (it runs per delta, so it borrows rather than clones).
    fn allow(&self) -> BTreeSet<&str> {
        self.available.iter().map(String::as_str).collect()
    }

    /// Feeds one upstream delta.
    pub fn feed(&mut self, chunk: &str) -> SieveOutput {
        if self.done {
            // A call has already been taken from this response. Anything the model
            // says afterwards is dropped, not forwarded: clients stop reading
            // content once they see `tool_calls`, and in practice the trailing text
            // is the fence the call was wrapped in arriving late, which would show
            // up as a stray ```html in the answer.
            return SieveOutput::default();
        }
        if chunk.is_empty() {
            return SieveOutput::default();
        }
        // `buffer` holds whatever the previous call could not decide: either a
        // trailing prefix that might become an opening tag, or — while capturing —
        // the block assembled so far. Text before it in this delta is safe either
        // way and is released immediately.
        let carried = std::mem::take(&mut self.buffer);
        let mut available = format!("{carried}{chunk}");
        let mut released = String::new();

        if self.json_hold {
            // Held until the object closes: `serde_json` needs the whole thing, so
            // nothing can be decided from a prefix.
            self.buffer = available;
            let parsed = parse_with(&self.allow(), &self.buffer);
            if parsed.calls.is_empty() {
                return SieveOutput::default();
            }
            self.buffer.clear();
            self.json_hold = false;
            self.done = true;
            return SieveOutput {
                safe_text: parsed.text,
                calls: parsed.calls,
                complete: true,
            };
        }

        if !self.capturing {
            let lower = available.to_ascii_lowercase();
            match lower.find(OPEN_TAG) {
                None => {
                    // The generator brief's reply is a bare JSON object. Hold it from
                    // the first brace; prose that merely happens to start with `{` is
                    // released untouched by `flush` when it parses into no calls.
                    if available.trim_start().starts_with('{') {
                        self.json_hold = true;
                        self.buffer = available;
                        return SieveOutput::default();
                    }
                    let (safe, pending) = split_open_prefix(&available);
                    self.buffer = pending;
                    return SieveOutput {
                        safe_text: safe,
                        ..Default::default()
                    };
                }
                Some(index) => {
                    self.capturing = true;
                    self.buffer = available[index..].to_string();
                    // Everything before the tag is the model's own words, minus a
                    // code fence that was only there to wrap the call.
                    let mut before = available[..index].to_string();
                    strip_fence_open(&mut before);
                    released.push_str(&before);
                    available.clear();
                }
            }
        }

        // Capturing: `self.buffer` starts the block, and this delta may finish it.
        let mut block = std::mem::take(&mut self.buffer);
        block.push_str(&available);
        let lower = block.to_ascii_lowercase();
        let Some(end) = lower.find(CLOSE_TAG) else {
            // Still inside the block: hold it all, release nothing.
            self.buffer = block;
            return SieveOutput {
                safe_text: released,
                ..Default::default()
            };
        };
        let end = end + CLOSE_TAG.len();
        let matched = block[..end].to_string();
        let remainder = block[end..].to_string();
        let parsed = parse_with(&self.allow(), &matched);
        self.capturing = false;
        self.done = !parsed.calls.is_empty();
        if parsed.calls.is_empty() {
            // Unusable block: give the model's own words back rather than
            // swallowing an answer the user can still use.
            released.push_str(&matched);
            released.push_str(&remainder);
            return SieveOutput {
                safe_text: released,
                calls: Vec::new(),
                complete: true,
            };
        }
        // The text after a real call block is the model's commentary, minus the
        // fence that closed the one the call was wrapped in.
        released.push_str(strip_fence_close(&remainder));
        SieveOutput {
            safe_text: released,
            calls: parsed.calls,
            complete: true,
        }
    }

    /// Releases whatever the stream ended holding.
    ///
    /// An unfinished block (the model stopped mid-call, or the socket closed)
    /// still gets parsed: a truncated-but-valid block is a usable call, and
    /// anything else is released as text.
    pub fn flush(&mut self) -> SieveOutput {
        if self.done || self.buffer.is_empty() {
            return SieveOutput::default();
        }
        let raw = std::mem::take(&mut self.buffer);
        let parsed = parse_with(&self.allow(), &raw);
        if !parsed.calls.is_empty() {
            self.done = true;
            return SieveOutput {
                safe_text: String::new(),
                calls: parsed.calls,
                complete: true,
            };
        }
        SieveOutput {
            safe_text: raw,
            calls: Vec::new(),
            complete: parsed.saw_syntax,
        }
    }
}

/// Removes a dangling code fence that opened a block.
///
/// The model very often writes the block inside a fenced code span even though
/// the instructions forbid it. Keeping the fence and dropping the block leaves an
/// empty "xml" fence shell in the answer, which looks like a bug to the user, so
/// the fence is treated as part of the call.
fn strip_fence_open(text: &mut String) {
    // Whatever the sieve withheld may be a fence (or an empty fenced pair) that
    // was only there to wrap the call. Drop every trailing fence run, including
    // the language tag that follows the backticks.
    loop {
        let trimmed = text.trim_end();
        let Some(open) = last_unclosed_fence(trimmed) else {
            // A closed pair at the tail: drop it only if it is empty, otherwise it
            // was a code sample the model meant to show.
            match last_closed_empty_fence(trimmed) {
                Some(at) => {
                    text.truncate(at);
                    continue;
                }
                None => break,
            }
        };
        text.truncate(open);
    }
}

/// Start of a trailing ```...``` pair whose body is empty.
///
/// A language tag counts as empty body: "```xml\n\n```" is an empty block, not a
/// code sample, and it is the exact shape the model emits before a real call.
fn last_closed_empty_fence(text: &str) -> Option<usize> {
    let trimmed = text.trim_end();
    let close = trimmed.rfind("```")?;
    if !trimmed[close + 3..].trim().is_empty() {
        return None;
    }
    let open = trimmed[..close].rfind("```")?;
    // Body is the opener's language line plus whatever follows it. Only the first
    // word is a language tag; anything after that would be code.
    let body = &trimmed[open + 3..close];
    let mut lines = body.lines();
    let first = lines.next().unwrap_or_default().trim();
    let rest_is_blank = lines.all(|line| line.trim().is_empty());
    let first_is_a_tag = !first.is_empty()
        && first.len() <= 16
        && first
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "_+.-".contains(c));
    if rest_is_blank && (first.is_empty() || first_is_a_tag) {
        Some(open)
    } else {
        None
    }
}

/// Removes a closing fence that followed a block.
fn strip_fence_close(text: &str) -> &str {
    match FENCE_CLOSE_HEAD.find(text) {
        Some(found) if found.start() == 0 => &text[found.end()..],
        _ => text,
    }
}

/// Holds back a trailing fragment that might still turn into a call.
///
/// Two things qualify: a prefix of `<tool_calls` (the tag itself split across
/// deltas), and a code fence that is still open at the end of the text. The fence
/// matters because the model habitually wraps the block in one, sometimes even an
/// empty "xml" pair first; once backticks have been streamed as content they
/// cannot be taken back, so anything from the first unmatched fence onwards is
/// withheld until it either completes into a call or proves to be plain prose.
fn split_open_prefix(value: &str) -> (String, String) {
    let lower = value.to_ascii_lowercase();
    let max = lower.len().min(OPEN_TAG.len() - 1);
    for size in (1..=max).rev() {
        if lower.ends_with(&OPEN_TAG[..size]) {
            let cut = value.len() - size;
            return (value[..cut].to_string(), value[cut..].to_string());
        }
    }
    // An unclosed fence, or a closed-but-empty pair, may be about to wrap a call:
    // both are withheld so backticks never reach the client ahead of the block.
    let mut cut = value.len();
    if let Some(fence) = last_unclosed_fence(value) {
        cut = cut.min(fence);
    }
    if let Some(fence) = last_closed_empty_fence(value) {
        cut = cut.min(fence);
    }
    if cut < value.len() {
        return (value[..cut].to_string(), value[cut..].to_string());
    }
    (value.to_string(), String::new())
}

/// Byte offset of the first backtick run that is never closed again.
///
/// Counting fence markers rather than matching a shape is what makes the empty
/// ```xml / ``` pair work: it opens and closes within the same tail, so the offset
/// moves back to include it as one unit.
fn last_unclosed_fence(value: &str) -> Option<usize> {
    let mut open: Option<usize> = None;
    let mut index = 0;
    while let Some(found) = value[index..].find("```") {
        let at = index + found;
        open = match open {
            None => Some(at),
            Some(_) => None,
        };
        index = at + 3;
    }
    open
}

static FENCE_OPEN_TAIL: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?s)```[A-Za-z0-9_+.-]*\n?$").expect("static pattern"));

static FENCE_CLOSE_HEAD: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?s)^\n?```[ \t]*\n?").expect("static pattern"));
static NAME_OK: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z0-9_-]{1,64}$").expect("static pattern"));
static SYNTAX: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"(?i)<tool_calls|<tool_call|<function_call|<invoke\s|"tool_calls"\s*:|"name"\s*:\s*"[^"]+"\s*,\s*"arguments""#,
    )
    .expect("static pattern")
});
/// The site's own marker around literal text it does not want rendered. It wraps
/// answers that look like code or HTML, JSON calls included, and is not part of what
/// the model said.
static ESCAPE_TAG: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?is)</?escape>").expect("static pattern"));
static ROOT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?is)<tool_calls\s*>(.*?)</tool_calls\s*>").expect("static pattern")
});
static CALL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?is)<tool_call\s*>(.*?)</tool_call\s*>").expect("static pattern")
});
static NAME_TAG: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?is)<tool_name\s*>(.*?)</tool_name\s*>").expect("static pattern")
});
static PARAMS_TAG: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?is)<parameters\s*>(.*?)</parameters\s*>").expect("static pattern")
});
static FUNCTION_CALL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?is)<function_call\s*>(.*?)</function_call\s*>").expect("static pattern")
});
static NAME_TAG_F: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?is)<name\s*>(.*?)</name\s*>").expect("static pattern"));
static ARGS_TAG: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?is)<arguments\s*>(.*?)</arguments\s*>").expect("static pattern")
});

/// Renders an OpenAI message list as the plain text a web endpoint can accept.
///
/// Site-agnostic on purpose: every web chat box takes one blob of text, so the
/// flattening rule — one `[role]` block per turn, tool results labelled with their
/// id, tool calls rendered back in the same XML the bridge parses — is the same
/// everywhere. A leaf that needs a different shape can post-process this.
#[must_use]
pub fn render_messages(messages: &[ChatMessage]) -> String {
    let mut blocks: Vec<String> = Vec::with_capacity(messages.len());
    for message in messages {
        let role = message.role.trim().to_ascii_lowercase();
        let mut text = message
            .content
            .as_ref()
            .and_then(MessageContent::as_text)
            .unwrap_or_default();
        if role == "tool" {
            let id = message.tool_call_id.as_deref().unwrap_or("unknown");
            text = format!("Tool result ({id}): {text}");
        }
        if let Some(calls) = message
            .tool_calls
            .as_ref()
            .filter(|calls| !calls.is_empty())
        {
            let rendered = render_calls_xml(calls);
            if !rendered.is_empty() {
                if !text.is_empty() {
                    text.push('\n');
                }
                text.push_str(&rendered);
            }
        }
        if text.trim().is_empty() {
            // An assistant turn that only called tools, or an empty system
            // message: nothing to say to the model, so no block.
            continue;
        }
        let role = if role.is_empty() {
            "user".to_string()
        } else {
            role
        };
        // OpenAI names distinguish participants with the same role. JSON
        // quoting keeps newlines in a name out of the transcript structure.
        if let Some(name) = message.name.as_deref().filter(|name| !name.is_empty()) {
            blocks.push(format!("[{role} name={}]\n{text}", Value::from(name)));
        } else {
            blocks.push(format!("[{role}]\n{text}"));
        }
    }
    blocks.join("\n\n")
}

#[cfg(test)]
mod tests {
    use serde_json::Map;

    use super::*;

    fn weather_tool() -> Tool {
        Tool {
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
        }
    }

    fn config(choice: Option<&ToolChoice>, parallel: Option<bool>) -> ToolConfig {
        ToolConfig::from_request(Some(&vec![weather_tool()]), choice, parallel)
            .expect("config must validate")
    }

    #[test]
    fn replay_keeps_authors_and_parallel_results_bound_to_their_original_calls() {
        let messages: Vec<ChatMessage> = serde_json::from_value(serde_json::json!([
            {"role":"system","content":"Answer using only reported values."},
            {"role":"user","name":"Alice","content":"Compare A with B."},
            {"role":"assistant","content":"I'll request both."},
            {"role":"user","name":"Bob","content":"Then compute B minus A."},
            {"role":"assistant","tool_calls":[
                {"id":"a<&","function":{"name":"lookup","arguments":"{\"site\":\"A\"}"}},
                {"id":"b","function":{"name":"lookup","arguments":"{\"site\":\"B\"}"}}
            ]},
            {"role":"tool","tool_call_id":"b","content":"12"},
            {"role":"tool","tool_call_id":"a<&","content":"7"},
            {"role":"user","name":"Alice","content":"Which site is larger?"}
        ]))
        .unwrap();
        let text = render_messages(&messages);
        assert_eq!(text.matches("<tool_call_id>").count(), 2);
        let mut tail = text.as_str();
        for piece in [
            "[system]\nAnswer using only reported values.",
            "[user name=\"Alice\"]\nCompare A with B.",
            "[assistant]\nI'll request both.",
            "[user name=\"Bob\"]\nThen compute B minus A.",
            "<tool_call_id>a&lt;&amp;</tool_call_id>",
            r#"<parameters>{"site":"A"}</parameters>"#,
            "<tool_call_id>b</tool_call_id>",
            r#"<parameters>{"site":"B"}</parameters>"#,
            "[tool]\nTool result (b): 12",
            "[tool]\nTool result (a<&): 7",
            "[user name=\"Alice\"]\nWhich site is larger?",
        ] {
            tail = tail
                .split_once(piece)
                .unwrap_or_else(|| panic!("missing or out of order: {piece}"))
                .1;
        }
        assert!(tail.is_empty());
    }
    #[test]
    fn unnamed_transcript_stays_byte_exact_and_named_authors_stay_on_one_line() {
        assert_eq!(
            render_messages(&[ChatMessage::text("user", "Hi")]),
            "[user]\nHi"
        );
        let mut named = ChatMessage::text("user", "Hello");
        named.name = Some("Team\nA".into());
        assert_eq!(render_messages(&[named]), "[user name=\"Team\\nA\"]\nHello");
    }
    #[test]
    fn auto_injection_carries_the_contract_and_the_prompt() {
        let injected = config(None, None).inject("what is the weather?");
        assert!(injected.starts_with("[system]\n"));
        assert!(injected.contains("Tool: get_weather"));
        assert!(injected.contains("Description: Weather for a city"));
        assert!(injected.contains("<tool_calls>"));
        assert!(injected.contains(
            "WHEN TO CALL: Call a tool when it is clearly needed. Otherwise respond in plain text."
        ));
        // The instructions bracket the prompt: a leading block alone is ignored
        // often enough that the reminder has to come last too.
        assert!(injected.contains("what is the weather?"));
        assert!(injected.ends_with("do not invent its result."));
        assert!(injected.contains("TOOL REMINDER:"));
    }

    #[test]
    fn json_in_an_answer_with_no_declared_tools_is_left_alone() {
        // A plain text request can legitimately answer with JSON. With no tools
        // declared there is nothing to match against, and the scanner used to trim
        // such an answer down to empty.
        let bare = ToolConfig::from_request(None, None, None).expect("no tools is valid");
        let parsed = bare.parse(r#"{"name": "get_weather", "arguments": {"city": "Perm"}}"#);
        assert!(parsed.calls.is_empty());
        assert!(
            parsed.text.contains("get_weather"),
            "text was: {:?}",
            parsed.text
        );
    }

    #[test]
    fn an_envelope_naming_no_known_tool_keeps_the_text_too() {
        let config = config(None, None);
        let parsed = config.parse(r#"{"tool_calls": [{"function": {"name": "not_declared"}}]}"#);
        assert!(parsed.calls.is_empty());
        assert!(
            parsed.text.contains("not_declared"),
            "text was: {:?}",
            parsed.text
        );
    }

    #[test]
    fn only_required_and_named_choices_require_a_call() {
        let required = config(Some(&ToolChoice::Mode("required".into())), None);
        assert!(required.forces_a_call());
        let named_choice = ToolChoice::Named {
            r#type: "function".into(),
            function: crate::types::openai::NamedFunction {
                name: "get_weather".into(),
            },
        };
        let named = config(Some(&named_choice), None);
        assert!(named.forces_a_call());
        assert!(!config(None, None).forces_a_call());
        assert!(!config(Some(&ToolChoice::Mode("auto".into())), None).forces_a_call());
    }

    #[test]
    fn a_forced_choice_gets_the_strict_brief_not_the_generator_one() {
        let required = config(Some(&ToolChoice::Mode("required".into())), None);
        let brief = required.inject_requests("hi");
        assert!(
            brief.contains("The client requires a tool call this turn"),
            "{brief}"
        );
        assert!(
            brief.contains("A worded answer is not allowed, even for a greeting"),
            "{brief}"
        );
        assert!(brief.contains("Pick the most fitting function"), "{brief}");
        // The generator brief is what fails a forced choice on the live model.
        assert!(
            !brief.contains("You write requests for an external executor"),
            "{brief}"
        );

        let named_choice = ToolChoice::Named {
            r#type: "function".into(),
            function: crate::types::openai::NamedFunction {
                name: "get_weather".into(),
            },
        };
        let named = config(Some(&named_choice), None).inject_requests("hi");
        assert!(
            named.contains("requires a call to the function \"get_weather\""),
            "{named}"
        );
        assert!(!named.contains("Pick the most fitting function"), "{named}");

        // Plain generator brief for auto: "write one when the task needs one".
        let auto = config(None, None).inject_requests("hi");
        assert!(auto.contains("WHEN TO WRITE A REQUEST: Write a request when the task needs one"));
    }

    #[test]
    fn named_choice_forces_that_tool() {
        let forced = ToolChoice::Named {
            r#type: "function".into(),
            function: crate::types::openai::NamedFunction {
                name: "get_weather".into(),
            },
        };
        let injected = config(Some(&forced), None).inject("hi");
        assert!(injected.contains(
            "WHEN TO CALL: You MUST call the tool named \"get_weather\" and must not write a plain-text reply."
        ));
    }

    #[test]
    fn required_choice_matches_the_reference_wording() {
        let injected = config(Some(&ToolChoice::Mode("required".into())), None).inject("hi");
        assert!(injected.contains(
            "WHEN TO CALL: You MUST call at least one available tool and must not write a plain-text reply."
        ));
    }

    #[test]
    fn none_injects_nothing() {
        let cfg = config(Some(&ToolChoice::Mode("none".into())), None);
        assert_eq!(cfg.inject("hi"), "hi");
        assert!(cfg.disabled());
    }

    #[test]
    fn no_tools_means_no_block() {
        let cfg = ToolConfig::from_request(None, None, None).expect("valid");
        assert!(cfg.is_empty());
        assert_eq!(cfg.inject("hi"), "hi");
    }

    #[test]
    fn parses_the_xml_block_and_strips_it_from_the_text() {
        let cfg = config(None, None);
        let answer = "Let me check.\n<tool_calls>\n  <tool_call>\n    <tool_name>get_weather</tool_name>\n    <parameters>{\"city\": \"Perm\"}</parameters>\n  </tool_call>\n</tool_calls>";
        let parsed = cfg.parse(answer);
        assert_eq!(parsed.calls.len(), 1);
        assert_eq!(parsed.calls[0].function.name, "get_weather");
        assert_eq!(parsed.calls[0].function.arguments, r#"{"city":"Perm"}"#);
        assert!(
            parsed.calls[0]
                .id
                .as_deref()
                .is_some_and(|id| id.starts_with("call_"))
        );
        assert_eq!(parsed.calls[0].index, Some(0));
        assert_eq!(parsed.text, "Let me check.");
        assert!(parsed.saw_syntax);
    }

    #[test]
    fn parses_several_calls_in_one_block() {
        let cfg = ToolConfig::from_request(
            Some(&vec![
                weather_tool(),
                Tool {
                    r#type: Some("function".into()),
                    function: FunctionDefinition {
                        name: "get_time".into(),
                        description: None,
                        parameters: None,
                    },
                },
            ]),
            None,
            Some(true),
        )
        .expect("valid");
        let answer = "<tool_calls><tool_call><tool_name>get_weather</tool_name><parameters>{\"city\":\"Perm\"}</parameters></tool_call><tool_call><tool_name>get_time</tool_name><parameters>{}</parameters></tool_call></tool_calls>";
        let parsed = cfg.parse(answer);
        assert_eq!(parsed.calls.len(), 2);
        assert_eq!(parsed.calls[1].function.name, "get_time");
        assert_eq!(parsed.calls[1].index, Some(1));
        assert!(parsed.text.is_empty());
    }

    #[test]
    fn drops_calls_to_undeclared_functions() {
        let cfg = config(None, None);
        let answer = "<tool_calls><tool_call><tool_name>run_shell</tool_name><parameters>{\"cmd\":\"rm -rf /\"}</parameters></tool_call></tool_calls>";
        let parsed = cfg.parse(answer);
        assert!(
            parsed.calls.is_empty(),
            "an invented tool must never be forwarded"
        );
        assert!(parsed.saw_syntax);
    }

    #[test]
    fn drops_arguments_that_are_not_a_json_object() {
        let cfg = config(None, None);
        let answer = "<tool_calls><tool_call><tool_name>get_weather</tool_name><parameters>city=Perm</parameters></tool_call></tool_calls>";
        let parsed = cfg.parse(answer);
        assert!(parsed.calls.is_empty());
    }

    #[test]
    fn missing_parameters_default_to_an_empty_object() {
        let cfg = config(None, None);
        let answer =
            "<tool_calls><tool_call><tool_name>get_weather</tool_name></tool_call></tool_calls>";
        let parsed = cfg.parse(answer);
        assert_eq!(parsed.calls.len(), 1);
        assert_eq!(parsed.calls[0].function.arguments, "{}");
    }

    #[test]
    fn parses_the_function_call_spelling() {
        let cfg = config(None, None);
        let answer = "checking<function_call><name>get_weather</name><arguments>{\"city\":\"Perm\"}</arguments></function_call>";
        let parsed = cfg.parse(answer);
        assert_eq!(parsed.calls.len(), 1);
        assert_eq!(parsed.calls[0].function.name, "get_weather");
        assert_eq!(parsed.text, "checking");
    }

    #[test]
    fn parses_a_bare_json_envelope() {
        let cfg = config(None, None);
        let answer = "sure: {\"tool_calls\":[{\"function\":{\"name\":\"get_weather\",\"arguments\":\"{\\\"city\\\":\\\"Perm\\\"}\"}}]}";
        let parsed = cfg.parse(answer);
        assert_eq!(parsed.calls.len(), 1);
        assert_eq!(parsed.calls[0].function.arguments, r#"{"city":"Perm"}"#);
        assert_eq!(parsed.text, "sure:");
    }

    #[test]
    fn prose_without_syntax_is_returned_untouched() {
        let cfg = config(None, None);
        let parsed = cfg.parse("It is -12 degrees in Perm.");
        assert!(parsed.calls.is_empty());
        assert_eq!(parsed.text, "It is -12 degrees in Perm.");
        assert!(!parsed.saw_syntax);
    }

    #[test]
    fn rendering_previous_calls_matches_the_injected_convention() {
        let calls = vec![ToolCall {
            id: Some("call_1".into()),
            r#type: Some("function".into()),
            function: FunctionCall {
                name: "get_weather".into(),
                arguments: "{\"city\": \"Perm\"}".into(),
            },
            index: None,
        }];
        let rendered = render_calls_xml(&calls);
        assert!(rendered.starts_with("<tool_calls>"));
        assert!(rendered.contains("<tool_name>get_weather</tool_name>"));
        assert!(rendered.contains(r#"<parameters>{"city":"Perm"}</parameters>"#));
        assert!(rendered.ends_with("</tool_calls>"));
    }

    #[test]
    fn the_exact_live_answer_parses() {
        // Copied verbatim from a live grok.com response (2026-12-14) that the
        // gateway failed to turn into a tool call. Kept as its own test because
        // the shape differs from the hand-written ones in ways that mattered.
        let cfg = ToolConfig::from_request(
            Some(&vec![Tool {
                r#type: Some("function".into()),
                function: FunctionDefinition {
                    name: "lookup_internal_record".into(),
                    description: Some("Look up a private internal record by id".into()),
                    parameters: Some(serde_json::json!({
                        "type": "object",
                        "properties": {"record_id": {"type": "string"}},
                        "required": ["record_id"]
                    })),
                },
            }]),
            Some(&ToolChoice::Mode("required".into())),
            None,
        )
        .expect("valid");
        let answer = "```html\n<tool_calls>\n  <tool_call>\n    <tool_name>lookup_internal_record</tool_name>\n    <parameters>{\"record_id\": \"A-1\"}</parameters>\n  </tool_call>\n</tool_calls>\n```";
        let parsed = cfg.parse(answer);
        assert_eq!(
            parsed.calls.len(),
            1,
            "saw syntax: {}, text: {:?}",
            parsed.saw_syntax,
            parsed.text
        );
        assert_eq!(parsed.calls[0].function.name, "lookup_internal_record");
        assert_eq!(parsed.calls[0].function.arguments, r#"{"record_id":"A-1"}"#);
        // Observed live: the answer was left as an empty ```xml shell once the
        // block was taken, which reads as a broken response.
        assert!(parsed.text.is_empty(), "leftover text: {:?}", parsed.text);
    }

    #[test]
    fn a_block_wrapped_in_a_markdown_fence_still_parses() {
        // Observed live: the model wraps the block in ```html despite the
        // instruction not to. The call is perfectly usable, so it must be taken.
        let cfg = config(None, None);
        let answer = "I need the tool.\n```html\n<tool_calls>\n  <tool_call>\n    <tool_name>get_weather</tool_name>\n    <parameters>{\"city\": \"Perm\"}</parameters>\n  </tool_call>\n</tool_calls>\n```";
        let parsed = cfg.parse(answer);
        assert_eq!(parsed.calls.len(), 1, "text was: {answer}");
        assert_eq!(parsed.calls[0].function.name, "get_weather");
        assert_eq!(parsed.calls[0].function.arguments, r#"{"city":"Perm"}"#);
        assert!(!parsed.text.contains("tool_call"));
    }

    #[test]
    fn a_tool_of_another_type_is_named_in_the_error() {
        // `web_search` tools have no `function`, and the caller should be told
        // that this type is unsupported rather than that a field is missing.
        let tools: Vec<Tool> = serde_json::from_value(serde_json::json!([{"type": "web_search"}]))
            .expect("must parse");
        assert_eq!(
            ToolConfig::from_request(Some(&tools), None, None),
            Err(ToolConfigError::UnsupportedToolType("web_search".into()))
        );
    }

    #[test]
    fn duplicate_and_invalid_names_are_rejected() {
        let dup = vec![weather_tool(), weather_tool()];
        assert_eq!(
            ToolConfig::from_request(Some(&dup), None, None),
            Err(ToolConfigError::DuplicateName("get_weather".into()))
        );
        let bad = vec![Tool {
            r#type: Some("function".into()),
            function: FunctionDefinition {
                name: "has space".into(),
                description: None,
                parameters: None,
            },
        }];
        assert_eq!(
            ToolConfig::from_request(Some(&bad), None, None),
            Err(ToolConfigError::InvalidName("has space".into()))
        );
    }

    #[test]
    fn forcing_an_undeclared_tool_is_rejected() {
        let forced = ToolChoice::Named {
            r#type: "function".into(),
            function: crate::types::openai::NamedFunction {
                name: "nope".into(),
            },
        };
        assert_eq!(
            ToolConfig::from_request(Some(&vec![weather_tool()]), Some(&forced), None),
            Err(ToolConfigError::InvalidName("nope".into()))
        );
    }

    #[test]
    fn html_entities_inside_parameters_are_decoded() {
        let cfg = config(None, None);
        let answer = "<tool_calls><tool_call><tool_name>get_weather</tool_name><parameters>{\"city\":\"A &amp; B\"}</parameters></tool_call></tool_calls>";
        let parsed = cfg.parse(answer);
        assert_eq!(parsed.calls[0].function.arguments, r#"{"city":"A & B"}"#);
    }

    #[test]
    fn parallel_defaults_to_allowed_and_is_reported() {
        assert!(config(None, None).parallel());
        assert!(!config(None, Some(false)).parallel());
    }

    #[test]
    fn empty_parameters_object_survives_json_fallback() {
        let cfg = ToolConfig::from_request(
            Some(&vec![Tool {
                r#type: Some("function".into()),
                function: FunctionDefinition {
                    name: "ping".into(),
                    description: None,
                    parameters: Some(serde_json::json!({"type": "object"})),
                },
            }]),
            None,
            None,
        )
        .expect("valid");
        let parsed = cfg.parse("{\"tool_calls\":[{\"name\":\"ping\",\"parameters\":{}}]}");
        assert_eq!(parsed.calls.len(), 1);
        let args: Map<String, Value> =
            serde_json::from_str(&parsed.calls[0].function.arguments).expect("object");
        assert!(args.is_empty());
    }

    #[test]
    fn sieve_streams_plain_text_immediately() {
        let mut sieve = StreamSieve::new(&config(None, None));
        let out = sieve.feed("It is ");
        assert_eq!(out.safe_text, "It is ");
        assert!(out.calls.is_empty());
        assert!(!out.complete);
        let out = sieve.feed("-12 in Perm.");
        assert_eq!(out.safe_text, "-12 in Perm.");
        assert!(sieve.flush().safe_text.is_empty());
    }

    #[test]
    fn sieve_takes_the_generator_json_object_from_a_stream() {
        // grok-chat-fast answers the generator brief with one JSON object, and it
        // arrives split across deltas. Holding it from the first brace is what keeps
        // the JSON out of `content` and turns it into a call.
        let mut sieve = StreamSieve::new(&config(None, None));
        let deltas = [
            "{\"name\": \"get_weather\", \"argu",
            "ments\": {\"city\": \"Perm\"}}",
            "",
        ];
        let mut safe = String::new();
        let mut calls = Vec::new();
        for delta in deltas {
            let out = sieve.feed(delta);
            safe.push_str(&out.safe_text);
            calls.extend(out.calls);
        }
        assert_eq!(calls.len(), 1, "safe text was: {safe:?}");
        assert_eq!(calls[0].function.name, "get_weather");
        assert_eq!(
            safe, "",
            "the JSON itself must never reach the client: {safe:?}"
        );
    }

    #[test]
    fn a_brace_in_plain_prose_is_released_when_the_stream_ends() {
        let mut sieve = StreamSieve::new(&config(None, None));
        let out = sieve.feed("{\"note\": \"not a call\"}");
        assert_eq!(out.safe_text, "", "held while it could still become a call");
        let rest = sieve.flush();
        assert_eq!(
            rest.safe_text, "{\"note\": \"not a call\"}",
            "released verbatim"
        );
        assert!(rest.calls.is_empty());
    }

    #[test]
    fn sieve_drops_a_fence_that_shares_a_delta_with_the_block() {
        // Live shape: the whole prefix, fence and tag, in one delta.
        let mut sieve = StreamSieve::new(&config(None, None));
        let out = sieve.feed("```html\n\n```\n<tool_calls><tool_call><tool_name>get_weather</tool_name><parameters>{\"city\":\"Perm\"}</parameters></tool_call></tool_calls>");
        assert_eq!(out.calls.len(), 1);
        assert_eq!(out.safe_text, "", "leaked: {:?}", out.safe_text);
    }

    #[test]
    fn sieve_drops_an_empty_fence_the_model_wrote_before_the_block() {
        // Observed live: "```xml\n\n```" then the real block. Both fences belong
        // to the call, so neither may reach the client.
        let mut sieve = StreamSieve::new(&config(None, None));
        let deltas = [
            "**I must use the tool.**\n\n",
            "```xml\n",
            "\n",
            "```\n",
            "<tool_calls>\n",
            "  <tool_call>\n    <tool_name>get_weather</tool_name>\n    <parameters>{\"city\":\"Perm\"}</parameters>\n  </tool_call>\n",
            "</tool_calls>",
        ];
        let mut safe = String::new();
        let mut calls = Vec::new();
        for delta in deltas {
            let out = sieve.feed(delta);
            safe.push_str(&out.safe_text);
            calls.extend(out.calls);
        }
        assert_eq!(calls.len(), 1, "safe text was: {safe:?}");
        assert!(!safe.contains("```"), "fence leaked: {safe:?}");
        assert!(
            safe.contains("I must use the tool."),
            "safe text was: {safe:?}"
        );
    }

    #[test]
    fn sieve_assembles_a_block_delivered_in_many_small_deltas() {
        // This is how the site actually streams, and the shape that once leaked:
        // the sieve dropped its own buffer when a delta arrived mid-block.
        let mut sieve = StreamSieve::new(&config(None, None));
        let deltas = [
            "Let me look.\n```html\n",
            "<tool_calls>\n",
            "  <tool_call>\n",
            "    <tool_name>get_weather</tool_name>\n",
            "    <parameters>{\"city\": \"Perm\"}</parameters>\n",
            "  </tool_call>\n",
            "</tool_calls>\n```",
        ];
        let mut safe = String::new();
        let mut calls = Vec::new();
        for delta in deltas {
            let out = sieve.feed(delta);
            safe.push_str(&out.safe_text);
            calls.extend(out.calls);
        }
        assert_eq!(calls.len(), 1, "safe text was: {safe:?}");
        assert_eq!(calls[0].function.name, "get_weather");
        assert_eq!(calls[0].function.arguments, r#"{"city":"Perm"}"#);
        assert!(!safe.contains("tool_name"), "markup leaked: {safe:?}");
        // The prose before the block survives; the fence around it does not, so
        // the answer cannot end in an empty ```html shell.
        assert!(safe.contains("Let me look."), "safe text was: {safe:?}");
        assert!(!safe.contains("```"), "fence leaked: {safe:?}");
    }

    #[test]
    fn sieve_holds_a_tag_split_across_deltas_and_never_leaks_xml() {
        let mut sieve = StreamSieve::new(&config(None, None));
        assert_eq!(sieve.feed("Checking").safe_text, "Checking");
        // A completing chunk of the opening tag must be held, not streamed.
        let held = sieve.feed("<tool_");
        assert_eq!(held.safe_text, "");
        let out = sieve.feed("calls><tool_call><tool_name>get_weather</tool_name><parameters>{\"city\":\"Perm\"}</parameters></tool_call></tool_calls>");
        assert_eq!(out.safe_text, "");
        assert!(out.complete);
        assert_eq!(out.calls.len(), 1);
        assert_eq!(out.calls[0].function.name, "get_weather");
    }

    #[test]
    fn sieve_releases_an_unusable_block_as_text() {
        let mut sieve = StreamSieve::new(&config(None, None));
        let out = sieve.feed("<tool_calls><tool_call><tool_name>run_shell</tool_name><parameters>{}</parameters></tool_call></tool_calls>");
        assert!(
            out.calls.is_empty(),
            "undeclared tool must not be dispatched"
        );
        assert!(out.complete);
        assert!(
            out.safe_text.contains("<tool_name>run_shell</tool_name>"),
            "text must be preserved: {}",
            out.safe_text
        );
    }

    #[test]
    fn sieve_flush_releases_a_block_cut_off_mid_call() {
        // The stream ended inside the block. Without the closing tag there is no
        // way to know the call was finished, so it is released as text: inventing
        // a call from a fragment would hand the client half an argument list.
        let mut sieve = StreamSieve::new(&config(None, None));
        sieve.feed("<tool_calls><tool_call><tool_name>get_weather</tool_name><parameters>{\"city\":\"Perm\"}</parameters>");
        let out = sieve.flush();
        assert!(out.calls.is_empty());
        assert!(out.safe_text.contains("<tool_name>get_weather</tool_name>"));
    }

    #[test]
    fn sieve_flush_releases_an_unfinished_block_without_calls() {
        let mut sieve = StreamSieve::new(&config(None, None));
        sieve.feed("answer then <tool_calls><tool_call>oops");
        let out = sieve.flush();
        assert!(out.calls.is_empty());
        assert!(out.safe_text.starts_with("<tool_calls><tool_call>oops"));
    }

    #[test]
    fn sieve_drops_everything_after_a_call_was_found() {
        // Live shape: the closing fence of the block arrives as its own later
        // delta. Forwarding trailing text after a call put a bare ```html into the
        // answer, so nothing after the call is passed on.
        let mut sieve = StreamSieve::new(&config(None, None));
        let out = sieve.feed("<tool_calls><tool_call><tool_name>get_weather</tool_name><parameters>{\"city\":\"Perm\"}</parameters></tool_call></tool_calls>");
        assert_eq!(out.calls.len(), 1);
        let trailing = sieve.feed("\n```");
        assert_eq!(trailing.safe_text, "", "leaked: {:?}", trailing.safe_text);
        assert!(trailing.calls.is_empty());
    }
}

#[cfg(test)]
mod request_mode {
    use serde_json::json;

    use super::*;

    fn config() -> ToolConfig {
        ToolConfig::from_request(
            Some(&vec![Tool {
                r#type: Some("function".to_string()),
                function: FunctionDefinition {
                    name: "get_secret_code".to_string(),
                    description: Some("Возвращает секретный код двери".to_string()),
                    parameters: Some(json!({
                        "type": "object",
                        "properties": { "door_id": { "type": "integer" } },
                        "required": ["door_id"],
                    })),
                },
            }]),
            None,
            None,
        )
        .expect("valid tools")
    }

    #[test]
    fn the_generator_brief_never_claims_the_model_has_the_tool() {
        let brief = config().inject_requests("[user]\nкод двери 42");
        assert!(
            brief.contains("You write requests for an external executor"),
            "{brief}"
        );
        assert!(brief.contains("You have no tools and no data"), "{brief}");
        assert!(brief.contains("get_secret_code"), "{brief}");
        assert!(brief.contains("код двери 42"), "{brief}");
        // The first-person bridge wording must not appear: it is what the model refuses.
        assert!(
            !brief.contains("You have access to the following tools"),
            "{brief}"
        );
    }

    #[test]
    fn a_generated_request_becomes_an_openai_call() {
        let parsed = config().parse(r#"{"name": "get_secret_code", "arguments": {"door_id": 42}}"#);
        assert_eq!(parsed.calls.len(), 1, "one call");
        assert!(
            parsed.text.trim().is_empty(),
            "no visible text: {:?}",
            parsed.text
        );
        let call = &parsed.calls[0];
        assert_eq!(call.function.name, "get_secret_code");
        assert_eq!(call.function.arguments, r#"{"door_id":42}"#);
    }

    #[test]
    fn the_site_escape_wrapper_is_stripped_from_the_answer() {
        let parsed = config().parse(
            "<escape>{\"name\": \"get_secret_code\", \"arguments\": {\"door_id\": 7}}</escape>",
        );
        assert_eq!(parsed.calls.len(), 1);
        assert!(parsed.text.trim().is_empty(), "{:?}", parsed.text);
    }

    #[test]
    fn prose_around_a_generated_request_survives_as_the_answer() {
        let parsed = config().parse(
            "Сейчас узнаю.\n{\"name\": \"get_secret_code\", \"arguments\": {\"door_id\": 7}}",
        );
        assert_eq!(parsed.calls.len(), 1);
        assert_eq!(parsed.text.trim(), "Сейчас узнаю.");
    }

    #[test]
    fn a_generated_request_for_an_undeclared_function_is_dropped() {
        let parsed = config().parse(r#"{"name": "run_shell", "arguments": {"cmd": "rm -rf /"}}"#);
        assert!(
            parsed.calls.is_empty(),
            "an invented name must never become a call"
        );
    }

    #[test]
    fn plain_text_with_braces_is_not_mistaken_for_a_call() {
        let parsed = config().parse("Формат такой: {\"name\": x}");
        assert!(parsed.calls.is_empty());
        assert_eq!(parsed.text, "Формат такой: {\"name\": x}");
    }

    #[test]
    fn a_call_with_stray_trailing_brackets_still_parses() {
        let parsed = config()
            .parse(r#"<escape>{"name":"get_secret_code","arguments":{"door":42}}]}</escape>"#);
        assert_eq!(parsed.calls.len(), 1, "{parsed:?}");
        assert_eq!(parsed.calls[0].function.name, "get_secret_code");
        assert_eq!(parsed.calls[0].function.arguments, r#"{"door":42}"#);
    }

    #[test]
    fn invalid_required_or_named_tool_choice_is_rejected_without_upstream() {
        assert_eq!(
            ToolConfig::from_request(None, Some(&ToolChoice::Mode("required".into())), None),
            Err(ToolConfigError::RequiredWithoutTools)
        );
        let invalid = ToolChoice::Named {
            r#type: "web_search".into(),
            function: crate::types::openai::NamedFunction {
                name: "get_weather".into(),
            },
        };
        let definitions = vec![Tool {
            r#type: Some("function".into()),
            function: FunctionDefinition {
                name: "get_weather".into(),
                description: None,
                parameters: None,
            },
        }];
        assert!(matches!(
            ToolConfig::from_request(Some(&definitions), Some(&invalid), None),
            Err(ToolConfigError::UnsupportedChoice(_))
        ));
    }

    #[test]
    fn incomplete_or_multiple_explicit_tool_blocks_never_become_executable() {
        let tools = vec![Tool {
            r#type: Some("function".into()),
            function: FunctionDefinition {
                name: "get_weather".into(),
                description: None,
                parameters: None,
            },
        }];
        let c = ToolConfig::from_request(Some(&tools), None, Some(false)).unwrap();
        let call = "<tool_calls><tool_call><tool_name>get_weather</tool_name><parameters>{}</parameters></tool_call></tool_calls>";
        assert!(c.resolve_answer(&format!("{call}{call}")).is_err());
        assert!(c.resolve_answer("<tool_calls><tool_call>").is_err());
        let parallel = "<tool_calls><tool_call><tool_name>get_weather</tool_name><parameters>{}</parameters></tool_call><tool_call><tool_name>get_weather</tool_name><parameters>{}</parameters></tool_call></tool_calls>";
        assert!(c.resolve_answer(parallel).is_err());
    }
}
