//! A client for Amazon Bedrock's Converse API.

use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, HashMap};
use std::fmt::Display;
use std::sync::atomic::{AtomicBool, Ordering};

use async_trait::async_trait;
use aws_sdk_bedrockruntime::Client;
use aws_sdk_bedrockruntime::config::http::HttpResponse;
use aws_sdk_bedrockruntime::config::{BehaviorVersion, Region};
use aws_sdk_bedrockruntime::error::{DisplayErrorContext, SdkError};
use aws_sdk_bedrockruntime::operation::converse::builders::ConverseInputBuilder;
use aws_sdk_bedrockruntime::operation::converse::{ConverseInput, ConverseOutput};
use aws_sdk_bedrockruntime::operation::converse_stream::builders::ConverseStreamInputBuilder;
use aws_sdk_bedrockruntime::operation::converse_stream::{
    ConverseStreamError, ConverseStreamInput,
};
use aws_sdk_bedrockruntime::types::{
    self, AutoToolChoice, CachePointBlock, CachePointType, ContentBlock, ContentBlockDelta,
    ContentBlockStart, ConversationRole, ConverseStreamOutput, ImageBlock, ImageFormat,
    ImageSource, InferenceConfiguration, JsonSchemaDefinition, OutputConfig, OutputFormat,
    OutputFormatStructure, OutputFormatType, ReasoningContentBlock, ReasoningContentBlockDelta,
    ReasoningTextBlock, StopReason, SystemContentBlock, TokenUsage, Tool, ToolConfiguration,
    ToolInputSchema, ToolResultBlock, ToolResultContentBlock, ToolResultStatus, ToolSpecification,
    ToolUseBlock, ToolUseBlockStart,
};
use aws_smithy_types::{Blob, Document, Number, base64};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use tokio::sync::OnceCell;

use crate::message::{Image, Message, Native, ToolCall};
use crate::provider::{
    Deltas, FinishReason, Part, Provider, ProviderError, Request, Response, ToolChoice, Usage,
};
use crate::stream::{self, Blocks};

#[derive(Clone, Debug, PartialEq)]
pub struct BedrockConfig {
    /// A Bedrock model ID or inference profile (ID or ARN).
    pub model: String,
    /// Unset, the AWS chain's region applies.
    pub region: Option<String>,
    /// The AWS profile credentials and region come from. Unset, the chain's
    /// default applies (e.g. `AWS_PROFILE`).
    pub profile: Option<String>,
    /// Unset, the model's default applies.
    pub max_tokens: Option<u32>,
    /// Sent as `outputConfig.effort`.
    pub effort: Option<String>,
    /// Model-specific request fields, e.g. `thinking`, sent as given.
    pub additional_model_request_fields: Option<Value>,
    /// Whether to mark cache points after the system prompt and the last
    /// message. Not every model supports them.
    pub cache: bool,
}

#[derive(Debug)]
pub struct Bedrock {
    name: String,
    config: BedrockConfig,
    /// Loading AWS config is async, so the client is built on first use.
    client: OnceCell<Client>,
    /// Whether streaming was refused, but not the same request without it.
    whole: AtomicBool,
}

impl Bedrock {
    pub fn new(name: impl Into<String>, config: BedrockConfig) -> Self {
        Self {
            name: name.into(),
            config,
            client: OnceCell::new(),
            whole: AtomicBool::new(false),
        }
    }

    async fn client(&self) -> &Client {
        self.client
            .get_or_init(|| async {
                let mut loader = aws_config::defaults(BehaviorVersion::latest());
                if let Some(region) = &self.config.region {
                    loader = loader.region(Region::new(region.clone()));
                }
                if let Some(profile) = &self.config.profile {
                    loader = loader.profile_name(profile);
                }
                Client::new(&loader.load().await)
            })
            .await
    }

    fn input(&self, request: Request<'_>) -> Result<ConverseInputBuilder, ProviderError> {
        let (mut system, mut messages) = project(request.messages)?;
        if self.config.cache {
            if !system.is_empty() {
                system.push(SystemContentBlock::CachePoint(cache_point()?));
            }
            // Caches through the last message, so each turn of an agent loop
            // reads the turns before it from cache.
            if let Some(last) = messages.pop() {
                let mut content = last.content;
                content.push(ContentBlock::CachePoint(cache_point()?));
                messages.push(message(last.role, content)?);
            }
        }
        let mut input = ConverseInput::builder()
            .model_id(&self.config.model)
            .set_messages(Some(messages))
            .set_system((!system.is_empty()).then_some(system));
        if let Some(max_tokens) = self.config.max_tokens {
            input = input.inference_config(
                InferenceConfiguration::builder()
                    .max_tokens(i32::try_from(max_tokens).unwrap_or(i32::MAX))
                    .build(),
            );
        }
        if !request.tools.is_empty() {
            let mut config = ToolConfiguration::builder();
            for tool in request.tools {
                config = config.tools(Tool::ToolSpec(
                    ToolSpecification::builder()
                        .name(&tool.name)
                        .description(&tool.description)
                        .input_schema(ToolInputSchema::Json(document(&Value::from(
                            tool.parameters.clone(),
                        ))))
                        .build()
                        .map_err(sdk)?,
                ));
            }
            // Converse has no `none`: the tools stay declared, since history
            // with tool use needs them, and stray calls are answered with
            // errors.
            if request.tool_choice == ToolChoice::Auto {
                config =
                    config.tool_choice(types::ToolChoice::Auto(AutoToolChoice::builder().build()));
            }
            input = input.tool_config(config.build().map_err(sdk)?);
        }
        let mut output = OutputConfig::builder().set_effort(self.config.effort.clone());
        if let Some(schema) = request.format {
            let schema = serde_json::to_string(&Value::from(schema.clone()))
                .map_err(|error| ProviderError::Decode(error.to_string()))?;
            output = output.text_format(
                OutputFormat::builder()
                    .r#type(OutputFormatType::JsonSchema)
                    .structure(OutputFormatStructure::JsonSchema(
                        JsonSchemaDefinition::builder()
                            .schema(schema)
                            .name("response")
                            .build()
                            .map_err(sdk)?,
                    ))
                    .build()
                    .map_err(sdk)?,
            );
        }
        let output = output.build();
        if output.effort.is_some() || output.text_format.is_some() {
            input = input.output_config(output);
        }
        if let Some(fields) = &self.config.additional_model_request_fields {
            input = input.additional_model_request_fields(document(fields));
        }
        Ok(input)
    }

