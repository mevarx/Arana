//! `arana feed <url>` — RSS 2.0, Atom, and JSON Feed reader with autodiscovery.

use reach_core::{envelope, make_item, ReachError, Result};
use reach_tools::ssrf;
use regex::Regex;
use serde_json::{json, Value};
use std::sync::LazyLock;
use std::time::{Duration, Instant};
use url::Url;

const MAX_FEED_BYTES: u64 = 2 * 1024 * 1024;
const DEFAULT_LIMIT: usize = 20;
const MAX_LIMIT: usize = 100;
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);
const USAGE: &str = "usage: arana feed <url> [--limit N] [--timeout SECONDS]";

pub async fn command(args: &[String]) -> Value {
    let started = Instant::now();
    let elapsed = || started.elapsed().as_millis() as u64;
    let fail = |error: ReachError| {
        envelope(
            Some("feed"),
            Some("read"),
            None,
            vec![],
            elapsed(),
            vec![],
            Some(error),
        )
    };

    let (target, limit, timeout) = match parse_args(args) {
        Ok(parsed) => parsed,
        Err(error) => return fail(error),
    };

    let url = match ssrf::normalize_public_http_url(&target) {
        Ok(u) => u,
        Err(error) => return fail(error),
    };

    let bytes = match ssrf::safe_fetch(&url, MAX_FEED_BYTES, timeout).await {
        Ok(b) => b,
        Err(error) => return fail(error),
    };
    let body = String::from_utf8_lossy(&bytes);

    let (kind, mut items, feed_url) = match parse_feed(&body, &url) {
        Ok(parsed) => (parsed.0, parsed.1, url.clone()),
        Err(_) => {
            let Some(discovered) = discover_feed_url(&body, &url) else {
                return fail(ReachError::new(
                    "UPSTREAM_BROKEN",
                    "URL did not return an RSS, Atom, or JSON Feed (and no alternate feed link was found)",
                ));
            };
            let discovered = match ssrf::normalize_public_http_url(&discovered) {
                Ok(u) => u,
                Err(error) => return fail(error),
            };
            let remaining = timeout.saturating_sub(started.elapsed());
            if remaining.is_zero() {
                return fail(ReachError::new("TIMEOUT", "feed autodiscovery ran out of time"));
            }
            let feed_bytes = match ssrf::safe_fetch(&discovered, MAX_FEED_BYTES, remaining).await {
                Ok(b) => b,
                Err(error) => return fail(error),
            };
            let feed_body = String::from_utf8_lossy(&feed_bytes);
            match parse_feed(&feed_body, &discovered) {
                Ok(parsed) => (parsed.0, parsed.1, discovered),
                Err(error) => return fail(error),
            }
        }
    };

    items.truncate(limit);
    let mut attempt = json!({"backend": kind, "result": "ok", "url": feed_url});
    if feed_url != url {
        attempt["autodiscovered_from"] = json!(url);
    }
    envelope(
        Some("feed"),
        Some("read"),
        Some(kind),
        items,
        elapsed(),
        vec![attempt],
        None,
    )
}

fn parse_args(args: &[String]) -> Result<(String, usize, Duration)> {
    let mut target: Option<String> = None;
    let mut limit = DEFAULT_LIMIT;
    let mut timeout = DEFAULT_TIMEOUT;
    let mut literal = false;
    let mut index = 0;

    while index < args.len() {
        let arg = args[index].as_str();
        if !literal && arg == "--" {
            literal = true;
            index += 1;
            continue;
        }
        if !literal && arg.starts_with("--") {
            match arg {
                "--limit" => {
                    index += 1;
                    let value = args
                        .get(index)
                        .ok_or_else(|| ReachError::new("BAD_INPUT", "--limit requires a number"))?;
                    limit = value
                        .parse::<usize>()
                        .ok()
                        .filter(|n| (1..=MAX_LIMIT).contains(n))
                        .ok_or_else(|| {
                            ReachError::new(
                                "BAD_INPUT",
                                format!("--limit must be between 1 and {MAX_LIMIT}"),
                            )
                        })?;
                }
                "--timeout" => {
                    index += 1;
                    let value = args.get(index).ok_or_else(|| {
                        ReachError::new("BAD_INPUT", "--timeout requires seconds")
                    })?;
                    let secs = value
                        .parse::<u64>()
                        .ok()
                        .filter(|n| (1..=120).contains(n))
                        .ok_or_else(|| {
                            ReachError::new("BAD_INPUT", "--timeout must be between 1 and 120")
                        })?;
                    timeout = Duration::from_secs(secs);
                }
                _ => {
                    return Err(ReachError::new(
                        "BAD_INPUT",
                        format!("unknown flag '{arg}'; {USAGE}"),
                    ));
                }
            }
        } else if target.is_none() {
            target = Some(arg.to_string());
        } else {
            return Err(ReachError::new(
                "BAD_INPUT",
                format!("unexpected argument '{arg}'; {USAGE}"),
            ));
        }
        index += 1;
    }

    let target = target
        .ok_or_else(|| ReachError::new("BAD_INPUT", format!("feed requires a URL; {USAGE}")))?;
    Ok((target, limit, timeout))
}

