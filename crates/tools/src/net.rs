//! Outbound HTTP: fetch the body of a URL, plus address-level admission.
//!
//! # Why this module exists, instead of letting the model `curl`
//!
//! `Bash` is an ordinary shell; none of the permission layer's three gates
//! (catastrophic commands / out-of-workspace redirects / out-of-workspace
//! deletes) block `curl`. So Modu **could already go online** — that path
//! just was not declared, had no boundary, and produced no record. The
//! line in the skill list ("Search externally when the question requires
//! current or external facts") is exactly this capability.
//!
//! Making it a tool buys three things `curl` does not give:
//!
//! 1. **Address admission** ([`check_url`]) — see below;
//! 2. **Bounds**: size cap, timeout, and truncation all use the existing
//!    machinery (`TruncationPolicy`);
//! 3. **Auditability**: it is a tool call — visible, blockable, logged.
//!
//! # SSRF: the primary reason this module exists
//!
//! A "fetch any URL" tool that only looks at the URL string is a key to
//! the internal network: `http://127.0.0.1:8080/` reads local services,
//! `http://169.254.169.254/` reads cloud instance credentials, and other
//! private ranges likewise. And **the string layer cannot stop it** —
//! `http://2130706433/`, `http://0x7f.1/`, `http://[::ffff:127.0.0.1]/`
//! are all legal spellings of 127.0.0.1.
//!
//! So the criterion is the **resolved IP**, not the hostname literal: DNS
//! first, then each result. Redirects are **re-checked hop by hop** —
//! otherwise `302 → internal` walks around the gate.
//!
//! # Encoding
//!
//! reqwest in this workspace is `default-features = false`, **without the
//! `charset` feature**, so `Response::text()` degrades to `from_utf8_lossy`.
//! On a GBK page that returns a screen of mojibake and **does not error**.
//! Here we read bytes ourselves and decide: non-UTF-8 reports the charset
//! clearly, so a person knows what to install, instead of feeding mojibake
//! to the model as body text.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::time::Duration;

/// Byte cap for one fetch.
///
/// Same order of magnitude as `MAX_READ_BYTES` (file read) and
/// `MAX_SNAPSHOT_BYTES` (snapshots). Pages are less controllable than
/// files — the far end can stream forever, so no cap is a bet with memory.
pub const MAX_FETCH_BYTES: usize = 8 * 1024 * 1024;

/// Cap on redirect hops.
///
/// Every hop re-runs address admission, so this is not only loop
/// prevention — it also prevents "go around and then jump internal".
pub const MAX_REDIRECTS: usize = 5;

/// Connect timeout. Matches the `modu-provider` client.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);

/// Default timeout for a single fetch.
///
/// **This is a total deadline, not an idle timeout** — fetching a page is
/// not like reading a streaming answer: there is a clear "done", and a
/// page that has not finished after a few minutes can be given up on.
pub const DEFAULT_FETCH_TIMEOUT: Duration = Duration::from_secs(60);

/// Why this URL cannot be fetched.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UrlRejected {
    /// Scheme is not http/https.
    Scheme(String),
    /// No host.
    NoHost,
    /// Could not resolve an address.
    Unresolvable(String),
    /// Points at loopback / private / link-local / other addresses the agent must not reach.
    PrivateAddress(IpAddr),
}

impl std::fmt::Display for UrlRejected {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            UrlRejected::Scheme(s) => {
                write!(f, "Only http and https are supported; this URL uses `{s}`.")
            }
            UrlRejected::NoHost => write!(f, "This URL has no host."),
            UrlRejected::Unresolvable(h) => {
                write!(
                    f,
                    "Could not resolve `{h}` (DNS lookup failed, or this host has no network)."
                )
            }
            UrlRejected::PrivateAddress(ip) => write!(
                f,
                "Refusing {ip}: it is in a loopback / private / link-local range. \
                 Fetching such addresses can read local services and cloud instance credentials, so there is no approval path. \
                 To reach an internal network, do it yourself in a terminal."
            ),
        }
    }
}

/// Whether this address should be refused.
///
/// Listed one by one rather than one big predicate: each line is a real
/// internal target, and when a whitelist is added later (e.g. allowing a
/// company-internal hostname) it is clear which line to touch.
pub fn address_is_forbidden(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4_is_forbidden(v4),
        IpAddr::V6(v6) => v6_is_forbidden(v6),
    }
}

fn v4_is_forbidden(ip: Ipv4Addr) -> bool {
    let o = ip.octets();
    ip.is_loopback()            // 127.0.0.0/8 — local services
        || ip.is_private()      // 10/8, 172.16/12, 192.168/16
        || ip.is_link_local()   // 169.254/16 — includes 169.254.169.254 cloud metadata
        || ip.is_broadcast()
        || ip.is_documentation()
        || ip.is_unspecified()  // 0.0.0.0
        || ip.is_multicast()
        // 100.64/10 carrier-grade NAT: common in containers/tunnels; what it reaches is on par with an internal net
        || (o[0] == 100 && (64..128).contains(&o[1]))
        // 192.0.0.0/24 and 198.18/15 are reserved
        || (o[0] == 192 && o[1] == 0 && o[2] == 0)
        || (o[0] == 198 && (o[1] & 0xfe) == 18)
}

