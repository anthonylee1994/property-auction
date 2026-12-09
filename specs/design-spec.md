# Property Auction Scraper — Design Spec

Rust CLI that scrapes upcoming property auctions from AA Property (環亞物業拍賣網頁) and Chung Sen (忠誠地產網頁), stores them in SQLite, and publishes new listings to Instagram.

## Flow

```
scrape (per site) -> upsert SQLite -> publish unposted listings -> mark posted
```

CLI: `property-auction [scrape|publish]`; no argument runs both. Meant to run from cron.

## Sources

Both sites are server-rendered UTF-8 HTML; no JS rendering or login needed.

Chung Sen's server only accepts TLS 1.2 with static RSA key exchange (no ECDHE). rustls will never support that, so HTTP uses native-tls (OpenSSL on Linux). It also offers DHE with a 1024-bit key, which OpenSSL rejects (`dh key too small`), so the runtime image sets `OPENSSL_CONF` to `CipherString = DEFAULT@SECLEVEL=1`. Dropping DHE via config doesn't work: native-tls overrides the cipher list but keeps the security level.

|                   | AA Property                                                                                              | Chung Sen                                                                                 |
| ----------------- | -------------------------------------------------------------------------------------------------------- | ----------------------------------------------------------------------------------------- |
| Index page        | `https://www.aaproperty.com.hk/aa/bid_list.php`                                                          | `https://www.chungsen.com.hk/tc/auction.php`                                              |
| Auction date list | `<select id="biddate">` options; value = auction id (e.g. `20260023`), text = `YYYY/MM/DD time \| venue` | `<select>` options under "請選擇日期"; value = auction id (e.g. `897`), text = `D-M-YYYY` |
| Per-date page     | `bid_list.php?bid={id}`                                                                                  | `auction.php?cid={id}`                                                                    |
| Listing id        | `item.php?item_no={id}`                                                                                  | `auction_details.php?id={id}`                                                             |
| Photos            | detail page: `upload/realestate/{item_no}_*.jpg` (incl. floor plan)                                      | detail page: full-size `../attachment/YYYY-MM/*.jpeg` linked from gallery thumbnails (floor plan excluded)                   |
| Venue / time      | in option text                                                                                           | in the `auction_sub_title` block above each table                                         |

Scrape steps per site:

1. Fetch the index page, read all date options.
2. Fetch every per-date page concurrently, parse the listing table rows.
3. Fetch each new listing's detail page for its photo URLs (skipped for listings already in the DB with photos), 8 at a time.

A site that fails is logged and skipped; the other site still runs.

Decision: Chung Sen's index already shows every date on one page, but we still fetch per `cid` so each row maps to an auction date without parsing the free-text header (where the date is split across `<strong>` tags). Costs ~5 extra requests per run.

## Database (SQLite)

One shared schema for both sites. Site-specific fields that don't map cleanly stay as raw text.

```sql
CREATE TABLE auction (
  id          INTEGER PRIMARY KEY,
  source      TEXT NOT NULL,          -- 'aa' | 'chungsen'
  source_id   TEXT NOT NULL,          -- AA bid / Chung Sen cid
  auction_at  TEXT NOT NULL,          -- ISO 8601 local HK time; date only if time unknown
  venue       TEXT,
  UNIQUE (source, source_id)
);

CREATE TABLE property (
  id               INTEGER PRIMARY KEY,
  auction_id       INTEGER NOT NULL REFERENCES auction(id),
  source           TEXT NOT NULL,
  source_id        TEXT NOT NULL,     -- AA item_no / Chung Sen details id
  lot_no           INTEGER,           -- 編號 in the auction
  property_code    TEXT,              -- 物業編號
  address_zh       TEXT NOT NULL,
  address_en       TEXT,              -- AA only
  usage            TEXT,              -- 住宅 / 商舖 / 非住宅 ...
  status           TEXT,              -- AA only: 交吉 / 連租約 ...
  gross_area       INTEGER,           -- sq ft
  saleable_area    INTEGER,           -- sq ft
  site_area        INTEGER,           -- sq ft, AA 地段 only
  area_note        TEXT,              -- e.g. 未核實
  opening_price    REAL,              -- in 萬 HKD, as shown on site
  viewing_time     TEXT,              -- raw text
  contacts         TEXT,              -- one per line, "陳先生 (69999469)"
  url              TEXT NOT NULL,
  image_urls       TEXT,              -- JSON array, site order
  ig_media_id      TEXT,              -- set once published
  posted_at        TEXT,
  updated_at       TEXT NOT NULL,
  address_key      TEXT NOT NULL,     -- normalized address, see below
  UNIQUE (source, address_key)
);
```

Decisions:

- Property dedupe key is `(source, address_key)`, not the site id: both sites give a re-listed unit a new id in each later auction and often reword the address (`新界` prefix, `字樓` vs `樓`, spacing, trailing notes after `。`). `address_key` normalizes those away. Re-scrapes upsert and overwrite scraped fields (incl. `source_id` / `auction_id`, so the row follows the newest listing) but never touch `ig_media_id` / `posted_at`, so a re-listed unit is not posted again.
- Auctions are processed oldest first so the newest listing's data wins when a unit appears in several auctions.
- Trade-off: address variants beyond the normalized ones still create a duplicate row; an edit to the address itself creates a new row.
- DBs from before `address_key` are migrated on open: table rebuilt, duplicates merged (posted row, then newest auction, kept).
- Contacts and viewing time are stored display-ready text: they are only shown, never queried. Contacts are normalized at scrape time to `name (digits)` per line.
- Areas shown as `---` or empty become `NULL`. Area = first number in the cell; the rest of the text (`+平台120`, `(未核實)`) goes to `area_note`.
- `opening_price` = first number in the cell (`自由250萬; 第二100` -> 250); non-numeric (`延期拍賣`) -> `NULL`.
- Past auctions are kept (history); nothing is deleted.

