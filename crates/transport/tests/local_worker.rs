use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use transport::local_worker::{Event, Session};

#[tokio::test]
async fn streams_matching_request_and_completes() {
    let (client, worker) = tokio::io::duplex(4096);
    let (read, write) = tokio::io::split(client);
    let (worker_read, mut worker_write) = tokio::io::split(worker);
    let task = tokio::spawn(async move {
        let mut input = BufReader::new(worker_read);
        worker_write
            .write_all(b"{\"type\":\"ready\"}\n")
            .await
            .unwrap();
        let mut line = String::new();
        input.read_line(&mut line).await.unwrap();
        let request: serde_json::Value = serde_json::from_str(&line).unwrap();
        assert_eq!(request["type"], "generate");
        assert_eq!(request["request_id"], "r1");
        worker_write.write_all(b"{\"type\":\"token\",\"request_id\":\"r1\",\"token_id\":42,\"text_delta\":\"Hello\"}\n{\"type\":\"result\",\"request_id\":\"r1\",\"text\":\"Hello\",\"token_ids\":[42],\"prompt_token_count\":2,\"ttft_seconds\":0.1,\"decode_tps\":null,\"generation_seconds\":0.1,\"gpu_peak_bytes\":10}\n").await.unwrap();
    });
    let mut session = Session::connect(read, write).await.unwrap();
    session.generate("r1", "Hi", 32).await.unwrap();
    assert!(
        matches!(session.next_event().await.unwrap(), Event::Token { token_id: 42, text_delta, .. } if text_delta == "Hello")
    );
    assert!(
        matches!(session.next_event().await.unwrap(), Event::Result { text, .. } if text == "Hello")
    );
    task.await.unwrap();
}

#[tokio::test]
async fn rejects_event_for_other_request() {
    let (client, worker) = tokio::io::duplex(4096);
    let (read, write) = tokio::io::split(client);
    let (_, mut worker_write) = tokio::io::split(worker);
    worker_write.write_all(b"{\"type\":\"ready\"}\n{\"type\":\"token\",\"request_id\":\"wrong\",\"token_id\":1,\"text_delta\":\"x\"}\n").await.unwrap();
    let mut session = Session::connect(read, write).await.unwrap();
    session.generate("r1", "Hi", 32).await.unwrap();
    assert!(session.next_event().await.is_err());
}

#[tokio::test]
async fn cancellation_is_sent_and_acknowledged() {
    let (client, worker) = tokio::io::duplex(4096);
    let (read, write) = tokio::io::split(client);
    let (worker_read, mut worker_write) = tokio::io::split(worker);
    let task = tokio::spawn(async move {
        let mut input = BufReader::new(worker_read);
        worker_write
            .write_all(b"{\"type\":\"ready\"}\n")
            .await
            .unwrap();
        let mut line = String::new();
        input.read_line(&mut line).await.unwrap();
        line.clear();
        input.read_line(&mut line).await.unwrap();
        let cancel: serde_json::Value = serde_json::from_str(&line).unwrap();
        assert_eq!(cancel["type"], "cancel");
        assert_eq!(cancel["request_id"], "r1");
        worker_write
            .write_all(b"{\"type\":\"cancelled\",\"request_id\":\"r1\"}\n")
            .await
            .unwrap();
    });
    let mut session = Session::connect(read, write).await.unwrap();
    session.generate("r1", "Hi", 32).await.unwrap();
    session.cancel().await.unwrap();
    assert!(matches!(
        session.next_event().await.unwrap(),
        Event::Cancelled { .. }
    ));
    task.await.unwrap();
}

#[tokio::test]
async fn interrupted_read_keeps_partial_frame() {
    let (client, worker) = tokio::io::duplex(4096);
    let (read, write) = tokio::io::split(client);
    let (_, mut worker_write) = tokio::io::split(worker);
    worker_write
        .write_all(b"{\"type\":\"ready\"}\n")
        .await
        .unwrap();
    let mut session = Session::connect(read, write).await.unwrap();
    session.generate("r1", "Hi", 32).await.unwrap();
    worker_write.write_all(b"{\"type\":\"tok").await.unwrap();
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(10), session.next_event())
            .await
            .is_err()
    );
    worker_write
        .write_all(b"en\",\"request_id\":\"r1\",\"token_id\":1,\"text_delta\":\"x\"}\n")
        .await
        .unwrap();
    assert!(matches!(
        session.next_event().await.unwrap(),
        Event::Token { token_id: 1, .. }
    ));
}

#[tokio::test]
async fn rejects_a_second_request_until_first_finishes() {
    let (client, worker) = tokio::io::duplex(4096);
    let (read, write) = tokio::io::split(client);
    let (_, mut worker_write) = tokio::io::split(worker);
    worker_write
        .write_all(b"{\"type\":\"ready\"}\n")
        .await
        .unwrap();
    let mut session = Session::connect(read, write).await.unwrap();
    session.generate("r1", "Hi", 32).await.unwrap();
    assert!(session.generate("r2", "Hi", 32).await.is_err());
}

#[tokio::test]
async fn evaluation_preserves_token_input_sampling_and_raw_output() {
    let (client, worker) = tokio::io::duplex(4096);
    let (read, write) = tokio::io::split(client);
    let (worker_read, mut worker_write) = tokio::io::split(worker);
    let task = tokio::spawn(async move {
        let mut input = BufReader::new(worker_read);
        worker_write
            .write_all(b"{\"type\":\"ready\"}\n")
            .await
            .unwrap();
        let mut line = String::new();
        input.read_line(&mut line).await.unwrap();
        let request: serde_json::Value = serde_json::from_str(&line).unwrap();
        assert_eq!(request["tokens"], serde_json::json!([2, 105, 42]));
        assert_eq!(request["enable_thinking"], true);
        assert_eq!(
            request["sampling"],
            serde_json::json!({"temperature":1.0,"top_k":64,"top_p":0.95,"seed":42})
        );
        assert!(request.get("prompt").is_none());
        worker_write.write_all(b"{\"type\":\"result\",\"request_id\":\"r1\",\"text\":\"answer\",\"raw_text\":\"<thought>answer\",\"stop_reason\":\"eog\",\"token_ids\":[42],\"prompt_token_count\":3,\"ttft_seconds\":0.1,\"decode_tps\":null,\"generation_seconds\":0.1,\"gpu_peak_bytes\":10}\n").await.unwrap();
    });
    let mut session = Session::connect(read, write).await.unwrap();
    session
        .generate_evaluation("r1", &[2, 105, 42], 262_140)
        .await
        .unwrap();
    assert!(
        matches!(session.next_event().await.unwrap(), Event::Result { raw_text: Some(raw), stop_reason: Some(stop), .. } if raw == "<thought>answer" && stop == "eog")
    );
    task.await.unwrap();
}
