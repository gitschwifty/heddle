use crate::runtime::RuntimeStatus;
use crate::tools::mutation::{FileMutation, MutationOperation, MutationPreview};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum TranscriptKind {
    User,
    Assistant,
    Tool,
    Error,
    System,
    Divider,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct TranscriptItem {
    pub(super) kind: TranscriptKind,
    pub(super) text: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct TranscriptTurn {
    pub(super) items: Vec<TurnTranscriptItem>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum TurnTranscriptItem {
    Row(TranscriptItem),
    Tool(ToolTranscript),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ToolTranscript {
    pub(super) id: String,
    pub(super) name: String,
    pub(super) arguments: String,
    pub(super) result: Option<String>,
    pub(super) state: ToolState,
    pub(super) mutations: Vec<FileMutation>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum ToolState {
    Running,
    Finished,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct TranscriptLocation {
    pub(super) turn: usize,
    pub(super) item: usize,
}

pub(super) fn wrap_message_lines(message: &str, width: usize) -> Vec<String> {
    let width = width.max(1);
    let mut lines = Vec::new();
    for line in message.split('\n') {
        if line.is_empty() {
            lines.push(String::new());
            continue;
        }
        let mut current = String::new();
        let mut current_width = 0;
        for character in line.chars() {
            let character_width = UnicodeWidthChar::width(character).unwrap_or(0);
            if current_width > 0 && character_width > 0 && current_width + character_width > width {
                lines.push(current);
                current = String::new();
                current_width = 0;
            }
            current.push(character);
            current_width += character_width;
        }
        if !current.is_empty() {
            lines.push(current);
        }
    }
    lines
}

pub(super) fn divider_line(label: &str, width: u16) -> String {
    let width = width.max(12) as usize;
    let label = if label.is_empty() {
        String::new()
    } else {
        format!("- {label} ")
    };
    if label.chars().count() >= width {
        return abbreviate(&label, width);
    }
    let remaining = width - label.chars().count();
    format!("{label}{}", "-".repeat(remaining))
}

pub(super) fn display_model(status: &RuntimeStatus) -> String {
    status
        .last_routed_model
        .clone()
        .unwrap_or_else(|| status.model.clone())
}

pub(super) fn flatten_transcript_turns(
    turns: &[TranscriptTurn],
    expand_delegated: bool,
) -> Vec<TranscriptItem> {
    let mut rows = Vec::new();
    for turn in turns {
        let mut idx = 0;
        while idx < turn.items.len() {
            match &turn.items[idx] {
                TurnTranscriptItem::Row(item) => {
                    rows.push(item.clone());
                    idx += 1;
                }
                TurnTranscriptItem::Tool(tool) if is_exploration_tool(&tool.name) => {
                    let mut group = Vec::new();
                    while idx < turn.items.len() {
                        match &turn.items[idx] {
                            TurnTranscriptItem::Tool(tool) if is_exploration_tool(&tool.name) => {
                                group.push(exploration_tool_line(tool));
                                idx += 1;
                            }
                            _ => break,
                        }
                    }
                    rows.push(TranscriptItem {
                        kind: TranscriptKind::Tool,
                        text: format!("Explored\n{}", group.join("\n")),
                    });
                }
                TurnTranscriptItem::Tool(tool) => {
                    rows.push(TranscriptItem {
                        kind: TranscriptKind::Tool,
                        text: if tool.name == "subagent" && !expand_delegated {
                            format!("Response {} · F4 to expand", tool.id)
                        } else {
                            action_tool_row(tool)
                        },
                    });
                    idx += 1;
                }
            }
        }
    }
    rows
}

pub(super) fn turn_logical_text(turn: &TranscriptTurn) -> String {
    let mut out = Vec::new();
    for item in &turn.items {
        match item {
            TurnTranscriptItem::Row(row) => match row.kind {
                TranscriptKind::User => out.push(format!("## User\n\n{}", row.text.trim())),
                TranscriptKind::Assistant => {
                    out.push(format!("## Assistant\n\n{}", row.text.trim()))
                }
                TranscriptKind::Error => out.push(format!("## Error\n\n{}", row.text.trim())),
                TranscriptKind::System | TranscriptKind::Divider => {}
                TranscriptKind::Tool => out.push(row.text.trim().to_string()),
            },
            TurnTranscriptItem::Tool(tool) => {
                out.push(format!(
                    "## Tool: {}\n\n{}",
                    tool.name,
                    action_tool_row(tool)
                ));
            }
        }
    }
    out.into_iter()
        .filter(|part| !part.trim().is_empty())
        .collect::<Vec<_>>()
        .join("\n\n")
}

pub(super) fn logical_transcript_markdown(turns: &[TranscriptTurn]) -> String {
    turns
        .iter()
        .enumerate()
        .filter_map(|(idx, turn)| {
            let text = turn_logical_text(turn);
            if text.is_empty() {
                None
            } else {
                Some(format!("# Turn {}\n\n{text}", idx + 1))
            }
        })
        .collect::<Vec<_>>()
        .join("\n\n")
}

pub(super) fn is_exploration_tool(name: &str) -> bool {
    matches!(name, "read_file" | "grep" | "glob")
}

fn exploration_tool_line(tool: &ToolTranscript) -> String {
    let args_value = serde_json::from_str::<serde_json::Value>(&tool.arguments).ok();
    let summary = match (tool.name.as_str(), args_value.as_ref()) {
        ("read_file", Some(args)) => {
            let path = json_str(args, &["file_path", "path"]).unwrap_or("?");
            format!("Read {path}")
        }
        ("grep", Some(args)) => {
            let pattern = json_str(args, &["pattern"]).unwrap_or("?");
            let path = json_str(args, &["path"]).unwrap_or(".");
            format!("Search {pattern:?} in {path}")
        }
        ("glob", Some(args)) => {
            let pattern = json_str(args, &["pattern"]).unwrap_or("?");
            let path = json_str(args, &["path"]).unwrap_or(".");
            format!("Explore {pattern} in {path}")
        }
        _ => format!("{} {}", tool.name, summarize_arguments(&tool.arguments, 80)),
    };

    match (&tool.state, tool.result.as_deref()) {
        (ToolState::Running, _) => format!("{summary} running"),
        (ToolState::Finished, Some(result)) if is_error_result(result) => {
            format!("{summary} error: {}", abbreviate(result.trim(), 120))
        }
        (ToolState::Finished, _) => summary,
    }
}

fn action_tool_row(tool: &ToolTranscript) -> String {
    if tool.name == "subagent" {
        return format!(
            "Response {}\n{}",
            tool.id,
            tool.result.as_deref().unwrap_or_default()
        );
    }
    let state = match tool.state {
        ToolState::Running => "running",
        ToolState::Finished => "finished",
    };
    let mut row = format_tool_row(
        &tool.name,
        state,
        Some(&tool.arguments),
        tool.result.as_deref(),
    );
    for change in &tool.mutations {
        row.push_str(&format!("\n{}", mutation_text(change, false)));
    }
    if !tool.mutations.is_empty() {
        row.push_str("\n/changes for details");
    }
    row
}

pub(super) fn turn_changes_text(turns: &[TranscriptTurn]) -> String {
    let turn = turns.iter().rev().find(|turn| {
        turn.items.iter().any(|item| {
            matches!(
                item,
                TurnTranscriptItem::Tool(_)
                    | TurnTranscriptItem::Row(TranscriptItem {
                        kind: TranscriptKind::User | TranscriptKind::Assistant,
                        ..
                    })
            )
        })
    });
    let mut files = Vec::<Vec<&FileMutation>>::new();
    let mut index = std::collections::HashMap::new();
    for item in turn.into_iter().flat_map(|turn| &turn.items) {
        if let TurnTranscriptItem::Tool(tool) = item {
            for change in &tool.mutations {
                let path = change.path.as_str();
                let position = *index.entry(path).or_insert_with(|| {
                    files.push(Vec::new());
                    files.len() - 1
                });
                files[position].push(change);
            }
        }
    }
    let mut detail = match files.len() {
        0 => return "No file changes in this turn.".to_owned(),
        1 => "Changes in this turn (1 file)".to_owned(),
        count => format!("Changes in this turn ({count} files)"),
    };
    for changes in files {
        for change in changes {
            detail.push_str("\n\n");
            detail.push_str(&mutation_text(change, true));
        }
    }
    detail
}

fn mutation_text(change: &FileMutation, expanded: bool) -> String {
    let operation = match change.operation {
        MutationOperation::Created => "Created",
        MutationOperation::Edited => "Edited",
        MutationOperation::Deleted => "Deleted",
    };
    let mut text = format!("{operation} {}\n", change.path);
    match change.preview {
        MutationPreview::ChangedRange {
            first_line,
            before_lines,
            after_lines,
            line_delta,
        } => {
            text.push_str(&format!(
                "Lines {line_delta:+} | bytes {:+}",
                change.byte_delta
            ));
            if expanded {
                text.push_str(&format!(
                    "\nChanged range starts at line {first_line}\n{before_lines} old / {after_lines} new lines in range"
                ));
            } else {
                text.push_str(&format!("\nChange starts at line {first_line}"));
            }
        }
        MutationPreview::Binary => text.push_str(&format!(
            "Bytes {:+}\nLine preview omitted (binary file)",
            change.byte_delta
        )),
        MutationPreview::Oversized => text.push_str(&format!(
            "Bytes {:+}\nLine preview omitted (file exceeds preview budget)",
            change.byte_delta
        )),
    }
    text
}

pub(super) fn format_cost(cost: f64) -> String {
    if cost == 0.0 {
        return " | $0.0000".to_string();
    }
    if cost.abs() < 0.0001 {
        return format!(" | ${cost:.6}");
    }
    format!(" | ${cost:.4}")
}

pub(super) fn summarize_arguments(arguments: &str, max_chars: usize) -> String {
    let compact = serde_json::from_str::<serde_json::Value>(arguments)
        .ok()
        .and_then(|value| serde_json::to_string(&value).ok())
        .unwrap_or_else(|| arguments.to_string());
    abbreviate(&compact, max_chars)
}

fn format_tool_row(
    name: &str,
    state: &str,
    arguments: Option<&str>,
    result: Option<&str>,
) -> String {
    let args_value =
        arguments.and_then(|args| serde_json::from_str::<serde_json::Value>(args).ok());
    let summary = match (name, args_value.as_ref()) {
        ("read_file", Some(args)) => {
            let path = json_str(args, &["file_path", "path"]).unwrap_or("?");
            format!("Read {path}")
        }
        ("grep", Some(args)) => {
            let pattern = json_str(args, &["pattern"]).unwrap_or("?");
            let path = json_str(args, &["path"]).unwrap_or(".");
            format!("Search {pattern:?} in {path}")
        }
        ("glob", Some(args)) => {
            let pattern = json_str(args, &["pattern"]).unwrap_or("?");
            let path = json_str(args, &["path"]).unwrap_or(".");
            format!("Explore {pattern} in {path}")
        }
        ("bash", Some(args)) => {
            let command = json_str(args, &["command"]).unwrap_or("?");
            format!("Run {command}")
        }
        ("edit_file", Some(args)) => {
            let path = json_str(args, &["file_path", "path"]).unwrap_or("?");
            format!("Edit {path}")
        }
        ("write_file", Some(args)) => {
            let path = json_str(args, &["file_path", "path"]).unwrap_or("?");
            format!("Write {path}")
        }
        _ => {
            let args = arguments
                .map(|args| format!(" {}", summarize_arguments(args, 120)))
                .unwrap_or_default();
            format!("{name}{args}")
        }
    };

    let result = match name {
        "read_file" | "grep" | "glob" if !result.is_some_and(is_error_result) => String::new(),
        // A subagent is a delegated answer, not incidental command output. Keep
        // its complete final response visible after the tool finishes.
        "subagent" => result
            .map(|result| format!("\n{}", result.trim()))
            .unwrap_or_default(),
        _ => result
            .map(|result| format!(" - {}", abbreviate(result.trim(), 160)))
            .unwrap_or_default(),
    };

    format!("{summary} {state}{result}")
}

fn json_str<'a>(value: &'a serde_json::Value, keys: &[&str]) -> Option<&'a str> {
    keys.iter().find_map(|key| value.get(*key)?.as_str())
}

fn is_error_result(result: &str) -> bool {
    result.trim_start().starts_with("Error:")
}

pub(super) fn abbreviate(value: &str, max_chars: usize) -> String {
    if UnicodeWidthStr::width(value) <= max_chars {
        return value.to_string();
    }
    if max_chars <= 3 {
        return ".".repeat(max_chars);
    }
    let keep = max_chars.saturating_sub(3);
    let mut shortened = String::new();
    let mut shortened_width = 0;
    for character in value.chars() {
        let character_width = UnicodeWidthChar::width(character).unwrap_or(0);
        if shortened_width + character_width > keep {
            break;
        }
        shortened.push(character);
        shortened_width += character_width;
    }
    format!("{shortened}...")
}
