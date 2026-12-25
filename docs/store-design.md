# In-app store: design proposal

**Status: rejected by the owner (2026-12-25). No in-app store is planned; kept as research.**

Research and design only, 2026-12-25. The accepted shape is "mixed": catalog and product pages are drawn by
decanter from store APIs; purchase and login happen in the system browser (no webview).

No store API was called for this document and no account, credential or library file was read. Every external
claim cites a public page. **[page]** means the page was read, **[excerpt]** that only a search excerpt or summary
of it was seen (weaker), and **Unverified** that nothing settled it. No endpoint below has been tried by decanter,
except where the code already calls it.

## 1. Summary

| Store | Public catalog and price | Official | Proposal |
|---|---|---|---|
| GOG | Yes, no session | No | First store |
| Epic | Partly; the search endpoint sits behind bot protection | No | Later, behind a spike |
| Amazon Games | None found; the launcher is not a shop | No | No store; no catalog |

None of the three offers third parties a documented public store API. An affiliate feed (GOG) and an aggregator
(IsThereAnyDeal) are the only sanctioned-looking sources of price data found.

## 2. Endpoints

### 2.1 GOG

| Use | Endpoint | Session | Source |
|---|---|---|---|
| Browse, filter, search | `GET catalog.gog.com/v1/catalog` (`countryCode`, `locale`, `currencyCode`, `order`, `limit`, `productType`, `tags`) | No | Already used for mods (`crates/gog/src/api/client/catalog.rs`); URL listed by [GOG DB](https://www.gogdb.org/moreinfo) [page]. Returns prices and ratings per [a third-party wrapper](https://glama.ai/mcp/servers/Crawlora-org/crawlora-mcp/tools/gog_catalog) [excerpt]. Text-search parameter name: **Unverified** |
| Product details | `GET api.gog.com/products/{id}?expand=...`, batch `?ids=` (up to 50) | No | [gogapidocs](https://gogapidocs.readthedocs.io/en/latest/galaxy.html) [page]; already used (`galaxy_products.rs`) |
| Product details, newer | `GET api.gog.com/v2/games/{id}` | No | [GOG DB](https://www.gogdb.org/moreinfo) [page] |
| Price of one product | `GET api.gog.com/products/{id}/prices?countryCode=XX` | No | [gog-regional-price-extension](https://github.com/david1091/gog-regional-price-extension) [excerpt]; response shape **Unverified** |
| Cover, genres, companies | GamesDB | No | Already used (`gamesdb.rs`) |
| Older search | `GET embed.gog.com/games/ajax/filtered` | No (assumed) | [gogapidocs](https://gogapidocs.readthedocs.io/en/latest/listing.html) [page]; not needed |
| Price and link feed | Affiliate feed through Admitad, after applying | Affiliate account | [Admitad offer page](https://www.admitad.com/store/offers/gog-cps-ww/) [page] |

- **Status:** unofficial. [GOG's developer docs](https://docs.gog.com/) [page] do not describe a store API.
- **Terms:** the User Agreement forbids robots, scripts, "extraction tools or other software that interact with or
  affect GOG services or GOG content in any way" and unauthorized third-party programs (11.1(e)), as copied in
  [an October 2020 version](https://pastebin.com/9zmuN0tv) [page]. The current text on gog.com answered 403, so it
  is **Unverified**. Read literally this already covers decanter's GOG client; a store adds browsing traffic.
  [robots.txt](https://www.gog.com/robots.txt) [page] does not disallow catalog paths on `www.gog.com` (it says
  nothing about the API hosts).
- **Rate limits:** none published. Third parties report about 200 requests per hour and IP on the price and
  product endpoints ([extension](https://github.com/david1091/gog-regional-price-extension),
  [tutorial](https://scraperly.com/scrape/gog)) [excerpt], **Unverified**. So lists must take prices from the
  catalog page, never one price call per card.
- **Reuse of images and descriptions:** no permission or prohibition found. **Unverified**.

### 2.2 Epic

| Use | Endpoint | Session | Source |
|---|---|---|---|
| Current and coming free games, with price and images | `GET store-site-backend-static.ak.epicgames.com/freeGamesPromotions?locale&country&allowCountries` | No | [epicstore_api source](https://epicstore-api.readthedocs.io/en/latest/_modules/epicstore_api/api.html) [page] |
| Product page content | `GET store-content.ak.epicgames.com/api/{locale}/content/products/{slug}` (`bundles/{slug}`) | No | same [page] |
| Slug map | `GET store-content.ak.epicgames.com/api/content/productmapping` | No | same [page] |
| Search and price | GraphQL `Catalog.searchStore` at `store.epicgames.com/graphql` (`keywords`, `country`, `locale`, `price.totalPrice`) | No | [epicstore_api](https://epicstore-api.readthedocs.io/en/latest/_modules/epicstore_api/api.html) [page], [query shape](https://gist.github.com/woctezuma/8ca464a276b15d7dfad475fd6b6cbee9) [page] |

- **Status:** unofficial. No official third-party catalog API was found (the Epic developer page fetched came
  back empty, so **Unverified**).
- **Bot protection:** one project reports Cloudflare answering 403 on the GraphQL endpoint
  ([free-game-scraping](https://github.com/MarkSievierin/free-game-scraping)) [excerpt], and `epicstore_api` uses
  `cloudscraper` by default [page]. decanter must not work around a challenge; a 403 there means "search is not
  available".
- **Terms:** the Store has its own terms, separate from the
  [general Terms of Service](https://legal.epicgames.com/epicgames/tos) [excerpt]. They could not be read (403 or
  login redirect), nor could `store.epicgames.com/robots.txt`. **Unverified**, so no claim either way.
- **Rate limits:** none published or found. **Unverified**.
- `crates/epic` speaks the launcher protocol with an account session (`launcher.store.epicgames.com` for
  achievements, `catalog-public-service-*` for metadata of owned items). The store must not use that session or
  those hosts: browsing needs no account and should not tie traffic to one.

### 2.3 Amazon Games

- No catalog, search or price endpoint for Amazon Games was found. The hosts
  [nile](https://github.com/imLinguin/nile/blob/main/nile/constants.py) [page] uses are sign-in, entitlements and
  distribution, plus a `gaming.amazon.com/graphql` endpoint whose store use is **Unverified**. decanter's
  `crates/amazon` lists only what the account owns.
- Amazon Luna (the former Prime Gaming) stopped selling individual games on 2026-04-10
  ([Thurrott](https://www.thurrott.com/games/334753/amazon-luna-is-discontinuing-game-purchases-and-third-party-game-stores-integrations))
  [excerpt]; Prime claims for PC continue ([GameRant](https://gamerant.com/amazon-luna-cant-buy-games/)) [excerpt].
- amazon.com still lists
  [digital PC game downloads](https://www.amazon.com/Digital-Game-Downloads-New-Video-Games/s?rh=n%3A979455011%2Cp_n_condition-type%3A6461716011)
  [excerpt], largely codes for other launchers.
- The official product API (PA-API 5) was retired in May 2026; its successor needs an Associates account with
  recent qualifying sales ([summary](https://getsquirrel.co/blog/post/7),
  [another](https://blog.freshstore.com/amazon-creators-api-pa-api-retirement/)) [excerpt]. Not suited to a
  distributed desktop app, which cannot hide a client secret.
- **Terms:** the Conditions of Use exclude "any use of data mining, robots, or similar data gathering and
  extraction tools" ([Conditions of Use](https://www.amazon.com/gp/help/customer/display.html?nodeId=GLSBYFE9MGKKQXXM))
  [excerpt; the page answered 503]. Scraping is ruled out.

### 2.4 Aggregator: IsThereAnyDeal

Official, documented API with a key and a default limit of 1000 requests per 5 minutes
([OpenAPI](https://github.com/IsThereAnyDeal/API/blob/master/dist/openapi.json),
[changelog](https://github.com/IsThereAnyDeal/API/blob/master/CHANGELOG.md)) [excerpt]. Its
[terms](https://github.com/IsThereAnyDeal/API/blob/master/TERMS_OF_SERVICE.md) [page] require data and URLs
unaltered (affiliate tags included), forbid apps that could compete with ITAD, and allow access to be cut without
notice. Whether it returns Amazon Games prices is **Unverified**. An embedded key in an open-source app is shared
by every user. Not proposed for the first phases.

## 3. Opening the purchase page

Hand an `https` URL to `crate::desktop::open` (it strips decanter's launcher environment). decanter never fills a
cart, sends a token in a URL or touches the browser session.

| Store | URL |
|---|---|
| GOG | `https://www.gog.com/en/game/{slug}`; fallback `https://www.gog.com/en/games?query={title}` |
| Epic | `https://store.epicgames.com/p/{slug}` (form **Unverified**); fallback `https://store.epicgames.com/browse?q={title}` |
| Amazon | none |

Both fallbacks and the GOG form already exist in `store_page`
(`app/src/views/library/detail/action_bar.rs`). Build the URL from a validated slug, not from a link the API sent;
where a link is used, apply `store_url` (`crates/gog/src/mods.rs`): `https`, exact host, no port, no userinfo.

After "Buy", the product page shows "Bought it? Refresh library"; decanter cannot know the outcome otherwise.

## 4. What the app can reuse

| Piece | Where | Use |
|---|---|---|
| `Sessionless` client: HTTPS only, GOG hosts only, size caps, typed errors | `crates/gog/src/api/client/http.rs` | All GOG store calls |
| `catalog_mods` | `api/client/catalog.rs` | Generalize to a catalog query |
| Batch product details, GamesDB | `galaxy_products.rs`, `gamesdb.rs` | Product page |
| `html_to_text` | `crates/gog/src/library/enrich.rs` | Descriptions (needs the hardening in 6) |
| `printable_title`, `store_url`, capped on-disk cache | `crates/gog/src/mods.rs` | Validation and cache pattern |
| Art cache: size, side and allocation caps, scaled copies, decoded and disk budgets | `app/src/art.rs` | Covers and screenshots |
| `store_page`, `desktop::open` | `action_bar.rs`, `app/src/desktop.rs` | Purchase link |
| Lazy `Page` views | `app/src/views/shell.rs` | A `Page::Store` |
| Epic HTTP shape (redirects held to host, capped bodies) | `crates/epic/src/http.rs` | A separate anonymous client |
| Owned ids in the database | `decanter-core` cache | "In library" badge, locally |

## 5. UI sketch

```
Sidebar: Library | Store | Storage | Downloads | PS | External | Settings

Store
  [ Search the GOG store...            ]  [Sort: Popular v]  [On sale] [Linux] [Genre v]
  +-------+ +-------+ +-------+ +-------+
  | cover | | cover | | cover | | cover |
  | Title | | Title | | Title | | Title |
  | 19,99 | | -60%  | |In lib.| | Free  |
  +-------+ +-------+ +-------+ +-------+
  [ Load more ]                       Prices for ES, checked 14:02

Product
  < Back
  [ hero image ]
  Title - developer, publisher, release date
  19,99 EUR  (-60%, was 49,99)     [ Buy on gog.com ]  (opens your browser)
  Windows / Linux - languages - size
  Description (plain text)
  [ screenshot ] [ screenshot ] [ screenshot ]
  Bought it?  [ Refresh library ]
```

- An owned game replaces "Buy" with "Go to library".
- States: loading, offline (last cached page with its date), store unreachable or changed (message and "Open
  gog.com"). Nothing is fetched until the Store page is first opened.
- Gamepad and keyboard: the grid moves as the library shelves do.

## 6. Security

Everything from a store is hostile until checked, once, where it enters.

- **Text:** strip control and bidirectional override characters (`printable_title`), cap length and count. Render
  as plain text only; no HTML or Markdown, no links made from description text. `html_to_text` today leaves bidi
  characters and decodes `&lt;` after removing tags: fine for plain text, never for anything that interprets it.
- **Images:** `art.rs` accepts any public `https` host, redirects included, and refuses loopback, private and
  link-local addresses (`crates/runtime/src/artwork/`). Store art needs an allow-list (`*.gog-statics.com`, `images.gog.com`; for Epic `cdn1.epicgames.com`
  and others, to be measured), redirects held to it, no `file://` (which `art.rs` also reads, for local dumps),
  and no userinfo or port. Existing byte, side and allocation caps stay. Animated or unexpected formats are not
  decoded.
- **Disk:** store art and responses need their own capped, expiring cache; `decanter/art` is bounded (2 GiB, least
  recently used out first), so browsing in it would push out the library's own art.
- **URLs:** ids are digits (GOG); slugs are limited to `[a-z0-9_-]` and a length before they join a URL; queries
  go through `Url` encoding. Video links, if ever shown, are opened only for listed hosts.
- **Requests:** body caps and timeouts, no cookies, no session token, no account id. An honest user agent
  (`decanter/<version>`) for store calls; if a host refuses it, stop rather than impersonate.
- **Load:** debounce search, one request in flight per view, cache pages for minutes and details for hours, back
  off on 429 and 403, never crawl or prefetch the catalog.
- **Privacy:** search terms, country and IP reach the store. Say so on first opening. Do not log queries.
- **Ratings:** adult titles must not appear by default; which field to filter on is **Unverified** (phase 0).
- **Tests:** each parser is tested with hostile input (oversized, wrong types, bidi, foreign hosts, bad slugs).

## 7. Phases

| Phase | Content | Done when |
|---|---|---|
| 0, spike | Owner-approved anonymous calls to the GOG catalog and product endpoints: parameter names, price shape, image hosts, adult filter; saved as test fixtures | Fields in 2.1 confirmed |
| 1, smallest useful | GOG only: search box, result grid (cover, title, price, "In library"), click opens the page in the browser | A search returns results and opens the right page |
| 2 | Product page in the app, filters, sorting, offline cache | Buying starts from the in-app page |
| 3 | Epic free games shelf (static endpoint) with browser links | Shelf shows current offers |
| 4 | Epic search, only if the GraphQL endpoint answers an honest client | Or recorded as not possible |

## 8. Owner decisions

1. **Accept unofficial store APIs despite GOG's wording?** Recommended: yes for GOG anonymous catalog browsing at
   human pace; the GOG client already relies on unofficial APIs. Accept that it can break or be refused.
2. **Country and currency.** Recommended: take the country from the system locale, show it, and let Settings change
   it. No IP geolocation. The browser's price is the authoritative one.
3. **Scope of the first release.** Recommended: phase 1, GOG only.
4. **Epic.** Recommended: free games shelf only; no search if it needs getting past bot protection.
5. **Amazon.** Recommended: no store. Do not add scraping or Associates links.
6. **Affiliate links or feed.** Recommended: none. It adds an account, terms, disclosure and a money interest to a
   GPL app.
7. **IsThereAnyDeal price comparison.** Recommended: no for now (shared key, competition clause).
8. **First-use notice.** Recommended: one line on the Store page saying searches go to the store and that prices
   are confirmed in the browser.
9. **Adult content.** Recommended: hidden, with no switch in the first release.
