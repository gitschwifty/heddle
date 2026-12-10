//! Interactive REPL loop. Handles `/`-commands, `!`/`!!` shell prefixes, and
//! `@`-mentions; pipes streaming agent output to stdout.

use std::io::{Read, Write};
use std::sync::Arc;

use anyhow::Result;
use chrono::Utc;
use futures::StreamExt;
use rustyline::error::ReadlineError;
use rustyline::history::DefaultHistory;
use rustyline::{Config, Editor};
use serde_json::json;
use tokio_util::sync::CancellationToken;

use crate::agent::loop_::{
    run_agent_loop_streaming_typed, AgentLoopOptions, PermissionResolver, PermissionResponse,
};
use crate::agent::types::AgentEvent;
use crate::checkpoints::diff::{compute_changes_with_touched, snapshot_meta};
use crate::checkpoints::io::write_checkpoint;
use crate::checkpoints::record::CheckpointRecord;
use crate::cli::completer::MentionCompleter;
use crate::cli::mentions::{build_mention_message, resolve_mentions};
use crate::cli::oneshot::{format_oneshot_output, run_oneshot, OneshotOptions};
use crate::cli::shell::{format_shell_for_context, print_shell_result, run_shell};
use crate::commands::builtins::create_builtin_commands;
use crate::commands::loader::load_custom_commands;
use crate::commands::registry::CommandRegistry;
use crate::commands::types::CommandContext;
use crate::config::loader::ApprovalMode;
use crate::config::paths::get_project_dir;
use crate::context::compaction::{compact_context, should_compact, CompactionConfig};
use crate::context::pruning::{prune_tool_results, PruningOptions};
use crate::herdr::{session_start_source, HerdrReporter, StateReporter};
use crate::history::writer::{append_history_entry, ContentType, HistoryEntry};
use crate::hooks::types::{HookContext, HookEvent};
use crate::permissions::checker::read_only_tool_filter;
use crate::session::jsonl::{append_context_marker, append_message};
use crate::session::setup::{create_session, SessionOptions};
use crate::session::turn::TurnJournal;
use crate::tools::ask_user::create_ask_user_tool;
use crate::types::ToolCall;
use crate::usage::writer::{write_usage_record, UsageRecord};

const PERMISSION_CHOICES: &str =
    "  Allow? [y once / n deny and continue / a allow this tool for the session] ";

fn permission_request_text(name: &str, call: &ToolCall, reason: Option<&str>) -> String {
    let reason = reason.unwrap_or("Approval required");
    let arguments = call.function.arguments.escape_debug();
    format!("  {reason}\n  Action: {name} {arguments}")
}

fn permission_response(answer: &str) -> PermissionResponse {
    match answer.trim().to_ascii_lowercase().as_str() {
        "y" | "yes" => PermissionResponse::Allow,
        "always" | "a" | "session" => PermissionResponse::Always,
        _ => PermissionResponse::Deny { guidance: None },
    }
}

fn build_permission_resolver(
    reporter: StateReporter,
    cancel: CancellationToken,
) -> PermissionResolver {
    Arc::new(
        move |name: String, call: ToolCall, reason: Option<String>| {
            let reporter = reporter.clone();
            let cancel = cancel.clone();
            Box::pin(async move {
                println!(
                    "{}",
                    permission_request_text(&name, &call, reason.as_deref())
                );
                let _blocked = reporter.transition("blocked", "working");
                let answer = Editor::<(), DefaultHistory>::new()
                    .and_then(|mut editor| editor.readline(PERMISSION_CHOICES));
                let answer = match answer {
                    Ok(answer) => answer,
                    Err(ReadlineError::Interrupted) => {
                        cancel.cancel();
                        return PermissionResponse::Deny { guidance: None };
                    }
                    Err(ReadlineError::Eof) => return PermissionResponse::Deny { guidance: None },
                    Err(error) => {
                        eprintln!("  Could not read permission response: {error}");
                        return PermissionResponse::Deny { guidance: None };
                    }
                };
                permission_response(&answer)
            })
        },
    )
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    s.chars().take(max_chars).collect()
}

