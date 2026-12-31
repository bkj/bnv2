//! Unified source fetcher for Plane 2 (Knowledge Base).
//!
//! Supports:
//! - `paper`: arXiv (Atom API + PDF), DOI (CSL-JSON + publisher HTML/PDF), direct PDF URLs, local PDFs
//! - `web`: articles and docs converted to clean readable Markdown, plus automatic academic meta detection
//! - `tweet`: X / Twitter posts via oEmbed or page metadata
//! - `file`: local files with size cap and text extraction
//!
//! Security:
//! - Every remote URL and redirect hop is checked with [`is_safe_remote_url`] (plus resolved IP
//!   verification in [`UreqClient`]) to block SSRF against loopback, RFC1918 private networks,
//!   link-local / cloud metadata endpoints, and non-HTTP(S) schemes.
//! - Both network responses and local files are strictly capped at [`MAX_FETCH_BYTES`] (100 MB).

use std::io::Read;
use std::net::{IpAddr, Ipv4Addr, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::time::Duration;

use quick_xml::Reader;
use quick_xml::events::Event;
use regex::Regex;
use scraper::{ElementRef, Html, Node, Selector};
use serde_json::Value;
use url::{Host, Url};

use crate::error::{BnError, Result};
use crate::kb::model::SourceKind;
use crate::tasks::model::{clean_line, clean_text};

/// Hard cap on downloaded response bodies and local file reads (100 MB).
pub const MAX_FETCH_BYTES: usize = 100_000_000;

const MAX_REDIRECTS: usize = 10;

/// Raw HTTP response returned by an [`HttpClient`].
#[derive(Debug, Clone)]
pub struct HttpReply {
    pub url: String,
    pub content_type: String,
    pub body: Vec<u8>,
}

/// Injectable HTTP client trait so all fetch flows are 100% unit-testable offline.
pub trait HttpClient {
    fn get(&self, url: &str, accept: &str) -> std::result::Result<HttpReply, String>;
}

/// Production HTTP client backed by `ureq` with 20s timeout, cookies, SSRF-checked
/// redirects, `User-Agent: bn`, and [`MAX_FETCH_BYTES`] body cap.
pub struct UreqClient;

impl HttpClient for UreqClient {
    fn get(&self, url: &str, accept: &str) -> std::result::Result<HttpReply, String> {
        let agent = ureq::AgentBuilder::new()
            .timeout(Duration::from_secs(20))
            .user_agent("bn")
            .redirects(0)
            .build();

        let mut current = url.to_string();
        for _ in 0..=MAX_REDIRECTS {
            let parsed = is_safe_remote_url(&current).map_err(|e| e.to_string())?;
            check_resolved_ips(&parsed)?;

            let resp = match agent.get(parsed.as_str()).set("Accept", accept).call() {
                Ok(r) => r,
                Err(ureq::Error::Status(code, _)) => {
                    return Err(format!("HTTP {code}"));
                }
                Err(ureq::Error::Transport(err)) => {
                    return Err(format!("network error: {err}"));
                }
            };

            let status = resp.status();
            if matches!(status, 301 | 302 | 303 | 307 | 308) {
                if let Some(loc) = resp.header("location") {
                    let next = parsed
                        .join(loc)
                        .map_err(|e| format!("invalid redirect URL: {e}"))?;
                    current = next.to_string();
                    continue;
                }
            }

            if let Some(len_str) = resp.header("content-length") {
                if let Ok(len) = len_str.trim().parse::<usize>() {
                    if len > MAX_FETCH_BYTES {
                        return Err(format!(
                            "response size ({len} bytes) exceeds {MAX_FETCH_BYTES} byte limit"
                        ));
                    }
                }
            }

            let final_url = resp.get_url().to_string();
            let content_type = resp.header("content-type").unwrap_or("").to_string();

            let mut reader = resp.into_reader().take((MAX_FETCH_BYTES + 1) as u64);
            let mut body = Vec::new();
            reader
                .read_to_end(&mut body)
                .map_err(|e| format!("failed reading response body: {e}"))?;
            if body.len() > MAX_FETCH_BYTES {
                return Err(format!(
                    "response exceeds {MAX_FETCH_BYTES} byte limit"
                ));
            }

            return Ok(HttpReply {
                url: final_url,
                content_type,
                body,
            });
        }

        Err(format!("too many redirects (>{MAX_REDIRECTS})"))
    }
}

/// Classification of a raw user source input.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Identified {
    Arxiv(String),
    Doi(String, String),
    Tweet(String),
    PdfUrl(String),
    Web(String),
    LocalFile(PathBuf),
}

/// Normalized metadata and extracted content produced by fetching a source.
#[derive(Debug, Clone, Default)]
pub struct FetchedSource {
    pub kind: SourceKind,
    pub source: String,
    pub title: String,
    pub authors: Vec<String>,
    pub year: Option<i32>,
    pub venue: Option<String>,
    pub url: Option<String>,
    pub doi: Option<String>,
    pub arxiv: Option<String>,
    pub abstract_text: Option<String>,
    pub raw_bytes: Option<Vec<u8>>,
    pub raw_ext: Option<String>,
    pub extracted_text: Option<String>,
    pub local_path: Option<PathBuf>,
    pub trouble: Vec<String>,
}

// --- Static regexes ---

static ARXIV_NEW_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(\d{4}\.\d{4,5}(?:v\d+)?)$").unwrap());
static ARXIV_OLD_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^([a-z-]+(?:\.[A-Z]{2})?/\d{7}(?:v\d+)?)$").unwrap());
static ARXIV_URL_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)^/(?:abs|pdf|html|e-print|src)/((?:\d{4}\.\d{4,5}|[a-z-]+(?:\.[a-z]{2})?/\d{7})(?:v\d+)?)(?:\.pdf)?/?$",
    )
    .unwrap()
});
static BARE_DOI_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(10\.\d{4,9}/\S+)$").unwrap());
static URL_DOI_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(?:^/|/doi/(?:abs/|full/|pdf/|epdf/|pdfdirect/)?)(10\.\d{4,9}/[^\s?#]+)")
        .unwrap()
});
static TWEET_PATH_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^/([^/]+)/status(?:es)?/(\d+)").unwrap());
static SCHEME_PREFIX_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[a-zA-Z][a-zA-Z0-9+.-]*:").unwrap());
static YEAR_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\b(19\d{2}|20\d{2})\b").unwrap());
static CHARSET_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"(?i)charset\s*=\s*["']?([a-z0-9._-]+)"#).unwrap());
static XML_TAG_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"<[^>]+>").unwrap());

/// Validate that a remote URL is safe to fetch (SSRF protection).
///
/// Rejects:
/// - non-`http`/`https` schemes (e.g. `file://`, `ftp://`, `gopher://`, `javascript:`)
/// - `localhost`, `*.localhost`, `*.local`, `*.internal`, `metadata.google.internal`
/// - loopback (`127.0.0.0/8`, `::1`), private RFC1918 (`10/8`, `172.16/12`, `192.168/16`),
///   link-local (`169.254/16`, `fe80::/10`), CGNAT (`100.64/10`), unique local (`fc00::/7`),
///   unspecified (`0.0.0.0`, `::`), multicast, broadcast, and IPv4-mapped IPv6 equivalents.
pub fn is_safe_remote_url(raw: &str) -> Result<Url> {
    let trimmed = raw.trim();
    let parsed = Url::parse(trimmed)
        .map_err(|e| BnError::invalid(format!("invalid URL “{trimmed}”: {e}")))?;

    match parsed.scheme() {
        "http" | "https" => {}
        other => {
            return Err(BnError::invalid(format!(
                "refusing non-HTTP(S) URL scheme “{other}”"
            )));
        }
    }

    let host = parsed
        .host()
        .ok_or_else(|| BnError::invalid(format!("URL “{trimmed}” has no host")))?;

    match host {
        Host::Domain(domain) => {
            let lower = domain.trim_end_matches('.').to_ascii_lowercase();
            if lower.is_empty()
                || lower == "localhost"
                || lower.ends_with(".localhost")
                || lower.ends_with(".local")
                || lower.ends_with(".internal")
                || lower == "ip6-localhost"
                || lower == "ip6-loopback"
            {
                return Err(BnError::invalid(format!(
                    "refusing to fetch local/internal host “{domain}”"
                )));
            }
            if let Ok(ip) = lower.parse::<IpAddr>() {
                if is_blocked_ip(ip) {
                    return Err(BnError::invalid(format!(
                        "refusing to fetch blocked IP address “{ip}”"
                    )));
                }
            }
        }
        Host::Ipv4(v4) => {
            if is_blocked_ip(IpAddr::V4(v4)) {
                return Err(BnError::invalid(format!(
                    "refusing to fetch blocked IPv4 address “{v4}”"
                )));
            }
        }
        Host::Ipv6(v6) => {
            if is_blocked_ip(IpAddr::V6(v6)) {
                return Err(BnError::invalid(format!(
                    "refusing to fetch blocked IPv6 address “{v6}”"
                )));
            }
        }
    }

    Ok(parsed)
}

fn is_blocked_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let oct = v4.octets();
            let is_cgnat = oct[0] == 100 && (oct[1] & 0b1100_0000) == 64;
            let is_zero_net = oct[0] == 0;
            v4.is_loopback()
                || v4.is_private()
                || v4.is_link_local()
                || v4.is_unspecified()
                || v4.is_broadcast()
                || v4.is_multicast()
                || is_cgnat
                || is_zero_net
        }
        IpAddr::V6(v6) => {
            let segs = v6.segments();
            // IPv4-mapped IPv6 ::ffff:a.b.c.d
            if segs[0..5] == [0, 0, 0, 0, 0] && segs[5] == 0xffff {
                let v4 = Ipv4Addr::new(
                    (segs[6] >> 8) as u8,
                    (segs[6] & 0xff) as u8,
                    (segs[7] >> 8) as u8,
                    (segs[7] & 0xff) as u8,
                );
                return is_blocked_ip(IpAddr::V4(v4));
            }
            // Deprecated IPv4-compatible IPv6 ::a.b.c.d (excluding :: and ::1)
            if segs[0..6] == [0, 0, 0, 0, 0, 0] && (segs[6] != 0 || segs[7] > 1) {
                let v4 = Ipv4Addr::new(
                    (segs[6] >> 8) as u8,
                    (segs[6] & 0xff) as u8,
                    (segs[7] >> 8) as u8,
                    (segs[7] & 0xff) as u8,
                );
                return is_blocked_ip(IpAddr::V4(v4));
            }
            let is_unique_local = (segs[0] & 0xfe00) == 0xfc00;
            let is_link_local = (segs[0] & 0xffc0) == 0xfe80;
            let is_site_local = (segs[0] & 0xffc0) == 0xfec0;
            v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || is_unique_local
                || is_link_local
                || is_site_local
        }
    }
}

