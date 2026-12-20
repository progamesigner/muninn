#[tokio::main(worker_threads = 4)]
async fn main() -> anyhow::Result<()> {
    muninn::distributed::search().await
}
