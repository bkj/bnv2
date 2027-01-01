//! Text and Markdown extraction for external KB sources: PDFs, HTML pages, and local files.

use std::io::Read;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::Path;
use std::process::Command;
use std::sync::LazyLock;

use lopdf::{Dictionary, Document, Object, ObjectId};
use regex::Regex;
use scraper::{ElementRef, Html, Node, Selector};
use serde::{Deserialize, Serialize};
use url::Url;

use crate::error::{BnError, Result};
use crate::tasks::model::clean_line;

/// Maximum bytes read from local text/HTML files during extraction (5 MB).
const MAX_TEXT_BYTES: u64 = 5 * 1024 * 1024;

static HYPHEN_WRAP_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(\p{Ll})[-\u{00ad}][ \t]*\n[ \t]*(\p{Ll})").unwrap());

static MULTI_NEWLINE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\n{3,}").unwrap());

static PDF_CONTROL_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[\x00-\x08\x0b\x0e-\x1f\x7f]").unwrap());

static DC_TITLE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?is)<dc:title[^>]*>.*?(?:<rdf:li[^>]*>(.*?)</rdf:li>|([^<]+))</dc:title>")
        .unwrap()
});

static PDF_YEAR_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\b(19\d{2}|20\d{2})\b").unwrap());

/// Structured bibliographic metadata extracted from a PDF's `/Info` dictionary and XMP stream.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PdfInfo {
    pub title: Option<String>,
    pub authors: Vec<String>,
    pub year: Option<i32>,
}

/// Structured content extracted from an HTML document.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtractedWeb {
    pub title: String,
    pub author: Option<String>,
    pub site_name: Option<String>,
    pub markdown: String,
}

/// Extract readable plain text from a PDF.
///
/// 1. If `pdf_path` is provided and `pdftotext` is available on `PATH`, tries `pdftotext -layout`
///    first (fast and preserves 2-column academic reading order well).
/// 2. Falls back to pure-Rust `lopdf::Document::load_mem(pdf_bytes)` across all pages, cleaning
///    typographic ligatures, line-wrap hyphens, and excess whitespace.
///
/// Never panics on malformed or encrypted PDFs.
pub fn extract_pdf(pdf_bytes: &[u8], pdf_path: Option<&Path>) -> Result<String> {
    if let Some(path) = pdf_path {
        if path.exists() {
            if let Some(text) = try_pdftotext(path) {
                if !text.is_empty() {
                    return Ok(text);
                }
            }
        }
    }

    match catch_unwind(AssertUnwindSafe(|| extract_pdf_lopdf(pdf_bytes))) {
        Ok(res) => res,
        Err(_) => Err(BnError::kb(
            "PDF parser encountered malformed internal structure",
        )),
    }
}

fn try_pdftotext(path: &Path) -> Option<String> {
    let output = Command::new("pdftotext")
        .args(["-layout", "-enc", "UTF-8", "-q"])
        .arg(path)
        .arg("-")
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let raw = String::from_utf8_lossy(&output.stdout);
    Some(clean_pdf_text(&raw))
}

fn extract_pdf_lopdf(pdf_bytes: &[u8]) -> Result<String> {
    if pdf_bytes.is_empty() {
        return Err(BnError::kb("PDF file is empty"));
    }
    let doc = Document::load_mem(pdf_bytes)
        .map_err(|e| BnError::kb(format!("could not parse PDF: {e}")))?;
    let pages = doc.get_pages();
    if pages.is_empty() {
        return Ok(String::new());
    }

    let mut chunks = Vec::with_capacity(pages.len());
    for &page_num in pages.keys() {
        if let Ok(page_text) = doc.extract_text(&[page_num]) {
            if !page_text.trim().is_empty() {
                chunks.push(page_text);
            }
        }
    }

    Ok(clean_pdf_text(&chunks.join("\n\n")))
}

/// Extract `(pdf_title, metadata_blob, first_two_pages_text)` from raw PDF bytes using `lopdf`,
/// suitable for discovering embedded titles, arXiv IDs, and DOIs without panicking.
pub fn extract_pdf_metadata(pdf_bytes: &[u8]) -> (String, String, String) {
    if pdf_bytes.is_empty() {
        return (String::new(), String::new(), String::new());
    }
    catch_unwind(AssertUnwindSafe(|| extract_pdf_metadata_inner(pdf_bytes)))
        .unwrap_or_else(|_| (String::new(), String::new(), String::new()))
}

fn extract_pdf_metadata_inner(pdf_bytes: &[u8]) -> (String, String, String) {
    let Ok(doc) = Document::load_mem(pdf_bytes) else {
        return (String::new(), String::new(), String::new());
    };

    let mut title = String::new();
    let mut meta_parts: Vec<String> = Vec::new();

    if let Ok(info_obj) = doc.trailer.get(b"Info") {
        if let Some(info_dict) = resolve_dict(&doc, info_obj) {
            if let Ok(title_obj) = info_dict.get(b"Title") {
                if let Some(t) = resolve_pdf_string(&doc, title_obj) {
                    title = clean_line(&t);
                }
            }
            for (key_bytes, val_obj) in info_dict.iter() {
                let key = String::from_utf8_lossy(key_bytes);
                if let Some(val) = resolve_pdf_string(&doc, val_obj) {
                    let cleaned = clean_line(&val);
                    if !cleaned.is_empty() {
                        meta_parts.push(format!("{key}: {cleaned}"));
                    }
                }
            }
        }
    }

    // Also inspect XMP metadata stream on `/Root` catalog if present (often carries DOI / arXiv ID).
    if let Ok(root_obj) = doc.trailer.get(b"Root") {
        if let Some(root_dict) = resolve_dict(&doc, root_obj) {
            if let Ok(meta_ref) = root_dict.get(b"Metadata") {
                if let Some(xmp) = resolve_stream_text(&doc, meta_ref) {
                    if title.is_empty() {
                        if let Some(caps) = DC_TITLE_RE.captures(&xmp) {
                            if let Some(m) = caps.get(1).or_else(|| caps.get(2)) {
                                title = clean_line(m.as_str());
                            }
                        }
                    }
                    let trimmed_xmp = xmp.trim();
                    if !trimmed_xmp.is_empty() {
                        meta_parts.push(trimmed_xmp.to_string());
                    }
                }
            }
        }
    }

    let pages = doc.get_pages();
    let mut first_two = Vec::new();
    for &page_num in pages.keys().take(2) {
        if let Ok(page_text) = doc.extract_text(&[page_num]) {
            if !page_text.trim().is_empty() {
                first_two.push(page_text);
            }
        }
    }

    let first_two_text = clean_pdf_text(&first_two.join("\n\n"));
    (title, meta_parts.join("\n"), first_two_text)
}

