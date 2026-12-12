use crate::{
    Forgejo, checked,
    ci::{actions_unavailable, completed, failed, run_ref, run_sha, state},
    draft,
    http::{PAGE_SIZE, Repo, query},
    id,
    output::{cell, text},
    user,
};
use anyhow::Result;
use feno_plugin_sdk::events::{
    CursorCodec, EventDescriptor, EventOccurrence, EventsPollPage, McpEventDeliveryMode,
    Sep3415Error, Sep3415EventSource, now_ms,
};
use reqwest::Url;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use time::{
    OffsetDateTime, UtcOffset, format_description::well_known::Rfc3339, macros::format_description,
};

const DESCRIPTORS: [(&str, &str, &[&str]); 4] = [
    (
        "issue.updated",
        "An issue was created or updated.",
        &["label", "assignee", "state"],
    ),
    (
        "pull_request.updated",
        "A pull request was created or updated.",
        &["base_branch", "ignore_drafts"],
    ),
    (
        "pull_request.review_submitted",
        "A pull request review was submitted.",
        &["author", "state"],
    ),
    (
        "action_run.completed",
        "An Actions workflow run completed.",
        &["workflow", "branch", "head_sha", "conclusion"],
    ),
];
const EVENT_PAGES: usize = 4;
const MAX_TIES: usize = 256;

#[derive(Deserialize, Serialize)]
struct Filter {
    repo: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    assignee: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    state: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    base_branch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    ignore_drafts: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    author: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    workflow: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    branch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    head_sha: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    conclusion: Option<String>,
}

impl Filter {
    fn parse(value: &Value, keys: &[&str]) -> Result<Self, Sep3415Error> {
        let invalid = || Sep3415Error::invalid_params("invalid Forgejo event filter");
        let object = value.as_object().ok_or_else(invalid)?;
        for (key, value) in object {
            if key != "repo" && !keys.contains(&key.as_str()) {
                return Err(invalid());
            }
            if key == "ignore_drafts" {
                if !value.is_boolean() {
                    return Err(invalid());
                }
            } else {
                checked(value.as_str().ok_or_else(invalid)?, 512, "event filter")
                    .map_err(|_| invalid())?;
            }
        }
        serde_json::from_value(value.clone()).map_err(|_| invalid())
    }
}

#[derive(Default)]
struct Snapshot {
    events: Vec<(u64, EventOccurrence)>,
    truncated: bool,
}

fn time(value: &Value, keys: &[&str]) -> Option<OffsetDateTime> {
    keys.iter().find_map(|key| {
        let value = &value[key];
        let date = match value.as_i64() {
            Some(stamp) if stamp > 100_000_000_000 => {
                OffsetDateTime::from_unix_timestamp_nanos(i128::from(stamp) * 1_000_000).ok()?
            }
            Some(stamp) => OffsetDateTime::from_unix_timestamp(stamp).ok()?,
            None => OffsetDateTime::parse(value.as_str()?, &Rfc3339).ok()?,
        };
        (date.unix_timestamp() > 0).then_some(date)
    })
}

fn event_timestamp(timestamp: OffsetDateTime) -> String {
    // Preserve the existing UTC spelling because it is part of the event ID.
    let format = match timestamp.nanosecond() {
        0 => format_description!("[year]-[month]-[day]T[hour]:[minute]:[second]Z"),
        ns if ns.is_multiple_of(1_000_000) => {
            format_description!(
                "[year]-[month]-[day]T[hour]:[minute]:[second].[subsecond digits:3]Z"
            )
        }
        ns if ns.is_multiple_of(1_000) => {
            format_description!(
                "[year]-[month]-[day]T[hour]:[minute]:[second].[subsecond digits:6]Z"
            )
        }
        _ => format_description!(
            "[year]-[month]-[day]T[hour]:[minute]:[second].[subsecond digits:9]Z"
        ),
    };
    timestamp
        .to_offset(UtcOffset::UTC)
        .format(format)
        .expect("date and time components are present")
}

#[cfg(test)]
mod tests {
    use super::{event_timestamp, time};
    use serde_json::json;

