use anyhow::{Context, Result};
use regex::Regex;
use scraper::{ElementRef, Html, Selector};

use crate::scrape::{
    Auction, Property, dedupe, lines, non_empty, normalize_contacts, own_text, parse_area,
    parse_price, parse_time, split_property_code, text,
};

pub const INDEX_URL: &str = "https://www.aaproperty.com.hk/aa/bid_list.php";
const BASE: &str = "https://www.aaproperty.com.hk/aa/";

pub fn list_url(bid: &str) -> String {
    format!("{BASE}bid_list.php?bid={bid}")
}

fn sel(s: &str) -> Selector {
    Selector::parse(s).unwrap()
}

/// Options look like `2026/12/17 下午3:00-5:00 | 九龍尖沙咀...`.
pub fn parse_index(html: &str) -> Vec<Auction> {
    let doc = Html::parse_document(html);
    doc.select(&sel("select#biddate option"))
        .filter_map(|o| {
            let id = o.value().attr("value")?.to_string();
            let t = text(o);
            let (when, venue) = t.split_once('|').unwrap_or((&t, ""));
            let date = when.split_whitespace().next()?.replace('/', "-");
            let auction_at = match parse_time(when) {
                Some(time) => format!("{date}T{time}"),
                None => date,
            };
            Some(Auction {
                source_id: id,
                auction_at,
                venue: non_empty(venue.trim().to_string()),
            })
        })
        .collect()
}

pub fn parse_list(html: &str) -> Vec<Result<Property>> {
    let doc = Html::parse_document(html);
    let link = sel("a[href*='item.php?item_no=']");
    doc.select(&sel("tr"))
        .filter_map(|tr| {
            let tds: Vec<ElementRef> = tr
                .children()
                .filter_map(ElementRef::wrap)
                .filter(|e| e.value().name() == "td")
                .collect();
            (tds.len() == 9 && tds[0].select(&link).next().is_some()).then(|| parse_row(&tds))
        })
        .collect()
}

fn parse_row(tds: &[ElementRef]) -> Result<Property> {
    let href = tds[0]
        .select(&sel("a"))
        .next()
        .and_then(|a| a.value().attr("href"))
        .context("冇連結")?;
    let source_id = href.rsplit('=').next().unwrap().to_string();
    let font = tds[2].select(&sel("font")).next().context("冇地址")?;
    let (address_zh, property_code) = split_property_code(&own_text(font));
    anyhow::ensure!(!address_zh.is_empty(), "冇地址");

    let mut p = Property {
        url: format!("{BASE}{href}"),
        source_id,
        lot_no: text(tds[1]).parse().ok(),
        property_code,
        address_zh,
        address_en: font
            .select(&sel("span"))
            .next()
            .map(text)
            .and_then(non_empty),
        usage: non_empty(text(tds[3])),
        status: non_empty(text(tds[4])),
        opening_price: parse_price(&text(tds[6])),
        viewing_time: non_empty(lines(tds[7]).join("\n")),
        contacts: normalize_contacts(&text(tds[8])),
        ..Default::default()
    };

    let mut notes = Vec::new();
    for span in tds[5].select(&sel("span")) {
        let t = text(span);
        let (label, value) = t.split_once("(約)").unwrap_or(("", &t));
        let (area, note) = parse_area(value);
        match label.trim() {
            "建築" => p.gross_area = area,
            "地段" => p.site_area = area,
            "實用" => p.saleable_area = area,
            _ => {}
        }
        notes.extend(note);
    }
    p.area_note = non_empty(notes.join(" "));
    Ok(p)
}

/// All `upload/realestate/{item_no}_*.jpg` on the detail page, in page order.
pub fn parse_photos(html: &str, item_no: &str) -> Vec<String> {
    let re = Regex::new(&format!(
        r"upload/realestate/{}_[\w-]+\.jpg",
        regex::escape(item_no)
    ))
    .unwrap();
    dedupe(
        re.find_iter(html)
            .map(|m| format!("{BASE}{}", m.as_str()))
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn index() {
        let a = parse_index(include_str!("../tests/fixtures/aa_index.html"));
        assert_eq!(a.len(), 3);
        assert_eq!(a[2].source_id, "20260023");
        assert_eq!(a[2].auction_at, "2026-12-17T15:00");
        assert_eq!(
            a[2].venue.as_deref(),
            Some("九龍尖沙咀彌敦道222號恆豐酒店2字樓宴會廳")
        );
    }

    #[test]
    fn list() {
        let rows: Vec<Property> = parse_list(include_str!("../tests/fixtures/aa_index.html"))
            .into_iter()
            .map(Result::unwrap)
            .collect();
        assert_eq!(rows.len(), 43);
        let p = &rows[1];
        assert_eq!(p.source_id, "20261497");
        assert_eq!(
            p.url,
            "https://www.aaproperty.com.hk/aa/item.php?item_no=20261497"
        );
        assert_eq!(p.lot_no, Some(2));
        assert_eq!(p.address_zh, "香港鰂魚涌英皇道1032-1044號福昌樓1字樓5室");
        assert_eq!(p.property_code.as_deref(), Some("00018945"));
        assert_eq!(
            p.address_en.as_deref(),
            Some("Flat 5, 1/F, Fok Cheong Building, Nos. 1032-1044 Kings Road, Quarry Bay, HK")
        );
        assert_eq!(p.usage.as_deref(), Some("住宅"));
        assert_eq!(p.status.as_deref(), Some("交吉"));
        assert_eq!(p.saleable_area, Some(413));
        assert_eq!(p.gross_area, None);
        assert_eq!(p.opening_price, Some(190.0));
        assert_eq!(p.viewing_time.as_deref(), Some("10/12(12-1)\n14/12(12-1)"));
        assert_eq!(
            p.contacts.as_deref(),
            Some("劉先生 (91321651)\n陳先生 (69999469)")
        );

        let gross = rows.iter().find(|p| p.gross_area == Some(632)).unwrap();
        assert_eq!(gross.saleable_area, None);
        assert_eq!(gross.area_note.as_deref(), Some("(未核實)"));
    }

    #[test]
    fn photos() {
        let p = parse_photos(include_str!("../tests/fixtures/aa_item.html"), "20261497");
        assert_eq!(p.len(), 10);
        assert_eq!(
            p[0],
            "https://www.aaproperty.com.hk/aa/upload/realestate/20261497_01.jpg"
        );
        assert!(p.iter().any(|u| u.ends_with("_floorplan.jpg")));
    }
}
