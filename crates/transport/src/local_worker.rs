use anyhow::{anyhow, bail, Context, Result};
use serde::Deserialize;
use std::path::Path;
use std::process::Stdio;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};

const MAX_FRAME: usize = 192 * 1024 * 1024;

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Event {
    Token {
        request_id: String,
        token_id: u32,
        text_delta: String,
    },
    Result {
        request_id: String,
        text: String,
        #[serde(default)]
        raw_text: Option<String>,
        #[serde(default)]
        stop_reason: Option<String>,
        #[serde(default)]
        sampling: Option<serde_json::Value>,
        #[serde(default)]
        enable_thinking: Option<bool>,
        #[serde(default)]
        context_size: Option<u32>,
        #[serde(default)]
        max_new_tokens: Option<u32>,
        token_ids: Vec<u32>,
        prompt_token_count: usize,
        ttft_seconds: f64,
        decode_tps: Option<f64>,
        generation_seconds: f64,
        gpu_peak_bytes: u64,
    },
    Error {
        request_id: String,
        error: String,
    },
    Cancelled {
        request_id: String,
    },
}

pub struct Session<R, W> {
    reader: R,
    writer: W,
    buffer: Vec<u8>,
    active: Option<String>,
    cancel_sent: bool,
    failed: bool,
}

impl<R: AsyncRead + Unpin, W: AsyncWrite + Unpin> Session<R, W> {
    pub async fn connect(reader: R, writer: W) -> Result<Self> {
        let mut session = Self {
            reader,
            writer,
            buffer: Vec::new(),
            active: None,
            cancel_sent: false,
            failed: false,
        };
        let ready: serde_json::Value = session.read_message().await?;
        if ready.get("type").and_then(|v| v.as_str()) != Some("ready") {
            bail!("inference worker did not become ready");
        }
        Ok(session)
    }

    async fn read_message<T: serde::de::DeserializeOwned>(&mut self) -> Result<T> {
        loop {
            if let Some(index) = self.buffer.iter().position(|&byte| byte == b'\n') {
                let frame: Vec<u8> = self.buffer.drain(..=index).collect();
                return serde_json::from_slice(&frame).context("invalid inference worker message");
            }
            if self.buffer.len() >= MAX_FRAME {
                bail!("inference worker frame too large");
            }
            let mut chunk = [0u8; 4096];
            let available = (MAX_FRAME - self.buffer.len()).min(chunk.len());
            let size = self
                .reader
                .read(&mut chunk[..available])
                .await
                .context("inference worker read failed")?;
            if size == 0 {
                bail!("inference worker disconnected");
            }
            if self.buffer.len() + size > MAX_FRAME {
                bail!("inference worker frame too large");
            }
            self.buffer.extend_from_slice(&chunk[..size]);
        }
    }

    async fn send(&mut self, value: &serde_json::Value) -> Result<()> {
        let mut data = serde_json::to_vec(value)?;
        if data.len() >= MAX_FRAME {
            bail!("inference worker request too large");
        }
        data.push(b'\n');
        self.writer
            .write_all(&data)
            .await
            .context("inference worker write failed")?;
        self.writer
            .flush()
            .await
            .context("inference worker flush failed")
    }

    pub async fn generate(&mut self, id: &str, prompt: &str, max_tokens: u32) -> Result<()> {
        if self.failed || self.active.is_some() {
            bail!("inference worker is unavailable or busy");
        }
        if id.is_empty() || prompt.is_empty() || max_tokens == 0 {
            bail!("invalid inference request");
        }
        let request = serde_json::json!({"type":"generate", "request_id":id, "prompt":prompt, "max_new_tokens":max_tokens, "stream":true});
        if let Err(error) = self.send(&request).await {
            self.failed = true;
            return Err(error);
        }
        self.active = Some(id.to_owned());
        self.cancel_sent = false;
        Ok(())
    }

    pub async fn generate_evaluation(
        &mut self,
        id: &str,
        tokens: &[u32],
        max_tokens: u32,
    ) -> Result<()> {
        if self.failed || self.active.is_some() {
            bail!("inference worker is unavailable or busy");
        }
        if id.is_empty()
            || tokens.is_empty()
            || max_tokens == 0
            || tokens.len().saturating_add(max_tokens as usize) >= 262_144
        {
            bail!("invalid inference evaluation request");
        }
        let request = serde_json::json!({
            "type": "generate", "request_id": id, "tokens": tokens, "max_new_tokens": max_tokens,
            "stream": true, "enable_thinking": true,
            "sampling": {"temperature": 1.0, "top_k": 64, "top_p": 0.95, "seed": 42}
        });
        if let Err(error) = self.send(&request).await {
            self.failed = true;
            return Err(error);
        }
        self.active = Some(id.to_owned());
        self.cancel_sent = false;
        Ok(())
    }

    pub async fn next_event(&mut self) -> Result<Event> {
        let expected = self
            .active
            .clone()
            .ok_or_else(|| anyhow!("no active inference request"))?;
        let event: Event = match self.read_message().await {
            Ok(event) => event,
            Err(error) => {
                self.failed = true;
                return Err(error);
            }
        };
        let (id, terminal) = match &event {
            Event::Token { request_id, .. } => (request_id, false),
            Event::Result { request_id, .. }
            | Event::Error { request_id, .. }
            | Event::Cancelled { request_id } => (request_id, true),
        };
        if id != &expected {
            self.failed = true;
            bail!("inference worker request ID mismatch");
        }
        if terminal {
            self.active = None;
            self.cancel_sent = false;
        }
        Ok(event)
    }

    pub async fn cancel(&mut self) -> Result<()> {
        let id = self
            .active
            .clone()
            .ok_or_else(|| anyhow!("no active inference request"))?;
        if self.cancel_sent {
            return Ok(());
        }
        if let Err(error) = self
            .send(&serde_json::json!({"type":"cancel", "request_id":id}))
            .await
        {
            self.failed = true;
            return Err(error);
        }
        self.cancel_sent = true;
        Ok(())
    }
}

pub struct Worker {
    child: Child,
    pub session: Session<ChildStdout, ChildStdin>,
}

fn worker_command(executable: &Path, model: &Path) -> Command {
    worker_command_with_layout(
        executable,
        model,
        RuntimeProfile {
            memory_layout: true,
            batch_blas: true,
            attn3: true,
            attn3_prefetch: true,
            multi_dense: std::env::var_os("PUTARE_DESKTOP_TEST_MULTI_DENSE").as_deref()
                == Some(std::ffi::OsStr::new("1")),
            fused_norm: true,
            gpu_greedy: true,
            dense_dot2: std::env::var_os("PUTARE_DESKTOP_TEST_DENSE_DOT2").as_deref()
                == Some(std::ffi::OsStr::new("1")),
            head_dot2: std::env::var_os("PUTARE_DESKTOP_TEST_HEAD_DOT2").as_deref()
                == Some(std::ffi::OsStr::new("1")),
            fast_prefill: true,
            prefill_attn_tiled: std::env::var_os("PUTARE_DESKTOP_TEST_PREFILL_ATTN_TILED")
                .as_deref()
                == Some(std::ffi::OsStr::new("1")),
            decode_dot2_multi: std::env::var_os("PUTARE_DESKTOP_TEST_DECODE_DOT2_MULTI").as_deref()
                == Some(std::ffi::OsStr::new("1")),
            decode_dot2_head: std::env::var_os("PUTARE_DESKTOP_TEST_DECODE_DOT2_HEAD").as_deref()
                == Some(std::ffi::OsStr::new("1")),
            token_timing_path: std::env::var_os("PUTARE_DESKTOP_TEST_TOKEN_TIMING_PATH")
                .filter(|value| !value.is_empty()),
            router_topk_parallel: std::env::var_os("PUTARE_DESKTOP_TEST_ROUTER_TOPK_PARALLEL")
                .as_deref()
                == Some(std::ffi::OsStr::new("1")),
            prefill_expert_reuse: std::env::var_os("PUTARE_DESKTOP_TEST_PREFILL_EXPERT_REUSE")
                .as_deref()
                == Some(std::ffi::OsStr::new("1")),
            prefill_chunk_tokens: std::env::var_os("PUTARE_DESKTOP_TEST_PREFILL_CHUNK_TOKENS"),
            decode_residual_fused: std::env::var_os("PUTARE_DESKTOP_TEST_DECODE_RESIDUAL_FUSED")
                .as_deref()
                == Some(std::ffi::OsStr::new("1")),
            decode_dense_vec128: std::env::var_os("PUTARE_DESKTOP_TEST_DECODE_DENSE_VEC128")
                .as_deref()
                == Some(std::ffi::OsStr::new("1")),
            decode_expert_bf16_dot2: std::env::var_os(
                "PUTARE_DESKTOP_TEST_DECODE_EXPERT_BF16_DOT2",
            )
            .as_deref()
                == Some(std::ffi::OsStr::new("1")),
            decode_attn_value_split: std::env::var_os(
                "PUTARE_DESKTOP_TEST_DECODE_ATTN_VALUE_SPLIT",
            )
            .as_deref()
                == Some(std::ffi::OsStr::new("1")),
            decode_multi_vec128: std::env::var_os("PUTARE_DESKTOP_TEST_DECODE_MULTI_VEC128")
                .as_deref()
                == Some(std::ffi::OsStr::new("1")),
            decode_rms_rope_cache: std::env::var_os("PUTARE_DESKTOP_TEST_DECODE_RMS_ROPE_CACHE")
                .as_deref()
                == Some(std::ffi::OsStr::new("1")),
            decode_attn_score_vec128: std::env::var_os(
                "PUTARE_DESKTOP_TEST_DECODE_ATTN_SCORE_VEC128",
            )
            .as_deref()
                == Some(std::ffi::OsStr::new("1")),
            decode_expert_bf16_dot2_unroll: std::env::var_os(
                "PUTARE_DESKTOP_TEST_DECODE_EXPERT_BF16_DOT2_UNROLL",
            )
            .as_deref()
                == Some(std::ffi::OsStr::new("1")),
            decode_rms_triple: std::env::var_os("PUTARE_DESKTOP_TEST_DECODE_RMS_TRIPLE").as_deref()
                == Some(std::ffi::OsStr::new("1")),
            decode_attn_probs_cache: std::env::var_os(
                "PUTARE_DESKTOP_TEST_DECODE_ATTN_PROBS_CACHE",
            )
            .as_deref()
                == Some(std::ffi::OsStr::new("1")),
            decode_attn_value_prefetch8: std::env::var_os(
                "PUTARE_DESKTOP_TEST_DECODE_ATTN_VALUE_PREFETCH8",
            )
            .as_deref()
                == Some(std::ffi::OsStr::new("1")),
            decode_attn_score_gqa2: std::env::var_os("PUTARE_DESKTOP_TEST_DECODE_ATTN_SCORE_GQA2")
                .as_deref()
                == Some(std::ffi::OsStr::new("1")),
            decode_attn_resid_rms_triple: std::env::var_os(
                "PUTARE_DESKTOP_TEST_DECODE_ATTN_RESID_RMS_TRIPLE",
            )
            .as_deref()
                == Some(std::ffi::OsStr::new("1")),
            decode_expert_bf16_dot2_unroll6: std::env::var_os(
                "PUTARE_DESKTOP_TEST_DECODE_EXPERT_BF16_DOT2_UNROLL6",
            )
            .as_deref()
                == Some(std::ffi::OsStr::new("1")),
            decode_expert_bf16_dot2_wave_uniform: std::env::var_os(
                "PUTARE_DESKTOP_TEST_DECODE_EXPERT_BF16_DOT2_WAVE_UNIFORM",
            )
            .as_deref()
                == Some(std::ffi::OsStr::new("1")),
            lossless_tied_head: std::env::var_os("PUTARE_DESKTOP_TEST_LOSSLESS_TIED_HEAD")
                .as_deref()
                == Some(std::ffi::OsStr::new("1")),
            lossless_projections: std::env::var_os("PUTARE_DESKTOP_TEST_LOSSLESS_PROJECTIONS")
                .as_deref()
                == Some(std::ffi::OsStr::new("1")),
            decode_ffn_epilogue: std::env::var_os("PUTARE_DESKTOP_TEST_DECODE_FFN_EPILOGUE")
                .as_deref()
                == Some(std::ffi::OsStr::new("1")),
            decode_lossless_row_clean: std::env::var_os(
                "PUTARE_DESKTOP_TEST_DECODE_LOSSLESS_ROW_CLEAN",
            )
            .as_deref()
                == Some(std::ffi::OsStr::new("1")),
            decode_qkv_cache_fused: std::env::var_os("PUTARE_DESKTOP_TEST_DECODE_QKV_CACHE_FUSED")
                .as_deref()
                == Some(std::ffi::OsStr::new("1")),
            decode_ffn_next_rms: std::env::var_os("PUTARE_DESKTOP_TEST_DECODE_FFN_NEXT_RMS")
                .as_deref()
                == Some(std::ffi::OsStr::new("1")),
            decode_greedy_sync_copy: std::env::var_os(
                "PUTARE_DESKTOP_TEST_DECODE_GREEDY_SYNC_COPY",
            )
            .as_deref()
                == Some(std::ffi::OsStr::new("1")),
            hip_stack_args: std::env::var_os("PUTARE_DESKTOP_TEST_HIP_STACK_ARGS").as_deref()
                == Some(std::ffi::OsStr::new("1")),
            decode_greedy_mapped: std::env::var_os("PUTARE_DESKTOP_TEST_DECODE_GREEDY_MAPPED")
                .as_deref()
                == Some(std::ffi::OsStr::new("1")),
            decode_softcap_argmax: std::env::var_os("PUTARE_DESKTOP_TEST_DECODE_SOFTCAP_ARGMAX")
                .as_deref()
                == Some(std::ffi::OsStr::new("1")),
        },
    )
}

