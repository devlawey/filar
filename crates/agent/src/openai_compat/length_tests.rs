//! Answers cut off by the output limit, over a scripted loopback provider
//! that records every request (#813).

use super::*;
use crate::length_recovery::with_spent_usage;
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// One scripted reply.
#[derive(Clone)]
enum Reply {
    /// Text (may be empty), `finish_reason`, completion tokens.
    Text(&'static str, &'static str, u64),
    /// A `run_command` call with these raw arguments and `finish_reason`.
    Call(&'static str, &'static str),
    /// An empty `length` answer whose stream closes without `[DONE]`.
    EmptyUnmarked,
    /// An HTTP error.
    Status(u16, &'static str),
    /// Accept the request and never answer.
    Hang,
}

/// Prompt tokens of request `n` (from 0): distinct, to tell them apart.
fn prompt_tokens(n: usize) -> u64 {
    1_000 + n as u64
}

fn sse(n: usize, reply: &Reply) -> String {
    let (delta, finish, completion) = match reply {
        Reply::EmptyUnmarked => (json!({ "content": "" }), &"length", 4096),
        Reply::Text(text, finish, completion) => (json!({ "content": text }), finish, *completion),
        Reply::Call(args, finish) => (
            json!({"tool_calls": [{"index": 0, "id": "c1",
                "function": {"name": "run_command", "arguments": args}}]}),
            finish,
            10,
        ),
        _ => unreachable!(),
    };
    let frames = [
        json!({"choices": [{"delta": {"reasoning_content": "SECRET-THOUGHT"}}]}),
        json!({"choices": [{"delta": delta}]}),
        json!({"choices": [{"delta": {}, "finish_reason": finish}],
            "usage": {"prompt_tokens": prompt_tokens(n), "completion_tokens": completion,
                "total_tokens": prompt_tokens(n) + completion, "cost": 0.5,
                "completion_tokens_details": {"reasoning_tokens": 7}}}),
    ];
    let mut out: String = frames.iter().map(|f| format!("data: {f}\n\n")).collect();
    if !matches!(reply, Reply::EmptyUnmarked) {
        out.push_str("data: [DONE]\n\n");
    }
    out
}

fn plain(n: usize, reply: &Reply) -> String {
    let Reply::Text(text, finish, completion) = reply else {
        unreachable!()
    };
    json!({"choices": [{"message": {"role": "assistant", "content": text,
            "reasoning": "SECRET-THOUGHT"}, "finish_reason": finish}],
        "usage": {"prompt_tokens": prompt_tokens(n), "completion_tokens": completion}})
    .to_string()
}

async fn read_body(socket: &mut tokio::net::TcpStream) -> Option<Value> {
    let mut buf = Vec::new();
    let mut tmp = [0u8; 4096];
    loop {
        if let Some(end) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&buf[..end]).to_lowercase();
            let len: usize = head
                .lines()
                .find_map(|l| l.strip_prefix("content-length:"))?
                .trim()
                .parse()
                .ok()?;
            if buf.len() >= end + 4 + len {
                return serde_json::from_slice(&buf[end + 4..end + 4 + len]).ok();
            }
        }
        match socket.read(&mut tmp).await {
            Ok(n) if n > 0 => buf.extend_from_slice(&tmp[..n]),
            _ => return None,
        }
    }
}

/// Serve `replies` in order; the request bodies are recorded.
async fn provider(replies: Vec<Reply>) -> (String, Arc<Mutex<Vec<Value>>>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let seen = Arc::new(Mutex::new(Vec::new()));
    let log = seen.clone();
    tokio::spawn(async move {
        for (n, reply) in replies.into_iter().enumerate() {
            let (mut socket, _) = listener.accept().await.unwrap();
            let body = read_body(&mut socket).await.expect("a JSON request");
            let stream = body["stream"] == true;
            log.lock().unwrap().push(body);
            let (status, kind, text) = match &reply {
                Reply::Status(code, text) => (*code, "application/json", text.to_string()),
                Reply::Hang => {
                    let _ = socket.read(&mut [0u8; 1]).await;
                    continue;
                }
                reply if stream => (200, "text/event-stream", sse(n, reply)),
                reply => (200, "application/json", plain(n, reply)),
            };
            let head = format!(
                "HTTP/1.1 {status} X\r\nContent-Type: {kind}\r\nContent-Length: {}\r\n\
                 Connection: close\r\n\r\n",
                text.len()
            );
            socket.write_all(head.as_bytes()).await.unwrap();
            socket.write_all(text.as_bytes()).await.unwrap();
            let _ = socket.shutdown().await;
        }
    });
    (url, seen)
}

