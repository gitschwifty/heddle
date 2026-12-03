use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use futures::StreamExt;
use heddle::agent::loop_::{run_agent_loop, AgentLoopOptions, PermissionResponse};
use heddle::agent::types::AgentEvent;
use heddle::config::loader::{ApprovalMode, PermissionsLayer};
use heddle::permissions::checker::PermissionChecker;
use heddle::tools::registry::ToolRegistry;
use heddle::tools::subagent::{create_subagent_tool, SubagentOptions};
use heddle::tools::types::{ExecOptions, HeddleTool, ToolConcurrency};
use heddle::types::Message;
use parking_lot::Mutex;
use serde_json::{json, Value};
use tokio::sync::{Barrier, Notify};
use tokio_util::sync::CancellationToken;

mod common;
use common::mocks::{text_response, tool_call_response, MockProvider};

#[derive(Default)]
struct Activity {
    active: AtomicUsize,
    peak: AtomicUsize,
    written: AtomicUsize,
}

struct Probe {
    name: &'static str,
    class: ToolConcurrency,
    activity: Arc<Activity>,
    pair: Arc<Barrier>,
    entered: Arc<Notify>,
}

#[async_trait]
impl HeddleTool for Probe {
    fn name(&self) -> &str {
        self.name
    }

    fn description(&self) -> &str {
        "Probe scheduler ordering"
    }

    fn parameters(&self) -> Value {
        json!({"type":"object"})
    }

    fn concurrency_class(&self) -> ToolConcurrency {
        self.class
    }

    async fn execute(&self, params: Value, options: ExecOptions) -> String {
        struct Active<'a>(&'a AtomicUsize);
        impl Drop for Active<'_> {
            fn drop(&mut self) {
                self.0.fetch_sub(1, Ordering::SeqCst);
            }
        }
        let n = self.activity.active.fetch_add(1, Ordering::SeqCst) + 1;
        let _active = Active(&self.activity.active);
        self.activity.peak.fetch_max(n, Ordering::SeqCst);
        if self.class == ToolConcurrency::Mutating {
            assert_eq!(n, 1);
            self.activity.written.store(1, Ordering::SeqCst);
        }
        if params["pair"] == true {
            self.pair.wait().await;
        }
        if params["slow"] == true {
            self.entered.notify_one();
            options.signal.unwrap().cancelled().await;
        }
        if params["wait_for_slow"] == true {
            self.entered.notified().await;
        }
        self.activity.written.load(Ordering::SeqCst).to_string()
    }
}

fn registry(activity: Arc<Activity>) -> ToolRegistry {
    let mut registry = ToolRegistry::new();
    for (name, class) in [
        ("read_file", ToolConcurrency::ReadOnly),
        ("write_file", ToolConcurrency::Mutating),
    ] {
        registry
            .register(Arc::new(Probe {
                name,
                class,
                activity: activity.clone(),
                pair: Arc::new(Barrier::new(2)),
                entered: Arc::new(Notify::new()),
            }))
            .unwrap();
    }
    registry
}

async fn run(
    registry: ToolRegistry,
    calls: &[(&str, Value)],
    mut options: AgentLoopOptions,
) -> (Vec<AgentEvent>, Vec<Message>) {
    let provider = MockProvider::new()
        .push_response(tool_call_response(calls))
        .push_response(text_response("done"));
    options.parallel_tool_calls = Some(2);
    let mut messages = Vec::new();
    let events = tokio::time::timeout(
        Duration::from_secs(3),
        run_agent_loop(provider, registry, &mut messages, options).collect(),
    )
    .await
    .expect("wave should finish");
    (events, messages)
}

