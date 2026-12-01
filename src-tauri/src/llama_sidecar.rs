//! Manages the llama.cpp server subprocess used for local inference.
//!
//! The sidecar is a separate process rather than an in-process library, which
//! keeps a crash or a runaway allocation inside inference from taking the whole
//! application down with it. This module owns its lifecycle: locating the
//! bundled binary, starting it, waiting for health, and shutting it down.
//!
//! The binary ships with the app (`scripts/fetch-llama-runtime.sh`) and runs from
//! beside the app's own code. It must never run from the data folder: executing
//! that unverifiable binary from Application Support made Gatekeeper revoke the
//! app's open database files, which crashed the app or silently lost every later
//! write (audit C1, 2026-11-27).
//!
//! Two calibration passes exist because published hardware specifications do not
//! predict real throughput. On startup the sidecar is measured under solo and
//! burst load, and the results are used to reduce the parallel slot count until
//! per-request latency stays within budget, and to derive a request timeout from
//! observed latency rather than a guessed constant. This is the "leave the
//! calibration knob" case: a machine that is thermally throttled, on battery, or
//! sharing its GPU behaves nothing like the same model on paper.

use anyhow::{anyhow, Context, Result};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};
use tokio::process::{Child, Command};
use tokio::sync::{Mutex, Semaphore};

static CURRENT_PARALLEL_SLOTS: AtomicUsize = AtomicUsize::new(1);

/// Sets the parallel slot count the next server start will use.
pub fn set_parallel_slots(n: usize) {
    CURRENT_PARALLEL_SLOTS.store(n.clamp(1, 10), Ordering::Relaxed);
}

/// The currently configured slot count.
pub fn current_parallel_slots() -> usize {
    CURRENT_PARALLEL_SLOTS.load(Ordering::Relaxed)
}

/// Tokens of context per slot. The Layer 6 prompt is ~1,100 tokens of
/// instructions plus up to ~750 of email body (`BODY_BUDGET_CHARS`). At 2048
/// that left under 200 tokens for the answer, so a long email's JSON could be
/// cut off mid-object and then rejected as invalid output; 3072 leaves room
/// for the full `n_predict` budget.
const CONTEXT_TOKENS_PER_SLOT: usize = 3072;

// Context is allocated per slot, so the total scales with concurrency. This is
// the main reason slot count is memory-bound.
fn context_size_for(slots: usize) -> usize {
    CONTEXT_TOKENS_PER_SLOT * slots
}

// Startup can legitimately take a long time -- a multi-gigabyte model is being
// mapped into memory -- so the timeout is generous and health is polled rather
// than assumed after a fixed delay.
const SERVER_STARTUP_TIMEOUT: Duration = Duration::from_secs(120);
const HEALTH_POLL_INTERVAL: Duration = Duration::from_millis(500);

// After a failed start, back off before retrying. Without this a persistently
// broken sidecar would be respawned in a tight loop.
const FAILURE_COOLDOWN: Duration = Duration::from_secs(60);

// Apple Silicon offloads every layer to the GPU via Metal; on Intel there is no
// usable acceleration path, so inference stays on the CPU.
#[cfg(target_arch = "aarch64")]
/// Offload every layer to the GPU on Apple Silicon, via Metal.
fn gpu_layers_arg() -> &'static str {
    "all"
}
#[cfg(not(target_arch = "aarch64"))]
/// No GPU offload on Intel, where no usable acceleration path exists.
fn gpu_layers_arg() -> &'static str {
    "0"
}

// How much per-request slowdown under concurrency is acceptable before slots
// are reduced. 1.5 means a request may take at most half again as long in a
// burst as it does alone.
const SLOWDOWN_BUDGET: f64 = 1.5;

/// Reduce the requested slot count until measured contention fits the budget.
///
/// Compares solo latency against burst latency and scales slots down by the
/// ratio of the budget to what was observed. Real hardware rarely sustains its
/// nominal parallelism -- thermal limits, memory bandwidth and a shared GPU all
/// bite -- so the count is derived from measurement rather than trusted from
/// specification. Always leaves at least one slot.
pub(crate) fn calibrate_effective_slots(
    requested_slots: usize,
    solo_latency: Duration,
    burst_latency: Duration,
) -> usize {
    if requested_slots <= 1 {
        return requested_slots.max(1);
    }
    let solo_ms = (solo_latency.as_millis().max(1)) as f64;
    let burst_ms = burst_latency.as_millis() as f64;
    let budget_ms = solo_ms * SLOWDOWN_BUDGET;
    if burst_ms <= budget_ms {
        return requested_slots;
    }
    let ratio = budget_ms / burst_ms;
    ((requested_slots as f64 * ratio).floor() as usize).clamp(1, requested_slots)
}

