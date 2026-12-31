//! Browser tool: a text-oriented fetcher.
//!
//! Deliberately not a headless browser. It fetches a URL and reduces the
//! response to readable text. What makes it *safe* is the request guard:
//!
//! * scheme restricted to http/https;
//! * host must match the configured allowlist (if any);
//! * every hostname is resolved and **all** resulting addresses must be
//!   public unless private networks are explicitly permitted;
//! * the client's own resolver applies the same rule at connect time, so a
//!   name that answers publicly for the check and privately for the connection
//!   (DNS rebinding) is refused;
//! * redirects are followed manually so each hop is re-checked;
//! * response size and time are bounded.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

use std::time::Duration;

use async_trait::async_trait;
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use super::{ToolOutcome, floor_boundary};
use crate::config::BrowserConfig;

/// A resolver that refuses to hand back a private address.
///
/// Checking a URL's host with a separate lookup is not enough: the name is
/// resolved twice — once for the check, once by the HTTP client — and a hostile
/// name can answer publicly the first time and with `127.0.0.1` the second. This
/// applies the same rule at connect time, which is the only lookup that matters
/// for where the bytes go.
#[derive(Debug, Clone, Copy)]
pub struct PublicOnlyResolver {
    pub allow_private: bool,
}

impl reqwest::dns::Resolve for PublicOnlyResolver {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        let host = name.as_str().to_string();
        let allow_private = self.allow_private;
        Box::pin(async move {
            let resolved = tokio::net::lookup_host((host.as_str(), 0)).await?;
            let addresses: Vec<SocketAddr> = resolved.collect();
            if !allow_private {
                if addresses.is_empty() {
                    return Err(format!("{host} did not resolve to any address").into());
                }
                if let Some(bad) = addresses.iter().find(|addr| !is_public(addr.ip())) {
                    return Err(format!(
                        "{host} resolves to {} — private or loopback address refused",
                        bad.ip()
                    )
                    .into());
                }
            }
            let iter: reqwest::dns::Addrs = Box::new(addresses.into_iter());
            Ok(iter)
        })
    }
}

/// Asks before the first request to a site, and says why it was refused.
#[async_trait]
pub trait SiteGate: Send + Sync {
    async fn refuses(&self, url: &reqwest::Url, site: &str) -> Option<ToolOutcome>;
}

/// What an approval covers: the host, with its port unless that is the usual one.
fn site_of(url: &reqwest::Url) -> String {
    let host = url.host_str().unwrap_or_default();
    url.port().map_or_else(|| host.to_string(), |port| format!("{host}:{port}"))
}

pub async fn fetch_url(
    http: &reqwest::Client,
    config: &BrowserConfig,
    args: &Value,
    gate: &dyn SiteGate,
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

    let mut asked = Vec::new();
    for hop in 0..=config.max_redirects {
        if let Err(e) = check_rules(&url, config) {
            return ToolOutcome::err(e);
        }
        // Before the name is looked up, which already tells its owner something.
        // A redirect can lead anywhere, so another site is another question.
        let site = site_of(&url);
        if !asked.contains(&site) {
            if let Some(refusal) = gate.refuses(&url, &site).await {
                return refusal;
            }
            asked.push(site);
        }
        if let Err(e) = check_addresses(&url, config).await {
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
            // Parsing is pure CPU work; keep it off the async workers, and do
            // not wait for it after the caller has cancelled.
            let parse = tokio::task::spawn_blocking(move || html_to_text(&body));
            let parsed = tokio::select! {
                biased;
                _ = cancel.cancelled() => return ToolOutcome::err("fetch cancelled"),
                parsed = parse => parsed,
            };
            match parsed {
                Ok(text) => text,
                Err(e) => return ToolOutcome::err(format!("extracting html text: {e}")),
            }
        } else if content_type.starts_with("text/") || content_type.contains("json")
            || content_type.contains("xml") || content_type.is_empty()
        {
            // Verbatim: in code and YAML the indentation is content.
            body.trim_end().to_string()
        } else {
            return ToolOutcome::err(format!(
                "unsupported content type {content_type:?}; this tool reads text only"
            ));
        };

        let header = format!("{url} ({status}, {content_type})\n");
        let mut out = format!("{header}{text}");
        if out.len() >= max_bytes {
            out.push_str("\n… [response truncated at max_bytes]");
        }
        return ToolOutcome::ok(out);
    }

    ToolOutcome::err("redirect limit reached")
}

