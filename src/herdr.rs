//! State reporting for Heddle's interactive frontends.

use std::ffi::OsString;
use std::path::PathBuf;
use std::process::{Output, Stdio};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use tokio::process::Command;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio::time::{sleep, timeout, Instant};

const SOURCE: &str = "herdr:heddle";
const AGENT: &str = "heddle";
const REQUEST_TIMEOUT: Duration = Duration::from_secs(1);
const STARTUP_WAIT: Duration = Duration::from_secs(3);

#[derive(Clone)]
pub(crate) struct StateReporter(Option<mpsc::UnboundedSender<Report>>);

pub(crate) struct HerdrReporter {
    pub(crate) state: StateReporter,
    worker: Option<JoinHandle<()>>,
}

pub(crate) struct StateGuard<'a> {
    reporter: &'a StateReporter,
    next: &'static str,
}

enum Report {
    State(&'static str),
    Release,
}

struct Target {
    binary: PathBuf,
    pane: String,
    socket: OsString,
    frontend: &'static str,
    session_id: String,
    seq: u64,
}

pub(crate) fn session_start_source(resume: bool, fork: bool) -> &'static str {
    match (resume, fork) {
        (true, _) => "resume",
        (_, true) => "fork",
        _ => "startup",
    }
}

impl HerdrReporter {
    pub(crate) fn start(
        frontend: &'static str,
        session_id: &str,
        start_source: &'static str,
    ) -> Self {
        let target = Target::from_env(frontend, session_id);
        match target {
            Some(target) => {
                let (tx, rx) = mpsc::unbounded_channel();
                let worker = tokio::spawn(target.run(start_source, rx));
                Self {
                    state: StateReporter(Some(tx)),
                    worker: Some(worker),
                }
            }
            None => Self {
                state: StateReporter(None),
                worker: None,
            },
        }
    }

    pub(crate) async fn release(self) {
        self.state.send(Report::Release);
        if let Some(mut worker) = self.worker {
            if timeout(STARTUP_WAIT + REQUEST_TIMEOUT, &mut worker)
                .await
                .is_err()
            {
                worker.abort();
            }
        }
    }
}

impl StateReporter {
    fn send(&self, report: Report) {
        if let Some(tx) = &self.0 {
            let _ = tx.send(report);
        }
    }

    pub(crate) fn transition(&self, state: &'static str, next: &'static str) -> StateGuard<'_> {
        self.send(Report::State(state));
        StateGuard {
            reporter: self,
            next,
        }
    }
}

impl Drop for StateGuard<'_> {
    fn drop(&mut self) {
        self.reporter.send(Report::State(self.next));
    }
}

impl Target {
    fn from_env(frontend: &'static str, session_id: &str) -> Option<Self> {
        if std::env::var("HERDR_ENV").as_deref() != Ok("1") {
            return None;
        }
        let binary = PathBuf::from(std::env::var_os("HERDR_BIN_PATH")?);
        let pane = std::env::var("HERDR_PANE_ID").ok()?;
        let socket = std::env::var_os("HERDR_SOCKET_PATH")?;
        if !binary.is_absolute() || pane.is_empty() || socket.is_empty() {
            return None;
        }
        Some(Self {
            binary,
            pane,
            socket,
            frontend,
            session_id: session_id.to_owned(),
            seq: 0,
        })
    }

    fn command(&self) -> Command {
        let mut command = Command::new(&self.binary);
        command
            .env("HERDR_SOCKET_PATH", &self.socket)
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        command
    }

    fn report_command(&mut self, action: &str) -> Command {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_micros() as u64);
        self.seq = now.max(self.seq.saturating_add(1));
        let mut command = self.command();
        command.args([
            "pane",
            action,
            &self.pane,
            "--source",
            SOURCE,
            "--agent",
            AGENT,
            "--seq",
            &self.seq.to_string(),
        ]);
        command
    }

    async fn run(mut self, start_source: &str, mut rx: mpsc::UnboundedReceiver<Report>) {
        let mut startup = self.report_command("report-agent-session");
        startup
            .arg(format!("--agent-session-id={}", self.session_id))
            .args(["--session-start-source", start_source]);
        if run_command(startup).await.is_some() {
            // Herdr may queue an early session report until its foreground
            // process scan confirms the reporter. Wait before attaching argv.
            let deadline = Instant::now() + STARTUP_WAIT;
            while Instant::now() < deadline {
                let mut query = self.command();
                query.args(["pane", "get", &self.pane]);
                let Some(result) = run_command(query).await else {
                    break;
                };
                if serde_json::from_slice::<serde_json::Value>(&result.stdout).is_ok_and(|value| {
                    let session = &value["result"]["pane"]["agent_session"];
                    session["source"].as_str() == Some(SOURCE)
                        && session["value"].as_str() == Some(self.session_id.as_str())
                }) {
                    break;
                }
                sleep(Duration::from_millis(75)).await;
            }
        }
        self.report_state("idle").await;
        while let Some(report) = rx.recv().await {
            match report {
                Report::State(state) => self.report_state(state).await,
                Report::Release => {
                    let _ = run_command(self.report_command("release-agent")).await;
                    break;
                }
            }
        }
    }

    async fn report_state(&mut self, state: &str) {
        let mut command = self.report_command("report-agent");
        command
            .args(["--state", state])
            .arg(format!("--agent-session-id={}", self.session_id))
            .args(["--", self.frontend, "--resume", &self.session_id]);
        let _ = run_command(command).await;
    }
}

async fn run_command(mut command: Command) -> Option<Output> {
    let output = timeout(REQUEST_TIMEOUT, command.output())
        .await
        .ok()?
        .ok()?;
    output.status.success().then_some(output)
}