    fn response(&self, output: ConverseOutput) -> Result<Response, ProviderError> {
        let finish = match &output.stop_reason {
            StopReason::EndTurn | StopReason::StopSequence => FinishReason::Stop,
            StopReason::ToolUse => FinishReason::ToolCalls,
            StopReason::MaxTokens | StopReason::ModelContextWindowExceeded => FinishReason::Length,
            reason @ (StopReason::ContentFiltered | StopReason::GuardrailIntervened) => {
                return Err(ProviderError::Refusal {
                    category: reason.as_str().to_owned(),
                });
            }
            other => FinishReason::Other(other.as_str().to_owned()),
        };
        let blocks = match output.output {
            Some(types::ConverseOutput::Message(message)) => message.content,
            Some(_) => return Err(ProviderError::Decode("output isn't a message".to_owned())),
            None => Vec::new(),
        };
        let mut text = Vec::new();
        let mut thoughts = Vec::new();
        let mut tool_calls = Vec::new();
        let mut native = Vec::new();
        for block in &blocks {
            match block {
                ContentBlock::Text(part) if !part.is_empty() => text.push(part.clone()),
                ContentBlock::ReasoningContent(ReasoningContentBlock::ReasoningText(reasoning))
                    if !reasoning.text.is_empty() =>
                {
                    thoughts.push(reasoning.text.clone());
                }
                ContentBlock::ToolUse(call) => tool_calls.push(ToolCall {
                    id: call.tool_use_id.clone(),
                    name: call.name.clone(),
                    arguments: value(&call.input),
                }),
                _ => {}
            }
            match NativeBlock::encode(block) {
                Some(encoded) => native.push(
                    serde_json::to_value(encoded)
                        .map_err(|error| ProviderError::Decode(error.to_string()))?,
                ),
                None => tracing::warn!(provider = %self.name, ?block, "dropping unsupported block"),
            }
        }
        let usage = output.usage.as_ref();
        let count = |tokens: Option<i32>| u64::try_from(tokens.unwrap_or(0)).unwrap_or(0);
        Ok(Response {
            message: Message::Assistant {
                content: text.join("\n\n"),
                reasoning: (!thoughts.is_empty()).then(|| thoughts.join("\n\n")),
                tool_calls,
                native: (!native.is_empty()).then_some(Native::Bedrock { content: native }),
            },
            finish,
            usage: Usage {
                input_tokens: count(usage.map(|usage| usage.input_tokens))
                    + count(usage.and_then(|usage| usage.cache_read_input_tokens))
                    + count(usage.and_then(|usage| usage.cache_write_input_tokens)),
                output_tokens: count(usage.map(|usage| usage.output_tokens)),
            },
        })
    }
}

#[async_trait]
impl Provider for Bedrock {
    fn name(&self) -> &str {
        &self.name
    }

    fn model(&self) -> &str {
        &self.config.model
    }

    async fn complete(&self, request: Request<'_>) -> Result<Response, ProviderError> {
        let input = self.input(request)?;
        let output = input
            .send_with(self.client().await)
            .await
            .map_err(sdk_error)?;
        self.response(output)
    }

    /// Some models don't stream, or not with tools, and an account may be
    /// allowed `bedrock:InvokeModel` but not
    /// `bedrock:InvokeModelWithResponseStream`. For those, this is
    /// [`Provider::complete`].
    async fn stream(
        &self,
        request: Request<'_>,
        deltas: Deltas<'_>,
    ) -> Result<Response, ProviderError> {
        if self.whole.load(Ordering::Relaxed) {
            return self.complete(request).await;
        }
        let input = streamed(self.input(request)?)?;
        let mut events = match input.send_with(self.client().await).await {
            Ok(output) => output.stream,
            Err(SdkError::ServiceError(error))
                if matches!(
                    error.err(),
                    ConverseStreamError::AccessDeniedException(_)
                        | ConverseStreamError::ValidationException(_)
                ) =>
            {
                // The request itself may be at fault, and then this fails too.
                let response = self.complete(request).await?;
                let error = DisplayErrorContext(error.err()).to_string();
                tracing::warn!(provider = %self.name, error, "can't stream; replies will come whole");
                self.whole.store(true, Ordering::Relaxed);
                return Ok(response);
            }
            Err(error) => return Err(sdk_error(error)),
        };
        let mut written = Written::new(deltas);
        while let Some(event) = events
            .recv()
            .await
            .map_err(|error| ProviderError::Sdk(DisplayErrorContext(&error).to_string()))?
        {
            written.event(event);
        }
        self.response(written.finish()?)
    }
}

/// Returns the request for a stream of what `input` asks for.
fn streamed(input: ConverseInputBuilder) -> Result<ConverseStreamInputBuilder, ProviderError> {
    let input = input.build().map_err(sdk)?;
    Ok(ConverseStreamInput::builder()
        .set_model_id(input.model_id)
        .set_messages(input.messages)
        .set_system(input.system)
        .set_inference_config(input.inference_config)
        .set_tool_config(input.tool_config)
        .set_output_config(input.output_config)
        .set_additional_model_request_fields(input.additional_model_request_fields))
}

