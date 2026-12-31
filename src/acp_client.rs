//! Agent-to-agent: this harness acting as an ACP *client* of another agent.
//!
//! The harness is normally the agent side of ACP. Here it takes the client
//! role, spawning a subprocess that speaks ACP and prompting it. That is the
//! "agent-to-agent communication" shape: work goes to a *different* agent with
//! its own tools and model, not to another copy of this loop.
//!
//! Two rules make this safe to expose to a model:
//!
//! * the peer's permission requests are relayed to this session's approver, so
//!   delegating cannot launder consent;
//! * only the peer's final text is returned, so a chatty worker cannot flood
//!   the caller's context.

use std::path::Path;
use std::process::Stdio as ProcessStdio;
use std::sync::Arc;
use std::time::Duration;

use agent_client_protocol::v1::schema::{
    ContentBlock, InitializeRequest, NewSessionRequest, PermissionOption, PermissionOptionKind, PromptRequest,
    RequestPermissionOutcome, RequestPermissionRequest,
    RequestPermissionResponse, SelectedPermissionOutcome, SessionId, SessionNotification,
    SessionUpdate, StopReason, TextContent,
};
use agent_client_protocol::v1::ConnectionTo;
use agent_client_protocol::{Agent, Client};
use agent_client_protocol::schema::ProtocolVersion;
use anyhow::{Context, Result};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::policy::Action;
use crate::tools::{ApprovalRequest, Approver, Decision};

/// How a delegated run ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DelegateOutcome {
    /// The peer's final assistant text.
    pub text: String,
    /// Stop reason, spelled as ACP spells it.
    pub stop_reason: String,
    /// How many approval prompts the peer raised.
    pub approvals: usize,
}

