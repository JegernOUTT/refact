use futures::future::BoxFuture;
use serde_json::{json, Value};

use super::chat::{message_rows, messages_schema, range, ROLES};
use super::common::{failed, to_value};
use super::{EngineClass, EngineCtx, EngineError, EngineFn, EngineOutput};

pub fn functions() -> Vec<EngineFn> {
    vec![
        EngineFn {
            name: "chats.live",
            summary: "Chats loaded in the engine now with state, mode, kind, project and goal (status, the stage its controller last published, and changes: how many status, progress, attempt and event changes its goal recorded, the since of a goal_changed watch on the chat's own goal); a chat busy right now is reported as busy. Child chats see only their own tree.",
            class: EngineClass::Read,
            input: || json!({"type":"object","additionalProperties":false,"properties":{"include_internal":{"type":"boolean","description":"Include internal and buddy chats; false by default."}}}),
            output: || Some(json!({"type":"object","required":["chats","total","truncated"],"properties":{"chats":{"type":"array","items":{"type":"object","properties":{"id":{"type":"string"},"alias":{"type":"string"},"title":{"type":"string"},"mode":{"type":"string"},"state":{"type":"string"},"paused":{"type":"boolean"},"kind":{"enum":["chat","subagent","buddy","internal"]},"project_root":{"type":"string"},"idle_ms":{"type":"integer"},"this_chat":{"type":"boolean"},"own_tree":{"type":"boolean"},"run":{"type":"integer","description":"The current run of a busy chat; pass it to chats.abort(run=) to stop only that run."},"goal":{"type":"object","description":"status, active, progress: the published stage, activity, next decision, blocker and last progress (null when none was published), and changes: the count a goal_changed watch on this chat's own goal compares."}}}},"total":{"type":"integer"},"truncated":{"type":"boolean"}}})),
            handler: live,
            preview: None,
            timeout: None,
        },
        EngineFn {
            name: "chats.list",
            summary: "Saved chats, newest first, with title, mode, model, size, tokens, cost and task links; page with cursor.",
            class: EngineClass::Read,
            input: || json!({"type":"object","additionalProperties":false,"properties":{
                "limit":{"type":"integer","minimum":1,"maximum":200,"description":"Chats per page; 50 by default."},
                "cursor":{"type":"string","minLength":1,"description":"next_cursor of the previous page."},
                "displayable_only":{"type":"boolean","description":"Only chats the chat list shows; true by default."}
            }}),
            output: || Some(json!({"type":"object","required":["items","has_more"],"properties":{"items":{"type":"array","items":{"type":"object"}},"next_cursor":{"type":"string"},"has_more":{"type":"boolean"},"total_count":{"type":"integer"}}})),
            handler: list,
            preview: None,
            timeout: None,
        },
        EngineFn {
            name: "chats.revisions",
            summary: "History revisions kept for another chat of this project, newest first: for a saved chat, chats.patch, chats.edit_message, chats.remove_message and chats.retry_from each keep the history they replace (a chat that was never saved keeps none). Revisions are deleted with the chat. chats.restore_revision restores one into a new chat; a revision never undoes file edits or other effects.",
            class: EngineClass::Read,
            input: || json!({"type":"object","additionalProperties":false,"required":["chat_id"],"properties":{"chat_id":{"type":"string","minLength":1}}}),
            output: || Some(json!({"type":"object","required":["chat_id","revisions"],"properties":{"chat_id":{"type":"string"},"revisions":{"type":"array","items":{"type":"object","properties":{"id":{"type":"string"},"created_at_ms":{"type":"integer"},"operation":{"type":"string"},"messages":{"type":"integer"}}}}}})),
            handler: revisions,
            preview: None,
            timeout: None,
        },
        EngineFn {
            name: "chats.requests",
            summary: "Requests and assignments sent by or to this chat in this project, plus those sent to or for the goal work this chat directs now (via_work), newest first, with their status (open, accepted, replied, declined, withdrawn, done), reply and direction: outgoing (this chat sent it), incoming (this chat answers it) or not_directed_here (sent to this chat for work it no longer directs; whoever directs that work now answers it). They are stored with the project, so they survive a restart and the loss of the chats that exchanged them; a chat that takes over the work answers and withdraws them.",
            class: EngineClass::Read,
            input: || json!({"type":"object","additionalProperties":false,"properties":{"open_only":{"type":"boolean","description":"Only open and accepted ones; false by default."}}}),
            output: || Some(json!({"type":"object","required":["requests"],"properties":{"requests":{"type":"array","items":{"type":"object"}}}})),
            handler: requests,
            preview: None,
            timeout: None,
        },
        EngineFn {
            name: "chats.wait",
            summary: "Wait until any_of or all_of these conditions hold, up to timeout_secs: {\"reply\": id} (a request or assignment closed), {\"accepted\": id}, {\"idle\": chat_id} (that chat finished its turn; only chats of this project in this chat's tree), {\"at_ms\": t} (a deadline), and scoped watches on one piece of work: {\"custody_changed\": work_id, \"since\": custody_revision}, {\"goal_changed\": work_id, \"since\": n} (it changed after you saw n: for durable work n is its state revision, for a chat's own goal n is goal.changes from chats.live, which counts recorded status, progress, attempt and event changes but not plan or note edits; a since ahead of the current value is an error, for example after an own goal became durable work), {\"landed\": work_id} (a landing was recorded), {\"needs_reconciliation\": work_id} (an interrupted attempt is unreconciled), {\"publication_changed\": artifact_link, \"sha256\": digest} (superseded or removed). work_id is durable work or the goal of a chat open now; unknown work is an error. Returns which conditions matched and which are pending; a timeout stops waiting, never the work.",
            class: EngineClass::Read,
            input: || json!({"type":"object","additionalProperties":false,"properties":{
                "any_of":{"type":"array","minItems":1,"maxItems":20,"items":{"type":"object"}},
                "all_of":{"type":"array","minItems":1,"maxItems":20,"items":{"type":"object"}},
                "timeout_secs":{"type":"integer","minimum":0,"maximum":600,"description":"60 by default."}
            }}),
            output: || Some(json!({"type":"object","required":["satisfied","matched","pending"],"properties":{"satisfied":{"type":"boolean"},"matched":{"type":"array"},"pending":{"type":"array"},"timed_out":{"type":"boolean"}}})),
            handler: wait,
            preview: None,
            timeout: Some(std::time::Duration::from_secs(660)),
        },
        EngineFn {
            name: "chats.artifacts",
            summary: "Python artifacts another chat of this project published, by path with size and time. Read one with chats.read_artifact or copy it here with chats.import_artifact; neither gives write access to that chat's workspace.",
            class: EngineClass::Read,
            input: || json!({"type":"object","additionalProperties":false,"required":["chat_id"],"properties":{"chat_id":{"type":"string","minLength":1}}}),
            output: || Some(json!({"type":"object","required":["chat_id","artifacts"],"properties":{"chat_id":{"type":"string"},"artifacts":{"type":"array","items":{"type":"object","properties":{"path":{"type":"string"},"link":{"type":"string"},"bytes":{"type":"integer"},"modified_at_ms":{"type":"integer"}}}},"truncated":{"type":"boolean","description":"True when more artifacts exist than were listed."},"unreadable":{"type":"integer","description":"Folders or entries that could not be read and are missing from the listing."}}})),
            handler: artifacts,
            preview: None,
            timeout: None,
        },
        EngineFn {
            name: "chats.read_artifact",
            summary: "Read a Python artifact of any chat of this project by its refact://artifact/<chat>/<path> link (at most 1 MiB): text, or base64 for binary, with its sha256 digest so evidence can pin this exact version. Privacy rules for this chat's model apply.",
            class: EngineClass::Read,
            input: || json!({"type":"object","additionalProperties":false,"required":["link"],"properties":{"link":{"type":"string","minLength":1,"maxLength":1200}}}),
            output: || Some(json!({"type":"object","required":["chat_id","path","bytes","sha256"],"properties":{"chat_id":{"type":"string"},"path":{"type":"string"},"bytes":{"type":"integer"},"sha256":{"type":"string"},"text":{"type":"string"},"base64":{"type":"string"}}})),
            handler: read_artifact,
            preview: None,
            timeout: None,
        },
        EngineFn {
            name: "chats.activity",
            summary: "Chats in this project that need attention: running, retrying, failed or with schedules.",
            class: EngineClass::Read,
            input: || json!({"type":"object","additionalProperties":false,"properties":{}}),
            output: || Some(json!({"type":"object","required":["chats"],"properties":{"chats":{"type":"array","items":{"type":"object","properties":{"id":{"type":"string"},"title":{"type":"string"},"updated_at_ms":{"type":"integer"},"session_state":{"type":"string"},"recovery_state":{"type":"string"},"schedule_count":{"type":"integer"},"paused_schedule_count":{"type":"integer"}}}}}})),
            handler: activity,
            preview: None,
            timeout: None,
        },
        EngineFn {
            name: "chats.read",
            summary: "Another chat's messages by index range, with `digest`, an opaque pin of its whole history for chats.patch(expected_digest=). Chats of this project only. Use chat.messages for this chat.",
            class: EngineClass::Read,
            input: || json!({"type":"object","additionalProperties":false,"required":["chat_id"],"properties":{
                "chat_id":{"type":"string","minLength":1},
                "start":{"type":"integer","minimum":0,"description":"First index; the last `limit` messages by default."},
                "limit":{"type":"integer","minimum":1,"maximum":200,"description":"Messages to return; 50 by default."},
                "roles":{"type":"array","minItems":1,"uniqueItems":true,"items":{"enum":ROLES}},
                "max_chars":{"type":"integer","minimum":100,"maximum":20000,"description":"Optional character limit per message; full text by default."}
            }}),
            output: || Some(messages_schema(true)),
            handler: read,
            preview: None,
            timeout: None,
        },
    ]
    .into_iter()
    .chain(change_functions())
    .chain(trajectory_functions())
    .collect()
}

async fn child_scope(ctx: &EngineCtx) -> (bool, String) {
    let context = ctx.ccx.lock().await;
    let child = context.background_agent_id.is_some() || context.subchat_depth > 0;
    let root = if context.root_chat_id.is_empty() {
        ctx.chat_id.clone()
    } else {
        context.root_chat_id.clone()
    };
    (child, root)
}

fn live<'a>(
    ctx: &'a EngineCtx,
    args: &'a Value,
) -> BoxFuture<'a, Result<EngineOutput, EngineError>> {
    Box::pin(async move {
        let include_internal = args.get("include_internal").and_then(Value::as_bool) == Some(true);
        let (child, root) = child_scope(ctx).await;
        let loaded: Vec<(String, _)> = {
            let sessions = ctx.app.chat.sessions.read().await;
            sessions
                .iter()
                .map(|(id, s)| (id.clone(), s.clone()))
                .collect()
        };
        let now = crate::host::clock::now_ms();
        let mut rows = Vec::new();
        let mut generating = 0;
        for (id, session) in loaded {
            let Ok(session) = session.try_lock() else {
                if !child {
                    rows.push(json!({"id":id,"state":"busy","this_chat":id == ctx.chat_id}));
                }
                continue;
            };
            let Some(chat) = crate::http::routers::v1::engine_observation::project(&session, now)
            else {
                continue;
            };
            let own_tree = session
                .thread
                .root_chat_id
                .as_deref()
                .unwrap_or(&session.chat_id)
                == root
                || session.chat_id == root;
            let run = session.current_run();
            let goal = session.goal.as_ref().map(|goal| {
                json!({"status":goal.status,"active":goal.active,"progress":goal.work_progress,"changes":session.goal_ledger_last_seq()})
            });
            if (!include_internal && matches!(chat.kind.as_str(), "internal" | "buddy"))
                || (child && !own_tree)
            {
                continue;
            }
            generating += usize::from(chat.session_state == "generating");
            let mut row = json!({"id":chat.id,"title":session.thread.title,"mode":session.thread.mode,"state":chat.session_state,"paused":chat.paused,"kind":chat.kind,"idle_ms":now.saturating_sub(chat.updated_at_ms),"this_chat":chat.id == ctx.chat_id,"own_tree":own_tree});
            if let Some(project_root) = &session.work_project_root {
                row["project_root"] = json!(project_root.to_string_lossy());
            }
            drop(session);
            if let Some(run) = run {
                row["run"] = json!(run);
            }
            if let Some(goal) = goal {
                row["goal"] = goal;
            }
            rows.push(row);
        }
        rows.sort_by(|a, b| a["id"].as_str().cmp(&b["id"].as_str()));
        let total = rows.len();
        let alias_error = with_aliases(&mut rows).await;
        let mut data = json!({"chats":rows,"total":total,"truncated":false});
        if let Some(error) = alias_error {
            data["alias_error"] = json!(error);
        }
        Ok(EngineOutput::new(
            data,
            format!("{total} loaded chats ({generating} generating)"),
        ))
    })
}

fn list<'a>(
    ctx: &'a EngineCtx,
    args: &'a Value,
) -> BoxFuture<'a, Result<EngineOutput, EngineError>> {
    Box::pin(async move {
        let limit = args.get("limit").and_then(Value::as_u64).unwrap_or(50) as usize;
        let cursor = args.get("cursor").and_then(Value::as_str).map(String::from);
        let displayable = args.get("displayable_only").and_then(Value::as_bool) != Some(false);
        let page = crate::chat::trajectories::list_trajectories_page(
            ctx.app.clone(),
            limit,
            cursor,
            displayable,
        )
        .await
        .map_err(|e| {
            if e.contains("cursor") {
                EngineError::Type(e)
            } else {
                EngineError::Failed(e)
            }
        })?;
        let (child, root) = child_scope(ctx).await;
        let items: Vec<Value> = page
            .items
            .iter()
            .filter(|m| !child || m.root_chat_id.as_deref().unwrap_or(&m.id) == root || m.id == root)
            .map(|m| {
                let mut row = json!({"id":m.id,"title":m.title,"created_at":m.created_at,"updated_at":m.updated_at,"model":m.model,"mode":m.mode,"message_count":m.message_count,"total_tokens":m.total_tokens,"lines_added":m.total_lines_added,"lines_removed":m.total_lines_removed});
                for (key, value) in [
                    ("parent_id", &m.parent_id),
                    ("link_type", &m.link_type),
                    ("root_chat_id", &m.root_chat_id),
                    ("task_id", &m.task_id),
                    ("task_role", &m.task_role),
                    ("card_id", &m.card_id),
                    ("session_state", &m.session_state),
                ] {
                    if let Some(value) = value {
                        row[key] = json!(value);
                    }
                }
                if let Some(cost) = m.total_cost_usd {
                    row["total_cost_usd"] = json!(cost);
                }
                if let Some(worktree) = &m.worktree {
                    row["worktree_kind"] = json!(worktree.kind);
                }
                if let Some(alias) = &m.alias {
                    row["alias"] = json!(alias);
                }
                row
            })
            .collect();
        let mut data = json!({"items":items,"has_more":page.has_more});
        if !child {
            data["total_count"] = json!(page.total_count);
        }
        if let Some(cursor) = page.next_cursor {
            data["next_cursor"] = json!(cursor);
        }
        let text = if child {
            format!("{} chats of this chat's tree on this page", items.len())
        } else {
            format!("{} of {} chats", items.len(), page.total_count)
        };
        Ok(EngineOutput::new(data, text))
    })
}

fn activity<'a>(
    ctx: &'a EngineCtx,
    _args: &'a Value,
) -> BoxFuture<'a, Result<EngineOutput, EngineError>> {
    Box::pin(async move {
        let response = crate::http::routers::v1::chat_activity::activity(ctx.app.clone())
            .await
            .map_err(failed)?;
        let (child, root) = child_scope(ctx).await;
        let mut data = to_value(&response)?;
        if child {
            let loaded: Vec<_> = ctx
                .app
                .chat
                .sessions
                .read()
                .await
                .values()
                .cloned()
                .collect();
            let mut own: std::collections::HashSet<String> =
                [root.clone(), ctx.chat_id.clone()].into();
            for session in loaded {
                if let Ok(s) = session.try_lock() {
                    if s.thread.root_chat_id.as_deref() == Some(root.as_str()) {
                        own.insert(s.chat_id.clone());
                    }
                }
            }
            if let Some(chats) = data["chats"].as_array_mut() {
                chats.retain(|c| c["id"].as_str().is_some_and(|id| own.contains(id)));
            }
        }
        let count = data["chats"].as_array().map_or(0, Vec::len);
        Ok(EngineOutput::new(
            data,
            format!("{count} chats need attention"),
        ))
    })
}

fn read<'a>(
    ctx: &'a EngineCtx,
    args: &'a Value,
) -> BoxFuture<'a, Result<EngineOutput, EngineError>> {
    Box::pin(async move {
        let chat_id = args["chat_id"].as_str().unwrap_or_default().to_string();
        if chat_id == ctx.chat_id {
            return Err(EngineError::Type(
                "this is this chat; use chat.messages for this chat".into(),
            ));
        }
        crate::chat::trajectories::validate_trajectory_id(&chat_id)
            .map_err(|e| EngineError::Type(format!("invalid chat_id: {}", e.message)))?;
        let (child, root) = child_scope(ctx).await;
        saved_file_refusal(ctx, &chat_id).await?;
        let file =
            crate::chat::trajectories::find_trajectory_path(ctx.app.gcx.clone(), &chat_id).await;
        let session = ctx.app.chat.sessions.read().await.get(&chat_id).cloned();
        let (title, messages, chat_root, loaded, buddy, session_root) = match session {
            Some(session) => {
                let s = tokio::time::timeout(std::time::Duration::from_secs(2), session.lock())
                    .await
                    .map_err(|_| {
                        EngineError::Failed(format!("chat {chat_id} is busy; try again"))
                    })?;
                (
                    s.thread.title.clone(),
                    s.messages.clone(),
                    s.thread.root_chat_id.clone(),
                    true,
                    s.thread.buddy_meta.is_some() || s.thread.mode == "buddy",
                    crate::coordination::scope::session_source_root(&s),
                )
            }
            None => {
                let gcx = ctx.app.gcx.clone();
                if file.is_none() {
                    return Err(EngineError::Failed(format!("chat {chat_id} was not found")));
                }
                let loaded = crate::chat::trajectories::load_trajectory_for_chat(gcx, &chat_id)
                    .await
                    .ok_or_else(|| {
                        EngineError::Failed(format!("chat {chat_id} could not be loaded"))
                    })?;
                let buddy = loaded.thread.buddy_meta.is_some() || loaded.thread.mode == "buddy";
                (
                    loaded.thread.title,
                    loaded.messages,
                    loaded.thread.root_chat_id,
                    false,
                    buddy,
                    None,
                )
            }
        };
        if buddy {
            return Err(EngineError::Permission(format!(
                "chat {chat_id} is a buddy conversation; chats.read does not read those"
            )));
        }
        if child && chat_root.as_deref().unwrap_or(&chat_id) != root && chat_id != root {
            return Err(EngineError::Permission(format!(
                "chat {chat_id} is outside this chat's tree; a child chat reads only its own tree"
            )));
        }
        if same_project(ctx, file.as_deref(), session_root).await != Some(true) {
            return Err(EngineError::Permission(format!(
                "chat {chat_id} is not a chat of this project; chats.read reads chats of this project only"
            )));
        }
        let digest = history_gates::history_pin(&chat_id, None, &messages);
        let total = messages.len();
        let span = range(args, total)?;
        let slice = &messages[span.start..span.end];
        let (rows, _) = message_rows(slice, span.start, args, false);
        let mut output = EngineOutput::new(Value::Null, "");
        output.text = format!(
            "messages {}..{} of {total} from {title}",
            span.start, span.end
        );
        output.data = json!({"chat_id":chat_id,"title":title,"total":total,"start":span.start,"loaded":loaded,"digest":digest,"messages":rows});
        Ok(output)
    })
}

// ---------------------------------------------------------------------------
// Changes of another chat. Each goes through that chat's own command queue (or delivery path),
// and refuses this chat, unknown chats, companions, background-agent children and, unless said
// otherwise, busy chats.

use std::sync::Arc;

use super::chat::{
    object_schema, plan_params, queue_command, thread_state, FLAG_ARGS, REASONING_ARGS,
    SAMPLING_ARGS, CONTEXT_ARGS,
};
use super::{Plan, Preview};
use crate::chat::types::ChatSession;

type SessionArc = Arc<tokio::sync::Mutex<ChatSession>>;

pub(super) fn change_functions() -> Vec<EngineFn> {
    vec![
        EngineFn {
            name: "chats.set_params",
            summary: "Change another chat of this project: model, mode, reasoning, sampling, context, flags, retry policy (same arguments as the chat.set_* functions) and the approval flags editing_tools, dangerous_commands and all_confirmations. Risky when it turns an approval flag on or widens the mode; for a chat outside this chat's tree the card names that chat, its tree, project and worktree and shows its mode and each approval flag before and after. The settings are compared again when the change is accepted; a busy chat takes it after its current turn (takes_effect says when). Refused for agent, runner, supervised, task (planner included), buddy and companion chats. Approval flags never affect engine functions.",
            class: EngineClass::Change,
            input: || {
                let mut schema = object_schema(&["model", "mode", "reasoning", "sampling", "context", "flags", "recovery"], &["chat_id"]);
                schema["properties"]["chat_id"] = json!({"type":"string","minLength":1});
                let flags = auto_approve_schema(false);
                for (key, value) in flags["properties"].as_object().into_iter().flatten() {
                    schema["properties"][key] = value.clone();
                }
                schema
            },
            output: || Some(json!({"type":"object","required":["chat_id","request_id","changed","opened"],"properties":{"chat_id":{"type":"string"},"request_id":{"type":"string"},"changed":{"type":"object"},"opened":{"type":"boolean","description":"True when this call opened the chat to change it."},"takes_effect":{"enum":["now","after_current_turn"]}}})),
            handler: set_params,
            preview: Some(set_params_preview),
            timeout: None,
        },
        EngineFn {
            name: "chats.set_title",
            summary: "Rename another chat (allowed while it is busy).",
            class: EngineClass::Change,
            input: || json!({"type":"object","additionalProperties":false,"required":["chat_id","title"],"properties":{"chat_id":{"type":"string","minLength":1},"title":{"type":"string","minLength":1,"maxLength":200}}}),
            output: || Some(json!({"type":"object","required":["chat_id","old_title","new_title"],"properties":{"chat_id":{"type":"string"},"old_title":{"type":"string"},"new_title":{"type":"string"}}})),
            handler: set_title,
            preview: Some(set_title_preview),
            timeout: None,
        },
        EngineFn {
            name: "chats.send",
            summary: "Send a user message to another chat of this project: push=\"when_idle\" (default) lands after its turn and starts a new one, \"append\" at its next safe boundary inside a running turn, \"preempt\" now (interrupting a running turn). The text stays literal (no @ commands). Reports whether it was delivered or queued; a queued message lands under that chat's settings at that time. Risky when that chat runs tools without asking or pursues an active goal.",
            class: EngineClass::Change,
            input: || json!({"type":"object","additionalProperties":false,"required":["chat_id","text"],"properties":{"chat_id":{"type":"string","minLength":1},"text":{"type":"string","minLength":1,"maxLength":20000},"push":{"enum":["when_idle","append","preempt"]},"request_id":{"type":"string","minLength":1,"maxLength":128,"description":"Idempotency key: repeating a send with the same key never starts a second turn."}}}),
            output: || Some(json!({"type":"object","required":["chat_id","request_id","outcome","queued","opened"],"properties":{"chat_id":{"type":"string"},"request_id":{"type":"string"},"outcome":{"enum":["delivered","queued","duplicate","expired","superseded","sealed"]},"queued":{"type":"boolean"},"opened":{"type":"boolean"}}})),
            handler: send,
            preview: Some(send_preview),
            timeout: None,
        },
        EngineFn {
            name: "chats.abort",
            summary: "Stop the current generation of another chat; an idle chat has nothing to stop. With run= it stops only that run, never a later one. Stopping a run does not pause its goal or cancel its assignment.",
            class: EngineClass::Change,
            input: || json!({"type":"object","additionalProperties":false,"required":["chat_id"],"properties":{"chat_id":{"type":"string","minLength":1},"run":{"type":"integer","minimum":0,"description":"Stop only this run (the `run` of chats.live); a later run of that chat is left alone."}}}),
            output: || Some(json!({"type":"object","required":["chat_id","was_state","aborted"],"properties":{"chat_id":{"type":"string"},"was_state":{"type":"string"},"aborted":{"type":"boolean"},"run":{"type":"integer"}}})),
            handler: abort,
            preview: Some(abort_preview),
            timeout: None,
        },
        EngineFn {
            name: "chats.mail",
            summary: "Mail any chat or agent of this project as this chat (communication only, never control): an ordinary chat, a branch, a background worker or task worker (chat_id, alias or agent id) or a live thread agent (collab:<run>:p<i>). A note lands without starting a turn; a request, assignment, review, handoff, challenge or blocker asks for work, starts a turn when the recipient is idle and returns an id to wait on (chats.wait) and to answer (chats.reply or agent_message reply_to). It is shown as mail from this chat, never as a user message, and carries no authority over the recipient. Accepting an assignment does not replace that chat's own goal.",
            class: EngineClass::Change,
            input: || json!({"type":"object","additionalProperties":false,"required":["chat_id","text"],"properties":{"chat_id":{"type":"string","minLength":1,"description":"Chat id, chat alias, background agent id or thread agent id (collab:<run>:p<i>) of this project."},"text":{"type":"string","minLength":1,"maxLength":20000},"kind":{"enum":["note","request","assignment","review","handoff","challenge","blocker"],"description":"note by default."},"key":{"type":"string","minLength":1,"maxLength":128,"description":"Idempotency key: repeating a send with the same key returns the original mail and sends nothing new."},"in_reply_to":{"type":"string","minLength":1,"maxLength":64,"description":"Mail id this mail continues; reply chains are bounded."},"work":{"type":"string","minLength":6,"maxLength":520,"description":"Address a request or assignment to, or send it for, goal work (goal:<id> from get_goal or work_inspect) that this chat or the recipient directs. Work mail follows whichever chat directs that work later: it can answer requests to the work, withdraw requests sent for it and receives their answers."}}}),
            output: || Some(json!({"type":"object","required":["chat_id","kind","outcome"],"properties":{"chat_id":{"type":"string"},"alias":{"type":"string"},"kind":{"type":"string"},"request_id":{"type":"string"},"outcome":{"type":"string"},"duplicate":{"type":"boolean"}}})),
            handler: mail,
            preview: Some(mail_preview),
            timeout: None,
        },
        EngineFn {
            name: "chats.reply",
            summary: "Answer a request or assignment sent to this chat or to the goal work it directs (id from chats.requests): outcome replied (default for a request), accepted, declined or done (for an assignment). The answer reaches the sender as a note — or, for mail sent for goal work, the chat directing that work now — and starts no turn there; it satisfies a chats.wait on that id.",
            class: EngineClass::Change,
            input: || json!({"type":"object","additionalProperties":false,"required":["request_id","text"],"properties":{"request_id":{"type":"string","minLength":1,"maxLength":64},"text":{"type":"string","minLength":1,"maxLength":20000},"outcome":{"enum":["replied","accepted","declined","done"]}}}),
            output: || Some(json!({"type":"object","required":["request_id","status"],"properties":{"request_id":{"type":"string"},"status":{"type":"string"}}})),
            handler: reply,
            preview: Some(reply_preview),
            timeout: None,
        },
        EngineFn {
            name: "chats.withdraw",
            summary: "Withdraw an open request or assignment this chat sent, or one sent for the goal work it directs; the recipient gets a note and keeps running. Withdrawing never stops or deletes that chat.",
            class: EngineClass::Change,
            input: || json!({"type":"object","additionalProperties":false,"required":["request_id"],"properties":{"request_id":{"type":"string","minLength":1,"maxLength":64}}}),
            output: || Some(json!({"type":"object","required":["request_id","status"],"properties":{"request_id":{"type":"string"},"status":{"type":"string"}}})),
            handler: withdraw,
            preview: Some(withdraw_preview),
            timeout: None,
        },
        EngineFn {
            name: "chats.import_artifact",
            summary: "Copy a Python artifact of any chat of this project (its refact://artifact link) into this chat's artifacts, optionally under a new path. Returns the new link and the sha256 of the copied version.",
            class: EngineClass::Change,
            input: || json!({"type":"object","additionalProperties":false,"required":["link"],"properties":{"link":{"type":"string","minLength":1,"maxLength":1200},"to":{"type":"string","minLength":1,"maxLength":1024}}}),
            output: || Some(json!({"type":"object","required":["link","sha256","bytes"],"properties":{"link":{"type":"string"},"sha256":{"type":"string"},"bytes":{"type":"integer"}}})),
            handler: import_artifact,
            preview: Some(import_artifact_preview),
            timeout: None,
        },
        EngineFn {
            name: "chats.restore_revision",
            summary: "Restore a history revision of another chat (id from chats.revisions) into a new chat with that chat's model and mode and every approval flag off. The original chat and its current history stay as they are; nothing is started.",
            class: EngineClass::Change,
            input: || json!({"type":"object","additionalProperties":false,"required":["chat_id","revision"],"properties":{"chat_id":{"type":"string","minLength":1},"revision":{"type":"string","minLength":1,"maxLength":80}}}),
            output: || Some(json!({"type":"object","required":["chat_id","source_chat_id","revision","messages"],"properties":{"chat_id":{"type":"string"},"source_chat_id":{"type":"string"},"revision":{"type":"string"},"messages":{"type":"integer"}}})),
            handler: restore_revision,
            preview: Some(restore_revision_preview),
            timeout: None,
        },
        EngineFn {
            name: "chats.fork",
            summary: "Create a new chat that copies another chat's history up to a message (message_id from chats.read).",
            class: EngineClass::Change,
            input: || json!({"type":"object","additionalProperties":false,"required":["chat_id","up_to_message_id"],"properties":{"chat_id":{"type":"string","minLength":1},"up_to_message_id":{"type":"string","minLength":1},"title":{"type":"string","minLength":1,"maxLength":200}}}),
            output: || Some(json!({"type":"object","required":["new_chat_id","source_chat_id","messages_copied"],"properties":{"new_chat_id":{"type":"string"},"source_chat_id":{"type":"string"},"messages_copied":{"type":"integer"}}})),
            handler: fork,
            preview: Some(fork_preview),
            timeout: Some(std::time::Duration::from_secs(60)),
        },
        EngineFn {
            name: "chats.compact_preview",
            summary: "Whether another chat's history can be compressed now, with message and token counts and the model chats.compact would use; changes nothing.",
            class: EngineClass::Read,
            input: || json!({"type":"object","additionalProperties":false,"required":["chat_id"],"properties":{"chat_id":{"type":"string","minLength":1},"model":{"type":"string","minLength":1}}}),
            output: || Some(json!({"type":"object","required":["eligible","source_messages","approximate_source_tokens"],"properties":{"eligible":{"type":"boolean"},"trajectory_version":{"type":"integer"},"resolved_model":{"type":"string"},"context_window":{"type":"integer"},"source_messages":{"type":"integer"},"approximate_source_tokens":{"type":"integer"},"reason":{"type":"string"}}})),
            handler: compact_check,
            preview: None,
            timeout: None,
        },
        EngineFn {
            name: "chats.compact",
            summary: "Compress another idle chat's history with one model call (originals are kept in the report); chats.compact_preview shows what it would do.",
            class: EngineClass::Change,
            input: || json!({"type":"object","additionalProperties":false,"required":["chat_id"],"properties":{"chat_id":{"type":"string","minLength":1},"model":{"type":"string","minLength":1,"description":"Compression model."}}}),
            output: || Some(json!({"type":"object","properties":{"eligible":{"type":"boolean"},"applied":{"type":"boolean"},"trajectory_version":{"type":"integer"},"resolved_model":{"type":"string"},"before_message_count":{"type":"integer"},"after_message_count":{"type":"integer"},"before_approx_tokens":{"type":"integer"},"after_approx_tokens":{"type":"integer"},"reason":{"type":"string"}}})),
            handler: compact,
            preview: Some(compact_preview),
            timeout: Some(std::time::Duration::from_secs(300)),
        },
    ]
    .into_iter()
    .chain(risky_functions())
    .collect()
}

/// Opens another chat for a change, refusing the cases every `chats.*` change refuses.
async fn other_chat(
    ctx: &EngineCtx,
    chat_id: &str,
    require_idle: bool,
) -> Result<SessionArc, EngineError> {
    if chat_id == ctx.chat_id {
        return Err(EngineError::Type(
            "this is this chat; use chat.* for this chat".into(),
        ));
    }
    {
        let context = ctx.ccx.lock().await;
        if context.background_agent_id.is_some() || context.subchat_depth > 0 {
            return Err(EngineError::Permission(
                "chats.* changes run only in a root chat".into(),
            ));
        }
    }
    crate::chat::trajectories::validate_trajectory_id(chat_id)
        .map_err(|e| EngineError::Type(format!("invalid chat_id: {}", e.message)))?;
    if ctx
        .app
        .agents
        .find_agent_id_by_child_chat_id(chat_id)
        .await
        .is_some()
    {
        return Err(EngineError::Permission(format!(
            "chat {chat_id} is a background agent's chat; use the agents area"
        )));
    }
    let sessions = ctx.app.chat.sessions.clone();
    match crate::chat::session_runtime::restore_session_if_trajectory_exists(
        ctx.app.clone(),
        &sessions,
        chat_id,
    )
    .await
    {
        crate::chat::session_runtime::SessionRestore::Open => {}
        crate::chat::session_runtime::SessionRestore::NoTrajectory => {
            return Err(EngineError::Type(format!("chat {chat_id} does not exist")))
        }
        crate::chat::session_runtime::SessionRestore::Refused(error) => {
            return Err(EngineError::Failed(format!(
                "chat {chat_id} cannot be opened now: {error:?}"
            )))
        }
    }
    let session = sessions
        .read()
        .await
        .get(chat_id)
        .cloned()
        .ok_or_else(|| EngineError::Failed(format!("chat {chat_id} could not be opened")))?;
    {
        let s = session.lock().await;
        if s.closed {
            return Err(EngineError::Failed(format!("chat {chat_id} is closed")));
        }
        if crate::buddy::companion::is_companion(&s.thread) {
            return Err(EngineError::Permission(format!(
                "chat {chat_id} is a companion conversation"
            )));
        }
        if s.runner_lease.is_some() {
            return Err(EngineError::Permission(format!(
                "chat {chat_id} is owned by a background runner"
            )));
        }
        if require_idle && !s.turn_finished() {
            return Err(EngineError::Permission(format!(
                "chat {chat_id} is busy ({}); try again when it is idle",
                s.runtime.state
            )));
        }
    }
    Ok(session)
}

