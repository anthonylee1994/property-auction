use std::sync::LazyLock;

use anyhow::{Context, Result};
use regex::Regex;
use scraper::{ElementRef, Html, Selector};

use crate::scrape::{
    Auction, Property, dedupe, lines, non_empty, normalize_contacts, parse_area, parse_price,
    parse_time, split_property_code, text,
};

pub const INDEX_URL: &str = "https://www.chungsen.com.hk/tc/auction.php";
const BASE: &str = "https://www.chungsen.com.hk/tc/";

pub fn list_url(cid: &str) -> String {
    format!("{BASE}auction.php?cid={cid}")
}

fn sel(s: &str) -> Selector {
    Selector::parse(s).unwrap()
}

/// Options look like `16-12-2026`; time and venue are filled in by `parse_list`.
pub fn parse_index(html: &str) -> Vec<Auction> {
    static RE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^(\d{1,2})-(\d{1,2})-(\d{4})$").unwrap());
    let doc = Html::parse_document(html);
    doc.select(&sel("select option"))
        .filter_map(|o| {
            let id = o
                .value()
                .attr("value")
                .filter(|v| !v.is_empty())?
                .to_string();
            let t = text(o);
            let c = RE.captures(&t)?;
            Some(Auction {
                source_id: id,
                auction_at: format!("{}-{:0>2}-{:0>2}", &c[3], &c[2], &c[1]),
                venue: None,
            })
        })
        .collect()
}

pub fn parse_list(html: &str, auction: &mut Auction) -> Vec<Result<Property>> {
    let doc = Html::parse_document(html);
    if let Some(header) = doc.select(&sel(".auction_sub_title")).next() {
        let ps: Vec<String> = header
            .select(&sel("p"))
            .map(|p| lines(p).concat())
            .collect();
        if let Some(i) = ps.iter().position(|p| p.contains("茲定於")) {
            if let Some(time) = parse_time(&ps[i])
                && auction.auction_at.len() == 10
            {
                auction.auction_at = format!("{}T{time}", auction.auction_at);
            }
            auction.venue = ps.get(i + 1).cloned().and_then(non_empty);
        }
    }
    doc.select(&sel("table.tb_auction tr"))
        .filter_map(|tr| {
            let tds: Vec<ElementRef> = tr
                .children()
                .filter_map(ElementRef::wrap)
                .filter(|e| e.value().name() == "td")
                .collect();
            (tds.len() == 8).then(|| parse_row(&tds))
        })
        .collect()
}

fn parse_row(tds: &[ElementRef]) -> Result<Property> {
    let a = tds[1].select(&sel("a")).next().context("冇連結")?;
    let href = a.value().attr("href").context("冇連結")?;
    let source_id = href
        .split("id=")
        .nth(1)
        .and_then(|s| s.split('&').next())
        .filter(|s| !s.is_empty())
        .context("冇 id")?
        .to_string();
    let (address_zh, property_code) = split_property_code(&lines(a).join(" "));
    anyhow::ensure!(!address_zh.is_empty(), "冇地址");

    let (gross_area, gross_note) = parse_area(&text(tds[3]));
    let (saleable_area, saleable_note) = parse_area(&text(tds[4]));
    let notes: Vec<String> = gross_note.into_iter().chain(saleable_note).collect();
    Ok(Property {
        url: format!("{BASE}auction_details.php?id={source_id}"),
        source_id,
        lot_no: text(tds[0]).parse().ok(),
        property_code,
        address_zh,
        usage: non_empty(text(tds[2])),
        gross_area,
        saleable_area,
        area_note: non_empty(notes.join(" ")),
        opening_price: parse_price(&text(tds[5])),
        viewing_time: non_empty(lines(tds[6]).join("\n")),
        contacts: normalize_contacts(&text(tds[7])),
        ..Default::default()
    })
}

/// Full-size photos linked from the gallery thumbnails (`<a href="../attachment/YYYY-MM/x.jpeg">`), in page order; floor plan lives under `attachment/floor_plan/` so it's excluded.
pub fn parse_photos(html: &str) -> Vec<String> {
    static RE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#"href=['"]\.\./(attachment/\d{4}-\d{2}/[^/"'\s]+\.jpe?g)['"]"#).unwrap()
    });
    dedupe(
        RE.captures_iter(html)
            .map(|c| format!("https://www.chungsen.com.hk/{}", &c[1]))
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn index() {
        let a = parse_index(include_str!("../tests/fixtures/cs_index.html"));
        assert_eq!(a.len(), 5);
        assert_eq!(a[0].source_id, "897");
        assert_eq!(a[0].auction_at, "2026-12-02");
    }

    #[test]
    fn list() {
        let mut auction = Auction {
            source_id: "903".into(),
            auction_at: "2026-12-16".into(),
            venue: None,
        };
        let rows: Vec<Property> =
            parse_list(include_str!("../tests/fixtures/cs_list.html"), &mut auction)
                .into_iter()
                .map(Result::unwrap)
                .collect();
        assert_eq!(auction.auction_at, "2026-12-16T15:00");
        assert_eq!(
            auction.venue.as_deref(),
            Some("香港中環德輔道中84-86號章記大廈３樓Ａ室")
        );
        assert!(!rows.is_empty());

        let p = &rows[0];
        assert_eq!(p.source_id, "11600");
        assert_eq!(
            p.url,
            "https://www.chungsen.com.hk/tc/auction_details.php?id=11600"
        );
        assert_eq!(p.lot_no, Some(1));
        assert_eq!(
            p.address_zh,
            "香港北角電氣道96號3字樓連露台。 (唐四樓) (租期 1/3/2026 至28/2/2028 租金$45000)"
        );
        assert_eq!(p.property_code.as_deref(), Some("26121601"));
        assert_eq!(p.gross_area, None);
        assert_eq!(p.saleable_area, Some(1130));
        assert_eq!(p.opening_price, Some(680.0));
        assert_eq!(p.viewing_time.as_deref(), Some("連約"));
        assert_eq!(p.contacts.as_deref(), Some("鄭先生 (98331884)"));

        assert_eq!(
            rows[1].contacts.as_deref(),
            Some("吳先生 (90920099)\n鄭先生 (98331884)")
        );
        assert_eq!(rows[2].gross_area, Some(125));
        assert_eq!(rows[2].area_note.as_deref(), Some("(未核實)"));
        assert_eq!(
            rows[3].address_zh,
            "銅鑼灣高士威道2號華都大廈3字樓A單位。(銀主命)"
        );
    }

    #[test]
    fn split_header() {
        let html = r#"<div class="auction_sub_title"><p><strong>茲定於 2/1</strong><strong>2/2026 (</strong><strong>下午3</strong><strong>時正</strong></p><p><strong>香港中環德輔道中84-86</strong><strong>號章記大廈</strong></p></div>"#;
        let mut auction = Auction {
            source_id: "897".into(),
            auction_at: "2026-12-02".into(),
            venue: None,
        };
        parse_list(html, &mut auction);
        assert_eq!(auction.auction_at, "2026-12-02T15:00");
        assert_eq!(
            auction.venue.as_deref(),
            Some("香港中環德輔道中84-86號章記大廈")
        );
    }

    #[test]
    fn photos() {
        let p = parse_photos(include_str!("../tests/fixtures/cs_item.html"));
        assert_eq!(p.len(), 9);
        assert_eq!(
            p[0],
            "https://www.chungsen.com.hk/attachment/2026-10/17930652412ip7H.jpeg"
        );
    }
}
