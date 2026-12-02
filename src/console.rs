use super::App;
use axum::{
    extract::{ConnectInfo, Path, Request, State},
    http::{HeaderMap, StatusCode, header},
    middleware::Next,
    response::{Html, IntoResponse, Redirect, Response},
};
use std::{
    fmt::Write,
    net::{IpAddr, SocketAddr},
    sync::Arc,
};

pub async fn ingress(
    State(app): State<Arc<App>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    req: Request,
    next: Next,
) -> Response {
    if !peer.ip().is_loopback() && app.gateway.map(IpAddr::V4) != Some(peer.ip()) {
        return StatusCode::FORBIDDEN.into_response();
    }
    next.run(req).await
}

fn local_host<'a>(app: &App, headers: &'a HeaderMap) -> Option<&'a str> {
    let host = headers.get(header::HOST)?.to_str().ok()?;
    let forwarded = headers.keys().any(|k| {
        k.as_str().starts_with("x-forwarded-")
            || matches!(k.as_str(), "forwarded" | "cf-connecting-ip" | "cf-ray")
    });
    (app.local_hosts.iter().any(|h| h == host) && !forwarded).then_some(host)
}

fn escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

pub async fn page(State(app): State<Arc<App>>, headers: HeaderMap) -> Response {
    if local_host(&app, &headers).is_none() {
        return StatusCode::FORBIDDEN.into_response();
    }
    let enabled = app.enabled.read().unwrap();
    let mut rows = String::new();
    for tool in &app.tools {
        let name = tool.name.as_ref();
        let title = escape(tool.title.as_deref().unwrap_or(name));
        let checked = enabled.contains(name);
        let action = if checked { "disable" } else { "enable" };
        let locked = name == "exec_command" && !app.allow_exec;
        let (disabled, status) = if locked {
            ("disabled", "配置已锁定")
        } else if checked {
            ("", "已启用")
        } else {
            ("", "已停用")
        };
        let note = match (name, locked) {
            ("exec_command", true) => {
                "<small>启动配置需设置 <code>allow_command_execution</code> 为 true。</small>"
            }
            ("exec_command", false) => {
                "<small>每条命令使用独立的进程空间和临时目录，仅挂载当前工作区，禁止联网。</small>"
            }
            _ => "",
        };
        write!(rows,r#"<li><div class="name"><strong>{title}</strong><code>{name}</code>{note}</div><form method="post" action="/tools/{name}/{action}"><span class="state">{status}</span><button role="switch" aria-label="{title}" aria-checked="{checked}" {disabled}><span></span></button></form></li>"#).unwrap();
    }
    let html = include_str!("../console.html")
        .replace("$rows", &rows)
        .replace("$enabled", &enabled.len().to_string())
        .replace("$total", &app.tools.len().to_string())
        .replace("$root", &escape(&app.workspace.root.to_string_lossy()));
    ([(header::CACHE_CONTROL,"no-store"),(header::X_CONTENT_TYPE_OPTIONS,"nosniff"),
      (header::CONTENT_SECURITY_POLICY,"default-src 'none'; style-src 'unsafe-inline'; form-action 'self'; frame-ancestors 'none'; base-uri 'none'")],Html(html)).into_response()
}

pub async fn toggle(
    State(app): State<Arc<App>>,
    Path((name, action)): Path<(String, String)>,
    headers: HeaderMap,
) -> Response {
    let Some(host) = local_host(&app, &headers) else {
        return StatusCode::FORBIDDEN.into_response();
    };
    if !headers
        .get(header::ORIGIN)
        .is_some_and(|v| v.as_bytes() == format!("http://{host}").as_bytes())
    {
        return StatusCode::FORBIDDEN.into_response();
    }
    if !app.tools.iter().any(|t| t.name == name) {
        return StatusCode::NOT_FOUND.into_response();
    }
    let mut enabled = app.enabled.write().unwrap();
    match action.as_str() {
        "enable" if name == "exec_command" && !app.allow_exec => {
            return StatusCode::FORBIDDEN.into_response();
        }
        "enable" => {
            enabled.insert(name);
        }
        "disable" => {
            enabled.remove(&name);
        }
        _ => return StatusCode::NOT_FOUND.into_response(),
    }
    Redirect::to("/").into_response()
}