## Instagram publishing

Uses the Instagram Graph API content publishing flow with `INSTAGRAM_ID` and `INSTAGRAM_TOKEN` from `.env`:

- 1 photo: `POST /{INSTAGRAM_ID}/media` with `image_url` + `caption` -> container id
- 2+ photos (carousel): one `POST /{INSTAGRAM_ID}/media` per photo with `is_carousel_item=true`, then `POST /{INSTAGRAM_ID}/media` with `media_type=CAROUSEL`, `children` and `caption`
- Then `POST /{INSTAGRAM_ID}/media_publish` with `creation_id` -> media id, saved to `ig_media_id`
- Host picked by token: `EAA...` (Facebook login) -> `graph.facebook.com`, otherwise `graph.instagram.com`. Before publishing, polls the container's `status_code` every 3s (max 60s) until `FINISHED`; `ERROR`/`EXPIRED` skips the property.

Rules:

- One post per property with `posted_at IS NULL`, at least one photo, and an auction date in the future, oldest auction first.
- Post photos = the property's photos in site order, max 10 (Instagram carousel limit).
- Photo URLs are the site's own (Instagram fetches them); no image hosting on our side. Exception: Chung Sen photos go through WordPress's free Photon CDN `i0.wp.com` (resized to 1440px wide, fetches the origin over HTTP; `wsrv.nl` was rejected by Instagram with subcode 2207052), since Instagram's fetcher times out on Chung Sen's legacy TLS / slow overseas link (subcode 2207003). We GET each proxied URL first to warm its cache. Trade-off: depends on a third-party proxy staying up.
- Caption format (lines with no data are omitted):

```
🏠 物業地址: {address_zh}
📝 用途：{usage}
📏 實用面積：{saleable_area} 呎
💰 開價：{opening_price} 萬
👨‍💼 聯絡人：
{contacts}
```

- `address_zh` drops the trailing `物業編號` text; other notes (e.g. `(銀主命)`) are kept.
- If `saleable_area` is missing, show `📏 建築面積：{gross_area} 呎` instead.
- `opening_price` prints without a trailing `.0` (`3980`, `1.5`).
- Mark posted right after each successful publish, so a failure mid-run doesn't double post on retry.
- Stop the run when Instagram returns a rate-limit error (HTTP 429, error code 4/17/32/613, or subcode 2207042); the rest go out next run. Other errors skip that property; it is retried next run.

Trade-off: Instagram caps API posts per 24h (around 50–100 depending on account), while the two sites list roughly 100+ properties a week. A carousel counts as one post, but a backlog can still build up and posting may lag behind scraping.

## Stack

- `tokio` (current-thread) + `reqwest` (native-tls) + `futures` — concurrent fetching
- `scraper` + `regex` — HTML parsing
- `rusqlite` (bundled) — SQLite
- `dotenvy`, `anyhow`, `serde_json`
- `log` + `env_logger` — logging

DB file path: `DATABASE_PATH` env, default `data/auction.db` (parent dir created if missing).

## Deployment (Dokku)

- Built from a multi-stage `Dockerfile` (release build, slim Debian runtime with `libssl3` + `ca-certificates` for native-tls).
- No web process: `dokku ps:scale <app> web=0`. The job runs via Dokku cron in `app.json`, hourly, no argument (scrape + publish). Each run is a one-off container.
- SQLite lives on a persistent mount: `dokku storage:mount <app> /var/lib/dokku/data/storage/<app>:/data`, `DATABASE_PATH=/data/auction.db`. Without it the DB is lost on every run and everything gets re-posted.
- Secrets via `dokku config:set` (`INSTAGRAM_ID`, `INSTAGRAM_TOKEN`, `DATABASE_PATH`). `.env` is local-dev only; a missing `.env` is not an error.
- Logs go to stderr; view with `dokku logs <app>` / `dokku cron:list <app>`.

## Logging

- All log messages are in Cantonese (written colloquial, Traditional Chinese). Identifiers stay as-is (URLs, ids, SQL/HTTP errors).
- `env_logger` to stderr, with timestamp + level. Level via `RUST_LOG`, default `info`.
- `info`: one line per step with counts; `warn`: a skipped row/page or Instagram rate limit; `error`: run aborted.
- A page or row that fails to parse is logged and skipped; it doesn't fail the whole run.

Examples:

```
[INFO] 開始爬「環亞物業拍賣網頁」，搵到 3 個拍賣日
[INFO] 環亞物業拍賣網頁 2026-12-17：攞到 59 個盤（攞相 12 個）
[WARN] 忠誠地產網頁 cid=900 第 3 行解析唔到，跳過：<reason>
[INFO] Post 咗 IG：北角馬寶道33號寶馬花園1座9字樓A單位（media id 1789...）
[WARN] IG Post 爆咗上限，今次停手，仲有 23 個盤等下次再 Post
[ERROR] 連接唔到數據庫 data/auction.db：<reason>
```

## Testing

- Parsers are unit-tested against saved HTML fixtures from each site (`tests/fixtures/`), so tests run offline.
- DB upsert tested against an in-memory SQLite.
- Instagram client not tested against the live API; caption building is unit-tested.