fn parse_feed(body: &str, base_url: &str) -> Result<(&'static str, Vec<Value>)> {
    let trimmed = body.trim_start();
    if trimmed.starts_with('{') {
        return parse_json_feed(trimmed).map(|items| ("json-feed", items));
    }
    if trimmed.contains("<entry") && (trimmed.contains("<feed") || trimmed.contains("w3.org/2005/Atom")) {
        let items = parse_atom(trimmed, base_url);
        if !items.is_empty() {
            return Ok(("atom", items));
        }
    }
    if trimmed.contains("<item") && (trimmed.contains("<rss") || trimmed.contains("<channel")) {
        let items = parse_rss(trimmed, base_url);
        if !items.is_empty() {
            return Ok(("rss", items));
        }
    }
    Err(ReachError::new("UPSTREAM_BROKEN", "unrecognized feed format"))
}

fn parse_json_feed(body: &str) -> Result<Vec<Value>> {
    let value: Value = serde_json::from_str(body)
        .map_err(|_| ReachError::new("UPSTREAM_BROKEN", "invalid JSON feed"))?;
    let Some(items) = value.get("items").and_then(Value::as_array) else {
        return Err(ReachError::new("UPSTREAM_BROKEN", "JSON feed missing items"));
    };
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let title = item.get("title").and_then(Value::as_str).map(str::to_string);
        let url = item
            .get("url")
            .or_else(|| item.get("external_url"))
            .and_then(Value::as_str)
            .map(str::to_string);
        let author = item
            .get("authors")
            .and_then(Value::as_array)
            .and_then(|arr| arr.first())
            .and_then(|a| a.get("name"))
            .or_else(|| item.get("author").and_then(|a| a.get("name")))
            .and_then(Value::as_str)
            .map(str::to_string);
        let published = item
            .get("date_published")
            .or_else(|| item.get("date_modified"))
            .and_then(Value::as_str)
            .map(str::to_string);
        let text = item
            .get("content_text")
            .or_else(|| item.get("summary"))
            .or_else(|| item.get("content_html"))
            .and_then(Value::as_str)
            .map(|s| s.trim().to_string());
        out.push(make_item(title, url, author, published, text, Value::Null));
    }
    Ok(out)
}

fn parse_rss(body: &str, base_url: &str) -> Vec<Value> {
    static ITEM_RE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?is)<item\b[^>]*>(.*?)</item>").expect("rss item regex"));
    ITEM_RE
        .captures_iter(body)
        .map(|cap| {
            let block = &cap[1];
            let title = extract_tag(block, "title");
            let url = extract_tag(block, "link").map(|l| resolve_url(&l, base_url));
            let author = extract_tag(block, "dc:creator").or_else(|| extract_tag(block, "author"));
            let published = extract_tag(block, "pubDate");
            let text = extract_tag(block, "content:encoded")
                .or_else(|| extract_tag(block, "description"));
            make_item(title, url, author, published, text, Value::Null)
        })
        .collect()
}

fn parse_atom(body: &str, base_url: &str) -> Vec<Value> {
    static ENTRY_RE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?is)<entry\b[^>]*>(.*?)</entry>").expect("atom entry regex"));
    static LINK_RE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#"(?is)<link\b[^>]*\bhref\s*=\s*["']([^"']+)["'][^>]*>"#)
            .expect("atom link regex")
    });
    ENTRY_RE
        .captures_iter(body)
        .map(|cap| {
            let block = &cap[1];
            let title = extract_tag(block, "title");
            let url = LINK_RE
                .captures(block)
                .map(|c| resolve_url(&unescape_xml(&c[1]), base_url));
            let author = extract_tag(block, "name");
            let published =
                extract_tag(block, "published").or_else(|| extract_tag(block, "updated"));
            let text = extract_tag(block, "content").or_else(|| extract_tag(block, "summary"));
            make_item(title, url, author, published, text, Value::Null)
        })
        .collect()
}

