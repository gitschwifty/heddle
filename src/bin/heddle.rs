use anyhow::Result;

#[tokio::main]
async fn main() -> Result<()> {
    heddle::cli::start_cli().await
}