fn check_resolved_ips(url: &Url) -> std::result::Result<(), String> {
    let host = match url.host_str() {
        Some(h) => h,
        None => return Err("URL has no host".to_string()),
    };
    let port = url.port_or_known_default().unwrap_or(80);
    let addrs = (host, port)
        .to_socket_addrs()
        .map_err(|e| format!("DNS resolution failed for {host}: {e}"))?;
    let mut count = 0usize;
    for addr in addrs {
        count += 1;
        if is_blocked_ip(addr.ip()) {
            return Err(format!(
                "refusing to connect to blocked IP {} resolved from {host}",
                addr.ip()
            ));
        }
    }
    if count == 0 {
        return Err(format!("DNS returned no addresses for {host}"));
    }
    Ok(())
}

/// Classify a raw user source string into arXiv, DOI, Tweet, PDF URL, Web URL, or LocalFile.
pub fn identify(source: &str) -> Result<Identified> {
    let raw = source.trim();
    if raw.is_empty() {
        return Err(BnError::invalid("source is empty"));
    }

    // 1. file:// URL
    if raw
        .get(..7)
        .is_some_and(|p| p.eq_ignore_ascii_case("file://"))
    {
        let parsed = Url::parse(raw)
            .map_err(|e| BnError::invalid(format!("invalid file URL “{raw}”: {e}")))?;
        let path = parsed
            .to_file_path()
            .map_err(|()| BnError::invalid(format!("cannot convert “{raw}” to a local path")))?;
        return Ok(Identified::LocalFile(path));
    }

    // 2. Explicit local path syntax, existing file on disk, or bare local document filename
    if looks_like_local_path(raw)
        || (!SCHEME_PREFIX_RE.is_match(raw) && Path::new(raw).exists())
        || looks_like_bare_local_doc(raw)
    {
        return Ok(Identified::LocalFile(expand_tilde(raw)));
    }

    // 3. Explicit arxiv: prefix
    if raw
        .get(..6)
        .is_some_and(|p| p.eq_ignore_ascii_case("arxiv:"))
    {
        let id = raw[6..].trim().trim_end_matches(".pdf");
        if ARXIV_NEW_RE.is_match(id) || ARXIV_OLD_RE.is_match(id) {
            return Ok(Identified::Arxiv(id.to_string()));
        }
        return Err(BnError::invalid(format!("unrecognized arXiv id “{raw}”")));
    }

    // 4. Bare arXiv ID
    if let Some(cap) = ARXIV_NEW_RE.captures(raw) {
        return Ok(Identified::Arxiv(cap[1].to_string()));
    }
    if let Some(cap) = ARXIV_OLD_RE.captures(raw) {
        return Ok(Identified::Arxiv(cap[1].to_string()));
    }

    // 5. Explicit doi: prefix or bare DOI
    if raw
        .get(..4)
        .is_some_and(|p| p.eq_ignore_ascii_case("doi:"))
    {
        let doi = clean_doi(raw[4..].trim());
        if BARE_DOI_RE.is_match(&doi) {
            let url = format!("https://doi.org/{doi}");
            return Ok(Identified::Doi(doi, url));
        }
        return Err(BnError::invalid(format!("unrecognized DOI “{raw}”")));
    }
    if BARE_DOI_RE.is_match(raw) {
        let doi = clean_doi(raw);
        let url = format!("https://doi.org/{doi}");
        return Ok(Identified::Doi(doi, url));
    }

    // 6. URL handling (http/https or bare host/path)
    let candidate_url = if SCHEME_PREFIX_RE.is_match(raw) {
        raw.to_string()
    } else if raw.contains('.') && !raw.contains(char::is_whitespace) {
        format!("https://{raw}")
    } else {
        return Err(BnError::invalid(format!(
            "cannot identify source “{raw}” as a URL, DOI, arXiv ID, or local file"
        )));
    };

    let parsed = Url::parse(&candidate_url)
        .map_err(|e| BnError::invalid(format!("invalid URL “{raw}”: {e}")))?;

    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(BnError::invalid(format!(
            "unsupported URL scheme “{}”",
            parsed.scheme()
        )));
    }

    classify_url(&parsed)
}

fn classify_url(parsed: &Url) -> Result<Identified> {
    let host = parsed
        .host_str()
        .unwrap_or("")
        .to_ascii_lowercase();
    let path = parsed.path();
    let full = parsed.as_str().to_string();

    // arXiv hosts
    if host == "arxiv.org"
        || host.ends_with(".arxiv.org")
        || host == "ar5iv.org"
        || host.ends_with(".ar5iv.org")
    {
        if let Some(cap) = ARXIV_URL_RE.captures(path) {
            return Ok(Identified::Arxiv(cap[1].to_string()));
        }
    }

    // X / Twitter hosts
    if matches!(
        host.as_str(),
        "x.com"
            | "www.x.com"
            | "mobile.x.com"
            | "twitter.com"
            | "www.twitter.com"
            | "mobile.twitter.com"
            | "fxtwitter.com"
            | "vxtwitter.com"
    ) && (TWEET_PATH_RE.is_match(path) || path.contains("/status/"))
    {
        return Ok(Identified::Tweet(full));
    }

    // DOI hosts (doi.org / dx.doi.org)
    if host == "doi.org" || host == "dx.doi.org" {
        let stripped = clean_doi(path.trim_start_matches('/'));
        if BARE_DOI_RE.is_match(&stripped) {
            return Ok(Identified::Doi(stripped, full));
        }
    }

    // Publisher URLs embedding `/doi/10.xxxx/...`
    if path.to_ascii_lowercase().contains("/doi/") {
        if let Some(cap) = URL_DOI_RE.captures(path) {
            let doi = clean_doi(&cap[1]);
            if BARE_DOI_RE.is_match(&doi) {
                return Ok(Identified::Doi(doi, full));
            }
        }
    }

    // Direct PDF URLs
    let lower_path = path.to_ascii_lowercase();
    if lower_path.ends_with(".pdf")
        || (host == "openreview.net" && lower_path == "/pdf")
    {
        return Ok(Identified::PdfUrl(full));
    }

    Ok(Identified::Web(full))
}

fn looks_like_local_path(raw: &str) -> bool {
    raw.starts_with('/')
        || raw.starts_with("~/")
        || raw.starts_with("./")
        || raw.starts_with("../")
        || raw == "~"
}

fn looks_like_bare_local_doc(raw: &str) -> bool {
    if SCHEME_PREFIX_RE.is_match(raw) || raw.contains('/') || raw.contains('\\') {
        return false;
    }
    let Some((_, ext)) = raw.rsplit_once('.') else {
        return false;
    };
    matches!(
        ext.to_ascii_lowercase().as_str(),
        "pdf" | "md" | "txt" | "tex" | "bib" | "csv" | "json" | "yaml" | "yml" | "toml"
    )
}

fn expand_tilde(raw: &str) -> PathBuf {
    if raw == "~" {
        return dirs::home_dir().unwrap_or_else(|| PathBuf::from(raw));
    }
    if let Some(rest) = raw.strip_prefix("~/") {
        if let Some(home) = dirs::home_dir() {
            return home.join(rest);
        }
    }
    PathBuf::from(raw)
}

fn clean_doi(raw: &str) -> String {
    let trimmed = raw
        .trim()
        .trim_end_matches(|c: char| matches!(c, '.' | ',' | ';' | ')' | ']'));
    // Strip common publisher suffixes on /doi/ URLs (UTF-8 char-boundary safe).
    for suffix in ["/full", "/abstract", "/pdf", "/epdf"] {
        if trimmed.len() > suffix.len() {
            let split = trimmed.len() - suffix.len();
            if trimmed
                .get(split..)
                .is_some_and(|tail| tail.eq_ignore_ascii_case(suffix))
            {
                return trimmed[..split].to_string();
            }
        }
    }
    trimmed.to_string()
}

/// Produce an instant offline stub without touching the network or reading file bytes.
pub fn unfetched(source: &str, kind_override: Option<SourceKind>) -> Result<FetchedSource> {
    let identified = identify(source)?;
    let mut out = FetchedSource {
        source: source.trim().to_string(),
        ..FetchedSource::default()
    };

    match identified {
        Identified::Arxiv(id) => {
            out.kind = kind_override.unwrap_or(SourceKind::Paper);
            out.title = format!("arXiv:{id}");
            out.url = Some(format!("https://arxiv.org/abs/{id}"));
            out.arxiv = Some(id);
        }
        Identified::Doi(doi, url) => {
            out.kind = kind_override.unwrap_or(SourceKind::Paper);
            out.title = doi.clone();
            out.doi = Some(doi);
            out.url = Some(url);
        }
        Identified::Tweet(url) => {
            out.kind = kind_override.unwrap_or(SourceKind::Tweet);
            out.title = fallback_tweet_title(&url);
            out.url = Some(url);
        }
        Identified::PdfUrl(url) => {
            out.kind = kind_override.unwrap_or(SourceKind::Paper);
            out.title = fallback_url_title(&url);
            out.url = Some(url);
            out.raw_ext = Some("pdf".into());
        }
        Identified::Web(url) => {
            out.kind = kind_override.unwrap_or(SourceKind::Web);
            out.title = fallback_url_title(&url);
            out.url = Some(url);
        }
        Identified::LocalFile(path) => {
            let ext = path
                .extension()
                .and_then(|e| e.to_str())
                .map(|e| e.to_ascii_lowercase());
            out.kind = kind_override.unwrap_or_else(|| {
                if ext.as_deref() == Some("pdf") {
                    SourceKind::Paper
                } else {
                    SourceKind::File
                }
            });
            out.title = path
                .file_stem()
                .and_then(|s| s.to_str())
                .map(clean_line)
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| path.display().to_string());
            out.raw_ext = ext.filter(|e| !e.is_empty());
            out.local_path = Some(path);
        }
    }

    Ok(out)
}

