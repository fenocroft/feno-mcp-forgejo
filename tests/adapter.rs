use feno_mcp_forgejo::Forgejo;
use feno_plugin_sdk::{events::Sep3415EventSource, testing};
use serde_json::{Value, json};
use time::{Duration, OffsetDateTime, macros::format_description};
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate, matchers::*};

const SHA: &str = "fd7bd0e2a3440986bcd422d7ba71b021e48dbf14";
const ROOT: &str = "/api/v1/repos/example/project";
const AUTH: &str = "token synthetic-test-token";

fn current_stamp() -> String {
    OffsetDateTime::now_utc()
        .format(format_description!(
            "[year]-[month]-[day]T[hour]:[minute]:[second].[subsecond digits:3]Z"
        ))
        .unwrap()
}

fn forge(server: &MockServer) -> Forgejo {
    Forgejo::new(&server.uri(), "synthetic-test-token").unwrap()
}

fn endpoint(suffix: &str) -> String {
    format!("{ROOT}{suffix}")
}

#[test]
fn schemas_fit_budget_and_dump_offline() {
    let plugin = Forgejo::new("http://localhost:1234", "synthetic-test-token").unwrap();
    testing::assert_token_budget(&plugin, 1100);
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_feno-mcp-forgejo"))
        .env_clear()
        .arg("--tools-json")
        .output()
        .unwrap();
    assert!(output.status.success());
    let tools: Vec<Value> = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(tools, Forgejo::tools());
    assert_eq!(tools.len(), 8);
    assert!(output.stderr.is_empty());
}

#[tokio::test]
async fn lockfile_has_one_summary_and_can_be_requested_explicitly() {
    let mock = MockServer::start().await;
    let lockfile = format!(
        "diff --git a/Cargo.lock b/Cargo.lock\n--- a/Cargo.lock\n+++ b/Cargo.lock\n@@ -1,1900 +1,2100 @@\n{}{}",
        "-old\n".repeat(1900),
        "+new\n".repeat(2100)
    );
    let other = "diff --git a/src/lib.rs b/src/lib.rs\n--- a/src/lib.rs\n+++ b/src/lib.rs\n@@ -1 +1 @@\n-old_lib\n+new_lib\n";
    Mock::given(method("GET"))
        .and(path(endpoint("/pulls/5.diff")))
        .and(header("authorization", AUTH))
        .respond_with(ResponseTemplate::new(200).set_body_string(lockfile + other))
        .expect(3)
        .mount(&mock)
        .await;
    let plugin = forge(&mock);
    let get = |args| plugin.call_tool("get_pr_diff", args);
    let result = get(json!({"repo":"example/project","number":5}))
        .await
        .unwrap();
    let result = result.as_str().unwrap();
    assert!(result.starts_with(
        "[omitted lockfile Cargo.lock (+2100/-1900); pass path_glob=\"Cargo.lock\" to view]\n"
    ));
    assert_eq!(result.matches("Cargo.lock").count(), 2);
    assert!(result.ends_with(other));
    let result =
        get(json!({"repo":"example/project","number":5,"path_glob":"Cargo.lock","max_bytes":512}))
            .await
            .unwrap();
    let result = result.as_str().unwrap();
    assert!(result.starts_with("diff --git a/Cargo.lock"));
    assert!(!result.contains("src/lib.rs"));
    assert!(result.len() <= 512);
    let result = get(json!({"repo":"example/project","number":5,"path_glob":"src/**/*.rs"}))
        .await
        .unwrap();
    assert_eq!(result.as_str(), Some(other));
}