fn v6_is_forbidden(ip: Ipv6Addr) -> bool {
    if ip.is_loopback() || ip.is_unspecified() || ip.is_multicast() {
        return true;
    }
    let seg = ip.segments();
    // fc00::/7 unique local
    if (seg[0] & 0xfe00) == 0xfc00 {
        return true;
    }
    // fe80::/10 link-local
    if (seg[0] & 0xffc0) == 0xfe80 {
        return true;
    }
    // IPv4-mapped [::ffff:1.2.3.4] must be judged by the inner address —
    // otherwise `http://[::ffff:127.0.0.1]/` walks around every v4 check above
    if let Some(v4) = ip.to_ipv4_mapped() {
        return v4_is_forbidden(v4);
    }
    false
}

/// Resolve and validate all IP addresses for `url`, returning the pinned socket
/// addresses when DNS lookup was performed so callers can bind reqwest directly
/// to the checked IPs (closing the DNS-rebinding TOCTOU window).
async fn resolve_and_check_url(
    url: &reqwest::Url,
) -> Result<Option<(String, Vec<std::net::SocketAddr>)>, UrlRejected> {
    match url.scheme() {
        "http" | "https" => {}
        other => return Err(UrlRejected::Scheme(other.to_string())),
    }
    let host = url.host_str().ok_or(UrlRejected::NoHost)?;
    let port = url.port_or_known_default().unwrap_or(80);

    if let Ok(ip) = host.parse::<IpAddr>() {
        return if address_is_forbidden(ip) {
            Err(UrlRejected::PrivateAddress(ip))
        } else {
            Ok(None)
        };
    }

    let addrs: Vec<std::net::SocketAddr> = tokio::net::lookup_host((host, port))
        .await
        .map_err(|_| UrlRejected::Unresolvable(host.to_string()))?
        .collect();
    if addrs.is_empty() {
        return Err(UrlRejected::Unresolvable(host.to_string()));
    }
    for addr in &addrs {
        if address_is_forbidden(addr.ip()) {
            return Err(UrlRejected::PrivateAddress(addr.ip()));
        }
    }
    Ok(Some((host.to_string(), addrs)))
}

/// Whether this URL may be fetched. **Does DNS**, so it is async.
///
/// The criterion sits on the resolved IP, not the hostname literal — the
/// string layer cannot stop spellings like `http://2130706433/`.
pub async fn check_url(url: &reqwest::Url) -> Result<(), UrlRejected> {
    resolve_and_check_url(url).await.map(|_| ())
}

/// Result of one fetch.
#[derive(Debug, Clone)]
pub struct Fetched {
    /// Extracted body (HTML already stripped to text).
    pub text: String,
    /// Final address (after following redirects).
    pub final_url: String,
    /// HTTP status code.
    pub status: u16,
    /// Content type, passed through as-is — some pages return JSON/plain text, and the model should know.
    pub content_type: String,
    pub truncated: bool,
}

#[derive(Debug)]
pub enum FetchError {
    Rejected(UrlRejected),
    /// Too many redirects.
    TooManyRedirects,
    /// Body exceeded [`MAX_FETCH_BYTES`].
    TooLarge,
    /// Timed out.
    Timeout(Duration),
    /// Not 2xx.
    Status {
        code: u16,
        url: String,
    },
    /// Page is not UTF-8, and no usable charset was recognised.
    Encoding {
        declared: String,
    },
    Http(String),
}

impl std::fmt::Display for FetchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            FetchError::Rejected(r) => write!(f, "{r}"),
            FetchError::TooManyRedirects => write!(
                f,
                "Gave up after {MAX_REDIRECTS} redirects. This may be a redirect loop."
            ),
            FetchError::TooLarge => write!(
                f,
                "Page exceeds the {} MB limit; stopped reading.",
                MAX_FETCH_BYTES / 1_048_576
            ),
            FetchError::Timeout(d) => write!(f, "Fetch timed out ({} seconds).", d.as_secs()),
            FetchError::Status { code, url } => {
                write!(f, "Server returned HTTP {code} ({url}).")
            }
            FetchError::Encoding { declared } => write!(
                f,
                "Page declares/looks like charset `{declared}`, and Modu only decodes UTF-8. \
                 Turning it into text would produce a screen of mojibake, so this stops here. \
                 Either pick a UTF-8 source, or convert it yourself with `iconv` in Bash."
            ),
            FetchError::Http(e) => write!(f, "Request failed: {e}"),
        }
    }
}

/// Address-admission policy.
///
/// Production has only [`StrictGate`]. The trait exists so **redirects**
/// can be tested: verifying "a 302 into the internal network is blocked"
/// needs a local test server as the first hop, and a local server is
/// itself in the forbidden range — without injection, that most important
/// property can only be trusted by reading the code.
type GateFuture<'a, T> =
    std::pin::Pin<Box<dyn std::future::Future<Output = Result<T, UrlRejected>> + Send + 'a>>;
type PinnedAddrs = Option<(String, Vec<std::net::SocketAddr>)>;

pub trait AddressGate: Send + Sync {
    fn check<'a>(&'a self, url: &'a reqwest::Url) -> GateFuture<'a, ()>;

