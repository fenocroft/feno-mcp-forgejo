use crate::{
    Forgejo, checked,
    http::{MAX_PAGES, PAGE_SIZE, Repo, array, query, status},
    id, number,
    output::{cell, list, text, trim},
};
use anyhow::{Context, Result, bail, ensure};
use reqwest::{StatusCode, Url};
use serde::Deserialize;
use serde_json::Value;
use std::{
    collections::{HashSet, VecDeque},
    fmt::Write,
};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

const LOG_DOWNLOAD: usize = 16 * 1024 * 1024;
const LOG_OUTPUT: usize = 24 * 1024;
const MAX_LOGS: usize = 8;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CiArgs {
    repo: String,
    ref_or_run_id: String,
    failed_only: Option<bool>,
    tail_lines: Option<usize>,
}

pub(crate) fn unavailable(err: &anyhow::Error) -> bool {
    matches!(
        status(err),
        Some(StatusCode::NOT_FOUND | StatusCode::METHOD_NOT_ALLOWED | StatusCode::NOT_IMPLEMENTED)
    )
}

pub(crate) fn actions_unavailable(err: &anyhow::Error) -> bool {
    unavailable(err) || status(err) == Some(StatusCode::FORBIDDEN)
}

pub(crate) fn state(row: &Value) -> String {
    let raw = ["conclusion", "status", "state"]
        .iter()
        .map(|key| text(row, key))
        .find(|value| !value.is_empty())
        .unwrap_or_default();
    let state = raw.to_ascii_lowercase();
    match state.as_str() {
        "failed" => "failure".into(),
        "succeeded" => "success".into(),
        "canceled" => "cancelled".into(),
        _ => state,
    }
}

pub(crate) fn failed(row: &Value) -> bool {
    matches!(
        state(row).as_str(),
        "failure" | "error" | "timed_out" | "startup_failure"
    )
}

pub(crate) fn completed(row: &Value) -> bool {
    matches!(
        state(row).as_str(),
        "success"
            | "failure"
            | "error"
            | "cancelled"
            | "skipped"
            | "neutral"
            | "timed_out"
            | "action_required"
            | "stale"
            | "startup_failure"
            | "completed"
    )
}

pub(crate) fn run_sha(row: &Value) -> &str {
    ["head_sha", "commit_sha"]
        .iter()
        .map(|key| text(row, key))
        .find(|s| !s.is_empty())
        .unwrap_or("")
}

pub(crate) fn run_ref(row: &Value) -> &str {
    ["head_branch", "prettyref", "ref"]
        .iter()
        .map(|key| text(row, key))
        .find(|s| !s.is_empty())
        .unwrap_or("")
}

fn strip_ansi(input: &str) -> String {
    let mut chars = input.chars().peekable();
    let mut output = String::with_capacity(input.len());
    while let Some(ch) = chars.next() {
        let kind = match ch {
            '\x1b' => chars.next(),
            '\u{009b}' => Some('['),
            '\u{009d}' => Some(']'),
            _ => {
                if !ch.is_control() || ch == '\t' {
                    output.push(ch);
                }
                continue;
            }
        };
        match kind {
            Some('[') => {
                for c in chars.by_ref() {
                    if ('@'..='~').contains(&c) {
                        break;
                    }
                }
            }
            Some(']' | 'P' | 'X' | '^' | '_') => {
                while let Some(c) = chars.next() {
                    if c == '\x07' || c == '\u{009c}' {
                        break;
                    }
                    if c == '\x1b' && chars.next_if_eq(&'\\').is_some() {
                        break;
                    }
                }
            }
            Some(' '..='/') => {
                while chars.next_if(|c| (' '..='/').contains(c)).is_some() {}
                chars.next_if(|c| ('0'..='~').contains(c));
            }
            _ => {}
        }
    }
    output
}

