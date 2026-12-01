//! Private MCP wire vocabulary. A transport correlates an envelope before the
//! request's caller decodes its result.

use std::fmt;

use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;
use serde_json::{Map, Value};

pub(super) const MODERN: &str = "2026-07-28";
pub(super) const LEGACY: [&str; 4] = ["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];
pub(super) const MAX_REQUEST: usize = 8 * 1024 * 1024;

#[derive(Clone, Eq, PartialEq, Deserialize, Serialize)]
#[serde(untagged)]
pub(super) enum Id {
    Number(i64),
    Text(String),
}

#[derive(Deserialize)]
enum Version {
    #[serde(rename = "2.0")]
    Two,
}

// Raw fields preserve presence (including explicit null) and duplicate keys
// until the method-selected decoder gets to see the original bytes.
#[derive(Deserialize)]
struct Envelope<'a> {
    #[serde(rename = "jsonrpc")]
    _version: Version,
    #[serde(default, borrow, deserialize_with = "present")]
    id: Option<&'a RawValue>,
    #[serde(default, borrow, deserialize_with = "present")]
    method: Option<&'a RawValue>,
    #[serde(default, borrow, deserialize_with = "present")]
    params: Option<&'a RawValue>,
    #[serde(default, borrow, deserialize_with = "present")]
    result: Option<&'a RawValue>,
    #[serde(default, borrow, deserialize_with = "present")]
    error: Option<&'a RawValue>,
}

fn present<'de, D, T>(d: D) -> Result<Option<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    T::deserialize(d).map(Some)
}

pub(super) enum Message<'a> {
    Terminal(Id, Result<&'a RawValue, RpcError>),
    Callback(Id, String),
    Notice(String, Option<&'a RawValue>),
}

pub(super) struct RpcError {
    pub(super) code: i32,
    pub(super) message: String,
    pub(super) legacy_versions_only: bool,
}

#[derive(Deserialize)]
struct RpcErrorFields<'a> {
    code: i32,
    message: String,
    #[serde(borrow)]
    data: Option<&'a RawValue>,
}

impl RpcError {
    fn parse(raw: &RawValue) -> Result<Self, Error> {
        #[derive(Deserialize)]
        struct VersionRejection {
            requested: String,
            supported: Vec<String>,
        }

        let fields: RpcErrorFields<'_> = decode(raw)?;
        let legacy_versions_only = fields.code == -32022
            && fields
                .data
                .filter(|data| data.get().starts_with('{') && data.get().len() <= 4096)
                .and_then(|data| decode::<VersionRejection>(data).ok())
                .is_some_and(|versions| {
                    versions.requested == MODERN
                        && versions.supported.len() <= 32
                        && versions
                            .supported
                            .iter()
                            .all(|v| !v.is_empty() && v.len() <= 64 && v != MODERN)
                        && versions
                            .supported
                            .iter()
                            .any(|version| LEGACY.contains(&version.as_str()))
                });
        Ok(Self {
            code: fields.code,
            message: fields.message,
            legacy_versions_only,
        })
    }
}

impl Message<'_> {
    pub(super) fn parse(bytes: &[u8]) -> Result<Message<'_>, Error> {
        if !bounded_json(bytes) || bytes.iter().find(|b| !b.is_ascii_whitespace()) != Some(&b'{') {
            return Err(Error::Protocol);
        }
        let wire: Envelope<'_> = serde_json::from_slice(bytes).map_err(|_| Error::Protocol)?;
        let id: Option<Id> = wire.id.map(decode).transpose()?;
        if matches!(&id, Some(Id::Text(text)) if text.len() > 4096) {
            return Err(Error::Protocol);
        }
        match (id, wire.method, wire.params, wire.result, wire.error) {
            (Some(id), None, None, Some(result), None) if result.get().starts_with('{') => {
                Ok(Message::Terminal(id, Ok(result)))
            }
            (Some(id), None, None, None, Some(error)) if error.get().starts_with('{') => {
                Ok(Message::Terminal(id, Err(RpcError::parse(error)?)))
            }
            (id, Some(method), params, None, None)
                if params.is_none_or(|raw| raw.get().starts_with(['{', '['])) =>
            {
                let method: String = decode(method)?;
                if method.is_empty() || method.len() > 4096 {
                    return Err(Error::Protocol);
                }
                Ok(match id {
                    Some(id) => Message::Callback(id, method),
                    None => Message::Notice(method, params),
                })
            }
            _ => Err(Error::Protocol),
        }
    }
}

