# frona-harness

Embed model and tool execution in a Rust application. Start with a text run, add
structured output and feedback, or take control of individual model and tool calls.
The harness does not require a Frona server, database, User, Chat, or Agent record.

## SDK modules

| Module | Responsibility |
| --- | --- |
| `harness` | Construct a harness and configure execution controls, budgets, hooks, progress, and reports. |
| `turn` | Drive one input automatically or manually, dispatch tools, and refine structured output. |
| `session` | Coordinate turns, steering, queues, approvals, and session recovery. |
| `conversation` | Maintain the transcript, pair actions with results, and project the model's context. |
| `persistence` | Read session history, encode and replay records, and store JSONL files. |
| `inference` | Configure and invoke models and providers. |
| `tools` | Define and register tools and manage background executions. |

## Install

```toml
[dependencies]
frona-harness = "0.1"
rig-core = { version = "0.47.1", features = ["reqwest"] }
tokio = { version = "1", features = ["macros", "rt"] }
```

## Run a model

This example uses a Rig OpenAI client and reads `OPENAI_API_KEY` from the environment.
The model name is chosen by the application.

```rust no_run
use frona_harness::{harness::Harness, inference::Model};
use rig_core::providers::openai::OpenAI;

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let client = OpenAI::from_env()?;
    let model = Model::from_rig(client.responses("gpt-5-mini"))?;
    let harness = Harness::new(model);
    let answer = harness.run("Explain Rust ownership in two sentences").await?;
    println!("{answer}");
    Ok(())
}
```

Use `ModelAdapter` for an application-owned model implementation. Reuse a `Harness`
across turns. `harness.run(input)` returns a `TurnBuilder`. Await it to drive one turn
automatically, or call `.manual()` to get a `ManualTurn` and advance it one step at a time.

For a chat, create one session with `harness.session().start().await?` and reuse it
across messages. Use `chat.send_and_wait(input).await?` to get a `TurnResult` directly.
Use `send` when you need a turn handle. Both methods steer an active turn. `queue` accepts the input
immediately and schedules it after the active turn, in FIFO order. Each call returns a
turn handle. Use `turn.wait().await?` for the next request for human input or a
terminal result, including the ID of a turn that took over. Use `turn.wait_until_finished()`
when another caller handles approvals and you only want the terminal state.
See [steering][example-steering] for follow-ups and [session_jsonl][example-session-jsonl]
for file-backed history. To reopen a chat, use `session().open(store)` for a
read/write adapter or `session().open_from(reader)` for initial history only.
Call `session.resume().await?` to schedule unfinished work.

A host factory can use `Harness::bind(user_id, chat_id, initialize)` to return a
single-use SDK harness. `chat_id` is optional. Calling `run(input)` consumes the
binding. Its async initializer receives the SDK run and input on first execution,
so dropping the harness or unpolled run performs no host writes. For manual
driving, explicitly await `run.start()` to initialize it.

Use `.on_start(|token| ...)` to register activity for the lifetime of a run. The
hook receives the configured cancellation token and returns a guard. The SDK
holds the guard through model calls, tool calls, and verification, then drops it
when execution ends or the running future is dropped. Creating a builder leaves
the hook pending. Calling `.manual()` starts the hook.

## Annotated tools and context

On both run and session builders, `.tool(tool)` and `.tools(registry)` append
registrations. Duplicate tool names produce a registration error. Likewise,
`.hook(hook)` and `.hooks(hooks)` append hooks in order.

Tools are ordinary async functions registered by function reference. The harness
recognizes `ToolContext` by type and excludes it from the model's argument schema.
Tools are installed explicitly; application authorization belongs in the tool or
in a `before_tool` callback. Each `before_tool` or `tool_call_hook` registration
appends a hook. Before invocation, hooks run in registration order until one
rejects, stops, or fails. After the tool result commits, result hooks run in
registration order until one stops the run.