fn discover_feed_url(html: &str, base_url: &str) -> Option<String> {
    static LINK_TAG: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?is)<link\b[^>]*>").expect("link tag regex"));
    static HREF_RE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r#"(?i)\bhref\s*=\s*["']([^"']+)["']"#).expect("href regex"));
    for m in LINK_TAG.find_iter(html) {
        let tag = m.as_str().to_ascii_lowercase();
        if !tag.contains("alternate") {
            continue;
        }
        if tag.contains("application/rss+xml")
            || tag.contains("application/atom+xml")
            || tag.contains("application/feed+json")
        {
            if let Some(cap) = HREF_RE.captures(m.as_str()) {
                return Some(resolve_url(&unescape_xml(&cap[1]), base_url));
            }
        }
    }
    None
}

fn extract_tag(block: &str, tag: &str) -> Option<String> {
    let pattern = format!(
        r"(?is)<{}(?:\s[^>]*)?>(.*?)</{}>",
        regex::escape(tag),
        regex::escape(tag)
    );
    let re = Regex::new(&pattern).ok()?;
    let raw = re.captures(block)?.get(1)?.as_str().trim();
    let stripped = if let Some(inner) = raw
        .strip_prefix("<![CDATA[")
        .and_then(|s| s.strip_suffix("]]>"))
    {
        inner
    } else {
        raw
    };
    let clean = unescape_xml(stripped).trim().to_string();
    if clean.is_empty() {
        None
    } else {
        Some(clean)
    }
}

fn unescape_xml(input: &str) -> String {
    input
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&amp;", "&")
}

fn resolve_url(candidate: &str, base_url: &str) -> String {
    Url::parse(base_url)
        .ok()
        .and_then(|base| base.join(candidate).ok())
        .map(|u| u.to_string())
        .unwrap_or_else(|| candidate.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_rss_feed() {
        let xml = r#"<?xml version="1.0"?>
        <rss version="2.0"><channel><title>Test</title>
        <item>
            <title><![CDATA[Hello & World]]></title>
            <link>/post/1</link>
            <dc:creator>Ada</dc:creator>
            <pubDate>Mon, 23 Dec 2026 09:00:00 GMT</pubDate>
            <description>Body text &amp; more</description>
        </item>
        </channel></rss>"#;
        let (kind, items) = parse_feed(xml, "https://example.com/feed.xml").unwrap();
        assert_eq!(kind, "rss");
        assert_eq!(items.len(), 1);
        assert_eq!(items[0]["title"], "Hello & World");
        assert_eq!(items[0]["url"], "https://example.com/post/1");
        assert_eq!(items[0]["author"], "Ada");
        assert_eq!(items[0]["text"], "Body text & more");
    }

    #[test]
    fn parses_atom_feed() {
        let xml = r#"<?xml version="1.0"?>
        <feed xmlns="http://www.w3.org/2005/Atom">
        <entry>
            <title>Atom Post</title>
            <link href="https://example.com/atom/1" />
            <author><name>Grace</name></author>
            <published>2026-12-23T00:00:00Z</published>
            <summary>Atom summary</summary>
        </entry>
        </feed>"#;
        let (kind, items) = parse_feed(xml, "https://example.com/atom.xml").unwrap();
        assert_eq!(kind, "atom");
        assert_eq!(items.len(), 1);
        assert_eq!(items[0]["title"], "Atom Post");
        assert_eq!(items[0]["author"], "Grace");
    }

    #[test]
    fn parses_json_feed() {
        let raw = r#"{"version":"https://jsonfeed.org/version/1.1","items":[{"title":"JF","url":"https://example.com/jf","authors":[{"name":"Lin"}],"date_published":"2026-12-23","content_text":"Hello"}]}"#;
        let (kind, items) = parse_feed(raw, "https://example.com/feed.json").unwrap();
        assert_eq!(kind, "json-feed");
        assert_eq!(items[0]["title"], "JF");
        assert_eq!(items[0]["author"], "Lin");
    }

    #[test]
    fn discovers_alternate_feed_link() {
        let html = r#"<html><head><link rel="alternate" type="application/rss+xml" href="/rss.xml" /></head></html>"#;
        assert_eq!(
            discover_feed_url(html, "https://example.com/blog/"),
            Some("https://example.com/rss.xml".to_string())
        );
    }
}
