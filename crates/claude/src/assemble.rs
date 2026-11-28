//! Turns stream events and per-block `assistant` lines into block events.
//!
//! Observed order for each block: `content_block_start`, deltas, the `assistant` line holding
//! that one block, then `content_block_stop`. So an `assistant` line belongs to the most
//! recently started block of its message. A block is finalized by its `assistant` line, or by
//! its stop event if that comes first; a late `assistant` line re-finalizes (last one wins).

use std::collections::HashMap;

use serde_json::Value;

use crate::events::{Block, BlockKey, DeltaKind, Event};
use crate::wire::{Assistant, StreamEvent};

#[derive(Default)]
pub struct Assembler {
    open: HashMap<BlockKey, Open>,
    /// Message id → index of its most recently started block.
    current: HashMap<String, u32>,
}

struct Open {
    block: Block,
    parent_tool_use_id: Option<String>,
    /// Tool input JSON as streamed, before the final parse.
    input_json: String,
    done: bool,
}

impl Assembler {
    pub fn stream_event(&mut self, se: &StreamEvent) -> Vec<Event> {
        let Some(message_id) = se.api_message_id.clone() else {
            return vec![];
        };
        let e = &se.event;
        let index = e.get("index").and_then(Value::as_u64).map(|i| i as u32);
        match (e.get("type").and_then(Value::as_str), index) {
            (Some("content_block_start"), Some(index)) => {
                let key = BlockKey {
                    message_id: message_id.clone(),
                    index,
                };
                let block = block_from(&e["content_block"]);
                self.current.insert(message_id, index);
                self.open.insert(
                    key.clone(),
                    Open {
                        block: block.clone(),
                        parent_tool_use_id: se.parent_tool_use_id.clone(),
                        input_json: String::new(),
                        done: false,
                    },
                );
                vec![Event::BlockStarted {
                    key,
                    parent_tool_use_id: se.parent_tool_use_id.clone(),
                    block,
                }]
            }
            (Some("content_block_delta"), Some(index)) => {
                let key = BlockKey { message_id, index };
                let d = &e["delta"];
                let (kind, text) = match d.get("type").and_then(Value::as_str) {
                    Some("text_delta") => (DeltaKind::Text, d["text"].as_str()),
                    Some("thinking_delta") => (DeltaKind::Thinking, d["thinking"].as_str()),
                    Some("input_json_delta") => (DeltaKind::ToolInput, d["partial_json"].as_str()),
                    _ => return vec![],
                };
                let Some(text) = text.filter(|t| !t.is_empty()) else {
                    return vec![];
                };
                if let Some(open) = self.open.get_mut(&key) {
                    match &mut open.block {
                        Block::Text { text: t } | Block::Thinking { text: t } => t.push_str(text),
                        Block::ToolUse { .. } => open.input_json.push_str(text),
                        Block::Other { .. } => {}
                    }
                }
                vec![Event::Delta {
                    key,
                    kind,
                    text: text.to_owned(),
                }]
            }
            (Some("content_block_stop"), Some(index)) => {
                let key = BlockKey { message_id, index };
                match self.open.get_mut(&key) {
                    Some(open) if !open.done => {
                        open.done = true;
                        if let Block::ToolUse { input, .. } = &mut open.block
                            && let Ok(v) = serde_json::from_str(&open.input_json)
                        {
                            *input = v;
                        }
                        vec![Event::BlockDone {
                            key,
                            parent_tool_use_id: open.parent_tool_use_id.clone(),
                            block: open.block.clone(),
                            aborted: false,
                        }]
                    }
                    _ => vec![],
                }
            }
            _ => vec![],
        }
    }

