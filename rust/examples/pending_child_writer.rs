use std::env;

use durable_workflow_server::runtime::{Runtime, router};

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let database = env::var("DW_TEST_FIXTURE_SQLITE")?;
    let token = env::var("DW_TEST_FIXTURE_TOKEN")?;
    let runtime = Runtime::open(&database, token).await?.with_workflow_child_inputs();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    println!("{}", listener.local_addr()?);
    axum::serve(listener, router(runtime.clone()))
        .with_graceful_shutdown(async {
            tokio::signal::ctrl_c().await.expect("register fixture shutdown");
        })
        .await?;
    runtime.close().await;
    Ok(())
}
