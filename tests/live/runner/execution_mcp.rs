//! Local stateless MCP wire client; it never contacts a provider itself.
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet, btree_map::Entry};
#[derive(Debug)]
pub(super) enum Failure {
    Request(&'static str),
    Status(u16),
    Limit(usize),
    InitializationLimit(usize),
    Transport { connect: bool, timeout: bool },
    Deadline,
}
impl Failure {
    pub(super) fn category(&self) -> &'static str {
        match self {
            Self::Transport { timeout: true, .. } => "mcp_transport_timeout",
            Self::Deadline => "case_deadline",
            Self::Limit(_) | Self::InitializationLimit(_) => "mcp_response_limit",
            _ => "mcp_request_failure",
        }
    }
}
impl From<reqwest::Error> for Failure {
    fn from(error: reqwest::Error) -> Self {
        Self::Transport {
            connect: error.is_connect(),
            timeout: error.is_timeout(),
        }
    }
}
impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Request(message) => f.write_str(message),
            Self::Status(status) => write!(f, "MCP HTTP status {status}"),
            Self::InitializationLimit(limit) => {
                write!(f, "MCP initialization response exceeds {limit} bytes")
            }
            Self::Limit(limit) => write!(
                f,
                "MCP response exceeds result_bytes={limit}. Evidence rejected."
            ),
            Self::Transport { timeout: true, .. } => f.write_str("MCP transport timed out"),
            Self::Transport { .. } => f.write_str("MCP transport failed"),
            Self::Deadline => f.write_str("case deadline exceeded"),
        }
    }
}
impl std::error::Error for Failure {}