    #[test]
    fn preserves_event_timestamp_spelling_for_stable_ids() {
        for (raw, expected) in [
            (json!(1_700_000_000), "2023-11-14T22:13:20Z"),
            (json!(1_700_000_000_100_i64), "2023-11-14T22:13:20.100Z"),
            (
                json!("2023-11-15T00:13:20.1+02:00"),
                "2023-11-14T22:13:20.100Z",
            ),
            (
                json!("2023-11-14T22:13:20.1234Z"),
                "2023-11-14T22:13:20.123400Z",
            ),
            (
                json!("2023-11-14T22:13:20.1234567Z"),
                "2023-11-14T22:13:20.123456700Z",
            ),
        ] {
            let timestamp = time(&json!({"updated_at": raw}), &["updated_at"]).unwrap();
            assert_eq!(event_timestamp(timestamp), expected);
        }
    }
}

fn matches_filter(filter: Option<&str>, actual: &str) -> bool {
    filter.is_none_or(|wanted| wanted.eq_ignore_ascii_case(actual))
}

fn legacy_runs(tasks: Vec<Value>) -> Vec<Value> {
    let mut latest = BTreeMap::<_, Value>::new();
    for task in tasks {
        let Some(run) = id(&task, "run_number") else {
            continue;
        };
        let key = (run, text(&task, "name").to_owned());
        if latest
            .get(&key)
            .is_none_or(|old| id(&task, "id") > id(old, "id"))
        {
            latest.insert(key, task);
        }
    }
    let mut groups = BTreeMap::<u64, Vec<&Value>>::new();
    for ((run, _), task) in &latest {
        groups.entry(*run).or_default().push(task);
    }
    groups
        .into_iter()
        .filter_map(|(run, tasks)| {
            if !tasks.iter().all(|task| completed(task)) {
                return None;
            }
            let latest = tasks
                .iter()
                .max_by_key(|task| time(task, &["updated_at"]))?;
            let mut run_row = (**latest).clone();
            run_row["id"] = json!(run);
            run_row["status"] = json!(if tasks.iter().any(|task| failed(task)) {
                "failure"
            } else if tasks.iter().any(|task| state(task) == "cancelled") {
                "cancelled"
            } else if tasks.iter().all(|task| state(task) == "skipped") {
                "skipped"
            } else {
                "success"
            });
            Some(run_row)
        })
        .collect()
}

impl Snapshot {
    fn push(&mut self, name: &str, timestamp: OffsetDateTime, data: Value, identity: &Value) {
        let timestamp_ms = (timestamp.unix_timestamp_nanos() / 1_000_000) as u64;
        let timestamp = event_timestamp(timestamp);
        let fingerprint =
            Sha256::digest(json!([name, data["repo"], timestamp, identity]).to_string());
        let event_id = format!("{fingerprint:x}");
        self.events.push((
            timestamp_ms,
            EventOccurrence {
                event_id: event_id[..24].into(),
                name: name.into(),
                timestamp,
                data,
                cursor: None,
            },
        ));
    }
}

#[derive(Default)]
struct Watermark {
    ts: u64,
    seen: BTreeSet<String>,
}

impl Watermark {
    fn read(codec: &CursorCodec, cursor: &str) -> Result<Self, Sep3415Error> {
        let cursor = codec.decode(cursor)?;
        let seen: BTreeSet<_> = cursor
            .last_id
            .split(',')
            .filter(|id| !id.is_empty())
            .map(str::to_owned)
            .collect();
        if seen.len() > MAX_TIES
            || seen
                .iter()
                .any(|id| id.len() != 24 || !id.bytes().all(|b| b.is_ascii_hexdigit()))
        {
            return Err(Sep3415Error::InvalidCursor);
        }
        Ok(Self {
            ts: cursor.ts_ms,
            seen,
        })
    }

    fn encode(&self, codec: &CursorCodec) -> Result<String, Sep3415Error> {
        codec.encode(
            self.ts,
            &self
                .seen
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>()
                .join(","),
        )
    }

    fn includes(&self, ts: u64, id: &str) -> bool {
        ts < self.ts || (ts == self.ts && self.seen.contains(id))
    }