/// A message being streamed, as far as it's written.
struct Written<'a> {
    told: Blocks<'a>,
    blocks: BTreeMap<i32, WrittenBlock>,
    /// Set once the message is whole.
    stop_reason: Option<StopReason>,
    usage: Option<TokenUsage>,
}

enum WrittenBlock {
    Text(String),
    Reasoning {
        text: String,
        signature: Option<String>,
    },
    Redacted(Vec<u8>),
    ToolUse {
        start: ToolUseBlockStart,
        /// JSON.
        input: String,
    },
}

impl<'a> Written<'a> {
    fn new(deltas: Deltas<'a>) -> Self {
        Self {
            told: Blocks::new(deltas),
            blocks: BTreeMap::new(),
            stop_reason: None,
            usage: None,
        }
    }

    fn event(&mut self, event: ConverseStreamOutput) {
        match event {
            ConverseStreamOutput::ContentBlockStart(event) => {
                if let Some(ContentBlockStart::ToolUse(start)) = event.start {
                    let input = String::new();
                    self.blocks.insert(
                        event.content_block_index,
                        WrittenBlock::ToolUse { start, input },
                    );
                }
            }
            ConverseStreamOutput::ContentBlockDelta(event) => {
                if let Some(delta) = event.delta {
                    self.delta(event.content_block_index, delta);
                }
            }
            ConverseStreamOutput::MessageStop(event) => self.stop_reason = Some(event.stop_reason),
            ConverseStreamOutput::Metadata(event) => self.usage = event.usage,
            _ => {}
        }
    }

    /// Adds `delta` to block `index`. Only a tool call's block says when it
    /// starts.
    fn delta(&mut self, index: i32, delta: ContentBlockDelta) {
        let at = usize::try_from(index).unwrap_or_default();
        let mut block = self.blocks.entry(index);
        match delta {
            ContentBlockDelta::Text(more) => {
                self.told.tell(at, Part::Content, &more);
                let block = block.or_insert_with(|| WrittenBlock::Text(String::new()));
                if let WrittenBlock::Text(text) = block {
                    text.push_str(&more);
                }
            }
            ContentBlockDelta::ReasoningContent(ReasoningContentBlockDelta::RedactedContent(
                more,
            )) => {
                let block = block.or_insert_with(|| WrittenBlock::Redacted(Vec::new()));
                if let WrittenBlock::Redacted(data) = block {
                    data.extend_from_slice(more.as_ref());
                }
            }
            ContentBlockDelta::ReasoningContent(more) => {
                let block = block.or_insert_with(|| WrittenBlock::Reasoning {
                    text: String::new(),
                    signature: None,
                });
                let WrittenBlock::Reasoning { text, signature } = block else {
                    return;
                };
                match more {
                    ReasoningContentBlockDelta::Text(more) => {
                        self.told.tell(at, Part::Reasoning, &more);
                        text.push_str(&more);
                    }
                    ReasoningContentBlockDelta::Signature(more) => {
                        signature.get_or_insert_default().push_str(&more);
                    }
                    _ => {}
                }
            }
            ContentBlockDelta::ToolUse(more) => {
                if let Entry::Occupied(block) = &mut block
                    && let WrittenBlock::ToolUse { input, .. } = block.get_mut()
                {
                    input.push_str(&more.input);
                }
            }
            _ => {}
        }
    }

    /// Returns the whole message.
    fn finish(self) -> Result<ConverseOutput, ProviderError> {
        let stop_reason = self.stop_reason.ok_or_else(stream::cut_off)?;
        let content = self.blocks.into_values().map(WrittenBlock::finish);
        let content = content.collect::<Result<Vec<_>, _>>()?;
        let mut output = ConverseOutput::builder()
            .stop_reason(stop_reason)
            .set_usage(self.usage);
        if !content.is_empty() {
            output = output.output(types::ConverseOutput::Message(message(
                ConversationRole::Assistant,
                content,
            )?));
        }
        output.build().map_err(sdk)
    }
}

impl WrittenBlock {
    fn finish(self) -> Result<ContentBlock, ProviderError> {
        Ok(match self {
            Self::Text(text) => ContentBlock::Text(text),
            Self::Reasoning { text, signature } => {
                ContentBlock::ReasoningContent(ReasoningContentBlock::ReasoningText(
                    ReasoningTextBlock::builder()
                        .text(text)
                        .set_signature(signature)
                        .build()
                        .map_err(sdk)?,
                ))
            }
            Self::Redacted(data) => ContentBlock::ReasoningContent(
                ReasoningContentBlock::RedactedContent(Blob::new(data)),
            ),
            Self::ToolUse { start, input } => {
                // What the output limit cut short stays as text, so the call
                // fails and says what was sent.
                let input = if input.trim().is_empty() {
                    Value::Object(Map::new())
                } else {
                    serde_json::from_str(&input).unwrap_or(Value::String(input))
                };
                ContentBlock::ToolUse(
                    ToolUseBlock::builder()
                        .tool_use_id(start.tool_use_id)
                        .name(start.name)
                        .input(document(&input))
                        .build()
                        .map_err(sdk)?,
                )
            }
        })
    }
}

fn sdk(error: impl Display) -> ProviderError {
    ProviderError::Sdk(error.to_string())
}

fn sdk_error(error: SdkError<impl std::error::Error + 'static, HttpResponse>) -> ProviderError {
    let message = DisplayErrorContext(&error).to_string();
    match &error {
        SdkError::ServiceError(service) => ProviderError::Status {
            status: service.raw().status().as_u16(),
            body: message,
        },
        _ => ProviderError::Sdk(message),
    }
}

fn cache_point() -> Result<CachePointBlock, ProviderError> {
    CachePointBlock::builder()
        .r#type(CachePointType::Default)
        .build()
        .map_err(sdk)
}

fn message(
    role: ConversationRole,
    content: Vec<ContentBlock>,
) -> Result<types::Message, ProviderError> {
    types::Message::builder()
        .role(role)
        .set_content(Some(content))
        .build()
        .map_err(sdk)
}