/// Rejects what can be told from the URL alone, without any network traffic.
fn check_rules(url: &reqwest::Url, config: &BrowserConfig) -> Result<(), String> {
    let scheme = url.scheme();
    if scheme != "http" && scheme != "https" {
        return Err(format!("scheme {scheme:?} is not allowed; use http or https"));
    }
    // `host()` is the parsed host, so an IPv6 literal arrives as an address
    // rather than a bracketed string that would not parse.
    let host = url.host().ok_or_else(|| "URL has no host".to_string())?;
    let host_display = match &host {
        url::Host::Domain(name) => (*name).to_string(),
        url::Host::Ipv4(ip) => ip.to_string(),
        url::Host::Ipv6(ip) => ip.to_string(),
    };

    if !config.allowed_domains.is_empty() && !domain_allowed(&host_display, &config.allowed_domains) {
        return Err(format!(
            "host {host_display:?} is not in browser.allowed_domains ({})",
            config.allowed_domains.join(", ")
        ));
    }

    let address = match host {
        url::Host::Ipv4(ip) => IpAddr::V4(ip),
        url::Host::Ipv6(ip) => IpAddr::V6(ip),
        url::Host::Domain(_) => return Ok(()),
    };
    if !config.allow_private_networks && !is_public(address) {
        return Err(format!("address {address} is private or loopback; refusing to fetch"));
    }
    Ok(())
}

/// Rejects names that lead to the host's own services.
async fn check_addresses(url: &reqwest::Url, config: &BrowserConfig) -> Result<(), String> {
    let Some(url::Host::Domain(host_display)) = url.host() else { return Ok(()) };
    if config.allow_private_networks {
        return Ok(());
    }
    let port = url.port_or_known_default().unwrap_or(80);
    let resolved = tokio::net::lookup_host((host_display, port))
        .await
        .map_err(|e| format!("resolving {host_display}: {e}"))?;
    let mut any = false;
    for addr in resolved {
        any = true;
        if !is_public(addr.ip()) {
            return Err(format!(
                "{host_display} resolves to {} — private or loopback address refused",
                addr.ip()
            ));
        }
    }
    if !any {
        return Err(format!("{host_display} did not resolve to any address"));
    }
    Ok(())
}

/// Whether `host` matches the allowlist. A leading dot is ignored, and a
/// suffix match must fall on a label boundary so `evil-example.com` does not
/// match `example.com`.
pub(super) fn domain_allowed(host: &str, allowed: &[String]) -> bool {
    let host = host.to_ascii_lowercase();
    allowed.iter().any(|entry| {
        let entry = entry.trim().trim_start_matches('.').to_ascii_lowercase();
        if entry.is_empty() {
            return false;
        }
        host == entry || host.ends_with(&format!(".{entry}"))
    })
}

/// Public, routable addresses only. IPv6 is allowed through `2000::/3` minus
/// the special ranges inside it, and every form that embeds an IPv4 address is
/// unwrapped and judged as IPv4.
fn is_public(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_public_v4(v4),
        IpAddr::V6(v6) => is_public_v6(v6),
    }
}