fn chat_scope(title: &str, id: &str) -> String {
    format!(
        "chat {} ({id})",
        super::mask::scrub_text(&title.chars().take(80).collect::<String>())
    )
}

/// The request ID of a keyed start: one caller, operation, target and key always map to the same
/// ID, so repeating the start is recognised as a duplicate instead of buying a second turn.
fn keyed_request_id(
    ctx: &EngineCtx,
    operation: &str,
    target: &str,
    args: &Value,
) -> Option<String> {
    let key = args.get("request_id").and_then(Value::as_str)?;
    use sha2::Digest;
    let digest =
        sha2::Sha256::digest(format!("{}\n{operation}\n{target}\n{key}", ctx.chat_id).as_bytes());
    Some(format!("engine-key-{}", hex::encode(&digest[..16])))
}

/// The receipt of a keyed start that was already accepted: nothing changes and no turn starts.
/// `run` is the run the chat is in now, if it is running, so the caller can follow or stop it.
fn repeated_start_receipt(id: &str, request_id: &str, run: Option<u64>) -> EngineOutput {
    EngineOutput::new(
        json!({"chat_id":id,"request_id":request_id,"opened":false,"duplicate":true,"run":run}),
        match run {
            Some(run) => format!("that start was already accepted; no second answer was started, and chat {id} is in run {run}"),
            None => "that start was already accepted; no second answer was started".to_string(),
        },
    )
}

/// The card of a keyed start that was already accepted: no card, the original receipt again.
fn repeated_start(id: &str, request_id: &str, run: Option<u64>) -> Preview {
    let receipt = repeated_start_receipt(id, request_id, run);
    Preview {
        title: "start a new answer in another chat".into(),
        items: Vec::new(),
        scope: Some(format!("chat {id}")),
        class: EngineClass::Change,
        warning: None,
        plan: Plan::already_done(receipt.data, receipt.text),
    }
}

/// Whether `chat_id` already accepted the keyed start `request_id`, live or before it was saved:
/// `Some` with the run the chat is in now when it did, `None` when it did not.
async fn keyed_start_seen(
    ctx: &EngineCtx,
    chat_id: &str,
    request_id: &str,
) -> Result<Option<Option<u64>>, EngineError> {
    let live = ctx.app.chat.sessions.read().await.get(chat_id).cloned();
    if let Some(live) = live {
        let session = live.lock().await;
        return Ok(session
            .has_accepted_key(request_id)
            .then(|| session.current_run()));
    }
    let saved =
        crate::chat::trajectories::load_trajectory_for_chat(ctx.app.gcx.clone(), chat_id).await;
    Ok(saved
        .is_some_and(|saved| {
            saved
                .messages
                .iter()
                .any(|message| crate::chat::keyed_start_of(message) == Some(request_id))
        })
        .then_some(None))
}

fn chat_id_arg(args: &Value) -> String {
    args["chat_id"].as_str().unwrap_or_default().to_string()
}

#[derive(Clone)]
struct OtherParamsPlan {
    patch: Value,
    changed: serde_json::Map<String, Value>,
}

const SETTING_ARGS: &[&str] = &[
    "model",
    "mode",
    "recovery_mode",
    "max_retries",
    "delay_ms",
    "total_timeout_ms",
    "reset",
];

/// Whether any setting other than an approval flag is given.
fn settings_given(args: &Value) -> bool {
    SETTING_ARGS
        .iter()
        .chain(REASONING_ARGS)
        .chain(SAMPLING_ARGS)
        .chain(CONTEXT_ARGS)
        .chain(FLAG_ARGS)
        .any(|k| args.get(*k).is_some())
}

fn flags_given(args: &Value) -> bool {
    APPROVAL_ARGS
        .iter()
        .any(|(arg, _, _)| args.get(*arg).is_some())
}

fn set_params_preview<'a>(
    ctx: &'a EngineCtx,
    args: &'a Value,
) -> BoxFuture<'a, Result<Preview, EngineError>> {
    Box::pin(async move {
        if !settings_given(args) && !flags_given(args) {
            return Err(EngineError::Type("no settings given".into()));
        }
        other_params_preview(ctx, args, "change another chat's settings").await
    })
}

fn set_params<'a>(
    ctx: &'a EngineCtx,
    args: &'a Value,
) -> BoxFuture<'a, Result<EngineOutput, EngineError>> {
    Box::pin(other_params_apply(ctx, args, "chats.set_params"))
}

/// What a parameter change of another chat is compared against at the answer and again under the
/// lock that accepts its command (A8): every setting of that chat, its model, mode and approval
/// flags among them, with the model as resolved and the provider its requests go to.
fn params_state(thread: &crate::chat::types::ThreadParams, resolver: &Resolver) -> Value {
    json!({
        "thread": thread_state(thread),
        "resolved_model": resolver.model(&thread.model),
        "provider": resolver.provider(&thread.model),
    })
}

/// The plan state of a parameter change: its settings and the file the chat is saved in.
fn params_plan_state(view: &TargetView, resolver: &Resolver) -> Value {
    json!({
        "params": params_state(&view.thread, resolver),
        "disk": view.disk.fingerprint(),
    })
}

fn turns_on_approvals(plan: &ParamsPlan) -> bool {
    APPROVAL_ARGS.iter().any(|(_, key, _)| {
        plan.changed
            .get(*key)
            .is_some_and(|change| change["new"] == json!(true))
    })
}

/// The card of a parameter change of another chat. A change that turns an approval flag on or
/// widens the mode of a chat outside this chat's tree is risky (D1); its card names that chat, its
/// tree, project and worktree and shows its mode and each approval flag before and after (A9).
async fn params_card(
    ctx: &EngineCtx,
    view: &TargetView,
    plan: &ParamsPlan,
    resolver: &Resolver,
) -> (Vec<refact_chat_api::PythonEngineItem>, Option<String>) {
    let (_, root) = child_scope(ctx).await;
    if !(turns_on_approvals(plan) || plan.mode_widens) || this_root(&root, &view.id, &view.thread) {
        let warning = (!plan.warnings.is_empty())
            .then(|| format!("{}: {}", view.thread.title, plan.warnings.join(" ")));
        return (plan.items.clone(), warning);
    }
    let title = view.thread.title.chars().take(80).collect::<String>();
    let tree = view
        .thread
        .root_chat_id
        .clone()
        .unwrap_or_else(|| view.id.clone());
    let project = this_project(ctx)
        .await
        .map(|path| path.display().to_string())
        .unwrap_or_else(|| "unknown".into());
    let worktree = view
        .thread
        .worktree
        .as_ref()
        .map(|worktree| worktree.root.display().to_string())
        .unwrap_or_else(|| "none (the project folder)".into());
    let mut items = vec![
        super::mask::item("chat", None, Some(json!(view.id))),
        super::mask::item("tree", None, Some(json!(tree))),
        super::mask::item("project", None, Some(json!(project))),
        super::mask::item("worktree", None, Some(json!(worktree))),
    ];
    if !plan.changed.contains_key("mode") {
        items.push(super::mask::item(
            "mode",
            Some(json!(view.thread.mode)),
            Some(json!(view.thread.mode)),
        ));
    }
    if !plan.changed.contains_key("model") {
        let model = resolver.model(&view.thread.model);
        items.push(super::mask::item(
            "model",
            Some(json!(model)),
            Some(json!(model)),
        ));
    }
    items.extend(
        plan.items
            .iter()
            .filter(|item| !APPROVAL_ARGS.iter().any(|(arg, _, _)| item.label == *arg))
            .cloned(),
    );
    for ((arg, key, _), old) in APPROVAL_ARGS.iter().zip(approval_flags(&view.thread)) {
        let new = plan.patch.get(*key).cloned().unwrap_or(json!(old));
        items.push(super::mask::item(arg, Some(json!(old)), Some(new)));
    }
    let detail = if plan.warnings.is_empty() {
        "the change gives it more tools or fewer confirmations.".to_string()
    } else {
        plan.warnings.join(" ")
    };
    let warning = format!(
        "{title} ({}) is outside this chat's tree (tree {tree}, project {project}): {detail}",
        view.id
    );
    (items, Some(warning))
}

/// The plan and card of a parameter change of another chat (`chats.set_params` and its
/// `chats.set_auto_approve` form), from a view that never opens the chat.
async fn other_params_preview(
    ctx: &EngineCtx,
    args: &Value,
    title: &str,
) -> Result<Preview, EngineError> {
    let id = chat_id_arg(args);
    let view = target_view(ctx, &id).await?;
    let mut plan = if settings_given(args) {
        let tokens = crate::chat::trajectory_ops::approx_token_count(&view.messages);
        plan_params(ctx, &view.thread, view.pinned_model, tokens, args).await?
    } else {
        ParamsPlan::default()
    };
    plan_flags(&view.thread, args, &mut plan);
    let scope = chat_scope(&view.thread.title, &id);
    if plan.changed.is_empty() {
        return Ok(Preview {
            title: title.into(),
            items: Vec::new(),
            scope: Some(scope),
            class: EngineClass::Change,
            warning: None,
            plan: Plan::nothing(),
        });
    }
    let resolver = Resolver::load(ctx).await;
    let (items, warning) = params_card(ctx, &view, &plan, &resolver).await;
    let warning = with_opening_note(&view, warning);
    Ok(Preview {
        title: title.into(),
        items,
        scope: Some(scope),
        class: if warning.is_some() {
            EngineClass::Risky
        } else {
            EngineClass::Change
        },
        warning,
        plan: Plan::new(
            params_plan_state(&view, &resolver),
            OtherParamsPlan {
                patch: Value::Object(plan.patch.clone()),
                changed: plan.changed.clone(),
            },
        ),
    })
}

/// Test hooks run on a chat under its lock at a named point: `<chat id>` right before a parameter
/// change compares the settings under the lock that accepts it, `regenerate:<chat id>` right
/// before a regenerate checks the chat under the lock that queues it, `create:<title>` right
/// before a new chat is saved, `delete:<chat id>` right before a loaded member of a delete is
/// checked again.
#[cfg(test)]
pub(super) static TEST_HOOKS: std::sync::Mutex<Vec<(String, fn(&mut ChatSession))>> =
    std::sync::Mutex::new(Vec::new());

#[cfg(test)]
fn test_hook(id: &str, s: &mut ChatSession) {
    let hook = TEST_HOOKS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .find(|(target, _)| target == id)
        .map(|(_, hook)| *hook);
    if let Some(hook) = hook {
        hook(s);
    }
}

/// Applies an approved parameter change of another chat: the plan is taken against a fresh view
/// before the chat is opened, and the settings are compared again under the lock that accepts the
/// `SetParams` command (A8).
async fn other_params_apply(
    ctx: &EngineCtx,
    args: &Value,
    function: &'static str,
) -> Result<EngineOutput, EngineError> {
    let id = chat_id_arg(args);
    let view = target_view(ctx, &id).await?;
    let resolver = Resolver::load(ctx).await;
    let plan: OtherParamsPlan = ctx.take_plan(function, &params_plan_state(&view, &resolver))?;
    let shown = params_state(&view.thread, &resolver);
    let (session, opened) = live_target(ctx, &view).await?;
    let patch = plan.patch.clone();
    let mut busy = false;
    let request_id = queue_built(ctx, &session, |s| {
        #[cfg(test)]
        test_hook(&id, s);
        if let Some(refusal) = live_owner_refusal(&view.id, s) {
            return Err(refusal_error(refusal));
        }
        // A busy chat takes the change at its next safe boundary: commands queue behind its turn.
        let mut idle = idle_of_session(s);
        idle.native_in_flight = idle.native_in_flight.saturating_sub(1);
        busy = history_gates::idle_refusal(&view.id, &idle).is_some();
        let late = Resolver::current(&ctx.app.gcx).ok_or_else(|| {
            EngineError::Failed(format!(
                "{function}: model capabilities are being reloaded; nothing was applied to chat {id}, try again"
            ))
        })?;
        if params_state(&s.thread, &late) != shown {
            return Err(EngineError::Failed(format!(
                "{function}: chat {id} changed since the preview{} (its model, provider, mode, approval flags or other settings); nothing was applied, call it again to see a fresh preview",
                if opened { " (opening it changed it)" } else { "" }
            )));
        }
        Ok(refact_chat_api::ChatCommand::SetParams { patch })
    })
    .await?;
    let flags = APPROVAL_ARGS
        .iter()
        .any(|(_, key, _)| plan.changed.contains_key(*key));
    let takes_effect = if busy { "after_current_turn" } else { "now" };
    Ok(EngineOutput::new(
        json!({"chat_id":id,"request_id":request_id,"changed":plan.changed,"opened":opened,"takes_effect":takes_effect}),
        format!(
            "{} settings of {} {}{}{}",
            plan.changed.len(),
            view.thread.title,
            if busy {
                "will change after its current turn"
            } else {
                "changed"
            },
            if opened { " (the chat was opened)" } else { "" },
            if flags {
                format!("; {ENGINE_UNAFFECTED}")
            } else {
                String::new()
            }
        ),
    ))
}

#[derive(Clone)]
struct TitlePlan {
    title: String,
}

fn valid_title(args: &Value) -> Result<String, EngineError> {
    let title = args["title"]
        .as_str()
        .unwrap_or_default()
        .trim()
        .to_string();
    if title.is_empty() || title.contains(['\n', '\r']) {
        return Err(EngineError::Type("title must be one non-empty line".into()));
    }
    Ok(title)
}

fn set_title_preview<'a>(
    ctx: &'a EngineCtx,
    args: &'a Value,
) -> BoxFuture<'a, Result<Preview, EngineError>> {
    Box::pin(async move {
        let title = valid_title(args)?;
        let id = chat_id_arg(args);
        let old = target_view(ctx, &id).await?.thread.title;
        let plan = if old == title {
            Plan::nothing()
        } else {
            Plan::new(
                json!({"title":old}),
                TitlePlan {
                    title: title.clone(),
                },
            )
        };
        Ok(Preview {
            title: "rename another chat".into(),
            items: vec![super::mask::item(
                "title",
                Some(json!(old)),
                Some(json!(title)),
            )],
            scope: Some(format!("chat {id}")),
            class: EngineClass::Change,
            warning: None,
            plan,
        })
    })
}

fn set_title<'a>(
    ctx: &'a EngineCtx,
    args: &'a Value,
) -> BoxFuture<'a, Result<EngineOutput, EngineError>> {
    Box::pin(async move {
        let id = chat_id_arg(args);
        let session = other_chat(ctx, &id, false).await?;
        let old = session.lock().await.thread.title.clone();
        let plan: TitlePlan = ctx.take_plan("chats.set_title", &json!({"title":old}))?;
        queue_command(
            ctx,
            &session,
            refact_chat_api::ChatCommand::SetParams {
                patch: json!({"title":plan.title,"is_title_generated":false}),
            },
        )
        .await?;
        Ok(EngineOutput::new(
            json!({"chat_id":id,"old_title":old,"new_title":plan.title}),
            format!("chat {id} renamed (applies when that chat is idle)"),
        ))
    })
}

fn push_arg(args: &Value) -> Result<refact_chat_api::PushMode, EngineError> {
    refact_chat_api::PushMode::parse(
        args.get("push")
            .and_then(Value::as_str)
            .unwrap_or("when_idle"),
    )
    .map_err(EngineError::Type)
}

fn approval_flags(thread: &crate::chat::types::ThreadParams) -> [bool; 3] {
    [
        thread.auto_approve_editing_tools,
        thread.auto_approve_dangerous_commands,
        thread.autonomous_no_confirm,
    ]
}

/// What a send is compared against when the answer comes and again under the lock that accepts
/// it (A8): the model as resolved and the provider its requests go to, the mode, each approval
/// flag, whether it pursues its goal and, for a preempt, the turn it interrupts.
fn send_state(view: &TargetView, resolver: &Resolver, push: refact_chat_api::PushMode) -> Value {
    let busy = push == refact_chat_api::PushMode::Preempt && turn_running(&view.idle);
    json!({
        "provider": resolver.provider(&view.thread.model),
        "resolved_model": resolver.model(&view.thread.model),
        "model": view.thread.model,
        "mode": view.thread.mode,
        "flags": approval_flags(&view.thread),
        "goal_active": view.goal_active,
        "push": push,
        "busy": busy,
        "turn": if busy { view.turn } else { None },
    })
}

fn turn_running(idle: &IdleFacts) -> bool {
    !idle.turn_finished || idle.streaming
}

fn send_preview<'a>(
    ctx: &'a EngineCtx,
    args: &'a Value,
) -> BoxFuture<'a, Result<Preview, EngineError>> {
    Box::pin(async move {
        let id = chat_id_arg(args);
        let text = args["text"].as_str().unwrap_or_default();
        crate::chat::content::validate_content_with_attachments(&json!(text), &[])
            .map_err(EngineError::Type)?;
        let push = push_arg(args)?;
        let view = target_view(ctx, &id).await?;
        let resolver = Resolver::load(ctx).await;
        let (mut items, warning) = turn_card(ctx, &view).await;
        let warning = with_opening_note(&view, warning);
        items.insert(0, super::mask::item("message", None, Some(json!(text))));
        items.push(super::mask::item(
            "delivery",
            None,
            Some(json!(match push {
                refact_chat_api::PushMode::WhenIdle => "when that chat is idle; it starts a turn",
                refact_chat_api::PushMode::Append =>
                    "at that chat's next safe boundary, inside a running turn",
                refact_chat_api::PushMode::Preempt => "now",
            })),
        ));
        if push == refact_chat_api::PushMode::Preempt && turn_running(&view.idle) {
            items.push(super::mask::item(
                "running turn",
                Some(json!(view.idle.state)),
                Some(json!("interrupted: its unfinished answer is discarded and its open tool calls are closed")),
            ));
        }
        Ok(Preview {
            title: "send a message to another chat".into(),
            items,
            scope: Some(chat_scope(&view.thread.title, &id)),
            class: if warning.is_some() {
                EngineClass::Risky
            } else {
                EngineClass::Change
            },
            warning,
            plan: Plan::new(send_state(&view, &resolver, push), ()),
        })
    })
}

fn send<'a>(
    ctx: &'a EngineCtx,
    args: &'a Value,
) -> BoxFuture<'a, Result<EngineOutput, EngineError>> {
    Box::pin(async move {
        let id = chat_id_arg(args);
        let text = args["text"].as_str().unwrap_or_default().to_string();
        let push = push_arg(args)?;
        let view = target_view(ctx, &id).await?;
        let resolver = Resolver::load(ctx).await;
        let shown = send_state(&view, &resolver, push);
        ctx.take_plan::<()>("chats.send", &shown)?;
        let message = crate::call_validation::ChatMessage::new("user".into(), text);
        let mut delivery =
            refact_chat_api::PendingDelivery::new(vec![message], push, "engine.chats.send", true);
        if let Some(keyed) = keyed_request_id(ctx, "send", &id, args) {
            delivery.id = keyed;
        }
        let request_id = delivery.id.clone();
        let (_, opened) = live_target(ctx, &view).await?;
        let (target, nominal, mode, flags) = (
            id.clone(),
            view.thread.model.clone(),
            view.thread.mode.clone(),
            approval_flags(&view.thread),
        );
        let busy = shown["busy"] == json!(true);
        let goal_active = view.goal_active;
        let (resolved, provider, turn) = (
            shown["resolved_model"].clone(),
            shown["provider"].clone(),
            shown["turn"].clone(),
        );
        let gcx = ctx.app.gcx.clone();
        let admit = move |s: &ChatSession| -> Result<(), String> {
            if let Some(refusal) = live_owner_refusal(&target, s) {
                return Err(refusal_text(refusal));
            }
            let late = Resolver::current(&gcx).ok_or_else(|| {
                format!("chats.send: model capabilities are being reloaded; nothing was sent to chat {target}, try again")
            })?;
            let running =
                !s.turn_finished() || !crate::chat::context_rebuild::explicit_context_ready(s);
            let now_turn = json!(s.current_run());
            if s.thread.model != nominal
                || json!(late.model(&s.thread.model)) != resolved
                || json!(late.provider(&s.thread.model)) != provider
                || s.thread.mode != mode
                || approval_flags(&s.thread) != flags
                || goal_pursued(s.goal.as_ref()) != goal_active
                || (push == refact_chat_api::PushMode::Preempt
                    && (running != busy || (busy && now_turn != turn)))
            {
                return Err(format!(
                    "chats.send: chat {target} changed since the preview (model, provider, mode, approval flags, goal or its running turn); nothing was sent, call it again to see a fresh preview"
                ));
            }
            Ok(())
        };
        let opened_note = if opened { " (the chat was opened)" } else { "" };
        let receipt =
            crate::chat::delivery::deliver_to_chat_admitted(ctx.app.clone(), &id, delivery, &admit)
                .await
                .map_err(|e| EngineError::Failed(format!("{e}{opened_note}")))?;
        let outcome = receipt.outcome;
        let text = match outcome {
            refact_chat_api::DeliveryOutcome::Delivered => {
                format!("message delivered to {}{opened_note}", view.thread.title)
            }
            refact_chat_api::DeliveryOutcome::Queued => format!(
                "message queued in {}; it lands {}{opened_note}",
                view.thread.title,
                if push == refact_chat_api::PushMode::WhenIdle {
                    "when that chat is idle, under its settings at that time"
                } else {
                    "at that chat's next safe boundary"
                }
            ),
            other => format!(
                "message not delivered to {}: {}{opened_note}",
                view.thread.title,
                serde_json::to_value(other)
                    .ok()
                    .and_then(|v| v.as_str().map(str::to_string))
                    .unwrap_or_default()
            ),
        };
        Ok(EngineOutput::new(
            json!({"chat_id":id,"request_id":request_id,"outcome":outcome,"queued":outcome == refact_chat_api::DeliveryOutcome::Queued,"opened":opened}),
            text,
        ))
    })
}

fn abort_preview<'a>(
    ctx: &'a EngineCtx,
    args: &'a Value,
) -> BoxFuture<'a, Result<Preview, EngineError>> {
    Box::pin(async move {
        let id = chat_id_arg(args);
        let view = target_view(ctx, &id).await?;
        let (state, busy, title) = (
            view.idle.state.clone(),
            !view.idle.turn_finished,
            view.thread.title.clone(),
        );
        Ok(Preview {
            title: "stop another chat".into(),
            items: vec![super::mask::item(
                "state",
                Some(json!(state)),
                Some(json!("stopped")),
            )],
            scope: Some(chat_scope(&title, &id)),
            class: EngineClass::Change,
            warning: None,
            plan: if busy {
                Plan::new(json!({"state":state}), ())
            } else {
                Plan::nothing()
            },
        })
    })
}

fn abort<'a>(
    ctx: &'a EngineCtx,
    args: &'a Value,
) -> BoxFuture<'a, Result<EngineOutput, EngineError>> {
    Box::pin(async move {
        let id = chat_id_arg(args);
        let session = other_chat(ctx, &id, false).await?;
        let request_id = format!("engine-{}", uuid::Uuid::new_v4());
        let pinned_run = args.get("run").and_then(Value::as_u64);
        let (was, save, run) = {
            let mut s = session.lock().await;
            let was = s.runtime.state.to_string();
            ctx.take_plan::<()>("chats.abort", &json!({"state":was}))?;
            let run = s.current_run();
            if pinned_run.is_some_and(|pinned| run != Some(pinned)) {
                return Ok(EngineOutput::new(
                    json!({"chat_id":id,"was_state":was,"aborted":false,"run":run}),
                    format!(
                        "chat {id}: that run already ended or was replaced; nothing was stopped"
                    ),
                ));
            }
            let _guard = crate::chat::NativeMutationGuard::enter_locked(&session, &mut s)
                .map_err(EngineError::Permission)?;
            (was, crate::chat::abort_run_locked(&mut s, &request_id), run)
        };
        if save {
            crate::chat::trajectories::maybe_save_trajectory_background(
                ctx.app.clone(),
                session.clone(),
            );
        }
        Ok(EngineOutput::new(
            json!({"chat_id":id,"was_state":was,"aborted":true,"run":run}),
            format!("chat {id} stopped (was {was})"),
        ))
    })
}

fn revisions<'a>(
    ctx: &'a EngineCtx,
    args: &'a Value,
) -> BoxFuture<'a, Result<EngineOutput, EngineError>> {
    Box::pin(async move {
        let id = chat_id_arg(args);
        let view = target_view(ctx, &id).await?;
        let rows = match view.file.as_deref() {
            Some(file) => crate::chat::history_revisions::list(file).await,
            None => Vec::new(),
        };
        let count = rows.len();
        Ok(EngineOutput::new(
            json!({"chat_id":id,"revisions":rows}),
            format!("{count} history revisions of {}", view.thread.title),
        ))
    })
}

async fn revision_of(
    ctx: &EngineCtx,
    args: &Value,
) -> Result<(TargetView, crate::chat::history_revisions::HistoryRevision), EngineError> {
    if child_scope(ctx).await.0 {
        return Err(EngineError::Permission(
            "chats.* changes run only in a root chat".into(),
        ));
    }
    let id = chat_id_arg(args);
    let view = target_view(ctx, &id).await?;
    let file = view.file.clone().ok_or_else(|| {
        EngineError::Failed(format!("chat {id} was never saved, so it has no revisions"))
    })?;
    let revision =
        crate::chat::history_revisions::load(&file, args["revision"].as_str().unwrap_or_default())
            .await
            .map_err(EngineError::Failed)?;
    if revision.chat_id != id {
        return Err(EngineError::Failed(
            "that revision belongs to another chat".into(),
        ));
    }
    Ok((view, revision))
}

fn restore_revision_preview<'a>(
    ctx: &'a EngineCtx,
    args: &'a Value,
) -> BoxFuture<'a, Result<Preview, EngineError>> {
    Box::pin(async move {
        let (view, revision) = revision_of(ctx, args).await?;
        Ok(Preview {
            title: "restore a history revision into a new chat".into(),
            items: vec![
                super::mask::item("revision", None, Some(json!(revision.id))),
                super::mask::item("operation", None, Some(json!(revision.operation))),
                super::mask::item("messages", None, Some(json!(revision.messages.len()))),
            ],
            scope: Some(chat_scope(&view.thread.title, &view.id)),
            class: EngineClass::Change,
            warning: Some(
                "Creates a new chat; the original chat and its files are not changed.".into(),
            ),
            plan: Plan::new(json!({"chat":view.id,"revision":revision.id}), ()),
        })
    })
}

fn restore_revision<'a>(
    ctx: &'a EngineCtx,
    args: &'a Value,
) -> BoxFuture<'a, Result<EngineOutput, EngineError>> {
    Box::pin(async move {
        let (view, revision) = revision_of(ctx, args).await?;
        ctx.take_plan::<()>(
            "chats.restore_revision",
            &json!({"chat":view.id,"revision":revision.id}),
        )?;
        let new_id = uuid::Uuid::new_v4().to_string();
        let mut params = json!({"model":view.thread.model,"mode":view.thread.mode});
        for (_, key, _) in APPROVAL_ARGS.iter() {
            params[*key] = json!(false);
        }
        let target = crate::chat::session_runtime::create_fresh_session_with_params(
            ctx.app.clone(),
            &ctx.app.chat.sessions,
            &new_id,
            &params,
        )
        .await
        .map_err(|e| EngineError::Failed(format!("the new chat could not be created: {e:?}")))?;
        let count = revision.messages.len();
        {
            let mut s = target.lock().await;
            s.set_title(
                format!("{} (revision {})", revision.title, revision.id),
                false,
            );
            s.replace_messages(revision.messages);
        }
        crate::chat::trajectories::maybe_save_trajectory_background(
            ctx.app.clone(),
            target.clone(),
        );
        Ok(EngineOutput::new(
            json!({"chat_id":new_id,"source_chat_id":view.id,"revision":revision.id,"messages":count}),
            format!(
                "restored revision {} of {} into chat {new_id} ({count} messages)",
                revision.id, view.thread.title
            ),
        ))
    })
}

async fn project_root(ctx: &EngineCtx) -> Result<std::path::PathBuf, EngineError> {
    this_project(ctx)
        .await
        .ok_or_else(|| EngineError::Failed("this chat has no project".into()))
}

async fn sender_alias(ctx: &EngineCtx, root: &std::path::Path) -> String {
    crate::chat::alias::alias_for(root, &ctx.chat_id)
        .await
        .unwrap_or_else(|_| ctx.chat_id.clone())
}

/// The goal work this chat directs now, re-checked against the project's store: a chat that
/// lost custody no longer directs the work, even if it still holds a copy of the goal.
async fn directed_work(
    ctx: &EngineCtx,
    root: &std::path::Path,
) -> Result<Option<String>, EngineError> {
    crate::chat::goal_retention::directed_work(&ctx.app, root, &ctx.chat_id)
        .await
        .map_err(EngineError::Failed)
}

/// Which side of new mail `work` is on: the sender's work or the recipient's. Mail can name work
/// only when one of the two chats directs it now.
async fn mail_work_side(
    ctx: &EngineCtx,
    root: &std::path::Path,
    work: &str,
    recipient: &TargetView,
) -> Result<crate::chat::mail::WorkSide, EngineError> {
    use crate::chat::goal_retention::{directs_work, own_goal_work_id, session_work_id};
    let live_work = |chat: &str| {
        let chat = chat.to_owned();
        async move {
            let session = ctx.app.chat.sessions.read().await.get(&chat).cloned();
            match session {
                Some(session) => Some(session_work_id(&*session.lock().await)),
                None => None,
            }
        }
    };
    let sender_work = live_work(&ctx.chat_id).await.flatten();
    if directs_work(root, work, &ctx.chat_id, sender_work.as_deref())
        .await
        .map_err(EngineError::Type)?
    {
        return Ok(crate::chat::mail::WorkSide::Sender);
    }
    let recipient_work = match live_work(&recipient.id).await {
        Some(work) => work,
        None => own_goal_work_id(
            &recipient.id,
            &recipient.thread,
            &recipient.messages,
            recipient.goal.as_ref(),
        ),
    };
    if directs_work(root, work, &recipient.id, recipient_work.as_deref())
        .await
        .map_err(EngineError::Type)?
    {
        return Ok(crate::chat::mail::WorkSide::Recipient);
    }
    Err(EngineError::Permission(format!(
        "{work} is directed by neither this chat nor chat {}; name work only when one of them directs it",
        recipient.id
    )))
}

fn engine_error_text(error: &EngineError) -> &str {
    match error {
        EngineError::Type(text) | EngineError::Permission(text) | EngineError::Failed(text) => text,
    }
}

/// Whether this chat acts for one side of a mail record: for mail that names work, only the chat
/// directing that work now does, so a chat that lost custody no longer acts for it; for mail
/// between chats, that chat does.
async fn acts_for(
    ctx: &EngineCtx,
    root: &std::path::Path,
    chat: &str,
    work: Option<&str>,
) -> Result<bool, EngineError> {
    match work {
        Some(work) => Ok(directed_work(ctx, root).await?.as_deref() == Some(work)),
        None => Ok(chat == ctx.chat_id),
    }
}

impl EngineOutput {
    fn with_mail_receipt(mut self, receipt: Option<Value>) -> Self {
        self.mail_receipt = receipt;
        self
    }
}

/// Delivers project mail as a trusted event from this chat; it never reads as a user message.
async fn deliver_mail(
    ctx: &EngineCtx,
    root: &std::path::Path,
    to: &str,
    payload: Value,
    text: String,
    body: Option<&str>,
    wake: bool,
) -> Result<(refact_chat_api::DeliveryOutcome, Value), EngineError> {
    let mut route = crate::chat::alias::route(root, "chat_mail", (&ctx.chat_id, None), (to, None))
        .await
        .map_err(EngineError::Failed)?;
    let mail = &payload["mail"];
    let receipt_text = super::mask::scrub_text(body.unwrap_or(&text));
    let mail_kind = mail["kind"].clone();
    route.question_id = mail["request_id"].as_str().map(str::to_owned);
    route.status = mail["status"]
        .as_str()
        .or_else(|| mail["kind"].as_str())
        .map(str::to_owned);
    let message = crate::chat::internal_roles::event(
        crate::chat::internal_roles::EventSubkind::SystemNotice,
        "chat.mail",
        payload,
        text,
    );
    let mut delivery = refact_chat_api::PendingDelivery::new(
        vec![message],
        refact_chat_api::PushMode::WhenIdle,
        "chat.mail",
        wake,
    );
    delivery.route = Some(route.clone());
    let receipt =
        crate::chat::delivery::deliver_to_chat_with_receipt(ctx.app.clone(), to, delivery)
            .await
            .map_err(EngineError::Failed)?;
    Ok((
        receipt.outcome,
        route.receipt(json!({
            "kind": "chat_mail", "mail_kind": mail_kind, "text": receipt_text,
            "outcome": receipt.outcome, "delivery_id": receipt.delivery_id,
        })),
    ))
}