    pub fn assistant(&mut self, a: &Assistant) -> Vec<Event> {
        let id = &a.message.id;
        let content = &a.message.content;
        let indices: Vec<u32> = match (content.len(), self.current.get(id)) {
            (1, Some(&i)) => vec![i],
            // A whole message at once (not observed, but cheap to handle): block j is index j.
            (n, _) => (0..n as u32).collect(),
        };
        indices
            .into_iter()
            .zip(content)
            .map(|(index, raw)| {
                let key = BlockKey {
                    message_id: id.clone(),
                    index,
                };
                let block = block_from(raw);
                if let Some(open) = self.open.get_mut(&key) {
                    open.done = true;
                    open.block = block.clone();
                }
                Event::BlockDone {
                    key,
                    parent_tool_use_id: a.parent_tool_use_id.clone(),
                    block,
                    aborted: a.aborted,
                }
            })
            .collect()
    }

    /// At turn end: finalize blocks that never got an `assistant` line or a stop, then reset.
    pub fn finish(&mut self) -> Vec<Event> {
        let mut out: Vec<_> = self
            .open
            .drain()
            .filter(|(_, o)| !o.done)
            .map(|(key, o)| Event::BlockDone {
                key,
                parent_tool_use_id: o.parent_tool_use_id,
                block: o.block,
                aborted: true,
            })
            .collect();
        out.sort_by(|a, b| match (a, b) {
            (Event::BlockDone { key: a, .. }, Event::BlockDone { key: b, .. }) => {
                (&a.message_id, a.index).cmp(&(&b.message_id, b.index))
            }
            _ => std::cmp::Ordering::Equal,
        });
        self.current.clear();
        out
    }
}

fn block_from(raw: &Value) -> Block {
    let s = |k: &str| {
        raw.get(k)
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned()
    };
    match raw.get("type").and_then(Value::as_str) {
        Some("text") => Block::Text { text: s("text") },
        Some("thinking") => Block::Thinking {
            text: s("thinking"),
        },
        Some("tool_use") => Block::ToolUse {
            id: s("id"),
            name: s("name"),
            input: raw.get("input").cloned().unwrap_or(Value::Null),
        },
        _ => Block::Other { raw: raw.clone() },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn se(v: Value) -> StreamEvent {
        StreamEvent {
            event: v,
            api_message_id: Some("m".into()),
            parent_tool_use_id: None,
        }
    }

    #[test]
    fn deltas_then_assistant_then_stop() {
        let mut a = Assembler::default();
        a.stream_event(&se(json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}})));
        a.stream_event(&se(json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"Hel"}})));
        a.stream_event(&se(json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"lo"}})));
        let done = a.assistant(&Assistant {
            message: crate::wire::AssistantMessage {
                id: "m".into(),
                content: vec![json!({"type":"text","text":"Hello"})],
            },
            ..Default::default()
        });
        assert!(
            matches!(&done[..], [Event::BlockDone { block: Block::Text { text }, aborted: false, .. }] if text == "Hello")
        );
        // The stop after an assistant line adds nothing, and nothing is left at turn end.
        assert!(
            a.stream_event(&se(json!({"type":"content_block_stop","index":0})))
                .is_empty()
        );
        assert!(a.finish().is_empty());
    }

    #[test]
    fn stop_without_assistant_parses_tool_input() {
        let mut a = Assembler::default();
        a.stream_event(&se(json!({"type":"content_block_start","index":1,"content_block":{"type":"tool_use","id":"t","name":"Write","input":{}}})));
        a.stream_event(&se(json!({"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":"{\"a\":"}})));
        a.stream_event(&se(json!({"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":"1}"}})));
        let done = a.stream_event(&se(json!({"type":"content_block_stop","index":1})));
        assert!(
            matches!(&done[..], [Event::BlockDone { block: Block::ToolUse { input, .. }, .. }] if input == &json!({"a":1}))
        );
    }

    #[test]
    fn unfinished_blocks_are_aborted_at_turn_end() {
        let mut a = Assembler::default();
        a.stream_event(&se(json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}})));
        a.stream_event(&se(json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"The"}})));
        let left = a.finish();
        assert!(
            matches!(&left[..], [Event::BlockDone { block: Block::Text { text }, aborted: true, .. }] if text == "The")
        );
    }
}
