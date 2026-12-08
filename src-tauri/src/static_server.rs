use crate::models::{ProxyRule, StaticServerConfig};
use axum::{
    body::{Body, Bytes},
    extract::ws::{Message as WsMessage, WebSocketUpgrade},
    extract::{FromRequestParts, Request, State as AxumState},
    http::{header, Method, StatusCode},
    http::{HeaderMap, HeaderName},
    response::{IntoResponse, Response},
    routing::any,
    Router,
};
use futures_util::{SinkExt, StreamExt, TryStreamExt};
use std::path::PathBuf;
use tokio_tungstenite::tungstenite::protocol::CloseFrame as TgCloseFrame;
use tokio_tungstenite::tungstenite::Message as TgMessage;

pub async fn start_static_server(
    config: &StaticServerConfig,
    error_log_dir: std::path::PathBuf,
) -> Result<tokio::task::AbortHandle, String> {
    let port = config.port;
    let root_dir = config.root_dir.clone();
    let spa_mode = config.spa_mode;
    // 首页文件名留空时 `root_dir.join("")` 就是根目录本身，目录首页会全部 404
    let index_file = if config.index_file.trim().is_empty() {
        "index.html".to_string()
    } else {
        config.index_file.clone()
    };
    let proxy_rules = config.proxy_rules.clone();

    let root = PathBuf::from(&root_dir);
    if !root.exists() {
        return Err(format!("目录不存在: {}", root_dir));
    }
    if !root.is_dir() {
        return Err(format!("不是目录: {}", root_dir));
    }

    let canonical_root = root
        .canonicalize()
        .map_err(|e| format!("无法解析目录: {}", e))?;

    let server_state = ServerState {
        root_dir: canonical_root,
        error_log_dir,
        spa_mode,
        index_file,
        proxy_rules,
        client: reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(300))
            .connect_timeout(std::time::Duration::from_secs(10))
            // 反向代理必须原样透传 3xx：跟随重定向会吞掉后端的 302 及其 Set-Cookie，
            // 也会把请求带到任意主机
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .build()
            .map_err(|e| format!("创建 HTTP 客户端失败: {}", e))?,
    };

    // 不挂全局 CORS 层：静态文件响应带 Access-Control-Allow-Origin: *
    // 会让用户浏览器里访问的任意网站都能读取本机项目目录内容。
    // 需要跨域的是被代理的后端接口，CORS 头只在代理响应上补。
    let app = Router::new()
        .fallback(any(handler))
        .with_state(server_state);

    // 默认只监听本机：0.0.0.0 会把整个项目目录暴露给同网段的任何机器
    let bind_addr = if config.allow_lan {
        "0.0.0.0"
    } else {
        "127.0.0.1"
    };
    let listener = tokio::net::TcpListener::bind(format!("{}:{}", bind_addr, port))
        .await
        .map_err(|e| format!("端口 {} 绑定失败: {}", port, e))?;

    let handle = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    })
    .abort_handle();

    Ok(handle)
}

#[derive(Clone)]
struct ServerState {
    root_dir: PathBuf,
    /// 内部错误写入的文件目录（release 版没有控制台，不能用 eprintln!）
    error_log_dir: PathBuf,
    spa_mode: bool,
    index_file: String,
    proxy_rules: Vec<ProxyRule>,
    client: reqwest::Client,
}

fn sanitize_path(path: &str, root: &PathBuf) -> Option<PathBuf> {
    let decoded = percent_decode(path)?;
    // 只接受纯相对路径（逐段都是普通目录名 / 文件名）。URL 路径以 `/` 分段，
    // 盘符、UNC、根相对（`C:`、`\\host\share`、`\x`）或 `..` 只可能是构造出来的。
    // 必须在 join 之前拦：这些路径在 Windows 上会把 root 整个替换掉，随后的
    // canonicalize 就会真的去访问它——目标是远程主机时，本机会带着登录凭据去发起
    // SMB 连接，工作线程也会一直阻塞到超时
    let is_relative = std::path::Path::new(&decoded).components().all(|c| {
        matches!(
            c,
            std::path::Component::Normal(_) | std::path::Component::CurDir
        )
    });
    if !is_relative {
        return None;
    }
    let file_path = root.join(&decoded);
    match file_path.canonicalize() {
        Ok(canonical) => {
            if canonical.starts_with(root) {
                Some(canonical)
            } else {
                None
            }
        }
        Err(_) => None,
    }
}

/// 解码 URL 编码路径。`%XX` 转义为对应字节；
/// 解码结果不是合法 UTF-8 时返回 `None`（由调用方拒绝请求，避免回退到根目录）。
/// 注意：路径段中的 `+` 按 RFC 3986 为字面量，不做空格解码（仅表单编码的 query 中 `+` 表示空格）。
fn percent_decode(input: &str) -> Option<String> {
    let mut result = Vec::new();
    let bytes = input.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hex = String::from_utf8_lossy(&bytes[i + 1..i + 3]);
            if let Ok(byte) = u8::from_str_radix(&hex, 16) {
                result.push(byte);
                i += 3;
                continue;
            }
        }
        result.push(bytes[i]);
        i += 1;
    }
    String::from_utf8(result).ok()
}

