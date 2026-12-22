//! Standalone semantic reranking stage for the Rust SDK for MongoDB Extensions.

mod config;
use config::Config;
use std::sync::OnceLock;

static CONFIG: OnceLock<Config> = OnceLock::new();

use bson::{Bson, Document};
use extension_sdk_mongodb::window::{WindowRow, WindowSpec};
use extension_sdk_mongodb::{ExtensionError, ExtensionResult, StageContext};
use serde::{Deserialize, Serialize};
use std::{
    io::Read,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

const WINDOW_BYTES: usize = 16 * 1024 * 1024;
const REQUEST_BYTES: usize = 8 * 1024 * 1024;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Query {
    text: String,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Paths {
    One(String),
    Many(Vec<String>),
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Args {
    query: Query,
    path: Paths,
    num_docs_to_rerank: usize,
    score_field: Option<String>,
}

impl Args {
    fn parse(doc: Document) -> Result<Self, String> {
        let args: Self = bson::from_document(doc).map_err(|e| e.to_string())?;
        if args.query.text.trim().is_empty() || !(1..=1000).contains(&args.num_docs_to_rerank) {
            return Err(
                "require non-empty query.text and numDocsToRerank between 1 and 1000".into(),
            );
        }
        if args.paths().is_empty()
            || args.paths().iter().any(|p| {
                p.split('.')
                    .any(|s| s.is_empty() || s.starts_with('$') || s.contains('\0'))
            })
        {
            return Err("path must contain valid non-empty field paths".into());
        }
        if args
            .score_field
            .as_ref()
            .is_some_and(|s| s.is_empty() || s.contains(['.', '\0']) || s.starts_with('$'))
        {
            return Err("scoreField must be a top-level field name".into());
        }
        Ok(args)
    }

    fn paths(&self) -> &[String] {
        match &self.path {
            Paths::One(path) => std::slice::from_ref(path),
            Paths::Many(paths) => paths,
        }
    }

    fn text(&self, doc: &Document) -> Result<String, String> {
        let mut text = String::new();
        for (i, path) in self.paths().iter().enumerate() {
            let mut fields = path.split('.');
            let mut value = doc.get(fields.next().unwrap());
            for field in fields {
                value = value
                    .and_then(Bson::as_document)
                    .and_then(|nested| nested.get(field));
            }
            let part = value
                .and_then(Bson::as_str)
                .ok_or_else(|| format!("missing or non-string field: {path}"))?;
            if text.len() + part.len() + usize::from(i != 0) > REQUEST_BYTES {
                return Err("rerank text exceeds request limit".into());
            }
            if i != 0 {
                text.push('\n');
            }
            text.push_str(part);
        }
        Ok(text)
    }

    fn rerank(
        &self,
        rows: Vec<WindowRow>,
        config: &Config,
        ctx: &mut impl QueryControl,
    ) -> ExtensionResult<Vec<WindowRow>> {
        ctx.check_interrupt()?;
        let mut documents = Vec::with_capacity(rows.len());
        let mut bytes = self.query.text.len();
        for row in &rows {
            let document = Document::from_reader(row.document.as_slice())
                .map_err(|e| ExtensionError::Runtime(e.to_string()))?;
            if let Some(field) = &self.score_field {
                if document.contains_key(field) {
                    return Err(ExtensionError::Runtime(format!(
                        "scoreField already exists: {field}"
                    )));
                }
            }
            let text = self.text(&document).map_err(ExtensionError::Runtime)?;
            bytes += text.len();
            if bytes > REQUEST_BYTES {
                return Err(ExtensionError::Runtime(
                    "rerank request exceeds byte limit".into(),
                ));
            }
            documents.push(text);
        }
        let timeout = next_attempt_timeout(ctx, config.timeout)?;
        let scores = request_scores(
            &config.endpoint,
            timeout,
            &self.query.text,
            &documents,
            config.model.as_deref(),
            config.token.as_deref(),
        );
        ctx.check_interrupt()?;
        let scores = scores.map_err(ExtensionError::Runtime)?;
        let mut ranked: Vec<_> = rows.into_iter().zip(scores).collect();
        ranked.sort_by(|a, b| b.1.partial_cmp(&a.1).expect("validated finite scores"));
        ranked
            .into_iter()
            .map(|(mut row, score)| {
                if let Some(field) = &self.score_field {
                    let mut doc = Document::from_reader(row.document.as_slice())
                        .map_err(|e| ExtensionError::Runtime(e.to_string()))?;
                    doc.insert(field, score);
                    row.document =
                        bson::to_vec(&doc).map_err(|e| ExtensionError::Runtime(e.to_string()))?;
                }
                Ok(row)
            })
            .collect()
    }
}

/// HTTP timeout for one rerank attempt: `max`, shortened to the time left before the query
/// deadline (`i64::MAX` means no deadline).
fn request_timeout(
    deadline_ms: Option<i64>,
    now_ms: i64,
    max: Duration,
) -> ExtensionResult<Duration> {
    let Some(deadline) = deadline_ms.filter(|d| *d != i64::MAX) else {
        return Ok(max);
    };
    let remaining = deadline.saturating_sub(now_ms);
    if remaining <= 0 {
        return Err(ExtensionError::Runtime(
            "query deadline exceeded before rerank request".into(),
        ));
    }
    Ok(max.min(Duration::from_millis(remaining as u64)))
}

trait QueryControl {
    fn check_interrupt(&mut self) -> ExtensionResult<()>;
    fn deadline_timestamp_ms(&mut self) -> ExtensionResult<Option<i64>>;
}

impl QueryControl for StageContext<'_> {
    fn check_interrupt(&mut self) -> ExtensionResult<()> {
        StageContext::check_interrupt(self)
    }

    fn deadline_timestamp_ms(&mut self) -> ExtensionResult<Option<i64>> {
        StageContext::deadline_timestamp_ms(self)
    }
}

fn next_attempt_timeout(ctx: &mut impl QueryControl, max: Duration) -> ExtensionResult<Duration> {
    ctx.check_interrupt()?;
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64);
    request_timeout(ctx.deadline_timestamp_ms()?, now_ms, max)
}

#[derive(Serialize)]
struct Request<'a> {
    query: &'a str,
    documents: &'a [String],
    #[serde(skip_serializing_if = "Option::is_none")]
    model: Option<&'a str>,
}