fn is_public_v6(ip: Ipv6Addr) -> bool {
    let segments = ip.segments();

    // IPv4-mapped (::ffff:0:0/96) and IPv4-compatible, deprecated (::/96).
    if let Some(v4) = ip.to_ipv4_mapped() {
        return is_public_v4(v4);
    }
    // NAT64 well-known prefix 64:ff9b::/96 and local-use 64:ff9b:1::/48.
    if segments[0] == 0x64 && segments[1] == 0xff9b {
        if segments[2..6].iter().all(|s| *s == 0) {
            return is_public_v4(Ipv4Addr::new(
                (segments[6] >> 8) as u8,
                segments[6] as u8,
                (segments[7] >> 8) as u8,
                segments[7] as u8,
            ));
        }
        return false;
    }
    // 6to4 2002::/16 carries the IPv4 address in the next 32 bits.
    if segments[0] == 0x2002 {
        return is_public_v4(Ipv4Addr::new(
            (segments[1] >> 8) as u8,
            segments[1] as u8,
            (segments[2] >> 8) as u8,
            segments[2] as u8,
        ));
    }
    // Teredo 2001::/32 tunnels over IPv4 to the client address in the last 32
    // bits, bit-inverted.
    if segments[0] == 0x2001 && segments[1] == 0 {
        return is_public_v4(Ipv4Addr::new(
            !(segments[6] >> 8) as u8,
            !segments[6] as u8,
            !(segments[7] >> 8) as u8,
            !segments[7] as u8,
        ));
    }

    // Global unicast is 2000::/3; everything else is loopback, unique local,
    // link local, multicast, unspecified, or reserved, so refuse it outright
    // rather than enumerate.
    if (segments[0] & 0xe000) != 0x2000 {
        return false;
    }

    !(ip.is_loopback()
        || ip.is_unspecified()
        || ip.is_multicast()
        // 2001:db8::/32 documentation
        || (segments[0] == 0x2001 && segments[1] == 0x0db8)
        // 2001:2::/48 benchmarking
        || (segments[0] == 0x2001 && segments[1] == 0x0002 && segments[2] == 0)
        // 2001:10::/28 ORCHID, 2001:20::/28 ORCHIDv2
        || (segments[0] == 0x2001 && (0x0010..=0x002f).contains(&segments[1]))
        // 2001:0000::/23 IETF protocol assignments
        || (segments[0] == 0x2001 && segments[1] < 0x0200)
        // 3fff::/20 documentation added in RFC 9637. That is the first 20
        // bits: 3fff in the first segment, and the top nibble of the second.
        || (segments[0] == 0x3fff && segments[1] & 0xf000 == 0))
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
        // 0.0.0.0/8 "this network": only the exact zero address is caught by
        // is_unspecified, so the whole block has to be named.
        || octets[0] == 0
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
/// boundaries into newlines, and decodes the common entities. Whitespace is
/// tidied everywhere but in `<pre>`, where it is content.
fn html_to_text(html: &str) -> String {
    let mut result = String::with_capacity(html.len() / 2);
    // The section being read, moved to `result` where a `<pre>` starts or ends.
    let mut out = String::new();
    let mut in_pre = false;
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
            match find_closing_tag(&rest[open..], &name) {
                Some(end) => rest = &rest[open + end..],
                None => break,
            }
            continue;
        }

        if name == "pre" {
            if tag_lower.starts_with('/') == in_pre {
                finish_section(&mut result, &mut out, in_pre);
                in_pre = !in_pre;
            }
            rest = &after[close + 1..];
            continue;
        }
        if in_pre {
            // Highlighters wrap every token in a tag, so tags add no space here.
            if name == "br" {
                out.push('\n');
            }
            rest = &after[close + 1..];
            continue;
        }

        // Block-level boundaries become newlines; everything else is spacing.
        // Separators are only inserted when the buffer does not already end in
        // whitespace, so `<b>x</b>` does not produce doubled spaces.
        const BLOCK: [&str; 19] = [
            "p", "div", "br", "li", "tr", "h1", "h2", "h3", "h4", "h5", "h6", "section",
            "article", "header", "footer", "table", "ul", "ol", "blockquote",
        ];
        if BLOCK.contains(&name.as_str()) {
            push_separator(&mut out, '\n');
        } else {
            push_separator(&mut out, ' ');
        }
        rest = &after[close + 1..];
    }
    finish_section(&mut result, &mut out, in_pre);
    result
}

/// Moves a finished section to `result`, on a line of its own.
fn finish_section(result: &mut String, section: &mut String, preformatted: bool) {
    let section = std::mem::take(section);
    let text = if preformatted {
        section.trim_matches(['\r', '\n']).trim_end().to_string()
    } else {
        collapse_blank_lines(&section)
    };
    if text.is_empty() {
        return;
    }
    if !result.is_empty() {
        result.push('\n');
    }
    result.push_str(&text);
}

