//! The real binary on synthetic profiles. Only the local Vendo endpoint is available.
use super::{Mock, MockServer, ResponseTemplate, Sandbox, Stdio, Value, json, path, release, text};
use std::io::Write;
use wiremock::matchers::{body_partial_json, method};

pub(super) const APP: &str = "a0000002-0000-4000-8000-000000000002";
pub(super) const REQUEST: &str = "b1000001-0000-4000-8000-000000000001";
pub(super) const EDIT: &str = "google_ads.campaigns.disable_search_partners";
pub(super) const LIST: &str = "google_ads.campaigns.list";
pub(super) const INPUT: &str = r#"{"campaignId":"77","expectedStatus":"PAUSED","expectedChannelType":"SEARCH","expectedNetworkSettings":{"targetGoogleSearch":true,"targetSearchNetwork":true}}"#;
const DECISION: &str = "c1000001-0000-4000-8000-000000000001";
const DISCOVER: &str = "google_ads.api.discover";

fn envelope(result: Value) -> Value {
    json!({ "jsonrpc":"2.0", "id":1, "result": {"content":[{"type":"text", "text":result.to_string()}]} })
}

fn stream(response: &Value) -> ResponseTemplate {
    let body = format!(": keep-alive\r\n\r\nevent: message\r\ndata: {response}\r\n\r\n");
    ResponseTemplate::new(200).set_body_raw(body, "text/event-stream; charset=utf-8")
}

async fn identity(server: &MockServer, account: &str) {
    Mock::given(method("GET"))
        .and(path("/api/v1/me"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data":{"accountId": account}})))
        .mount(server)
        .await;
}

async fn answer(server: &MockServer, op: &str, template: ResponseTemplate) {
    Mock::given(method("POST"))
        .and(path("/api/mcp"))
        .and(body_partial_json(json!({"params":{"arguments":{"operationId":op}}})))
        .respond_with(template)
        .mount(server)
        .await;
}

fn catalog(item: Value) -> Value {
    envelope(json!({"status":"succeeded", "provenance":"catalog","result":{"operations":[item]}}))
}

async fn discovery(server: &MockServer) {
    answer(server, DISCOVER, stream(&catalog(json!({"id":EDIT,"effect":"update","requiresDecision":true})))).await;
}

pub(super) async fn operations(server: &MockServer) {
    discovery(server).await;
    let listed = json!({"status":"succeeded","provenance":"live","result":{"records":[{
        "customer":{"id":"1234567890"},"campaign":{"id":"77","status":"PAUSED","advertisingChannelType":"SEARCH",
        "networkSettings":{"targetGoogleSearch":true,"targetSearchNetwork":true}}
    }],"complete":true,"nextCursor":null}});
    answer(server, LIST, ResponseTemplate::new(200).set_body_json(envelope(listed))).await;
    let pending = json!({"status":"approval_required","requestId":REQUEST,"decision_id":DECISION,
        "approve_url":format!("https://example.test/demo-account/approvals/{DECISION}")});
    answer(server, EDIT, stream(&envelope(pending))).await;
}

fn command() -> [&'static str; 9] {
    ["apps", "execute", APP, EDIT, "--request-id", REQUEST, "--input", INPUT, "--json"]
}

#[tokio::test]
async fn matches_profile_before_reading_or_writing() {
    let server = MockServer::start().await;
    identity(&server, "acct-beta").await;
    operations(&server).await;
    let sandbox = Sandbox::new(&server.uri());
    for args in [&command()[..], &["apps", "read", APP, LIST, "--json"]] {
        let out = sandbox.run(args);
        assert_eq!(out.status.code(), Some(1));
        assert!(text(&out.stderr).contains("workspace"));
        assert!(out.stdout.is_empty());
    }
    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 2);
    for req in requests {
        assert_eq!(req.url.path(), "/api/v1/me");
        assert!(req.headers.get("X-Account-Id").is_none());
    }
    let out = sandbox.run(&["--profile", "beta", "apps", "read", APP, LIST, "--json", "--debug"]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert!(!text(&out.stderr).contains("vendo_sk"));
    let response: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(response["result"]["records"][0]["campaign"]["id"], "77");
    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 4);
    let read = &requests[3];
    assert_eq!(read.headers["authorization"], "Bearer vendo_sk_fake_beta_00000");
    assert_eq!(read.headers["accept"], "application/json, text/event-stream");
    assert_eq!(read.headers["mcp-protocol-version"], "2025-11-25");
    assert!(!read.headers.contains_key("x-api-secret"));
    assert!(!read.headers.contains_key("x-account-id"));
    let call: Value = read.body_json().unwrap();
    assert_eq!(call["params"]["name"], "read_app_operation");
    let args = &call["params"]["arguments"];
    assert!(uuid::Uuid::try_parse(args["requestId"].as_str().unwrap()).is_ok());
    assert_eq!(args.as_object().unwrap().len(), 4);
    assert_eq!(args["appId"], APP);
    assert_eq!(args["input"], json!({}));
}

#[tokio::test]
async fn refuses_older_disabled_and_unrelated_writes_without_dispatch() {
    for item in [
        json!({"id":EDIT,"effect":"update"}),
        json!({"id":EDIT,"effect":"update","requiresDecision":false}),
        json!({"id":EDIT,"effect":"read","requiresDecision":true}),
        json!({"id":"other","effect":"update","requiresDecision":true}),
        json!({"id":EDIT,"effect":"update","requiresDecision":"true"}),
    ] {
        let server = MockServer::start().await;
        identity(&server, "acct-alpha").await;
        answer(&server, DISCOVER, stream(&catalog(item))).await;
        let out = Sandbox::new(&server.uri()).run(&command());
        assert_eq!(out.status.code(), Some(1));
        assert!(text(&out.stderr).contains("No change was submitted"), "{}", text(&out.stderr));
        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[1].body_json::<Value>().unwrap()["params"]["name"], "read_app_operation");
        release(server).await;
    }
}