/// 匹配代理规则，取路径前缀最长的一条。
///
/// 注意 `/`（以及空串）是合法的 catch-all 规则，前缀长度为 0；
/// 用 `Option` 记录当前最优长度，避免 0 长度规则永远匹配不上。
fn match_proxy_rule<'a>(path: &str, rules: &'a [ProxyRule]) -> Option<&'a ProxyRule> {
    let mut best_match: Option<&'a ProxyRule> = None;
    let mut best_len: Option<usize> = None;

    for rule in rules {
        let rule_path = rule.path.trim_end_matches('/');
        let req_path = path.trim_end_matches('/');

        let matched = rule_path.is_empty()
            || req_path == rule_path
            || req_path.starts_with(&format!("{}/", rule_path));
        if matched && best_len.map(|best| rule_path.len() > best).unwrap_or(true) {
            best_len = Some(rule_path.len());
            best_match = Some(rule);
        }
    }

    best_match
}

/// 给被代理的后端响应补跨域头（本地静态文件不加，避免被任意网站读取）
fn with_cors(mut builder: axum::http::response::Builder) -> axum::http::response::Builder {
    builder = builder
        .header(header::ACCESS_CONTROL_ALLOW_ORIGIN, "*")
        .header(header::ACCESS_CONTROL_ALLOW_METHODS, "*")
        .header(header::ACCESS_CONTROL_ALLOW_HEADERS, "*");
    builder
}

/// 跨域预检响应：直接回 204，不必打扰后端。
///
/// 放行的方法与请求头照抄预检里声明的，没声明才回 `*`。不能图省事一律回 `*`：
/// 按 Fetch 规范，`Access-Control-Allow-Headers: *` 不匹配 `Authorization` 这类凭据头，
/// 带 token 的跨域接口会直接卡在预检——浏览器端只报一句 CORS 错误，很难定位
fn preflight_response(req_headers: &HeaderMap) -> Response {
    let requested = |name: &str| {
        req_headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .map(|v| v.trim())
            .filter(|v| !v.is_empty())
            .map(str::to_string)
    };
    Response::builder()
        .status(StatusCode::NO_CONTENT)
        .header(header::ACCESS_CONTROL_ALLOW_ORIGIN, "*")
        .header(
            header::ACCESS_CONTROL_ALLOW_METHODS,
            requested("access-control-request-method").unwrap_or_else(|| "*".to_string()),
        )
        .header(
            header::ACCESS_CONTROL_ALLOW_HEADERS,
            requested("access-control-request-headers").unwrap_or_else(|| "*".to_string()),
        )
        .header(header::ACCESS_CONTROL_MAX_AGE, "600")
        .body(Body::empty())
        .unwrap_or_else(|_| (StatusCode::NO_CONTENT, "").into_response())
}

/// 转发给后端的重写路径。
/// 保留尾部斜杠：后端（Django/Spring/nginx 等）可能区分 `/a/b` 与 `/a/b/`
fn rewrite_path(path: &str, rule_path: &str) -> String {
    match path.strip_prefix(rule_path) {
        Some("") => "/".to_string(),
        Some(rest) if rest.starts_with('/') => rest.to_string(),
        // 规则为 catch-all（空前缀）时原样转发
        Some(rest) => format!("/{}", rest),
        None => "/".to_string(),
    }
}

async fn handler(AxumState(state): AxumState<ServerState>, req: Request) -> Response {
    let uri = req.uri().clone();
    let path = uri.path();

    let is_ws_upgrade = req
        .headers()
        .get(header::UPGRADE)
        .and_then(|v| v.to_str().ok())
        .map(|v| v.eq_ignore_ascii_case("websocket"))
        .unwrap_or(false);

    if let Some(rule) = match_proxy_rule(path, &state.proxy_rules) {
        if is_ws_upgrade {
            return ws_proxy(rule, req, &state).await;
        }
        return proxy_request(rule, req, &state.client).await;
    }

    let req_headers = req.headers().clone();
    let req_method = req.method().clone();

    let trimmed = path.trim_start_matches('/');

    if trimmed.is_empty() {
        if let Some(resp) = serve_file(
            &state.root_dir.join(&state.index_file),
            &req_headers,
            &req_method,
        )
        .await
        {
            return resp;
        }
        return (StatusCode::NOT_FOUND, "Not Found").into_response();
    }

    if let Some(file_path) = sanitize_path(trimmed, &state.root_dir) {
        if file_path.is_file() {
            return serve_file(&file_path, &req_headers, &req_method)
                .await
                .unwrap_or_else(|| {
                    (StatusCode::INTERNAL_SERVER_ERROR, "Read Error").into_response()
                });
        }

        if file_path.is_dir() {
            let index = file_path.join(&state.index_file);
            if index.is_file() {
                return serve_file(&index, &req_headers, &req_method)
                    .await
                    .unwrap_or_else(|| {
                        (StatusCode::INTERNAL_SERVER_ERROR, "Read Error").into_response()
                    });
            }
        }
    }

    if state.spa_mode {
        let index_path = state.root_dir.join(&state.index_file);
        if index_path.is_file() {
            return serve_file(&index_path, &req_headers, &req_method)
                .await
                .unwrap_or_else(|| (StatusCode::NOT_FOUND, "Not Found").into_response());
        }
    }

    (StatusCode::NOT_FOUND, "Not Found").into_response()
}