fn mail_kind(args: &Value) -> Result<Option<crate::chat::mail::MailKind>, EngineError> {
    crate::chat::collaboration::directory::kind_of(
        args.get("kind").and_then(Value::as_str).unwrap_or("note"),
    )
    .map_err(EngineError::Type)
}

/// The sender of mail from this run: this chat (and its worker, for a background agent), with
/// the run's project for a chat that names none itself.
async fn mail_sender(ctx: &EngineCtx) -> crate::chat::collaboration::directory::MailSender {
    let agent_id = ctx.ccx.lock().await.background_agent_id.clone();
    crate::chat::collaboration::directory::MailSender {
        chat_id: ctx.chat_id.clone(),
        agent_id,
        project: ctx.project_root.clone(),
    }
}

/// A refusal of the mail-only path: an unreachable or self recipient is the caller's mistake,
/// anything else failed.
fn mail_error(error: String) -> EngineError {
    if error.contains("is not reachable from this chat") || error.contains("mail goes to another") {
        EngineError::Permission(error)
    } else {
        EngineError::Failed(error)
    }
}

fn mail_preview<'a>(
    ctx: &'a EngineCtx,
    args: &'a Value,
) -> BoxFuture<'a, Result<Preview, EngineError>> {
    Box::pin(async move {
        let id = chat_id_arg(args);
        if id == ctx.chat_id {
            return Err(EngineError::Type("mail goes to another chat".into()));
        }
        let kind = args
            .get("kind")
            .and_then(Value::as_str)
            .unwrap_or("note")
            .to_string();
        let recorded = mail_kind(args)?;
        let text = args["text"].as_str().unwrap_or_default();
        let mut items = vec![super::mask::item(
            "text",
            None,
            Some(json!(shown_text(text))),
        )];
        let scope = if let Some(work) = args.get("work").and_then(Value::as_str) {
            if recorded.is_none() {
                return Err(EngineError::Type(
                    "a note keeps no record; name work on a request or an assignment".into(),
                ));
            }
            let view = target_view(ctx, &id).await?;
            let root = project_root(ctx).await?;
            mail_work_side(ctx, &root, work, &view).await?;
            items.push(super::mask::item("work", None, Some(json!(work))));
            chat_scope(&view.thread.title, &id)
        } else {
            // Mail is communication only: any chat, worker or thread agent of this project is
            // reachable, and its card names the recipient by alias, never by a title this chat
            // may not see.
            use crate::chat::collaboration::directory;
            let from = directory::origin(&ctx.app, &mail_sender(ctx).await)
                .await
                .map_err(EngineError::Failed)?;
            let to = directory::resolve(&ctx.app, &from, &id)
                .await
                .map_err(mail_error)?;
            format!("agent {} ({})", to.alias, to.id)
        };
        Ok(Preview {
            title: format!("send a {kind} to another chat"),
            items,
            scope: Some(scope),
            class: EngineClass::Change,
            warning: recorded.is_some().then(|| {
                "That chat starts a turn on it when idle; the mail is shown as from this chat."
                    .to_string()
            }),
            plan: Plan::new(json!({"chat":id,"kind":kind}), ()),
        })
    })
}

fn mail<'a>(
    ctx: &'a EngineCtx,
    args: &'a Value,
) -> BoxFuture<'a, Result<EngineOutput, EngineError>> {
    Box::pin(async move {
        let id = chat_id_arg(args);
        let kind_name = args
            .get("kind")
            .and_then(Value::as_str)
            .unwrap_or("note")
            .to_string();
        let kind = mail_kind(args)?;
        ctx.take_plan::<()>("chats.mail", &json!({"chat":id,"kind":kind_name}))?;
        let text = args["text"].as_str().unwrap_or_default().to_string();
        let Some(work) = args.get("work").and_then(Value::as_str) else {
            use crate::chat::collaboration::directory;
            let sent = directory::send(
                &ctx.app,
                &mail_sender(ctx).await,
                directory::Outgoing {
                    to: &id,
                    label: &kind_name,
                    text: &text,
                    key: args.get("key").and_then(Value::as_str),
                    push: None,
                    ttl_secs: None,
                    in_reply_to: args.get("in_reply_to").and_then(Value::as_str),
                },
            )
            .await
            .map_err(mail_error)?;
            let mut receipt = sent.receipt.clone();
            receipt["text"] = json!(super::mask::scrub_text(&text));
            return Ok(EngineOutput::new(
                json!({"chat_id":sent.to.id,"alias":sent.to.alias,"kind":kind_name,"request_id":sent.mail_id,"outcome":sent.outcome,"duplicate":!sent.created}),
                sent.text(),
            )
            .with_mail_receipt(Some(receipt)));
        };
        let Some(kind) = kind else {
            return Err(EngineError::Type(
                "a note keeps no record; name work on a request or an assignment".into(),
            ));
        };
        let view = target_view(ctx, &id).await?;
        let root = project_root(ctx).await?;
        let side = mail_work_side(ctx, &root, work, &view).await?;
        let mut new = crate::chat::mail::NewMail::new(kind, &ctx.chat_id, &id, &text);
        new.label = Some(kind_name.clone());
        new.work = Some((work.to_owned(), side));
        let alias = sender_alias(ctx, &root).await;
        new.from_alias = Some(alias.clone());
        let record = crate::chat::mail::submit(&root, new)
            .await
            .map_err(EngineError::Failed)?
            .record;
        let mut body = format!("[{kind_name} from {alias}] {text}");
        body.push_str(&format!(
            "\nAnswer with chats.reply(request_id=\"{}\", text=...) or agent_message(to=\"sender\", reply_to=\"{}\", text=...).",
            record.id, record.id
        ));
        let payload = json!({"mail":{"from_chat":ctx.chat_id,"from_alias":alias,"kind":kind_name,"request_id":record.id,"id":record.id,"work":work}});
        let (outcome, receipt) =
            deliver_mail(ctx, &root, &id, payload, body, Some(&text), true).await?;
        Ok(EngineOutput::new(
            json!({"chat_id":id,"kind":kind_name,"request_id":record.id,"outcome":outcome}),
            format!(
                "{kind_name} sent to {}; wait on or follow {}",
                view.thread.title, record.id
            ),
        )
        .with_mail_receipt(Some(receipt)))
    })
}

fn reply_outcome(
    record: &crate::chat::mail::MailRecord,
    args: &Value,
) -> Result<crate::chat::mail::MailStatus, EngineError> {
    crate::chat::collaboration::directory::status_of(
        record,
        args.get("outcome").and_then(Value::as_str),
    )
    .map_err(EngineError::Type)
}

/// Mail whose answer the directory routes: answers that return to a discussion (a thread run or
/// an assignment), and mail exchanged with a worker or a thread agent.
fn routed_mail(record: &crate::chat::mail::MailRecord) -> bool {
    record.destination.is_some()
        || record.from_participant.is_some()
        || record.to_participant.is_some()
        || record.from_agent.is_some()
        || record.to_agent.is_some()
}

fn reply_preview<'a>(
    ctx: &'a EngineCtx,
    args: &'a Value,
) -> BoxFuture<'a, Result<Preview, EngineError>> {
    Box::pin(async move {
        let root = project_root(ctx).await?;
        let id = args["request_id"].as_str().unwrap_or_default();
        let record = crate::chat::mail::get(&root, id)
            .await
            .map_err(EngineError::Failed)?
            .ok_or_else(|| {
                EngineError::Type(format!(
                    "{id} is not a request or assignment of this project"
                ))
            })?;
        if !acts_for(ctx, &root, &record.to_chat, record.to_work.as_deref()).await? {
            return Err(EngineError::Type(format!(
                "{id} is not a request or assignment to this chat or the work it directs"
            )));
        }
        if !record.status.is_open() {
            return Err(EngineError::Type(format!("{id} is already closed")));
        }
        let status = reply_outcome(&record, args)?;
        Ok(Preview {
            title: "answer a request or assignment".into(),
            items: vec![super::mask::item(
                "outcome",
                Some(json!(record.status)),
                Some(json!(status)),
            )],
            scope: Some(format!("chat {}", record.from_chat)),
            class: EngineClass::Change,
            warning: None,
            plan: Plan::new(json!({"request":record.id,"status":status}), ()),
        })
    })
}

fn reply<'a>(
    ctx: &'a EngineCtx,
    args: &'a Value,
) -> BoxFuture<'a, Result<EngineOutput, EngineError>> {
    Box::pin(async move {
        let root = project_root(ctx).await?;
        let id = args["request_id"].as_str().unwrap_or_default().to_string();
        let text = args["text"].as_str().unwrap_or_default().to_string();
        let current = crate::chat::mail::get(&root, &id)
            .await
            .map_err(EngineError::Failed)?
            .ok_or_else(|| {
                EngineError::Type(format!(
                    "{id} is not a request or assignment of this project"
                ))
            })?;
        let status = reply_outcome(&current, args)?;
        ctx.take_plan::<()>("chats.reply", &json!({"request":id,"status":status}))?;
        let me = ctx.chat_id.clone();
        if !acts_for(ctx, &root, &current.to_chat, current.to_work.as_deref()).await? {
            return Err(EngineError::Permission(
                "only the chat it was sent to, or the chat directing the work it was sent to now, can answer it".into(),
            ));
        }
        if routed_mail(&current) {
            let answered = crate::chat::collaboration::directory::answer(
                &ctx.app,
                &mail_sender(ctx).await,
                &id,
                args.get("outcome").and_then(Value::as_str),
                &text,
            )
            .await
            .map_err(EngineError::Failed)?;
            let status_name = answered.record.status.as_str();
            let mut receipt = answered.receipt.clone();
            if let Some(receipt) = receipt.as_mut() {
                receipt["text"] = json!(super::mask::scrub_text(&text));
            }
            return Ok(EngineOutput::new(
                json!({"request_id":id,"status":status_name,"delivered_to":answered.returned_to,"not_delivered":answered.not_delivered}),
                answered.text(),
            )
            .with_mail_receipt(receipt));
        }
        // An answer to mail sent for a goal work goes to whichever chat directs that work now, and
        // only when this chat may write to it; the answer is kept on the request either way.
        let recipient = match &current.from_work {
            Some(work) => match crate::chat::goal_retention::work_controller(&root, work)
                .await
                .map_err(EngineError::Failed)?
            {
                Some(controller) if controller == current.from_chat => Ok(controller),
                Some(controller) => match target_view(ctx, &controller).await {
                    Ok(_) => Ok(controller),
                    Err(error) => Err(format!(
                        "{work} is directed by chat {controller} now, which this chat may not write to: {}",
                        engine_error_text(&error)
                    )),
                },
                None => Err(format!("{work} has no controller now")),
            },
            None => Ok(current.from_chat.clone()),
        };
        crate::chat::mail::answer(
            &root,
            &id,
            status,
            Some(text.clone()),
            Some(me.clone()),
            |record| {
                crate::chat::mail::answer_allowed(record.kind, record.status, status)
                    .then_some(())
                    .ok_or_else(|| format!("it is already {}", record.status.as_str()))
            },
        )
        .await
        .map_err(EngineError::Failed)?;
        let alias = sender_alias(ctx, &root).await;
        let status_name = serde_json::to_value(status)
            .ok()
            .and_then(|value| value.as_str().map(str::to_owned))
            .unwrap_or_default();
        let payload = json!({"mail":{"from_chat":me,"from_alias":alias,"kind":"reply","request_id":id,"status":status_name}});
        let body = format!("[{status_name} from {alias} on {id}] {text}");
        let delivered = match recipient {
            Ok(recipient) => {
                deliver_mail(ctx, &root, &recipient, payload, body, Some(&text), false)
                    .await
                    .map(|(outcome, receipt)| (recipient.clone(), outcome, receipt))
                    .map_err(|error| {
                        format!(
                            "chat {recipient} did not get the note: {}",
                            engine_error_text(&error)
                        )
                    })
            }
            Err(reason) => Err(reason),
        };
        Ok(match delivered {
            Ok((recipient, outcome, receipt)) => EngineOutput::new(
                json!({"request_id":id,"status":status_name,"delivered_to":recipient,"delivery":outcome}),
                format!("{id} is {status_name}; chat {recipient} got a note"),
            ).with_mail_receipt(Some(receipt)),
            Err(reason) => EngineOutput::new(
                json!({"request_id":id,"status":status_name,"delivered_to":null,"not_delivered":reason}),
                format!("{id} is {status_name}; the answer is kept on the request but was not delivered: {reason}"),
            ),
        })
    })
}

fn withdraw_preview<'a>(
    ctx: &'a EngineCtx,
    args: &'a Value,
) -> BoxFuture<'a, Result<Preview, EngineError>> {
    Box::pin(async move {
        let root = project_root(ctx).await?;
        let id = args["request_id"].as_str().unwrap_or_default();
        let record = crate::chat::mail::get(&root, id)
            .await
            .map_err(EngineError::Failed)?
            .ok_or_else(|| {
                EngineError::Type(format!(
                    "{id} is not a request or assignment of this project"
                ))
            })?;
        if !acts_for(ctx, &root, &record.from_chat, record.from_work.as_deref()).await? {
            return Err(EngineError::Type(format!(
                "{id} was not sent by this chat or for the work it directs"
            )));
        }
        if record.destination.is_some() {
            return Err(EngineError::Type(format!(
                "{id} belongs to a discussion; cancel its run or assignment there instead"
            )));
        }
        Ok(Preview {
            title: "withdraw a request or assignment".into(),
            items: vec![super::mask::item(
                "status",
                Some(json!(record.status)),
                Some(json!("withdrawn")),
            )],
            scope: Some(format!("chat {}", record.to_chat)),
            class: EngineClass::Change,
            warning: None,
            plan: Plan::new(json!({"request":record.id}), ()),
        })
    })
}

fn withdraw<'a>(
    ctx: &'a EngineCtx,
    args: &'a Value,
) -> BoxFuture<'a, Result<EngineOutput, EngineError>> {
    Box::pin(async move {
        let root = project_root(ctx).await?;
        let id = args["request_id"].as_str().unwrap_or_default().to_string();
        ctx.take_plan::<()>("chats.withdraw", &json!({"request":id}))?;
        let me = ctx.chat_id.clone();
        let current = crate::chat::mail::get(&root, &id)
            .await
            .map_err(EngineError::Failed)?
            .ok_or_else(|| {
                EngineError::Type(format!(
                    "{id} is not a request or assignment of this project"
                ))
            })?;
        if !acts_for(ctx, &root, &current.from_chat, current.from_work.as_deref()).await? {
            return Err(EngineError::Permission(
                "only the chat that sent it, or the chat directing the work it was sent for now, can withdraw it".into(),
            ));
        }
        if routed_mail(&current) {
            let withdrawn = crate::chat::collaboration::directory::withdraw(
                &ctx.app,
                &mail_sender(ctx).await,
                &id,
            )
            .await
            .map_err(EngineError::Failed)?;
            return Ok(EngineOutput::new(
                json!({"request_id":id,"status":"withdrawn","notified":withdrawn.returned_to,"not_notified":withdrawn.not_delivered}),
                withdrawn.text(),
            ));
        }
        // The notice follows the work to whichever chat directs it now, and only when this chat may
        // write to that chat; the withdrawal itself stands either way.
        let recipient = match &current.to_work {
            Some(work) => match crate::chat::goal_retention::work_controller(&root, work)
                .await
                .map_err(EngineError::Failed)?
            {
                Some(controller) if controller == current.to_chat => Ok(controller),
                Some(controller) => match target_view(ctx, &controller).await {
                    Ok(_) => Ok(controller),
                    Err(error) => Err(format!(
                        "{work} is directed by chat {controller} now, which this chat may not write to: {}",
                        engine_error_text(&error)
                    )),
                },
                None => Err("the work it was sent to has no controller now".to_string()),
            },
            None => Ok(current.to_chat.clone()),
        };
        crate::chat::mail::transition(
            &root,
            &id,
            crate::chat::mail::MailStatus::Withdrawn,
            None,
            |record| {
                record
                    .status
                    .is_open()
                    .then_some(())
                    .ok_or_else(|| "it is already closed".to_string())
            },
        )
        .await
        .map_err(EngineError::Failed)?;
        let alias = sender_alias(ctx, &root).await;
        let payload =
            json!({"mail":{"from_chat":me,"from_alias":alias,"kind":"withdrawn","request_id":id}});
        let body = format!("[withdrawn by {alias}] {id} no longer needs an answer.");
        let delivered = match &recipient {
            Ok(recipient) => deliver_mail(ctx, &root, recipient, payload, body, None, false)
                .await
                .map(|(_, receipt)| receipt)
                .map_err(|error| engine_error_text(&error).to_string()),
            Err(reason) => Err(reason.clone()),
        };
        Ok(EngineOutput::new(
            json!({"request_id":id,"status":"withdrawn","notified":recipient.as_ref().ok(),"not_notified":delivered.as_ref().err()}),
            match &delivered {
                Ok(_) => format!("{id} withdrawn; that chat keeps running"),
                Err(reason) => format!("{id} withdrawn; that chat keeps running but was not notified: {reason}"),
            },
        ).with_mail_receipt(delivered.ok()))
    })
}

fn requests<'a>(
    ctx: &'a EngineCtx,
    args: &'a Value,
) -> BoxFuture<'a, Result<EngineOutput, EngineError>> {
    Box::pin(async move {
        let root = project_root(ctx).await?;
        let open_only = args.get("open_only").and_then(Value::as_bool) == Some(true);
        let mut records = crate::chat::mail::involving(&root, &ctx.chat_id)
            .await
            .map_err(EngineError::Failed)?;
        let directed = directed_work(ctx, &root).await?;
        if let Some(work) = &directed {
            for record in crate::chat::mail::for_work(&root, work)
                .await
                .map_err(EngineError::Failed)?
            {
                if !records.iter().any(|known| known.id == record.id) {
                    records.push(record);
                }
            }
            records.sort_by(|a, b| b.created_at_ms.cmp(&a.created_at_ms));
        }
        let rows = records
            .into_iter()
            .filter(|record| !open_only || record.status.is_open())
            // A discussion's requests belong to that discussion, not to this chat's own work.
            .filter(|record| record.destination.is_none() || record.to_chat == ctx.chat_id)
            .map(|record| {
                // Mail for work goes to whoever directs that work now: a chat that no longer
                // directs it does not answer it.
                let direction = match (&record.to_work, record.to_chat == ctx.chat_id) {
                    (Some(_), _) if record.to_work == directed => "incoming",
                    (Some(_), true) => "not_directed_here",
                    (None, true) => "incoming",
                    _ => "outgoing",
                };
                let via_work = record.to_chat != ctx.chat_id && record.from_chat != ctx.chat_id;
                let mut row = serde_json::to_value(&record).unwrap_or_default();
                row["direction"] = json!(direction);
                if via_work {
                    row["via_work"] = json!(true);
                }
                row
            })
            .collect::<Vec<_>>();
        let count = rows.len();
        Ok(EngineOutput::new(
            json!({"requests":rows}),
            format!("{count} requests and assignments"),
        ))
    })
}

async fn condition_holds(
    ctx: &EngineCtx,
    root: &std::path::Path,
    condition: &Value,
) -> Result<bool, EngineError> {
    use crate::chat::mail::MailStatus;
    if let Some(id) = condition.get("reply").and_then(Value::as_str) {
        let record = crate::chat::mail::get(root, id)
            .await
            .map_err(EngineError::Failed)?
            .ok_or_else(|| EngineError::Type(format!("unknown request {id}")))?;
        return Ok(!record.status.is_open());
    }
    if let Some(id) = condition.get("accepted").and_then(Value::as_str) {
        let record = crate::chat::mail::get(root, id)
            .await
            .map_err(EngineError::Failed)?
            .ok_or_else(|| EngineError::Type(format!("unknown request {id}")))?;
        return Ok(matches!(
            record.status,
            MailStatus::Accepted | MailStatus::Replied | MailStatus::Done
        ));
    }
    if let Some(chat) = condition.get("idle").and_then(Value::as_str) {
        let Some(session) = ctx.app.chat.sessions.committed_session(chat) else {
            // A saved chat that is not open runs nothing; a chat that does not exist is a mistake,
            // never a match.
            crate::chat::trajectories::validate_trajectory_id(chat)
                .map_err(|e| EngineError::Type(format!("invalid chat_id: {}", e.message)))?;
            return match crate::chat::trajectories::find_trajectory_path(ctx.app.gcx.clone(), chat)
                .await
            {
                Some(_) => Ok(true),
                None => Err(EngineError::Type(format!(
                    "unknown chat {chat}: it is neither open nor saved"
                ))),
            };
        };
        let (child, tree_root) = child_scope(ctx).await;
        let same_root = |path: &std::path::Path| {
            dunce::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
                == dunce::canonicalize(root).unwrap_or_else(|_| root.to_path_buf())
        };
        let idle = match tokio::time::timeout(std::time::Duration::from_millis(200), session.lock())
            .await
        {
            Ok(s) => {
                let in_project = crate::coordination::scope::session_source_root(&s)
                    .is_some_and(|source| same_root(&source));
                let own_tree = s.thread.root_chat_id.as_deref().unwrap_or(&s.chat_id) == tree_root
                    || s.chat_id == tree_root;
                if !in_project || (child && !own_tree) {
                    return Err(EngineError::Permission(format!(
                        "chat {chat} is not a chat this chat can watch"
                    )));
                }
                s.turn_finished() && s.command_queue.is_empty() && s.commands_taken == 0
            }
            Err(_) => false,
        };
        return Ok(idle);
    }
    if let Some(at_ms) = condition.get("at_ms").and_then(Value::as_u64) {
        return Ok(crate::agents::approval::now_ms() >= at_ms);
    }
    if let Some(holds) = watch_holds(ctx, root, condition).await? {
        return Ok(holds);
    }
    Err(EngineError::Type(format!(
        "unknown wait condition {condition}; use reply, accepted, idle, at_ms, custody_changed, goal_changed, landed, needs_reconciliation or publication_changed"
    )))
}

/// What a watch reads about one piece of work: its durable record, or the goal of the open chat
/// whose own goal it is with the count of goal changes that chat recorded. A chat's own goal has
/// no custody to change and no attempts to reconcile until it becomes durable work.
enum Watched {
    Durable(refact_work_core::store::goals::GoalWork),
    OwnGoal {
        goal: refact_chat_api::GoalSnapshot,
        changes: u64,
    },
}

async fn watched_work(
    ctx: &EngineCtx,
    root: &std::path::Path,
    work: &str,
) -> Result<Watched, EngineError> {
    if let Some(durable) = crate::chat::goal_retention::read_work(root, work)
        .await
        .map_err(EngineError::Type)?
    {
        return Ok(Watched::Durable(durable));
    }
    let owner = crate::chat::goal_retention::work_controller(root, work)
        .await
        .map_err(EngineError::Type)?;
    let live = match &owner {
        Some(owner) => ctx.app.chat.sessions.read().await.get(owner).cloned(),
        None => None,
    };
    let unknown = || {
        EngineError::Type(format!(
            "{work} is neither durable project work nor the goal of a chat open now, so nothing about it can be watched"
        ))
    };
    let Some(live) = live else {
        return Err(unknown());
    };
    let (child, tree_root) = child_scope(ctx).await;
    let canonical =
        |path: &std::path::Path| dunce::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let session = live.lock().await;
    let in_project = crate::coordination::scope::session_source_root(&session)
        .is_some_and(|source| canonical(&source) == canonical(root));
    let own_tree = session
        .thread
        .root_chat_id
        .as_deref()
        .unwrap_or(&session.chat_id)
        == tree_root
        || session.chat_id == tree_root;
    if !in_project || (child && !own_tree) {
        return Err(EngineError::Permission(format!(
            "{work} is not work this chat can watch"
        )));
    }
    match &session.goal {
        Some(goal)
            if crate::chat::goal_retention::session_work_id(&session).as_deref() == Some(work) =>
        {
            Ok(Watched::OwnGoal {
                goal: goal.clone(),
                changes: session.goal_ledger_last_seq(),
            })
        }
        _ => Err(unknown()),
    }
}

/// Whether `current` moved past `since`. These counters only grow, so a since ahead of the current
/// value was never read from this counter: it came from another one, for example a chat's own goal
/// before it became durable work, and the watch fails visibly instead of never firing.
fn moved_past(
    current: impl TryInto<i64>,
    since: i64,
    work: &str,
    counter: &str,
) -> Result<bool, EngineError> {
    let current: i64 = current.try_into().unwrap_or(i64::MAX);
    if since > current {
        return Err(EngineError::Type(format!(
            "since {since} is ahead of the {counter} of {work}, which is {current}: it was read from another counter, for example before this work became durable; read the {counter} again"
        )));
    }
    Ok(current > since)
}

/// Scoped watches over goal work and retained publications. Each names exactly what it watches,
/// so a change elsewhere in the project never satisfies it, and work that cannot be found is an
/// error rather than a watch that never fires.
async fn watch_holds(
    ctx: &EngineCtx,
    root: &std::path::Path,
    condition: &Value,
) -> Result<Option<bool>, EngineError> {
    let work_of = |field: &str| {
        condition
            .get(field)
            .and_then(Value::as_str)
            .map(str::to_owned)
    };
    let since = condition.get("since").and_then(Value::as_i64);
    let ledger = |work: &refact_work_core::store::goals::GoalWork| {
        crate::chat::goal_retention::durable_ledger(work).map_err(EngineError::Failed)
    };
    if let Some(work) = work_of("custody_changed") {
        let since = since.ok_or_else(|| {
            EngineError::Type(
                "custody_changed needs since: the custody revision you last saw".into(),
            )
        })?;
        return Ok(Some(match watched_work(ctx, root, &work).await? {
            Watched::Durable(durable) => {
                moved_past(durable.revision.custody, since, &work, "custody revision")?
            }
            Watched::OwnGoal {
                ..
            } => false,
        }));
    }
    if let Some(work) = work_of("goal_changed") {
        let since = since.ok_or_else(|| {
            EngineError::Type("goal_changed needs since: the state revision (or, for a chat's own goal, goal.changes from chats.live) you last saw".into())
        })?;
        return Ok(Some(match watched_work(ctx, root, &work).await? {
            Watched::Durable(durable) => {
                moved_past(durable.revision.state, since, &work, "state revision")?
            }
            Watched::OwnGoal {
                changes, ..
            } => moved_past(changes, since, &work, "goal.changes")?,
        }));
    }
    if let Some(work) = work_of("landed") {
        return Ok(Some(match watched_work(ctx, root, &work).await? {
            Watched::Durable(durable) => ledger(&durable)?.iter().any(|entry| {
                matches!(&entry.op, refact_chat_api::GoalLedgerOp::EventPushed { event } if event.kind == "work_landed")
            }),
            Watched::OwnGoal { goal, .. } => goal.events.iter().any(|event| event.kind == "work_landed"),
        }));
    }
    if let Some(work) = work_of("needs_reconciliation") {
        return Ok(Some(match watched_work(ctx, root, &work).await? {
            Watched::Durable(durable) => {
                !crate::chat::goal_retention::unreconciled_attempts(&ledger(&durable)?).is_empty()
            }
            Watched::OwnGoal {
                ..
            } => false,
        }));
    }
    if let Some(link) = work_of("publication_changed") {
        use sha2::Digest;
        let digest = condition
            .get("sha256")
            .and_then(Value::as_str)
            .ok_or_else(|| {
                EngineError::Type(
                    "publication_changed needs sha256: the digest you last read".into(),
                )
            })?;
        let (_, _, full) = readable_artifact(ctx, &link).await?;
        return Ok(Some(match tokio::fs::read(&full).await {
            Ok(bytes) => hex::encode(sha2::Sha256::digest(&bytes)) != digest,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => true,
            Err(error) => {
                return Err(EngineError::Failed(format!(
                    "could not read {link}: {error}"
                )))
            }
        }));
    }
    Ok(None)
}

fn wait<'a>(
    ctx: &'a EngineCtx,
    args: &'a Value,
) -> BoxFuture<'a, Result<EngineOutput, EngineError>> {
    Box::pin(async move {
        let any_of = args
            .get("any_of")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let all_of = args
            .get("all_of")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        if any_of.is_empty() && all_of.is_empty() {
            return Err(EngineError::Type("give any_of or all_of".into()));
        }
        let root = project_root(ctx).await?;
        let timeout = std::time::Duration::from_secs(
            args.get("timeout_secs")
                .and_then(Value::as_u64)
                .unwrap_or(60),
        );
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let mut matched = Vec::new();
            let mut pending = Vec::new();
            for condition in any_of.iter().chain(all_of.iter()) {
                if condition_holds(ctx, &root, condition).await? {
                    matched.push(condition.clone());
                } else {
                    pending.push(condition.clone());
                }
            }
            let any_ok =
                any_of.is_empty() || any_of.iter().any(|condition| matched.contains(condition));
            let all_ok = all_of.iter().all(|condition| matched.contains(condition));
            let satisfied = any_ok && all_ok;
            let timed_out = !satisfied && tokio::time::Instant::now() >= deadline;
            if satisfied || timed_out {
                let summary = if satisfied {
                    format!("{} conditions matched", matched.len())
                } else {
                    format!(
                        "timed out with {} conditions pending; the work continues",
                        pending.len()
                    )
                };
                return Ok(EngineOutput::new(
                    json!({"satisfied":satisfied,"matched":matched,"pending":pending,"timed_out":timed_out}),
                    summary,
                ));
            }
            tokio::time::sleep(
                std::time::Duration::from_millis(250)
                    .min(deadline.saturating_duration_since(tokio::time::Instant::now())),
            )
            .await;
        }
    })
}

fn artifact_link(link: &str) -> Result<(String, String), EngineError> {
    let rest = link.strip_prefix("refact://artifact/").ok_or_else(|| {
        EngineError::Type("an artifact link starts with refact://artifact/".into())
    })?;
    let (chat, path) = rest
        .split_once('/')
        .ok_or_else(|| EngineError::Type("an artifact link names a chat and a path".into()))?;
    crate::chat::trajectories::validate_trajectory_id(chat)
        .map_err(|e| EngineError::Type(format!("invalid artifact chat: {}", e.message)))?;
    if path.len() > 1024
        || path.contains('\\')
        || path.chars().any(|c| c <= '\u{1f}' || c == '\u{7f}')
        || path
            .split('/')
            .any(|part| part.is_empty() || part == "." || part == "..")
    {
        return Err(EngineError::Type("invalid artifact path".into()));
    }
    Ok((chat.to_owned(), path.to_owned()))
}

async fn artifact_root(ctx: &EngineCtx, chat: &str) -> Result<std::path::PathBuf, EngineError> {
    if chat != ctx.chat_id {
        target_view(ctx, chat).await?;
    }
    crate::python_tool::workspace::PythonWorkspace::existing_with_policy(
        &ctx.app,
        chat,
        crate::python_tool::ProjectSettingsRead::for_python_turn(
            ctx.settings_notice_owner.as_ref(),
        ),
    )
    .await
    .map_err(EngineError::Failed)?
    .map(|workspace| workspace.artifacts_dir())
    .ok_or_else(|| EngineError::Failed(format!("chat {chat} has no artifacts")))
}

async fn readable_artifact(
    ctx: &EngineCtx,
    link: &str,
) -> Result<(String, String, std::path::PathBuf), EngineError> {
    let (chat, path) = artifact_link(link)?;
    let root = artifact_root(ctx, &chat).await?;
    let full = root.join(&path);
    crate::python_tool::workspace::artifact_path_checked(&root, &full)
        .await
        .map_err(EngineError::Permission)?;
    crate::privacy::check_builtin_read_privacy(&ctx.app.gcx, &full)
        .map_err(EngineError::Permission)?;
    let model = ctx.ccx.lock().await.current_model.clone();
    if model.trim().is_empty() {
        return Err(EngineError::Permission(
            "this chat has no model to check the artifact's privacy policy against".into(),
        ));
    }
    let destination = crate::privacy::records::provider_destination(&model);
    crate::privacy::filename_filter::check_paths(
        &ctx.app.gcx,
        &destination,
        std::iter::once(full.as_path()),
    )
    .map_err(|_| {
        EngineError::Permission(
            "the privacy policy does not allow this artifact for this chat's model".into(),
        )
    })?;
    Ok((chat, path, full))
}

