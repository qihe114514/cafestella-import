//! Authentication for the loopback panel API.

pub fn api_allowed(path: &str, expected: &str, supplied: Option<&str>) -> bool {
    !path.starts_with("/api/") || authorized(expected, supplied)
}

pub fn host_allowed(origin: &str, host: Option<&str>) -> bool {
    let Some(authority) = origin.strip_prefix("http://") else {
        return false;
    };
    let Some((name, port)) = authority.rsplit_once(':') else {
        return false;
    };
    matches!(name, "127.0.0.1" | "localhost")
        && port.parse::<u16>().is_ok()
        && host == Some(authority)
}

pub fn post_allowed(
    origin: &str,
    supplied: Option<&str>,
    marker: Option<&str>,
    bytes: usize,
) -> bool {
    supplied == Some(origin) && marker == Some("1") && bytes <= 1024
}

pub fn authorized(expected: &str, supplied: Option<&str>) -> bool {
    let Some(supplied) = supplied else {
        return false;
    };
    if expected.len() != 64 || supplied.len() != expected.len() {
        return false;
    }
    expected
        .bytes()
        .zip(supplied.bytes())
        .fold(0u8, |diff, (a, b)| diff | (a ^ b))
        == 0
}

#[cfg(test)]
mod tests {
    use super::{api_allowed, authorized, host_allowed, post_allowed};

    #[test]
    fn requests_require_the_exact_loopback_host_and_post_origin() {
        let origin = "http://127.0.0.1:1234";
        assert!(host_allowed(origin, Some("127.0.0.1:1234")));
        assert!(!host_allowed(origin, Some("127.0.0.1:1235")));
        assert!(!host_allowed(origin, None));
        assert!(post_allowed(origin, Some(origin), Some("1"), 1024));
        assert!(!post_allowed(origin, None, Some("1"), 1));
        assert!(!post_allowed(
            origin,
            Some("http://127.0.0.1:1235"),
            Some("1"),
            1
        ));
        assert!(!post_allowed(origin, Some(origin), Some("1"), 1025));
    }

    #[test]
    fn both_api_routes_require_token() {
        let token = "f".repeat(64);
        for path in ["/api/state", "/api/action", "/api/close"] {
            assert!(!api_allowed(path, &token, None));
            assert!(!api_allowed(path, &token, Some(&"0".repeat(64))));
            assert!(api_allowed(path, &token, Some(&token)));
        }
        assert!(api_allowed("/app.js", &token, None));
    }

    #[test]
    fn panel_api_requires_the_exact_session_token() {
        let token = "a".repeat(64);
        assert!(authorized(&token, Some(&token)));
        assert!(!authorized(&token, None));
        assert!(!authorized(&token, Some("")));
        assert!(!authorized(&token, Some(&"b".repeat(64))));
        assert!(!authorized("", Some("")));
        assert!(!authorized(&token, Some(&format!("{token}x"))));
    }
}
