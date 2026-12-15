//! SSRF and URL validation guards for Chrome DevTools Protocol (CDP) endpoints
//! and browser navigation targets.

use axp_cu_core::{CuError, CuResult};
use url::{Host, Url};

/// Default local Chrome DevTools Protocol HTTP endpoint.
pub const DEFAULT_CDP_URL: &str = "http://127.0.0.1:9222";

/// Returns whether remote (non-loopback) CDP endpoints are explicitly allowed
/// via the `AXP_CU_CDP_ALLOW_REMOTE=1` environment variable.
pub fn cdp_allow_remote_from_env() -> bool {
    std::env::var("AXP_CU_CDP_ALLOW_REMOTE").ok().as_deref() == Some("1")
}

/// Validates a CDP endpoint URL under an explicit remote-host policy.
///
/// Rejects schemes other than `http`, `https`, `ws`, and `wss`, rejects
/// embedded credentials, and requires a loopback host (`localhost`, `127.x.x.x`,
/// or `::1`) unless `allow_remote` is `true`.
pub fn validate_cdp_url_with_policy(raw: &str, allow_remote: bool) -> CuResult<Url> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(CuError::InvalidInput("cdp_url must not be empty".into()));
    }
    if trimmed.chars().any(char::is_control) {
        return Err(CuError::InvalidInput(
            "cdp_url must not contain control characters".into(),
        ));
    }

    let url = Url::parse(trimmed)
        .map_err(|err| CuError::InvalidInput(format!("invalid cdp_url '{trimmed}': {err}")))?;

    match url.scheme() {
        "http" | "https" | "ws" | "wss" => {}
        other => {
            return Err(CuError::InvalidInput(format!(
                "unsupported cdp_url scheme '{other}'; expected http, https, ws, or wss"
            )));
        }
    }

    if !url.username().is_empty() || url.password().is_some() {
        return Err(CuError::InvalidInput(
            "cdp_url must not contain embedded credentials".into(),
        ));
    }

    let Some(host) = url.host() else {
        return Err(CuError::InvalidInput(
            "cdp_url must include a non-empty host".into(),
        ));
    };

    if !allow_remote && !is_loopback_host(&host) {
        return Err(CuError::InvalidInput(format!(
            "remote cdp_url host '{host}' is blocked by default; set AXP_CU_CDP_ALLOW_REMOTE=1 to allow"
        )));
    }

    Ok(url)
}

/// Validates a CDP endpoint URL using the `AXP_CU_CDP_ALLOW_REMOTE` policy.
pub fn validate_cdp_url(raw: &str) -> CuResult<Url> {
    validate_cdp_url_with_policy(raw, cdp_allow_remote_from_env())
}

/// Maps a validated CDP URL (`http`, `https`, `ws`, or `wss`) to its HTTP(S)
/// base URL (preserving host and port, stripping path, query, and fragment).
pub fn cdp_http_base(url: &Url) -> CuResult<Url> {
    let mut base = url.clone();
    let http_scheme = match base.scheme() {
        "http" | "ws" => "http",
        "https" | "wss" => "https",
        other => {
            return Err(CuError::InvalidInput(format!(
                "cannot map scheme '{other}' to HTTP base URL"
            )));
        }
    };

    base.set_scheme(http_scheme).map_err(|()| {
        CuError::InvalidInput(format!("failed to set scheme '{http_scheme}' on cdp_url"))
    })?;
    base.set_path("");
    base.set_query(None);
    base.set_fragment(None);
    Ok(base)
}

/// Validates a browser navigation URL, allowing `http`, `https`, `chrome://settings`,
/// and `about:blank`.
pub fn validate_navigation_url(raw: &str) -> CuResult<Url> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(CuError::InvalidInput(
            "navigation url must not be empty".into(),
        ));
    }
    if trimmed.chars().any(char::is_control) {
        return Err(CuError::InvalidInput(
            "navigation url must not contain control characters".into(),
        ));
    }

    let url = Url::parse(trimmed).map_err(|err| {
        CuError::InvalidInput(format!("invalid navigation url '{trimmed}': {err}"))
    })?;

    match url.scheme() {
        "http" | "https" => {
            if url.host().is_none() {
                return Err(CuError::InvalidInput(
                    "navigation url must include a host".into(),
                ));
            }
        }
        "about" => {
            if !(url.host().is_none()
                && url.path() == "blank"
                && url.username().is_empty()
                && url.password().is_none()
                && url.query().is_none()
                && url.fragment().is_none())
            {
                return Err(CuError::InvalidInput(
                    "unsupported about navigation url; only about:blank is allowed".into(),
                ));
            }
        }
        "chrome" => {
            if !(url.host_str() == Some("settings")
                && url.username().is_empty()
                && url.password().is_none()
                && url.port().is_none())
            {
                return Err(CuError::InvalidInput(
                    "unsupported chrome navigation url; only chrome://settings is allowed".into(),
                ));
            }
        }
        other => {
            return Err(CuError::InvalidInput(format!(
                "unsupported navigation url scheme '{other}'; only http, https, chrome://settings, and about:blank are allowed"
            )));
        }
    }

    Ok(url)
}

