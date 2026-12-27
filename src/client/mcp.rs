//! The authenticated App tools share Vendo's MCP route. This client never holds
//! provider credentials or sends an account or agent override to that route.

use super::{Client, Method, RequestOptions, Value, json};
use anyhow::{Result, ensure};

pub(super) const PATH: &str = "/api/mcp";

impl Client {
    /// Compare the key's own workspace to the effective profile. In particular,
    /// don't send the profile's X-Account-Id to override the identity check.
    pub async fn for_app_operations(mut self) -> Result<Self> {
        let selected = self.require_account()?;
        self.http = Self::builder()
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .timeout(self.timeout)
            .build()?;
        let me =
            self.request(Method::GET, "/api/v1/me", RequestOptions { raw_path: true, ..Default::default() }).await?;
        ensure!(
            me.pointer("/data/accountId").and_then(Value::as_str) == Some(selected.as_str()),
            "The API key's workspace does not match the selected account. Check the profile and environment overrides."
        );
        Ok(self)
    }

    pub async fn app_tool(&self, write: bool, arguments: Value) -> Result<Value> {
        let name = if write { "execute_app_operation" } else { "read_app_operation" };
        let body = json!({
            "jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": { "name": name, "arguments": arguments },
        });
        let opts = RequestOptions { raw_path: true, body: Some(body), ..Default::default() };
        Ok(self.request(Method::POST, PATH, opts).await?)
    }
}

const INVALID: &str = "Vendo did not return a complete App operation response.";

/// The route is stateless. Each POST has one result, sent as JSON or as
/// a message event. Keep the tool's JSON intact, including receipt fields.
pub(super) fn tool_response(body: &str, stream: bool) -> Result<Value, String> {
    let message: Value = if stream {
        let body = body.replace("\r\n", "\n").replace('\r', "\n");
        let mut found = None;
        for event in body.split("\n\n") {
            let lines: Vec<_> = event.lines().filter_map(|line| line.strip_prefix("data:")).collect();
            let data = lines.join("\n");
            if data.trim().is_empty() {
                continue;
            }
            let item: Value = serde_json::from_str(&data).map_err(|_| INVALID)?;
            if item.get("id").is_none() && item["method"].is_string() {
                continue;
            }
            if found.replace(item).is_some() {
                return Err(INVALID.into());
            }
        }
        found.ok_or(INVALID)?
    } else {
        serde_json::from_str(body).map_err(|_| INVALID)?
    };
    if message["jsonrpc"] != "2.0" || message["id"] != 1 {
        return Err(INVALID.into());
    }
    if let Some(error) = message.get("error") {
        return Err(error["message"].as_str().unwrap_or("Vendo refused the App operation.").into());
    }
    let result = &message["result"];
    let [part] = result["content"].as_array().ok_or(INVALID)?.as_slice() else {
        return Err(INVALID.into());
    };
    let text = part["text"].as_str().filter(|_| part["type"] == "text").ok_or(INVALID)?;
    match result.get("isError") {
        Some(Value::Bool(true)) => Err(text.to_string()),
        None | Some(Value::Bool(false)) => crate::output::parse_json(text).map_err(|_| INVALID.into()),
        _ => Err(INVALID.into()),
    }
}