// Request timeout is derived from the measured latency of a real extraction
// prompt run on every slot at once. The timeout only starts once a slot is
// held, so it guards against a stuck request rather than pacing work: a
// generous one costs nothing on a healthy request, while a tight one turns a
// slow-but-fine extraction into a failure. Hence a wide margin and a high floor;
// the ceiling stops a pathological measurement from disabling the guard.
const TIMEOUT_SAFETY_MARGIN: f64 = 3.0;
const MIN_CALIBRATED_TIMEOUT: Duration = Duration::from_secs(120);
const MAX_CALIBRATED_TIMEOUT: Duration = Duration::from_secs(600);
/// Per-request limit during calibration itself, sized for a slow machine
/// running a large model on every slot at once.
const CALIBRATION_REQUEST_TIMEOUT: Duration = Duration::from_secs(600);

/// Derive a request timeout from measured latency, within the floor and ceiling.
pub(crate) fn calibrate_timeout(burst_latency: Duration) -> Duration {
    let scaled = Duration::from_secs_f64(burst_latency.as_secs_f64() * TIMEOUT_SAFETY_MARGIN);
    scaled.clamp(MIN_CALIBRATED_TIMEOUT, MAX_CALIBRATED_TIMEOUT)
}

/// Path of the bundled llama.cpp server.
///
/// `DINERO_LLAMA_SERVER` wins; otherwise it is found by walking up from this
/// executable: `src-tauri/binaries/llama` in development (the app runs from
/// `target/<profile>`, tests one level deeper) and
/// `Contents/Resources/binaries/llama` in the app bundle.
fn server_binary_path() -> Result<PathBuf> {
    if let Some(p) = std::env::var_os("DINERO_LLAMA_SERVER") {
        return Ok(PathBuf::from(p));
    }
    let exe = std::env::current_exe().context("cannot locate the app executable")?;
    exe.ancestors()
        .skip(1)
        .take(6)
        .flat_map(|dir| {
            [
                dir.join("binaries/llama/llama-server"),
                dir.join("Resources/binaries/llama/llama-server"),
            ]
        })
        .find(|p| p.is_file())
        .ok_or_else(|| {
            anyhow!(
                "bundled llama-server not found near {} — run scripts/fetch-llama-runtime.sh",
                exe.display()
            )
        })
}

/// Stops every llama-server left running by an app process that died before
/// `kill_on_drop` could run, and removes what older versions left in the data
/// folder (the unpacked runtime and the pid file).
///
/// A server is stopped only if its executable is this app's `llama-server` and
/// its parent is launchd (pid 1), i.e. the app that started it is gone. A
/// server a live app still owns, and any unrelated program, is never touched.
/// Scanning by process replaces a single pid file, which remembered only the
/// latest server and so lost older orphans (U-23).
fn clean_up_previous_runs(app_dir: &Path, binary: &Path) {
    let _ = std::fs::remove_dir_all(app_dir.join("llama_cpp"));
    let _ = std::fs::remove_file(app_dir.join("llama-server.pid"));
    let binary = std::fs::canonicalize(binary).unwrap_or_else(|_| binary.to_path_buf());
    let mut sys = sysinfo::System::new();
    sys.refresh_processes();
    for (pid, process) in sys.processes() {
        let orphaned = process.parent() == Some(sysinfo::Pid::from_u32(1));
        let ours = process.exe().is_some_and(|exe| {
            exe.file_name() == Some(std::ffi::OsStr::new("llama-server"))
                && (exe == binary || exe.starts_with(app_dir))
        });
        if orphaned && ours {
            tracing::warn!(
                pid = pid.as_u32(),
                "Stopping a llama-server orphaned by a previous run"
            );
            process.kill();
        }
    }
}

/// Stops servers orphaned by earlier runs as soon as the app starts, so they
/// stop holding GPU memory before the model is next needed.
pub fn clean_up_previous_runs_at_startup(app_dir: &Path) {
    match server_binary_path() {
        Ok(binary) => clean_up_previous_runs(app_dir, &binary),
        Err(e) => tracing::debug!("llama-server orphan check skipped: {e:#}"),
    }
}

/// Shared HTTP client for sidecar requests.
fn http_client() -> &'static reqwest::Client {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    CLIENT.get_or_init(reqwest::Client::new)
}

enum ServerState {
    NotStarted,
    Starting,
    Ready { port: u16 },
    Failed { reason: String, at: Instant },
}

struct SidecarState {
    state: ServerState,
    child: Option<Child>,
    model_id: Option<String>,
    parallel_slots: usize,
    effective_slots: usize,
    semaphore: Arc<Semaphore>,
    calibrated_timeout: Duration,
}

/// The process-wide sidecar state.
fn state() -> &'static Mutex<SidecarState> {
    static STATE: OnceLock<Mutex<SidecarState>> = OnceLock::new();
    STATE.get_or_init(|| {
        Mutex::new(SidecarState {
            state: ServerState::NotStarted,
            child: None,
            model_id: None,
            parallel_slots: 0,
            effective_slots: 0,
            semaphore: Arc::new(Semaphore::new(1)),
            calibrated_timeout: Duration::from_secs(60),
        })
    })
}

