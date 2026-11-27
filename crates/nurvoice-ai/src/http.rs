//! OpenAI-compatible (`/v1/chat/completions`) and Anthropic-compatible
//! (`/v1/messages`) requests, blocking, over ureq.

use serde_json::{Value, json};
use ureq::Agent;

use nurvoice_base::ai::{AiConfig, ProviderKind, is_local_url};
use nurvoice_base::i18n::{tr, trf};

use crate::{Error, Result, snippet, timeout};

pub(crate) struct Client {
    agent: Agent,
    kind: ProviderKind,
    /// `url` without a trailing `/` or `/v1`.
    base: String,
    key: Option<String>,
    max_tokens: u32,
    anthropic_version: String,
}

impl Client {
    pub fn new(cfg: &AiConfig, kind: ProviderKind, key: Option<String>) -> Result<Self> {
        let base = cfg.url.trim().trim_end_matches('/');
        let base = base.strip_suffix("/v1").unwrap_or(base).to_string();
        let local = is_local_url(&base);
        let mut config = Agent::config_builder()
            .timeout_global(Some(timeout(cfg)))
            // only the configured address, never wherever a redirect points
            .max_redirects(0)
            .http_status_as_error(false)
            .user_agent(concat!("nurvoice/", env!("CARGO_PKG_VERSION")));
        #[cfg(feature = "tls")]
        {
            use ureq::tls::{RootCerts, TlsConfig};
            // the system store, so a company proxy with its own CA works (as in nurvoice-models)
            config = config.tls_config(TlsConfig::builder().root_certs(RootCerts::PlatformVerifier).build());
        }
        if local {
            // a model on this machine must not go out through HTTPS_PROXY
            config = config.proxy(None);
        }
        let key = key.map(|k| k.trim().to_string()).filter(|k| !k.is_empty());
        Ok(Self {
            agent: config.build().new_agent(),
            kind,
            base,
            key,
            max_tokens: cfg.max_tokens.max(64),
            anthropic_version: cfg.anthropic_version.clone(),
        })
    }

    fn url(&self, path: &str) -> String {
        format!("{}/v1/{path}", self.base)
    }

    fn authorize<B>(&self, mut req: ureq::RequestBuilder<B>) -> ureq::RequestBuilder<B> {
        match self.kind {
            ProviderKind::Anthropic => {
                req = req.header("anthropic-version", &self.anthropic_version);
                if let Some(k) = &self.key {
                    req = req.header("x-api-key", k);
                }
            }
            _ => {
                if let Some(k) = &self.key {
                    req = req.header("Authorization", &format!("Bearer {k}"));
                }
            }
        }
        req
    }

    /// Status and body; a non-2xx status becomes `Error::Http` with the
    /// provider's own message.
    fn finish(r: std::result::Result<ureq::http::Response<ureq::Body>, ureq::Error>) -> Result<Value> {
        let mut resp = r.map_err(transport)?;
        let status = resp.status().as_u16();
        let body = resp.body_mut().read_to_string().map_err(transport)?;
        if !(200..300).contains(&status) {
            return Err(Error::Http { status, message: error_message(&body) });
        }
        serde_json::from_str(&body).map_err(|e| Error::BadAnswer(trf("no json ({error}): {answer}", &[("error", &e), ("answer", &snippet(&body, 200))])))
    }

    pub fn complete(&self, model: &str, instructions: &str, transcript: &str) -> Result<String> {
        match self.kind {
            ProviderKind::Anthropic => {
                let body = json!({
                    "model": model,
                    "max_tokens": self.max_tokens,
                    "system": instructions,
                    "messages": [{"role": "user", "content": transcript}],
                });
                let v = Self::finish(self.authorize(self.agent.post(&self.url("messages"))).send_json(&body))?;
                if v["stop_reason"] == "refusal" {
                    return Err(Error::BadAnswer(tr("the model refused the request").into()));
                }
                let text: String = v["content"]
                    .as_array()
                    .map(|blocks| {
                        blocks.iter().filter(|b| b["type"] == "text").filter_map(|b| b["text"].as_str()).collect()
                    })
                    .unwrap_or_default();
                if text.trim().is_empty() {
                    return Err(Error::BadAnswer(trf("no text in the answer: {answer}", &[("answer", &snippet(&v.to_string(), 200))])));
                }
                Ok(text)
            }
            _ => {
                let body = json!({
                    "model": model,
                    "messages": [
                        {"role": "system", "content": instructions},
                        {"role": "user", "content": transcript},
                    ],
                    "stream": false,
                });
                let v = Self::finish(self.authorize(self.agent.post(&self.url("chat/completions"))).send_json(&body))?;
                match v["choices"][0]["message"]["content"].as_str() {
                    Some(t) if !t.trim().is_empty() => Ok(t.to_string()),
                    _ => Err(Error::BadAnswer(trf("no text in the answer: {answer}", &[("answer", &snippet(&v.to_string(), 200))]))),
                }
            }
        }
    }

    pub fn models(&self) -> Result<Vec<String>> {
        let mut ids = Vec::new();
        let mut after: Option<String> = None;
        // the Anthropic list is paged; OpenAI-compatible servers answer in one go
        for _ in 0..10 {
            let mut req = self.agent.get(&self.url("models"));
            if self.kind == ProviderKind::Anthropic {
                req = req.query("limit", "1000");
                if let Some(a) = &after {
                    req = req.query("after_id", a);
                }
            }
            let v = Self::finish(self.authorize(req).call())?;
            let Some(data) = v["data"].as_array() else {
                return Err(Error::BadAnswer(trf("no model list: {answer}", &[("answer", &snippet(&v.to_string(), 200))])));
            };
            ids.extend(data.iter().filter_map(|m| m["id"].as_str()).map(String::from));
            match (v["has_more"].as_bool(), v["last_id"].as_str()) {
                (Some(true), Some(last)) if self.kind == ProviderKind::Anthropic => after = Some(last.to_string()),
                _ => break,
            }
        }
        Ok(ids)
    }
}

fn transport(e: ureq::Error) -> Error {
    match e {
        ureq::Error::Timeout(_) => Error::Timeout,
        ureq::Error::Io(io) if matches!(io.kind(), std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock) => {
            Error::Timeout
        }
        ureq::Error::TooManyRedirects | ureq::Error::RedirectFailed => {
            Error::Network(tr("the server redirects; NurVoice follows no redirect, enter the target url").into())
        }
        other => Error::Network(other.to_string()),
    }
}

/// The readable part of an error body: `error.message` (OpenAI, Anthropic),
/// `error` as text (Ollama), else the start of the body.
fn error_message(body: &str) -> String {
    if let Ok(v) = serde_json::from_str::<Value>(body) {
        if let Some(m) = v["error"]["message"].as_str() {
            return snippet(m, 300);
        }
        if let Some(m) = v["error"].as_str().or(v["message"].as_str()) {
            return snippet(m, 300);
        }
    }
    if body.trim().is_empty() { tr("no text").into() } else { snippet(body, 300) }
}