#[derive(Clone)]
pub struct Client {
    pub http: reqwest::Client,
    pub endpoint: String,
    pub token: String,
}
impl Client {
    async fn rpc(
        &self,
        id: &str,
        method: &str,
        params: Value,
        limit: usize,
    ) -> Result<(Vec<u8>, Value), Failure> {
        let mut response = self
            .http
            .post(&self.endpoint)
            .bearer_auth(&self.token)
            .header("accept", "application/json, text/event-stream")
            .json(&json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}))
            .send()
            .await?;
        if !response.status().is_success() {
            return Err(Failure::Status(response.status().as_u16()));
        }
        if response.headers().contains_key("mcp-session-id") {
            return Err(Failure::Request("qualification requires stateless MCP"));
        }
        let content_type = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_owned();
        let mut body = Vec::new();
        while let Some(chunk) = response.chunk().await? {
            if chunk.len() > limit.saturating_sub(body.len()) {
                return Err(if method == "initialize" {
                    Failure::InitializationLimit(limit)
                } else {
                    Failure::Limit(limit)
                });
            }
            body.extend_from_slice(&chunk);
        }
        let body = x402_treazury::mcp_wire::response_json(&body, &content_type)
            .map_err(|_| Failure::Request("invalid MCP response framing"))?;
        let response: Value = x402_treazury::config_io::parse_json(&body)
            .map_err(|_| Failure::Request("invalid MCP response JSON"))?;
        if response["jsonrpc"] != "2.0" || response["id"] != id || response.get("error").is_some() {
            return Err(Failure::Request(
                "MCP response identity/protocol error; request may have executed",
            ));
        }
        let result = response
            .get("result")
            .ok_or(Failure::Request("MCP result missing"))?
            .clone();
        Ok((body, result))
    }
    pub async fn initialize(&self) -> Result<(), Failure> {
        self.rpc("qualification-initialize","initialize",json!({"protocolVersion":"2025-03-26","capabilities":{},"clientInfo":{"name":"treazury-live-integration","version":"1"}}),super::files::DOCUMENT_BYTES).await?;
        Ok(())
    }
    pub async fn check_inventory(&self, expected: &Value, limit: usize) -> Result<()> {
        let mut actual = self.eager_inventory(limit).await?;
        let mut eager_matches = true;
        if expected["discover_on_demand"] == true {
            let mut builtins: BTreeSet<_> = expected["management_tools"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|tool| tool["name"].as_str())
                .collect();
            eager_matches = actual
                .keys()
                .map(String::as_str)
                .eq(builtins.iter().copied());
            builtins.retain(|name| actual.contains_key(*name));
            self.discovered_inventory(&mut actual, builtins, limit)
                .await?;
        }
        let prepared = prepared_inventory(expected)?;
        ensure!(
            actual == prepared,
            "served MCP inventory differs from pinned catalog"
        );
        ensure!(
            eager_matches,
            "on-demand tools/list differs from pinned built-ins"
        );
        Ok(())
    }
    async fn eager_inventory(&self, limit: usize) -> Result<BTreeMap<String, Value>> {
        let mut actual = BTreeMap::new();
        let mut cursor = Value::Null;
        let mut seen_cursors = BTreeSet::new();
        let mut complete = false;
        // Also support older endpoints that return 25 tools per page.
        for page in 0..400 {
            let (_, result) = self
                .rpc(
                    &format!("qualification-inventory-{page}"),
                    "tools/list",
                    if cursor.is_null() {
                        json!({})
                    } else {
                        json!({"cursor":cursor})
                    },
                    limit,
                )
                .await?;
            for tool in result["tools"]
                .as_array()
                .context("MCP inventory missing tools")?
            {
                let name = tool["name"].as_str().context("MCP tool missing name")?;
                ensure!(
                    actual.len() < 10000,
                    "MCP inventory exceeds 10000-tool qualification limit"
                );
                ensure!(
                    actual
                        .insert(
                            name.to_owned(),
                            json!({"description":tool["description"],"schema":tool["inputSchema"]})
                        )
                        .is_none(),
                    "duplicate MCP tool name"
                );
            }
            cursor = result["nextCursor"].clone();
            if cursor.is_null() {
                complete = true;
                break;
            }
            ensure!(
                cursor.is_string() && seen_cursors.insert(cursor.as_str().unwrap().to_owned()),
                "invalid/repeated inventory cursor"
            );
        }
        ensure!(
            complete,
            "MCP inventory exceeds 400-page qualification limit; inventory is incomplete"
        );
        Ok(actual)
    }
    async fn discovered_inventory(
        &self,
        actual: &mut BTreeMap<String, Value>,
        mut listed_builtins: BTreeSet<&str>,
        limit: usize,
    ) -> Result<()> {
        let mut cursor = Value::Null;
        let mut seen = BTreeSet::new();
        let mut complete = false;
        for page in 0..100 {
            let mut arguments = json!({"limit":100});
            if !cursor.is_null() {
                arguments["cursor"] = cursor.clone();
            }
            let (_, result) = self
                .rpc(
                    &format!("qualification-discovery-{page}"),
                    "tools/call",
                    json!({"name":"x402_treazury_tools_search","arguments":arguments}),
                    limit,
                )
                .await?;
            ensure!(result["isError"] != true, "MCP discovery failed");
            let page = &result["structuredContent"];
            for tool in page["items"]
                .as_array()
                .context("MCP discovery items missing")?
            {
                ensure!(
                    actual.len() < 10000
                        || tool["tool_id"]
                            .as_str()
                            .is_some_and(|name| listed_builtins.contains(name)),
                    "MCP discovered inventory exceeds 10000 tools"
                );
                let name = tool["tool_id"]
                    .as_str()
                    .context("discovered tool missing name")?;
                let definition =
                    json!({"description":tool["description"],"schema":tool["input_schema"]});
                match actual.entry(name.to_owned()) {
                    Entry::Vacant(entry) => {
                        entry.insert(definition);
                    }
                    Entry::Occupied(entry) => {
                        ensure!(
                            listed_builtins.remove(name) && entry.get() == &definition,
                            "duplicate discovered or eagerly advertised tool"
                        );
                    }
                }
            }
            cursor = page["next_cursor"].clone();
            if cursor.is_null() {
                complete = true;
                break;
            }
            ensure!(
                cursor.is_string() && seen.insert(cursor.as_str().unwrap().to_owned()),
                "invalid/repeated discovery cursor"
            );
        }
        ensure!(complete, "MCP discovered inventory exceeds 100-page limit");
        Ok(())
    }
    pub async fn call(
        &self,
        id: &str,
        tool: &str,
        arguments: Value,
        limit: usize,
    ) -> Result<(Vec<u8>, bool), Failure> {
        let (body, result) = self
            .rpc(
                id,
                "tools/call",
                json!({"name":tool,"arguments":arguments}),
                limit,
            )
            .await?;
        let result: rmcp::model::CallToolResult = x402_treazury::config_io::decode_json(&result)
            .map_err(|_| Failure::Request("malformed MCP tool result"))?;
        Ok((body, !result.is_error.unwrap_or(false)))
    }
}

