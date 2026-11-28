//! Scenarios that run the same way against the real CLI (to record fixtures) and against a
//! replayed fixture (in tests). Each one checks its own outcome from the events alone.

pub mod fake;
pub mod fixture;
pub mod replay;

use std::time::Duration;

use tokio::sync::mpsc;

use crate::events::{Block, DeltaKind, Event, Outcome, PermissionRequest, TurnEnd};
use crate::session::{Decision, Session};

/// Every scenario, with how many processes it runs (a resume needs a second one).
pub const SCENARIOS: &[(&str, usize)] = &[
    ("allow", 1),
    ("deny", 1),
    ("interrupt", 1),
    ("interrupt-approval", 1),
    ("resume", 2),
];

/// The fixture file for one process of a scenario.
pub fn fixture_name(scenario: &str, run: usize, runs: usize) -> String {
    if runs == 1 {
        format!("{scenario}.ndjson")
    } else {
        format!("{scenario}.{run}.ndjson")
    }
}

const EVENT_WAIT: Duration = Duration::from_secs(120);

pub struct Driver {
    pub session: Session,
    pub events: mpsc::UnboundedReceiver<Event>,
    /// Every event seen so far, across turns.
    pub log: Vec<Event>,
}

#[derive(Clone, Copy)]
enum OnPermission {
    Allow,
    Deny,
    /// Leave it unanswered and interrupt the turn.
    Interrupt,
}

impl Driver {
    pub fn new(session: Session, events: mpsc::UnboundedReceiver<Event>) -> Self {
        Driver {
            session,
            events,
            log: vec![],
        }
    }

    async fn next(&mut self) -> Result<Event, String> {
        let e = tokio::time::timeout(EVENT_WAIT, self.events.recv())
            .await
            .map_err(|_| "timed out waiting for an event".to_owned())?
            .ok_or("event stream ended")?;
        self.log.push(e.clone());
        Ok(e)
    }

    async fn turn(
        &mut self,
        prompt: &str,
        on_perm: OnPermission,
        interrupt_on_text: bool,
    ) -> Result<TurnEnd, String> {
        self.session.send(prompt).await.map_err(|e| e.to_string())?;
        let mut interrupted = false;
        loop {
            match self.next().await? {
                Event::TurnEnded(end) => return Ok(end),
                Event::Exited { code, stderr_tail } => {
                    return Err(format!(
                        "claude exited mid-turn ({code:?}): {stderr_tail:?}"
                    ));
                }
                Event::Delta {
                    kind: DeltaKind::Text,
                    ..
                } if interrupt_on_text && !interrupted => {
                    interrupted = true;
                    self.session.interrupt().await.map_err(|e| e.to_string())?;
                }
                Event::PermissionRequest(PermissionRequest { id, .. }) => match on_perm {
                    OnPermission::Allow => self
                        .session
                        .respond(
                            &id,
                            Decision::Allow {
                                updated_input: None,
                            },
                        )
                        .await
                        .map_err(|e| e.to_string())?,
                    OnPermission::Deny => self
                        .session
                        .respond(
                            &id,
                            Decision::Deny {
                                message: "The user denied this tool call.".into(),
                                interrupt: false,
                            },
                        )
                        .await
                        .map_err(|e| e.to_string())?,
                    OnPermission::Interrupt if !interrupted => {
                        interrupted = true;
                        self.session.interrupt().await.map_err(|e| e.to_string())?;
                    }
                    OnPermission::Interrupt => {}
                },
                _ => {}
            }
        }
    }

    /// Events of the turn that started at `log[start]`.
    fn since(&self, start: usize) -> &[Event] {
        &self.log[start..]
    }

    pub async fn close(self) -> Vec<Event> {
        let Driver {
            session,
            mut events,
            mut log,
        } = self;
        session.close().await;
        while let Some(e) = events.recv().await {
            log.push(e);
        }
        log
    }
}

fn check(ok: bool, what: &str) -> Result<(), String> {
    if ok {
        Ok(())
    } else {
        Err(format!("check failed: {what}"))
    }
}

fn outcome(end: &TurnEnd, want: Outcome) -> Result<(), String> {
    check(
        end.outcome == want,
        &format!(
            "outcome {:?}, wanted {want:?} ({:?} {:?})",
            end.outcome, end.result, end.errors
        ),
    )
}