/// 单区间 Range 解析结果
enum RangeSpec {
    /// 没有 Range（或无法处理的多区间）：返回完整内容
    Full,
    /// 闭区间 [start, end]
    Partial(u64, u64),
    /// 越界：按 HTTP 规范返回 416
    Unsatisfiable,
}

fn parse_range(value: Option<&str>, len: u64) -> RangeSpec {
    let Some(value) = value else {
        return RangeSpec::Full;
    };
    let Some(rest) = value.strip_prefix("bytes=") else {
        return RangeSpec::Full;
    };
    // 多区间不支持：退回完整响应（规范允许）
    if rest.contains(',') {
        return RangeSpec::Full;
    }
    let Some((start_s, end_s)) = rest.split_once('-') else {
        return RangeSpec::Full;
    };
    let (start_s, end_s) = (start_s.trim(), end_s.trim());

    if start_s.is_empty() {
        // 后缀区间：最后 N 字节
        let Ok(n) = end_s.parse::<u64>() else {
            return RangeSpec::Full;
        };
        if n == 0 || len == 0 {
            return RangeSpec::Unsatisfiable;
        }
        let n = n.min(len);
        return RangeSpec::Partial(len - n, len - 1);
    }

    let Ok(start) = start_s.parse::<u64>() else {
        return RangeSpec::Full;
    };
    if start >= len {
        return RangeSpec::Unsatisfiable;
    }
    let end = if end_s.is_empty() {
        len - 1
    } else {
        match end_s.parse::<u64>() {
            Ok(e) => e.min(len - 1),
            Err(_) => return RangeSpec::Full,
        }
    };
    if end < start {
        return RangeSpec::Unsatisfiable;
    }
    RangeSpec::Partial(start, end)
}

/// 文件响应：流式读取 + 单区间 Range + ETag 条件请求 + HEAD。
///
/// 旧实现把整个文件读进内存再切片，托管大文件（视频等）时内存会成倍膨胀，
/// Range 也失去了流式传输的意义。
async fn serve_file(
    path: &std::path::Path,
    req_headers: &HeaderMap,
    method: &Method,
) -> Option<Response> {
    let meta = tokio::fs::metadata(path).await.ok()?;
    if meta.is_dir() {
        return None;
    }
    let len = meta.len();
    let mime = guess_mime(path);

    // 弱 ETag：长度 + 修改时间，足够判断文件是否变化
    let etag = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| format!("\"{:x}-{:x}\"", len, d.as_nanos()));

    let conditional_hit = match (
        etag.as_deref(),
        req_headers
            .get(header::IF_NONE_MATCH)
            .and_then(|v| v.to_str().ok()),
    ) {
        (Some(tag), Some(client_tag)) => client_tag.trim() == tag,
        _ => false,
    };
    if conditional_hit {
        let mut resp = Response::builder().status(StatusCode::NOT_MODIFIED);
        if let Some(tag) = etag.as_deref() {
            resp = resp.header(header::ETAG, tag);
        }
        return resp.body(Body::empty()).ok();
    }

    let is_head = method == Method::HEAD;
    // 用 no-cache（每次校验）+ ETag 取代 no-store：调试时不会拿到旧文件，
    // 同时命中 304 时省掉重复传输
    let base_headers = |builder: axum::http::response::Builder,
                        extra: Vec<(HeaderName, String)>| {
        let mut builder = builder
            .header(header::CONTENT_TYPE, mime.clone())
            .header(header::ACCEPT_RANGES, "bytes")
            .header(header::CACHE_CONTROL, "no-cache, must-revalidate");
        if let Some(tag) = etag.as_deref() {
            builder = builder.header(header::ETAG, tag);
        }
        for (name, value) in extra {
            builder = builder.header(name, value);
        }
        builder
    };

    let (status, start, end) = match parse_range(
        req_headers.get(header::RANGE).and_then(|v| v.to_str().ok()),
        len,
    ) {
        RangeSpec::Full => (StatusCode::OK, 0, len.saturating_sub(1)),
        RangeSpec::Partial(start, end) => (StatusCode::PARTIAL_CONTENT, start, end),
        RangeSpec::Unsatisfiable => {
            let resp = Response::builder()
                .status(StatusCode::RANGE_NOT_SATISFIABLE)
                .header(header::CONTENT_RANGE, format!("bytes */{}", len))
                .header(header::ACCEPT_RANGES, "bytes")
                .body(Body::empty())
                .ok()?;
            return Some(resp);
        }
    };

    // 空文件：只回响应头
    if len == 0 {
        let resp = base_headers(Response::builder().status(StatusCode::OK), vec![])
            .header(header::CONTENT_LENGTH, "0")
            .body(Body::empty())
            .ok()?;
        return Some(resp);
    }

    let content_length = end - start + 1;
    let extra = if status == StatusCode::PARTIAL_CONTENT {
        vec![(
            header::CONTENT_RANGE,
            format!("bytes {}-{}/{}", start, end, len),
        )]
    } else {
        vec![]
    };
    let builder = base_headers(Response::builder().status(status), extra)
        .header(header::CONTENT_LENGTH, content_length.to_string());

    if is_head {
        return builder.body(Body::empty()).ok();
    }

    let mut file = tokio::fs::File::open(path).await.ok()?;
    if start > 0 {
        use tokio::io::AsyncSeekExt;
        file.seek(std::io::SeekFrom::Start(start)).await.ok()?;
    }

    // 每次读取一块，边读边发，内存占用与文件大小无关
    let stream =
        futures_util::stream::unfold((file, content_length), |(mut file, remaining)| async move {
            if remaining == 0 {
                return None;
            }
            const CHUNK: u64 = 64 * 1024;
            let to_read = remaining.min(CHUNK) as usize;
            let mut buf = vec![0u8; to_read];
            use tokio::io::AsyncReadExt;
            match file.read(&mut buf).await {
                Ok(0) => None,
                Ok(n) => {
                    buf.truncate(n);
                    Some((
                        Ok::<_, std::io::Error>(Bytes::from(buf)),
                        (file, remaining - n as u64),
                    ))
                }
                Err(e) => Some((Err(e), (file, 0))),
            }
        });

    builder.body(Body::from_stream(stream)).ok()
}

