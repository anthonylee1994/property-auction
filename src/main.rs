mod aa;
mod chungsen;
mod db;
mod instagram;
mod scrape;

use anyhow::{Context, Result, bail};
use log::error;

#[tokio::main(flavor = "current_thread")]
async fn main() {
    dotenvy::dotenv().ok();
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();
    if let Err(e) = run().await {
        error!("{e:#}");
        std::process::exit(1);
    }
}

async fn run() -> Result<()> {
    let cmd = std::env::args().nth(1);
    let (scrape, publish) = match cmd.as_deref() {
        None => (true, true),
        Some("scrape") => (true, false),
        Some("publish") => (false, true),
        Some(other) => bail!("搵唔到呢個指令：{other}，用法：property-auction [scrape|publish]"),
    };
    let path = std::env::var("DATABASE_PATH").unwrap_or_else(|_| "data/auction.db".into());
    if let Some(dir) = std::path::Path::new(&path).parent() {
        std::fs::create_dir_all(dir)?;
    }
    let conn = db::open(&path).with_context(|| format!("連接唔到數據庫 {path}"))?;
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(30))
        .build()?;

    if scrape {
        scrape::run(&client, &conn).await;
    }
    if publish {
        let ig_id = std::env::var("INSTAGRAM_ID").context("未設定 INSTAGRAM_ID")?;
        let token = std::env::var("INSTAGRAM_TOKEN").context("未設定 INSTAGRAM_TOKEN")?;
        instagram::run(&client, &conn, &ig_id, &token).await?;
    }
    Ok(())
}