/// Splits `messages` into the system prompt and the request's messages.
/// Leading system messages become the system prompt. Converse has no
/// mid-conversation system role, so later ones join the next user turn as
/// text. Consecutive user content (tool results, then any nudge) becomes one
/// user message.
fn project(
    messages: &[Message],
) -> Result<(Vec<SystemContentBlock>, Vec<types::Message>), ProviderError> {
    let lead = messages
        .iter()
        .take_while(|message| matches!(message, Message::System { .. }))
        .count();
    let system = messages[..lead]
        .iter()
        .filter_map(|message| match message {
            Message::System { content } if !content.trim().is_empty() => {
                Some(SystemContentBlock::Text(content.clone()))
            }
            _ => None,
        })
        .collect();

    let mut projected = Vec::new();
    let mut user = Vec::new();
    let flush = |projected: &mut Vec<types::Message>, user: &mut Vec<ContentBlock>| {
        if !user.is_empty() {
            projected.push(message(ConversationRole::User, std::mem::take(user))?);
        }
        Ok::<_, ProviderError>(())
    };
    for message in &messages[lead..] {
        match message {
            Message::User { content, images } => {
                if !content.trim().is_empty() {
                    user.push(ContentBlock::Text(content.clone()));
                }
                for image in images {
                    user.push(ContentBlock::Image(image_block(image)?));
                }
            }
            Message::System { content } => {
                if !content.trim().is_empty() {
                    user.push(ContentBlock::Text(content.clone()));
                }
            }
            Message::Tool {
                call_id,
                content,
                error,
                ..
            } => {
                let result = ToolResultBlock::builder()
                    .tool_use_id(call_id)
                    .set_content(Some(
                        (!content.is_empty())
                            .then(|| ToolResultContentBlock::Text(content.clone()))
                            .into_iter()
                            .collect(),
                    ))
                    .set_status(error.then_some(ToolResultStatus::Error))
                    .build()
                    .map_err(sdk)?;
                user.push(ContentBlock::ToolResult(result));
            }
            Message::Assistant {
                content,
                tool_calls,
                native,
                ..
            } => {
                let blocks = match native {
                    Some(Native::Bedrock { content }) => content
                        .iter()
                        .map(NativeBlock::decode)
                        .collect::<Result<Vec<_>, _>>()?,
                    _ => rebuild(content, tool_calls)?,
                };
                // An empty reply is dropped without splitting the user turn
                // around it.
                if !blocks.is_empty() {
                    flush(&mut projected, &mut user)?;
                    projected.push(self::message(ConversationRole::Assistant, blocks)?);
                }
            }
        }
    }
    flush(&mut projected, &mut user)?;
    Ok((system, projected))
}

/// Converse takes an image's bytes raw, and its format by name.
fn image_block(image: &Image) -> Result<ImageBlock, ProviderError> {
    let bytes = base64::decode(&image.data)
        .map_err(|error| ProviderError::Sdk(format!("image isn't valid base64: {error}")))?;
    ImageBlock::builder()
        .format(ImageFormat::from(image.format()))
        .source(ImageSource::Bytes(Blob::new(bytes)))
        .build()
        .map_err(sdk)
}

/// Builds content blocks for a reply another provider produced.
fn rebuild(content: &str, tool_calls: &[ToolCall]) -> Result<Vec<ContentBlock>, ProviderError> {
    let text = (!content.trim().is_empty()).then(|| Ok(ContentBlock::Text(content.to_owned())));
    let calls = tool_calls.iter().map(|call| {
        // Arguments that failed to parse are kept as a string, which the
        // API rejects as input; the call's result already says what was sent.
        let input = if call.arguments.is_object() {
            document(&call.arguments)
        } else {
            Document::Object(HashMap::new())
        };
        ToolUseBlock::builder()
            .tool_use_id(&call.id)
            .name(&call.name)
            .input(input)
            .build()
            .map(ContentBlock::ToolUse)
            .map_err(sdk)
    });
    text.into_iter().chain(calls).collect()
}

// MARK: Native blocks