/// WebSocket 握手时不转发给后端的逐跳头
fn is_ws_handshake_header(name: &HeaderName) -> bool {
    matches!(
        name.as_str(),
        "host"
            | "connection"
            | "upgrade"
            | "sec-websocket-key"
            | "sec-websocket-version"
            | "sec-websocket-extensions"
    )
}

/// 将 WebSocket 升级请求代理到目标服务（支持 Vite HMR 等场景）。
///
/// 先与后端完成握手再回客户端 101，这样才能：
/// - 把后端选定的子协议（Sec-WebSocket-Protocol）回给浏览器，否则带子协议的
///   连接会被浏览器直接拒绝；
/// - 转发 Cookie / Authorization / Origin 等握手头，鉴权的 WS 端点才连得上；
/// - 后端连不上时返回 502 而不是"看似成功的 101 后立刻断开"。
async fn ws_proxy(rule: &ProxyRule, req: Request, state: &ServerState) -> Response {
    let target = rule.target.trim_end_matches('/');
    let scheme = if target.starts_with("https://") {
        "wss"
    } else {
        "ws"
    };
    let rest = target
        .trim_start_matches("http://")
        .trim_start_matches("https://");

    let path = req.uri().path();
    let query = req
        .uri()
        .query()
        .map(|q| format!("?{}", q))
        .unwrap_or_default();

    let proxy_path = if rule.rewrite {
        rewrite_path(path, rule.path.trim_end_matches('/'))
    } else {
        path.to_string()
    };

    let ws_url = format!("{}://{}{}{}", scheme, rest, proxy_path, query);

    let (mut parts, _body) = req.into_parts();

    let upgrade = match WebSocketUpgrade::from_request_parts(&mut parts, &()).await {
        Ok(u) => u,
        Err(_) => return (StatusCode::BAD_REQUEST, "WebSocket upgrade failed").into_response(),
    };

    // 用原始握手头构造后端请求；tungstenite 会补上它自己计算的那些字段
    let mut backend_req =
        match tokio_tungstenite::tungstenite::client::IntoClientRequest::into_client_request(
            ws_url.as_str(),
        ) {
            Ok(r) => r,
            Err(e) => {
                return (
                    StatusCode::BAD_GATEWAY,
                    format!("WebSocket 目标地址无效: {}", e),
                )
                    .into_response();
            }
        };
    for (name, value) in parts.headers.iter() {
        if is_ws_handshake_header(name) {
            continue;
        }
        backend_req
            .headers_mut()
            .insert(name.clone(), value.clone());
    }

    let connected = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        tokio_tungstenite::connect_async(backend_req),
    )
    .await;

    let (backend, backend_response) = match connected {
        Ok(Ok(v)) => v,
        Ok(Err(e)) => {
            crate::models::append_error_log(
                &state.error_log_dir,
                &format!("WebSocket 代理连接失败 {}: {}", ws_url, e),
            );
            return (
                StatusCode::BAD_GATEWAY,
                format!("WebSocket 代理连接失败: {}", e),
            )
                .into_response();
        }
        Err(_) => {
            crate::models::append_error_log(
                &state.error_log_dir,
                &format!("WebSocket 代理连接超时: {}", ws_url),
            );
            return (StatusCode::GATEWAY_TIMEOUT, "WebSocket 代理连接超时").into_response();
        }
    };

    // 把后端选定的子协议回给浏览器，否则浏览器会因响应里没有子协议而拒绝连接
    let negotiated: Vec<String> = backend_response
        .headers()
        .get(header::SEC_WEBSOCKET_PROTOCOL)
        .and_then(|v| v.to_str().ok())
        .map(|v| v.split(',').map(|s| s.trim().to_string()).collect())
        .unwrap_or_default();
    let upgrade = if negotiated.is_empty() {
        upgrade
    } else {
        upgrade.protocols(negotiated)
    };

    upgrade.on_upgrade(move |socket| async move {
        let (mut client_tx, mut client_rx) = socket.split();
        let (mut backend_tx, mut backend_rx) = backend.split();

        let client_to_backend = async move {
            while let Some(msg) = client_rx.next().await {
                match msg {
                    Ok(m) => {
                        if let Some(t) = axum_to_tg(m) {
                            if backend_tx.send(t).await.is_err() {
                                break;
                            }
                        }
                    }
                    Err(_) => break,
                }
            }
        };

        let backend_to_client = async move {
            while let Some(msg) = backend_rx.next().await {
                match msg {
                    Ok(m) => {
                        if let Some(t) = tg_to_axum(m) {
                            if client_tx.send(t).await.is_err() {
                                break;
                            }
                        }
                    }
                    Err(_) => break,
                }
            }
        };

        tokio::select! {
            _ = client_to_backend => {},
            _ = backend_to_client => {},
        }
    })
}