#[tokio::test]
async fn ci_tails_only_failing_step_and_strips_ansi() {
    let mock = MockServer::start().await;
    Mock::given(method("GET")).and(path(endpoint("/actions/runs")))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "total_count":1, "workflow_runs":[{"id":42,"run_number":9,"head_sha":SHA,"status":"failure"}]
        }))).mount(&mock).await;
    Mock::given(method("GET"))
        .and(path(endpoint("/pulls/5")))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"head":{"sha":SHA}})))
        .mount(&mock)
        .await;
    Mock::given(method("GET"))
        .and(path(endpoint("/actions/runs/42/jobs")))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({"total_count":2,"jobs":[
                {"id":10,"name":"setup","status":"completed","conclusion":"success"},
                {"id":11,"name":"test","status":"completed","conclusion":"failure","steps":[
                    {"number":1,"name":"compile","conclusion":"success"},
                    {"number":2,"name":"unit test","conclusion":"failure",
                        "started":"2026-12-11T07:30:00-05:00","stopped":"2026-12-11T13:30:00+01:00"}]}
            ]})),
        )
        .mount(&mock)
        .await;
    let mut log = (0..10_000)
        .map(|n| format!("2026-12-11T12:30:00.0000000Z \x1b[31mline {n}\x1b[0m\n"))
        .collect::<String>();
    log.push_str("2026-12-11T12:30:00.0000001Z cleanup outside the failing step\n");
    Mock::given(method("GET"))
        .and(path(endpoint("/actions/jobs/11/logs")))
        .and(query_param("step", "2"))
        .respond_with(ResponseTemplate::new(200).set_body_string(log))
        .expect(1)
        .mount(&mock)
        .await;
    Mock::given(path(endpoint("/actions/jobs/10/logs")))
        .respond_with(ResponseTemplate::new(500))
        .expect(0)
        .mount(&mock)
        .await;
    let result = forge(&mock)
        .call_tool(
            "get_ci_logs",
            json!({
                "repo":"example/project","ref_or_run_id":"#5","failed_only":true,"tail_lines":20
            }),
        )
        .await
        .unwrap();
    let result = result.as_str().unwrap();
    assert!(result.contains("test — unit test"));
    assert!(result.contains("line 9980\n"));
    assert!(result.contains("line 9999\n"));
    assert!(!result.contains("line 9979\n"));
    assert!(!result.contains("cleanup outside the failing step"));
    assert!(!result.contains('\x1b'));
    assert!(result.len() < 512);
}

#[tokio::test]
async fn ci_fallback_returns_status_links_without_following_foreign_targets() {
    let mock = MockServer::start().await;
    let foreign = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(500))
        .expect(0)
        .mount(&foreign)
        .await;
    Mock::given(method("GET"))
        .and(path(endpoint(&format!("/commits/{SHA}/statuses"))))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([{
            "context":"build","status":"failure","target_url":format!("{}/logs", foreign.uri())
        }])))
        .expect(1)
        .mount(&mock)
        .await;
    let output = forge(&mock)
        .call_tool(
            "get_ci_logs",
            json!({"repo":"example/project","ref_or_run_id":SHA}),
        )
        .await
        .unwrap();
    assert!(output.as_str().unwrap().contains("Commit status links:"));
    assert!(output.as_str().unwrap().contains(&foreign.uri()));
}

#[tokio::test]
async fn repo_scoped_tools_use_subpath_and_reject_external_paths_and_redirects() {
    let mock = MockServer::start().await;
    let foreign = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(500))
        .expect(0)
        .mount(&foreign)
        .await;
    let plugin = Forgejo::new(
        &format!("{}/forge/api/v1/", mock.uri()),
        "synthetic-test-token",
    )
    .unwrap();
    for repo in [
        "https://evil.invalid",
        "example/..",
        "example/a%2fb",
        "example/a\\b",
    ] {
        assert!(
            plugin
                .call_tool("get_issue", json!({"repo":repo,"number":5}))
                .await
                .is_err()
        );
    }
    Mock::given(method("GET"))
        .and(path(format!("/forge{ROOT}/issues/5")))
        .and(header("authorization", AUTH))
        .respond_with(ResponseTemplate::new(302).insert_header("Location", foreign.uri()))
        .expect(1)
        .mount(&mock)
        .await;
    assert!(
        plugin
            .call_tool("get_issue", json!({"repo":"example/project","number":5}))
            .await
            .is_err()
    );
}