/// A reply's content block as stored in [`Native::Bedrock`], in Converse's
/// JSON shape. Reasoning is signed over the conversation before it, so it's
/// replayed verbatim.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
enum NativeBlock {
    Text(String),
    ToolUse(NativeToolUse),
    ReasoningContent(NativeReasoning),
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct NativeToolUse {
    tool_use_id: String,
    name: String,
    input: Value,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
enum NativeReasoning {
    ReasoningText {
        text: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        signature: Option<String>,
    },
    /// Base64.
    RedactedContent(String),
}

impl NativeBlock {
    /// Returns `None` for blocks that aren't kept.
    fn encode(block: &ContentBlock) -> Option<Self> {
        Some(match block {
            ContentBlock::Text(text) => NativeBlock::Text(text.clone()),
            ContentBlock::ToolUse(call) => NativeBlock::ToolUse(NativeToolUse {
                tool_use_id: call.tool_use_id.clone(),
                name: call.name.clone(),
                // Input that was cut short is only text, which Converse rejects.
                input: match value(&call.input) {
                    Value::String(_) => Value::Object(Map::new()),
                    input => input,
                },
            }),
            ContentBlock::ReasoningContent(ReasoningContentBlock::ReasoningText(reasoning)) => {
                NativeBlock::ReasoningContent(NativeReasoning::ReasoningText {
                    text: reasoning.text.clone(),
                    signature: reasoning.signature.clone(),
                })
            }
            ContentBlock::ReasoningContent(ReasoningContentBlock::RedactedContent(blob)) => {
                NativeBlock::ReasoningContent(NativeReasoning::RedactedContent(base64::encode(
                    blob.as_ref(),
                )))
            }
            _ => return None,
        })
    }

    fn decode(block: &Value) -> Result<ContentBlock, ProviderError> {
        let block = NativeBlock::deserialize(block)
            .map_err(|error| ProviderError::Decode(format!("stored block: {error}")))?;
        Ok(match block {
            NativeBlock::Text(text) => ContentBlock::Text(text),
            NativeBlock::ToolUse(call) => ContentBlock::ToolUse(
                ToolUseBlock::builder()
                    .tool_use_id(call.tool_use_id)
                    .name(call.name)
                    .input(document(&call.input))
                    .build()
                    .map_err(sdk)?,
            ),
            NativeBlock::ReasoningContent(NativeReasoning::ReasoningText { text, signature }) => {
                ContentBlock::ReasoningContent(ReasoningContentBlock::ReasoningText(
                    ReasoningTextBlock::builder()
                        .text(text)
                        .set_signature(signature)
                        .build()
                        .map_err(sdk)?,
                ))
            }
            NativeBlock::ReasoningContent(NativeReasoning::RedactedContent(data)) => {
                ContentBlock::ReasoningContent(ReasoningContentBlock::RedactedContent(Blob::new(
                    base64::decode(data).map_err(|error| {
                        ProviderError::Decode(format!("stored redacted reasoning: {error}"))
                    })?,
                )))
            }
        })
    }
}

// MARK: Documents

fn document(value: &Value) -> Document {
    match value {
        Value::Null => Document::Null,
        Value::Bool(value) => Document::Bool(*value),
        Value::Number(number) => Document::Number(match (number.as_u64(), number.as_i64()) {
            (Some(value), _) => Number::PosInt(value),
            (None, Some(value)) => Number::NegInt(value),
            _ => Number::Float(number.as_f64().unwrap_or(f64::NAN)),
        }),
        Value::String(value) => Document::String(value.clone()),
        Value::Array(values) => Document::Array(values.iter().map(document).collect()),
        Value::Object(map) => Document::Object(
            map.iter()
                .map(|(key, value)| (key.clone(), document(value)))
                .collect(),
        ),
    }
}

fn value(document: &Document) -> Value {
    match document {
        Document::Null => Value::Null,
        Document::Bool(value) => Value::Bool(*value),
        Document::Number(Number::PosInt(value)) => Value::from(*value),
        Document::Number(Number::NegInt(value)) => Value::from(*value),
        Document::Number(Number::Float(value)) => Value::from(*value),
        Document::String(value) => Value::String(value.clone()),
        Document::Array(values) => Value::Array(values.iter().map(self::value).collect()),
        Document::Object(map) => {
            // Documents don't keep key order; sorting keeps ours stable.
            let mut entries: Vec<_> = map.iter().collect();
            entries.sort_by_key(|(key, _)| *key);
            Value::Object(
                entries
                    .into_iter()
                    .map(|(key, value)| (key.clone(), self::value(value)))
                    .collect::<Map<_, _>>(),
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use aws_sdk_bedrockruntime::config::Credentials;
    use ivcore::Schema;
    use serde_json::json;

    use super::*;

    use crate::message::ToolDefinition;
    use crate::stream::testing::{self, Reply, joined};

    fn config() -> BedrockConfig {
        BedrockConfig {
            model: "us.anthropic.claude-opus-5-5-v1:0".to_owned(),
            region: Some("us-west-2".to_owned()),
            profile: None,
            max_tokens: Some(16_000),
            effort: Some("high".to_owned()),
            additional_model_request_fields: Some(json!({"thinking": {"type": "adaptive"}})),
            cache: true,
        }
    }

    fn provider() -> Bedrock {
        Bedrock::new("bedrock", config())
    }

    fn call(id: &str) -> ToolCall {
        ToolCall {
            id: id.to_owned(),
            name: "now".to_owned(),
            arguments: json!({}),
        }
    }

    fn result(id: &str, error: bool) -> Message {
        Message::Tool {
            call_id: id.to_owned(),
            name: "now".to_owned(),
            content: "noon".to_owned(),
            error,
        }
    }

    /// Renders projected messages in Converse's JSON shape, for comparison.
    fn json(messages: &[types::Message]) -> Value {
        let block = |block: &ContentBlock| match block {
            ContentBlock::ToolResult(result) => json!({"toolResult": {
                "toolUseId": result.tool_use_id,
                "content": result.content.iter().map(|content| match content {
                    ToolResultContentBlock::Text(text) => json!({"text": text}),
                    other => panic!("{other:?}"),
                }).collect::<Vec<_>>(),
                "status": result.status.as_ref().map(ToolResultStatus::as_str),
            }}),
            ContentBlock::CachePoint(point) => {
                json!({"cachePoint": {"type": point.r#type.as_str()}})
            }
            other => serde_json::to_value(NativeBlock::encode(other).unwrap()).unwrap(),
        };
        messages
            .iter()
            .map(|message| {
                json!({
                    "role": message.role.as_str(),
                    "content": message.content.iter().map(block).collect::<Vec<_>>(),
                })
            })
            .collect()
    }

    #[test]
    fn test_input_replays_native_replies_and_merges_user_content() {
        let native = vec![
            json!({"reasoningContent": {"reasoningText": {"text": "Time.", "signature": "sig"}}}),
            json!({"reasoningContent": {"redactedContent": base64::encode(b"opaque")}}),
            json!({"toolUse": {"toolUseId": "tooluse_1", "name": "now", "input": {"zone": "UTC"}}}),
        ];
        let messages = [
            Message::system("Be terse."),
            Message::system("Use UTC."),
            Message::user("What time is it?"),
            Message::Assistant {
                content: String::new(),
                reasoning: None,
                tool_calls: vec![call("tooluse_1")],
                native: Some(Native::Bedrock {
                    content: native.clone(),
                }),
            },
            result("tooluse_1", true),
            Message::system("The clock is back."),
            Message::user("Try again."),
            // Empty: dropped without splitting the user turn.
            Message::assistant(""),
            Message::user(""),
            // From another provider: rebuilt from its parts.
            Message::Assistant {
                content: "Checking.".to_owned(),
                reasoning: Some("not sent".to_owned()),
                tool_calls: vec![ToolCall {
                    arguments: json!("{not json"),
                    ..call("call_0")
                }],
                native: Some(Native::Anthropic { content: vec![] }),
            },
            result("call_0", false),
        ];
        let input = provider()
            .input(Request {
                messages: &messages,
                tools: &[],
                tool_choice: ToolChoice::Auto,
                format: None,
            })
            .unwrap();
        assert_eq!(
            input.get_system().as_deref().unwrap(),
            [
                SystemContentBlock::Text("Be terse.".to_owned()),
                SystemContentBlock::Text("Use UTC.".to_owned()),
                SystemContentBlock::CachePoint(cache_point().unwrap()),
            ]
        );
        assert_eq!(
            json(input.get_messages().as_deref().unwrap()),
            json!([
                {"role": "user", "content": [{"text": "What time is it?"}]},
                {"role": "assistant", "content": native},
                {"role": "user", "content": [
                    {"toolResult": {
                        "toolUseId": "tooluse_1",
                        "content": [{"text": "noon"}],
                        "status": "error",
                    }},
                    {"text": "The clock is back."},
                    {"text": "Try again."},
                ]},
                {"role": "assistant", "content": [
                    {"text": "Checking."},
                    {"toolUse": {"toolUseId": "call_0", "name": "now", "input": {}}},
                ]},
                {"role": "user", "content": [
                    {"toolResult": {
                        "toolUseId": "call_0",
                        "content": [{"text": "noon"}],
                        "status": null,
                    }},
                    {"cachePoint": {"type": "default"}},
                ]},
            ])
        );
        assert_eq!(
            input.get_model_id().as_deref(),
            Some(config().model.as_str())
        );
        assert_eq!(
            input.get_inference_config().as_ref().unwrap().max_tokens,
            Some(16_000)
        );
        assert!(input.get_tool_config().is_none());
        let output = input.get_output_config().as_ref().unwrap();
        assert_eq!(output.effort.as_deref(), Some("high"));
        assert!(output.text_format.is_none());
        assert_eq!(
            value(
                input
                    .get_additional_model_request_fields()
                    .as_ref()
                    .unwrap()
            ),
            json!({"thinking": {"type": "adaptive"}})
        );
    }

    #[test]
    fn test_input_without_cache_or_options() {
        let provider = Bedrock::new(
            "bedrock",
            BedrockConfig {
                max_tokens: None,
                effort: None,
                additional_model_request_fields: None,
                cache: false,
                ..config()
            },
        );
        let input = provider
            .input(Request {
                messages: &[Message::user("hi")],
                tools: &[],
                tool_choice: ToolChoice::Auto,
                format: None,
            })
            .unwrap();
        assert!(input.get_system().is_none());
        assert_eq!(
            json(input.get_messages().as_deref().unwrap()),
            json!([{"role": "user", "content": [{"text": "hi"}]}])
        );
        assert!(input.get_inference_config().is_none());
        assert!(input.get_output_config().is_none());
        assert!(input.get_additional_model_request_fields().is_none());
    }

    #[test]
    fn test_input_declares_tools_and_constrains_the_reply() {
        let tools = [ToolDefinition {
            name: "now".to_owned(),
            description: "Returns the time.".to_owned(),
            parameters: Schema::object([]),
        }];
        let format = Schema::object([("done", Schema::object([("answer", Schema::string())]))]);
        let request = |tool_choice| Request {
            messages: &[],
            tools: &tools,
            tool_choice,
            format: Some(&format),
        };

        let input = provider().input(request(ToolChoice::Auto)).unwrap();
        let config = input.get_tool_config().as_ref().unwrap();
        let [Tool::ToolSpec(spec)] = config.tools.as_slice() else {
            panic!("{:?}", config.tools);
        };
        assert_eq!(spec.name, "now");
        assert_eq!(spec.description.as_deref(), Some("Returns the time."));
        let Some(ToolInputSchema::Json(schema)) = &spec.input_schema else {
            panic!("{:?}", spec.input_schema);
        };
        assert_eq!(value(schema), Value::from(Schema::object([])));
        assert!(matches!(
            config.tool_choice,
            Some(types::ToolChoice::Auto(_))
        ));

        let output = input.get_output_config().as_ref().unwrap();
        let format_config = output.text_format.as_ref().unwrap();
        assert_eq!(format_config.r#type, OutputFormatType::JsonSchema);
        let Some(OutputFormatStructure::JsonSchema(definition)) = &format_config.structure else {
            panic!("{:?}", format_config.structure);
        };
        assert_eq!(definition.name.as_deref(), Some("response"));
        assert_eq!(
            serde_json::from_str::<Value>(&definition.schema).unwrap(),
            Value::from(format.clone())
        );

        // Tools stay declared; only the choice is omitted.
        let input = provider().input(request(ToolChoice::None)).unwrap();
        let config = input.get_tool_config().as_ref().unwrap();
        assert_eq!(config.tools.len(), 1);
        assert!(config.tool_choice.is_none());
    }

    fn output(stop_reason: StopReason, content: Vec<ContentBlock>) -> ConverseOutput {
        ConverseOutput::builder()
            .output(types::ConverseOutput::Message(
                message(ConversationRole::Assistant, content).unwrap(),
            ))
            .stop_reason(stop_reason)
            .usage(
                TokenUsage::builder()
                    .input_tokens(10)
                    .output_tokens(20)
                    .total_tokens(1130)
                    .cache_read_input_tokens(1000)
                    .cache_write_input_tokens(100)
                    .build()
                    .unwrap(),
            )
            .build()
            .unwrap()
    }

    #[test]
    fn test_response_keeps_blocks_and_counts_cached_input() {
        let native = vec![
            json!({"reasoningContent": {"reasoningText": {"text": "The user wants the time.", "signature": "sig"}}}),
            json!({"text": "Checking the clock."}),
            json!({"toolUse": {"toolUseId": "tooluse_1", "name": "now", "input": {"zone": "UTC"}}}),
        ];
        let content = native
            .iter()
            .map(NativeBlock::decode)
            .collect::<Result<_, _>>()
            .unwrap();
        let response = provider()
            .response(output(StopReason::ToolUse, content))
            .unwrap();
        assert_eq!(
            response.message,
            Message::Assistant {
                content: "Checking the clock.".to_owned(),
                reasoning: Some("The user wants the time.".to_owned()),
                tool_calls: vec![ToolCall {
                    id: "tooluse_1".to_owned(),
                    name: "now".to_owned(),
                    arguments: json!({"zone": "UTC"}),
                }],
                native: Some(Native::Bedrock { content: native }),
            }
        );
        assert_eq!(response.finish, FinishReason::ToolCalls);
        assert_eq!(
            response.usage,
            Usage {
                input_tokens: 1110,
                output_tokens: 20,
            }
        );
    }

    #[test]
    fn test_stop_reasons() {
        let finish = |reason| {
            provider()
                .response(output(reason, vec![ContentBlock::Text("ok".to_owned())]))
                .unwrap()
                .finish
        };
        assert_eq!(finish(StopReason::EndTurn), FinishReason::Stop);
        assert_eq!(finish(StopReason::MaxTokens), FinishReason::Length);
        assert_eq!(
            finish(StopReason::MalformedToolUse),
            FinishReason::Other("malformed_tool_use".to_owned())
        );
    }

    #[test]
    fn test_filtered_content_is_a_refusal() {
        let error = provider()
            .response(output(StopReason::GuardrailIntervened, vec![]))
            .unwrap_err();
        assert!(
            matches!(&error, ProviderError::Refusal { category } if category == "guardrail_intervened"),
            "{error:?}"
        );
    }

    #[test]
    fn test_documents_round_trip() {
        let original = json!({"a": [1, -2, 2.5, "s", true, null], "b": {"c": {}}});
        assert_eq!(value(&document(&original)), original);
    }

    fn with_image() -> Message {
        Message::User {
            content: "What's this? [image #1]".to_owned(),
            images: vec![crate::message::Image {
                media_type: "image/png".to_owned(),
                data: "iVBORw==".to_owned(),
            }],
        }
    }

    #[test]
    fn test_images_follow_the_text_as_bytes() {
        let (_, messages) = project(&[with_image()]).unwrap();
        let content = messages[0].content();
        assert_eq!(
            content[0],
            ContentBlock::Text("What's this? [image #1]".to_owned())
        );
        let ContentBlock::Image(image) = &content[1] else {
            panic!("{content:?}");
        };
        assert_eq!(image.format(), &ImageFormat::Png);
        let Some(ImageSource::Bytes(bytes)) = image.source() else {
            panic!("{image:?}");
        };
        assert_eq!(bytes.as_ref(), b"\x89PNG");

        let bad = Message::User {
            content: String::new(),
            images: vec![crate::message::Image {
                media_type: "image/png".to_owned(),
                data: "not base64!".to_owned(),
            }],
        };
        assert!(project(&[bad]).is_err());
    }

    // MARK: Streaming

    /// Returns a provider whose requests go to `url`.
    fn at(url: String) -> Bedrock {
        let aws = aws_sdk_bedrockruntime::Config::builder()
            .behavior_version(BehaviorVersion::latest())
            .region(Region::new("us-west-2"))
            .credentials_provider(Credentials::new("id", "secret", None, None, "test"))
            .endpoint_url(url)
            .build();
        Bedrock {
            client: OnceCell::from(Client::from_conf(aws)),
            ..provider()
        }
    }

    fn crc32(bytes: &[u8]) -> [u8; 4] {
        let crc = bytes.iter().fold(u32::MAX, |crc, byte| {
            (0..8).fold(crc ^ u32::from(*byte), |crc, _| {
                (crc >> 1) ^ (0xedb8_8320 & (crc & 1).wrapping_neg())
            })
        });
        (!crc).to_be_bytes()
    }

    /// Encodes an event as `application/vnd.amazon.eventstream` does.
    fn frame(kind: &str, payload: &Value) -> Vec<u8> {
        let mut headers = Vec::new();
        for (name, value) in [
            (":message-type", "event"),
            (":event-type", kind),
            (":content-type", "application/json"),
        ] {
            headers.push(u8::try_from(name.len()).unwrap());
            headers.extend(name.as_bytes());
            // A string.
            headers.push(7);
            headers.extend(u16::try_from(value.len()).unwrap().to_be_bytes());
            headers.extend(value.as_bytes());
        }
        let payload = payload.to_string();
        let total = 16 + headers.len() + payload.len();
        let mut frame = Vec::new();
        frame.extend(u32::try_from(total).unwrap().to_be_bytes());
        frame.extend(u32::try_from(headers.len()).unwrap().to_be_bytes());
        frame.extend(crc32(&frame));
        frame.extend(headers);
        frame.extend(payload.as_bytes());
        frame.extend(crc32(&frame));
        frame
    }

    fn delta(index: usize, delta: &Value) -> Vec<u8> {
        let payload = json!({"contentBlockIndex": index, "delta": delta});
        frame("contentBlockDelta", &payload)
    }

    fn call_start(index: usize, id: &str, name: &str) -> Vec<u8> {
        let start = json!({"toolUse": {"toolUseId": id, "name": name}});
        let payload = json!({"contentBlockIndex": index, "start": start});
        frame("contentBlockStart", &payload)
    }

    fn end(reason: &str) -> Vec<u8> {
        let usage = json!({"inputTokens": 10, "outputTokens": 20, "totalTokens": 1030, "cacheReadInputTokens": 1000});
        let mut end = frame("messageStop", &json!({"stopReason": reason}));
        end.extend(frame(
            "metadata",
            &json!({"usage": usage, "metrics": {"latencyMs": 1}}),
        ));
        end
    }

    fn events(sent: &[u8]) -> Reply<'_> {
        Reply {
            headers: "content-type: application/vnd.amazon.eventstream",
            ..Reply::events(sent.chunks(11).collect())
        }
    }

    #[tokio::test]
    async fn test_stream_tells_what_the_message_ends_up_with() {
        let sent = [
            frame("messageStart", &json!({"role": "assistant"})),
            delta(0, &json!({"reasoningContent": {"text": "The user "}})),
            delta(0, &json!({"reasoningContent": {"text": "wants the time."}})),
            delta(0, &json!({"reasoningContent": {"signature": "sig"}})),
            delta(
                1,
                &json!({"reasoningContent": {"redactedContent": base64::encode(b"opaque")}}),
            ),
            delta(2, &json!({"text": "Checking "})),
            delta(2, &json!({"text": "the clock."})),
            frame("contentBlockStop", &json!({"contentBlockIndex": 2})),
            delta(3, &json!({"text": "Très vite."})),
            call_start(4, "tooluse_1", "now"),
            delta(4, &json!({"toolUse": {"input": "{\"zone\":"}})),
            delta(4, &json!({"toolUse": {"input": "\"UTC\"}"}})),
            call_start(5, "tooluse_2", "date"),
            end("tool_use"),
        ]
        .concat();
        let (response, deltas, requests) = testing::stream(at, &[events(&sent)]).await;
        let content = "Checking the clock.\n\nTrès vite.";
        assert_eq!(
            response.unwrap(),
            Response {
                message: Message::Assistant {
                    content: content.to_owned(),
                    reasoning: Some("The user wants the time.".to_owned()),
                    tool_calls: vec![
                        ToolCall {
                            arguments: json!({"zone": "UTC"}),
                            ..call("tooluse_1")
                        },
                        ToolCall {
                            name: "date".to_owned(),
                            ..call("tooluse_2")
                        },
                    ],
                    native: Some(Native::Bedrock {
                        content: vec![
                            json!({"reasoningContent": {"reasoningText": {"text": "The user wants the time.", "signature": "sig"}}}),
                            json!({"reasoningContent": {"redactedContent": base64::encode(b"opaque")}}),
                            json!({"text": "Checking the clock."}),
                            json!({"text": "Très vite."}),
                            json!({"toolUse": {"toolUseId": "tooluse_1", "name": "now", "input": {"zone": "UTC"}}}),
                            json!({"toolUse": {"toolUseId": "tooluse_2", "name": "date", "input": {}}}),
                        ],
                    }),
                },
                finish: FinishReason::ToolCalls,
                usage: Usage {
                    input_tokens: 1010,
                    output_tokens: 20,
                },
            }
        );
        assert_eq!(joined(&deltas, Part::Reasoning), "The user wants the time.");
        assert_eq!(joined(&deltas, Part::Content), content);
        // What the request asks for is what `complete` does.
        let [request] = requests.as_slice() else {
            panic!("{requests:?}");
        };
        assert!(request.contains("/converse-stream"), "{request}");
        for field in ["maxTokens", "thinking", "effort", "cachePoint"] {
            assert!(request.contains(field), "no `{field}` in {request}");
        }
    }

    #[tokio::test]
    async fn test_a_stream_cut_off_is_an_error() {
        let sent = delta(0, &json!({"text": "Half a"}));
        let (response, ..) = testing::stream(at, &[events(&sent)]).await;
        let error = response.unwrap_err().to_string();
        assert!(error.contains("cut off"), "{error}");
    }

    #[tokio::test]
    async fn test_a_call_cut_short_keeps_what_was_sent() {
        let sent = [
            call_start(0, "tooluse_1", "now"),
            delta(0, &json!({"toolUse": {"input": "{\"zone\": \"U"}})),
            end("max_tokens"),
        ]
        .concat();
        let (response, ..) = testing::stream(at, &[events(&sent)]).await;
        let Message::Assistant {
            tool_calls, native, ..
        } = response.unwrap().message
        else {
            panic!("not an assistant's");
        };
        assert_eq!(tool_calls[0].arguments, json!("{\"zone\": \"U"));
        let Some(Native::Bedrock { content }) = native else {
            panic!("{native:?}");
        };
        assert_eq!(content[0]["toolUse"]["input"], json!({}));
    }

    #[tokio::test]
    async fn test_what_cant_stream_replies_whole() {
        let denied = Reply {
            status: "403 Forbidden",
            headers: "content-type: application/json\r\nx-amzn-errortype: AccessDeniedException",
            pieces: vec![br#"{"message": "not authorized"}"#],
        };
        let whole = json!({
            "output": {"message": {"role": "assistant", "content": [{"text": "hello"}]}},
            "stopReason": "end_turn",
            "usage": {"inputTokens": 1, "outputTokens": 1, "totalTokens": 2},
            "metrics": {"latencyMs": 1},
        })
        .to_string();
        let whole = Reply {
            status: "200 OK",
            headers: "content-type: application/json",
            pieces: vec![whole.as_bytes()],
        };
        let (response, deltas, requests) = testing::stream(at, &[denied, whole]).await;
        let Message::Assistant { content, .. } = response.unwrap().message else {
            panic!("not an assistant's");
        };
        assert_eq!(content, "hello");
        assert_eq!(deltas, []);
        assert!(requests[0].contains("/converse-stream"), "{}", requests[0]);
        assert!(requests[1].contains("/converse "), "{}", requests[1]);
    }
}
