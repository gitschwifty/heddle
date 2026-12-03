use super::*;
use ratatui::{backend::TestBackend, Terminal};

fn prompt(app: &mut TuiApp) -> oneshot::Receiver<RuntimePermissionResponse> {
    let (respond_to, receiver) = oneshot::channel();
    app.set_permission_prompt(PermissionPrompt {
        request: RuntimePermissionRequest {
            name: "write_file".into(),
            call: serde_json::from_value(serde_json::json!({
                "id": "call_guidance", "type": "function",
                "function": {"name": "write_file", "arguments": "{}"}
            }))
            .unwrap(),
            reason: Some("requires approval".into()),
        },
        respond_to,
    });
    receiver
}

async fn key(app: &mut TuiApp, code: KeyCode, modifiers: KeyModifiers) {
    let (tx, _rx) = mpsc::channel(1);
    app.handle_key(KeyEvent::new(code, modifiers), &tx, &mut 0)
        .await
        .unwrap();
}

#[tokio::test]
async fn guidance_accepts_choice_letters_and_multiline_text() {
    let mut app = TuiApp::new();
    app.input.insert_char('x');
    let mut receiver = prompt(&mut app);
    key(&mut app, KeyCode::Char('s'), KeyModifiers::NONE).await;
    for c in "nay\\".chars() {
        key(&mut app, KeyCode::Char(c), KeyModifiers::NONE).await;
    }
    key(&mut app, KeyCode::Enter, KeyModifiers::NONE).await;
    key(&mut app, KeyCode::Char('é'), KeyModifiers::NONE).await;
    key(&mut app, KeyCode::Enter, KeyModifiers::SHIFT).await;
    key(&mut app, KeyCode::Char('g'), KeyModifiers::NONE).await;

    let mut terminal = Terminal::new(TestBackend::new(100, 20)).unwrap();
    terminal.draw(|frame| draw(frame, &mut app)).unwrap();
    let screen: String = terminal
        .backend()
        .buffer()
        .content()
        .iter()
        .map(|cell| cell.symbol())
        .collect();
    assert!(screen.contains("Deny with guidance"));
    assert!(screen.contains("The tool stays blocked. The model receives your note and continues."));
    assert!(screen.contains("nay"));

    key(&mut app, KeyCode::Enter, KeyModifiers::NONE).await;
    assert_eq!(
        receiver.try_recv().unwrap(),
        RuntimePermissionResponse::Deny {
            guidance: Some("nay\né\ng".into())
        }
    );
    assert!(app.permission_prompt.is_none());
    assert!(app.permission_guidance.is_none());
    assert_eq!(app.input.text(), "x");
}

#[tokio::test]
async fn escape_returns_to_choices_and_blank_guidance_denies() {
    let mut app = TuiApp::new();
    let mut receiver = prompt(&mut app);
    key(&mut app, KeyCode::Char('g'), KeyModifiers::NONE).await;
    key(&mut app, KeyCode::Esc, KeyModifiers::NONE).await;
    assert!(receiver.try_recv().is_err());
    assert!(app.permission_prompt.is_some());
    assert!(app.permission_guidance.is_none());
    key(&mut app, KeyCode::Char('g'), KeyModifiers::NONE).await;
    key(&mut app, KeyCode::Char(' '), KeyModifiers::NONE).await;
    key(&mut app, KeyCode::Enter, KeyModifiers::NONE).await;
    assert_eq!(
        receiver.try_recv().unwrap(),
        RuntimePermissionResponse::Deny { guidance: None }
    );
}

#[test]
fn delegated_permission_shows_tools_and_read_only_without_the_prompt() {
    let view = |arguments: serde_json::Value| {
        PermissionPromptView::from_request(&RuntimePermissionRequest {
            name: "subagent".into(),
            call: serde_json::from_value(serde_json::json!({
                "id": "delegate", "type": "function",
                "function": {"name": "subagent", "arguments": arguments.to_string()}
            }))
            .unwrap(),
            reason: None,
        })
        .arguments
    };
    assert_eq!(
        view(serde_json::json!({
            "prompt": "private prompt", "tools": ["bash", "write_file"], "read_only": false,
        })),
        "Delegated task (read_only: false, tools: bash, write_file)"
    );
    assert_eq!(
        view(serde_json::json!({"prompt": "private prompt", "read_only": true})),
        "Delegated task (read_only: true, tools: inherited)"
    );
    assert_eq!(
        view(serde_json::json!({"prompt": "private prompt", "tools": []})),
        "Delegated task (read_only: false, tools: none)"
    );
    assert_eq!(
        view(serde_json::json!({"prompt": "private prompt", "tools": ["bash\nprivate prompt"]})),
        "Delegated task (read_only: false, tools: invalid)"
    );
}

#[test]
fn rendered_delegation_approval_keeps_prompt_and_other_arguments_private() {
    let mut app = TuiApp::new();
    let (respond_to, _receiver) = oneshot::channel();
    let arguments = serde_json::json!({
        "prompt": "private child instructions",
        "tools": ["bash", "read_file"],
        "read_only": true,
        "unexpected": "private extra argument",
    });
    app.set_permission_prompt(PermissionPrompt {
        request: RuntimePermissionRequest {
            name: "subagent".into(),
            call: serde_json::from_value(serde_json::json!({
                "id": "delegate", "type": "function",
                "function": {"name": "subagent", "arguments": arguments.to_string()},
            }))
            .unwrap(),
            reason: Some("Requires approval".into()),
        },
        respond_to,
    });

    let mut terminal = Terminal::new(TestBackend::new(120, 20)).unwrap();
    terminal.draw(|frame| draw(frame, &mut app)).unwrap();
    let screen: String = terminal
        .backend()
        .buffer()
        .content()
        .iter()
        .map(|cell| cell.symbol())
        .collect();
    assert!(screen.contains("Delegated task (read_only: true, tools: bash, read_file)"));
    assert!(!screen.contains("private child instructions"));
    assert!(!screen.contains("private extra argument"));
}

#[tokio::test]
async fn choice_mode_displays_all_actions_and_denies_without_guidance() {
    let mut app = TuiApp::new();
    let mut receiver = prompt(&mut app);
    let mut terminal = Terminal::new(TestBackend::new(120, 20)).unwrap();
    terminal.draw(|frame| draw(frame, &mut app)).unwrap();
    let screen: String = terminal
        .backend()
        .buffer()
        .content()
        .iter()
        .map(|cell| cell.symbol())
        .collect();
    for label in [
        "Y allow once",
        "N deny",
        "A allow this tool for the session",
        "S/G deny with guidance",
    ] {
        assert!(screen.contains(label), "missing choice {label}");
    }
    key(&mut app, KeyCode::Char('n'), KeyModifiers::NONE).await;
    assert_eq!(
        receiver.try_recv().unwrap(),
        RuntimePermissionResponse::Deny { guidance: None }
    );
    assert!(app.permission_prompt.is_none());
}