fn print_help() {
    println!(
        "heddle — interactive LLM CLI

Usage:
  heddle doctor --acp               check local ACP provider configuration
  heddle acp --stdio [OPTIONS]      serve Agent Client Protocol over stdio
  heddle acp --stdio --replay PATH  replay recorded ACP traffic offline
  heddle show ID                    print a complete delegated response
  heddle daemon [--attach]          serve or attach to shared headless IPC (Unix)
  heddle [FLAGS]
  heddle -p <PROMPT> [FLAGS]      run a single prompt and exit
  echo <PROMPT> | heddle [FLAGS]  read prompt from stdin

Session flags:
  --resume <ID|NAME>     resume an existing session by id or name
  --fork <ID|NAME>       fork from an existing session into a new one

One-shot flags:
  -p, --prompt <TEXT>    run a single prompt non-interactively
  --json                 emit JSON output (oneshot only)
  --quiet                suppress diagnostics (oneshot only)
  --agent <NAME>         run under the named agent persona

Other:
  --interactive          force interactive mode even with non-TTY stdin
  -h, --help             print this help

Use /help inside the REPL to list slash commands."
    );
}

fn flag_value(args: &[String], names: &[&str]) -> Option<String> {
    for (i, a) in args.iter().enumerate() {
        if names.contains(&a.as_str()) {
            return args.get(i + 1).cloned();
        }
        for name in names {
            let prefix = format!("{name}=");
            if let Some(rest) = a.strip_prefix(&prefix) {
                return Some(rest.to_string());
            }
        }
    }
    None
}

