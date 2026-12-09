//! Local LLM model catalogue: download, deletion, and active-model selection.
//!
//! Models are large single-file GGUF downloads pulled once from Hugging Face and
//! stored under the app data directory. Downloads are cancellable and tracked in
//! a registry, since a partially written multi-gigabyte file must not be left
//! behind or mistaken for a usable model.
//!
//! Selecting the active model reconciles what the user asked for against what is
//! actually present on disk, so a stored preference naming a deleted model
//! degrades to something available rather than failing at inference time.

use anyhow::Result;
use reqwest::Client;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::time::Instant;
use tauri::{AppHandle, Emitter};
use tokio::fs::{self, File};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio_util::sync::CancellationToken;

#[derive(Debug, Clone, Serialize)]
pub struct LlmDownloadProgress {
    pub model_id: String,
    pub bytes_downloaded: u64,
    pub total_bytes: Option<u64>,
    pub bytes_per_sec: f64,
}

#[derive(Debug, Clone, Serialize)]
pub struct LlmDownloadCancelled {
    pub model_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LlmModelInfo {
    pub id: String,
    pub name: String,
    pub tag: String,
    pub tier: u8,
    pub min_ram_gb: f64,
    pub approx_size_gb: f64,
    pub rationale: String,
    pub gguf_url: String,
    pub expected_sha256: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DownloadState {
    pub model_id: String,
    pub bytes_downloaded: u64,
    pub total_bytes: Option<u64>,
    pub status: String,
}

/// The model catalogue with its RAM requirements.
pub fn get_available_models() -> Vec<LlmModelInfo> {
    vec![
        LlmModelInfo {
            id: "gemma4_e4b".to_string(),
            name: "Gemma 4 E4B".to_string(),
            tag: "gemma4:e4b".to_string(),
            tier: 1,
            min_ram_gb: 8.0,
            approx_size_gb: 5.0,
            rationale: "The floor for customers who can't run anything bigger. Native structured JSON output and function calling. Covers the entry-level market.".to_string(),
            gguf_url: "https://huggingface.co/unsloth/gemma-4-E4B-it-GGUF/resolve/main/gemma-4-E4B-it-Q4_K_M.gguf?download=true".to_string(),
            expected_sha256: "85a896a047553e842f25297ee5b031d64ff30147d9c4af17b1e4b394cd1fab87".to_string(),
        },
        LlmModelInfo {
            id: "gemma4_12b".to_string(),
            name: "Gemma 4 12B".to_string(),
            tag: "gemma4:12b".to_string(),
            tier: 2,
            min_ram_gb: 16.0,
            approx_size_gb: 9.0,
            rationale: "The default and sweet spot. Highly capable on 16GB, quality matching models twice its size.".to_string(),
            gguf_url: "https://huggingface.co/unsloth/gemma-4-12b-it-GGUF/resolve/main/gemma-4-12b-it-Q4_K_M.gguf?download=true".to_string(),
            expected_sha256: "0a270ec9fe6b34f4a0d33992b6135117b484ebc4766ab76b51d4ae8c457e4c42".to_string(),
        },
        LlmModelInfo {
            id: "qwen3_6_27b".to_string(),
            name: "Qwen3.6-27B (Dense)".to_string(),
            tag: "qwen3.6:27b".to_string(),
            tier: 3,
            min_ram_gb: 24.0, // a 16.8 GB file cannot load on a 16 GB Mac,
            approx_size_gb: 15.0,
            rationale: "Strong alternative/cross-check to Gemma 12B. Dense architecture means it is consistent and predictable for narrow extraction tasks.".to_string(),
            gguf_url: "https://huggingface.co/unsloth/Qwen3.6-27B-GGUF/resolve/main/Qwen3.6-27B-Q4_K_M.gguf?download=true".to_string(),
            expected_sha256: "5ed60d0af4650a854b1755bd392f9aef4872643dc25a254bc68043fa638392a0".to_string(),
        },
        LlmModelInfo {
            id: "qwen3_6_35b_a3b".to_string(),
            name: "Qwen3.6-35B-A3B (MoE)".to_string(),
            tag: "qwen3.6:35b".to_string(),
            tier: 4,
            min_ram_gb: 32.0,
            approx_size_gb: 21.0,
            rationale: "Highest accuracy ceiling realistic for a consumer Mac. MoE makes it fast despite size (70-80 tok/s on MLX). The \"best case\" tier.".to_string(),
            gguf_url: "https://huggingface.co/unsloth/Qwen3.6-35B-A3B-GGUF/resolve/main/Qwen3.6-35B-A3B-MXFP4_MOE.gguf?download=true".to_string(),
            expected_sha256: "2fdd20997c4d88ee25f70f500c61f8b999378d92ab055f9d450fc70d617158d3".to_string(),
        },
        LlmModelInfo {
            id: "gemma4_31b".to_string(),
            name: "Gemma 4 31B (Dense)".to_string(),
            tag: "gemma4:31b".to_string(),
            tier: 5,
            min_ram_gb: 32.0,
            approx_size_gb: 20.0,
            rationale: "Currently the strongest Gemma 4 model. Pick it for maximum quality if memory allows. Keeps prompt engineering consistent with Tier 2.".to_string(),
            gguf_url: "https://huggingface.co/unsloth/gemma-4-31B-it-GGUF/resolve/main/gemma-4-31B-it-Q4_K_M.gguf?download=true".to_string(),
            expected_sha256: "38bd64c852c4b460434cc7162fa9bdcf242faf86502581a754cb72956bb17f84".to_string(),
        },
    ]
}

/// Downloads a model, verifying its hash on completion.
pub async fn download_model(
    app_dir: &Path,
    model_info: &LlmModelInfo,
    progress_app: Option<&AppHandle>,
    cancel_token: Option<CancellationToken>,
) -> Result<()> {
    if model_info.gguf_url.starts_with("PLACEHOLDER_") {
        anyhow::bail!(
            "Model '{}' has no real download URL configured yet (placeholder artifact, see llm_manager.rs)",
            model_info.id
        );
    }

    let models_dir = app_dir.join("models");
    fs::create_dir_all(&models_dir).await?;

    let model_path = models_dir.join(format!("{}.gguf", model_info.id));

    download_file_with_hash(
        &model_info.gguf_url,
        &model_path,
        &model_info.expected_sha256,
        progress_app.map(|app| (app, model_info.id.as_str())),
        cancel_token,
    )
    .await?;

    Ok(())
}

/// Deletes a downloaded model file.
pub fn delete_model(app_dir: &Path, model_id: &str) -> Result<()> {
    let model_path = app_dir.join("models").join(format!("{}.gguf", model_id));
    let marker_path = verified_marker_path(&model_path);
    let _ = std::fs::remove_file(&model_path);
    let _ = std::fs::remove_file(&marker_path);
    Ok(())
}

/// Removes partial download artifacts and notifies listeners of cancellation.
async fn cleanup_cancelled_download(dest_path: &Path, progress: Option<(&AppHandle, &str)>) {
    fs::remove_file(dest_path).await.ok();
    fs::remove_file(verified_marker_path(dest_path)).await.ok();
    if let Some((app, model_id)) = progress {
        let _ = crate::ipc::events::emit_event(
            app,
            crate::ipc::events::AppEvent::LlmDownloadCancelled,
            LlmDownloadCancelled {
                model_id: model_id.to_string(),
            },
        );
    }
}

/// Downloads a file, streaming to disk and verifying its hash.
///
/// Streamed rather than buffered because these are multi-gigabyte files that
/// would not fit comfortably in memory. Cancellable mid-transfer, and the hash is
/// checked before the result is treated as usable.
pub(crate) async fn download_file_with_hash(
    url: &str,
    dest_path: &Path,
    expected_hash: &str,
    progress: Option<(&AppHandle, &str)>,
    cancel_token: Option<CancellationToken>,
) -> Result<()> {
    const PROGRESS_EMIT_INTERVAL_BYTES: u64 = 1_000_000;
    const EMA_ALPHA: f64 = 0.3;

    let is_cancelled = || {
        cancel_token
            .as_ref()
            .is_some_and(CancellationToken::is_cancelled)
    };
    if is_cancelled() {
        cleanup_cancelled_download(dest_path, progress).await;
        return Ok(());
    }

    // Connect and per-read timeouts, not a total one: a multi-gigabyte file
    // may take a long time, but a transfer that stops sending data must fail
    // instead of hanging forever.
    let client = Client::builder()
        .connect_timeout(std::time::Duration::from_secs(15))
        .read_timeout(std::time::Duration::from_secs(60))
        .build()?;

    let resume_from: u64 = match fs::metadata(dest_path).await {
        Ok(meta) if meta.len() > 0 => meta.len(),
        _ => 0,
    };

    let mut request = client.get(url);
    if resume_from > 0 {
        request = request.header(reqwest::header::RANGE, format!("bytes={resume_from}-"));
    }
    let res = match cancel_token.as_ref() {
        Some(token) => tokio::select! {
            biased;
            _ = token.cancelled() => {
                cleanup_cancelled_download(dest_path, progress).await;
                return Ok(());
            }
            res = request.send() => res,
        },
        None => request.send().await,
    };
    crate::network_client::log_unpooled_request(
        "llm_download",
        "GET",
        url,
        res.as_ref().ok().map(|r| r.status().as_u16()),
        res.as_ref()
            .ok()
            .and_then(|r| r.content_length())
            .map(|l| l as i64),
    )
    .await;
    let mut res = res?.error_for_status()?;

    if is_cancelled() {
        cleanup_cancelled_download(dest_path, progress).await;
        return Ok(());
    }

    let resuming = resume_from > 0 && res.status() == reqwest::StatusCode::PARTIAL_CONTENT;
    if resume_from > 0 && !resuming {
        tracing::info!(
            resume_from,
            status = %res.status(),
            "server did not honour Range — restarting the model download from zero"
        );
    }

    let total_bytes = res
        .content_length()
        .map(|len| len + if resuming { resume_from } else { 0 });

    let mut hasher = Sha256::new();
    let mut downloaded: u64 = 0;

    let mut file = if resuming {
        let mut existing = File::open(dest_path).await?;
        let mut buf = vec![0u8; 1024 * 1024];
        loop {
            let n = match cancel_token.as_ref() {
                Some(token) => tokio::select! {
                    biased;
                    _ = token.cancelled() => {
                        drop(existing);
                        cleanup_cancelled_download(dest_path, progress).await;
                        return Ok(());
                    }
                    n = existing.read(&mut buf) => n?,
                },
                None => existing.read(&mut buf).await?,
            };
            if n == 0 {
                break;
            }
            hasher.update(&buf[..n]);
        }
        drop(existing);
        downloaded = resume_from;
        tracing::info!(resume_from, "resuming model download");
        fs::OpenOptions::new().append(true).open(dest_path).await?
    } else {
        File::create(dest_path).await?
    };

    let mut last_emitted: u64 = downloaded;
    let mut last_emit_instant = Instant::now();
    let mut ema_rate: f64 = 0.0;
    let mut cancelled = false;

    loop {
        let next_chunk = match cancel_token.as_ref() {
            Some(token) => tokio::select! {
                biased;
                _ = token.cancelled() => {
                    cancelled = true;
                    break;
                }
                chunk = res.chunk() => chunk?,
            },
            None => res.chunk().await?,
        };

        let Some(item) = next_chunk else {
            if is_cancelled() {
                cancelled = true;
            }
            break;
        };

        if is_cancelled() {
            cancelled = true;
            break;
        }

        file.write_all(&item).await?;
        hasher.update(&item);
        downloaded += item.len() as u64;

        if let Some((app, model_id)) = progress {
            if downloaded - last_emitted >= PROGRESS_EMIT_INTERVAL_BYTES {
                let now = Instant::now();
                let elapsed = now.duration_since(last_emit_instant).as_secs_f64();
                if elapsed > 0.0 {
                    let instantaneous = (downloaded - last_emitted) as f64 / elapsed;
                    ema_rate = if ema_rate == 0.0 {
                        instantaneous
                    } else {
                        EMA_ALPHA * instantaneous + (1.0 - EMA_ALPHA) * ema_rate
                    };
                }
                last_emitted = downloaded;
                last_emit_instant = now;

                let _ = app.emit(
                    "llm_download_progress",
                    LlmDownloadProgress {
                        model_id: model_id.to_string(),
                        bytes_downloaded: downloaded,
                        total_bytes,
                        bytes_per_sec: ema_rate,
                    },
                );
            }
        }
    }

    if cancelled {
        drop(file);
        cleanup_cancelled_download(dest_path, progress).await;
        return Ok(());
    }

    file.flush().await?;

    if let Some((app, model_id)) = progress {
        let _ = app.emit(
            "llm_download_progress",
            LlmDownloadProgress {
                model_id: model_id.to_string(),
                bytes_downloaded: downloaded,
                total_bytes,
                bytes_per_sec: ema_rate,
            },
        );
    }

    if !expected_hash.is_empty() && !expected_hash.starts_with("PLACEHOLDER_") {
        let actual_hash = format!("{:x}", hasher.finalize());
        if actual_hash != expected_hash {
            fs::remove_file(dest_path).await.ok();
            return Err(anyhow::anyhow!(
                "SHA-256 validation failed. Expected: {}, got: {}",
                expected_hash,
                actual_hash
            ));
        }
        fs::write(verified_marker_path(dest_path), &actual_hash)
            .await
            .ok();
    }

    Ok(())
}

/// Path of the marker written once a download is verified.
///
/// Its presence is what distinguishes a complete verified model from a partial
/// file left behind by an interrupted download.
fn verified_marker_path(dest_path: &Path) -> PathBuf {
    let mut marker = dest_path.as_os_str().to_owned();
    marker.push(".verified");
    PathBuf::from(marker)
}

struct ActiveDownload {
    token: CancellationToken,
    done_tx: tokio::sync::watch::Sender<Option<Result<(), String>>>,
}

pub enum DownloadRegistration {
    /// This caller owns the download and must call `finish` when done.
    Started(CancellationToken),
    /// Another task is already downloading this model; await its outcome.
    InProgress(tokio::sync::watch::Receiver<Option<Result<(), String>>>),
}

#[derive(Default)]
pub struct DownloadRegistry(std::sync::Mutex<std::collections::HashMap<String, ActiveDownload>>);

impl DownloadRegistry {
    /// Registers a cancellation token for an in-flight download, or returns a
    /// completion receiver if one is already active for `model_id`.
    pub fn register(&self, model_id: &str) -> DownloadRegistration {
        let mut map = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(existing) = map.get(model_id) {
            return DownloadRegistration::InProgress(existing.done_tx.subscribe());
        }
        let token = CancellationToken::new();
        let (done_tx, _) = tokio::sync::watch::channel(None);
        map.insert(
            model_id.to_string(),
            ActiveDownload {
                token: token.clone(),
                done_tx,
            },
        );
        DownloadRegistration::Started(token)
    }

    /// Cancels a download in progress and returns a receiver that resolves once
    /// the download task has cleaned up.
    pub fn cancel(
        &self,
        model_id: &str,
    ) -> Option<tokio::sync::watch::Receiver<Option<Result<(), String>>>> {
        let map = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        map.get(model_id).map(|entry| {
            entry.token.cancel();
            entry.done_tx.subscribe()
        })
    }

    /// Marks an in-flight download finished and notifies any waiters.
    pub fn finish(&self, model_id: &str, outcome: Result<(), String>) {
        if let Some(entry) = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(model_id)
        {
            let _ = entry.done_tx.send(Some(outcome));
        }
    }
}

/// Path of a downloaded model, if present and verified.
pub fn get_model_path(app_dir: &Path, model_id: &str) -> Option<PathBuf> {
    let path = app_dir.join("models").join(format!("{}.gguf", model_id));
    if !path.exists() {
        return None;
    }
    if verified_marker_path(&path).exists() {
        return Some(path);
    }

    const MIN_FRACTION_OF_EXPECTED_SIZE: f64 = 0.5;
    let expected_bytes = get_available_models()
        .into_iter()
        .find(|m| m.id == model_id)
        .map(|m| m.approx_size_gb * 1_000_000_000.0);
    let Some(expected_bytes) = expected_bytes else {
        return Some(path);
    };

    match std::fs::metadata(&path) {
        Ok(meta) if (meta.len() as f64) >= expected_bytes * MIN_FRACTION_OF_EXPECTED_SIZE => {
            Some(path)
        }
        Ok(meta) => {
            tracing::warn!(
                model_id,
                actual_bytes = meta.len(),
                expected_bytes = expected_bytes as u64,
                "Model file is undersized (possibly actively downloading or a truncated/cancelled download)"
            );
            None
        }
        Err(_) => None,
    }
}

pub const DEFAULT_ACTIVE_MODEL_ID: &str = "gemma4_12b";

/// The model to run: the stored preference reconciled against the models on
/// disk, or None if local inference is unavailable.
pub async fn resolve_model_for(pool: &deadpool_sqlite::Pool, app_dir: &Path) -> Option<String> {
    let stored = match pool.get().await {
        Ok(conn) => conn
            .interact(|c| crate::db::local_profile::get_llm_model(c))
            .await
            .ok()
            .and_then(|r| r.ok())
            .flatten(),
        Err(_) => None,
    };
    let downloaded: Vec<String> = get_available_models()
        .into_iter()
        .filter(|m| get_model_path(app_dir, &m.id).is_some())
        .map(|m| m.id)
        .collect();
    resolve_active_model(&downloaded, stored.as_deref())
}

/// Reconciles the stored model preference against what is on disk.
///
/// A preference naming a deleted model degrades to something available, rather
/// than failing later when inference is attempted.
pub fn resolve_active_model(downloaded: &[String], stored: Option<&str>) -> Option<String> {
    if let Some(id) = stored {
        if downloaded.iter().any(|d| d == id) {
            return Some(id.to_string());
        }
    }
    if downloaded.iter().any(|d| d == DEFAULT_ACTIVE_MODEL_ID) {
        return Some(DEFAULT_ACTIVE_MODEL_ID.to_string());
    }
    get_available_models()
        .into_iter()
        .filter(|m| downloaded.contains(&m.id))
        .min_by_key(|m| m.tier)
        .map(|m| m.id)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn catalog_ids_and_filenames_agree_with_ladder_layer() {
        let models = get_available_models();
        let ids: Vec<&str> = models.iter().map(|m| m.id.as_str()).collect();
        assert!(ids.contains(&DEFAULT_ACTIVE_MODEL_ID));
    }

    #[test]
    fn every_catalog_entry_has_a_real_non_placeholder_artifact() {
        for model in get_available_models() {
            assert!(
                !model.gguf_url.starts_with("PLACEHOLDER_"),
                "{} still has a placeholder gguf_url",
                model.id
            );
            assert_eq!(
                model.expected_sha256.len(),
                64,
                "{} expected_sha256 is not a 64-char hex sha256",
                model.id
            );
            assert!(
                model.expected_sha256.chars().all(|c| c.is_ascii_hexdigit()),
                "{} expected_sha256 contains non-hex characters",
                model.id
            );
        }
    }

    fn temp_models_dir() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("dinero_llm_test_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(dir.join("models")).unwrap();
        dir
    }

    #[test]
    fn get_model_path_rejects_drastically_undersized_unverified_file() {
        let app_dir = temp_models_dir();
        let model_path = app_dir.join("models").join("gemma4_12b.gguf");
        std::fs::write(&model_path, vec![0u8; 1024]).unwrap();

        assert!(get_model_path(&app_dir, "gemma4_12b").is_none());
    }

    #[test]
    fn get_model_path_trusts_verified_marker_regardless_of_size() {
        let app_dir = temp_models_dir();
        let model_path = app_dir.join("models").join("gemma4_12b.gguf");
        std::fs::write(&model_path, vec![0u8; 1024]).unwrap();
        std::fs::write(verified_marker_path(&model_path), "somehash").unwrap();

        assert_eq!(get_model_path(&app_dir, "gemma4_12b"), Some(model_path));
    }

    #[test]
    fn get_model_path_accepts_correctly_sized_unmarked_legacy_file() {
        let app_dir = temp_models_dir();
        let model_path = app_dir.join("models").join("gemma4_12b.gguf");
        let approx_bytes = (get_available_models()
            .into_iter()
            .find(|m| m.id == "gemma4_12b")
            .unwrap()
            .approx_size_gb
            * 1_000_000_000.0) as u64;
        let file = std::fs::File::create(&model_path).unwrap();
        file.set_len(approx_bytes).unwrap();

        assert_eq!(get_model_path(&app_dir, "gemma4_12b"), Some(model_path));
    }

    #[test]
    fn resolve_active_model_keeps_stored_when_still_downloaded() {
        let downloaded = vec!["gemma4_e4b".to_string(), "gemma4_12b".to_string()];
        assert_eq!(
            resolve_active_model(&downloaded, Some("gemma4_e4b")),
            Some("gemma4_e4b".to_string())
        );
    }

    #[test]
    fn resolve_active_model_falls_back_to_default_when_stored_is_gone() {
        let downloaded = vec!["gemma4_12b".to_string(), "qwen3_6_27b".to_string()];
        assert_eq!(
            resolve_active_model(&downloaded, Some("gemma4_e4b")),
            Some("gemma4_12b".to_string())
        );
    }

    #[test]
    fn resolve_active_model_falls_back_to_lowest_tier_when_default_not_downloaded() {
        let downloaded = vec!["qwen3_6_27b".to_string(), "gemma4_31b".to_string()];
        assert_eq!(
            resolve_active_model(&downloaded, Some("gemma4_e4b")),
            Some("qwen3_6_27b".to_string())
        );
    }

    #[test]
    fn resolve_active_model_returns_none_when_nothing_downloaded() {
        let downloaded: Vec<String> = vec![];
        assert_eq!(resolve_active_model(&downloaded, Some("gemma4_12b")), None);
        assert_eq!(resolve_active_model(&downloaded, None), None);
    }

    #[test]
    fn resolve_active_model_picks_default_when_nothing_stored_yet() {
        let downloaded = vec!["gemma4_e4b".to_string(), "gemma4_12b".to_string()];
        assert_eq!(
            resolve_active_model(&downloaded, None),
            Some("gemma4_12b".to_string())
        );
    }

    #[tokio::test]
    async fn interrupted_download_resumes_and_still_verifies() {
        let body: Vec<u8> = (0..4096u32).map(|i| (i % 251) as u8).collect();
        let expected_hash = format!("{:x}", Sha256::digest(&body));
        let already_have = 1500usize;

        let mut server = mockito::Server::new_async().await;
        let mock = server
            .mock("GET", "/model.gguf")
            .match_header("range", format!("bytes={already_have}-").as_str())
            .with_status(206)
            .with_header(
                "content-range",
                &format!("bytes {}-{}/{}", already_have, body.len() - 1, body.len()),
            )
            .with_body(&body[already_have..])
            .create_async()
            .await;

        let dir = std::env::temp_dir().join(format!("dinero_resume_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let dest = dir.join("model.gguf");
        std::fs::write(&dest, &body[..already_have]).unwrap();

        download_file_with_hash(
            &format!("{}/model.gguf", server.url()),
            &dest,
            &expected_hash,
            None,
            None,
        )
        .await
        .expect("a resumed download must verify");

        mock.assert_async().await;
        assert_eq!(
            std::fs::read(&dest).unwrap(),
            body,
            "file must be byte-identical"
        );
        assert!(
            verified_marker_path(&dest).exists(),
            "a verified resume must leave the marker get_model_path trusts"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn server_ignoring_range_restarts_instead_of_appending() {
        let body: Vec<u8> = (0..2048u32).map(|i| (i % 97) as u8).collect();
        let expected_hash = format!("{:x}", Sha256::digest(&body));

        let mut server = mockito::Server::new_async().await;
        let _mock = server
            .mock("GET", "/model.gguf")
            .with_status(200)
            .with_body(&body)
            .create_async()
            .await;

        let dir = std::env::temp_dir().join(format!("dinero_norange_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let dest = dir.join("model.gguf");
        std::fs::write(&dest, &body[..700]).unwrap();

        download_file_with_hash(
            &format!("{}/model.gguf", server.url()),
            &dest,
            &expected_hash,
            None,
            None,
        )
        .await
        .expect("a non-range server must still produce a correct file");

        assert_eq!(
            std::fs::read(&dest).unwrap(),
            body,
            "the partial must have been discarded, not appended to"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn cancelling_mid_transfer_aborts_immediately_and_removes_partial_file() {
        use tokio::io::AsyncWriteExt;
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let _server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut req_buf = [0u8; 1024];
            let _ = tokio::io::AsyncReadExt::read(&mut socket, &mut req_buf).await;
            let header = "HTTP/1.1 200 OK\r\nContent-Length: 1000000\r\n\r\n";
            socket.write_all(header.as_bytes()).await.unwrap();
            socket.write_all(&[7u8; 4096]).await.unwrap();
            socket.flush().await.unwrap();
            // Keep the socket open without sending any more bytes to verify cancel
            // interrupts a stalled stream instead of waiting for read_timeout.
            tokio::time::sleep(std::time::Duration::from_secs(30)).await;
        });

        let dir = std::env::temp_dir().join(format!("dinero_cancel_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let dest = dir.join("model.gguf");

        let registry = DownloadRegistry::default();
        let DownloadRegistration::Started(token) = registry.register("gemma4_e4b") else {
            panic!("expected fresh download registration");
        };

        let cancel_handle = tokio::spawn({
            let dest = dest.clone();
            async move {
                // Wait until the partial file has received the initial bytes.
                for _ in 0..100 {
                    if std::fs::metadata(&dest)
                        .map(|m| m.len() > 0)
                        .unwrap_or(false)
                    {
                        break;
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
                registry.cancel("gemma4_e4b")
            }
        });

        let url = format!("http://{}/model.gguf", addr);
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(3),
            download_file_with_hash(&url, &dest, "unused", None, Some(token)),
        )
        .await
        .expect("cancel must abort stalled download immediately, not wait for read_timeout");

        assert!(result.is_ok());
        assert!(
            !dest.exists(),
            "cancelled download must remove partial file"
        );
        assert!(cancel_handle.await.unwrap().is_some());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn duplicate_register_returns_in_progress_and_finish_notifies_waiters() {
        let registry = DownloadRegistry::default();
        let DownloadRegistration::Started(token) = registry.register("gemma4_e4b") else {
            panic!("first registration should own download");
        };
        let DownloadRegistration::InProgress(mut waiter) = registry.register("gemma4_e4b") else {
            panic!("duplicate registration should attach to existing download");
        };
        let mut cancel_rx = registry
            .cancel("gemma4_e4b")
            .expect("active download should cancel");
        assert!(token.is_cancelled());
        assert!(waiter.borrow().is_none());

        registry.finish("gemma4_e4b", Ok(()));
        assert_eq!(*waiter.borrow_and_update(), Some(Ok(())));
        assert_eq!(*cancel_rx.borrow_and_update(), Some(Ok(())));
        assert!(registry.cancel("gemma4_e4b").is_none());
    }
}

#[cfg(test)]
mod download_audit_tests {
    /// A streamed download verifies its hash and is written to the network
    /// activity log like every other outbound request.
    #[tokio::test]
    async fn download_is_hash_checked_and_logged() {
        use sha2::Digest;
        let dir = std::env::temp_dir().join(format!("dinero_dl_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let pool = crate::db::init_db(dir.join("t.db")).await.unwrap();
        crate::network_client::set_audit_pool(pool.clone());

        let mut server = mockito::Server::new_async().await;
        let body = b"model bytes".to_vec();
        let _m = server
            .mock("GET", "/model.gguf")
            .with_status(200)
            .with_body(body.clone())
            .create_async()
            .await;
        let hash = format!("{:x}", sha2::Sha256::digest(&body));
        let dest = dir.join("model.gguf");
        super::download_file_with_hash(
            &format!("{}/model.gguf", server.url()),
            &dest,
            &hash,
            None,
            None,
        )
        .await
        .unwrap();
        assert_eq!(std::fs::read(&dest).unwrap(), body);

        let logged: i64 = pool
            .get()
            .await
            .unwrap()
            .interact(|c| {
                c.query_row(
                    "SELECT COUNT(*) FROM network_activity_log WHERE channel = 'llm_download'",
                    [],
                    |r| r.get(0),
                )
            })
            .await
            .unwrap()
            .unwrap();
        assert!(logged >= 1);
    }
}
