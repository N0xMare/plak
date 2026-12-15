//! `web_search`: the hosted web search wrapper.

use serde::Deserialize;
use serde_json::{Value, json};

use plakous_tools::{
    DEFAULT_WEB_SEARCH_MAX_USES, RetrievalRequest, ToolRuntimeError, object_schema,
};

use crate::packs::web::text::PLAKOUS_WEB_SEARCH_DESCRIPTION;
use crate::packs::web::{MAX_QUERY_BYTES, Shape, invalid, require_text};

pub(crate) fn shape() -> Shape {
    Shape {
        name: "web_search",
        description: PLAKOUS_WEB_SEARCH_DESCRIPTION,
        schema: object_schema(
            json!({
                "query": {"type": "string", "minLength": 2, "maxLength": MAX_QUERY_BYTES}
            }),
            &["query"],
        ),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Arguments {
    query: String,
}

pub(crate) fn request(arguments: Value) -> Result<RetrievalRequest, ToolRuntimeError> {
    let arguments: Arguments = serde_json::from_value(arguments)
        .map_err(|_| invalid("web search arguments are invalid"))?;
    Ok(RetrievalRequest::WebSearch {
        query: require_text(&arguments.query, MAX_QUERY_BYTES, "query")?,
        allowed_domains: Vec::new(),
        blocked_domains: Vec::new(),
        max_uses: DEFAULT_WEB_SEARCH_MAX_USES,
    })
}