    /// Optional pinned DNS resolution for SSRF-safe connection binding.
    fn resolve_pinned<'a>(&'a self, url: &'a reqwest::Url) -> GateFuture<'a, PinnedAddrs> {
        Box::pin(async move {
            self.check(url).await?;
            Ok(None)
        })
    }
}

/// Production admission: resolve the address, refuse if it lands in a forbidden range.
pub struct StrictGate;

impl AddressGate for StrictGate {
    fn check<'a>(
        &'a self,
        url: &'a reqwest::Url,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), UrlRejected>> + Send + 'a>>
    {
        Box::pin(check_url(url))
    }

    fn resolve_pinned<'a>(
        &'a self,
        url: &'a reqwest::Url,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<
                    Output = Result<Option<(String, Vec<std::net::SocketAddr>)>, UrlRejected>,
                > + Send
                + 'a,
        >,
    > {
        Box::pin(resolve_and_check_url(url))
    }
}

/// Fetch the body of a URL.
pub async fn fetch(url: &str, timeout: Duration) -> Result<Fetched, FetchError> {
    fetch_gated(url, timeout, &StrictGate).await
}

/// Same as [`fetch`], with an injectable admission policy (for tests).
///
/// Redirects are followed **manually** (`redirect::Policy::none()`): every
/// hop must re-run address admission, and handing follow-off to reqwest
/// leaves no place to insert that check — and `302` to `169.254.169.254`
/// is the cheapest way around this layer.
pub async fn fetch_gated(
    url: &str,
    timeout: Duration,
    gate: &dyn AddressGate,
) -> Result<Fetched, FetchError> {
    // The budget covers admission, redirects and the entire body stream. A
    // server that sends headers then stalls must not hold an agent forever.
    tokio::time::timeout(timeout, fetch_gated_inner(url, timeout, gate))
        .await
        .map_err(|_| FetchError::Timeout(timeout))?
}

async fn fetch_gated_inner(
    url: &str,
    timeout: Duration,
    gate: &dyn AddressGate,
) -> Result<Fetched, FetchError> {
    let client = reqwest::Client::builder()
        .connect_timeout(CONNECT_TIMEOUT)
        // No total timeout here: the outer tokio::time::timeout owns it,
        // so the error can carry our own deadline (see FetchError::Timeout)
        .redirect(reqwest::redirect::Policy::none())
        .pool_idle_timeout(Duration::from_secs(90))
        .build()
        .map_err(|e| FetchError::Http(e.to_string()))?;

    let deadline = tokio::time::Instant::now() + timeout;
    let mut current = reqwest::Url::parse(url).map_err(|e| FetchError::Http(e.to_string()))?;

    for _ in 0..=MAX_REDIRECTS {
        // **Every hop is checked**, not only the first. When `StrictGate`
        // resolves DNS, pin the validated socket addresses onto a hop client so
        // DNS rebinding cannot redirect the actual TCP connect to a private IP.
        let pinned = gate
            .resolve_pinned(&current)
            .await
            .map_err(FetchError::Rejected)?;

        let hop_client = if let Some((host, addrs)) = pinned {
            reqwest::Client::builder()
                .connect_timeout(CONNECT_TIMEOUT)
                .redirect(reqwest::redirect::Policy::none())
                .resolve_to_addrs(&host, &addrs)
                .build()
                .map_err(|e| FetchError::Http(e.to_string()))?
        } else {
            client.clone()
        };

        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        let resp = tokio::time::timeout(remaining, hop_client.get(current.clone()).send())
            .await
            .map_err(|_| FetchError::Timeout(timeout))?
            .map_err(|e| FetchError::Http(e.to_string()))?;

        let status = resp.status();
        if status.is_redirection() {
            let Some(loc) = resp.headers().get(reqwest::header::LOCATION) else {
                return Err(FetchError::Status {
                    code: status.as_u16(),
                    url: current.to_string(),
                });
            };
            let loc = loc
                .to_str()
                .map_err(|_| FetchError::Http("Location header is not valid text".into()))?;
            // Relative redirects must be resolved against the **current** address
            current = current
                .join(loc)
                .map_err(|e| FetchError::Http(e.to_string()))?;
            continue;
        }

        let final_url = resp.url().to_string();
        let content_type = resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string();

        if !status.is_success() {
            return Err(FetchError::Status {
                code: status.as_u16(),
                url: final_url,
            });
        }

        let (bytes, truncated) = read_bounded(resp, MAX_FETCH_BYTES).await?;
        let text = decode(&bytes, &content_type)?;
        let text = if looks_like_html(&content_type, &text) {
            html_to_text(&text)
        } else {
            text
        };
        return Ok(Fetched {
            text,
            final_url,
            status: status.as_u16(),
            content_type,
            truncated,
        });
    }
    Err(FetchError::TooManyRedirects)
}