#[derive(Default)]
struct RuntimeProfile {
    memory_layout: bool,
    batch_blas: bool,
    attn3: bool,
    attn3_prefetch: bool,
    multi_dense: bool,
    fused_norm: bool,
    gpu_greedy: bool,
    dense_dot2: bool,
    head_dot2: bool,
    fast_prefill: bool,
    prefill_attn_tiled: bool,
    decode_dot2_multi: bool,
    decode_dot2_head: bool,
    token_timing_path: Option<std::ffi::OsString>,
    router_topk_parallel: bool,
    prefill_expert_reuse: bool,
    prefill_chunk_tokens: Option<std::ffi::OsString>,
    decode_residual_fused: bool,
    decode_dense_vec128: bool,
    decode_expert_bf16_dot2: bool,
    decode_attn_value_split: bool,
    decode_multi_vec128: bool,
    decode_rms_rope_cache: bool,
    decode_attn_score_vec128: bool,
    decode_expert_bf16_dot2_unroll: bool,
    decode_rms_triple: bool,
    decode_attn_probs_cache: bool,
    decode_attn_value_prefetch8: bool,
    decode_attn_score_gqa2: bool,
    decode_attn_resid_rms_triple: bool,
    decode_expert_bf16_dot2_unroll6: bool,
    decode_expert_bf16_dot2_wave_uniform: bool,
    lossless_tied_head: bool,
    lossless_projections: bool,
    decode_ffn_epilogue: bool,
    decode_lossless_row_clean: bool,
    decode_qkv_cache_fused: bool,
    decode_ffn_next_rms: bool,
    decode_greedy_sync_copy: bool,
    hip_stack_args: bool,
    decode_greedy_mapped: bool,
    decode_softcap_argmax: bool,
}

