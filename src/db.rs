use std::collections::HashSet;

use anyhow::Result;
use rusqlite::{Connection, params};

use crate::scrape::{Auction, Property, address_key};

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS auction (
  id          INTEGER PRIMARY KEY,
  source      TEXT NOT NULL,
  source_id   TEXT NOT NULL,
  auction_at  TEXT NOT NULL,
  venue       TEXT,
  UNIQUE (source, source_id)
);
CREATE TABLE IF NOT EXISTS property (
  id               INTEGER PRIMARY KEY,
  auction_id       INTEGER NOT NULL REFERENCES auction(id),
  source           TEXT NOT NULL,
  source_id        TEXT NOT NULL,
  lot_no           INTEGER,
  property_code    TEXT,
  address_zh       TEXT NOT NULL,
  address_en       TEXT,
  usage            TEXT,
  status           TEXT,
  gross_area       INTEGER,
  saleable_area    INTEGER,
  site_area        INTEGER,
  area_note        TEXT,
  opening_price    REAL,
  viewing_time     TEXT,
  contacts         TEXT,
  url              TEXT NOT NULL,
  image_urls       TEXT,
  ig_media_id      TEXT,
  posted_at        TEXT,
  updated_at       TEXT NOT NULL,
  address_key      TEXT NOT NULL,
  UNIQUE (source, address_key)
);
";

/// Current HK local time in the same format as `auction_at`.
const NOW_HK: &str = "strftime('%Y-%m-%dT%H:%M:%S', 'now', '+8 hours')";

pub fn open(path: &str) -> Result<Connection> {
    let conn = Connection::open(path)?;
    if conn.prepare("SELECT 1 FROM property LIMIT 0").is_ok()
        && conn
            .prepare("SELECT address_key FROM property LIMIT 0")
            .is_err()
    {
        migrate_address_key(&conn)?;
    }
    conn.execute_batch(SCHEMA)?;
    // Chung Sen used to store blurry `inner_` thumbnails; the full-size file sits one dir up.
    conn.execute(
        "UPDATE property SET image_urls = replace(image_urls, '/inner/inner_', '/')
         WHERE source = 'chungsen' AND posted_at IS NULL AND image_urls LIKE '%/inner/inner_%'",
        [],
    )?;
    Ok(conn)
}

/// Rebuilds a pre-`address_key` table, merging re-listed duplicates; posted rows, then newest auction, win.
fn migrate_address_key(conn: &Connection) -> Result<()> {
    conn.execute_batch("BEGIN; ALTER TABLE property RENAME TO property_old;")?;
    conn.execute_batch(SCHEMA)?;
    let rows: Vec<(i64, String)> = conn
        .prepare(
            "SELECT p.id, p.address_zh FROM property_old p JOIN auction a ON a.id = p.auction_id
             ORDER BY p.posted_at IS NULL, a.auction_at DESC",
        )?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    for (id, addr) in rows {
        conn.execute(
            "INSERT OR IGNORE INTO property SELECT *, ?2 FROM property_old WHERE id = ?1",
            params![id, address_key(&addr)],
        )?;
    }
    conn.execute_batch("DROP TABLE property_old; COMMIT;")?;
    Ok(())
}

pub fn upsert_auction(conn: &Connection, source: &str, a: &Auction) -> Result<i64> {
    Ok(conn.query_row(
        "INSERT INTO auction (source, source_id, auction_at, venue) VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT (source, source_id) DO UPDATE SET auction_at = excluded.auction_at, venue = excluded.venue
         RETURNING id",
        params![source, a.source_id, a.auction_at, a.venue],
        |r| r.get(0),
    )?)
}

/// Keyed by address so a re-listed unit updates its old row (new source_id / auction).
/// Overwrites scraped fields; keeps old photos when none were fetched, never touches posting state.
pub fn upsert_property(
    conn: &Connection,
    auction_id: i64,
    source: &str,
    p: &Property,
) -> Result<()> {
    let images = p
        .image_urls
        .as_ref()
        .map(|v| serde_json::to_string(v).unwrap());
    conn.execute(
        &format!(
            "INSERT INTO property (auction_id, source, source_id, lot_no, property_code, address_zh, address_en, usage, status,
               gross_area, saleable_area, site_area, area_note, opening_price, viewing_time, contacts, url, image_urls, updated_at, address_key)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, {NOW_HK}, ?19)
             ON CONFLICT (source, address_key) DO UPDATE SET
               auction_id = excluded.auction_id, source_id = excluded.source_id, lot_no = excluded.lot_no, property_code = excluded.property_code,
               address_zh = excluded.address_zh, address_en = excluded.address_en, usage = excluded.usage, status = excluded.status,
               gross_area = excluded.gross_area, saleable_area = excluded.saleable_area, site_area = excluded.site_area,
               area_note = excluded.area_note, opening_price = excluded.opening_price, viewing_time = excluded.viewing_time,
               contacts = excluded.contacts, url = excluded.url,
               image_urls = COALESCE(excluded.image_urls, property.image_urls), updated_at = excluded.updated_at"
        ),
        params![
            auction_id, source, p.source_id, p.lot_no, p.property_code, p.address_zh, p.address_en, p.usage, p.status,
            p.gross_area, p.saleable_area, p.site_area, p.area_note, p.opening_price, p.viewing_time, p.contacts, p.url, images, address_key(&p.address_zh)
        ],
    )?;
    Ok(())
}