/// Fetch a source using the production [`UreqClient`].
pub fn fetch(source: &str, kind_override: Option<SourceKind>) -> Result<FetchedSource> {
    fetch_with(source, kind_override, &UreqClient)
}

/// Fetch a source using an injected [`HttpClient`].
pub fn fetch_with(
    source: &str,
    kind_override: Option<SourceKind>,
    client: &dyn HttpClient,
) -> Result<FetchedSource> {
    let identified = identify(source)?;
    match identified {
        Identified::Arxiv(id) => fetch_arxiv(source, &id, kind_override, client),
        Identified::Doi(doi, url) => fetch_doi(source, &doi, &url, kind_override, client),
        Identified::Tweet(url) => fetch_tweet(source, &url, kind_override, client),
        Identified::PdfUrl(url) => fetch_pdf_url(source, &url, kind_override, client),
        Identified::Web(url) => fetch_web(source, &url, kind_override, client),
        Identified::LocalFile(path) => fetch_local_file(source, &path, kind_override),
    }
}

// --- Fetch implementations ---

fn safe_get(client: &dyn HttpClient, url: &str, accept: &str) -> Result<HttpReply> {
    let parsed = is_safe_remote_url(url)?;
    client
        .get(parsed.as_str(), accept)
        .map_err(|e| BnError::kb(format!("fetch failed for {url}: {e}")))
}

fn fetch_arxiv(
    raw_source: &str,
    arxiv_id: &str,
    kind_override: Option<SourceKind>,
    client: &dyn HttpClient,
) -> Result<FetchedSource> {
    let mut out = FetchedSource {
        kind: kind_override.unwrap_or(SourceKind::Paper),
        source: raw_source.trim().to_string(),
        title: format!("arXiv:{arxiv_id}"),
        url: Some(format!("https://arxiv.org/abs/{arxiv_id}")),
        arxiv: Some(arxiv_id.to_string()),
        ..FetchedSource::default()
    };

    let api_url = format!("https://export.arxiv.org/api/query?id_list={arxiv_id}");
    let mut pdf_url = format!("https://arxiv.org/pdf/{arxiv_id}.pdf");

    match safe_get(client, &api_url, "application/atom+xml, application/xml, */*") {
        Ok(reply) => {
            let xml = decode_bytes(&reply.body, &reply.content_type);
            if let Some(meta) = parse_arxiv_atom(&xml) {
                if !meta.title.is_empty() {
                    out.title = meta.title;
                }
                if !meta.authors.is_empty() {
                    out.authors = meta.authors;
                }
                if meta.year.is_some() {
                    out.year = meta.year;
                }
                if meta.venue.is_some() {
                    out.venue = meta.venue;
                }
                if meta.doi.is_some() {
                    out.doi = meta.doi;
                }
                if meta.abstract_text.is_some() {
                    out.abstract_text = meta.abstract_text;
                }
                if let Some(link) = meta.pdf_url {
                    pdf_url = link;
                }
            } else {
                out.trouble
                    .push(format!("arXiv API returned no entry for {arxiv_id}"));
            }
        }
        Err(err) => {
            out.trouble
                .push(format!("could not fetch arXiv metadata: {err}"));
        }
    }

    try_attach_pdf(&mut out, &pdf_url, client);
    Ok(out)
}

fn fetch_doi(
    raw_source: &str,
    doi: &str,
    orig_url: &str,
    kind_override: Option<SourceKind>,
    client: &dyn HttpClient,
) -> Result<FetchedSource> {
    // Validate original URL if it isn't the synthesized doi.org link
    let _ = is_safe_remote_url(orig_url)?;

    let mut out = FetchedSource {
        kind: kind_override.unwrap_or(SourceKind::Paper),
        source: raw_source.trim().to_string(),
        title: doi.to_string(),
        url: Some(orig_url.to_string()),
        doi: Some(doi.to_string()),
        ..FetchedSource::default()
    };

    let doi_url = format!("https://doi.org/{doi}");
    let mut csl_pdf_url: Option<String> = None;

    match safe_get(
        client,
        &doi_url,
        "application/vnd.citationstyles.csl+json, application/json",
    ) {
        Ok(reply) => {
            if let Ok(json) = serde_json::from_slice::<Value>(&reply.body) {
                apply_csl_json(&mut out, &json, &mut csl_pdf_url);
            }
        }
        Err(err) => {
            out.trouble
                .push(format!("could not fetch DOI metadata for {doi}: {err}"));
        }
    }

    // If we already have a PDF link from CSL-JSON, try fetching it first.
    if let Some(pdf_url) = csl_pdf_url {
        try_attach_pdf(&mut out, &pdf_url, client);
    }

    // If no PDF yet, try fetching the landing page (publisher URL or doi.org) for HTML meta + PDF link.
    if out.raw_bytes.is_none() {
        let landing = out.url.clone().unwrap_or_else(|| orig_url.to_string());
        match safe_get(
            client,
            &landing,
            "text/html, application/xhtml+xml, application/pdf, */*",
        ) {
            Ok(reply) => {
                if looks_like_pdf(&reply) {
                    ingest_pdf_bytes(&mut out, reply.body);
                } else {
                    let html = decode_bytes(&reply.body, &reply.content_type);
                    let meta = parse_html_meta(&html, &reply.url);
                    merge_html_meta(&mut out, &meta, false);
                    if let Some(pdf_url) = meta.pdf_url {
                        try_attach_pdf(&mut out, &pdf_url, client);
                    } else if looks_like_bot_block(&html) {
                        let host = url_host(&reply.url);
                        out.trouble.push(format!(
                            "{host} does not let programs in, so the PDF is missing"
                        ));
                    }
                }
            }
            Err(err) => {
                let host = url_host(&landing);
                if is_blocked_http_err(&err.to_string()) {
                    out.trouble.push(format!(
                        "{host} does not let programs in, so the PDF is missing"
                    ));
                } else {
                    out.trouble
                        .push(format!("could not fetch landing page at {host}: {err}"));
                }
            }
        }
    }

    Ok(out)
}

fn fetch_pdf_url(
    raw_source: &str,
    pdf_url: &str,
    kind_override: Option<SourceKind>,
    client: &dyn HttpClient,
) -> Result<FetchedSource> {
    let _ = is_safe_remote_url(pdf_url)?;
    let mut out = FetchedSource {
        kind: kind_override.unwrap_or(SourceKind::Paper),
        source: raw_source.trim().to_string(),
        title: fallback_url_title(pdf_url),
        url: Some(pdf_url.to_string()),
        ..FetchedSource::default()
    };

    let reply = safe_get(client, pdf_url, "application/pdf, */*")?;
    out.url = Some(reply.url.clone());

    if looks_like_pdf(&reply) {
        ingest_pdf_bytes(&mut out, reply.body);
    } else {
        let html = decode_bytes(&reply.body, &reply.content_type);
        let meta = parse_html_meta(&html, &reply.url);
        merge_html_meta(&mut out, &meta, false);
        let host = url_host(&reply.url);
        out.trouble.push(format!(
            "{host} returned HTML instead of a PDF (paywall or bot check)"
        ));
    }

    Ok(out)
}

fn fetch_tweet(
    raw_source: &str,
    tweet_url: &str,
    kind_override: Option<SourceKind>,
    client: &dyn HttpClient,
) -> Result<FetchedSource> {
    let parsed = is_safe_remote_url(tweet_url)?;
    let mut out = FetchedSource {
        kind: kind_override.unwrap_or(SourceKind::Tweet),
        source: raw_source.trim().to_string(),
        title: fallback_tweet_title(tweet_url),
        url: Some(tweet_url.to_string()),
        ..FetchedSource::default()
    };

    if let Some(cap) = TWEET_PATH_RE.captures(parsed.path()) {
        let handle = &cap[1];
        if !handle.eq_ignore_ascii_case("i") {
            out.authors.push(format!("@{handle}"));
        }
    }

    // 1. Try Twitter/X oEmbed API (works without auth).
    let oembed_url = Url::parse_with_params(
        "https://publish.twitter.com/oembed",
        &[("url", tweet_url), ("omit_script", "true")],
    )
    .map_err(|e| BnError::invalid(format!("bad oembed URL: {e}")))?;

    let mut populated = false;
    if let Ok(reply) = safe_get(client, oembed_url.as_str(), "application/json") {
        if let Ok(json) = serde_json::from_slice::<Value>(&reply.body) {
            if let Some(author) = json.get("author_name").and_then(Value::as_str) {
                let author = clean_line(author);
                if !author.is_empty() {
                    out.authors = vec![author];
                }
            }
            if let Some(html) = json.get("html").and_then(Value::as_str) {
                let (text, year) = extract_oembed_tweet_text(html);
                if let Some(y) = year {
                    out.year = Some(y);
                }
                if !text.is_empty() {
                    let author_prefix = out
                        .authors
                        .first()
                        .cloned()
                        .unwrap_or_else(|| "Post".to_string());
                    out.title = format!("{author_prefix}: {}", truncate_chars(&text, 90));
                    out.extracted_text = Some(format!(
                        "**{author_prefix}** ({tweet_url})\n\n{text}"
                    ));
                    populated = true;
                }
            }
        }
    }

    // 2. Fallback: fetch the tweet URL directly (e.g. fxtwitter/vxtwitter JSON or OG meta).
    if !populated {
        match safe_get(client, tweet_url, "text/html, application/json, */*") {
            Ok(reply) => {
                if reply.content_type.to_ascii_lowercase().contains("json")
                    || reply.body.first() == Some(&b'{')
                {
                    if let Ok(json) = serde_json::from_slice::<Value>(&reply.body) {
                        apply_tweet_json(&mut out, &json, tweet_url);
                        populated = out.extracted_text.is_some();
                    }
                }
                if !populated {
                    let html = decode_bytes(&reply.body, &reply.content_type);
                    let meta = parse_html_meta(&html, &reply.url);
                    if let Some(desc) = meta.abstract_text.as_deref() {
                        if !desc.is_empty() {
                            let author_prefix = out
                                .authors
                                .first()
                                .cloned()
                                .unwrap_or_else(|| "Post".to_string());
                            out.title = if !meta.title.is_empty() {
                                meta.title.clone()
                            } else {
                                format!("{author_prefix}: {}", truncate_chars(desc, 90))
                            };
                            out.extracted_text = Some(format!(
                                "**{author_prefix}** ({tweet_url})\n\n{desc}"
                            ));
                            populated = true;
                        }
                    } else if !meta.title.is_empty() {
                        out.title = meta.title;
                    }
                }
            }
            Err(err) => {
                out.trouble
                    .push(format!("could not fetch tweet content: {err}"));
            }
        }
    }

    if !populated && out.trouble.is_empty() {
        out.trouble
            .push("X/Twitter did not return tweet text; saved link metadata only".to_string());
    }

    Ok(out)
}

