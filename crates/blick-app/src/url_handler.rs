//! Parser for `blick://` automation URLs.
//!
//! Supported forms:
//! - `blick://connect/<host>[:port][?user=<user>&observe=1&window=1]`
//! - `blick://host/<saved-name-or-uuid>[?vpn=1&window=1]`
//! - `blick://observe`

/// Parsed action dispatched from a `blick://` URL or CLI argument.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BlickUrlAction {
    Connect {
        host: String,
        port: u16,
        username: Option<String>,
        observe_only: bool,
        new_window: bool,
    },
    SavedHost {
        query: String,
        use_vpn: bool,
        new_window: bool,
    },
    OpenObserveGrid,
}

/// Parse a `blick://` URL into a [`BlickUrlAction`].
pub fn parse_blick_url(raw: &str) -> Result<BlickUrlAction, String> {
    let trimmed = raw.trim();
    let rest = trimmed
        .strip_prefix("blick://")
        .ok_or_else(|| "URL must start with blick://".to_string())?;

    let (path_part, query_part) = match rest.split_once('?') {
        Some((p, q)) => (p, Some(q)),
        None => (rest, None),
    };

    let mut params = std::collections::HashMap::<String, String>::new();
    if let Some(q) = query_part {
        for pair in q.split('&') {
            if let Some((k, v)) = pair.split_once('=') {
                params.insert(k.to_ascii_lowercase(), percent_decode(v));
            }
        }
    }

    let flag = |key: &str| {
        params
            .get(key)
            .is_some_and(|v| matches!(v.as_str(), "1" | "true" | "yes"))
    };

    let (verb, target) = match path_part.split_once('/') {
        Some((v, t)) => (v.to_ascii_lowercase(), percent_decode(t.trim_end_matches('/'))),
        None => (path_part.trim_end_matches('/').to_ascii_lowercase(), String::new()),
    };

    match verb.as_str() {
        "observe" => Ok(BlickUrlAction::OpenObserveGrid),
        "connect" => {
            if target.is_empty() {
                return Err("blick://connect/<host> requires a host".to_string());
            }
            let (host, port) = if let Some((h, p)) = target.rsplit_once(':')
                && !h.contains(':')
                && let Ok(parsed) = p.parse::<u16>()
            {
                (h.to_string(), parsed)
            } else {
                (target, 5900)
            };
            Ok(BlickUrlAction::Connect {
                host,
                port,
                username: params.get("user").filter(|u| !u.is_empty()).cloned(),
                observe_only: flag("observe"),
                new_window: flag("window"),
            })
        }
        "host" => {
            if target.is_empty() {
                return Err("blick://host/<name> requires a saved host name or ID".to_string());
            }
            Ok(BlickUrlAction::SavedHost {
                query: target,
                use_vpn: flag("vpn"),
                new_window: flag("window"),
            })
        }
        other => Err(format!("unsupported blick:// action `{other}`")),
    }
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3])
            && let Ok(val) = u8::from_str_radix(hex, 16)
        {
            out.push(val);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_connect_host_and_observe_urls() {
        assert_eq!(
            parse_blick_url("blick://connect/mac-studio.local:5901?user=alex&observe=1&window=1")
                .unwrap(),
            BlickUrlAction::Connect {
                host: "mac-studio.local".to_string(),
                port: 5901,
                username: Some("alex".to_string()),
                observe_only: true,
                new_window: true,
            }
        );
        assert_eq!(
            parse_blick_url("blick://host/Mac%20Studio?vpn=1").unwrap(),
            BlickUrlAction::SavedHost {
                query: "Mac Studio".to_string(),
                use_vpn: true,
                new_window: false,
            }
        );
        assert_eq!(
            parse_blick_url("blick://observe").unwrap(),
            BlickUrlAction::OpenObserveGrid
        );
        assert!(parse_blick_url("https://example.com").is_err());
    }
}
