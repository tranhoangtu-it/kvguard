//! End-to-end tests: real proxy on a random port in front of a wiremock upstream.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use kvguard::config::{Config, Upstreams};
use kvguard::diff::MutationKind;
use kvguard::diff::jinja_verifier::JinjaVerifier;
use kvguard::lineage::MatchKind;
use kvguard::monitor::{Monitor, TurnRecord, TurnStatus};
use kvguard::provider::ApiKind;
use kvguard::proxy::{self, AppState};

const ANALYSIS_TIMEOUT: Duration = Duration::from_secs(20);

struct Harness {
    url: String,
    monitor: Arc<Monitor>,
    upstream: MockServer,
    client: reqwest::Client,
    token: String,
}

impl Harness {
    async fn start(heal: bool, configure: impl FnOnce(&mut Config)) -> Self {
        let upstream = MockServer::start().await;
        let mut config = Config::new(Upstreams::resolve(Some(&upstream.uri()), |_| None));
        configure(&mut config);
        let monitor = Arc::new(Monitor::new(heal, 850.0));
        let state = AppState::new(config, Arc::clone(&monitor)).expect("state");
        let token = state.control_token().to_string();
        let listener = proxy::bind(Some(0)).await.expect("bind");
        let url = format!("http://{}", listener.local_addr().expect("addr"));
        tokio::spawn(proxy::serve(listener, state));
        Self {
            url,
            monitor,
            upstream,
            client: reqwest::Client::new(),
            token,
        }
    }

    async fn control(&self, method: reqwest::Method, route: &str, token: Option<&str>) -> u16 {
        let mut request = self.client.request(method, format!("{}{route}", self.url));
        if let Some(token) = token {
            request = request.header("x-kvguard-token", token);
        }
        request
            .send()
            .await
            .expect("proxy reachable")
            .status()
            .as_u16()
    }

    async fn post(&self, route: &str, body: &Value) -> String {
        let response = self
            .client
            .post(format!("{}{route}", self.url))
            .json(body)
            .send()
            .await
            .expect("proxy reachable");
        assert!(
            response.status().is_success(),
            "status {}",
            response.status()
        );
        response.text().await.expect("body")
    }

    /// Wait until `count` turns have finished background analysis.
    async fn analyzed_turns(&self, count: usize) -> Vec<TurnRecord> {
        let deadline = tokio::time::Instant::now() + ANALYSIS_TIMEOUT;
        loop {
            let turns = self.monitor.snapshot().turns;
            let done = turns.len() >= count && turns.iter().all(|t| t.est_prompt_tokens.is_some());
            if done {
                return turns;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "analysis timed out: {turns:#?}"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// JSON bodies the upstream received on `route`, in order.
    async fn upstream_bodies(&self, route: &str) -> Vec<Value> {
        self.upstream
            .received_requests()
            .await
            .unwrap_or_default()
            .into_iter()
            .filter(|r| r.url.path() == route)
            .map(|r| serde_json::from_slice(&r.body).expect("upstream body is JSON"))
            .collect()
    }
}

/// Roughly `words * 2` tokens of stable conversation context.
fn filler(words: usize) -> String {
    (0..words).map(|i| format!("ctx{} ", i % 997)).collect()
}

fn fixture(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join(name)
}

async fn mount_anthropic_sse(server: &MockServer) {
    let sse = "event: message_start\n\
        data: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":12,\"cache_creation_input_tokens\":0,\"cache_read_input_tokens\":9000}}}\n\n\
        event: message_delta\n\
        data: {\"type\":\"message_delta\",\"usage\":{\"output_tokens\":5}}\n\n";
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(sse, "text/event-stream"))
        .mount(server)
        .await;
}

fn claude_turn(cch: &str, extra: &[(&str, &str)]) -> Value {
    let mut messages = vec![
        json!({"role": "user", "content": filler(5_000)}),
        json!({"role": "assistant", "content": "I have read the repository context."}),
    ];
    messages.extend(
        extra
            .iter()
            .map(|(role, text)| json!({"role": role, "content": text})),
    );
    json!({
        "model": "claude-sonnet-4-5",
        "max_tokens": 1024,
        "stream": true,
        "system": format!(
            "x-anthropic-billing-header: cc_version=2.1.0; cch={cch};\nYou are Claude Code, a coding agent."
        ),
        "messages": messages,
    })
}

#[tokio::test(flavor = "multi_thread")]
async fn test_detect_and_heal_claude_code_billing_header() {
    let turn1 = claude_turn("11111", &[("user", "Explain the build.")]);
    let turn2 = claude_turn(
        "22222",
        &[
            ("user", "Explain the build."),
            ("assistant", "It uses cargo."),
            ("user", "Now add CI."),
        ],
    );

    // Inspect mode: the bust is diagnosed at the very first tokens of the system prompt.
    let inspect = Harness::start(false, |_| {}).await;
    mount_anthropic_sse(&inspect.upstream).await;
    let streamed = inspect.post("/v1/messages", &turn1).await;
    assert!(streamed.contains("message_start"), "SSE relayed unchanged");
    inspect.post("/v1/messages", &turn2).await;
    let turns = inspect.analyzed_turns(2).await;
    let bust = &turns[1];
    assert_eq!(bust.status, TurnStatus::Bust);
    let diagnosis = bust.diagnosis.as_ref().expect("diagnosis");
    assert_eq!(diagnosis.kind, MutationKind::VolatileSystemHeader);
    assert_eq!(diagnosis.json_path, "system");
    assert!(
        diagnosis.divergence_token < 40,
        "diverges inside the header"
    );
    assert!(
        diagnosis.invalidated_tokens > 9_000,
        "whole context invalidated"
    );
    assert_eq!(
        turns[0].usage.as_ref().and_then(|u| u.cached_tokens),
        Some(9_000),
        "usage parsed from the SSE stream"
    );

    // Heal mode: the header never reaches the upstream and the prefix matches.
    let heal = Harness::start(true, |_| {}).await;
    mount_anthropic_sse(&heal.upstream).await;
    heal.post("/v1/messages", &turn1).await;
    heal.post("/v1/messages", &turn2).await;
    let turns = heal.analyzed_turns(2).await;
    assert_eq!(turns[1].match_kind, MatchKind::Continuation);
    assert_eq!(turns[1].status, TurnStatus::Healed);
    assert!(turns[1].diagnosis.is_none());

    let bodies = heal.upstream_bodies("/v1/messages").await;
    assert_eq!(bodies.len(), 2);
    for body in &bodies {
        assert!(!body.to_string().contains("x-anthropic-billing-header"));
    }
    assert_eq!(bodies[0]["system"], bodies[1]["system"]);
    let first = bodies[0]["messages"].as_array().expect("messages");
    let second = bodies[1]["messages"].as_array().expect("messages");
    assert_eq!(first[..], second[..first.len()]);
}

fn tool(name: &str, schema: Value) -> Value {
    json!({"name": name, "description": format!("{name} MCP tool"), "input_schema": schema})
}

#[tokio::test(flavor = "multi_thread")]
async fn test_detect_and_heal_mcp_tool_shuffle() {
    let github = tool(
        "mcp__github__create_issue",
        json!({"type": "object", "properties": {"title": {"type": "string"},
            "body": {"type": "string"}}, "required": ["title"]}),
    );
    let github_reordered = tool(
        "mcp__github__create_issue",
        json!({"required": ["title"], "properties": {"body": {"type": "string"},
            "title": {"type": "string"}}, "type": "object"}),
    );
    let linear = tool(
        "mcp__linear__create_ticket",
        json!({"type": "object", "properties": {"team": {"type": "string"}}}),
    );
    let supabase = tool(
        "mcp__supabase__query",
        json!({"type": "object", "properties": {"sql": {"type": "string"}}}),
    );
    let history = json!([{"role": "user", "content": filler(1_500)}]);
    let turn1 = json!({"model": "claude-sonnet-4-5", "system": "S",
        "tools": [github, linear, supabase], "messages": history});
    let mut turn2 = json!({"model": "claude-sonnet-4-5", "system": "S",
        "tools": [supabase, github_reordered, linear], "messages": history});
    turn2["messages"].as_array_mut().expect("messages").extend([
        json!({"role": "assistant", "content": "ok"}),
        json!({"role": "user", "content": "next"}),
    ]);

    let inspect = Harness::start(false, |_| {}).await;
    mount_anthropic_sse(&inspect.upstream).await;
    inspect.post("/v1/messages", &turn1).await;
    inspect.post("/v1/messages", &turn2).await;
    let turns = inspect.analyzed_turns(2).await;
    let diagnosis = turns[1].diagnosis.as_ref().expect("diagnosis");
    assert_eq!(diagnosis.kind, MutationKind::ToolOrderShuffled);
    assert_eq!(diagnosis.json_path, "tools[0].name");

    let heal = Harness::start(true, |_| {}).await;
    mount_anthropic_sse(&heal.upstream).await;
    heal.post("/v1/messages", &turn1).await;
    heal.post("/v1/messages", &turn2).await;
    let turns = heal.analyzed_turns(2).await;
    assert_eq!(turns[1].match_kind, MatchKind::Continuation);

    let bodies = heal.upstream_bodies("/v1/messages").await;
    let tools1 = serde_json::to_string(&bodies[0]["tools"]).expect("tools");
    let tools2 = serde_json::to_string(&bodies[1]["tools"]).expect("tools");
    assert_eq!(tools1, tools2, "tools bytes identical after JCS");
    let names: Vec<_> = bodies[1]["tools"]
        .as_array()
        .expect("tools")
        .iter()
        .map(|t| t["name"].as_str().unwrap_or_default().to_string())
        .collect();
    assert_eq!(
        names,
        [
            "mcp__github__create_issue",
            "mcp__linear__create_ticket",
            "mcp__supabase__query"
        ]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn test_subagent_interleaving_no_false_positive_and_slot_pinning() {
    let harness = Harness::start(true, |_| {}).await;
    Mock::given(method("GET"))
        .and(path("/props"))
        .respond_with(ResponseTemplate::new(200).set_body_json(
            json!({"total_slots": 4, "default_generation_settings": {"n_ctx": 131072}}),
        ))
        .mount(&harness.upstream)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "choices": [{"message": {"role": "assistant", "content": "ok"}}],
            "usage": {"prompt_tokens": 20000},
            "timings": {"cache_n": 19500, "prompt_n": 500, "prompt_ms": 600.0}
        })))
        .mount(&harness.upstream)
        .await;

    let main_history = vec![
        json!({"role": "system", "content": "You are the main coding agent."}),
        json!({"role": "user", "content": filler(10_000)}),
    ];
    let main1 = json!({"model": "qwen3-coder", "messages": main_history});
    let sub = json!({"model": "qwen3-coder", "messages": [
        {"role": "system", "content": "You are a file-search sub-agent. Reply with paths only."},
        {"role": "user", "content": filler(700)}
    ]});
    let mut main2_messages = main_history.clone();
    main2_messages.push(json!({"role": "assistant", "content": "Context loaded."}));
    main2_messages.push(json!({"role": "user", "content": filler(250)}));
    let main2 = json!({"model": "qwen3-coder", "messages": main2_messages});