fn log_tail(raw: &str, lines: usize, failed_only: bool, step: Option<&Value>) -> String {
    let step_name = step.map(|step| text(step, "name"));
    let step_time = |step: &Value, keys: &[&str]| {
        keys.iter()
            .find_map(|key| OffsetDateTime::parse(text(step, key), &Rfc3339).ok())
    };
    let window = step.and_then(|step| {
        Some((
            step_time(step, &["started", "started_at"])?,
            step_time(step, &["stopped", "completed_at"])?,
        ))
    });
    let mut block = VecDeque::new();
    let mut fallback = VecDeque::new();
    let mut failed_block = None;
    let mut named_block = None;
    let mut current_name = String::new();
    let mut inside = false;
    let mut block_failed = false;
    let push = |buffer: &mut VecDeque<String>, line: &str| {
        if buffer.len() == lines {
            buffer.pop_front();
        }
        buffer.push_back(trim(line, 2048).to_owned());
    };
    for line in raw.lines() {
        let clean = strip_ansi(line);
        let message = match clean.split_once(' ').and_then(|(prefix, message)| {
            Some((OffsetDateTime::parse(prefix, &Rfc3339).ok()?, message))
        }) {
            Some((stamp, _)) if window.is_some_and(|(start, end)| stamp < start || stamp > end) => {
                continue;
            }
            Some((_, message)) => message,
            None => &clean,
        };
        let marker = message.trim_start();
        if let Some(name) = marker
            .strip_prefix("##[group]")
            .or_else(|| marker.strip_prefix("::group::"))
        {
            // Runner groups typically wrap setup and the actual run command.
            // Keep a failed block through trailing cleanup groups.
            if inside {
                if block_failed {
                    failed_block = Some(block.clone());
                }
                if step_name.is_some_and(|step| current_name.trim() == step) {
                    named_block = Some(block.clone());
                }
            }
            inside = true;
            block_failed = false;
            block.clear();
            current_name = name.trim().to_owned();
            continue;
        }
        if marker.starts_with("##[endgroup]") || marker.starts_with("::endgroup::") {
            // Runner payload often follows the end of the command-heading group.
            continue;
        }
        push(&mut fallback, message);
        if inside {
            push(&mut block, message);
            let lower = marker.to_ascii_lowercase();
            block_failed |= lower.starts_with("##[error]")
                || lower.starts_with("::error")
                || lower.contains("process completed with exit code");
        }
    }
    if inside {
        if block_failed {
            failed_block = Some(block.clone());
        }
        if step_name.is_some_and(|step| current_name.trim() == step) {
            named_block = Some(block);
        }
    }
    let chosen = if failed_only {
        failed_block.or(named_block).unwrap_or(fallback)
    } else {
        fallback
    };
    // Keep the end of long tails, including the failure diagnostic.
    let mut output = chosen.into_iter().collect::<Vec<_>>().join("\n");
    if output.len() > LOG_OUTPUT {
        let from = output.ceil_char_boundary(output.len() - LOG_OUTPUT);
        output.drain(..from);
    }
    output
}

#[derive(Default)]
struct Logs {
    output: String,
    requests: usize,
    budget_limited: bool,
}

impl Logs {
    fn room(&mut self) -> bool {
        let room = self.requests < MAX_LOGS && self.output.len() < LOG_OUTPUT;
        self.budget_limited |= !room;
        room
    }

    fn record(&mut self, name: &str, tail: &str) {
        if tail.is_empty() {
            return;
        }
        writeln!(self.output, "### {}\n", cell(name)).unwrap();
        let room = LOG_OUTPUT.saturating_sub(self.output.len());
        let start = tail.ceil_char_boundary(tail.len().saturating_sub(room));
        self.output.push_str(&tail[start..]);
        self.output.push_str("\n\n");
        self.budget_limited |= start != 0;
    }
}

impl Forgejo {
    async fn ci_runs(
        &self,
        repo: Repo<'_>,
        reference: &str,
        run_id: Option<u64>,
    ) -> Result<(Vec<Value>, bool)> {
        if let Some(run_id) = run_id {
            let url = self
                .http
                .repo(repo, &["actions", "runs", &run_id.to_string()]);
            match self.http.get(url).await {
                Ok(row) => return Ok((vec![row], false)),
                Err(err) if actions_unavailable(&err) => {}
                Err(err) => return Err(err),
            }
        }
        // A legacy ActionTask is a job attempt, not a workflow run. Its ID
        // must not be sent to the newer run or job endpoints.
        for resource in ["runs", "tasks"] {
            let legacy = resource == "tasks";
            let want = |run: &Value| {
                if let Some(run_id) = run_id {
                    return id(run, "run_number") == Some(run_id)
                        || id(run, "index_in_repo") == Some(run_id)
                        || (!legacy && id(run, "id") == Some(run_id));
                }
                let branch = reference.strip_prefix("refs/heads/").unwrap_or(reference);
                run_sha(run).eq_ignore_ascii_case(reference)
                    || run_ref(run).trim_start_matches("refs/heads/") == branch
            };
            let mut url = self.http.repo(repo, &["actions", resource]);
            if !legacy
                && matches!(reference.len(), 40 | 64)
                && reference.bytes().all(|b| b.is_ascii_hexdigit())
            {
                url = query(url, &[("head_sha", reference)]);
            }
            let mut found = Vec::new();
            for page in 1..=MAX_PAGES {
                match self
                    .http
                    .page(
                        url.clone(),
                        page,
                        PAGE_SIZE,
                        false,
                        &["workflow_runs", "runs"],
                    )
                    .await
                {
                    Ok((rows, more)) => {
                        found.extend(rows.into_iter().filter(&want));
                        if !more
                            || found.len() >= MAX_LOGS
                            || (run_id.is_some() && !found.is_empty())
                        {
                            break;
                        }
                    }
                    Err(err) if actions_unavailable(&err) => break,
                    Err(err) => return Err(err),
                }
            }
            if !found.is_empty() {
                if let Some(run_id) = run_id {
                    found.sort_by_key(|row| id(row, "id") != Some(run_id));
                    found.truncate(1);
                }
                return Ok((found, legacy));
            }
        }
        Ok((Vec::new(), false))
    }

