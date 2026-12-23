use serde::Serialize;
use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{Arc, Mutex},
};
use tokio::sync::{watch, Mutex as AsyncMutex};
use transport::local_worker::{Event, Worker};

const MAX_TEXT: usize = 1024 * 1024;
const MAX_EVALUATION_TEXT: usize = 64 * 1024 * 1024;

#[derive(Clone, Serialize)]
struct Snapshot {
    request_id: String,
    status: String,
    text: String,
    token_ids: Vec<u32>,
    raw_text: Option<String>,
    stop_reason: Option<String>,
    sampling: Option<serde_json::Value>,
    enable_thinking: Option<bool>,
    context_size: Option<u32>,
    max_new_tokens: Option<u32>,
    error: Option<String>,
    ttft_seconds: Option<f64>,
    decode_tps: Option<f64>,
    gpu_peak_bytes: Option<u64>,
    prompt_token_count: Option<usize>,
    generation_seconds: Option<f64>,
    engine_ttft_seconds: Option<f64>,
    engine_decode_tps: Option<f64>,
}

#[derive(Default)]
struct State {
    active: Option<(String, String, watch::Sender<bool>)>,
    snapshots: HashMap<String, Snapshot>,
}

pub(crate) struct Manager {
    state: Arc<Mutex<State>>,
    worker: Arc<AsyncMutex<Option<(PathBuf, Worker)>>>,
    executable: Option<PathBuf>,
    cancel_timeout: std::time::Duration,
}

impl Default for Manager {
    fn default() -> Self {
        Self {
            state: Arc::new(Mutex::new(State::default())),
            worker: Arc::new(AsyncMutex::new(None)),
            executable: None,
            cancel_timeout: std::time::Duration::from_secs(30),
        }
    }
}

