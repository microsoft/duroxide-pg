#[path = "../../postgres.rs"]
mod postgres;
#[path = "../../workload.rs"]
mod workload;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    postgres::run(workload::Role::Candidate).await
}
