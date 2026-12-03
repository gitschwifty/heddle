//! Ordered waves with a serial barrier at the first non-parallel call.

use std::future::Future;

pub(crate) const DEFAULT_PARALLEL_TOOL_CALLS: usize = 1;
pub(crate) const MAX_PARALLEL_TOOL_CALLS: usize = 8;

pub(crate) fn wave_size<T>(remaining: &[T], mut parallel_safe: impl FnMut(&T) -> bool) -> usize {
    remaining
        .iter()
        .position(|call| !parallel_safe(call))
        .unwrap_or(remaining.len())
        .max(1)
}

/// Parallel read-only tools can do synchronous filesystem work. Spawn them on
/// the runtime so one directory walk cannot hold up the other tools in a wave.
pub(crate) async fn run_parallel(future: impl Future<Output = String> + Send + 'static) -> String {
    struct RunningTool(tokio::task::JoinHandle<String>);

    impl Drop for RunningTool {
        fn drop(&mut self) {
            self.0.abort();
        }
    }

    let mut task = RunningTool(tokio::spawn(future));
    match (&mut task.0).await {
        Ok(result) => result,
        Err(error) => format!("Error: parallel tool task failed: {error}"),
    }
}