#[tokio::test]
async fn files_and_stdin_keep_the_same_reviewed_request() {
    let server = MockServer::start().await;
    identity(&server, "acct-alpha").await;
    operations(&server).await;
    let sandbox = Sandbox::new(&server.uri());
    let file = sandbox.home.path().join("input.json");
    std::fs::write(&file, INPUT).unwrap();
    let mut args = command()[..6].to_vec();
    args.extend(["--input-file", file.to_str().unwrap(), "--reason", "Search traffic only"]);
    let first = sandbox.run(&args);
    assert!(first.status.success(), "{}", text(&first.stderr));
    assert!(text(&first.stdout).contains(&format!("https://example.test/demo-account/approvals/{DECISION}")));
    let mut args = command()[..6].to_vec();
    args.extend(["--input-file", "-", "--json", "--debug"]);
    let mut child =
        sandbox.command(&args).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
    child.stdin.take().unwrap().write_all(INPUT.as_bytes()).unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert!(!text(&out.stderr).contains("campaignId"));
    let reply: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(reply["status"], "approval_required");
    assert_eq!(reply["decision_id"], DECISION);
    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 6);
    for index in [2, 5] {
        let call: Value = requests[index].body_json().unwrap();
        assert_eq!(call["method"], "tools/call");
        assert_eq!(call["params"]["name"], "execute_app_operation");
        let args = &call["params"]["arguments"];
        assert_eq!(args["input"], serde_json::from_str::<Value>(INPUT).unwrap());
        assert_eq!(args["requestId"], REQUEST);
        assert_eq!(args["appId"], APP);
        assert_eq!(args["reason"], if index == 2 { json!("Search traffic only") } else { Value::Null });
        assert!(args.get("decision_id").is_none());
        let discovery: Value = requests[index - 1].body_json().unwrap();
        assert_ne!(discovery["params"]["arguments"]["requestId"], REQUEST);
    }
}

#[tokio::test]
async fn approval_and_receipt_outcomes_preserve_the_original_json() {
    for (status, code) in [("succeeded", 0), ("unknown", 1), ("executing", 1), ("failed", 1)] {
        let server = MockServer::start().await;
        identity(&server, "acct-alpha").await;
        discovery(&server).await;
        let response = json!({"status":status,"replayed":true,"requestId":REQUEST,"executionId":"exec1",
            "result":{"decisionId":DECISION,"verified":status=="succeeded","updated":status=="succeeded"}});
        answer(&server, EDIT, stream(&envelope(response.clone()))).await;
        let mut args = command().to_vec();
        args.extend(["--decision-id", DECISION]);
        let out = Sandbox::new(&server.uri()).run(&args);
        assert_eq!(out.status.code(), Some(code), "{}", text(&out.stderr));
        assert_eq!(serde_json::from_slice::<Value>(&out.stdout).unwrap(), response);
        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests.len(), 3);
        let call: Value = requests[2].body_json().unwrap();
        assert_eq!(
            call["params"]["arguments"],
            json!({
                "appId":APP,"operationId":EDIT,"requestId":REQUEST,"decision_id":DECISION,
                "input": serde_json::from_str::<Value>(INPUT).unwrap(),
            })
        );
        release(server).await;
    }
}