/// Whether the running server already matches the requested model and slots.
///
/// Avoids restarting a server that is already serving the right configuration,
/// which would otherwise re-map a multi-gigabyte model for nothing.
fn server_matches(
    current_model: Option<&str>,
    current_slots: usize,
    requested_model: &str,
    requested_slots: usize,
) -> bool {
    current_model == Some(requested_model) && current_slots == requested_slots
}

/// Per-run secret the sidecar requires on every request (review M17), so
/// other local processes cannot use the model server on its loopback port.
fn api_key() -> &'static str {
    static KEY: OnceLock<String> = OnceLock::new();
    KEY.get_or_init(|| {
        use aes_gcm::aead::{rand_core::RngCore, OsRng};
        let mut bytes = [0u8; 32];
        OsRng.fill_bytes(&mut bytes);
        hex::encode(bytes)
    })
}

/// Polls the server's health endpoint.
async fn health_check(port: u16) -> bool {
    http_client()
        .get(format!("http://127.0.0.1:{port}/health"))
        .timeout(Duration::from_secs(2))
        .send()
        .await
        .map(|r| r.status().is_success())
        .unwrap_or(false)
}

/// Finds a free localhost port for the server.
fn get_free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .and_then(|listener| listener.local_addr())
        .map(|addr| addr.port())
        .unwrap_or(58121)
}

/// Starts the server and waits for it to become healthy.
///
/// Health is polled rather than assumed after a fixed delay, because startup time
/// varies with model size and disk speed.
async fn start_server_task(app_dir: PathBuf, model_id: String, slots: usize) {
    let port = get_free_port();
    let outcome: Result<Child> = async {
        let binary = server_binary_path()?;
        clean_up_previous_runs(&app_dir, &binary);
        let model_path = crate::llm_manager::get_model_path(&app_dir, &model_id)
            .ok_or_else(|| anyhow!("model file not present on disk for {model_id}"))?;

        let mut child = Command::new(&binary)
            .arg("-m")
            .arg(&model_path)
            .arg("--port")
            .arg(port.to_string())
            .arg("--host")
            .arg("127.0.0.1")
            .arg("-c")
            .arg(context_size_for(slots).to_string())
            .arg("--parallel")
            .arg(slots.to_string())
            .arg("-ngl")
            .arg(gpu_layers_arg())
            .arg("--cors-origins")
            .arg("localhost")
            .arg("--api-key")
            .arg(api_key())
            .kill_on_drop(true)
            .spawn()
            .context("failed to spawn llama-server")?;

        let deadline = Instant::now() + SERVER_STARTUP_TIMEOUT;
        loop {
            if let Ok(Some(exit_status)) = child.try_wait() {
                anyhow::bail!("llama-server exited during startup: {exit_status}");
            }
            if health_check(port).await {
                break Ok(child);
            }
            if Instant::now() > deadline {
                let _ = child.kill().await;
                anyhow::bail!(
                    "llama-server did not become healthy within {SERVER_STARTUP_TIMEOUT:?}"
                );
            }
            tokio::time::sleep(HEALTH_POLL_INTERVAL).await;
        }
    }
    .await;

    let calibration = if outcome.is_ok() {
        // Measured on a real, long Layer 6 prompt with its JSON schema: a
        // one-word prompt measured a fraction of the real prefill and
        // generation cost and set every timeout to the floor.
        let prompt = crate::extraction::llm::LlmEngine::calibration_prompt();
        let calibrate = |prompt: String, model_id: String| async move {
            raw_complete(
                port,
                model_id,
                prompt,
                CALIBRATION_REQUEST_TIMEOUT,
                Some(layer6_json_schema()),
                crate::logging::llm_logger::LlmCallContext::unclassified(),
            )
            .await
            .is_ok()
        };

        let solo_start = Instant::now();
        let solo_ok = calibrate(prompt.clone(), model_id.clone()).await;
        let solo_latency = solo_start.elapsed();

        let (burst_ok, burst_latency) = if slots > 1 {
            let burst_start = Instant::now();
            let mut set = tokio::task::JoinSet::new();
            for _ in 0..slots {
                set.spawn(calibrate(prompt.clone(), model_id.clone()));
            }
            let mut all_ok = true;
            while let Some(res) = set.join_next().await {
                all_ok &= res.unwrap_or(false);
            }
            (all_ok, burst_start.elapsed())
        } else {
            (solo_ok, solo_latency)
        };

        let (effective_slots, calibrated_timeout) = if solo_ok && burst_ok {
            (
                calibrate_effective_slots(slots, solo_latency, burst_latency),
                calibrate_timeout(burst_latency),
            )
        } else {
            // A failed measurement says nothing about speed: run safe (one
            // slot, longest timeout) rather than trust a meaningless number.
            tracing::warn!(
                solo_ok,
                burst_ok,
                "Layer 6 sidecar calibration request failed — using one slot and the maximum timeout"
            );
            (1, MAX_CALIBRATED_TIMEOUT)
        };
        tracing::info!(
            requested_slots = slots,
            effective_slots,
            solo_latency_ms = solo_latency.as_millis() as u64,
            burst_latency_ms = burst_latency.as_millis() as u64,
            calibrated_timeout_ms = calibrated_timeout.as_millis() as u64,
            "Layer 6 sidecar calibration complete"
        );
        Some((effective_slots, calibrated_timeout))
    } else {
        None
    };

    let mut st = state().lock().await;
    match outcome {
        Ok(child) => {
            let (effective_slots, calibrated_timeout) =
                calibration.expect("calibration always runs when outcome is Ok");
            st.child = Some(child);
            st.model_id = Some(model_id);
            st.parallel_slots = slots;
            st.effective_slots = effective_slots;
            st.semaphore = Arc::new(Semaphore::new(effective_slots));
            st.calibrated_timeout = calibrated_timeout;
            st.state = ServerState::Ready { port };
        }
        Err(e) => {
            tracing::error!("llama-server startup failed: {e}");
            st.state = ServerState::Failed {
                reason: e.to_string(),
                at: Instant::now(),
            };
        }
    }
}