#[derive(Deserialize)]
struct Score {
    index: usize,
    score: f64,
}

#[derive(Deserialize)]
struct Response {
    results: Vec<Score>,
}

fn request_scores(
    endpoint: &str,
    timeout: Duration,
    query: &str,
    documents: &[String],
    model: Option<&str>,
    token: Option<&str>,
) -> Result<Vec<f64>, String> {
    let body = serde_json::to_vec(&Request {
        query,
        documents,
        model,
    })
    .map_err(|e| e.to_string())?;
    if body.len() > REQUEST_BYTES {
        return Err("encoded rerank request exceeds byte limit".into());
    }
    let agent = ureq::AgentBuilder::new()
        .timeout(timeout)
        .redirects(0)
        .build();
    let mut request = agent.post(endpoint).set("Content-Type", "application/json");
    if let Some(token) = token {
        request = request.set("Authorization", &format!("Bearer {token}"));
    }
    let response = request
        .send_bytes(&body)
        .map_err(|e| format!("rerank service: {e}"))?;
    const MAX_RESPONSE: u64 = 256 * 1024;
    let mut bytes = Vec::new();
    response
        .into_reader()
        .take(MAX_RESPONSE + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| e.to_string())?;
    if bytes.len() as u64 > MAX_RESPONSE {
        return Err("rerank response exceeds byte limit".into());
    }
    let response: Response = serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
    indexed_scores(documents.len(), response.results)
}

fn indexed_scores(n: usize, results: Vec<Score>) -> Result<Vec<f64>, String> {
    if results.len() != n {
        return Err("incorrect number of rerank scores".into());
    }
    let mut scores = vec![f64::NAN; n];
    for result in results {
        let slot = scores.get_mut(result.index).ok_or("invalid rerank index")?;
        if slot.is_finite() || !result.score.is_finite() {
            return Err("duplicate index or invalid score".into());
        }
        *slot = result.score;
    }
    Ok(scores)
}

fn window(doc: Document) -> Result<WindowSpec, String> {
    let args = Args::parse(doc)?;
    let config = CONFIG.get().ok_or("rerank configuration is unavailable")?;
    Ok(WindowSpec {
        limit: args.num_docs_to_rerank,
        max_bytes: WINDOW_BYTES,
        finish: Box::new(move |rows, ctx| args.rerank(rows, config, ctx)),
    })
}

fn initialize(raw: &[u8]) -> Result<(), String> {
    let config = Config::load(raw, |key| std::env::var(key).ok())?;
    CONFIG
        .set(config)
        .map_err(|_| "rerank configuration already initialized".into())
}

extension_sdk_mongodb::export_window_stage!("$semanticRerank", window, initialize);

#[cfg(test)]
mod tests;