/// Run process `run` of `scenario`. `resume_from` carries the session id between processes.
pub async fn run(scenario: &str, run: usize, d: &mut Driver) -> Result<Option<String>, String> {
    let at = d.log.len();
    let end = match (scenario, run) {
        ("allow", 0) => {
            let end = d
                .turn(
                    "Use the Write tool to create a.txt containing hi, then reply done.",
                    OnPermission::Allow,
                    false,
                )
                .await?;
            outcome(&end, Outcome::Completed)?;
            let ev = d.since(at);
            let write = ev.iter().find_map(|e| match e {
                Event::BlockDone {
                    block: Block::ToolUse { id, name, .. },
                    ..
                } if name == "Write" => Some(id.clone()),
                _ => None,
            });
            let write = write.ok_or("no Write tool call")?;
            check(
                ev.iter().any(|e| matches!(e, Event::ToolResult { tool_use_id, is_error: false, .. } if *tool_use_id == write)),
                "the Write succeeded",
            )?;
            end
        }
        ("deny", 0) => {
            let end = d
                .turn(
                    "Use the Write tool to create b.txt containing bye, then reply done.",
                    OnPermission::Deny,
                    false,
                )
                .await?;
            outcome(&end, Outcome::Completed)?;
            check(
                d.since(at)
                    .iter()
                    .any(|e| matches!(e, Event::ToolResult { is_error: true, .. })),
                "the denied call's result is an error",
            )?;
            check(end.denials.len() == 1, "the result lists one denial")?;
            end
        }
        ("interrupt", 0) => {
            let end = d
                .turn(
                    "Write a 300-word story about a lighthouse keeper. No tools.",
                    OnPermission::Deny,
                    true,
                )
                .await?;
            outcome(&end, Outcome::Interrupted)?;
            check(
                d.since(at).iter().any(|e| matches!(e, Event::BlockDone { block: Block::Text { text }, aborted: true, .. } if !text.is_empty())),
                "the partial text is kept, marked aborted",
            )?;
            let at = d.log.len();
            let end = d
                .turn("Reply with just the word ok.", OnPermission::Deny, false)
                .await?;
            outcome(&end, Outcome::Completed)?;
            check(
                text_of(d.since(at)).to_lowercase().contains("ok"),
                "the next turn runs normally",
            )?;
            end
        }
        ("interrupt-approval", 0) => {
            let end = d
                .turn(
                    "Use the Write tool to create c.txt containing x, then reply done.",
                    OnPermission::Interrupt,
                    false,
                )
                .await?;
            outcome(&end, Outcome::Interrupted)?;
            check(
                d.since(at)
                    .iter()
                    .any(|e| matches!(e, Event::PermissionRequest(_))),
                "a permission request was open",
            )?;
            check(
                d.since(at)
                    .iter()
                    .any(|e| matches!(e, Event::PermissionWithdrawn { .. })),
                "the CLI withdrew the open request",
            )?;
            let at = d.log.len();
            let end = d
                .turn("Reply with just the word ok.", OnPermission::Deny, false)
                .await?;
            outcome(&end, Outcome::Completed)?;
            check(
                text_of(d.since(at)).to_lowercase().contains("ok"),
                "the next turn runs normally",
            )?;
            end
        }
        ("resume", 0) => {
            let end = d
                .turn(
                    "Remember the word pelican. Reply with just: ok.",
                    OnPermission::Deny,
                    false,
                )
                .await?;
            outcome(&end, Outcome::Completed)?;
            end
        }
        ("resume", 1) => {
            let end = d
                .turn(
                    "What word did I ask you to remember? Reply with just the word.",
                    OnPermission::Deny,
                    false,
                )
                .await?;
            outcome(&end, Outcome::Completed)?;
            check(
                text_of(d.since(at)).to_lowercase().contains("pelican"),
                "the resumed session remembers",
            )?;
            end
        }
        _ => return Err(format!("no scenario {scenario} run {run}")),
    };
    Ok(Some(end.session_id))
}

/// The final text of the assistant's text blocks in `events` (the last version of each block).
pub fn text_of(events: &[Event]) -> String {
    let mut blocks: Vec<(&crate::events::BlockKey, &str)> = vec![];
    for e in events {
        if let Event::BlockDone {
            key,
            block: Block::Text { text },
            ..
        } = e
        {
            match blocks.iter_mut().find(|(k, _)| *k == key) {
                Some(b) => b.1 = text,
                None => blocks.push((key, text)),
            }
        }
    }
    blocks.into_iter().map(|(_, t)| t).collect()
}
