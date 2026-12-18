//! Web search: pluggable backends.
//!
//! # Why the backend is pluggable
//!
//! Search has no "works everywhere" interface. On the network this host
//! actually sits on:
//!
//! - Google / DuckDuckGo / Brave search endpoints are **unreachable**;
//! - Mojeek is reachable but **returns a Captcha page**;
//! - `cn.bing.com` RSS output is **reachable and clean** (no API key);
//! - `api.tavily.com` / `api.exa.ai` / `serpapi.com` are reachable (need a key).
//!
//! So the default is the one that works out of the box, and switching to an
//! official API is a single config change.
//!
//! # Limits of the default backend (Bing RSS) — do not pretend they are not there
//!
//! It is an **undocumented** interface, and the response itself carries a
//! copyright notice that says:
//!
//! > These XML results may not be used, copied, or transmitted in any manner
//! > or for any purpose, except to present Bing results in an RSS aggregator
//! > for personal, non-commercial use
//!
//! Using it as an agent's search backend is, on the letter of that grant,
//! out of scope. So it must be **switchable in one step**: set
//! `MODU_SEARCH=tavily` plus a key and it becomes the official API. That
//! belongs in the code, not only in the docs — people reading the code
//! have to see it.
//!
//! # Why every search builds a new client
//!
//! Search is infrequent (a handful to a few dozen times per research
//! round). The handshake a connection pool would save is not worth sharing
//! a keyed client in several places and forgetting which headers it sends.
//! Same trade-off as [`crate::net::fetch`].

use std::time::Duration;

use crate::net::{self, FetchError, UrlRejected};

/// One hit from a search.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchHit {
    pub title: String,
    pub url: String,
    pub snippet: String,
}

/// Search backend.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SearchBackend {
    /// RSS output from `cn.bing.com`. No API key; works out of the box.
    Bing,
    /// Tavily search API. Needs a key; this is the official interface.
    Tavily { key: String },
    /// Turned off. The tool still appears in the tool table, but will say it is not configured.
    Off,
}

impl Default for SearchBackend {
    fn default() -> Self {
        // `ToolContext::new` uses this as the default. **Read the environment**
        // rather than hard-coding Bing: someone who set MODU_SEARCH should not
        // be ignored just because they did not construct the context via Config
        // (tests, the server, and sub-agents all have their own construction path)
        SearchBackend::from_env()
    }
}

impl SearchBackend {
    /// Parse from environment variables.
    ///
    /// - `MODU_SEARCH` = `bing` | `tavily` | `off`
    /// - `MODU_SEARCH_API_KEY` is used by tavily
    ///
    /// When no backend is named **but a key is present**, automatically use
    /// tavily — someone who already registered for the official API should
    /// not have to set a second variable to use it.
    pub fn from_env() -> Self {
        Self::parse(
            std::env::var("MODU_SEARCH").ok().as_deref(),
            std::env::var("MODU_SEARCH_API_KEY").ok().as_deref(),
        )
    }

    /// Same as [`Self::from_env`], with the arguments passed in — so it can be tested.
    pub fn parse(explicit: Option<&str>, key: Option<&str>) -> Self {
        let key = key.map(str::trim).filter(|k| !k.is_empty());
        let explicit = explicit.map(str::trim).filter(|s| !s.is_empty());
        let tavily = || match key {
            Some(k) => SearchBackend::Tavily { key: k.to_string() },
            None => SearchBackend::Off,
        };

        match explicit {
            Some("off") => SearchBackend::Off,
            Some("tavily") => {
                if key.is_none() {
                    // They named the backend and did not give a key; say so.
                    // Silently falling back to Bing would make them think they
                    // are using the official API
                    eprintln!(
                        "[config] MODU_SEARCH=tavily but MODU_SEARCH_API_KEY is not set; search is off. \
                         Add a key, or set MODU_SEARCH=bing."
                    );
                }
                tavily()
            }
            Some("bing") => SearchBackend::Bing,
            None => match key {
                Some(_) => tavily(),
                None => SearchBackend::Bing,
            },
            Some(other) => {
                eprintln!(
                    "[config] unrecognised MODU_SEARCH={other:?}; falling back to bing. \
                     Valid values: bing / tavily / off"
                );
                SearchBackend::Bing
            }
        }
    }

