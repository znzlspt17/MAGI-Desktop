//! 실제 Desktop 엔진과 named pipe를 사용하는 평가 요청 클라이언트.
#[cfg(windows)]
#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    use domain::{Command, ModelCapabilities, Request, ResponseData};
    use std::sync::Arc;
    use std::{
        io::{BufRead, Write},
        path::PathBuf,
        time::{Duration, Instant},
    };
    use tokio::sync::{mpsc, oneshot};

    let args: Vec<_> = std::env::args_os().skip(1).collect();
    if args.len() != 1 {
        return Err("usage: local_evaluation <absolute-model.gguf>".into());
    }
    let model = PathBuf::from(&args[0]).canonicalize()?;
    let root = std::env::temp_dir().join(format!(
        "magi-evaluation-{}-{}",
        std::process::id(),
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir(&root)?;
    let pipe = format!(r"\\.\pipe\magi-evaluation-{}", uuid::Uuid::new_v4());
    let mut child = None;
    let mut server = None;
    if let Some(path) = std::env::var_os("MAGI_BENCH_ENGINE_EXE") {
        let path = PathBuf::from(path);
        if !path.is_absolute() {
            return Err("engine executable path must be absolute".into());
        }
        let mut command = tokio::process::Command::new(path);
        command
            .arg("--database")
            .arg(root.join("state.redb"))
            .arg("--pipe")
            .arg(&pipe)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true)
            .creation_flags(0x0800_0000);
        child = Some(command.spawn()?);
    } else {
        let engine = Arc::new(engine::Engine::open(&root.join("state.redb"))?);
        let (tx, mut rx) = mpsc::channel::<(Request, oneshot::Sender<domain::Response>)>(32);
        server = Some(tokio::spawn({
            let pipe = pipe.clone();
            async move { transport::serve(&pipe, tx).await }
        }));
        tokio::spawn(async move {
            while let Some((request, reply)) = rx.recv().await {
                let engine = Arc::clone(&engine);
                tokio::spawn(async move {
                    let _ = reply.send(engine.handle_async(request).await);
                });
            }
        });
    }
    async fn call(
        pipe: &str,
        command: Command,
    ) -> Result<ResponseData, Box<dyn std::error::Error>> {
        let response = transport::request(
            pipe,
            &Request {
                id: uuid::Uuid::new_v4().to_string(),
                command,
            },
        )
        .await?;
        Ok(response.result.map_err(std::io::Error::other)?)
    }
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        if tokio::time::timeout(Duration::from_millis(500), call(&pipe, Command::Status))
            .await
            .is_ok_and(|r| r.is_ok())
        {
            break;
        }
        if let Some(child) = &mut child {
            if child.try_wait()?.is_some() {
                return Err("engine exited during startup".into());
            }
        }
        if Instant::now() >= deadline {
            return Err("engine startup timed out".into());
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let project = match call(
        &pipe,
        Command::CreateProject {
            name: "evaluation".into(),
            path: root.to_string_lossy().into_owned(),
        },
    )
    .await?
    {
        ResponseData::Project(project) => project,
        _ => return Err("invalid create project response".into()),
    };
    call(
        &pipe,
        Command::ConfigureModel {
            project_id: project.id.clone(),
            provider: "local".into(),
            model: model.to_string_lossy().into_owned(),
            capabilities: ModelCapabilities {
                streaming: true,
                tools: false,
                context_tokens: Some(262_144),
            },
        },
    )
    .await?;
    eprintln!("evaluation-ready");
    let input = std::io::stdin();
    for line in input.lock().lines() {
        let line = line?;
        let row: serde_json::Value = serde_json::from_str(&line)?;
        let id = row["id"].as_str().ok_or("missing id")?;
        let tokens: Vec<u32> = serde_json::from_value(row["tokens"].clone())?;
        let max = row["max_new_tokens"]
            .as_u64()
            .and_then(|v| u32::try_from(v).ok())
            .ok_or("missing max_new_tokens")?;
        call(
            &pipe,
            Command::StartLocalEvaluation {
                project_id: project.id.clone(),
                request_id: id.into(),
                tokens,
                max_new_tokens: max,
            },
        )
        .await?;
        let mut sent_tokens = Vec::<u32>::new();
        let snapshot = loop {
            let value = match call(
                &pipe,
                Command::GetLocalGeneration {
                    project_id: project.id.clone(),
                    request_id: id.into(),
                },
            )
            .await?
            {
                ResponseData::Data(value) => value,
                _ => return Err("invalid local status response".into()),
            };
            let observed: Vec<u32> = serde_json::from_value(value["token_ids"].clone())?;
            if !observed.starts_with(&sent_tokens) {
                return Err("evaluation token stream changed".into());
            }
            if observed.len() > sent_tokens.len() {
                let progress = serde_json::json!({"type":"progress","id":id,"token_ids":&observed[sent_tokens.len()..]});
                serde_json::to_writer(std::io::stdout().lock(), &progress)?;
                println!();
                std::io::stdout().flush()?;
                sent_tokens = observed;
            }
            if matches!(
                value["status"].as_str(),
                Some("completed" | "failed" | "cancelled")
            ) {
                break value;
            }
            tokio::time::sleep(Duration::from_secs(3)).await;
        };
        let output = serde_json::json!({"type":"result","id":id,"snapshot":snapshot,"enable_thinking":true,"sampling":{"temperature":1.0,"top_k":64,"top_p":0.95,"seed":42}});
        serde_json::to_writer(std::io::stdout().lock(), &output)?;
        println!();
        std::io::stdout().flush()?;
    }
    if let Some(server) = server {
        server.abort();
    }
    if let Some(mut child) = child {
        if child.try_wait()?.is_none() {
            child.kill().await?;
        }
    }
    Ok(())
}
#[cfg(not(windows))]
fn main() {
    eprintln!("Windows required");
    std::process::exit(1);
}