fn fetch_web(
    raw_source: &str,
    web_url: &str,
    kind_override: Option<SourceKind>,
    client: &dyn HttpClient,
) -> Result<FetchedSource> {
    let _ = is_safe_remote_url(web_url)?;
    let reply = safe_get(
        client,
        web_url,
        "text/html, application/xhtml+xml, application/pdf, text/plain, */*",
    )?;

    // Transparently handle URLs that redirect or serve a PDF directly.
    if looks_like_pdf(&reply) {
        let mut out = FetchedSource {
            kind: kind_override.unwrap_or(SourceKind::Paper),
            source: raw_source.trim().to_string(),
            title: fallback_url_title(&reply.url),
            url: Some(reply.url.clone()),
            ..FetchedSource::default()
        };
        ingest_pdf_bytes(&mut out, reply.body);
        return Ok(out);
    }

    let mut out = FetchedSource {
        kind: kind_override.unwrap_or(SourceKind::Web),
        source: raw_source.trim().to_string(),
        title: fallback_url_title(&reply.url),
        url: Some(reply.url.clone()),
        ..FetchedSource::default()
    };

    let lower_ct = reply.content_type.to_ascii_lowercase();
    let decoded = decode_bytes(&reply.body, &reply.content_type);

    if lower_ct.contains("text/plain") || lower_ct.contains("text/markdown") {
        let cleaned = clean_text(&decoded);
        if !cleaned.is_empty() {
            if let Some(first_line) = cleaned.lines().next() {
                let heading = clean_line(first_line.trim_start_matches('#'));
                if !heading.is_empty() {
                    out.title = truncate_chars(&heading, 140);
                }
            }
            out.extracted_text = Some(cleaned);
        }
        return Ok(out);
    }

    let meta = parse_html_meta(&decoded, &reply.url);
    let is_academic = meta.has_citation_meta;
    if is_academic && kind_override.is_none() {
        out.kind = SourceKind::Paper;
    }
    merge_html_meta(&mut out, &meta, true);

    let md = html_to_markdown(&decoded);
    if !md.is_empty() {
        out.extracted_text = Some(md);
    }

    if let Some(pdf_url) = meta.pdf_url {
        try_attach_pdf(&mut out, &pdf_url, client);
    }

    Ok(out)
}

fn fetch_local_file(
    raw_source: &str,
    path: &Path,
    kind_override: Option<SourceKind>,
) -> Result<FetchedSource> {
    let meta = std::fs::metadata(path).map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            BnError::not_found(format!("file not found: {}", path.display()))
        } else {
            BnError::io(format!("cannot read {}: {e}", path.display()))
        }
    })?;

    if !meta.is_file() {
        return Err(BnError::invalid(format!(
            "“{}” is not a regular file",
            path.display()
        )));
    }

    if meta.len() > MAX_FETCH_BYTES as u64 {
        return Err(BnError::invalid(format!(
            "file “{}” ({} bytes) exceeds {MAX_FETCH_BYTES} byte limit",
            path.display(),
            meta.len()
        )));
    }

    let bytes = std::fs::read(path)?;
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .filter(|e| !e.is_empty());

    let is_pdf = ext.as_deref() == Some("pdf") || bytes.starts_with(b"%PDF");
    let stem_title = path
        .file_stem()
        .and_then(|s| s.to_str())
        .map(clean_line)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| path.display().to_string());

    let mut out = FetchedSource {
        kind: kind_override.unwrap_or(if is_pdf {
            SourceKind::Paper
        } else {
            SourceKind::File
        }),
        source: raw_source.trim().to_string(),
        title: stem_title,
        local_path: Some(path.to_path_buf()),
        raw_ext: ext.clone().or_else(|| if is_pdf { Some("pdf".into()) } else { None }),
        ..FetchedSource::default()
    };

    if is_pdf {
        ingest_pdf_bytes(&mut out, bytes);
    } else if matches!(ext.as_deref(), Some("html" | "htm")) {
        let html = decode_bytes(&bytes, "text/html");
        let html_meta = parse_html_meta(&html, "");
        merge_html_meta(&mut out, &html_meta, true);
        let md = html_to_markdown(&html);
        if !md.is_empty() {
            out.extracted_text = Some(md);
        }
        out.raw_bytes = Some(bytes);
    } else if matches!(
        ext.as_deref(),
        Some(
            "md" | "markdown"
                | "txt"
                | "rst"
                | "org"
                | "tex"
                | "csv"
                | "tsv"
                | "json"
                | "yaml"
                | "yml"
                | "toml"
                | "xml"
                | "rs"
                | "py"
                | "js"
                | "ts"
                | "sh"
        )
    ) {
        let text = clean_text(&String::from_utf8_lossy(&bytes));
        if !text.is_empty() {
            out.extracted_text = Some(text);
        }
        out.raw_bytes = Some(bytes);
    } else {
        out.raw_bytes = Some(bytes);
    }

    Ok(out)
}

// --- PDF helpers ---

fn looks_like_pdf(reply: &HttpReply) -> bool {
    reply.body.starts_with(b"%PDF")
        || reply.content_type.to_ascii_lowercase().contains("application/pdf")
}

fn try_attach_pdf(out: &mut FetchedSource, pdf_url: &str, client: &dyn HttpClient) {
    let host = url_host(pdf_url);
    match safe_get(client, pdf_url, "application/pdf, */*") {
        Ok(reply) => {
            if reply.body.starts_with(b"%PDF") {
                ingest_pdf_bytes(out, reply.body);
            } else {
                out.trouble.push(format!(
                    "{host} does not let programs in, so the PDF is missing"
                ));
            }
        }
        Err(err) => {
            if is_blocked_http_err(&err.to_string()) {
                out.trouble.push(format!(
                    "{host} does not let programs in, so the PDF is missing"
                ));
            } else {
                out.trouble
                    .push(format!("could not download PDF from {host}: {err}"));
            }
        }
    }
}

fn ingest_pdf_bytes(out: &mut FetchedSource, bytes: Vec<u8>) {
    let (meta_title, meta_authors, meta_year, text) = extract_pdf_info_and_text(&bytes);

    if let Some(t) = meta_title {
        if out.title.is_empty()
            || out.title.starts_with("arXiv:")
            || out.title.starts_with("10.")
            || out
                .local_path
                .as_ref()
                .and_then(|p| p.file_stem())
                .and_then(|s| s.to_str())
                .map(|s| clean_line(s) == out.title)
                .unwrap_or(false)
        {
            out.title = t;
        }
    }
    if out.authors.is_empty() && !meta_authors.is_empty() {
        out.authors = meta_authors;
    }
    if out.year.is_none() && meta_year.is_some() {
        out.year = meta_year;
    }
    if let Some(extracted) = text {
        out.extracted_text = Some(extracted);
    }

    out.raw_ext = Some("pdf".into());
    out.raw_bytes = Some(bytes);
}

fn extract_pdf_info_and_text(
    bytes: &[u8],
) -> (Option<String>, Vec<String>, Option<i32>, Option<String>) {
    let doc = match lopdf::Document::load_mem(bytes) {
        Ok(d) => d,
        Err(_) => return (None, Vec::new(), None, None),
    };

    let mut title = None;
    let mut authors = Vec::new();
    let mut year = None;

    let info_dict = doc.trailer.get(b"Info").ok().and_then(|obj| match obj {
        lopdf::Object::Reference(id) => doc.get_dictionary(*id).ok(),
        lopdf::Object::Dictionary(dict) => Some(dict),
        _ => None,
    });

    if let Some(dict) = info_dict {
        if let Ok(obj) = dict.get(b"Title") {
            let s = clean_line(&decode_pdf_object_string(obj));
            if !s.is_empty() {
                title = Some(s);
            }
        }
        if let Ok(obj) = dict.get(b"Author") {
            let raw = decode_pdf_object_string(obj);
            for part in raw.split(|c| c == ';' || c == '&') {
                let a = clean_line(part);
                if !a.is_empty() {
                    authors.push(a);
                }
            }
        }
        if let Ok(obj) = dict.get(b"CreationDate") {
            let raw = decode_pdf_object_string(obj);
            year = raw
                .trim()
                .strip_prefix("D:")
                .and_then(|s| s.get(..4))
                .and_then(|y| y.parse::<i32>().ok())
                .filter(|y| (1500..=2100).contains(y))
                .or_else(|| extract_year(&raw));
        }
    }

    let pages: Vec<u32> = doc.get_pages().keys().copied().collect();
    let text = if pages.is_empty() {
        None
    } else {
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| doc.extract_text(&pages)))
            .ok()
            .and_then(|r| r.ok())
            .map(|s| clean_text(&s))
            .filter(|s| !s.is_empty())
    };

    (title, authors, year, text)
}

fn decode_pdf_object_string(obj: &lopdf::Object) -> String {
    match obj {
        lopdf::Object::String(bytes, _) => {
            if bytes.len() >= 2 && bytes[0] == 0xFE && bytes[1] == 0xFF {
                let units: Vec<u16> = bytes[2..]
                    .chunks_exact(2)
                    .map(|c| u16::from_be_bytes([c[0], c[1]]))
                    .collect();
                String::from_utf16_lossy(&units)
            } else if let Ok(s) = std::str::from_utf8(bytes) {
                s.to_string()
            } else {
                decode_windows_1252(bytes)
            }
        }
        _ => String::new(),
    }
}

