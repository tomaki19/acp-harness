//! Browser tool: a text-oriented fetcher.
//!
//! Deliberately not a headless browser. It fetches a URL and reduces the
//! response to readable text. What makes it *safe* is the request guard:
//!
//! * scheme restricted to http/https;
//! * host must match the configured allowlist (if any);
//! * every hostname is resolved and **all** resulting addresses must be
//!   public unless private networks are explicitly permitted;
//! * redirects are followed manually so each hop is re-checked;
//! * response size and time are bounded.

use std::net::{IpAddr, Ipv4Addr};
use std::time::Duration;

use serde_json::Value;
use tokio_util::sync::CancellationToken;

use super::ToolOutcome;
use crate::config::BrowserConfig;

pub async fn fetch_url(
    http: &reqwest::Client,
    config: &BrowserConfig,
    args: &Value,
    cancel: &CancellationToken,
) -> ToolOutcome {
    if !config.enabled {
        return ToolOutcome::err("the browser tool is disabled in configuration");
    }
    let Some(raw) = args.get("url").and_then(Value::as_str) else {
        return ToolOutcome::err("missing required argument: url");
    };
    let max_bytes = args
        .get("max_bytes")
        .and_then(Value::as_u64)
        .map(|n| n as usize)
        .unwrap_or(config.max_bytes)
        .min(config.max_bytes);

    let mut url = match reqwest::Url::parse(raw) {
        Ok(url) => url,
        Err(e) => return ToolOutcome::err(format!("invalid URL {raw:?}: {e}")),
    };

    for hop in 0..=config.max_redirects {
        if let Err(e) = check_target(&url, config).await {
            return ToolOutcome::err(e);
        }

        let request = http.get(url.clone());
        let response = tokio::select! {
            biased;
            _ = cancel.cancelled() => return ToolOutcome::err("fetch cancelled"),
            result = request.send() => match result {
                Ok(response) => response,
                Err(e) => return ToolOutcome::err(format!("fetching {url}: {e}")),
            },
        };

        let status = response.status();
        if status.is_redirection() {
            let Some(location) = response.headers().get(reqwest::header::LOCATION) else {
                return ToolOutcome::err(format!("{url} returned {status} without a Location header"));
            };
            let Ok(location) = location.to_str() else {
                return ToolOutcome::err("redirect Location was not valid UTF-8");
            };
            url = match url.join(location) {
                Ok(next) => next,
                Err(e) => return ToolOutcome::err(format!("invalid redirect target: {e}")),
            };
            if hop == config.max_redirects {
                return ToolOutcome::err(format!(
                    "too many redirects (limit {})",
                    config.max_redirects
                ));
            }
            tracing::debug!(%url, "following redirect");
            continue;
        }

        if !status.is_success() {
            return ToolOutcome::err(format!("{url} returned {status}"));
        }

        let content_type = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string();

        let body = match read_capped(response, max_bytes, cancel).await {
            Ok(body) => body,
            Err(e) => return ToolOutcome::err(e),
        };

        let text = if content_type.contains("html") {
            html_to_text(&body)
        } else if content_type.starts_with("text/") || content_type.contains("json")
            || content_type.contains("xml") || content_type.is_empty()
        {
            body
        } else {
            return ToolOutcome::err(format!(
                "unsupported content type {content_type:?}; this tool reads text only"
            ));
        };

        let trimmed = collapse_blank_lines(&text);
        let header = format!("{url} ({status}, {content_type})\n");
        let mut out = format!("{header}{trimmed}");
        if out.len() >= max_bytes {
            out.push_str("\n… [response truncated at max_bytes]");
        }
        return ToolOutcome::ok(out);
    }

    ToolOutcome::err("redirect limit reached")
}

/// Rejects URLs that would let the model reach the host's own services.
async fn check_target(url: &reqwest::Url, config: &BrowserConfig) -> Result<(), String> {
    let scheme = url.scheme();
    if scheme != "http" && scheme != "https" {
        return Err(format!("scheme {scheme:?} is not allowed; use http or https"));
    }
    let host = url.host_str().ok_or_else(|| "URL has no host".to_string())?;

    if !config.allowed_domains.is_empty() && !domain_allowed(host, &config.allowed_domains) {
        return Err(format!(
            "host {host:?} is not in browser.allowed_domains ({})",
            config.allowed_domains.join(", ")
        ));
    }

    if config.allow_private_networks {
        return Ok(());
    }

    let port = url.port_or_known_default().unwrap_or(80);
    if let Ok(ip) = host.parse::<IpAddr>() {
        if !is_public(ip) {
            return Err(format!("address {ip} is private or loopback; refusing to fetch"));
        }
        return Ok(());
    }

    let resolved = tokio::net::lookup_host((host, port))
        .await
        .map_err(|e| format!("resolving {host}: {e}"))?;
    let mut any = false;
    for addr in resolved {
        any = true;
        if !is_public(addr.ip()) {
            return Err(format!(
                "{host} resolves to {} — private or loopback address refused",
                addr.ip()
            ));
        }
    }
    if !any {
        return Err(format!("{host} did not resolve to any address"));
    }
    Ok(())
}