fn artifacts<'a>(
    ctx: &'a EngineCtx,
    args: &'a Value,
) -> BoxFuture<'a, Result<EngineOutput, EngineError>> {
    Box::pin(async move {
        let chat = chat_id_arg(args);
        let root = artifact_root(ctx, &chat).await?;
        // A listing names paths, so it gets the same privacy check as a read.
        let model = ctx.ccx.lock().await.current_model.clone();
        if model.trim().is_empty() {
            return Err(EngineError::Permission(
                "this chat has no model to check the artifacts' privacy policy against".into(),
            ));
        }
        let destination = crate::privacy::records::provider_destination(&model);
        let gcx = &ctx.app.gcx;
        // Denied and refused names are left out; unavailable rules fail the listing, as reads do.
        let visible = |path: &std::path::Path| -> Result<bool, EngineError> {
            use crate::privacy::filename_filter::{check_paths, PathCheckError};
            if crate::privacy::check_builtin_read_privacy(gcx, path).is_err() {
                return Ok(false);
            }
            match check_paths(gcx, &destination, [path]) {
                Ok(()) => Ok(true),
                Err(PathCheckError::Unavailable(message)) => Err(EngineError::Failed(message)),
                Err(PathCheckError::Denied(_) | PathCheckError::Refused(_)) => Ok(false),
            }
        };
        // Breadth first in name order, bounded in rows, folders and entries per folder, so a
        // truncated listing is still the same listing every time.
        let mut rows = Vec::new();
        let mut pending = std::collections::VecDeque::from([root.clone()]);
        let mut folders = 0usize;
        let mut unreadable = 0usize;
        let mut truncated = false;
        'walk: while let Some(dir) = pending.pop_front() {
            if folders >= MAX_ARTIFACT_FOLDERS {
                truncated = true;
                break;
            }
            folders += 1;
            let mut entries = match tokio::fs::read_dir(&dir).await {
                Ok(entries) => entries,
                Err(_) => {
                    unreadable += 1;
                    continue;
                }
            };
            let mut children = FirstByName::new(MAX_ARTIFACT_FOLDER_ENTRIES);
            loop {
                match entries.next_entry().await {
                    Ok(Some(entry)) => children.push(entry.file_name(), entry),
                    Ok(None) => break,
                    Err(_) => {
                        unreadable += 1;
                        break;
                    }
                }
            }
            let (children, cut) = children.finish();
            truncated |= cut;
            for entry in children {
                let Ok(meta) = entry.metadata().await else {
                    unreadable += 1;
                    continue;
                };
                let path = entry.path();
                if meta.is_dir() {
                    if folders + pending.len() >= MAX_ARTIFACT_FOLDERS {
                        truncated = true;
                    } else {
                        pending.push_back(path);
                    }
                } else if meta.is_file() {
                    if rows.len() >= MAX_ARTIFACT_ROWS {
                        truncated = true;
                        break 'walk;
                    }
                    if !visible(&path)? {
                        continue;
                    }
                    if let Ok(relative) = path.strip_prefix(&root) {
                        let relative = relative.to_string_lossy().replace('\\', "/");
                        let modified = meta
                            .modified()
                            .ok()
                            .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
                            .map(|age| age.as_millis() as u64);
                        rows.push(json!({"path":relative,"link":format!("refact://artifact/{chat}/{relative}"),"bytes":meta.len(),"modified_at_ms":modified}));
                    }
                }
            }
        }
        rows.sort_by(|a, b| a["path"].as_str().cmp(&b["path"].as_str()));
        let count = rows.len();
        Ok(EngineOutput::new(
            json!({"chat_id":chat,"artifacts":rows,"truncated":truncated,"unreadable":unreadable}),
            format!(
                "{count} artifacts{}{}",
                if truncated { " (more not listed)" } else { "" },
                if unreadable > 0 {
                    format!("; {unreadable} entries could not be read")
                } else {
                    String::new()
                }
            ),
        ))
    })
}

const MAX_ARTIFACT_READ: u64 = 1024 * 1024;
const MAX_ARTIFACT_IMPORT: u64 = 32 * 1024 * 1024;
const MAX_ARTIFACT_ROWS: usize = 500;
const MAX_ARTIFACT_FOLDERS: usize = 1000;
const MAX_ARTIFACT_FOLDER_ENTRIES: usize = 5000;

/// Keeps the first `cap` items in name order while they are read, so a folder of any size holds
/// at most `cap` entries in memory and a truncated listing does not depend on the order the file
/// system returns entries in.
pub(super) struct FirstByName<K, T> {
    cap: usize,
    kept: std::collections::BinaryHeap<ByName<K, T>>,
    cut: bool,
}

struct ByName<K, T>(K, T);

impl<K: Ord, T> PartialEq for ByName<K, T> {
    fn eq(&self, other: &Self) -> bool {
        self.0 == other.0
    }
}

impl<K: Ord, T> Eq for ByName<K, T> {}

impl<K: Ord, T> PartialOrd for ByName<K, T> {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl<K: Ord, T> Ord for ByName<K, T> {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.0.cmp(&other.0)
    }
}

impl<K: Ord, T> FirstByName<K, T> {
    pub(super) fn new(cap: usize) -> Self {
        Self {
            cap,
            kept: std::collections::BinaryHeap::new(),
            cut: false,
        }
    }

    pub(super) fn push(&mut self, name: K, item: T) {
        self.kept.push(ByName(name, item));
        if self.kept.len() > self.cap {
            self.kept.pop();
            self.cut = true;
        }
    }

    /// The kept items in name order, and whether any were left out.
    pub(super) fn finish(self) -> (Vec<T>, bool) {
        let kept = self
            .kept
            .into_sorted_vec()
            .into_iter()
            .map(|ByName(_, item)| item)
            .collect();
        (kept, self.cut)
    }
}

fn read_artifact<'a>(
    ctx: &'a EngineCtx,
    args: &'a Value,
) -> BoxFuture<'a, Result<EngineOutput, EngineError>> {
    Box::pin(async move {
        use sha2::Digest;
        let (chat, path, full) =
            readable_artifact(ctx, args["link"].as_str().unwrap_or_default()).await?;
        let meta = tokio::fs::metadata(&full)
            .await
            .map_err(|_| EngineError::Failed("that artifact does not exist".into()))?;
        if meta.len() > MAX_ARTIFACT_READ {
            return Err(EngineError::Failed(format!(
                "that artifact is {} bytes; at most {MAX_ARTIFACT_READ} can be read",
                meta.len()
            )));
        }
        let bytes = tokio::fs::read(&full)
            .await
            .map_err(|error| EngineError::Failed(error.to_string()))?;
        let digest = hex::encode(sha2::Sha256::digest(&bytes));
        let mut data = json!({"chat_id":chat,"path":path,"bytes":bytes.len(),"sha256":digest});
        match String::from_utf8(bytes) {
            Ok(text) => data["text"] = json!(text),
            Err(error) => {
                use base64::Engine;
                data["base64"] =
                    json!(base64::engine::general_purpose::STANDARD.encode(error.into_bytes()));
            }
        }
        Ok(EngineOutput::new(
            data,
            format!("read {path} of chat {chat}"),
        ))
    })
}

fn import_artifact_preview<'a>(
    ctx: &'a EngineCtx,
    args: &'a Value,
) -> BoxFuture<'a, Result<Preview, EngineError>> {
    Box::pin(async move {
        let link = args["link"].as_str().unwrap_or_default();
        let (chat, path, _) = readable_artifact(ctx, link).await?;
        let to = args
            .get("to")
            .and_then(Value::as_str)
            .unwrap_or(&path)
            .to_string();
        Ok(Preview {
            title: "copy another chat's artifact here".into(),
            items: vec![super::mask::item(
                "artifact",
                Some(json!(link)),
                Some(json!(format!("refact://artifact/{}/{to}", ctx.chat_id))),
            )],
            scope: Some(format!("chat {chat}")),
            class: EngineClass::Change,
            warning: None,
            plan: Plan::new(json!({"link":link,"to":to}), ()),
        })
    })
}

fn import_artifact<'a>(
    ctx: &'a EngineCtx,
    args: &'a Value,
) -> BoxFuture<'a, Result<EngineOutput, EngineError>> {
    Box::pin(async move {
        use sha2::Digest;
        let link = args["link"].as_str().unwrap_or_default().to_string();
        let (_, path, full) = readable_artifact(ctx, &link).await?;
        let to = args
            .get("to")
            .and_then(Value::as_str)
            .unwrap_or(&path)
            .to_string();
        ctx.take_plan::<()>("chats.import_artifact", &json!({"link":link,"to":to}))?;
        let (_, to_path) = artifact_link(&format!("refact://artifact/{}/{to}", ctx.chat_id))?;
        let size = tokio::fs::metadata(&full)
            .await
            .map_err(|_| EngineError::Failed("that artifact does not exist".into()))?
            .len();
        if size > MAX_ARTIFACT_IMPORT {
            return Err(EngineError::Failed(format!(
                "that artifact is {size} bytes; at most {MAX_ARTIFACT_IMPORT} can be imported"
            )));
        }
        let bytes = tokio::fs::read(&full)
            .await
            .map_err(|_| EngineError::Failed("that artifact does not exist".into()))?;
        let root = artifact_root(ctx, &ctx.chat_id.clone()).await?;
        let destination = root.join(&to_path);
        // Nothing is created outside this chat's artifacts: the deepest folder that already
        // exists must resolve inside them before any missing folder is made.
        let canonical_root = tokio::fs::canonicalize(&root)
            .await
            .map_err(|error| EngineError::Failed(error.to_string()))?;
        let mut existing = destination.parent().map(std::path::Path::to_path_buf);
        while let Some(dir) = existing.clone() {
            if tokio::fs::metadata(&dir).await.is_ok() {
                break;
            }
            existing = dir.parent().map(std::path::Path::to_path_buf);
        }
        if let Some(dir) = existing {
            let resolved = tokio::fs::canonicalize(&dir)
                .await
                .map_err(|error| EngineError::Failed(error.to_string()))?;
            if !resolved.starts_with(&canonical_root) {
                return Err(EngineError::Permission(
                    "the destination is outside this chat's artifacts".into(),
                ));
            }
        }
        if let Some(parent) = destination.parent() {
            tokio::fs::create_dir_all(parent)
                .await
                .map_err(|error| EngineError::Failed(error.to_string()))?;
        }
        crate::python_tool::workspace::artifact_path_checked(&root, &destination)
            .await
            .map_err(EngineError::Permission)?;
        tokio::fs::write(&destination, &bytes)
            .await
            .map_err(|error| EngineError::Failed(error.to_string()))?;
        let digest = hex::encode(sha2::Sha256::digest(&bytes));
        let new_link = format!("refact://artifact/{}/{to_path}", ctx.chat_id);
        Ok(EngineOutput::new(
            json!({"link":new_link,"sha256":digest,"bytes":bytes.len()}),
            format!("copied {link} to {new_link}"),
        ))
    })
}

const FORK_WAIT: std::time::Duration = std::time::Duration::from_secs(10);

/// The error of a refused `Ack` for `request_id` in a serialized chat event.
fn rejected_ack(event: &str, request_id: &str) -> Option<String> {
    let event: Value = serde_json::from_str(event).ok()?;
    (event["type"] == "ack"
        && event["client_request_id"] == request_id
        && event["accepted"] == false)
        .then(|| {
            event["result"]["error"]
                .as_str()
                .unwrap_or("the chat refused the command")
                .to_string()
        })
}

/// Removes a chat this call created and that stayed empty.
async fn discard_new_chat(ctx: &EngineCtx, new_id: &str, target: &SessionArc) {
    let removed = {
        let mut sessions = ctx.app.chat.sessions.write().await;
        match sessions.get(new_id) {
            Some(current) if Arc::ptr_eq(current, target) => sessions.remove(new_id),
            _ => None,
        }
    };
    if let Some(session) = removed {
        let mut s = session.lock().await;
        s.close_event_channel();
        s.queue_notify.notify_waiters();
    }
    if crate::chat::trajectories::find_trajectory_path(ctx.app.gcx.clone(), new_id)
        .await
        .is_some()
    {
        if let Err(e) = crate::chat::trajectories::delete_trajectory(&ctx.app, new_id).await {
            tracing::warn!(
                "engine chats.fork: the empty chat {new_id} was not deleted: {}",
                e.message
            );
        }
    }
}

/// Messages of the source up to and including `message_id`, or an error naming the source.
fn fork_source(
    id: &str,
    messages: &[crate::call_validation::ChatMessage],
    message_id: &str,
) -> Result<Vec<crate::call_validation::ChatMessage>, EngineError> {
    let end = messages
        .iter()
        .position(|m| m.message_id == message_id)
        .ok_or_else(|| {
            EngineError::Type(format!(
                "message {message_id} is not in chat {id}; see chats.read"
            ))
        })?;
    Ok(messages[..=end].to_vec())
}

/// What a fork or a compaction of another chat pins: its history and, while it is loaded, its
/// version.
fn history_state(view: &TargetView) -> Value {
    json!({"digest":view.digest(),"version":view.version})
}

fn fork_preview<'a>(
    ctx: &'a EngineCtx,
    args: &'a Value,
) -> BoxFuture<'a, Result<Preview, EngineError>> {
    Box::pin(async move {
        let id = chat_id_arg(args);
        let message_id = args["up_to_message_id"].as_str().unwrap_or_default();
        let view = target_view(ctx, &id).await?;
        let messages = fork_source(&id, &view.messages, message_id)?;
        Ok(Preview {
            title: "fork another chat".into(),
            items: vec![
                super::mask::item(
                    "source",
                    None,
                    Some(json!(super::mask::scrub_text(&view.thread.title))),
                ),
                super::mask::item(
                    "copied messages",
                    None,
                    Some(json!(messages
                        .iter()
                        .filter(|m| crate::chat::queue::is_allowed_for_branch(m))
                        .count())),
                ),
            ],
            scope: Some("new chat".into()),
            class: EngineClass::Change,
            warning: None,
            plan: Plan::new(
                json!({"source":history_state(&view),"message":message_id}),
                (),
            ),
        })
    })
}

fn fork<'a>(
    ctx: &'a EngineCtx,
    args: &'a Value,
) -> BoxFuture<'a, Result<EngineOutput, EngineError>> {
    Box::pin(async move {
        let id = chat_id_arg(args);
        let message_id = args["up_to_message_id"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        let view = target_view(ctx, &id).await?;
        ctx.take_plan::<()>(
            "chats.fork",
            &json!({"source":history_state(&view),"message":message_id}),
        )?;
        let source = other_chat(ctx, &id, false).await?;
        {
            let s = source.lock().await;
            if history_gates::history_pin(&id, None, &s.messages) != view.digest() {
                return Err(EngineError::Failed(format!(
                    "chats.fork: chat {id} changed since the preview; nothing was forked, call it again to see a fresh preview"
                )));
            }
            fork_source(&id, &s.messages, &message_id)?;
        }
        let new_id = uuid::Uuid::new_v4().to_string();
        let target = crate::chat::get_or_create_session_with_trajectory(
            ctx.app.clone(),
            &ctx.app.chat.sessions,
            &new_id,
        )
        .await
        .map_err(|e| EngineError::Failed(format!("the new chat could not be created: {e:?}")))?;
        let mut events = target.lock().await.subscribe();
        let branch_request = queue_command(
            ctx,
            &target,
            refact_chat_api::ChatCommand::BranchFromChat {
                member_owner: None,
                source_chat_id: id.clone(),
                up_to_message_id: message_id,
            },
        )
        .await;
        let branch_request = match branch_request {
            Ok(request_id) => request_id,
            Err(error) => {
                discard_new_chat(ctx, &new_id, &target).await;
                return Err(error);
            }
        };
        let outcome = tokio::time::timeout(FORK_WAIT, async {
            loop {
                {
                    let s = target.lock().await;
                    if s.thread.parent_id.as_deref() == Some(id.as_str()) && !s.messages.is_empty()
                    {
                        return Ok(s.messages.len());
                    }
                }
                match tokio::time::timeout(std::time::Duration::from_millis(50), events.recv())
                    .await
                {
                    Ok(Ok(event)) => {
                        if let Some(reason) = rejected_ack(&event, &branch_request) {
                            return Err(reason);
                        }
                    }
                    Ok(Err(tokio::sync::broadcast::error::RecvError::Lagged(_))) | Err(_) => {}
                    Ok(Err(tokio::sync::broadcast::error::RecvError::Closed)) => {
                        return Err("the new chat was closed".to_string());
                    }
                }
            }
        })
        .await;
        let copied = match outcome {
            Ok(Ok(copied)) => copied,
            Ok(Err(reason)) => {
                discard_new_chat(ctx, &new_id, &target).await;
                return Err(EngineError::Failed(format!(
                    "the fork of {id} was refused: {reason}; nothing was created"
                )));
            }
            Err(_) => {
                return Err(EngineError::Failed(format!(
                    "the fork of {id} did not finish within {} s; chat {new_id} was created and may still receive the copy, check it with chats.read",
                    FORK_WAIT.as_secs()
                )))
            }
        };
        if let Some(title) = args.get("title").and_then(Value::as_str) {
            queue_command(
                ctx,
                &target,
                refact_chat_api::ChatCommand::SetParams {
                    patch: json!({"title":title,"is_title_generated":false}),
                },
            )
            .await?;
        }
        Ok(EngineOutput::new(
            json!({"new_chat_id":new_id,"source_chat_id":id,"messages_copied":copied}),
            format!("forked {id} into {new_id} ({copied} messages)"),
        ))
    })
}

async fn compaction_preview(
    ctx: &EngineCtx,
    session: &SessionArc,
    model: Option<&str>,
) -> crate::chat::context_rebuild::ManualCompressionPreview {
    let (state, active, messages, live_ids, thread, version) = {
        let s = session.lock().await;
        (
            if crate::chat::context_rebuild::explicit_context_ready(&s) {
                s.runtime.state
            } else {
                refact_chat_api::SessionState::Generating
            },
            crate::chat::context_rebuild::compression_attempt_active(&s)
                || s.pending_mode_handoff.is_some()
                || s.pending_context_rebuild.is_some(),
            s.messages.clone(),
            crate::chat::context_rebuild::rebuild_live_tool_call_ids(&s),
            s.thread.clone(),
            s.trajectory_version,
        )
    };
    let mut preview = crate::chat::context_rebuild::preview_manual_context_rebuild(
        ctx.app.gcx.clone(),
        state,
        active,
        &messages,
        &live_ids,
        &thread,
        model,
    )
    .await;
    if preview.eligible {
        preview.trajectory_version = Some(version);
    }
    preview
}

/// The compaction preview of a saved chat that is not loaded, read from its file without opening it.
async fn persisted_compaction_preview(
    ctx: &EngineCtx,
    id: &str,
    model: Option<&str>,
) -> Result<crate::chat::context_rebuild::ManualCompressionPreview, EngineError> {
    if id == ctx.chat_id {
        return Err(EngineError::Type(
            "this is this chat; use chat.* for this chat".into(),
        ));
    }
    if child_scope(ctx).await.0 {
        return Err(EngineError::Permission(
            "chats.* changes run only in a root chat".into(),
        ));
    }
    crate::chat::trajectories::validate_trajectory_id(id)
        .map_err(|e| EngineError::Type(format!("invalid chat_id: {}", e.message)))?;
    if ctx
        .app
        .agents
        .find_agent_id_by_child_chat_id(id)
        .await
        .is_some()
    {
        return Err(EngineError::Permission(format!(
            "chat {id} is a background agent's chat; use the agents area"
        )));
    }
    let loaded = crate::chat::trajectories::load_trajectory_for_chat(ctx.app.gcx.clone(), id)
        .await
        .ok_or_else(|| EngineError::Type(format!("chat {id} does not exist")))?;
    if crate::buddy::companion::is_companion(&loaded.thread) {
        return Err(EngineError::Permission(format!(
            "chat {id} is a companion conversation"
        )));
    }
    Ok(
        crate::chat::context_rebuild::preview_manual_context_rebuild(
            ctx.app.gcx.clone(),
            refact_chat_api::SessionState::Idle,
            false,
            &loaded.messages,
            &std::collections::HashSet::new(),
            &loaded.thread,
            model,
        )
        .await,
    )
}

fn compact_check<'a>(
    ctx: &'a EngineCtx,
    args: &'a Value,
) -> BoxFuture<'a, Result<EngineOutput, EngineError>> {
    Box::pin(async move {
        let id = chat_id_arg(args);
        let model = args.get("model").and_then(Value::as_str);
        let loaded = ctx.app.chat.sessions.read().await.get(&id).cloned();
        let preview = match loaded {
            Some(_) => {
                let session = other_chat(ctx, &id, false).await?;
                compaction_preview(ctx, &session, model).await
            }
            None => persisted_compaction_preview(ctx, &id, model).await?,
        };
        let text = format!(
            "{} messages, about {} tokens; eligible: {}",
            preview.source_messages, preview.approximate_source_tokens, preview.eligible
        );
        Ok(EngineOutput::new(to_value(&preview)?, text))
    })
}

fn compact_preview<'a>(
    ctx: &'a EngineCtx,
    args: &'a Value,
) -> BoxFuture<'a, Result<Preview, EngineError>> {
    Box::pin(async move {
        let id = chat_id_arg(args);
        let view = target_view(ctx, &id).await?;
        if !view.idle.turn_finished {
            return Err(EngineError::Permission(format!(
                "chat {id} is busy ({}); try again when it is idle",
                view.idle.state
            )));
        }
        let model = args.get("model").and_then(Value::as_str);
        let session = ctx.app.chat.sessions.read().await.get(&id).cloned();
        let preview = match session {
            Some(session) if view.loaded => compaction_preview(ctx, &session, model).await,
            _ => {
                crate::chat::context_rebuild::preview_manual_context_rebuild(
                    ctx.app.gcx.clone(),
                    refact_chat_api::SessionState::Idle,
                    false,
                    &view.messages,
                    &std::collections::HashSet::new(),
                    &view.thread,
                    model,
                )
                .await
            }
        };
        if !preview.eligible {
            return Err(EngineError::Failed(format!(
                "chat {id} cannot be compressed now: {}",
                preview
                    .reason
                    .clone()
                    .unwrap_or_else(|| "not eligible".into())
            )));
        }
        let resolved = preview.resolved_model.clone().unwrap_or_default();
        Ok(Preview {
            title: "compress another chat's history".into(),
            items: vec![
                super::mask::item(
                    "messages",
                    Some(json!(preview.source_messages)),
                    Some(json!("one summary plus the recent messages")),
                ),
                super::mask::item(
                    "tokens",
                    Some(json!(preview.approximate_source_tokens)),
                    Some(json!("fewer")),
                ),
                super::mask::item(
                    "cost",
                    None,
                    Some(json!(format!("one model call on {resolved}"))),
                ),
            ],
            scope: Some(format!("chat {id}")),
            class: EngineClass::Change,
            warning: None,
            plan: Plan::new(history_state(&view), ()),
        })
    })
}

fn compact<'a>(
    ctx: &'a EngineCtx,
    args: &'a Value,
) -> BoxFuture<'a, Result<EngineOutput, EngineError>> {
    Box::pin(async move {
        let id = chat_id_arg(args);
        let view = target_view(ctx, &id).await?;
        ctx.take_plan::<()>("chats.compact", &history_state(&view))?;
        let session = other_chat(ctx, &id, true).await?;
        let model = args.get("model").and_then(Value::as_str);
        let version = {
            let s = session.lock().await;
            if history_gates::history_pin(&id, None, &s.messages) != view.digest() {
                return Err(EngineError::Failed(format!(
                    "chats.compact: chat {id} changed since the preview; nothing was compressed, call it again to see a fresh preview"
                )));
            }
            s.trajectory_version
        };
        let result = crate::chat::context_rebuild::apply_manual_context_rebuild(
            ctx.app.gcx.clone(),
            &session,
            model,
            Some(version),
        )
        .await;
        if !result.applied {
            return Err(EngineError::Failed(format!(
                "chat {id} was not compressed: {}",
                result
                    .reason
                    .clone()
                    .unwrap_or_else(|| "not applied".into())
            )));
        }
        let text = format!(
            "{} -> {} messages, {} -> {} tokens",
            result.before_message_count,
            result.after_message_count,
            result.before_approx_tokens,
            result.after_approx_tokens
        );
        Ok(EngineOutput::new(to_value(&result)?, text))
    })
}

// ---------------------------------------------------------------------------
// Risky and destructive changes of another chat.

use super::chat::{
    auto_approve_schema, plan_flags, queue_built, ParamsPlan, APPROVAL_ARGS, ENGINE_UNAFFECTED,
};

const MAX_SHOWN_CHARS: usize = 300;

fn risky_functions() -> Vec<EngineFn> {
    vec![
        EngineFn {
            name: "chats.set_auto_approve",
            summary: "The approval-flag part of chats.set_params: turn automatic approvals of another chat on or off (editing tools, dangerous commands, all confirmations); a busy chat takes the change at its next safe boundary. Risky when a flag is turned on; for a chat outside this chat's tree the card names that chat, its tree, project and worktree. These flags never affect engine functions.",
            class: EngineClass::Change,
            input: || auto_approve_schema(true),
            output: || Some(json!({"type":"object","required":["chat_id","request_id","changed","opened"],"properties":{"chat_id":{"type":"string"},"request_id":{"type":"string"},"changed":{"type":"object"},"opened":{"type":"boolean","description":"True when this call opened the chat to change it."}}})),
            handler: set_auto_approve,
            preview: Some(set_auto_approve_preview),
            timeout: None,
        },
        EngineFn {
            name: "chats.retry_from",
            summary: "Cut another idle chat's history at a user message (index from chats.read) and send a new user message from there, which starts a turn that cannot raise engine change cards. The card shows where it cuts (not that message's text) and that chat's mode, model, approval flags and goal. User messages only: for other roles use chats.patch. Chats of this project; refused for busy chats and for agent, runner, supervised, task, buddy and companion chats; a saved chat is opened only after approval.",
            class: EngineClass::Destructive,
            input: || json!({"type":"object","additionalProperties":false,"required":["chat_id","index","text"],"properties":{"chat_id":{"type":"string","minLength":1},"index":{"type":"integer","minimum":0},"text":{"type":"string","minLength":1,"maxLength":20000}}}),
            output: || Some(json!({"type":"object","required":["chat_id","request_id","messages_removed","opened"],"properties":{"chat_id":{"type":"string"},"request_id":{"type":"string"},"messages_removed":{"type":"integer"},"opened":{"type":"boolean","description":"True when this call opened the chat to change it."}}})),
            handler: retry_from,
            preview: Some(retry_from_preview),
            timeout: None,
        },
        EngineFn {
            name: "chats.edit_message",
            summary: "Replace the text of one user message in another idle chat (message_id from chats.read), optionally regenerating from it. Carries this run's privacy records and passes the egress check for that chat's model first. User messages only: for other roles use chats.patch. Chats of this project; refused for busy chats and for agent, runner, supervised, task, buddy and companion chats; a saved chat is opened only after approval.",
            class: EngineClass::Destructive,
            input: || json!({"type":"object","additionalProperties":false,"required":["chat_id","message_id","text"],"properties":{"chat_id":{"type":"string","minLength":1},"message_id":{"type":"string","minLength":1},"text":{"type":"string","minLength":1,"maxLength":20000},"regenerate":{"type":"boolean","description":"Delete the later messages and generate a new answer; false by default."}}}),
            output: || Some(json!({"type":"object","required":["chat_id","request_id","messages_removed","opened"],"properties":{"chat_id":{"type":"string"},"request_id":{"type":"string"},"messages_removed":{"type":"integer"},"opened":{"type":"boolean","description":"True when this call opened the chat to change it."}}})),
            handler: edit_message,
            preview: Some(edit_message_preview),
            timeout: None,
        },
        EngineFn {
            name: "chats.remove_message",
            summary: "Delete one user message from another idle chat (message_id from chats.read), optionally regenerating from there. User messages only: for other roles use chats.patch. Chats of this project; refused for busy chats and for agent, runner, supervised, task, buddy and companion chats; a saved chat is opened only after approval.",
            class: EngineClass::Destructive,
            input: || json!({"type":"object","additionalProperties":false,"required":["chat_id","message_id"],"properties":{"chat_id":{"type":"string","minLength":1},"message_id":{"type":"string","minLength":1},"regenerate":{"type":"boolean","description":"Also delete the later messages and generate a new answer; false by default."}}}),
            output: || Some(json!({"type":"object","required":["chat_id","request_id","messages_removed","opened"],"properties":{"chat_id":{"type":"string"},"request_id":{"type":"string"},"messages_removed":{"type":"integer"},"opened":{"type":"boolean","description":"True when this call opened the chat to change it."}}})),
            handler: remove_message,
            preview: Some(remove_message_preview),
            timeout: None,
        },
        EngineFn {
            name: "chats.delete",
            summary: "Delete another chat of this project and its Python workspace; with cascade=True also every chat below it, children first (at most 50). A loaded chat must be idle and not open in a viewer (close it first); it is closed in the engine, then deleted. Each chat is checked again just before it is deleted, and nothing opens it until it is gone; the call stops at the first one that changed or no longer passes, and its result is then ok false with every chat listed as deleted or kept with the reason. Refused for this chat and its ancestors, chats with children without cascade, and agent, runner, supervised, task, buddy, companion and worktree chats and chats saved twice.",
            class: EngineClass::Destructive,
            input: || json!({"type":"object","additionalProperties":false,"required":["chat_id"],"properties":{"chat_id":{"type":"string","minLength":1},"cascade":{"type":"boolean","description":"Also delete every chat below it, children first."}}}),
            output: || Some(json!({"type":"object","required":["chat_id","deleted"],"properties":{"chat_id":{"type":"string"},"deleted":{"type":"boolean"},"chats":{"type":"array","description":"With cascade: the deleted chats, children first. When the delete stopped (ok false): every chat as {id, deleted, reason, workspace_deleted}."},"remaining_copy":{"type":"boolean"}}})),
            handler: delete,
            preview: Some(delete_preview),
            timeout: Some(std::time::Duration::from_secs(60)),
        },
    ]
}

fn shown_text(text: &str) -> String {
    let mut shown: String = text.chars().take(MAX_SHOWN_CHARS).collect();
    if text.chars().count() > MAX_SHOWN_CHARS {
        shown.push('…');
    }
    shown
}

fn this_root(ctx_root: &str, chat_id: &str, thread: &crate::chat::types::ThreadParams) -> bool {
    thread.root_chat_id.as_deref().unwrap_or(chat_id) == ctx_root || chat_id == ctx_root
}

fn set_auto_approve_preview<'a>(
    ctx: &'a EngineCtx,
    args: &'a Value,
) -> BoxFuture<'a, Result<Preview, EngineError>> {
    Box::pin(async move {
        if !flags_given(args) {
            return Err(EngineError::Type(
                "no flags given; give at least one of editing_tools, dangerous_commands, all_confirmations".into(),
            ));
        }
        other_params_preview(ctx, args, "change automatic approvals in another chat").await
    })
}

fn set_auto_approve<'a>(
    ctx: &'a EngineCtx,
    args: &'a Value,
) -> BoxFuture<'a, Result<EngineOutput, EngineError>> {
    Box::pin(other_params_apply(ctx, args, "chats.set_auto_approve"))
}