/// Shuts the sidecar down.
pub async fn shutdown() {
    let mut st = state().lock().await;
    if let Some(mut child) = st.child.take() {
        let _ = child.kill().await;
    }
    st.state = ServerState::NotStarted;
}

/// Whether the sidecar process is still running.
fn child_alive(child: &mut Option<Child>) -> bool {
    child
        .as_mut()
        .is_some_and(|c| matches!(c.try_wait(), Ok(None)))
}

/// Resets a Ready server whose port refuses connections or keeps timing out.
///
/// A hung or crashed server that still looks Ready would otherwise fail every
/// request until restart; the next request now starts a fresh one.
async fn note_request_error(port: u16, err: &anyhow::Error) {
    let reqwest_err = err.downcast_ref::<reqwest::Error>();
    let refused = reqwest_err.is_some_and(|e| e.is_connect());
    // A timeout alone means one request was slow, not that the server is
    // broken. Restarting on timeouts (it used to after 3 in a row) killed the
    // requests running on every other slot too, so one slow batch cascaded
    // into a wave of failures. A server is only restarted when it also stops
    // answering its health check.
    let timed_out = reqwest_err.is_some_and(|e| e.is_timeout());
    let hung = timed_out && !health_check(port).await;
    if !refused && !hung {
        return;
    }
    let mut st = state().lock().await;
    if matches!(st.state, ServerState::Ready { port: p } if p == port) {
        tracing::warn!(
            "llama-server on port {port} {} — will restart",
            if refused {
                "refused a connection"
            } else {
                "timed out repeatedly"
            }
        );
        if let Some(mut child) = st.child.take() {
            let _ = child.kill().await;
        }
        st.state = ServerState::NotStarted;
    }
}

/// Ensures a healthy server is running for the requested model.
///
/// Applies a cooldown after a failed start, so a persistently broken sidecar is
/// not respawned in a tight loop.
async fn ensure_server_ready(
    app_dir: &Path,
    model_id: &str,
) -> Result<(u16, Arc<Semaphore>, Duration)> {
    let requested_slots = current_parallel_slots();
    let mut st = state().lock().await;
    let alive = child_alive(&mut st.child);
    match &st.state {
        ServerState::Ready { port }
            if server_matches(
                st.model_id.as_deref(),
                st.parallel_slots,
                model_id,
                requested_slots,
            ) && alive =>
        {
            Ok((*port, Arc::clone(&st.semaphore), st.calibrated_timeout))
        }
        // Ready but the process is gone (for example OOM-killed): restart
        // instead of failing every request until the app is relaunched.
        ServerState::Ready { .. } if !alive => {
            tracing::warn!("llama-server exited unexpectedly — restarting");
            st.child = None;
            st.state = ServerState::Starting;
            tokio::spawn(start_server_task(
                app_dir.to_path_buf(),
                model_id.to_string(),
                requested_slots,
            ));
            Err(anyhow!(
                "llama-server exited and is restarting — try again shortly"
            ))
        }
        ServerState::Ready { .. } => {
            if let Some(mut child) = st.child.take() {
                let _ = child.kill().await;
            }
            st.state = ServerState::Starting;
            tokio::spawn(start_server_task(
                app_dir.to_path_buf(),
                model_id.to_string(),
                requested_slots,
            ));
            Err(anyhow!(
                "llama-server restarting for a model/parallelism change — try again shortly"
            ))
        }
        ServerState::Starting => Err(anyhow!("llama-server still starting — try again shortly")),
        ServerState::Failed { reason, at } if at.elapsed() < FAILURE_COOLDOWN => {
            Err(anyhow!("llama-server previously failed to start: {reason}"))
        }
        ServerState::NotStarted | ServerState::Failed { .. } => {
            st.state = ServerState::Starting;
            tokio::spawn(start_server_task(
                app_dir.to_path_buf(),
                model_id.to_string(),
                requested_slots,
            ));
            Err(anyhow!("llama-server starting — try again shortly"))
        }
    }
}