#[tokio::test]
async fn waves_cap_reads_and_keep_write_between_read_waves() {
    let activity = Arc::new(Activity::default());
    let calls = [
        ("read_file", json!({"pair":true})),
        ("read_file", json!({"pair":true})),
        ("read_file", json!({})),
        ("write_file", json!({})),
        ("read_file", json!({"pair":true})),
        ("read_file", json!({"pair":true})),
    ];
    let (events, messages) = run(registry(activity.clone()), &calls, Default::default()).await;
    assert_eq!(activity.peak.load(Ordering::SeqCst), 2);
    let waves: Vec<_> = events
        .iter()
        .filter_map(|event| match event {
            AgentEvent::ToolWaveChanged { total } => Some(*total),
            _ => None,
        })
        .collect();
    assert_eq!(waves, [Some(3), None, Some(2), None]);
    let results: Vec<_> = messages
        .iter()
        .filter_map(|message| match message {
            Message::Tool(tool) => Some((tool.tool_call_id.as_str(), tool.content.as_str())),
            _ => None,
        })
        .collect();
    assert_eq!(
        results,
        [
            ("call_0", "0"),
            ("call_1", "0"),
            ("call_2", "0"),
            ("call_3", "1"),
            ("call_4", "1"),
            ("call_5", "1"),
        ]
    );
    let start_write = events
        .iter()
        .position(|event| {
            matches!(event,
        AgentEvent::ToolStart { call, .. } if call.id == "call_3")
        })
        .unwrap();
    let first_wave_end = events
        .iter()
        .position(|event| matches!(event, AgentEvent::ToolWaveChanged { total: None }))
        .unwrap();
    assert!(first_wave_end < start_write);
    assert_eq!(
        events[..start_write]
            .iter()
            .filter(|event| matches!(event, AgentEvent::ToolEnd { .. }))
            .count(),
        3
    );
}

#[tokio::test]
async fn permission_allow_runs_parallel_and_ask_drains_the_wave() {
    let activity = Arc::new(Activity::default());
    let checked_activity = activity.clone();
    let rules = [PermissionsLayer {
        ask: vec!["read_file(ask.txt)".into()],
        ..Default::default()
    }];
    let calls = [
        ("read_file", json!({"pair":true})),
        ("read_file", json!({"pair":true})),
        ("read_file", json!({"file_path":"ask.txt"})),
        ("read_file", json!({"pair":true})),
        ("read_file", json!({"pair":true})),
    ];
    let (events, _) = run(
        registry(activity.clone()),
        &calls,
        AgentLoopOptions {
            permission_checker: Some(Arc::new(Mutex::new(PermissionChecker::new(
                ApprovalMode::Suggest,
                Some(&rules),
                None,
            )))),
            permission_resolver: Some(Arc::new(move |_, call, _| {
                assert_eq!(call.id, "call_2");
                assert_eq!(checked_activity.active.load(Ordering::SeqCst), 0);
                Box::pin(async { PermissionResponse::Allow })
            })),
            ..Default::default()
        },
    )
    .await;
    assert_eq!(activity.peak.load(Ordering::SeqCst), 2);
    let asks = events
        .iter()
        .filter(|event| matches!(event, AgentEvent::PermissionRequest { .. }));
    assert_eq!(asks.count(), 1);
}

#[tokio::test]
async fn read_only_subagents_share_a_wave() {
    let activity = Arc::new(Activity::default());
    let children = registry(activity.clone());
    let child = MockProvider::new();
    for _ in 0..2 {
        child.push_response(tool_call_response(&[("read_file", json!({"pair":true}))]));
    }
    for _ in 0..2 {
        child.push_response(text_response("finished"));
    }
    let mut parent = ToolRegistry::new();
    parent
        .register(create_subagent_tool(
            child,
            children,
            SubagentOptions::default(),
        ))
        .unwrap();
    let (events, messages) = run(
        parent,
        &[
            ("subagent", json!({"prompt":"one", "tools":["read_file"]})),
            ("subagent", json!({"prompt":"two", "read_only":true})),
        ],
        Default::default(),
    )
    .await;
    let lifecycle: Vec<_> = events
        .iter()
        .filter_map(|event| match event {
            AgentEvent::SubagentStarted { child } => Some((&child.id, true)),
            AgentEvent::SubagentCompleted { child, usage, .. } => {
                assert_eq!(usage.tool_calls, 1);
                assert_eq!(usage.input_tokens, 20);
                Some((&child.id, false))
            }
            _ => None,
        })
        .collect();
    assert_eq!(lifecycle.len(), 4);
    assert!(lifecycle[0].1 && lifecycle[1].1);
    assert_ne!(lifecycle[0].0, lifecycle[1].0);
    for (id, _) in &lifecycle[..2] {
        assert!(lifecycle[2..]
            .iter()
            .any(|(completed, running)| completed == id && !running));
    }
    assert_eq!(activity.peak.load(Ordering::SeqCst), 2);
    assert_eq!(
        messages
            .iter()
            .filter(|message| matches!(message,
        Message::Tool(tool) if tool.content == "finished"))
            .count(),
        2
    );
}