fn axum_to_tg(msg: WsMessage) -> Option<TgMessage> {
    match msg {
        WsMessage::Text(t) => Some(TgMessage::Text(t.to_string())),
        WsMessage::Binary(b) => Some(TgMessage::Binary(b.to_vec())),
        WsMessage::Ping(b) => Some(TgMessage::Ping(b.to_vec())),
        WsMessage::Pong(b) => Some(TgMessage::Pong(b.to_vec())),
        WsMessage::Close(f) => Some(TgMessage::Close(f.map(|f| TgCloseFrame {
            code: f.code.into(),
            reason: f.reason.to_string().into(),
        }))),
    }
}

fn tg_to_axum(msg: TgMessage) -> Option<WsMessage> {
    match msg {
        TgMessage::Text(t) => Some(WsMessage::Text(t.to_string().into())),
        TgMessage::Binary(b) => Some(WsMessage::Binary(b.into())),
        TgMessage::Ping(b) => Some(WsMessage::Ping(b.into())),
        TgMessage::Pong(b) => Some(WsMessage::Pong(b.into())),
        TgMessage::Close(f) => Some(WsMessage::Close(f.map(|f| axum::extract::ws::CloseFrame {
            code: f.code.into(),
            reason: f.reason.to_string().into(),
        }))),
        _ => None,
    }
}

async fn proxy_request(rule: &ProxyRule, req: Request, client: &reqwest::Client) -> Response {
    let target = rule.target.trim_end_matches('/');
    let path = req.uri().path();
    let query = req
        .uri()
        .query()
        .map(|q| format!("?{}", q))
        .unwrap_or_default();

    let proxy_url = if rule.rewrite {
        let rewritten = rewrite_path(path, rule.path.trim_end_matches('/'));
        format!("{}{}{}", target, rewritten, query)
    } else {
        format!("{}{}{}", target, path, query)
    };

    // 跨域预检：直接回 204，不必打扰后端
    if req.method() == Method::OPTIONS
        && req
            .headers()
            .contains_key(header::ACCESS_CONTROL_REQUEST_METHOD)
    {
        return preflight_response(req.headers());
    }

    // 原样转发方法名：此前没逐个列出的一律按 GET 转发，等于把写操作悄悄变成读操作
    let method = match reqwest::Method::from_bytes(req.method().as_str().as_bytes()) {
        Ok(m) => m,
        Err(_) => {
            return with_cors(Response::builder().status(StatusCode::NOT_IMPLEMENTED))
                .body(Body::empty())
                .unwrap_or_else(|_| (StatusCode::NOT_IMPLEMENTED, "").into_response())
        }
    };

    let (parts, body) = req.into_parts();

    let mut req_builder = client.request(method, &proxy_url);

    for (name, value) in parts.headers.iter() {
        let name_str = name.as_str();
        if matches!(
            name_str,
            "host"
                | "connection"
                | "transfer-encoding"
                | "content-length"
                | "accept-encoding"
                | "origin"
                | "referer"
        ) {
            continue;
        }
        if let Ok(v) = value.to_str() {
            req_builder = req_builder.header(name_str, v);
        }
    }

    // 流式转发请求体：不再整份读进内存，也不再有 50MB 的人工上限。
    // 只在原请求确实带 body 时才挂上——否则 GET 会被加上 Transfer-Encoding: chunked，
    // 部分后端会因此拒绝请求
    let has_body = parts
        .headers
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .map(|v| v != "0")
        .unwrap_or(false)
        || parts.headers.contains_key(header::TRANSFER_ENCODING);
    if has_body {
        req_builder = req_builder.body(reqwest::Body::wrap_stream(body.into_data_stream()));
    }

    match req_builder.send().await {
        Ok(resp) => {
            let status = resp.status();
            let resp_headers = resp.headers().clone();

            let stream = resp.bytes_stream();
            let body = Body::from_stream(stream.map_err(std::io::Error::other));

            let mut builder = with_cors(Response::builder().status(status.as_u16()));

            if let Some(headers_mut) = builder.headers_mut() {
                for (key, value) in resp_headers.iter() {
                    // content-encoding 必须原样透传：reqwest 没开自动解压（请求侧也已去掉
                    // accept-encoding），这里拿到的是后端压缩后的原始字节，剔掉这个头等于让
                    // 浏览器把压缩字节当明文解析。真解压了的话 reqwest 自己会摘掉它
                    if matches!(key.as_str(), "transfer-encoding" | "connection") {
                        continue;
                    }
                    // 必须用 append：insert 会把同名多值头（典型是 Set-Cookie）压成最后一个
                    headers_mut.append(key, value.clone());
                }
            }

            builder
                .body(body)
                .unwrap_or_else(|_| (StatusCode::BAD_GATEWAY, "Proxy Error").into_response())
        }
        Err(e) => {
            let msg = format!("Proxy error: {}", e);
            // 失败响应同样带上 CORS 头：跨域调用方才读得到这个 502，
            // 否则浏览器端只报一句 CORS 错误，「后端没起来」这类问题很难定位
            with_cors(Response::builder().status(StatusCode::BAD_GATEWAY))
                .body(Body::from(msg))
                .unwrap_or_else(|_| (StatusCode::BAD_GATEWAY, "Proxy Error").into_response())
        }
    }
}