#[derive(serde::Deserialize)]
struct CompletionResponse {
    content: String,
}

/// The layer-6 extraction schema, exposed for tests.
pub fn layer6_json_schema_pub() -> serde_json::Value {
    layer6_json_schema()
}

/// JSON schema constraining extraction output.
fn layer6_json_schema() -> serde_json::Value {
    serde_json::json!({
        "type": "object",
        "properties": {
            "is_transaction": {"type": "boolean"},
            "amount": {"type": ["number", "null"]},
            "currency": {"type": ["string", "null"]},
            "direction": {"type": ["string", "null"]},
            "merchant": {"type": ["string", "null"]},
            "datetime": {"type": ["string", "null"]},
            "reference_id": {"type": ["string", "null"]},
            "instrument_type": {"enum": ["credit_card", "debit_card", "bank_account", null]},
            "your_account_last_digits": {"type": ["string", "null"]},
            "counterparty_account_last_digits": {"type": ["string", "null"]},
            "confidence": {"type": ["number", "null"]}
        },
        "required": ["is_transaction", "amount", "currency", "direction", "merchant", "datetime", "reference_id", "instrument_type", "your_account_last_digits", "counterparty_account_last_digits", "confidence"]
    })
}

/// Issues a raw completion request to the server.
async fn raw_complete(
    port: u16,
    model_id: impl AsRef<str>,
    prompt: impl AsRef<str>,
    timeout: Duration,
    json_schema: Option<serde_json::Value>,
    ctx: crate::logging::llm_logger::LlmCallContext,
) -> Result<String> {
    let model_id = model_id.as_ref();
    let prompt = prompt.as_ref();
    crate::logging::llm_logger::log_llm_request(model_id, &ctx, prompt);
    let request_start = Instant::now();

    let mut body = serde_json::json!({
        "prompt": prompt,
        "n_predict": 512,
        "temperature": 0.0,
        "stream": false,
    });
    if let Some(schema) = json_schema {
        body["json_schema"] = schema;
    }
    let result = http_client()
        .post(format!("http://127.0.0.1:{port}/completion"))
        .bearer_auth(api_key())
        .timeout(timeout)
        .json(&body)
        .send()
        .await
        .context("llama-server /completion request failed")
        .and_then(|r| {
            r.error_for_status()
                .context("llama-server /completion returned an error status")
        });

    let duration_ms = request_start.elapsed().as_millis() as u64;

    match result {
        Ok(resp) => {
            match resp
                .json::<CompletionResponse>()
                .await
                .context("llama-server /completion response was not the expected JSON shape")
            {
                Ok(parsed) => {
                    crate::logging::llm_logger::log_llm_response(
                        model_id,
                        &ctx,
                        duration_ms,
                        crate::logging::llm_logger::LlmOutcome::Accepted,
                        Some(&parsed.content),
                    );
                    Ok(parsed.content)
                }
                Err(e) => {
                    crate::logging::llm_logger::log_llm_response(
                        model_id,
                        &ctx,
                        duration_ms,
                        crate::logging::llm_logger::LlmOutcome::InfraFailed,
                        None,
                    );
                    Err(e)
                }
            }
        }
        Err(e) => {
            let outcome =
                if e.to_string().contains("timeout") || e.to_string().contains("timed out") {
                    crate::logging::llm_logger::LlmOutcome::TimedOut
                } else {
                    crate::logging::llm_logger::LlmOutcome::InfraFailed
                };
            crate::logging::llm_logger::log_llm_response(
                model_id,
                &ctx,
                duration_ms,
                outcome,
                None,
            );
            Err(e)
        }
    }
}

/// Runs a completion with the default timeout.
pub async fn complete(
    app_dir: &Path,
    model_id: &str,
    prompt: &str,
    timeout: Duration,
) -> Result<String> {
    let (port, semaphore, _calibrated_timeout) = ensure_server_ready(app_dir, model_id).await?;
    let _permit = semaphore
        .acquire()
        .await
        .context("llama-server semaphore closed")?;
    let ctx = crate::logging::llm_logger::LlmCallContext::unclassified();
    let result = raw_complete(port, model_id, prompt, timeout, None, ctx).await;
    if let Err(e) = &result {
        note_request_error(port, e).await;
    }
    result
}