    async fn job_logs(
        &self,
        repo: Repo<'_>,
        run_id: u64,
        failed_only: bool,
        lines: usize,
        logs: &mut Logs,
    ) -> Result<()> {
        let url = self
            .http
            .repo(repo, &["actions", "runs", &run_id.to_string(), "jobs"]);
        let mut seen = HashSet::new();
        for page in 1..=MAX_PAGES {
            let (jobs, more) = match self
                .http
                .page(url.clone(), page, PAGE_SIZE, false, &["jobs"])
                .await
            {
                Ok(result) => result,
                Err(err) if actions_unavailable(&err) => return Ok(()),
                Err(err) => return Err(err),
            };
            let mut new_jobs = false;
            for job in jobs {
                let Some(job_id) = id(&job, "id") else {
                    continue;
                };
                if !seen.insert(job_id) {
                    continue;
                }
                new_jobs = true;
                if failed_only && !failed(&job) {
                    continue;
                }
                if !logs.room() {
                    return Ok(());
                }
                let job_id = job_id.to_string();
                let url = self.http.repo(repo, &["actions", "jobs", &job_id, "logs"]);
                // Forgejo's workflow job list omits steps; the job detail includes them.
                let detail = if failed_only && list(&job, "steps").is_empty() {
                    match self
                        .http
                        .get(self.http.repo(repo, &["actions", "jobs", &job_id]))
                        .await
                    {
                        Ok(result) => Some(result),
                        Err(err) if actions_unavailable(&err) => None,
                        Err(err) => return Err(err),
                    }
                } else {
                    None
                };
                let mut steps = list(detail.as_ref().unwrap_or(&job), "steps")
                    .iter()
                    .filter(|step| failed_only && failed(step))
                    .filter_map(|step| Some((step["number"].as_u64()?, step)))
                    .map(Some)
                    .collect::<Vec<_>>();
                if steps.is_empty() {
                    steps.push(None);
                }
                for step in steps {
                    if !logs.room() {
                        return Ok(());
                    }
                    let log_url = match step {
                        Some((n, _)) => query(url.clone(), &[("step", &n.to_string())]),
                        None => url.clone(),
                    };
                    logs.requests += 1;
                    match self.http.text(log_url, LOG_DOWNLOAD).await {
                        Ok(raw) => {
                            let tail =
                                log_tail(&raw, lines, failed_only, step.map(|(_, step)| step));
                            let step_name = step.map(|(_, step)| text(step, "name"));
                            let name = step_name.map_or_else(
                                || text(&job, "name").to_owned(),
                                |step| format!("{} — {step}", text(&job, "name")),
                            );
                            logs.record(&name, &tail);
                        }
                        Err(err) if actions_unavailable(&err) => {}
                        Err(err) => return Err(err),
                    }
                }
            }
            if !more || !new_jobs {
                break;
            }
        }
        Ok(())
    }

    fn legacy_job(&self, repo: Repo<'_>, target: &str) -> Option<(u64, Url)> {
        let base = self.http.web_repo(repo, &["actions", "runs"]);
        let target = base.join(target).ok()?;
        if target.origin() != base.origin() {
            return None;
        }
        let path = target.path().strip_prefix(base.path())?.strip_prefix('/')?;
        let (run_index, job_index) = path.split_once("/jobs/")?;
        let run = run_index.parse::<u64>().ok()?;
        let run_index = number(run).ok()?;
        let job_index = job_index.parse::<u32>().ok()?.to_string();
        Some((
            run,
            self.http.web_repo(
                repo,
                &["actions", "runs", &run_index, "jobs", &job_index, "logs"],
            ),
        ))
    }