enum MessageRef<'a> {
    Index(usize),
    Edit(&'a str),
    Remove(&'a str),
}

/// The approved cut uses the original position, the preview uses the visible snapshot.
fn find_user_message(
    chat_id: &str,
    messages: &[crate::call_validation::ChatMessage],
    at: &MessageRef,
) -> Result<(usize, usize), EngineError> {
    let (index, latest) = match at {
        MessageRef::Index(index) => {
            if *index >= messages.len() {
                return Err(EngineError::Type(format!(
                    "index {index} is out of range: chat {chat_id} has {} messages; see chats.read",
                    messages.len()
                )));
            }
            (*index, *index)
        }
        MessageRef::Edit(id) | MessageRef::Remove(id) => {
            use refact_core::active_context::{active_context_mutable_start, mutable_message_indices};
            let start = active_context_mutable_start(messages).map_err(|e| {
                EngineError::Failed(format!("the chat's history cannot be edited now: {e:?}"))
            })?;
            let Some((first, last)) = mutable_message_indices(messages, start, id) else {
                if !messages.iter().any(|m| m.message_id == *id) {
                    return Err(EngineError::Type(format!(
                        "message {id} is not in chat {chat_id}; see chats.read"
                    )));
                }
                return Err(EngineError::Permission(format!("message {id} of chat {chat_id} is inside compressed history or has conflicting roles")));
            };
            if matches!(at, MessageRef::Remove(_)) && first != last {
                return Err(EngineError::Permission(format!(
                    "removing a snapshot of message {id} could restore an earlier version"
                )));
            }
            (first, last)
        }
    };
    let role = &messages[index].role;
    if role != "user" {
        return Err(EngineError::Permission(format!(
            "message {index} of chat {chat_id} is a {role} message; only user messages can be changed"
        )));
    }
    Ok((index, latest))
}

/// The detached view of another idle chat and the user message a short history form changes; a
/// saved chat is not opened (A1).
async fn message_view(
    ctx: &EngineCtx,
    args: &Value,
    at: &MessageRef<'_>,
) -> Result<(TargetView, (usize, usize)), EngineError> {
    let id = chat_id_arg(args);
    let view = target_view(ctx, &id).await?;
    require_idle(&id, &view.idle)?;
    let index = find_user_message(&id, &view.messages, at)?;
    Ok((view, index))
}

fn validate_text(args: &Value) -> Result<String, EngineError> {
    let text = args["text"].as_str().unwrap_or_default().to_string();
    crate::chat::content::validate_content_with_attachments(&json!(text), &[])
        .map_err(EngineError::Type)?;
    Ok(text)
}

#[derive(Clone)]
struct HistoryPlan {
    command: refact_chat_api::ChatCommand,
    removed: usize,
    cut: Cut,
}

/// Which messages a short history form removes, from the message it changes.
#[derive(Clone, Copy)]
enum Cut {
    FromIt,
    KeepLatest(usize),
    It,
    Nothing,
}

fn cut_positions(cut: Cut, index: usize, len: usize) -> Vec<usize> {
    match cut {
        Cut::FromIt => (index..len).collect(),
        Cut::KeepLatest(latest) => (index..len).filter(|&i| i != latest).collect(),
        Cut::It => vec![index],
        Cut::Nothing => Vec::new(),
    }
}

/// V16 for the short forms, through the code of chats.patch: the card rows of what the cut
/// discards besides its text (recorded usage and cost), refused when its
/// delivery ids would not all fit in that chat's duplicate filter.
fn cut_rows(
    messages: &[crate::call_validation::ChatMessage],
    positions: &[usize],
) -> Result<Vec<refact_chat_api::PythonEngineItem>, EngineError> {
    delivery_count_refusal(
        refact_chat_history::history_patch::removed_delivery_ids(messages, positions).len(),
    )?;
    Ok(
        refact_chat_history::history_patch::removal_rows(messages, positions)
            .into_iter()
            .map(|row| super::mask::named_item(&row.label, row.old, row.new))
            .collect(),
    )
}

/// Queues the planned history command: the plan is taken against a fresh view before the chat is
/// opened, and the chat is checked again under the lock that queues the command.
async fn apply_history_plan(
    ctx: &EngineCtx,
    function: &str,
    args: &Value,
    at: MessageRef<'_>,
) -> Result<EngineOutput, EngineError> {
    let (view, _) = message_view(ctx, args, &at).await?;
    let approved = Approved::of(ctx, &view).await;
    let plan: HistoryPlan = ctx.take_plan(function, &pin_state(&view, &approved))?;
    let revision = crate::chat::history_revisions::record(
        view.file.as_deref(),
        &view.id,
        function,
        &view.thread.title,
        &view.messages,
    )
    .await
    .map_err(|error| EngineError::Failed(format!("{function}: {error}; nothing was changed")))?;
    let (session, opened) = live_target(ctx, &view).await?;
    let (id, title) = (view.id.clone(), view.thread.title.clone());
    let command = plan.command.clone();
    let request_id = queue_built(ctx, &session, move |s| {
        live_recheck(ctx, &view, s, opened, 1, &approved)?;
        let (index, _) = find_user_message(&view.id, &s.messages, &at)?;
        let positions = cut_positions(plan.cut, index, s.messages.len());
        let dropped =
            refact_chat_history::history_patch::removed_delivery_ids(&s.messages, &positions);
        delivery_count_refusal(dropped.len())?;
        for id in dropped {
            s.record_dropped_delivery(id, refact_core::chat_types::DeliveryStatus::Delivered);
        }
        Ok(command)
    })
    .await?;
    Ok(EngineOutput::new(
        json!({"chat_id":id,"request_id":request_id,"messages_removed":plan.removed,"opened":opened,"revision":revision}),
        format!(
            "{} queued in {} ({} messages removed){}{}",
            function.trim_start_matches("chats."),
            title,
            plan.removed,
            if opened { "; the chat was opened" } else { "" },
            revision
                .as_ref()
                .map(|id| format!("; the previous history is kept as revision {id}"))
                .unwrap_or_default()
        ),
    ))
}

/// The card of a short history form. One that starts a turn shows what that chat may do (A5); a
/// saved chat with an active goal is said to keep pursuing it once opened (A1).
async fn history_preview(
    ctx: &EngineCtx,
    title: &str,
    view: &TargetView,
    mut items: Vec<refact_chat_api::PythonEngineItem>,
    mut warning: String,
    plan: HistoryPlan,
    starts_turn: bool,
) -> Preview {
    if starts_turn {
        let (turn_items, turn_warning) = turn_card(ctx, view).await;
        items.extend(turn_items);
        if let Some(turn_warning) = turn_warning {
            warning.push(' ');
            warning.push_str(&turn_warning);
        }
    }
    if !view.loaded && view.goal_active {
        warning.push_str(
            " That chat is not open; opening it to apply this lets its active goal continue.",
        );
    }
    Preview {
        title: title.into(),
        items,
        scope: Some(chat_scope(&view.thread.title, &view.id)),
        class: EngineClass::Destructive,
        warning: Some(warning),
        plan: Plan::new(pin_state(view, &Approved::of(ctx, view).await), plan),
    }
}

fn retry_from_preview<'a>(
    ctx: &'a EngineCtx,
    args: &'a Value,
) -> BoxFuture<'a, Result<Preview, EngineError>> {
    Box::pin(async move {
        let text = validate_text(args)?;
        let index = args["index"].as_u64().unwrap_or_default() as usize;
        let (view, (index, _)) = message_view(ctx, args, &MessageRef::Index(index)).await?;
        let removed = view.messages.len() - index;
        let chars = view.messages[index]
            .content
            .content_text_only()
            .chars()
            .count();
        let mut items = vec![
            super::mask::item(
                "cut at message",
                Some(json!(format!("#{index} user, {chars} characters"))),
                None,
            ),
            super::mask::item("messages removed", Some(json!(removed)), Some(json!(0))),
            super::mask::item("new message", None, Some(json!(text))),
        ];
        items.extend(cut_rows(
            &view.messages,
            &cut_positions(Cut::FromIt, index, view.messages.len()),
        )?);
        Ok(history_preview(
            ctx,
            "rewrite another chat from a message",
            &view,
            items,
            "Messages after this point in that chat will be deleted; the current history is kept as a revision (chats.revisions) when that chat has been saved.".into(),
            HistoryPlan {
                command: refact_chat_api::ChatCommand::RetryFromIndex {
                    index,
                    content: json!(text),
                    attachments: Vec::new(),
                    expected_message_id: None,
                    expected_settings_revision: None,
                },
                removed,
                cut: Cut::FromIt,
            },
            true,
        )
        .await)
    })
}

fn retry_from<'a>(
    ctx: &'a EngineCtx,
    args: &'a Value,
) -> BoxFuture<'a, Result<EngineOutput, EngineError>> {
    Box::pin(async move {
        let index = args["index"].as_u64().unwrap_or_default() as usize;
        apply_history_plan(ctx, "chats.retry_from", args, MessageRef::Index(index)).await
    })
}

fn regenerate_arg(args: &Value) -> bool {
    args.get("regenerate").and_then(Value::as_bool) == Some(true)
}

fn edit_message_preview<'a>(
    ctx: &'a EngineCtx,
    args: &'a Value,
) -> BoxFuture<'a, Result<Preview, EngineError>> {
    Box::pin(async move {
        let text = validate_text(args)?;
        let message_id = args["message_id"].as_str().unwrap_or_default();
        let (view, (index, latest)) =
            message_view(ctx, args, &MessageRef::Edit(message_id)).await?;
        let regenerate = regenerate_arg(args) && index + 1 < view.messages.len();
        let old = view.messages[latest].content.content_text_only();
        if old == text && !regenerate {
            return Ok(Preview {
                title: "edit a message in another chat".into(),
                items: Vec::new(),
                scope: Some(chat_scope(&view.thread.title, &view.id)),
                class: EngineClass::Destructive,
                warning: None,
                plan: Plan::nothing(),
            });
        }
        let removed = if regenerate {
            view.messages.len() - index - 1
        } else {
            0
        };
        let mut items = vec![super::mask::item(
            "message",
            Some(json!(shown_text(&old))),
            Some(json!(text)),
        )];
        let mut warning =
            "The original text will be overwritten; the current history is kept as a revision (chats.revisions) when that chat has been saved.".to_string();
        let cut = if regenerate {
            Cut::KeepLatest(latest)
        } else {
            Cut::Nothing
        };
        if regenerate {
            items.push(super::mask::item(
                "messages removed",
                Some(json!(removed)),
                Some(json!(0)),
            ));
            warning.push_str(" Later messages will be deleted.");
        }
        items.extend(cut_rows(
            &view.messages,
            &cut_positions(cut, index, view.messages.len()),
        )?);
        Ok(history_preview(
            ctx,
            "edit a message in another chat",
            &view,
            items,
            warning,
            HistoryPlan {
                command: refact_chat_api::ChatCommand::UpdateMessage {
                    message_id: message_id.to_string(),
                    content: json!(text),
                    attachments: Vec::new(),
                    regenerate,
                },
                removed,
                cut,
            },
            regenerate,
        )
        .await)
    })
}

fn edit_message<'a>(
    ctx: &'a EngineCtx,
    args: &'a Value,
) -> BoxFuture<'a, Result<EngineOutput, EngineError>> {
    Box::pin(async move {
        let message_id = args["message_id"].as_str().unwrap_or_default();
        apply_history_plan(
            ctx,
            "chats.edit_message",
            args,
            MessageRef::Edit(message_id),
        )
        .await
    })
}

fn remove_message_preview<'a>(
    ctx: &'a EngineCtx,
    args: &'a Value,
) -> BoxFuture<'a, Result<Preview, EngineError>> {
    Box::pin(async move {
        let message_id = args["message_id"].as_str().unwrap_or_default();
        let regenerate = regenerate_arg(args);
        let (view, (index, _)) = message_view(ctx, args, &MessageRef::Remove(message_id)).await?;
        let removed = if regenerate {
            view.messages.len() - index
        } else {
            1
        };
        let old = view.messages[index].content.content_text_only();
        let mut items = vec![super::mask::item(
            "message",
            Some(json!(shown_text(&old))),
            None,
        )];
        let mut warning = "The message will be deleted; the current history is kept as a revision (chats.revisions) when that chat has been saved.".to_string();
        let cut = if regenerate { Cut::FromIt } else { Cut::It };
        if regenerate {
            items.push(super::mask::item(
                "messages removed",
                Some(json!(removed)),
                Some(json!(0)),
            ));
            warning.push_str(" Later messages will be deleted too.");
        }
        items.extend(cut_rows(
            &view.messages,
            &cut_positions(cut, index, view.messages.len()),
        )?);
        Ok(history_preview(
            ctx,
            "delete a message from another chat",
            &view,
            items,
            warning,
            HistoryPlan {
                command: refact_chat_api::ChatCommand::RemoveMessage {
                    message_id: message_id.to_string(),
                    regenerate,
                },
                removed,
                cut,
            },
            regenerate,
        )
        .await)
    })
}

fn remove_message<'a>(
    ctx: &'a EngineCtx,
    args: &'a Value,
) -> BoxFuture<'a, Result<EngineOutput, EngineError>> {
    Box::pin(async move {
        let message_id = args["message_id"].as_str().unwrap_or_default();
        apply_history_plan(
            ctx,
            "chats.remove_message",
            args,
            MessageRef::Remove(message_id),
        )
        .await
    })
}

#[derive(Clone)]
struct DeletePlan;

/// One chat of a delete, as its card shows it and as it is pinned until it is deleted.
struct DeleteMember {
    id: String,
    title: String,
    line: String,
    pin: Value,
    disk: crate::chat::trajectories::TrajectoryDiskPin,
}

/// How many holders of a loaded chat's session are not the sessions map, this call and its
/// command processor: a viewer's event stream or a running task (D9).
fn other_holders(session: &SessionArc, processor_running: bool) -> usize {
    Arc::strong_count(session).saturating_sub(2 + usize::from(processor_running))
}

/// Checks one chat of a delete and returns its card line and pin: the target-authority check and
/// this project (A6, A10, through the detached view), the idle gate and no other holder for a
/// loaded chat (K1, D9), and no worktree attached (K4).
async fn delete_member(ctx: &EngineCtx, id: &str) -> Result<DeleteMember, EngineError> {
    let view = target_view(ctx, id).await?;
    if crate::chat::trajectories::trajectory_copy_count(ctx.app.gcx.clone(), id).await > 1 {
        return Err(EngineError::Permission(format!(
            "chat {id} has more than one saved copy; delete it by hand"
        )));
    }
    if view.thread.worktree.is_some() {
        return Err(EngineError::Permission(format!(
            "chat {id} is attached to a worktree; detach it before deleting the chat"
        )));
    }
    if view.loaded {
        require_idle(id, &view.idle)?;
        let session = ctx.app.chat.sessions.read().await.get(id).cloned();
        if let Some(session) = session {
            let running = session
                .lock()
                .await
                .queue_processor_running
                .load(std::sync::atomic::Ordering::SeqCst);
            if other_holders(&session, running) > 0 {
                return Err(EngineError::Permission(format!(
                    "chat {id} is open in a viewer or used by a running task; close it first"
                )));
            }
        }
    }
    let state = if view.loaded {
        "open in the engine".to_string()
    } else {
        format!("updated {}", view.updated_at.clone().unwrap_or_default())
    };
    let title = view.thread.title.chars().take(200).collect::<String>();
    Ok(DeleteMember {
        id: id.to_string(),
        line: format!("{title}, {} messages, {state}", view.messages.len()),
        title,
        pin: json!({"id":id,"digest":view.digest(),"disk":view.disk.fingerprint(),"loaded":view.loaded}),
        disk: view.disk,
    })
}

/// The chats a delete removes, children before their parents (K4): the chat alone, or with
/// `cascade` its whole subtree, every member checked.
async fn delete_members(
    ctx: &EngineCtx,
    root: &str,
    cascade: bool,
) -> Result<Vec<DeleteMember>, EngineError> {
    if root == ctx.chat_id {
        return Err(EngineError::Type(
            "this is this chat; it cannot delete itself".into(),
        ));
    }
    crate::chat::trajectories::validate_trajectory_id(root)
        .map_err(|e| EngineError::Type(format!("invalid chat_id: {}", e.message)))?;
    let links = chat_links(ctx).await?;
    let order = history_gates::cascade_order(root, &links, history_gates::MAX_CASCADE)
        .map_err(EngineError::Permission)?;
    if order.iter().any(|id| *id == ctx.chat_id) {
        return Err(EngineError::Permission(format!(
            "chat {root} is an ancestor of this chat; a chat cannot delete its own tree"
        )));
    }
    if !cascade && order.len() > 1 {
        return Err(EngineError::Permission(format!(
            "chat {root} has child chats; pass cascade=True to delete them with it, or keep them"
        )));
    }
    let mut members = Vec::new();
    for id in &order {
        members.push(delete_member(ctx, id).await?);
    }
    Ok(members)
}

/// The parent link of every known chat: saved chats, and loaded ones with their live parent.
async fn chat_links(ctx: &EngineCtx) -> Result<Vec<(String, Option<String>)>, EngineError> {
    let mut links: Vec<(String, Option<String>)> =
        crate::chat::trajectories::list_all_trajectories_meta(ctx.app.clone(), false)
            .await
            .map_err(|e| EngineError::Failed(format!("the chat list could not be read: {e}")))?
            .into_iter()
            .map(|meta| (meta.id, meta.parent_id))
            .collect();
    let loaded: Vec<(String, SessionArc)> = ctx
        .app
        .chat
        .sessions
        .read()
        .await
        .iter()
        .map(|(id, session)| (id.clone(), session.clone()))
        .collect();
    for (id, session) in loaded {
        let parent = session.lock().await.thread.parent_id.clone();
        let mut known = false;
        for (link, link_parent) in links.iter_mut() {
            if *link == id {
                *link_parent = parent.clone();
                known = true;
            }
        }
        if !known {
            links.push((id, parent));
        }
    }
    Ok(links)
}

fn delete_state(members: &[DeleteMember]) -> Value {
    json!({ "members": members.iter().map(|member| member.pin.clone()).collect::<Vec<_>>() })
}

fn delete_preview<'a>(
    ctx: &'a EngineCtx,
    args: &'a Value,
) -> BoxFuture<'a, Result<Preview, EngineError>> {
    Box::pin(async move {
        let id = chat_id_arg(args);
        let cascade = args
            .get("cascade")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let members = delete_members(ctx, &id, cascade).await?;
        let title = members
            .last()
            .map(|member| member.title.clone())
            .unwrap_or_default();
        let several = members.len() > 1;
        Ok(Preview {
            title: if several {
                "delete another chat and its child chats".into()
            } else {
                "delete another chat".into()
            },
            items: members
                .iter()
                .map(|member| {
                    super::mask::named_item(
                        &format!("chat {}", member.id),
                        Some(json!(member.line)),
                        Some(json!("deleted")),
                    )
                })
                .collect(),
            scope: Some(chat_scope(&title, &id)),
            class: EngineClass::Destructive,
            warning: Some(if several {
                format!(
                    "These {} chats and their Python workspaces will be deleted and cannot be restored.",
                    members.len()
                )
            } else {
                "This chat and its Python workspace will be deleted and cannot be restored.".into()
            }),
            plan: Plan::new(delete_state(&members), DeletePlan),
        })
    })
}

/// Barrier inside a delete, after a member was checked again under its reservation and before it
/// is closed.
#[cfg(test)]
pub(super) static DELETE_GATE: TestGates = std::sync::Mutex::new(Vec::new());

/// Why one member of a delete was kept: nothing of it was deleted, or its Python workspace was
/// deleted (at least in part) and its file was kept.
enum Kept {
    Whole(String),
    WorkspaceDeleted(String),
}

/// The idle gate a delete closes a loaded chat with: the engine's own, no viewer subscribed to its
/// events, and the C25 one (K1), which is decided before the chat is closed.
fn idle_to_delete(s: &ChatSession) -> bool {
    s.is_idle_to_close()
        && s.event_tx.receiver_count() == 0
        && (s.closed || history_gates::idle_refusal(&s.chat_id, &idle_of_session(s)).is_none())
}

/// Deletes one member right after checking it again (K4): it is reserved from that check to its
/// unlink, so nothing opens it or branches from it meanwhile; it must be unchanged since the
/// preview; a loaded chat is closed through the idle gate only when nothing else holds it; and the
/// unlink is bound to the file that was checked (T2). `Ok(true)` when another saved copy remains.
async fn delete_one(
    ctx: &EngineCtx,
    member: &DeleteMember,
    deleted: &[String],
) -> Result<bool, Kept> {
    let text = |e: EngineError| match e {
        EngineError::Type(m) | EngineError::Permission(m) | EngineError::Failed(m) => {
            Kept::Whole(m)
        }
    };
    let sessions = &ctx.app.chat.sessions;
    let Some(_reservation) = crate::chat::session_runtime::reserve_for_delete(sessions, &member.id)
    else {
        return Err(Kept::Whole("another delete holds it".into()));
    };
    let again = delete_member(ctx, &member.id).await.map_err(text)?;
    if again.pin != member.pin {
        return Err(Kept::Whole("it changed since the preview".into()));
    }
    let links = chat_links(ctx).await.map_err(text)?;
    if links.iter().any(|(child, parent)| {
        parent.as_deref() == Some(member.id.as_str()) && !deleted.contains(child)
    }) {
        return Err(Kept::Whole(
            "a chat was added below it since the preview".into(),
        ));
    }
    #[cfg(test)]
    pass_test_gate(&DELETE_GATE, &member.id).await;
    crate::chat::trajectories::delete_trajectory_at(
        &ctx.app,
        &member.id,
        &again.disk,
        idle_to_delete,
    )
    .await
    .map_err(|(error, workspace_deleted)| {
        if workspace_deleted {
            Kept::WorkspaceDeleted(error.message)
        } else {
            Kept::Whole(error.message)
        }
    })
}

fn delete<'a>(
    ctx: &'a EngineCtx,
    args: &'a Value,
) -> BoxFuture<'a, Result<EngineOutput, EngineError>> {
    Box::pin(async move {
        let id = chat_id_arg(args);
        let cascade = args
            .get("cascade")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let members = delete_members(ctx, &id, cascade).await?;
        ctx.take_plan::<DeletePlan>("chats.delete", &delete_state(&members))?;
        let mut deleted: Vec<String> = Vec::new();
        let mut applied = Vec::new();
        let mut remaining_copy = false;
        for (position, member) in members.iter().enumerate() {
            #[cfg(test)]
            {
                let session = ctx.app.chat.sessions.read().await.get(&member.id).cloned();
                if let Some(session) = session {
                    test_hook(&format!("delete:{}", member.id), &mut *session.lock().await);
                }
            }
            let line = Some(json!(member.line));
            match delete_one(ctx, member, &deleted).await {
                Ok(remains) => {
                    remaining_copy |= remains;
                    deleted.push(member.id.clone());
                    applied.push(super::mask::named_item(
                        &format!("chat {}", member.id),
                        line,
                        Some(json!("deleted")),
                    ));
                }
                Err(kept) => {
                    let (reason, workspace_deleted) = match kept {
                        Kept::Whole(reason) => (reason, false),
                        Kept::WorkspaceDeleted(reason) => (reason, true),
                    };
                    if workspace_deleted {
                        applied.push(super::mask::named_item(
                            &format!("chat {}", member.id),
                            line,
                            Some(json!("its Python workspace deleted, its file kept")),
                        ));
                    }
                    let mut chats: Vec<Value> = deleted
                        .iter()
                        .map(|deleted| json!({"id":deleted,"deleted":true}))
                        .collect();
                    chats.push(json!({"id":member.id,"deleted":false,"reason":reason,"workspace_deleted":workspace_deleted}));
                    chats.extend(members[position + 1..].iter().map(|rest| {
                        json!({"id":rest.id,"deleted":false,"reason":"not reached: the delete stopped before it","workspace_deleted":false})
                    }));
                    let kept: Vec<&str> = members[position..]
                        .iter()
                        .map(|member| member.id.as_str())
                        .collect();
                    let error = format!(
                        "deleted: {}; stopped at chat {}: {reason}; kept: {}",
                        if deleted.is_empty() {
                            "none".to_string()
                        } else {
                            deleted.join(", ")
                        },
                        member.id,
                        kept.join(", ")
                    );
                    let mut output = EngineOutput::new(
                        json!({"chat_id":id,"deleted":false,"chats":chats}),
                        format!(
                            "{} of {} chats deleted; stopped at chat {}",
                            deleted.len(),
                            members.len(),
                            member.id
                        ),
                    );
                    output.stopped = Some(super::Stopped {
                        error,
                        applied,
                    });
                    return Ok(output);
                }
            }
        }
        let mut data = json!({"chat_id":id,"deleted":true});
        if cascade {
            data["chats"] = json!(deleted);
        }
        if remaining_copy {
            data["remaining_copy"] = json!(true);
        }
        let title = members
            .last()
            .map(|member| member.title.clone())
            .unwrap_or_default();
        Ok(EngineOutput::new(
            data,
            format!(
                "chat {title} deleted{}{}",
                if deleted.len() > 1 {
                    format!(" with {} child chats", deleted.len() - 1)
                } else {
                    String::new()
                },
                if remaining_copy {
                    "; another saved copy remains"
                } else {
                    ""
                }
            ),
        ))
    })
}

// ---------------------------------------------------------------------------
// Shared gates of the trajectory functions: who may be targeted (A6), chats of this project only
// (A10), a detached view for previews that never opens a chat (A1), the idle gate (K1) and the
// pins a plan is compared against when the answer comes (K2).

use refact_chat_history::history_gates::{self, IdleFacts, Refusal, TargetFacts};

const VIEW_LOCK_WAIT: std::time::Duration = std::time::Duration::from_secs(2);

fn refusal_error(refusal: Refusal) -> EngineError {
    match refusal {
        Refusal::Type(message) => EngineError::Type(message),
        Refusal::Permission(message) => EngineError::Permission(message),
        Refusal::Failed(message) => EngineError::Failed(message),
    }
}

async fn canonical(path: &std::path::Path) -> Option<std::path::PathBuf> {
    tokio::fs::canonicalize(path)
        .await
        .ok()
        .map(|path| dunce::simplified(&path).to_path_buf())
}

/// Adds each live chat's alias from the registry of the project it belongs to (its
/// `project_root`), as the saved-chat list does; a registry that cannot be read is reported.
async fn with_aliases(rows: &mut [Value]) -> Option<String> {
    let mut by_root: std::collections::BTreeMap<String, Vec<String>> = Default::default();
    for row in rows.iter() {
        if let (Some(id), Some(root)) = (row["id"].as_str(), row["project_root"].as_str()) {
            by_root
                .entry(root.to_owned())
                .or_default()
                .push(id.to_owned());
        }
    }
    let mut errors = Vec::new();
    for (root, ids) in by_root {
        match crate::chat::alias::aliases_for(std::path::Path::new(&root), &ids).await {
            Ok(aliases) => {
                for row in rows.iter_mut() {
                    if let Some(alias) = row["id"].as_str().and_then(|id| aliases.get(id)) {
                        row["alias"] = json!(alias);
                    }
                }
            }
            Err(error) => errors.push(format!("{root}: {error}")),
        }
    }
    (!errors.is_empty()).then(|| errors.join("; "))
}

/// Replaces an alias in `chat_id` by the chat it names in this chat's project. Only the
/// reference changes; every check then runs against the resolved chat ID.
pub(super) async fn resolve_chat_alias(ctx: &EngineCtx, args: &mut Value) {
    let Some(alias) = args
        .get("chat_id")
        .and_then(Value::as_str)
        .filter(|value| crate::chat::alias::looks_like_alias(value))
        .map(str::to_owned)
    else {
        return;
    };
    // A chat whose literal ID is spelled like an alias keeps its own ID.
    if ctx.app.chat.sessions.read().await.get(&alias).is_some()
        || crate::chat::trajectories::trajectory_file_exists(ctx.app.gcx.clone(), &alias).await
    {
        return;
    }
    let Some(root) = this_project(ctx).await else {
        return;
    };
    if let Some(chat_id) = crate::chat::alias::resolve(&root, &alias).await {
        args["chat_id"] = Value::String(chat_id);
    }
}

/// The project of this chat: the source root of its session, else the project of this run.
async fn this_project(ctx: &EngineCtx) -> Option<std::path::PathBuf> {
    let session = ctx
        .app
        .chat
        .sessions
        .read()
        .await
        .get(&ctx.chat_id)
        .cloned();
    if let Some(session) = session {
        let root = crate::coordination::scope::session_source_root(&*session.lock().await);
        if let Some(root) = root {
            return canonical(&root).await;
        }
    }
    canonical(ctx.project_root.as_deref()?).await
}

/// Whether a chat is stored under this chat's project: the project folder holding its file, or
/// for a chat that was never saved the source root of its live session. `None` when either
/// project cannot be told.
async fn same_project(
    ctx: &EngineCtx,
    file: Option<&std::path::Path>,
    session_root: Option<std::path::PathBuf>,
) -> Option<bool> {
    let target = match file {
        Some(file) => crate::coordination::scope::restored_source_root(&ctx.app, file).await?,
        None => canonical(&session_root?).await?,
    };
    Some(this_project(ctx).await? == target)
}

fn owner_facts(
    facts: &mut TargetFacts,
    thread: &crate::chat::types::ThreadParams,
    runner_owned: bool,
    closed: bool,
) {
    facts.background_agent |= matches!(thread.link_type.as_deref(), Some("subagent" | "delegate"));
    facts.runner_owned = runner_owned;
    facts.companion = crate::buddy::companion::is_companion(thread);
    facts.buddy = thread.buddy_meta.is_some() || thread.mode == "buddy";
    facts.task_role = thread.task_meta.as_ref().map(|meta| meta.role.clone());
    facts.closed = closed;
}

fn open_tool_window(messages: &[crate::call_validation::ChatMessage]) -> bool {
    refact_core::active_context::active_context_mutable_start(messages).is_ok_and(|start| {
        refact_chat_history::history_patch::pending_tool_result_window(messages, start)
    })
}

fn recovery_pending(recovery: Option<&refact_core::recovery::RecoveryRecord>) -> bool {
    recovery.is_some_and(|record| {
        matches!(
            record.state,
            refact_core::recovery::RecoveryState::Waiting
                | refact_core::recovery::RecoveryState::Attempting
                | refact_core::recovery::RecoveryState::NeedsAction
        )
    })
}

fn idle_of_session(s: &ChatSession) -> IdleFacts {
    IdleFacts {
        state: s.runtime.state.to_string(),
        turn_finished: s.turn_finished(),
        streaming: !crate::chat::context_rebuild::explicit_context_ready(s),
        paused: s.runtime.paused || !s.runtime.pause_reasons.is_empty(),
        live_tool_calls: !crate::chat::context_rebuild::live_tool_call_ids(s).is_empty(),
        compressing: crate::chat::context_rebuild::compression_attempt_active(s),
        handoff_or_rebuild: s.pending_mode_handoff.is_some() || s.pending_context_rebuild.is_some(),
        browser_decision: s.pending_browser_message.is_some(),
        interrupted: s.runtime.interruption.is_some(),
        planner_paused: s.planner_paused(),
        queued_commands: s.command_queue.len(),
        taken_commands: s.commands_taken,
        native_in_flight: s
            .native_commands_in_flight
            .load(std::sync::atomic::Ordering::SeqCst),
        pending_deliveries: s.pending_deliveries.len() + s.runner_pending_deliveries.len(),
        wake_pending: !s.delivery_wake_sources.is_empty() || s.is_pending_wake_up(),
        review_or_verifier: s.review_readiness_pending.is_some()
            || s.verifier_readiness_pending.is_some()
            || s.review_readiness_resume_nonce.is_some()
            || s.verifier_readiness_resume_nonce.is_some(),
        recovery_pending: recovery_pending(s.runtime.recovery.as_ref()),
        external_reload: s.external_reload_pending.is_some(),
        open_tool_window: open_tool_window(&s.messages),
    }
}

fn idle_of_saved(saved: &crate::chat::trajectories::LoadedTrajectory) -> IdleFacts {
    IdleFacts {
        state: "saved".into(),
        turn_finished: true,
        live_tool_calls: saved
            .pending_questions
            .iter()
            .any(|set| set.status == refact_chat_api::PendingQuestionStatus::Pending),
        browser_decision: saved.pending_browser_decision.is_some(),
        pending_deliveries: saved.pending_deliveries.len(),
        wake_pending: saved.wake_up_at.is_some_and(|at| at > chrono::Utc::now()),
        recovery_pending: recovery_pending(saved.recovery.as_ref()),
        open_tool_window: open_tool_window(&saved.messages),
        ..Default::default()
    }
}

fn require_idle(id: &str, idle: &IdleFacts) -> Result<(), EngineError> {
    match history_gates::idle_refusal(id, idle) {
        Some(reason) => Err(EngineError::Permission(reason)),
        None => Ok(()),
    }
}

/// A detached read-only view of another chat, taken for a preview without opening it.
struct TargetView {
    id: String,
    loaded: bool,
    file: Option<std::path::PathBuf>,
    disk: crate::chat::trajectories::TrajectoryDiskPin,
    thread: crate::chat::types::ThreadParams,
    messages: Vec<crate::call_validation::ChatMessage>,
    goal_active: bool,
    goal: Option<refact_chat_api::GoalSnapshot>,
    goal_stopped_by_abort: bool,
    /// A loaded receiver controlling adopted goal work; it may resume without a working copy.
    adopted: bool,
    recovery: Option<refact_core::recovery::RecoveryRecord>,
    pinned_model: bool,
    updated_at: Option<String>,
    idle: IdleFacts,
    /// When the chat's current turn started, as latched by the engine; a preempt pins it.
    turn: Option<u64>,
    /// The trajectory version of a loaded chat.
    version: Option<u64>,
}

impl TargetView {
    /// The history pin of the view, computed only where a change uses it.
    fn digest(&self) -> String {
        history_gates::history_pin(&self.id, None, &self.messages)
    }
}

/// Whether a chat pursues its goal now, for loaded and saved chats alike: it owns an active goal
/// that is neither paused nor stopped.
pub(super) fn goal_pursued(goal: Option<&refact_chat_api::GoalSnapshot>) -> bool {
    goal.is_some_and(|goal| goal.active && goal.status == refact_chat_api::GoalStatus::Active)
}

/// A saved chat whose file is larger than this is refused before it is parsed.
const MAX_SAVED_FILE_BYTES: u64 = 96 * 1024 * 1024;

async fn saved_file_refusal(ctx: &EngineCtx, id: &str) -> Result<(), EngineError> {
    let size =
        crate::chat::trajectories::largest_trajectory_candidate(ctx.app.gcx.clone(), id).await;
    if size > MAX_SAVED_FILE_BYTES {
        return Err(EngineError::Permission(format!(
            "chat {id}'s saved file is over {} MiB; compact it first",
            MAX_SAVED_FILE_BYTES / (1024 * 1024)
        )));
    }
    Ok(())
}

/// Reads another chat of this project for a change: its live session copied under its lock when
/// it is loaded, its file otherwise; a saved chat is never opened here. Refuses every target the
/// target-authority check refuses; the idle gate is left to the caller.
async fn target_view(ctx: &EngineCtx, id: &str) -> Result<TargetView, EngineError> {
    let caller = TargetFacts {
        this_chat: id == ctx.chat_id,
        caller_is_child: child_scope(ctx).await.0,
        supervised: Some(false),
        same_project: Some(true),
        ..Default::default()
    };
    if let Some(refusal) = history_gates::target_refusal(id, &caller) {
        return Err(refusal_error(refusal));
    }
    crate::chat::trajectories::validate_trajectory_id(id)
        .map_err(|e| EngineError::Type(format!("invalid chat_id: {}", e.message)))?;
    let mut facts = TargetFacts {
        background_agent: ctx
            .app
            .agents
            .find_agent_id_by_child_chat_id(id)
            .await
            .is_some(),
        supervised: crate::buddy::supervision_authority::chat_is_supervised(id).ok(),
        ..Default::default()
    };
    saved_file_refusal(ctx, id).await?;
    let file = crate::chat::trajectories::find_trajectory_path(ctx.app.gcx.clone(), id).await;
    let disk = crate::chat::trajectories::trajectory_disk_pin_at(file.clone()).await;
    let session = ctx.app.chat.sessions.read().await.get(id).cloned();
    let (
        loaded,
        thread,
        messages,
        goal_active,
        goal,
        stopped,
        recovery,
        pinned,
        updated_at,
        idle,
        root,
        turn,
        version,
        adopted,
    ) = match session {
        Some(session) => {
            let s = tokio::time::timeout(VIEW_LOCK_WAIT, session.lock())
                .await
                .map_err(|_| EngineError::Failed(format!("chat {id} is busy; try again")))?;
            owner_facts(&mut facts, &s.thread, s.runner_lease.is_some(), s.closed);
            (
                true,
                s.thread.clone(),
                s.messages.clone(),
                goal_pursued(s.goal.as_ref()),
                s.goal.clone(),
                s.goal_stopped_by_abort,
                s.runtime.recovery.clone(),
                s.active_command.model_override.is_some(),
                None,
                idle_of_session(&s),
                crate::coordination::scope::session_source_root(&s),
                s.current_run(),
                Some(s.trajectory_version),
                s.controls_adopted_work(),
            )
        }
        None => {
            if file.is_none() {
                return Err(EngineError::Type(format!("chat {id} does not exist")));
            }
            let mut saved =
                crate::chat::trajectories::load_trajectory_for_chat(ctx.app.gcx.clone(), id)
                    .await
                    .ok_or_else(|| EngineError::Failed(format!("chat {id} could not be read")))?;
            crate::chat::trajectories::apply_mode_defaults_to_thread(
                ctx.app.gcx.clone(),
                &mut saved.thread,
                saved.auto_approve_editing_tools_present,
                saved.auto_approve_dangerous_commands_present,
            )
            .await;
            owner_facts(&mut facts, &saved.thread, false, false);
            let idle = idle_of_saved(&saved);
            let goal_active = goal_pursued(saved.goal.as_ref());
            (
                false,
                saved.thread,
                saved.messages,
                goal_active,
                saved.goal,
                false,
                saved.recovery,
                false,
                Some(saved.updated_at),
                idle,
                None,
                None,
                None,
                false,
            )
        }
    };
    facts.same_project = same_project(ctx, file.as_deref(), root).await;
    if let Some(refusal) = history_gates::target_refusal(id, &facts) {
        return Err(refusal_error(refusal));
    }
    Ok(TargetView {
        id: id.to_string(),
        loaded,
        file,
        disk,
        thread,
        messages,
        goal_active,
        goal,
        goal_stopped_by_abort: stopped,
        adopted,
        recovery,
        pinned_model: pinned,
        updated_at,
        idle,
        turn,
        version,
    })
}