// --- arXiv Atom XML parser ---

#[derive(Default)]
struct ArxivMeta {
    title: String,
    authors: Vec<String>,
    year: Option<i32>,
    venue: Option<String>,
    doi: Option<String>,
    abstract_text: Option<String>,
    pdf_url: Option<String>,
}

fn parse_arxiv_atom(xml: &str) -> Option<ArxivMeta> {
    let mut reader = Reader::from_str(xml);
    let mut in_entry = false;
    let mut in_author = false;
    let mut current_tag = String::new();
    let mut buf = String::new();
    let mut meta = ArxivMeta::default();
    let mut found_entry = false;

    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) => {
                let name = String::from_utf8_lossy(e.local_name().as_ref()).to_string();
                if name == "entry" {
                    in_entry = true;
                    found_entry = true;
                } else if in_entry {
                    if name == "author" {
                        in_author = true;
                    } else if name == "link" {
                        capture_arxiv_pdf_link(&e, &mut meta.pdf_url);
                    }
                    current_tag = name;
                    buf.clear();
                }
            }
            Ok(Event::Empty(e)) => {
                if in_entry {
                    let name = String::from_utf8_lossy(e.local_name().as_ref()).to_string();
                    if name == "link" {
                        capture_arxiv_pdf_link(&e, &mut meta.pdf_url);
                    }
                }
            }
            Ok(Event::Text(e)) => {
                if in_entry && !current_tag.is_empty() {
                    if let Ok(raw) = std::str::from_utf8(e.as_ref()) {
                        let decoded = quick_xml::escape::unescape(raw)
                            .map(|c| c.into_owned())
                            .unwrap_or_else(|_| raw.to_string());
                        buf.push_str(&decoded);
                    }
                }
            }
            Ok(Event::CData(e)) => {
                if in_entry && !current_tag.is_empty() {
                    buf.push_str(&String::from_utf8_lossy(e.as_ref()));
                }
            }
            Ok(Event::End(e)) => {
                let name = String::from_utf8_lossy(e.local_name().as_ref()).to_string();
                if name == "entry" {
                    break;
                }
                if in_entry {
                    if name == "author" {
                        in_author = false;
                    } else if name == current_tag {
                        let val = clean_line(&buf);
                        if !val.is_empty() {
                            match name.as_str() {
                                "title" if meta.title.is_empty() => meta.title = val,
                                "summary" if meta.abstract_text.is_none() => {
                                    meta.abstract_text = Some(val);
                                }
                                "name" if in_author => meta.authors.push(val),
                                "published" if meta.year.is_none() => {
                                    meta.year = extract_year(&val);
                                }
                                "journal_ref" if meta.venue.is_none() => meta.venue = Some(val),
                                "doi" if meta.doi.is_none() => meta.doi = Some(clean_doi(&val)),
                                _ => {}
                            }
                        }
                        current_tag.clear();
                        buf.clear();
                    }
                }
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
    }

    if found_entry { Some(meta) } else { None }
}

fn capture_arxiv_pdf_link(
    e: &quick_xml::events::BytesStart<'_>,
    pdf_url: &mut Option<String>,
) {
    let mut is_pdf = false;
    let mut href = None;
    for attr in e.attributes().flatten() {
        let key = String::from_utf8_lossy(attr.key.local_name().as_ref()).to_string();
        let val = std::str::from_utf8(attr.value.as_ref())
            .ok()
            .map(|s| {
                quick_xml::escape::unescape(s)
                    .map(|c| c.into_owned())
                    .unwrap_or_else(|_| s.to_string())
            })
            .unwrap_or_default();
        if key == "title" && val.eq_ignore_ascii_case("pdf") {
            is_pdf = true;
        } else if key == "type" && val.eq_ignore_ascii_case("application/pdf") {
            is_pdf = true;
        } else if key == "href" {
            href = Some(val);
        }
    }
    if is_pdf {
        if let Some(mut u) = href {
            if u.starts_with("http://arxiv.org/") {
                u = u.replacen("http://", "https://", 1);
            }
            *pdf_url = Some(u);
        }
    }
}

// --- CSL-JSON parser ---

fn apply_csl_json(out: &mut FetchedSource, json: &Value, pdf_url: &mut Option<String>) {
    if let Some(title) = json_first_str(json.get("title")) {
        let cleaned = clean_line(&strip_xml_tags(&title));
        if !cleaned.is_empty() {
            out.title = cleaned;
        }
    }

    if let Some(authors) = json.get("author").and_then(Value::as_array) {
        let mut parsed = Vec::new();
        for a in authors {
            if let Some(lit) = a.get("literal").and_then(Value::as_str) {
                let name = clean_line(lit);
                if !name.is_empty() {
                    parsed.push(name);
                }
                continue;
            }
            let given = a.get("given").and_then(Value::as_str).unwrap_or("").trim();
            let family = a.get("family").and_then(Value::as_str).unwrap_or("").trim();
            let full = clean_line(&format!("{given} {family}"));
            if !full.is_empty() {
                parsed.push(full);
            }
        }
        if !parsed.is_empty() {
            out.authors = parsed;
        }
    }

    for date_key in ["issued", "published-print", "published-online", "created"] {
        if let Some(y) = json
            .get(date_key)
            .and_then(|d| d.get("date-parts"))
            .and_then(Value::as_array)
            .and_then(|a| a.first())
            .and_then(Value::as_array)
            .and_then(|a| a.first())
            .and_then(Value::as_i64)
        {
            if (1800..=2100).contains(&y) {
                out.year = Some(y as i32);
                break;
            }
        }
    }

    if let Some(venue) = json_first_str(json.get("container-title")) {
        let v = clean_line(&strip_xml_tags(&venue));
        if !v.is_empty() {
            out.venue = Some(v);
        }
    }

    if let Some(abs) = json.get("abstract").and_then(Value::as_str) {
        let cleaned = clean_line(&strip_xml_tags(abs));
        if !cleaned.is_empty() {
            out.abstract_text = Some(cleaned);
        }
    }

    if let Some(url) = json.get("URL").and_then(Value::as_str) {
        let trimmed = url.trim();
        if !trimmed.is_empty() {
            if out
                .url
                .as_deref()
                .map(|u| u.contains("doi.org/"))
                .unwrap_or(true)
            {
                out.url = Some(trimmed.to_string());
            }
        }
    }

    if let Some(links) = json.get("link").and_then(Value::as_array) {
        for l in links {
            let ct = l
                .get("content-type")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_ascii_lowercase();
            if ct.contains("pdf") {
                if let Some(u) = l.get("URL").and_then(Value::as_str) {
                    if !u.trim().is_empty() {
                        *pdf_url = Some(u.trim().to_string());
                        break;
                    }
                }
            }
        }
    }
}

fn json_first_str(val: Option<&Value>) -> Option<String> {
    match val? {
        Value::String(s) => Some(s.clone()),
        Value::Array(arr) => arr.first().and_then(Value::as_str).map(String::from),
        _ => None,
    }
}

// --- HTML charset decoding, metadata parsing, and Markdown conversion ---

fn decode_bytes(bytes: &[u8], content_type: &str) -> String {
    // Check BOM first
    if bytes.starts_with(&[0xEF, 0xBB, 0xBF]) {
        return String::from_utf8_lossy(&bytes[3..]).into_owned();
    }
    if bytes.starts_with(&[0xFF, 0xFE]) {
        let units: Vec<u16> = bytes[2..]
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect();
        return String::from_utf16_lossy(&units);
    }
    if bytes.starts_with(&[0xFE, 0xFF]) {
        let units: Vec<u16> = bytes[2..]
            .chunks_exact(2)
            .map(|c| u16::from_be_bytes([c[0], c[1]]))
            .collect();
        return String::from_utf16_lossy(&units);
    }

    let charset = detect_charset(content_type, bytes);
    match charset.as_deref() {
        Some("iso-8859-1" | "latin1" | "latin-1" | "windows-1252" | "cp1252") => {
            decode_windows_1252(bytes)
        }
        Some("utf-16le") => {
            let units: Vec<u16> = bytes
                .chunks_exact(2)
                .map(|c| u16::from_le_bytes([c[0], c[1]]))
                .collect();
            String::from_utf16_lossy(&units)
        }
        Some("utf-16be") => {
            let units: Vec<u16> = bytes
                .chunks_exact(2)
                .map(|c| u16::from_be_bytes([c[0], c[1]]))
                .collect();
            String::from_utf16_lossy(&units)
        }
        _ => String::from_utf8_lossy(bytes).into_owned(),
    }
}

fn detect_charset(content_type: &str, bytes: &[u8]) -> Option<String> {
    if let Some(cap) = CHARSET_RE.captures(content_type) {
        return Some(cap[1].to_ascii_lowercase());
    }
    let head_len = bytes.len().min(2048);
    let head = String::from_utf8_lossy(&bytes[..head_len]);
    if let Some(cap) = CHARSET_RE.captures(&head) {
        return Some(cap[1].to_ascii_lowercase());
    }
    None
}

fn decode_windows_1252(bytes: &[u8]) -> String {
    const TABLE: [char; 32] = [
        '\u{20AC}', '\u{0081}', '\u{201A}', '\u{0192}', '\u{201E}', '\u{2026}', '\u{2020}',
        '\u{2021}', '\u{02C6}', '\u{2030}', '\u{0160}', '\u{2039}', '\u{0152}', '\u{008D}',
        '\u{017D}', '\u{008F}', '\u{0090}', '\u{2018}', '\u{2019}', '\u{201C}', '\u{201D}',
        '\u{2022}', '\u{2013}', '\u{2014}', '\u{02DC}', '\u{2122}', '\u{0161}', '\u{203A}',
        '\u{0153}', '\u{009D}', '\u{017E}', '\u{0178}',
    ];
    let mut out = String::with_capacity(bytes.len());
    for &b in bytes {
        if (0x80..=0x9F).contains(&b) {
            out.push(TABLE[(b - 0x80) as usize]);
        } else {
            out.push(b as char);
        }
    }
    out
}