pub(super) fn bounded_json(bytes: &[u8]) -> bool {
    if std::str::from_utf8(bytes).is_err() {
        return false;
    }
    let (mut depth, mut nodes, mut string, mut escape) = (0_u32, 0_u32, false, false);
    for &byte in bytes {
        if string {
            if escape {
                escape = false;
            } else if byte == b'\\' {
                escape = true;
            } else if byte == b'"' {
                string = false;
            }
            continue;
        }
        match byte {
            b'"' => string = true,
            b'{' | b'[' => {
                depth += 1;
                nodes += 1;
            }
            b'}' | b']' => {
                let Some(next) = depth.checked_sub(1) else {
                    return false;
                };
                depth = next;
            }
            b',' | b':' => nodes += 1,
            _ => {}
        }
        if depth > 96 || nodes > 65_536 {
            return false;
        }
    }
    true
}

/// Detect discovery evidence even when the envelope or result is invalid.
/// This is only a downgrade veto, never a way to accept a response.
pub(super) fn has_discovery_shape(bytes: &[u8]) -> bool {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Shape<'a> {
        #[serde(borrow)]
        result: Option<&'a RawValue>,
        #[serde(default, deserialize_with = "present")]
        supported_versions: Option<serde::de::IgnoredAny>,
        #[serde(default, deserialize_with = "present")]
        result_type: Option<serde::de::IgnoredAny>,
        #[serde(default, deserialize_with = "present")]
        cache_scope: Option<serde::de::IgnoredAny>,
        #[serde(default, deserialize_with = "present")]
        ttl_ms: Option<serde::de::IgnoredAny>,
    }
    impl Shape<'_> {
        const fn modern(&self) -> bool {
            self.supported_versions.is_some()
                || self.result_type.is_some()
                || self.cache_scope.is_some()
                || self.ttl_ms.is_some()
        }
    }

    if bytes.iter().find(|byte| !byte.is_ascii_whitespace()) != Some(&b'{') {
        return false;
    }
    if !bounded_json(bytes) {
        return true;
    }
    match serde_json::from_slice::<Shape<'_>>(bytes) {
        Ok(body) => {
            body.modern()
                || body.result.is_some_and(|result| {
                    result.get().starts_with('{')
                        && match serde_json::from_str::<Shape<'_>>(result.get()) {
                            Ok(result) => result.modern(),
                            Err(error) => error.is_data(),
                        }
                })
        }
        Err(error) => error.is_data(),
    }
}

pub(super) enum MalformedLine {
    Request(InvalidRequestId),
    Response(i64),
}

/// Classify broken envelopes without using them as replies. Only requests
/// get Invalid Request; a response ID can only veto a discovery downgrade.
pub(super) fn malformed_line(bytes: &[u8]) -> Option<MalformedLine> {
    #[derive(Deserialize)]
    struct Candidate<'a> {
        #[serde(default, borrow, deserialize_with = "present")]
        id: Option<&'a RawValue>,
        #[serde(default, borrow, deserialize_with = "present")]
        method: Option<&'a RawValue>,
        #[serde(default, borrow, deserialize_with = "present")]
        result: Option<&'a RawValue>,
        #[serde(default, borrow, deserialize_with = "present")]
        error: Option<&'a RawValue>,
    }
    if !bounded_json(bytes) {
        return None;
    }
    let raw: &RawValue = serde_json::from_slice(bytes).ok()?;
    if !raw.get().starts_with('{') {
        return Some(MalformedLine::Request(InvalidRequestId::Null));
    }
    let candidate: Candidate<'_> = decode(raw).ok()?;
    if candidate.result.is_some() || candidate.error.is_some() {
        return decode(candidate.id?).ok().map(MalformedLine::Response);
    }
    if candidate.id.is_none()
        && candidate
            .method
            .and_then(|method| decode::<String>(method).ok())
            .is_some_and(|method| !method.is_empty())
    {
        return None;
    }
    let id = candidate
        .id
        .and_then(|id| decode::<Id>(id).ok())
        .filter(|id| !matches!(id, Id::Text(text) if text.len() > 4096));
    Some(MalformedLine::Request(
        id.map_or(InvalidRequestId::Null, InvalidRequestId::Known),
    ))
}

