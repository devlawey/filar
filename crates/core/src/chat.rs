//! Chat block types shared between the TUI and the session persistence layer.
//!
//! [`ChatBlock`] represents a single visually-distinct entry in the chat
//! history. It was originally defined in the `filar-tui` crate but has been
//! moved here so that the session persistence layer ([`crate::session`]) can
//! serialise and deserialise it without depending on the TUI.

use serde::{Deserialize, Serialize};

/// Explanation of a command the user ran directly (`!cmd`), not the agent.
///
/// Such a block carries no [`ToolInvocation`]: it is replayed to the model
/// as the user's action, never as an assistant tool call (#525).
pub const SHELL_ESCAPE_EXPLANATION: &str = "Shell escape (direct)";

/// The tool call behind a [`ChatBlock::Command`]: the tool's name and its
/// original arguments, as the model sent them.
///
/// Kept so the history can be replayed to the model as real tool calls
/// rather than as assistant text it would imitate (#525).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolInvocation {
    /// Tool name (`run_command`, `read_file`, …).
    pub name: String,
    /// Arguments object as sent by the model.
    pub arguments: serde_json::Value,
}

/// A block in the chat history — visually distinct message type.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum ChatBlock {
    /// A user message.
    User(String),
    /// An agent text response.
    Agent(String),
    /// A command proposed/executed by the agent.
    Command {
        command: String,
        explanation: String,
        output: Option<String>,
        approved: bool,
        /// The agent's tool call behind this block (#525). `None` for a
        /// command the user ran directly ([`SHELL_ESCAPE_EXPLANATION`]) and
        /// for blocks saved before the field existed.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tool: Option<ToolInvocation>,
    },
    /// An error message.
    Error(String),
    /// A system message (e.g. "agent started").
    System(String),
    /// A summary that replaced the compacted head of the history (#377).
    ///
    /// Unlike [`ChatBlock::System`], this block **is** sent to the model: it
    /// stands in for the turns it replaced, and dropping it would make
    /// compaction a silent loss of the whole beginning of the conversation.
    ///
    /// `replaced_blocks` is how many blocks were folded into it, used for the
    /// feed line and for diagnostics.
    Summary {
        text: String,
        replaced_blocks: usize,
    },
}

impl ChatBlock {
    /// Return a short one-line preview of the block's text (for session lists).
    pub fn preview(&self) -> String {
        match self {
            ChatBlock::User(s) => format!("You: {}", one_line(s, PREVIEW_CHARS)),
            ChatBlock::Agent(s) => format!("Agent: {}", one_line(s, PREVIEW_CHARS)),
            ChatBlock::Command { command, .. } => format!("$ {}", one_line(command, PREVIEW_CHARS)),
            ChatBlock::Error(s) => format!("Error: {}", one_line(s, PREVIEW_CHARS)),
            ChatBlock::System(s) => one_line(s, PREVIEW_CHARS),
            ChatBlock::Summary { replaced_blocks, .. } => {
                format!("Summary of {replaced_blocks} earlier blocks")
            }
        }
    }
}

/// Most characters of a block's text in its preview: about two rows of a wide
/// terminal (#812). Narrower places cut it further.
const PREVIEW_CHARS: usize = 400;

/// `s` on one line — every run of whitespace, line breaks included, is one
/// space — cut to `max` characters with an ellipsis.
fn one_line(s: &str, max: usize) -> String {
    let mut out = String::new();
    let mut chars = 0;
    for word in s.split_whitespace() {
        if chars > 0 {
            out.push(' ');
            chars += 1;
        }
        for c in word.chars() {
            if chars >= max {
                out.truncate(out.trim_end().len());
                out.push('…');
                return out;
            }
            out.push(c);
            chars += 1;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chat_block_serialize_roundtrip() {
        let blocks = vec![
            ChatBlock::User("hello".into()),
            ChatBlock::Agent("hi there".into()),
            ChatBlock::Command {
                command: "ls -la".into(),
                explanation: "list files".into(),
                output: Some("total 0".into()),
                approved: true,
                tool: Some(ToolInvocation {
                    name: "run_command".into(),
                    arguments: serde_json::json!({"command": "ls -la"}),
                }),
            },
            ChatBlock::Error("something failed".into()),
            ChatBlock::System("connected".into()),
        ];

        let json = serde_json::to_string(&blocks).unwrap();
        let decoded: Vec<ChatBlock> = serde_json::from_str(&json).unwrap();

        assert_eq!(blocks.len(), decoded.len());
        assert!(matches!(&decoded[0], ChatBlock::User(s) if s == "hello"));
        assert!(matches!(&decoded[2], ChatBlock::Command { command, .. } if command == "ls -la"));
        assert!(
            matches!(&decoded[2], ChatBlock::Command { tool: Some(t), .. }
            if t.name == "run_command" && t.arguments["command"] == "ls -la")
        );
    }

    #[test]
    fn command_blocks_saved_without_a_tool_still_load() {
        // Sessions written before #525 have no `tool` field.
        let old =
            r#"[{"Command":{"command":"ls","explanation":"list","output":"a","approved":true}}]"#;
        let decoded: Vec<ChatBlock> = serde_json::from_str(old).unwrap();
        assert!(matches!(
            &decoded[0],
            ChatBlock::Command {
                tool: None,
                approved: true,
                ..
            }
        ));
        // And a block without a tool is written without the field.
        let json = serde_json::to_string(&decoded).unwrap();
        assert!(!json.contains("\"tool\""), "{json}");
    }

    #[test]
    fn summary_block_roundtrip_and_preview() {
        let block = ChatBlock::Summary {
            text: "Restarted nginx, still 502.".into(),
            replaced_blocks: 12,
        };
        let json = serde_json::to_string(&block).unwrap();
        let decoded: ChatBlock = serde_json::from_str(&json).unwrap();
        assert!(matches!(decoded, ChatBlock::Summary { replaced_blocks, .. } if replaced_blocks == 12));
        assert_eq!(block.preview(), "Summary of 12 earlier blocks");
    }

    #[test]
    fn session_files_written_before_the_summary_variant_still_load() {
        // Adding an enum variant must not break history written by an earlier
        // build: those files simply never contain it.
        let old = r#"[{"User":"hello"},{"Agent":"hi"},{"System":"connected"}]"#;
        let decoded: Vec<ChatBlock> = serde_json::from_str(old).unwrap();
        assert_eq!(decoded.len(), 3);
        assert!(matches!(&decoded[0], ChatBlock::User(s) if s == "hello"));
    }

    #[test]
    fn chat_block_preview() {
        assert_eq!(ChatBlock::User("hi".into()).preview(), "You: hi");
        assert_eq!(ChatBlock::Agent("ok".into()).preview(), "Agent: ok");
        let long = "ж".repeat(PREVIEW_CHARS + 1);
        let preview = ChatBlock::User(long).preview();
        assert!(preview.ends_with('…'));
        assert_eq!(preview.chars().count(), "You: ".len() + PREVIEW_CHARS + 1);
        // Exactly the limit is not cut, and a preview is one line (#812).
        let whole = "x".repeat(PREVIEW_CHARS);
        assert_eq!(ChatBlock::Agent(whole.clone()).preview(), format!("Agent: {whole}"));
        assert_eq!(
            ChatBlock::User("\n первая\r\n\tвторая  строка\n".into()).preview(),
            "You: первая вторая строка"
        );
    }
}