/// Whether `host` matches the allowlist. A leading dot is ignored, and a
/// suffix match must fall on a label boundary so `evil-example.com` does not
/// match `example.com`.
fn domain_allowed(host: &str, allowed: &[String]) -> bool {
    let host = host.to_ascii_lowercase();
    allowed.iter().any(|entry| {
        let entry = entry.trim().trim_start_matches('.').to_ascii_lowercase();
        if entry.is_empty() {
            return false;
        }
        host == entry || host.ends_with(&format!(".{entry}"))
    })
}

/// Public, routable addresses only.
fn is_public(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_public_v4(v4),
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return is_public_v4(v4);
            }
            !(v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                // unique local fc00::/7
                || (v6.segments()[0] & 0xfe00) == 0xfc00
                // link local fe80::/10
                || (v6.segments()[0] & 0xffc0) == 0xfe80)
        }
    }
}

fn is_public_v4(ip: Ipv4Addr) -> bool {
    let octets = ip.octets();
    let private = ip.is_loopback()
        || ip.is_private()
        || ip.is_link_local()
        || ip.is_broadcast()
        || ip.is_documentation()
        || ip.is_unspecified()
        || ip.is_multicast()
        // 100.64.0.0/10 carrier-grade NAT
        || (octets[0] == 100 && (64..128).contains(&octets[1]))
        // 192.0.0.0/24 IETF protocol assignments
        || (octets[0] == 192 && octets[1] == 0 && octets[2] == 0)
        // 198.18.0.0/15 benchmarking
        || (octets[0] == 198 && (18..20).contains(&octets[1]))
        // 240.0.0.0/4 reserved
        || octets[0] >= 240;
    !private
}

async fn read_capped(
    response: reqwest::Response,
    max_bytes: usize,
    cancel: &CancellationToken,
) -> Result<String, String> {
    use futures_util::StreamExt;

    let mut stream = response.bytes_stream();
    let mut buffer: Vec<u8> = Vec::new();
    loop {
        let next = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err("fetch cancelled".into()),
            timeout = tokio::time::timeout(Duration::from_secs(60), stream.next()) => {
                match timeout {
                    Ok(next) => next,
                    Err(_) => return Err("timed out reading response body".into()),
                }
            }
        };
        let Some(chunk) = next else { break };
        let chunk = chunk.map_err(|e| format!("reading body: {e}"))?;
        let remaining = max_bytes.saturating_sub(buffer.len());
        if remaining == 0 {
            break;
        }
        buffer.extend_from_slice(&chunk[..chunk.len().min(remaining)]);
        if buffer.len() >= max_bytes {
            break;
        }
    }
    Ok(String::from_utf8_lossy(&buffer).to_string())
}

/// Reduces HTML to readable text: drops non-content elements, turns block
/// boundaries into newlines, and decodes the common entities.
fn html_to_text(html: &str) -> String {
    let mut out = String::with_capacity(html.len() / 2);
    let mut rest = html;

    // Elements whose content is never readable text.
    const SKIP: [&str; 6] = ["script", "style", "noscript", "template", "svg", "head"];

    while !rest.is_empty() {
        let Some(open) = rest.find('<') else {
            out.push_str(&decode_entities(rest));
            break;
        };
        out.push_str(&decode_entities(&rest[..open]));
        let after = &rest[open..];

        // Comment or declaration.
        if after.starts_with("<!--") {
            match after.find("-->") {
                Some(end) => rest = &after[end + 3..],
                None => break,
            }
            continue;
        }
        let Some(close) = after.find('>') else {
            break;
        };
        let tag = &after[1..close];
        let tag_lower = tag.to_ascii_lowercase();

        // Skip whole subtrees for non-content elements.
        let name: String = tag_lower
            .trim_start_matches('/')
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric())
            .collect();
        if !tag_lower.starts_with('/') && SKIP.contains(&name.as_str()) {
            let closing = format!("</{name}");
            match rest[open..].to_ascii_lowercase().find(&closing) {
                Some(end) => {
                    let tail = &rest[open + end..];
                    let skip_to = tail.find('>').map_or(rest.len() - open, |i| end + i + 1);
                    rest = &rest[open + skip_to..];
                }
                None => break,
            }
            continue;
        }

        // Block-level boundaries become newlines; everything else is spacing.
        // Separators are only inserted when the buffer does not already end in
        // whitespace, so `<b>x</b>` does not produce doubled spaces.
        const BLOCK: [&str; 20] = [
            "p", "div", "br", "li", "tr", "h1", "h2", "h3", "h4", "h5", "h6", "section",
            "article", "header", "footer", "table", "ul", "ol", "blockquote", "pre",
        ];
        if BLOCK.contains(&name.as_str()) {
            push_separator(&mut out, '\n');
        } else {
            push_separator(&mut out, ' ');
        }
        rest = &after[close + 1..];
    }
    collapse_blank_lines(&out)
}

