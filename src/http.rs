use anyhow::{Context, Result, anyhow, bail, ensure};
use reqwest::{
    Client, Method, StatusCode, Url,
    header::{self, HeaderMap, HeaderValue},
};
use serde_json::Value;
use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

pub(crate) const PAGE_SIZE: usize = 30;
pub(crate) const MAX_PAGES: usize = 20;
const MAX_JSON: usize = 4 * 1024 * 1024;
const MAX_CONDITIONAL: usize = 1024 * 1024;

#[derive(Clone)]
pub(crate) struct Http {
    root: Url,
    api: Url,
    client: Client,
    state: Arc<Mutex<State>>,
}

#[derive(Default)]
struct State {
    cache: VecDeque<(Url, Reply)>,
    paused_until: Option<SystemTime>,
}

#[derive(Clone)]
pub(crate) struct Reply {
    status: StatusCode,
    headers: HeaderMap,
    body: Arc<[u8]>,
}

#[derive(Debug)]
struct ApiStatus(StatusCode);

impl std::fmt::Display for ApiStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "forge returned HTTP {}", self.0)
    }
}

impl std::error::Error for ApiStatus {}

pub(crate) fn status(error: &anyhow::Error) -> Option<StatusCode> {
    error.downcast_ref::<ApiStatus>().map(|error| error.0)
}

#[derive(Clone, Copy)]
pub(crate) struct Repo<'a> {
    pub(crate) owner: &'a str,
    pub(crate) name: &'a str,
}

impl<'a> Repo<'a> {
    pub(crate) fn parse(slug: &'a str) -> Result<Self> {
        let (owner, name) = slug.split_once('/').context("repo must be owner/name")?;
        let valid = |part: &str| {
            !part.is_empty()
                && part.len() <= 100
                && !matches!(part, "." | "..")
                && part
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
        };
        ensure!(valid(owner) && valid(name), "repo must be owner/name");
        Ok(Self { owner, name })
    }
}

fn append(base: &Url, segments: &[&str]) -> Url {
    let mut url = base.clone();
    url.path_segments_mut()
        .expect("HTTP URL")
        .pop_if_empty()
        .extend(segments);
    url
}

impl Http {
    pub(crate) fn new(base: &str, token: &str) -> Result<Self> {
        let mut root = Url::parse(base).map_err(|_| anyhow!("invalid forge URL"))?;
        ensure!(
            matches!(root.scheme(), "http" | "https")
                && root.host().is_some()
                && root.username().is_empty()
                && root.password().is_none()
                && root.query().is_none()
                && root.fragment().is_none(),
            "forge URL must be an HTTP(S) origin with an optional deployment path"
        );
        if root.path().trim_end_matches('/').ends_with("/api/v1") {
            root.path_segments_mut()
                .expect("HTTP URL")
                .pop_if_empty()
                .pop()
                .pop();
        }
        let api = append(&root, &["api", "v1"]);
        ensure!(
            !token.is_empty() && token.len() <= 4096,
            "invalid forge token"
        );
        let mut auth = HeaderValue::from_str(&format!("token {token}"))
            .map_err(|_| anyhow!("invalid forge token"))?;
        auth.set_sensitive(true);
        let mut headers = HeaderMap::new();
        headers.insert(header::AUTHORIZATION, auth);
        let client = Client::builder()
            .default_headers(headers)
            .redirect(reqwest::redirect::Policy::none())
            .user_agent(concat!("feno-mcp-forgejo/", env!("CARGO_PKG_VERSION")))
            .timeout(Duration::from_secs(20))
            .build()?;
        Ok(Self {
            root,
            api,
            client,
            state: Arc::default(),
        })
    }

    pub(crate) fn api(&self, segments: &[&str]) -> Url {
        append(&self.api, segments)
    }

    pub(crate) fn repo(&self, repo: Repo<'_>, segments: &[&str]) -> Url {
        append(&self.api(&["repos", repo.owner, repo.name]), segments)
    }

    pub(crate) fn web_repo(&self, repo: Repo<'_>, segments: &[&str]) -> Url {
        append(&append(&self.root, &[repo.owner, repo.name]), segments)
    }

    pub(crate) fn pause_ms(&self) -> Option<u64> {
        self.state
            .lock()
            .expect("HTTP state")
            .paused_until
            .and_then(|until| until.duration_since(SystemTime::now()).ok())
            .map(|duration| duration.as_millis() as u64 + 1)
    }

    fn record_limit(&self, status: StatusCode, headers: &HeaderMap) {
        let now = SystemTime::now();
        let retry = header_text(headers, "retry-after").and_then(|raw| {
            raw.parse::<u64>()
                .ok()
                .map(|seconds| now + Duration::from_secs(seconds.min(86400)))
                .or_else(|| httpdate::parse_http_date(raw).ok())
        });
        let exhausted = header_text(headers, "x-ratelimit-remaining") == Some("0");
        let limited = status == StatusCode::TOO_MANY_REQUESTS || status == StatusCode::FORBIDDEN;
        let reset = (exhausted || limited)
            .then(|| {
                let seconds: u64 = header_text(headers, "x-ratelimit-reset")?.parse().ok()?;
                UNIX_EPOCH.checked_add(Duration::from_secs(seconds))
            })
            .flatten();
        let until = retry
            .into_iter()
            .chain(reset)
            .filter(|time| *time > now)
            .max()
            .or_else(|| {
                (status == StatusCode::TOO_MANY_REQUESTS || exhausted)
                    .then(|| now + Duration::from_secs(60))
            });
        if let Some(until) = until {
            let mut state = self.state.lock().expect("HTTP state");
            state.paused_until = state
                .paused_until
                .max(Some(until.min(now + Duration::from_secs(86400))));
        }
    }

