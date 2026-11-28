//! A scriptable fake `claude` for tests of code above the adapter (the server's engine).
//!
//! It speaks the same wire shapes as the recorded fixtures. Each user message runs the next
//! [`Script`]: text streamed word by word, permission requests that wait for an answer, or a
//! hang that lasts until an interrupt or until stdin closes (a crashed server).

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, DuplexStream, Lines};

use crate::session::Transport;
use crate::spawn::Start;

#[derive(Debug, Clone)]
pub enum Step {
    /// An assistant text block, streamed a word at a time.
    Text(String),
    /// A tool call that needs permission; the tool "runs" if allowed.
    Tool { name: String, input: Value },
    /// Stream this text, then wait: for an interrupt, or for stdin to close.
    Hang(String),
    /// End the turn with an error result.
    Fail(String),
    /// The process dies here, mid-turn.
    Exit,
    /// Like `Hang`, but interrupts are never answered: only closing stdin ends it.
    Deaf(String),
    /// A thinking block (Claude sometimes sends empty ones).
    Think(String),
    /// After this turn has ended, a background command finishes and the CLI starts a turn by
    /// itself that says this text.
    Later { summary: String, text: String },
}

pub type Script = Vec<Step>;

/// Shared by a test and the launcher it hands to the code under test.
#[derive(Clone, Default)]
pub struct Fake {
    state: Arc<Mutex<State>>,
}

#[derive(Default)]
struct State {
    scripts: VecDeque<Script>,
    /// How each process was started, in order.
    starts: Vec<Start>,
    /// Every user message received, across processes.
    prompts: Vec<String>,
    /// Session ids that exist, as if saved in the account directory.
    sessions: Vec<String>,
}

impl Fake {
    /// Queue the script for the next user message (in any process).
    pub fn script(&self, steps: Script) -> &Self {
        self.state.lock().unwrap().scripts.push_back(steps);
        self
    }

    pub fn starts(&self) -> Vec<Start> {
        self.state.lock().unwrap().starts.clone()
    }

    pub fn prompts(&self) -> Vec<String> {
        self.state.lock().unwrap().prompts.clone()
    }

    /// A transport to a new fake process. Resuming an unknown session fails the way the real
    /// CLI does: it exits without answering `initialize`.
    pub fn launch(&self, start: &Start) -> Transport {
        let (adapter_out, fake_in) = tokio::io::duplex(1 << 16);
        let (fake_out, adapter_in) = tokio::io::duplex(1 << 16);
        let session_id = {
            let mut s = self.state.lock().unwrap();
            s.starts.push(start.clone());
            match start {
                Start::New { session_id } => {
                    s.sessions.push(session_id.clone());
                    Some(session_id.clone())
                }
                Start::Resume { session_id } => {
                    s.sessions.contains(session_id).then(|| session_id.clone())
                }
            }
        };
        let state = self.state.clone();
        tokio::spawn(async move {
            let mut p = Proc {
                lines: BufReader::new(fake_in).lines(),
                out: fake_out,
                n: 0,
            };
            match session_id {
                Some(id) => p.serve(&id, &state).await,
                None => {
                    let _ = p.write(json!({"type":"result","subtype":"error_during_execution","is_error":true,"session_id":""})).await;
                }
            }
        });
        Transport {
            stdin: Box::new(adapter_out),
            stdout: Box::new(adapter_in),
            stderr: None,
            child: None,
        }
    }
}

struct Proc {
    lines: Lines<BufReader<DuplexStream>>,
    out: DuplexStream,
    n: u64,
}

/// What came in while a turn was waiting.
enum Input {
    Interrupt(String),
    Answer { id: String, allow: bool },
    Closed,
}

impl Proc {
    async fn write(&mut self, v: Value) -> std::io::Result<()> {
        self.out.write_all(format!("{v}\n").as_bytes()).await
    }

    fn id(&mut self, prefix: &str) -> String {
        self.n += 1;
        format!("{prefix}_{}", self.n)
    }

