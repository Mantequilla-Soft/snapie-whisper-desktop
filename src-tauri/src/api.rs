//! Client for the snapie-whisper API (OpenAI-compatible transcription).

use crate::config::Config;
use anyhow::{anyhow, Result};
use serde::Deserialize;
use std::time::Duration;

#[derive(Deserialize)]
struct Transcription {
    text: String,
}

#[derive(Deserialize)]
struct ErrorBody {
    error: ErrorDetail,
}

#[derive(Deserialize)]
struct ErrorDetail {
    message: String,
}

#[allow(dead_code)]
#[derive(Deserialize, Clone, Debug)]
pub struct Status {
    pub accepting: bool,
    pub busy: bool,
    pub estimated_wait_seconds: Option<f64>,
    pub estimated_seconds: Option<f64>,
}

fn client() -> reqwest::Client {
    reqwest::Client::builder()
        .timeout(Duration::from_secs(180))
        .user_agent("SnapieWhisper/0.1")
        .build()
        .expect("http client")
}

fn url(cfg: &Config, path: &str) -> String {
    format!("{}/{}", cfg.api_base.trim_end_matches('/'), path)
}

pub async fn status(cfg: &Config) -> Result<Status> {
    let res = client()
        .get(url(cfg, "status"))
        .timeout(Duration::from_secs(3))
        .send()
        .await?;
    Ok(res.error_for_status()?.json().await?)
}

/// `prompt` biases Whisper towards names, jargon and (when chunking) the
/// text that came just before.
pub async fn transcribe(cfg: &Config, wav: Vec<u8>, prompt: &str) -> Result<String> {
    if cfg.api_key.trim().is_empty() {
        return Err(anyhow!("No API key set. Open Settings from the menu bar icon."));
    }
    let part = reqwest::multipart::Part::bytes(wav)
        .file_name("dictation.wav")
        .mime_str("audio/wav")?;
    let mut form = reqwest::multipart::Form::new()
        .part("file", part)
        .text("response_format", "json");
    if !cfg.language.trim().is_empty() {
        form = form.text("language", cfg.language.trim().to_string());
    }
    if !prompt.trim().is_empty() {
        form = form.text("prompt", prompt.trim().to_string());
    }

    let res = client()
        .post(url(cfg, "audio/transcriptions"))
        .bearer_auth(cfg.api_key.trim())
        .multipart(form)
        .send()
        .await?;

    let code = res.status();
    let body = res.bytes().await?;
    if !code.is_success() {
        let msg = serde_json::from_slice::<ErrorBody>(&body)
            .map(|e| e.error.message)
            .unwrap_or_else(|_| String::from_utf8_lossy(&body).into_owned());
        return Err(anyhow!(match code.as_u16() {
            401 => "API key was rejected (401). Check it in Settings.".to_string(),
            429 => "Too many requests in flight for this key. Try again.".to_string(),
            503 => "Server is full right now. Try again in a moment.".to_string(),
            _ => format!("Server error {code}: {msg}"),
        }));
    }
    Ok(serde_json::from_slice::<Transcription>(&body)?.text)
}
