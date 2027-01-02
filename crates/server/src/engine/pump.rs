//! Live provider event stream pump: turns normalized [`nc_agent::Event`]s into batched
//! store events and real-time text deltas.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Weak};

use nc_agent::{AgentSession, Block, BlockKey, DeltaKind};
use nc_protocol::{Delta, Event, ItemKind, Outcome, Resolution, ToolCall};
use tokio::sync::mpsc;

use super::{FLUSH_EVERY, Inner, Push, new_id};

/// What the pump knows about the current turn.
#[derive(Default)]
struct TurnState {
    turn_id: Option<String>,
    items: HashMap<BlockKey, String>,
    finished: HashSet<String>,
    /// tool_use_id → item id.
    tools: HashMap<String, String>,
    /// Streamed text not yet in the log, in arrival order.
    pending: Vec<(String, String)>,
    /// Thinking items not yet in the log: they appear once they have text, never empty.
    unstarted: HashSet<String>,
    /// A background task finished while no turn was running; the agent is about to start one.
    notice: Option<String>,
}

/// Turn one session's adapter events into store events until the process exits.
pub(super) async fn pump(
    inner: Weak<Inner>,
    thread_id: String,
    session: Arc<dyn AgentSession>,
    mut events: mpsc::UnboundedReceiver<nc_agent::Event>,
    // The agent's authorities, kept for as long as it runs: a sealed one is a file that goes
    // when this does.
    _held: Vec<provable_trust::Acquired>,
    // Per-session MCP bridge credentials; dropping revokes the Biscuit token and removes the file.
    _mcp_guard: Option<super::McpSessionGuard>,
) {
    // Only a weak handle on the session, so dropping the engine still kills the process.
    let session = Arc::downgrade(&session);
    let mut st = TurnState::default();
    let mut tick = tokio::time::interval(FLUSH_EVERY);
    loop {
        tokio::select! {
            ev = events.recv() => {
                let Some(ev) = ev else { break };
                let Some(inner) = inner.upgrade() else { break };
                let exited = matches!(ev, nc_agent::Event::Exited { .. });
                let (is_current, run_turn) = {
                    let mut runs = inner.runs.lock().unwrap();
                    if let Some(me) = session.upgrade()
                        && let Some(r) = runs.get(&thread_id)
                        && Arc::ptr_eq(&r.session, &me)
                    {
                        let turn = r.turn_id.clone();
                        if exited {
                            runs.remove(&thread_id);
                        }
                        (true, turn)
                    } else {
                        (false, None)
                    }
                };
                if !is_current {
                    if exited {
                        break;
                    }
                    continue;
                }
                handle(&inner, &thread_id, &session, run_turn, &mut st, ev).await;
                if exited {
                    break;
                }
            }
            _ = tick.tick() => {
                let Some(inner) = inner.upgrade() else { break };
                let is_current_turn = {
                    let runs = inner.runs.lock().unwrap();
                    session.upgrade().is_some_and(|me| {
                        runs.get(&thread_id).is_some_and(|r| {
                            Arc::ptr_eq(&r.session, &me)
                                && st.turn_id.is_some()
                                && r.turn_id == st.turn_id
                        })
                    })
                };
                if is_current_turn {
                    flush(&inner, &thread_id, &mut st);
                }
            }
        }
    }
}

/// A request's id in the log. The provider's ids are only unique within one process, so the
/// turn's id goes in front.
fn request_id(turn_id: &str, provider_id: &str) -> String {
    format!("{turn_id}/{provider_id}")
}

pub(super) fn provider_request_id(logged: &str) -> &str {
    logged.rsplit_once('/').map_or(logged, |(_, id)| id)
}

pub(super) fn record(inner: &Inner, events: Vec<Event>) {
    if let Err(e) = inner.append(events) {
        tracing::warn!(error = %e, "provider event not recorded");
    }
}

fn flush(inner: &Inner, thread_id: &str, st: &mut TurnState) {
    if st.pending.is_empty() {
        return;
    }
    let events = st
        .pending
        .drain(..)
        .map(|(item_id, text)| Event::ItemTextAppended {
            thread_id: thread_id.to_owned(),
            item_id,
            text,
        })
        .collect();
    record(inner, events);
}