    /// One-line description for the user.
    pub fn describe(&self) -> String {
        match self {
            SearchBackend::Bing => {
                "Bing RSS (no API key). For the official API: set MODU_SEARCH=tavily and MODU_SEARCH_API_KEY"
                    .to_string()
            }
            SearchBackend::Tavily { .. } => "Tavily search API".to_string(),
            SearchBackend::Off => "off (MODU_SEARCH=off)".to_string(),
        }
    }
}

#[derive(Debug)]
pub enum SearchError {
    /// No backend is configured.
    NotConfigured,
    Rejected(UrlRejected),
    Fetch(FetchError),
    /// The far end did not return something we can parse. Include a snippet of the body, or there is nothing to investigate.
    Unparseable(String),
    /// Parsed, but there were zero hits.
    Empty,
}

impl std::fmt::Display for SearchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SearchError::NotConfigured => write!(
                f,
                "No search backend is available. Set MODU_SEARCH=bing for keyless Bing, \
                 or MODU_SEARCH=tavily plus MODU_SEARCH_API_KEY for the official API."
            ),
            SearchError::Rejected(r) => write!(f, "{r}"),
            SearchError::Fetch(e) => write!(f, "{e}"),
            SearchError::Unparseable(what) => write!(
                f,
                "The search endpoint returned content that could not be parsed ({what}). \
                 This usually means the far end changed or is rate-limiting — try another backend (MODU_SEARCH)."
            ),
            SearchError::Empty => write!(
                f,
                "Search returned 0 results. Rephrase the query, or this backend is being rate-limited."
            ),
        }
    }
}

/// Timeout for a single search.
const SEARCH_TIMEOUT: Duration = Duration::from_secs(30);

/// Default number of hits.
pub const DEFAULT_RESULTS: usize = 8;

/// Cap. More than this only inflates the context.
pub const MAX_RESULTS: usize = 20;

/// Run one search.
pub async fn search(
    backend: &SearchBackend,
    query: &str,
    count: usize,
) -> Result<Vec<SearchHit>, SearchError> {
    let count = count.clamp(1, MAX_RESULTS);
    match backend {
        SearchBackend::Off => Err(SearchError::NotConfigured),
        SearchBackend::Bing => bing(query, count).await,
        SearchBackend::Tavily { key } => tavily(query, count, key).await,
    }
}

/// Bing RSS.
async fn bing(query: &str, count: usize) -> Result<Vec<SearchHit>, SearchError> {
    // `cn.bing.com` rather than `www.bing.com`: on this network the latter
    // 302s to the former, so hitting the former saves a hop. It also
    // **ignores count** and always returns about 10 items, so truncation
    // is done locally
    let url = format!(
        "https://cn.bing.com/search?q={}&format=rss",
        percent_encode(query)
    );
    let got = net::fetch(&url, SEARCH_TIMEOUT)
        .await
        .map_err(|e| match e {
            FetchError::Rejected(r) => SearchError::Rejected(r),
            other => SearchError::Fetch(other),
        })?;
    let mut hits = parse_bing_rss(&got.text)?;
    hits.truncate(count);
    if hits.is_empty() {
        return Err(SearchError::Empty);
    }
    Ok(hits)
}

