use std::fmt::Write;

use anyhow::{Result, anyhow, bail};
use log::{info, warn};
use reqwest::Client;
use rusqlite::Connection;
use serde_json::Value;

use crate::db::{self, Post};

#[derive(Debug)]
struct RateLimited;

impl std::fmt::Display for RateLimited {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str("rate limited")
    }
}

impl std::error::Error for RateLimited {}

pub async fn run(client: &Client, conn: &Connection, ig_id: &str, token: &str) -> Result<()> {
    let posts = db::pending_posts(conn)?;
    info!("有 {} 個盤等緊 Post IG", posts.len());
    for (i, post) in posts.iter().enumerate() {
        match publish(client, ig_id, token, post).await {
            Ok(media_id) => {
                db::mark_posted(conn, post.id, &media_id)?;
                info!("Post 咗 IG：{}（media id {media_id}）", post.address_zh);
            }
            Err(e) if e.is::<RateLimited>() => {
                warn!(
                    "IG Post 爆咗上限，今次停手，仲有 {} 個盤等下次再 Post",
                    posts.len() - i
                );
                break;
            }
            Err(e) => warn!("Post IG 失敗，跳過：{}：{e:#}", post.address_zh),
        }
    }
    Ok(())
}

async fn publish(client: &Client, ig_id: &str, token: &str, post: &Post) -> Result<String> {
    // Facebook-login tokens (EAA...) live on graph.facebook.com, Instagram-login tokens on graph.instagram.com.
    let host = if token.starts_with("EAA") {
        "graph.facebook.com"
    } else {
        "graph.instagram.com"
    };
    let media_url = format!("https://{host}/v21.0/{ig_id}/media");
    let caption = caption(post);
    let images: Vec<String> = post
        .image_urls
        .iter()
        .take(10)
        .map(|u| ig_image_url(u))
        .collect();
    // Warm the proxy cache so Instagram's own fetch is fast; failures surface later via Instagram anyway.
    futures::future::join_all(images.iter().map(|u| client.get(u).send())).await;

    let creation_id = if let [image] = images.as_slice() {
        call(
            client,
            &media_url,
            &[
                ("image_url", image),
                ("caption", &caption),
                ("access_token", token),
            ],
        )
        .await?
    } else {
        let mut children = Vec::new();
        for image in &images {
            children.push(
                call(
                    client,
                    &media_url,
                    &[
                        ("image_url", image),
                        ("is_carousel_item", "true"),
                        ("access_token", token),
                    ],
                )
                .await?,
            );
        }
        let children = children.join(",");
        call(
            client,
            &media_url,
            &[
                ("media_type", "CAROUSEL"),
                ("children", &children),
                ("caption", &caption),
                ("access_token", token),
            ],
        )
        .await?
    };
    wait_ready(client, host, &creation_id, token).await?;
    call(
        client,
        &format!("https://{host}/v21.0/{ig_id}/media_publish"),
        &[("creation_id", &creation_id), ("access_token", token)],
    )
    .await
}

/// Polls the container until Instagram finishes fetching the images, else publish fails with "Media ID is not available".
async fn wait_ready(client: &Client, host: &str, id: &str, token: &str) -> Result<()> {
    let url = format!("https://{host}/v21.0/{id}");
    for _ in 0..20 {
        let res = client
            .get(&url)
            .query(&[("fields", "status_code"), ("access_token", token)])
            .send()
            .await?;
        let body: Value = serde_json::from_str(&res.text().await?).unwrap_or(Value::Null);
        if is_ready(&body)? {
            return Ok(());
        }
        tokio::time::sleep(std::time::Duration::from_secs(3)).await;
    }
    bail!("Instagram container {id} 等咗 60 秒都未準備好")
}

fn is_ready(body: &Value) -> Result<bool> {
    match body["status_code"].as_str() {
        Some("FINISHED") => Ok(true),
        Some("IN_PROGRESS") => Ok(false),
        _ => bail!("Instagram container 唔得：{body}"),
    }
}

/// Chung Sen's legacy TLS (static RSA / 1024-bit DHE) and slow overseas link make Instagram time out (subcode 2207003),
/// so its photos go through WordPress's Photon CDN (fetches over plain HTTP), resized to Instagram's max width.
/// wsrv.nl was rejected by Instagram (subcode 2207052), likely Cloudflare blocking Meta's fetcher.
fn ig_image_url(url: &str) -> String {
    match url.strip_prefix("https://www.chungsen.com.hk/") {
        Some(path) => format!("https://i0.wp.com/www.chungsen.com.hk/{path}?w=1440"),
        None => url.to_string(),
    }
}