async fn handle(
    inner: &Inner,
    thread_id: &str,
    session: &Weak<dyn AgentSession>,
    run_turn: Option<String>,
    st: &mut TurnState,
    ev: nc_agent::Event,
) {
    use nc_agent::Event as A;
    let tid = || thread_id.to_owned();
    // Bind strictly to the turn id submitted to THIS session (`run_turn`), never to another
    // session's active turn in the store. Session-level `Init` never binds `st.turn_id`.
    if !matches!(ev, A::Init { .. } | A::Exited { .. })
        && st.turn_id.as_deref() != run_turn.as_deref()
    {
        *st = TurnState::default();
        st.turn_id = run_turn.clone();
    }
    if st.turn_id.is_none()
        && matches!(
            ev,
            A::BlockStarted { .. } | A::BlockDone { .. } | A::PermissionRequest(_)
        )
    {
        own_turn(inner, thread_id, session, st).await;
    }
    match ev {
        A::Init { session_id, .. } => {
            if !session_id.is_empty() {
                let current = inner
                    .store
                    .lock()
                    .unwrap()
                    .thread(thread_id)
                    .ok()
                    .flatten()
                    .map(|d| d.thread.provider_session_id);
                if current.as_deref() != Some(session_id.as_str()) {
                    record(
                        inner,
                        vec![Event::SessionBound {
                            thread_id: tid(),
                            provider_session_id: session_id,
                        }],
                    );
                }
            }
        }
        A::ModeFallback {
            requested,
            effective,
            reason,
        } => {
            tracing::warn!(
                thread = %thread_id,
                requested = %requested,
                effective = %effective,
                reason = %reason,
                "provider permission mode fell back conservatively"
            );
            let mut events = vec![Event::ThreadModeSet {
                thread_id: tid(),
                permission_mode: effective.clone(),
            }];
            if let Some(turn_id) = st.turn_id.clone() {
                let item_id = new_id();
                let tool_use_id = format!("{turn_id}/mode_fallback");
                events.push(Event::ItemStarted {
                    thread_id: tid(),
                    turn_id,
                    item_id: item_id.clone(),
                    kind: ItemKind::ToolCall,
                    text: String::new(),
                    tool: Some(ToolCall {
                        tool_use_id,
                        name: "PermissionMode".into(),
                        input: serde_json::json!({
                            "summary": format!("{requested} unavailable → {effective}"),
                            "requested": requested,
                            "effective": effective,
                        }),
                    }),
                    sender: None,
                });
                events.push(Event::ItemFinished {
                    thread_id: tid(),
                    item_id: item_id.clone(),
                    text: None,
                    tool_input: None,
                    aborted: false,
                });
                events.push(Event::ToolResultRecorded {
                    thread_id: tid(),
                    item_id,
                    content: serde_json::Value::String(reason),
                    is_error: true,
                });
            }
            record(inner, events);
        }
        A::TaskNotification { summary } => {
            // During a turn the model hears of it there; otherwise the agent starts a turn.
            if st.turn_id.is_none() {
                st.notice = Some(summary);
            }
        }
        A::BlockStarted { key, block, .. } => {
            flush(inner, thread_id, st);
            start_item(inner, thread_id, st, key, &block);
        }
        A::Delta { key, kind, text } => {
            if kind == DeltaKind::ToolInput {
                return; // the final input comes with the finished block
            }
            let Some(item_id) = st.items.get(&key).cloned() else {
                return;
            };
            if st.finished.contains(&item_id) {
                return;
            }
            if st.unstarted.contains(&item_id) {
                if text.trim().is_empty() {
                    return;
                }
                materialize(inner, thread_id, st, &item_id);
            }
            let _ = inner.pushes.send(Push::Delta(Delta {
                thread_id: tid(),
                item_id: item_id.clone(),
                text: text.clone(),
            }));
            match st.pending.last_mut() {
                Some((id, t)) if *id == item_id => t.push_str(&text),
                _ => st.pending.push((item_id, text)),
            }
        }
        A::BlockDone {
            key,
            block,
            aborted,
            ..
        } => {
            flush(inner, thread_id, st);
            if !st.items.contains_key(&key) {
                start_item(inner, thread_id, st, key.clone(), &block);
            }
            let Some(item_id) = st.items.get(&key).cloned() else {
                return;
            };
            if !st.finished.insert(item_id.clone()) {
                return;
            }
            if st.unstarted.contains(&item_id) {
                // A thinking block: shown only if it ended up with text.
                if matches!(&block, Block::Thinking { text } if text.trim().is_empty()) {
                    st.unstarted.remove(&item_id);
                    return;
                }
                materialize(inner, thread_id, st, &item_id);
            }
            let (text, tool_input) = match block {
                Block::Text { text } | Block::Thinking { text } => (Some(text), None),
                Block::ToolUse { input, .. } => (None, Some(input)),
                Block::Other { .. } => (None, None),
            };
            record(
                inner,
                vec![Event::ItemFinished {
                    thread_id: tid(),
                    item_id,
                    text,
                    tool_input,
                    aborted,
                }],
            );
        }
        A::ToolResult {
            tool_use_id,
            content,
            is_error,
            ..
        } => {
            if let Some(item_id) = st.tools.get(&tool_use_id).cloned() {
                record(
                    inner,
                    vec![Event::ToolResultRecorded {
                        thread_id: tid(),
                        item_id,
                        content,
                        is_error,
                    }],
                );
            }
        }
        A::PermissionRequest(req) => {
            flush(inner, thread_id, st);
            let Some(turn_id) = st.turn_id.clone() else {
                return;
            };
            record(
                inner,
                vec![Event::RequestOpened {
                    thread_id: tid(),
                    turn_id: turn_id.clone(),
                    request_id: request_id(&turn_id, &req.id),
                    item_id: req.tool_use_id.and_then(|t| st.tools.get(&t).cloned()),
                    tool_name: req.tool_name,
                    input: req.input,
                    description: req.description,
                }],
            );
        }
        A::PermissionWithdrawn { id } => {
            let Some(turn_id) = &st.turn_id else { return };
            let _ = inner.append(vec![Event::RequestResolved {
                thread_id: tid(),
                request_id: request_id(turn_id, &id),
                resolution: Resolution::Expired,
            }]);
        }
        A::TurnEnded(end) => {
            flush(inner, thread_id, st);
            if let Some(turn_id) = st.turn_id.take() {
                if let Some(me) = session.upgrade() {
                    let mut runs = inner.runs.lock().unwrap();
                    if let Some(r) = runs.get_mut(thread_id)
                        && Arc::ptr_eq(&r.session, &me)
                        && r.turn_id.as_deref() == Some(turn_id.as_str())
                    {
                        r.turn_id = None;
                    }
                }
                let outcome = match end.outcome {
                    nc_agent::Outcome::Completed => Outcome::Completed,
                    nc_agent::Outcome::Interrupted => Outcome::Interrupted,
                    nc_agent::Outcome::Failed => Outcome::Failed,
                };
                let error = (outcome == Outcome::Failed)
                    .then(|| end.result.clone().unwrap_or_else(|| end.errors.join("; ")));
                record(
                    inner,
                    vec![Event::TurnEnded {
                        thread_id: tid(),
                        turn_id,
                        outcome,
                        cause: None,
                        error,
                        cost_usd: end.cost_usd,
                    }],
                );
            }
            *st = TurnState::default();
        }
        A::Exited { code, stderr_tail } => {
            flush(inner, thread_id, st);
            if inner.shutting_down.load(Ordering::SeqCst) {
                return; // leave the turn running, for the next start to continue
            }
            let turn_id = st.turn_id.take().or(run_turn);
            if let Some(turn_id) = turn_id {
                record(
                    inner,
                    vec![Event::TurnEnded {
                        thread_id: tid(),
                        turn_id,
                        outcome: Outcome::Failed,
                        cause: Some("provider_exited".into()),
                        error: Some(format!(
                            "agent exited ({code:?}): {}",
                            stderr_tail.join("\n")
                        )),
                        cost_usd: None,
                    }],
                );
            }
        }
    }
}