impl Manager {
    pub fn start(
        &self,
        project: String,
        id: String,
        model: PathBuf,
        prompt: Option<String>,
        tokens: Option<Vec<u32>>,
        max_tokens: u32,
    ) -> Result<(), String> {
        if project.is_empty()
            || id.is_empty()
            || id.len() > 128
            || (prompt.is_some() == tokens.is_some())
            || prompt
                .as_ref()
                .is_some_and(|p| p.trim().is_empty() || p.len() > MAX_TEXT)
            || tokens.as_ref().is_some_and(|t| {
                t.is_empty() || t.len().saturating_add(max_tokens as usize) >= 262_144
            })
            || max_tokens == 0
            || (tokens.is_none() && max_tokens > 4096)
            || !model.is_absolute()
        {
            return Err("invalid local generation request".into());
        }
        let executable = if let Some(path) = &self.executable {
            path.clone()
        } else {
            std::env::current_exe()
                .map_err(|_| "inference worker location unavailable")?
                .parent()
                .ok_or("inference worker location unavailable")?
                .join("putare-runtime.exe")
        };
        let (cancel_tx, mut cancel_rx) = watch::channel(false);
        {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if state.active.is_some() {
                return Err("local inference worker is busy".into());
            }
            if state.snapshots.len() >= 64 && !state.snapshots.contains_key(&project) {
                return Err("too many local generation sessions".into());
            }
            state.active = Some((project.clone(), id.clone(), cancel_tx));
            state.snapshots.insert(
                project.clone(),
                Snapshot {
                    request_id: id.clone(),
                    status: "starting".into(),
                    text: String::new(),
                    token_ids: Vec::new(),
                    raw_text: None,
                    stop_reason: None,
                    sampling: None,
                    enable_thinking: None,
                    context_size: None,
                    max_new_tokens: None,
                    error: None,
                    ttft_seconds: None,
                    decode_tps: None,
                    gpu_peak_bytes: None,
                    prompt_token_count: None,
                    generation_seconds: None,
                    engine_ttft_seconds: None,
                    engine_decode_tps: None,
                },
            );
        }
        let state = Arc::clone(&self.state);
        let worker = Arc::clone(&self.worker);
        let cancel_timeout = self.cancel_timeout;
        let started = std::time::Instant::now();
        tokio::spawn(async move {
            let result: Result<bool, String> = async {
                let mut worker = worker.lock().await;
                if worker.as_mut().is_some_and(|(path, process)| *path != model || !process.is_running()) { *worker = None; }
                if worker.is_none() {
                    let process = tokio::select! {
                        result = Worker::start(&executable, &model) => result.map_err(|e| e.to_string())?,
                        changed = cancel_rx.changed() => { let _ = changed; return Ok(true); }
                    };
                    *worker = Some((model, process));
                }
                if *cancel_rx.borrow() { return Ok(true); }
                let process = &mut worker.as_mut().ok_or("worker unavailable")?.1;
                let send_request = async {
                    if let Some(tokens) = &tokens {
                        process.session.generate_evaluation(&id, tokens, max_tokens).await
                    } else {
                        process.session.generate(&id, prompt.as_deref().unwrap_or_default(), max_tokens).await
                    }
                };
                let sent = tokio::select! {
                    result = tokio::time::timeout(cancel_timeout, send_request) => Some(result),
                    changed = cancel_rx.changed() => { let _ = changed; None }
                };
                match sent {
                    None => { *worker = None; return Ok(true); }
                    Some(Err(_)) => { *worker = None; return Err("local request write timed out".into()); }
                    Some(Ok(Err(error))) => { *worker = None; return Err(error.to_string()); }
                    Some(Ok(Ok(()))) => {}
                }
                {
                    let mut state = state.lock().unwrap_or_else(|e| e.into_inner());
                    if let Some(s) = state.snapshots.get_mut(&project) { s.status = "generating".into(); }
                }
                let mut cancellation_sent = false;
                let mut cancel_deadline = None;
                let mut first_token = None;
                let mut last_token = None;
                loop {
                    let event = if cancellation_sent {
                        match tokio::time::timeout_at(cancel_deadline.ok_or("missing cancellation deadline")?, process.session.next_event()).await {
                            Ok(event) => event.map_err(|e| e.to_string()),
                            Err(_) => Err("local cancellation timed out".into()),
                        }
                    } else {
                        tokio::select! {
                            event = process.session.next_event() => event.map_err(|e| e.to_string()),
                            changed = cancel_rx.changed() => {
                                let _ = changed;
                                match tokio::time::timeout(cancel_timeout, process.session.cancel()).await {
                                    Ok(Ok(())) => {},
                                    Ok(Err(error)) => { *worker = None; return Err(error.to_string()); },
                                    Err(_) => { *worker = None; return Err("local cancellation write timed out".into()); }
                                }
                                cancellation_sent = true;
                                cancel_deadline = Some(tokio::time::Instant::now() + cancel_timeout);
                                continue;
                            }
                        }
                    };
                    let event = match event { Ok(event) => event, Err(error) => { *worker = None; return Err(error); } };
                    let mut state = state.lock().unwrap_or_else(|e| e.into_inner());
                    let s = state.snapshots.get_mut(&project).ok_or("generation state lost")?;
                    match event {
                        Event::Token { token_id, text_delta, .. } => {
                            if s.text.len() + text_delta.len() > if tokens.is_some() { MAX_EVALUATION_TEXT } else { MAX_TEXT } || s.token_ids.len() >= max_tokens as usize { drop(state); *worker = None; return Err("local output limit exceeded".into()); }
                            let now = std::time::Instant::now();
                            if first_token.is_none() { first_token = Some(now); s.engine_ttft_seconds = Some(now.duration_since(started).as_secs_f64()); }
                            last_token = Some(now);
                            s.text.push_str(&text_delta); s.token_ids.push(token_id);
                        }
                        Event::Result { text, raw_text, stop_reason, sampling, enable_thinking, context_size, max_new_tokens, token_ids, prompt_token_count, ttft_seconds, decode_tps, generation_seconds, gpu_peak_bytes, .. } => {
                            if text.len() > if tokens.is_some() { MAX_EVALUATION_TEXT } else { MAX_TEXT } || raw_text.as_ref().is_some_and(|v| v.len() > MAX_EVALUATION_TEXT) || (tokens.is_some() && (raw_text.is_none()
                                || !matches!(stop_reason.as_deref(), Some("eog" | "length"))
                                || sampling.as_ref() != Some(&serde_json::json!({"temperature":1.0,"top_k":64,"top_p":0.95,"seed":42}))
                                || enable_thinking != Some(true)
                                || context_size != Some(262_144)
                                || max_new_tokens != Some(max_tokens)
                                || prompt_token_count != tokens.as_ref().map_or(0, Vec::len))) || token_ids.len() > max_tokens as usize || !text.starts_with(&s.text) || s.token_ids != token_ids { drop(state); *worker = None; return Err("local stream and result differ".into()); }
                            s.text = text;
                            s.raw_text = raw_text;
                            s.stop_reason = stop_reason;
                            s.sampling = sampling;
                            s.enable_thinking = enable_thinking;
                            s.context_size = context_size;
                            s.max_new_tokens = max_new_tokens;
                            s.status = "completed".into(); s.ttft_seconds = Some(ttft_seconds); s.decode_tps = decode_tps; s.gpu_peak_bytes = Some(gpu_peak_bytes);
                            s.prompt_token_count = Some(prompt_token_count); s.generation_seconds = Some(generation_seconds);
                            if let (Some(first), Some(last)) = (first_token, last_token) {
                                let elapsed = last.duration_since(first).as_secs_f64();
                                if elapsed > 0.0 && token_ids.len() > 1 { s.engine_decode_tps = Some((token_ids.len() - 1) as f64 / elapsed); }
                            }
                            return Ok(false);
                        }
                        Event::Cancelled { .. } => return Ok(true),
                        Event::Error { error, .. } => return Err(error),
                    }
                }
            }.await;
            let mut state = state.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(s) = state.snapshots.get_mut(&project) {
                match result {
                    Ok(true) => s.status = "cancelled".into(),
                    Ok(false) => {}
                    Err(error) => {
                        s.status = "failed".into();
                        s.error = Some(error);
                    }
                }
            }
            if state
                .active
                .as_ref()
                .is_some_and(|(p, r, _)| p == &project && r == &id)
            {
                state.active = None;
            }
        });
        Ok(())
    }