/// Whether the page is HTML.
fn looks_like_html(content_type: &str, body: &str) -> bool {
    if content_type.to_ascii_lowercase().contains("html") {
        return true;
    }
    // Many sites give a vague content-type other than `text/html`, or none.
    // Fall back to the start of the body — stripping tags is harmless on
    // plain text, but mis-stripping JSON would destroy it
    let trimmed = body.trim_start();
    // Take the first 256 bytes **or all of it**, whichever is smaller —
    // a direct `get(..256)` returns None when the body is shorter than
    // 256 bytes, so short pages would never sniff (hit this in the wild)
    let cut = trimmed.len().min(256);
    let head = trimmed.get(..cut).unwrap_or(trimmed).to_ascii_lowercase();
    head.starts_with("<!doctype html") || head.starts_with("<html")
}

/// Decode bytes as text. **Non-UTF-8 is a clear error, not mojibake.**
fn decode(bytes: &[u8], content_type: &str) -> Result<String, FetchError> {
    if let Ok(s) = std::str::from_utf8(bytes) {
        return Ok(s.to_string());
    }
    // Not UTF-8: look at what the page itself declared, so the report is useful
    let declared = declared_charset(content_type, bytes).unwrap_or_else(|| "unknown".into());
    Err(FetchError::Encoding { declared })
}

/// Find a declared charset in the Content-Type header or `<meta charset>`.
///
/// Only called when it is **already known not to be UTF-8**, so scanning
/// the first few KB as latin-1 is enough — we only need to **report** the
/// charset name, not decode.
fn declared_charset(content_type: &str, bytes: &[u8]) -> Option<String> {
    let ct = content_type.to_ascii_lowercase();
    if let Some(i) = ct.find("charset=") {
        let v: String = ct[i + 8..]
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
            .collect();
        if !v.is_empty() {
            return Some(v);
        }
    }
    let head = &bytes[..bytes.len().min(4096)];
    let text: String = head.iter().map(|&b| b as char).collect();
    let lower = text.to_ascii_lowercase();
    let i = lower.find("charset")?;
    let rest = &lower[i..];
    let start = rest.find(['"', '\'']).map(|p| p + 1)?;
    let v: String = rest[start..]
        .chars()
        .take_while(|c| *c != '"' && *c != '\'')
        .collect();
    let v = v.trim_start_matches('=').trim().to_string();
    (!v.is_empty()).then_some(v)
}

/// Bounded read: stop retaining at the cap, but **drain the stream**.
///
/// Closing the connection early leaves the far end writing a response
/// nobody reads (some servers error on that) and prevents connection
/// reuse. Draining and not retaining costs a few KB of copying.
async fn read_bounded(
    resp: reqwest::Response,
    limit: usize,
) -> Result<(Vec<u8>, bool), FetchError> {
    let mut out: Vec<u8> = Vec::new();
    let mut truncated = false;
    let mut resp = resp;
    // Use reqwest's own `chunk()` rather than `bytes_stream()` + `StreamExt`:
    // the latter would add a futures dependency to modu-tools for one method
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|e| FetchError::Http(e.to_string()))?
    {
        if out.len() < limit {
            let take = (limit - out.len()).min(chunk.len());
            out.extend_from_slice(&chunk[..take]);
            if take < chunk.len() {
                truncated = true;
            }
        } else {
            truncated = true;
        }
    }
    Ok((out, truncated))
}