fn worker_command_with_layout(executable: &Path, model: &Path, profile: RuntimeProfile) -> Command {
    let mut command = Command::new(executable);
    command
        .arg(model)
        .arg("--stream-jsonl")
        .env("PUTARE_GROUPED_MOE", "1")
        .env("PUTARE_GROUPED_BYTE", "1");
    for name in [
        "PUTARE_FUSED",
        "PUTARE_DENSE4",
        "PUTARE_DENSE4_VEC2",
        "PUTARE_COMPACT_GROUPED",
        "PUTARE_HIP_PROFILE",
        "PUTARE_TRACE_LAYERS",
        "PUTARE_DECODE_SOFTCAP_ARGMAX",
        "PUTARE_DESKTOP_TEST_DECODE_SOFTCAP_ARGMAX",
        "PUTARE_DECODE_GREEDY_MAPPED",
        "PUTARE_DESKTOP_TEST_DECODE_GREEDY_MAPPED",
        "PUTARE_HIP_STACK_ARGS",
        "PUTARE_DESKTOP_TEST_HIP_STACK_ARGS",
        "PUTARE_DECODE_GREEDY_SYNC_COPY",
        "PUTARE_DESKTOP_TEST_DECODE_GREEDY_SYNC_COPY",
        "PUTARE_DECODE_FFN_NEXT_RMS",
        "PUTARE_DESKTOP_TEST_DECODE_FFN_NEXT_RMS",
        "PUTARE_DECODE_QKV_CACHE_FUSED",
        "PUTARE_DESKTOP_TEST_DECODE_QKV_CACHE_FUSED",
        "PUTARE_DECODE_LOSSLESS_ROW_CLEAN",
        "PUTARE_DESKTOP_TEST_DECODE_LOSSLESS_ROW_CLEAN",
        "PUTARE_DECODE_FFN_EPILOGUE",
        "PUTARE_DESKTOP_TEST_DECODE_FFN_EPILOGUE",
        "PUTARE_LOSSLESS_PROJECTIONS",
        "PUTARE_DESKTOP_TEST_LOSSLESS_PROJECTIONS",
        "PUTARE_LOSSLESS_TIED_HEAD",
        "PUTARE_DESKTOP_TEST_LOSSLESS_TIED_HEAD",
        "PUTARE_DECODE_EXPERT_BF16_DOT2_WAVE_UNIFORM",
        "PUTARE_DESKTOP_TEST_DECODE_EXPERT_BF16_DOT2_WAVE_UNIFORM",
        "PUTARE_DECODE_EXPERT_BF16_DOT2_UNROLL6",
        "PUTARE_DESKTOP_TEST_DECODE_EXPERT_BF16_DOT2_UNROLL6",
        "PUTARE_DECODE_ATTN_SCORE_GQA2",
        "PUTARE_DESKTOP_TEST_DECODE_ATTN_SCORE_GQA2",
        "PUTARE_DECODE_ATTN_RESID_RMS_TRIPLE",
        "PUTARE_DESKTOP_TEST_DECODE_ATTN_RESID_RMS_TRIPLE",
        "PUTARE_DECODE_ATTN_VALUE_PREFETCH8",
        "PUTARE_DESKTOP_TEST_DECODE_ATTN_VALUE_PREFETCH8",
        "PUTARE_DECODE_ATTN_PROBS_CACHE",
        "PUTARE_DESKTOP_TEST_DECODE_ATTN_PROBS_CACHE",
        "PUTARE_DECODE_RMS_TRIPLE",
        "PUTARE_DESKTOP_TEST_DECODE_RMS_TRIPLE",
        "PUTARE_DECODE_EXPERT_BF16_DOT2_UNROLL",
        "PUTARE_DESKTOP_TEST_DECODE_EXPERT_BF16_DOT2_UNROLL",
        "PUTARE_DECODE_ATTN_SCORE_VEC128",
        "PUTARE_DESKTOP_TEST_DECODE_ATTN_SCORE_VEC128",
        "PUTARE_DECODE_RMS_ROPE_CACHE",
        "PUTARE_DESKTOP_TEST_DECODE_RMS_ROPE_CACHE",
        "PUTARE_DECODE_MULTI_VEC128",
        "PUTARE_DESKTOP_TEST_DECODE_MULTI_VEC128",
        "PUTARE_DECODE_ATTN_VALUE_SPLIT",
        "PUTARE_DESKTOP_TEST_DECODE_ATTN_VALUE_SPLIT",
        "PUTARE_DECODE_EXPERT_BF16_DOT2",
        "PUTARE_DESKTOP_TEST_DECODE_EXPERT_BF16_DOT2",
        "PUTARE_DECODE_DENSE_VEC128",
        "PUTARE_DESKTOP_TEST_DECODE_DENSE_VEC128",
        "PUTARE_DECODE_RESIDUAL_FUSED",
        "PUTARE_DESKTOP_TEST_DECODE_RESIDUAL_FUSED",
        "PUTARE_PREFILL_CHUNK_TOKENS",
        "PUTARE_DESKTOP_TEST_PREFILL_CHUNK_TOKENS",
        "PUTARE_PREFILL_EXPERT_REUSE",
        "PUTARE_DESKTOP_TEST_PREFILL_EXPERT_REUSE",
        "PUTARE_ROUTER_TOPK_PARALLEL",
        "PUTARE_DESKTOP_TEST_ROUTER_TOPK_PARALLEL",
        "PUTARE_DECODE_DOT2_MULTI",
        "PUTARE_DECODE_DOT2_HEAD",
        "PUTARE_TOKEN_TIMING_PATH",
        "PUTARE_DESKTOP_TEST_DECODE_DOT2_MULTI",
        "PUTARE_DESKTOP_TEST_DECODE_DOT2_HEAD",
        "PUTARE_DESKTOP_TEST_TOKEN_TIMING_PATH",
        "PUTARE_ATTN3",
        "PUTARE_ATTN3_PREFETCH",
        "PUTARE_MULTI_DENSE",
        "PUTARE_FUSED_NORM",
        "PUTARE_GPU_GREEDY",
        "PUTARE_DENSE_DOT2",
        "PUTARE_HEAD_DOT2",
        "PUTARE_FAST_PREFILL",
        "PUTARE_PREFILL_ATTN_TILED",
        "PUTARE_DESKTOP_TEST_PREFILL_ATTN_TILED",
        "PUTARE_DESKTOP_TEST_FAST_PREFILL",
        "PUTARE_DESKTOP_TEST_DENSE_DOT2",
        "PUTARE_DESKTOP_TEST_HEAD_DOT2",
        "PUTARE_DESKTOP_TEST_GPU_GREEDY",
        "PUTARE_DESKTOP_TEST_MULTI_DENSE",
        "PUTARE_DESKTOP_TEST_FUSED_NORM",
        "PUTARE_BATCH_PREFILL",
        "PUTARE_BATCH_BLAS",
        "PUTARE_SLAB_PACKED",
        "PUTARE_STREAM_SCALES",
        "PUTARE_EMBED_FIRST",
        "PUTARE_DESKTOP_MEMORY_LAYOUT",
        "PUTARE_DESKTOP_TEST_BATCH_BLAS",
        "PUTARE_DESKTOP_TEST_ATTN3",
        "PUTARE_DESKTOP_TEST_ATTN3_PREFETCH",
    ] {
        command.env_remove(name);
    }
    if profile.memory_layout {
        for name in [
            "PUTARE_SLAB_PACKED",
            "PUTARE_STREAM_SCALES",
            "PUTARE_EMBED_FIRST",
        ] {
            command.env(name, "1");
        }
    }
    if profile.batch_blas {
        command.env("PUTARE_BATCH_PREFILL", "1");
        command.env("PUTARE_BATCH_BLAS", "1");
    }
    if profile.attn3 {
        command.env("PUTARE_ATTN3", "1");
        if profile.decode_attn_probs_cache {
            command.env("PUTARE_DECODE_ATTN_PROBS_CACHE", "1");
        }
        if profile.attn3_prefetch {
            command.env("PUTARE_ATTN3_PREFETCH", "1");
        }
    }
    if profile.multi_dense && !profile.dense_dot2 && !profile.decode_dot2_multi {
        command.env("PUTARE_MULTI_DENSE", "1");
    }
    if profile.dense_dot2 {
        command.env("PUTARE_DENSE_DOT2", "1");
    }
    if profile.head_dot2 && !profile.decode_dot2_head {
        command.env("PUTARE_HEAD_DOT2", "1");
        if profile.lossless_tied_head {
            command.env("PUTARE_LOSSLESS_TIED_HEAD", "1");
        }
    }
    if profile.fused_norm {
        command.env("PUTARE_FUSED_NORM", "1");
        if profile.decode_rms_triple {
            command.env("PUTARE_DECODE_RMS_TRIPLE", "1");
        }
    }
    if profile.gpu_greedy {
        command.env("PUTARE_GPU_GREEDY", "1");
        if profile.decode_softcap_argmax {
            command.env("PUTARE_DECODE_SOFTCAP_ARGMAX", "1");
        }
        if profile.decode_greedy_mapped {
            command.env("PUTARE_DECODE_GREEDY_MAPPED", "1");
        }
        if profile.decode_greedy_sync_copy {
            command.env("PUTARE_DECODE_GREEDY_SYNC_COPY", "1");
        }
    }
    if profile.hip_stack_args {
        command.env("PUTARE_HIP_STACK_ARGS", "1");
    }
    if profile.fast_prefill {
        command.env("PUTARE_FAST_PREFILL", "1");
    }
    if profile.prefill_attn_tiled {
        command.env("PUTARE_PREFILL_ATTN_TILED", "1");
    }
    if profile.decode_dot2_multi {
        command.env("PUTARE_DECODE_DOT2_MULTI", "1");
        if profile.decode_multi_vec128 {
            command.env("PUTARE_DECODE_MULTI_VEC128", "1");
        }
    }
    if profile.decode_dot2_head {
        command.env("PUTARE_DECODE_DOT2_HEAD", "1");
    }
    if profile.router_topk_parallel {
        command.env("PUTARE_ROUTER_TOPK_PARALLEL", "1");
    }
    if profile.prefill_expert_reuse {
        command.env("PUTARE_PREFILL_EXPERT_REUSE", "1");
    }
    if profile.decode_residual_fused {
        command.env("PUTARE_DECODE_RESIDUAL_FUSED", "1");
    }
    if profile.decode_dense_vec128 {
        command.env("PUTARE_DECODE_DENSE_VEC128", "1");
    }
    if profile.lossless_projections
        && profile.batch_blas
        && profile.decode_dot2_multi
        && profile.decode_multi_vec128
        && profile.decode_dense_vec128
    {
        command.env("PUTARE_LOSSLESS_PROJECTIONS", "1");
        if profile.decode_lossless_row_clean {
            command.env("PUTARE_DECODE_LOSSLESS_ROW_CLEAN", "1");
        }
    }
    if profile.decode_ffn_epilogue {
        command.env("PUTARE_DECODE_FFN_EPILOGUE", "1");
        if profile.decode_ffn_next_rms {
            command.env("PUTARE_DECODE_FFN_NEXT_RMS", "1");
        }
    }
    if profile.decode_expert_bf16_dot2 {
        command.env("PUTARE_DECODE_EXPERT_BF16_DOT2", "1");
        if profile.decode_expert_bf16_dot2_unroll {
            command.env("PUTARE_DECODE_EXPERT_BF16_DOT2_UNROLL", "1");
            if profile.decode_expert_bf16_dot2_unroll6 {
                command.env("PUTARE_DECODE_EXPERT_BF16_DOT2_UNROLL6", "1");
                if profile.decode_expert_bf16_dot2_wave_uniform {
                    command.env("PUTARE_DECODE_EXPERT_BF16_DOT2_WAVE_UNIFORM", "1");
                }
            }
        }
    }
    if profile.decode_attn_value_split {
        command.env("PUTARE_DECODE_ATTN_VALUE_SPLIT", "1");
        if profile.attn3 && profile.decode_attn_value_prefetch8 {
            command.env("PUTARE_DECODE_ATTN_VALUE_PREFETCH8", "1");
        }
    }
    if profile.decode_rms_rope_cache {
        command.env("PUTARE_DECODE_RMS_ROPE_CACHE", "1");
        if profile.decode_qkv_cache_fused {
            command.env("PUTARE_DECODE_QKV_CACHE_FUSED", "1");
        }
    }
    if profile.decode_attn_score_vec128 {
        command.env("PUTARE_DECODE_ATTN_SCORE_VEC128", "1");
        if profile.attn3 && profile.decode_attn_score_gqa2 {
            command.env("PUTARE_DECODE_ATTN_SCORE_GQA2", "1");
        }
    }
    if profile.fused_norm && profile.decode_rms_triple && profile.decode_attn_resid_rms_triple {
        command.env("PUTARE_DECODE_ATTN_RESID_RMS_TRIPLE", "1");
    }
    if let Some(value) = profile.prefill_chunk_tokens {
        if value == "32" || (profile.prefill_expert_reuse && (value == "64" || value == "128")) {
            command.env("PUTARE_PREFILL_CHUNK_TOKENS", value);
        }
    }
    if let Some(path) = profile.token_timing_path {
        command.env("PUTARE_TOKEN_TIMING_PATH", path);
    }
    command
}

impl Worker {
    pub async fn start(executable: &Path, model: &Path) -> Result<Self> {
        if !executable.is_absolute() || !model.is_absolute() {
            bail!("inference worker and model paths must be absolute");
        }
        let mut command = worker_command(executable, model);
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        #[cfg(windows)]
        command.creation_flags(0x0800_0000);
        let mut child = command.spawn().context("inference worker launch failed")?;
        let input = child
            .stdin
            .take()
            .ok_or_else(|| anyhow!("worker input unavailable"))?;
        let output = child
            .stdout
            .take()
            .ok_or_else(|| anyhow!("worker output unavailable"))?;
        let session = tokio::time::timeout(
            std::time::Duration::from_secs(300),
            Session::connect(output, input),
        )
        .await
        .context("inference worker startup timed out")??;
        Ok(Self { child, session })
    }

    pub fn is_running(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }
}

#[cfg(test)]
mod worker_command_tests {
    use super::*;

    #[test]
    fn softcap_argmax_requires_gpu_greedy_and_preserves_options() {
        for parent in [false, true] {
            for enabled in [false, true] {
                let command = worker_command_with_layout(
                    Path::new("C:/app/putare-runtime.exe"),
                    Path::new("C:/model.gguf"),
                    RuntimeProfile {
                        gpu_greedy: parent,
                        decode_softcap_argmax: enabled,
                        decode_greedy_mapped: true,
                        decode_greedy_sync_copy: true,
                        hip_stack_args: true,
                        ..Default::default()
                    },
                );
                let vars: std::collections::HashMap<_, _> = command
                    .as_std()
                    .get_envs()
                    .map(|(k, v)| {
                        (
                            k.to_string_lossy().into_owned(),
                            v.map(|v| v.to_string_lossy().into_owned()),
                        )
                    })
                    .collect();
                assert_eq!(
                    vars.get("PUTARE_DECODE_SOFTCAP_ARGMAX"),
                    Some(&(enabled && parent).then(|| "1".into()))
                );
                assert_eq!(
                    vars.get("PUTARE_DESKTOP_TEST_DECODE_SOFTCAP_ARGMAX"),
                    Some(&None)
                );
                for name in [
                    "PUTARE_DECODE_GREEDY_MAPPED",
                    "PUTARE_DECODE_GREEDY_SYNC_COPY",
                ] {
                    assert_eq!(vars.get(name), Some(&parent.then(|| "1".into())), "{name}");
                }
                assert_eq!(vars.get("PUTARE_HIP_STACK_ARGS"), Some(&Some("1".into())));
            }
        }
    }

    #[test]
    fn greedy_mapped_requires_gpu_greedy_and_preserves_other_options() {
        for parent in [false, true] {
            for enabled in [false, true] {
                let command = worker_command_with_layout(
                    Path::new("C:/app/putare-runtime.exe"),
                    Path::new("C:/model.gguf"),
                    RuntimeProfile {
                        gpu_greedy: parent,
                        decode_greedy_mapped: enabled,
                        decode_greedy_sync_copy: true,
                        hip_stack_args: true,
                        ..Default::default()
                    },
                );
                let vars: std::collections::HashMap<_, _> = command
                    .as_std()
                    .get_envs()
                    .map(|(k, v)| {
                        (
                            k.to_string_lossy().into_owned(),
                            v.map(|v| v.to_string_lossy().into_owned()),
                        )
                    })
                    .collect();
                assert_eq!(
                    vars.get("PUTARE_DECODE_GREEDY_MAPPED"),
                    Some(&(enabled && parent).then(|| "1".into()))
                );
                assert_eq!(
                    vars.get("PUTARE_DESKTOP_TEST_DECODE_GREEDY_MAPPED"),
                    Some(&None)
                );
                assert_eq!(
                    vars.get("PUTARE_DECODE_GREEDY_SYNC_COPY"),
                    Some(&parent.then(|| "1".into()))
                );
                assert_eq!(vars.get("PUTARE_HIP_STACK_ARGS"), Some(&Some("1".into())));
            }
        }
    }