    async fn serve(&mut self, session_id: &str, state: &Mutex<State>) {
        while let Ok(Some(line)) = self.lines.next_line().await {
            let Ok(v) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            match v["type"].as_str() {
                Some("control_request") => {
                    let id = v["request_id"].as_str().unwrap_or_default().to_owned();
                    let _ = self.write(success(&id, json!({}))).await;
                }
                Some("user") => {
                    let text = v["message"]["content"][0]["text"]
                        .as_str()
                        .unwrap_or_default()
                        .to_owned();
                    let script = {
                        let mut s = state.lock().unwrap();
                        s.prompts.push(text);
                        s.scripts
                            .pop_front()
                            .unwrap_or_else(|| vec![Step::Text("ok".into())])
                    };
                    if !self.turn(session_id, script).await {
                        return;
                    }
                }
                _ => {}
            }
        }
    }

    /// Run one turn. False if stdin closed during it.
    async fn turn(&mut self, session_id: &str, script: Script) -> bool {
        let sid = session_id.to_owned();
        let _ = self.write(json!({"type":"system","subtype":"init","session_id":sid,"model":"claude-haiku-5-5","claude_code_version":crate::PINNED_VERSION,"capabilities":[]})).await;
        let mut denials = vec![];
        let mut later = vec![];
        for step in script {
            let msg = self.id("msg");
            match step {
                Step::Later { summary, text } => later.push((summary, text)),
                Step::Exit => return false,
                Step::Deaf(text) => {
                    self.text_block(&sid, &msg, &text, true).await;
                    loop {
                        if let Input::Closed = self.wait().await {
                            return false;
                        }
                    }
                }
                Step::Think(text) => {
                    let _ = self.stream(&sid, &msg, json!({"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":""}})).await;
                    if !text.is_empty() {
                        let _ = self.stream(&sid, &msg, json!({"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":text}})).await;
                    }
                    let _ = self.write(json!({"type":"assistant","message":{"id":msg,"content":[{"type":"thinking","thinking":text,"signature":"sig"}]},"session_id":sid})).await;
                    let _ = self
                        .stream(&sid, &msg, json!({"type":"content_block_stop","index":0}))
                        .await;
                }
                Step::Text(text) => self.text_block(&sid, &msg, &text, false).await,
                Step::Fail(error) => {
                    let _ = self.write(json!({"type":"result","subtype":"success","is_error":true,"result":error,"session_id":sid})).await;
                    return true;
                }
                Step::Hang(text) => {
                    self.text_block(&sid, &msg, &text, true).await;
                    return match self.wait().await {
                        Input::Interrupt(id) => {
                            self.interrupted(&sid, &id, &msg, &text, "aborted_streaming")
                                .await;
                            true
                        }
                        Input::Closed => false,
                        Input::Answer { .. } => true,
                    };
                }
                Step::Tool { name, input } => {
                    let tool_id = self.id("toolu");
                    let block = json!({"type":"tool_use","id":tool_id,"name":name,"input":input});
                    let _ = self.stream(&sid, &msg, json!({"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":tool_id,"name":name,"input":{}}})).await;
                    let _ = self.write(json!({"type":"assistant","message":{"id":msg,"content":[block]},"session_id":sid})).await;
                    let _ = self
                        .stream(&sid, &msg, json!({"type":"content_block_stop","index":0}))
                        .await;
                    let req = self.id("perm");
                    let _ = self.write(json!({"type":"control_request","request_id":req,"request":{"subtype":"can_use_tool","tool_name":name,"input":input,"tool_use_id":tool_id}})).await;
                    match self.wait().await {
                        Input::Answer { id, allow } if id == req => {
                            let (content, is_error) = if allow {
                                (format!("{name} done"), false)
                            } else {
                                denials.push(json!({"tool_name":name,"tool_use_id":tool_id}));
                                (
                                    "The user doesn't want to proceed with this tool use."
                                        .to_owned(),
                                    true,
                                )
                            };
                            let _ = self.write(json!({"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":tool_id,"content":content,"is_error":is_error}]},"session_id":sid})).await;
                        }
                        Input::Answer { .. } => {}
                        Input::Interrupt(id) => {
                            let _ = self
                                .write(json!({"type":"control_cancel_request","request_id":req}))
                                .await;
                            let _ = self.write(success(&id, json!({"still_queued":[]}))).await;
                            let _ = self.write(json!({"type":"result","subtype":"error_during_execution","is_error":true,"terminal_reason":"aborted_tools","session_id":sid})).await;
                            return true;
                        }
                        Input::Closed => return false,
                    }
                }
            }
        }
        let _ = self.write(json!({"type":"result","subtype":"success","is_error":false,"result":"done","session_id":sid,"total_cost_usd":0.0001,"permission_denials":denials})).await;
        for (summary, text) in later {
            tokio::time::sleep(std::time::Duration::from_millis(30)).await;
            let _ = self.write(json!({"type":"system","subtype":"task_notification","status":"completed","summary":summary,"session_id":sid})).await;
            let _ = self.write(json!({"type":"system","subtype":"init","session_id":sid,"model":"claude-haiku-5-5","claude_code_version":crate::PINNED_VERSION,"capabilities":[]})).await;
            let msg = self.id("msg");
            self.text_block(&sid, &msg, &text, false).await;
            let _ = self.write(json!({"type":"result","subtype":"success","is_error":false,"result":"done","session_id":sid,"total_cost_usd":0.0001,"permission_denials":[]})).await;
        }
        true
    }

    async fn stream(&mut self, sid: &str, msg: &str, event: Value) -> std::io::Result<()> {
        self.write(json!({"type":"stream_event","api_message_id":msg,"session_id":sid,"parent_tool_use_id":null,"event":event})).await
    }

    /// A text block; `open` leaves it unfinished (no assistant line, no stop).
    async fn text_block(&mut self, sid: &str, msg: &str, text: &str, open: bool) {
        let _ = self.stream(sid, msg, json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}})).await;
        for word in text.split_inclusive(' ') {
            let _ = self.stream(sid, msg, json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":word}})).await;
        }
        if !open {
            let _ = self.write(json!({"type":"assistant","message":{"id":msg,"content":[{"type":"text","text":text}]},"session_id":sid})).await;
            let _ = self
                .stream(sid, msg, json!({"type":"content_block_stop","index":0}))
                .await;
        }
    }

    async fn interrupted(&mut self, sid: &str, req: &str, msg: &str, text: &str, reason: &str) {
        let _ = self.write(success(req, json!({"still_queued":[]}))).await;
        let _ = self.write(json!({"type":"assistant","aborted":true,"message":{"id":msg,"content":[{"type":"text","text":text}]},"session_id":sid})).await;
        let _ = self.write(json!({"type":"result","subtype":"error_during_execution","is_error":true,"terminal_reason":reason,"session_id":sid})).await;
    }

    async fn wait(&mut self) -> Input {
        loop {
            let Ok(Some(line)) = self.lines.next_line().await else {
                return Input::Closed;
            };
            let Ok(v) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            match v["type"].as_str() {
                Some("control_request") if v["request"]["subtype"] == "interrupt" => {
                    return Input::Interrupt(
                        v["request_id"].as_str().unwrap_or_default().to_owned(),
                    );
                }
                Some("control_request") => {
                    let id = v["request_id"].as_str().unwrap_or_default().to_owned();
                    let _ = self.write(success(&id, json!({}))).await;
                }
                Some("control_response") => {
                    let r = &v["response"];
                    return Input::Answer {
                        id: r["request_id"].as_str().unwrap_or_default().to_owned(),
                        allow: r["response"]["behavior"] == "allow",
                    };
                }
                _ => {}
            }
        }
    }
}

fn success(request_id: &str, response: Value) -> Value {
    json!({"type":"control_response","response":{"subtype":"success","request_id":request_id,"response":response}})
}