#[derive(Default)]
struct HtmlMeta {
    title: String,
    authors: Vec<String>,
    year: Option<i32>,
    venue: Option<String>,
    doi: Option<String>,
    arxiv: Option<String>,
    abstract_text: Option<String>,
    pdf_url: Option<String>,
    has_citation_meta: bool,
}

fn parse_html_meta(html: &str, base_url: &str) -> HtmlMeta {
    let doc = Html::parse_document(html);
    let mut meta = HtmlMeta::default();

    let mut og_title = None;
    let mut twitter_title = None;
    let mut meta_author = None;
    let mut og_desc = None;
    let mut meta_desc = None;
    let mut og_site = None;
    let mut published_date = None;

    if let Ok(sel) = Selector::parse("meta") {
        for el in doc.select(&sel) {
            let content = match el.value().attr("content") {
                Some(c) => clean_line(c),
                None => continue,
            };
            if content.is_empty() {
                continue;
            }
            let key = el
                .value()
                .attr("name")
                .or_else(|| el.value().attr("property"))
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase();

            match key.as_str() {
                "citation_title" => {
                    meta.title = content;
                    meta.has_citation_meta = true;
                }
                "citation_author" => {
                    meta.authors.push(content);
                    meta.has_citation_meta = true;
                }
                "citation_publication_date" | "citation_date" | "citation_online_date" => {
                    if meta.year.is_none() {
                        meta.year = extract_year(&content);
                    }
                    meta.has_citation_meta = true;
                }
                "citation_journal_title"
                | "citation_conference_title"
                | "citation_book_title"
                | "citation_publisher" => {
                    if meta.venue.is_none() {
                        meta.venue = Some(content);
                    }
                    meta.has_citation_meta = true;
                }
                "citation_doi" | "dc.identifier.doi" => {
                    let cleaned = clean_doi(content.trim_start_matches("doi:"));
                    if BARE_DOI_RE.is_match(&cleaned) {
                        meta.doi = Some(cleaned);
                        meta.has_citation_meta = true;
                    }
                }
                "citation_arxiv_id" => {
                    meta.arxiv = Some(content);
                    meta.has_citation_meta = true;
                }
                "citation_abstract" => {
                    meta.abstract_text = Some(content);
                    meta.has_citation_meta = true;
                }
                "citation_pdf_url" => {
                    meta.pdf_url = Some(resolve_relative_url(base_url, &content));
                    meta.has_citation_meta = true;
                }
                "og:title" => og_title = Some(content),
                "twitter:title" => twitter_title = Some(content),
                "author" | "article:author" | "dc.creator" => {
                    if meta_author.is_none() {
                        meta_author = Some(content);
                    }
                }
                "og:description" | "twitter:description" => {
                    if og_desc.is_none() {
                        og_desc = Some(content);
                    }
                }
                "description" => {
                    if meta_desc.is_none() {
                        meta_desc = Some(content);
                    }
                }
                "og:site_name" => {
                    if og_site.is_none() {
                        og_site = Some(content);
                    }
                }
                "article:published_time" | "date" | "dc.date" | "publish_date" => {
                    if published_date.is_none() {
                        published_date = extract_year(&content);
                    }
                }
                _ => {}
            }
        }
    }

    if meta.title.is_empty() {
        if let Some(t) = og_title.or(twitter_title) {
            meta.title = t;
        } else if let Ok(sel) = Selector::parse("title") {
            if let Some(el) = doc.select(&sel).next() {
                let t = clean_line(&el.text().collect::<String>());
                if !t.is_empty() {
                    meta.title = t;
                }
            }
        }
    }

    if meta.title.is_empty() {
        if let Ok(sel) = Selector::parse("h1") {
            if let Some(el) = doc.select(&sel).next() {
                let t = clean_line(&el.text().collect::<String>());
                if !t.is_empty() {
                    meta.title = t;
                }
            }
        }
    }

    if meta.authors.is_empty() {
        if let Some(a) = meta_author {
            meta.authors.push(a);
        }
    }
    if meta.year.is_none() {
        meta.year = published_date;
    }
    if meta.venue.is_none() {
        meta.venue = og_site;
    }
    if meta.abstract_text.is_none() {
        meta.abstract_text = og_desc.or(meta_desc);
    }

    meta
}

fn merge_html_meta(out: &mut FetchedSource, meta: &HtmlMeta, allow_override_title: bool) {
    if !meta.title.is_empty()
        && (allow_override_title
            || out.title.is_empty()
            || out.title.starts_with("10.")
            || out.title.starts_with("arXiv:"))
    {
        out.title = meta.title.clone();
    }
    if out.authors.is_empty() && !meta.authors.is_empty() {
        out.authors = meta.authors.clone();
    }
    if out.year.is_none() {
        out.year = meta.year;
    }
    if out.venue.is_none() {
        out.venue = meta.venue.clone();
    }
    if out.doi.is_none() {
        out.doi = meta.doi.clone();
    }
    if out.arxiv.is_none() {
        out.arxiv = meta.arxiv.clone();
    }
    if out.abstract_text.is_none() {
        out.abstract_text = meta.abstract_text.clone();
    }
}

fn resolve_relative_url(base_url: &str, candidate: &str) -> String {
    if let Ok(base) = Url::parse(base_url) {
        if let Ok(joined) = base.join(candidate) {
            return joined.to_string();
        }
    }
    candidate.to_string()
}

fn html_to_markdown(html: &str) -> String {
    let doc = Html::parse_document(html);
    let root = ["article", "main", "[role='main']", "body"]
        .iter()
        .find_map(|sel_str| {
            Selector::parse(sel_str)
                .ok()
                .and_then(|sel| doc.select(&sel).next())
        });

    let mut out = String::new();
    match root {
        Some(el) => render_element_md(el, &mut out, false),
        None => render_element_md(doc.root_element(), &mut out, false),
    }

    normalize_markdown_spacing(&out)
}

fn render_element_md(el: ElementRef<'_>, out: &mut String, in_pre: bool) {
    let tag = el.value().name();
    if matches!(
        tag,
        "script"
            | "style"
            | "noscript"
            | "nav"
            | "header"
            | "footer"
            | "aside"
            | "svg"
            | "form"
            | "iframe"
            | "template"
    ) {
        return;
    }

    match tag {
        "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => {
            let level = tag[1..].parse::<usize>().unwrap_or(1);
            let text = clean_line(&el.text().collect::<String>());
            if !text.is_empty() {
                push_blank_line(out);
                for _ in 0..level {
                    out.push('#');
                }
                out.push(' ');
                out.push_str(&text);
                out.push_str("\n\n");
            }
        }
        "pre" => {
            let code = el.text().collect::<String>();
            let trimmed = code.trim_matches('\n');
            if !trimmed.is_empty() {
                push_blank_line(out);
                out.push_str("```\n");
                out.push_str(trimmed);
                out.push_str("\n```\n\n");
            }
        }
        "code" if !in_pre => {
            let code = clean_line(&el.text().collect::<String>());
            if !code.is_empty() {
                out.push('`');
                out.push_str(&code);
                out.push('`');
            }
        }
        "blockquote" => {
            let mut inner = String::new();
            render_children_md(el, &mut inner, false);
            let cleaned = normalize_markdown_spacing(&inner);
            if !cleaned.is_empty() {
                push_blank_line(out);
                for line in cleaned.lines() {
                    out.push_str("> ");
                    out.push_str(line);
                    out.push('\n');
                }
                out.push('\n');
            }
        }
        "li" => {
            let mut inner = String::new();
            render_children_md(el, &mut inner, false);
            let item = clean_line(&inner);
            if !item.is_empty() {
                if !out.ends_with('\n') && !out.is_empty() {
                    out.push('\n');
                }
                out.push_str("- ");
                out.push_str(&item);
                out.push('\n');
            }
        }
        "ul" | "ol" => {
            push_blank_line(out);
            render_children_md(el, out, false);
            out.push('\n');
        }
        "p" => {
            let mut inner = String::new();
            render_children_md(el, &mut inner, false);
            let para = clean_line(&inner);
            if !para.is_empty() {
                push_blank_line(out);
                out.push_str(&para);
                out.push_str("\n\n");
            }
        }
        "br" => {
            out.push('\n');
        }
        "a" => {
            let label = clean_line(&el.text().collect::<String>());
            let href = el.value().attr("href").map(str::trim).unwrap_or("");
            if label.is_empty() {
                return;
            }
            if (href.starts_with("http://") || href.starts_with("https://")) && href != label {
                out.push('[');
                out.push_str(&label);
                out.push_str("](");
                out.push_str(href);
                out.push(')');
            } else {
                out.push_str(&label);
            }
        }
        _ => {
            let is_block = matches!(tag, "div" | "section" | "article" | "main" | "tr");
            if is_block && !out.is_empty() && !out.ends_with('\n') {
                out.push('\n');
            }
            render_children_md(el, out, in_pre);
            if is_block && !out.is_empty() && !out.ends_with('\n') {
                out.push('\n');
            }
        }
    }
}

fn render_children_md(el: ElementRef<'_>, out: &mut String, in_pre: bool) {
    for child in el.children() {
        match child.value() {
            Node::Text(t) => {
                let text: &str = t;
                if in_pre {
                    out.push_str(text);
                } else {
                    let collapsed: String =
                        text.split_whitespace().collect::<Vec<_>>().join(" ");
                    if !collapsed.is_empty() {
                        if !out.is_empty()
                            && !out.ends_with(['\n', ' ', '(', '['])
                            && !collapsed.starts_with([',', '.', ';', ':', '!', '?', ')', ']'])
                        {
                            out.push(' ');
                        }
                        out.push_str(&collapsed);
                    }
                }
            }
            Node::Element(_) => {
                if let Some(child_el) = ElementRef::wrap(child) {
                    render_element_md(child_el, out, in_pre);
                }
            }
            _ => {}
        }
    }
}

fn push_blank_line(out: &mut String) {
    if out.is_empty() {
        return;
    }
    if out.ends_with("\n\n") {
        return;
    }
    if out.ends_with('\n') {
        out.push('\n');
    } else {
        out.push_str("\n\n");
    }
}

