use anyhow::Result;

#[tokio::main]
async fn main() -> Result<()> {
    heddle::headless::run_headless().await
}