fn client(url: &str, extra_body: Option<Value>) -> OpenAiCompatClient {
    let config = LlmConfig {
        model: "test-model".into(),
        api_base_url: url.into(),
        max_tokens: 4096,
        extra_body,
        ..Default::default()
    };
    OpenAiCompatClient::new_with_key(&config, Duration::from_secs(5), "k")
        .unwrap()
        .with_max_retries(0)
}

fn request() -> ChatRequest {
    ChatRequest {
        messages: vec![ChatMessage::system("s"), ChatMessage::user("why?")],
        tools: vec![],
    }
}

/// Stream one answer; returns it with everything the callback received.
async fn stream(client: &OpenAiCompatClient) -> (Result<ChatResponse>, String) {
    let shown = Arc::new(Mutex::new(String::new()));
    let sink = shown.clone();
    let result = client
        .chat_stream(&request(), &move |d: String| sink.lock().unwrap().push_str(&d))
        .await;
    let shown = shown.lock().unwrap().clone();
    (result, shown)
}

fn limits(seen: &Mutex<Vec<Value>>) -> Vec<u64> {
    let seen = seen.lock().unwrap();
    seen.iter().map(|b| b["max_tokens"].as_u64().unwrap()).collect()
}

#[tokio::test]
async fn an_empty_answer_is_asked_again_with_a_higher_limit() {
    let (url, seen) = provider(vec![
        Reply::Text("", "length", 4096),
        Reply::Text("Порт закрыт.", "stop", 9000),
    ])
    .await;
    let (response, shown) = stream(&client(&url, None)).await;
    let response = response.unwrap();
    assert_eq!(response.text, "Порт закрыт.");
    assert_eq!(shown, "Порт закрыт.", "no remark, nothing twice");
    assert_eq!(limits(&seen), [4096, 16_384]);
    let seen = seen.lock().unwrap();
    assert_eq!(seen[0]["messages"], seen[1]["messages"], "the same question");
    // Nobody collects the attempts: the answer carries the sum.
    let usage = response.usage.unwrap();
    assert_eq!(usage.prompt_tokens, Some(2_001));
    assert_eq!(usage.completion_tokens, Some(13_096));
    assert_eq!(usage.cost, Some(1.0));
}

/// Local servers often close the stream without `[DONE]`: an empty answer
/// that named the limit is still an answer, not a network failure.
#[tokio::test]
async fn an_empty_answer_without_a_done_marker_recovers_too() {
    let (url, seen) = provider(vec![Reply::EmptyUnmarked, Reply::Text("Да.", "stop", 5)]).await;
    let (response, _) = stream(&client(&url, None)).await;
    let response = response.unwrap();
    assert_eq!(response.text, "Да.");
    assert_eq!(limits(&seen), [4096, 16_384]);
    assert_eq!(response.usage.unwrap().completion_tokens, Some(4101));
}