    pub fn snapshot(&self, project: &str, id: &str) -> Result<serde_json::Value, String> {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let snapshot = state
            .snapshots
            .get(project)
            .filter(|s| s.request_id == id)
            .ok_or("local generation not found")?;
        let serialized = serde_json::to_vec(snapshot)
            .map_err(|_| "local generation serialization failed".to_owned())?;
        // 응답 envelope와 요청 ID에 여유를 남긴다.
        if serialized.len() > 7 * 1024 * 1024 {
            return Err("local generation snapshot exceeds IPC limit".into());
        }
        serde_json::from_slice(&serialized)
            .map_err(|_| "local generation serialization failed".into())
    }

    pub fn cancel(&self, project: &str, id: &str) -> Result<(), String> {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let (_, _, sender) = state
            .active
            .as_ref()
            .filter(|(p, r, _)| p == project && r == id)
            .ok_or("local generation not active")?;
        sender
            .send(true)
            .map_err(|_| "local cancellation unavailable")?;
        if let Some(s) = state.snapshots.get_mut(project) {
            s.status = "cancelling".into();
        }
        Ok(())
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use std::{io::Write, sync::OnceLock, time::Duration};

    #[test]
    fn oversized_snapshot_returns_explicit_error() {
        let manager = Manager::default();
        manager.state.lock().unwrap().snapshots.insert(
            "p".into(),
            Snapshot {
                request_id: "r".into(),
                status: "completed".into(),
                text: "x".repeat(8 * 1024 * 1024),
                token_ids: vec![],
                raw_text: None,
                stop_reason: None,
                sampling: None,
                enable_thinking: None,
                context_size: None,
                max_new_tokens: None,
                error: None,
                ttft_seconds: None,
                decode_tps: None,
                gpu_peak_bytes: None,
                prompt_token_count: None,
                generation_seconds: None,
                engine_ttft_seconds: None,
                engine_decode_tps: None,
            },
        );
        assert_eq!(
            manager.snapshot("p", "r").unwrap_err(),
            "local generation snapshot exceeds IPC limit"
        );
    }

    fn fixture() -> PathBuf {
        static EXE: OnceLock<PathBuf> = OnceLock::new();
        EXE.get_or_init(|| {
            let dir = std::env::temp_dir().join(format!("magi-fake-local-worker-{}", std::process::id()));
            std::fs::create_dir_all(&dir).unwrap();
            let source = dir.join("worker.rs");
            let executable = dir.join("worker.exe");
            std::fs::File::create(&source).unwrap().write_all(r#"
use std::io::{self, BufRead, Write};
fn main() {
 let model = std::env::args().nth(1).unwrap();
 std::fs::OpenOptions::new().create(true).append(true).open(&model).unwrap().write_all(b"launch\n").unwrap();
 if model.contains("slow-start") { std::thread::sleep(std::time::Duration::from_secs(10)); return; }
 println!("{{\"type\":\"ready\"}}"); io::stdout().flush().unwrap();
 if model.contains("blocked") { std::thread::sleep(std::time::Duration::from_secs(10)); return; }
 for line in io::stdin().lock().lines() {
  let line = line.unwrap();
  if line.contains("\"generate\"") {
   if model.contains("hung") { continue; }
   if model.contains("closed") {
    #[link(name="kernel32")] extern "system" { fn GetStdHandle(which:i32)->*mut core::ffi::c_void; fn CloseHandle(handle:*mut core::ffi::c_void)->i32; }
    unsafe { CloseHandle(GetStdHandle(-10)); }
    println!("{{\"type\":\"token\",\"request_id\":\"r\",\"token_id\":42,\"text_delta\":\"안녕\"}}");
    io::stdout().flush().unwrap();
    std::thread::sleep(std::time::Duration::from_secs(10));
    return;
   }
   println!("{{\"type\":\"token\",\"request_id\":\"r\",\"token_id\":42,\"text_delta\":\"안녕\"}}");
   if line.contains("\"sampling\"") {
    let top_k=if model.contains("badattest") {63} else {64};
    println!("{{\"type\":\"result\",\"request_id\":\"r\",\"text\":\"안녕\",\"raw_text\":\"<thought>안녕\",\"stop_reason\":\"eog\",\"sampling\":{{\"temperature\":1.0,\"top_p\":0.95,\"top_k\":{top_k},\"seed\":42}},\"enable_thinking\":true,\"context_size\":262144,\"max_new_tokens\":262140,\"token_ids\":[42],\"prompt_token_count\":3,\"ttft_seconds\":0.1,\"decode_tps\":null,\"generation_seconds\":0.1,\"gpu_peak_bytes\":100}}");
   } else {
    println!("{{\"type\":\"result\",\"request_id\":\"r\",\"text\":\"안녕\",\"token_ids\":[42],\"prompt_token_count\":1,\"ttft_seconds\":0.1,\"decode_tps\":null,\"generation_seconds\":0.1,\"gpu_peak_bytes\":100}}");
   }
  } else if line.contains("\"cancel\"") { std::thread::sleep(std::time::Duration::from_secs(10)); }
  io::stdout().flush().unwrap();
 }
}
"#.as_bytes()).unwrap();
            let rustc = PathBuf::from(std::env::var_os("CARGO").unwrap()).with_file_name("rustc.exe");
            let status = std::process::Command::new(rustc).arg("--edition=2021").arg(&source).arg("-o").arg(&executable).status().unwrap();
            assert!(status.success());
            executable
        }).clone()
    }

    async fn until(manager: &Manager, project: &str, expected: &str) -> serde_json::Value {
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let status = manager.snapshot(project, "r").unwrap();
                if status["status"] == expected {
                    break status;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn evaluation_retains_thought_and_actual_sampling() {
        let executable = fixture();
        let model = executable.parent().unwrap().join("evaluation.log");
        let manager = Manager {
            executable: Some(executable),
            ..Default::default()
        };
        manager
            .start(
                "eval".into(),
                "r".into(),
                model,
                None,
                Some(vec![2, 105, 42]),
                262_140,
            )
            .unwrap();
        let result = until(&manager, "eval", "completed").await;
        assert_eq!(result["raw_text"], "<thought>안녕");
        assert_eq!(result["stop_reason"], "eog");
        assert_eq!(result["enable_thinking"], true);
        assert_eq!(result["sampling"]["top_k"], 64);
        assert_eq!(result["context_size"], 262_144);
        assert_eq!(result["prompt_token_count"], 3);
    }

    #[tokio::test]
    async fn evaluation_rejects_mismatched_worker_sampling() {
        let executable = fixture();
        let model = executable.parent().unwrap().join("badattest.log");
        let manager = Manager {
            executable: Some(executable),
            ..Default::default()
        };
        manager
            .start(
                "bad".into(),
                "r".into(),
                model,
                None,
                Some(vec![2, 105, 42]),
                262_140,
            )
            .unwrap();
        let result = until(&manager, "bad", "failed").await;
        assert!(result["error"]
            .as_str()
            .unwrap()
            .contains("stream and result differ"));
    }

    #[tokio::test]
    async fn reuses_worker_and_preserves_streamed_result() {
        let executable = fixture();
        let model = executable.parent().unwrap().join("normal.log");
        let manager = Manager {
            executable: Some(executable),
            ..Default::default()
        };
        for _ in 0..2 {
            manager
                .start(
                    "p".into(),
                    "r".into(),
                    model.clone(),
                    Some("hi".into()),
                    None,
                    32,
                )
                .unwrap();
            let snapshot = until(&manager, "p", "completed").await;
            assert_eq!(snapshot["text"], "안녕");
            assert_eq!(snapshot["token_ids"], serde_json::json!([42]));
            assert!(snapshot["engine_ttft_seconds"].as_f64().is_some());
        }
        assert_eq!(std::fs::read_to_string(model).unwrap().lines().count(), 1);
    }

    #[tokio::test]
    async fn hung_cancellation_discards_child_and_allows_new_request() {
        let executable = fixture();
        let model = executable.parent().unwrap().join("hung.log");
        let manager = Manager {
            executable: Some(executable),
            cancel_timeout: Duration::from_millis(100),
            ..Default::default()
        };
        manager
            .start(
                "p".into(),
                "r".into(),
                model.clone(),
                Some("hi".into()),
                None,
                32,
            )
            .unwrap();
        until(&manager, "p", "generating").await;
        manager.cancel("p", "r").unwrap();
        let snapshot = until(&manager, "p", "failed").await;
        assert!(snapshot["error"].as_str().unwrap().contains("timed out"));
        manager
            .start("p".into(), "r".into(), model, Some("hi".into()), None, 32)
            .unwrap();
        until(&manager, "p", "generating").await;
        manager.cancel("p", "r").unwrap();
        until(&manager, "p", "failed").await;
    }

    #[tokio::test]
    async fn failed_cancel_write_discards_worker_and_next_request_restarts_it() {
        let executable = fixture();
        let model = executable.parent().unwrap().join("closed.log");
        let manager = Manager {
            executable: Some(executable),
            cancel_timeout: Duration::from_millis(100),
            ..Default::default()
        };
        for _ in 0..2 {
            manager
                .start(
                    "p".into(),
                    "r".into(),
                    model.clone(),
                    Some("hi".into()),
                    None,
                    32,
                )
                .unwrap();
            tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    if manager.snapshot("p", "r").unwrap()["token_ids"]
                        .as_array()
                        .unwrap()
                        .len()
                        == 1
                    {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap();
            manager.cancel("p", "r").unwrap();
            until(&manager, "p", "failed").await;
        }
        assert_eq!(std::fs::read_to_string(model).unwrap().lines().count(), 2);
    }

    #[tokio::test]
    async fn cancellation_interrupts_blocked_generate_write_and_recovers() {
        let executable = fixture();
        let blocked = executable.parent().unwrap().join("blocked.log");
        let normal = executable.parent().unwrap().join("recovered.log");
        let manager = Manager {
            executable: Some(executable),
            cancel_timeout: Duration::from_secs(3),
            ..Default::default()
        };
        manager
            .start(
                "p".into(),
                "r".into(),
                blocked.clone(),
                Some("x".repeat(512 * 1024)),
                None,
                32,
            )
            .unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            while !blocked.exists() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
        manager.cancel("p", "r").unwrap();
        until(&manager, "p", "cancelled").await;
        manager
            .start("p".into(), "r".into(), normal, Some("hi".into()), None, 32)
            .unwrap();
        let result = until(&manager, "p", "completed").await;
        assert_eq!(result["text"], "안녕");
    }

    #[tokio::test]
    async fn cancellation_during_worker_start_releases_the_session() {
        let executable = fixture();
        let slow = executable.parent().unwrap().join("slow-start.log");
        let normal = executable.parent().unwrap().join("startup-recovered.log");
        let manager = Manager {
            executable: Some(executable),
            ..Default::default()
        };
        manager
            .start(
                "p".into(),
                "r".into(),
                slow.clone(),
                Some("hi".into()),
                None,
                32,
            )
            .unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            while !slow.exists() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        manager.cancel("p", "r").unwrap();
        until(&manager, "p", "cancelled").await;
        manager
            .start("p".into(), "r".into(), normal, Some("hi".into()), None, 32)
            .unwrap();
        assert_eq!(until(&manager, "p", "completed").await["text"], "안녕");
    }
}