    async fn request(
        &self,
        method: Method,
        url: Url,
        body: Option<&Value>,
        accept: &'static str,
        max_bytes: usize,
        conditional: bool,
    ) -> Result<Reply> {
        if conditional && self.pause_ms().is_some() {
            bail!("forge polling is rate limited");
        }
        let cached = conditional
            .then(|| {
                self.state
                    .lock()
                    .expect("HTTP state")
                    .cache
                    .iter()
                    .find(|(key, _)| key == &url)
                    .map(|(_, reply)| reply.clone())
            })
            .flatten();
        let mut req = self
            .client
            .request(method, url.clone())
            .header(header::ACCEPT, accept);
        if let Some(prior) = &cached {
            if let Some(etag) = prior.headers.get(header::ETAG) {
                req = req.header(header::IF_NONE_MATCH, etag);
            }
            if let Some(modified) = prior.headers.get(header::LAST_MODIFIED) {
                req = req.header(header::IF_MODIFIED_SINCE, modified);
            }
        }
        if let Some(body) = body {
            req = req.json(body);
        }
        let mut res = req.send().await.map_err(|err| {
            if err.is_timeout() {
                anyhow!("forge request timed out")
            } else {
                anyhow!("forge request failed")
            }
        })?;
        let status = res.status();
        let headers = res.headers().clone();
        self.record_limit(status, &headers);
        if status == StatusCode::NOT_MODIFIED
            && let Some(cached) = cached
        {
            return Ok(cached);
        }
        if !status.is_success() {
            return Err(ApiStatus(status).into());
        }
        let mut body = Vec::new();
        while let Some(chunk) = res
            .chunk()
            .await
            .map_err(|_| anyhow!("forge response interrupted"))?
        {
            ensure!(
                chunk.len() <= max_bytes - body.len(),
                "forge response exceeded {max_bytes} bytes"
            );
            body.extend_from_slice(&chunk);
        }
        let reply = Reply {
            status,
            headers,
            body: body.into(),
        };
        if conditional {
            let mut state = self.state.lock().expect("HTTP state");
            state.cache.retain(|(key, _)| key != &url);
            if reply.headers.contains_key(header::ETAG)
                || reply.headers.contains_key(header::LAST_MODIFIED)
            {
                if state.cache.len() == 64 {
                    state.cache.pop_front();
                }
                state.cache.push_back((url, reply.clone()));
            }
        }
        Ok(reply)
    }

    pub(crate) async fn get(&self, url: Url) -> Result<Value> {
        self.request(Method::GET, url, None, "application/json", MAX_JSON, false)
            .await?
            .json()
    }

    pub(crate) async fn write(&self, method: Method, url: Url, body: &Value) -> Result<Value> {
        self.request(method, url, Some(body), "application/json", MAX_JSON, false)
            .await?
            .json()
    }

    pub(crate) async fn text(&self, url: Url, max_bytes: usize) -> Result<String> {
        let reply = self
            .request(Method::GET, url, None, "text/plain, */*", max_bytes, false)
            .await?;
        ensure!(
            !header_text(&reply.headers, "content-type")
                .is_some_and(|ty| ty.starts_with("text/html")),
            "forge returned HTML instead of plain text"
        );
        Ok(String::from_utf8_lossy(&reply.body).into_owned())
    }

    pub(crate) async fn page(
        &self,
        mut url: Url,
        page: usize,
        limit: usize,
        conditional: bool,
        keys: &[&str],
    ) -> Result<(Vec<Value>, bool)> {
        url.query_pairs_mut()
            .append_pair("page", &page.to_string())
            .append_pair("limit", &limit.to_string());
        let cap = if conditional {
            MAX_CONDITIONAL
        } else {
            MAX_JSON
        };
        let reply = self
            .request(Method::GET, url, None, "application/json", cap, conditional)
            .await?;
        let value = reply.json()?;
        let total = header_text(&reply.headers, "x-total-count")
            .and_then(|raw| raw.parse::<usize>().ok())
            .or_else(|| {
                value["total_count"]
                    .as_u64()
                    .and_then(|n| usize::try_from(n).ok())
            });
        let rows = array(value, keys)?;
        let more = !rows.is_empty()
            && if let Some(link) = header_text(&reply.headers, "link") {
                link.contains("rel=\"next\"") || link.contains("rel=next")
            } else if let Some(total) = total {
                page * limit < total
            } else {
                rows.len() >= limit
            };
        Ok((rows, more))
    }
}

impl Reply {
    fn json(&self) -> Result<Value> {
        if self.status == StatusCode::NO_CONTENT {
            return Ok(Value::Null);
        }
        serde_json::from_slice(&self.body).map_err(|_| anyhow!("forge returned invalid JSON"))
    }
}

pub(crate) fn header_text<'a>(headers: &'a HeaderMap, key: &str) -> Option<&'a str> {
    headers.get(key)?.to_str().ok()
}

pub(crate) fn array(mut value: Value, keys: &[&str]) -> Result<Vec<Value>> {
    if let Value::Array(rows) = value {
        return Ok(rows);
    }
    keys.iter()
        .find_map(|key| match value.get_mut(key)?.take() {
            Value::Array(rows) => Some(rows),
            _ => None,
        })
        .context("forge returned an unexpected list")
}

pub(crate) fn query(mut url: Url, pairs: &[(&str, &str)]) -> Url {
    url.query_pairs_mut().extend_pairs(pairs);
    url
}