/// A1: applying a change opens a saved chat, which lets its active goal continue.
fn with_opening_note(view: &TargetView, warning: Option<String>) -> Option<String> {
    if view.loaded || !view.goal_active {
        return warning;
    }
    let note = "That chat is not open; opening it to apply this lets its active goal continue.";
    Some(match warning {
        Some(warning) => format!("{warning} {note}"),
        None => format!(
            "{}: {note}",
            view.thread.title.chars().take(80).collect::<String>()
        ),
    })
}

/// The settings a change of another chat is approved under: its model as resolved and the
/// provider its requests go to, its mode, each approval flag, its frozen prompt and its goal
/// state. Compared when the answer comes and again under the lock that mutates or accepts.
fn settings_pin(
    thread: &crate::chat::types::ThreadParams,
    goal: Option<&refact_chat_api::GoalSnapshot>,
    stopped_by_abort: bool,
    resolver: &Resolver,
) -> Value {
    let frozen = serde_json::to_vec(&thread.frozen_request_prefix).unwrap_or_default();
    json!({
        "model": thread.model,
        "resolved_model": resolver.model(&thread.model),
        "provider": resolver.provider(&thread.model),
        "mode": thread.mode,
        "approvals": approval_flags(thread),
        "frozen": super::digest(&frozen),
        "goal": goal.map(|goal| json!({"status": goal.status, "stop_reason": goal.stop_reason})),
        "goal_pursued": goal_pursued(goal),
        "goal_stopped_by_abort": stopped_by_abort,
    })
}

/// The settings pin of a target's view, carried to the lock that mutates or accepts.
struct Approved {
    settings: Value,
}

impl Approved {
    async fn of(ctx: &EngineCtx, view: &TargetView) -> Self {
        Self {
            settings: settings_pin(
                &view.thread,
                view.goal.as_ref(),
                view.goal_stopped_by_abort,
                &Resolver::load(ctx).await,
            ),
        }
    }

    /// Compares the live session under its lock, resolving its model with the capabilities loaded
    /// now.
    fn check(
        &self,
        gcx: &crate::global_context::GlobalContext,
        s: &ChatSession,
    ) -> Result<(), String> {
        let resolver =
            Resolver::current(gcx).ok_or("model capabilities are being reloaded; try again")?;
        let now = settings_pin(
            &s.thread,
            s.goal.as_ref(),
            s.goal_stopped_by_abort,
            &resolver,
        );
        if now != self.settings {
            return Err(
                "its model, provider, mode, approval flags, frozen prompt or goal changed".into(),
            );
        }
        Ok(())
    }
}

/// What every history plan of a trajectory function is compared against when the answer comes:
/// the history pin, the file on disk and the settings it was approved under.
fn pin_state(view: &TargetView, approved: &Approved) -> Value {
    json!({
        "digest": view.digest(),
        "disk": view.disk.fingerprint(),
        "settings": approved.settings,
    })
}

/// Barrier before a handler opens a saved chat.
#[cfg(test)]
pub(super) static OPEN_GATE: TestGates = std::sync::Mutex::new(Vec::new());

/// The live session of a target for a handler after approval; a saved chat is opened only now,
/// and only from exactly the file its view was read from. `true` when this call opened it.
async fn live_target(
    ctx: &EngineCtx,
    view: &TargetView,
) -> Result<(SessionArc, bool), EngineError> {
    let sessions = ctx.app.chat.sessions.clone();
    let loaded = sessions.read().await.get(&view.id).cloned();
    if let Some(session) = loaded {
        return Ok((session, false));
    }
    #[cfg(test)]
    pass_test_gate(&OPEN_GATE, &view.id).await;
    match crate::chat::session_runtime::restore_session_if_unchanged(
        ctx.app.clone(),
        &sessions,
        &view.id,
        &view.disk,
    )
    .await
    {
        crate::chat::session_runtime::SessionRestore::Open => {}
        crate::chat::session_runtime::SessionRestore::NoTrajectory => {
            return Err(EngineError::Failed(format!(
                "chat {} no longer exists; nothing was applied",
                view.id
            )))
        }
        crate::chat::session_runtime::SessionRestore::Refused(error) => {
            let reason = match error {
                crate::chat::session_runtime::SessionOpenError::Failed(detail) => detail,
                other => other.to_string(),
            };
            return Err(EngineError::Failed(format!(
                "chat {} cannot be opened now: {reason}; nothing was applied",
                view.id
            )));
        }
    }
    let session = sessions
        .read()
        .await
        .get(&view.id)
        .cloned()
        .ok_or_else(|| {
            EngineError::Failed(format!(
                "chat {} could not be opened; nothing was applied",
                view.id
            ))
        })?;
    Ok((session, true))
}

fn refusal_text(refusal: Refusal) -> String {
    match refusal {
        Refusal::Type(message) | Refusal::Permission(message) | Refusal::Failed(message) => message,
    }
}

/// The owners of a live target, re-read under its lock right before a change.
fn live_owner_refusal(id: &str, s: &ChatSession) -> Option<Refusal> {
    let mut facts = TargetFacts {
        supervised: crate::buddy::supervision_authority::chat_is_supervised(id).ok(),
        same_project: Some(true),
        ..Default::default()
    };
    owner_facts(&mut facts, &s.thread, s.runner_lease.is_some(), s.closed);
    history_gates::target_refusal(id, &facts)
}

/// Re-checks a live target under its lock right before a change: its owners and the idle gate.
/// `own_guards` counts the native mutation guards the caller itself holds on the chat.
fn live_gates(
    view: &TargetView,
    s: &ChatSession,
    opened: bool,
    own_guards: usize,
) -> Result<(), EngineError> {
    let opened_note = if opened { " (the chat was opened)" } else { "" };
    if let Some(refusal) = live_owner_refusal(&view.id, s) {
        return Err(match refusal_error(refusal) {
            EngineError::Permission(m) => EngineError::Permission(format!("{m}{opened_note}")),
            EngineError::Type(m) => EngineError::Type(format!("{m}{opened_note}")),
            EngineError::Failed(m) => EngineError::Failed(format!("{m}{opened_note}")),
        });
    }
    let mut idle = idle_of_session(s);
    idle.native_in_flight = idle.native_in_flight.saturating_sub(own_guards);
    if let Some(reason) = history_gates::idle_refusal(&view.id, &idle) {
        return Err(EngineError::Permission(format!("{reason}{opened_note}")));
    }
    Ok(())
}

/// `live_gates`, and that the history and the settings are still the ones the plan was made
/// and approved from.
fn live_recheck(
    ctx: &EngineCtx,
    view: &TargetView,
    s: &ChatSession,
    opened: bool,
    own_guards: usize,
    approved: &Approved,
) -> Result<(), EngineError> {
    live_gates(view, s, opened, own_guards)?;
    let opened_note = if opened {
        " (opening it changed it)"
    } else {
        ""
    };
    if history_gates::history_pin(&view.id, None, &s.messages) != view.digest() {
        return Err(EngineError::Failed(format!(
            "chat {} changed since the preview{opened_note}; nothing was applied, call it again to see a fresh preview",
            view.id
        )));
    }
    approved.check(&ctx.app.gcx, s).map_err(|why| {
        EngineError::Failed(format!(
            "chat {} changed since the preview ({why}){opened_note}; nothing was applied, call it again to see a fresh preview",
            view.id
        ))
    })
}

/// The model a chat's requests go to: its own model, or the default one when it names none.
pub(super) async fn effective_model(ctx: &EngineCtx, model: &str) -> String {
    Resolver::load(ctx).await.model(model)
}

/// Model capabilities loaded once, to resolve a chat's model to the model and provider its
/// requests go to the same way at the preview and under the lock that applies a change.
struct Resolver(Option<std::sync::Arc<crate::caps::CodeAssistantCaps>>);

impl Resolver {
    async fn load(ctx: &EngineCtx) -> Self {
        Self(
            crate::global_context::try_load_caps_quickly_if_not_present(ctx.app.gcx.clone(), 0)
                .await
                .ok(),
        )
    }

    /// The capabilities loaded right now, read without waiting, as a check under a chat's lock
    /// resolves with; `None` while they are being replaced.
    fn current(gcx: &crate::global_context::GlobalContext) -> Option<Self> {
        gcx.caps_state
            .try_read()
            .ok()
            .map(|state| Self(state.caps.clone()))
    }

    fn model(&self, model: &str) -> String {
        self.0
            .as_ref()
            .and_then(|caps| crate::caps::resolve_chat_model(caps.clone(), model).ok())
            .map(|record| record.base.id.clone())
            .unwrap_or_else(|| model.to_string())
    }

    fn provider(&self, model: &str) -> String {
        crate::privacy::records::provider_destination(&self.model(model))
            .id
            .0
    }
}

// ---------------------------------------------------------------------------
// chats.patch: rewrite another chat's history through the history-patch planner, applied
// whole or not at all under that chat's lock and saved over exactly the file it was planned from.

use refact_chat_history::history_patch::{
    plan_history_patch, FrozenSystem, PatchEnv, PatchItem, PatchOp, PatchOutcome, PatchPlan,
    PatchRefusal,
};

const PATCH_SOURCE: &str = "engine.chats.patch";
const PATCH_TITLE: &str = "rewrite another chat's history";

fn trajectory_functions() -> Vec<EngineFn> {
    let chat_only = || json!({"type":"object","additionalProperties":false,"required":["chat_id"],"properties":{"chat_id":{"type":"string","minLength":1}}});
    vec![
    EngineFn {
        name: "chats.patch",
        summary: "Rewrite another idle chat of this project in one step: edit (whole text, or find/replace for long messages), remove (with with_results for a message's tool results, or a range with through) and insert user, assistant (with closed tool_calls whose results you give) or a leading system message. Ids come from chats.read; pass its digest as expected_digest. Applied whole or not at all, saved, and seen by that chat's viewers at once; nothing is applied when its file changed on disk meanwhile (several engines on one project folder are coordinated only by this check). Refused for busy chats and for agent, runner, supervised, task (planner included), buddy and companion chats. Destructive when it edits or removes, risky when it only inserts. That chat's message text appears on the approval card only.",
        class: EngineClass::Risky,
        input: patch_schema,
        output: || Some(json!({"type":"object","required":["chat_id","digest","persisted","opened","edited","removed","inserted","ids","tool_call_ids"],"properties":{"chat_id":{"type":"string"},"digest":{"type":"string"},"persisted":{"type":"boolean"},"opened":{"type":"boolean","description":"True when this call opened the chat to change it."},"edited":{"type":"integer"},"removed":{"type":"integer"},"inserted":{"type":"integer"},"ids":{"type":"array","items":{"type":"string"},"description":"Ids of the inserted messages, in op order."},"tool_call_ids":{"type":"array","items":{"type":"array","items":{"type":"string"}}},"summary":{"type":"object"}}})),
        handler: patch,
        preview: Some(patch_preview),
        timeout: Some(std::time::Duration::from_secs(60)),
    },
    EngineFn {
        name: "chats.create",
        summary: "Create a new chat of this project (a root chat, listed like any other) with settings (title, model, mode and the other chats.set_params settings, with the approval flags editing_tools, dangerous_commands and all_confirmations), an optional system prompt used instead of its mode's, and first messages (user and assistant; an assistant message may carry closed tool_calls whose results you give). User messages are stamped as written by a script and stay literal (no @ commands). start=True starts an answer at once (the messages must end with a user message); that turn cannot raise engine change cards. Carries this run's privacy records into the messages and passes the egress check for the new chat's model first. Risky when an approval flag is on, a system prompt is given, or it starts a chat that runs tools without asking. Refusals name messages as ops in order, the system prompt first when given.",
        class: EngineClass::Change,
        input: create_schema,
        output: || Some(json!({"type":"object","required":["chat_id","messages","started","persisted"],"properties":{"chat_id":{"type":"string"},"messages":{"type":"integer"},"started":{"type":"boolean"},"request_id":{"type":["string","null"]},"persisted":{"type":"boolean"},"duplicate":{"type":"boolean"}}})),
        handler: create,
        preview: Some(create_preview),
        timeout: Some(std::time::Duration::from_secs(60)),
    },
    EngineFn {
        name: "chats.regenerate",
        summary: "Start a new answer in another idle chat of this project without a new message (its history must end with something to answer). The card shows that chat's mode, model, approval flags and goal; risky when it runs tools without asking or pursues an active goal. Refused when its goal is paused or stopped (resume or stop it with chats.goal_control first) or it has a recovery record (a new user message from chats.send or chats.retry_from archives it). The started turn cannot raise engine change cards.",
        class: EngineClass::Change,
        input: || json!({"type":"object","additionalProperties":false,"required":["chat_id"],"properties":{"chat_id":{"type":"string","minLength":1},"request_id":{"type":"string","minLength":1,"maxLength":128,"description":"Idempotency key: repeating a start with the same key never starts a second answer."}}}),
        output: || Some(json!({"type":"object","required":["chat_id","request_id","opened"],"properties":{"chat_id":{"type":"string"},"request_id":{"type":"string"},"opened":{"type":"boolean"},"duplicate":{"type":"boolean"}}})),
        handler: regenerate,
        preview: Some(regenerate_preview),
        timeout: None,
    },
    EngineFn {
        name: "chats.queue",
        summary: "Another chat's queued commands and pending deliveries (chats of this project, agent, runner and task chats included; a saved chat is read without opening it; refused for buddy and companion chats). Command text is reported as size only.",
        class: EngineClass::Read,
        input: chat_only,
        output: || Some(json!({"type":"object","required":["chat_id","items","size","loaded"],"properties":{"chat_id":{"type":"string"},"items":{"type":"array","items":{"type":"object","properties":{"id":{"type":"string"},"kind":{"enum":["command","delivery"]},"command_type":{"type":"string"},"priority":{"type":"boolean"},"chars":{"type":"integer"},"preview":{"type":"string"},"push":{"type":"string"},"source":{"type":"string"},"enqueued_at_ms":{"type":"integer"}}}},"size":{"type":"integer"},"loaded":{"type":"boolean"}}})),
        handler: queue_read,
        preview: None,
        timeout: None,
    },
    EngineFn {
        name: "chats.cancel_queued",
        summary: "Remove one queued command or pending delivery of another open chat of this project (id from chats.queue; allowed while it is busy). Destructive for a queued user message or user delivery.",
        class: EngineClass::Change,
        input: || json!({"type":"object","additionalProperties":false,"required":["chat_id","id"],"properties":{"chat_id":{"type":"string","minLength":1},"id":{"type":"string","minLength":1}}}),
        output: || Some(json!({"type":"object","required":["chat_id","removed","kind"],"properties":{"chat_id":{"type":"string"},"removed":{"type":"boolean"},"kind":{"enum":["command","delivery"]}}})),
        handler: cancel_queued,
        preview: Some(cancel_queued_preview),
        timeout: None,
    },
    EngineFn {
        name: "chats.goal_control",
        summary: "Pause, stop or resume another chat's goal; adopt exact retained goal work into an open, saved ordinary chat in this project without starting a turn; transfer goal work this chat directs to such a chat (it holds the work paused, this chat stops directing it, and only the exact revisions can move); or branch this chat's goal into such a chat as distinct new work (installed paused, this chat's goal unchanged). For adoption, transfer or stopping adopted work, supply work_id and both revisions from work_inspect or get_goal. Resuming adopted work claims a new attempt and reports earlier attempts whose effects are still unreconciled. Resume is risky: that chat keeps working on its goal without you.",
        class: EngineClass::Change,
        input: || json!({"type":"object","additionalProperties":false,"required":["chat_id","action"],"properties":{"chat_id":{"type":"string","minLength":1},"action":{"enum":["pause","resume","stop","adopt","transfer","branch"]},"work_id":{"type":"string"},"custody_revision":{"type":"integer","minimum":1},"state_revision":{"type":"integer","minimum":1}}}),
        output: || Some(json!({"type":"object","required":["chat_id","request_id","action","opened"],"properties":{"chat_id":{"type":"string"},"request_id":{"type":"string"},"action":{"type":"string"},"opened":{"type":"boolean"},"adoption":{"type":"object"},"transfer":{"type":"object"},"branch":{"type":"object"},"stop":{"type":"object"}}})),
        handler: goal_control,
        preview: Some(goal_control_preview),
        timeout: None,
    },
    EngineFn {
        name: "chats.set_goal_budget",
        summary: "Change the soft budget (cooldown, no-progress threshold) of another chat's goal; supervised goals and goals with hard limits are refused. Applies after that chat's current turn.",
        class: EngineClass::Change,
        input: || json!({"type":"object","additionalProperties":false,"required":["chat_id"],"properties":{"chat_id":{"type":"string","minLength":1},"cooldown_ms":{"type":"integer","minimum":0,"maximum":3600000},"no_progress_token_threshold":{"type":"integer","minimum":0,"maximum":1000000}}}),
        output: || Some(json!({"type":"object","required":["chat_id","request_id","opened"],"properties":{"chat_id":{"type":"string"},"request_id":{"type":"string"},"old_budget":{"type":"object"},"new_budget":{"type":"object"},"opened":{"type":"boolean"}}})),
        handler: set_goal_budget,
        preview: Some(set_goal_budget_preview),
        timeout: None,
    },
    ]
}

fn patch_schema() -> Value {
    json!({"type":"object","additionalProperties":false,"required":["chat_id","ops"],"properties":{
        "chat_id": {"type":"string","minLength":1},
        "expected_digest": {"type":"string","minLength":1,"description":"digest from chats.read; refused when that chat changed since."},
        "ops": patch_ops_schema("A message id, \"start\" (after a leading system message) or \"end\".")
    }})
}

/// The ops of a history patch; `after` describes the anchors an insert accepts.
pub(super) fn patch_ops_schema(after: &str) -> Value {
    let id = json!({"type":"string","minLength":1});
    json!({"type":"array","minItems":1,"maxItems":50,"items":{"oneOf":[
        {"type":"object","additionalProperties":false,"required":["op","message_id"],"properties":{
            "op":{"const":"edit"},
            "message_id": id.clone(),
            "text":{"type":"string","description":"The whole new text, up to 16 KB."},
            "find":{"type":"string","minLength":1,"description":"With replace: a literal fragment that occurs exactly once (overlaps count)."},
            "replace":{"type":"string"}
        }},
        {"type":"object","additionalProperties":false,"required":["op","message_id"],"properties":{
            "op":{"const":"remove"},
            "message_id": id.clone(),
            "through":{"type":"string","minLength":1,"description":"Remove the inclusive range up to this message (at most 1000)."},
            "with_results":{"type":"boolean","description":"Also remove the results of the removed messages' tool calls."}
        }},
        {"type":"object","additionalProperties":false,"required":["op","after","role","text"],"properties":{
            "op":{"const":"insert"},
            "after":{"type":"string","minLength":1,"description":after},
            "role":{"enum":["user","assistant","system"]},
            "text":{"type":"string"},
            "tool_calls": tool_calls_schema()
        }}
    ]}})
}

/// Closed tool calls of an inserted assistant message: the engine creates their ids and results.
fn tool_calls_schema() -> Value {
    json!({"type":"array","maxItems":16,"items":{"type":"object","additionalProperties":false,"required":["name","arguments","result"],"properties":{
        "name":{"type":"string","minLength":1,"maxLength":64},
        "arguments":{"type":"object"},
        "result":{"type":"string"},
        "failed":{"type":"boolean"}
    }}})
}

pub(super) fn patch_ops(args: &Value) -> Result<Vec<PatchOp>, EngineError> {
    serde_json::from_value(args["ops"].clone()).map_err(|e| EngineError::Type(format!("ops: {e}")))
}

pub(super) fn patch_refusal(refusal: PatchRefusal) -> EngineError {
    match refusal {
        PatchRefusal::Invalid(message) => EngineError::Type(message),
        PatchRefusal::Refused(message) => EngineError::Permission(message),
        PatchRefusal::NeedsRebuild(message) => EngineError::Failed(message),
    }
}

/// The frozen system prompt of a thread: any frozen prefix that does not hold both the prompt and
/// the tools is partial, a tools-only one included.
pub(super) fn frozen_system(thread: &crate::chat::types::ThreadParams) -> FrozenSystem<'_> {
    let Some(prefix) = &thread.frozen_request_prefix else {
        return FrozenSystem::Absent;
    };
    match prefix
        .system_prompt
        .as_deref()
        .filter(|prompt| !prompt.is_empty())
    {
        Some(prompt) if crate::chat::trajectories::frozen_prefix_is_complete(prefix) => {
            FrozenSystem::Complete(prompt)
        }
        _ => FrozenSystem::Partial,
    }
}

/// K3: a loaded history over the planner's size limit is refused before any copy of it is made.
pub(super) async fn history_size_refusal(ctx: &EngineCtx, id: &str) -> Result<(), EngineError> {
    use refact_chat_history::history_patch::MAX_HISTORY_BYTES;
    struct Counter(usize);
    impl std::io::Write for Counter {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0 += buf.len();
            if self.0 > MAX_HISTORY_BYTES {
                return Err(std::io::Error::other("over the limit"));
            }
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let Some(session) = ctx.app.chat.sessions.read().await.get(id).cloned() else {
        return Ok(());
    };
    let s = tokio::time::timeout(VIEW_LOCK_WAIT, session.lock())
        .await
        .map_err(|_| EngineError::Failed(format!("chat {id} is busy; try again")))?;
    let mut counter = Counter(0);
    if serde_json::to_writer(&mut counter, &s.messages).is_err() && counter.0 > MAX_HISTORY_BYTES {
        return Err(EngineError::Permission(format!(
            "chat {id}'s history is over {} MiB; compact it first",
            MAX_HISTORY_BYTES / (1024 * 1024)
        )));
    }
    Ok(())
}

/// V16: every delivery id a removal drops must fit in the chat's duplicate filter, or a retry of
/// that delivery could land again.
pub(super) fn delivery_filter_refusal(plan: &PatchPlan) -> Result<(), EngineError> {
    delivery_count_refusal(plan.removed_delivery_ids.len())
}

fn delivery_count_refusal(count: usize) -> Result<(), EngineError> {
    let retention = crate::file_activity::settings().delivery_status_retention;
    if count > retention {
        return Err(EngineError::Permission(format!(
            "the change removes {count} delivered messages, more than the {retention} that chat's duplicate filter keeps, so some could be delivered again; remove them in parts"
        )));
    }
    Ok(())
}

pub(super) fn items_digest(items: &[PatchItem]) -> String {
    super::digest(&serde_json::to_vec(items).unwrap_or_default())
}

#[derive(Clone)]
struct PatchCallPlan {
    items: String,
}

fn patch_warning(view: &TargetView, plan: &PatchPlan) -> String {
    let mut warning = format!(
        "{}: {}",
        view.thread.title.chars().take(80).collect::<String>(),
        plan.warning
    );
    if plan.summary.inserted_tool_results > 0 && view.goal_active {
        warning.push_str(" That chat has an active goal: its model and its goal checks will take the inserted tool results as real evidence.");
    }
    if !view.loaded && view.goal_active {
        warning.push_str(
            " That chat is not open; opening it to apply the patch lets its active goal continue.",
        );
    }
    warning
}

fn patch_pin_state(view: &TargetView, approved: &Approved) -> Value {
    let mut pin = pin_state(view, approved);
    if view.loaded {
        pin.as_object_mut().unwrap().remove("disk");
    }
    pin
}

fn patch_preview<'a>(
    ctx: &'a EngineCtx,
    args: &'a Value,
) -> BoxFuture<'a, Result<Preview, EngineError>> {
    Box::pin(async move {
        let id = chat_id_arg(args);
        let ops = patch_ops(args)?;
        history_size_refusal(ctx, &id).await?;
        let view = target_view(ctx, &id).await?;
        require_idle(&id, &view.idle)?;
        let approved = Approved::of(ctx, &view).await;
        if let Some(expected) = args.get("expected_digest").and_then(Value::as_str) {
            if expected != view.digest() {
                return Err(EngineError::Type(format!(
                    "expected_digest does not match: chat {id} changed since it was read; read it again with chats.read"
                )));
            }
        }
        let env = PatchEnv {
            frozen: frozen_system(&view.thread),
            stamp_source: PATCH_SOURCE,
            now_ms: crate::agents::approval::now_ms(),
            carry: &|_| Ok(()),
            secret_spans: &super::mask::secret_spans,
        };
        let scope = chat_scope(&view.thread.title, &id);
        let plan = match plan_history_patch(&view.messages, &ops, &env).map_err(patch_refusal)? {
            PatchOutcome::NothingToChange => {
                return Ok(Preview {
                    title: PATCH_TITLE.into(),
                    items: Vec::new(),
                    scope: Some(scope),
                    class: EngineClass::Risky,
                    warning: None,
                    plan: Plan::nothing(),
                })
            }
            PatchOutcome::Planned(plan) => plan,
        };
        delivery_filter_refusal(&plan)?;
        let warning = patch_warning(&view, &plan);
        Ok(Preview {
            title: PATCH_TITLE.into(),
            items: plan
                .items
                .iter()
                .map(|item| {
                    super::mask::named_item(&item.label, item.old.clone(), item.new.clone())
                })
                .collect(),
            scope: Some(scope),
            class: if plan.class == refact_chat_api::PythonEngineClass::Destructive {
                EngineClass::Destructive
            } else {
                EngineClass::Risky
            },
            warning: Some(warning),
            plan: Plan::new(
                patch_pin_state(&view, &approved),
                PatchCallPlan {
                    items: items_digest(&plan.items),
                },
            ),
        })
    })
}

struct AppliedPatch {
    version: u64,
    digest: String,
    summary: refact_chat_history::history_patch::PatchSummary,
    inserted: Vec<refact_chat_history::history_patch::InsertedMessage>,
}

/// What a planned patch changes in a live chat: its thread (the frozen system prompt synced,
/// provider continuations dropped), its messages and the delivery ids it removes, which stay in
/// the duplicate filter as delivered.
pub(super) struct PatchCommit {
    thread: crate::chat::types::ThreadParams,
    messages: Vec<crate::call_validation::ChatMessage>,
    removed: Vec<refact_core::chat_types::DeliveryStatusRecord>,
}

impl PatchCommit {
    pub(super) fn of(
        s: &ChatSession,
        planned: PatchPlan,
    ) -> (
        Self,
        refact_chat_history::history_patch::PatchSummary,
        Vec<refact_chat_history::history_patch::InsertedMessage>,
    ) {
        let mut thread = s.thread.clone();
        if let (Some(prompt), Some(prefix)) = (
            planned.frozen_system_prompt.as_ref(),
            thread.frozen_request_prefix.as_mut(),
        ) {
            prefix.system_prompt = Some(prompt.clone());
        }
        thread.previous_response_id = None;
        thread.sent_provider_history = None;
        thread.codex_developer_instructions = true;
        thread.claude_code_identity = None;
        let removed = planned
            .removed_delivery_ids
            .iter()
            .map(|id| refact_core::chat_types::DeliveryStatusRecord {
                id: id.clone(),
                status: refact_core::chat_types::DeliveryStatus::Delivered,
            })
            .collect();
        let PatchPlan {
            messages,
            summary,
            inserted,
            ..
        } = planned;
        (
            Self {
                thread,
                messages,
                removed,
            },
            summary,
            inserted,
        )
    }

    pub(super) fn apply(self, s: &mut ChatSession) {
        s.thread = self.thread;
        s.replace_messages(self.messages);
        s.openai_codex_websocket = Default::default();
        for record in self.removed {
            s.record_dropped_delivery(record.id, record.status);
        }
    }
}

/// Test barriers at named points of a change, by chat id: `(chat id, entered, release)`; each is
/// passed once.
#[cfg(test)]
pub(super) type TestGates =
    std::sync::Mutex<Vec<(String, Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>)>>;

#[cfg(test)]
async fn pass_test_gate(gates: &TestGates, id: &str) {
    let gate = {
        let mut gates = gates.lock().unwrap();
        gates
            .iter()
            .position(|(gate, _, _)| gate == id)
            .map(|at| gates.remove(at))
    };
    if let Some((_, entered, release)) = gate {
        entered.notify_one();
        release.notified().await;
    }
}

/// Barrier before an approved patch takes its chat's lock.
#[cfg(test)]
pub(super) static PATCH_LOCK_GATE: TestGates = std::sync::Mutex::new(Vec::new());

#[allow(clippy::too_many_arguments)]
async fn apply_patch(
    ctx: &EngineCtx,
    view: &TargetView,
    approved: &Approved,
    session: &SessionArc,
    opened: bool,
    ops: &[PatchOp],
    expected_items: &str,
) -> Result<AppliedPatch, EngineError> {
    let opened_note = if opened { " (the chat was opened)" } else { "" };
    let moved = || {
        EngineError::Failed(format!(
            "chats.patch: chat {} changed since the preview; nothing was applied{opened_note}, call it again to see a fresh preview",
            view.id
        ))
    };
    #[cfg(test)]
    pass_test_gate(&PATCH_LOCK_GATE, &view.id).await;
    // A message that anchors a discussion is immutable. The history guard is taken first (it is
    // outermost, before any session lock) and held through the commit, so a first reply on a
    // message and this rewrite never interleave; the locked set is read under it.
    let edit_lock = crate::chat::collaboration::history::EditLock::acquire(&ctx.app, &view.id)
        .await
        .map_err(|error| EngineError::Failed(format!("chats.patch: {error}")))?;
    let transition =
        crate::chat::worktree_lifecycle::try_transition_lock(session).map_err(|e| {
            EngineError::Failed(format!(
                "chat {}: {e}; nothing was applied{opened_note}",
                view.id
            ))
        })?;
    let mut s = session.clone().lock_owned().await;
    live_recheck(ctx, view, &s, opened, 0, approved)?;
    let planned = {
        let env = PatchEnv {
            frozen: frozen_system(&s.thread),
            stamp_source: PATCH_SOURCE,
            now_ms: crate::agents::approval::now_ms(),
            carry: &|_| Ok(()),
            secret_spans: &super::mask::secret_spans,
        };
        match plan_history_patch(&s.messages, ops, &env).map_err(patch_refusal)? {
            PatchOutcome::Planned(plan) => plan,
            PatchOutcome::NothingToChange => return Err(moved()),
        }
    };
    delivery_filter_refusal(&planned)?;
    if items_digest(&planned.items) != expected_items {
        return Err(moved());
    }
    crate::chat::collaboration::history::check_rewrite(
        edit_lock.locked(),
        &s.messages,
        &planned.messages,
    )
    .map_err(|error| {
        EngineError::Permission(format!(
            "chats.patch: {error}; nothing was applied{opened_note}"
        ))
    })?;
    let guard = crate::chat::NativeMutationGuard::enter_locked(session, &mut s)
        .map_err(EngineError::Permission)?;
    let (commit, summary, inserted) = PatchCommit::of(&s, planned);
    commit.apply(&mut s);
    let version = s.trajectory_version;
    let digest = history_gates::history_pin(&view.id, None, &s.messages);
    let event = s.snapshot();
    s.emit(event);
    drop(s);
    drop((transition, guard));
    drop(edit_lock);
    crate::chat::trajectories::maybe_save_trajectory_background(ctx.app.clone(), session.clone());
    Ok(AppliedPatch {
        summary,
        inserted,
        version,
        digest,
    })
}