/// Finds `</name` case-insensitively without copying the haystack, and returns
/// the offset just past the following `>`. Scanning is linear in the length of
/// `haystack`; lowercasing it per candidate tag made deeply nested pages
/// quadratic.
fn find_closing_tag(haystack: &str, name: &str) -> Option<usize> {
    let bytes = haystack.as_bytes();
    let pattern = name.as_bytes();
    let mut offset = 0;
    while let Some(found) = haystack[offset..].find("</") {
        let start = offset + found;
        let after = start + 2;
        let end = after + pattern.len();
        // The name must end on a tag boundary, or `</scripted>` would match
        // `script` and jump past the wrong `>`.
        let boundary = bytes
            .get(end)
            .is_none_or(|b| b.is_ascii_whitespace() || *b == b'>' || *b == b'/');
        if end <= bytes.len() && boundary && bytes[after..end].eq_ignore_ascii_case(pattern) {
            return haystack[start..].find('>').map(|i| start + i + 1);
        }
        offset = after;
    }
    None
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
        // Search only as far as an entity name can reach. `tail.find(';')`
        // scans the whole remaining document for every `&`, which is quadratic
        // on text that is mostly ampersands.
        const ENTITY_WINDOW: usize = 11;
        let window = &tail[..floor_boundary(tail, ENTITY_WINDOW)];
        let Some(end) = window.find(';').filter(|end| *end > 1) else {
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

    /// Allows every site but one, and notes which it was asked about.
    #[derive(Default)]
    struct Asks {
        refused: &'static str,
        sites: std::sync::Mutex<Vec<String>>,
    }

    #[async_trait]
    impl SiteGate for Asks {
        async fn refuses(&self, _url: &reqwest::Url, site: &str) -> Option<ToolOutcome> {
            self.sites.lock().unwrap().push(site.to_string());
            (site == self.refused).then(|| ToolOutcome::rejected("no"))
        }
    }

    async fn check(url: &reqwest::Url, config: &BrowserConfig) -> Result<(), String> {
        check_rules(url, config)?;
        check_addresses(url, config).await
    }

    #[tokio::test]
    async fn a_redirect_to_another_site_is_a_new_question() {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            // Stay, leave, come back to where the answer is known, and leave.
            let there = format!("http://localhost:{port}/c");
            let back = format!("http://127.0.0.1:{port}/d");
            for location in ["/b", &there, &back, "http://elsewhere.invalid/?q=secret"] {
                let (mut socket, _) = listener.accept().unwrap();
                let _ = socket.read(&mut [0u8; 4096]);
                let _ = write!(
                    socket,
                    "HTTP/1.1 302 Found\r\nLocation: {location}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                );
            }
        });
        let config = BrowserConfig { allow_private_networks: true, ..BrowserConfig::default() };
        let http = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();
        let args = serde_json::json!({ "url": format!("http://127.0.0.1:{port}/a") });
        let gate = Asks { refused: "elsewhere.invalid", ..Asks::default() };
        let out = fetch_url(&http, &config, &args, &gate, &CancellationToken::new()).await;
        assert!(out.rejected, "{}", out.output);
        let sites = gate.sites.lock().unwrap().clone();
        let expected = [format!("127.0.0.1:{port}"), format!("localhost:{port}"), "elsewhere.invalid".into()];
        assert_eq!(sites, expected);
    }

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
        assert!(check(&url, &config).await.is_err());

        let url = reqwest::Url::parse("file:///etc/passwd").unwrap();
        assert!(check(&url, &config).await.is_err());

        let url = reqwest::Url::parse("http://localhost/").unwrap();
        assert!(check(&url, &config).await.is_err());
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
        let config = BrowserConfig {
            allowed_domains: vec!["localhost".into()],
            ..BrowserConfig::default()
        };
        // Explicitly allowlisted, but still loopback: refused anyway.
        let url = reqwest::Url::parse("http://localhost:8080/").unwrap();
        let error = check(&url, &config).await.unwrap_err();
        assert!(error.contains("private or loopback"), "{error}");
    }

    #[test]
    fn ipv6_special_and_embedded_ranges_are_not_public() {
        for ip in [
            // Outside 2000::/3 entirely.
            "::1",
            "::",
            "fc00::1",
            "fd00:ec2::254",
            "fe80::1",
            "ff02::1",
            // Inside 2000::/3 but reserved or documentation.
            "2001:db8::1",
            "2001:2::1",
            "2001:10::1",
            "3fff::1",
            // Embedded IPv4 is judged as IPv4.
            "::ffff:10.0.0.1",
            "::ffff:127.0.0.1",
            "64:ff9b::127.0.0.1",
            "64:ff9b::10.1.2.3",
            "64:ff9b:1::1",
            "2002:7f00:1::1",
            "2002:0a00:1::1",
            "2001::ffff:0100:0000",
        ] {
            let parsed: IpAddr = ip.parse().unwrap();
            assert!(!is_public(parsed), "{ip} should not be public");
        }
        for ip in [
            "2606:4700:4700::1111",
            "2a00:1450:4001:81b::200e",
            "64:ff9b::8.8.8.8",
            "2002:0808:0808::1",
        ] {
            let parsed: IpAddr = ip.parse().unwrap();
            assert!(is_public(parsed), "{ip} should be public");
        }
    }

    #[tokio::test]
    async fn bracketed_ipv6_literals_are_inspected() {
        let config = BrowserConfig::default();
        let url = reqwest::Url::parse("http://[::1]:8080/").unwrap();
        let error = check(&url, &config).await.unwrap_err();
        assert!(error.contains("private or loopback"), "{error}");

        let url = reqwest::Url::parse("http://[::ffff:127.0.0.1]/").unwrap();
        assert!(check(&url, &config).await.is_err());
    }

    #[tokio::test]
    async fn the_connect_time_resolver_refuses_private_addresses() {
        use reqwest::dns::Resolve;

        // `localhost` resolves to loopback without any network access, which is
        // exactly the answer a rebinding name would eventually give.
        let resolver = PublicOnlyResolver { allow_private: false };
        let name: reqwest::dns::Name = "localhost".parse().unwrap();
        let error = resolver.resolve(name).await.err().expect("must be refused");
        let text = error.to_string();
        assert!(text.contains("private or loopback"), "{text}");

        // With private networks explicitly allowed, the same name resolves.
        let resolver = PublicOnlyResolver { allow_private: true };
        let name: reqwest::dns::Name = "localhost".parse().unwrap();
        let addresses: Vec<_> = resolver.resolve(name).await.unwrap().collect();
        assert!(!addresses.is_empty());
        assert!(addresses.iter().all(|addr| addr.ip().is_loopback()));
    }

    #[test]
    fn finds_closing_tag_case_insensitively() {
        assert_eq!(find_closing_tag("<script>x</SCRIPT>rest", "script"), Some(18));
        assert_eq!(find_closing_tag("</script>rest", "script"), Some(9));
        assert_eq!(find_closing_tag("nothing here", "script"), None);
        // A tag name that merely starts with the skipped name is not the closing tag.
        assert_eq!(find_closing_tag("</scripts>x</script>", "script"), Some(20));
        assert_eq!(find_closing_tag("</SCRIPT >x", "script"), Some(10));
    }

    #[test]
    fn many_ampersands_decode_in_linear_time() {
        // Each `&` used to scan the rest of the document for a `;`, which is
        // quadratic: 2 MB of entities was ~20 seconds.
        // `&amp;` decodes to `&`, so the output still contains ampersands and
        // each one is re-examined. What matters is that the scan never walks the
        // remaining document for a `;` that is not there.
        let text = "&amp;".repeat(200_000);
        let started = std::time::Instant::now();
        let decoded = decode_entities(&text);
        assert!(started.elapsed() < std::time::Duration::from_secs(5), "too slow");
        assert_eq!(decoded.len(), 200_000);

        // Bare ampersands with no entity anywhere are the worst case for the
        // old scan: none of them has a terminating `;`.
        let bare = "&".repeat(200_000);
        let started = std::time::Instant::now();
        let decoded = decode_entities(&bare);
        assert!(started.elapsed() < std::time::Duration::from_secs(5), "too slow");
        assert_eq!(decoded, bare);
    }

    #[test]
    fn deeply_nested_markup_stays_linear() {
        // Each skipped element used to lowercase the whole remaining document,
        // so this took quadratic time. It must now finish quickly.
        let mut html = String::new();
        for _ in 0..20_000 {
            html.push_str("<script>noise</script><p>text</p>");
        }
        let started = std::time::Instant::now();
        let text = html_to_text(&html);
        assert!(started.elapsed() < std::time::Duration::from_secs(5), "too slow");
        assert_eq!(text.matches("text").count(), 20_000);
        assert!(!text.contains("noise"), "{}", &text[..200.min(text.len())]);
    }

    #[test]
    fn an_ampersand_before_multibyte_text_does_not_panic() {
        assert_eq!(html_to_text("<p>R&\u{65e5}\u{672c}\u{8a9e}\u{306e}\u{672c}</p>"), "R&\u{65e5}\u{672c}\u{8a9e}\u{306e}\u{672c}");
    }

    #[test]
    fn preformatted_text_keeps_its_indentation() {
        let html = "<p>  Example:  </p><pre>\n<span>def</span> f():\n    <b>return</b> 1\n</pre><p>after</p>";
        assert_eq!(html_to_text(html), "Example:\ndef f():\n    return 1\nafter");
    }

    #[tokio::test]
    async fn plain_text_is_returned_verbatim() {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/x.py", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            let _ = socket.read(&mut [0u8; 4096]);
            let body = "def f():\n    if x:\n        return 1\n";
            let _ = write!(
                socket,
                "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
        });
        let config = BrowserConfig { allow_private_networks: true, ..BrowserConfig::default() };
        let http = reqwest::Client::builder().no_proxy().build().unwrap();
        let args = serde_json::json!({ "url": url });
        let out = fetch_url(&http, &config, &args, &Asks::default(), &CancellationToken::new()).await;
        assert!(out.output.ends_with("def f():\n    if x:\n        return 1"), "{}", out.output);
    }
}
