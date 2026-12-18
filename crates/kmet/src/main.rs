#[tokio::main]
async fn main() -> anyhow::Result<()> {
    kmet::run().await
}
