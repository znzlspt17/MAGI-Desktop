use domain::{Command, Request};
use engine::Engine;
use std::sync::Arc;

#[tokio::test]
async fn evaluation_is_explicitly_unavailable_via_engine_commands() {
    let root = std::env::temp_dir().join(format!("magi-local-evaluation-{}", std::process::id()));
    std::fs::create_dir_all(&root).unwrap();
    let engine = Arc::new(Engine::open(&root.join("state.redb")).unwrap());
    let response = engine
        .handle_async(Request {
            id: "eval".into(),
            command: Command::StartLocalEvaluation {
                project_id: "missing".into(),
                request_id: "r".into(),
                tokens: vec![1],
                max_new_tokens: 1,
            },
        })
        .await;
    assert_eq!(
        response.result.unwrap_err(),
        "local evaluation is unavailable over IPC"
    );
}

#[tokio::test]
async fn local_request_rejects_unknown_project_without_starting_worker() {
    let root = std::env::temp_dir().join(format!("magi-local-generation-{}", std::process::id()));
    std::fs::create_dir_all(&root).unwrap();
    let engine = Arc::new(Engine::open(&root.join("state.redb")).unwrap());
    let response = engine
        .clone()
        .handle_async(Request {
            id: "test".into(),
            command: Command::StartLocalGeneration {
                project_id: "missing".into(),
                request_id: "r1".into(),
                prompt: "hello".into(),
                max_new_tokens: 32,
            },
        })
        .await;
    assert_eq!(response.result.unwrap_err(), "project not found");
    drop(engine);
}

#[tokio::test]
async fn unknown_local_request_cannot_be_read_or_cancelled() {
    let root = std::env::temp_dir().join(format!("magi-local-missing-{}", std::process::id()));
    std::fs::create_dir_all(&root).unwrap();
    let engine = Arc::new(Engine::open(&root.join("state.redb")).unwrap());
    let get = engine
        .clone()
        .handle_async(Request {
            id: "a".into(),
            command: Command::GetLocalGeneration {
                project_id: "p".into(),
                request_id: "r".into(),
            },
        })
        .await;
    assert!(get.result.is_err());
    let cancel = engine
        .clone()
        .handle_async(Request {
            id: "b".into(),
            command: Command::CancelLocalGeneration {
                project_id: "p".into(),
                request_id: "r".into(),
            },
        })
        .await;
    assert!(cancel.result.is_err());
}