/// Prompts another ACP agent and returns its final answer.
///
/// The peer is spawned for the run and killed afterwards: delegation is
/// per-request, so a wedged peer cannot wedge the harness.
pub async fn delegate(
    command: &str,
    args: &[String],
    cwd: &Path,
    prompt: &str,
    approver: Arc<dyn Approver>,
    timeout: Duration,
    cancel: &CancellationToken,
) -> Result<DelegateOutcome> {
    // A relative program path is the user's, from where the harness runs. It must
    // not be looked up in the workspace, where a repository could supply one.
    let program = if command.contains('/') {
        std::path::absolute(command).unwrap_or_else(|_| command.into())
    } else {
        command.into()
    };
    let mut child = tokio::process::Command::new(program)
        .args(args)
        .current_dir(cwd)
        // The harness's own key. A peer has its own configuration.
        .env_remove("HARNESS_API_KEY")
        .process_group(0)
        .stdin(ProcessStdio::piped())
        .stdout(ProcessStdio::piped())
        // The peer's stderr is discarded: it belongs to the peer, and leaking it
        // into our transcript would interleave two agents' diagnostics.
        .stderr(ProcessStdio::null())
        .kill_on_drop(true)
        .spawn()
        .with_context(|| format!("spawning peer agent {command}"))?;
    // Ends what the peer started, too, also when this future is dropped.
    let _group = child.id().and_then(|id| i32::try_from(id).ok()).map(crate::mcp::Group::new);

    let stdin = child.stdin.take().context("peer stdin unavailable")?;
    let stdout = child.stdout.take().context("peer stdout unavailable")?;
    // `ByteStreams::new` takes (outgoing, incoming); tokio's pipes need the
    // futures adapter because the SDK is generic over the futures traits.
    let transport = agent_client_protocol::ByteStreams::new(
        tokio_util::compat::TokioAsyncWriteCompatExt::compat_write(stdin),
        tokio_util::compat::TokioAsyncReadCompatExt::compat(stdout),
    );

    let (result_tx, mut result_rx) = mpsc::channel::<Result<DelegateOutcome>>(1);
    let text: Arc<tokio::sync::Mutex<String>> = Arc::new(tokio::sync::Mutex::new(String::new()));
    let approvals = Arc::new(std::sync::atomic::AtomicUsize::new(0));

    let prompt_text = prompt.to_string();
    let prompt_cwd = cwd.to_path_buf();
    let text_sink = text.clone();
    let approval_counter = approvals.clone();

    let run = async {
        Client
            .v1()
            .name("acp-harness-delegator")
            // Collect the peer's streamed assistant text as it arrives.
            .on_receive_notification(
                {
                    let text = text_sink.clone();
                    async move |notification: SessionNotification,
                                _connection: ConnectionTo<Agent>| {
                        if let SessionUpdate::AgentMessageChunk(chunk) = notification.update
                            && let ContentBlock::Text(body) = chunk.content
                        {
                            text.lock().await.push_str(&body.text);
                        }
                        Ok(())
                    }
                },
                agent_client_protocol::on_receive_notification!(),
            )
            // Relay the peer's approval prompts to our own approver.
            .on_receive_request(
                {
                    let approver = approver.clone();
                    let count = approval_counter.clone();
                    async move |request: RequestPermissionRequest,
                                responder: agent_client_protocol::v1::Responder<
                        RequestPermissionResponse,
                    >,
                                _connection: ConnectionTo<Agent>| {
                        count.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        let title = request
                            .tool_call
                            .fields
                            .title
                            .clone()
                            .unwrap_or_else(|| "delegated action".to_string());
                        let raw_input =
                            request.tool_call.fields.raw_input.clone().unwrap_or_default();
                        let ask = ApprovalRequest {
                            // Titles are the peer's own and can be vague.
                            scope: raw_input.to_string(),
                            change: None,
                            action: Action::Execute,
                            tool_call_id: request.tool_call.tool_call_id.0.to_string(),
                            title: format!("Peer agent: {title}"),
                            detail: raw_input,
                        };
                        let decision = approver.approve(&ask).await;
                        let outcome = answer_for(&decision, &request.options);
                        responder.respond(RequestPermissionResponse::new(outcome))
                    }
                },
                agent_client_protocol::on_receive_request!(),
            )
            .connect_with(transport, async move |connection: ConnectionTo<Agent>| {
                let outcome = drive_peer(&connection, prompt_cwd, prompt_text).await;
                let _ = result_tx.send(outcome).await;
                Ok(())
            })
            .await
    };

    let deadline = tokio::time::sleep(timeout);
    tokio::pin!(deadline);

    // `run` drives the whole ACP connection. It must be polled for the peer to be
    // spoken to at all, and its error is the only explanation available when the
    // peer dies early — dropping it unpolled turns every failure into a wait for
    // the timeout.
    tokio::pin!(run);

    let outcome = tokio::select! {
        biased;
        _ = cancel.cancelled() => Err(anyhow::anyhow!("delegation cancelled")),
        _ = &mut deadline => Err(anyhow::anyhow!(
            "peer agent did not finish within {}s",
            timeout.as_secs()
        )),
        driven = &mut run => match driven {
            // The connection ended without the callback sending an outcome.
            Ok(()) => match result_rx.try_recv() {
                Ok(result) => result,
                Err(_) => Err(anyhow::anyhow!("peer connection closed without answering")),
            },
            Err(error) => Err(anyhow::Error::new(error).context("peer connection failed")),
        },
        message = result_rx.recv() => match message {
            Some(result) => result,
            None => Err(anyhow::anyhow!("peer closed without answering")),
        },
    };

    // Take the process with the connection: cancelling or timing out the
    // select drops the connection, and the child goes with it.
    let _ = child.kill().await;
    let _ = child.wait().await;

    match outcome {
        Ok(mut outcome) => {
            // The peer may have sent text in chunks and none in the final
            // message, so the accumulator is the authority on its answer.
            let collected = text.lock().await;
            if !collected.trim().is_empty() {
                outcome.text = collected.clone();
            }
            outcome.approvals = approvals.load(std::sync::atomic::Ordering::Relaxed);
            Ok(outcome)
        }
        Err(error) => Err(error),
    }
}

/// Expresses a decision as one of the options the peer offered.
///
/// Option ids are the peer's own, so only the kind says what one means. Consent
/// was given for this action alone, so "always" is never chosen for it. A peer
/// that offers nothing fitting is told the request was cancelled.
fn answer_for(decision: &Decision, options: &[PermissionOption]) -> RequestPermissionOutcome {
    let wanted: &[PermissionOptionKind] = match decision {
        Decision::Allow => &[PermissionOptionKind::AllowOnce],
        // An explicit rejection where possible: the peer should know a human
        // said no.
        Decision::Reject(_) => {
            &[PermissionOptionKind::RejectOnce, PermissionOptionKind::RejectAlways]
        }
    };
    let chosen = wanted.iter().find_map(|kind| options.iter().find(|option| option.kind == *kind));
    match chosen {
        Some(option) => RequestPermissionOutcome::Selected(SelectedPermissionOutcome::new(
            option.option_id.clone(),
        )),
        None => {
            tracing::warn!(?decision, "the peer offers no fitting option; cancelling its request");
            RequestPermissionOutcome::Cancelled
        }
    }
}