fn normalize_markdown_spacing(raw: &str) -> String {
    let mut lines = Vec::new();
    let mut blanks = 0usize;
    for line in raw.lines() {
        let trimmed = line.trim_end();
        if trimmed.is_empty() {
            blanks += 1;
            if blanks <= 1 && !lines.is_empty() {
                lines.push("");
            }
        } else {
            blanks = 0;
            lines.push(trimmed);
        }
    }
    while lines.last() == Some(&"") {
        lines.pop();
    }
    lines.join("\n")
}

// --- Tweet helpers ---

fn extract_oembed_tweet_text(html: &str) -> (String, Option<i32>) {
    let doc = Html::parse_fragment(html);
    let mut parts = Vec::new();
    if let Ok(sel) = Selector::parse("p") {
        for p in doc.select(&sel) {
            let t = clean_line(&p.text().collect::<String>());
            if !t.is_empty() {
                parts.push(t);
            }
        }
    }
    let mut year = None;
    if let Ok(sel) = Selector::parse("a") {
        for a in doc.select(&sel) {
            let t = clean_line(&a.text().collect::<String>());
            if let Some(y) = extract_year(&t) {
                year = Some(y);
            }
        }
    }
    (parts.join("\n\n"), year)
}

fn apply_tweet_json(out: &mut FetchedSource, json: &Value, tweet_url: &str) {
    let tweet_obj = json.get("tweet").unwrap_or(json);
    let text = tweet_obj
        .get("text")
        .and_then(Value::as_str)
        .map(clean_text)
        .unwrap_or_default();
    let author = tweet_obj
        .get("author")
        .and_then(|a| a.get("name").or_else(|| a.get("screen_name")))
        .or_else(|| tweet_obj.get("user_name"))
        .and_then(Value::as_str)
        .map(clean_line)
        .filter(|s| !s.is_empty());

    if let Some(a) = author {
        out.authors = vec![a];
    }
    if let Some(created) = tweet_obj
        .get("created_at")
        .or_else(|| tweet_obj.get("date"))
        .and_then(Value::as_str)
    {
        out.year = extract_year(created);
    }
    if !text.is_empty() {
        let prefix = out
            .authors
            .first()
            .cloned()
            .unwrap_or_else(|| "Post".to_string());
        out.title = format!("{prefix}: {}", truncate_chars(&clean_line(&text), 90));
        out.extracted_text = Some(format!("**{prefix}** ({tweet_url})\n\n{text}"));
    }
}

// --- Misc helpers ---

fn extract_year(s: &str) -> Option<i32> {
    YEAR_RE
        .captures(s)
        .and_then(|cap| cap[1].parse::<i32>().ok())
}

fn strip_xml_tags(s: &str) -> String {
    XML_TAG_RE.replace_all(s, " ").into_owned()
}

fn url_host(raw: &str) -> String {
    Url::parse(raw)
        .ok()
        .and_then(|u| u.host_str().map(String::from))
        .map(|h| h.strip_prefix("www.").unwrap_or(&h).to_string())
        .unwrap_or_else(|| raw.to_string())
}

fn fallback_url_title(raw: &str) -> String {
    if let Ok(u) = Url::parse(raw) {
        let seg = u
            .path_segments()
            .and_then(|mut s| s.rfind(|p| !p.is_empty()))
            .unwrap_or("");
        let stem = seg.strip_suffix(".pdf").unwrap_or(seg);
        if !stem.is_empty() {
            return clean_line(&stem.replace(['-', '_'], " "));
        }
        if let Some(host) = u.host_str() {
            return host.to_string();
        }
    }
    clean_line(raw)
}

fn fallback_tweet_title(raw: &str) -> String {
    if let Ok(u) = Url::parse(raw) {
        if let Some(cap) = TWEET_PATH_RE.captures(u.path()) {
            return format!("Post by @{} ({})", &cap[1], &cap[2]);
        }
    }
    "Tweet".to_string()
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        return s.to_string();
    }
    let truncated: String = s.chars().take(max_chars.saturating_sub(1)).collect();
    format!("{}…", truncated.trim_end())
}

fn is_blocked_http_err(msg: &str) -> bool {
    msg.contains("HTTP 401")
        || msg.contains("HTTP 403")
        || msg.contains("HTTP 429")
        || msg.contains("HTTP 451")
}

