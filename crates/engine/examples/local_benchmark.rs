//! 실제 named pipe와 엔진 명령을 통과하는 로컬 모델 성능 측정기.
#[derive(serde::Deserialize)]
struct Workload {
    #[serde(alias = "id")]
    name: String,
    prompt: String,
    #[serde(alias = "prompt_token_count")]
    expected_prompt_tokens: usize,
    #[serde(default)]
    warmups: Option<usize>,
    #[serde(default, alias = "repeats")]
    runs: Option<usize>,
    #[serde(default)]
    max_new_tokens: Option<u32>,
    #[serde(default)]
    context_tokens: Option<u64>,
}

impl Workload {
    fn context_tokens(&self) -> u64 {
        self.context_tokens.unwrap_or(1152)
    }

    fn validate(&self) -> Result<(), &'static str> {
        let context = self.context_tokens();
        let total = (self.expected_prompt_tokens as u64)
            .checked_add(u64::from(self.max_new_tokens.unwrap_or(128)));
        if self.name.is_empty()
            || self.prompt.is_empty()
            || self.expected_prompt_tokens == 0
            || self.warmups.unwrap_or(1) > 10
            || !(1..=20).contains(&self.runs.unwrap_or(3))
            || self.max_new_tokens.unwrap_or(128) == 0
            || !(1..=262_144).contains(&context)
            || total.is_none_or(|value| value > context)
        {
            return Err("invalid benchmark workload");
        }
        Ok(())
    }
}

fn record_completed_workload(
    workload: &Workload,
    value: &mut serde_json::Value,
) -> Result<(), &'static str> {
    let snapshot = &value["snapshot"];
    if snapshot["status"].as_str() != Some("completed") {
        return Err("generation did not complete");
    }
    let prompt = snapshot["prompt_token_count"]
        .as_u64()
        .ok_or("missing prompt token count")?;
    let generated = snapshot["token_ids"]
        .as_array()
        .ok_or("missing generated token IDs")?
        .len() as u64;
    if prompt != workload.expected_prompt_tokens as u64
        || generated > u64::from(workload.max_new_tokens.unwrap_or(128))
        || prompt
            .checked_add(generated)
            .is_none_or(|total| total > workload.context_tokens())
    {
        return Err("observed token counts do not match workload");
    }
    value["actual_generated_token_count"] = generated.into();
    value["actual_total_tokens"] = (prompt + generated).into();
    Ok(())
}