#[derive(Serialize)]
#[serde(untagged)]
pub(super) enum InvalidRequestId {
    Known(Id),
    Null,
}

pub(super) fn decode<'a, T: Deserialize<'a>>(raw: &'a RawValue) -> Result<T, Error> {
    serde_json::from_str(raw.get()).map_err(|_| Error::Protocol)
}

#[derive(Debug)]
pub(super) enum Error {
    Protocol,
    Limit,
    NotSent,
    Closed,
    Cancelled { sent: bool },
    Timeout { sent: bool },
    Http(super::http::McpHttpError),
    Peer(RpcError),
    LegacyProbe,
    StdioProbeSilent,
    InputRequired,
    Task,
}

impl Error {
    pub(super) fn permits_initialize(&self) -> bool {
        matches!(self, Self::LegacyProbe)
            || matches!(self, Self::Peer(error)
                if error.legacy_versions_only || !matches!(error.code, -32022..=-32020))
    }
}

impl fmt::Debug for RpcError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RpcError")
            .field("code", &self.code)
            .finish_non_exhaustive()
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Http(error) => error.fmt(f),
            Self::Peer(error) => write!(f, "mcp peer refused the request ({})", error.code),
            Self::Protocol => f.write_str("invalid mcp response"),
            Self::Limit => f.write_str("mcp protocol resource limit exceeded"),
            Self::NotSent => f.write_str("mcp request was not sent"),
            Self::Closed => f.write_str("mcp service connection closed"),
            Self::Cancelled { .. } => f.write_str("mcp request cancelled"),
            Self::Timeout { .. } => f.write_str("mcp request timed out"),
            Self::LegacyProbe => f.write_str("mcp discovery rejected"),
            Self::StdioProbeSilent => f.write_str("mcp stdio discovery received no response"),
            Self::InputRequired => f.write_str("elicitation is not supported"),
            Self::Task => f.write_str("mcp background tasks are not supported"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Http(error) => Some(error),
            _ => None,
        }
    }
}

#[derive(Default, Deserialize)]
pub(super) struct Capabilities {
    #[serde(default, deserialize_with = "optional_object")]
    pub(super) resources: Option<ResourceCapability>,
}

