use futures::StreamExt;
use modu_provider::{CachePolicy, ChatRequest, ChatTurn, Client, Protocol, StreamEvent};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

#[tokio::test]
async fn nullable_arrays_survive_the_http_stream_path() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut request = Vec::new();
        let mut buffer = [0_u8; 4096];
        loop {
            let count = socket.read(&mut buffer).await.unwrap();
            assert_ne!(count, 0, "request ended before its body");
            request.extend_from_slice(&buffer[..count]);
            let Some(header_end) = request.windows(4).position(|x| x == b"\r\n\r\n") else {
                continue;
            };
            let headers = String::from_utf8_lossy(&request[..header_end]).to_ascii_lowercase();
            let length = headers.lines().find_map(|line| {
                line.strip_prefix("content-length:")
                    .map(|value| value.trim().parse::<usize>().unwrap())
            });
            if length.is_some_and(|length| request.len() >= header_end + 4 + length)
                || (headers.contains("transfer-encoding: chunked")
                    && request.ends_with(b"\r\n0\r\n\r\n"))
            {
                break;
            }
        }
        assert!(request.starts_with(b"POST /v1/chat/completions "));
        let body = concat!(
            "data: {\"choices\":[{\"delta\":{\"content\":\"OK\",\"tool_calls\":null}}]}\n\n",
            "data: {\"choices\":null,\"usage\":{\"prompt_tokens\":17,\"completion_tokens\":2,\"prompt_cache_hit_tokens\":3}}\n\n",
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":null},\"finish_reason\":\"stop\"}]}\n\n",
            "data: [DONE]\n\n",
        );
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        socket.write_all(&response.as_bytes()[..83]).await.unwrap();
        tokio::task::yield_now().await;
        socket.write_all(&response.as_bytes()[83..]).await.unwrap();
    });
    let mut request = ChatRequest::new("fixture-model", "", CachePolicy::Off);
    request.push(ChatTurn::user("Reply OK"));
    let client = Client::new(format!("http://{address}/v1"), "fixture-key")
        .unwrap()
        .with_max_retries(0);
    let mut stream = client.stream(&request, Protocol::OpenAi).await.unwrap();
    let mut events = Vec::new();
    while let Some(event) = stream.next().await {
        events.push(event.expect("explicit null arrays must not fail the transport stream"));
    }
    server.await.unwrap();
    assert!(
        events
            .iter()
            .any(|event| matches!(event, StreamEvent::TextDelta(text) if text == "OK"))
    );
    assert!(events.iter().any(|event| matches!(event, StreamEvent::Usage(usage) if usage.input_tokens == 14 && usage.output_tokens == 2 && usage.cache_read_input_tokens == 3)));
    assert!(events.iter().any(
        |event| matches!(event, StreamEvent::Done { stop_reason: Some(reason) } if reason == "stop")
    ));
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, StreamEvent::ToolUseStart { .. }))
    );
}