/// HTML → plain text.
///
/// Deliberately hand-written rather than pulling in an HTML-parser crate:
/// same stance as "schema is hand-written, not a derive crate" in
/// `builtin.rs` — one fewer dependency, and one fewer behaviour that
/// shifts with versions. The cost is that it is **good enough**: no CSS
/// selectors, no readability extraction. The goal is to feed a page of
/// prose to the model, not to recreate a browser.
pub fn html_to_text(html: &str) -> String {
    let mut out = String::with_capacity(html.len() / 2);
    let bytes = html.as_bytes();
    let mut i = 0usize;
    let mut skip_until: Option<&'static str> = None;

    while i < bytes.len() {
        // ── skip the whole body of script / style / comments ──
        if let Some(tag) = skip_until {
            let lower = html[i..].to_ascii_lowercase();
            match lower.find(tag) {
                Some(p) => {
                    i += p + tag.len();
                    skip_until = None;
                }
                None => break,
            }
            continue;
        }
        if bytes[i] == b'<' {
            let lower = html[i..].to_ascii_lowercase();
            if lower.starts_with("<script") {
                skip_until = Some("</script>");
                continue;
            }
            if lower.starts_with("<style") {
                skip_until = Some("</style>");
                continue;
            }
            if lower.starts_with("<!--") {
                skip_until = Some("-->");
                continue;
            }
            // Block tags become newlines, so the text does not run together
            let is_block = [
                "<br",
                "<p",
                "</p",
                "<div",
                "</div",
                "<li",
                "</li",
                "<tr",
                "</tr",
                "<h1",
                "</h1",
                "<h2",
                "</h2",
                "<h3",
                "</h3",
                "<h4",
                "</h4",
                "<h5",
                "</h5",
                "<h6",
                "</h6",
                "<table",
                "</table",
                "<ul",
                "</ul",
                "<ol",
                "</ol",
                "<section",
                "</section",
                "<article",
                "</article",
            ]
            .iter()
            .any(|t| lower.starts_with(t));
            // Two adjacent block tags (`</div><div>`) would each push a
            // newline, turning paragraph breaks into blank lines. Dedupe
            // to one
            if is_block && !out.ends_with('\n') {
                out.push('\n');
            }
            match html[i..].find('>') {
                Some(p) => i += p + 1,
                None => break,
            }
            continue;
        }
        // ── body text and entities ──
        let ch = html[i..]
            .chars()
            .next()
            .expect("index sits on a character boundary");
        if ch == '&'
            && let Some((decoded, consumed)) = decode_entity(&html[i..])
        {
            out.push(decoded);
            i += consumed;
            continue;
        }
        // **Newlines in the source are just whitespace**, not paragraphs —
        // that is HTML's semantics. Treating them as line breaks would turn
        // a wrapped paragraph into several "paragraphs" at positions that
        // mean nothing when reading
        out.push(if ch.is_whitespace() { ' ' } else { ch });
        i += ch.len_utf8();
    }
    collapse_whitespace(&out)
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

/// Decode one HTML entity; returns (character, bytes consumed).
fn decode_entity(s: &str) -> Option<(char, usize)> {
    let semi = head_boundary(s, 12).find(';')?;
    let body = &s[1..semi];
    let ch = match body {
        "amp" => '&',
        "lt" => '<',
        "gt" => '>',
        "quot" => '"',
        "apos" => '\'',
        "nbsp" => ' ',
        "mdash" => '—',
        "ndash" => '–',
        "hellip" => '…',
        "copy" => '©',
        "reg" => '®',
        "times" => '×',
        "laquo" => '«',
        "raquo" => '»',
        _ => {
            // Numeric entities: &#39; and &#x27;
            let n = body.strip_prefix('#')?;
            let code = if let Some(hex) = n.strip_prefix(['x', 'X']) {
                u32::from_str_radix(hex, 16).ok()?
            } else {
                n.parse::<u32>().ok()?
            };
            char::from_u32(code)?
        }
    };
    Some((ch, semi + 1))
}

/// Collapse extra whitespace: runs of inline whitespace become one space,
/// runs of blank lines become one.
///
/// Without this, stripping tags leaves a screen of blank lines — and those
/// blank lines still cost tokens.
fn collapse_whitespace(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut pending_newlines = 0usize;
    let mut pending_space = false;
    for ch in s.chars() {
        if ch == '\n' {
            pending_newlines += 1;
            pending_space = false;
            continue;
        }
        if ch.is_whitespace() {
            pending_space = true;
            continue;
        }
        if !out.is_empty() {
            if pending_newlines > 0 {
                // Keep at most one blank line
                out.push('\n');
                if pending_newlines > 1 {
                    out.push('\n');
                }
            } else if pending_space {
                out.push(' ');
            }
        }
        pending_newlines = 0;
        pending_space = false;
        out.push(ch);
    }
    out.trim().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    struct AllowLoopback;
    impl AddressGate for AllowLoopback {
        fn check<'a>(
            &'a self,
            _url: &'a reqwest::Url,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), UrlRejected>> + Send + 'a>>
        {
            Box::pin(async { Ok(()) })
        }
    }
    use std::sync::{Arc, Mutex};

    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }

    // ── SSRF criterion ──

    #[test]
    fn loopback_and_private_ranges_are_refused() {
        for s in [
            "127.0.0.1",
            "127.9.9.9",
            "10.0.0.1",
            "172.16.5.4",
            "192.168.1.1",
            "169.254.169.254", // cloud instance credentials live here
            "0.0.0.0",
            "100.64.0.1",
            "::1",
            "fc00::1",
            "fe80::1",
        ] {
            assert!(address_is_forbidden(ip(s)), "{s} should be refused");
        }
    }

    #[test]
    fn public_addresses_are_allowed() {
        for s in ["1.1.1.1", "8.8.8.8", "20.205.243.166", "2606:4700::1"] {
            assert!(!address_is_forbidden(ip(s)), "{s} should not be refused");
        }
    }

    #[test]
    fn an_ipv4_mapped_ipv6_address_is_judged_by_the_inner_address() {
        // The cheapest bypass: `[::ffff:127.0.0.1]` looks nothing like
        // loopback at the string layer, so a literal check would allow it
        assert!(address_is_forbidden(ip("::ffff:127.0.0.1")));
        assert!(address_is_forbidden(ip("::ffff:10.0.0.1")));
        assert!(address_is_forbidden(ip("::ffff:169.254.169.254")));
        // A mapped public address should still be allowed
        assert!(!address_is_forbidden(ip("::ffff:1.1.1.1")));
    }

    #[tokio::test]
    async fn a_non_http_scheme_is_refused() {
        for u in ["file:///etc/passwd", "ftp://example.com/x", "gopher://x/"] {
            let url = reqwest::Url::parse(u).unwrap();
            assert!(
                matches!(check_url(&url).await, Err(UrlRejected::Scheme(_))),
                "{u} should be refused for its scheme"
            );
        }
    }

    #[tokio::test]
    async fn a_literal_private_host_is_refused_without_asking_dns() {
        // IP literals are judged directly, without a lookup — some platforms
        // resolve unusual spellings in surprising ways
        for u in [
            "http://127.0.0.1/",
            "http://169.254.169.254/latest/meta-data/",
        ] {
            let url = reqwest::Url::parse(u).unwrap();
            assert!(
                matches!(check_url(&url).await, Err(UrlRejected::PrivateAddress(_))),
                "{u} should be refused"
            );
        }
    }

    #[test]
    fn the_refusal_says_why_and_offers_no_approval_path() {
        // Same stance as the permission layer: internal addresses get no
        // approval path — the user does not really know what sits behind
        // that address, so asking them to approve is asking them to take
        // responsibility for an invisible target
        let msg = UrlRejected::PrivateAddress(ip("169.254.169.254")).to_string();
        assert!(msg.contains("169.254.169.254"), "{msg}");
        assert!(
            msg.contains("credentials"),
            "must say what the risk is: {msg}"
        );
        assert!(msg.contains("no approval path"), "{msg}");
    }

    // ── HTML extraction ──

    #[test]
    fn script_and_style_bodies_are_dropped_entirely() {
        let html = "<p>body text</p><script>var secret = 'x'; alert(1)</script><style>.a{color:red}</style><p>and more</p>";
        let text = html_to_text(html);
        assert!(text.contains("body text"), "{text}");
        assert!(text.contains("and more"), "{text}");
        assert!(
            !text.contains("secret"),
            "script body should not enter the text: {text}"
        );
        assert!(
            !text.contains("color:red"),
            "style body should not enter the text: {text}"
        );
    }

    #[test]
    fn comments_are_dropped() {
        let text = html_to_text("<div>before<!-- this should not appear -->after</div>");
        assert!(text.contains("before") && text.contains("after"), "{text}");
        assert!(!text.contains("should not appear"), "{text}");
    }

    #[test]
    fn block_tags_become_line_breaks_so_text_does_not_run_together() {
        // Without a line break, adjacent blocks glue into one word the model has never seen
        let text = html_to_text("<div>first paragraph</div><div>second paragraph</div>");
        assert!(
            text.contains("first paragraph\nsecond paragraph"),
            "block tags should insert a line break: {text:?}"
        );
    }

    #[test]
    fn an_ampersand_followed_by_multibyte_text_does_not_panic() {
        // Regression: `&s[..12]` **panics** when byte 12 sits inside a
        // multi-byte character. Easy to hit in CJK — and this project is
        // panic = "abort", so one out-of-bounds slice takes the process with it
        for s in ["&中文实体在这儿", "a & 中文", "&é&é&é&é&é", "&"] {
            let _ = html_to_text(&format!("<p>{s}</p>"));
        }
        assert!(html_to_text("<p>&amp;中文</p>").contains("&中文"));
    }

    #[test]
    fn entities_are_decoded() {
        let text = html_to_text("<p>a &amp; b &lt;tag&gt; &quot;q&quot; &#39;s&#39; &#x4e2d;</p>");
        assert!(text.contains("a & b <tag> \"q\" 's' 中"), "{text}");
    }

    #[test]
    fn a_bare_ampersand_survives() {
        // A `&` that is not an entity must stay, or "AT&T" becomes "AT"
        let text = html_to_text("<p>AT&T and R&D</p>");
        assert!(text.contains("AT&T") && text.contains("R&D"), "{text}");
    }

    #[test]
    fn whitespace_is_collapsed_but_paragraphs_survive() {
        let text = html_to_text("<p>a   b\n\n\n   c</p><p>d</p>");
        assert!(
            text.contains("a b c"),
            "inline whitespace should collapse to one space: {text:?}"
        );
        assert!(
            text.contains("c\nd"),
            "paragraphs should keep a line break: {text:?}"
        );
    }

    #[test]
    fn an_unterminated_tag_does_not_hang_or_panic() {
        // Truncated pages are common (half a fetch, a cut stream). The parser must not crash or loop
        assert_eq!(html_to_text("<p>unclosed tag").trim(), "unclosed tag");
        assert_eq!(html_to_text("<script>unclosed").trim(), "");
    }

    // ── encoding ──

    #[test]
    fn utf8_decodes_normally() {
        assert!(decode("中文".as_bytes(), "text/html").is_ok());
    }

    #[test]
    fn a_non_utf8_page_reports_its_declared_encoding_instead_of_mojibake() {
        // reqwest in this workspace has no charset feature, so `text()` goes
        // through from_utf8_lossy — turning GBK into a screen of U+FFFD
        // **without erroring**. We must stop and say what the charset is
        let gbk = [0xd6, 0xd0, 0xce, 0xc4]; // GBK bytes of the same two CJK characters as the UTF-8 test above
        let err = decode(&gbk, "text/html; charset=gbk").unwrap_err();
        let shown = err.to_string();
        match err {
            FetchError::Encoding { declared } => assert_eq!(declared, "gbk"),
            other => panic!("should be an encoding error, got {other:?}"),
        }
        assert!(shown.contains("gbk"), "{shown}");
    }

    #[test]
    fn the_charset_is_also_found_in_the_meta_tag() {
        // Many sites do not put charset in the response header, only in the page
        let html = br#"<html><head><meta charset="gb2312"><title>x</title></head>"#.to_vec();
        let mut bytes = html.clone();
        bytes.extend_from_slice(&[0xd6, 0xd0]); // illegal UTF-8 so we take the error branch
        let err = decode(&bytes, "text/html").unwrap_err();
        match err {
            FetchError::Encoding { declared } => assert_eq!(declared, "gb2312"),
            other => panic!("should be an encoding error, got {other:?}"),
        }
    }

    // ── fetch path (local test server) ──

    /// An HTTP server that answers from a script.
    ///
    /// Hand-written rather than a third-party server crate — same stance as
    /// the one in `modu-provider` (`scripted_server` in `client.rs`).
    /// Returns the bound port; each connection emits the next canned response.
    async fn scripted_server(responses: Vec<String>) -> (u16, Arc<Mutex<Vec<String>>>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let seen: Arc<Mutex<Vec<String>>> = Default::default();
        let seen2 = seen.clone();
        tokio::spawn(async move {
            for resp in responses {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = [0u8; 4096];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                seen2
                    .lock()
                    .unwrap()
                    .push(String::from_utf8_lossy(&buf[..n]).to_string());
                let _ = sock.write_all(resp.as_bytes()).await;
                let _ = sock.flush().await;
            }
        });
        (port, seen)
    }

    fn ok_response(body: &str) -> String {
        format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        )
    }

    #[tokio::test]
    async fn a_redirect_into_the_internal_network_is_refused() {
        // The **primary reason** this module exists is this property.
        //
        // The start is a local test server (first hop) that 302s to the
        // cloud-metadata address. If admission only ran on the first hop,
        // this hop would reach the internal net — and reqwest auto-follow
        // is already off, so the only remaining leak is forgetting to
        // check inside the loop.
        let (port, _seen) = scripted_server(vec![
            "HTTP/1.1 302 Found\r\nLocation: http://169.254.169.254/latest/meta-data/\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                .to_string(),
        ])
        .await;

        // Allow local so the first hop actually connects; **but record every
        // URL that is asked about**, so we can assert the second hop went
        // through admission
        let asked: Arc<Mutex<Vec<String>>> = Default::default();
        let asked2 = asked.clone();
        struct Record(Arc<Mutex<Vec<String>>>);
        impl AddressGate for Record {
            fn check<'a>(
                &'a self,
                url: &'a reqwest::Url,
            ) -> std::pin::Pin<
                Box<dyn std::future::Future<Output = Result<(), UrlRejected>> + Send + 'a>,
            > {
                self.0.lock().unwrap().push(url.to_string());
                Box::pin(async { Ok(()) })
            }
        }

        let _ = fetch_gated(
            &format!("http://127.0.0.1:{port}/"),
            Duration::from_secs(5),
            &Record(asked2),
        )
        .await;

        let asked = asked.lock().unwrap().clone();
        assert!(
            asked.iter().any(|u| u.contains("169.254.169.254")),
            "the redirect target was not run through admission — a 302 would reach the internal net. actually checked: {asked:?}"
        );
    }

    #[tokio::test]
    async fn the_address_check_happens_before_any_connection() {
        // The converse: when the start is already internal, **no connection
        // should be made**. If the check sits after the connect, the server
        // would see a request — too late
        let (port, seen) = scripted_server(vec![ok_response("<p>should not be read</p>")]).await;

        let err = fetch(&format!("http://127.0.0.1:{port}/"), Duration::from_secs(5))
            .await
            .unwrap_err();
        assert!(matches!(err, FetchError::Rejected(_)), "actual {err:?}");
        // Give the server a moment to bookkeep, then assert it received nothing
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert!(
            seen.lock().unwrap().is_empty(),
            "a refused request still connected to the server — admission sat after the connect"
        );
    }

    #[tokio::test]
    async fn a_hostname_that_resolves_to_loopback_is_refused_too() {
        // `localhost` is not an IP literal, so it takes the resolve path.
        // A string-only implementation would allow it here
        let url = reqwest::Url::parse("http://localhost:9/").unwrap();
        assert!(
            matches!(check_url(&url).await, Err(UrlRejected::PrivateAddress(_))),
            "a hostname that resolves to loopback must be blocked too"
        );
    }

    #[tokio::test]
    async fn html_is_extracted_end_to_end() {
        let (port, _seen) = scripted_server(vec![ok_response(
            "<html><head><style>.a{color:red}</style></head><body><h1>Title</h1><script>var x=1</script><p>body &amp; more</p></body></html>",
        )])
        .await;

        // Must allow local here, or we cannot reach the test server
        struct Allow;
        impl AddressGate for Allow {
            fn check<'a>(
                &'a self,
                _url: &'a reqwest::Url,
            ) -> std::pin::Pin<
                Box<dyn std::future::Future<Output = Result<(), UrlRejected>> + Send + 'a>,
            > {
                Box::pin(async { Ok(()) })
            }
        }
        let got = fetch_gated(
            &format!("http://127.0.0.1:{port}/"),
            Duration::from_secs(5),
            &Allow,
        )
        .await
        .unwrap();

        assert_eq!(got.status, 200);
        assert!(got.text.contains("Title"), "{}", got.text);
        assert!(
            got.text.contains("body & more"),
            "entity not decoded: {}",
            got.text
        );
        assert!(
            !got.text.contains("var x"),
            "script not stripped: {}",
            got.text
        );
        assert!(
            !got.text.contains("color:red"),
            "style not stripped: {}",
            got.text
        );
    }

    #[tokio::test]
    async fn gzip_encoded_utf8_page_is_decoded_before_charset_check() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        // A public Python page returned Content-Encoding: gzip despite an
        // identity request. These bytes are a fixed gzip HTML fixture.
        const GZIP_HTML: [u8; 62] = [
            0x1f, 0x8b, 0x08, 0x00, 0x00, 0x00, 0x00, 0x00, 0x02, 0xff, 0xb3, 0xc9, 0x28, 0xc9,
            0xcd, 0xb1, 0xb3, 0x49, 0xca, 0x4f, 0xa9, 0xb4, 0xb3, 0x29, 0xb0, 0x0b, 0xa8, 0x2c,
            0xc9, 0xc8, 0xcf, 0x53, 0x48, 0xaf, 0xca, 0x2c, 0x50, 0x28, 0x48, 0x4c, 0x4f, 0xb5,
            0xd1, 0x2f, 0xb0, 0xb3, 0xd1, 0x87, 0xc8, 0xea, 0x83, 0x95, 0x02, 0x00, 0x25, 0x1e,
            0x0b, 0x42, 0x31, 0x00, 0x00, 0x00,
        ];
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = [0u8; 2048];
            assert!(socket.read(&mut request).await.unwrap() > 0);
            socket
                .write_all(format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Encoding: gzip\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    GZIP_HTML.len()
                ).as_bytes())
                .await
                .unwrap();
            socket.write_all(&GZIP_HTML).await.unwrap();
        });
        let got = fetch_gated(
            &format!("http://127.0.0.1:{port}/"),
            Duration::from_secs(2),
            &AllowLoopback,
        )
        .await
        .unwrap();
        assert!(got.text.contains("Python gzip page"), "{}", got.text);
        server.await.unwrap();
    }

    #[tokio::test]
    async fn fetch_deadline_covers_a_stalled_body() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = [0u8; 2048];
            assert!(socket.read(&mut request).await.unwrap() > 0);
            socket
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 100\r\nConnection: close\r\n\r\nhello")
                .await
                .unwrap();
            tokio::time::sleep(Duration::from_millis(250)).await;
        });
        let result = tokio::time::timeout(
            Duration::from_secs(1),
            fetch_gated(
                &format!("http://127.0.0.1:{port}/"),
                Duration::from_millis(80),
                &AllowLoopback,
            ),
        )
        .await
        .expect("fetch must finish within the outer test bound");
        assert!(matches!(result, Err(FetchError::Timeout(_))), "{result:?}");
        server.await.unwrap();
    }

    #[tokio::test]
    async fn an_endless_body_is_capped_instead_of_being_buffered() {
        // The far end can stream forever. No cap is a bet with memory — same
        // reason as the bounded read in `exec.rs`: an 8 MB response can push
        // resident memory up, and Modu's budget is 100 concurrent / 1 GB.
        let over = MAX_FETCH_BYTES + 1024;
        let body = "x".repeat(over);
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        );
        let (port, _seen) = scripted_server(vec![resp]).await;

        struct Allow;
        impl AddressGate for Allow {
            fn check<'a>(
                &'a self,
                _url: &'a reqwest::Url,
            ) -> std::pin::Pin<
                Box<dyn std::future::Future<Output = Result<(), UrlRejected>> + Send + 'a>,
            > {
                Box::pin(async { Ok(()) })
            }
        }

        let got = fetch_gated(
            &format!("http://127.0.0.1:{port}/"),
            Duration::from_secs(30),
            &Allow,
        )
        .await
        .unwrap();

        assert!(
            got.truncated,
            "over the cap but not marked truncated — the caller would think they have the whole page"
        );
        assert!(
            got.text.len() <= MAX_FETCH_BYTES,
            "retained body is {} bytes, over the cap {MAX_FETCH_BYTES}",
            got.text.len()
        );
        // The cap itself must be right: keeping only a few bytes would make this tool useless
        assert!(
            got.text.len() > MAX_FETCH_BYTES / 2,
            "retained too little ({} bytes); the cap is wrong",
            got.text.len()
        );
    }

    /// Hit a real endpoint once.
    ///
    /// **Ignored by default**: it depends on the public internet, and putting
    /// it in the regular suite would make it flake. Manual:
    /// `cargo test -p modu-tools -- --ignored live`
    #[tokio::test]
    #[ignore = "needs the public internet"]
    async fn live_fetch_of_a_real_page() {
        let got = fetch("https://rust-lang.org/", Duration::from_secs(30))
            .await
            .expect("a real site should be fetchable");
        assert_eq!(got.status, 200);
        assert!(
            got.text.len() > 100,
            "extracted body is too short: {}",
            got.text.len()
        );
        assert!(
            got.text.to_lowercase().contains("rust"),
            "body does not even contain rust; extraction may be broken: {}",
            &got.text[..got.text.len().min(200)]
        );
    }

    #[test]
    fn looks_like_html_does_not_misfire_on_json() {
        // Treating JSON as HTML and stripping it would eat quotes and
        // brackets — worse than not stripping
        assert!(!looks_like_html("application/json", r#"{"a":"<b>"}"#));
        assert!(looks_like_html("text/html; charset=utf-8", ""));
        assert!(looks_like_html("", "<!DOCTYPE html><html>"));
    }
}
