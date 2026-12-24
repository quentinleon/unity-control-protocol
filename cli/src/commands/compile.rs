use std::fmt;
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::output;

use crate::client::BridgeClient;
use crate::config::LockFile;

use super::{Context, UnityLifecyclePolicy};

/// How long to wait, after the editor settles, for the tracked compilation to report completion.
const DIAGNOSTICS_POLL_SECS: u64 = 15;
/// How often to ask whether the tracked compilation has already failed.
const FAILURE_POLL: Duration = Duration::from_millis(250);
/// Cap on per-assembly compiler messages printed in human mode (full set is in --json).
const MAX_PRINTED_MESSAGES: usize = 50;

/// Carries compile-error details so `main` can render them (including in `--json` mode) and exit
/// nonzero. `ucp compile` used to always report success even when assemblies failed to compile;
/// this surfaces the real per-assembly compiler messages and fails the command on errors.
#[derive(Debug)]
pub struct CompileFailure {
    pub message: String,
    pub result: Value,
}

impl fmt::Display for CompileFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.message)
    }
}

impl std::error::Error for CompileFailure {}

pub async fn run(no_wait: bool, ctx: &Context) -> anyhow::Result<()> {
    let (project, lock, mut client) = super::connect_client(ctx).await?;

    super::enforce_active_scene_guard(
        &mut client,
        super::ActiveSceneGuardPolicy::block_if_dirty("trigger recompilation"),
    )
    .await?;

    let trigger_notice = output::delayed_notice("Triggering recompilation...", ctx.json);

    // A synchronous AssetDatabase.Refresh can take well over the default --timeout on
    // large projects; don't bound this call. Domain-reload waiting is handled below.
    let trigger = client
        .call_with_timeout("compile", serde_json::json!({}), None)
        .await?;
    let request_id = trigger.get("requestId").and_then(|v| v.as_i64());
    client.close().await;
    drop(trigger_notice);

    if no_wait {
        if ctx.json {
            output::print_json(&output::success_json(trigger));
        } else {
            output::print_success("Compilation triggered (not waiting)");
        }
        return Ok(());
    }

    // A compile that fails never reloads the domain, so waiting for the bridge to restart only
    // burns the whole "is it stable?" window. Watch for the failure alongside the normal wait and
    // report it as soon as the bridge has it; every other outcome still goes through the wait.
    let lifecycle = tokio::select! {
        diagnostics = wait_for_failed_compile(&lock, request_id) => {
            return report(ctx, "stable", Some(diagnostics), None);
        }
        lifecycle = super::await_unity_lifecycle(
            &project,
            Some(&lock),
            UnityLifecyclePolicy::restart_then_settle(
                "Waiting for compilation...",
                "compilation",
                5,
            ),
            ctx,
        ) => lifecycle?,
    };

    let bridge_status = match lifecycle
        .bridge_status
        .unwrap_or(crate::bridge_lifecycle::WaitStatus::Stable)
    {
        crate::bridge_lifecycle::WaitStatus::Restarted => "restarted",
        crate::bridge_lifecycle::WaitStatus::Stable => "stable",
        crate::bridge_lifecycle::WaitStatus::Available => "available",
        crate::bridge_lifecycle::WaitStatus::EditorNotRunning => "editor-not-running",
    };

    // Read back the per-assembly compiler diagnostics now that the editor has settled. Older
    // bridges without `compile/diagnostics` return None, in which case we keep the previous
    // behavior (report completion without an error breakdown) rather than failing.
    let diagnostics = collect_compile_diagnostics(ctx, request_id).await;
    report(ctx, bridge_status, diagnostics, Some(&lifecycle))
}

