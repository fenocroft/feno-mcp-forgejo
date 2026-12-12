mod ci;
mod contract;
mod events;
mod http;
mod output;

use anyhow::{Context, Result, bail, ensure};
use http::{Http, MAX_PAGES, PAGE_SIZE, Repo, query, status};
use output::{TEXT_LIMIT, bounded, cell, list, markdown, names, text};
use reqwest::{Method, StatusCode};
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::{Value, json};
use std::fmt::Write;
use tokio::sync::Mutex;

pub struct Forgejo {
    http: Http,
    pr_writes: Mutex<()>,
    cursors: feno_plugin_sdk::events::CursorCodec,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct IssueArgs {
    repo: String,
    number: u64,
    #[serde(default)]
    include_comments: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SearchArgs {
    repo: Option<String>,
    query: Option<String>,
    state: Option<String>,
    #[serde(default)]
    labels: Vec<String>,
    assignee: Option<String>,
    limit: Option<usize>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PrArgs {
    repo: String,
    number: u64,
    #[serde(default = "yes")]
    include_files: bool,
}

fn yes() -> bool {
    true
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DiffArgs {
    repo: String,
    number: u64,
    path_glob: Option<String>,
    max_bytes: Option<usize>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CommentArgs {
    repo: String,
    number: u64,
    body: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UpsertArgs {
    repo: String,
    head: String,
    base: String,
    title: String,
    body: String,
    draft: Option<bool>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReviewArgs {
    repo: String,
    number: u64,
    commit_sha: String,
    event: ReviewEvent,
    body: String,
    #[serde(default)]
    inline_comments: Vec<InlineComment>,
}

#[derive(Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
enum ReviewEvent {
    Comment,
    Approve,
    RequestChanges,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct InlineComment {
    path: String,
    line: u64,
    body: String,
}

fn args<T: DeserializeOwned>(value: Value) -> Result<T> {
    ensure!(value.is_object(), "tool arguments must be an object");
    // Do not echo attacker-controlled values from serde's type/enum error messages.
    serde_json::from_value(value)
        .map_err(|_| anyhow::anyhow!("arguments do not match the tool schema"))
}

fn number(value: u64) -> Result<String> {
    ensure!(
        (1..=i64::MAX as u64).contains(&value),
        "expected a positive forge number"
    );
    Ok(value.to_string())
}

pub(crate) fn id(value: &Value, key: &str) -> Option<u64> {
    value[key]
        .as_u64()
        .filter(|n| (1..=i64::MAX as u64).contains(n))
}

fn checked(value: &str, max: usize, kind: &'static str) -> Result<()> {
    ensure!(
        !value.trim().is_empty() && value.len() <= max && !value.chars().any(char::is_control),
        "invalid {kind}"
    );
    Ok(())
}

fn body(value: &str) -> Result<()> {
    ensure!(
        value.len() <= 64 * 1024 && !value.contains('\0'),
        "invalid body"
    );
    Ok(())
}

pub(crate) fn draft(pr: &Value) -> bool {
    pr["draft"]
        .as_bool()
        .unwrap_or_else(|| draft_prefix(text(pr, "title")).is_some())
}

fn draft_prefix(title: &str) -> Option<usize> {
    ["WIP:", "[WIP]", "Draft:", "[Draft]"]
        .iter()
        .find_map(|prefix| {
            title
                .get(..prefix.len())
                .filter(|start| start.eq_ignore_ascii_case(prefix))
                .map(|start| start.len())
        })
}

fn user(value: &Value) -> &str {
    text(&value["user"], "login")
}

fn assignees(value: &Value) -> String {
    let names = names(value, "assignees", "login");
    if names.is_empty() {
        cell(text(&value["assignee"], "login"))
    } else {
        names
    }
}

fn receipt(value: &Value) -> Value {
    json!({"id": id(value, "id"), "number": id(value, "number"), "url": cell(text(value, "html_url"))})
}

impl Forgejo {
    pub fn new(url: &str, token: &str) -> Result<Self> {
        use sha2::{Digest, Sha256};
        let key =
            Sha256::digest([b"feno-forgejo-events-v1\0".as_slice(), token.as_bytes()].concat());
        Ok(Self {
            http: Http::new(url, token)?,
            pr_writes: Mutex::new(()),
            cursors: feno_plugin_sdk::events::CursorCodec::new(key)?.scoped(url),
        })
    }

    pub fn from_env() -> Result<Self> {
        fn config(primary: &str, fallback: &str) -> Result<String> {
            [primary, fallback]
                .into_iter()
                .find_map(|key| {
                    std::env::var(key)
                        .ok()
                        .filter(|value| !value.trim().is_empty())
                })
                .with_context(|| format!("set {primary} (or {fallback})"))
        }
        Self::new(
            &config("FORGEJO_URL", "GITEA_URL")?,
            &config("FORGEJO_TOKEN", "GITEA_TOKEN")?,
        )
    }

    pub fn tools() -> Vec<Value> {
        contract::tools()
    }

    pub async fn call_tool(&self, name: &str, value: Value) -> Result<Value> {
        let output = match name {
            "get_issue" => self.get_issue(args(value)?).await?,
            "search_issues" => self.search_issues(args(value)?).await?,
            "get_pr" => self.get_pr(args(value)?).await?,
            "get_pr_diff" => self.get_pr_diff(args(value)?).await?,
            "get_ci_logs" => self.get_ci_logs(args(value)?).await?,
            "post_comment" => return self.post_comment(args(value)?).await,
            "create_or_update_pr" => return self.upsert_pr(args(value)?).await,
            "submit_pr_review" => return self.review(args(value)?).await,
            _ => bail!("unknown forge tool"),
        };
        Ok(Value::String(bounded(output, TEXT_LIMIT)))
    }

    async fn get_issue(&self, args: IssueArgs) -> Result<String> {
        let repo = Repo::parse(&args.repo)?;
        let n = number(args.number)?;
        let issue = self.http.get(self.http.repo(repo, &["issues", &n])).await?;
        let mut out = format!(
            "# #{n} {}\nState: {} | Author: {} | Updated: {}\nLabels: {}\nAssignees: {}\n\n{}\n",
            cell(text(&issue, "title")),
            cell(text(&issue, "state")),
            cell(user(&issue)),
            cell(text(&issue, "updated_at")),
            names(&issue, "labels", "name"),
            assignees(&issue),
            markdown(text(&issue, "body"), 12 * 1024)
        );
        if args.include_comments {
            let count = issue["comments"].as_u64().unwrap_or(0);
            let comments_url = self.http.repo(repo, &["issues", &n, "comments"]);
            // Current API versions may return the entire bounded list; older ones paginate oldest first.
            let page = usize::try_from(count.div_ceil(PAGE_SIZE as u64))
                .unwrap_or(1)
                .max(1);
            let (mut comments, _) = self
                .http
                .page(comments_url.clone(), 1, PAGE_SIZE, false, &[])
                .await?;
            if comments.len() == PAGE_SIZE && page > 1 {
                let (last, _) = self
                    .http
                    .page(comments_url.clone(), page, PAGE_SIZE, false, &[])
                    .await?;
                if last.len() < 10 {
                    (comments, _) = self
                        .http
                        .page(comments_url, page - 1, PAGE_SIZE, false, &[])
                        .await?;
                    comments.extend(last);
                } else {
                    comments = last;
                }
            }
            comments.sort_by_key(|row| (text(row, "created_at").to_owned(), id(row, "id")));
            if !comments.is_empty() {
                out.push_str("\n## Latest comments\n");
            }
            for comment in comments.iter().rev().take(10).rev() {
                writeln!(
                    out,
                    "- **{}** ({}): {}",
                    cell(user(comment)),
                    cell(text(comment, "created_at")),
                    markdown(text(comment, "body"), 1800)
                )
                .unwrap();
            }
        }
        Ok(out)
    }

    async fn search_issues(&self, args: SearchArgs) -> Result<String> {
        ensure!(args.limit != Some(0), "limit must be positive");
        let limit = args.limit.unwrap_or(20).min(30);
        let state = args.state.as_deref().unwrap_or("all");
        ensure!(
            matches!(state, "all" | "open" | "closed"),
            "state must be open, closed, or all"
        );
        let repo = args.repo.as_deref().map(Repo::parse).transpose()?;
        let mut url = repo.map_or_else(
            || self.http.api(&["repos", "issues", "search"]),
            |repo| self.http.repo(repo, &["issues"]),
        );
        url = query(url, &[("state", state), ("type", "issues")]);
        if let Some(search) = args.query.as_deref().filter(|q| !q.is_empty()) {
            checked(search, 500, "query")?;
            url = query(url, &[("q", search)]);
        }
        ensure!(args.labels.len() <= 30, "too many labels");
        for label in &args.labels {
            checked(label, 128, "label")?;
        }
        // Leading '-' and the names containing ',' are meaningful to the forge filter.
        if !args.labels.is_empty()
            && args
                .labels
                .iter()
                .all(|s| !s.starts_with('-') && !s.contains(','))
        {
            url = query(url, &[("labels", &args.labels.join(","))]);
        }
        if let Some(assignee) = &args.assignee {
            checked(assignee, 100, "assignee")?;
            if repo.is_some() {
                url = query(url, &[("assigned_by", assignee)]);
            }
        }
        let mut out =
            "| Issue | State | Labels | Title | Updated |\n|---|---|---|---|---|\n".to_owned();
        let mut seen = 0;
        let mut more = false;
        for page in 1..=MAX_PAGES {
            let (rows, has_next) = self
                .http
                .page(url.clone(), page, PAGE_SIZE, false, &[])
                .await?;
            more = has_next;
            for row in rows {
                let Some(n) = id(&row, "number") else {
                    continue;
                };
                if !row["pull_request"].is_null()
                    || !args.labels.iter().all(|label| {
                        list(&row, "labels")
                            .iter()
                            .any(|entry| text(entry, "name").eq_ignore_ascii_case(label))
                    })
                    || args.assignee.as_ref().is_some_and(|assignee| {
                        !text(&row["assignee"], "login").eq_ignore_ascii_case(assignee)
                            && !list(&row, "assignees")
                                .iter()
                                .any(|entry| text(entry, "login").eq_ignore_ascii_case(assignee))
                    })
                {
                    continue;
                }
                let repo_name = cell(text(&row["repository"], "full_name"));
                let prefix = if repo.is_none() {
                    repo_name.as_str()
                } else {
                    ""
                };
                writeln!(
                    out,
                    "| {prefix}#{n} | {} | {} | {} | {} |",
                    cell(text(&row, "state")),
                    cell(&names(&row, "labels", "name")),
                    cell(text(&row, "title")),
                    cell(text(&row, "updated_at"))
                )
                .unwrap();
                seen += 1;
                if seen == limit {
                    return Ok(out);
                }
            }
            if !more {
                break;
            }
        }
        if seen == 0 {
            out.push_str("\nNo matching issues.");
        }
        if more {
            out.push_str("\n[Search stopped at the upstream page limit.]");
        }
        Ok(out)
    }

    async fn get_pr(&self, args: PrArgs) -> Result<String> {
        let repo = Repo::parse(&args.repo)?;
        let n = number(args.number)?;
        let pr = self.http.get(self.http.repo(repo, &["pulls", &n])).await?;
        let mut out = format!(
            "# PR #{n} {}\nAuthor: {} | State: {} | Draft: {} | Mergeable: {}\nBase: {} ({})\nHead: {} ({})\nRequested reviewers: {}\n\n{}\n",
            cell(text(&pr, "title")),
            cell(user(&pr)),
            cell(text(&pr, "state")),
            draft(&pr),
            pr["mergeable"]
                .as_bool()
                .map_or("unknown", |ok| if ok { "true" } else { "false" }),
            cell(text(&pr["base"], "ref")),
            cell(text(&pr["base"], "sha")),
            cell(text(&pr["head"], "ref")),
            cell(text(&pr["head"], "sha")),
            names(&pr, "requested_reviewers", "login"),
            markdown(text(&pr, "body"), 8192)
        );
        if args.include_files {
            let (files, more) = self
                .http
                .page(
                    self.http.repo(repo, &["pulls", &n, "files"]),
                    1,
                    PAGE_SIZE,
                    false,
                    &[],
                )
                .await?;
            out.push_str("\n## Changed files\n");
            for file in files {
                writeln!(
                    out,
                    "- {} ({}, +{}/-{})",
                    cell(text(&file, "filename")),
                    cell(text(&file, "status")),
                    file["additions"].as_u64().unwrap_or_default(),
                    file["deletions"].as_u64().unwrap_or_default()
                )
                .unwrap();
            }
            if more {
                out.push_str("[More files omitted; use get_pr_diff for a specific path.]\n");
            }
        }
        let (reviews, more) = self
            .http
            .page(
                self.http.repo(repo, &["pulls", &n, "reviews"]),
                1,
                PAGE_SIZE,
                false,
                &[],
            )
            .await?;
        out.push_str("\n## Review state and threads\n");
        let mut thread_requests = 0;
        for review in reviews {
            writeln!(
                out,
                "- {}: {}{} — {}",
                cell(user(&review)),
                cell(text(&review, "state")),
                if review["dismissed"] == true {
                    " (dismissed)"
                } else if review["stale"] == true {
                    " (stale)"
                } else {
                    ""
                },
                markdown(text(&review, "body"), 1200)
            )
            .unwrap();
            if review["comments_count"].as_u64().unwrap_or_default() > 0
                && let Some(review_id) = id(&review, "id")
            {
                if thread_requests >= 10 || out.len() >= TEXT_LIMIT {
                    continue;
                }
                thread_requests += 1;
                let comments = self
                    .http
                    .get(self.http.repo(
                        repo,
                        &["pulls", &n, "reviews", &review_id.to_string(), "comments"],
                    ))
                    .await?;
                let comments = http::array(comments, &[])?;
                for comment in comments.iter().take(10) {
                    let line = id(comment, "position").or_else(|| id(comment, "original_position"));
                    writeln!(
                        out,
                        "  - {}:{} — {}: {}",
                        cell(text(comment, "path")),
                        line.unwrap_or_default(),
                        cell(user(comment)),
                        markdown(text(comment, "body"), 1000)
                    )
                    .unwrap();
                }
                if comments.len() > 10 {
                    out.push_str("  - [More thread comments omitted.]\n");
                }
            }
        }
        if more || thread_requests >= 10 {
            out.push_str("[Review output is limited to a bounded sample.]\n");
        }
        Ok(out)
    }

    async fn get_pr_diff(&self, args: DiffArgs) -> Result<String> {
        ensure!(args.max_bytes != Some(0), "max_bytes must be positive");
        let repo = Repo::parse(&args.repo)?;
        let n = number(args.number)?;
        let glob = args
            .path_glob
            .as_deref()
            .map(|pattern| {
                checked(pattern, 512, "path_glob")?;
                output::matcher(pattern).map_err(|_| anyhow::anyhow!("invalid path_glob"))
            })
            .transpose()?;
        let url = self.http.repo(repo, &["pulls", &format!("{n}.diff")]);
        let raw = self
            .http
            .text(query(url, &[("binary", "false")]), 16 * 1024 * 1024)
            .await?;
        Ok(output::diff(
            &raw,
            glob.as_ref(),
            args.max_bytes.unwrap_or(32 * 1024).min(TEXT_LIMIT),
        ))
    }

    async fn post_comment(&self, args: CommentArgs) -> Result<Value> {
        let repo = Repo::parse(&args.repo)?;
        let n = number(args.number)?;
        body(&args.body)?;
        ensure!(!args.body.trim().is_empty(), "comment body is empty");
        let result = self
            .http
            .write(
                Method::POST,
                self.http.repo(repo, &["issues", &n, "comments"]),
                &json!({"body": args.body}),
            )
            .await?;
        Ok(receipt(&result))
    }

    async fn matching_pr(&self, repo: Repo<'_>, head: &str, base: &str) -> Result<Option<Value>> {
        let (owner, head_ref) = head.split_once(':').unwrap_or((repo.owner, head));
        let url = query(
            self.http.repo(repo, &["pulls"]),
            &[("state", "open"), ("base", base)],
        );
        for page in 1..=MAX_PAGES {
            let (prs, more) = self
                .http
                .page(url.clone(), page, PAGE_SIZE, false, &[])
                .await?;
            if let Some(pr) = prs.into_iter().find(|pr| {
                let source = &pr["head"];
                let head_owner = text(&source["repo"]["owner"], "login");
                let owner_matches = if head_owner.is_empty() {
                    text(source, "label")
                        .split_once(':')
                        .is_some_and(|(login, _)| login.eq_ignore_ascii_case(owner))
                        || (id(source, "repo_id").is_some()
                            && id(source, "repo_id") == id(&pr["base"], "repo_id")
                            && owner.eq_ignore_ascii_case(repo.owner))
                } else {
                    head_owner.eq_ignore_ascii_case(owner)
                };
                owner_matches && text(source, "ref") == head_ref && text(&pr["base"], "ref") == base
            }) {
                return Ok(Some(pr));
            }
            if !more {
                return Ok(None);
            }
        }
        bail!("could not establish whether a matching PR exists within the upstream page limit")
    }

    async fn upsert_pr(&self, args: UpsertArgs) -> Result<Value> {
        let repo = Repo::parse(&args.repo)?;
        checked(&args.head, 512, "head ref")?;
        checked(&args.base, 512, "base ref")?;
        checked(&args.title, 255, "title")?;
        body(&args.body)?;
        let _write = self.pr_writes.lock().await;
        let mut existing = self.matching_pr(repo, &args.head, &args.base).await?;
        let title = |existing: Option<&Value>| -> Result<String> {
            let title = match args.draft {
                Some(true) => {
                    let bare = draft_prefix(&args.title)
                        .map_or(args.title.as_str(), |i| args.title[i..].trim_start());
                    format!("WIP: {bare}")
                }
                Some(false) => draft_prefix(&args.title)
                    .map_or(args.title.as_str(), |i| args.title[i..].trim_start())
                    .into(),
                None if existing.is_some_and(draft) && draft_prefix(&args.title).is_none() => {
                    let prefix = existing
                        .map(|pr| text(pr, "title"))
                        .and_then(|title| draft_prefix(title).map(|len| &title[..len]))
                        .unwrap_or("WIP:");
                    format!("{prefix} {}", args.title)
                }
                None => args.title.clone(),
            };
            checked(&title, 255, "title")?;
            Ok(title)
        };
        if existing.is_none() {
            let create = self.http.write(Method::POST, self.http.repo(repo, &["pulls"]),
                &json!({"head": args.head, "base": args.base, "title": title(None)?, "body": args.body})).await;
            match create {
                Ok(pr) => return Ok(json!({"created": true, "pr": receipt(&pr)})),
                Err(err)
                    if matches!(
                        status(&err),
                        Some(StatusCode::CONFLICT | StatusCode::UNPROCESSABLE_ENTITY)
                    ) =>
                {
                    existing = self.matching_pr(repo, &args.head, &args.base).await?;
                    if existing.is_none() {
                        return Err(err);
                    }
                }
                Err(err) => return Err(err),
            }
        }
        let pr = existing.expect("existing PR or successful create returned");
        let n = id(&pr, "number")
            .context("forge returned a PR without a number")?
            .to_string();
        let title = title(Some(&pr))?;
        let result = if text(&pr, "title") == title && text(&pr, "body") == args.body {
            pr
        } else {
            self.http
                .write(
                    Method::PATCH,
                    self.http.repo(repo, &["pulls", &n]),
                    &json!({"title": title, "body": args.body}),
                )
                .await?
        };
        Ok(json!({"created": false, "pr": receipt(&result)}))
    }

    async fn review(&self, args: ReviewArgs) -> Result<Value> {
        let repo = Repo::parse(&args.repo)?;
        let n = number(args.number)?;
        ensure!(
            matches!(args.commit_sha.len(), 40 | 64)
                && args.commit_sha.bytes().all(|b| b.is_ascii_hexdigit()),
            "commit_sha must be a full commit SHA"
        );
        body(&args.body)?;
        ensure!(args.inline_comments.len() <= 50, "too many inline comments");
        let mut comments = Vec::new();
        let mut content_bytes = args.body.len();
        for inline in args.inline_comments {
            checked(&inline.path, 4096, "inline path")?;
            ensure!(
                !inline
                    .path
                    .split('/')
                    .any(|part| matches!(part, "" | "." | "..")),
                "invalid inline path"
            );
            number(inline.line)?;
            body(&inline.body)?;
            ensure!(
                !inline.body.trim().is_empty(),
                "inline comment body is empty"
            );
            content_bytes += inline.body.len() + inline.path.len();
            ensure!(content_bytes <= 128 * 1024, "review is too large");
            comments.push(json!({"path": inline.path, "new_position": inline.line, "old_position": 0, "body": inline.body}));
        }
        let event = match args.event {
            ReviewEvent::Comment => "COMMENT",
            ReviewEvent::Approve => "APPROVED",
            ReviewEvent::RequestChanges => "REQUEST_CHANGES",
        };
        let result = self.http.write(Method::POST, self.http.repo(repo, &["pulls", &n, "reviews"]),
            &json!({"commit_id": args.commit_sha, "event": event, "body": args.body, "comments": comments})).await?;
        Ok(json!({
            "id": id(&result, "id"),
            "state": cell(text(&result, "state")),
            "commit_sha": cell(text(&result, "commit_id"))
        }))
    }
}

#[async_trait::async_trait]
impl feno_plugin_sdk::ToolPlugin for Forgejo {
    fn tools(&self) -> Vec<Value> {
        Self::tools()
    }

    async fn call(&self, name: &str, arguments: Value) -> Result<Value> {
        self.call_tool(name, arguments).await
    }
}
