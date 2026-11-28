//! 云服务的 WASI HTTP 客户端。只发送宿主公开账号 ID 与本设备凭证，不接触宿主令牌。

use serde_json::Value;
use wasip3::http::{client, types};
use wasip3::{wit_future, wit_stream};

#[path = "deadline.rs"]
pub(super) mod deadline;

const TOTAL_TIMEOUT_NS: u64 = 60_000_000_000;

const MAX_RESPONSE_BYTES: usize = 384 * 1024;
const API_ROOT: &str = "/api/cloud/v1";

#[derive(Debug)]
pub struct ApiFailure {
    pub status: u16,
    #[allow(dead_code)]
    pub code: String,
    pub message: String,
    #[allow(dead_code)]
    pub body: Option<Value>,
}

impl ApiFailure {
    pub fn transport(message: impl Into<String>) -> Self {
        Self {
            status: 0,
            code: "network_error".into(),
            message: message.into(),
            body: None,
        }
    }
}

pub fn random_id() -> Result<String, String> {
    let mut bytes = [0_u8; 16];
    getrandom::fill(&mut bytes).map_err(|_| "无法生成安全设备 ID".to_string())?;
    let mut id = String::with_capacity(32);
    for byte in bytes {
        id.push_str(&format!("{byte:02x}"));
    }
    Ok(id)
}

pub fn validate_server(value: &str) -> Result<String, String> {
    let uri = value
        .trim()
        .trim_end_matches('/')
        .parse::<wstd::http::Uri>()
        .map_err(|_| "云服务器地址无效".to_string())?;
    if uri.scheme_str() != Some("https")
        && uri.authority().is_none_or(|host| {
            !host.host().eq_ignore_ascii_case("localhost")
                && host.host() != "127.0.0.1"
                && host.host() != "[::1]"
        })
    {
        return Err("云服务器必须使用 HTTPS（本机测试可用 HTTP）".into());
    }
    if uri.path() != "/" && !uri.path().is_empty() {
        return Err("云服务器地址不要带路径".into());
    }
    if uri.query().is_some() {
        return Err("云服务器地址不要带查询参数".into());
    }
    Ok(value.trim().trim_end_matches('/').to_string())
}

fn parse_response(status: u16, bytes: &[u8]) -> Result<Value, ApiFailure> {
    let value = serde_json::from_slice::<Value>(bytes).ok();
    if !(200..300).contains(&status) {
        return Err(ApiFailure {
            status,
            code: value
                .as_ref()
                .and_then(|v| v.get("error"))
                .and_then(Value::as_str)
                .unwrap_or("http_error")
                .to_string(),
            message: value
                .as_ref()
                .and_then(|v| v.get("message"))
                .and_then(Value::as_str)
                .unwrap_or("云服务请求失败")
                .to_string(),
            body: value,
        });
    }
    value.ok_or_else(|| ApiFailure::transport("云服务器返回的不是合法 JSON"))
}