#[tokio::test]
async fn tool_errors_bad_responses_and_redirects_never_resubmit() {
    for (template, expected) in [
        (
            stream(
                &json!({"jsonrpc":"2.0","id":1,"result":{"isError":true,"content":[{"type":"text","text":"Decision rejected"}]}}),
            ),
            "Decision rejected",
        ),
        (
            ResponseTemplate::new(200).set_body_json(
                json!({"jsonrpc":"2.0","id":1,"error":{"code":-32602,"message":"Network settings changed"}}),
            ),
            "Network settings changed",
        ),
        (
            ResponseTemplate::new(200).set_body_raw("event: message\ndata: {", "text/event-stream"),
            "complete App operation",
        ),
        (stream(&json!({"jsonrpc":"2.0","id":9,"result":{}})), "complete App operation"),
        (stream(&envelope(json!({"status":"succeeded","requestId":"different"}))), "different request ID"),
        (ResponseTemplate::new(307).insert_header("Location", "/redirect"), "307"),
    ] {
        let server = MockServer::start().await;
        identity(&server, "acct-alpha").await;
        discovery(&server).await;
        answer(&server, EDIT, template).await;
        let out = Sandbox::new(&server.uri()).run(&command());
        assert_eq!(out.status.code(), Some(1));
        assert!(out.stdout.is_empty());
        assert!(text(&out.stderr).contains(expected), "{expected}: {}", text(&out.stderr));
        assert_eq!(server.received_requests().await.unwrap().len(), 3);
        release(server).await;
    }
}

#[tokio::test]
async fn a_connector_mutation_requires_its_own_discovery_and_decision() {
    let server = MockServer::start().await;
    identity(&server, "acct-alpha").await;
    let op = "taboola.airbyte_agent.write";
    let discover = "taboola.airbyte_agent.discover";
    let entry = json!({"id":op,"effect":"execute","requiresDecision":true});
    let catalog = envelope(json!({"status":"succeeded", "result":{"executeWith":[entry]}}));
    answer(&server, discover, stream(&catalog)).await;
    let receipt = json!({"status":"succeeded","requestId":REQUEST,"decision_id":DECISION,
        "executionId":"exec1","result":{"operationCompleted":true}});
    answer(&server, op, stream(&envelope(receipt.clone()))).await;
    let input = json!({"entity":"campaigns","action":"update","params":{"id":"77","name":"Example"}}).to_string();
    let args =
        ["apps", "execute", APP, op, "--request-id", REQUEST, "--decision-id", DECISION, "--input", &input, "--json"];
    let out = Sandbox::new(&server.uri()).run(&args);
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert_eq!(serde_json::from_slice::<Value>(&out.stdout).unwrap(), receipt);
    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 3);
    let read = requests[1].body_json::<Value>().unwrap();
    assert_eq!(read["params"]["arguments"]["operationId"], discover);
    assert_eq!(read["params"]["name"], "read_app_operation");
    let write = requests[2].body_json::<Value>().unwrap();
    assert_eq!(write["params"]["name"], "execute_app_operation");
    assert_eq!(write["params"]["arguments"]["decision_id"], DECISION);
}

#[tokio::test]
async fn malformed_arguments_never_reach_the_network() {
    let server = MockServer::start().await;
    let sandbox = Sandbox::new(&server.uri());
    for args in [
        vec!["apps", "execute", APP, EDIT],
        vec!["apps", "execute", APP, EDIT, "--request-id", "bad"],
        vec!["apps", "execute", APP, EDIT, "--request-id", REQUEST, "--decision-id", "bad"],
        vec!["apps", "execute", APP, EDIT, "--request-id", REQUEST, "--reason", " "],
        vec!["apps", "read", APP, LIST, "--input", "null"],
        vec!["apps", "read", APP, LIST, "--input", "{garbage"],
        vec!["apps", "read", APP, LIST, "--input", "{}", "--input-file", "-"],
        vec!["apps", "read", APP, LIST, "--decision-id", DECISION],
    ] {
        assert!(!sandbox.run(&args).status.success(), "{args:?}");
    }
    assert!(server.received_requests().await.unwrap().is_empty());
}