```rust no_run
use frona_harness::{harness::Harness, tools::{ToolContext, ToolError, tool}};

/// Add two integers.
#[tool]
async fn add(left: i64, right: i64) -> Result<i64, ToolError> {
    Ok(left + right)
}

/// Return this invocation's identifier.
#[tool]
async fn invocation(ctx: ToolContext<'_>) -> Result<String, ToolError> {
    Ok(ctx.call_id.clone().unwrap_or_default())
}

# async fn example(harness: &Harness<'_>) -> Result<(), Box<dyn std::error::Error>> {
let answer = harness.run("Add 2 and 3").tool(add).tool(invocation).await?;
# Ok(())
# }
```

For application state, closure tools can borrow local values. See the `tools` and
`manual` examples. Spawning execution requires an owned, `Send`, `'static` future.

## Human input in a session

Return `ToolOutcome::PendingInput { prompt, request }` from a tool to pause its turn.
The session records the request with the originating tool call and exits the tool loop.
The tool releases its concurrency slot. Use a history adapter such as `JsonlSession`
to keep the request across restarts.

The host receives `TurnResult::NeedsInput { requests }` from `turn.wait()`. Each
request includes its ID, prompt, and JSON payload. Calling
`session.resolve(id, answer)` passes the saved request and the host's JSON answer to
the registered tool's `on_resume` method. Closure-based tools can supply this
callback with `.with_resume(...)`. Calling `session.deny(id, reason)` records
failure feedback directly. Wait on the same turn again to see outstanding
requests or the final result. After reopening a session, retrieve the handle with
`session.turn(turn_id).await?`. The low-level `session.events()` feed is available
for clients that display individual tool calls. The model continues once every pending request in its
turn has a result. If steering already published an execution ID, the model
retrieves that result with `wait(id)`. See the [approval example][example-approval].

## Concurrent tool execution

Automatic runs execute sibling tool calls concurrently, up to the available CPU
count clamped to 2–8. Override the limit with
`.max_concurrent_tool_calls(NonZeroUsize::new(4).unwrap())`; use `1` for sequential
execution. Manual loops can use `session.execute_tools(&actions).await`.

Distinct tool instances overlap. Repeated calls to the same registered mutable
`Tool` stay serial, preserving borrowed application state. Tools finish in any
order; the next model request retains proposal order. Cancellation and terminal
failures leave interrupted calls unfinished. Budget refusal lets already admitted
calls finish, without starting queued calls.

The server uses separate invocation instances, allowing repeated calls to the
same server tool to overlap. Configure `inference.max_concurrent_tool_calls` in
server settings or YAML; zero is invalid. The limit applies per response batch,
not globally across chats or nested runs. Tools sharing external mutable resources
must coordinate access, or the application can select sequential execution.

## Structured feedback loops

Add `serde` with its `derive` feature and `schemars` to your dependencies. The
inspector can be asynchronous and can return a different accepted result type.

```rust no_run
use frona_harness::{turn::Decision, harness::Harness};
use schemars::JsonSchema;
use serde::Deserialize;

#[derive(Deserialize, JsonSchema)]
struct Draft { title: String }

# async fn example(harness: &Harness<'_>) -> Result<(), Box<dyn std::error::Error>> {
let title = harness.run("Give this article a title")
    .structured::<Draft>()
    .inspect(async |draft| {
        Ok::<_, String>(if draft.title.trim().is_empty() {
            Decision::revise("Supply a nonempty title")
        } else {
            Decision::accept(draft.title)
        })
    })
    .await?;
# Ok(())
# }
```

Use `.verify(check)` when the caller wants the submitted value unchanged. The
check borrows the submission. Return `Ok(Ok(()))` to accept it, `Ok(Err(feedback))`
to request a revision, or an outer `Err` if verification itself failed.

Only explicit acceptance completes refinement. A retained candidate in an
`Incomplete` outcome is unfinished work and needs application revalidation before
any domain commit.

## Custom loops and execution policy