#[tokio::test]
async fn a_partial_answer_is_continued_not_repeated() {
    let (url, seen) = provider(vec![
        Reply::Text("Проверьте файл конфигу", "length", 4096),
        Reply::Text("конфигурации sshd.", "stop", 20),
    ])
    .await;
    let (response, shown) = stream(&client(&url, None)).await;
    assert_eq!(response.unwrap().text, "Проверьте файл конфигурации sshd.");
    assert_eq!(shown, "Проверьте файл конфигурации sshd.");
    let seen = seen.lock().unwrap();
    let messages = seen[1]["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 4);
    assert_eq!(messages[2]["role"], "assistant");
    assert_eq!(messages[2]["content"], "Проверьте файл конфигу");
    assert_eq!(messages[3]["content"], CONTINUE_PROMPT);
}

#[tokio::test]
async fn attempts_end_with_one_remark() {
    let cut = Reply::Text("", "length", 40_000);
    let (url, seen) = provider(vec![cut.clone(), cut.clone(), cut.clone(), cut]).await;
    let (response, shown) = stream(&client(&url, None)).await;
    assert_eq!(response.unwrap().text, EMPTY_NOTICE);
    assert_eq!(shown, EMPTY_NOTICE);
    assert_eq!(limits(&seen), [4096, 16_384, 32_768, 32_768]);

    let (url, _) = provider(vec![
        Reply::Text("один ", "length", 40_000),
        Reply::Text("два ", "length", 40_000),
        Reply::Text("три ", "length", 40_000),
        Reply::Text("четыре", "length", 40_000),
    ])
    .await;
    let (response, shown) = stream(&client(&url, None)).await;
    assert_eq!(shown, format!("один два три четыре{PARTIAL_NOTICE}"));
    assert_eq!(response.unwrap().text, shown);
}

#[tokio::test]
async fn a_refused_limit_falls_back_to_the_previous_one() {
    // The second body reads like a context overflow; here it is about the
    // raised limit all the same.
    for refusal in [
        "max_tokens must be at most 8192",
        "maximum context length is 32768 tokens, reduce the length",
    ] {
        let (url, seen) = provider(vec![
            Reply::Text("Нача", "length", 4096),
            Reply::Status(400, refusal),
            Reply::Text("ло.", "stop", 5),
        ])
        .await;
        let (response, shown) = stream(&client(&url, None)).await;
        assert_eq!(response.unwrap().text, "Начало.");
        assert_eq!(shown, "Начало.");
        assert_eq!(limits(&seen), [4096, 16_384, 4096]);
    }
}

#[tokio::test]
async fn a_failed_attempt_keeps_what_was_shown() {
    let (url, _) = provider(vec![
        Reply::Text("Часть", "length", 4096),
        Reply::Status(401, "no"),
    ])
    .await;
    let (response, shown) = stream(&client(&url, None)).await;
    let response = response.expect("the text on the screen is not lost");
    assert_eq!(response.text, format!("Часть{PARTIAL_NOTICE}"));
    assert_eq!(shown, response.text);
    assert_eq!(response.usage.unwrap().prompt_tokens, Some(1_000));
}

#[tokio::test]
async fn a_limit_in_extra_body_is_never_changed() {
    for key in ["max_tokens", "max_completion_tokens"] {
        let (url, seen) = provider(vec![
            Reply::Text("", "length", 900),
            Reply::Text("", "length", 900),
        ])
        .await;
        let mut extra = serde_json::Map::new();
        extra.insert(key.into(), 900.into());
        let (response, _) = stream(&client(&url, Some(Value::Object(extra)))).await;
        assert_eq!(response.unwrap().text, EMPTY_NOTICE);
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 2);
        assert!(seen.iter().all(|b| b[key] == 900), "{seen:?}");
        assert_eq!(seen[0]["max_tokens"], seen[1]["max_tokens"]);
    }
}

#[tokio::test]
async fn a_filtered_answer_is_not_asked_again() {
    let (url, seen) = provider(vec![Reply::Text("Текст", "content_filter", 5)]).await;
    let (response, _) = stream(&client(&url, None)).await;
    assert_eq!(response.unwrap().text, format!("Текст{FILTER_NOTICE}"));
    assert_eq!(seen.lock().unwrap().len(), 1);
}

/// The cut-off arguments never become a runnable command.
#[tokio::test]
async fn a_cut_off_tool_call_has_no_arguments() {
    let (url, seen) = provider(vec![Reply::Call("{\"command\":\"rm -rf /srv", "length")]).await;
    let (response, shown) = stream(&client(&url, None)).await;
    let calls = response.unwrap().tool_calls;
    assert_eq!(calls.len(), 1);
    assert!(calls[0].arguments.is_null());
    assert!(crate::tools::parse_tool_call(&calls[0].id, &calls[0].name, &calls[0].arguments).is_err());
    assert_eq!((shown.as_str(), seen.lock().unwrap().len()), ("", 1));
}