#[derive(Deserialize)]
pub(super) struct ResourceCapability {
    #[serde(rename = "listChanged")]
    _list_changed: Option<bool>,
    #[serde(rename = "subscribe")]
    _subscribe: Option<bool>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Discover {
    pub(super) result_type: String,
    pub(super) supported_versions: Vec<String>,
    #[serde(deserialize_with = "object")]
    pub(super) capabilities: Capabilities,
    #[serde(rename = "ttlMs")]
    _ttl_ms: u64,
    #[serde(rename = "cacheScope")]
    _cache_scope: CacheScope,
}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum CacheScope {
    Public,
    Private,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Initialize {
    pub(super) protocol_version: String,
    #[serde(deserialize_with = "object")]
    pub(super) capabilities: Capabilities,
    #[serde(rename = "serverInfo", deserialize_with = "object")]
    _server_info: Implementation,
}

#[derive(Deserialize)]
struct Implementation {
    #[serde(rename = "name")]
    _name: String,
    #[serde(rename = "version")]
    _version: String,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Tool {
    pub(super) name: String,
    pub(super) description: Option<String>,
    #[serde(deserialize_with = "unique_schema")]
    pub(super) input_schema: Map<String, Value>,
    #[serde(default, deserialize_with = "optional_object")]
    pub(super) annotations: Option<ToolAnnotations>,
}

fn object<'de, D: serde::Deserializer<'de>, T: Deserialize<'de>>(d: D) -> Result<T, D::Error> {
    let raw = <&RawValue>::deserialize(d)?;
    decode_object(raw)
}

fn decode_object<'de, E: serde::de::Error, T: Deserialize<'de>>(
    raw: &'de RawValue,
) -> Result<T, E> {
    if !raw.get().starts_with('{') {
        return Err(E::custom("expected an MCP JSON object"));
    }
    serde_json::from_str(raw.get()).map_err(E::custom)
}

fn optional_object<'de, D: serde::Deserializer<'de>, T: Deserialize<'de>>(
    d: D,
) -> Result<Option<T>, D::Error> {
    Option::<&RawValue>::deserialize(d)?
        .map(decode_object)
        .transpose()
}

fn objects<'de, D: serde::Deserializer<'de>, T: Deserialize<'de>>(
    d: D,
) -> Result<Vec<T>, D::Error> {
    let raws = Vec::<&RawValue>::deserialize(d)?;
    raws.into_iter().map(decode_object).collect()
}

fn unique_schema<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Map<String, Value>, D::Error> {
    match Unique::deserialize(d)?.0 {
        Value::Object(map) => Ok(map),
        _ => Err(serde::de::Error::custom(
            "mcp tool inputSchema must be an object",
        )),
    }
}

struct Unique(Value);

impl<'de> Deserialize<'de> for Unique {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct Visitor;

        impl<'de> serde::de::Visitor<'de> for Visitor {
            type Value = Unique;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("JSON with unique object keys")
            }

            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                mut entries: A,
            ) -> Result<Unique, A::Error> {
                let mut map = Map::new();
                while let Some((key, Unique(value))) = entries.next_entry()? {
                    if map.insert(key, value).is_some() {
                        return Err(serde::de::Error::custom("duplicate mcp tool schema key"));
                    }
                }
                Ok(Unique(Value::Object(map)))
            }

            fn visit_seq<A: serde::de::SeqAccess<'de>>(
                self,
                mut entries: A,
            ) -> Result<Unique, A::Error> {
                let mut items = Vec::new();
                while let Some(Unique(value)) = entries.next_element()? {
                    items.push(value);
                }
                Ok(Unique(Value::Array(items)))
            }

            fn visit_str<E: serde::de::Error>(self, value: &str) -> Result<Unique, E> {
                Ok(Unique(Value::from(value)))
            }

            fn visit_string<E: serde::de::Error>(self, value: String) -> Result<Unique, E> {
                Ok(Unique(Value::from(value)))
            }

            fn visit_bool<E: serde::de::Error>(self, value: bool) -> Result<Unique, E> {
                Ok(Unique(Value::from(value)))
            }

            fn visit_i64<E: serde::de::Error>(self, value: i64) -> Result<Unique, E> {
                Ok(Unique(Value::from(value)))
            }

            fn visit_u64<E: serde::de::Error>(self, value: u64) -> Result<Unique, E> {
                Ok(Unique(Value::from(value)))
            }

            fn visit_f64<E: serde::de::Error>(self, value: f64) -> Result<Unique, E> {
                Ok(Unique(Value::from(value)))
            }

            fn visit_unit<E: serde::de::Error>(self) -> Result<Unique, E> {
                Ok(Unique(Value::Null))
            }
        }
        d.deserialize_any(Visitor)
    }
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct ToolAnnotations {
    #[serde(skip_serializing_if = "Option::is_none")]
    title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    read_only_hint: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    destructive_hint: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    idempotent_hint: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    open_world_hint: Option<bool>,
}

