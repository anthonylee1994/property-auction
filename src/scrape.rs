use std::collections::HashSet;
use std::sync::LazyLock;

use anyhow::Result;
use futures::{StreamExt, stream};
use log::{info, warn};
use regex::Regex;
use reqwest::Client;
use rusqlite::Connection;
use scraper::{ElementRef, Node};

use crate::{aa, chungsen, db};

pub struct Auction {
    pub source_id: String,
    pub auction_at: String,
    pub venue: Option<String>,
}

#[derive(Default, Debug)]
pub struct Property {
    pub source_id: String,
    pub lot_no: Option<i64>,
    pub property_code: Option<String>,
    pub address_zh: String,
    pub address_en: Option<String>,
    pub usage: Option<String>,
    pub status: Option<String>,
    pub gross_area: Option<i64>,
    pub saleable_area: Option<i64>,
    pub site_area: Option<i64>,
    pub area_note: Option<String>,
    pub opening_price: Option<f64>,
    pub viewing_time: Option<String>,
    pub contacts: Option<String>,
    pub url: String,
    pub image_urls: Option<Vec<String>>,
}

pub async fn run(client: &Client, conn: &Connection) {
    for source in ["aa", "chungsen"] {
        if let Err(e) = scrape_site(client, conn, source).await {
            warn!("爬「{}」失敗，跳過：{e:#}", site_name(source));
        }
    }
}

pub fn site_name(source: &str) -> &'static str {
    if source == "aa" {
        "環亞物業拍賣網頁"
    } else {
        "忠誠地產網頁"
    }
}

async fn scrape_site(client: &Client, conn: &Connection, source: &str) -> Result<()> {
    let name = site_name(source);
    let is_aa = source == "aa";
    let index = fetch(
        client,
        if is_aa {
            aa::INDEX_URL
        } else {
            chungsen::INDEX_URL
        },
    )
    .await?;
    let mut auctions = if is_aa {
        aa::parse_index(&index)
    } else {
        chungsen::parse_index(&index)
    };
    // a re-listed unit shows up in old and new auctions; newest last so its data wins the upsert
    auctions.sort_by(|a, b| a.auction_at.cmp(&b.auction_at));
    info!("開始爬「{name}」，搵到 {} 個拍賣日", auctions.len());

    let pages = futures::future::join_all(auctions.iter().map(|a| {
        let url = if is_aa {
            aa::list_url(&a.source_id)
        } else {
            chungsen::list_url(&a.source_id)
        };
        async move { fetch(client, &url).await }
    }))
    .await;
    let have_photos = db::keys_with_photos(conn, source)?;
    let param = if is_aa { "bid" } else { "cid" };

    for (mut auction, page) in auctions.into_iter().zip(pages) {
        let html = match page {
            Ok(h) => h,
            Err(e) => {
                warn!(
                    "{name} {param}={} 攞唔到頁面，跳過：{e:#}",
                    auction.source_id
                );
                continue;
            }
        };
        let rows = if is_aa {
            aa::parse_list(&html)
        } else {
            chungsen::parse_list(&html, &mut auction)
        };
        let mut props = Vec::new();
        for (i, row) in rows.into_iter().enumerate() {
            match row {
                Ok(p) => props.push(p),
                Err(e) => warn!(
                    "{name} {param}={} 第 {} 行解析唔到，跳過：{e}",
                    auction.source_id,
                    i + 1
                ),
            }
        }

        let new: Vec<usize> = (0..props.len())
            .filter(|&i| !have_photos.contains(&address_key(&props[i].address_zh)))
            .collect();
        let details: Vec<_> = stream::iter(new.iter().map(|&i| fetch(client, &props[i].url)))
            .buffered(8)
            .collect()
            .await;
        for (&i, detail) in new.iter().zip(details) {
            match detail {
                Ok(h) => {
                    let p = &mut props[i];
                    p.image_urls = Some(if is_aa {
                        aa::parse_photos(&h, &p.source_id)
                    } else {
                        chungsen::parse_photos(&h)
                    });
                }
                Err(e) => warn!("{name} 攞唔到 {} 嘅相，跳過：{e:#}", props[i].url),
            }
        }

        let auction_id = db::upsert_auction(conn, source, &auction)?;
        for p in &props {
            db::upsert_property(conn, auction_id, source, p)?;
        }
        info!(
            "{name} {}：攞到 {} 個盤（攞相 {} 個）",
            auction.auction_at,
            props.len(),
            new.len()
        );
    }
    Ok(())
}

