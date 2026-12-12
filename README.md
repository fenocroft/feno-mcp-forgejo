# feno-mcp-forgejo

Stdio MCP adapter for self-hosted Forgejo and Gitea. It exposes the eight portable
FenoCroft forge tools and four SEP-3415 event sources over the forge's `/api/v1`
API. No webhook or public callback is required.

## Configure

- `FORGEJO_URL` (fallback `GITEA_URL`): the instance URL, e.g.
  `https://code.example.org` or `https://example.org/forge`. A trailing `/api/v1`
  is accepted.
- `FORGEJO_TOKEN` (fallback `GITEA_TOKEN`): a personal access token with access to
  the repositories you intend to use. Read operations need `read:issue` and/or
  `read:repository`; mutating operations need the corresponding write scopes and
  repository permissions. FenoCroft should require approval for the three write
  tools.

Build and run with Rust and Cargo:

```sh
cargo build --release --locked
./target/release/feno-mcp-forgejo
```

Example FenoCroft host configuration:

```toml
[mcp_plugins.forgejo]
transport = "stdio"
command = "/usr/bin/feno-mcp-forgejo"
env_passthrough = ["FORGEJO_URL", "FORGEJO_TOKEN"]
```

`feno-mcp-forgejo --tools-json` prints the JSON array of tool definitions offline,
without any forge configuration. Normal stdio mode reserves stdout for MCP frames.

## Tools

All `repo` arguments use `owner/name`, never URLs.

| Tool | Behavior |
| --- | --- |
| `get_issue` | Markdown issue details; optionally include the latest ten comments. |
| `search_issues` | Up to 30 compact rows by repository, query, state (`open`, `closed`, `all`), labels and assignee. Omit `repo` to search across repositories visible to the token. |
| `get_pr` | PR metadata, refs and SHAs, merge and draft status, review summaries and threads. `include_files` defaults to `true`. |
| `get_pr_diff` | Unified diff with optional `path_glob` and `max_bytes`. Common lockfiles are summarized unless explicitly matched by a glob. |
| `get_ci_logs` | Accepts a commit SHA, branch, Actions run ID, or PR reference such as `#23` or `refs/pull/23/head`. By default it returns the last 250 lines of failing steps with ANSI escapes removed. `failed_only: false` includes non-failing job tails. |
| `post_comment` | Add a comment to an issue or PR. |
| `create_or_update_pr` | Update the open PR for a head/base pair or create it if missing. Fork heads use `owner:branch`. Drafts use the forge's default `WIP:` title convention. Omitting `draft` preserves an existing draft. |
| `submit_pr_review` | Submit one review request pinned to `commit_sha`, with optional inline comments at new-file lines. Native suggestion blocks are passed through. |

Forgejo v9–v14+ and Gitea v1.21+ share the issue and PR endpoints. Actions APIs
vary by release: the adapter checks `/actions/tasks` and workflow-run/job routes,
uses failed-step metadata when available, and can read same-origin legacy job
logs if they are accessible. Older versions can lack step metadata or deny
token authentication to the web log route. For those instances the adapter falls
back to identifying failing groups in available job logs, or returns commit
status `target_url` hints when logs cannot be read. Third-party status targets
are displayed only. Older forge versions can leave inline comments in an
unpublished pending review if an upstream error interrupts review submission.

## SEP-3415 events

Events support `events/list`, `events/poll`, and adaptive `events/stream` with
watermark heartbeats. Every subscription requires `repo`.

| Event | Optional filters |
| --- | --- |
| `issue.updated` | `label`, `assignee`, `state` |
| `pull_request.updated` | `base_branch`, `ignore_drafts` |
| `pull_request.review_submitted` | `author`, `state` (e.g. `APPROVED`) |
| `action_run.completed` | `workflow`, `branch`, `head_sha`, `conclusion` (e.g. `failure`) |

Bootstrap starts at the current watermark without historical replay. Cursors are
authenticated and scoped to the instance, token, event and filters; changing
these requires a new bootstrap. Conditional requests reuse `ETag` and
`Last-Modified` when provided and honor upstream rate-limit delays.

Event polling observes bounded snapshots; rapid intermediate updates can
coalesce. Review polling checks up to 30 recently updated PRs and 60 reviews per
PR. On older releases with only `/actions/tasks`, Actions completion is inferred
when all visible tasks for the run are terminal, using the repository's run
number. Releases with neither a runs nor a tasks API cannot emit
`action_run.completed`. The adapter reports truncated event results when a
collection or replay bound is reached.

## Verify

`cargo test --locked` runs the schema budget, offline tool dump, and mock HTTP
tests. Tests use synthetic data and do not contact a live forge.

## Container or native binary

Build locally with rootless Podman (or replace `podman` with `docker`). The first command after the build checks the schema without any credentials.

```sh
podman build -t localhost/feno-mcp-forgejo:local .
podman run --rm --network=none localhost/feno-mcp-forgejo:local --tools-json
# Export the variables described above before launching the connector.
podman run --rm -i --read-only --cap-drop=ALL --security-opt=no-new-privileges \
  --env FORGEJO_URL --env FORGEJO_TOKEN \
  localhost/feno-mcp-forgejo:local
```

Use `-i` without a TTY: MCP JSON-RPC uses stdin and stdout. The image runs as UID 65532. Pass secrets by environment variable name at runtime, never as build arguments. Use a `FORGEJO_URL` reachable from the container; `localhost` refers to the container itself.

For a release with a published image, `feno plugin install forgejo --method container` and `feno plugin enable forgejo --agent <agent-id> --method container` select the catalog's pinned GHCR image. Use `--method binary` for a native archive. Both modes expose the same tools and require the same host policy. See the [catalog guide](https://github.com/fenocroft/feno-plugins#native-and-container-delivery).
