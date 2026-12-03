use crate::cost::tracker::{PromptCacheUsage, UsageTotals};
use crate::runtime::RuntimeStatus;

use super::display_model;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum SlashCommand {
    Clear,
    Status,
    Provider(String),
    Changes,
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
        "/provider" => return SlashCommand::Provider(args.trim().to_owned()),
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
        ("/changes", _) => SlashCommand::Changes,
        ("/help", _) => SlashCommand::Help,
        ("/quit" | "/exit", _) => SlashCommand::Quit,
        (other, _) => SlashCommand::Unknown(other.to_string()),
    }
}

pub(super) fn tui_help_text() -> String {
    [
        "TUI commands:",
        "/help - show TUI commands and keybindings",
        "/status - show session, model, provider, token, cost, and cache details",
        "/provider [turn-id] - inspect provider call history",
        "/changes - inspect file changes from the current turn",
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
    let model = display_model(status);
    let configured = if model == status.model {
        String::new()
    } else {
        format!("\nconfigured model: {}", status.model)
    };
    let provider = status
        .last_upstream_provider
        .as_deref()
        .unwrap_or("not reported");
    let mut detail = format!(
        "session: {}\nmodel: {model}{configured}\nrouter: {}\nupstream provider: {provider}\nmessages: {}\ntokens: {} in / {} out\ncost: {}\nparent: {}\nsubagents: {}\n{}",
        status.session_id,
        status.router,
        status.messages_count,
        status.total_input_tokens,
        status.total_output_tokens,
        cost,
        format_usage(&status.parent_usage),
        format_usage(&status.subagent_usage),
        format_cache_detail(&status.prompt_cache),
    );
    if status.prompt_prefix_changes > 0 {
        detail.push_str(&format!(
            "\nstatic prompt prefix changes: {}",
            status.prompt_prefix_changes
        ));
    }
    if status.provider_calls.latest.is_some() {
        detail.push('\n');
        detail.push_str(&status.provider_calls.text());
        detail.push_str("\n/provider for call history");
    }
    detail
}

fn format_cache_detail(cache: &PromptCacheUsage) -> String {
    let count = |tokens: Option<u128>| {
        tokens.map_or_else(|| "not reported".into(), |tokens| tokens.to_string())
    };
    let ratio = cache
        .hit_ratio()
        .map_or_else(|| "n/a".to_owned(), format_hit_ratio);
    let mut text = format!(
        "Prompt cache (session)\ncache reads: {}\nuncached input: {}\ncache writes: {}\ncache hit rate: {ratio}",
        count(cache.cached_tokens()),
        count(cache.uncached_tokens()),
        count(cache.write_tokens),
    );
    if cache.unclassified_prompt_tokens > 0 {
        text.push_str(&format!(
            "\ninput without usable cache reads: {}",
            cache.unclassified_prompt_tokens
        ));
    }
    if cache.inconsistent_reads > 0 {
        text.push_str(&format!(
            "\ninconsistent cache read reports: {}",
            cache.inconsistent_reads
        ));
    }
    text
}

pub(super) fn format_hit_ratio(ratio: f64) -> String {
    format!("{:.1}%", ratio * 100.0)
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