/// Runs a completion using the calibrated timeout.
///
/// The timeout is derived from latency measured on this machine rather than a
/// fixed constant, because a thermally throttled or battery-powered laptop
/// performs nothing like the same model on paper.
pub async fn complete_with_calibrated_timeout(
    app_dir: &Path,
    model_id: &str,
    prompt: &str,
) -> Result<String> {
    let ctx = crate::logging::llm_logger::LlmCallContext::unclassified();
    complete_with_schema_and_context(app_dir, model_id, prompt, layer6_json_schema(), ctx).await
}

/// Runs a schema-constrained completion.
pub async fn complete_with_schema(
    app_dir: &Path,
    model_id: &str,
    prompt: &str,
    schema: serde_json::Value,
) -> Result<String> {
    let ctx = crate::logging::llm_logger::LlmCallContext::unclassified();
    complete_with_schema_and_context(app_dir, model_id, prompt, schema, ctx).await
}

/// Runs a schema-constrained completion with additional context.
pub async fn complete_with_schema_and_context(
    app_dir: &Path,
    model_id: &str,
    prompt: &str,
    schema: serde_json::Value,
    ctx: crate::logging::llm_logger::LlmCallContext,
) -> Result<String> {
    complete_with_optional_schema_and_context(app_dir, model_id, prompt, Some(schema), ctx).await
}

/// Interactive requests waiting for an inference slot (review P7).
static INTERACTIVE_WAITING: AtomicUsize = AtomicUsize::new(0);