#[tokio::test]
async fn cancellation_keeps_out_of_order_completed_result_at_its_original_slot() {
    let activity = Arc::new(Activity::default());
    let signal = CancellationToken::new();
    let calls = [
        ("read_file", json!({"slow":true})),
        ("read_file", json!({"wait_for_slow":true})),
        ("write_file", json!({})),
    ];
    let provider = MockProvider::new().push_response(tool_call_response(&calls));
    let mut messages = Vec::new();
    let mut stream = run_agent_loop(
        provider,
        registry(activity.clone()),
        &mut messages,
        AgentLoopOptions {
            signal: Some(signal.clone()),
            parallel_tool_calls: Some(2),
            ..Default::default()
        },
    );
    tokio::time::timeout(Duration::from_secs(3), async {
        let mut starts = 0;
        while let Some(event) = stream.next().await {
            match event {
                AgentEvent::ToolStart { .. } => starts += 1,
                AgentEvent::ToolEnd { call, .. } => {
                    assert_eq!(call.id, "call_1");
                    assert_eq!(starts, 2);
                    signal.cancel();
                    break;
                }
                _ => {}
            }
        }
        assert!(signal.is_cancelled());
        assert!(matches!(
            stream.next().await,
            Some(AgentEvent::ToolWaveChanged { total: None })
        ));
        assert!(stream.next().await.is_none());
    })
    .await
    .unwrap();
    drop(stream);
    assert_eq!(activity.written.load(Ordering::SeqCst), 0);
    let results: Vec<_> = messages
        .iter()
        .filter_map(|message| match message {
            Message::Tool(tool) => Some(tool),
            _ => None,
        })
        .collect();
    assert_eq!(
        results
            .iter()
            .map(|tool| tool.tool_call_id.as_str())
            .collect::<Vec<_>>(),
        ["call_0", "call_1", "call_2"]
    );
    assert!(results[0].content.contains("interrupted"));
    assert_eq!(results[1].content, "0");
    assert!(results[2].content.contains("interrupted"));
}

#[tokio::test]
async fn cancelling_a_running_child_reports_terminal_lifecycle() {
    let transcript_dir = tempfile::tempdir().unwrap();
    let children = registry(Arc::new(Activity::default()));
    let child = MockProvider::new()
        .push_response(tool_call_response(&[("read_file", json!({"slow":true}))]));
    let mut parent = ToolRegistry::new();
    parent
        .register(create_subagent_tool(
            child,
            children,
            SubagentOptions {
                transcript_dir: Some(transcript_dir.path().to_owned()),
                ..Default::default()
            },
        ))
        .unwrap();
    let provider = MockProvider::new().push_response(tool_call_response(&[(
        "subagent",
        json!({"prompt":"private child input", "read_only":true}),
    )]));
    let signal = CancellationToken::new();
    let mut messages = Vec::new();
    let mut stream = run_agent_loop(
        provider,
        parent,
        &mut messages,
        AgentLoopOptions {
            signal: Some(signal.clone()),
            ..Default::default()
        },
    );
    let mut started = None;
    let mut cancelled = None;
    tokio::time::timeout(Duration::from_secs(3), async {
        while let Some(event) = stream.next().await {
            match event {
                AgentEvent::SubagentStarted { child } => {
                    started = Some(child.id);
                    signal.cancel();
                }
                AgentEvent::SubagentCancelled { child, .. } => cancelled = Some(child.id),
                _ => {}
            }
        }
    })
    .await
    .unwrap();
    let id = started.expect("child started");
    assert_eq!(cancelled.as_deref(), Some(id.as_str()));
    let transcript =
        std::fs::read_to_string(transcript_dir.path().join(format!("{id}.jsonl"))).unwrap();
    assert!(transcript.contains("\"outcome\":\"cancelled\""));
}