fn patch<'a>(
    ctx: &'a EngineCtx,
    args: &'a Value,
) -> BoxFuture<'a, Result<EngineOutput, EngineError>> {
    Box::pin(async move {
        let id = chat_id_arg(args);
        let ops = patch_ops(args)?;
        history_size_refusal(ctx, &id).await?;
        let view = target_view(ctx, &id).await?;
        require_idle(&id, &view.idle)?;
        let approved = Approved::of(ctx, &view).await;
        let plan: PatchCallPlan =
            ctx.take_plan("chats.patch", &patch_pin_state(&view, &approved))?;
        let revision = crate::chat::history_revisions::record(
            view.file.as_deref(),
            &view.id,
            "chats.patch",
            &view.thread.title,
            &view.messages,
        )
        .await
        .map_err(|error| {
            EngineError::Failed(format!("chats.patch: {error}; nothing was changed"))
        })?;
        let (session, opened) = live_target(ctx, &view).await?;
        let applied =
            apply_patch(ctx, &view, &approved, &session, opened, &ops, &plan.items).await?;
        let summary = &applied.summary;
        let ids: Vec<&str> = applied
            .inserted
            .iter()
            .map(|inserted| inserted.message_id.as_str())
            .collect();
        let tool_call_ids: Vec<&Vec<String>> = applied
            .inserted
            .iter()
            .map(|inserted| &inserted.tool_call_ids)
            .collect();
        Ok(EngineOutput::new(
            json!({"chat_id":id,"digest":applied.digest,"applied":true,"version":applied.version,"persistence":"pending","opened":opened,"edited":summary.edited.len(),"removed":summary.removed.len(),"inserted":summary.inserted,"ids":ids,"tool_call_ids":tool_call_ids,"summary":summary,"revision":revision}),
            format!(
                "patched {}: {} edited, {} removed, {} inserted, saving pending{}",
                view.thread.title.chars().take(200).collect::<String>(),
                summary.edited.len(),
                summary.removed.len(),
                summary.inserted,
                if opened { "; the chat was opened" } else { "" }
            ),
        ))
    })
}

// ---------------------------------------------------------------------------
// Turns of another chat (A5): what a turn started there may do, and the functions that start,
// steer or inspect one.

/// The A5 part of a card that starts or steers a turn in another chat: its mode, model, approval
/// flags and goal, with a warning when it runs a tool that changes something without asking (an
/// approval flag or an `auto` rule of its mode) or pursues an active goal.
async fn turn_card(
    ctx: &EngineCtx,
    view: &TargetView,
) -> (Vec<refact_chat_api::PythonEngineItem>, Option<String>) {
    let t = &view.thread;
    let model = Resolver::load(ctx).await.model(&t.model);
    let unasked = acts_unasked(ctx, t).await;
    let on = |flag: bool| if flag { "on" } else { "off" };
    let goal = match &view.goal {
        Some(goal) => {
            let status = serde_json::to_value(goal.status)
                .ok()
                .and_then(|value| value.as_str().map(str::to_string))
                .unwrap_or_default();
            if view.goal_active {
                format!("{status}, pursued without you")
            } else if matches!(
                goal.status,
                refact_chat_api::GoalStatus::Paused | refact_chat_api::GoalStatus::Stopped
            ) {
                format!("{status}: that chat has a {status} goal, which it does not pursue until it is resumed")
            } else {
                status
            }
        }
        None => "none".into(),
    };
    let title = super::mask::scrub_text(&t.title.chars().take(80).collect::<String>());
    let items = vec![
        super::mask::named_item(
            "chat",
            None,
            Some(json!(format!("{title}, mode {}, model {model}", t.mode))),
        ),
        super::mask::item(
            "approval flags",
            None,
            Some(json!(format!(
                "editing tools {}, dangerous commands {}, all confirmations {}",
                on(t.auto_approve_editing_tools),
                on(t.auto_approve_dangerous_commands),
                on(t.autonomous_no_confirm)
            ))),
        ),
        super::mask::item("goal", None, Some(json!(goal))),
    ];
    let mut warnings = Vec::new();
    if unasked {
        warnings.push(
            "That chat runs tools without asking you, so this can make it change files or run commands.",
        );
    }
    if view.goal_active {
        warnings.push("It has an active goal and keeps working on it without you.");
    }
    let warning = (!warnings.is_empty()).then(|| format!("{title}: {}", warnings.join(" ")));
    (items, warning)
}

/// Whether a chat with these settings runs a tool that changes something without asking (A5),
/// judged on its effective tool catalog: an approval flag counts only when a tool it approves is
/// there, an `auto` rule only for a tool that changes something, and an external tool counts as
/// one that changes something. A mode
/// that cannot be read counts.
async fn acts_unasked(ctx: &EngineCtx, thread: &crate::chat::types::ThreadParams) -> bool {
    use crate::yaml_configs::customization_registry::{
        get_mode_config, map_legacy_mode_to_id, match_tool_confirm_action,
    };
    let Some(mode) = get_mode_config(
        ctx.app.gcx.clone(),
        map_legacy_mode_to_id(&thread.mode),
        Some(&thread.model),
    )
    .await
    else {
        return true;
    };
    let tools = crate::tools::tools_list::get_tools_for_mode(
        ctx.app.gcx.clone(),
        &thread.mode,
        Some(&thread.model),
    )
    .await;
    tools.iter().any(|tool| {
        let desc = tool.tool_description();
        let name = desc.name.as_str();
        let rule = match_tool_confirm_action(&mode.tool_confirm.rules, name);
        if rule.as_deref() == Some("deny") {
            return false;
        }
        let changes = crate::chat::tools::is_file_mutation_tool(name)
            || matches!(name, "shell" | "process_start")
            || matches!(
                desc.source.source_type,
                crate::tools::tools_description::ToolSourceType::Integration
            );
        changes
            && (rule.as_deref() == Some("auto")
                || crate::chat::tools::should_auto_approve_confirmation(thread, name))
    })
}

/// Why a regenerate would resume a held goal or reset a recovery, which it must not do (A5): the
/// same check at the preview and under the lock that queues it.
fn held_goal_refusal(
    id: &str,
    goal: Option<&refact_chat_api::GoalSnapshot>,
    stopped_by_abort: bool,
    recovery: Option<&refact_core::recovery::RecoveryRecord>,
) -> Option<String> {
    let held = stopped_by_abort
        || goal.is_some_and(|goal| {
            matches!(
                goal.status,
                refact_chat_api::GoalStatus::Paused | refact_chat_api::GoalStatus::Stopped
            ) || goal.stop_reason.as_deref() == Some("manual_abort")
        });
    if held {
        return Some(format!(
            "chat {id} has a paused or stopped goal, which a regenerate would resume; resume or stop it with chats.goal_control first"
        ));
    }
    recovery.is_some().then(|| format!(
        "chat {id} has a recovery record, which a regenerate would reset; a new user message archives it, so use chats.send or chats.retry_from instead"
    ))
}

/// The last message the model would answer, or why there is nothing to answer.
fn regenerate_anchor(view: &TargetView) -> Result<(usize, String, usize), EngineError> {
    let (index, message) = view
        .messages
        .iter()
        .enumerate()
        .rev()
        .find(|(_, message)| !refact_core::chat_types::is_never_model_visible(message))
        .ok_or_else(|| EngineError::Type(format!("chat {} has no messages to answer", view.id)))?;
    if message.role == "assistant" && message.tool_calls.as_ref().is_none_or(Vec::is_empty) {
        return Err(EngineError::Type(format!(
            "chat {} ends with a finished answer; there is nothing to answer, send or insert a user message first",
            view.id
        )));
    }
    Ok((
        index,
        message.role.clone(),
        message.content.content_text_only().chars().count(),
    ))
}

fn regenerate_preview<'a>(
    ctx: &'a EngineCtx,
    args: &'a Value,
) -> BoxFuture<'a, Result<Preview, EngineError>> {
    Box::pin(async move {
        let id = chat_id_arg(args);
        if let Some(request_id) = keyed_request_id(ctx, "regenerate", &id, args) {
            if let Some(run) = keyed_start_seen(ctx, &id, &request_id).await? {
                return Ok(repeated_start(&id, &request_id, run));
            }
        }
        let view = target_view(ctx, &id).await?;
        require_idle(&id, &view.idle)?;
        if let Some(refusal) = held_goal_refusal(
            &id,
            view.goal.as_ref(),
            view.goal_stopped_by_abort,
            view.recovery.as_ref(),
        ) {
            return Err(EngineError::Permission(refusal));
        }
        let (index, role, chars) = regenerate_anchor(&view)?;
        let (mut items, warning) = turn_card(ctx, &view).await;
        items.insert(
            0,
            super::mask::item(
                "last message",
                None,
                Some(json!(format!("#{index} {role}, {chars} characters"))),
            ),
        );
        let mut warning = warning;
        if !view.loaded && view.goal_active {
            warning = Some(format!(
                "{} Opening that chat to start the turn lets its active goal continue.",
                warning.unwrap_or_default()
            ));
        }
        Ok(Preview {
            title: "start a new answer in another chat".into(),
            items,
            scope: Some(chat_scope(&view.thread.title, &id)),
            class: if warning.is_some() {
                EngineClass::Risky
            } else {
                EngineClass::Change
            },
            warning,
            plan: Plan::new(patch_pin_state(&view, &Approved::of(ctx, &view).await), ()),
        })
    })
}

fn regenerate<'a>(
    ctx: &'a EngineCtx,
    args: &'a Value,
) -> BoxFuture<'a, Result<EngineOutput, EngineError>> {
    Box::pin(async move {
        let id = chat_id_arg(args);
        let keyed = keyed_request_id(ctx, "regenerate", &id, args);
        if let Some(request_id) = &keyed {
            if let Some(run) = keyed_start_seen(ctx, &id, request_id).await? {
                return Ok(repeated_start_receipt(&id, request_id, run));
            }
        }
        let view = target_view(ctx, &id).await?;
        require_idle(&id, &view.idle)?;
        let approved = Approved::of(ctx, &view).await;
        ctx.take_plan::<()>("chats.regenerate", &patch_pin_state(&view, &approved))?;
        let (session, opened) = live_target(ctx, &view).await?;
        let (request_id, duplicate) = super::chat::queue_built_as(ctx, &session, keyed, |s| {
            #[cfg(test)]
            test_hook(&format!("regenerate:{id}"), s);
            live_recheck(ctx, &view, s, opened, 1, &approved)?;
            if let Some(refusal) = held_goal_refusal(
                &id,
                s.goal.as_ref(),
                s.goal_stopped_by_abort,
                s.runtime.recovery.as_ref(),
            ) {
                return Err(EngineError::Permission(refusal));
            }
            Ok(refact_chat_api::ChatCommand::Regenerate {})
        })
        .await?;
        if duplicate {
            return Ok(EngineOutput::new(
                json!({"chat_id":id,"request_id":request_id,"opened":opened,"duplicate":true}),
                "that start was already accepted; no second answer was started".to_string(),
            ));
        }
        Ok(EngineOutput::new(
            json!({"chat_id":id,"request_id":request_id,"opened":opened}),
            format!(
                "a new answer was started in {}{}",
                view.thread.title,
                if opened { " (the chat was opened)" } else { "" }
            ),
        ))
    })
}

/// Queue rows of a chat: commands as metadata only (their text has no privacy records), pending
/// deliveries with their text.
fn queue_rows(
    items: &[refact_chat_api::QueuedItem],
    deliveries: &[refact_chat_api::PendingDelivery],
) -> Vec<Value> {
    let mut rows = Vec::new();
    for item in items {
        let delivery = item.command_type == refact_chat_api::DELIVERY_COMMAND_TYPE;
        let mut row = json!({"id":item.client_request_id,"kind":if delivery {"delivery"} else {"command"},"command_type":item.command_type,"priority":item.priority,"chars":item.preview.chars().count()});
        if delivery {
            if let Some(pending) = deliveries.iter().find(|d| d.id == item.client_request_id) {
                let text = pending.preview_text();
                row["chars"] = json!(text.chars().count());
                row["preview"] = json!(crate::integrations::mcp::redaction::scrub_text(&text, &[]));
            }
        }
        if let Some(push) = item.push {
            row["push"] = json!(push);
        }
        if let Some(source) = &item.source {
            row["source"] = json!(source);
        }
        if let Some(at) = item.enqueued_at_ms {
            row["enqueued_at_ms"] = json!(at);
        }
        rows.push(row);
    }
    rows
}

fn queue_read<'a>(
    ctx: &'a EngineCtx,
    args: &'a Value,
) -> BoxFuture<'a, Result<EngineOutput, EngineError>> {
    Box::pin(async move {
        let id = chat_id_arg(args);
        if id == ctx.chat_id {
            return Err(EngineError::Type(
                "this is this chat; use chat.queue for this chat".into(),
            ));
        }
        crate::chat::trajectories::validate_trajectory_id(&id)
            .map_err(|e| EngineError::Type(format!("invalid chat_id: {}", e.message)))?;
        let (child, root) = child_scope(ctx).await;
        saved_file_refusal(ctx, &id).await?;
        let file = crate::chat::trajectories::find_trajectory_path(ctx.app.gcx.clone(), &id).await;
        let session = ctx.app.chat.sessions.read().await.get(&id).cloned();
        let (thread, items, deliveries, loaded, session_root) = match session {
            Some(session) => {
                let s = tokio::time::timeout(VIEW_LOCK_WAIT, session.lock())
                    .await
                    .map_err(|_| EngineError::Failed(format!("chat {id} is busy; try again")))?;
                let deliveries: Vec<refact_chat_api::PendingDelivery> = s
                    .pending_deliveries
                    .iter()
                    .chain(s.runner_pending_deliveries.iter())
                    .cloned()
                    .collect();
                (
                    s.thread.clone(),
                    s.build_queued_items(),
                    deliveries,
                    true,
                    crate::coordination::scope::session_source_root(&s),
                )
            }
            None => {
                if file.is_none() {
                    return Err(EngineError::Failed(format!("chat {id} was not found")));
                }
                let saved =
                    crate::chat::trajectories::load_trajectory_for_chat(ctx.app.gcx.clone(), &id)
                        .await
                        .ok_or_else(|| {
                            EngineError::Failed(format!("chat {id} could not be read"))
                        })?;
                let items = saved
                    .pending_deliveries
                    .iter()
                    .map(refact_chat_api::QueuedItem::from_pending_delivery)
                    .collect();
                (saved.thread, items, saved.pending_deliveries, false, None)
            }
        };
        if crate::buddy::companion::is_companion(&thread)
            || thread.buddy_meta.is_some()
            || thread.mode == "buddy"
        {
            return Err(EngineError::Permission(format!(
                "chat {id} is a buddy conversation; chats.queue does not read those"
            )));
        }
        if same_project(ctx, file.as_deref(), session_root).await != Some(true) {
            return Err(EngineError::Permission(format!(
                "chat {id} is not a chat of this project; chats.queue reads chats of this project only"
            )));
        }
        if child && thread.root_chat_id.as_deref().unwrap_or(&id) != root && id != root {
            return Err(EngineError::Permission(format!(
                "chat {id} is outside this chat's tree; a child chat reads only its own tree"
            )));
        }
        let rows = queue_rows(&items, &deliveries);
        let output = EngineOutput::new(
            json!({"chat_id":id,"items":rows,"size":items.len(),"loaded":loaded}),
            format!(
                "{} queued in {}",
                items.len(),
                thread.title.chars().take(200).collect::<String>()
            ),
        );
        Ok(output)
    })
}

#[derive(Clone)]
struct CancelOtherPlan {
    delivery: bool,
}

/// The queued item of a loaded target a cancel would remove, with the state the plan pins.
async fn queued_in(
    ctx: &EngineCtx,
    view: &TargetView,
    item_id: &str,
) -> Result<
    (
        SessionArc,
        refact_chat_api::QueuedItem,
        Option<refact_chat_api::PendingDelivery>,
        Value,
    ),
    EngineError,
> {
    let session = ctx
        .app
        .chat
        .sessions
        .read()
        .await
        .get(&view.id)
        .cloned()
        .ok_or_else(|| {
            EngineError::Type(format!(
                "chat {} is not open, so nothing is queued in it now; see chats.queue",
                view.id
            ))
        })?;
    let s = session.lock().await;
    let item = s
        .build_queued_items()
        .into_iter()
        .find(|item| item.client_request_id == item_id)
        .ok_or_else(|| {
            EngineError::Type(format!(
                "nothing with id {item_id} is queued in chat {}; see chats.queue",
                view.id
            ))
        })?;
    let delivery = s
        .pending_deliveries
        .iter()
        .find(|d| d.id == item_id)
        .cloned();
    if delivery.is_none() && s.runner_pending_deliveries.iter().any(|d| d.id == item_id) {
        return Err(EngineError::Permission(format!(
            "{item_id} is owned by the background runner of chat {}",
            view.id
        )));
    }
    let state = json!({"id":item.client_request_id,"command_type":item.command_type,"preview":super::digest(item.preview.as_bytes()),"envelope":delivery.as_ref().map(envelope_pin)});
    drop(s);
    Ok((session, item, delivery, state))
}

/// The whole envelope of a pending delivery: its text, push mode and source.
fn envelope_pin(delivery: &refact_chat_api::PendingDelivery) -> String {
    super::digest(&serde_json::to_vec(delivery).unwrap_or_default())
}

fn cancel_queued_preview<'a>(
    ctx: &'a EngineCtx,
    args: &'a Value,
) -> BoxFuture<'a, Result<Preview, EngineError>> {
    Box::pin(async move {
        let id = chat_id_arg(args);
        let item_id = args["id"].as_str().unwrap_or_default();
        let view = target_view(ctx, &id).await?;
        let (_, item, delivery, state) = queued_in(ctx, &view, item_id).await?;
        let user_message = item.command_type == "user_message"
            || delivery
                .as_ref()
                .is_some_and(|delivery| delivery.messages.iter().any(|m| m.role == "user"));
        let shown = match &delivery {
            Some(_) => {
                json!(crate::integrations::mcp::redaction::scrub_text(
                    &item.preview,
                    &[]
                ))
            }
            None => json!(format!("{} characters", item.preview.chars().count())),
        };
        Ok(Preview {
            title: "cancel a queued item in another chat".into(),
            items: vec![super::mask::named_item(
                &item.command_type,
                Some(shown),
                Some(json!("removed")),
            )],
            scope: Some(chat_scope(&view.thread.title, &id)),
            class: if user_message {
                EngineClass::Destructive
            } else {
                EngineClass::Change
            },
            warning: user_message
                .then(|| "The queued message will be deleted and cannot be restored.".to_string()),
            plan: Plan::new(
                state,
                CancelOtherPlan {
                    delivery: delivery.is_some(),
                },
            ),
        })
    })
}

fn cancel_queued<'a>(
    ctx: &'a EngineCtx,
    args: &'a Value,
) -> BoxFuture<'a, Result<EngineOutput, EngineError>> {
    Box::pin(async move {
        let id = chat_id_arg(args);
        let item_id = args["id"].as_str().unwrap_or_default().to_string();
        let view = target_view(ctx, &id).await?;
        let (session, item, _, state) = queued_in(ctx, &view, &item_id).await?;
        let plan: CancelOtherPlan = ctx.take_plan("chats.cancel_queued", &state)?;
        let removed = if plan.delivery {
            let shown = state["envelope"].clone();
            let admit = |s: &ChatSession,
                         pending: &refact_chat_api::PendingDelivery|
             -> Result<(), String> {
                if let Some(refusal) = live_owner_refusal(&id, s) {
                    return Err(refusal_text(refusal));
                }
                if json!(envelope_pin(pending)) != shown {
                    return Err(format!(
                        "chats.cancel_queued: that delivery of chat {id} changed since the preview; nothing was removed"
                    ));
                }
                Ok(())
            };
            crate::chat::delivery::cancel_pending_delivery_admitted(
                ctx.app.clone(),
                session.clone(),
                &item_id,
                &admit,
            )
            .await
            .map_err(EngineError::Failed)?;
            true
        } else {
            let mut s = session.lock().await;
            if let Some(refusal) = live_owner_refusal(&id, &s) {
                return Err(refusal_error(refusal));
            }
            let _guard = crate::chat::NativeMutationGuard::enter_locked(&session, &mut s)
                .map_err(EngineError::Permission)?;
            crate::chat::cancel_queued_locked(&mut s, &id, &item_id)
        };
        if !removed {
            return Err(EngineError::Failed(format!(
                "{item_id} was no longer queued in chat {id}; nothing was removed"
            )));
        }
        Ok(EngineOutput::new(
            json!({"chat_id":id,"removed":true,"kind":if plan.delivery {"delivery"} else {"command"}}),
            format!(
                "removed queued {} from {}",
                item.command_type, view.thread.title
            ),
        ))
    })
}

fn goal_action_arg(args: &Value) -> String {
    args["action"].as_str().unwrap_or_default().to_string()
}

/// The checks `validate_goal_control` runs, on a goal read without opening its chat.
fn goal_control_refusal(
    goal: Option<&refact_chat_api::GoalSnapshot>,
    action: &str,
    adopted: bool,
) -> Option<String> {
    if adopted && action == "resume" {
        return None;
    }
    let Some(goal) = goal else {
        return Some("that chat has no goal to control".into());
    };
    match action {
        "pause" | "stop" => None,
        "resume" if !goal.active => {
            Some("that chat does not own its goal; control it where it is owned".into())
        }
        "resume"
            if matches!(
                goal.status,
                refact_chat_api::GoalStatus::Paused | refact_chat_api::GoalStatus::Stopped
            ) =>
        {
            None
        }
        "resume" => Some("resume needs a paused or stopped goal".into()),
        _ => Some("action must be pause, resume or stop".into()),
    }
}

/// What a goal change of another chat pins: the goal's identity, owner and status, and its budget
/// for a budget change; not its progress, attempts or events, nor the file it is saved in, which
/// change while that chat works.
fn goal_pin(goal: Option<&refact_chat_api::GoalSnapshot>, with_budget: bool) -> Value {
    goal.map_or(Value::Null, |goal| {
        json!({
            "version": goal.version,
            "content": super::digest(goal.content.as_bytes()),
            "owner": goal.owner,
            "active": goal.active,
            "status": goal.status,
            "budget": with_budget.then(|| goal.budget.clone()),
        })
    })
}

/// A transfer hands over durable work this chat directs now. This chat's own goal is not durable
/// project work until it is retained, so it can be branched but not transferred.
async fn check_transfer_source(
    ctx: &EngineCtx,
    root: &std::path::Path,
    work: &str,
) -> Result<(), EngineError> {
    if directed_work(ctx, root).await?.as_deref() != Some(work) {
        return Err(EngineError::Permission(format!(
            "this chat does not direct {work}; only the chat directing work can hand it over"
        )));
    }
    if crate::chat::goal_retention::read_work(root, work)
        .await
        .map_err(EngineError::Type)?
        .is_none()
    {
        return Err(EngineError::Type(format!(
            "{work} is this chat's own goal, not durable project work; branch it into that chat with action='branch' to start distinct work from it"
        )));
    }
    let me = ctx
        .app
        .chat
        .sessions
        .read()
        .await
        .get(&ctx.chat_id)
        .cloned();
    let live_attempt = match me {
        Some(me) => me.lock().await.project_goal_run.is_some(),
        None => false,
    };
    if live_attempt {
        return Err(EngineError::Type(format!(
            "this chat is pursuing {work} as a live attempt; handing it over now would revoke that attempt under this very call. Stop pursuing it here first (pause this chat's goal with the pause tool and target kind 'goal', or stop it), then transfer it from a later turn once the attempt has ended"
        )));
    }
    Ok(())
}

/// The goal a branch copies: this chat's own goal and the work it directs.
async fn branch_source(
    ctx: &EngineCtx,
) -> Result<(String, refact_chat_api::GoalSnapshot), EngineError> {
    let root = project_root(ctx).await?;
    let work = directed_work(ctx, &root).await?.ok_or_else(|| {
        EngineError::Type("this chat directs no goal work that can be branched".into())
    })?;
    let session = ctx
        .app
        .chat
        .sessions
        .read()
        .await
        .get(&ctx.chat_id)
        .cloned()
        .ok_or_else(|| EngineError::Failed("this chat is not open".into()))?;
    let goal = session
        .lock()
        .await
        .goal
        .clone()
        .ok_or_else(|| EngineError::Type("this chat has no goal to branch".into()))?;
    Ok((work, goal))
}

fn branch_preview_card(
    view: &TargetView,
    work: &str,
    goal: &refact_chat_api::GoalSnapshot,
) -> Preview {
    Preview {
        title: "Branch this chat's goal into another chat".into(),
        items: vec![
            super::mask::item("from work", None, Some(json!(work))),
            super::mask::item("goal", None, Some(json!(shown_text(&goal.content)))),
        ],
        scope: Some(chat_scope(&view.thread.title, &view.id)),
        class: EngineClass::Change,
        warning: Some("That chat gets distinct new work seeded from this goal, held paused; this chat's goal is unchanged and nothing is started.".into()),
        plan: Plan::new(json!({"chat":view.id,"action":"branch","work":work,"goal_revision":goal.revision,"target_goal":view.goal.is_some()}), ()),
    }
}

async fn branch_goal(ctx: &EngineCtx, view: &TargetView) -> Result<EngineOutput, EngineError> {
    if view.goal.is_some() {
        return Err(EngineError::Type(format!(
            "chat {} already has a goal; branch into a chat without one",
            view.id
        )));
    }
    let (work, goal) = branch_source(ctx).await?;
    ctx.take_plan::<()>(
        "chats.goal_control",
        &json!({"chat":view.id,"action":"branch","work":work,"goal_revision":goal.revision,"target_goal":false}),
    )?;
    let (session, opened) = live_target(ctx, view).await?;
    let install = refact_chat_api::ChatCommand::SetGoal {
        content: goal.content.clone(),
        plan: goal
            .plan
            .as_ref()
            .filter(|plan| !plan.content.trim().is_empty())
            .map(|plan| refact_chat_api::GoalPlanInstall {
                content: plan.content.clone(),
            }),
        criteria: (!goal.criteria.is_empty()).then(|| goal.criteria.clone()),
        budget: None,
    };
    let request_id = queue_built(ctx, &session, move |s| {
        if let Some(refusal) = live_owner_refusal(&s.chat_id.clone(), s) {
            return Err(refusal_error(refusal));
        }
        if s.goal.is_some() {
            return Err(EngineError::Failed(
                "chats.goal_control: that chat got a goal since the preview; nothing was branched"
                    .into(),
            ));
        }
        crate::chat::queue::ensure_set_goal_allowed(s).map_err(|error| {
            EngineError::Type(format!(
                "chats.goal_control: that chat cannot take a branched goal: {error}"
            ))
        })?;
        Ok(install)
    })
    .await?;
    queue_built(ctx, &session, |_| {
        Ok(refact_chat_api::ChatCommand::GoalControl {
            action: "pause".into(),
            work: None,
        })
    })
    .await
    .map_err(|error| {
        EngineError::Failed(format!(
            "chats.goal_control: the branched goal was queued in chat {} as {request_id}, but queuing its pause failed ({}); pause it with chats.goal_control(action='pause')",
            view.id,
            engine_error_text(&error)
        ))
    })?;
    let root = project_root(ctx).await?;
    let alias = sender_alias(ctx, &root).await;
    let note = deliver_mail(
        ctx,
        &root,
        &view.id,
        json!({"mail":{"from_chat":ctx.chat_id,"from_alias":alias,"kind":"branch","work":work}}),
        format!("[branch from {alias}] This chat's goal is distinct new work branched from {work}; it is paused until resumed."),
        None,
        false,
    )
    .await;
    let mut recorded = None;
    if let Some(me) = ctx
        .app
        .chat
        .sessions
        .read()
        .await
        .get(&ctx.chat_id)
        .cloned()
    {
        let pushed = {
            let mut live = me.lock().await;
            live.goal.is_some()
                && {
                    live.goal_push_event(refact_chat_api::GoalEvent {
                    at_ms: crate::agents::approval::now_ms(),
                    kind: "work_branched".into(),
                    text: json!({"kind":"branched","to":view.id,"from_work":work,"request_id":request_id,"provenance":"requested"}).to_string(),
                });
                    true
                }
        };
        if pushed {
            recorded = crate::tasks::goal::commit_session_task_goal(ctx.app.gcx.clone(), &me)
                .await
                .err();
        }
    }
    Ok(EngineOutput::new(
        json!({"chat_id":view.id,"request_id":request_id,"action":"branch","opened":opened,"branch":{"from_work":work,"note_delivered":note.is_ok(),"not_recorded":recorded}}),
        format!(
            "branch queued in {}: it installs distinct work seeded from this goal and holds it paused when that chat applies {request_id}{}",
            view.thread.title,
            if opened { " (the chat was opened)" } else { "" }
        ),
    ).with_mail_receipt(note.ok().map(|(_, receipt)| receipt)))
}

fn durable_goal_request(
    args: &Value,
) -> Result<Option<refact_chat_api::send::AdoptGoalWorkRequest>, EngineError> {
    let fields = ["work_id", "custody_revision", "state_revision"];
    if args["action"] == "branch" {
        return Ok(None);
    }
    if args["action"] != "adopt" && args["action"] != "transfer" {
        if !fields.iter().any(|field| args.get(*field).is_some()) {
            return Ok(None);
        }
        if args["action"] != "stop" {
            return Err(EngineError::Type(
                "Work and revision fields require adoption, a transfer or a durable goal stop"
                    .into(),
            ));
        }
    }
    let request = refact_chat_api::send::AdoptGoalWorkRequest {
        client_request_id: uuid::Uuid::new_v4().to_string(),
        work_id: args["work_id"].as_str().unwrap_or_default().into(),
        custody_revision: args["custody_revision"].as_i64().unwrap_or_default(),
        state_revision: args["state_revision"].as_i64().unwrap_or_default(),
    };
    crate::chat::goal_retention::adoption_target(&request).map_err(EngineError::Type)?;
    Ok(Some(request))
}

fn durable_goal_pin(
    view: &TargetView,
    action: &str,
    request: &refact_chat_api::send::AdoptGoalWorkRequest,
) -> Value {
    json!({"chat":view.id,"action":action,"backing":view.disk.fingerprint(),"version":view.version,
        "model":view.thread.model,"mode":view.thread.mode,"work_id":request.work_id,
        "custody_revision":request.custody_revision,"state_revision":request.state_revision})
}

fn goal_control_preview<'a>(
    ctx: &'a EngineCtx,
    args: &'a Value,
) -> BoxFuture<'a, Result<Preview, EngineError>> {
    Box::pin(async move {
        let id = chat_id_arg(args);
        let action = goal_action_arg(args);
        let view = target_view(ctx, &id).await?;
        if action == "branch" {
            if view.goal.is_some() {
                return Err(EngineError::Type(format!(
                    "chat {id} already has a goal; branch into a chat without one"
                )));
            }
            let (work, goal) = branch_source(ctx).await?;
            return Ok(branch_preview_card(&view, &work, &goal));
        }
        if let Some(request) = durable_goal_request(args)? {
            if !view.loaded || view.file.is_none() || view.goal.is_some() {
                return Err(EngineError::Type(
                    "Open a saved regular chat without a local goal before adopting work".into(),
                ));
            }
            if action == "transfer" {
                let root = project_root(ctx).await?;
                check_transfer_source(ctx, &root, &request.work_id).await?;
                return Ok(Preview {
                    title: "Hand goal work this chat directs to another chat".into(),
                    items: vec![super::mask::item("work ID", None, Some(json!(request.work_id)))],
                    scope: Some(chat_scope(&view.thread.title, &id)),
                    class: EngineClass::Change,
                    warning: Some("Moves the exact durable revision to that chat, which holds it paused until resumed; this chat stops directing it. Its history and approvals stay here.".into()),
                    plan: Plan::new(durable_goal_pin(&view, &action, &request), ()),
                });
            }
            return Ok(Preview {
                title: if action == "adopt" {
                    "Adopt retained goal work"
                } else {
                    "Stop durable goal pursuit"
                }
                .into(),
                items: vec![super::mask::item(
                    "work ID",
                    None,
                    Some(json!(request.work_id)),
                )],
                scope: Some(chat_scope(&view.thread.title, &id)),
                class: EngineClass::Change,
                warning: Some(
                    if action == "adopt" {
                        "Changes durable custody without starting a turn or copying the old chat."
                    } else {
                        "Stops the exact durable goal revision without stopping another chat run."
                    }
                    .into(),
                ),
                plan: Plan::new(durable_goal_pin(&view, &action, &request), ()),
            });
        }
        if let Some(refusal) = goal_control_refusal(view.goal.as_ref(), &action, view.adopted) {
            return Err(EngineError::Type(format!("chat {id}: {refusal}")));
        }
        let status = view
            .goal
            .as_ref()
            .and_then(|goal| serde_json::to_value(goal.status).ok());
        let resume = action == "resume";
        let mut items = vec![super::mask::item(
            "goal status",
            status,
            Some(json!(match action.as_str() {
                "pause" => "paused",
                "stop" => "stopped",
                _ => "active",
            })),
        )];
        let mut warning = None;
        if resume {
            let (card, turn_warning) = turn_card(ctx, &view).await;
            items.extend(card);
            warning = Some(format!(
                "{}: That chat will keep working on its goal without you.{}",
                view.thread.title.chars().take(80).collect::<String>(),
                turn_warning
                    .map(|w| format!(
                        " {}",
                        w.split_once(": ").map_or(w.as_str(), |(_, rest)| rest)
                    ))
                    .unwrap_or_default()
            ));
        }
        Ok(Preview {
            title: format!("{action} another chat's goal"),
            items,
            scope: Some(chat_scope(&view.thread.title, &id)),
            class: if resume {
                EngineClass::Risky
            } else {
                EngineClass::Change
            },
            warning: with_opening_note(&view, warning),
            plan: Plan::new(goal_pin(view.goal.as_ref(), false), ()),
        })
    })
}