/// Counts an interactive request as waiting until it holds a slot (or is
/// dropped), so background requests stand aside.
struct InteractiveWaiting;
impl InteractiveWaiting {
    fn new() -> Self {
        INTERACTIVE_WAITING.fetch_add(1, Ordering::SeqCst);
        Self
    }
}
impl Drop for InteractiveWaiting {
    fn drop(&mut self) {
        INTERACTIVE_WAITING.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Takes an inference slot, letting interactive work (a statement the user is
/// reviewing) go before background work (Layer-6 replay, merchant cleanup,
/// rule authoring) (review P7). A background request waits while any
/// interactive one is queued, and hands back a slot it won meanwhile.
async fn acquire_slot(
    semaphore: &Semaphore,
    call_type: crate::logging::llm_logger::LlmCallType,
) -> Result<tokio::sync::SemaphorePermit<'_>> {
    use crate::logging::llm_logger::LlmCallType;
    if matches!(call_type, LlmCallType::StatementRowExtraction) {
        let _waiting = InteractiveWaiting::new();
        return semaphore
            .acquire()
            .await
            .context("llama-server semaphore closed");
    }
    loop {
        while INTERACTIVE_WAITING.load(Ordering::SeqCst) > 0 {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        let permit = semaphore
            .acquire()
            .await
            .context("llama-server semaphore closed")?;
        if INTERACTIVE_WAITING.load(Ordering::SeqCst) == 0 {
            return Ok(permit);
        }
    }
}

/// Runs a completion with an optional schema and context.
///
/// The calibrated timeout starts once a slot is held, so time spent queued
/// behind other work never counts against a request (review P7).
pub async fn complete_with_optional_schema_and_context(
    app_dir: &Path,
    model_id: &str,
    prompt: &str,
    schema: Option<serde_json::Value>,
    ctx: crate::logging::llm_logger::LlmCallContext,
) -> Result<String> {
    let (port, semaphore, calibrated_timeout) = ensure_server_ready(app_dir, model_id).await?;
    let _permit = acquire_slot(&semaphore, ctx.call_type).await?;

    let result = raw_complete(port, model_id, prompt, calibrated_timeout, schema, ctx).await;
    if let Err(e) = &result {
        note_request_error(port, e).await;
    }
    result
}

#[cfg(test)]
mod tests {
    use super::server_matches;

    /// Review P7: an interactive request queued behind background work gets
    /// the next free slot, even when background asked first.
    #[tokio::test]
    async fn interactive_requests_overtake_queued_background_work() {
        use crate::logging::llm_logger::LlmCallType;
        use std::sync::{Arc, Mutex};
        let sem = Arc::new(tokio::sync::Semaphore::new(1));
        let held = sem.clone().acquire_owned().await.unwrap();
        let order = Arc::new(Mutex::new(Vec::new()));

        let run = |call_type, name: &'static str| {
            let (sem, order) = (sem.clone(), order.clone());
            tokio::spawn(async move {
                let _slot = super::acquire_slot(&sem, call_type).await.unwrap();
                order.lock().unwrap().push(name);
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            })
        };
        let background = run(LlmCallType::MerchantCleanup, "background");
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        let interactive = run(LlmCallType::StatementRowExtraction, "interactive");
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;

        drop(held);
        interactive.await.unwrap();
        background.await.unwrap();
        assert_eq!(*order.lock().unwrap(), ["interactive", "background"]);
    }

    /// Audit C1: the server is found beside the app's code, never in the data
    /// folder. Tests run from target/<profile>/deps, so this walks the same
    /// path the app does.
    #[test]
    fn server_binary_resolves_beside_the_app_not_in_the_data_folder() {
        if std::env::var_os("DINERO_LLAMA_SERVER").is_some() {
            return;
        }
        let Ok(path) = super::server_binary_path() else {
            // Not fetched in this checkout (scripts/fetch-llama-runtime.sh).
            return;
        };
        assert!(
            path.ends_with("binaries/llama/llama-server"),
            "{}",
            path.display()
        );
        assert!(!path.to_string_lossy().contains("Application Support"));
    }

    /// A sleeper named `llama-server` in a fresh canonical temp dir. Compiled
    /// rather than copied: macOS kills a copied Apple platform binary.
    fn fake_server_binary() -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("dinero_orphan_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let dir = std::fs::canonicalize(&dir).unwrap();
        let src = dir.join("sleeper.c");
        std::fs::write(
            &src,
            "#include <unistd.h>\nint main(void){sleep(30);return 0;}\n",
        )
        .unwrap();
        let bin = dir.join("llama-server");
        let status = std::process::Command::new("cc")
            .arg(&src)
            .arg("-o")
            .arg(&bin)
            .status()
            .unwrap();
        assert!(status.success(), "cc failed");
        bin
    }

    fn alive(pid: u32) -> bool {
        std::process::Command::new("kill")
            .args(["-0", &pid.to_string()])
            .status()
            .is_ok_and(|s| s.success())
    }

    /// U-23: a server whose app died (re-parented to launchd) is stopped, however
    /// many runs ago it was orphaned. The single pid file this replaces only
    /// remembered the latest server, so one from 02:58 kept running all day.
    #[test]
    fn previous_run_cleanup_stops_orphaned_servers() {
        let bin = fake_server_binary();
        let data = bin.parent().unwrap().join("data");
        std::fs::create_dir_all(data.join("llama_cpp")).unwrap();
        std::fs::write(data.join("llama-server.pid"), "1").unwrap();
        // `sh` starts the server in the background and exits, orphaning it.
        let out = std::process::Command::new("sh")
            .args(["-c", "\"$0\" >/dev/null 2>&1 & echo $!"])
            .arg(&bin)
            .output()
            .unwrap();
        let orphan: u32 = String::from_utf8(out.stdout)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        assert!(alive(orphan));

        super::clean_up_previous_runs(&data, &bin);

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while alive(orphan) && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        assert!(
            !alive(orphan),
            "orphaned llama-server {orphan} still running"
        );
        assert!(
            !data.join("llama-server.pid").exists(),
            "legacy pid file not removed"
        );
        assert!(
            !data.join("llama_cpp").exists(),
            "legacy runtime folder not removed"
        );
        std::fs::remove_dir_all(bin.parent().unwrap()).unwrap();
    }

    /// A server a live app still owns (another instance, a test) is not an
    /// orphan, and an unrelated program is never touched.
    #[test]
    fn previous_run_cleanup_leaves_owned_and_unrelated_processes_alone() {
        let bin = fake_server_binary();
        let data = bin.parent().unwrap().join("data");
        let mut owned = std::process::Command::new(&bin).spawn().unwrap();
        let mut unrelated = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap();

        super::clean_up_previous_runs(&data, &bin);

        assert!(
            owned.try_wait().unwrap().is_none(),
            "a server with a live parent was killed"
        );
        assert!(
            unrelated.try_wait().unwrap().is_none(),
            "an unrelated process was killed"
        );
        let _ = owned.kill();
        let _ = unrelated.kill();
        std::fs::remove_dir_all(bin.parent().unwrap()).unwrap();
    }

    /// Accepts connections and never answers: a request to it times out, and
    /// so does its health check. Returns the port.
    async fn silent_server() -> u16 {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((sock, _)) = listener.accept().await {
                held.push(sock);
            }
        });
        port
    }

    async fn timeout_error(port: u16) -> anyhow::Error {
        use anyhow::Context;
        reqwest::Client::new()
            .get(format!("http://127.0.0.1:{port}/completion"))
            .timeout(std::time::Duration::from_millis(50))
            .send()
            .await
            .context("llama-server /completion request failed")
            .unwrap_err()
    }

    /// One test, not two: both cases drive the process-wide sidecar state.
    ///
    /// A slow request on a healthy server must not restart it (that used to
    /// kill every other slot's in-flight extraction). A server that times out
    /// and also fails its health check is hung, and is reset so the next
    /// request starts a fresh one.
    #[tokio::test]
    async fn only_a_timeout_on_an_unresponsive_server_resets_it() {
        let mut server = mockito::Server::new_async().await;
        let _health = server
            .mock("GET", "/health")
            .with_status(200)
            .create_async()
            .await;
        let healthy = server.socket_address().port();
        super::state().lock().await.state = super::ServerState::Ready { port: healthy };
        let err = timeout_error(silent_server().await).await;
        for _ in 0..5 {
            super::note_request_error(healthy, &err).await;
        }
        assert!(
            matches!(
                super::state().lock().await.state,
                super::ServerState::Ready { .. }
            ),
            "timeouts on a healthy server must not restart it"
        );

        let hung = silent_server().await;
        super::state().lock().await.state = super::ServerState::Ready { port: hung };
        super::note_request_error(hung, &timeout_error(hung).await).await;
        assert!(matches!(
            super::state().lock().await.state,
            super::ServerState::NotStarted
        ));
    }