#[tokio::test]
async fn issue_search_read_and_comment_are_compact() {
    let mock = MockServer::start().await;
    let issue = json!({
        "number":5, "title":"A | bug", "state":"open", "body":"Look <b>here</b>.",
        "labels":[{"name":"bug"}], "assignees":[{"login":"dev"}], "comments":12,
        "user":{"login":"alex","avatar_url":"https://fake.test/noisy"}, "reactions":[{"ignored":true}]
    });
    Mock::given(method("GET"))
        .and(path(endpoint("/issues/5")))
        .respond_with(ResponseTemplate::new(200).set_body_json(&issue))
        .mount(&mock)
        .await;
    let comments: Vec<Value> = (1..=12).map(|id| json!({
        "id":id, "created_at":format!("2026-12-11T12:00:{id:02}Z"),"body":format!("`comment-{id}`"),"user":{"login":"dev"}
    })).collect();
    Mock::given(method("GET"))
        .and(path(endpoint("/issues/5/comments")))
        .respond_with(ResponseTemplate::new(200).set_body_json(&comments))
        .mount(&mock)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v1/repos/issues/search"))
        .and(query_param("q", "layout"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!([issue, {"number":6,"title":"other"}])),
        )
        .mount(&mock)
        .await;
    Mock::given(method("POST"))
        .and(path(endpoint("/issues/5/comments")))
        .and(body_json(json!({"body":"A comment."})))
        .respond_with(
            ResponseTemplate::new(201)
                .set_body_json(json!({"id":99,"html_url":"http://test/comment/99"})),
        )
        .expect(1)
        .mount(&mock)
        .await;
    let plugin = forge(&mock);
    let result = plugin
        .call_tool(
            "get_issue",
            json!({"repo":"example/project","number":5,"include_comments":true}),
        )
        .await
        .unwrap();
    let result = result.as_str().unwrap();
    assert!(result.contains("Look here."));
    assert!(result.contains("`comment-12`"));
    assert!(!result.contains("`comment-2`"));
    assert!(!result.contains("https://fake.test/noisy"));
    let result = plugin
        .call_tool(
            "search_issues",
            json!({"query":"layout","labels":["bug"],"assignee":"dev"}),
        )
        .await
        .unwrap();
    assert!(result.as_str().unwrap().contains("A \\| bug"));
    assert!(!result.as_str().unwrap().contains("other"));
    let result = plugin
        .call_tool(
            "post_comment",
            json!({"repo":"example/project","number":5,"body":"A comment."}),
        )
        .await
        .unwrap();
    assert_eq!(result["id"], 99);
}

#[tokio::test]
async fn pr_reads_files_and_threads_and_submits_one_pinned_review() {
    let mock = MockServer::start().await;
    Mock::given(method("GET")).and(path(endpoint("/pulls/5")))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "title":"Example change","draft":false,"mergeable":true,"state":"open","user":{"login":"alex"},
            "base":{"ref":"main","sha":SHA},"head":{"ref":"topic","sha":SHA}
        }))).mount(&mock).await;
    Mock::given(method("GET"))
        .and(path(endpoint("/pulls/5/files")))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!([{"filename":"src/lib.rs","status":"changed","additions":3}])),
        )
        .expect(1)
        .mount(&mock)
        .await;
    Mock::given(method("GET"))
        .and(path(endpoint("/pulls/5/reviews")))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!([{"id":9,"state":"APPROVED","comments_count":1}])),
        )
        .mount(&mock)
        .await;
    Mock::given(method("GET"))
        .and(path(endpoint("/pulls/5/reviews/9/comments")))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!([{"path":"src/lib.rs","position":15,"body":"Looks good."}])),
        )
        .mount(&mock)
        .await;
    let suggestion = "```suggestion\nlet a = 1;\n```";
    Mock::given(method("POST"))
        .and(path(endpoint("/pulls/5/reviews")))
        .and(body_json(json!({
            "event":"APPROVED", "body":"Looks good.", "commit_id":SHA,
            "comments":[{"path":"src/lib.rs","new_position":15,"old_position":0,"body":suggestion}]
        })))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"id":10,"state":"APPROVED","commit_id":SHA})),
        )
        .expect(1)
        .mount(&mock)
        .await;
    let plugin = forge(&mock);
    let result = plugin
        .call_tool(
            "get_pr",
            json!({"repo":"example/project","number":5,"include_files":true}),
        )
        .await
        .unwrap();
    let result = result.as_str().unwrap();
    assert!(result.contains("Mergeable: true"));
    assert!(result.contains("src/lib.rs (changed, +3/-0)"));
    assert!(result.contains("APPROVED"));
    assert!(result.contains("src/lib.rs:15"));
    let result = plugin.call_tool("submit_pr_review", json!({
        "repo":"example/project","number":5,"commit_sha":SHA,"body":"Looks good.","event":"APPROVE",
        "inline_comments":[{"path":"src/lib.rs","line":15,"body":suggestion}]
    })).await.unwrap();
    assert_eq!(result["commit_sha"], SHA);
}

