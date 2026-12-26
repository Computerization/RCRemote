use std::ffi::{OsStr, OsString};
use windows::Win32::Foundation::{GlobalFree, HGLOBAL};
use windows::Win32::Networking::WinHttp::{
    WinHttpGetIEProxyConfigForCurrentUser, WINHTTP_CURRENT_USER_IE_PROXY_CONFIG,
};

pub(super) fn curl_config() -> Option<String> {
    curl_config_with(|name| std::env::var_os(name), read_manual_proxy)
}

pub(super) fn account_curl_config() -> Option<String> {
    format_proxy_config(&read_manual_proxy()?)
}

fn curl_config_with(
    env: impl Fn(&str) -> Option<OsString>,
    read_manual: impl FnOnce() -> Option<String>,
) -> Option<String> {
    // Windows env keys are case insensitive. curl consults these for HTTPS URLs
    // and evaluates NO_PROXY itself for each redirect, even with an explicit proxy.
    if ["https_proxy", "all_proxy"]
        .into_iter()
        .any(|name| env(name).is_some_and(|value| !value.is_empty()))
        || env("no_proxy").as_deref() == Some(OsStr::new("*"))
    {
        return None;
    }
    format_proxy_config(&read_manual()?)
}

fn format_proxy_config(servers: &str) -> Option<String> {
    let proxy = select_https_proxy(servers)?;
    if proxy.chars().any(char::is_control) {
        return None;
    }
    let escaped = proxy.replace('\\', "\\\\").replace('"', "\\\"");
    Some(format!("proxy = \"{escaped}\"\n"))
}

fn read_manual_proxy() -> Option<String> {
    let mut config = WINHTTP_CURRENT_USER_IE_PROXY_CONFIG::default();
    // WinHTTP returns the active connection's settings and allocates each string.
    // Only the static endpoint is used. PAC, WPAD and Windows bypass rules use
    // per-URL resolution that a single curl proxy option cannot reproduce.
    unsafe {
        let result = WinHttpGetIEProxyConfigForCurrentUser(&mut config);
        let proxy = if result.is_ok() && !config.lpszProxy.is_null() {
            config.lpszProxy.to_string().ok()
        } else {
            None
        };
        for value in [
            config.lpszProxy,
            config.lpszProxyBypass,
            config.lpszAutoConfigUrl,
        ] {
            if !value.is_null() {
                let _ = GlobalFree(HGLOBAL(value.0.cast()));
            }
        }
        proxy
    }
}

fn select_https_proxy(servers: &str) -> Option<&str> {
    let mut generic = None;
    for entry in servers.split(|c: char| c == ';' || c.is_ascii_whitespace()) {
        if entry.is_empty() {
            continue;
        }
        let mapping = entry
            .split_once('=')
            .filter(|(scheme, _)| scheme.bytes().all(|b| b.is_ascii_alphabetic()));
        match mapping {
            // The key selects the destination protocol. curl defaults a bare
            // proxy address to an HTTP proxy, including for HTTPS destinations.
            Some((scheme, proxy)) if scheme.eq_ignore_ascii_case("https") && !proxy.is_empty() => {
                return Some(proxy);
            }
            Some(_) => {}
            None => {
                generic.get_or_insert(entry);
            }
        }
    }
    generic
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn https_mapping_takes_priority_over_the_generic_proxy() {
        assert_eq!(
            select_https_proxy("generic:8080;http=plain:8081; HTTPS=secure:8082"),
            Some("secure:8082")
        );
        assert_eq!(
            select_https_proxy("http=plain:8081;https=; [::1]:8080"),
            Some("[::1]:8080")
        );
        assert_eq!(select_https_proxy("http=plain:8081;socks=other:1080"), None);
        assert_eq!(select_https_proxy(""), None);
    }

    #[test]
    fn env_proxy_or_global_bypass_skips_the_windows_lookup() {
        for (key, value) in [
            ("https_proxy", "proxy:8080"),
            ("all_proxy", "proxy:8080"),
            ("no_proxy", "*"),
        ] {
            let config = curl_config_with(
                |name| (key == name).then(|| value.into()),
                || panic!("should not read the Windows proxy"),
            );
            assert!(config.is_none());
        }
    }

    #[test]
    fn keeps_host_bypass_in_curl_and_quotes_the_manual_proxy() {
        let config = curl_config_with(
            |name| match name {
                "https_proxy" => Some("".into()),
                "http_proxy" => Some("plain:8081".into()),
                "no_proxy" => Some("github.com".into()),
                _ => None,
            },
            || Some(r#"domain\user:key="example"@proxy:8080"#.into()),
        );
        assert_eq!(
            config.as_deref(),
            Some("proxy = \"domain\\\\user:key=\\\"example\\\"@proxy:8080\"\n")
        );
    }
}