#[cfg(windows)]
#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    use domain::{Command, ModelCapabilities, Request, Response, ResponseData};
    use std::{
        io::Write,
        path::PathBuf,
        sync::Arc,
        time::{Duration, Instant},
    };
    use tokio::sync::{mpsc, oneshot};
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    if !(3..=6).contains(&args.len()) {
        return Err(
            "usage: local_benchmark <absolute-model.gguf> <quality-cases.json> <report.json> [all|benchmark|quality|smoke] [--workloads <json>]"
                .into(),
        );
    }
    let mode = args
        .get(3)
        .and_then(|value| value.to_str())
        .unwrap_or("all");
    if !["all", "benchmark", "quality", "smoke"].contains(&mode) {
        return Err("invalid benchmark mode".into());
    }
    if args.len() == 5 || (args.len() == 6 && args[4] != "--workloads") {
        return Err("expected --workloads <json>".into());
    }
    let workloads: Option<Vec<Workload>> = if args.len() == 6 {
        Some(serde_json::from_slice(&std::fs::read(&args[5])?)?)
    } else {
        None
    };
    if let Some(items) = &workloads {
        if items.is_empty() || items.iter().any(|item| item.validate().is_err()) {
            return Err("invalid benchmark workload".into());
        }
    }
    let model = PathBuf::from(&args[0]).canonicalize()?;
    let cases: Vec<serde_json::Value> = serde_json::from_slice(&std::fs::read(&args[1])?)?;
    let output = PathBuf::from(&args[2]);
    if output.exists() {
        return Err("report destination already exists".into());
    }
    let mut progress_name = output.as_os_str().to_os_string();
    progress_name.push(".progress.jsonl");
    let mut progress = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(PathBuf::from(progress_name))?;
    fn save_progress(
        file: &mut std::fs::File,
        value: &serde_json::Value,
    ) -> Result<(), Box<dyn std::error::Error>> {
        serde_json::to_writer(&mut *file, value)?;
        file.write_all(b"\n")?;
        file.sync_data()?;
        Ok(())
    }
    save_progress(
        &mut progress,
        &serde_json::json!({"stage":"metadata","model":model,"mode":mode}),
    )?;
    let root = std::env::temp_dir().join(format!("magi-local-benchmark-{}", std::process::id()));
    std::fs::create_dir(&root)?;
    let pipe = format!(r"\\.\pipe\magi-local-benchmark-{}", std::process::id());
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
        let (tx, mut rx) = mpsc::channel::<(Request, oneshot::Sender<Response>)>(32);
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
            .is_ok_and(|result| result.is_ok())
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
            name: "benchmark".into(),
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
                context_tokens: Some(1152),
            },
        },
    )
    .await?;
    async fn run(
        pipe: &str,
        project: &str,
        id: &str,
        prompt: &str,
        max: u32,
    ) -> Result<serde_json::Value, Box<dyn std::error::Error>> {
        let started = Instant::now();
        call(
            pipe,
            Command::StartLocalGeneration {
                project_id: project.into(),
                request_id: id.into(),
                prompt: prompt.into(),
                max_new_tokens: max,
            },
        )
        .await?;
        let mut first_poll = None;
        loop {
            let value = match call(
                pipe,
                Command::GetLocalGeneration {
                    project_id: project.into(),
                    request_id: id.into(),
                },
            )
            .await?
            {
                ResponseData::Data(value) => value,
                _ => return Err("invalid local status response".into()),
            };
            if first_poll.is_none() && !value["text"].as_str().unwrap_or("").is_empty() {
                first_poll = Some(started.elapsed().as_secs_f64());
            }
            if matches!(
                value["status"].as_str(),
                Some("completed" | "failed" | "cancelled")
            ) {
                return Ok(
                    serde_json::json!({"id":id,"snapshot":value,"first_poll_text_seconds":first_poll,"completion_poll_seconds":started.elapsed().as_secs_f64()}),
                );
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }
    let prompt = "Write a complete Python merge_sort function with a short explanation and an example. Include the full code.";
    let mut results = Vec::new();
    let benchmark_count = match mode {
        "quality" => 0,
        "smoke" => 1,
        _ => 7,
    };
    if let Some(workloads) = workloads.filter(|_| mode != "quality") {
        for workload in workloads {
            let context_tokens = workload.context_tokens();
            let max_new_tokens = workload.max_new_tokens.unwrap_or(128);
            call(
                &pipe,
                Command::ConfigureModel {
                    project_id: project.id.clone(),
                    provider: "local".into(),
                    model: model.to_string_lossy().into_owned(),
                    capabilities: ModelCapabilities {
                        streaming: true,
                        tools: false,
                        context_tokens: Some(context_tokens),
                    },
                },
            )
            .await?;
            let warmups = workload
                .warmups
                .unwrap_or(if workload.expected_prompt_tokens == 34 {
                    2
                } else {
                    1
                });
            let runs = workload
                .runs
                .unwrap_or(if workload.expected_prompt_tokens == 34 {
                    5
                } else {
                    3
                });
            for i in 0..warmups + runs {
                let id = format!("{}-{i}", workload.name);
                let mut value =
                    run(&pipe, &project.id, &id, &workload.prompt, max_new_tokens).await?;
                value["workload"] = workload.name.clone().into();
                value["warmup"] = (i < warmups).into();
                value["expected_prompt_token_count"] = workload.expected_prompt_tokens.into();
                value["context_tokens"] = context_tokens.into();
                value["max_new_tokens"] = max_new_tokens.into();
                println!(
                    "{}",
                    serde_json::json!({"stage":"benchmark","id":id,"snapshot":value["snapshot"]})
                );
                if value["snapshot"]["status"].as_str() != Some("completed") {
                    save_progress(&mut progress, &value)?;
                    return Err(
                        format!("workload {id} failed: {}", value["snapshot"]["error"]).into(),
                    );
                }
                let checked = record_completed_workload(&workload, &mut value);
                save_progress(&mut progress, &value)?;
                checked.map_err(|error| format!("workload {id}: {error}"))?;
                results.push(value);
            }
        }
    } else {
        for i in 0..benchmark_count {
            let id = format!("bench-{i}");
            let value = run(
                &pipe,
                &project.id,
                &id,
                prompt,
                if mode == "smoke" { 32 } else { 128 },
            )
            .await?;
            println!(
                "{}",
                serde_json::json!({"stage":"benchmark","id":id,"snapshot":value["snapshot"]})
            );
            save_progress(&mut progress, &value)?;
            if value["snapshot"]["prompt_token_count"].as_u64() != Some(34) {
                return Err(format!("workload {id} prompt token count mismatch").into());
            }
            results.push(value);
        }
    }
    for case in cases
        .into_iter()
        .filter(|_| mode != "benchmark")
        .take(if mode == "smoke" { 1 } else { usize::MAX })
    {
        let id = case["id"].as_str().ok_or("missing case id")?;
        let prompt = case["prompt"].as_str().ok_or("missing case prompt")?;
        let max = case["max_new_tokens"]
            .as_u64()
            .ok_or("missing token limit")? as u32;
        let value = run(&pipe, &project.id, id, prompt, max).await?;
        println!(
            "{}",
            serde_json::json!({"stage":"quality","id":id,"status":value["snapshot"]["status"]})
        );
        save_progress(&mut progress, &value)?;
        results.push(value);
    }
    let mut report = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&output)?;
    serde_json::to_writer_pretty(
        &mut report,
        &serde_json::json!({"method":"desktop domain commands via secured named pipe and Engine::handle_async, 200ms polling", "model":model, "results":results, "temporary_state":root}),
    )?;
    report.sync_data()?;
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

#[cfg(test)]
mod tests {
    use super::{record_completed_workload, Workload};

    fn workload(context: Option<u64>, prompt: usize, output: u32) -> Workload {
        Workload {
            name: "boundary".into(),
            prompt: "prompt".into(),
            expected_prompt_tokens: prompt,
            warmups: Some(0),
            runs: Some(1),
            max_new_tokens: Some(output),
            context_tokens: context,
        }
    }

    #[test]
    fn workload_accepts_full_context_and_rejects_overflow() {
        assert!(workload(Some(262_144), 262_016, 128).validate().is_ok());
        assert!(workload(Some(262_144), 262_017, 128).validate().is_err());
        assert!(workload(Some(262_145), 1024, 128).validate().is_err());
        assert!(workload(None, 1024, 128).validate().is_ok());
        assert!(workload(None, 1025, 128).validate().is_err());
    }

    #[test]
    fn workload_reads_old_format_and_explicit_context() {
        let old: Workload = serde_json::from_str(
            r#"{"name":"old","prompt":"x","expected_prompt_tokens":1024,"max_new_tokens":128}"#,
        )
        .unwrap();
        assert_eq!(old.context_tokens(), 1152);
        let full: Workload = serde_json::from_str(
            r#"{"name":"full","prompt":"x","expected_prompt_tokens":262016,"max_new_tokens":128,"context_tokens":262144}"#,
        ).unwrap();
        assert_eq!(full.context_tokens(), 262144);
        assert!(full.validate().is_ok());
    }

    #[test]
    fn records_actual_generated_tokens_and_rejects_impossible_result() {
        let w = workload(Some(262_144), 262_016, 128);
        let mut result = serde_json::json!({"snapshot": {
            "status":"completed", "prompt_token_count":262016,
            "token_ids":[10, 11, 12]
        }});
        record_completed_workload(&w, &mut result).unwrap();
        assert_eq!(result["actual_generated_token_count"], 3);
        assert_eq!(result["actual_total_tokens"], 262019);
        result["snapshot"]["prompt_token_count"] = 262017.into();
        assert!(record_completed_workload(&w, &mut result).is_err());
    }
}