    harness.post("/v1/chat/completions", &main1).await;
    harness.post("/v1/chat/completions", &sub).await;
    harness.post("/v1/chat/completions", &main2).await;

    let turns = harness.analyzed_turns(3).await;
    assert_eq!((turns[0].branch.as_str(), turns[0].slot), ("main", Some(0)));
    assert_eq!(
        (turns[1].branch.as_str(), turns[1].slot),
        ("sub-1", Some(1))
    );
    assert_eq!(turns[1].match_kind, MatchKind::NewBranch);
    assert_eq!((turns[2].branch.as_str(), turns[2].slot), ("main", Some(0)));
    assert_eq!(turns[2].match_kind, MatchKind::Continuation);
    assert!(
        turns[2].diagnosis.is_none(),
        "no false bust against the sub-agent"
    );
    assert_ne!(turns[2].status, TurnStatus::Bust);
    assert_eq!(
        turns[2].usage.as_ref().and_then(|u| u.cached_tokens),
        Some(19_500),
        "llama-server timings parsed"
    );

    let bodies = harness.upstream_bodies("/v1/chat/completions").await;
    let slots: Vec<_> = bodies.iter().map(|b| b["id_slot"].as_u64()).collect();
    assert_eq!(slots, [Some(0), Some(1), Some(0)]);
    assert!(bodies.iter().all(|b| b["cache_prompt"] == json!(true)));
}

#[tokio::test(flavor = "multi_thread")]
async fn test_detect_qwen_jinja_think_tag_drift() {
    let template = fixture("qwen-think-template.jinja");
    let harness = Harness::start(false, |c| c.chat_template = Some(template.clone())).await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"choices": []})))
        .mount(&harness.upstream)
        .await;

    let parent_messages = vec![
        json!({"role": "system", "content": "You are Qwen, a coding assistant."}),
        json!({"role": "user", "content": "List the Rust files."}),
        json!({"role": "assistant", "content": "Calling ls.",
            "reasoning_content": "The user wants files; call ls.",
            "tool_calls": [{"id": "c1", "type": "function",
                "function": {"name": "ls", "arguments": "{}"}}]}),
        json!({"role": "tool", "tool_call_id": "c1", "content": "a.rs b.rs"}),
    ];
    let parent = json!({"model": "qwen3.5", "messages": parent_messages});
    let mut current_messages = parent_messages.clone();
    current_messages.push(json!({"role": "assistant", "content": "Files: a.rs, b.rs",
        "reasoning_content": "Summarize."}));
    current_messages.push(json!({"role": "user", "content": "Open a.rs."}));
    let current = json!({"model": "qwen3.5", "messages": current_messages});

    harness.post("/v1/chat/completions", &parent).await;
    harness.post("/v1/chat/completions", &current).await;
    let turns = harness.analyzed_turns(2).await;

    assert_eq!(
        turns[1].match_kind,
        MatchKind::Continuation,
        "JSON history is untouched"
    );
    assert_eq!(turns[1].status, TurnStatus::Bust);
    let diagnosis = turns[1].diagnosis.as_ref().expect("diagnosis");
    assert_eq!(diagnosis.kind, MutationKind::JinjaTemplateDrift);

    let verifier = JinjaVerifier::from_path(&template).expect("template");
    let rendered = verifier
        .render(ApiKind::OpenAiChat, &parent)
        .expect("render");
    let think_at = rendered.find("<think>").expect("parent renders reasoning");
    assert_eq!(
        diagnosis.divergence_byte, think_at,
        "drift located at the dropped <think>"
    );
    assert!(diagnosis.parent_excerpt.contains("⟦<think>"));
    assert!(diagnosis.divergence_token > 0 && diagnosis.divergence_token < diagnosis.parent_tokens);
}

fn anthropic_sse(read: u64, written: u64) -> String {
    format!(
        "event: message_start\ndata: {{\"type\":\"message_start\",\"message\":{{\"usage\":\
         {{\"input_tokens\":20,\"cache_creation_input_tokens\":{written},\
         \"cache_read_input_tokens\":{read}}}}}}}\n\n"
    )
}