/// POSTs a form and returns the `id` from the response.
async fn call(client: &Client, url: &str, form: &[(&str, &str)]) -> Result<String> {
    let res = client.post(url).form(form).send().await?;
    let status = res.status();
    let body: Value = serde_json::from_str(&res.text().await?).unwrap_or(Value::Null);
    if status.as_u16() == 429 || is_rate_limit(&body) {
        bail!(RateLimited);
    }
    body["id"]
        .as_str()
        .map(String::from)
        .ok_or_else(|| anyhow!("Instagram {status}: {body}"))
}

/// Graph API throttling codes, plus the content-publishing daily limit subcode.
fn is_rate_limit(body: &Value) -> bool {
    let e = &body["error"];
    matches!(e["code"].as_i64(), Some(4 | 17 | 32 | 613))
        || e["error_subcode"].as_i64() == Some(2207042)
}

pub fn caption(p: &Post) -> String {
    let mut s = format!("🏠 物業地址: {}\n", p.address_zh);
    if let Some(u) = &p.usage {
        writeln!(s, "📝 用途：{u}").unwrap();
    }
    match (p.saleable_area, p.gross_area) {
        (Some(a), _) => writeln!(s, "📏 實用面積：{a} 呎").unwrap(),
        (None, Some(a)) => writeln!(s, "📏 建築面積：{a} 呎").unwrap(),
        _ => {}
    }
    if let Some(price) = p.opening_price {
        writeln!(s, "💰 開價：{price} 萬").unwrap();
    }
    if let Some(c) = &p.contacts {
        writeln!(s, "👨‍💼 聯絡人：\n{c}").unwrap();
    }
    s.trim_end().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn post() -> Post {
        Post {
            id: 1,
            address_zh: "北角馬寶道33號".into(),
            usage: Some("住宅".into()),
            saleable_area: Some(413),
            gross_area: Some(500),
            opening_price: Some(3980.0),
            contacts: Some("陳先生 (69999469)\n劉先生 (91321651)".into()),
            image_urls: vec![],
        }
    }

    #[test]
    fn full_caption() {
        assert_eq!(
            caption(&post()),
            "🏠 物業地址: 北角馬寶道33號\n📝 用途：住宅\n📏 實用面積：413 呎\n💰 開價：3980 萬\n👨‍💼 聯絡人：\n陳先生 (69999469)\n劉先生 (91321651)"
        );
    }

    #[test]
    fn caption_fallbacks() {
        let mut p = post();
        p.saleable_area = None;
        p.opening_price = Some(1.5);
        p.usage = None;
        p.contacts = None;
        assert_eq!(
            caption(&p),
            "🏠 物業地址: 北角馬寶道33號\n📏 建築面積：500 呎\n💰 開價：1.5 萬"
        );
        p.gross_area = None;
        p.opening_price = None;
        assert_eq!(caption(&p), "🏠 物業地址: 北角馬寶道33號");
    }

    #[test]
    fn container_status() {
        assert!(is_ready(&json!({"status_code": "FINISHED"})).unwrap());
        assert!(!is_ready(&json!({"status_code": "IN_PROGRESS"})).unwrap());
        assert!(is_ready(&json!({"status_code": "ERROR"})).is_err());
        assert!(is_ready(&json!({"error": {"code": 100}})).is_err());
    }

    #[test]
    fn image_proxy() {
        assert_eq!(
            ig_image_url("https://www.chungsen.com.hk/attachment/2026-11/a.jpeg"),
            "https://i0.wp.com/www.chungsen.com.hk/attachment/2026-11/a.jpeg?w=1440"
        );
        let aa = "https://www.aaproperty.com.hk/x.jpg";
        assert_eq!(ig_image_url(aa), aa);
    }

    #[test]
    fn rate_limit_detection() {
        assert!(is_rate_limit(&json!({"error": {"code": 4}})));
        assert!(is_rate_limit(
            &json!({"error": {"code": 9, "error_subcode": 2207042}})
        ));
        assert!(!is_rate_limit(&json!({"error": {"code": 100}})));
        assert!(!is_rate_limit(&json!({"id": "1"})));
    }
}