pub async fn request(
    server: &str,
    method: &str,
    path: &str,
    credential: Option<&str>,
    body: Option<Value>,
) -> Result<Value, ApiFailure> {
    let url = format!(
        "{}{API_ROOT}{path}",
        validate_server(server).map_err(ApiFailure::transport)?
    );
    let uri = url
        .parse::<wstd::http::Uri>()
        .map_err(|error| ApiFailure::transport(error.to_string()))?;
    let method = method
        .parse::<wstd::http::Method>()
        .map_err(|error| ApiFailure::transport(error.to_string()))?;
    let headers = types::Headers::new();
    if let Some(credential) = credential {
        headers
            .append("Authorization", format!("Bearer {credential}").as_bytes())
            .map_err(|error| ApiFailure::transport(format!("{error:?}")))?;
    }
    let body = if let Some(body) = body {
        headers
            .append("Content-Type", b"application/json")
            .map_err(|error| ApiFailure::transport(format!("{error:?}")))?;
        serde_json::to_vec(&body).map_err(|error| ApiFailure::transport(error.to_string()))?
    } else {
        Vec::new()
    };
    let options = types::RequestOptions::new();
    let timeout = Some(15_000_000_000);
    options
        .set_connect_timeout(timeout)
        .map_err(|error| ApiFailure::transport(format!("{error:?}")))?;
    options
        .set_first_byte_timeout(timeout)
        .map_err(|error| ApiFailure::transport(format!("{error:?}")))?;
    options
        .set_between_bytes_timeout(timeout)
        .map_err(|error| ApiFailure::transport(format!("{error:?}")))?;
    let (mut body_tx, body_rx) = wit_stream::new();
    let (trailers_tx, trailers_rx) = wit_future::new(|| Ok(None));
    let (request, transmitted) =
        types::Request::new(headers, Some(body_rx), trailers_rx, Some(options));
    request
        .set_method(&types::Method::Other(method.as_str().to_string()))
        .map_err(|_| ApiFailure::transport("HTTP 方法无效"))?;
    let scheme = match uri.scheme_str() {
        Some("https") => types::Scheme::Https,
        Some("http") => types::Scheme::Http,
        _ => return Err(ApiFailure::transport("云服务器地址无效")),
    };
    request
        .set_scheme(Some(&scheme))
        .map_err(|_| ApiFailure::transport("云服务器地址无效"))?;
    request
        .set_authority(uri.authority().map(|value| value.as_str()))
        .map_err(|_| ApiFailure::transport("云服务器地址无效"))?;
    request
        .set_path_with_query(uri.path_and_query().map(|value| value.as_str()))
        .map_err(|_| ApiFailure::transport("云服务器地址无效"))?;
    let deadline_at = wasip3::clocks::monotonic_clock::now().saturating_add(TOTAL_TIMEOUT_NS);
    let response_status = std::cell::Cell::new(None);
    let operation = async {
        let (_, _, value) = futures::try_join!(
            async {
                transmitted
                    .await
                    .map_err(|error| ApiFailure::transport(format!("无法连接云服务器：{error:?}")))
            },
            async {
                let remaining = body_tx.write_all(body).await;
                drop(body_tx);
                let _ = trailers_tx.write(Ok(None)).await;
                if !remaining.is_empty() {
                    return Err(ApiFailure::transport("云服务器请求发送失败"));
                }
                Ok(())
            },
            async {
                let response = client::send(request).await.map_err(|error| {
                    ApiFailure::transport(format!("无法连接云服务器：{error:?}"))
                })?;
                let status = response.get_status_code();
                response_status.set(Some(status));
                let (_, result_rx) = wit_future::new(|| Ok(()));
                let (mut body, trailers) = types::Response::consume_body(response, result_rx);
                let mut bytes = Vec::new();
                loop {
                    let (result, chunk) = body.read(Vec::with_capacity(8192)).await;
                    if bytes.len() + chunk.len() > MAX_RESPONSE_BYTES {
                        return Err(response_too_large(status));
                    }
                    bytes.extend_from_slice(&chunk);
                    if matches!(result, wasip3::wit_bindgen::StreamResult::Dropped) {
                        break;
                    }
                }
                if let Err(error) = trailers.await {
                    return Err(response_read_error(status, format!("{error:?}")));
                }
                parse_response(status, &bytes)
            }
        )?;
        Ok(value)
    };
    deadline::until_deadline(
        operation,
        wasip3::clocks::monotonic_clock::wait_until(deadline_at),
    )
    .await
    .unwrap_or_else(|| {
        Err(match deadline::error_status(&response_status) {
            Some(status) => response_read_error(status, "请求超时".into()),
            None => ApiFailure::transport("云服务请求超时"),
        })
    })
}

fn response_read_error(status: u16, error: String) -> ApiFailure {
    if !(200..300).contains(&status) {
        ApiFailure {
            status,
            code: "http_error".into(),
            message: "云服务器响应读取失败".into(),
            body: None,
        }
    } else {
        ApiFailure::transport(format!("云服务器响应读取失败：{error}"))
    }
}

fn response_too_large(status: u16) -> ApiFailure {
    if !(200..300).contains(&status) {
        ApiFailure {
            status,
            code: "http_error".into(),
            message: "云服务器响应过大".into(),
            body: None,
        }
    } else {
        ApiFailure::transport("云服务器响应过大")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn non_json_unauthorized_keeps_status() {
        for body in [b"".as_slice(), b"unauthorized", b"<html>denied</html>"] {
            let failure = parse_response(401, body).unwrap_err();
            assert_eq!(failure.status, 401);
            assert!(failure.body.is_none());
        }
        assert_eq!(
            parse_response(409, br#"{"error":"authorization_pending"}"#)
                .unwrap_err()
                .status,
            409
        );
        assert!(parse_response(200, b"bad").is_err());
    }
}