/// Print the outcome and turn compiler errors into a failing exit.
fn report(
    ctx: &Context,
    bridge_status: &str,
    diagnostics: Option<Value>,
    lifecycle: Option<&super::UnityLifecycleOutcome>,
) -> anyhow::Result<()> {
    let (error_count, warning_count) = match &diagnostics {
        Some(d) => (
            d.get("errorCount").and_then(|v| v.as_i64()).unwrap_or(0),
            d.get("warningCount").and_then(|v| v.as_i64()).unwrap_or(0),
        ),
        None => (0, 0),
    };

    let failed = error_count > 0;
    let mut result = serde_json::json!({
        "status": if failed { "failed" } else { "ok" },
        "bridge": bridge_status,
        "errorCount": error_count,
        "warningCount": warning_count,
    });
    match &diagnostics {
        // The per-assembly messages are the payload; the counts already sit at the top level.
        Some(d) => {
            result["messages"] = d.get("messages").cloned().unwrap_or_else(|| serde_json::json!([]));
            if d.get("truncated").and_then(|v| v.as_bool()).unwrap_or(false) {
                result["truncated"] = serde_json::json!(true);
            }
        }
        None => result["diagnosticsAvailable"] = serde_json::json!(false),
    }
    if let Some(lifecycle) = lifecycle {
        result = super::attach_lifecycle_log_status(result, lifecycle);
    }

    if failed {
        if !ctx.json {
            output::print_error(&format!(
                "Compilation failed: {error_count} error(s){}",
                if warning_count > 0 {
                    format!(", {warning_count} warning(s)")
                } else {
                    String::new()
                }
            ));
            print_messages(diagnostics.as_ref());
        }
        return Err(CompileFailure {
            message: format!("Compilation failed with {error_count} error(s)"),
            result,
        }
        .into());
    }

    if ctx.json {
        output::print_json(&output::success_json(result));
    } else if warning_count > 0 {
        output::print_success(&format!(
            "Compilation completed with {warning_count} warning(s)"
        ));
        print_messages(diagnostics.as_ref());
    } else {
        output::print_success("Compilation completed");
        if diagnostics.is_none() {
            output::print_info(
                "Compile diagnostics unavailable on this bridge; update the Unity bridge package to surface per-assembly errors.",
            );
        }
    }

    Ok(())
}

/// Resolves with the diagnostics once the compile we asked for has finished with errors and the
/// editor is idle again. Never resolves otherwise (success, an older bridge, a reload that takes
/// the socket down), so it is only useful raced against the regular lifecycle wait.
async fn wait_for_failed_compile(lock: &LockFile, request_id: Option<i64>) -> Value {
    if let Some(id) = request_id {
        if let Some(diagnostics) = poll_failed_compile(lock, id).await {
            return diagnostics;
        }
    }
    std::future::pending().await
}

async fn poll_failed_compile(lock: &LockFile, request_id: i64) -> Option<Value> {
    // The pre-compile lock on purpose: if its bridge goes away the domain is reloading, which a
    // failed compile never does.
    let mut client = BridgeClient::connect(lock).await.ok()?;
    client.handshake().await.ok()?;

    // Refresh and the explicit request can compile twice under one id, so the failure has to
    // hold for two polls in a row before it counts.
    let mut seen_before = false;
    loop {
        let diagnostics = client
            .call("compile/diagnostics", serde_json::json!({}))
            .await
            .ok()?;
        let status = client
            .call("editor/status", serde_json::json!({}))
            .await
            .ok()?;
        let failed = is_settled_failure(&diagnostics, &status, request_id);
        if failed && seen_before {
            client.close().await;
            return Some(diagnostics);
        }
        seen_before = failed;
        tokio::time::sleep(FAILURE_POLL).await;
    }
}

fn is_settled_failure(diagnostics: &Value, editor_status: &Value, request_id: i64) -> bool {
    let busy = |value: &Value, key: &str| value.get(key).and_then(Value::as_bool).unwrap_or(false);
    diagnostics.get("status").and_then(Value::as_str) == Some("completed")
        && diagnostics.get("requestId").and_then(Value::as_i64) == Some(request_id)
        && diagnostics
            .get("errorCount")
            .and_then(Value::as_i64)
            .unwrap_or(0)
            > 0
        && !busy(diagnostics, "compiling")
        && !busy(editor_status, "compiling")
        && !busy(editor_status, "updating")
}