    #[test]
    fn hip_stack_args_is_opt_in_and_preserves_greedy_sync() {
        for enabled in [false, true] {
            let command = worker_command_with_layout(
                Path::new("C:/app/putare-runtime.exe"),
                Path::new("C:/model.gguf"),
                RuntimeProfile {
                    gpu_greedy: true,
                    decode_greedy_sync_copy: true,
                    hip_stack_args: enabled,
                    ..Default::default()
                },
            );
            let vars: std::collections::HashMap<_, _> = command
                .as_std()
                .get_envs()
                .map(|(k, v)| {
                    (
                        k.to_string_lossy().into_owned(),
                        v.map(|v| v.to_string_lossy().into_owned()),
                    )
                })
                .collect();
            assert_eq!(
                vars.get("PUTARE_HIP_STACK_ARGS"),
                Some(&enabled.then(|| "1".into()))
            );
            assert_eq!(vars.get("PUTARE_DESKTOP_TEST_HIP_STACK_ARGS"), Some(&None));
            assert_eq!(
                vars.get("PUTARE_DECODE_GREEDY_SYNC_COPY"),
                Some(&Some("1".into()))
            );
        }
    }

    #[test]
    fn greedy_sync_copy_requires_gpu_greedy_and_preserves_next_rms() {
        for parent in [false, true] {
            for enabled in [false, true] {
                let command = worker_command_with_layout(
                    Path::new("C:/app/putare-runtime.exe"),
                    Path::new("C:/model.gguf"),
                    RuntimeProfile {
                        gpu_greedy: parent,
                        decode_greedy_sync_copy: enabled,
                        decode_ffn_epilogue: true,
                        decode_ffn_next_rms: true,
                        ..Default::default()
                    },
                );
                let vars: std::collections::HashMap<_, _> = command
                    .as_std()
                    .get_envs()
                    .map(|(k, v)| {
                        (
                            k.to_string_lossy().into_owned(),
                            v.map(|v| v.to_string_lossy().into_owned()),
                        )
                    })
                    .collect();
                assert_eq!(
                    vars.get("PUTARE_DECODE_GREEDY_SYNC_COPY"),
                    Some(&(enabled && parent).then(|| "1".into()))
                );
                assert_eq!(
                    vars.get("PUTARE_DESKTOP_TEST_DECODE_GREEDY_SYNC_COPY"),
                    Some(&None)
                );
                assert_eq!(
                    vars.get("PUTARE_DECODE_FFN_NEXT_RMS"),
                    Some(&Some("1".into()))
                );
            }
        }
    }

    #[test]
    fn ffn_next_rms_requires_epilogue_and_preserves_qkv() {
        for parent in [false, true] {
            for enabled in [false, true] {
                let command = worker_command_with_layout(
                    Path::new("C:/app/putare-runtime.exe"),
                    Path::new("C:/model.gguf"),
                    RuntimeProfile {
                        decode_ffn_epilogue: parent,
                        decode_ffn_next_rms: enabled,
                        decode_rms_rope_cache: true,
                        decode_qkv_cache_fused: true,
                        ..Default::default()
                    },
                );
                let vars: std::collections::HashMap<_, _> = command
                    .as_std()
                    .get_envs()
                    .map(|(k, v)| {
                        (
                            k.to_string_lossy().into_owned(),
                            v.map(|v| v.to_string_lossy().into_owned()),
                        )
                    })
                    .collect();
                assert_eq!(
                    vars.get("PUTARE_DECODE_FFN_NEXT_RMS"),
                    Some(&(enabled && parent).then(|| "1".into()))
                );
                assert_eq!(
                    vars.get("PUTARE_DESKTOP_TEST_DECODE_FFN_NEXT_RMS"),
                    Some(&None)
                );
                assert_eq!(
                    vars.get("PUTARE_DECODE_QKV_CACHE_FUSED"),
                    Some(&Some("1".into()))
                );
            }
        }
    }

    #[test]
    fn qkv_cache_fusion_requires_cached_rope_and_preserves_ffn() {
        for rope in [false, true] {
            for enabled in [false, true] {
                let command = worker_command_with_layout(
                    Path::new("C:/app/putare-runtime.exe"),
                    Path::new("C:/model.gguf"),
                    RuntimeProfile {
                        decode_rms_rope_cache: rope,
                        decode_qkv_cache_fused: enabled,
                        decode_ffn_epilogue: true,
                        ..Default::default()
                    },
                );
                let vars: std::collections::HashMap<_, _> = command
                    .as_std()
                    .get_envs()
                    .map(|(k, v)| {
                        (
                            k.to_string_lossy().into_owned(),
                            v.map(|v| v.to_string_lossy().into_owned()),
                        )
                    })
                    .collect();
                assert_eq!(
                    vars.get("PUTARE_DECODE_QKV_CACHE_FUSED"),
                    Some(&(enabled && rope).then(|| "1".into()))
                );
                assert_eq!(
                    vars.get("PUTARE_DESKTOP_TEST_DECODE_QKV_CACHE_FUSED"),
                    Some(&None)
                );
                assert_eq!(
                    vars.get("PUTARE_DECODE_FFN_EPILOGUE"),
                    Some(&Some("1".into()))
                );
            }
        }
    }

    #[test]
    fn row_clean_requires_effective_lossless_projections() {
        for bits in 0..64 {
            let batch = bits & 1 != 0;
            let multi = bits & 2 != 0;
            let vec = bits & 4 != 0;
            let dense = bits & 8 != 0;
            let lossless = bits & 16 != 0;
            let enabled = bits & 32 != 0;
            let command = worker_command_with_layout(
                Path::new("C:/app/putare-runtime.exe"),
                Path::new("C:/model.gguf"),
                RuntimeProfile {
                    batch_blas: batch,
                    decode_dot2_multi: multi,
                    decode_multi_vec128: vec,
                    decode_dense_vec128: dense,
                    lossless_projections: lossless,
                    decode_lossless_row_clean: enabled,
                    decode_ffn_epilogue: true,
                    ..Default::default()
                },
            );
            let vars: std::collections::HashMap<_, _> = command
                .as_std()
                .get_envs()
                .map(|(k, v)| {
                    (
                        k.to_string_lossy().into_owned(),
                        v.map(|v| v.to_string_lossy().into_owned()),
                    )
                })
                .collect();
            assert_eq!(
                vars.get("PUTARE_DECODE_LOSSLESS_ROW_CLEAN"),
                Some(&(enabled && lossless && batch && multi && vec && dense).then(|| "1".into()))
            );
            assert_eq!(
                vars.get("PUTARE_DESKTOP_TEST_DECODE_LOSSLESS_ROW_CLEAN"),
                Some(&None)
            );
            assert_eq!(
                vars.get("PUTARE_DECODE_FFN_EPILOGUE"),
                Some(&Some("1".into()))
            );
        }
    }

    #[test]
    fn ffn_epilogue_is_opt_in_and_preserves_lossless_projections() {
        for enabled in [false, true] {
            let command = worker_command_with_layout(
                Path::new("C:/app/putare-runtime.exe"),
                Path::new("C:/model.gguf"),
                RuntimeProfile {
                    batch_blas: true,
                    decode_dot2_multi: true,
                    decode_multi_vec128: true,
                    decode_dense_vec128: true,
                    lossless_projections: true,
                    decode_ffn_epilogue: enabled,
                    ..Default::default()
                },
            );
            let vars: std::collections::HashMap<_, _> = command
                .as_std()
                .get_envs()
                .map(|(k, v)| {
                    (
                        k.to_string_lossy().into_owned(),
                        v.map(|v| v.to_string_lossy().into_owned()),
                    )
                })
                .collect();
            assert_eq!(
                vars.get("PUTARE_DECODE_FFN_EPILOGUE"),
                Some(&enabled.then(|| "1".into()))
            );
            assert_eq!(
                vars.get("PUTARE_DESKTOP_TEST_DECODE_FFN_EPILOGUE"),
                Some(&None)
            );
            assert_eq!(
                vars.get("PUTARE_LOSSLESS_PROJECTIONS"),
                Some(&Some("1".into()))
            );
        }
    }

    #[test]
    fn lossless_projections_requires_all_four_parents() {
        for bits in 0..32 {
            let batch = bits & 1 != 0;
            let multi = bits & 2 != 0;
            let vec = bits & 4 != 0;
            let dense = bits & 8 != 0;
            let enabled = bits & 16 != 0;
            let command = worker_command_with_layout(
                Path::new("C:/app/putare-runtime.exe"),
                Path::new("C:/model.gguf"),
                RuntimeProfile {
                    batch_blas: batch,
                    decode_dot2_multi: multi,
                    decode_multi_vec128: vec,
                    decode_dense_vec128: dense,
                    lossless_projections: enabled,
                    ..Default::default()
                },
            );
            let vars: std::collections::HashMap<_, _> = command
                .as_std()
                .get_envs()
                .map(|(k, v)| {
                    (
                        k.to_string_lossy().into_owned(),
                        v.map(|v| v.to_string_lossy().into_owned()),
                    )
                })
                .collect();
            assert_eq!(
                vars.get("PUTARE_LOSSLESS_PROJECTIONS"),
                Some(&(enabled && batch && multi && vec && dense).then(|| "1".into()))
            );
            assert_eq!(
                vars.get("PUTARE_DESKTOP_TEST_LOSSLESS_PROJECTIONS"),
                Some(&None)
            );
        }
    }

    #[test]
    fn lossless_tied_head_requires_head_dot2_without_decode_dot2_head() {
        for head in [false, true] {
            for decode_head in [false, true] {
                for enabled in [false, true] {
                    let command = worker_command_with_layout(
                        Path::new("C:/app/putare-runtime.exe"),
                        Path::new("C:/model.gguf"),
                        RuntimeProfile {
                            head_dot2: head,
                            decode_dot2_head: decode_head,
                            lossless_tied_head: enabled,
                            fast_prefill: true,
                            ..Default::default()
                        },
                    );
                    let vars: std::collections::HashMap<_, _> = command
                        .as_std()
                        .get_envs()
                        .map(|(k, v)| {
                            (
                                k.to_string_lossy().into_owned(),
                                v.map(|v| v.to_string_lossy().into_owned()),
                            )
                        })
                        .collect();
                    assert_eq!(
                        vars.get("PUTARE_LOSSLESS_TIED_HEAD"),
                        Some(&(enabled && head && !decode_head).then(|| "1".into()))
                    );
                    assert_eq!(
                        vars.get("PUTARE_DESKTOP_TEST_LOSSLESS_TIED_HEAD"),
                        Some(&None)
                    );
                    assert_eq!(vars.get("PUTARE_FAST_PREFILL"), Some(&Some("1".into())));
                }
            }
        }
    }