fn guess_mime(path: &std::path::Path) -> String {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_lowercase();

    match ext.as_str() {
        "html" | "htm" => "text/html; charset=utf-8".to_string(),
        "css" => "text/css; charset=utf-8".to_string(),
        "js" | "mjs" => "application/javascript; charset=utf-8".to_string(),
        "json" => "application/json; charset=utf-8".to_string(),
        "png" => "image/png".to_string(),
        "jpg" | "jpeg" => "image/jpeg".to_string(),
        "gif" => "image/gif".to_string(),
        "svg" => "image/svg+xml".to_string(),
        "ico" => "image/x-icon".to_string(),
        "woff" => "font/woff".to_string(),
        "woff2" => "font/woff2".to_string(),
        "ttf" => "font/ttf".to_string(),
        "eot" => "application/vnd.ms-fontobject".to_string(),
        "webp" => "image/webp".to_string(),
        "webm" => "video/webm".to_string(),
        "mp4" => "video/mp4".to_string(),
        "wasm" => "application/wasm".to_string(),
        "map" => "application/json".to_string(),
        "xml" => "application/xml".to_string(),
        "txt" => "text/plain; charset=utf-8".to_string(),
        "pdf" => "application/pdf".to_string(),
        "ts" => "application/javascript; charset=utf-8".to_string(),
        "jsx" => "application/javascript; charset=utf-8".to_string(),
        "tsx" => "application/javascript; charset=utf-8".to_string(),
        _ => "application/octet-stream".to_string(),
    }
}

#[cfg(test)]
mod range_tests {
    use super::{parse_range, RangeSpec};

    fn partial(spec: RangeSpec) -> (u64, u64) {
        match spec {
            RangeSpec::Partial(s, e) => (s, e),
            _ => panic!("期望 Partial"),
        }
    }

    #[test]
    fn no_range_returns_full() {
        assert!(matches!(parse_range(None, 100), RangeSpec::Full));
        assert!(matches!(
            parse_range(Some("bytes=0-"), 0),
            RangeSpec::Unsatisfiable
        ));
    }

    #[test]
    fn normal_ranges() {
        assert_eq!(partial(parse_range(Some("bytes=0-99"), 100)), (0, 99));
        assert_eq!(partial(parse_range(Some("bytes=10-20"), 100)), (10, 20));
        // 开放区间取到文件末尾
        assert_eq!(partial(parse_range(Some("bytes=90-"), 100)), (90, 99));
        // 结束位置越界时收敛到末尾，而不是报错
        assert_eq!(partial(parse_range(Some("bytes=50-999"), 100)), (50, 99));
    }

    #[test]
    fn suffix_ranges() {
        // 最后 10 字节
        assert_eq!(partial(parse_range(Some("bytes=-10"), 100)), (90, 99));
        // 后缀长度超过文件大小：整份返回
        assert_eq!(partial(parse_range(Some("bytes=-500"), 100)), (0, 99));
    }

    #[test]
    fn unsatisfiable_ranges() {
        assert!(matches!(
            parse_range(Some("bytes=100-"), 100),
            RangeSpec::Unsatisfiable
        ));
        assert!(matches!(
            parse_range(Some("bytes=200-300"), 100),
            RangeSpec::Unsatisfiable
        ));
        assert!(matches!(
            parse_range(Some("bytes=-0"), 100),
            RangeSpec::Unsatisfiable
        ));
        assert!(matches!(
            parse_range(Some("bytes=50-10"), 100),
            RangeSpec::Unsatisfiable
        ));
    }