/// Parse Bing RSS.
///
/// Hand-written scan rather than an XML crate: same stance as HTML
/// extraction. RSS shape is extremely regular (`<item>` with a handful of
/// named tags) and does not need a full parser.
pub fn parse_bing_rss(xml: &str) -> Result<Vec<SearchHit>, SearchError> {
    if !xml.contains("<rss") && !xml.contains("<item") {
        return Err(SearchError::Unparseable(peek(xml)));
    }
    let mut out = Vec::new();
    for item in between(xml, "<item>", "</item>") {
        let title = text_of(item, "title").unwrap_or_default();
        let url = text_of(item, "link").unwrap_or_default();
        let snippet = text_of(item, "description").unwrap_or_default();
        // An item without a link is unusable — and it is usually a footer or similar
        if url.trim().is_empty() {
            continue;
        }
        out.push(SearchHit {
            title: unescape_xml(title.trim()),
            // URLs need entity decoding too: leaving `&amp;` in place treats
            // it as part of the address, so the request goes somewhere
            // **else** (hit this in the wild)
            url: unescape_xml(url.trim()),
            snippet: collapse(&unescape_xml(snippet)),
        });
    }
    Ok(out)
}

/// Tavily search API.
async fn tavily(query: &str, count: usize, key: &str) -> Result<Vec<SearchHit>, SearchError> {
    let body = serde_json::json!({
        "query": query,
        "max_results": count,
        "search_depth": "basic",
        // We want citable links and snippets, not a generated answer —
        // that is the model's job, and including `answer` crowds the context
        "include_answer": false,
    })
    .to_string();

    let client = reqwest::Client::builder()
        .timeout(SEARCH_TIMEOUT)
        .build()
        .map_err(|e| SearchError::Fetch(FetchError::Http(e.to_string())))?;

    let url = reqwest::Url::parse("https://api.tavily.com/search")
        .map_err(|e| SearchError::Fetch(FetchError::Http(e.to_string())))?;
    net::check_url(&url).await.map_err(SearchError::Rejected)?;

    let resp = client
        .post(url)
        .header("Authorization", format!("Bearer {key}"))
        .header("Content-Type", "application/json")
        .body(body)
        .send()
        .await
        .map_err(|e| SearchError::Fetch(FetchError::Http(e.to_string())))?;

    let status = resp.status();
    let text = resp
        .text()
        .await
        .map_err(|e| SearchError::Fetch(FetchError::Http(e.to_string())))?;
    if !status.is_success() {
        return Err(match status.as_u16() {
            401 | 403 => SearchError::Unparseable(
                "key rejected (401/403) — check MODU_SEARCH_API_KEY".to_string(),
            ),
            429 => SearchError::Unparseable("rate-limited (429) — try again later".to_string()),
            code => SearchError::Unparseable(format!("HTTP {code}: {}", peek(&text))),
        });
    }
    let hits = parse_tavily(&text)?;
    if hits.is_empty() {
        return Err(SearchError::Empty);
    }
    Ok(hits)
}

/// Parse a Tavily search response.
pub fn parse_tavily(body: &str) -> Result<Vec<SearchHit>, SearchError> {
    let v: serde_json::Value =
        serde_json::from_str(body).map_err(|_| SearchError::Unparseable(peek(body)))?;
    let Some(results) = v.get("results").and_then(|r| r.as_array()) else {
        return Err(SearchError::Unparseable(peek(body)));
    };
    let mut out = Vec::new();
    for r in results {
        let url = r.get("url").and_then(|u| u.as_str()).unwrap_or_default();
        if url.trim().is_empty() {
            continue;
        }
        out.push(SearchHit {
            title: r
                .get("title")
                .and_then(|t| t.as_str())
                .unwrap_or_default()
                .trim()
                .to_string(),
            url: url.trim().to_string(),
            snippet: collapse(
                r.get("content")
                    .and_then(|c| c.as_str())
                    .unwrap_or_default()
                    .trim(),
            ),
        });
    }
    Ok(out)
}

// ── small hand-written helpers ──

