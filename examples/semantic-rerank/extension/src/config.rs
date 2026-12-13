use serde::{Deserialize, Deserializer};
use std::{fs, time::Duration};

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase", deny_unknown_fields)]
struct Options {
    #[serde(deserialize_with = "present")]
    endpoint: Option<String>,
    #[serde(deserialize_with = "present")]
    model: Option<String>,
    #[serde(deserialize_with = "present")]
    timeout_ms: Option<u64>,
    #[serde(deserialize_with = "present")]
    api_key_file: Option<String>,
}

// A missing key allows fallback. An explicitly null value is a configuration error.
fn present<'de, T: Deserialize<'de>, D: Deserializer<'de>>(d: D) -> Result<Option<T>, D::Error> {
    T::deserialize(d).map(Some)
}

pub(super) struct Config {
    pub endpoint: String,
    pub model: Option<String>,
    pub timeout: Duration,
    pub token: Option<String>,
}

impl Config {
    pub fn load(raw: &[u8], env: impl Fn(&str) -> Option<String>) -> Result<Self, String> {
        let options: Options = if raw.iter().all(u8::is_ascii_whitespace) {
            Options::default()
        } else {
            serde_yaml_ng::from_slice(raw).map_err(|e| {
                // Report the location without including user-supplied values.
                format!(
                    "invalid semanticrerank extensionOptions at {:?}",
                    e.location()
                )
            })?
        };
        let endpoint = options
            .endpoint
            .or_else(|| env("RERANK_ENDPOINT"))
            .ok_or("set extensionOptions.endpoint or RERANK_ENDPOINT")?;
        let url = url::Url::parse(&endpoint).map_err(|_| "invalid rerank endpoint URL")?;
        if !matches!(url.scheme(), "http" | "https") || url.host().is_none() {
            return Err("rerank endpoint must be an HTTP(S) URL with a host".into());
        }
        let timeout_ms = match options.timeout_ms {
            Some(value) => value,
            None => env("RERANK_TIMEOUT_MS")
                .map(|v| v.parse())
                .transpose()
                .map_err(|_| "invalid RERANK_TIMEOUT_MS")?
                .unwrap_or(10000),
        };
        if timeout_ms == 0 {
            return Err("rerank timeout must be positive".into());
        }
        let model = options.model.or_else(|| env("RERANK_MODEL"));
        if model.as_ref().is_some_and(|v| v.trim().is_empty()) {
            return Err("rerank model must be non-empty".into());
        }
        let token = match options.api_key_file {
            Some(path) => {
                let contents =
                    fs::read_to_string(path).map_err(|e| format!("cannot read apiKeyFile: {e}"))?;
                Some(contents.trim_end_matches(['\r', '\n']).to_owned())
            }
            None => env("RERANK_API_KEY"),
        };
        if token
            .as_ref()
            .is_some_and(|v| v.is_empty() || v.bytes().any(|b| !b.is_ascii_graphic()))
        {
            return Err("invalid rerank bearer token".into());
        }
        Ok(Self {
            endpoint,
            model,
            timeout: Duration::from_millis(timeout_ms),
            token,
        })
    }
}