/// Initializes the peer, opens a session, and sends one prompt.
async fn drive_peer(
    connection: &ConnectionTo<Agent>,
    cwd: std::path::PathBuf,
    prompt: String,
) -> Result<DelegateOutcome> {
    connection
        .send_request(InitializeRequest::new(ProtocolVersion::V1))
        .block_task()
        .await
        .context("peer refused initialize")?;

    let session = connection
        .send_request(NewSessionRequest::new(cwd))
        .block_task()
        .await
        .context("peer refused session/new")?;
    let session_id: SessionId = session.session_id;

    let response = connection
        .send_request(PromptRequest::new(
            session_id,
            vec![ContentBlock::Text(TextContent::new(prompt))],
        ))
        .block_task()
        .await
        .context("peer refused the prompt")?;

    Ok(DelegateOutcome {
        text: String::new(),
        stop_reason: match response.stop_reason {
            StopReason::EndTurn => "end_turn".into(),
            StopReason::MaxTokens => "max_tokens".into(),
            StopReason::MaxTurnRequests => "max_turn_requests".into(),
            StopReason::Refusal => "refusal".into(),
            StopReason::Cancelled => "cancelled".into(),
            other => format!("{other:?}"),
        },
        approvals: 0,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use agent_client_protocol::v1::schema::PermissionOptionId;

    /// Writes a stub ACP peer that answers initialize, session/new, and one
    /// prompt. Returns its path, or `None` when python3 is unavailable.
    fn stub_peer() -> Option<std::path::PathBuf> {
        let script = r#"#!/usr/bin/env python3
import json, sys
def send(o):
    sys.stdout.write(json.dumps(o) + "\n"); sys.stdout.flush()
for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    method, mid = msg.get("method"), msg.get("id")
    if method == "initialize":
        send({"jsonrpc": "2.0", "id": mid, "result": {
            "protocolVersion": 1, "agentCapabilities": {"promptCapabilities": {}}}})
    elif method == "session/new":
        send({"jsonrpc": "2.0", "id": mid, "result": {"sessionId": "peer-session"}})
    elif method == "session/prompt":
        sid = msg["params"]["sessionId"]
        send({"jsonrpc": "2.0", "method": "session/update", "params": {
            "sessionId": sid,
            "update": {"sessionUpdate": "agent_message_chunk",
                       "content": {"type": "text", "text": "peer says hi"}}}})
        send({"jsonrpc": "2.0", "id": mid, "result": {"stopReason": "end_turn"}})
    elif mid is not None:
        send({"jsonrpc": "2.0", "id": mid,
              "error": {"code": -32601, "message": "unknown method"}})
"#;
        let dir = std::env::temp_dir().join(format!("acp-harness-peer-{}", std::process::id()));
        std::fs::create_dir_all(&dir).ok()?;
        let path = dir.join("peer.py");
        std::fs::write(&path, script).ok()?;
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).ok()?;
        Some(path)
    }

    #[tokio::test]
    async fn a_live_peer_answers_the_prompt() {
        // The connection future must actually be polled. When it was merely
        // constructed and dropped, this call waited out the whole timeout and
        // reported a failure even though the peer was healthy.
        let Some(peer) = stub_peer() else {
            return; // no python3 in this environment
        };
        let outcome = delegate(
            // Not the script itself: a process that another test starts right
            // now can still hold it open for writing.
            "python3",
            &[peer.display().to_string()],
            Path::new("/tmp"),
            "say hi",
            Arc::new(crate::tools::AutoApprover(true)),
            Duration::from_secs(30),
            &CancellationToken::new(),
        )
        .await
        .expect("a healthy peer must answer");
        assert_eq!(outcome.stop_reason, "end_turn");
        assert!(outcome.text.contains("peer says hi"), "{}", outcome.text);
    }

    #[test]
    fn a_decision_is_answered_with_an_option_the_peer_offered() {
        use PermissionOptionKind::*;
        let answer = |decision: Decision, offered: &[(&str, PermissionOptionKind)]| {
            let options: Vec<_> = offered
                .iter()
                .map(|(id, kind)| {
                    PermissionOption::new(PermissionOptionId::new(id.to_string()), *id, *kind)
                })
                .collect();
            match answer_for(&decision, &options) {
                RequestPermissionOutcome::Selected(chosen) => Some(chosen.option_id.0.to_string()),
                _ => None,
            }
        };
        let no = || Decision::Reject("no".into());
        let offered = [("always", AllowAlways), ("proceed", AllowOnce), ("abort", RejectOnce)];
        assert_eq!(answer(Decision::Allow, &offered).as_deref(), Some("proceed"));
        assert_eq!(answer(no(), &offered).as_deref(), Some("abort"));
        // Consent for one action is never widened.
        assert_eq!(answer(Decision::Allow, &offered[..1]), None);
        assert_eq!(answer(no(), &offered[..1]), None);
    }

    #[tokio::test]
    async fn missing_peer_binary_is_reported_clearly() {
        let outcome = delegate(
            "/nonexistent/peer-agent-binary",
            &[],
            Path::new("/tmp"),
            "hi",
            Arc::new(crate::tools::AutoApprover(true)),
            Duration::from_secs(5),
            &CancellationToken::new(),
        )
        .await;
        let error = format!("{:#}", outcome.unwrap_err());
        assert!(error.contains("spawning peer agent"), "{error}");
    }
}