/// Every fragment between `open` and `close`.
fn between<'a>(hay: &'a str, open: &str, close: &str) -> Vec<&'a str> {
    let mut out = Vec::new();
    let mut rest = hay;
    while let Some(i) = rest.find(open) {
        let after = &rest[i + open.len()..];
        match after.find(close) {
            Some(j) => {
                out.push(&after[..j]);
                rest = &after[j + close.len()..];
            }
            None => break,
        }
    }
    out
}

/// Contents of `<tag>…</tag>`, with a CDATA wrapper stripped.
fn text_of<'a>(item: &'a str, tag: &str) -> Option<&'a str> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let i = item.find(&open)?;
    let after = &item[i + open.len()..];
    let j = after.find(&close)?;
    let raw = &after[..j];
    // CDATA is common; strip it — leaving it would show the model `<![CDATA[...]]>`
    let t = raw.trim();
    let t = t.strip_prefix("<![CDATA[").unwrap_or(t);
    let t = t.strip_suffix("]]>").unwrap_or(t);
    Some(t)
}

/// Decode XML/HTML entities. Equivalent of the HTML-extraction set.
fn unescape_xml(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(i) = rest.find('&') {
        out.push_str(&rest[..i]);
        let tail = &rest[i..];
        match entity(tail) {
            Some((ch, n)) => {
                out.push(ch);
                rest = &tail[n..];
            }
            None => {
                out.push('&');
                rest = &tail[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

/// A prefix of at most `max` bytes that **lands on a character boundary**.
///
/// `&s[..max]` **panics** when `max` falls inside a multi-byte character —
/// and that is not rare in CJK content: a Han character within 12 bytes of
/// an `&` is enough. This project is `panic = "abort"`, so that is not
/// "this tool broke", it is **the whole process gone**.
fn head_boundary(s: &str, max: usize) -> &str {
    let mut cut = max.min(s.len());
    while cut > 0 && !s.is_char_boundary(cut) {
        cut -= 1;
    }
    &s[..cut]
}

fn entity(s: &str) -> Option<(char, usize)> {
    let semi = head_boundary(s, 12).find(';')?;
    let body = &s[1..semi];
    let ch = match body {
        "amp" => '&',
        "lt" => '<',
        "gt" => '>',
        "quot" => '"',
        "apos" => '\'',
        "nbsp" => ' ',
        _ => {
            let n = body.strip_prefix('#')?;
            let code = match n.strip_prefix(['x', 'X']) {
                Some(h) => u32::from_str_radix(h, 16).ok()?,
                None => n.parse::<u32>().ok()?,
            };
            char::from_u32(code)?
        }
    };
    Some((ch, semi + 1))
}

/// Collapse whitespace: newlines and runs of spaces in a search snippet
/// carry no information for the model and only cost tokens.
fn collapse(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// On failure, attach a snippet of the body, or there is nothing to investigate.
fn peek(s: &str) -> String {
    let head: String = s.chars().take(160).collect();
    if head.is_empty() {
        "response is empty".to_string()
    } else {
        format!("starts with: {head}")
    }
}

/// Percent-encode a query string.
///
/// Hand-written rather than pulling in percent-encoding: the only rule
/// needed is "encode everything except reserved characters", and query
/// correctness can be pinned by tests (CJK, spaces, `&`, `+`).
pub fn percent_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len() * 3);
    for b in s.as_bytes() {
        match b {
            // RFC 3986 unreserved
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(*b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    // ── backend selection ──

    #[test]
    fn with_no_configuration_at_all_the_keyless_backend_is_used() {
        // Working out of the box is deliberate: requiring a signup first
        // would mean this feature does not exist by default
        assert_eq!(SearchBackend::parse(None, None), SearchBackend::Bing);
    }

    #[test]
    fn a_key_alone_upgrades_to_the_official_api() {
        // Someone who already registered for the official API should not
        // have to set a second variable to use it
        assert_eq!(
            SearchBackend::parse(None, Some("tvly-abc")),
            SearchBackend::Tavily {
                key: "tvly-abc".into()
            }
        );
    }

    #[test]
    fn an_explicit_choice_beats_the_key() {
        // A key is present but they named bing, so use bing
        assert_eq!(
            SearchBackend::parse(Some("bing"), Some("k")),
            SearchBackend::Bing
        );
        assert_eq!(
            SearchBackend::parse(Some("off"), Some("k")),
            SearchBackend::Off
        );
    }

    #[test]
    fn asking_for_a_keyed_backend_without_a_key_closes_search() {
        // Silently falling back to the keyless backend would make them think
        // they are using the official API — that is a misunderstanding about
        // **where their request goes**, and must not be silent
        assert_eq!(
            SearchBackend::parse(Some("tavily"), None),
            SearchBackend::Off
        );
        assert_eq!(
            SearchBackend::parse(Some("tavily"), Some("   ")),
            SearchBackend::Off
        );
    }

    #[test]
    fn an_unknown_backend_falls_back_rather_than_disabling_search() {
        // Quietly turning search off because of a typo looks like "this
        // feature is broken" rather than "the config is misspelled"
        assert_eq!(
            SearchBackend::parse(Some("gogle"), None),
            SearchBackend::Bing
        );
    }

    // ── Bing RSS parse ──

    /// A fragment shaped like a real response. CJK kept as encoding/parse data.
    const RSS: &str = r#"<?xml version="1.0" encoding="utf-8" ?><rss version="2.0"><channel>
<title>必应：rust prompt caching</title>
<item><title>Rust 程序设计语言</title><link>https://rust-lang.org/zh-CN/</link>
<description>生产环境中的 Rust 全世界已有数百家公司在生产环境中使用 Rust。</description>
<pubDate>周五, 18 9月 2026 15:11:00 GMT</pubDate></item>
<item><title>Rust &amp; caching</title><link>https://example.com/a?x=1&amp;y=2</link>
<description><![CDATA[带 <b>标签</b> 的摘要]]></description></item>
<item><title>没有链接的条目</title><description>应当被跳过</description></item>
</channel></rss>"#;

    #[test]
    fn bing_results_are_parsed_into_title_url_and_snippet() {
        let hits = parse_bing_rss(RSS).unwrap();
        assert_eq!(
            hits.len(),
            2,
            "the item without a link should be skipped: {hits:?}"
        );
        assert_eq!(hits[0].title, "Rust 程序设计语言");
        assert_eq!(hits[0].url, "https://rust-lang.org/zh-CN/");
        assert!(hits[0].snippet.contains("生产环境"), "{:?}", hits[0]);
    }

    #[test]
    fn entities_in_titles_and_urls_are_decoded() {
        // If `&amp;` is not decoded, the URL is requested with `&amp;` in it — a different address
        let hits = parse_bing_rss(RSS).unwrap();
        assert_eq!(hits[1].title, "Rust & caching");
        assert_eq!(hits[1].url, "https://example.com/a?x=1&y=2");
    }

    #[test]
    fn a_cdata_description_is_unwrapped_not_shown_verbatim() {
        // Leaving the CDATA wrapper would show the model `<![CDATA[...]]>`
        let hits = parse_bing_rss(RSS).unwrap();
        assert!(!hits[1].snippet.contains("CDATA"), "{:?}", hits[1].snippet);
        assert!(
            hits[1].snippet.contains("带 <b>标签</b> 的摘要"),
            "{:?}",
            hits[1].snippet
        );
    }

    #[test]
    fn a_captcha_page_is_reported_as_unparseable_not_as_zero_results() {
        // The Mojeek case: a web page comes back instead of RSS. Reporting
        // "0 results" would make people rephrase the query, when the real
        // problem is that this backend cannot be used
        let err = parse_bing_rss("<!DOCTYPE html><html><head><title>Captcha</title>").unwrap_err();
        assert!(matches!(err, SearchError::Unparseable(_)), "{err:?}");
        assert!(
            err.to_string().contains("Captcha"),
            "must attach a snippet of the body: {err}"
        );
    }

    #[test]
    fn an_ampersand_followed_by_multibyte_text_does_not_panic() {
        // Same regression as in net.rs: an out-of-bounds slice panics, and
        // panic=abort means the whole process is gone
        for s in ["&中文", "a & 中文标题", "&é&é&é&é&é"] {
            let xml = format!("<rss><item><title>{s}</title><link>http://a/</link></item></rss>");
            let _ = parse_bing_rss(&xml);
        }
    }

    // ── Tavily parse ──

    #[test]
    fn tavily_results_are_parsed() {
        let body = r#"{"query":"x","results":[
            {"title":"A","url":"https://a.example/","content":"snippet A","score":0.9},
            {"title":"B","url":"https://b.example/","content":"snippet\n  B"}
        ]}"#;
        let hits = parse_tavily(body).unwrap();
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0].url, "https://a.example/");
        assert_eq!(
            hits[1].snippet, "snippet B",
            "newlines and extra spaces should be collapsed"
        );
    }

    #[test]
    fn a_tavily_error_body_is_not_silently_read_as_zero_results() {
        let err = parse_tavily(r#"{"detail":"Unauthorized"}"#).unwrap_err();
        assert!(matches!(err, SearchError::Unparseable(_)), "{err:?}");
    }

    // ── query encoding ──

    #[test]
    fn queries_are_percent_encoded() {
        assert_eq!(percent_encode("rust caching"), "rust%20caching");
        assert_eq!(percent_encode("要点"), "%E8%A6%81%E7%82%B9");
        // Not encoding `&` and `+` would change the meaning of the query — they would become two parameters
        assert_eq!(percent_encode("a&b"), "a%26b");
        assert_eq!(percent_encode("a+b"), "a%2Bb");
        assert_eq!(percent_encode("a=b"), "a%3Db");
        // unreserved characters stay as they are
        assert_eq!(percent_encode("a-b_c.d~e"), "a-b_c.d~e");
    }

    /// Hit a real endpoint once. Ignored by default (depends on the network).
    /// Manual: `cargo test -p modu-tools -- --ignored live`
    #[tokio::test]
    #[ignore = "needs the public internet"]
    async fn live_bing_search_returns_usable_results() {
        let hits = search(&SearchBackend::Bing, "rust prompt caching", 5)
            .await
            .expect("Bing RSS should be usable");
        assert!(!hits.is_empty());
        assert!(
            hits.len() <= 5,
            "local truncation did not take effect: {}",
            hits.len()
        );
        for h in &hits {
            assert!(
                h.url.starts_with("http"),
                "a non-URL slipped into the results: {:?}",
                h
            );
        }
    }

    /// Also run a Chinese query — real use is likely to be Chinese.
    #[tokio::test]
    #[ignore = "needs the public internet"]
    async fn live_bing_search_handles_a_chinese_query() {
        let hits = search(&SearchBackend::Bing, "量线趋势网格交易策略", 5)
            .await
            .expect("a Chinese query should be usable");
        assert!(!hits.is_empty());
        assert!(
            hits.iter()
                .any(|h| h.title.chars().any(|c| c as u32 > 0x2E80)),
            "a Chinese query returned only English results; encoding may be wrong: {:?}",
            hits.iter().map(|h| &h.title).collect::<Vec<_>>()
        );
    }

    #[test]
    fn the_error_messages_say_what_to_set() {
        // Errors should be something you can follow. That is this project's usual style
        let msg = SearchError::NotConfigured.to_string();
        assert!(msg.contains("MODU_SEARCH"), "{msg}");
        assert!(msg.contains("MODU_SEARCH_API_KEY"), "{msg}");
        let msg = SearchError::Unparseable("x".into()).to_string();
        assert!(
            msg.contains("MODU_SEARCH"),
            "must offer a way to switch backends: {msg}"
        );
    }
}