/// Extract structured title, authors, and publication year from raw PDF bytes using `lopdf`
/// (dereferencing indirect `/Info` objects and falling back to XMP `<dc:title>`).
///
/// Never panics on malformed or encrypted PDFs.
pub fn extract_pdf_info(pdf_bytes: &[u8]) -> PdfInfo {
    if pdf_bytes.is_empty() {
        return PdfInfo::default();
    }
    catch_unwind(AssertUnwindSafe(|| extract_pdf_info_inner(pdf_bytes))).unwrap_or_default()
}

fn extract_pdf_info_inner(pdf_bytes: &[u8]) -> PdfInfo {
    let Ok(doc) = Document::load_mem(pdf_bytes) else {
        return PdfInfo::default();
    };

    let mut info = PdfInfo::default();

    if let Ok(info_obj) = doc.trailer.get(b"Info") {
        if let Some(info_dict) = resolve_dict(&doc, info_obj) {
            if let Ok(title_obj) = info_dict.get(b"Title") {
                if let Some(t) = resolve_pdf_string(&doc, title_obj) {
                    let cleaned = clean_line(&t);
                    if !cleaned.is_empty() {
                        info.title = Some(cleaned);
                    }
                }
            }
            if let Ok(author_obj) = info_dict.get(b"Author") {
                if let Some(raw) = resolve_pdf_string(&doc, author_obj) {
                    for part in raw.split(|c| c == ';' || c == '&') {
                        let a = clean_line(part);
                        if !a.is_empty() {
                            info.authors.push(a);
                        }
                    }
                }
            }
            if let Ok(date_obj) = info_dict.get(b"CreationDate") {
                if let Some(raw) = resolve_pdf_string(&doc, date_obj) {
                    info.year = raw
                        .trim()
                        .strip_prefix("D:")
                        .and_then(|s| s.get(..4))
                        .and_then(|y| y.parse::<i32>().ok())
                        .filter(|y| (1500..=2100).contains(y))
                        .or_else(|| {
                            PDF_YEAR_RE
                                .captures(&raw)
                                .and_then(|cap| cap[1].parse::<i32>().ok())
                        });
                }
            }
        }
    }

    if info.title.is_none() {
        if let Ok(root_obj) = doc.trailer.get(b"Root") {
            if let Some(root_dict) = resolve_dict(&doc, root_obj) {
                if let Ok(meta_ref) = root_dict.get(b"Metadata") {
                    if let Some(xmp) = resolve_stream_text(&doc, meta_ref) {
                        if let Some(caps) = DC_TITLE_RE.captures(&xmp) {
                            if let Some(m) = caps.get(1).or_else(|| caps.get(2)) {
                                let cleaned = clean_line(m.as_str());
                                if !cleaned.is_empty() {
                                    info.title = Some(cleaned);
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    info
}

fn resolve_object<'a>(doc: &'a Document, obj: &'a Object) -> Option<&'a Object> {
    let mut current = obj;
    for _ in 0..8 {
        match current {
            Object::Reference(id) => {
                current = doc.get_object(*id).ok()?;
            }
            other => return Some(other),
        }
    }
    None
}

fn resolve_dict<'a>(doc: &'a Document, obj: &'a Object) -> Option<&'a Dictionary> {
    match obj {
        Object::Dictionary(d) => Some(d),
        Object::Reference(id) => doc.get_dictionary(*id).ok(),
        _ => None,
    }
}

fn resolve_pdf_string(doc: &Document, obj: &Object) -> Option<String> {
    match resolve_object(doc, obj)? {
        Object::String(bytes, _) => Some(decode_pdf_string(bytes)),
        Object::Name(bytes) => Some(String::from_utf8_lossy(bytes).into_owned()),
        Object::Integer(i) => Some(i.to_string()),
        _ => None,
    }
}

fn resolve_stream_text(doc: &Document, obj: &Object) -> Option<String> {
    let resolved: &Object = match obj {
        Object::Reference(id) => get_object_by_id(doc, *id)?,
        other => other,
    };
    match resolved {
        Object::Stream(stream) => {
            let bytes = stream
                .decompressed_content()
                .unwrap_or_else(|_| stream.content.clone());
            Some(String::from_utf8_lossy(&bytes).into_owned())
        }
        _ => None,
    }
}

fn get_object_by_id(doc: &Document, id: ObjectId) -> Option<&Object> {
    doc.get_object(id).ok()
}

fn decode_pdf_string(bytes: &[u8]) -> String {
    if bytes.starts_with(&[0xFE, 0xFF]) {
        let utf16: Vec<u16> = bytes[2..]
            .chunks_exact(2)
            .map(|pair| u16::from_be_bytes([pair[0], pair[1]]))
            .collect();
        return char::decode_utf16(utf16)
            .map(|r| r.unwrap_or('\u{FFFD}'))
            .collect();
    }
    if bytes.starts_with(&[0xFF, 0xFE]) {
        let utf16: Vec<u16> = bytes[2..]
            .chunks_exact(2)
            .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
            .collect();
        return char::decode_utf16(utf16)
            .map(|r| r.unwrap_or('\u{FFFD}'))
            .collect();
    }
    if bytes.starts_with(&[0xEF, 0xBB, 0xBF]) {
        return String::from_utf8_lossy(&bytes[3..]).into_owned();
    }
    match std::str::from_utf8(bytes) {
        Ok(s) => s.to_string(),
        Err(_) => bytes.iter().map(|&b| char::from(b)).collect(),
    }
}

fn clean_pdf_text(raw: &str) -> String {
    if raw.is_empty() {
        return String::new();
    }
    let mut s = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '\u{FB00}' => s.push_str("ff"),
            '\u{FB01}' => s.push_str("fi"),
            '\u{FB02}' => s.push_str("fl"),
            '\u{FB03}' => s.push_str("ffi"),
            '\u{FB04}' => s.push_str("ffl"),
            '\u{FB05}' | '\u{FB06}' => s.push_str("st"),
            '\u{00A0}' => s.push(' '),
            '\u{200B}' | '\u{FEFF}' => {}
            '\x0c' => s.push_str("\n\n"),
            _ => s.push(ch),
        }
    }

    let normalized = s.replace("\r\n", "\n").replace('\r', "\n");
    let no_ctrl = PDF_CONTROL_RE.replace_all(&normalized, "");
    let dehyphenated = HYPHEN_WRAP_RE.replace_all(&no_ctrl, "$1$2");
    let without_soft_hyphen = dehyphenated.replace('\u{00ad}', "");

    let lines_trimmed = without_soft_hyphen
        .split('\n')
        .map(|l| l.trim_end())
        .collect::<Vec<_>>()
        .join("\n");

    MULTI_NEWLINE_RE
        .replace_all(&lines_trimmed, "\n\n")
        .trim()
        .to_string()
}

/// Convert an HTML document into clean, readable Markdown along with page metadata.
///
/// Strips `<script>`, `<style>`, `<nav>`, `<header>`, `<footer>`, `<aside>`, and `<noscript>`,
/// prefers `<article>` or `<main>` when present (falling back to `<body>`), and converts
/// headings (`h1`-`h6`), paragraphs, lists, blockquotes, `<pre><code>`, tables, and links.
pub fn extract_html_to_markdown(html: &str, base_url: Option<&str>) -> ExtractedWeb {
    let document = Html::parse_document(html);
    let parsed_base = base_url.and_then(|u| Url::parse(u).ok());

    let og_title = select_meta(
        &document,
        &[
            ("property", "og:title"),
            ("name", "twitter:title"),
            ("name", "citation_title"),
        ],
    );
    let head_title = Selector::parse("title")
        .ok()
        .and_then(|sel| document.select(&sel).next())
        .map(|el| clean_line(&el.text().collect::<String>()))
        .filter(|s| !s.is_empty());

    let author = select_meta(
        &document,
        &[
            ("name", "author"),
            ("property", "article:author"),
            ("name", "citation_author"),
            ("name", "twitter:creator"),
        ],
    );

    let site_name = select_meta(
        &document,
        &[
            ("property", "og:site_name"),
            ("name", "application-name"),
            ("name", "citation_journal_title"),
            ("name", "twitter:site"),
        ],
    );

    let converter = HtmlConverter {
        base_url: parsed_base.as_ref(),
    };

    let content_root = pick_content_root(&document);
    let mut raw_md = String::new();
    if let Some(root) = content_root {
        converter.render_block(root, &mut raw_md, 0);
    }

    let markdown = finalize_markdown(&raw_md);

    let first_h1 = content_root.and_then(|root| find_first_h1(root));
    let title = og_title
        .or(head_title)
        .or(first_h1)
        .unwrap_or_default();

    ExtractedWeb {
        title,
        author,
        site_name,
        markdown,
    }
}

fn select_meta(document: &Html, candidates: &[(&str, &str)]) -> Option<String> {
    let meta_sel = Selector::parse("meta").ok()?;
    for &(attr_name, expected_key) in candidates {
        for el in document.select(&meta_sel) {
            if let Some(actual) = el.value().attr(attr_name) {
                if actual.eq_ignore_ascii_case(expected_key) {
                    if let Some(content) = el.value().attr("content") {
                        let cleaned = clean_line(content);
                        if !cleaned.is_empty() {
                            return Some(cleaned);
                        }
                    }
                }
            }
        }
    }
    None
}

fn pick_content_root(document: &Html) -> Option<ElementRef<'_>> {
    for tag in ["article", "main"] {
        if let Ok(sel) = Selector::parse(tag) {
            for candidate in document.select(&sel) {
                if !is_inside_stripped_ancestor(candidate) && has_visible_content(candidate) {
                    return Some(candidate);
                }
            }
        }
    }
    if let Ok(body_sel) = Selector::parse("body") {
        if let Some(body) = document.select(&body_sel).next() {
            return Some(body);
        }
    }
    Some(document.root_element())
}

fn is_stripped_tag(tag: &str) -> bool {
    matches!(
        tag,
        "script"
            | "style"
            | "nav"
            | "header"
            | "footer"
            | "aside"
            | "noscript"
            | "svg"
            | "template"
            | "iframe"
    )
}

fn is_block_tag(tag: &str) -> bool {
    matches!(
        tag,
        "address"
            | "article"
            | "aside"
            | "blockquote"
            | "body"
            | "dd"
            | "details"
            | "div"
            | "dl"
            | "dt"
            | "fieldset"
            | "figcaption"
            | "figure"
            | "footer"
            | "form"
            | "h1"
            | "h2"
            | "h3"
            | "h4"
            | "h5"
            | "h6"
            | "header"
            | "hr"
            | "html"
            | "li"
            | "main"
            | "nav"
            | "noscript"
            | "ol"
            | "p"
            | "pre"
            | "section"
            | "style"
            | "table"
            | "ul"
    )
}

fn is_inside_stripped_ancestor(el: ElementRef<'_>) -> bool {
    let mut parent_opt = el.parent();
    while let Some(parent_node) = parent_opt {
        if let Some(parent_el) = ElementRef::wrap(parent_node) {
            if is_stripped_tag(parent_el.value().name()) {
                return true;
            }
        }
        parent_opt = parent_node.parent();
    }
    false
}

fn has_visible_content(el: ElementRef<'_>) -> bool {
    let mut acc = String::new();
    collect_visible_text(el, &mut acc);
    !acc.trim().is_empty()
}

fn collect_visible_text(el: ElementRef<'_>, out: &mut String) {
    if is_stripped_tag(el.value().name()) {
        return;
    }
    for child in el.children() {
        match child.value() {
            Node::Text(t) => out.push_str(&t.text),
            Node::Element(_) => {
                if let Some(child_el) = ElementRef::wrap(child) {
                    collect_visible_text(child_el, out);
                }
            }
            _ => {}
        }
    }
}

fn find_first_h1(el: ElementRef<'_>) -> Option<String> {
    if is_stripped_tag(el.value().name()) {
        return None;
    }
    if el.value().name() == "h1" {
        let mut s = String::new();
        collect_visible_text(el, &mut s);
        let cleaned = clean_line(&s);
        if !cleaned.is_empty() {
            return Some(cleaned);
        }
    }
    for child in el.children() {
        if let Some(child_el) = ElementRef::wrap(child) {
            if let Some(found) = find_first_h1(child_el) {
                return Some(found);
            }
        }
    }
    None
}

struct HtmlConverter<'a> {
    base_url: Option<&'a Url>,
}

impl<'a> HtmlConverter<'a> {
    fn resolve_href(&self, raw_href: &str) -> Option<String> {
        let href = raw_href.trim();
        if href.is_empty() {
            return None;
        }
        let lower = href.to_ascii_lowercase();
        if lower.starts_with("javascript:")
            || lower.starts_with("vbscript:")
            || lower.starts_with("data:")
        {
            return None;
        }
        if lower.starts_with("http://") || lower.starts_with("https://") {
            return Some(href.to_string());
        }
        if let Some(base) = self.base_url {
            if let Ok(joined) = base.join(href) {
                return Some(joined.to_string());
            }
        }
        Some(href.to_string())
    }

    fn render_block(&self, el: ElementRef<'_>, out: &mut String, list_depth: usize) {
        let tag = el.value().name();
        if is_stripped_tag(tag) || tag == "head" {
            return;
        }

        match tag {
            "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => {
                let level = usize::from(tag.as_bytes()[1] - b'0');
                let text = self.collect_inline(el);
                let trimmed = text.trim();
                if !trimmed.is_empty() {
                    ensure_blank_line(out);
                    for _ in 0..level {
                        out.push('#');
                    }
                    out.push(' ');
                    out.push_str(trimmed);
                    out.push_str("\n\n");
                }
            }
            "p" => {
                let text = self.collect_inline(el);
                let trimmed = text.trim();
                if !trimmed.is_empty() {
                    ensure_blank_line(out);
                    out.push_str(trimmed);
                    out.push_str("\n\n");
                }
            }
            "pre" => {
                let lang = detect_code_language(el);
                let mut raw_code = String::new();
                collect_raw_pre_text(el, &mut raw_code);
                let trimmed_start = raw_code
                    .strip_prefix("\r\n")
                    .or_else(|| raw_code.strip_prefix('\n'))
                    .unwrap_or(&raw_code);
                let code = trimmed_start.trim_end_matches(['\r', '\n', ' ', '\t']);
                if !code.is_empty() {
                    let fence = choose_backtick_fence(code);
                    ensure_blank_line(out);
                    out.push_str(&fence);
                    out.push_str(&lang);
                    out.push('\n');
                    out.push_str(code);
                    out.push('\n');
                    out.push_str(&fence);
                    out.push_str("\n\n");
                }
            }
            "blockquote" => {
                let mut inner = String::new();
                self.render_container_children(el, &mut inner, list_depth);
                let inner_clean = finalize_markdown(&inner);
                if !inner_clean.is_empty() {
                    ensure_blank_line(out);
                    for line in inner_clean.split('\n') {
                        if line.trim().is_empty() {
                            out.push_str(">\n");
                        } else {
                            out.push_str("> ");
                            out.push_str(line);
                            out.push('\n');
                        }
                    }
                    out.push('\n');
                }
            }
            "ul" | "ol" => {
                let ordered = tag == "ol";
                let mut index: usize = el
                    .value()
                    .attr("start")
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(1);
                if list_depth == 0 {
                    ensure_blank_line(out);
                } else {
                    ensure_newline(out);
                }
                self.render_list_children(el, out, list_depth, ordered, &mut index);
                if list_depth == 0 {
                    out.push('\n');
                }
            }
            "hr" => {
                ensure_blank_line(out);
                out.push_str("---\n\n");
            }
            "table" => {
                self.render_table(el, out);
            }
            _ => {
                self.render_container_children(el, out, list_depth);
            }
        }
    }

    fn render_list_children(
        &self,
        parent: ElementRef<'_>,
        out: &mut String,
        list_depth: usize,
        ordered: bool,
        index: &mut usize,
    ) {
        for child in parent.children() {
            let Some(child_el) = ElementRef::wrap(child) else {
                continue;
            };
            let child_tag = child_el.value().name();
            if is_stripped_tag(child_tag) {
                continue;
            }
            if child_tag == "li" {
                let marker = if ordered {
                    let m = format!("{}. ", *index);
                    *index += 1;
                    m
                } else {
                    "- ".to_string()
                };
                self.render_list_item(child_el, out, list_depth, &marker);
            } else {
                self.render_list_children(child_el, out, list_depth, ordered, index);
            }
        }
    }

    fn render_list_item(
        &self,
        li: ElementRef<'_>,
        out: &mut String,
        list_depth: usize,
        marker: &str,
    ) {
        let indent = "  ".repeat(list_depth);
        let mut inline_buf = String::new();
        let mut emitted_header = false;

        let flush_item_line =
            |buf: &mut String, out: &mut String, emitted: &mut bool| {
                let text = buf.trim();
                if !text.is_empty() {
                    ensure_newline(out);
                    out.push_str(&indent);
                    if !*emitted {
                        out.push_str(marker);
                        *emitted = true;
                    } else {
                        out.push_str("  ");
                    }
                    out.push_str(text);
                    out.push('\n');
                }
                buf.clear();
            };

        for child in li.children() {
            match child.value() {
                Node::Text(t) => {
                    push_collapsed_ws(&t.text, &mut inline_buf);
                }
                Node::Element(_) => {
                    let Some(child_el) = ElementRef::wrap(child) else {
                        continue;
                    };
                    let ctag = child_el.value().name();
                    if is_stripped_tag(ctag) {
                        continue;
                    }
                    if ctag == "ul" || ctag == "ol" {
                        flush_item_line(&mut inline_buf, out, &mut emitted_header);
                        if !emitted_header {
                            ensure_newline(out);
                            out.push_str(&indent);
                            out.push_str(marker.trim_end());
                            out.push('\n');
                            emitted_header = true;
                        }
                        self.render_block(child_el, out, list_depth + 1);
                    } else if ctag == "p" || ctag == "div" {
                        flush_item_line(&mut inline_buf, out, &mut emitted_header);
                        let p_text = self.collect_inline(child_el);
                        inline_buf.push_str(&p_text);
                        flush_item_line(&mut inline_buf, out, &mut emitted_header);
                    } else if is_block_tag(ctag) {
                        flush_item_line(&mut inline_buf, out, &mut emitted_header);
                        self.render_block(child_el, out, list_depth + 1);
                    } else {
                        self.append_inline(child_el, &mut inline_buf);
                    }
                }
                _ => {}
            }
        }
        flush_item_line(&mut inline_buf, out, &mut emitted_header);
    }

    fn render_table(&self, table: ElementRef<'_>, out: &mut String) {
        let Ok(tr_sel) = Selector::parse("tr") else {
            return;
        };
        let mut rows: Vec<Vec<String>> = Vec::new();
        for tr in table.select(&tr_sel) {
            if is_inside_stripped_ancestor(tr) {
                continue;
            }
            let mut row = Vec::new();
            for cell_node in tr.children() {
                if let Some(cell_el) = ElementRef::wrap(cell_node) {
                    let ctag = cell_el.value().name();
                    if ctag == "th" || ctag == "td" {
                        let text = clean_line(&self.collect_inline(cell_el)).replace('|', "\\|");
                        row.push(text);
                    }
                }
            }
            if !row.is_empty() {
                rows.push(row);
            }
        }
        if rows.is_empty() {
            return;
        }
        let col_count = rows.iter().map(|r| r.len()).max().unwrap_or(0);
        if col_count == 0 {
            return;
        }

        ensure_blank_line(out);
        for (row_idx, row) in rows.iter().enumerate() {
            out.push('|');
            for col in 0..col_count {
                out.push(' ');
                if let Some(cell) = row.get(col) {
                    out.push_str(cell);
                }
                out.push_str(" |");
            }
            out.push('\n');
            if row_idx == 0 {
                out.push('|');
                for _ in 0..col_count {
                    out.push_str(" --- |");
                }
                out.push('\n');
            }
        }
        out.push('\n');
    }

    fn render_container_children(
        &self,
        container: ElementRef<'_>,
        out: &mut String,
        list_depth: usize,
    ) {
        let mut inline_buf = String::new();
        let flush_inline = |buf: &mut String, out: &mut String| {
            let trimmed = buf.trim();
            if !trimmed.is_empty() {
                ensure_blank_line(out);
                out.push_str(trimmed);
                out.push_str("\n\n");
            }
            buf.clear();
        };

        for child in container.children() {
            match child.value() {
                Node::Text(t) => {
                    push_collapsed_ws(&t.text, &mut inline_buf);
                }
                Node::Element(_) => {
                    let Some(child_el) = ElementRef::wrap(child) else {
                        continue;
                    };
                    let ctag = child_el.value().name();
                    if is_stripped_tag(ctag) || ctag == "head" {
                        continue;
                    }
                    if is_block_tag(ctag) {
                        flush_inline(&mut inline_buf, out);
                        self.render_block(child_el, out, list_depth);
                    } else {
                        self.append_inline(child_el, &mut inline_buf);
                    }
                }
                _ => {}
            }
        }
        flush_inline(&mut inline_buf, out);
    }

    fn collect_inline(&self, el: ElementRef<'_>) -> String {
        let mut buf = String::new();
        for child in el.children() {
            match child.value() {
                Node::Text(t) => push_collapsed_ws(&t.text, &mut buf),
                Node::Element(_) => {
                    if let Some(child_el) = ElementRef::wrap(child) {
                        self.append_inline(child_el, &mut buf);
                    }
                }
                _ => {}
            }
        }
        buf
    }

    fn append_inline(&self, el: ElementRef<'_>, out: &mut String) {
        let tag = el.value().name();
        if is_stripped_tag(tag) {
            return;
        }
        match tag {
            "br" => {
                while out.ends_with(' ') {
                    out.pop();
                }
                out.push('\n');
            }
            "code" => {
                let mut raw = String::new();
                collect_raw_pre_text(el, &mut raw);
                let single_line = clean_line(&raw);
                if !single_line.is_empty() {
                    if single_line.contains('`') {
                        out.push_str("`` ");
                        out.push_str(&single_line);
                        out.push_str(" ``");
                    } else {
                        out.push('`');
                        out.push_str(&single_line);
                        out.push('`');
                    }
                }
            }
            "strong" | "b" => {
                wrap_inline_marker(&self.collect_inline(el), "**", out);
            }
            "em" | "i" => {
                wrap_inline_marker(&self.collect_inline(el), "*", out);
            }
            "del" | "s" => {
                wrap_inline_marker(&self.collect_inline(el), "~~", out);
            }
            "a" => {
                let inner = self.collect_inline(el);
                let label = clean_line(&inner);
                let resolved = el
                    .value()
                    .attr("href")
                    .and_then(|h| self.resolve_href(h));
                match (label.is_empty(), resolved) {
                    (true, Some(url)) => {
                        out.push('<');
                        out.push_str(&url);
                        out.push('>');
                    }
                    (false, Some(url)) => {
                        if inner.starts_with(char::is_whitespace) && !out.ends_with([' ', '\n']) && !out.is_empty() {
                            out.push(' ');
                        }
                        out.push('[');
                        out.push_str(&label);
                        out.push_str("](");
                        out.push_str(&url);
                        out.push(')');
                        if inner.ends_with(char::is_whitespace) {
                            out.push(' ');
                        }
                    }
                    (false, None) => {
                        out.push_str(&inner);
                    }
                    (true, None) => {}
                }
            }
            "img" => {
                let alt = el
                    .value()
                    .attr("alt")
                    .map(clean_line)
                    .unwrap_or_default();
                if let Some(src) = el.value().attr("src").and_then(|s| self.resolve_href(s)) {
                    out.push_str("![");
                    out.push_str(&alt);
                    out.push_str("](");
                    out.push_str(&src);
                    out.push(')');
                }
            }
            _ => {
                for child in el.children() {
                    match child.value() {
                        Node::Text(t) => push_collapsed_ws(&t.text, out),
                        Node::Element(_) => {
                            if let Some(child_el) = ElementRef::wrap(child) {
                                self.append_inline(child_el, out);
                            }
                        }
                        _ => {}
                    }
                }
            }
        }
    }
}

fn wrap_inline_marker(inner: &str, marker: &str, out: &mut String) {
    let trimmed = inner.trim();
    if trimmed.is_empty() {
        return;
    }
    if inner.starts_with(char::is_whitespace) && !out.ends_with([' ', '\n']) && !out.is_empty() {
        out.push(' ');
    }
    out.push_str(marker);
    out.push_str(trimmed);
    out.push_str(marker);
    if inner.ends_with(char::is_whitespace) {
        out.push(' ');
    }
}

fn push_collapsed_ws(text: &str, out: &mut String) {
    for ch in text.chars() {
        if ch.is_ascii_whitespace() || ch == '\u{00A0}' {
            if !out.is_empty() && !out.ends_with([' ', '\n']) {
                out.push(' ');
            }
        } else {
            out.push(ch);
        }
    }
}

fn collect_raw_pre_text(el: ElementRef<'_>, out: &mut String) {
    if is_stripped_tag(el.value().name()) {
        return;
    }
    if el.value().name() == "br" {
        out.push('\n');
        return;
    }
    for child in el.children() {
        match child.value() {
            Node::Text(t) => out.push_str(&t.text),
            Node::Element(_) => {
                if let Some(child_el) = ElementRef::wrap(child) {
                    collect_raw_pre_text(child_el, out);
                }
            }
            _ => {}
        }
    }
}

fn detect_code_language(pre: ElementRef<'_>) -> String {
    if let Some(lang) = extract_lang_from_class(pre.value().attr("class")) {
        return lang;
    }
    for child in pre.children() {
        if let Some(child_el) = ElementRef::wrap(child) {
            if child_el.value().name() == "code" {
                if let Some(lang) = extract_lang_from_class(child_el.value().attr("class")) {
                    return lang;
                }
            }
        }
    }
    String::new()
}

fn extract_lang_from_class(class_attr: Option<&str>) -> Option<String> {
    let classes = class_attr?;
    for token in classes.split_whitespace() {
        if let Some(lang) = token
            .strip_prefix("language-")
            .or_else(|| token.strip_prefix("lang-"))
        {
            let cleaned: String = lang
                .chars()
                .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '+'))
                .collect();
            if !cleaned.is_empty() {
                return Some(cleaned);
            }
        }
    }
    None
}

fn choose_backtick_fence(code: &str) -> String {
    let mut max_run = 0usize;
    let mut current = 0usize;
    for ch in code.chars() {
        if ch == '`' {
            current += 1;
            max_run = max_run.max(current);
        } else {
            current = 0;
        }
    }
    "`".repeat(max_run.max(2) + 1)
}

fn ensure_newline(out: &mut String) {
    if !out.is_empty() && !out.ends_with('\n') {
        out.push('\n');
    }
}

fn ensure_blank_line(out: &mut String) {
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

fn finalize_markdown(raw: &str) -> String {
    MULTI_NEWLINE_RE
        .replace_all(raw, "\n\n")
        .trim()
        .to_string()
}

/// Extract searchable UTF-8 / Markdown text from a local file for FTS5 indexing and agent reading:
/// - `.pdf` -> `extract_pdf`
/// - `.md` / `.txt` / `.csv` / `.json` / `.yaml` / `.yml` / `.rs` / `.py` / `.ts` / `.js` (and related text formats) -> UTF-8 up to 5 MB cap
/// - `.html` / `.htm` -> `extract_html_to_markdown`
/// - Binary files (images, decks, archives, etc.) -> `Ok(None)`
pub fn extract_local_file(path: &Path) -> Result<Option<String>> {
    if !path.exists() {
        return Err(BnError::not_found(format!(
            "file not found: {}",
            path.display()
        )));
    }
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();

    match ext.as_str() {
        "pdf" => {
            if let Some(text) = try_pdftotext(path) {
                if !text.is_empty() {
                    return Ok(Some(text));
                }
            }
            let meta = std::fs::metadata(path)?;
            if meta.len() > crate::kb::fetch::MAX_FETCH_BYTES as u64 {
                return Ok(None);
            }
            let bytes = std::fs::read(path)?;
            let text = extract_pdf(&bytes, None)?;
            Ok(Some(text))
        }
        "html" | "htm" => {
            let Some(html) = read_capped_utf8(path, true)? else {
                return Ok(None);
            };
            let extracted = extract_html_to_markdown(&html, None);
            let out = if !extracted.title.is_empty() && !extracted.markdown.starts_with('#') {
                if extracted.markdown.is_empty() {
                    format!("# {}", extracted.title)
                } else {
                    format!("# {}\n\n{}", extracted.title, extracted.markdown)
                }
            } else {
                extracted.markdown
            };
            Ok(Some(out))
        }
        "md" | "markdown" | "txt" | "text" | "csv" | "tsv" | "json" | "jsonl" | "yaml"
        | "yml" | "toml" | "rs" | "py" | "ts" | "tsx" | "js" | "jsx" | "sh" | "c" | "cc"
        | "cpp" | "h" | "hpp" | "go" | "tex" | "bib" | "xml" | "sql" => {
            read_capped_utf8(path, false)
        }
        _ => Ok(None),
    }
}

fn read_capped_utf8(path: &Path, allow_lossy: bool) -> Result<Option<String>> {
    let file = std::fs::File::open(path)?;
    let mut buf = Vec::new();
    file.take(MAX_TEXT_BYTES).read_to_end(&mut buf)?;
    if buf.contains(&0) {
        return Ok(None);
    }
    match std::str::from_utf8(&buf) {
        Ok(s) => Ok(Some(s.to_string())),
        Err(err) => {
            // If truncation at the 5 MB boundary split a multi-byte UTF-8 codepoint, keep valid prefix.
            if buf.len() as u64 == MAX_TEXT_BYTES && err.error_len().is_none() {
                let valid = &buf[..err.valid_up_to()];
                if let Ok(s) = std::str::from_utf8(valid) {
                    return Ok(Some(s.to_string()));
                }
            }
            if allow_lossy {
                Ok(Some(String::from_utf8_lossy(&buf).into_owned()))
            } else {
                Ok(None)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn pdf_escape(s: &str) -> String {
        s.replace('\\', "\\\\")
            .replace('(', "\\(")
            .replace(')', "\\)")
    }

    /// Construct a valid multi-page ISO 32000-1 PDF-1.4 document with exact xref byte offsets.
    fn build_test_pdf(title: &str, subject: &str, pages: &[&str]) -> Vec<u8> {
        let mut buf: Vec<u8> = Vec::new();
        buf.extend_from_slice(b"%PDF-1.4\n");

        // Object IDs:
        // 1: Catalog
        // 2: Pages
        // 3: Font (/Helvetica)
        // 4 + 2*i: Page i
        // 5 + 2*i: Content stream i
        // 4 + 2*N: Info dictionary
        let total_objs = 4 + 2 * pages.len() + 1;
        let mut offsets = vec![0usize; total_objs];

        let write_obj = |buf: &mut Vec<u8>, offsets: &mut [usize], id: usize, body: &[u8]| {
            offsets[id] = buf.len();
            buf.extend_from_slice(format!("{id} 0 obj\n").as_bytes());
            buf.extend_from_slice(body);
            buf.extend_from_slice(b"\nendobj\n");
        };

        write_obj(
            &mut buf,
            &mut offsets,
            1,
            b"<< /Type /Catalog /Pages 2 0 R >>",
        );

        let kids: String = (0..pages.len())
            .map(|i| format!("{} 0 R", 4 + 2 * i))
            .collect::<Vec<_>>()
            .join(" ");
        let pages_dict = format!("<< /Type /Pages /Kids [{kids}] /Count {} >>", pages.len());
        write_obj(&mut buf, &mut offsets, 2, pages_dict.as_bytes());

        write_obj(
            &mut buf,
            &mut offsets,
            3,
            b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>",
        );

        for (i, page_text) in pages.iter().enumerate() {
            let page_id = 4 + 2 * i;
            let content_id = 5 + 2 * i;

            let mut stream_ops = String::new();
            let mut y = 720i32;
            for line in page_text.split('\n') {
                stream_ops.push_str(&format!(
                    "BT /F1 12 Tf 72 {y} Td ({}) Tj ET\n",
                    pdf_escape(line)
                ));
                y -= 18;
            }
            let stream_bytes = stream_ops.as_bytes();
            let mut stream_obj = Vec::new();
            stream_obj.extend_from_slice(
                format!("<< /Length {} >>\nstream\n", stream_bytes.len()).as_bytes(),
            );
            stream_obj.extend_from_slice(stream_bytes);
            stream_obj.extend_from_slice(b"endstream");

            let page_dict = format!(
                "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources << /Font << /F1 3 0 R >> >> /Contents {content_id} 0 R >>"
            );
            write_obj(&mut buf, &mut offsets, page_id, page_dict.as_bytes());
            write_obj(&mut buf, &mut offsets, content_id, &stream_obj);
        }

        let info_id = 4 + 2 * pages.len();
        let info_dict = format!(
            "<< /Title ({}) /Subject ({}) /Author (Maria Ortiz) >>",
            pdf_escape(title),
            pdf_escape(subject),
        );
        write_obj(&mut buf, &mut offsets, info_id, info_dict.as_bytes());

        let xref_offset = buf.len();
        buf.extend_from_slice(format!("xref\n0 {total_objs}\n").as_bytes());
        buf.extend_from_slice(b"0000000000 65535 f \n");
        for &off in &offsets[1..] {
            buf.extend_from_slice(format!("{off:010} 00000 n \n").as_bytes());
        }
        buf.extend_from_slice(
            format!(
                "trailer\n<< /Size {total_objs} /Root 1 0 R /Info {info_id} 0 R >>\nstartxref\n{xref_offset}\n%%EOF\n"
            )
            .as_bytes(),
        );
        buf
    }

    #[test]
    fn extract_pdf_and_metadata_read_multipage_pdf_and_handle_corrupt_input() {
        let pdf_bytes = build_test_pdf(
            "Submodular Sensor Placement in River Networks",
            "arXiv:2501.12345v1 [cs.LG] doi:10.1145/9876543",
            &[
                "Abstract: Greedy sensor placement achieves near-optimal bounds.",
                "Page two covers legibility metrics.",
                "Page three appendix details.",
            ],
        );

        // Pure-Rust lopdf path (`pdf_path: None`)
        let full_text = extract_pdf(&pdf_bytes, None).unwrap();
        assert!(full_text.contains("Greedy sensor placement"));
        assert!(full_text.contains("Page two covers legibility metrics."));
        assert!(full_text.contains("Page three appendix details."));

        // Metadata + first 2 pages only
        let (title, meta_blob, first_two) = extract_pdf_metadata(&pdf_bytes);
        assert_eq!(title, "Submodular Sensor Placement in River Networks");
        assert!(meta_blob.contains("arXiv:2501.12345v1"));
        assert!(meta_blob.contains("10.1145/9876543"));
        assert!(first_two.contains("Greedy sensor placement"));
        assert!(first_two.contains("Page two covers legibility metrics."));
        assert!(!first_two.contains("Page three appendix details."));

        // Malformed PDF bytes never panic
        assert!(extract_pdf(b"", None).is_err());
        assert!(extract_pdf(b"not a pdf at all", None).is_err());
        let (bad_t, bad_m, bad_p) = extract_pdf_metadata(b"%PDF-1.4\ncorrupt");
        assert!(bad_t.is_empty() && bad_m.is_empty() && bad_p.is_empty());
    }

    #[test]
    fn clean_pdf_text_normalizes_ligatures_and_hyphenated_line_wraps() {
        let raw = "Ef\u{fb01}cient work\u{fb02}ow for submod-\n  ular max-\nimization\x0c\n\n\nSection 2";
        let cleaned = clean_pdf_text(raw);
        assert_eq!(
            cleaned,
            "Efficient workflow for submodular maximization\n\nSection 2"
        );
    }

    #[test]
    fn extract_html_to_markdown_strips_chrome_and_converts_elements() {
        let html = r#"
        <!doctype html>
        <html>
          <head>
            <title>Sensor Post — Lab Site</title>
            <meta property="og:title" content="Sensor Placement Guide">
            <meta name="author" content="Maria Ortiz">
            <meta property="og:site_name" content="River Lab">
            <style>.hidden { display: none; }</style>
            <script>window.track("secret");</script>
          </head>
          <body>
            <header>Top Banner Noise</header>
            <nav><a href="/login">Login</a></nav>
            <article>
              <h1>Sensor Placement Guide</h1>
              <p>We test <strong>submodular</strong> objectives with <a href="/docs/method">our method</a> and <code>k = 10</code>.</p>
              <ul>
                <li>Greedy baseline</li>
                <li>Lazy evaluations</li>
              </ul>
              <blockquote><p>Measure twice, deploy once.</p></blockquote>
              <pre><code class="language-python">def score(S):
    return len(S)</code></pre>
            </article>
            <aside>Related Ads</aside>
            <footer>Copyright 2026</footer>
            <noscript>Enable JS</noscript>
          </body>
        </html>
        "#;

        let extracted =
            extract_html_to_markdown(html, Some("https://riverlab.org/blog/sensors"));
        assert_eq!(extracted.title, "Sensor Placement Guide");
        assert_eq!(extracted.author.as_deref(), Some("Maria Ortiz"));
        assert_eq!(extracted.site_name.as_deref(), Some("River Lab"));

        assert!(!extracted.markdown.contains("Top Banner Noise"));
        assert!(!extracted.markdown.contains("Login"));
        assert!(!extracted.markdown.contains("Related Ads"));
        assert!(!extracted.markdown.contains("Copyright 2026"));
        assert!(!extracted.markdown.contains("Enable JS"));
        assert!(!extracted.markdown.contains("window.track"));

        assert!(extracted.markdown.contains("# Sensor Placement Guide"));
        assert!(extracted.markdown.contains(
            "We test **submodular** objectives with [our method](https://riverlab.org/docs/method) and `k = 10`."
        ));
        assert!(extracted.markdown.contains("- Greedy baseline\n- Lazy evaluations"));
        assert!(extracted.markdown.contains("> Measure twice, deploy once."));
        assert!(
            extracted
                .markdown
                .contains("```python\ndef score(S):\n    return len(S)\n```")
        );
    }

    #[test]
    fn extract_local_file_dispatches_by_extension_and_skips_binaries() {
        let dir = TempDir::new().unwrap();

        let md_path = dir.path().join("notes.md");
        std::fs::write(&md_path, "# Local Note\n\nPlain text.\n").unwrap();
        assert_eq!(
            extract_local_file(&md_path).unwrap().as_deref(),
            Some("# Local Note\n\nPlain text.\n")
        );

        let rs_path = dir.path().join("lib.rs");
        std::fs::write(&rs_path, "pub fn answer() -> i32 { 42 }\n").unwrap();
        assert_eq!(
            extract_local_file(&rs_path).unwrap().as_deref(),
            Some("pub fn answer() -> i32 { 42 }\n")
        );

        let html_path = dir.path().join("page.html");
        std::fs::write(
            &html_path,
            "<html><head><title>Saved Page</title></head><body><p>Saved body.</p></body></html>",
        )
        .unwrap();
        let html_extracted = extract_local_file(&html_path).unwrap().unwrap();
        assert!(html_extracted.contains("# Saved Page"));
        assert!(html_extracted.contains("Saved body."));

        let pdf_path = dir.path().join("paper.pdf");
        let pdf_bytes = build_test_pdf("Test Paper", "", &["PDF file extraction works."]);
        std::fs::write(&pdf_path, &pdf_bytes).unwrap();
        let pdf_extracted = extract_local_file(&pdf_path).unwrap().unwrap();
        assert!(pdf_extracted.contains("PDF file extraction works."));

        let png_path = dir.path().join("diagram.png");
        std::fs::write(&png_path, [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]).unwrap();
        assert_eq!(extract_local_file(&png_path).unwrap(), None);

        let zip_path = dir.path().join("archive.zip");
        std::fs::write(&zip_path, [b'P', b'K', 0x03, 0x04, 0x00]).unwrap();
        assert_eq!(extract_local_file(&zip_path).unwrap(), None);
    }
}