/// The agent is working with no turn of ours running: it started one by itself (a background
/// command finished). Serializes on `thread_op_lock` and revalidates session ownership and
/// thread liveness before committing `TurnStarted` so a retired pump can never orphan a turn.
async fn own_turn(
    inner: &Inner,
    thread_id: &str,
    session: &Weak<dyn AgentSession>,
    st: &mut TurnState,
) {
    let op_lock = inner.thread_op_lock(thread_id);
    let _op_guard = op_lock.lock().await;
    if inner.shutting_down.load(Ordering::SeqCst) {
        return;
    }
    let Some(me) = session.upgrade() else {
        return;
    };
    let existing = {
        let runs = inner.runs.lock().unwrap();
        match runs.get(thread_id) {
            Some(r) if Arc::ptr_eq(&r.session, &me) => r.turn_id.clone(),
            _ => return, // Session was retired while awaiting lifecycle lock.
        }
    };
    if let Some(turn_id) = existing {
        st.turn_id = Some(turn_id);
        return;
    }
    let alive = inner
        .store
        .lock()
        .unwrap()
        .thread(thread_id)
        .ok()
        .flatten()
        .is_some_and(|d| !d.thread.archived && d.thread.active_turn_id.is_none());
    if !alive {
        return;
    }
    let turn_id = new_id();
    let origin = st
        .notice
        .take()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "Agent continued on its own".to_owned());
    if inner
        .append(vec![Event::TurnStarted {
            thread_id: thread_id.to_owned(),
            turn_id: turn_id.clone(),
            continues: None,
            origin: Some(origin),
            sender: None,
        }])
        .is_ok()
    {
        let mut runs = inner.runs.lock().unwrap();
        if let Some(r) = runs.get_mut(thread_id)
            && Arc::ptr_eq(&r.session, &me)
        {
            r.turn_id = Some(turn_id.clone());
        }
        st.turn_id = Some(turn_id);
    }
}