fn looks_like_bot_block(html: &str) -> bool {
    let lower = html.to_ascii_lowercase();
    lower.contains("cloudflare")
        || lower.contains("just a moment")
        || lower.contains("enable javascript and cookies")
        || lower.contains("access denied")
        || lower.contains("captcha")
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use lopdf::{Document, Object, Stream, dictionary};
    use tempfile::TempDir;

    use super::*;

    struct MockHttp {
        routes: HashMap<String, std::result::Result<HttpReply, String>>,
    }

    impl MockHttp {
        fn new() -> Self {
            Self {
                routes: HashMap::new(),
            }
        }

        fn with_reply(
            mut self,
            url: &str,
            content_type: &str,
            body: impl Into<Vec<u8>>,
        ) -> Self {
            self.routes.insert(
                url.to_string(),
                Ok(HttpReply {
                    url: url.to_string(),
                    content_type: content_type.to_string(),
                    body: body.into(),
                }),
            );
            self
        }

        fn with_err(mut self, url: &str, err: &str) -> Self {
            self.routes.insert(url.to_string(), Err(err.to_string()));
            self
        }
    }

    impl HttpClient for MockHttp {
        fn get(&self, url: &str, _accept: &str) -> std::result::Result<HttpReply, String> {
            self.routes
                .get(url)
                .cloned()
                .unwrap_or_else(|| Err(format!("unmocked URL: {url}")))
        }
    }

    fn make_test_pdf(title: &str, author: &str, body_text: &str) -> Vec<u8> {
        let mut doc = Document::with_version("1.5");
        let pages_id = doc.new_object_id();
        let font_id = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "Type1",
            "BaseFont" => "Helvetica",
        });
        let resources_id = doc.add_object(dictionary! {
            "Font" => dictionary! { "F1" => Object::Reference(font_id) },
        });
        let stream_bytes = format!("BT /F1 12 Tf 72 720 Td ({body_text}) Tj ET").into_bytes();
        let content_id = doc.add_object(Stream::new(dictionary! {}, stream_bytes));
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => Object::Reference(pages_id),
            "Contents" => Object::Reference(content_id),
            "Resources" => Object::Reference(resources_id),
            "MediaBox" => vec![
                Object::Integer(0),
                Object::Integer(0),
                Object::Integer(612),
                Object::Integer(792),
            ],
        });
        let pages = dictionary! {
            "Type" => "Pages",
            "Kids" => vec![Object::Reference(page_id)],
            "Count" => Object::Integer(1),
        };
        doc.objects.insert(pages_id, Object::Dictionary(pages));
        let catalog_id = doc.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => Object::Reference(pages_id),
        });
        let info_id = doc.add_object(dictionary! {
            "Title" => Object::string_literal(title),
            "Author" => Object::string_literal(author),
            "CreationDate" => Object::string_literal("D:20250412090000Z"),
        });
        doc.trailer.set("Root", Object::Reference(catalog_id));
        doc.trailer.set("Info", Object::Reference(info_id));
        let mut buf = Vec::new();
        doc.save_to(&mut buf).unwrap();
        buf
    }

    #[test]
    fn identify_covers_arxiv_doi_tweet_pdf_web_and_local_files() {
        assert_eq!(
            identify("2301.00001v2").unwrap(),
            Identified::Arxiv("2301.00001v2".into())
        );
        assert_eq!(
            identify("arxiv:2405.12345").unwrap(),
            Identified::Arxiv("2405.12345".into())
        );
        assert_eq!(
            identify("https://arxiv.org/pdf/2405.12345.pdf").unwrap(),
            Identified::Arxiv("2405.12345".into())
        );
        assert_eq!(
            identify("10.1145/3580305.3599450").unwrap(),
            Identified::Doi(
                "10.1145/3580305.3599450".into(),
                "https://doi.org/10.1145/3580305.3599450".into()
            )
        );
        assert_eq!(
            identify("https://dl.acm.org/doi/abs/10.1145/3580305.3599450").unwrap(),
            Identified::Doi(
                "10.1145/3580305.3599450".into(),
                "https://dl.acm.org/doi/abs/10.1145/3580305.3599450".into()
            )
        );
        assert_eq!(
            identify("https://x.com/karpathy/status/1800000000000000000").unwrap(),
            Identified::Tweet("https://x.com/karpathy/status/1800000000000000000".into())
        );
        assert_eq!(
            identify("https://example.org/papers/demo.pdf").unwrap(),
            Identified::PdfUrl("https://example.org/papers/demo.pdf".into())
        );
        assert_eq!(
            identify("https://example.org/blog/post").unwrap(),
            Identified::Web("https://example.org/blog/post".into())
        );
        assert_eq!(
            identify("/tmp/sample.pdf").unwrap(),
            Identified::LocalFile(PathBuf::from("/tmp/sample.pdf"))
        );
    }

    #[test]
    fn ssrf_blocks_loopback_private_link_local_metadata_and_bad_schemes() {
        for bad in [
            "http://127.0.0.1/secret",
            "http://127.255.0.1:8080/admin",
            "http://localhost/api",
            "http://sub.localhost/api",
            "http://[::1]/secret",
            "http://[::ffff:127.0.0.1]/secret",
            "http://[::ffff:169.254.169.254]/latest/meta-data/",
            "http://169.254.169.254/latest/meta-data/",
            "http://10.0.0.1/internal",
            "http://172.16.5.4/internal",
            "http://192.168.1.1/router",
            "http://100.64.0.1/cgnat",
            "http://[fe80::1]/link-local",
            "http://[fc00::1]/ula",
            "http://0.0.0.0/",
            "http://metadata.google.internal/computeMetadata/v1/",
            "file:///etc/passwd",
            "ftp://example.com/file",
            "gopher://example.com:70/1",
            "javascript:alert(1)",
        ] {
            assert!(
                is_safe_remote_url(bad).is_err(),
                "expected SSRF guard to block {bad}"
            );
        }

        // Public URLs pass validation cleanly.
        assert!(is_safe_remote_url("https://arxiv.org/abs/2301.00001").is_ok());
        assert!(is_safe_remote_url("https://1.1.1.1/").is_ok());

        // fetch_with enforces SSRF before invoking the HTTP client.
        let mock = MockHttp::new();
        assert!(fetch_with("http://127.0.0.1/admin", None, &mock).is_err());
        assert!(fetch_with("http://169.254.169.254/latest/meta-data/", None, &mock).is_err());
        assert!(fetch_with("http://localhost:8000/test", None, &mock).is_err());
    }

    #[test]
    fn fetch_arxiv_atom_xml_and_pdf() {
        let atom_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
        <feed xmlns="http://www.w3.org/2005/Atom" xmlns:arxiv="http://arxiv.org/schemas/atom">
          <entry>
            <id>http://arxiv.org/abs/2501.01234v1</id>
            <published>2025-01-10T18:00:00Z</published>
            <title>Submodular Sensor Placement
              Under Drift</title>
            <summary>We study greedy sensor placement with streaming drift.</summary>
            <author><name>Elena Ortiz</name></author>
            <author><name>Sam Chen</name></author>
            <arxiv:journal_ref>ICML 2025</arxiv:journal_ref>
            <arxiv:doi>10.5555/icml.2025.99</arxiv:doi>
            <link title="pdf" href="http://arxiv.org/pdf/2501.01234v1" rel="related" type="application/pdf"/>
          </entry>
        </feed>"#;

        let pdf_bytes = make_test_pdf(
            "Submodular Sensor Placement Under Drift",
            "Elena Ortiz",
            "Greedy maximization achieves near optimal bounds",
        );

        let mock = MockHttp::new()
            .with_reply(
                "https://export.arxiv.org/api/query?id_list=2501.01234",
                "application/atom+xml; charset=UTF-8",
                atom_xml.as_bytes(),
            )
            .with_reply(
                "https://arxiv.org/pdf/2501.01234v1",
                "application/pdf",
                pdf_bytes,
            );

        let res = fetch_with("2501.01234", None, &mock).unwrap();
        assert_eq!(res.kind, SourceKind::Paper);
        assert_eq!(res.title, "Submodular Sensor Placement Under Drift");
        assert_eq!(res.authors, vec!["Elena Ortiz", "Sam Chen"]);
        assert_eq!(res.year, Some(2025));
        assert_eq!(res.venue.as_deref(), Some("ICML 2025"));
        assert_eq!(res.doi.as_deref(), Some("10.5555/icml.2025.99"));
        assert_eq!(res.arxiv.as_deref(), Some("2501.01234"));
        assert!(res.abstract_text.as_deref().unwrap().contains("streaming drift"));
        assert_eq!(res.raw_ext.as_deref(), Some("pdf"));
        assert!(res.raw_bytes.is_some());
        assert!(
            res.extracted_text
                .as_deref()
                .unwrap_or("")
                .contains("Greedy maximization")
        );
        assert!(res.trouble.is_empty());
    }

    #[test]
    fn fetch_doi_csl_json_and_paywall_trouble() {
        let csl = r#"{
            "title": "Legible Scientific Workflows",
            "author": [
                {"given": "Ada", "family": "Lovelace"},
                {"given": "Grace", "family": "Hopper"}
            ],
            "issued": {"date-parts": [[2024, 6, 1]]},
            "container-title": "Nature Machine Intelligence",
            "abstract": "<jats:p>A study of legible research infrastructure.</jats:p>",
            "URL": "https://www.nature.com/articles/s42256-024-00001-x"
        }"#;

        let mock = MockHttp::new()
            .with_reply(
                "https://doi.org/10.1038/s42256-024-00001-x",
                "application/vnd.citationstyles.csl+json",
                csl.as_bytes(),
            )
            .with_err(
                "https://www.nature.com/articles/s42256-024-00001-x",
                "HTTP 403",
            );

        let res = fetch_with("10.1038/s42256-024-00001-x", None, &mock).unwrap();
        assert_eq!(res.kind, SourceKind::Paper);
        assert_eq!(res.title, "Legible Scientific Workflows");
        assert_eq!(res.authors, vec!["Ada Lovelace", "Grace Hopper"]);
        assert_eq!(res.year, Some(2024));
        assert_eq!(res.venue.as_deref(), Some("Nature Machine Intelligence"));
        assert_eq!(
            res.abstract_text.as_deref(),
            Some("A study of legible research infrastructure.")
        );
        assert!(res.raw_bytes.is_none());
        assert_eq!(res.trouble.len(), 1);
        assert!(res.trouble[0].contains("nature.com does not let programs in"));
    }

    #[test]
    fn fetch_web_citation_meta_and_markdown_extraction() {
        let html = r#"<!doctype html>
        <html>
        <head>
            <meta CHARSET="UTF-8">
            <meta name="citation_title" content="Graph Curvature in Practice">
            <meta name="citation_author" content="Linus Torvalds">
            <meta name="citation_publication_date" content="2023/11/05">
            <meta name="citation_journal_title" content="JMLR">
            <meta name="citation_pdf_url" content="/papers/curvature.pdf">
            <title>Fallback Title</title>
        </head>
        <body>
            <nav>Site Navigation</nav>
            <article>
                <h1>Graph Curvature in Practice</h1>
                <p>Curvature governs information flow across <code>sparse</code> graphs.</p>
                <ul><li>First bound</li><li>Second bound</li></ul>
            </article>
            <footer>Copyright</footer>
        </body>
        </html>"#;

        let pdf_bytes = make_test_pdf(
            "Graph Curvature in Practice",
            "Linus Torvalds",
            "Curvature proof details",
        );

        let mock = MockHttp::new()
            .with_reply(
                "https://jmlr.org/papers/curvature.html",
                "text/html; CHARSET=UTF-8",
                html.as_bytes(),
            )
            .with_reply(
                "https://jmlr.org/papers/curvature.pdf",
                "application/pdf",
                pdf_bytes,
            );

        let res = fetch_with("https://jmlr.org/papers/curvature.html", None, &mock).unwrap();
        assert_eq!(res.kind, SourceKind::Paper);
        assert_eq!(res.title, "Graph Curvature in Practice");
        assert_eq!(res.authors, vec!["Linus Torvalds"]);
        assert_eq!(res.year, Some(2023));
        assert_eq!(res.venue.as_deref(), Some("JMLR"));
        assert_eq!(res.raw_ext.as_deref(), Some("pdf"));
        assert!(res.raw_bytes.is_some());
        assert!(res.trouble.is_empty());

        // Plain web article produces clean Markdown without nav/footer boilerplate.
        let blog_html = r#"<html><head><meta property="og:title" content="Rust Notes"></head>
            <body><nav>Menu</nav><main><h1>Rust Notes</h1><p>Hello <a href="https://rust-lang.org">Rust</a>.</p></main></body></html>"#;
        let blog_mock = MockHttp::new().with_reply(
            "https://example.org/rust-notes",
            "text/html; charset=ISO-8859-1",
            blog_html.as_bytes(),
        );
        let web = fetch_with("https://example.org/rust-notes", None, &blog_mock).unwrap();
        assert_eq!(web.kind, SourceKind::Web);
        assert_eq!(web.title, "Rust Notes");
        let md = web.extracted_text.unwrap();
        assert!(md.contains("# Rust Notes"));
        assert!(md.contains("[Rust](https://rust-lang.org)"));
        assert!(!md.contains("Menu"));
    }

    #[test]
    fn fetch_tweet_via_oembed() {
        let tweet_url = "https://x.com/researcher/status/1900000000000000001";
        let oembed_url = Url::parse_with_params(
            "https://publish.twitter.com/oembed",
            &[("url", tweet_url), ("omit_script", "true")],
        )
        .unwrap()
        .to_string();

        let oembed_json = r#"{
            "author_name": "Jane Researcher",
            "html": "<blockquote class=\"twitter-tweet\"><p>New paper on fast submodular optimization is out!</p>&mdash; Jane (<a href=\"https://twitter.com/researcher/status/1900000000000000001\">March 15, 2025</a>)</blockquote>"
        }"#;

        let mock = MockHttp::new().with_reply(
            &oembed_url,
            "application/json",
            oembed_json.as_bytes(),
        );

        let res = fetch_with(tweet_url, None, &mock).unwrap();
        assert_eq!(res.kind, SourceKind::Tweet);
        assert_eq!(res.authors, vec!["Jane Researcher"]);
        assert_eq!(res.year, Some(2025));
        assert!(res.title.contains("Jane Researcher"));
        assert!(
            res.extracted_text
                .as_deref()
                .unwrap()
                .contains("fast submodular optimization")
        );
    }

    #[test]
    fn fetch_local_pdf_extracts_metadata_and_text() {
        let dir = TempDir::new().unwrap();
        let pdf_path = dir.path().join("sensor-paper.pdf");
        let bytes = make_test_pdf(
            "Local Sensor Paper",
            "Elena Ortiz",
            "Local PDF full text body for testing",
        );
        std::fs::write(&pdf_path, bytes).unwrap();

        let mock = MockHttp::new();
        let res = fetch_with(pdf_path.to_str().unwrap(), None, &mock).unwrap();
        assert_eq!(res.kind, SourceKind::Paper);
        assert_eq!(res.title, "Local Sensor Paper");
        assert_eq!(res.authors, vec!["Elena Ortiz"]);
        assert_eq!(res.year, Some(2025));
        assert_eq!(res.raw_ext.as_deref(), Some("pdf"));
        assert_eq!(res.local_path.as_deref(), Some(pdf_path.as_path()));
        assert!(
            res.extracted_text
                .as_deref()
                .unwrap_or("")
                .contains("Local PDF full text body")
        );

        // unfetched stub works offline without reading file bytes.
        let stub = unfetched(pdf_path.to_str().unwrap(), None).unwrap();
        assert_eq!(stub.kind, SourceKind::Paper);
        assert!(stub.raw_bytes.is_none());
        assert_eq!(stub.title, "sensor-paper");
    }
}