macro_rules! page {
    ($name:ident, $field:ident, $entry:ty) => {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        pub(super) struct $name {
            #[serde(deserialize_with = "objects")]
            pub(super) $field: Vec<$entry>,
            pub(super) next_cursor: Option<String>,
        }
    };
}

page!(Tools, tools, Tool);
page!(Resources, resources, Resource);
page!(Templates, resource_templates, ResourceTemplate);
page!(Prompts, prompts, Prompt);

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Resource {
    pub(super) uri: String,
    pub(super) name: String,
    pub(super) title: Option<String>,
    pub(super) description: Option<String>,
    pub(super) mime_type: Option<String>,
    pub(super) size: Option<u64>,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct ResourceTemplate {
    pub(super) uri_template: String,
    pub(super) name: String,
    pub(super) title: Option<String>,
    pub(super) description: Option<String>,
    pub(super) mime_type: Option<String>,
}

#[derive(Deserialize, Serialize)]
pub(super) struct Prompt {
    pub(super) name: String,
    pub(super) title: Option<String>,
    pub(super) description: Option<String>,
    pub(super) arguments: Option<Vec<PromptArgument>>,
}

#[derive(Deserialize, Serialize)]
pub(super) struct PromptArgument {
    pub(super) name: String,
    pub(super) description: Option<String>,
    pub(super) required: Option<bool>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct CallToolResult {
    #[serde(default, deserialize_with = "present")]
    pub(super) content: Option<Vec<ContentBlock>>,
    #[serde(default, deserialize_with = "present")]
    pub(super) structured_content: Option<Value>,
    #[serde(default, deserialize_with = "present")]
    pub(super) is_error: Option<bool>,
    #[serde(skip)]
    pub(super) retained: Option<tokio::sync::OwnedSemaphorePermit>,
}

#[derive(Deserialize)]
pub(super) struct ReadResourceResult {
    #[serde(deserialize_with = "objects")]
    pub(super) contents: Vec<ResourceContents>,
    #[serde(skip)]
    pub(super) retained: Option<tokio::sync::OwnedSemaphorePermit>,
}

#[derive(Deserialize)]
pub(super) struct GetPromptResult {
    #[serde(deserialize_with = "objects")]
    pub(super) messages: Vec<PromptMessage>,
}

pub(super) trait Retain {
    fn retain(&mut self, permit: tokio::sync::OwnedSemaphorePermit);
}

impl Retain for CallToolResult {
    fn retain(&mut self, permit: tokio::sync::OwnedSemaphorePermit) {
        self.retained = Some(permit);
    }
}

impl Retain for ReadResourceResult {
    fn retain(&mut self, permit: tokio::sync::OwnedSemaphorePermit) {
        self.retained = Some(permit);
    }
}

#[derive(Deserialize)]
pub(super) struct PromptMessage {
    pub(super) role: Role,
    pub(super) content: ContentBlock,
}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
pub(super) enum Role {
    User,
    Assistant,
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub(super) enum ContentBlock {
    Text {
        text: String,
    },
    Image {
        #[serde(rename = "mimeType")]
        mime_type: String,
        data: String,
    },
    Audio {
        #[serde(rename = "mimeType")]
        mime_type: String,
        data: String,
    },
    ResourceLink {
        uri: String,
        name: String,
    },
    Resource {
        resource: ResourceContents,
    },
    #[serde(other)]
    Unsupported,
}

#[derive(Deserialize)]
#[serde(try_from = "ResourceContentFields")]
pub(super) struct ResourceContents {
    pub(super) uri: String,
    pub(super) mime_type: Option<String>,
    pub(super) text: Option<String>,
    pub(super) blob: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ResourceContentFields {
    uri: String,
    mime_type: Option<String>,
    #[serde(default, deserialize_with = "present")]
    text: Option<String>,
    #[serde(default, deserialize_with = "present")]
    blob: Option<String>,
}

impl TryFrom<ResourceContentFields> for ResourceContents {
    type Error = &'static str;

    fn try_from(fields: ResourceContentFields) -> Result<Self, Self::Error> {
        if fields.text.is_some() == fields.blob.is_some() {
            return Err("resource contents need exactly one of text or blob");
        }
        Ok(Self {
            uri: fields.uri,
            mime_type: fields.mime_type,
            text: fields.text,
            blob: fields.blob,
        })
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ResultKind<'a> {
    #[serde(default, deserialize_with = "present")]
    result_type: Option<String>,
    #[serde(default, borrow, deserialize_with = "present")]
    task: Option<&'a RawValue>,
}

pub(super) fn terminal<T: serde::de::DeserializeOwned>(raw: &RawValue) -> Result<T, Error> {
    let kind: ResultKind<'_> = decode(raw)?;
    match kind.result_type.as_deref() {
        Some("input_required") if kind.task.is_none() => {
            let input: InputRequired<'_> = decode(raw)?;
            if input
                .requests
                .is_some_and(|raw| !raw.get().starts_with('{'))
                || (input.requests.is_none() && input.state.is_none())
            {
                return Err(Error::Protocol);
            }
            Err(Error::InputRequired)
        }
        None | Some("complete") if kind.task.is_some() => Err(Error::Task),
        None | Some("complete") => decode(raw),
        _ => Err(Error::Protocol),
    }
}

#[derive(Deserialize)]
struct InputRequired<'a> {
    #[serde(rename = "inputRequests", borrow)]
    requests: Option<&'a RawValue>,
    #[serde(rename = "requestState")]
    state: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Request<'a> {
    jsonrpc: &'static str,
    method: &'static str,
    id: i64,
    params: RequestParams<'a>,
}

#[derive(Default, Serialize)]
#[serde(rename_all = "camelCase")]
struct RequestParams<'a> {
    #[serde(rename = "_meta", skip_serializing_if = "Option::is_none")]
    meta: Option<Meta>,
    #[serde(skip_serializing_if = "Option::is_none")]
    protocol_version: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    client_info: Option<ClientInfo>,
    #[serde(skip_serializing_if = "Option::is_none")]
    capabilities: Option<ClientCapabilities>,
    #[serde(flatten)]
    input: Params<'a>,
}

#[derive(Clone, Copy, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Params<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) cursor: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) name: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) uri: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) arguments: Option<&'a Map<String, Value>>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Meta {
    #[serde(
        rename = "io.modelcontextprotocol/protocolVersion",
        skip_serializing_if = "Option::is_none"
    )]
    version: Option<&'static str>,
    #[serde(
        rename = "io.modelcontextprotocol/clientInfo",
        skip_serializing_if = "Option::is_none"
    )]
    info: Option<ClientInfo>,
    #[serde(
        rename = "io.modelcontextprotocol/clientCapabilities",
        skip_serializing_if = "Option::is_none"
    )]
    capabilities: Option<ClientCapabilities>,
    #[serde(skip_serializing_if = "Option::is_none")]
    progress_token: Option<i64>,
}

