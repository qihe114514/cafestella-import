use super::psys_host::{browser, http_server};
use super::{handle_action, render, set_status, snapshot};
use cafestella_ui::{Action, StatusKind, parse_action};
use std::sync::{Mutex, OnceLock};

static SERVER: OnceLock<Mutex<Option<(u32, String, String)>>> = OnceLock::new();
fn server() -> &'static Mutex<Option<(u32, String, String)>> { SERVER.get_or_init(|| Mutex::new(None)) }

pub async fn start() {
    let mut random = [0u8; 32];
    if let Err(error) = getrandom::fill(&mut random) {
        tracing::warn!(%error, "控制面板凭证生成失败，原生界面仍可使用");
        return;
    }
    let token: String = random.iter().map(|byte| format!("{byte:02x}")).collect();
    match http_server::start(http_server::ServerOptions { port: 0, bind_all_interfaces: false }).await {
        Ok(info) => *server().lock().unwrap() = Some((info.id, info.url.trim_end_matches('/').to_string(), token)),
        Err(error) => tracing::warn!(%error, "控制面板服务器启动失败，原生界面仍可使用"),
    }
}
pub async fn reopen() {
    let url = server().lock().unwrap().as_ref().map(|(_, url, token)| format!("{url}/#{token}"));
    let Some(url) = url else {
        set_status(StatusKind::Bad, "控制面板服务尚未启动或启动失败，请稍后重试；若仍失败请重启插件或改用原生界面");
        render();
        return;
    };
    wit_bindgen::spawn(async move {
        let options = browser::OpenOptions { url, title: Some("星光咖啡馆导入器".into()), user_agent: None, intercept_prefixes: vec![], close_on_intercept: false, ephemeral: false, width: Some(420), height: Some(860) };
        if browser::open(options).await.is_err() {
            tracing::warn!("打开控制面板失败");
            set_status(StatusKind::Bad, "打开控制面板失败，请检查浏览器权限后重试，或改用原生界面");
        } else {
            set_status(StatusKind::Info, "控制面板已打开");
        }
        render();
    });
}
fn response(status: u16, content_type: &str, body: &[u8]) -> http_server::Response {
    http_server::Response { status, headers: vec![
        http_server::Header { name: "content-type".into(), value: content_type.into() },
        http_server::Header { name: "cache-control".into(), value: "no-store".into() },
        http_server::Header { name: "x-content-type-options".into(), value: "nosniff".into() },
        http_server::Header { name: "referrer-policy".into(), value: "no-referrer".into() },
        http_server::Header { name: "content-security-policy".into(), value: "default-src 'self'; script-src 'self' 'unsafe-inline'; style-src 'self' 'unsafe-inline'; img-src 'self' data: https://q1.qlogo.cn; connect-src 'self'; base-uri 'none'; frame-ancestors 'none'".into() },
    ], body: body.to_vec() }
}
fn header<'a>(request: &'a http_server::Request, name: &str) -> Option<&'a str> {
    request.headers.iter().find(|h| h.name.eq_ignore_ascii_case(name)).map(|h| h.value.as_str())
}
pub async fn handle(id: u32, request: http_server::Request) -> http_server::Response {
    let configured = server().lock().unwrap().clone();
    let Some((expected, origin, token)) = configured else { return response(403, "text/plain", b"forbidden") };
    let authority = origin.strip_prefix("http://").unwrap_or("");
    if id != expected || !(authority.starts_with("127.0.0.1:") || authority.starts_with("localhost:")) || header(&request, "host") != Some(authority) {
        return response(403, "text/plain", b"forbidden");
    }
    if !crate::panel_auth::api_allowed(&request.path, &token, header(&request, "x-stella-token")) {
        return response(403, "text/plain", b"forbidden");
    }
    match (request.method.as_str(), request.path.as_str()) {
        ("GET", "/") | ("GET", "/index.html") => response(200, "text/html; charset=utf-8", include_bytes!("../../web/index.html")),
        ("GET", "/app.js") => response(200, "text/javascript; charset=utf-8", include_bytes!("../../web/app.js")),
        ("GET", "/app.css") => response(200, "text/css; charset=utf-8", include_bytes!("../../web/app.css")),
        ("GET", "/icon.png") => response(200, "image/png", include_bytes!("../../icon.png")),
        ("GET", "/api/state") => {
            let mut value = super::web::snapshot_json(&snapshot());
            value["accountAuth"] = super::update(|state| state.account_auth.clone()).into();
            response(200, "application/json; charset=utf-8", value.to_string().as_bytes())
        },
        ("POST", "/api/action") => {
            if header(&request, "origin") != Some(origin.as_str()) || header(&request, "x-stella-panel") != Some("1") || request.body.len() > 1024 {
                return response(403, "text/plain", b"forbidden");
            }
            let Ok(id) = std::str::from_utf8(&request.body) else { return response(400, "text/plain", b"bad action") };
            match id.trim() {
                "cloud-authorize" => { super::cloud::load_account().await; return response(200, "application/json", b"{\"ok\":true}"); }
                "cloud-forget" => { super::cloud::forget_local_account(); return response(200, "application/json", b"{\"ok\":true}"); }
                _ => {}
            }
            let Some(action) = parse_action(id.trim()) else { return response(400, "text/plain", b"bad action") };
            if matches!(action, Action::OpenPanel | Action::OpenPanelAnyway | Action::UseNative | Action::BackToLanding | Action::Hover(_) | Action::Press(_)) { return response(400, "text/plain", b"bad action"); }
            if let Action::SavesConfirmDelete(slot) = &action {
                let key = slot.map_or_else(|| "auto".to_string(), |n| n.to_string());
                if snapshot().confirm_delete_save.as_deref() != Some(key.as_str()) {
                    return response(409, "text/plain", b"confirmation required");
                }
            }
            handle_action(action).await;
            response(200, "application/json", b"{\"ok\":true}")
        }
        _ => response(404, "text/plain", b"not found"),
    }
}