#[tokio::test(flavor = "multi_thread")]
async fn test_partial_cache_read_on_intact_prefix_is_flagged() {
    let harness = Harness::start(false, |_| {}).await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(
            ResponseTemplate::new(200).set_body_raw(anthropic_sse(0, 9_000), "text/event-stream"),
        )
        .up_to_n_times(1)
        .mount(&harness.upstream)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(
            ResponseTemplate::new(200).set_body_raw(anthropic_sse(500, 9_200), "text/event-stream"),
        )
        .mount(&harness.upstream)
        .await;

    let history = vec![json!({"role": "user", "content": filler(4_000)})];
    let turn1 = json!({"model": "claude-sonnet-4-5", "system": "S", "messages": history});
    let tool_uses: Vec<Value> = (0..11)
        .map(|i| json!({"type": "tool_use", "id": format!("t{i}"), "name": "read", "input": {}}))
        .collect();
    let tool_results: Vec<Value> = (0..11)
        .map(|i| json!({"type": "tool_result", "tool_use_id": format!("t{i}"), "content": "ok"}))
        .collect();
    let mut messages = history.clone();
    messages.push(json!({"role": "assistant", "content": tool_uses}));
    messages.push(json!({"role": "user", "content": tool_results}));
    let turn2 = json!({"model": "claude-sonnet-4-5", "system": "S", "messages": messages});

    harness.post("/v1/messages", &turn1).await;
    harness.post("/v1/messages", &turn2).await;
    let turns = harness.analyzed_turns(2).await;
    // Usage arrives with the streamed body; give the tap a moment to finalize.
    let deadline = tokio::time::Instant::now() + ANALYSIS_TIMEOUT;
    let turn = loop {
        let turns = harness.monitor.snapshot().turns;
        if turns[1].status == TurnStatus::Partial || tokio::time::Instant::now() > deadline {
            break turns[1].clone();
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    assert_eq!(
        turns[1].match_kind,
        MatchKind::Continuation,
        "prefix intact"
    );
    assert_eq!(turn.status, TurnStatus::Partial, "{turn:#?}");
    assert_eq!(turn.expected_cached_tokens, Some(9_000));
    assert!(
        turn.notes.iter().any(|n| n.contains("22 content blocks")),
        "{:?}",
        turn.notes
    );

    let metrics = harness
        .client
        .get(format!("{}/__kvguard/metrics", harness.url))
        .bearer_auth(&harness.token)
        .send()
        .await
        .expect("metrics reachable")
        .text()
        .await
        .expect("metrics body");
    assert!(metrics.contains("kvguard_partials_total 1"), "{metrics}");
}

/// llama-server `/apply-template` stand-in whose template drops `reasoning_content` from every
/// assistant turn except the last one — the Qwen-style drift, rendered server-side.
struct DriftingTemplate;

impl wiremock::Respond for DriftingTemplate {
    fn respond(&self, request: &wiremock::Request) -> ResponseTemplate {
        let body: Value = serde_json::from_slice(&request.body).unwrap_or_default();
        let messages = body["messages"].as_array().cloned().unwrap_or_default();
        let last_assistant = messages.iter().rposition(|m| m["role"] == "assistant");
        let mut prompt = String::new();
        for (i, m) in messages.iter().enumerate() {
            prompt.push_str(&format!("<{}>", m["role"].as_str().unwrap_or("")));
            if Some(i) == last_assistant
                && let Some(r) = m["reasoning_content"].as_str()
            {
                prompt.push_str(&format!("<think>{r}</think>"));
            }
            prompt.push_str(m["content"].as_str().unwrap_or(""));
            prompt.push('\n');
        }
        prompt.push_str("<assistant>");
        ResponseTemplate::new(200).set_body_json(json!({ "prompt": prompt }))
    }
}

/// `/tokenize` stand-in: one token per character.
struct CharTokenizer;

impl wiremock::Respond for CharTokenizer {
    fn respond(&self, request: &wiremock::Request) -> ResponseTemplate {
        let body: Value = serde_json::from_slice(&request.body).unwrap_or_default();
        let tokens: Vec<u64> = body["content"]
            .as_str()
            .unwrap_or("")
            .chars()
            .map(u64::from)
            .collect();
        ResponseTemplate::new(200).set_body_json(json!({ "tokens": tokens }))
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn test_llama_server_exact_tokens_reveal_template_drift() {
    let harness = Harness::start(false, |_| {}).await;
    Mock::given(method("GET"))
        .and(path("/props"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"total_slots": 1, "default_generation_settings": {}})),
        )
        .mount(&harness.upstream)
        .await;
    Mock::given(method("POST"))
        .and(path("/apply-template"))
        .respond_with(DriftingTemplate)
        .mount(&harness.upstream)
        .await;
    Mock::given(method("POST"))
        .and(path("/tokenize"))
        .respond_with(CharTokenizer)
        .mount(&harness.upstream)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"choices": []})))
        .mount(&harness.upstream)
        .await;

    let parent_messages = vec![
        json!({"role": "user", "content": "List the files."}),
        json!({"role": "assistant", "content": "Calling ls.", "reasoning_content": "use ls"}),
        json!({"role": "tool", "content": "a.rs b.rs"}),
    ];
    let parent = json!({"model": "qwen3", "messages": parent_messages});
    let mut current_messages = parent_messages.clone();
    current_messages
        .push(json!({"role": "assistant", "content": "Done.", "reasoning_content": "sum"}));
    current_messages.push(json!({"role": "user", "content": "Thanks."}));
    let current = json!({"model": "qwen3", "messages": current_messages});
    let sub_agent = json!({"model": "qwen3", "messages": [
        {"role": "system", "content": "You are a search sub-agent."},
        {"role": "user", "content": "find *.rs"}
    ]});

    harness.post("/v1/chat/completions", &parent).await;
    harness.post("/v1/chat/completions", &current).await;
    harness.post("/v1/chat/completions", &sub_agent).await;
    let deadline = tokio::time::Instant::now() + ANALYSIS_TIMEOUT;
    let turns = loop {
        let turns = harness.monitor.snapshot().turns;
        let ready = turns.len() == 3 && turns[1].diagnosis.is_some();
        if ready || tokio::time::Instant::now() > deadline {
            break turns;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    };

    assert_eq!(
        turns[1].match_kind,
        MatchKind::Continuation,
        "JSON prefix intact"
    );
    let diagnosis = turns[1]
        .diagnosis
        .as_ref()
        .expect("server-side drift detected");
    assert_eq!(diagnosis.kind, MutationKind::JinjaTemplateDrift);
    assert!(diagnosis.exact_tokens);
    // "<user>List the files.\n<assistant>" is 33 chars; the parent then renders "<think>…".
    assert_eq!(
        diagnosis.divergence_token,
        "<user>List the files.\n<assistant>".len()
    );
    assert!(
        turns[2].notes.iter().any(|n| n.contains("-np 2")),
        "single-slot advice: {:?}",
        turns[2].notes
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn test_control_endpoints_require_the_token() {
    let harness = Harness::start(false, |_| {}).await;
    let get = reqwest::Method::GET;
    let post = reqwest::Method::POST;
    for route in ["/__kvguard/state", "/__kvguard/metrics"] {
        assert_eq!(
            harness.control(get.clone(), route, None).await,
            403,
            "{route}"
        );
        assert_eq!(
            harness.control(get.clone(), route, Some("wrong")).await,
            403,
            "{route}"
        );
        let token = harness.token.clone();
        assert_eq!(
            harness.control(get.clone(), route, Some(&token)).await,
            200,
            "{route}"
        );
    }
    assert_eq!(
        harness.control(post.clone(), "/__kvguard/heal", None).await,
        403
    );
    assert!(
        !harness.monitor.heal_enabled(),
        "heal not toggled without the token"
    );
    let token = harness.token.clone();
    assert_eq!(
        harness.control(post, "/__kvguard/heal", Some(&token)).await,
        200
    );
    assert!(harness.monitor.heal_enabled());
}

#[test]
fn test_ci_gate_exit_code() {
    let dir = fixture("history-mutation");
    let file = |n: &str| dir.join(n).display().to_string();
    let run = |args: &[String]| {
        std::process::Command::new(env!("CARGO_BIN_EXE_kvguard"))
            .arg("check")
            .args(args)
            .output()
            .expect("run kvguard check")
    };

    let healthy = run(&[
        file("turn-1.json"),
        file("turn-2.json"),
        "--fail-on-bust".into(),
        "--min-hit-rate".into(),
        "0.95".into(),
    ]);
    assert_eq!(
        healthy.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&healthy.stdout)
    );

    let broken = run(&[
        dir.join("turn-*.json").display().to_string(),
        "--fail-on-bust".into(),
    ]);
    let report = String::from_utf8_lossy(&broken.stdout);
    assert_eq!(broken.status.code(), Some(1), "{report}");
    assert!(report.contains("history message mutated"), "{report}");
    assert!(report.contains("messages[1].content"), "{report}");

    let json_out = run(&[
        dir.join("turn-*.json").display().to_string(),
        "--format".into(),
        "json".into(),
    ]);
    assert_eq!(json_out.status.code(), Some(0));
    let json_doc: Value = serde_json::from_slice(&json_out.stdout).expect("valid json");
    assert_eq!(json_doc["busts"], 1);

    let sarif_path = std::env::temp_dir().join("kvguard-ci-integration.sarif");
    let _ = std::fs::remove_file(&sarif_path);
    let sarif_out = run(&[
        dir.join("turn-*.json").display().to_string(),
        "--format".into(),
        "sarif".into(),
        "--fail-on-bust".into(),
        "-o".into(),
        sarif_path.display().to_string(),
    ]);
    assert_eq!(sarif_out.status.code(), Some(1));
    let sarif_bytes = std::fs::read(&sarif_path).expect("sarif file written");
    let _ = std::fs::remove_file(&sarif_path);
    let sarif_doc: Value = serde_json::from_slice(&sarif_bytes).expect("valid sarif");
    assert_eq!(sarif_doc["version"], "2.1.0");
    assert_eq!(sarif_doc["runs"][0]["results"][0]["ruleId"], "KVGUARD001");

    let junit_out = run(&[
        dir.join("turn-*.json").display().to_string(),
        "--format".into(),
        "junit".into(),
        "--fail-on-bust".into(),
    ]);
    assert_eq!(junit_out.status.code(), Some(1));
    let junit_str = String::from_utf8_lossy(&junit_out.stdout);
    assert!(junit_str.contains("failures=\"1\""), "{junit_str}");
    assert!(
        junit_str.contains("<failure type=\"history message mutated\""),
        "{junit_str}"
    );

    let prices_out = std::process::Command::new(env!("CARGO_BIN_EXE_kvguard"))
        .args(["prices", "--model", "gemini-2.5-flash-lite", "--json"])
        .output()
        .expect("run kvguard prices");
    assert_eq!(prices_out.status.code(), Some(0));
    let prices_doc: Value = serde_json::from_slice(&prices_out.stdout).expect("valid prices json");
    assert_eq!(prices_doc["model"], "gemini-2.5-flash-lite");
    assert_eq!(prices_doc["price"]["input"], 0.10);
}

#[test]
fn test_heal_check_and_prices_filter_output() {
    let tmp = std::env::temp_dir().join(format!("kvguard-w11-{}", std::process::id()));
    std::fs::create_dir_all(&tmp).expect("create temp dir");

    let dirty_path = tmp.join("dirty.json");
    let healed_path = tmp.join("healed.json");
    let dirty_req = json!({
        "model": "gpt-4o",
        "tools": [
            {"type": "function", "function": {"name": "zebra", "parameters": {"b": 1, "a": 2}}},
            {"type": "function", "function": {"name": "alpha", "parameters": {"z": 1, "y": 2}}}
        ],
        "messages": [{"role": "user", "content": "hi"}]
    });
    std::fs::write(&dirty_path, serde_json::to_vec_pretty(&dirty_req).unwrap()).unwrap();

    let heal_dirty = std::process::Command::new(env!("CARGO_BIN_EXE_kvguard"))
        .args([
            "heal",
            dirty_path.to_str().unwrap(),
            "--check",
            "-o",
            healed_path.to_str().unwrap(),
        ])
        .output()
        .expect("run kvguard heal --check on dirty");
    assert_eq!(heal_dirty.status.code(), Some(1));

    let heal_clean = std::process::Command::new(env!("CARGO_BIN_EXE_kvguard"))
        .args(["heal", healed_path.to_str().unwrap(), "--check", "--json"])
        .output()
        .expect("run kvguard heal --check on healed");
    assert_eq!(heal_clean.status.code(), Some(0));
    let heal_doc: Value = serde_json::from_slice(&heal_clean.stdout).expect("valid heal json");
    assert_eq!(heal_doc["changed"], false);

    let prices_file = tmp.join("prices-grok.json");
    let prices_filtered = std::process::Command::new(env!("CARGO_BIN_EXE_kvguard"))
        .args([
            "prices",
            "--filter",
            "GROK",
            "--json",
            "-o",
            prices_file.to_str().unwrap(),
        ])
        .output()
        .expect("run kvguard prices --filter");
    assert_eq!(prices_filtered.status.code(), Some(0));
    let filtered_doc: Value =
        serde_json::from_slice(&std::fs::read(&prices_file).unwrap()).expect("prices file json");
    let models = filtered_doc["models"].as_array().expect("models array");
    assert_eq!(models.len(), 4);
    assert_eq!(models[0]["pattern"], "grok-4-fast");
    assert_eq!(models[1]["pattern"], "grok-4");
    assert_eq!(models[2]["pattern"], "grok-3-mini");
    assert_eq!(models[3]["pattern"], "grok-3");

    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn test_heal_in_place_and_check_fail_on_heal() {
    let tmp = std::env::temp_dir().join(format!("kvguard-w13-{}", std::process::id()));
    std::fs::create_dir_all(&tmp).expect("create temp dir");

    let req_path = tmp.join("unsorted.json");
    let jsonl_path = tmp.join("trace.jsonl");
    let turn1 = json!({
        "model": "gpt-4o",
        "tools": [
            {"type": "function", "function": {"name": "zebra", "parameters": {"b": 1, "a": 2}}},
            {"type": "function", "function": {"name": "alpha", "parameters": {"z": 1, "y": 2}}}
        ],
        "messages": [{"role": "user", "content": "hi"}]
    });
    let turn2 = json!({
        "model": "gpt-4o",
        "tools": [
            {"type": "function", "function": {"name": "alpha", "parameters": {"y": 2, "z": 1}}},
            {"type": "function", "function": {"name": "zebra", "parameters": {"a": 2, "b": 1}}}
        ],
        "messages": [
            {"role": "user", "content": "hi"},
            {"role": "assistant", "content": "hello"},
            {"role": "user", "content": "next"}
        ]
    });
    std::fs::write(&req_path, serde_json::to_vec_pretty(&turn1).unwrap()).unwrap();
    std::fs::write(&jsonl_path, format!("{turn1}\n{turn2}\n")).unwrap();

    let reject_jsonl = std::process::Command::new(env!("CARGO_BIN_EXE_kvguard"))
        .args(["heal", jsonl_path.to_str().unwrap(), "-i"])
        .output()
        .expect("reject jsonl -i");
    assert_eq!(reject_jsonl.status.code(), Some(2));

    let check_healed = std::process::Command::new(env!("CARGO_BIN_EXE_kvguard"))
        .args([
            "check",
            jsonl_path.to_str().unwrap(),
            "--heal",
            "--fail-on-heal",
            "--format",
            "json",
        ])
        .output()
        .expect("run kvguard check --heal --fail-on-heal");
    assert_eq!(check_healed.status.code(), Some(1));
    let check_doc: Value = serde_json::from_slice(&check_healed.stdout).expect("valid check json");
    assert_eq!(check_doc["healed"], 1);
    assert_eq!(check_doc["busts"], 0);
    assert_eq!(check_doc["passed"], false);

    let heal_in_place = std::process::Command::new(env!("CARGO_BIN_EXE_kvguard"))
        .args(["heal", req_path.to_str().unwrap(), "--in-place"])
        .output()
        .expect("run kvguard heal --in-place");
    assert_eq!(heal_in_place.status.code(), Some(0));
    assert!(heal_in_place.stdout.is_empty());

    let rewritten: Value =
        serde_json::from_slice(&std::fs::read(&req_path).unwrap()).expect("rewritten json");
    assert_eq!(rewritten["tools"][0]["function"]["name"], "alpha");

    let check_after = std::process::Command::new(env!("CARGO_BIN_EXE_kvguard"))
        .args([
            "check",
            req_path.to_str().unwrap(),
            "--heal",
            "--fail-on-heal",
        ])
        .output()
        .expect("check clean request after --in-place");
    assert_eq!(check_after.status.code(), Some(0));

    let min_req_fail = std::process::Command::new(env!("CARGO_BIN_EXE_kvguard"))
        .args(["check", req_path.to_str().unwrap(), "--min-requests", "2"])
        .output()
        .expect("check below --min-requests");
    assert_eq!(min_req_fail.status.code(), Some(1));

    let dirty_diff_path = tmp.join("dirty_diff.json");
    std::fs::write(&dirty_diff_path, serde_json::to_vec_pretty(&turn1).unwrap()).unwrap();
    let diff_fail_on_heal = std::process::Command::new(env!("CARGO_BIN_EXE_kvguard"))
        .args([
            "diff",
            dirty_diff_path.to_str().unwrap(),
            req_path.to_str().unwrap(),
            "--heal",
            "--fail-on-heal",
        ])
        .output()
        .expect("diff --heal --fail-on-heal");
    assert_eq!(diff_fail_on_heal.status.code(), Some(1));

    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn test_check_json_and_diff_min_hit_rate() {
    let dir = fixture("history-mutation");
    let turn2 = dir.join("turn-2.json").display().to_string();
    let turn3 = dir.join("turn-3.json").display().to_string();

    let check_json = std::process::Command::new(env!("CARGO_BIN_EXE_kvguard"))
        .args([
            "check",
            &dir.join("turn-*.json").display().to_string(),
            "--json",
        ])
        .output()
        .expect("run kvguard check --json");
    assert_eq!(check_json.status.code(), Some(0));
    let doc: Value = serde_json::from_slice(&check_json.stdout).expect("valid json");
    assert_eq!(doc["busts"], 1);

    let diff_fail = std::process::Command::new(env!("CARGO_BIN_EXE_kvguard"))
        .args(["diff", &turn2, &turn3, "--min-hit-rate", "0.95", "--json"])
        .output()
        .expect("run kvguard diff --min-hit-rate");
    assert_eq!(diff_fail.status.code(), Some(1));
    let diff_doc: Value = serde_json::from_slice(&diff_fail.stdout).expect("valid diff json");
    assert!(diff_doc["reuse_rate"].as_f64().unwrap() < 0.95);

    let qwen_price = std::process::Command::new(env!("CARGO_BIN_EXE_kvguard"))
        .args(["prices", "--model", "qwen-max", "--json"])
        .output()
        .expect("run kvguard prices qwen-max");
    assert_eq!(qwen_price.status.code(), Some(0));
    let qwen_doc: Value = serde_json::from_slice(&qwen_price.stdout).expect("valid qwen prices");
    assert_eq!(qwen_doc["price"]["input"], 1.60);
    assert_eq!(qwen_doc["price"]["cache_read"], 0.32);
}

#[test]
fn test_exclude_model_and_prices_sort_cohere() {
    let dir = fixture("history-mutation");
    let excluded_err = std::process::Command::new(env!("CARGO_BIN_EXE_kvguard"))
        .args([
            "check",
            &dir.join("turn-*.json").display().to_string(),
            "--exclude-model",
            "claude",
        ])
        .output()
        .expect("check exclude claude");
    assert_eq!(excluded_err.status.code(), Some(2));

    let keep_all = std::process::Command::new(env!("CARGO_BIN_EXE_kvguard"))
        .args([
            "check",
            &dir.join("turn-*.json").display().to_string(),
            "--exclude-model",
            "nonexistent-model-xyz",
            "--json",
        ])
        .output()
        .expect("check exclude non-matching model");
    assert_eq!(keep_all.status.code(), Some(0));
    let doc: Value = serde_json::from_slice(&keep_all.stdout).expect("valid json");
    assert_eq!(doc["requests"], 3);

    let sorted_prices = std::process::Command::new(env!("CARGO_BIN_EXE_kvguard"))
        .args(["prices", "--filter", "command", "--sort", "input", "--json"])
        .output()
        .expect("run kvguard prices cohere sorted");
    assert_eq!(sorted_prices.status.code(), Some(0));
    let prices_doc: Value =
        serde_json::from_slice(&sorted_prices.stdout).expect("valid sorted cohere json");
    let models = prices_doc["models"].as_array().expect("models array");
    assert_eq!(models.len(), 3);
    assert_eq!(models[0]["pattern"], "command-r");
    assert_eq!(models[0]["input"], 0.15);
}

#[test]
fn test_check_branch_filter_and_llama_min_savings_prices() {
    let dir = fixture("history-mutation");
    let branch_ok = std::process::Command::new(env!("CARGO_BIN_EXE_kvguard"))
        .args([
            "check",
            &dir.join("turn-*.json").display().to_string(),
            "--branch",
            "main",
            "--json",
        ])
        .output()
        .expect("check --branch main");
    assert_eq!(branch_ok.status.code(), Some(0));
    let doc: Value = serde_json::from_slice(&branch_ok.stdout).expect("valid branch check json");
    assert_eq!(doc["requests"], 3);

    let branch_miss = std::process::Command::new(env!("CARGO_BIN_EXE_kvguard"))
        .args([
            "check",
            &dir.join("turn-*.json").display().to_string(),
            "--branch",
            "missing-branch",
        ])
        .output()
        .expect("check --branch missing");
    assert_eq!(branch_miss.status.code(), Some(2));

    let llama_prices = std::process::Command::new(env!("CARGO_BIN_EXE_kvguard"))
        .args([
            "prices",
            "--filter",
            "llama",
            "--min-savings",
            "0.15",
            "--sort",
            "savings",
            "--json",
        ])
        .output()
        .expect("prices llama min-savings");
    assert_eq!(llama_prices.status.code(), Some(0));
    let llama_doc: Value = serde_json::from_slice(&llama_prices.stdout).expect("valid llama json");
    let models = llama_doc["models"].as_array().expect("models array");
    assert_eq!(models.len(), 2);
    assert_eq!(models[0]["pattern"], "llama-4-maverick");
    assert_eq!(models[1]["pattern"], "llama-3.3-70b");
}

#[test]
fn test_check_sort_waste_and_nova_pricing() {
    let dir = fixture("history-mutation");
    let sorted = std::process::Command::new(env!("CARGO_BIN_EXE_kvguard"))
        .args([
            "check",
            &dir.join("turn-*.json").display().to_string(),
            "--sort",
            "waste",
            "--json",
        ])
        .output()
        .expect("check --sort waste");
    assert_eq!(sorted.status.code(), Some(0));
    let doc: Value = serde_json::from_slice(&sorted.stdout).expect("valid sorted check json");
    let rows = doc["rows"].as_array().expect("rows array");
    assert_eq!(rows.len(), 3);
    assert!(rows[0]["busted"].as_bool().unwrap());

    let nova_prices = std::process::Command::new(env!("CARGO_BIN_EXE_kvguard"))
        .args(["prices", "--filter", "nova", "--sort", "input", "--json"])
        .output()
        .expect("prices nova");
    assert_eq!(nova_prices.status.code(), Some(0));
    let nova_doc: Value = serde_json::from_slice(&nova_prices.stdout).expect("valid nova json");
    let models = nova_doc["models"].as_array().expect("models array");
    assert_eq!(models.len(), 4);
    assert_eq!(models[0]["pattern"], "nova-micro");
}

#[test]
fn test_prices_limit_and_kimi_sonar_pricing() {
    let sonar = std::process::Command::new(env!("CARGO_BIN_EXE_kvguard"))
        .args([
            "prices", "--filter", "sonar", "--sort", "input", "--limit", "1", "--json",
        ])
        .output()
        .expect("prices sonar limit 1");
    assert_eq!(sonar.status.code(), Some(0));
    let sonar_doc: Value = serde_json::from_slice(&sonar.stdout).expect("valid sonar json");
    let sonar_models = sonar_doc["models"].as_array().expect("models array");
    assert_eq!(sonar_models.len(), 1);
    assert_eq!(sonar_models[0]["pattern"], "sonar-reasoning-pro");
    assert_eq!(sonar_models[0]["input"], 2.0);

    let kimi_qwen = std::process::Command::new(env!("CARGO_BIN_EXE_kvguard"))
        .args(["prices", "--filter", "kimi", "--json"])
        .output()
        .expect("prices kimi");
    assert_eq!(kimi_qwen.status.code(), Some(0));
    let kimi_doc: Value = serde_json::from_slice(&kimi_qwen.stdout).expect("valid kimi json");
    assert_eq!(kimi_doc["models"][0]["pattern"], "kimi-k2");

    let qwen_coder = std::process::Command::new(env!("CARGO_BIN_EXE_kvguard"))
        .args(["prices", "--filter", "qwen3-coder-plus", "--json"])
        .output()
        .expect("prices qwen3-coder-plus");
    assert_eq!(qwen_coder.status.code(), Some(0));
    let qwen_doc: Value = serde_json::from_slice(&qwen_coder.stdout).expect("valid qwen3 json");
    assert_eq!(qwen_doc["models"][0]["pattern"], "qwen3-coder-plus");

    let zero_limit = std::process::Command::new(env!("CARGO_BIN_EXE_kvguard"))
        .args(["prices", "--limit", "0"])
        .output()
        .expect("prices limit 0");
    assert_eq!(zero_limit.status.code(), Some(2));
}

#[test]
fn test_prices_overrides_only_and_glm_minimax_pixtral_pricing() {
    let dir = std::env::temp_dir().join(format!("kvguard-w20-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    let prices_path = dir.join("custom_prices.json");
    std::fs::write(
        &prices_path,
        r#"{"my-custom-model": {"input": 1.5, "cache_write": 1.875, "cache_read": 0.15}}"#,
    )
    .expect("write prices");

    let overrides = std::process::Command::new(env!("CARGO_BIN_EXE_kvguard"))
        .args([
            "prices",
            "--prices",
            prices_path.to_str().expect("utf8 path"),
            "--overrides-only",
            "--json",
        ])
        .output()
        .expect("prices --overrides-only");
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(overrides.status.code(), Some(0));
    let ov_doc: Value = serde_json::from_slice(&overrides.stdout).expect("valid overrides json");
    let ov_models = ov_doc["models"].as_array().expect("models array");
    assert_eq!(ov_models.len(), 1);
    assert_eq!(ov_models[0]["pattern"], "my-custom-model");
    assert_eq!(ov_models[0]["override"], true);

    for (model_id, expected_pattern, expected_input) in [
        ("glm-4.5-air-2504", "glm-4.5-air", 0.2),
        ("minimax-m1-80k", "minimax-m1", 0.4),
        ("pixtral-large-latest", "pixtral-large", 2.0),
    ] {
        let out = std::process::Command::new(env!("CARGO_BIN_EXE_kvguard"))
            .args(["prices", "--filter", expected_pattern, "--json"])
            .output()
            .expect("prices model filter");
        assert_eq!(out.status.code(), Some(0));
        let doc: Value = serde_json::from_slice(&out.stdout).expect("valid model json");
        let rows = doc["models"].as_array().expect("models array");
        assert!(
            rows.iter()
                .any(|r| r["pattern"] == expected_pattern && r["input"] == expected_input),
            "missing expected pricing for {model_id}: {doc}"
        );
    }
}

#[test]
fn test_prices_max_input_and_grok4_mistral_code_pricing() {
    for (pattern, expected_input) in [
        ("grok-4-fast", 0.2),
        ("grok-4", 3.0),
        ("devstral", 0.1),
        ("magistral", 2.0),
    ] {
        let out = std::process::Command::new(env!("CARGO_BIN_EXE_kvguard"))
            .args(["prices", "--filter", pattern, "--json"])
            .output()
            .expect("prices model filter");
        assert_eq!(out.status.code(), Some(0));
        let doc: Value = serde_json::from_slice(&out.stdout).expect("valid model json");
        let rows = doc["models"].as_array().expect("models array");
        assert!(
            rows.iter()
                .any(|r| r["pattern"] == pattern && r["input"] == expected_input),
            "missing expected pricing for {pattern}: {doc}"
        );
    }

    let capped = std::process::Command::new(env!("CARGO_BIN_EXE_kvguard"))
        .args(["prices", "--max-input", "0.25", "--json"])
        .output()
        .expect("prices --max-input 0.25");
    assert_eq!(capped.status.code(), Some(0));
    let cap_doc: Value = serde_json::from_slice(&capped.stdout).expect("valid max-input json");
    let cap_rows = cap_doc["models"].as_array().expect("models array");
    assert!(cap_rows.iter().any(|r| r["pattern"] == "grok-4-fast"));
    assert!(cap_rows.iter().any(|r| r["pattern"] == "devstral"));
    assert!(
        cap_rows
            .iter()
            .all(|r| r["input"].as_f64().unwrap_or(999.0) <= 0.25)
    );

    let neg = std::process::Command::new(env!("CARGO_BIN_EXE_kvguard"))
        .args(["prices", "--max-input", "-1"])
        .output()
        .expect("prices --max-input -1");
    assert_ne!(neg.status.code(), Some(0));
}

#[test]
fn test_prices_csv_format_and_nemotron_jamba_pricing() {
    for (pattern, expected_input) in [
        ("nemotron-ultra", 0.6),
        ("nemotron-super", 0.3),
        ("jamba-1.6-large", 2.0),
        ("jamba-1.6-mini", 0.2),
    ] {
        let out = std::process::Command::new(env!("CARGO_BIN_EXE_kvguard"))
            .args(["prices", "--filter", pattern, "--json"])
            .output()
            .expect("prices model filter");
        assert_eq!(out.status.code(), Some(0));
        let doc: Value = serde_json::from_slice(&out.stdout).expect("valid model json");
        let rows = doc["models"].as_array().expect("models array");
        assert!(
            rows.iter()
                .any(|r| r["pattern"] == pattern && r["input"] == expected_input),
            "missing expected pricing for {pattern}: {doc}"
        );
    }

    let csv_out = std::process::Command::new(env!("CARGO_BIN_EXE_kvguard"))
        .args(["prices", "--filter", "jamba", "--format", "csv"])
        .output()
        .expect("prices --format csv");
    assert_eq!(csv_out.status.code(), Some(0));
    let csv_text = String::from_utf8(csv_out.stdout).expect("utf8 csv");
    let lines: Vec<&str> = csv_text.lines().collect();
    assert_eq!(
        lines.first().copied(),
        Some(
            "pattern,source,input_usd_per_1m,write_5m_usd_per_1m,write_1h_usd_per_1m,cache_read_usd_per_1m,min_cacheable_tokens"
        )
    );
    assert!(
        lines
            .iter()
            .any(|l| l.starts_with("jamba-1.6-large,builtin,2.0000,"))
    );
    assert!(
        lines
            .iter()
            .any(|l| l.starts_with("jamba-1.6-mini,builtin,0.2000,"))
    );
}

#[test]
fn test_prices_exclude_filter_and_yi_arctic_bamba_pricing() {
    for (pattern, expected_input) in [
        ("bamba-9b", 0.10),
        ("arctic-instruct", 0.24),
        ("yi-lightning", 0.14),
        ("yi-large", 3.0),
    ] {
        let out = std::process::Command::new(env!("CARGO_BIN_EXE_kvguard"))
            .args(["prices", "--filter", pattern, "--json"])
            .output()
            .expect("prices new model filter");
        assert_eq!(out.status.code(), Some(0));
        let doc: Value = serde_json::from_slice(&out.stdout).expect("valid model json");
        let rows = doc["models"].as_array().expect("models array");
        assert!(
            rows.iter()
                .any(|r| r["pattern"] == pattern && r["input"] == expected_input),
            "missing expected pricing for {pattern}: {doc}"
        );
    }

    let ex_out = std::process::Command::new(env!("CARGO_BIN_EXE_kvguard"))
        .args([
            "prices",
            "--filter",
            "YI",
            "--exclude",
            "LIGHTNING",
            "--json",
        ])
        .output()
        .expect("prices --filter YI --exclude LIGHTNING");
    assert_eq!(ex_out.status.code(), Some(0));
    let ex_doc: Value = serde_json::from_slice(&ex_out.stdout).expect("valid exclude json");
    let rows = ex_doc["models"].as_array().expect("models array");
    let patterns: Vec<&str> = rows.iter().filter_map(|r| r["pattern"].as_str()).collect();
    assert_eq!(patterns, vec!["yi-large"]);
}

#[test]
fn test_diff_junit_format_and_granite_solar_reka_pricing() {
    for (pattern, expected_input) in [
        ("granite-3-8b", 0.20),
        ("granite-3-2b", 0.10),
        ("solar-pro", 0.15),
        ("reka-core", 3.0),
    ] {
        let out = std::process::Command::new(env!("CARGO_BIN_EXE_kvguard"))
            .args(["prices", "--filter", pattern, "--json"])
            .output()
            .expect("prices new model filter");
        assert_eq!(out.status.code(), Some(0));
        let doc: Value = serde_json::from_slice(&out.stdout).expect("valid model json");
        let rows = doc["models"].as_array().expect("models array");
        assert!(
            rows.iter()
                .any(|r| r["pattern"] == pattern && r["input"] == expected_input),
            "missing expected pricing for {pattern}: {doc}"
        );
    }

    let dir = std::env::temp_dir().join(format!("kvguard-w24-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let before = dir.join("before.json");
    let after = dir.join("after.json");
    let padded_a: String = (0..120).map(|i| format!("tok{i} ")).collect();
    let padded_b: String = (0..120).map(|i| format!("alt{i} ")).collect();
    std::fs::write(
        &before,
        serde_json::to_vec(&json!({
            "model": "claude-sonnet-4-5",
            "system": padded_a,
            "messages": [{"role": "user", "content": "hello"}]
        }))
        .unwrap(),
    )
    .unwrap();
    std::fs::write(
        &after,
        serde_json::to_vec(&json!({
            "model": "claude-sonnet-4-5",
            "system": padded_b,
            "messages": [{"role": "user", "content": "hello"}]
        }))
        .unwrap(),
    )
    .unwrap();

    let out = std::process::Command::new(env!("CARGO_BIN_EXE_kvguard"))
        .args([
            "diff",
            before.to_str().unwrap(),
            after.to_str().unwrap(),
            "--format",
            "junit",
        ])
        .output()
        .expect("diff --format junit");
    assert_eq!(out.status.code(), Some(0));
    let xml = String::from_utf8(out.stdout).expect("utf8 xml");
    assert!(
        xml.starts_with("<?xml version=\"1.0\" encoding=\"UTF-8\"?>"),
        "{xml}"
    );
    assert!(
        xml.contains("name=\"kvguard.diff\" tests=\"1\" failures=\"1\""),
        "{xml}"
    );
    assert!(xml.contains("<failure "), "{xml}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn test_prices_min_input_and_hermes_phi4_olmo_aya_pricing() {
    for (pattern, expected_input) in [
        ("hermes-3-70b", 0.40),
        ("phi-4", 0.07),
        ("olmo-2-32b", 0.20),
        ("aya-expanse-32b", 0.50),
    ] {
        let out = std::process::Command::new(env!("CARGO_BIN_EXE_kvguard"))
            .args(["prices", "--filter", pattern, "--json"])
            .output()
            .expect("prices new model filter");
        assert_eq!(out.status.code(), Some(0));
        let doc: Value = serde_json::from_slice(&out.stdout).expect("valid model json");
        let rows = doc["models"].as_array().expect("models array");
        assert!(
            rows.iter()
                .any(|r| r["pattern"] == pattern && r["input"] == expected_input),
            "missing expected pricing for {pattern}: {doc}"
        );
    }

    let range_out = std::process::Command::new(env!("CARGO_BIN_EXE_kvguard"))
        .args([
            "prices",
            "--min-input",
            "2.50",
            "--max-input",
            "3.00",
            "--json",
        ])
        .output()
        .expect("prices --min-input --max-input");
    assert_eq!(range_out.status.code(), Some(0));
    let doc: Value = serde_json::from_slice(&range_out.stdout).expect("valid range json");
    let rows = doc["models"].as_array().expect("models array");
    assert!(!rows.is_empty());
    assert!(rows.iter().all(|r| {
        let inp = r["input"].as_f64().unwrap();
        (2.50..=3.00).contains(&inp)
    }));

    let bad_bounds = std::process::Command::new(env!("CARGO_BIN_EXE_kvguard"))
        .args(["prices", "--min-input", "5", "--max-input", "1"])
        .output()
        .expect("prices invalid bounds");
    assert_ne!(bad_bounds.status.code(), Some(0));
}

#[test]
fn test_prices_max_read_and_step_doubao_hunyuan_ernie_pricing() {
    for (pattern, expected_input, expected_read) in [
        ("step-2-16k", 1.50, 0.30),
        ("doubao-1.5-pro", 0.11, 0.028),
        ("hunyuan-turbos", 0.11, 0.028),
        ("ernie-4.5", 0.55, 0.14),
    ] {
        let out = std::process::Command::new(env!("CARGO_BIN_EXE_kvguard"))
            .args(["prices", "--filter", pattern, "--json"])
            .output()
            .expect("prices new model filter");
        assert_eq!(out.status.code(), Some(0));
        let doc: Value = serde_json::from_slice(&out.stdout).expect("valid model json");
        let rows = doc["models"].as_array().expect("models array");
        assert!(
            rows.iter().any(|r| r["pattern"] == pattern
                && r["input"] == expected_input
                && r["cache_read"] == expected_read),
            "missing expected pricing for {pattern}: {doc}"
        );
    }

    let read_out = std::process::Command::new(env!("CARGO_BIN_EXE_kvguard"))
        .args(["prices", "--max-read", "0.03", "--sort", "read", "--json"])
        .output()
        .expect("prices --max-read");
    assert_eq!(read_out.status.code(), Some(0));
    let doc: Value = serde_json::from_slice(&read_out.stdout).expect("valid max-read json");
    let rows = doc["models"].as_array().expect("models array");
    assert!(!rows.is_empty());
    assert!(
        rows.iter()
            .all(|r| r["cache_read"].as_f64().unwrap() <= 0.03)
    );
    assert!(
        rows.iter()
            .any(|r| r["pattern"] == "doubao-1.5-pro" || r["pattern"] == "hunyuan-turbos")
    );

    let neg_read = std::process::Command::new(env!("CARGO_BIN_EXE_kvguard"))
        .args(["prices", "--max-read", "-0.01"])
        .output()
        .expect("prices negative --max-read");
    assert_ne!(neg_read.status.code(), Some(0));
}

#[test]
fn test_prices_min_read_and_internlm_baichuan_spark_telechat_pricing() {
    for (pattern, expected_input, expected_read) in [
        ("internlm3-8b", 0.10, 0.025),
        ("baichuan4-turbo", 2.00, 0.50),
        ("spark-4.0-ultra", 1.80, 0.45),
        ("telechat-2", 0.35, 0.0875),
    ] {
        let out = std::process::Command::new(env!("CARGO_BIN_EXE_kvguard"))
            .args(["prices", "--filter", pattern, "--json"])
            .output()
            .expect("prices new model filter");
        assert_eq!(out.status.code(), Some(0));
        let doc: Value = serde_json::from_slice(&out.stdout).expect("valid model json");
        let rows = doc["models"].as_array().expect("models array");
        assert!(
            rows.iter().any(|r| r["pattern"] == pattern
                && r["input"] == expected_input
                && r["cache_read"] == expected_read),
            "missing expected pricing for {pattern}: {doc}"
        );
    }

    let read_band = std::process::Command::new(env!("CARGO_BIN_EXE_kvguard"))
        .args([
            "prices",
            "--min-read",
            "0.40",
            "--max-read",
            "0.55",
            "--sort",
            "read",
            "--json",
        ])
        .output()
        .expect("prices --min-read --max-read");
    assert_eq!(read_band.status.code(), Some(0));
    let doc: Value = serde_json::from_slice(&read_band.stdout).expect("valid read band json");
    let rows = doc["models"].as_array().expect("models array");
    assert!(!rows.is_empty());
    assert!(rows.iter().all(|r| {
        let rd = r["cache_read"].as_f64().unwrap();
        (0.40..=0.55).contains(&rd)
    }));
    assert!(
        rows.iter()
            .any(|r| r["pattern"] == "baichuan4-turbo" || r["pattern"] == "spark-4.0-ultra")
    );

    let bad_band = std::process::Command::new(env!("CARGO_BIN_EXE_kvguard"))
        .args(["prices", "--min-read", "1.0", "--max-read", "0.2"])
        .output()
        .expect("prices invalid read bounds");
    assert_ne!(bad_band.status.code(), Some(0));
}

#[test]
fn test_prices_max_savings_and_seed_skywork_exaone_hyperclova_pricing() {
    for (pattern, expected_input, expected_read) in [
        ("seed-1.6", 0.40, 0.10),
        ("skywork-o1", 1.20, 0.30),
        ("exaone-3.5", 0.20, 0.05),
        ("hyperclova-x", 1.50, 0.375),
    ] {
        let out = std::process::Command::new(env!("CARGO_BIN_EXE_kvguard"))
            .args(["prices", "--filter", pattern, "--json"])
            .output()
            .expect("prices wave 28 model filter");
        assert_eq!(out.status.code(), Some(0));
        let doc: Value = serde_json::from_slice(&out.stdout).expect("valid model json");
        let rows = doc["models"].as_array().expect("models array");
        assert!(
            rows.iter().any(|r| r["pattern"] == pattern
                && r["input"] == expected_input
                && r["cache_read"] == expected_read),
            "missing expected pricing for {pattern}: {doc}"
        );
    }

    let sav_band = std::process::Command::new(env!("CARGO_BIN_EXE_kvguard"))
        .args([
            "prices",
            "--min-savings",
            "0.25",
            "--max-savings",
            "1.20",
            "--sort",
            "savings",
            "--json",
        ])
        .output()
        .expect("prices --min-savings --max-savings");
    assert_eq!(sav_band.status.code(), Some(0));
    let doc: Value = serde_json::from_slice(&sav_band.stdout).expect("valid savings band json");
    let rows = doc["models"].as_array().expect("models array");
    assert!(!rows.is_empty());
    assert!(rows.iter().all(|r| {
        let sav = r["input"].as_f64().unwrap() - r["cache_read"].as_f64().unwrap();
        (0.25..=1.20).contains(&sav)
    }));
    assert!(
        rows.iter()
            .any(|r| r["pattern"] == "seed-1.6" || r["pattern"] == "skywork-o1")
    );

    let bad_sav = std::process::Command::new(env!("CARGO_BIN_EXE_kvguard"))
        .args(["prices", "--min-savings", "2.0", "--max-savings", "0.5"])
        .output()
        .expect("prices invalid savings bounds");
    assert_ne!(bad_sav.status.code(), Some(0));
}

#[test]
fn test_prices_write_band_sort_and_mercury_palmyra_dbrx_falcon_pricing() {
    for (pattern, expected_in, expected_read) in [
        ("mercury-coder", 0.25_f64, 0.0625_f64),
        ("palmyra-x5", 0.60_f64, 0.15_f64),
        ("dbrx-instruct", 0.75_f64, 0.1875_f64),
        ("falcon-3", 0.15_f64, 0.0375_f64),
    ] {
        let out = std::process::Command::new(env!("CARGO_BIN_EXE_kvguard"))
            .args(["prices", "--filter", pattern, "--json"])
            .output()
            .expect("prices filter new model");
        assert_eq!(out.status.code(), Some(0));
        let doc: Value = serde_json::from_slice(&out.stdout).expect("valid pricing json");
        let rows = doc["models"].as_array().expect("models array");
        let row = rows
            .iter()
            .find(|r| r["pattern"] == pattern)
            .unwrap_or_else(|| panic!("missing pattern {pattern}"));
        assert!((row["input"].as_f64().unwrap() - expected_in).abs() < 1e-9);
        assert!((row["cache_read"].as_f64().unwrap() - expected_read).abs() < 1e-9);
    }

    let write_band = std::process::Command::new(env!("CARGO_BIN_EXE_kvguard"))
        .args([
            "prices",
            "--min-write",
            "0.20",
            "--max-write",
            "0.80",
            "--sort",
            "write",
            "--json",
        ])
        .output()
        .expect("prices --min-write --max-write --sort write");
    assert_eq!(write_band.status.code(), Some(0));
    let doc: Value = serde_json::from_slice(&write_band.stdout).expect("valid write band json");
    let rows = doc["models"].as_array().expect("models array");
    assert!(!rows.is_empty());
    assert!(rows.iter().all(|r| {
        let w = r["cache_write"].as_f64().unwrap();
        (0.20..=0.80).contains(&w)
    }));
    let writes: Vec<f64> = rows
        .iter()
        .map(|r| r["cache_write"].as_f64().unwrap())
        .collect();
    assert!(writes.windows(2).all(|pair| pair[0] <= pair[1] + 1e-12));
    assert!(
        rows.iter()
            .any(|r| r["pattern"] == "mercury-coder" || r["pattern"] == "palmyra-x5")
    );

    let bad_write = std::process::Command::new(env!("CARGO_BIN_EXE_kvguard"))
        .args(["prices", "--min-write", "1.5", "--max-write", "0.2"])
        .output()
        .expect("prices invalid write bounds");
    assert_ne!(bad_write.status.code(), Some(0));
}

#[test]
fn test_prices_reverse_sort_and_lfm_c4ai_stablelm_athene_pricing() {
    for (pattern, expected_in, expected_read) in [
        ("lfm-7b", 0.10_f64, 0.025_f64),
        ("c4ai-plus", 0.80_f64, 0.20_f64),
        ("stablelm-2", 0.12_f64, 0.03_f64),
        ("athene-v2", 0.35_f64, 0.0875_f64),
    ] {
        let out = std::process::Command::new(env!("CARGO_BIN_EXE_kvguard"))
            .args(["prices", "--filter", pattern, "--json"])
            .output()
            .expect("prices wave 30 model filter");
        assert_eq!(out.status.code(), Some(0));
        let doc: Value = serde_json::from_slice(&out.stdout).expect("valid pricing json");
        let rows = doc["models"].as_array().expect("models array");
        let row = rows
            .iter()
            .find(|r| r["pattern"] == pattern)
            .unwrap_or_else(|| panic!("missing pattern {pattern}"));
        assert!((row["input"].as_f64().unwrap() - expected_in).abs() < 1e-9);
        assert!((row["cache_read"].as_f64().unwrap() - expected_read).abs() < 1e-9);
    }

    let rev_out = std::process::Command::new(env!("CARGO_BIN_EXE_kvguard"))
        .args([
            "prices",
            "--sort",
            "input",
            "--reverse",
            "--limit",
            "5",
            "--json",
        ])
        .output()
        .expect("prices --sort input --reverse --limit 5");
    assert_eq!(rev_out.status.code(), Some(0));
    let rev_doc: Value =
        serde_json::from_slice(&rev_out.stdout).expect("valid reverse prices json");
    let rows = rev_doc["models"].as_array().expect("models array");
    assert_eq!(rows.len(), 5);
    let inputs: Vec<f64> = rows.iter().map(|r| r["input"].as_f64().unwrap()).collect();
    assert!(inputs.windows(2).all(|pair| pair[0] >= pair[1] - 1e-12));
    assert!(inputs[0] >= 15.0);
}

#[test]
fn test_prices_min_savings_pct_and_100_models_breeze_sealion_teuken_eurollm() {
    let all_out = std::process::Command::new(env!("CARGO_BIN_EXE_kvguard"))
        .args(["prices", "--json"])
        .output()
        .expect("prices --json all 104 models");
    assert_eq!(all_out.status.code(), Some(0));
    let all_doc: Value = serde_json::from_slice(&all_out.stdout).expect("valid all prices json");
    let all_rows = all_doc["models"].as_array().expect("models array");
    assert_eq!(all_rows.len(), 140);

    for (pattern, expected_in, expected_read) in [
        ("breeze-2", 0.09_f64, 0.0225_f64),
        ("sea-lion-v3", 0.18_f64, 0.045_f64),
        ("teuken-7b", 0.14_f64, 0.035_f64),
        ("eurollm-9b", 0.16_f64, 0.04_f64),
    ] {
        let row = all_rows
            .iter()
            .find(|r| r["pattern"] == pattern)
            .unwrap_or_else(|| panic!("missing pattern {pattern}"));
        assert!((row["input"].as_f64().unwrap() - expected_in).abs() < 1e-9);
        assert!((row["cache_read"].as_f64().unwrap() - expected_read).abs() < 1e-9);
    }

    let pct_out = std::process::Command::new(env!("CARGO_BIN_EXE_kvguard"))
        .args(["prices", "--min-savings-pct", "85", "--json"])
        .output()
        .expect("prices --min-savings-pct 85");
    assert_eq!(pct_out.status.code(), Some(0));
    let pct_doc: Value = serde_json::from_slice(&pct_out.stdout).expect("valid pct prices json");
    let pct_rows = pct_doc["models"].as_array().expect("models array");
    assert!(!pct_rows.is_empty());
    assert!(pct_rows.iter().all(|r| {
        let inp = r["input"].as_f64().unwrap();
        let read = r["cache_read"].as_f64().unwrap();
        inp > 0.0 && ((inp - read) / inp * 100.0 + 1e-9) >= 85.0
    }));
    assert!(!pct_rows.iter().any(|r| r["pattern"] == "breeze-2"));

    let bad_pct = std::process::Command::new(env!("CARGO_BIN_EXE_kvguard"))
        .args(["prices", "--min-savings-pct", "101"])
        .output()
        .expect("prices --min-savings-pct 101");
    assert_ne!(bad_pct.status.code(), Some(0));
}

#[test]
fn test_prices_max_savings_pct_sort_and_jais_saba_sarvam_viking_pricing() {
    for (pattern, expected_in, expected_read) in [
        ("jais-70b", 0.50_f64, 0.125_f64),
        ("saba-24b", 0.79_f64, 0.1975_f64),
        ("sarvam-m", 0.22_f64, 0.055_f64),
        ("viking-33b", 0.30_f64, 0.075_f64),
    ] {
        let out = std::process::Command::new(env!("CARGO_BIN_EXE_kvguard"))
            .args(["prices", "--filter", pattern, "--json"])
            .output()
            .expect("prices wave 32 model filter");
        assert_eq!(out.status.code(), Some(0));
        let doc: Value = serde_json::from_slice(&out.stdout).expect("valid wave 32 json");
        let rows = doc["models"].as_array().expect("models array");
        let row = rows
            .iter()
            .find(|r| r["pattern"] == pattern)
            .unwrap_or_else(|| panic!("missing pattern {pattern}"));
        assert!((row["input"].as_f64().unwrap() - expected_in).abs() < 1e-9);
        assert!((row["cache_read"].as_f64().unwrap() - expected_read).abs() < 1e-9);
    }

    let pct_band = std::process::Command::new(env!("CARGO_BIN_EXE_kvguard"))
        .args([
            "prices",
            "--min-savings-pct",
            "70",
            "--max-savings-pct",
            "80",
            "--sort",
            "savings-pct",
            "--json",
        ])
        .output()
        .expect("prices --max-savings-pct --sort savings-pct");
    assert_eq!(pct_band.status.code(), Some(0));
    let doc: Value = serde_json::from_slice(&pct_band.stdout).expect("valid pct band json");
    let rows = doc["models"].as_array().expect("models array");
    assert!(!rows.is_empty());
    let pcts: Vec<f64> = rows
        .iter()
        .map(|r| {
            let inp = r["input"].as_f64().unwrap();
            let read = r["cache_read"].as_f64().unwrap();
            assert!(inp > 0.0);
            let pct = (inp - read) / inp * 100.0;
            assert!((70.0 - 1e-9..=80.0 + 1e-9).contains(&pct));
            pct
        })
        .collect();
    assert!(pcts.windows(2).all(|pair| pair[0] >= pair[1] - 1e-12));
    assert!(rows.iter().any(|r| r["pattern"] == "jais-70b"));

    let inverted_pct = std::process::Command::new(env!("CARGO_BIN_EXE_kvguard"))
        .args([
            "prices",
            "--min-savings-pct",
            "85",
            "--max-savings-pct",
            "70",
        ])
        .output()
        .expect("prices inverted pct bounds");
    assert_ne!(inverted_pct.status.code(), Some(0));
}

#[test]
fn test_prices_breakeven_sort_and_gemma_qwq_cogito_marin_pricing() {
    for (pattern, expected_in, expected_read) in [
        ("gemma-3-27b", 0.20_f64, 0.05_f64),
        ("qwq-32b", 0.40_f64, 0.10_f64),
        ("cogito-70b", 0.90_f64, 0.225_f64),
        ("marin-8b", 0.15_f64, 0.0375_f64),
    ] {
        let out = std::process::Command::new(env!("CARGO_BIN_EXE_kvguard"))
            .args(["prices", "--filter", pattern, "--json"])
            .output()
            .expect("prices wave 33 model filter");
        assert_eq!(out.status.code(), Some(0));
        let doc: Value = serde_json::from_slice(&out.stdout).expect("valid wave 33 json");
        let rows = doc["models"].as_array().expect("models array");
        let row = rows
            .iter()
            .find(|r| r["pattern"] == pattern)
            .unwrap_or_else(|| panic!("missing pattern {pattern}"));
        assert!((row["input"].as_f64().unwrap() - expected_in).abs() < 1e-9);
        assert!((row["cache_read"].as_f64().unwrap() - expected_read).abs() < 1e-9);
    }

    let sorted = std::process::Command::new(env!("CARGO_BIN_EXE_kvguard"))
        .args([
            "prices",
            "--max-breakeven-reads",
            "0.5",
            "--sort",
            "breakeven",
            "--json",
        ])
        .output()
        .expect("prices --max-breakeven-reads --sort breakeven");
    assert_eq!(sorted.status.code(), Some(0));
    let sorted_doc: Value = serde_json::from_slice(&sorted.stdout).expect("valid breakeven json");
    let sorted_rows = sorted_doc["models"].as_array().expect("models array");
    assert_eq!(sorted_rows.len(), 140);
    let bes: Vec<f64> = sorted_rows
        .iter()
        .map(|r| {
            let inp = r["input"].as_f64().unwrap();
            let cw = r["cache_write"].as_f64().unwrap();
            let cr = r["cache_read"].as_f64().unwrap();
            let be = if cw <= inp {
                0.0
            } else {
                (cw - inp) / (inp - cr)
            };
            assert!(be <= 0.5 + 1e-9);
            be
        })
        .collect();
    assert!(bes.windows(2).all(|pair| pair[0] <= pair[1] + 1e-12));

    let zero_only = std::process::Command::new(env!("CARGO_BIN_EXE_kvguard"))
        .args(["prices", "--max-breakeven-reads", "0", "--json"])
        .output()
        .expect("prices --max-breakeven-reads 0");
    assert_eq!(zero_only.status.code(), Some(0));
    let zero_doc: Value = serde_json::from_slice(&zero_only.stdout).expect("valid zero-be json");
    let zero_rows = zero_doc["models"].as_array().expect("models array");
    assert!(zero_rows.len() < 140);
    assert!(
        zero_rows
            .iter()
            .all(|r| !r["pattern"].as_str().unwrap().contains("opus"))
    );

    for bad_arg in ["-1", "NaN"] {
        let bad = std::process::Command::new(env!("CARGO_BIN_EXE_kvguard"))
            .args(["prices", "--max-breakeven-reads", bad_arg])
            .output()
            .expect("prices invalid --max-breakeven-reads");
        assert_ne!(bad.status.code(), Some(0));
    }
}

#[test]
fn test_prices_min_breakeven_band_and_smollm2_pleias_apertus_latam_pricing() {
    for (pattern, expected_in, expected_read) in [
        ("smollm2-1.7b", 0.05_f64, 0.0125_f64),
        ("pleias-3b", 0.08_f64, 0.02_f64),
        ("apertus-70b", 0.65_f64, 0.1625_f64),
        ("latam-gpt", 0.35_f64, 0.0875_f64),
    ] {
        let out = std::process::Command::new(env!("CARGO_BIN_EXE_kvguard"))
            .args(["prices", "--filter", pattern, "--json"])
            .output()
            .expect("prices wave 34 model filter");
        assert_eq!(out.status.code(), Some(0));
        let doc: Value = serde_json::from_slice(&out.stdout).expect("valid wave 34 json");
        let rows = doc["models"].as_array().expect("models array");
        let row = rows
            .iter()
            .find(|r| r["pattern"] == pattern)
            .unwrap_or_else(|| panic!("missing pattern {pattern}"));
        assert!((row["input"].as_f64().unwrap() - expected_in).abs() < 1e-9);
        assert!((row["cache_read"].as_f64().unwrap() - expected_read).abs() < 1e-9);
    }

    let band = std::process::Command::new(env!("CARGO_BIN_EXE_kvguard"))
        .args([
            "prices",
            "--min-breakeven-reads",
            "0.2",
            "--max-breakeven-reads",
            "0.4",
            "--sort",
            "breakeven",
            "--json",
        ])
        .output()
        .expect("prices min/max breakeven band");
    assert_eq!(band.status.code(), Some(0));
    let doc: Value = serde_json::from_slice(&band.stdout).expect("valid be band json");
    let rows = doc["models"].as_array().expect("models array");
    assert!(!rows.is_empty());
    assert!(rows.iter().all(|r| {
        let inp = r["input"].as_f64().unwrap();
        let cw = r["cache_write"].as_f64().unwrap();
        let cr = r["cache_read"].as_f64().unwrap();
        cw > inp && inp > cr && ((cw - inp) / (inp - cr)) >= 0.2 - 1e-9
    }));
    assert!(rows.iter().any(|r| r["pattern"] == "opus-4-1"));

    let inverted = std::process::Command::new(env!("CARGO_BIN_EXE_kvguard"))
        .args([
            "prices",
            "--min-breakeven-reads",
            "0.8",
            "--max-breakeven-reads",
            "0.2",
        ])
        .output()
        .expect("prices inverted breakeven bounds");
    assert_ne!(inverted.status.code(), Some(0));

    for bad_arg in ["-1", "NaN"] {
        let bad = std::process::Command::new(env!("CARGO_BIN_EXE_kvguard"))
            .args(["prices", "--min-breakeven-reads", bad_arg])
            .output()
            .expect("prices invalid --min-breakeven-reads");
        assert_ne!(bad.status.code(), Some(0));
    }
}

#[test]
fn test_prices_no_write_surcharge_and_kanana_sarashina_plamo_rakuten_pricing() {
    for (pattern, expected_in, expected_read) in [
        ("kanana-1.5", 0.18_f64, 0.045_f64),
        ("sarashina-2.2", 0.24_f64, 0.06_f64),
        ("plamo-2", 0.30_f64, 0.075_f64),
        ("rakuten-ai-2.0", 0.28_f64, 0.07_f64),
    ] {
        let out = std::process::Command::new(env!("CARGO_BIN_EXE_kvguard"))
            .args(["prices", "--filter", pattern, "--json"])
            .output()
            .expect("prices wave 35 model filter");
        assert_eq!(out.status.code(), Some(0));
        let doc: Value = serde_json::from_slice(&out.stdout).expect("valid wave 35 json");
        let rows = doc["models"].as_array().expect("models array");
        let row = rows
            .iter()
            .find(|r| r["pattern"] == pattern)
            .unwrap_or_else(|| panic!("missing pattern {pattern}"));
        assert!((row["input"].as_f64().unwrap() - expected_in).abs() < 1e-9);
        assert!((row["cache_read"].as_f64().unwrap() - expected_read).abs() < 1e-9);
    }

    let out = std::process::Command::new(env!("CARGO_BIN_EXE_kvguard"))
        .args(["prices", "--no-write-surcharge", "--json"])
        .output()
        .expect("prices --no-write-surcharge");
    assert_eq!(out.status.code(), Some(0));
    let doc: Value = serde_json::from_slice(&out.stdout).expect("valid no-write-surcharge json");
    let rows = doc["models"].as_array().expect("models array");
    assert!(!rows.is_empty());
    assert!(rows.len() < 140);
    assert!(
        rows.iter()
            .all(|r| r["cache_write"].as_f64().unwrap() <= r["input"].as_f64().unwrap() + 1e-12)
    );
    assert!(rows.iter().any(|r| r["pattern"] == "kanana-1.5"));
    assert!(
        rows.iter()
            .all(|r| !r["pattern"].as_str().unwrap().contains("opus"))
    );
}

#[test]
fn test_prices_only_write_surcharge_and_swallow_tsuzumi_bielik_ayavision_pricing() {
    for (pattern, expected_in, expected_read) in [
        ("swallow-70b", 0.55_f64, 0.1375_f64),
        ("tsuzumi-7b", 0.14_f64, 0.035_f64),
        ("bielik-11b", 0.16_f64, 0.04_f64),
        ("aya-vision-32b", 0.45_f64, 0.1125_f64),
    ] {
        let out = std::process::Command::new(env!("CARGO_BIN_EXE_kvguard"))
            .args(["prices", "--filter", pattern, "--json"])
            .output()
            .expect("prices wave 36 model filter");
        assert_eq!(out.status.code(), Some(0));
        let doc: Value = serde_json::from_slice(&out.stdout).expect("valid wave 36 json");
        let rows = doc["models"].as_array().expect("models array");
        let row = rows
            .iter()
            .find(|r| r["pattern"] == pattern)
            .unwrap_or_else(|| panic!("missing pattern {pattern}"));
        assert!((row["input"].as_f64().unwrap() - expected_in).abs() < 1e-9);
        assert!((row["cache_read"].as_f64().unwrap() - expected_read).abs() < 1e-9);
    }

    let out = std::process::Command::new(env!("CARGO_BIN_EXE_kvguard"))
        .args(["prices", "--only-write-surcharge", "--json"])
        .output()
        .expect("prices --only-write-surcharge");
    assert_eq!(out.status.code(), Some(0));
    let doc: Value = serde_json::from_slice(&out.stdout).expect("valid only-write-surcharge json");
    let rows = doc["models"].as_array().expect("models array");
    assert_eq!(rows.len(), 10);
    assert!(
        rows.iter()
            .all(|r| r["cache_write"].as_f64().unwrap() > r["input"].as_f64().unwrap() + 1e-12)
    );
    assert!(rows.iter().any(|r| r["pattern"] == "opus"));
    assert!(rows.iter().all(|r| r["pattern"] != "swallow-70b"));

    let conflict = std::process::Command::new(env!("CARGO_BIN_EXE_kvguard"))
        .args(["prices", "--no-write-surcharge", "--only-write-surcharge"])
        .output()
        .expect("conflicting write surcharge flags");
    assert_ne!(conflict.status.code(), Some(0));
}

#[test]
fn test_prices_builtin_only_and_seal_tigerbot_aquila_bluelm_pricing() {
    for (pattern, expected_in, expected_read) in [
        ("seal-32b", 0.32_f64, 0.08_f64),
        ("tigerbot-70b", 0.50_f64, 0.125_f64),
        ("aquila2-34b", 0.30_f64, 0.075_f64),
        ("bluelm-7b", 0.12_f64, 0.03_f64),
    ] {
        let out = std::process::Command::new(env!("CARGO_BIN_EXE_kvguard"))
            .args(["prices", "--filter", pattern, "--json"])
            .output()
            .expect("prices wave 37 model filter");
        assert_eq!(out.status.code(), Some(0));
        let doc: Value = serde_json::from_slice(&out.stdout).expect("valid wave 37 json");
        let rows = doc["models"].as_array().expect("models array");
        let row = rows
            .iter()
            .find(|r| r["pattern"] == pattern)
            .unwrap_or_else(|| panic!("missing pattern {pattern}"));
        assert!((row["input"].as_f64().unwrap() - expected_in).abs() < 1e-9);
        assert!((row["cache_read"].as_f64().unwrap() - expected_read).abs() < 1e-9);
    }

    let dir = std::env::temp_dir().join(format!("kvguard-w37-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    let prices_path = dir.join("custom_prices.json");
    std::fs::write(
        &prices_path,
        r#"{"my-w37-override": {"input": 2.0, "cache_write": 2.5, "cache_read": 0.2}}"#,
    )
    .expect("write prices");

    let out = std::process::Command::new(env!("CARGO_BIN_EXE_kvguard"))
        .args([
            "prices",
            "--prices",
            prices_path.to_str().expect("utf8 path"),
            "--builtin-only",
            "--json",
        ])
        .output()
        .expect("prices --builtin-only");
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(out.status.code(), Some(0));
    let doc: Value = serde_json::from_slice(&out.stdout).expect("valid builtin-only json");
    let rows = doc["models"].as_array().expect("models array");
    assert_eq!(rows.len(), 140);
    assert!(rows.iter().all(|r| r["override"] == false));
    assert!(rows.iter().all(|r| r["pattern"] != "my-w37-override"));

    let conflict = std::process::Command::new(env!("CARGO_BIN_EXE_kvguard"))
        .args(["prices", "--overrides-only", "--builtin-only"])
        .output()
        .expect("conflicting overrides/builtin flags");
    assert_ne!(conflict.status.code(), Some(0));
}

#[test]
fn test_prices_cacheable_bounds_and_minicpm_yuan_mengzi_orion_pricing() {
    for (pattern, expected_in, expected_read) in [
        ("minicpm-4", 0.10_f64, 0.025_f64),
        ("yuan-2.0", 0.22_f64, 0.055_f64),
        ("mengzi-3", 0.16_f64, 0.04_f64),
        ("orion-14b", 0.18_f64, 0.045_f64),
    ] {
        let out = std::process::Command::new(env!("CARGO_BIN_EXE_kvguard"))
            .args(["prices", "--filter", pattern, "--json"])
            .output()
            .expect("prices wave 38 model filter");
        assert_eq!(out.status.code(), Some(0));
        let doc: Value = serde_json::from_slice(&out.stdout).expect("valid wave 38 json");
        let rows = doc["models"].as_array().expect("models array");
        let row = rows
            .iter()
            .find(|r| r["pattern"] == pattern)
            .unwrap_or_else(|| panic!("missing pattern {pattern}"));
        assert!((row["input"].as_f64().unwrap() - expected_in).abs() < 1e-9);
        assert!((row["cache_read"].as_f64().unwrap() - expected_read).abs() < 1e-9);
    }

    let out = std::process::Command::new(env!("CARGO_BIN_EXE_kvguard"))
        .args([
            "prices",
            "--min-cacheable",
            "2048",
            "--max-cacheable",
            "2048",
            "--json",
        ])
        .output()
        .expect("prices --min-cacheable 2048 --max-cacheable 2048");
    assert_eq!(out.status.code(), Some(0));
    let doc: Value = serde_json::from_slice(&out.stdout).expect("valid cacheable json");
    let rows = doc["models"].as_array().expect("models array");
    assert!(!rows.is_empty());
    assert!(
        rows.iter()
            .all(|r| r["min_cacheable_tokens"].as_u64() == Some(2048))
    );
    assert!(
        rows.iter()
            .all(|r| !r["pattern"].as_str().unwrap().contains("opus"))
    );
    assert!(rows.iter().any(|r| r["pattern"] == "gemini-2.5-pro"));

    let bad = std::process::Command::new(env!("CARGO_BIN_EXE_kvguard"))
        .args([
            "prices",
            "--min-cacheable",
            "4096",
            "--max-cacheable",
            "1024",
        ])
        .output()
        .expect("invalid cacheable range");
    assert_ne!(bad.status.code(), Some(0));

    // Wave 39: 4 new models in catalog + --require-match gate
    let new_models = std::process::Command::new(env!("CARGO_BIN_EXE_kvguard"))
        .args([
            "prices",
            "--filter",
            "molmo-72b",
            "--require-match",
            "--json",
        ])
        .output()
        .expect("molmo-72b require-match run");
    assert_eq!(new_models.status.code(), Some(0));
    let new_doc: Value = serde_json::from_slice(&new_models.stdout).expect("valid molmo json");
    let new_rows = new_doc["models"].as_array().expect("models array");
    assert_eq!(new_rows.len(), 1);
    assert_eq!(new_rows[0]["pattern"], "molmo-72b");

    let empty_req = std::process::Command::new(env!("CARGO_BIN_EXE_kvguard"))
        .args([
            "prices",
            "--filter",
            "zzzz-no-such-model",
            "--require-match",
            "--json",
        ])
        .output()
        .expect("empty require-match run");
    assert_ne!(empty_req.status.code(), Some(0));
}

#[test]
fn test_wave40_new_models_and_check_exclude_branch() {
    for (pattern, expected_in, expected_read) in [
        ("granite-4-tiny", 0.08_f64, 0.02_f64),
        ("glm-4.6", 0.60_f64, 0.15_f64),
        ("minimax-m2", 0.30_f64, 0.075_f64),
        ("pixtral-12b", 0.15_f64, 0.0375_f64),
    ] {
        let out = std::process::Command::new(env!("CARGO_BIN_EXE_kvguard"))
            .args(["prices", "--filter", pattern, "--require-match", "--json"])
            .output()
            .expect("prices new wave40 model");
        assert_eq!(out.status.code(), Some(0));
        let doc: Value = serde_json::from_slice(&out.stdout).expect("valid model json");
        let rows = doc["models"].as_array().expect("models array");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["pattern"], pattern);
        assert!((rows[0]["input"].as_f64().unwrap() - expected_in).abs() < 1e-9);
        assert!((rows[0]["cache_read"].as_f64().unwrap() - expected_read).abs() < 1e-9);
    }

    let dir = fixture("history-mutation");
    let keep = std::process::Command::new(env!("CARGO_BIN_EXE_kvguard"))
        .args([
            "check",
            &dir.join("turn-*.json").display().to_string(),
            "--exclude-branch",
            "sub-1",
            "--json",
        ])
        .output()
        .expect("check --exclude-branch sub-1");
    assert_eq!(keep.status.code(), Some(0));
    let doc: Value = serde_json::from_slice(&keep.stdout).expect("valid check json");
    assert_eq!(doc["requests"], 3);

    let excluded_all = std::process::Command::new(env!("CARGO_BIN_EXE_kvguard"))
        .args([
            "check",
            &dir.join("turn-*.json").display().to_string(),
            "--exclude-branch",
            "MAIN",
        ])
        .output()
        .expect("check --exclude-branch MAIN");
    assert_eq!(excluded_all.status.code(), Some(2));
}

#[test]
fn test_wave41_140_models_and_check_limit() {
    for (pattern, expected_in, expected_read) in [
        ("granite-vision", 0.18_f64, 0.045_f64),
        ("voxtral-small", 0.10_f64, 0.025_f64),
        ("liquid-lfm2", 0.08_f64, 0.02_f64),
        ("ernie-x1", 0.28_f64, 0.07_f64),
    ] {
        let out = std::process::Command::new(env!("CARGO_BIN_EXE_kvguard"))
            .args(["prices", "--filter", pattern, "--require-match", "--json"])
            .output()
            .expect("prices new wave41 model");
        assert_eq!(out.status.code(), Some(0));
        let doc: Value = serde_json::from_slice(&out.stdout).expect("valid wave41 model json");
        let rows = doc["models"].as_array().expect("models array");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["pattern"], pattern);
        assert!((rows[0]["input"].as_f64().unwrap() - expected_in).abs() < 1e-9);
        assert!((rows[0]["cache_read"].as_f64().unwrap() - expected_read).abs() < 1e-9);
    }

    let dir = fixture("history-mutation");
    let limited = std::process::Command::new(env!("CARGO_BIN_EXE_kvguard"))
        .args([
            "check",
            &dir.join("turn-*.json").display().to_string(),
            "--limit",
            "1",
            "--json",
        ])
        .output()
        .expect("check --limit 1");
    assert_eq!(limited.status.code(), Some(0));
    let doc: Value = serde_json::from_slice(&limited.stdout).expect("valid limited check json");
    assert_eq!(doc["requests"], 3);
    assert_eq!(doc["rows"].as_array().expect("rows array").len(), 1);

    let zero_limit = std::process::Command::new(env!("CARGO_BIN_EXE_kvguard"))
        .args([
            "check",
            &dir.join("turn-*.json").display().to_string(),
            "--limit",
            "0",
        ])
        .output()
        .expect("check --limit 0");
    assert_eq!(zero_limit.status.code(), Some(2));
}
