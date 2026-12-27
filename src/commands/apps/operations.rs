//! Live App operations are governed by Vendo. The CLI only selects a profile,
//! checks discovery and submits the same request a connected agent would.

use anyhow::{Context as _, Result, ensure};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::{
    cli::AppOperationArgs,
    client::Client,
    commands::pipeline_resource::read_json_file,
    context::Ctx,
    output::{print_json, print_label, run_action},
    short_ids::{Listing, resolve},
};

pub struct Change {
    pub request_id: String,
    pub decision_id: Option<String>,
    pub reason: Option<String>,
}

fn uuid(value: &str, name: &str) -> Result<String> {
    let id = Uuid::try_parse(value).with_context(|| format!("{name} must be a UUID."))?;
    ensure!(id.hyphenated().to_string().eq_ignore_ascii_case(value), "{name} must be a hyphenated UUID.");
    Ok(id.to_string())
}

fn input(args: &AppOperationArgs) -> Result<Value> {
    let value = match args.input_file.as_deref() {
        Some("-") => serde_json::from_reader(std::io::stdin().lock()).context("Invalid JSON on stdin")?,
        Some(path) => read_json_file(path)?,
        None => serde_json::from_str(args.input.as_deref().unwrap_or("{}")).context("Invalid JSON in --input")?,
    };
    ensure!(value.is_object(), "Operation input must be a JSON object.");
    Ok(value)
}

/// An older server can have the same tool names but allow direct edits.
/// Only submit an advertised write that explicitly requires a Decision.
async fn require_review(client: &Client, app: &str, op: &str) -> Result<()> {
    let (provider, action) = op.split_once('.').context("Use a discovered operation ID.")?;
    let (discover, list) = if action.starts_with("airbyte_agent.") {
        ("airbyte_agent.discover", "executeWith")
    } else {
        ("api.discover", "operations")
    };
    let args = json!({
        "appId": app, "operationId": format!("{provider}.{discover}"),
        "requestId": Uuid::new_v4().to_string(), "input": {},
    });
    let catalog = client.app_tool(false, args).await?;
    ensure!(
        catalog["status"] == "succeeded"
            && catalog["result"][list].as_array().is_some_and(|ops| ops.iter().any(|item| item["id"] == op
                && item["requiresDecision"] == true
                && matches!(item["effect"].as_str(), Some("create" | "update" | "delete" | "execute")))),
        "This app does not offer {op} as an ad change requiring a Vendo Decision. No change was submitted."
    );
    Ok(())
}

pub async fn operate(ctx: &Ctx, operation: AppOperationArgs, change: Option<Change>) -> Result<()> {
    let client = ctx.client()?;
    client.require_account()?;
    let op = &operation.operation_id;
    ensure!(
        !op.is_empty() && op.len() <= 120 && op.contains('.') && !op.chars().any(char::is_whitespace),
        "Use a discovered operation ID."
    );
    let mut args = json!({ "operationId": op, "input": input(&operation)? });
    let write = change.is_some();
    if let Some(change) = change {
        args["requestId"] = json!(uuid(&change.request_id, "--request-id")?);
        if let Some(id) = change.decision_id {
            args["decision_id"] = json!(uuid(&id, "--decision-id")?);
        }
        if let Some(reason) = change.reason {
            ensure!((1..=600).contains(&reason.trim().encode_utf16().count()), "Give a reason of 1 to 600 characters.");
            args["reason"] = json!(reason.trim());
        }
    } else {
        args["requestId"] = json!(Uuid::new_v4().to_string());
    }

    let client = client.for_app_operations().await?;
    let app = uuid(&resolve(&client, Listing::Apps, &operation.id).await?, "App ID")?;
    args["appId"] = json!(app);
    if write {
        require_review(&client, &app, op).await?;
    }
    let request_id = args["requestId"].clone();
    let reply = run_action("Contacting Vendo...", client.app_tool(write, args)).await?;
    let status = reply["status"].as_str().context("No App operation status returned.")?;
    if write {
        ensure!(
            reply["requestId"] == request_id,
            "Vendo returned a different request ID. Check the original request before retrying."
        );
        if status == "approval_required" {
            ensure!(
                reply["decision_id"].as_str().is_some_and(|v| Uuid::try_parse(v).is_ok())
                    && reply["approve_url"].as_str().is_some_and(|v| !v.is_empty()),
                "Vendo did not return the expected Decision and review link."
            );
        }
    }
    if operation.json {
        print_json(&reply);
    } else {
        print_label("Status", reply.get("status"));
        print_label("Request", reply.get("requestId"));
        print_label("Decision", reply.get("decision_id"));
        print_label("Review", reply.get("approve_url"));
        print_label("Execution", reply.get("executionId"));
        print_label("Replayed", reply.get("replayed"));
        if status == "approval_required" {
            println!(
                "  Waiting for approval in Vendo. Once approved, repeat this request with --decision-id and the Decision ID above."
            );
        }
        if let Some(result) = reply.get("result").filter(|v| !v.is_null()) {
            print_json(result);
        }
    }
    ensure!(
        matches!(status, "succeeded" | "approval_required"),
        "{}",
        reply["message"]
            .as_str()
            .unwrap_or("The operation did not complete successfully. Check its outcome before trying again.")
    );
    Ok(())
}