/// Appends `ch` unless the buffer already ends in equivalent whitespace.
fn push_separator(out: &mut String, ch: char) {
    if out.is_empty() {
        return;
    }
    let last = out.chars().next_back();
    match ch {
        '\n' => {
            if last != Some('\n') {
                out.push('\n');
            }
        }
        other => {
            if last != Some(' ') && last != Some('\n') && last != Some('\t') {
                out.push(other);
            }
        }
    }
}

fn decode_entities(text: &str) -> String {
    if !text.contains('&') {
        return text.to_string();
    }
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(position) = rest.find('&') {
        out.push_str(&rest[..position]);
        let tail = &rest[position..];
        let Some(end) = tail.find(';').filter(|end| *end <= 10) else {
            out.push('&');
            rest = &tail[1..];
            continue;
        };
        let entity = &tail[1..end];
        let decoded = match entity {
            "amp" => Some('&'),
            "lt" => Some('<'),
            "gt" => Some('>'),
            "quot" => Some('"'),
            "apos" | "#39" => Some('\''),
            "nbsp" => Some(' '),
            "mdash" => Some('—'),
            "ndash" => Some('–'),
            "hellip" => Some('…'),
            other => other
                .strip_prefix('#')
                .and_then(|digits| {
                    if let Some(hex) = digits.strip_prefix('x').or_else(|| digits.strip_prefix('X')) {
                        u32::from_str_radix(hex, 16).ok()
                    } else {
                        digits.parse::<u32>().ok()
                    }
                })
                .and_then(char::from_u32),
        };
        match decoded {
            Some(ch) => {
                out.push(ch);
                rest = &tail[end + 1..];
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

fn collapse_blank_lines(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut blank_run = 0;
    for line in text.lines() {
        let trimmed = line.trim_end();
        if trimmed.trim().is_empty() {
            blank_run += 1;
            if blank_run > 1 {
                continue;
            }
            out.push('\n');
        } else {
            blank_run = 0;
            out.push_str(trimmed.trim_start());
            out.push('\n');
        }
    }
    out.trim().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_tags_and_scripts() {
        let html = "<html><head><title>t</title><style>body{color:red}</style></head>\
                    <body><h1>Title</h1><p>Hello <b>world</b>.</p>\
                    <script>alert('x')</script></body></html>";
        let text = html_to_text(html);
        assert!(text.contains("Title"), "{text}");
        assert!(text.contains("Hello world"), "{text}");
        assert!(!text.contains("alert"), "{text}");
        assert!(!text.contains("color:red"), "{text}");
        assert!(!text.contains('<'));
    }

    #[test]
    fn decodes_entities() {
        assert_eq!(decode_entities("a &amp; b &lt;c&gt; &#65; &#x42; &nbsp;d"), "a & b <c> A B  d");
        assert_eq!(decode_entities("100 & not-an-entity"), "100 & not-an-entity");
    }

    #[test]
    fn collapses_blank_line_runs() {
        assert_eq!(collapse_blank_lines("a\n\n\n\nb\n"), "a\n\nb");
    }

    #[test]
    fn private_ranges_are_not_public() {
        for ip in [
            "127.0.0.1",
            "10.0.0.1",
            "192.168.1.1",
            "172.16.0.1",
            "169.254.1.1",
            "100.64.0.1",
            "0.0.0.0",
            "::1",
            "fc00::1",
            "fe80::1",
            "::ffff:127.0.0.1",
        ] {
            let parsed: IpAddr = ip.parse().unwrap();
            assert!(!is_public(parsed), "{ip} should not be public");
        }
        for ip in ["8.8.8.8", "1.1.1.1", "2606:4700:4700::1111"] {
            let parsed: IpAddr = ip.parse().unwrap();
            assert!(is_public(parsed), "{ip} should be public");
        }
    }

    #[tokio::test]
    async fn refuses_loopback_and_bad_schemes() {
        let config = BrowserConfig::default();
        let url = reqwest::Url::parse("http://127.0.0.1:13305/v1/models").unwrap();
        assert!(check_target(&url, &config).await.is_err());

        let url = reqwest::Url::parse("file:///etc/passwd").unwrap();
        assert!(check_target(&url, &config).await.is_err());

        let url = reqwest::Url::parse("http://localhost/").unwrap();
        assert!(check_target(&url, &config).await.is_err());
    }

    #[test]
    fn domain_allowlist_matches_on_label_boundaries() {
        let allowed = vec!["example.com".to_string()];
        assert!(domain_allowed("example.com", &allowed));
        assert!(domain_allowed("docs.example.com", &allowed));
        assert!(domain_allowed("DOCS.Example.COM", &allowed));
        assert!(!domain_allowed("evil-example.com", &allowed));
        assert!(!domain_allowed("example.com.evil.net", &allowed));
    }

    #[tokio::test]
    async fn allowlist_does_not_bypass_the_private_address_check() {
        let mut config = BrowserConfig::default();
        config.allowed_domains = vec!["localhost".into()];
        // Explicitly allowlisted, but still loopback: refused anyway.
        let url = reqwest::Url::parse("http://localhost:8080/").unwrap();
        let error = check_target(&url, &config).await.unwrap_err();
        assert!(error.contains("private or loopback"), "{error}");
    }
}