    fn insert(&mut self, ts: u64, id: String) -> bool {
        if ts > self.ts {
            self.ts = ts;
            self.seen.clear();
        }
        if ts == self.ts && self.seen.len() < MAX_TIES {
            self.seen.insert(id);
            true
        } else {
            false
        }
    }
}

impl Forgejo {
    async fn event_rows(
        &self,
        url: Url,
        pages: usize,
        size: usize,
        keys: &[&str],
    ) -> Result<(Vec<Value>, bool)> {
        let mut rows = Vec::new();
        for page in 1..=pages {
            let (entries, more) = self.http.page(url.clone(), page, size, true, keys).await?;
            rows.extend(entries);
            if !more {
                return Ok((rows, false));
            }
        }
        Ok((rows, true))
    }

    async fn snapshot(
        &self,
        event: &str,
        repo: Repo<'_>,
        filter: &Filter,
        lower_bound: u64,
    ) -> Result<Snapshot> {
        let mut result = Snapshot::default();
        let repo_slug = &filter.repo;
        match event {
            "issue.updated" => {
                let state = filter
                    .state
                    .as_deref()
                    .filter(|state| matches!(*state, "open" | "closed"))
                    .unwrap_or("all");
                // Use a coarse overlapping window to keep the URL and its validators stable
                // across idle polls, including on versions that sort issues by creation.
                let since_ms = (lower_bound / 3_600_000 * 3_600_000).saturating_sub(3_600_000);
                let since = OffsetDateTime::from_unix_timestamp((since_ms / 1_000) as i64)
                    .unwrap_or(OffsetDateTime::UNIX_EPOCH)
                    .format(format_description!(
                        "[year]-[month]-[day]T[hour]:[minute]:[second]+00:00"
                    ))
                    .expect("date and time components are present");
                let url = query(
                    self.http.repo(repo, &["issues"]),
                    &[
                        ("state", state),
                        ("type", "issues"),
                        ("sort", "recentupdate"),
                        ("since", &since),
                    ],
                );
                let (rows, truncated) = self.event_rows(url, EVENT_PAGES, PAGE_SIZE, &[]).await?;
                result.truncated = truncated;
                for row in rows {
                    let Some(n) = id(&row, "number") else {
                        continue;
                    };
                    let Some(ts) = time(&row, &["updated_at", "created_at"]) else {
                        continue;
                    };
                    if !row["pull_request"].is_null()
                        || !matches_filter((state != "all").then_some(state), text(&row, "state"))
                        || filter.label.as_deref().is_some_and(|label| {
                            !crate::output::list(&row, "labels")
                                .iter()
                                .any(|entry| text(entry, "name").eq_ignore_ascii_case(label))
                        })
                        || filter.assignee.as_deref().is_some_and(|assignee| {
                            !text(&row["assignee"], "login").eq_ignore_ascii_case(assignee)
                                && !crate::output::list(&row, "assignees")
                                    .iter()
                                    .any(|u| text(u, "login").eq_ignore_ascii_case(assignee))
                        })
                    {
                        continue;
                    }
                    let data = json!({"repo": repo_slug, "number": n, "title": cell(text(&row, "title")),
                        "state": cell(text(&row, "state")), "url": cell(text(&row, "html_url")),
                        "labels": crate::output::names(&row, "labels", "name"), "assignees": crate::assignees(&row)});
                    result.push(
                        event,
                        ts,
                        data,
                        &json!([
                            n,
                            row["title"],
                            row["body"],
                            row["state"],
                            row["labels"],
                            row["assignees"],
                            row["comments"]
                        ]),
                    );
                }
            }
            "pull_request.updated" | "pull_request.review_submitted" => {
                let review_event = event == "pull_request.review_submitted";
                let url = query(
                    self.http.repo(repo, &["pulls"]),
                    &[("state", "all"), ("sort", "recentupdate")],
                );
                let (pages, size) = if review_event {
                    (2, 15)
                } else {
                    (EVENT_PAGES, PAGE_SIZE)
                };
                let (rows, truncated) = self.event_rows(url, pages, size, &[]).await?;
                let mut prs = BTreeSet::new();
                result.truncated = truncated;
                for pr in rows {
                    let Some(n) = id(&pr, "number").filter(|n| prs.insert(*n)) else {
                        continue;
                    };
                    if review_event {
                        let url = self.http.repo(repo, &["pulls", &n.to_string(), "reviews"]);
                        let (reviews, truncated) = self.event_rows(url, 2, PAGE_SIZE, &[]).await?;
                        result.truncated |= truncated;
                        for review in reviews {
                            let Some(review_id) = id(&review, "id") else {
                                continue;
                            };
                            let review_state = text(&review, "state");
                            let Some(ts) = time(&review, &["submitted_at"]) else {
                                continue;
                            };
                            if !matches!(review_state, "APPROVED" | "COMMENT" | "REQUEST_CHANGES")
                                || !matches_filter(filter.author.as_deref(), user(&review))
                                || !matches_filter(filter.state.as_deref(), review_state)
                            {
                                continue;
                            }
                            let data = json!({"repo": repo_slug, "number": n, "review_id": review_id,
                                "author": cell(user(&review)), "state": review_state,
                                "commit_sha": cell(text(&review, "commit_id")), "url": cell(text(&review, "html_url"))});
                            result.push(event, ts, data, &json!([n, review_id]));
                        }
                    } else {
                        let Some(ts) = time(&pr, &["updated_at", "created_at"]) else {
                            continue;
                        };
                        let base = text(&pr["base"], "ref");
                        let is_draft = draft(&pr);
                        if !filter
                            .base_branch
                            .as_deref()
                            .is_none_or(|branch| branch == base)
                            || (filter.ignore_drafts.unwrap_or(false) && is_draft)
                        {
                            continue;
                        }
                        let head_sha = text(&pr["head"], "sha");
                        let data = json!({"repo": repo_slug, "number": n, "title": cell(text(&pr, "title")),
                            "state": cell(text(&pr, "state")), "draft": is_draft, "base_branch": cell(base),
                            "head_sha": cell(head_sha), "url": cell(text(&pr, "html_url"))});
                        result.push(
                            event,
                            ts,
                            data,
                            &json!([
                                n,
                                pr["title"],
                                pr["body"],
                                pr["state"],
                                is_draft,
                                base,
                                head_sha
                            ]),
                        );
                    }
                }
            }
            "action_run.completed" => {
                let url = self.http.repo(repo, &["actions", "runs"]);
                let keys = &["workflow_runs", "runs"];
                let (rows, truncated) =
                    match self.event_rows(url, EVENT_PAGES, PAGE_SIZE, keys).await {
                        Ok(result) => result,
                        Err(err) if actions_unavailable(&err) => {
                            let url = self.http.repo(repo, &["actions", "tasks"]);
                            match self.event_rows(url, EVENT_PAGES, PAGE_SIZE, keys).await {
                                Ok((tasks, truncated)) => (legacy_runs(tasks), truncated),
                                Err(err) if actions_unavailable(&err) => return Ok(result),
                                Err(err) => return Err(err),
                            }
                        }
                        Err(err) => return Err(err),
                    };
                result.truncated = truncated;
                for run in rows {
                    let Some(run_id) = id(&run, "id") else {
                        continue;
                    };
                    let Some(ts) =
                        time(&run, &["completed_at", "stopped", "updated_at", "updated"])
                    else {
                        continue;
                    };
                    let branch = run_ref(&run);
                    let head_sha = run_sha(&run);
                    let workflow = text(&run, "workflow_id");
                    let conclusion = state(&run);
                    if !completed(&run)
                        || !matches_filter(filter.head_sha.as_deref(), head_sha)
                        || !matches_filter(filter.conclusion.as_deref(), &conclusion)
                        || !filter.branch.as_deref().is_none_or(|wanted| {
                            let name =
                                |s: &str| s.strip_prefix("refs/heads/").unwrap_or(s).to_owned();
                            name(wanted) == name(branch)
                        })
                        || !filter
                            .workflow
                            .as_deref()
                            .is_none_or(|wanted| wanted == workflow || wanted == text(&run, "name"))
                    {
                        continue;
                    }
                    let url = ["html_url", "url"]
                        .iter()
                        .map(|key| text(&run, key))
                        .find(|url| !url.is_empty())
                        .unwrap_or("");
                    let data = json!({"repo": repo_slug, "run_id": run_id, "head_sha": cell(head_sha),
                        "branch": cell(branch), "workflow": cell(workflow), "conclusion": cell(&conclusion), "url": cell(url)});
                    result.push(
                        event,
                        ts,
                        data,
                        &json!([run_id, conclusion, run["run_attempt"]]),
                    );
                }
            }
            _ => unreachable!("descriptor already validated"),
        }
        Ok(result)
    }
}

