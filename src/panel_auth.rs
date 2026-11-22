//! Authentication for the loopback panel API.

pub fn api_allowed(path: &str, expected: &str, supplied: Option<&str>) -> bool {
    !path.starts_with("/api/") || authorized(expected, supplied)
}

pub fn authorized(expected: &str, supplied: Option<&str>) -> bool {
    let Some(supplied) = supplied else { return false };
    if expected.len() != 64 || supplied.len() != expected.len() {
        return false;
    }
    expected.bytes().zip(supplied.bytes()).fold(0u8, |diff, (a, b)| diff | (a ^ b)) == 0
}

#[cfg(test)]
mod tests {
    use super::{api_allowed, authorized};

    #[test]
    fn both_api_routes_require_token() {
        let token = "f".repeat(64);
        for path in ["/api/state", "/api/action"] {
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