    #[test]
    fn expert_wave_uniform_requires_all_three_parent_options() {
        for parent in [false, true] {
            for unroll in [false, true] {
                for unroll6 in [false, true] {
                    for enabled in [false, true] {
                        let command = worker_command_with_layout(
                            Path::new("C:/app/putare-runtime.exe"),
                            Path::new("C:/model.gguf"),
                            RuntimeProfile {
                                decode_expert_bf16_dot2: parent,
                                decode_expert_bf16_dot2_unroll: unroll,
                                decode_expert_bf16_dot2_unroll6: unroll6,
                                decode_expert_bf16_dot2_wave_uniform: enabled,
                                fast_prefill: true,
                                ..Default::default()
                            },
                        );
                        let vars: std::collections::HashMap<_, _> = command
                            .as_std()
                            .get_envs()
                            .map(|(k, v)| {
                                (
                                    k.to_string_lossy().into_owned(),
                                    v.map(|v| v.to_string_lossy().into_owned()),
                                )
                            })
                            .collect();
                        assert_eq!(
                            vars.get("PUTARE_DECODE_EXPERT_BF16_DOT2_WAVE_UNIFORM"),
                            Some(&(enabled && parent && unroll && unroll6).then(|| "1".into()))
                        );
                        assert_eq!(
                            vars.get("PUTARE_DESKTOP_TEST_DECODE_EXPERT_BF16_DOT2_WAVE_UNIFORM"),
                            Some(&None)
                        );
                        assert_eq!(vars.get("PUTARE_FAST_PREFILL"), Some(&Some("1".into())));
                    }
                }
            }
        }
    }

    #[test]
    fn expert_unroll6_requires_both_parent_options() {
        for parent in [false, true] {
            for unroll in [false, true] {
                for enabled in [false, true] {
                    let command = worker_command_with_layout(
                        Path::new("C:/app/putare-runtime.exe"),
                        Path::new("C:/model.gguf"),
                        RuntimeProfile {
                            decode_expert_bf16_dot2: parent,
                            decode_expert_bf16_dot2_unroll: unroll,
                            decode_expert_bf16_dot2_unroll6: enabled,
                            fast_prefill: true,
                            ..Default::default()
                        },
                    );
                    let vars: std::collections::HashMap<_, _> = command
                        .as_std()
                        .get_envs()
                        .map(|(k, v)| {
                            (
                                k.to_string_lossy().into_owned(),
                                v.map(|v| v.to_string_lossy().into_owned()),
                            )
                        })
                        .collect();
                    assert_eq!(
                        vars.get("PUTARE_DECODE_EXPERT_BF16_DOT2_UNROLL6"),
                        Some(&(enabled && parent && unroll).then(|| "1".into()))
                    );
                    assert_eq!(
                        vars.get("PUTARE_DESKTOP_TEST_DECODE_EXPERT_BF16_DOT2_UNROLL6"),
                        Some(&None)
                    );
                    assert_eq!(
                        vars.get("PUTARE_DECODE_EXPERT_BF16_DOT2_UNROLL"),
                        Some(&(parent && unroll).then(|| "1".into()))
                    );
                    assert_eq!(vars.get("PUTARE_FAST_PREFILL"), Some(&Some("1".into())));
                }
            }
        }
    }

    #[test]
    fn paired_attention_selectors_require_their_parents() {
        for parent in [false, true] {
            for enabled in [false, true] {
                let command = worker_command_with_layout(
                    Path::new("C:/app/putare-runtime.exe"),
                    Path::new("C:/model.gguf"),
                    RuntimeProfile {
                        attn3: parent,
                        decode_attn_score_vec128: parent,
                        fused_norm: parent,
                        decode_rms_triple: parent,
                        decode_attn_score_gqa2: enabled,
                        decode_attn_resid_rms_triple: enabled,
                        ..Default::default()
                    },
                );
                let vars: std::collections::HashMap<_, _> = command
                    .as_std()
                    .get_envs()
                    .map(|(k, v)| {
                        (
                            k.to_string_lossy().into_owned(),
                            v.map(|v| v.to_string_lossy().into_owned()),
                        )
                    })
                    .collect();
                for name in [
                    "PUTARE_DECODE_ATTN_SCORE_GQA2",
                    "PUTARE_DECODE_ATTN_RESID_RMS_TRIPLE",
                ] {
                    assert_eq!(
                        vars.get(name),
                        Some(&(enabled && parent).then(|| "1".into())),
                        "{name}"
                    );
                }
                for name in [
                    "PUTARE_DESKTOP_TEST_DECODE_ATTN_SCORE_GQA2",
                    "PUTARE_DESKTOP_TEST_DECODE_ATTN_RESID_RMS_TRIPLE",
                ] {
                    assert_eq!(vars.get(name), Some(&None), "{name}");
                }
            }
        }
        for (attn3, score, fused, triple) in [
            (false, true, true, true),
            (true, false, true, true),
            (true, true, false, true),
            (true, true, true, false),
        ] {
            let command = worker_command_with_layout(
                Path::new("C:/app/putare-runtime.exe"),
                Path::new("C:/model.gguf"),
                RuntimeProfile {
                    attn3,
                    decode_attn_score_vec128: score,
                    fused_norm: fused,
                    decode_rms_triple: triple,
                    decode_attn_score_gqa2: true,
                    decode_attn_resid_rms_triple: true,
                    ..Default::default()
                },
            );
            let vars: std::collections::HashMap<_, _> = command
                .as_std()
                .get_envs()
                .map(|(k, v)| {
                    (
                        k.to_string_lossy().into_owned(),
                        v.map(|v| v.to_string_lossy().into_owned()),
                    )
                })
                .collect();
            assert_eq!(
                vars.get("PUTARE_DECODE_ATTN_SCORE_GQA2"),
                Some(&(attn3 && score).then(|| "1".into()))
            );
            assert_eq!(
                vars.get("PUTARE_DECODE_ATTN_RESID_RMS_TRIPLE"),
                Some(&(fused && triple).then(|| "1".into()))
            );
        }
    }

    #[test]
    fn attention_prefetch8_requires_attention_and_value_split() {
        for attn3 in [false, true] {
            for split in [false, true] {
                for enabled in [false, true] {
                    let command = worker_command_with_layout(
                        Path::new("C:/app/putare-runtime.exe"),
                        Path::new("C:/model.gguf"),
                        RuntimeProfile {
                            attn3,
                            decode_attn_value_split: split,
                            decode_attn_value_prefetch8: enabled,
                            decode_attn_probs_cache: true,
                            fast_prefill: true,
                            ..Default::default()
                        },
                    );
                    let vars: std::collections::HashMap<_, _> = command
                        .as_std()
                        .get_envs()
                        .map(|(k, v)| {
                            (
                                k.to_string_lossy().into_owned(),
                                v.map(|v| v.to_string_lossy().into_owned()),
                            )
                        })
                        .collect();
                    assert_eq!(
                        vars.get("PUTARE_DECODE_ATTN_VALUE_PREFETCH8"),
                        Some(&(enabled && attn3 && split).then(|| "1".into()))
                    );
                    assert_eq!(
                        vars.get("PUTARE_DESKTOP_TEST_DECODE_ATTN_VALUE_PREFETCH8"),
                        Some(&None)
                    );
                    assert_eq!(
                        vars.get("PUTARE_DECODE_ATTN_PROBS_CACHE"),
                        Some(&attn3.then(|| "1".into()))
                    );
                }
            }
        }
    }

    #[test]
    fn attention_probs_cache_requires_attn3_and_preserves_profile() {
        for attn3 in [false, true] {
            for enabled in [false, true] {
                let command = worker_command_with_layout(
                    Path::new("C:/app/putare-runtime.exe"),
                    Path::new("C:/model.gguf"),
                    RuntimeProfile {
                        attn3,
                        decode_attn_probs_cache: enabled,
                        fast_prefill: true,
                        gpu_greedy: true,
                        ..Default::default()
                    },
                );
                let vars: std::collections::HashMap<_, _> = command
                    .as_std()
                    .get_envs()
                    .map(|(k, v)| {
                        (
                            k.to_string_lossy().into_owned(),
                            v.map(|v| v.to_string_lossy().into_owned()),
                        )
                    })
                    .collect();
                assert_eq!(
                    vars.get("PUTARE_DECODE_ATTN_PROBS_CACHE"),
                    Some(&(enabled && attn3).then(|| "1".into()))
                );
                assert_eq!(
                    vars.get("PUTARE_DESKTOP_TEST_DECODE_ATTN_PROBS_CACHE"),
                    Some(&None)
                );
                assert_eq!(vars.get("PUTARE_ATTN3"), Some(&attn3.then(|| "1".into())));
                for name in ["PUTARE_FAST_PREFILL", "PUTARE_GPU_GREEDY"] {
                    assert_eq!(vars.get(name), Some(&Some("1".into())), "{name}");
                }
            }
        }
    }

    #[test]
    fn rms_triple_requires_fused_norm_and_preserves_profile() {
        for fused in [false, true] {
            for enabled in [false, true] {
                let command = worker_command_with_layout(
                    Path::new("C:/app/putare-runtime.exe"),
                    Path::new("C:/model.gguf"),
                    RuntimeProfile {
                        fused_norm: fused,
                        decode_rms_triple: enabled,
                        fast_prefill: true,
                        gpu_greedy: true,
                        ..Default::default()
                    },
                );
                let vars: std::collections::HashMap<_, _> = command
                    .as_std()
                    .get_envs()
                    .map(|(k, v)| {
                        (
                            k.to_string_lossy().into_owned(),
                            v.map(|v| v.to_string_lossy().into_owned()),
                        )
                    })
                    .collect();
                assert_eq!(
                    vars.get("PUTARE_DECODE_RMS_TRIPLE"),
                    Some(&(enabled && fused).then(|| "1".into()))
                );
                assert_eq!(
                    vars.get("PUTARE_DESKTOP_TEST_DECODE_RMS_TRIPLE"),
                    Some(&None)
                );
                assert_eq!(
                    vars.get("PUTARE_FUSED_NORM"),
                    Some(&fused.then(|| "1".into()))
                );
                for name in ["PUTARE_FAST_PREFILL", "PUTARE_GPU_GREEDY"] {
                    assert_eq!(vars.get(name), Some(&Some("1".into())), "{name}");
                }
            }
        }
    }