fn prepared_inventory(expected: &Value) -> Result<BTreeMap<String, Value>> {
    let mut prepared = BTreeMap::new();
    for tool in expected["tools"]
        .as_array()
        .context("prepared inventory missing tools")?
    {
        let name = tool["name"]
            .as_str()
            .context("prepared tool missing name")?;
        ensure!(
            prepared
                .insert(
                    name.to_owned(),
                    json!({"description":tool["description"],"schema":tool["input_schema"]})
                )
                .is_none(),
            "duplicate prepared tool name"
        );
    }
    if let Some(local) = expected.get("management_tools") {
        for tool in local
            .as_array()
            .context("prepared local tools must be an array")?
        {
            let name = tool["name"]
                .as_str()
                .context("prepared local tool missing name")?;
            ensure!(
                prepared
                    .insert(
                        name.to_owned(),
                        json!({"description":tool["description"],"schema":tool["inputSchema"]})
                    )
                    .is_none(),
                "duplicate prepared tool name"
            );
        }
    }
    Ok(prepared)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn inventory_includes_pinned_local_tools_and_rejects_drift() {
        let local = json!({"name":"fixture_local","description":"local fixture","inputSchema":{"type":"object","properties":{}}});
        let api = json!({"name":"api_read","description":"read","inputSchema":{"type":"object","properties":{}}});
        let tools = std::sync::Arc::new(std::sync::Mutex::new(vec![api.clone(), local.clone()]));
        let state = tools.clone();
        let discovered = std::sync::Arc::new(std::sync::Mutex::new(Vec::<Value>::new()));
        let discovery_state = discovered.clone();
        let app = axum::Router::new().route(
            "/mcp",
            axum::routing::post(move |axum::Json(v): axum::Json<Value>| {
                let tools = state.lock().unwrap().clone();
                let items = discovery_state.lock().unwrap().clone();
                async move {
                    let result = if v["method"] == "tools/call" {
                        json!({"structuredContent":{"items":items,"next_cursor":null}})
                    } else {
                        json!({"tools":tools})
                    };
                    axum::Json(json!({"jsonrpc":"2.0","id":v["id"],"result":result}))
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}/mcp", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let network = x402_treazury::network::NetworkContext::new(Default::default()).unwrap();
        let client = Client {
            http: network
                .discovery(&endpoint, std::time::Duration::from_secs(2))
                .unwrap(),
            endpoint,
            token: "fixture".into(),
        };
        let expected = json!({"tools":[{"name":"api_read","description":"read","input_schema":api["inputSchema"]}],"management_tools":[local]});
        client.check_inventory(&expected, 10000).await.unwrap();
        tools.lock().unwrap().pop();
        assert!(client.check_inventory(&expected, 10000).await.is_err());
        tools
            .lock()
            .unwrap()
            .push(expected["management_tools"][0].clone());
        tools.lock().unwrap()[1]["description"] = json!("changed");
        assert!(client.check_inventory(&expected, 10000).await.is_err());
        tools.lock().unwrap()[1] = expected["management_tools"][0].clone();
        tools
            .lock()
            .unwrap()
            .push(json!({"name":"unexpected","description":"extra","inputSchema":{}}));
        assert!(client.check_inventory(&expected, 10000).await.is_err());
        let mut lazy = expected.clone();
        lazy["discover_on_demand"] = json!(true);
        *tools.lock().unwrap() = vec![expected["management_tools"][0].clone()];
        let item =
            json!({"tool_id":"api_read","description":"read","input_schema":api["inputSchema"]});
        *discovered.lock().unwrap() = vec![item.clone()];
        client.check_inventory(&lazy, 10000).await.unwrap();
        discovered.lock().unwrap()[0]["input_schema"] = json!({});
        assert!(client.check_inventory(&lazy, 10000).await.is_err());
        discovered.lock().unwrap().clear();
        assert!(client.check_inventory(&lazy, 10000).await.is_err());
        *discovered.lock().unwrap() = vec![item.clone(), item];
        assert!(client.check_inventory(&lazy, 10000).await.is_err());
        server.abort();
    }
    include!("inventory_tests.rs");
}
