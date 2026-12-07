use anyhow::Result;

#[tokio::main]
async fn main() -> Result<()> {
    heddle::tui::run_from_args().await
}