Call `.manual()` on a configured run to obtain a session. Use `call_model()` to
request a turn, inspect its actions, and `execute()` or `reject()` each proposed
action. Await state-changing operations, including `reject()`, `accept()`, and
`finish()`: successful completion includes the required history write. Automatic and manual execution
share conversation management, tool-call pairing, and budget admission.

Use `.budget_limits(limits)` for a fresh per-run budget. Reuse a `DefaultBudget` across runs or implement `Budget` for a custom policy. Admission happens before
every model/tool call; already-admitted calls may finish after exhaustion.
Compaction is enabled by default and can be disabled with `disable_compaction()`;
context overflow checks remain active. `subscribe_progress()` adds optional bounded progress.

## Features and recovery

| Feature | Default | Purpose |
|---|---|---|
| `jsonl` | Off | File-backed history and explicit resume |

Runs work in memory by default. Attach an owned `HistoryWriter` with
`.history_writer(writer)` to require asynchronous persistence. Database adapters
and the JSONL writer share the same commit ordering and failure tracking; no
separate flush is required. A failed or dropped commit retains an uncertain
pending record and blocks further transitions until explicit reconciliation.

Use `HistoryReader::read_messages().await` for the model-facing messages from a
JSONL file or a database-backed chat. The JSONL reader opens and replays the file
when read. The chat reader projects stored messages and tool calls through its
conversation builder. Use `Jsonl::open(path).await` for file-specific recovery
state such as checkpoints and pending actions.

File creation is synchronous. Replay and durable commits are awaited. Dropping a commit does not guarantee that its underlying
file or database operation stopped. Coordinate storage before resuming it.

With `jsonl`, history can be loaded without
execution and continued through `Harness::resume`. The caller restores model/tool
dependencies and budget policy, coordinates writers, and makes interrupted tools
safe to repeat. Checkpoints do not restore budget usage or grant acceptance.

## Examples

The package includes [basic][example-basic], [tools][example-tools], [refinement][example-refinement], [manual][example-manual], [budgets][example-budgets], [workspace][example-workspace],
[progress][example-progress], [rig][example-rig], [jsonl][example-jsonl],
[steering][example-steering], and [session_jsonl][example-session-jsonl] examples.

| Reusable session example | What it demonstrates |
| --- | --- |
| [Steering][example-steering] | Send a correction with `send`, defer a message with `queue`, or cancel with `turn.cancel()`. |
| [Background tools][example-background_tools] | Run a fast and a slow tool together. The model uses the execution ID to wait for or cancel the build. |
| [Approval][example-approval] | Return `ToolOutcome::PendingInput` to pause the turn. Answer with `session.resolve` to invoke the registered continuation from saved history, or deny the request. |
| [Session host][example-session_host] | Handle a command locally, share a model budget, and log admission through a session hook. |
| [JSONL session][example-session-jsonl] | Reopen a chat and continue with file-backed or in-memory history. |

From a source checkout:

```sh
cargo run -p frona-harness --example steering
cargo run -p frona-harness --example background_tools
cargo run -p frona-harness --example approval
cargo run -p frona-harness --example session_jsonl --features jsonl
cargo run -p frona-harness --example tools
cargo run -p frona-harness --example manual
cargo run -p frona-harness --example jsonl --features jsonl
```

The scripted examples run without provider credentials; `rig` demonstrates a live
provider client. See the API reference.

## License

MIT. See `LICENSE`. This license covers this crate; dependencies have their own licenses.

[example-steering]: examples/steering.rs
[example-session-jsonl]: examples/session_jsonl.rs
[example-basic]: examples/basic.rs
[example-budgets]: examples/budgets.rs
[example-jsonl]: examples/jsonl.rs
[example-manual]: examples/manual.rs
[example-progress]: examples/progress.rs
[example-refinement]: examples/refinement.rs
[example-rig]: examples/rig.rs
[example-tools]: examples/tools.rs
[example-workspace]: examples/workspace.rs

[example-approval]: examples/approval.rs
[example-background_tools]: examples/background_tools.rs
[example-session_host]: examples/session_host.rs