#[tokio::test]
async fn pr_upsert_creates_then_updates_existing_and_preserves_draft() {
    let mock = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path(endpoint("/pulls")))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
        .expect(1)
        .up_to_n_times(1)
        .mount(&mock)
        .await;
    Mock::given(method("GET"))
        .and(path(endpoint("/pulls")))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([{
            "number":5,"title":"WIP: Old title","body":"old","draft":true,
            "head":{"label":"topic","ref":"topic","repo_id":23,"repo":{"owner":{"login":"fork"}}},
            "base":{"label":"main","ref":"main","repo_id":22}
        }])))
        .mount(&mock)
        .await;
    Mock::given(method("POST"))
        .and(path(endpoint("/pulls")))
        .and(body_json(json!({
            "title":"WIP: Old title","body":"old","head":"fork:topic","base":"main"
        })))
        .respond_with(ResponseTemplate::new(201).set_body_json(json!({"number":5})))
        .expect(1)
        .mount(&mock)
        .await;
    Mock::given(method("PATCH"))
        .and(path(endpoint("/pulls/5")))
        .and(body_json(json!({
            "title":"WIP: New title","body":"new"
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"number":5})))
        .expect(1)
        .mount(&mock)
        .await;
    let plugin = forge(&mock);
    let mut args = json!({"repo":"example/project","head":"fork:topic","base":"main",
        "title":"Old title","body":"old","draft":true});
    assert_eq!(
        plugin
            .call_tool("create_or_update_pr", args.clone())
            .await
            .unwrap()["created"],
        true
    );
    args.as_object_mut().unwrap().remove("draft");
    args["title"] = json!("New title");
    args["body"] = json!("new");
    assert_eq!(
        plugin.call_tool("create_or_update_pr", args).await.unwrap()["created"],
        false
    );
}

#[derive(Clone)]
struct Conditional {
    initial: Value,
    changed: Value,
    requests: std::sync::Arc<std::sync::atomic::AtomicUsize>,
}

impl Respond for Conditional {
    fn respond(&self, req: &Request) -> ResponseTemplate {
        use std::sync::atomic::Ordering;
        let request = self.requests.fetch_add(1, Ordering::SeqCst);
        let etag = req
            .headers
            .get("if-none-match")
            .and_then(|value| value.to_str().ok());
        let modified = req
            .headers
            .get("if-modified-since")
            .and_then(|value| value.to_str().ok());
        let last_modified = "Fri, 11 Dec 2026 12:00:00 GMT";
        match (request, etag, modified) {
            (0, None, None) => ResponseTemplate::new(200)
                .insert_header("ETag", "\"initial\"")
                .insert_header("Last-Modified", last_modified)
                .set_body_json(&self.initial),
            (1, Some("\"initial\""), Some(m)) if m == last_modified => ResponseTemplate::new(304),
            (2, Some("\"initial\""), Some(m)) if m == last_modified => ResponseTemplate::new(200)
                .insert_header("ETag", "\"changed\"")
                .set_body_json(&self.changed),
            (3, Some("\"changed\""), None) => ResponseTemplate::new(429)
                .insert_header("Retry-After", "60")
                .insert_header(
                    "X-RateLimit-Reset",
                    (OffsetDateTime::now_utc().unix_timestamp() + 120).to_string(),
                ),
            _ => ResponseTemplate::new(500),
        }
    }
}

#[tokio::test]
async fn sep3415_preserves_watermark_on_not_modified_and_honors_rate_limit() {
    let mock = MockServer::start().await;
    let historical = (OffsetDateTime::now_utc() - Duration::hours(1))
        .format(format_description!(
            "[year]-[month]-[day]T[hour]:[minute]:[second]Z"
        ))
        .unwrap();
    let changed = current_stamp();
    Mock::given(method("GET"))
        .and(path(endpoint("/issues")))
        .respond_with(Conditional {
            initial: json!([{"number":11,"updated_at":historical,"title":"old"}]),
            changed: json!([{"number":12,"updated_at":changed,"title":"new"}]),
            requests: Default::default(),
        })
        .expect(4)
        .mount(&mock)
        .await;
    let plugin = forge(&mock);
    assert_eq!(plugin.descriptors().len(), 4);
    let filter = json!({"repo":"example/project"});
    let bootstrap = plugin
        .poll_events("issue.updated", &filter, None, None, 50)
        .await
        .unwrap();
    assert!(bootstrap.events.is_empty());
    let initial = bootstrap.cursor.as_deref();
    let idle = plugin
        .poll_events("issue.updated", &filter, initial, None, 50)
        .await
        .unwrap();
    assert!(idle.events.is_empty());
    assert_eq!(idle.cursor, bootstrap.cursor);
    let delta = plugin
        .poll_events("issue.updated", &filter, initial, None, 50)
        .await
        .unwrap();
    assert_eq!(delta.events.len(), 1);
    assert_eq!(delta.events[0].data["number"], 12);
    assert_ne!(delta.cursor, bootstrap.cursor);
    let limited = plugin
        .poll_events("issue.updated", &filter, delta.cursor.as_deref(), None, 50)
        .await
        .unwrap();
    assert!(limited.events.is_empty());
    assert_eq!(limited.cursor, delta.cursor);
    assert!(limited.next_poll_ms.unwrap() >= 118_000);
    let paused = plugin
        .poll_events(
            "issue.updated",
            &filter,
            limited.cursor.as_deref(),
            None,
            50,
        )
        .await
        .unwrap();
    assert_eq!(paused.cursor, delta.cursor);
    assert!(paused.next_poll_ms.is_some());
    let err = plugin
        .poll_events(
            "pull_request.updated",
            &filter,
            limited.cursor.as_deref(),
            None,
            50,
        )
        .await
        .unwrap_err();
    assert_eq!(err.code(), -32023);
}