    #[test]
    fn expert_unroll_requires_parent_and_preserves_profile() {
        for parent in [false, true] {
            for enabled in [false, true] {
                let command = worker_command_with_layout(
                    Path::new("C:/app/putare-runtime.exe"),
                    Path::new("C:/model.gguf"),
                    RuntimeProfile {
                        decode_expert_bf16_dot2: parent,
                        decode_expert_bf16_dot2_unroll: enabled,
                        fast_prefill: true,
                        gpu_greedy: true,
                        ..Default::default()
                    },
                );
                let vars: std::collections::HashMap<_, _> = command
                    .as_std()
                    .get_envs()
                    .map(|(k, v)| {
                        (
                            k.to_string_lossy().into_owned(),
                            v.map(|v| v.to_string_lossy().into_owned()),
                        )
                    })
                    .collect();
                assert_eq!(
                    vars.get("PUTARE_DECODE_EXPERT_BF16_DOT2_UNROLL"),
                    Some(&(enabled && parent).then(|| "1".into()))
                );
                assert_eq!(
                    vars.get("PUTARE_DESKTOP_TEST_DECODE_EXPERT_BF16_DOT2_UNROLL"),
                    Some(&None)
                );
                assert_eq!(
                    vars.get("PUTARE_DECODE_EXPERT_BF16_DOT2"),
                    Some(&parent.then(|| "1".into()))
                );
                for name in ["PUTARE_FAST_PREFILL", "PUTARE_GPU_GREEDY"] {
                    assert_eq!(vars.get(name), Some(&Some("1".into())), "{name}");
                }
            }
        }
    }

    #[test]
    fn attention_score_vec128_is_opt_in_and_preserves_attention_profile() {
        for enabled in [false, true] {
            let command = worker_command_with_layout(
                Path::new("C:/app/putare-runtime.exe"),
                Path::new("C:/model.gguf"),
                RuntimeProfile {
                    attn3: true,
                    attn3_prefetch: true,
                    fast_prefill: true,
                    decode_rms_rope_cache: true,
                    decode_attn_score_vec128: enabled,
                    ..Default::default()
                },
            );
            let vars: std::collections::HashMap<_, _> = command
                .as_std()
                .get_envs()
                .map(|(k, v)| {
                    (
                        k.to_string_lossy().into_owned(),
                        v.map(|v| v.to_string_lossy().into_owned()),
                    )
                })
                .collect();
            assert_eq!(
                vars.get("PUTARE_DECODE_ATTN_SCORE_VEC128"),
                Some(&enabled.then(|| "1".into()))
            );
            assert_eq!(
                vars.get("PUTARE_DESKTOP_TEST_DECODE_ATTN_SCORE_VEC128"),
                Some(&None)
            );
            for name in [
                "PUTARE_ATTN3",
                "PUTARE_ATTN3_PREFETCH",
                "PUTARE_FAST_PREFILL",
                "PUTARE_DECODE_RMS_ROPE_CACHE",
            ] {
                assert_eq!(vars.get(name), Some(&Some("1".into())), "{name}");
            }
        }
    }

    #[test]
    fn decode_rms_rope_cache_is_opt_in_and_preserves_profile() {
        for enabled in [false, true] {
            let command = worker_command_with_layout(
                Path::new("C:/app/putare-runtime.exe"),
                Path::new("C:/model.gguf"),
                RuntimeProfile {
                    fast_prefill: true,
                    gpu_greedy: true,
                    fused_norm: true,
                    decode_dot2_multi: true,
                    decode_multi_vec128: true,
                    decode_rms_rope_cache: enabled,
                    ..Default::default()
                },
            );
            let vars: std::collections::HashMap<_, _> = command
                .as_std()
                .get_envs()
                .map(|(k, v)| {
                    (
                        k.to_string_lossy().into_owned(),
                        v.map(|v| v.to_string_lossy().into_owned()),
                    )
                })
                .collect();
            assert_eq!(
                vars.get("PUTARE_DECODE_RMS_ROPE_CACHE"),
                Some(&enabled.then(|| "1".into()))
            );
            assert_eq!(
                vars.get("PUTARE_DESKTOP_TEST_DECODE_RMS_ROPE_CACHE"),
                Some(&None)
            );
            for name in [
                "PUTARE_FAST_PREFILL",
                "PUTARE_GPU_GREEDY",
                "PUTARE_FUSED_NORM",
                "PUTARE_DECODE_DOT2_MULTI",
                "PUTARE_DECODE_MULTI_VEC128",
            ] {
                assert_eq!(vars.get(name), Some(&Some("1".into())), "{name}");
            }
        }
    }

    #[test]
    fn multi_vec128_requires_merged_dot2_and_preserves_existing_options() {
        for merged in [false, true] {
            for enabled in [false, true] {
                let command = worker_command_with_layout(
                    Path::new("C:/app/putare-runtime.exe"),
                    Path::new("C:/model.gguf"),
                    RuntimeProfile {
                        decode_dot2_multi: merged,
                        decode_multi_vec128: enabled,
                        dense_dot2: true,
                        decode_residual_fused: true,
                        ..Default::default()
                    },
                );
                let vars: std::collections::HashMap<_, _> = command
                    .as_std()
                    .get_envs()
                    .map(|(k, v)| {
                        (
                            k.to_string_lossy().into_owned(),
                            v.map(|v| v.to_string_lossy().into_owned()),
                        )
                    })
                    .collect();
                assert_eq!(
                    vars.get("PUTARE_DECODE_MULTI_VEC128"),
                    Some(&(enabled && merged).then(|| "1".into()))
                );
                assert_eq!(
                    vars.get("PUTARE_DESKTOP_TEST_DECODE_MULTI_VEC128"),
                    Some(&None)
                );
                assert_eq!(
                    vars.get("PUTARE_DECODE_DOT2_MULTI"),
                    Some(&merged.then(|| "1".into()))
                );
                for name in ["PUTARE_DENSE_DOT2", "PUTARE_DECODE_RESIDUAL_FUSED"] {
                    assert_eq!(vars.get(name), Some(&Some("1".into())), "{name}");
                }
            }
        }
    }

    #[test]
    fn attention_value_split_is_opt_in_and_preserves_existing_profile() {
        for enabled in [false, true] {
            let command = worker_command_with_layout(
                Path::new("C:/app/putare-runtime.exe"),
                Path::new("C:/model.gguf"),
                RuntimeProfile {
                    attn3: true,
                    attn3_prefetch: true,
                    fast_prefill: true,
                    decode_dense_vec128: true,
                    decode_expert_bf16_dot2: true,
                    decode_attn_value_split: enabled,
                    ..Default::default()
                },
            );
            let vars: std::collections::HashMap<_, _> = command
                .as_std()
                .get_envs()
                .map(|(k, v)| {
                    (
                        k.to_string_lossy().into_owned(),
                        v.map(|v| v.to_string_lossy().into_owned()),
                    )
                })
                .collect();
            assert_eq!(
                vars.get("PUTARE_DECODE_ATTN_VALUE_SPLIT"),
                Some(&enabled.then(|| "1".into()))
            );
            assert_eq!(
                vars.get("PUTARE_DESKTOP_TEST_DECODE_ATTN_VALUE_SPLIT"),
                Some(&None)
            );
            for name in [
                "PUTARE_ATTN3",
                "PUTARE_ATTN3_PREFETCH",
                "PUTARE_FAST_PREFILL",
                "PUTARE_DECODE_DENSE_VEC128",
                "PUTARE_DECODE_EXPERT_BF16_DOT2",
            ] {
                assert_eq!(vars.get(name), Some(&Some("1".into())), "{name}");
            }
        }
    }

    #[test]
    fn expert_bf16_dot2_is_explicit_and_preserves_vec128() {
        for enabled in [false, true] {
            let command = worker_command_with_layout(
                Path::new("C:/app/putare-runtime.exe"),
                Path::new("C:/model.gguf"),
                RuntimeProfile {
                    fast_prefill: true,
                    gpu_greedy: true,
                    fused_norm: true,
                    decode_dense_vec128: true,
                    decode_expert_bf16_dot2: enabled,
                    ..Default::default()
                },
            );
            let vars: std::collections::HashMap<_, _> = command
                .as_std()
                .get_envs()
                .map(|(k, v)| {
                    (
                        k.to_string_lossy().into_owned(),
                        v.map(|v| v.to_string_lossy().into_owned()),
                    )
                })
                .collect();
            assert_eq!(
                vars.get("PUTARE_DECODE_EXPERT_BF16_DOT2"),
                Some(&enabled.then(|| "1".into()))
            );
            assert_eq!(
                vars.get("PUTARE_DESKTOP_TEST_DECODE_EXPERT_BF16_DOT2"),
                Some(&None)
            );
            for name in [
                "PUTARE_FAST_PREFILL",
                "PUTARE_GPU_GREEDY",
                "PUTARE_FUSED_NORM",
                "PUTARE_DECODE_DENSE_VEC128",
            ] {
                assert_eq!(vars.get(name), Some(&Some("1".into())), "{name}");
            }
        }
    }

    #[test]
    fn decode_dense_vec128_is_scoped_and_preserves_existing_options() {
        for enabled in [false, true] {
            let command = worker_command_with_layout(
                Path::new("C:/app/putare-runtime.exe"),
                Path::new("C:/model.gguf"),
                RuntimeProfile {
                    prefill_expert_reuse: true,
                    prefill_chunk_tokens: Some("128".into()),
                    decode_residual_fused: true,
                    decode_dense_vec128: enabled,
                    ..Default::default()
                },
            );
            let vars: std::collections::HashMap<_, _> = command
                .as_std()
                .get_envs()
                .map(|(k, v)| {
                    (
                        k.to_string_lossy().into_owned(),
                        v.map(|v| v.to_string_lossy().into_owned()),
                    )
                })
                .collect();
            assert_eq!(
                vars.get("PUTARE_DECODE_DENSE_VEC128"),
                Some(&enabled.then(|| "1".into()))
            );
            assert_eq!(
                vars.get("PUTARE_DESKTOP_TEST_DECODE_DENSE_VEC128"),
                Some(&None)
            );
            assert_eq!(
                vars.get("PUTARE_DECODE_RESIDUAL_FUSED"),
                Some(&Some("1".into()))
            );
            assert_eq!(
                vars.get("PUTARE_PREFILL_CHUNK_TOKENS"),
                Some(&Some("128".into()))
            );
        }
    }