    async fn commit_status_logs(
        &self,
        repo: Repo<'_>,
        reference: &str,
        run_index: Option<u64>,
        failed_only: bool,
        lines: usize,
        logs: &mut Logs,
    ) -> Result<String> {
        // Resolve branches (including slashes) via the commit API, then request the statuses by SHA.
        let sha = if reference.bytes().all(|b| b.is_ascii_hexdigit())
            && matches!(reference.len(), 40 | 64)
        {
            reference.to_owned()
        } else {
            match self
                .http
                .get(self.http.repo(repo, &["git", "commits", reference]))
                .await
            {
                Ok(commit) => text(&commit, "sha").to_owned(),
                Err(err) if unavailable(&err) => reference.to_owned(),
                Err(err) => return Err(err),
            }
        };
        let url = self.http.repo(repo, &["commits", &sha, "statuses"]);
        let rows = match self
            .http
            .get(query(url, &[("sort", "recentupdate"), ("limit", "30")]))
            .await
        {
            Ok(result) => array(result, &["statuses"])?,
            Err(err) if unavailable(&err) => return Ok(String::new()),
            Err(err) => return Err(err),
        };
        let mut hints = String::new();
        let mut seen = HashSet::new();
        for row in rows {
            let target = text(&row, "target_url");
            let context = text(&row, "context");
            if !seen.insert(context.to_owned()) || (failed_only && !failed(&row)) {
                continue;
            }
            let job = self.legacy_job(repo, target);
            if run_index.is_some_and(|run| job.as_ref().is_some_and(|(index, _)| *index != run)) {
                continue;
            }
            writeln!(
                hints,
                "- {} ({}): {}",
                cell(context),
                cell(&state(&row)),
                cell(target)
            )
            .unwrap();
            if let Some((_, url)) = job
                && logs.room()
            {
                logs.requests += 1;
                match self.http.text(url, LOG_DOWNLOAD).await {
                    Ok(raw) => logs.record(context, &log_tail(&raw, lines, failed_only, None)),
                    Err(err)
                        if unavailable(&err)
                            || matches!(
                                status(&err),
                                Some(
                                    StatusCode::UNAUTHORIZED
                                        | StatusCode::FORBIDDEN
                                        | StatusCode::FOUND
                                        | StatusCode::SEE_OTHER
                                )
                            ) => {}
                    Err(err) => return Err(err),
                }
            }
        }
        Ok(hints)
    }

    pub(crate) async fn get_ci_logs(&self, args: CiArgs) -> Result<String> {
        ensure!(args.tail_lines != Some(0), "tail_lines must be positive");
        let repo = Repo::parse(&args.repo)?;
        let reference = args.ref_or_run_id.as_str();
        checked(reference, 512, "ref_or_run_id")?;
        let pr = reference
            .strip_prefix('#')
            .or_else(|| reference.strip_prefix("pr/"))
            .or_else(|| {
                reference
                    .strip_prefix("refs/pull/")
                    .and_then(|rest| rest.strip_suffix("/head"))
            });
        let resolved;
        let (reference, run_id) = if let Some(pr) = pr {
            let n = number(pr.parse().context("invalid pull request number")?)?;
            let pr = self.http.get(self.http.repo(repo, &["pulls", &n])).await?;
            resolved = text(&pr["head"], "sha").to_owned();
            if resolved.is_empty() {
                bail!("pull request has no head SHA");
            }
            (resolved.as_str(), None)
        } else {
            (
                reference,
                reference
                    .parse::<u64>()
                    .ok()
                    .filter(|id| number(*id).is_ok()),
            )
        };
        let lines = args.tail_lines.unwrap_or(250).min(1000);
        let failed_only = args.failed_only.unwrap_or(true);
        let (runs, legacy) = self.ci_runs(repo, reference, run_id).await?;
        let mut logs = Logs::default();
        let mut seen = HashSet::new();
        for run in runs.iter().filter(|_| !legacy).take(MAX_LOGS) {
            let Some(id) = id(run, "id").filter(|id| seen.insert(*id)) else {
                continue;
            };
            if !logs.room() {
                break;
            }
            self.job_logs(repo, id, failed_only, lines, &mut logs)
                .await?;
        }
        if logs.output.is_empty() {
            let fallback_ref = runs
                .first()
                .map(run_sha)
                .filter(|sha| !sha.is_empty())
                .or_else(|| run_id.is_none().then_some(reference));
            let run_index = run_id
                .and_then(|_| runs.first())
                .and_then(|run| id(run, "run_number").or_else(|| id(run, "index_in_repo")));
            let hints = match fallback_ref {
                Some(reference) => {
                    self.commit_status_logs(
                        repo,
                        reference,
                        run_index,
                        failed_only,
                        lines,
                        &mut logs,
                    )
                    .await?
                }
                None => String::new(),
            };
            if logs.output.is_empty() {
                return Ok(format!(
                    "No matching Actions logs were available.\n{}",
                    if hints.is_empty() {
                        hints
                    } else {
                        format!("Commit status links:\n{hints}")
                    }
                ));
            }
        }
        if logs.budget_limited || runs.len() > MAX_LOGS {
            logs.output.push_str("[More log output omitted.]\n");
        }
        Ok(logs.output)
    }
}