pub fn keys_with_photos(conn: &Connection, source: &str) -> Result<HashSet<String>> {
    let mut stmt = conn.prepare("SELECT address_key FROM property WHERE source = ?1 AND image_urls IS NOT NULL AND image_urls != '[]'")?;
    let ids = stmt
        .query_map([source], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    Ok(ids)
}

pub struct Post {
    pub id: i64,
    pub address_zh: String,
    pub usage: Option<String>,
    pub saleable_area: Option<i64>,
    pub gross_area: Option<i64>,
    pub opening_price: Option<f64>,
    pub contacts: Option<String>,
    pub image_urls: Vec<String>,
}

/// Unposted properties with photos and a future auction, oldest auction first.
pub fn pending_posts(conn: &Connection) -> Result<Vec<Post>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT p.id, p.address_zh, p.usage, p.saleable_area, p.gross_area, p.opening_price, p.contacts, p.image_urls
         FROM property p JOIN auction a ON a.id = p.auction_id
         WHERE p.posted_at IS NULL AND p.image_urls IS NOT NULL AND p.image_urls != '[]' AND a.auction_at > {NOW_HK}
         ORDER BY a.auction_at, p.source, p.lot_no"
    ))?;
    let posts = stmt
        .query_map([], |r| {
            Ok(Post {
                id: r.get(0)?,
                address_zh: r.get(1)?,
                usage: r.get(2)?,
                saleable_area: r.get(3)?,
                gross_area: r.get(4)?,
                opening_price: r.get(5)?,
                contacts: r.get(6)?,
                image_urls: serde_json::from_str(&r.get::<_, String>(7)?).unwrap_or_default(),
            })
        })?
        .collect::<rusqlite::Result<_>>()?;
    Ok(posts)
}