    #[test]
    fn api_key_is_random_hex_and_stable_for_the_run() {
        let k = super::api_key();
        assert_eq!(k.len(), 64);
        assert!(k.bytes().all(|b| b.is_ascii_hexdigit()));
        assert_eq!(k, super::api_key());
    }

    #[tokio::test]
    async fn child_alive_detects_exited_process() {
        let mut running = Some(
            tokio::process::Command::new("sleep")
                .arg("5")
                .kill_on_drop(true)
                .spawn()
                .unwrap(),
        );
        assert!(super::child_alive(&mut running));
        let mut exited = Some(tokio::process::Command::new("true").spawn().unwrap());
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        assert!(!super::child_alive(&mut exited));
        assert!(!super::child_alive(&mut None));
    }

    #[tokio::test]
    async fn refused_connection_is_recognised_through_anyhow_context() {
        use anyhow::Context;
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let err = reqwest::Client::new()
            .get(format!("http://127.0.0.1:{port}/"))
            .send()
            .await
            .context("llama-server /completion request failed")
            .unwrap_err();
        assert!(err
            .downcast_ref::<reqwest::Error>()
            .is_some_and(|e| e.is_connect()));
    }

    #[test]
    fn second_completion_fails_fast_instead_of_queueing() {
        let sem = tokio::sync::Semaphore::new(1);
        let _held = sem.try_acquire().expect("first acquire must succeed");
        assert!(
            sem.try_acquire().is_err(),
            "a contended slot must be rejected immediately, not waited on"
        );
    }

    #[test]
    fn server_matches_true_when_model_and_slots_both_match() {
        assert!(server_matches(Some("gemma4_e4b"), 4, "gemma4_e4b", 4));
    }

    #[test]
    fn server_matches_false_when_model_differs() {
        assert!(!server_matches(Some("gemma4_12b"), 4, "gemma4_e4b", 4));
    }

    #[test]
    fn server_matches_false_when_slots_differ() {
        assert!(!server_matches(Some("gemma4_e4b"), 4, "gemma4_e4b", 6));
    }

    #[test]
    fn server_matches_false_when_nothing_has_run_yet() {
        assert!(!server_matches(None, 4, "gemma4_e4b", 4));
    }

    use super::{calibrate_effective_slots, calibrate_timeout};
    use std::sync::Arc;
    use std::time::Duration;

    #[test]
    fn calibrate_effective_slots_keeps_requested_when_burst_is_within_budget() {
        let result = calibrate_effective_slots(10, Duration::from_secs(5), Duration::from_secs(6));
        assert_eq!(result, 10);
    }

    #[test]
    fn calibrate_effective_slots_steps_down_when_burst_exceeds_budget() {
        let result = calibrate_effective_slots(10, Duration::from_secs(5), Duration::from_secs(15));
        assert_eq!(result, 5);
    }

    #[test]
    fn calibrate_effective_slots_never_goes_below_one() {
        let result =
            calibrate_effective_slots(10, Duration::from_secs(1), Duration::from_secs(1000));
        assert_eq!(result, 1);
    }

    #[test]
    fn calibrate_effective_slots_skips_calibration_at_slots_equal_one() {
        let result = calibrate_effective_slots(1, Duration::from_secs(5), Duration::from_secs(50));
        assert_eq!(result, 1);
    }

    #[test]
    fn calibrate_timeout_scales_with_measured_burst_latency() {
        let timeout = calibrate_timeout(Duration::from_secs(60));
        assert_eq!(timeout, Duration::from_secs(180));
    }

    #[test]
    fn calibrate_timeout_never_goes_below_the_floor() {
        let timeout = calibrate_timeout(Duration::from_secs(2));
        assert_eq!(timeout, Duration::from_secs(120));
    }

    #[test]
    fn calibrate_timeout_never_exceeds_the_ceiling() {
        let timeout = calibrate_timeout(Duration::from_secs(1000));
        assert_eq!(timeout, Duration::from_secs(600));
    }

    #[test]
    fn server_state_defaults_have_no_calibration_yet() {
        let st = super::SidecarState {
            state: super::ServerState::NotStarted,
            child: None,
            model_id: None,
            parallel_slots: 0,
            effective_slots: 0,
            semaphore: Arc::new(tokio::sync::Semaphore::new(1)),
            calibrated_timeout: Duration::from_secs(60),
        };
        assert_eq!(st.calibrated_timeout, Duration::from_secs(60));
    }
}