fn is_loopback_host(host: &Host<&str>) -> bool {
    match host {
        Host::Domain(domain) => domain.eq_ignore_ascii_case("localhost"),
        Host::Ipv4(ip) => ip.is_loopback(),
        Host::Ipv6(ip) => ip.is_loopback(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cdp_url_allows_loopback_variants() {
        for raw in [
            "http://127.0.0.1:9222",
            "https://127.0.0.1:9222",
            "ws://localhost:9222/devtools/page/1",
            "wss://LOCALHOST:9222/devtools/page/1",
            "http://[::1]:9222",
        ] {
            assert!(
                validate_cdp_url_with_policy(raw, false).is_ok(),
                "expected loopback URL to be allowed: {raw}"
            );
        }
    }

    #[test]
    fn cdp_url_rejects_ssrf_credentials_and_bad_schemes() {
        for raw in [
            "",
            "http://0.0.0.0:9222",
            "http://[::]:9222",
            "http://localhost.:9222",
            "http://sub.localhost:9222",
            "http://169.254.169.254/latest/meta-data",
            "http://example.com:9222",
            "ws://10.0.0.5:9222/devtools/page/1",
            "http://user:pass@127.0.0.1:9222",
            "http://user@127.0.0.1:9222",
            "http://:pass@127.0.0.1:9222",
            "http://127.0.0.1:9222/\r\njson/list",
            "file:///etc/passwd",
            "ftp://127.0.0.1:9222",
        ] {
            assert!(
                validate_cdp_url_with_policy(raw, false).is_err(),
                "expected URL to be rejected: {raw}"
            );
        }
    }

    #[test]
    fn cdp_url_allows_remote_when_policy_enabled() {
        assert!(validate_cdp_url_with_policy("http://example.com:9222", true).is_ok());
        assert!(validate_cdp_url_with_policy("ws://10.0.0.5:9222/devtools/page/1", true).is_ok());
        // Still rejects credentials and non-HTTP/WS schemes even when allow_remote == true.
        assert!(validate_cdp_url_with_policy("http://user:pass@example.com:9222", true).is_err());
        assert!(validate_cdp_url_with_policy("file:///etc/passwd", true).is_err());
    }

    #[test]
    fn cdp_http_base_maps_ws_and_strips_path() {
        let ws = Url::parse("ws://127.0.0.1:9222/devtools/page/ABC?foo=1").expect("parse");
        let base = cdp_http_base(&ws).expect("base");
        assert_eq!(base.as_str(), "http://127.0.0.1:9222/");

        let wss = Url::parse("wss://localhost:9443/devtools/browser/1").expect("parse");
        let base_s = cdp_http_base(&wss).expect("base");
        assert_eq!(base_s.as_str(), "https://localhost:9443/");
    }

    #[test]
    fn navigation_url_allows_http_https_and_rejects_others() {
        assert!(validate_navigation_url("https://example.com/path?q=1").is_ok());
        assert!(validate_navigation_url("http://127.0.0.1:8080").is_ok());
        assert!(validate_navigation_url("file:///etc/passwd").is_err());
        assert!(validate_navigation_url("javascript:alert(1)").is_err());
        assert!(validate_navigation_url("data:text/html,<h1>hi</h1>").is_err());
        assert!(validate_navigation_url("https://example.com/\r\npath").is_err());
    }

    #[test]
    fn navigation_url_allows_chrome_settings_and_about_blank() {
        for raw in [
            "chrome://settings",
            "chrome://settings/cookies",
            "chrome://settings/privacy",
            "about:blank",
        ] {
            assert!(
                validate_navigation_url(raw).is_ok(),
                "expected URL to be allowed: {raw}"
            );
        }

        for raw in [
            "chrome://extensions",
            "chrome://flags",
            "chrome://settings-frame",
            "chrome://settings:8080",
            "chrome://user@settings",
            "chrome-extension://abc",
            "about:srcdoc",
            "about:blank?x=1",
            "file:///etc/passwd",
            "javascript:alert(1)",
            "data:text/html,x",
        ] {
            assert!(
                validate_navigation_url(raw).is_err(),
                "expected URL to be rejected: {raw}"
            );
        }
    }
}