#[tokio::test]
async fn a_continuation_may_end_in_a_tool_call() {
    let (url, _) = provider(vec![
        Reply::Text("Сейчас провер", "length", 4096),
        Reply::Call("{\"command\":\"uptime\"}", "tool_calls"),
    ])
    .await;
    let (response, shown) = stream(&client(&url, None)).await;
    let response = response.unwrap();
    assert_eq!((response.text.as_str(), shown.as_str()), ("Сейчас провер", "Сейчас провер"));
    assert_eq!(response.tool_calls[0].arguments["command"], "uptime");
}

#[tokio::test]
async fn the_non_streaming_call_recovers_too() {
    let (url, seen) = provider(vec![
        Reply::Text("", "length", 4096),
        Reply::Text("Часть перв", "length", 16_384),
        Reply::Text("ая.", "stop", 3),
    ])
    .await;
    let response = client(&url, None).chat(&request()).await.unwrap();
    assert_eq!(response.text, "Часть первая.");
    assert_eq!(limits(&seen), [4096, 16_384, 32_768]);
}

/// A cancelled turn stops waiting at once and still accounts for the
/// attempts already paid for.
#[tokio::test]
async fn cancelling_during_an_attempt_keeps_the_spent_usage() {
    let (url, seen) = provider(vec![Reply::Text("", "length", 4096), Reply::Hang]).await;
    let client = client(&url, None);
    let question = request();
    let (result, spent) = with_spent_usage(async {
        tokio::select! {
            _ = client.chat_stream(&question, &|_| {}) => panic!("the provider hangs"),
            _ = async {
                while seen.lock().unwrap().len() < 2 {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            } => "cancelled",
        }
    })
    .await;
    assert_eq!(result, "cancelled");
    assert_eq!(spent.len(), 1);
    assert_eq!(spent[0].completion_tokens, Some(4096));
}

/// The agent reports each request apart, the last one last: that is the
/// context size compaction is decided on.
#[tokio::test]
async fn attempts_are_reported_apart_from_the_answer() {
    let (url, _) = provider(vec![
        Reply::Text("", "length", 4096),
        Reply::Text("Готово.", "stop", 9),
    ])
    .await;
    let client = client(&url, None);
    let (response, spent) = with_spent_usage(client.chat(&request())).await;
    assert_eq!(spent.len(), 1);
    assert_eq!(spent[0].prompt_tokens, Some(1_000));
    assert_eq!(response.unwrap().usage.unwrap().prompt_tokens, Some(1_001));
}

#[tokio::test]
async fn remarks_do_not_go_back_to_the_model() {
    let (url, seen) = provider(vec![Reply::Text("ok", "stop", 1)]).await;
    let request = ChatRequest {
        messages: vec![
            ChatMessage::user("a"),
            ChatMessage::new(MessageRole::Assistant, format!("Часть{PARTIAL_NOTICE}")),
            ChatMessage::user("b"),
            ChatMessage::new(MessageRole::Assistant, EMPTY_NOTICE),
            ChatMessage::user("c"),
        ],
        tools: vec![],
    };
    client(&url, None).chat(&request).await.unwrap();
    let seen = seen.lock().unwrap();
    let sent: Vec<&str> = seen[0]["messages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["content"].as_str().unwrap())
        .collect();
    assert_eq!(sent, ["a", "Часть", "b", "c"]);
}

#[test]
fn reasoning_is_counted_whatever_its_shape() {
    let mut state = SseState::new();
    for delta in [
        json!({"reasoning_content": "мысль"}),
        json!({"reasoning": "abc", "reasoning_content": "abc"}),
        json!({"reasoning": {"odd": 1}, "content": "ok"}),
    ] {
        state.process_chunk(&format!("data: {}\n\n", json!({"choices": [{"delta": delta}]})));
    }
    let answer = state.into_answer();
    assert_eq!(answer.reasoning_chars, 8);
    assert_eq!(answer.response.text, "ok");
    assert!(!answer.cut_by_limit);
}