    #[test]
    fn unsupported_forms_fall_back_to_full() {
        // 多区间与非法语法都退回完整响应
        assert!(matches!(
            parse_range(Some("bytes=0-10,20-30"), 100),
            RangeSpec::Full
        ));
        assert!(matches!(
            parse_range(Some("items=0-10"), 100),
            RangeSpec::Full
        ));
        assert!(matches!(
            parse_range(Some("bytes=abc-def"), 100),
            RangeSpec::Full
        ));
    }
}

#[cfg(test)]
mod sanitize_tests {
    use super::sanitize_path;
    use std::path::PathBuf;

    /// 建一个临时根目录并放入文件，返回规范化后的路径。
    /// sanitize_path 拿 canonicalize 的结果做前缀比对，root 必须也是规范形式
    /// （start_static_server 同样先规范化；temp_dir() 可能是 `ADMINI~1` 这样的短路径）
    fn temp_root(tag: &str) -> PathBuf {
        let root =
            std::env::temp_dir().join(format!("app-m-sanitize-{}-{}", tag, std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("sub")).unwrap();
        std::fs::write(root.join("index.html"), "<html></html>").unwrap();
        std::fs::write(root.join("sub").join("a.js"), "").unwrap();
        root.canonicalize().unwrap()
    }

    #[test]
    fn relative_paths_inside_root_are_accepted() {
        let root = temp_root("ok");
        for path in ["index.html", "sub/a.js", "sub%2Fa.js", "./index.html"] {
            let got = sanitize_path(path, &root).unwrap_or_else(|| panic!("{path} 应被接受"));
            assert!(got.starts_with(&root), "{path} 逃出了根目录");
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 盘符 / UNC / 根相对 / 上跳路径必须在访问文件系统之前被拒绝：
    /// 仅靠 canonicalize 之后的前缀校验，挡不住 Windows 上会真正去访问目标的 UNC 路径
    #[test]
    fn rooted_or_escaping_paths_are_rejected() {
        let root = temp_root("bad");
        for path in [
            "%5C%5Cevil.example%5Cshare%5Cf", // \\evil.example\share\f
            "C:%5CWindows%5Cwin.ini",
            "%5CWindows", // \Windows
            "..%5C..%5Cx",
            "sub%5C..%5C..%5Cx",
            "%2Fetc%2Fpasswd",
            "index.html%00.txt",
        ] {
            assert!(sanitize_path(path, &root).is_none(), "{path} 不应被接受");
        }
        let _ = std::fs::remove_dir_all(&root);
    }
}

#[cfg(test)]
mod proxy_rule_tests {
    use super::{match_proxy_rule, rewrite_path};
    use crate::models::ProxyRule;

    fn rule(path: &str) -> ProxyRule {
        ProxyRule {
            path: path.to_string(),
            target: "http://127.0.0.1:1".to_string(),
            rewrite: false,
        }
    }

    /// "/" 是合法的 catch-all 规则：前缀长度为 0，不能被"最长前缀"逻辑排除掉
    #[test]
    fn catch_all_rule_matches_everything() {
        let rules = vec![rule("/")];
        assert!(match_proxy_rule("/", &rules).is_some());
        assert!(match_proxy_rule("/foo", &rules).is_some());
        assert!(match_proxy_rule("/foo/bar/baz", &rules).is_some());
    }

    #[test]
    fn longest_prefix_wins() {
        let rules = vec![rule("/"), rule("/api"), rule("/api/v2")];
        assert_eq!(
            match_proxy_rule("/api/v2/users", &rules).unwrap().path,
            "/api/v2"
        );
        assert_eq!(match_proxy_rule("/api/users", &rules).unwrap().path, "/api");
        assert_eq!(match_proxy_rule("/other", &rules).unwrap().path, "/");
    }

    #[test]
    fn non_matching_path_returns_none() {
        let rules = vec![rule("/api")];
        // 仅前缀相同但不在路径边界上，不应命中
        assert!(match_proxy_rule("/apix", &rules).is_none());
        assert!(match_proxy_rule("/", &rules).is_none());
    }

    /// 尾部斜杠对部分后端有语义差别，重写时必须保留
    #[test]
    fn rewrite_keeps_trailing_slash() {
        assert_eq!(rewrite_path("/api/users/123/", "/api"), "/users/123/");
        assert_eq!(rewrite_path("/api/users", "/api"), "/users");
        assert_eq!(rewrite_path("/api", "/api"), "/");
        assert_eq!(rewrite_path("/api/", "/api"), "/");
        // catch-all 规则：原样转发
        assert_eq!(rewrite_path("/foo/bar", ""), "/foo/bar");
    }
}

#[cfg(test)]
mod preflight_tests {
    use super::preflight_response;
    use axum::http::{header, HeaderMap, StatusCode};

    /// 浏览器规范里 `*` 不匹配 Authorization 这类凭据头：
    /// 预检必须把请求方声明的头逐个放行，带 token 的跨域接口才连得上
    #[test]
    fn requested_credentials_header_is_echoed_instead_of_wildcard() {
        let mut headers = HeaderMap::new();
        headers.insert(
            header::ACCESS_CONTROL_REQUEST_METHOD,
            "DELETE".parse().unwrap(),
        );
        headers.insert(
            header::ACCESS_CONTROL_REQUEST_HEADERS,
            "authorization,content-type".parse().unwrap(),
        );

        let resp = preflight_response(&headers);

        assert_eq!(resp.status(), StatusCode::NO_CONTENT);
        assert_eq!(resp.headers()[header::ACCESS_CONTROL_ALLOW_ORIGIN], "*");
        assert_eq!(
            resp.headers()[header::ACCESS_CONTROL_ALLOW_METHODS],
            "DELETE"
        );
        assert_eq!(
            resp.headers()[header::ACCESS_CONTROL_ALLOW_HEADERS],
            "authorization,content-type"
        );
    }

    /// 没声明请求头的预检退回通配符
    #[test]
    fn wildcard_is_used_when_nothing_is_requested() {
        let resp = preflight_response(&HeaderMap::new());

        assert_eq!(resp.headers()[header::ACCESS_CONTROL_ALLOW_METHODS], "*");
        assert_eq!(resp.headers()[header::ACCESS_CONTROL_ALLOW_HEADERS], "*");
    }
}

#[cfg(test)]
mod proxy_header_tests {
    use super::{proxy_request, ProxyRule};
    use axum::body::{to_bytes, Body};
    use axum::http::{header, Request, StatusCode};

    /// 起一个本地后端并返回指向它的代理规则。后端把预先压缩好的正文原样返回，
    /// 并带两条 Set-Cookie——正是逐值透传最容易出问题的两种响应头
    async fn backend_returning_raw_gzip() -> ProxyRule {
        let backend = axum::Router::new().fallback(|| async {
            // 第二条 Set-Cookie 必须用 append 加：axum 对数组形式的响应头是逐个 insert 的，
            // 写成 `[(SET_COOKIE, "a=1"), (SET_COOKIE, "b=2")]` 的话后端自己就只剩最后一条
            let mut builder = axum::http::response::Response::builder()
                .status(StatusCode::OK)
                .header(header::CONTENT_ENCODING, "gzip")
                .header(header::SET_COOKIE, "a=1");
            builder
                .headers_mut()
                .unwrap()
                .append(header::SET_COOKIE, "b=2".parse().unwrap());
            builder
                // gzip 魔数开头的一段原始字节：不是合法 UTF-8，正好用来验证逐字节透传
                .body(Body::from(&b"\x1f\x8b\x08\x00"[..]))
                .unwrap()
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, backend).await.unwrap();
        });

        ProxyRule {
            path: "/api".to_string(),
            target: format!("http://{}", addr),
            rewrite: true,
        }
    }

    /// reqwest 没有开启自动解压，拿到的是后端压缩后的原始字节：Content-Encoding 必须跟着正文
    /// 一起透传，剔掉它浏览器就会把 gzip 字节当明文解析。同名多值的 Set-Cookie 也不能被压成一条
    #[tokio::test]
    async fn proxied_response_keeps_content_encoding_and_every_set_cookie() {
        let rule = backend_returning_raw_gzip().await;
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let req = Request::builder()
            .method("GET")
            .uri("/api/data")
            .body(Body::empty())
            .unwrap();

        let resp = proxy_request(&rule, req, &client).await;

        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers().get(header::CONTENT_ENCODING).unwrap(),
            "gzip"
        );
        let cookies: Vec<_> = resp
            .headers()
            .get_all(header::SET_COOKIE)
            .iter()
            .map(|v| v.to_str().unwrap())
            .collect();
        assert_eq!(cookies, ["a=1", "b=2"]);
        assert_eq!(
            resp.headers()
                .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
                .unwrap(),
            "*"
        );
        let body = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        assert_eq!(&body[..], b"\x1f\x8b\x08\x00");
    }

    /// 带凭据头的预检经代理入口（OPTIONS + Access-Control-Request-Method）走的是预检分支，
    /// 不会打到后端，放行的请求头照抄预检里的声明
    #[tokio::test]
    async fn preflight_with_credentials_header_is_answered_without_hitting_backend() {
        let rule = backend_returning_raw_gzip().await;
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let req = Request::builder()
            .method("OPTIONS")
            .uri("/api/data")
            .header(header::ACCESS_CONTROL_REQUEST_METHOD, "POST")
            .header(
                header::ACCESS_CONTROL_REQUEST_HEADERS,
                "authorization,content-type",
            )
            .body(Body::empty())
            .unwrap();

        let resp = proxy_request(&rule, req, &client).await;

        assert_eq!(resp.status(), StatusCode::NO_CONTENT);
        assert_eq!(resp.headers()[header::ACCESS_CONTROL_ALLOW_METHODS], "POST");
        assert_eq!(
            resp.headers()[header::ACCESS_CONTROL_ALLOW_HEADERS],
            "authorization,content-type"
        );
    }
}
