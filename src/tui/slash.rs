use crate::cost::tracker::UsageTotals;
use crate::runtime::RuntimeStatus;

use super::display_model;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum SlashCommand {
    Clear,
    Status,
    Models(String),
    Model(String),
    Help,
    CopyLast,
    CopyTurn,
    ExportTranscript,
    Quit,
    Unknown(String),
}

pub(super) fn parse_tui_slash_command(input: &str) -> SlashCommand {
    let (command, args) = input
        .trim()
        .split_once(char::is_whitespace)
        .unwrap_or((input.trim(), ""));
    match command {
        "/models" => return SlashCommand::Models(args.trim().to_owned()),
        "/model" => return SlashCommand::Model(args.trim().to_owned()),
        _ => {}
    }
    let mut tokens = input.split_whitespace();
    let token = tokens.next().unwrap_or(input.trim());
    match (token, tokens.next()) {
        ("/copy", Some("last")) => SlashCommand::CopyLast,
        ("/copy", Some("turn")) => SlashCommand::CopyTurn,
        ("/export", Some("transcript")) => SlashCommand::ExportTranscript,
        ("/clear", _) => SlashCommand::Clear,
        ("/status", _) => SlashCommand::Status,
        ("/help", _) => SlashCommand::Help,
        ("/quit" | "/exit", _) => SlashCommand::Quit,
        (other, _) => SlashCommand::Unknown(other.to_string()),
    }
}

pub(super) fn tui_help_text() -> String {
    [
        "TUI commands:",
        "/help - show TUI commands and keybindings",
        "/status - show session, model, message, token, and cost status",
        "/models [query] - browse OpenRouter models",
        "/model [id] - show or switch the active model",
        "/clear - clear conversation context and transcript view",
        "/copy last - copy the last assistant response and write heddle-copy.md",
        "/copy turn - copy the current turn and write heddle-copy.md",
        "/export transcript - write the full transcript to heddle-transcript.md",
        "/quit, /exit - exit the TUI",
        "",
        "Keybindings:",
        "Enter submit | Shift-Enter newline | Esc interrupt/exit | Ctrl-C exit",
        "PageUp/PageDown scroll | Ctrl-End follow tail",
    ]
    .join("\n")
}

pub(super) fn tui_status_text(status: Option<&RuntimeStatus>) -> String {
    let Some(status) = status else {
        return "runtime status unavailable: initializing".to_string();
    };
    let cost = status
        .cost_usd
        .map(|cost| format!("${cost:.4}"))
        .unwrap_or_else(|| "n/a".to_string());
    let provider = status
        .last_upstream_provider
        .as_deref()
        .map(|value| format!("\nupstream provider: {value}"))
        .unwrap_or_default();
    format!(
        "session: {}\nmodel: {}\nmessages: {}\ntokens: {} in / {} out\ncost: {}\nparent: {}\nsubagents: {}{}",
        status.session_id,
        display_model(status),
        status.messages_count,
        status.total_input_tokens,
        status.total_output_tokens,
        cost,
        format_usage(&status.parent_usage),
        format_usage(&status.subagent_usage),
        provider,
    )
}

fn format_usage(usage: &UsageTotals) -> String {
    let cost = usage
        .cost_usd
        .map_or_else(|| "n/a".to_string(), |cost| format!("${cost:.4}"));
    format!(
        "{} in / {} out | {cost}",
        usage.input_tokens, usage.output_tokens
    )
}