#[tokio::test]
async fn sep3415_paginates_pr_updates_at_equal_timestamps_and_filters_drafts() {
    let mock = MockServer::start().await;
    let plugin = forge(&mock);
    let filter = json!({"repo":"example/project","base_branch":"main","ignore_drafts":true});
    let bootstrap = Mock::given(path(endpoint("/pulls")))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
        .mount_as_scoped(&mock)
        .await;
    let initial = plugin
        .poll_events("pull_request.updated", &filter, None, None, 1)
        .await
        .unwrap();
    drop(bootstrap);

    let stamp = current_stamp();
    Mock::given(path(endpoint("/pulls")))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([
            {"number":4,"updated_at":stamp,"draft":false,"base":{"ref":"main"},"head":{"sha":SHA}},
            {"number":5,"updated_at":stamp,"draft":false,"base":{"ref":"main"},"head":{"sha":SHA}},
            {"number":6,"updated_at":stamp,"draft":true,"base":{"ref":"main"}},
            {"number":7,"updated_at":stamp,"draft":false,"base":{"ref":"staging"}}
        ])))
        .expect(3)
        .mount(&mock)
        .await;
    let first = plugin
        .poll_events(
            "pull_request.updated",
            &filter,
            initial.cursor.as_deref(),
            None,
            1,
        )
        .await
        .unwrap();
    assert!(first.has_more);
    assert_eq!(first.events.len(), 1);
    assert_eq!(first.events[0].cursor, first.cursor);
    let second = plugin
        .poll_events(
            "pull_request.updated",
            &filter,
            first.cursor.as_deref(),
            None,
            1,
        )
        .await
        .unwrap();
    assert_eq!(second.events.len(), 1);
    assert!(!second.has_more);
    assert_ne!(first.events[0].event_id, second.events[0].event_id);
    let idle = plugin
        .poll_events(
            "pull_request.updated",
            &filter,
            second.cursor.as_deref(),
            None,
            1,
        )
        .await
        .unwrap();
    assert!(idle.events.is_empty());
    assert_eq!(idle.cursor, second.cursor);
}