pub async fn start_cli() -> Result<()> {
    let args: Vec<String> = std::env::args().collect();

    match args.get(1).map(String::as_str) {
        #[cfg(unix)]
        Some("daemon") => {
            anyhow::ensure!(
                args.len() == 2 || (args.len() == 3 && args[2] == "--attach"),
                "usage: heddle daemon [--attach]"
            );
            return crate::headless::daemon::run(args.len() == 3).await;
        }
        #[cfg(unix)]
        Some("--daemon-worker") => return crate::headless::adapter::run_daemon_worker().await,
        Some("show") => {
            anyhow::ensure!(args.len() == 3, "usage: heddle show <tool-call-id>");
            let response = crate::session::list::delegated_response(&args[2])?;
            println!("{}", crate::secret_io::redact(response));
            return Ok(());
        }
        Some("acp") => {
            use clap::Parser;
            let launch = crate::acp::Launch::parse_from(&args[1..]);
            return crate::acp::run_stdio(launch).await;
        }
        Some("doctor") => {
            if matches!(args.get(2).map(String::as_str), Some("--help" | "-h")) {
                println!("Usage: heddle doctor --acp");
                return Ok(());
            }
            anyhow::ensure!(
                args.len() == 3 && args[2] == "--acp",
                "usage: heddle doctor --acp"
            );
            return crate::acp::doctor();
        }
        _ => {}
    }
    if args.iter().any(|a| a == "--help" || a == "-h") {
        print_help();
        return Ok(());
    }

    let resume = flag_value(&args, &["--resume"]);
    let fork = flag_value(&args, &["--fork"]);
    if resume.is_some() && fork.is_some() {
        eprintln!("Error: --resume and --fork are mutually exclusive");
        std::process::exit(1);
    }
    let session_opts_base = SessionOptions {
        resume: resume.clone(),
        fork: fork.clone(),
        ..SessionOptions::default()
    };

    // -p / --prompt non-interactive mode
    let oneshot_idx = args
        .iter()
        .position(|a| a == "-p")
        .or_else(|| args.iter().position(|a| a == "--prompt"));
    if let Some(idx) = oneshot_idx {
        let prompt = match args.get(idx + 1) {
            Some(p) => p.clone(),
            None => {
                eprintln!("Error: -p requires a prompt argument");
                std::process::exit(1);
            }
        };
        let json_flag = args.iter().any(|a| a == "--json");
        let quiet = args.iter().any(|a| a == "--quiet");
        let agent = flag_value(&args, &["--agent"]);
        let opts = OneshotOptions {
            prompt: prompt.clone(),
            json: json_flag,
            quiet,
            agent,
            session_options: Some(session_opts_base.clone()),
        };
        let result = run_oneshot(opts.clone()).await;
        println!("{}", format_oneshot_output(&result, &opts));
        std::process::exit(result.exit_code);
    }

    // Pipe mode: stdin not a TTY → read all and run as oneshot.
    if !atty::is(atty::Stream::Stdin) && !args.iter().any(|a| a == "--interactive") {
        let mut buf = String::new();
        std::io::stdin().read_to_string(&mut buf).ok();
        let prompt = buf.trim().to_string();
        if !prompt.is_empty() {
            let opts = OneshotOptions {
                prompt: prompt.clone(),
                session_options: Some(session_opts_base.clone()),
                ..Default::default()
            };
            let result = run_oneshot(opts.clone()).await;
            println!("{}", format_oneshot_output(&result, &opts));
            std::process::exit(result.exit_code);
        }
    }

    let mut ctx = match create_session(session_opts_base).await {
        Ok(c) => c,
        Err(e) => {
            eprintln!("Error: {e}");
            std::process::exit(1);
        }
    };

    let cwd = std::env::current_dir().unwrap_or_default();
    let mut editor: Editor<MentionCompleter, DefaultHistory> =
        Editor::with_config(Config::builder().build())?;
    editor.set_helper(Some(MentionCompleter::new(cwd.clone())));

    let mut command_registry = CommandRegistry::new();
    for cmd in create_builtin_commands() {
        command_registry.register(cmd);
    }
    for cmd in load_custom_commands(ctx.discovery.as_ref()) {
        command_registry.register(cmd);
    }

    // ask_user tool
    let _ = ctx.registry.register(create_ask_user_tool(Arc::new(
        |question: String, options: Option<Vec<String>>| {
            Box::pin(async move {
                let mut display = format!("\n  [ask_user] {question}");
                if let Some(opts) = &options {
                    if !opts.is_empty() {
                        display.push_str(&format!("\n  Options: {}", opts.join(", ")));
                    }
                }
                println!("{display}");
                print!("  your answer> ");
                let _ = std::io::stdout().flush();
                let mut buf = String::new();
                let _ = std::io::stdin().read_line(&mut buf);
                let answer = buf.trim();
                if answer.is_empty() {
                    "(no response)".to_string()
                } else {
                    answer.to_string()
                }
            })
        },
    )));

    let mut loop_options = AgentLoopOptions {
        prompt_prefix: Some(ctx.prompt_prefix.clone()),
        parallel_tool_calls: ctx.config.parallel_tool_calls,
        tool_artifacts: Some(crate::session::artifacts::ArtifactStore::for_transcript(
            &ctx.session_file,
        )),
        max_iterations: ctx.config.max_iterations,
        doom_loop_threshold: ctx.config.doom_loop_threshold,
        ..AgentLoopOptions::default()
    };
    if ctx.permission_checker.is_none() {
        ctx.permission_checker = Some(Arc::new(parking_lot::Mutex::new(
            crate::permissions::PermissionChecker::new(
                ApprovalMode::AutoEdit,
                ctx.config.permissions_layers.as_deref(),
                Some(cwd.clone()),
            ),
        )));
    }
    if let Some(checker) = &ctx.permission_checker {
        checker.lock().interactive_session_file = Some(ctx.session_file.clone());
        loop_options.permission_checker = Some(checker.clone());
    }
    if matches!(ctx.config.approval_mode, Some(ApprovalMode::Plan)) {
        loop_options.tool_filter = Some(Arc::new(read_only_tool_filter));
        loop_options.plan_mode = true;
    }
    if let Some(runner) = &ctx.hooks_runner {
        loop_options.hooks_runner = Some(runner.clone());
    }

    if let Some(runner) = &ctx.hooks_runner {
        let _ = runner
            .run(HookEvent::SessionStart, HookContext::default())
            .await;
    }

    println!("Heddle CLI — model: {}", ctx.config.model);
    println!("Session: {}", ctx.session_file.display());
    println!("Type \"exit\" or \"quit\" to stop.\n");

    let herdr = HerdrReporter::start(
        "heddle",
        &ctx.session_id,
        session_start_source(resume.is_some(), fork.is_some()),
    );

    let mut turn_counter: u64 = 0;
    let mut cached_meta_snapshot: Option<crate::checkpoints::MetaSnapshot> = None;

    loop {
        let line = editor.readline("you> ");
        let input = match line {
            Ok(s) => s,
            Err(ReadlineError::Eof) | Err(ReadlineError::Interrupted) => break,
            Err(e) => {
                eprintln!("readline error: {e}");
                break;
            }
        };
        let trimmed = input.trim();
        if trimmed.is_empty() {
            continue;
        }
        let _ = editor.add_history_entry(trimmed);

        if trimmed == "exit" || trimmed == "quit" {
            if let Some(runner) = &ctx.hooks_runner {
                let _ = runner
                    .run(HookEvent::SessionEnd, HookContext::default())
                    .await;
            }
            if let Some(mc) = &ctx.metrics_collector {
                let metrics = mc.lock().metrics();
                let cost = ctx.cost_tracker.lock().total_cost();
                let record = UsageRecord {
                    session_id: ctx.session_id.clone(),
                    project: std::env::current_dir()
                        .map(|p| p.to_string_lossy().into_owned())
                        .unwrap_or_default(),
                    created: ctx.session_start_time.to_rfc3339(),
                    ended: Utc::now().to_rfc3339(),
                    duration_ms: (Utc::now() - ctx.session_start_time).num_milliseconds() as u64,
                    metrics,
                    cost_usd: cost,
                };
                let _ = write_usage_record(&record, &get_project_dir(None));
            }
            println!("Goodbye!");
            break;
        }

        // !! shell + inject
        if let Some(rest) = trimmed.strip_prefix("!!") {
            let cmd = rest.trim();
            if cmd.is_empty() {
                continue;
            }
            let result = run_shell(cmd).await;
            print_shell_result(&result);
            let msg = format_shell_for_context(cmd, &result);
            ctx.messages.push(msg.clone());
            let _ = append_message(&ctx.session_file, &msg);
            continue;
        }
        // ! shell only
        if let Some(rest) = trimmed.strip_prefix('!') {
            let cmd = rest.trim();
            if cmd.is_empty() {
                continue;
            }
            let result = run_shell(cmd).await;
            print_shell_result(&result);
            continue;
        }
        // / commands
        if let Some(rest) = trimmed.strip_prefix('/') {
            let (name, args_str) = rest.split_once(char::is_whitespace).unwrap_or((rest, ""));
            if let Some(cmd) = command_registry.get(name) {
                let mut cmd_ctx = CommandContext {
                    config: &mut ctx.config,
                    messages: &mut ctx.messages,
                    registry: &ctx.registry,
                    cost_tracker: ctx.cost_tracker.clone(),
                    model_pricing: ctx.model_pricing.clone(),
                    session_file: ctx.session_file.clone(),
                    session_id: ctx.session_id.clone(),
                    provider: ctx.provider.clone(),
                    weak_provider: ctx.weak_provider.clone(),
                    editor_provider: ctx.editor_provider.clone(),
                    discovery: ctx.discovery.as_ref(),
                    agent_definitions: &ctx.agent_definitions,
                    paste_cache: ctx.paste_cache.clone(),
                    workspace_boundary: ctx.workspace_boundary.clone(),
                };
                let new_model = (cmd.execute)(args_str, &mut cmd_ctx).await;
                if let Some(model) = new_model {
                    match ctx.switch_model(&model) {
                        Ok(()) => println!("  Model switched to: {model}"),
                        Err(error) => eprintln!("  Could not switch model: {error}"),
                    }
                }
                if ctx.features.checkpoints {
                    cached_meta_snapshot = None;
                }
            } else {
                let suggestion = command_registry.suggest(name);
                match suggestion {
                    Some(s) => println!("Unknown command: /{name}. Did you mean /{s}?"),
                    None => {
                        println!("Unknown command: /{name}. Type /help for available commands.")
                    }
                }
            }
            continue;
        }

        let _turn = herdr.state.transition("working", "idle");

        // @ mentions
        let mentions = resolve_mentions(trimmed, &cwd).await;
        for f in &mentions.injected_files {
            println!("  [injected] {} ({} lines)", f.path.display(), f.lines);
        }
        for err in &mentions.errors {
            println!("  [mention] {err}");
        }
        let content = if !mentions.injected_files.is_empty() {
            build_mention_message(trimmed, &mentions.injected_files)
        } else {
            trimmed.to_string()
        };
        let messages_before_turn = ctx.messages.len() as u64;
        let mut journal = TurnJournal::begin(&ctx.session_file, &mut ctx.messages, content)?;
        journal.observe_provider(ctx.config.provider.as_str(), &ctx.config.model);

        turn_counter += 1;
        let turn_user_preview: String = trimmed.chars().take(120).collect();
        // Reuse the prior turn's post-snapshot if we have one — saves a
        // meta.json read on every turn after the first.
        let meta_before = if ctx.features.checkpoints {
            Some(
                cached_meta_snapshot
                    .take()
                    .unwrap_or_else(|| snapshot_meta(None)),
            )
        } else {
            None
        };
        // Collect file paths touched by edit/write tools during the turn.
        // Needed because backup_file is a no-op for fresh-file creates, so
        // the meta diff alone misses brand-new files.
        let mut touched_paths: std::collections::HashSet<String> = std::collections::HashSet::new();

        if let Some(mc) = &ctx.metrics_collector {
            mc.lock().on_user_message();
        }

        if ctx.features.history {
            let _ = append_history_entry(&HistoryEntry {
                timestamp: Utc::now().to_rfc3339(),
                session_id: ctx.session_id.clone(),
                project: std::env::current_dir()
                    .map(|p| p.to_string_lossy().into_owned())
                    .unwrap_or_default(),
                message_preview: trimmed.chars().take(200).collect(),
                content_type: if !mentions.injected_files.is_empty() {
                    ContentType::Mention
                } else {
                    ContentType::Text
                },
            });
        }

        // Pre-prompt hooks
        if let Some(runner) = &ctx.hooks_runner {
            let results = runner
                .run(
                    HookEvent::PrePrompt,
                    HookContext {
                        user_input: Some(trimmed.to_string()),
                        ..Default::default()
                    },
                )
                .await;
            if let Some(blocked) = results.iter().find(|r| r.blocked) {
                println!(
                    "\n  [hook blocked] {}",
                    blocked.reason.as_deref().unwrap_or("hook rejected")
                );
                continue;
            }
        }

        let mut needs_newline = false;
        let cancel = CancellationToken::new();
        let mut options = loop_options.clone();
        options.signal = Some(cancel.clone());
        options.permission_resolver = Some(build_permission_resolver(
            herdr.state.clone(),
            cancel.clone(),
        ));
        let mut stream = run_agent_loop_streaming_typed(
            ctx.provider.clone(),
            ctx.registry.clone(),
            &mut ctx.messages,
            options,
            Some(&mut journal),
        );
        loop {
            let event = tokio::select! {
                event = stream.next() => event,
                Ok(()) = tokio::signal::ctrl_c(), if !cancel.is_cancelled() => {
                    cancel.cancel();
                    continue;
                }
            };
            let Some(event) = event else {
                break;
            };
            let event =
                match event {
                    Ok(event) => event,
                    Err(crate::failure::TurnFailure::Journal(source)) => {
                        drop(stream);
                        return match journal.finish(&mut ctx.messages) {
                            Ok(_) => Err(source),
                            Err(finish) => Err(source
                                .context(format!("also could not finish turn journal: {finish}"))),
                        };
                    }
                    Err(error) => error.into(),
                };
            match event {
                AgentEvent::ContentDelta { text } => {
                    if !needs_newline && text.trim().is_empty() {
                        continue;
                    }
                    if !needs_newline {
                        print!("\nassistant> ");
                        needs_newline = true;
                    }
                    print!("{text}");
                    let _ = std::io::stdout().flush();
                }
                AgentEvent::AssistantMessage { .. } => {
                    if needs_newline {
                        println!("\n");
                        needs_newline = false;
                    }
                    if let Some(mc) = &ctx.metrics_collector {
                        mc.lock().on_assistant_message();
                    }
                }
                AgentEvent::ToolStart { name, call } => {
                    println!("  [tool] {name}({})", call.function.arguments);
                    if let Some(mc) = &ctx.metrics_collector {
                        mc.lock().on_tool_call(&name);
                    }
                }
                AgentEvent::ToolEnd { result, call, .. } => {
                    let preview = if result.len() > 200 {
                        format!("{}...", truncate_chars(&result, 200))
                    } else {
                        result.clone()
                    };
                    println!("  [result] {preview}");
                    if ctx.features.checkpoints
                        && call.function.name == "write_file"
                        && !result.starts_with("Error:")
                    {
                        if let Ok(args) =
                            serde_json::from_str::<serde_json::Value>(&call.function.arguments)
                        {
                            if let Some(p) = args.get("file_path").and_then(|v| v.as_str()) {
                                touched_paths.insert(p.to_string());
                            }
                        }
                    }
                }
                AgentEvent::PermissionRequest { name, reason, .. } => {
                    println!(
                        "  [permission] {name} requires approval: {}",
                        reason.unwrap_or_default()
                    );
                }
                AgentEvent::PermissionDenied { name, reason, .. } => {
                    println!("  [denied] {name}: {reason}");
                }
                AgentEvent::PlanComplete { plan } => {
                    println!("\n  [plan complete]\n{plan}");
                }
                AgentEvent::Usage { usage, .. } => {
                    ctx.cost_tracker.lock().add_usage(&usage);
                    if let Some(mc) = &ctx.metrics_collector {
                        mc.lock()
                            .on_usage(usage.prompt_tokens, usage.completion_tokens);
                    }
                    let tracker = ctx.cost_tracker.lock();
                    let cost_str = tracker
                        .total_cost()
                        .map(|c| format!(" | cost: ${c:.4}"))
                        .unwrap_or_default();
                    println!(
                        "  [tokens: {} in / {} out{cost_str}]",
                        tracker.total_input_tokens(),
                        tracker.total_output_tokens()
                    );
                }
                AgentEvent::RoutedModel { model } => {
                    if model != ctx.config.model {
                        println!("  [model: {model}]");
                    }
                }
                AgentEvent::UpstreamProvider { provider } => {
                    crate::debug::debug("provider", &format!("upstream provider: {provider}"));
                }
                AgentEvent::LoopDetected { count } => {
                    eprintln!(
                        "\n  [warning] Doom loop detected: {count} identical tool call iterations. Stopping."
                    );
                }
                AgentEvent::Error { message } => {
                    eprintln!("  [error] {message}");
                    if let Some(mc) = &ctx.metrics_collector {
                        mc.lock().on_provider_error();
                    }
                }
                AgentEvent::ProviderError {
                    message, telemetry, ..
                } => {
                    eprintln!("  [error] {message}");
                    crate::debug::debug("provider", &format!("telemetry: {telemetry:?}"));
                    if let Some(mc) = &ctx.metrics_collector {
                        mc.lock().on_provider_error();
                    }
                }
                _ => {}
            }
        }
        drop(stream);
        journal.finish(&mut ctx.messages)?;
        if cancel.is_cancelled() {
            println!("\nTurn cancelled.");
        }

        if let Some(before) = meta_before {
            let after = snapshot_meta(None);
            let changes = compute_changes_with_touched(&before, &after, &touched_paths);
            if !changes.is_empty() {
                let rec = CheckpointRecord::new(
                    turn_counter,
                    messages_before_turn,
                    turn_user_preview,
                    changes,
                );
                let _ = write_checkpoint(&ctx.session_file, &rec);
            }
            cached_meta_snapshot = Some(after);
        }

        let prune_result = prune_tool_results(&mut ctx.messages, &PruningOptions::default());
        if prune_result.messages_pruned > 0 {
            let _ = append_context_marker(
                &ctx.session_file,
                &json!({
                    "type": "context_prune",
                    "messages_pruned": prune_result.messages_pruned,
                    "tokens_before": prune_result.tokens_before,
                    "tokens_after": prune_result.tokens_after,
                    "timestamp": Utc::now().to_rfc3339(),
                }),
            );
        }

        if let Some(weak) = &ctx.weak_provider {
            let model_limit = match ctx.config.max_tokens {
                Some(limit) => limit,
                None if matches!(
                    ctx.config.model.as_str(),
                    "openrouter/free" | "openrouter/auto"
                ) =>
                {
                    128_000
                }
                None => ctx
                    .model_pricing
                    .cached_model(&ctx.config.model)
                    .await
                    .map(|model| model.context_length)
                    .filter(|limit| *limit > 0)
                    .unwrap_or(128_000),
            };
            if should_compact(&ctx.messages, model_limit, CompactionConfig::default()) {
                if let Ok(stats) = compact_context(
                    &mut ctx.messages,
                    weak.as_ref(),
                    model_limit,
                    CompactionConfig::default(),
                )
                .await
                {
                    if stats.messages_removed > 0 {
                        let _ = append_context_marker(
                            &ctx.session_file,
                            &json!({
                                "type": "context_compaction",
                                "messages_removed": stats.messages_removed,
                                "tokens_before": stats.tokens_before,
                                "tokens_after": stats.tokens_after,
                                "timestamp": Utc::now().to_rfc3339(),
                            }),
                        );
                    }
                }
            }
        }
        if let Some(runner) = &ctx.hooks_runner {
            let _ = runner
                .run(HookEvent::PostTurn, HookContext::default())
                .await;
        }
    }
    herdr.release().await;
    Ok(())
}

#[cfg(test)]
mod permission_tests {
    use super::*;

    #[test]
    fn repl_approval_choices_preserve_plain_denial_and_allow_modes() {
        assert_eq!(permission_response("YES"), PermissionResponse::Allow);
        assert_eq!(permission_response(" session "), PermissionResponse::Always);
        for answer in ["n", "", "unexpected"] {
            assert_eq!(
                permission_response(answer),
                PermissionResponse::Deny { guidance: None }
            );
        }
        assert!(PERMISSION_CHOICES.contains("n deny and continue"));
    }

    #[test]
    fn repl_displays_reason_and_escaped_action_arguments() {
        let call = serde_json::from_value(json!({
            "id": "write", "type": "function",
            "function": {"name": "write_file", "arguments": "preview\nnext line"},
        }))
        .unwrap();
        assert_eq!(
            permission_request_text("write_file", &call, Some("Write requires approval")),
            "  Write requires approval\n  Action: write_file preview\\nnext line"
        );
    }
}