    #[test]
    fn decode_residual_fusion_is_opt_in_and_preserves_defaults() {
        for enabled in [false, true] {
            let command = worker_command_with_layout(
                Path::new("C:/app/putare-runtime.exe"),
                Path::new("C:/model.gguf"),
                RuntimeProfile {
                    fast_prefill: true,
                    gpu_greedy: true,
                    fused_norm: true,
                    decode_residual_fused: enabled,
                    ..Default::default()
                },
            );
            let vars: std::collections::HashMap<_, _> = command
                .as_std()
                .get_envs()
                .map(|(k, v)| {
                    (
                        k.to_string_lossy().into_owned(),
                        v.map(|v| v.to_string_lossy().into_owned()),
                    )
                })
                .collect();
            assert_eq!(
                vars.get("PUTARE_DECODE_RESIDUAL_FUSED"),
                Some(&enabled.then(|| "1".into()))
            );
            assert_eq!(
                vars.get("PUTARE_DESKTOP_TEST_DECODE_RESIDUAL_FUSED"),
                Some(&None)
            );
            for name in [
                "PUTARE_FAST_PREFILL",
                "PUTARE_GPU_GREEDY",
                "PUTARE_FUSED_NORM",
            ] {
                assert_eq!(vars.get(name), Some(&Some("1".into())), "{name}");
            }
        }
    }

    #[test]
    fn prefill_chunk_values_are_scoped_and_larger_values_require_reuse() {
        for reuse in [false, true] {
            for value in [
                None,
                Some("32"),
                Some("64"),
                Some("128"),
                Some("256"),
                Some(""),
            ] {
                let command = worker_command_with_layout(
                    Path::new("C:/app/putare-runtime.exe"),
                    Path::new("C:/model.gguf"),
                    RuntimeProfile {
                        prefill_expert_reuse: reuse,
                        prefill_chunk_tokens: value.map(Into::into),
                        ..Default::default()
                    },
                );
                let vars: std::collections::HashMap<_, _> = command
                    .as_std()
                    .get_envs()
                    .map(|(k, v)| {
                        (
                            k.to_string_lossy().into_owned(),
                            v.map(|v| v.to_string_lossy().into_owned()),
                        )
                    })
                    .collect();
                let expected = value
                    .filter(|v| *v == "32" || (reuse && (*v == "64" || *v == "128")))
                    .map(str::to_owned);
                assert_eq!(
                    vars.get("PUTARE_PREFILL_CHUNK_TOKENS"),
                    Some(&expected),
                    "reuse={reuse}, value={value:?}"
                );
                assert_eq!(
                    vars.get("PUTARE_DESKTOP_TEST_PREFILL_CHUNK_TOKENS"),
                    Some(&None)
                );
            }
        }
    }

    #[test]
    fn prefill_expert_reuse_is_explicit_and_keeps_fast_batch_defaults() {
        for enabled in [false, true] {
            let command = worker_command_with_layout(
                Path::new("C:/app/putare-runtime.exe"),
                Path::new("C:/model.gguf"),
                RuntimeProfile {
                    fast_prefill: true,
                    batch_blas: true,
                    prefill_expert_reuse: enabled,
                    ..Default::default()
                },
            );
            let vars: std::collections::HashMap<_, _> = command
                .as_std()
                .get_envs()
                .map(|(k, v)| {
                    (
                        k.to_string_lossy().into_owned(),
                        v.map(|v| v.to_string_lossy().into_owned()),
                    )
                })
                .collect();
            assert_eq!(
                vars.get("PUTARE_PREFILL_EXPERT_REUSE"),
                Some(&enabled.then(|| "1".into()))
            );
            assert_eq!(
                vars.get("PUTARE_DESKTOP_TEST_PREFILL_EXPERT_REUSE"),
                Some(&None)
            );
            for name in [
                "PUTARE_FAST_PREFILL",
                "PUTARE_BATCH_PREFILL",
                "PUTARE_BATCH_BLAS",
            ] {
                assert_eq!(vars.get(name), Some(&Some("1".into())), "{name}");
            }
        }
    }

    #[test]
    fn router_parallel_is_explicit_and_preserves_defaults() {
        for enabled in [false, true] {
            let command = worker_command_with_layout(
                Path::new("C:/app/putare-runtime.exe"),
                Path::new("C:/model.gguf"),
                RuntimeProfile {
                    memory_layout: true,
                    batch_blas: true,
                    attn3: true,
                    attn3_prefetch: true,
                    fast_prefill: true,
                    gpu_greedy: true,
                    fused_norm: true,
                    router_topk_parallel: enabled,
                    ..Default::default()
                },
            );
            let vars: std::collections::HashMap<_, _> = command
                .as_std()
                .get_envs()
                .map(|(k, v)| {
                    (
                        k.to_string_lossy().into_owned(),
                        v.map(|v| v.to_string_lossy().into_owned()),
                    )
                })
                .collect();
            assert_eq!(
                vars.get("PUTARE_ROUTER_TOPK_PARALLEL"),
                Some(&enabled.then(|| "1".into()))
            );
            assert_eq!(
                vars.get("PUTARE_DESKTOP_TEST_ROUTER_TOPK_PARALLEL"),
                Some(&None)
            );
            for name in [
                "PUTARE_FAST_PREFILL",
                "PUTARE_GPU_GREEDY",
                "PUTARE_FUSED_NORM",
            ] {
                assert_eq!(vars.get(name), Some(&Some("1".into())), "{name}");
            }
        }
    }

    #[test]
    fn decode_options_override_only_their_old_equivalents_and_timing_is_scoped() {
        for enabled in [false, true] {
            let command = worker_command_with_layout(
                Path::new("C:/app/putare-runtime.exe"),
                Path::new("C:/model.gguf"),
                RuntimeProfile {
                    multi_dense: true,
                    head_dot2: true,
                    dense_dot2: true,
                    decode_dot2_multi: enabled,
                    decode_dot2_head: enabled,
                    token_timing_path: enabled.then(|| "C:/test/timing.jsonl".into()),
                    ..Default::default()
                },
            );
            let vars: std::collections::HashMap<_, _> = command
                .as_std()
                .get_envs()
                .map(|(k, v)| {
                    (
                        k.to_string_lossy().into_owned(),
                        v.map(|v| v.to_string_lossy().into_owned()),
                    )
                })
                .collect();
            for name in ["PUTARE_DECODE_DOT2_MULTI", "PUTARE_DECODE_DOT2_HEAD"] {
                assert_eq!(vars.get(name), Some(&enabled.then(|| "1".into())), "{name}");
            }
            assert_eq!(vars.get("PUTARE_DENSE_DOT2"), Some(&Some("1".into())));
            assert_eq!(vars.get("PUTARE_MULTI_DENSE"), Some(&None));
            assert_eq!(
                vars.get("PUTARE_HEAD_DOT2"),
                Some(&(!enabled).then(|| "1".into()))
            );
            assert_eq!(
                vars.get("PUTARE_TOKEN_TIMING_PATH"),
                Some(&enabled.then(|| "C:/test/timing.jsonl".into()))
            );
            for name in [
                "PUTARE_DESKTOP_TEST_DECODE_DOT2_MULTI",
                "PUTARE_DESKTOP_TEST_DECODE_DOT2_HEAD",
                "PUTARE_DESKTOP_TEST_TOKEN_TIMING_PATH",
            ] {
                assert_eq!(vars.get(name), Some(&None), "{name}");
            }
        }
        let command = worker_command_with_layout(
            Path::new("C:/app/putare-runtime.exe"),
            Path::new("C:/model.gguf"),
            RuntimeProfile {
                multi_dense: true,
                decode_dot2_multi: true,
                ..Default::default()
            },
        );
        let vars: std::collections::HashMap<_, _> = command
            .as_std()
            .get_envs()
            .map(|(k, v)| {
                (
                    k.to_string_lossy().into_owned(),
                    v.map(|v| v.to_string_lossy().into_owned()),
                )
            })
            .collect();
        assert_eq!(vars.get("PUTARE_MULTI_DENSE"), Some(&None));
    }

    #[test]
    fn tiled_prefill_attention_is_opt_in_and_does_not_change_defaults() {
        for enabled in [false, true] {
            let command = worker_command_with_layout(
                Path::new("C:/app/putare-runtime.exe"),
                Path::new("C:/model.gguf"),
                RuntimeProfile {
                    memory_layout: true,
                    batch_blas: true,
                    attn3: true,
                    attn3_prefetch: true,
                    fast_prefill: true,
                    gpu_greedy: true,
                    fused_norm: true,
                    prefill_attn_tiled: enabled,
                    ..Default::default()
                },
            );
            let vars: std::collections::HashMap<_, _> = command
                .as_std()
                .get_envs()
                .map(|(k, v)| {
                    (
                        k.to_string_lossy().into_owned(),
                        v.map(|v| v.to_string_lossy().into_owned()),
                    )
                })
                .collect();
            assert_eq!(
                vars.get("PUTARE_PREFILL_ATTN_TILED"),
                Some(&enabled.then(|| "1".into()))
            );
            assert_eq!(
                vars.get("PUTARE_DESKTOP_TEST_PREFILL_ATTN_TILED"),
                Some(&None)
            );
            for name in [
                "PUTARE_FAST_PREFILL",
                "PUTARE_GPU_GREEDY",
                "PUTARE_FUSED_NORM",
            ] {
                assert_eq!(vars.get(name), Some(&Some("1".into())), "{name}");
            }
        }
    }

    #[test]
    fn fast_prefill_is_explicit_and_preserves_other_options() {
        for enabled in [false, true] {
            let command = worker_command_with_layout(
                Path::new("C:/app/putare-runtime.exe"),
                Path::new("C:/model.gguf"),
                RuntimeProfile {
                    memory_layout: true,
                    batch_blas: true,
                    attn3: true,
                    attn3_prefetch: true,
                    dense_dot2: true,
                    head_dot2: true,
                    gpu_greedy: true,
                    fused_norm: true,
                    fast_prefill: enabled,
                    ..Default::default()
                },
            );
            let vars: std::collections::HashMap<_, _> = command
                .as_std()
                .get_envs()
                .map(|(k, v)| {
                    (
                        k.to_string_lossy().into_owned(),
                        v.map(|v| v.to_string_lossy().into_owned()),
                    )
                })
                .collect();
            assert_eq!(
                vars.get("PUTARE_FAST_PREFILL"),
                Some(&enabled.then(|| "1".into()))
            );
            assert_eq!(vars.get("PUTARE_DESKTOP_TEST_FAST_PREFILL"), Some(&None));
            for name in [
                "PUTARE_DENSE_DOT2",
                "PUTARE_HEAD_DOT2",
                "PUTARE_GPU_GREEDY",
                "PUTARE_FUSED_NORM",
                "PUTARE_BATCH_BLAS",
            ] {
                assert_eq!(vars.get(name), Some(&Some("1".into())), "{name}");
            }
        }
    }