async fn fetch(client: &Client, url: &str) -> Result<String> {
    Ok(client
        .get(url)
        .send()
        .await?
        .error_for_status()?
        .text()
        .await?)
}

pub fn text(el: ElementRef) -> String {
    el.text()
        .collect::<Vec<_>>()
        .join(" ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// Non-empty text chunks, i.e. `<br>`-separated lines.
pub fn lines(el: ElementRef) -> Vec<String> {
    el.text()
        .map(|t| t.split_whitespace().collect::<Vec<_>>().join(" "))
        .filter(|t| !t.is_empty())
        .collect()
}

pub fn own_text(el: ElementRef) -> String {
    let parts: Vec<&str> = el
        .children()
        .filter_map(|n| {
            if let Node::Text(t) = n.value() {
                Some(&**t)
            } else {
                None
            }
        })
        .collect();
    parts
        .join(" ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

pub fn non_empty(s: String) -> Option<String> {
    if s.is_empty() { None } else { Some(s) }
}

/// "6999 9469 陳先生 ... 9132 1651 劉先生" -> "陳先生 (69999469)\n劉先生 (91321651)"
pub fn normalize_contacts(s: &str) -> Option<String> {
    static RE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(\d{4}) ?(\d{4})\s*([^\s\d/]+)").unwrap());
    non_empty(
        RE.captures_iter(s)
            .map(|c| format!("{} ({}{})", &c[3], &c[1], &c[2]))
            .collect::<Vec<_>>()
            .join("\n"),
    )
}

/// "385+平台120 (未核實)" -> (Some(385), Some("+平台120 (未核實)")); "---" -> (None, None)
pub fn parse_area(s: &str) -> (Option<i64>, Option<String>) {
    static RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\d[\d,]*").unwrap());
    match RE.find(s) {
        Some(m) => (
            m.as_str().replace(',', "").parse().ok(),
            non_empty(s[m.end()..].trim().to_string()),
        ),
        None => (None, None),
    }
}

/// First number in the text; shortcut: "自由250萬; 第二100" keeps only 250, fine for a caption.
pub fn parse_price(s: &str) -> Option<f64> {
    static RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\d+(\.\d+)?").unwrap());
    RE.find(&s.replace(',', ""))
        .and_then(|m| m.as_str().parse().ok())
}

/// Splits the trailing "(物業編號: 00018924)" / "物業編號 26121601" off an address.
pub fn split_property_code(s: &str) -> (String, Option<String>) {
    static RE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"\s*[(（]?\s*物業編號[:：]?\s*(\w+)\s*[)）]?\s*$").unwrap());
    match RE.captures(s) {
        Some(c) => (
            s[..c.get(0).unwrap().start()].to_string(),
            Some(c[1].to_string()),
        ),
        None => (s.to_string(), None),
    }
}

/// "下午3:00-5:00" / "下午3時正" -> "15:00"
pub fn parse_time(s: &str) -> Option<String> {
    static RE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(上午|下午|中午)\s*(\d{1,2})(?:[:：時](\d{2}))?").unwrap());
    let c = RE.captures(s)?;
    let mut h: u32 = c[2].parse().ok()?;
    if &c[1] == "下午" && h < 12 {
        h += 12;
    }
    Some(format!("{h:02}:{}", c.get(3).map_or("00", |m| m.as_str())))
}

/// Dedupe key for a property: a unit re-listed in a later auction gets a new site id and a reworded address
/// ("新界沙田…60字樓F" vs "沙田…60樓F"). shortcut: only handles spacing / 字樓 / 新界 / notes after 。, extend when new variants show up.
pub fn address_key(addr: &str) -> String {
    let main = addr.split('。').next().unwrap_or(addr);
    let s: String = main.chars().filter(|c| !c.is_whitespace()).collect();
    let s = s.replace("字樓", "樓");
    s.strip_prefix("新界").unwrap_or(&s).to_string()
}

pub fn dedupe(v: Vec<String>) -> Vec<String> {
    let mut seen = HashSet::new();
    v.into_iter().filter(|x| seen.insert(x.clone())).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn contacts() {
        assert_eq!(
            normalize_contacts("6999 9469 陳先生 9132 1651 劉先生").unwrap(),
            "陳先生 (69999469)\n劉先生 (91321651)"
        );
        assert_eq!(
            normalize_contacts("98331884 鄭先生").unwrap(),
            "鄭先生 (98331884)"
        );
        assert_eq!(normalize_contacts("歡迎查詢"), None);
    }

    #[test]
    fn area() {
        assert_eq!(parse_area("385"), (Some(385), None));
        assert_eq!(
            parse_area("385+平台120 (未核實)"),
            (Some(385), Some("+平台120 (未核實)".into()))
        );
        assert_eq!(
            parse_area("共1,186 (未核實)"),
            (Some(1186), Some("(未核實)".into()))
        );
        assert_eq!(parse_area("---"), (None, None));
    }

    #[test]
    fn price() {
        assert_eq!(parse_price("3,980"), Some(3980.0));
        assert_eq!(parse_price("1.5"), Some(1.5));
        assert_eq!(parse_price("自由250萬; 第二100"), Some(250.0));
        assert_eq!(parse_price("---"), None);
    }

    #[test]
    fn property_code() {
        assert_eq!(
            split_property_code("福昌樓1字樓4室 (物業編號: 00018924)"),
            ("福昌樓1字樓4室".into(), Some("00018924".into()))
        );
        assert_eq!(
            split_property_code("華都大廈3字樓A單位。(銀主命) 物業編號 26121604"),
            (
                "華都大廈3字樓A單位。(銀主命)".into(),
                Some("26121604".into())
            )
        );
        assert_eq!(split_property_code("no code"), ("no code".into(), None));
    }

    #[test]
    fn time() {
        assert_eq!(parse_time("下午3:00-5:00").unwrap(), "15:00");
        assert_eq!(
            parse_time("茲定於 16/12/2026 (星期三) 下午3時正").unwrap(),
            "15:00"
        );
        assert_eq!(parse_time("上午10:30").unwrap(), "10:30");
        assert_eq!(parse_time("下午12時").unwrap(), "12:00");
        assert_eq!(parse_time("none"), None);
    }

    #[test]
    fn address_keys() {
        assert_eq!(
            address_key("新界沙田馬鞍山西沙路599號銀湖天峰2座60字樓F單位連露台。"),
            address_key("沙田馬鞍山西沙路599號銀湖天峰2座60樓F單位連露台。 (銀主命)")
        );
        assert_eq!(
            address_key("火炭坳背灣街26 - 28號　地下"),
            "火炭坳背灣街26-28號地下"
        );
        assert_ne!(
            address_key("荃豐中心地下(Level 2) 1號舖。 (銀主命)"),
            address_key("荃豐中心地下(Level 2) 2號舖。 (銀主命)")
        );
    }

    #[test]
    fn dedupe_keeps_order() {
        assert_eq!(
            dedupe(vec!["b".into(), "a".into(), "b".into()]),
            vec!["b", "a"]
        );
    }
}