/// Poll `compile/diagnostics` until the tracked compilation reports completion (or we time out).
/// Returns None when the bridge does not expose the method (older package) so the caller can
/// degrade gracefully instead of failing.
async fn collect_compile_diagnostics(ctx: &Context, request_id: Option<i64>) -> Option<Value> {
    let deadline = Instant::now() + Duration::from_secs(DIAGNOSTICS_POLL_SECS);
    let (_, _, mut client) = super::connect_client(ctx).await.ok()?;

    let outcome = loop {
        match client
            .call("compile/diagnostics", serde_json::json!({}))
            .await
        {
            Ok(value) => {
                let status = value
                    .get("status")
                    .and_then(|v| v.as_str())
                    .unwrap_or("idle");
                let request_matches = match request_id {
                    Some(id) => value.get("requestId").and_then(|v| v.as_i64()) == Some(id),
                    None => true,
                };
                let done = status == "completed" && request_matches;
                // Break with the freshest snapshot once the compile completes or we time out.
                if done || Instant::now() >= deadline {
                    break Some(value);
                }
            }
            // Method missing on an older bridge, or a transient error: degrade to no breakdown.
            Err(_) => break None,
        }
        tokio::time::sleep(Duration::from_millis(400)).await;
    };

    client.close().await;
    outcome
}

/// Print compiler messages (errors first, then warnings) in human mode, capped to keep output
/// readable; the full list is always present in `--json`.
fn print_messages(diagnostics: Option<&Value>) {
    let Some(messages) = diagnostics
        .and_then(|d| d.get("messages"))
        .and_then(|m| m.as_array())
    else {
        return;
    };

    let mut ordered: Vec<&Value> = messages.iter().collect();
    ordered.sort_by_key(|m| match m.get("type").and_then(|v| v.as_str()) {
        Some("error") => 0,
        Some("warning") => 1,
        _ => 2,
    });

    for message in ordered.iter().take(MAX_PRINTED_MESSAGES) {
        let kind = message
            .get("type")
            .and_then(|v| v.as_str())
            .unwrap_or("info");
        let text = message
            .get("message")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let file = message.get("file").and_then(|v| v.as_str()).unwrap_or("");
        let line = message.get("line").and_then(|v| v.as_i64()).unwrap_or(0);
        let assembly = message
            .get("assembly")
            .and_then(|v| v.as_str())
            .unwrap_or("");

        let location = if file.is_empty() {
            assembly.to_string()
        } else {
            format!("{file}:{line}")
        };
        eprintln!("  [{kind}] {location}: {text}");
    }

    if ordered.len() > MAX_PRINTED_MESSAGES {
        eprintln!(
            "  ... {} more message(s); use --json for the full list",
            ordered.len() - MAX_PRINTED_MESSAGES
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const IDLE: fn() -> Value = || json!({"compiling": false, "updating": false});

    fn diagnostics(status: &str, request_id: i64, errors: i64, compiling: bool) -> Value {
        json!({
            "status": status, "requestId": request_id, "errorCount": errors, "compiling": compiling
        })
    }

    #[test]
    fn a_finished_compile_with_errors_is_a_settled_failure() {
        assert!(is_settled_failure(
            &diagnostics("completed", 7, 2, false),
            &IDLE(),
            7
        ));
    }

    #[test]
    fn anything_else_keeps_waiting() {
        for not_yet in [
            diagnostics("completed", 7, 0, false),
            diagnostics("compiling", 7, 2, false),
            diagnostics("completed", 6, 2, false),
            diagnostics("completed", 7, 2, true),
        ] {
            assert!(!is_settled_failure(&not_yet, &IDLE(), 7), "{not_yet}");
        }
        for busy in [
            json!({"compiling": true, "updating": false}),
            json!({"compiling": false, "updating": true}),
        ] {
            assert!(!is_settled_failure(
                &diagnostics("completed", 7, 2, false),
                &busy,
                7
            ));
        }
    }
}