    #[test]
    fn dot2_selectors_are_isolated_and_dense_takes_precedence() {
        for multi in [false, true] {
            for dense in [false, true] {
                for head in [false, true] {
                    let command = worker_command_with_layout(
                        Path::new("C:/app/putare-runtime.exe"),
                        Path::new("C:/model.gguf"),
                        RuntimeProfile {
                            multi_dense: multi,
                            dense_dot2: dense,
                            head_dot2: head,
                            ..Default::default()
                        },
                    );
                    let vars: std::collections::HashMap<_, _> = command
                        .as_std()
                        .get_envs()
                        .map(|(k, v)| {
                            (
                                k.to_string_lossy().into_owned(),
                                v.map(|v| v.to_string_lossy().into_owned()),
                            )
                        })
                        .collect();
                    for (name, enabled) in [
                        ("PUTARE_MULTI_DENSE", multi && !dense),
                        ("PUTARE_DENSE_DOT2", dense),
                        ("PUTARE_HEAD_DOT2", head),
                    ] {
                        assert_eq!(vars.get(name), Some(&enabled.then(|| "1".into())), "{name}");
                    }
                    for name in [
                        "PUTARE_DESKTOP_TEST_DENSE_DOT2",
                        "PUTARE_DESKTOP_TEST_HEAD_DOT2",
                    ] {
                        assert_eq!(vars.get(name), Some(&None), "{name}");
                    }
                }
            }
        }
    }

    #[test]
    fn gpu_greedy_is_explicit_and_preserves_existing_profile() {
        for enabled in [false, true] {
            let command = worker_command_with_layout(
                Path::new("C:/app/putare-runtime.exe"),
                Path::new("C:/model.gguf"),
                RuntimeProfile {
                    memory_layout: true,
                    batch_blas: true,
                    attn3: true,
                    attn3_prefetch: true,
                    multi_dense: true,
                    fused_norm: true,
                    gpu_greedy: enabled,
                    ..Default::default()
                },
            );
            let vars: std::collections::HashMap<_, _> = command
                .as_std()
                .get_envs()
                .map(|(k, v)| {
                    (
                        k.to_string_lossy().into_owned(),
                        v.map(|v| v.to_string_lossy().into_owned()),
                    )
                })
                .collect();
            assert_eq!(
                vars.get("PUTARE_GPU_GREEDY"),
                Some(&enabled.then(|| "1".into()))
            );
            assert_eq!(vars.get("PUTARE_DESKTOP_TEST_GPU_GREEDY"), Some(&None));
            for name in [
                "PUTARE_GROUPED_MOE",
                "PUTARE_GROUPED_BYTE",
                "PUTARE_SLAB_PACKED",
                "PUTARE_STREAM_SCALES",
                "PUTARE_EMBED_FIRST",
                "PUTARE_BATCH_PREFILL",
                "PUTARE_BATCH_BLAS",
                "PUTARE_ATTN3",
                "PUTARE_ATTN3_PREFETCH",
                "PUTARE_MULTI_DENSE",
                "PUTARE_FUSED_NORM",
            ] {
                assert_eq!(vars.get(name), Some(&Some("1".into())), "{name}");
            }
        }
    }

    #[test]
    fn optional_kernels_are_isolated_and_independent() {
        for (multi_dense, fused_norm) in
            [(false, false), (false, true), (true, false), (true, true)]
        {
            let command = worker_command_with_layout(
                Path::new("C:/app/putare-runtime.exe"),
                Path::new("C:/model.gguf"),
                RuntimeProfile {
                    memory_layout: true,
                    batch_blas: true,
                    attn3: true,
                    attn3_prefetch: true,
                    multi_dense,
                    fused_norm,
                    ..Default::default()
                },
            );
            let vars: std::collections::HashMap<_, _> = command
                .as_std()
                .get_envs()
                .map(|(k, v)| {
                    (
                        k.to_string_lossy().into_owned(),
                        v.map(|v| v.to_string_lossy().into_owned()),
                    )
                })
                .collect();
            for (name, enabled) in [
                ("PUTARE_MULTI_DENSE", multi_dense),
                ("PUTARE_FUSED_NORM", fused_norm),
            ] {
                assert_eq!(vars.get(name), Some(&enabled.then(|| "1".into())), "{name}");
            }
            for name in [
                "PUTARE_DESKTOP_TEST_MULTI_DENSE",
                "PUTARE_DESKTOP_TEST_FUSED_NORM",
            ] {
                assert_eq!(vars.get(name), Some(&None));
            }
            for name in [
                "PUTARE_GROUPED_MOE",
                "PUTARE_GROUPED_BYTE",
                "PUTARE_SLAB_PACKED",
                "PUTARE_STREAM_SCALES",
                "PUTARE_EMBED_FIRST",
                "PUTARE_BATCH_PREFILL",
                "PUTARE_BATCH_BLAS",
                "PUTARE_ATTN3",
                "PUTARE_ATTN3_PREFETCH",
            ] {
                assert_eq!(vars.get(name), Some(&Some("1".into())));
            }
        }
    }

    #[test]
    fn production_worker_enables_validated_rocm_profile() {
        let command = worker_command(
            Path::new("C:/app/putare-runtime.exe"),
            Path::new("C:/model.gguf"),
        );
        let vars: std::collections::HashMap<_, _> = command
            .as_std()
            .get_envs()
            .map(|(k, v)| {
                (
                    k.to_string_lossy().into_owned(),
                    v.map(|v| v.to_string_lossy().into_owned()),
                )
            })
            .collect();
        for name in [
            "PUTARE_SLAB_PACKED",
            "PUTARE_STREAM_SCALES",
            "PUTARE_EMBED_FIRST",
            "PUTARE_BATCH_PREFILL",
            "PUTARE_BATCH_BLAS",
            "PUTARE_ATTN3",
            "PUTARE_ATTN3_PREFETCH",
            "PUTARE_FAST_PREFILL",
            "PUTARE_GPU_GREEDY",
            "PUTARE_FUSED_NORM",
        ] {
            assert_eq!(vars.get(name), Some(&Some("1".into())), "{name}");
        }
        for name in [
            "PUTARE_DENSE_DOT2",
            "PUTARE_HEAD_DOT2",
            "PUTARE_MULTI_DENSE",
            "PUTARE_FUSED",
            "PUTARE_DENSE4",
            "PUTARE_DENSE4_VEC2",
            "PUTARE_COMPACT_GROUPED",
            "PUTARE_HIP_PROFILE",
            "PUTARE_TRACE_LAYERS",
        ] {
            assert_eq!(vars.get(name), Some(&None), "{name}");
        }
    }

    #[test]
    fn prefetch_requires_explicit_attention_and_never_inherits_flags() {
        for (attn3, prefetch) in [(false, false), (false, true), (true, false), (true, true)] {
            let command = worker_command_with_layout(
                Path::new("C:/app/putare-runtime.exe"),
                Path::new("C:/model.gguf"),
                RuntimeProfile {
                    attn3,
                    attn3_prefetch: prefetch,
                    ..Default::default()
                },
            );
            let vars: std::collections::HashMap<_, _> = command
                .as_std()
                .get_envs()
                .map(|(k, v)| {
                    (
                        k.to_string_lossy().into_owned(),
                        v.map(|v| v.to_string_lossy().into_owned()),
                    )
                })
                .collect();
            assert_eq!(
                vars.get("PUTARE_ATTN3_PREFETCH"),
                Some(&(attn3 && prefetch).then(|| "1".into()))
            );
            assert_eq!(vars.get("PUTARE_DESKTOP_TEST_ATTN3_PREFETCH"), Some(&None));
        }
    }

    #[test]
    fn test_profiles_select_batch_blas_and_attention_independently() {
        for (batch_blas, attn3) in [(false, false), (true, false), (false, true), (true, true)] {
            let command = worker_command_with_layout(
                Path::new("C:/app/putare-runtime.exe"),
                Path::new("C:/model.gguf"),
                RuntimeProfile {
                    memory_layout: true,
                    batch_blas,
                    attn3,
                    ..Default::default()
                },
            );
            let vars: std::collections::HashMap<_, _> = command
                .as_std()
                .get_envs()
                .map(|(k, v)| {
                    (
                        k.to_string_lossy().into_owned(),
                        v.map(|v| v.to_string_lossy().into_owned()),
                    )
                })
                .collect();
            for name in ["PUTARE_BATCH_PREFILL", "PUTARE_BATCH_BLAS"] {
                assert_eq!(
                    vars.get(name),
                    Some(&batch_blas.then(|| "1".into())),
                    "{name}"
                );
            }
            assert_eq!(vars.get("PUTARE_ATTN3"), Some(&attn3.then(|| "1".into())));
            assert_eq!(vars.get("PUTARE_SLAB_PACKED"), Some(&Some("1".into())));
        }
    }

    #[test]
    fn opt_in_memory_layout_sets_only_reviewed_flags() {
        let command = worker_command_with_layout(
            Path::new("C:/app/putare-runtime.exe"),
            Path::new("C:/model.gguf"),
            RuntimeProfile {
                memory_layout: true,
                ..Default::default()
            },
        );
        let vars: std::collections::HashMap<_, _> = command
            .as_std()
            .get_envs()
            .map(|(k, v)| {
                (
                    k.to_string_lossy().into_owned(),
                    v.map(|v| v.to_string_lossy().into_owned()),
                )
            })
            .collect();
        for name in [
            "PUTARE_SLAB_PACKED",
            "PUTARE_STREAM_SCALES",
            "PUTARE_EMBED_FIRST",
        ] {
            assert_eq!(vars.get(name), Some(&Some("1".into())), "{name}");
        }
        for name in ["PUTARE_ATTN3", "PUTARE_BATCH_PREFILL", "PUTARE_BATCH_BLAS"] {
            assert_eq!(vars.get(name), Some(&None), "{name}");
        }
    }

    #[test]
    fn worker_uses_verified_profile_and_clears_experimental_flags() {
        let command = worker_command_with_layout(
            Path::new("C:/app/putare-runtime.exe"),
            Path::new("C:/model.gguf"),
            RuntimeProfile::default(),
        );
        let vars: std::collections::HashMap<_, _> = command
            .as_std()
            .get_envs()
            .map(|(key, value)| {
                (
                    key.to_string_lossy().into_owned(),
                    value.map(|v| v.to_string_lossy().into_owned()),
                )
            })
            .collect();
        assert_eq!(vars.get("PUTARE_GROUPED_MOE"), Some(&Some("1".into())));
        assert_eq!(vars.get("PUTARE_GROUPED_BYTE"), Some(&Some("1".into())));
        for name in [
            "PUTARE_FUSED",
            "PUTARE_DENSE4",
            "PUTARE_DENSE4_VEC2",
            "PUTARE_COMPACT_GROUPED",
            "PUTARE_HIP_PROFILE",
            "PUTARE_TRACE_LAYERS",
            "PUTARE_ATTN3",
            "PUTARE_BATCH_PREFILL",
            "PUTARE_BATCH_BLAS",
            "PUTARE_SLAB_PACKED",
            "PUTARE_STREAM_SCALES",
            "PUTARE_EMBED_FIRST",
        ] {
            assert_eq!(vars.get(name), Some(&None), "{name} must not be inherited");
        }
    }
}