#[tokio::test]
async fn legacy_tasks_are_not_run_ids_and_completion_waits_for_visible_jobs() {
    let mock = MockServer::start().await;
    let plugin = forge(&mock);
    let filter = json!({"repo":"example/project","head_sha":SHA,"conclusion":"failure"});
    let first = Mock::given(path(endpoint("/actions/tasks")))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "total_count":2,"workflow_runs":[
                {"id":101,"run_number":21,"name":"test","status":"failure", "head_sha":SHA,"updated_at":current_stamp()},
                {"id":102,"run_number":21,"name":"lint","status":"running", "head_sha":SHA,"updated_at":current_stamp()}
            ]
        }))).mount_as_scoped(&mock).await;
    let initial = plugin
        .poll_events("action_run.completed", &filter, None, None, 50)
        .await
        .unwrap();
    let running = plugin
        .poll_events(
            "action_run.completed",
            &filter,
            initial.cursor.as_deref(),
            None,
            50,
        )
        .await
        .unwrap();
    assert!(running.events.is_empty());
    drop(first);
    Mock::given(path(endpoint("/actions/tasks")))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "total_count":2,"workflow_runs":[
                {"id":101,"run_number":21,"name":"test","status":"failure","head_sha":SHA,"updated_at":current_stamp()},
                {"id":102,"run_number":21,"name":"lint","status":"success","head_sha":SHA,"updated_at":current_stamp()}
            ]
        }))).mount(&mock).await;
    let completed = plugin
        .poll_events(
            "action_run.completed",
            &filter,
            running.cursor.as_deref(),
            None,
            50,
        )
        .await
        .unwrap();
    assert_eq!(completed.events.len(), 1);
    assert_eq!(completed.events[0].data["run_id"], 21);
    assert_eq!(completed.events[0].data["conclusion"], "failure");
    let job = format!("{}/example/project/actions/runs/21/jobs/1", mock.uri());
    Mock::given(path(endpoint(&format!("/commits/{SHA}/statuses"))))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!([{"status":"failure","context":"test","target_url":job}])),
        )
        .mount(&mock)
        .await;
    Mock::given(path("/example/project/actions/runs/21/jobs/1/logs"))
        .respond_with(ResponseTemplate::new(200).set_body_string(
            "##[group]test\nfailed\n::error::failed\n##[group]cleanup\nfinished\n",
        ))
        .expect(1)
        .mount(&mock)
        .await;
    Mock::given(path(endpoint("/actions/runs/101/jobs")))
        .respond_with(ResponseTemplate::new(500))
        .expect(0)
        .mount(&mock)
        .await;
    let output = plugin
        .call_tool(
            "get_ci_logs",
            json!({"repo":"example/project","ref_or_run_id":"21"}),
        )
        .await
        .unwrap();
    let output = output.as_str().unwrap();
    assert!(output.contains("::error::failed"));
    assert!(!output.contains("finished"));
}

#[tokio::test]
async fn stdio_exposes_events_poll_and_stream() {
    use feno_plugin_sdk::events::events_extension_meta;
    let mock = MockServer::start().await;
    let mut harness = testing::spawn_tools_events(forge(&mock));
    harness.initialize().await.unwrap();
    harness
        .send(
            &json!({"jsonrpc":"2.0","id":1,"method":"events/list","params":{
                "_meta":events_extension_meta()
            }}),
        )
        .await
        .unwrap();
    let list = harness.recv().await.unwrap().unwrap();
    assert_eq!(list["result"]["events"].as_array().unwrap().len(), 4);
    let mut params = json!({"name":"pull_request.review_submitted", "arguments":{"repo":"example/project","state":"APPROVED"},
        "_meta":events_extension_meta()});
    let pending = Mock::given(path(endpoint("/pulls/5/reviews")))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([{
            "id":6,"state":"PENDING","submitted_at":current_stamp(),"user":{"login":"dev"}
        }])))
        .mount_as_scoped(&mock)
        .await;
    Mock::given(path(endpoint("/pulls")))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([{"number":5}])))
        .mount(&mock)
        .await;
    harness
        .send(&json!({"jsonrpc":"2.0","id":2,"method":"events/poll","params":params}))
        .await
        .unwrap();
    let poll = harness.recv().await.unwrap().unwrap();
    assert_eq!(poll["result"]["events"], json!([]));
    assert!(poll["result"]["cursor"].is_string());
    params["cursor"] = poll["result"]["cursor"].clone();
    drop(pending);
    Mock::given(path(endpoint("/pulls/5/reviews")))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([{
            "id":6,"state":"APPROVED","submitted_at":current_stamp(),"user":{"login":"dev"}, "commit_id":SHA
        }]))).mount(&mock).await;
    harness
        .send(&json!({"jsonrpc":"2.0","id":3,"method":"events/stream","params":params}))
        .await
        .unwrap();
    let frames = async {
        let mut active = false;
        loop {
            let frame = harness.recv().await.unwrap().unwrap();
            if frame["method"] == "notifications/events/active" {
                active = true;
            }
            if frame["method"] == "notifications/events/event" {
                let occurrence = &frame["params"]["occurrence"];
                assert_eq!(occurrence["name"], "pull_request.review_submitted");
                assert_eq!(occurrence["data"]["commit_sha"], SHA);
                assert!(active);
                break;
            }
        }
    };
    tokio::time::timeout(std::time::Duration::from_secs(3), frames)
        .await
        .unwrap();
    harness.shutdown().await.unwrap();
}