pub fn mark_posted(conn: &Connection, id: i64, media_id: &str) -> Result<()> {
    conn.execute(
        &format!("UPDATE property SET ig_media_id = ?1, posted_at = {NOW_HK} WHERE id = ?2"),
        params![media_id, id],
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn prop(id: &str, images: Option<Vec<&str>>) -> Property {
        Property {
            source_id: id.into(),
            address_zh: id.into(),
            url: "u".into(),
            opening_price: Some(100.0),
            image_urls: images.map(|v| v.into_iter().map(String::from).collect()),
            ..Default::default()
        }
    }

    fn auction(id: &str, at: &str) -> Auction {
        Auction {
            source_id: id.into(),
            auction_at: at.into(),
            venue: None,
        }
    }

    #[test]
    fn upsert_keeps_photos_and_post_state() {
        let conn = open(":memory:").unwrap();
        let aid = upsert_auction(&conn, "aa", &auction("1", "2999-01-01T15:00")).unwrap();
        assert_eq!(
            upsert_auction(&conn, "aa", &auction("1", "2999-01-02")).unwrap(),
            aid
        );

        upsert_property(&conn, aid, "aa", &prop("p1", Some(vec!["a.jpg"]))).unwrap();
        mark_posted(&conn, 1, "m1").unwrap();
        let mut p = prop("p1", None);
        p.opening_price = Some(90.0);
        upsert_property(&conn, aid, "aa", &p).unwrap();

        let (price, images, media): (f64, String, String) = conn
            .query_row(
                "SELECT opening_price, image_urls, ig_media_id FROM property",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!(
            (price, images.as_str(), media.as_str()),
            (90.0, r#"["a.jpg"]"#, "m1")
        );
        assert_eq!(
            conn.query_row("SELECT auction_at FROM auction", [], |r| r
                .get::<_, String>(0))
                .unwrap(),
            "2999-01-02"
        );
    }

    #[test]
    fn relisted_unit_updates_old_row() {
        let conn = open(":memory:").unwrap();
        let old = upsert_auction(&conn, "chungsen", &auction("1", "2999-01-01")).unwrap();
        let new = upsert_auction(&conn, "chungsen", &auction("2", "2999-02-01")).unwrap();
        let mut p = prop("12410", Some(vec!["a.jpg"]));
        p.address_zh = "沙田銀湖天峰2座60樓F單位。".into();
        upsert_property(&conn, old, "chungsen", &p).unwrap();
        mark_posted(&conn, 1, "m1").unwrap();
        let mut p = prop("12299", None);
        p.address_zh = "新界沙田銀湖天峰2座60字樓F單位。(銀主命)".into();
        upsert_property(&conn, new, "chungsen", &p).unwrap();

        let row: (i64, String, i64, String, String) = conn
            .query_row(
                "SELECT count(*), source_id, auction_id, image_urls, ig_media_id FROM property",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            )
            .unwrap();
        assert_eq!(
            row,
            (1, "12299".into(), new, r#"["a.jpg"]"#.into(), "m1".into())
        );
        assert!(pending_posts(&conn).unwrap().is_empty());
    }

    #[test]
    fn migrates_old_schema_merging_duplicates() {
        let path = std::env::temp_dir().join(format!("pa-migrate-{}.db", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let old_schema = SCHEMA
            .replace("  address_key      TEXT NOT NULL,\n", "")
            .replace("UNIQUE (source, address_key)", "UNIQUE (source, source_id)");
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(&old_schema).unwrap();
            conn.execute_batch(
                "INSERT INTO auction VALUES (1, 'aa', 'b1', '2999-01-01', NULL), (2, 'aa', 'b2', '2999-02-01', NULL);
                 INSERT INTO property (id, auction_id, source, source_id, address_zh, url, updated_at, posted_at) VALUES
                   (1, 1, 'aa', 'x1', '沙田A座1樓', 'u', 't', 'p'),
                   (2, 2, 'aa', 'x2', '新界沙田A座1字樓', 'u', 't', NULL),
                   (3, 2, 'aa', 'y', '屯門B座', 'u', 't', NULL);",
            )
            .unwrap();
        }
        let conn = open(path.to_str().unwrap()).unwrap();
        let rows: Vec<(String, Option<String>)> = conn
            .prepare("SELECT source_id, posted_at FROM property ORDER BY id")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(
            rows,
            vec![("x1".into(), Some("p".into())), ("y".into(), None)]
        );
        drop(conn);
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn open_upgrades_chungsen_thumbnails() {
        let path = std::env::temp_dir().join(format!("pa-inner-{}.db", std::process::id()));
        let conn = open(path.to_str().unwrap()).unwrap();
        let a = upsert_auction(&conn, "chungsen", &auction("1", "2999-01-01")).unwrap();
        let inner = "https://x/attachment/2026-10/inner/inner_a.jpeg";
        upsert_property(&conn, a, "chungsen", &prop("new", Some(vec![inner]))).unwrap();
        upsert_property(&conn, a, "chungsen", &prop("done", Some(vec![inner]))).unwrap();
        conn.execute(
            "UPDATE property SET posted_at = 'x' WHERE address_key = 'done'",
            [],
        )
        .unwrap();
        drop(conn);

        let conn = open(path.to_str().unwrap()).unwrap();
        let urls: Vec<String> = conn
            .prepare("SELECT image_urls FROM property ORDER BY address_key DESC")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(
            urls,
            vec![
                r#"["https://x/attachment/2026-10/a.jpeg"]"#,
                r#"["https://x/attachment/2026-10/inner/inner_a.jpeg"]"#
            ]
        );
        drop(conn);
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn photos_and_pending() {
        let conn = open(":memory:").unwrap();
        let future = upsert_auction(&conn, "aa", &auction("1", "2999-01-01")).unwrap();
        let sooner = upsert_auction(&conn, "aa", &auction("0", "2998-01-01")).unwrap();
        let past = upsert_auction(&conn, "aa", &auction("2", "2000-01-01")).unwrap();
        upsert_property(
            &conn,
            future,
            "aa",
            &prop("with", Some(vec!["a.jpg", "b.jpg"])),
        )
        .unwrap();
        upsert_property(&conn, future, "aa", &prop("empty", Some(vec![]))).unwrap();
        upsert_property(&conn, future, "aa", &prop("none", None)).unwrap();
        upsert_property(&conn, past, "aa", &prop("old", Some(vec!["a.jpg"]))).unwrap();
        upsert_property(&conn, sooner, "aa", &prop("first", Some(vec!["c.jpg"]))).unwrap();

        let ids = keys_with_photos(&conn, "aa").unwrap();
        assert_eq!(
            ids,
            HashSet::from(["with".to_string(), "old".to_string(), "first".to_string()])
        );
        assert!(keys_with_photos(&conn, "chungsen").unwrap().is_empty());

        let posts = pending_posts(&conn).unwrap();
        assert_eq!(posts.len(), 2);
        assert_eq!(posts[0].image_urls, vec!["c.jpg"]);
        assert_eq!(posts[1].image_urls, vec!["a.jpg", "b.jpg"]);

        mark_posted(&conn, posts[0].id, "m").unwrap();
        assert_eq!(pending_posts(&conn).unwrap().len(), 1);
    }
}