fn start_item(inner: &Inner, thread_id: &str, st: &mut TurnState, key: BlockKey, block: &Block) {
    let Some(turn_id) = st.turn_id.clone() else {
        return;
    };
    let (kind, text, tool) = match block {
        Block::Text { text } => (ItemKind::AssistantText, text.clone(), None),
        Block::Thinking { text } => (ItemKind::Thinking, text.clone(), None),
        Block::ToolUse { id, name, input } => (
            ItemKind::ToolCall,
            String::new(),
            Some(ToolCall {
                tool_use_id: id.clone(),
                name: name.clone(),
                input: input.clone(),
            }),
        ),
        Block::Other { .. } => return,
    };
    let item_id = format!("{turn_id}/{}/{}", key.message_id, key.index);
    if let Some(t) = &tool {
        st.tools.insert(t.tool_use_id.clone(), item_id.clone());
    }
    st.items.insert(key, item_id.clone());
    if kind == ItemKind::Thinking && text.trim().is_empty() {
        st.unstarted.insert(item_id);
        return;
    }
    record(
        inner,
        vec![Event::ItemStarted {
            thread_id: thread_id.to_owned(),
            turn_id,
            item_id,
            kind,
            text,
            tool,
            sender: None,
        }],
    );
}

/// Record a deferred thinking item's start, now that it has text.
fn materialize(inner: &Inner, thread_id: &str, st: &mut TurnState, item_id: &str) {
    st.unstarted.remove(item_id);
    let Some(turn_id) = st.turn_id.clone() else {
        return;
    };
    record(
        inner,
        vec![Event::ItemStarted {
            thread_id: thread_id.to_owned(),
            turn_id,
            item_id: item_id.to_owned(),
            kind: ItemKind::Thinking,
            text: String::new(),
            tool: None,
            sender: None,
        }],
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use nc_agent::{AgentSession, BoxFuture, Decision};
    use std::path::PathBuf;
    use std::time::Duration;

    struct DummySession;
    impl AgentSession for DummySession {
        fn send<'a>(&'a self, _text: &'a str) -> BoxFuture<'a, nc_agent::Result<()>> {
            Box::pin(async { Ok(()) })
        }
        fn interrupt(&self) -> BoxFuture<'_, nc_agent::Result<()>> {
            Box::pin(async { Ok(()) })
        }
        fn respond<'a>(
            &'a self,
            _request_id: &'a str,
            _decision: Decision,
        ) -> BoxFuture<'a, nc_agent::Result<()>> {
            Box::pin(async { Ok(()) })
        }
        fn close(&self) -> BoxFuture<'_, ()> {
            Box::pin(async {})
        }
        fn kill(&self) -> BoxFuture<'_, ()> {
            Box::pin(async {})
        }
    }

    struct DummyProvider;
    impl nc_agent::Provider for DummyProvider {
        fn kind(&self) -> &'static str {
            "claude"
        }
        fn name(&self) -> &'static str {
            "Dummy"
        }
        fn default_model(&self) -> &'static str {
            "haiku"
        }
        fn models(&self) -> Vec<nc_agent::ModelInfo> {
            vec![]
        }
        fn start(
            &self,
            _req: nc_agent::StartRequest,
        ) -> BoxFuture<'_, nc_agent::Result<nc_agent::StartedSession>> {
            Box::pin(async { Err(nc_agent::Error::Refused("unused".into())) })
        }
        fn check_auth<'a>(
            &'a self,
            _config_dir: &'a std::path::Path,
            _env: &'a [(String, String)],
        ) -> BoxFuture<'a, nc_agent::Result<Option<nc_agent::AuthStatus>>> {
            Box::pin(async { Ok(None) })
        }
        fn start_login<'a>(
            &'a self,
            _config_dir: &'a std::path::Path,
            _env: &'a [(String, String)],
        ) -> BoxFuture<'a, nc_agent::Result<nc_agent::LoginHandle>> {
            Box::pin(async { Err(nc_agent::Error::Refused("unused".into())) })
        }
    }

    #[tokio::test]
    async fn own_turn_skips_commit_when_session_retires_before_lifecycle_lock() {
        let base = std::env::temp_dir().join(format!(
            "nc-pump-own-turn-race-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        let proj = base.join("proj");
        std::fs::create_dir_all(&proj).unwrap();
        let e = crate::Engine::open_with_providers(
            crate::Config {
                home: base.join("home"),
                claude: PathBuf::from("/fake/claude"),
                git: PathBuf::from("/usr/bin/git"),
                env: vec![],
                permission_mode: "default".into(),
                interrupt_grace: Duration::from_secs(1),
            },
            vec![Arc::new(DummyProvider)],
        )
        .unwrap();
        let p = e.add_project(&proj, "proj").unwrap();
        let a = e.add_account("personal").unwrap();
        let t = e.create_thread(&p, &a, "Race", "haiku").unwrap();

        let session: Arc<dyn AgentSession> = Arc::new(DummySession);
        let weak = Arc::downgrade(&session);
        e.inner.runs.lock().unwrap().insert(
            t.clone(),
            super::super::LiveRun {
                session: session.clone(),
                turn_id: None,
                domain_id: None,
                devshell_fp: None,
                mcp_renew: None,
            },
        );

        // Hold the thread lifecycle lock to simulate archive/mode/session retirement occurring
        // after the outer pump ownership check but before `own_turn` acquires the lock.
        let op_lock = e.inner.thread_op_lock(&t);
        let guard = op_lock.lock().await;

        let inner_for_task = e.inner.clone();
        let t_for_task = t.clone();
        let task = tokio::spawn(async move {
            let mut st = TurnState::default();
            own_turn(&inner_for_task, &t_for_task, &weak, &mut st).await;
            st.turn_id
        });
        tokio::task::yield_now().await;

        // Retire the session while `own_turn` is blocked on `thread_op_lock`.
        e.inner.runs.lock().unwrap().remove(&t);
        drop(guard);

        let bound = task.await.unwrap();
        assert!(bound.is_none(), "retired pump must not bind a turn");
        assert!(
            e.inner.active_turn(&t).is_none(),
            "retired pump must not commit an orphaned TurnStarted"
        );

        // Deliver the old process's exit after a replacement has bound its credentials.
        let replacement: Arc<dyn AgentSession> = Arc::new(DummySession);
        let renew: super::super::McpRenewFn = Arc::new(|| Ok(()));
        e.inner.runs.lock().unwrap().insert(
            t.clone(),
            super::super::LiveRun {
                session: replacement.clone(),
                turn_id: None,
                domain_id: None,
                devshell_fp: Some("replacement".into()),
                mcp_renew: Some(renew.clone()),
            },
        );
        let (tx, rx) = mpsc::unbounded_channel();
        tx.send(nc_agent::Event::Exited {
            code: Some(0),
            stderr_tail: vec![],
        })
        .unwrap();
        drop(tx);
        pump(
            Arc::downgrade(&e.inner),
            t.clone(),
            session.clone(),
            rx,
            vec![],
            None,
        )
        .await;
        {
            let runs = e.inner.runs.lock().unwrap();
            let live = &runs[&t];
            assert!(Arc::ptr_eq(&live.session, &replacement));
            assert_eq!(live.devshell_fp.as_deref(), Some("replacement"));
            assert!(Arc::ptr_eq(live.mcp_renew.as_ref().unwrap(), &renew));
        }
        e.shutdown().await;
        let _ = std::fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn ensure_session_refuses_to_retire_active_run_on_refresh() {
        let base = std::env::temp_dir().join(format!(
            "nc-session-active-refuse-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        let proj = base.join("proj");
        std::fs::create_dir_all(&proj).unwrap();
        let e = crate::Engine::open_with_providers(
            crate::Config {
                home: base.join("home"),
                claude: PathBuf::from("/fake/claude"),
                git: PathBuf::from("/usr/bin/git"),
                env: vec![],
                permission_mode: "default".into(),
                interrupt_grace: Duration::from_secs(1),
            },
            vec![Arc::new(DummyProvider)],
        )
        .unwrap();
        let p = e.add_project(&proj, "proj").unwrap();
        let a = e.add_account("personal").unwrap();
        let t = e.create_thread(&p, &a, "Active", "haiku").unwrap();

        let session: Arc<dyn AgentSession> = Arc::new(DummySession);
        e.inner.runs.lock().unwrap().insert(
            t.clone(),
            super::super::LiveRun {
                session: session.clone(),
                turn_id: Some("active-turn".into()),
                domain_id: None,
                devshell_fp: None,
                mcp_renew: Some(Arc::new(|| Err("expired".into()))),
            },
        );
        let detail = e.thread(&t).unwrap().unwrap();
        let res = e.ensure_session(&detail, None).await;
        assert!(matches!(res, Err(crate::engine::Error::Busy(_))));
        assert!(
            e.inner
                .runs
                .lock()
                .unwrap()
                .get(&t)
                .is_some_and(|r| Arc::ptr_eq(&r.session, &session)
                    && r.turn_id.as_deref() == Some("active-turn")),
            "active run must remain intact when refresh is refused"
        );
        e.shutdown().await;
        let _ = std::fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn ensure_session_rejects_mismatched_schedule_domain_pin() {
        let base = std::env::temp_dir().join(format!(
            "nc-session-sched-pin-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        let proj = base.join("proj");
        std::fs::create_dir_all(&proj).unwrap();
        let e = crate::Engine::open_with_providers(
            crate::Config {
                home: base.join("home"),
                claude: PathBuf::from("/fake/claude"),
                git: PathBuf::from("/usr/bin/git"),
                env: vec![],
                permission_mode: "default".into(),
                interrupt_grace: Duration::from_secs(1),
            },
            vec![Arc::new(DummyProvider)],
        )
        .unwrap();
        e.set_confinement_mode(crate::ConfinementMode::Disabled);
        let dom_a = e
            .set_domain(None, "a", &[proj.to_string_lossy().into_owned()], &[])
            .unwrap();
        let dom_b = e.set_domain(None, "b", &[], &[]).unwrap();
        let p = e.add_project(&proj, "proj").unwrap();
        let a = e.add_account("personal").unwrap();
        e.assign_account(&a, Some(&dom_a)).unwrap();
        let t = e.create_thread(&p, &a, "Pinned", "haiku").unwrap();
        let detail = e.thread(&t).unwrap().unwrap();

        // Simulate concurrent move of both project root and account from dom_a -> dom_b after
        // turn intake but before ensure_session selects provider authorities.
        e.set_domain(Some(&dom_a), "a", &[], &[]).unwrap();
        e.set_domain(
            Some(&dom_b),
            "b",
            &[proj.to_string_lossy().into_owned()],
            &[],
        )
        .unwrap();
        e.assign_account(&a, Some(&dom_b)).unwrap();

        // Must refuse both Some(dom_a) -> Some(dom_b) and None -> Some(dom_b) before launch.
        for pin in [Some(dom_a.as_str()), None] {
            let err = e
                .ensure_session(&detail, Some(pin))
                .await
                .err()
                .expect("mismatched schedule domain pin must fail closed");
            assert!(
                err.to_string().contains("domain changed"),
                "unexpected error: {err}"
            );
        }

        // Also verify LiveRun domain mismatch forces session retirement even with no MCP renewal
        // handle attached (e.g. a recovered session started under dom_a when thread is now dom_b).
        let stale_session: Arc<dyn AgentSession> = Arc::new(DummySession);
        e.inner.runs.lock().unwrap().insert(
            t.clone(),
            super::super::LiveRun {
                session: stale_session.clone(),
                turn_id: None,
                domain_id: Some(dom_a.clone()),
                devshell_fp: None,
                mcp_renew: None,
            },
        );
        // DummyProvider::start returns Provider("unused"), proving ensure_session refused to
        // reuse `stale_session` and retired it to start a fresh session under dom_b.
        let res = e.ensure_session(&detail, Some(Some(dom_b.as_str()))).await;
        assert!(matches!(res, Err(crate::engine::Error::Provider(_))));
        assert!(
            !e.inner.runs.lock().unwrap().contains_key(&t),
            "cross-domain session must be retired before reuse"
        );
        e.shutdown().await;
        let _ = std::fs::remove_dir_all(&base);
    }
}