#[derive(Clone, Copy, Serialize)]
struct ClientInfo {
    name: &'static str,
    version: &'static str,
}

#[derive(Clone, Copy, Serialize)]
struct ClientCapabilities {
    roots: Roots,
}

#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "camelCase")]
struct Roots {
    list_changed: bool,
}

impl<'a> Request<'a> {
    pub(super) fn new(
        id: i64,
        method: &'static str,
        input: Params<'a>,
        version: Option<&'static str>,
        progress: bool,
    ) -> Self {
        let info = ClientInfo {
            name: "plakous",
            version: env!("CARGO_PKG_VERSION"),
        };
        let capabilities = ClientCapabilities {
            roots: Roots {
                list_changed: false,
            },
        };
        let mut params = RequestParams {
            input,
            ..RequestParams::default()
        };
        if method == "initialize" {
            params.protocol_version = Some(LEGACY[0]);
            params.client_info = Some(info);
            params.capabilities = Some(capabilities);
        }
        let modern = version == Some(MODERN);
        if modern || progress {
            params.meta = Some(Meta {
                version: version.filter(|_| modern),
                info: modern.then_some(info),
                capabilities: modern.then_some(capabilities),
                progress_token: progress.then_some(id),
            });
        }
        Self {
            jsonrpc: "2.0",
            method,
            id,
            params,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn distinguishes_rpc_variants_and_never_coerces_ids() -> Result<(), Error> {
        let valid = [
            br#"{"jsonrpc":"2.0","id":1,"result":{"content":[]}}"#.as_slice(),
            br#"{"jsonrpc":"2.0","id":"1","method":"roots\u002flist"}"#,
            br#"{"jsonrpc":"2.0","method":"notifications/progress","params":{}}"#,
        ];
        assert!(matches!(
            Message::parse(valid[0])?,
            Message::Terminal(Id::Number(1), Ok(_))
        ));
        assert!(
            matches!(Message::parse(valid[1])?, Message::Callback(Id::Text(id), method) if id == "1" && method == "roots/list")
        );
        assert!(matches!(
            Message::parse(valid[2])?,
            Message::Notice(_, Some(_))
        ));
        for invalid in [
            b"[]".as_slice(),
            br#"{"jsonrpc":"1.0","id":1,"result":{}}"#,
            br#"{"jsonrpc":"2.0","id":1.0,"result":{}}"#,
            br#"{"jsonrpc":"2.0","id":null,"error":{"code":1,"message":"fail"}}"#,
            br#"{"jsonrpc":"2.0","id":1,"id":2,"result":{}}"#,
            br#"{"jsonrpc":"2.0","id":1,"result":{},"error":null}"#,
            br#"{"jsonrpc":"2.0","id":1,"result":{},"method":"ping"}"#,
            br#"{"jsonrpc":"2.0","id":1,"error":{"code":1,"code":2,"message":"fail"}}"#,
            br#"{"jsonrpc":"2.0","method":"ping","params":null}"#,
        ] {
            assert!(Message::parse(invalid).is_err());
        }
        Ok(())
    }

    #[test]
    fn method_results_refuse_ambiguous_shape_and_preserve_explicit_null() -> Result<(), Error> {
        fn raw(bytes: &str) -> Result<&RawValue, Error> {
            serde_json::from_str(bytes).map_err(|_| Error::Protocol)
        }
        assert!(matches!(
            terminal::<CallToolResult>(raw(
                r#"{"resultType":"input_required","requestState":"state","content":[]}"#
            )?),
            Err(Error::InputRequired)
        ));
        assert!(matches!(
            terminal::<CallToolResult>(raw(r#"{"resultType":"input_required","content":[]}"#)?),
            Err(Error::Protocol)
        ));
        assert!(matches!(
            terminal::<CallToolResult>(raw(r#"{"task":{"taskId":"fake"},"content":[]}"#)?),
            Err(Error::Task)
        ));
        let valid: CallToolResult = terminal(raw(r#"{"structuredContent":null}"#)?)?;
        assert_eq!(valid.structured_content, Some(Value::Null));
        assert!(terminal::<Tools>(raw(r#"{"tools":[{"name":"tool","inputSchema":{"type":"object","properties":{"id":{"type":"string","type":"integer"}}}}]}"#)?).is_err());
        assert!(
            terminal::<Tools>(raw(
                r#"{"tools":[{"name":"tool","name":"other","inputSchema":{}}]}"#
            )?)
            .is_err()
        );
        assert!(terminal::<CallToolResult>(raw(r#"{"content":[],"content":[]}"#)?).is_err());
        Ok(())
    }

    #[test]
    fn bounds_depth_and_element_count_before_typed_decoding() {
        for body in [
            format!("{}0{}", "[".repeat(97), "]".repeat(97)),
            format!("[{}0]", "0,".repeat(65_536)),
        ] {
            let message = format!(r#"{{"jsonrpc":"2.0","id":1,"result":{{"ext":{body}}}}}"#);
            assert!(Message::parse(message.as_bytes()).is_err());
        }
    }
}