#[async_trait::async_trait]
impl Sep3415EventSource for Forgejo {
    fn descriptors(&self) -> Vec<EventDescriptor> {
        DESCRIPTORS.iter().map(|(name, description, keys)| {
            let mut properties = json!({"repo": {"type": "string"}});
            for key in *keys {
                properties[key] = json!({"type": if *key == "ignore_drafts" { "boolean" } else { "string" }});
            }
            EventDescriptor {
                name: (*name).into(),
                description: (*description).into(),
                input_schema: json!({"type": "object", "properties": properties, "required": ["repo"], "additionalProperties": false}),
                delivery: vec![McpEventDeliveryMode::Poll, McpEventDeliveryMode::Push],
            }
        }).collect()
    }

    async fn poll_events(
        &self,
        event_name: &str,
        arguments: &Value,
        cursor: Option<&str>,
        max_age_ms: Option<u64>,
        limit: usize,
    ) -> Result<EventsPollPage, Sep3415Error> {
        let (_, _, keys) = DESCRIPTORS
            .iter()
            .find(|(name, _, _)| *name == event_name)
            .ok_or_else(|| Sep3415Error::invalid_params("unknown Forgejo event"))?;
        let filter = Filter::parse(arguments, keys)?;
        let repo = Repo::parse(&filter.repo)
            .map_err(|_| Sep3415Error::invalid_params("repo must be owner/name"))?;
        let codec = self.cursors.scoped(json!([event_name, filter]).to_string());
        let now = now_ms();
        let initial = now / 1_000 * 1_000;
        let mut watermark = match cursor {
            Some(cursor) => Watermark::read(&codec, cursor)?,
            None => Watermark {
                ts: initial,
                seen: BTreeSet::new(),
            },
        };
        let cutoff = max_age_ms.map_or(0, |age| now.saturating_sub(age));
        let paused = |delay| -> Result<EventsPollPage, Sep3415Error> {
            Ok(EventsPollPage {
                cursor: Some(watermark.encode(&codec)?),
                next_poll_ms: Some(delay),
                ..EventsPollPage::default()
            })
        };
        if let Some(delay) = self.http.pause_ms() {
            return paused(delay);
        }
        let mut snapshot = match self
            .snapshot(event_name, repo, &filter, watermark.ts.max(cutoff))
            .await
        {
            Ok(snapshot) => snapshot,
            Err(_) if self.http.pause_ms().is_some() => {
                return paused(self.http.pause_ms().unwrap_or(250));
            }
            Err(err) => return Err(err.into()),
        };
        snapshot
            .events
            .sort_by(|(at, a), (bt, b)| (at, &a.event_id).cmp(&(bt, &b.event_id)));
        snapshot
            .events
            .dedup_by(|a, b| a.1.event_id == b.1.event_id);
        let mut page = EventsPollPage {
            truncated: cursor.is_some() && snapshot.truncated,
            next_poll_ms: self.http.pause_ms(),
            ..EventsPollPage::default()
        };
        for (ts, mut event) in snapshot.events {
            if watermark.includes(ts, &event.event_id) {
                continue;
            }
            if cursor.is_none() {
                watermark.insert(ts, event.event_id);
                continue;
            }
            if ts >= cutoff && page.events.len() == limit.clamp(1, 100) {
                page.has_more = true;
                break;
            }
            if !watermark.insert(ts, event.event_id.clone()) {
                // A pathological same-millisecond burst cannot grow the cursor without bound.
                page.truncated = true;
                continue;
            }
            if ts < cutoff {
                page.truncated = true;
                continue;
            }
            event.cursor = Some(watermark.encode(&codec)?);
            page.events.push(event);
        }
        page.cursor = Some(watermark.encode(&codec)?);
        Ok(page)
    }
}