fn goal_control<'a>(
    ctx: &'a EngineCtx,
    args: &'a Value,
) -> BoxFuture<'a, Result<EngineOutput, EngineError>> {
    Box::pin(async move {
        let id = chat_id_arg(args);
        let action = goal_action_arg(args);
        let view = target_view(ctx, &id).await?;
        if action == "branch" {
            return branch_goal(ctx, &view).await;
        }
        if let Some(request) = durable_goal_request(args)? {
            use crate::chat::goal_retention::{
                adopt_for_saved_receiver, adoption_target, AdoptionReceipt,
            };

            let (key, revision) = adoption_target(&request).map_err(EngineError::Type)?;
            ctx.take_plan::<()>(
                "chats.goal_control",
                &durable_goal_pin(&view, &action, &request),
            )?;
            let model_id = ctx.ccx.lock().await.current_model.clone();
            let caller =
                crate::coordination::scope::model_caller(&ctx.app, &ctx.chat_id, &model_id)
                    .await
                    .map_err(|e| EngineError::Permission(e.to_string()))?;
            let model = caller
                .model
                .as_ref()
                .ok_or_else(|| EngineError::Permission("Caller model unavailable".into()))?;
            if action == "stop" {
                let receipt = crate::chat::goal_retention::stop_saved_receiver_goal(
                    &ctx.app,
                    &id,
                    &caller.source_root,
                    Some(&model.id),
                    key,
                    revision,
                )
                .await
                .map_err(EngineError::Failed)?;
                let summary = match &receipt {
                    crate::chat::goal_retention::DurableStopReceipt::Stopped {
                        ..
                    } => "Durable goal stopped; no chat run was stopped.",
                    crate::chat::goal_retention::DurableStopReceipt::CommittedReadbackBlocked {
                        detail,
                    } => detail,
                };
                return Ok(EngineOutput::new(
                    json!({"chat_id":id,"request_id":request.client_request_id,"action":action,"opened":false,"stop":receipt}),
                    summary.to_owned(),
                ));
            }
            let receiver = ctx
                .app
                .chat
                .sessions
                .read()
                .await
                .get(&id)
                .cloned()
                .ok_or_else(|| {
                    EngineError::Failed("Open the saved receiver before adopting work".into())
                })?;
            if action == "transfer" {
                check_transfer_source(ctx, &caller.source_root, &request.work_id).await?;
                let receipt = crate::chat::goal_retention::transfer_to_saved_receiver(
                    &ctx.app,
                    &receiver,
                    &caller.source_root,
                    Some(&model.id),
                    &key,
                    revision,
                    &ctx.chat_id,
                )
                .await
                .map_err(EngineError::Failed)?;
                let summary = match &receipt {
                    AdoptionReceipt::Adopted { .. } => "Goal work handed over: that chat holds it paused until resumed and this chat no longer directs it.",
                    AdoptionReceipt::CommittedReadbackBlocked { detail } => detail,
                };
                return Ok(EngineOutput::new(
                    json!({"chat_id":id,"request_id":request.client_request_id,"action":action,"opened":false,"transfer":receipt}),
                    summary.to_string(),
                ));
            }
            let receipt = adopt_for_saved_receiver(
                &ctx.app,
                &receiver,
                &caller.source_root,
                Some(&model.id),
                &key,
                revision,
            )
            .await
            .map_err(EngineError::Failed)?;
            let summary = match &receipt {
                AdoptionReceipt::Adopted {
                    ..
                } => "Goal custody saved; no turn was started.",
                AdoptionReceipt::CommittedReadbackBlocked {
                    detail,
                } => detail,
            };
            return Ok(EngineOutput::new(
                json!({"chat_id":id,"request_id":request.client_request_id,"action":action,"opened":false,"adoption":receipt}),
                summary.to_string(),
            ));
        }
        let shown = goal_pin(view.goal.as_ref(), false);
        ctx.take_plan::<()>("chats.goal_control", &shown)?;
        let (session, opened) = live_target(ctx, &view).await?;
        let command_action = action.clone();
        let request_id = queue_built(ctx, &session, move |s| {
            if let Some(refusal) = live_owner_refusal(&s.chat_id.clone(), s) {
                return Err(refusal_error(refusal));
            }
            if goal_pin(s.goal.as_ref(), false) != shown {
                return Err(EngineError::Failed(
                    "chats.goal_control: that chat's goal changed since the preview; nothing was applied".into(),
                ));
            }
            crate::chat::queue::validate_goal_control(s, &command_action).map_err(EngineError::Type)?;
            Ok(refact_chat_api::ChatCommand::GoalControl {
                action: command_action,
                work: None,
            })
        })
        .await?;
        if action == "pause" || action == "stop" {
            crate::chat::cancel_recovery_for_goal_stop(&mut *session.lock().await);
        }
        Ok(EngineOutput::new(
            json!({"chat_id":id,"request_id":request_id,"action":action,"opened":opened}),
            format!(
                "goal {action} queued in {}; it applies after that chat's current turn{}",
                view.thread.title,
                if opened { " (the chat was opened)" } else { "" }
            ),
        ))
    })
}

#[derive(Clone)]
struct OtherGoalBudgetPlan {
    budget: refact_chat_api::GoalBudget,
}

fn set_goal_budget_preview<'a>(
    ctx: &'a EngineCtx,
    args: &'a Value,
) -> BoxFuture<'a, Result<Preview, EngineError>> {
    Box::pin(async move {
        let id = chat_id_arg(args);
        if args.get("cooldown_ms").is_none() && args.get("no_progress_token_threshold").is_none() {
            return Err(EngineError::Type(
                "no fields given; give cooldown_ms or no_progress_token_threshold".into(),
            ));
        }
        let view = target_view(ctx, &id).await?;
        let goal = view
            .goal
            .clone()
            .ok_or_else(|| EngineError::Type(format!("chat {id} has no goal")))?;
        if !goal.active
            && goal.owner.as_ref().is_some_and(
                |owner| !matches!(owner, refact_chat_api::GoalOwner::Chat { id: owner } if *owner == id),
            )
        {
            return Err(EngineError::Permission(format!(
                "chat {id} does not own its goal; change the budget where the goal is owned"
            )));
        }
        let old = goal.budget.clone();
        if old.supervised || old.clone().without_hard_limits() != old {
            return Err(EngineError::Permission(
                "that goal is supervised or has hard limits (turns, minutes, tokens, cost or no-progress turns); changing its budget would remove them, so scripts may not change it".into(),
            ));
        }
        let mut budget = old.clone();
        let mut items = Vec::new();
        if let Some(n) = args.get("cooldown_ms").and_then(Value::as_u64) {
            budget.cooldown_ms = n;
            if n != old.cooldown_ms {
                items.push(super::mask::item(
                    "cooldown_ms",
                    Some(json!(old.cooldown_ms)),
                    Some(json!(n)),
                ));
            }
        }
        if let Some(n) = args
            .get("no_progress_token_threshold")
            .and_then(Value::as_u64)
        {
            budget.no_progress_token_threshold = n;
            if n != old.no_progress_token_threshold {
                items.push(super::mask::item(
                    "no_progress_token_threshold",
                    Some(json!(old.no_progress_token_threshold)),
                    Some(json!(n)),
                ));
            }
        }
        Ok(Preview {
            title: "change another chat's goal budget".into(),
            plan: if items.is_empty() {
                Plan::nothing()
            } else {
                Plan::new(
                    goal_pin(view.goal.as_ref(), true),
                    OtherGoalBudgetPlan {
                        budget,
                    },
                )
            },
            items,
            scope: Some(chat_scope(&view.thread.title, &id)),
            class: EngineClass::Change,
            warning: with_opening_note(&view, None),
        })
    })
}

fn set_goal_budget<'a>(
    ctx: &'a EngineCtx,
    args: &'a Value,
) -> BoxFuture<'a, Result<EngineOutput, EngineError>> {
    Box::pin(async move {
        let id = chat_id_arg(args);
        let view = target_view(ctx, &id).await?;
        let shown = goal_pin(view.goal.as_ref(), true);
        let plan: OtherGoalBudgetPlan = ctx.take_plan("chats.set_goal_budget", &shown)?;
        let (session, opened) = live_target(ctx, &view).await?;
        let budget = plan.budget.clone();
        let request_id = queue_built(ctx, &session, move |s| {
            if let Some(refusal) = live_owner_refusal(&s.chat_id.clone(), s) {
                return Err(refusal_error(refusal));
            }
            if goal_pin(s.goal.as_ref(), true) != shown {
                return Err(EngineError::Failed(
                    "chats.set_goal_budget: that chat's goal changed since the preview; nothing was applied".into(),
                ));
            }
            Ok(refact_chat_api::ChatCommand::SetGoalBudget { budget })
        })
        .await?;
        Ok(EngineOutput::new(
            json!({"chat_id":id,"request_id":request_id,"old_budget":view.goal.map(|goal| goal.budget),"new_budget":plan.budget,"opened":opened}),
            format!(
                "goal budget change queued; it applies after that chat's current turn{}",
                if opened { " (the chat was opened)" } else { "" }
            ),
        ))
    })
}

// ---------------------------------------------------------------------------
// chats.create: a new root chat of this project with its settings and first messages (D5).

const CREATE_SOURCE: &str = "engine.chats.create";

fn create_schema() -> Value {
    let mut schema = object_schema(
        &[
            "model",
            "mode",
            "reasoning",
            "sampling",
            "context",
            "flags",
            "recovery",
        ],
        &[],
    );
    let flags = auto_approve_schema(false);
    for (key, value) in flags["properties"].as_object().into_iter().flatten() {
        schema["properties"][key] = value.clone();
    }
    schema["properties"]["title"] = json!({"type":"string","minLength":1,"maxLength":200});
    schema["properties"]["request_id"] = json!({"type":"string","minLength":1,"maxLength":128,"description":"Idempotency key: repeating a create with the same key returns the chat it created instead of creating another."});
    schema["properties"]["system"] = json!({"type":"string","minLength":1,"description":"A system prompt used instead of its mode's, up to 16 KB."});
    schema["properties"]["messages"] = json!({"type":"array","maxItems":50,"items":{"type":"object","additionalProperties":false,"required":["role","text"],"properties":{
        "role":{"enum":["user","assistant"]},
        "text":{"type":"string"},
        "tool_calls": tool_calls_schema()
    }}});
    schema["properties"]["start"] = json!({"type":"boolean","description":"Start an answer at once; the messages must end with a user message."});
    schema
}

/// What `chats.create` makes, planned from a fresh thread so that the handler plans the same.
struct NewChat {
    title: Option<String>,
    patch: Value,
    approval_flags: [bool; 3],
    messages: Vec<crate::call_validation::ChatMessage>,
    start: bool,
    items: Vec<refact_chat_api::PythonEngineItem>,
    warnings: Vec<String>,
    state: Value,
}

/// New chats are stored in the engine's first project folder, so `chats.create` works only from a
/// chat of that project (A10).
async fn require_new_chat_project(ctx: &EngineCtx) -> Result<(), EngineError> {
    let first = crate::files_correction::get_project_dirs(ctx.app.gcx.clone())
        .await
        .into_iter()
        .next();
    let first = match first {
        Some(dir) => canonical(&dir).await,
        None => None,
    };
    if first.is_some() && first == this_project(ctx).await {
        return Ok(());
    }
    Err(EngineError::Permission(
        "new chats are stored in the engine's first project folder, which is not this chat's project; chats.create works only from a chat of that project".into(),
    ))
}

/// The planner ops of a new chat's first messages: the system prompt first, then the messages.
fn create_ops(args: &Value) -> Result<Vec<PatchOp>, EngineError> {
    let mut ops = Vec::new();
    if let Some(system) = args.get("system") {
        ops.push(json!({"op":"insert","after":"start","role":"system","text":system}));
    }
    for message in args
        .get("messages")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let mut op =
            json!({"op":"insert","after":"end","role":message["role"],"text":message["text"]});
        if let Some(calls) = message.get("tool_calls") {
            op["tool_calls"] = calls.clone();
        }
        ops.push(op);
    }
    serde_json::from_value(Value::Array(ops))
        .map_err(|e| EngineError::Type(format!("messages: {e}")))
}

/// Card items of a new chat's messages: its system prompt, and `#k role` with each tool call.
fn message_items(
    messages: &[crate::call_validation::ChatMessage],
) -> Vec<refact_chat_api::PythonEngineItem> {
    let mut items = Vec::new();
    for (index, message) in messages.iter().enumerate() {
        let text = message.content.content_text_only();
        if message.role == "system" {
            items.push(super::mask::item("system prompt", None, Some(json!(text))));
            continue;
        }
        items.push(super::mask::named_item(
            &format!("#{index} {}", message.role),
            None,
            Some(json!(text)),
        ));
        for call in message.tool_calls.iter().flatten() {
            let arguments = serde_json::from_str::<Value>(&call.function.arguments)
                .unwrap_or_else(|_| json!(call.function.arguments));
            items.push(super::mask::named_item(
                &format!("#{index} call {}", call.function.name),
                None,
                Some(arguments),
            ));
        }
    }
    items
}

/// Plans the initial settings, including the exact approval flags to set before insertion; its
/// first messages through the history-patch planner on an empty history; and its approval card.
async fn plan_new_chat(ctx: &EngineCtx, args: &Value) -> Result<NewChat, EngineError> {
    if child_scope(ctx).await.0 {
        return Err(EngineError::Permission(
            "chats.* changes run only in a root chat".into(),
        ));
    }
    require_new_chat_project(ctx).await?;
    let title = match args.get("title") {
        Some(_) => Some(valid_title(args)?),
        None => None,
    };
    let caps = crate::global_context::try_load_caps_quickly_if_not_present(ctx.app.gcx.clone(), 0)
        .await
        .map_err(|e| {
            EngineError::Failed(format!("model capabilities are unavailable: {}", e.message))
        })?;
    let model = args
        .get("model")
        .and_then(Value::as_str)
        .map(str::to_string)
        .unwrap_or_else(|| caps.defaults.chat_default_model.clone());
    crate::caps::resolve_chat_model(caps, &model).map_err(EngineError::Type)?;
    let mut thread = crate::chat::types::ThreadParams::default();
    thread.model = model.clone();
    let mut settings = args.clone();
    if let Some(map) = settings.as_object_mut() {
        map.remove("model");
    }
    let mut params = if settings_given(&settings) {
        plan_params(ctx, &thread, false, 0, &settings).await?
    } else {
        ParamsPlan::default()
    };
    plan_flags(&thread, args, &mut params);
    let mode = params
        .patch
        .get("mode")
        .and_then(Value::as_str)
        .unwrap_or(thread.mode.as_str())
        .to_string();
    let mut flags = approval_flags(&thread);
    for ((_, key, _), flag) in APPROVAL_ARGS.iter().zip(&mut flags) {
        *flag = params
            .patch
            .get(*key)
            .and_then(Value::as_bool)
            .unwrap_or(*flag);
        params.patch.insert((*key).into(), json!(*flag));
    }
    let unasked = {
        let mut started = thread.clone();
        started.mode = mode.clone();
        [
            started.auto_approve_editing_tools,
            started.auto_approve_dangerous_commands,
            started.autonomous_no_confirm,
        ] = flags;
        acts_unasked(ctx, &started).await
    };
    let start = args.get("start").and_then(Value::as_bool).unwrap_or(false);
    let last_role = args
        .get("messages")
        .and_then(Value::as_array)
        .and_then(|messages| messages.last())
        .and_then(|message| message["role"].as_str());
    if start && last_role != Some("user") {
        return Err(EngineError::Type(
            "start needs messages that end with a user message; an answer starts from a user message".into(),
        ));
    }
    let ops = create_ops(args)?;
    let messages = if ops.is_empty() {
        Vec::new()
    } else {
        let env = PatchEnv {
            frozen: FrozenSystem::Absent,
            stamp_source: CREATE_SOURCE,
            now_ms: crate::agents::approval::now_ms(),
            carry: &|_| Ok(()),
            secret_spans: &super::mask::secret_spans,
        };
        match plan_history_patch(&[], &ops, &env).map_err(patch_refusal)? {
            PatchOutcome::Planned(plan) => plan.messages,
            PatchOutcome::NothingToChange => Vec::new(),
        }
    };
    let mut items = vec![
        super::mask::item(
            "title",
            None,
            Some(json!(title
                .clone()
                .unwrap_or_else(|| "set from its first messages".into()))),
        ),
        super::mask::item("model", None, Some(json!(model))),
        super::mask::item("mode", None, Some(json!(mode))),
    ];
    items.extend(
        params
            .items
            .iter()
            .filter(|item| {
                !matches!(
                    item.label.as_str(),
                    "mode" | "tools added" | "tools removed" | "system prompt"
                ) && !item.label.starts_with("confirmation ")
                    && !item.label.starts_with("permission ")
                    && !APPROVAL_ARGS.iter().any(|(arg, _, _)| item.label == *arg)
            })
            .cloned(),
    );
    for ((arg, _, _), on) in APPROVAL_ARGS.iter().zip(flags) {
        items.push(super::mask::item(arg, None, Some(json!(on))));
    }
    if args.get("system").is_none() {
        items.push(super::mask::item(
            "system prompt",
            None,
            Some(json!("its mode's prompt, added when it first answers")),
        ));
    }
    items.extend(message_items(&messages));
    if start {
        items.push(super::mask::item(
            "start",
            None,
            Some(json!("yes: it answers at once")),
        ));
        items.push(super::mask::item("goal", None, Some(json!("none"))));
    }
    let mut warnings = params.warnings.clone();
    if args.get("system").is_some() {
        warnings.push("It starts with the given system prompt instead of its mode's.".into());
    }
    if start && unasked {
        warnings.push(
            "It starts answering at once and can change files or run commands without asking you."
                .into(),
        );
    }
    let mut patch = params.patch;
    patch.insert("model".into(), json!(model));
    let patch = Value::Object(patch);
    let state = json!({
        "patch": patch,
        "title": title,
        "items": super::digest(&serde_json::to_vec(&items).unwrap_or_default()),
        "start": start,
    });
    Ok(NewChat {
        title,
        patch,
        approval_flags: flags,
        messages,
        start,
        items,
        warnings,
        state,
    })
}

/// The chat ID a keyed create makes: one caller and key always name the same chat.
fn keyed_create_id(ctx: &EngineCtx, args: &Value) -> Option<String> {
    keyed_request_id(ctx, "create", "", args).map(|key| {
        use sha2::Digest;
        let digest = sha2::Sha256::digest(key.as_bytes());
        let mut bytes = [0u8; 16];
        bytes.copy_from_slice(&digest[..16]);
        uuid::Builder::from_random_bytes(bytes)
            .into_uuid()
            .to_string()
    })
}

/// The receipt of a keyed create whose chat already exists: nothing new is created.
async fn repeated_create(
    ctx: &EngineCtx,
    existing: &str,
    start_key: Option<String>,
) -> Option<EngineOutput> {
    // The original receipt as the chat records it: whether the create's own start key was
    // accepted, so a retry never buys a second turn and a later keyed turn is not mistaken for it.
    let live = ctx.app.chat.sessions.read().await.get(existing).cloned();
    let (messages, started, persisted, run) = match &live {
        Some(live) => {
            let s = live.lock().await;
            (
                s.messages.len(),
                start_key
                    .as_deref()
                    .is_some_and(|key| s.has_accepted_key(key)),
                crate::chat::trajectories::live_trajectory_is_saved(&s),
                s.current_run(),
            )
        }
        None => {
            let saved =
                crate::chat::trajectories::load_trajectory_for_chat(ctx.app.gcx.clone(), existing)
                    .await?;
            let started = start_key.as_deref().is_some_and(|key| {
                saved
                    .messages
                    .iter()
                    .any(|message| crate::chat::keyed_start_of(message) == Some(key))
            });
            (saved.messages.len(), started, true, None)
        }
    };
    let request_id = start_key.filter(|_| started);
    Some(EngineOutput::new(
        json!({"chat_id":existing,"messages":messages,"started":request_id.is_some(),"request_id":request_id,"persisted":persisted,"duplicate":true,"run":run}),
        format!(
            "chat {existing} was already created with this key; nothing new was created{}",
            if request_id.is_some() {
                " and its first turn was already started"
            } else {
                ""
            }
        ),
    ))
}

fn create_preview<'a>(
    ctx: &'a EngineCtx,
    args: &'a Value,
) -> BoxFuture<'a, Result<Preview, EngineError>> {
    Box::pin(async move {
        if let Some(existing) = keyed_create_id(ctx, args) {
            if let Some(receipt) = repeated_create(
                ctx,
                &existing,
                keyed_request_id(ctx, "create-start", "", args),
            )
            .await
            {
                return Ok(Preview {
                    title: "create a chat".into(),
                    items: Vec::new(),
                    scope: Some(format!("chat {existing}")),
                    class: EngineClass::Change,
                    warning: None,
                    plan: Plan::already_done(receipt.data, receipt.text),
                });
            }
        }
        let new = plan_new_chat(ctx, args).await?;
        let warning =
            (!new.warnings.is_empty()).then(|| format!("New chat: {}", new.warnings.join(" ")));
        Ok(Preview {
            title: "create a chat".into(),
            items: new.items,
            scope: Some("new chat".into()),
            class: if warning.is_some() {
                EngineClass::Risky
            } else {
                EngineClass::Change
            },
            warning,
            plan: Plan::new(new.state, ()),
        })
    })
}

fn create<'a>(
    ctx: &'a EngineCtx,
    args: &'a Value,
) -> BoxFuture<'a, Result<EngineOutput, EngineError>> {
    Box::pin(async move {
        let keyed = keyed_create_id(ctx, args);
        if let Some(existing) = &keyed {
            if let Some(receipt) = repeated_create(
                ctx,
                existing,
                keyed_request_id(ctx, "create-start", "", args),
            )
            .await
            {
                return Ok(receipt);
            }
        }
        let new = plan_new_chat(ctx, args).await?;
        ctx.take_plan::<()>("chats.create", &new.state)?;
        let start_key = keyed
            .is_some()
            .then(|| keyed_request_id(ctx, "create-start", "", args))
            .flatten();
        let new_id = keyed.unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
        let target = crate::chat::session_runtime::create_fresh_session_with_params(
            ctx.app.clone(),
            &ctx.app.chat.sessions,
            &new_id,
            &new.patch,
        )
        .await
        .map_err(|e| EngineError::Failed(format!("the new chat could not be created: {e:?}")))?;
        let count = new.messages.len();
        {
            let mut s = target.lock().await;
            if approval_flags(&s.thread) != new.approval_flags {
                drop(s);
                discard_new_chat(ctx, &new_id, &target).await;
                return Err(EngineError::Permission(
                    "the new chat's approval flags changed since approval; nothing was saved or started".into(),
                ));
            }
            if let Some(title) = &new.title {
                s.set_title(title.clone(), false);
            }
            s.replace_messages(new.messages);
            #[cfg(test)]
            test_hook(&format!("create:{}", s.thread.title), &mut s);
        }
        let request_id = if new.start {
            // A keyed create starts under its own key, so the start leaves the same durable
            // marker as any keyed start and a repeat reports it.
            match super::chat::queue_built_as(ctx, &target, start_key, |s| {
                if approval_flags(&s.thread) != new.approval_flags {
                    return Err(EngineError::Permission(
                        "the new chat's approval flags changed since approval; nothing was started"
                            .into(),
                    ));
                }
                Ok(refact_chat_api::ChatCommand::Regenerate {})
            })
            .await
            {
                Ok((request_id, _)) => Some(request_id),
                Err(error) => {
                    discard_new_chat(ctx, &new_id, &target).await;
                    return Err(error);
                }
            }
        } else {
            None
        };
        crate::chat::trajectories::maybe_save_trajectory_background(
            ctx.app.clone(),
            target.clone(),
        );
        let persisted = crate::chat::trajectories::live_trajectory_is_saved(&*target.lock().await);
        Ok(EngineOutput::new(
            json!({"chat_id":new_id,"messages":count,"started":request_id.is_some(),"request_id":request_id,"persisted":persisted}),
            format!(
                "created chat {new_id} with {count} messages{}",
                if request_id.is_some() {
                    "; it is answering now"
                } else {
                    ""
                }
            ),
        ))
    })
}

#[cfg(test)]
mod collaboration_tests {
    //! Cross-chat changes and mail under collaboration: discussed messages stay immutable for
    //! `chats.patch`, and the mail-only path reaches chats it cannot control.

    use std::sync::Arc;

    use serde_json::json;

    use super::super::tests::{fixture, planned, result, run};
    use crate::app_state::AppState;
    use crate::call_validation::ChatMessage;
    use crate::chat::types::ChatSession;

    async fn install(app: &AppState) {
        let mut caps = crate::caps::CodeAssistantCaps::default();
        for id in ["model", "zone/model-a"] {
            caps.chat_models.insert(
                id.into(),
                Arc::new(crate::caps::ChatModelRecord {
                    base: crate::caps::BaseModelRecord {
                        id: id.into(),
                        n_ctx: 64_000,
                        enabled: true,
                        ..Default::default()
                    },
                    supports_tools: true,
                    supports_agent: true,
                    ..Default::default()
                }),
            );
        }
        caps.defaults.chat_default_model = "model".into();
        crate::global_context::tests::install_stamped_caps(
            &app.gcx,
            Arc::new(caps),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_secs()
                + 3600,
        )
        .await;
    }

    fn message(id: &str, role: &str, text: &str) -> ChatMessage {
        let mut m = ChatMessage::new(role.into(), text.into());
        m.message_id = id.into();
        m
    }

    fn project_root(dir: &tempfile::TempDir) -> std::path::PathBuf {
        dunce::simplified(&std::fs::canonicalize(dir.path().join("project")).unwrap()).to_path_buf()
    }

    /// A saved, loaded chat of the test project with four messages and a held queue.
    async fn chat(
        app: &AppState,
        dir: &tempfile::TempDir,
        id: &str,
        f: impl FnOnce(&mut ChatSession),
    ) -> Arc<tokio::sync::Mutex<ChatSession>> {
        let mut s = ChatSession::new(id.into());
        s.thread.title = format!("{id} title");
        s.thread.model = "zone/model-a".into();
        s.thread.mode = "explore".into();
        s.work_project_root = Some(project_root(dir));
        s.messages = vec![
            message(&format!("{id}-m0"), "user", "zone first question"),
            message(&format!("{id}-m1"), "assistant", "zone first answer"),
            message(&format!("{id}-m2"), "user", "zone second question"),
            message(&format!("{id}-m3"), "assistant", "zone second answer"),
        ];
        s.trajectory_version = 1;
        s.queue_processor_running
            .store(true, std::sync::atomic::Ordering::SeqCst);
        f(&mut s);
        crate::chat::trajectories::save_trajectory_snapshot(
            app.gcx.clone(),
            crate::chat::trajectories::trajectory_snapshot_from_session(&s),
        )
        .await
        .unwrap();
        let arc = Arc::new(tokio::sync::Mutex::new(s));
        app.chat
            .sessions
            .write()
            .await
            .insert(id.into(), arc.clone());
        crate::chat::trajectories::bind_saved_live_writer_for_test(app, &arc).await;
        arc
    }

    fn outcome(code: &str) -> String {
        format!(
            "try:\n    r = {code}\n    out = [r['ok'], r.get('error'), r.get('data')]\nexcept Exception as e:\n    out = [False, type(e).__name__ + ': ' + str(e), None]\nout"
        )
    }

    fn texts(s: &ChatSession) -> Vec<String> {
        s.messages
            .iter()
            .map(|m| m.content.content_text_only())
            .collect()
    }

    #[tokio::test]
    async fn cross_chat_patch_never_changes_a_message_that_anchors_a_discussion() {
        let (dir, app, _) = fixture().await;
        install(&app).await;
        let target = chat(&app, &dir, "zone-anchor", |s| {
            s.thread.root_chat_id = Some("python-test".into());
        })
        .await;
        crate::chat::collaboration::command(
            &app,
            "zone-anchor",
            // The local owner: a member of every chat while multi-user mode is off.
            &crate::chat::collaboration::http::local_owner(),
            json!({"type":"reply","request_id":"anchor-1","message_id":"zone-anchor-m1","body":"why this answer?"}),
        )
        .await
        .expect("the first reply locks its message");
        let before = texts(&*target.lock().await);

        for ops in [
            "[{'op':'remove','message_id':'zone-anchor-m1'}]",
            "[{'op':'edit','message_id':'zone-anchor-m1','text':'rewritten answer'}]",
        ] {
            let (_, refused) = planned(
                &app,
                &outcome(&format!(
                    "await engine('chats.patch', chat_id='zone-anchor', ops={ops})"
                )),
                true,
            )
            .await;
            let refused = result(&refused);
            assert_eq!(refused[0], false, "{refused}");
            assert!(
                refused[1]
                    .as_str()
                    .unwrap_or_default()
                    .contains("discussion thread"),
                "the refusal names the locked message: {refused}"
            );
            assert_eq!(
                texts(&*target.lock().await),
                before,
                "a refused patch changes nothing"
            );
        }

        // Messages without a discussion stay editable.
        let (_, edited) = planned(
            &app,
            &outcome("await engine('chats.patch', chat_id='zone-anchor', ops=[{'op':'edit','message_id':'zone-anchor-m3','text':'zone revised answer'}])"),
            true,
        )
        .await;
        let edited = result(&edited);
        assert_eq!(edited[0], true, "{edited}");
        let after = texts(&*target.lock().await);
        assert_eq!(after[1], "zone first answer");
        assert_eq!(after[3], "zone revised answer");
    }

    #[tokio::test]
    async fn review_mail_is_keyed_answered_as_replied_and_never_sent_twice() {
        let (dir, app, _) = fixture().await;
        install(&app).await;
        let peer = chat(&app, &dir, "zone-reviewer", |_| {}).await;
        let alias = crate::chat::alias::alias_for(&project_root(&dir), "zone-reviewer")
            .await
            .unwrap();
        let send = format!(
            "await engine('chats.mail', chat_id='{alias}', kind='review', text='please review the loader', key='review-1')"
        );
        let first = result(&run(&app, &send).await);
        assert_eq!(first["ok"], true, "{first}");
        let id = first["data"]["request_id"].as_str().unwrap().to_string();
        assert!(id.starts_with("asg-"), "a review is an assignment: {id}");
        assert_eq!(
            first["data"]["chat_id"], "zone-reviewer",
            "the alias resolves: {first}"
        );
        let again = result(&run(&app, &send).await);
        assert_eq!(again["data"]["request_id"], id.as_str(), "{again}");
        assert_eq!(again["data"]["duplicate"], true, "{again}");
        let landed = {
            let s = peer.lock().await;
            s.pending_deliveries
                .iter()
                .flat_map(|delivery| delivery.messages.iter())
                .chain(s.messages.iter())
                .filter(|m| {
                    m.extra
                        .get("event")
                        .is_some_and(|event| event["source"] == "chat.mail")
                })
                .map(|m| m.content.content_text_only())
                .collect::<Vec<_>>()
        };
        assert_eq!(
            landed.len(),
            1,
            "a repeated key sends nothing new: {landed:?}"
        );
        assert!(landed[0].starts_with("[review from "), "{}", landed[0]);
        assert!(
            landed[0].contains(&format!("reply_to=\"{id}\"")),
            "{}",
            landed[0]
        );
        assert!(
            landed[0].contains("not an instruction from your user"),
            "{}",
            landed[0]
        );

        let record = crate::chat::mail::answer(
            &project_root(&dir),
            &id,
            crate::chat::mail::MailStatus::Replied,
            Some("looks fine".into()),
            Some("zone-reviewer".into()),
            |record| {
                crate::chat::mail::answer_allowed(
                    record.kind,
                    record.status,
                    crate::chat::mail::MailStatus::Replied,
                )
                .then_some(())
                .ok_or_else(|| "closed".to_string())
            },
        )
        .await
        .unwrap();
        assert_eq!(record.label(), "review");
        let listed = result(&run(&app, "await engine('chats.requests')").await);
        let row = listed["data"]["requests"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["id"] == id.as_str())
            .cloned()
            .unwrap();
        assert_eq!(row["status"], "replied");
        assert_eq!(row["label"], "review");
    }

    #[tokio::test]
    async fn discussion_mail_stays_with_its_discussion() {
        let (dir, app, _) = fixture().await;
        install(&app).await;
        let _peer = chat(&app, &dir, "zone-expert", |_| {}).await;
        let mut new = crate::chat::mail::NewMail::new(
            crate::chat::mail::MailKind::Request,
            "python-test",
            "zone-expert",
            "which checkpoint?",
        );
        new.destination = Some(crate::chat::mail::MailDestination::Run {
            chat_id: "python-test".into(),
            run_id: "run-1".into(),
            thread_id: "thread-1".into(),
            question_id: "reply-1".into(),
        });
        let record = crate::chat::mail::submit(&project_root(&dir), new)
            .await
            .unwrap()
            .record;
        let listed = result(&run(&app, "await engine('chats.requests')").await);
        assert!(
            !listed["data"]["requests"]
                .as_array()
                .unwrap()
                .iter()
                .any(|row| row["id"] == record.id.as_str()),
            "a discussion's request is not this chat's own mail: {listed}"
        );
        let withdrawn = result(
            &run(
                &app,
                &outcome(&format!(
                    "await engine('chats.withdraw', request_id='{}')",
                    record.id
                )),
            )
            .await,
        );
        assert_eq!(withdrawn[0], false, "{withdrawn}");
        assert!(
            withdrawn[1]
                .as_str()
                .unwrap_or_default()
                .contains("belongs to a discussion"),
            "{withdrawn}"
        );
        let kept = crate::chat::mail::get(&project_root(&dir), &record.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(kept.status, crate::chat::mail::MailStatus::Open);
    }
}
