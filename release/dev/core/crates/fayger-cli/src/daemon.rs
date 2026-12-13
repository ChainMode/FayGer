//! `faygerd` 本地 HTTP/JSON 守护进程与嵌入式 `FayGer Dashboard` 服务（纯安全 Rust `std::net::TcpListener`）。
//!
//! 零重型异步 Web 框架依赖：基于标准库阻塞套接字 + 线程池连接处理，默认监听 `127.0.0.1:7979`，
//! 同时暴露 [`spawn_daemon`] 后台句柄供端到端集成测试在 `127.0.0.1:0` 临时端口上完整验证全部 REST 契约。

use crate::dashboard_html::dashboard_index_html;
use crate::doctor::run_doctor;
use crate::engine::{FayGerEngine, RequestedHostAction};
use crate::error::CliError;
use crate::hardware_hub::PHYSICAL_ENVELOPE_EXCEEDED_CODE;
use crate::merit::{parse_positive_mu_to_raw, MeritAddInput, MeritConsumeInput};
use crate::mobile_html::{mobile_guardian_html, mobile_webmanifest_json};
use crate::os_control::open_browser_nonblocking;
use crate::presence::{
    get_presence_status, presence_checkin, presence_checkout, presence_connect_peer,
    presence_discover, presence_promote_peer, presence_renew, presence_seed_demo_scenario,
    set_sandbox_outage, well_known_checkin, well_known_checkout, well_known_discover,
    well_known_renew, CheckInInput, CheckoutMode, CHANNEL_FACET_DEFAULT_TTL_SEC,
    PRESENCE_WELL_KNOWN_PREFIX,
};
use crate::soul::SoulKind;
use crate::wallet::{
    derive_cofay, derive_ifay, exchange_auth_grant, init_wallet, issue_dynamic_code, show_wallet,
};
use serde::Serialize;
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

/// 默认 `fayger up` 监听地址。
pub const DEFAULT_DAEMON_ADDR: &str = "127.0.0.1:7979";

/// 后台运行的 `faygerd` 守护句柄（用于集成测试与可控嵌入式生命周期）。
#[derive(Debug)]
pub struct FaygerDaemonHandle {
    local_addr: SocketAddr,
    shutdown: Arc<AtomicBool>,
    join_handle: Option<JoinHandle<()>>,
}

impl FaygerDaemonHandle {
    /// 返回实际绑定的本地套接字地址（支持传入 `127.0.0.1:0` 后读取分配的真实端口）。
    #[must_use]
    pub const fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    /// 返回基础 HTTP URL（如 `"http://127.0.0.1:54321"`）。
    #[must_use]
    pub fn base_url(&self) -> String {
        format!("http://{}", self.local_addr)
    }

    /// 优雅停止后台 `faygerd` 监听线程并等待退出。
    pub fn shutdown(&mut self) {
        self.shutdown.store(true, Ordering::SeqCst);
        let _ = TcpStream::connect_timeout(&self.local_addr, Duration::from_millis(100));
        if let Some(handle) = self.join_handle.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for FaygerDaemonHandle {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// 在后台线程启动 `faygerd` 并立即返回 [`FaygerDaemonHandle`]。
pub fn spawn_daemon(bind_addr: &str, state_dir: &Path) -> Result<FaygerDaemonHandle, CliError> {
    spawn_daemon_with_gmchain(bind_addr, state_dir, None)
}

/// 在后台线程启动 `faygerd`，可选覆盖回环 `GMChain` JSON-RPC 端点。
pub fn spawn_daemon_with_gmchain(
    bind_addr: &str,
    state_dir: &Path,
    gmchain_endpoint: Option<&str>,
) -> Result<FaygerDaemonHandle, CliError> {
    let mut engine = FayGerEngine::open(state_dir)?;
    if let Some(ep) = gmchain_endpoint {
        let _ = engine.update_merit_config(Some(ep))?;
    }
    let listener = TcpListener::bind(bind_addr).map_err(|err| CliError::Io {
        path: bind_addr.to_owned(),
        detail: format!("failed to bind faygerd on {bind_addr}: {err}"),
    })?;
    let local_addr = listener.local_addr().map_err(|err| CliError::Io {
        path: bind_addr.to_owned(),
        detail: err.to_string(),
    })?;
    let shared_engine = Arc::new(Mutex::new(engine));
    let state_dir_arc = Arc::new(state_dir.to_path_buf());
    let shutdown = Arc::new(AtomicBool::new(false));
    let shutdown_clone = Arc::clone(&shutdown);

    let join_handle = thread::spawn(move || {
        accept_loop(&listener, &shared_engine, &state_dir_arc, &shutdown_clone);
    });

    Ok(FaygerDaemonHandle {
        local_addr,
        shutdown,
        join_handle: Some(join_handle),
    })
}

/// 在当前线程阻塞运行 `faygerd`（供 `fayger up` / `fayger serve` 使用）。
pub fn serve_blocking(
    bind_addr: &str,
    state_dir: &Path,
    banner_out: &mut dyn std::io::Write,
) -> Result<(), CliError> {
    serve_blocking_with_gmchain(bind_addr, state_dir, None, banner_out)
}

/// 在当前线程阻塞运行 `faygerd`，支持通过 `--gmchain-endpoint` 指定本机回环 `GMChain` RPC 端点。
pub fn serve_blocking_with_gmchain(
    bind_addr: &str,
    state_dir: &Path,
    gmchain_endpoint: Option<&str>,
    banner_out: &mut dyn std::io::Write,
) -> Result<(), CliError> {
    serve_blocking_full(bind_addr, state_dir, gmchain_endpoint, false, banner_out)
}

/// 在当前线程阻塞运行 `faygerd`，支持 `--gmchain-endpoint` 与 `--open` 自动唤起本地浏览器。
pub fn serve_blocking_full(
    bind_addr: &str,
    state_dir: &Path,
    gmchain_endpoint: Option<&str>,
    open_browser: bool,
    banner_out: &mut dyn std::io::Write,
) -> Result<(), CliError> {
    let mut engine = FayGerEngine::open(state_dir)?;
    if let Some(ep) = gmchain_endpoint {
        let _ = engine.update_merit_config(Some(ep))?;
    }
    let gm_cfg = engine.merit_config();
    let listener = TcpListener::bind(bind_addr).map_err(|err| CliError::Io {
        path: bind_addr.to_owned(),
        detail: format!("failed to bind faygerd on {bind_addr}: {err}"),
    })?;
    let local_addr = listener.local_addr().map_err(|err| CliError::Io {
        path: bind_addr.to_owned(),
        detail: err.to_string(),
    })?;

    let dashboard_url = format!("http://{local_addr}");
    let banner = format!(
        "FayGer Three-in-One Daemon (faygerd v{}) is UP!\n  Dashboard UI:  {dashboard_url}\n  REST API Base: {dashboard_url}/api/v1\n  GMChain RPC:   {} [{}]\n  State Dir:     {}\nPress Ctrl+C to stop.\n",
        crate::FAYGER_VERSION,
        gm_cfg.rpc_url,
        gm_cfg.sync_mode,
        state_dir.display()
    );
    banner_out
        .write_all(banner.as_bytes())
        .and_then(|()| banner_out.flush())
        .map_err(|err| CliError::Io {
            path: "<stdout>".to_owned(),
            detail: err.to_string(),
        })?;

    if open_browser {
        open_browser_nonblocking(&dashboard_url);
    }

    let shared_engine = Arc::new(Mutex::new(engine));
    let state_dir_arc = Arc::new(state_dir.to_path_buf());
    let shutdown = Arc::new(AtomicBool::new(false));
    accept_loop(&listener, &shared_engine, &state_dir_arc, &shutdown);
    Ok(())
}

fn accept_loop(
    listener: &TcpListener,
    shared_engine: &Arc<Mutex<FayGerEngine>>,
    state_dir: &Arc<PathBuf>,
    shutdown: &Arc<AtomicBool>,
) {
    for incoming in listener.incoming() {
        if shutdown.load(Ordering::SeqCst) {
            break;
        }
        let Ok(stream) = incoming else {
            continue;
        };
        if shutdown.load(Ordering::SeqCst) {
            break;
        }
        let engine_ref = Arc::clone(shared_engine);
        let dir_ref = Arc::clone(state_dir);
        thread::spawn(move || {
            handle_connection(stream, &engine_ref, &dir_ref);
        });
    }
}

struct HttpRequest {
    method: String,
    path: String,
    query: Option<String>,
    body: Vec<u8>,
}

struct HttpResponse {
    status_code: u16,
    content_type: &'static str,
    body: Vec<u8>,
}

impl HttpResponse {
    fn html(html: &str) -> Self {
        Self {
            status_code: 200,
            content_type: "text/html; charset=utf-8",
            body: html.as_bytes().to_vec(),
        }
    }

    fn json_ok<T: Serialize>(val: &T) -> Self {
        match serde_json::to_vec_pretty(val) {
            Ok(bytes) => Self {
                status_code: 200,
                content_type: "application/json; charset=utf-8",
                body: bytes,
            },
            Err(err) => Self::json_err(500, &format!("serialization error: {err}")),
        }
    }

    fn json_created<T: Serialize>(val: &T) -> Self {
        let mut resp = Self::json_ok(val);
        resp.status_code = 201;
        resp
    }

    fn json_status<T: Serialize>(status_code: u16, val: &T) -> Self {
        let mut resp = Self::json_ok(val);
        resp.status_code = status_code;
        resp
    }

    fn json_err(status_code: u16, message: &str) -> Self {
        let payload = if message.contains(PHYSICAL_ENVELOPE_EXCEEDED_CODE) {
            json!({
                "code": PHYSICAL_ENVELOPE_EXCEEDED_CODE,
                "error": message,
            })
        } else {
            json!({ "error": message })
        };
        let bytes = serde_json::to_vec(&payload)
            .unwrap_or_else(|_| b"{\"error\":\"internal error\"}".to_vec());
        Self {
            status_code,
            content_type: "application/json; charset=utf-8",
            body: bytes,
        }
    }
}

fn handle_connection(
    mut stream: TcpStream,
    shared_engine: &Arc<Mutex<FayGerEngine>>,
    state_dir: &Path,
) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));

    let Some(req) = read_http_request(&stream) else {
        return;
    };
    let resp = if req.method == "OPTIONS" {
        HttpResponse {
            status_code: 204,
            content_type: "text/plain; charset=utf-8",
            body: Vec::new(),
        }
    } else {
        route_request(&req, shared_engine, state_dir)
    };
    let _ = write_http_response(&mut stream, &resp);
}

fn read_http_request(stream: &TcpStream) -> Option<HttpRequest> {
    let mut reader = BufReader::new(stream);
    let mut request_line = String::new();
    if reader.read_line(&mut request_line).ok()? == 0 {
        return None;
    }
    let mut parts = request_line.split_whitespace();
    let method = parts.next()?.to_uppercase();
    let raw_target = parts.next()?;
    let (path, query) = match raw_target.split_once('?') {
        Some((p, q)) => (
            if p.is_empty() {
                "/".to_owned()
            } else {
                p.to_owned()
            },
            Some(q.to_owned()),
        ),
        None => (raw_target.to_owned(), None),
    };

    let mut content_length: usize = 0;
    loop {
        let mut header_line = String::new();
        let n = reader.read_line(&mut header_line).ok()?;
        if n == 0 || header_line == "\r\n" || header_line == "\n" {
            break;
        }
        if let Some((name, val)) = header_line.split_once(':') {
            if name.trim().eq_ignore_ascii_case("content-length") {
                content_length = val.trim().parse::<usize>().unwrap_or(0);
            }
        }
    }

    if content_length > 16 * 1024 * 1024 {
        return None;
    }
    let mut body = vec![0u8; content_length];
    if content_length > 0 {
        reader.read_exact(&mut body).ok()?;
    }
    Some(HttpRequest {
        method,
        path,
        query,
        body,
    })
}

fn write_http_response(stream: &mut TcpStream, resp: &HttpResponse) -> std::io::Result<()> {
    let reason = match resp.status_code {
        200 => "OK",
        201 => "Created",
        204 => "No Content",
        400 => "Bad Request",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        409 => "Conflict",
        503 => "Service Unavailable",
        _ => "Internal Server Error",
    };
    let head = format!(
        "HTTP/1.1 {} {reason}\r\nContent-Type: {}\r\nContent-Length: {}\r\nAccess-Control-Allow-Origin: *\r\nAccess-Control-Allow-Methods: GET, POST, PUT, OPTIONS\r\nAccess-Control-Allow-Headers: Content-Type\r\nConnection: close\r\n\r\n",
        resp.status_code,
        resp.content_type,
        resp.body.len()
    );
    stream.write_all(head.as_bytes())?;
    stream.write_all(&resp.body)?;
    stream.flush()
}

#[allow(clippy::too_many_lines)]
fn route_request(
    req: &HttpRequest,
    shared_engine: &Arc<Mutex<FayGerEngine>>,
    state_dir: &Path,
) -> HttpResponse {
    if req.method == "GET" && (req.path == "/" || req.path == "/index.html") {
        return HttpResponse::html(dashboard_index_html());
    }
    if req.method == "GET" && (req.path == "/mobile" || req.path == "/mobile/") {
        return HttpResponse::html(mobile_guardian_html());
    }
    if req.method == "GET" && req.path == "/manifest.webmanifest" {
        return HttpResponse {
            status_code: 200,
            content_type: "application/manifest+json; charset=utf-8",
            body: mobile_webmanifest_json().as_bytes().to_vec(),
        };
    }

    // 标准开放免注册在场协议端点（/.well-known/ifay-presence/*），不持有 engine 全局锁以支持本机回环联调
    if req.path.starts_with(PRESENCE_WELL_KNOWN_PREFIX) {
        return route_well_known_presence(req, state_dir);
    }

    // 守护进程在场与渠道账本管理 API（/api/v1/presence/*）
    if req.path == "/api/v1/presence" || req.path.starts_with("/api/v1/presence/") {
        return route_api_presence(req, shared_engine, state_dir);
    }

    let Ok(mut engine) = shared_engine.lock() else {
        return HttpResponse::json_err(500, "engine mutex poisoned");
    };

    match (req.method.as_str(), req.path.as_str()) {
        ("GET", "/api/v1/health") => {
            let (entries, verified) = engine.audit_log();
            let head = entries
                .last()
                .map_or("", |e| e.entry_hash.as_str())
                .to_owned();
            HttpResponse::json_ok(&json!({
                "status": "ok",
                "fayger_version": crate::FAYGER_VERSION,
                "audit_chain_verified": verified,
                "chain_head_hash": head,
            }))
        }
        ("GET", "/api/v1/doctor") => HttpResponse::json_ok(&run_doctor(engine.state_dir(), true)),
        ("GET", "/api/v1/state") => map_cli_res(engine.snapshot(true), false),
        ("GET", "/api/v1/host/profile") => HttpResponse::json_ok(&engine.device_profile(true)),
        ("GET", "/api/v1/host/pool") => HttpResponse::json_ok(engine.host_pool()),
        ("PUT" | "POST", "/api/v1/host/pool") => {
            let body = parse_json_body(&req.body);
            let caps = body
                .get("granted_capabilities")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_owned)
                        .collect::<BTreeSet<String>>()
                });
            let ego_ep = body
                .get("ego_endpoint")
                .and_then(Value::as_str)
                .map(str::to_owned);
            let ext_llm = body
                .get("external_llm_endpoint")
                .map(|v| v.as_str().map(str::to_owned));
            let net_online = body.get("network_online").and_then(Value::as_bool);
            map_cli_res(
                engine.update_host_pool(caps, ego_ep, ext_llm, net_online),
                false,
            )
        }
        ("GET", "/api/v1/wallet") => map_cli_res(show_wallet(engine.state_dir()), false),
        ("POST", "/api/v1/wallet/init") => {
            let body = parse_json_body(&req.body);
            let label = body
                .get("label")
                .and_then(Value::as_str)
                .unwrap_or("Primary Human Vault");
            let seed = body.get("seed_phrase").and_then(Value::as_str);
            let force = body.get("force").and_then(Value::as_bool).unwrap_or(false);
            map_cli_res(init_wallet(engine.state_dir(), label, seed, force), true)
        }
        ("POST", "/api/v1/wallet/derive-ifay") => {
            let body = parse_json_body(&req.body);
            let name = body.get("name").and_then(Value::as_str).unwrap_or("");
            map_cli_res(derive_ifay(engine.state_dir(), name), true)
        }
        ("POST", "/api/v1/wallet/derive-cofay") => {
            let body = parse_json_body(&req.body);
            let name = body.get("name").and_then(Value::as_str).unwrap_or("");
            let role = body.get("role_title").and_then(Value::as_str).unwrap_or("");
            let scope = body.get("scope").and_then(Value::as_str).unwrap_or("");
            map_cli_res(derive_cofay(engine.state_dir(), name, role, scope), true)
        }
        ("POST", "/api/v1/wallet/dynamic-code") => {
            let body = parse_json_body(&req.body);
            let purpose = body
                .get("purpose")
                .and_then(Value::as_str)
                .unwrap_or("verify_with_fayid");
            let ttl = body.get("ttl_secs").and_then(Value::as_u64).unwrap_or(300);
            map_cli_res(issue_dynamic_code(engine.state_dir(), purpose, ttl), true)
        }
        ("POST", "/api/v1/wallet/exchange-grant") => {
            let body = parse_json_body(&req.body);
            let provider = body.get("provider").and_then(Value::as_str).unwrap_or("");
            let secret = body.get("secret").and_then(Value::as_str).unwrap_or("");
            let bound_fay_id = body.get("bound_fay_id").and_then(Value::as_str);
            let scopes = extract_string_vec(&body, "scopes");
            let ttl = body.get("ttl_secs").and_then(Value::as_u64).unwrap_or(3600);
            map_cli_res(
                exchange_auth_grant(
                    engine.state_dir(),
                    provider,
                    secret,
                    bound_fay_id,
                    scopes,
                    ttl,
                ),
                true,
            )
        }
        ("GET", "/api/v1/fays") => map_cli_res(engine.list_fays(), false),
        ("POST", "/api/v1/fays/create") => {
            let body = parse_json_body(&req.body);
            let kind_str = body.get("kind").and_then(Value::as_str).unwrap_or("ifay");
            let Ok(kind) = SoulKind::parse(kind_str) else {
                return HttpResponse::json_err(400, "invalid kind (expected 'ifay' or 'cofay')");
            };
            let name = body.get("name").and_then(Value::as_str).unwrap_or("");
            let caps = body
                .get("requested_capabilities")
                .map(|_| extract_string_vec(&body, "requested_capabilities"));
            map_cli_res(
                engine.create_and_load_soul(kind, name, caps.as_deref()),
                true,
            )
        }
        ("POST", "/api/v1/fays/load") => {
            let body = parse_json_body(&req.body);
            let path = body.get("path").and_then(Value::as_str).unwrap_or("");
            if path.trim().is_empty() {
                return HttpResponse::json_err(400, "missing 'path' to .buf package");
            }
            map_cli_res(engine.load_buf_from_path(path.trim()), true)
        }
        ("GET", "/api/v1/cap/approvals") => HttpResponse::json_ok(&engine.list_cap_approvals()),
        ("GET", "/api/v1/tp/sessions") => HttpResponse::json_ok(&engine.list_tp_sessions()),
        ("POST", "/api/v1/tp/sessions") => {
            let body = parse_json_body(&req.body);
            let initiator = body
                .get("initiator_fay_id")
                .and_then(Value::as_str)
                .unwrap_or("");
            let peer = body
                .get("peer_fay_id")
                .and_then(Value::as_str)
                .unwrap_or("");
            let topic = body.get("topic").and_then(Value::as_str).unwrap_or("");
            let perms = extract_string_vec(&body, "permissions");
            map_cli_res(
                engine.create_tp_session(initiator, peer, topic, perms),
                true,
            )
        }
        ("GET", "/api/v1/os/permissions") => HttpResponse::json_ok(&engine.get_os_permissions()),
        ("POST", "/api/v1/os/permissions/request") => {
            let body = parse_json_body(&req.body);
            let cap = body.get("capability").and_then(Value::as_str).unwrap_or("");
            let open_settings = body
                .get("open_settings")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let grant_to_host_pool = body
                .get("grant_to_host_pool")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            map_cli_res(
                engine.request_os_permission(cap, open_settings, grant_to_host_pool),
                false,
            )
        }
        ("GET", "/api/v1/hardware/devices") => {
            HttpResponse::json_ok(&engine.list_hardware_devices())
        }
        ("POST", "/api/v1/hardware/reset") => {
            map_cli_res(engine.reset_reference_hardware_devices(), false)
        }
        ("POST", "/api/v1/hardware/connect") => {
            let body = parse_json_body(&req.body);
            let ep = body.get("endpoint").and_then(Value::as_str).unwrap_or("");
            map_cli_res(engine.connect_external_hardware(ep), false)
        }
        ("POST", "/api/v1/hardware/g0_all" | "/api/v1/hardware/g0_halt") => {
            let body = parse_json_body(&req.body);
            let freeze_all_fays = body
                .get("freeze_all_fays")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let reason = body.get("reason").and_then(Value::as_str);
            map_cli_res(
                engine.trigger_hardware_g0_all(freeze_all_fays, reason),
                false,
            )
        }
        ("GET", "/api/v1/merit/config") => HttpResponse::json_ok(&engine.merit_config()),
        ("POST" | "PUT", "/api/v1/merit/config") => {
            let body = parse_json_body(&req.body);
            let ep = body.get("gmchain_endpoint").and_then(Value::as_str);
            map_cli_res(engine.update_merit_config(ep), false)
        }
        ("GET", "/api/v1/audit") => {
            let (entries, verified) = engine.audit_log();
            HttpResponse::json_ok(&json!({
                "verified": verified,
                "count": entries.len(),
                "entries": entries,
            }))
        }
        _ => route_parameterized(req, &mut engine),
    }
}

#[allow(clippy::too_many_lines)]
fn route_parameterized(req: &HttpRequest, engine: &mut FayGerEngine) -> HttpResponse {
    let segs: Vec<&str> = req
        .path
        .trim_matches('/')
        .split('/')
        .filter(|s| !s.is_empty())
        .collect();

    match (req.method.as_str(), segs.as_slice()) {
        ("GET", ["api", "v1", "fays", fay_id]) => {
            let id = percent_decode(fay_id);
            map_cli_res(engine.get_fay_view(&id), false)
        }
        ("GET", ["api", "v1", "fays", fay_id, "messages"]) => {
            let id = percent_decode(fay_id);
            match engine.get_fay_view(&id) {
                Ok(v) => HttpResponse::json_ok(&v.chat_history),
                Err(e) => cli_err_to_http(&e),
            }
        }
        ("PUT" | "POST", ["api", "v1", "fays", fay_id, "policy"]) => {
            let id = percent_decode(fay_id);
            let body = parse_json_body(&req.body);
            let caps_list = if body.get("policy_capabilities").is_some() {
                extract_string_vec(&body, "policy_capabilities")
            } else {
                extract_string_vec(&body, "allowed_capabilities")
            };
            let set: BTreeSet<String> = caps_list.into_iter().collect();
            map_cli_res(engine.update_fay_policy(&id, &set), false)
        }
        ("POST", ["api", "v1", "fays", fay_id, "faying"]) => {
            let id = percent_decode(fay_id);
            let body = parse_json_body(&req.body);
            let grade = body.get("grade").and_then(Value::as_str);
            let ttl = body.get("ttl_secs").and_then(Value::as_u64);
            let hb = body.get("heartbeat_timeout_secs").and_then(Value::as_u64);
            map_cli_res(engine.activate_faying(&id, grade, ttl, hb), false)
        }
        ("POST", ["api", "v1", "fays", fay_id, "heartbeat"]) => {
            let id = percent_decode(fay_id);
            map_cli_res(engine.record_heartbeat(&id), false)
        }
        (
            "POST",
            ["api", "v1", "fays", fay_id, "emergency-brake"]
            | ["api", "v1", "fays", fay_id, "faying", "g0"],
        ) => {
            let id = percent_decode(fay_id);
            let body = parse_json_body(&req.body);
            let reason = body.get("reason").and_then(Value::as_str);
            map_cli_res(engine.trigger_emergency_brake(&id, reason), false)
        }
        ("POST", ["api", "v1", "hardware", "devices", device_id, "embody"]) => {
            let dev_id = percent_decode(device_id);
            let body = parse_json_body(&req.body);
            let fay_id = body.get("fay_id").and_then(Value::as_str);
            map_cli_res(engine.embody_hardware_device(&dev_id, fay_id), false)
        }
        ("POST", ["api", "v1", "hardware", "devices", device_id, "actuate"]) => {
            let dev_id = percent_decode(device_id);
            let body = parse_json_body(&req.body);
            let action = body.get("action").and_then(Value::as_str).unwrap_or("");
            let params = body.get("params").cloned().unwrap_or_else(|| json!({}));
            map_cli_res(
                engine.actuate_hardware_device(&dev_id, action, &params),
                false,
            )
        }
        ("POST", ["api", "v1", "fays", fay_id, "chat"]) => {
            let id = percent_decode(fay_id);
            let body = parse_json_body(&req.body);
            let message = body.get("message").and_then(Value::as_str).unwrap_or("");
            let explicit_action: Option<RequestedHostAction> = body
                .get("host_action")
                .and_then(|v| serde_json::from_value(v.clone()).ok());
            map_cli_res(engine.chat_or_act(&id, message, explicit_action), false)
        }
        ("GET", ["api", "v1", "fays", instance_id, "brain"]) => {
            let id = percent_decode(instance_id);
            map_cli_res(engine.get_fay_brain(&id), false)
        }
        ("POST" | "PUT", ["api", "v1", "fays", instance_id, "brain"]) => {
            let id = percent_decode(instance_id);
            let body = parse_json_body(&req.body);
            map_cli_res(engine.update_fay_brain(&id, &body), false)
        }
        ("POST", ["api", "v1", "fays", instance_id, "brain", "test"]) => {
            let id = percent_decode(instance_id);
            map_cli_res(engine.test_fay_brain(&id), false)
        }
        ("GET", ["api", "v1", "fays", instance_id, "merit"]) => {
            let id = percent_decode(instance_id);
            map_cli_res(engine.get_fay_merit(&id), false)
        }
        ("POST", ["api", "v1", "fays", instance_id, "merit", "add"]) => {
            let id = percent_decode(instance_id);
            let body = parse_json_body(&req.body);
            let title = body
                .get("title")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            let domain_chain_id = body
                .get("domain_chain_id")
                .and_then(Value::as_str)
                .unwrap_or("gmc-open-science")
                .to_owned();
            let Some(amount_mu) = body.get("amount_mu").and_then(Value::as_i64).or_else(|| {
                body.get("amount_mu")
                    .and_then(Value::as_str)
                    .and_then(|s| s.trim().parse::<i64>().ok())
            }) else {
                return HttpResponse::json_err(400, "missing or invalid 'amount_mu' integer");
            };
            let horizon_days = body
                .get("horizon_days")
                .and_then(Value::as_u64)
                .unwrap_or(90);
            let summary = body
                .get("summary")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            let input = MeritAddInput {
                title,
                domain_chain_id,
                amount_mu,
                horizon_days,
                summary,
            };
            map_cli_res(engine.add_fay_merit(&id, &input), false)
        }
        ("POST", ["api", "v1", "fays", instance_id, "merit", "consume"]) => {
            let id = percent_decode(instance_id);
            let body = parse_json_body(&req.body);
            let priority_kind = body
                .get("priority_kind")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            let Some(amount_val) = body.get("amount_mu") else {
                return HttpResponse::json_err(400, "missing 'amount_mu'");
            };
            let (amount_raw, amount_mu_wire) = match parse_positive_mu_to_raw(amount_val) {
                Ok(pair) => pair,
                Err(err) => return cli_err_to_http(&err),
            };
            let reason = body
                .get("reason")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            let proposal_id = body
                .get("proposal_id")
                .and_then(Value::as_str)
                .map(str::to_owned);
            let input = MeritConsumeInput {
                priority_kind,
                amount_raw,
                amount_mu_wire,
                reason,
                proposal_id,
            };
            map_cli_res(engine.consume_fay_merit(&id, &input), false)
        }
        ("POST", ["api", "v1", "fays", instance_id, "merit", "credential"]) => {
            let id = percent_decode(instance_id);
            let body = parse_json_body(&req.body);
            let privacy_tier = match body.get("privacy_tier") {
                Some(v) => v.as_str().unwrap_or(""),
                None => "L1_PUBLIC",
            };
            map_cli_res(
                engine.present_fay_merit_credential(&id, privacy_tier),
                false,
            )
        }
        (
            "POST",
            ["api", "v1", "cap", "approvals", approval_id, "decide"]
            | ["api", "v1", "approvals", approval_id, "decide"],
        ) => {
            let id = percent_decode(approval_id);
            let body = parse_json_body(&req.body);
            let approve = body
                .get("approve")
                .and_then(Value::as_bool)
                .unwrap_or_else(|| {
                    body.get("decision")
                        .and_then(Value::as_str)
                        .is_some_and(|d| {
                            d.eq_ignore_ascii_case("approve") || d.eq_ignore_ascii_case("allow")
                        })
                });
            map_cli_res(engine.decide_cap_approval(&id, approve), false)
        }
        ("POST", ["api", "v1", "tp", "sessions", session_id, "share"]) => {
            let sid = percent_decode(session_id);
            let body = parse_json_body(&req.body);
            let author = body
                .get("author_fay_id")
                .and_then(Value::as_str)
                .unwrap_or("");
            let category = body
                .get("category")
                .and_then(Value::as_str)
                .unwrap_or("memory_fact");
            let key = body.get("key").and_then(Value::as_str).unwrap_or("");
            let structured_value = body
                .get("structured_value")
                .cloned()
                .unwrap_or_else(|| json!({}));
            map_cli_res(
                engine.share_tp_entry(&sid, author, category, key, structured_value),
                true,
            )
        }
        ("POST", ["api", "v1", "tp", "sessions", session_id, "close"]) => {
            let sid = percent_decode(session_id);
            map_cli_res(engine.close_tp_session(&sid), false)
        }
        _ => HttpResponse::json_err(
            404,
            &format!("unknown endpoint: {} {}", req.method, req.path),
        ),
    }
}

fn parse_json_body(raw: &[u8]) -> Value {
    if raw.is_empty() {
        return json!({});
    }
    serde_json::from_slice(raw).unwrap_or_else(|_| json!({}))
}

fn extract_string_vec(body: &Value, key: &str) -> Vec<String> {
    body.get(key)
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

fn map_cli_res<T: Serialize>(res: Result<T, CliError>, created: bool) -> HttpResponse {
    match res {
        Ok(val) => {
            if created {
                HttpResponse::json_created(&val)
            } else {
                HttpResponse::json_ok(&val)
            }
        }
        Err(err) => cli_err_to_http(&err),
    }
}

fn cli_err_to_http(err: &CliError) -> HttpResponse {
    match err {
        CliError::Usage(msg) => HttpResponse::json_err(400, msg),
        CliError::Failure(fe) => {
            let status = if fe.code == fayger_error::ErrorCode::AdpCapabilityDenied {
                403
            } else {
                400
            };
            HttpResponse::json_err(status, &fe.to_string())
        }
        CliError::Io { path, detail } => {
            HttpResponse::json_err(400, &format!("io error on {path}: {detail}"))
        }
    }
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (hex_nibble(bytes[i + 1]), hex_nibble(bytes[i + 2])) {
                out.push((hi << 4) | lo);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

const fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn route_well_known_presence(req: &HttpRequest, state_dir: &Path) -> HttpResponse {
    let discover_path = format!("{PRESENCE_WELL_KNOWN_PREFIX}/discover");
    let checkin_path = format!("{PRESENCE_WELL_KNOWN_PREFIX}/checkin");
    let renew_path = format!("{PRESENCE_WELL_KNOWN_PREFIX}/renew");
    let checkout_path = format!("{PRESENCE_WELL_KNOWN_PREFIX}/checkout");

    if req.path == discover_path {
        if req.method != "GET" {
            return HttpResponse::json_status(
                405,
                &json!({ "ok": false, "error": "METHOD_NOT_ALLOWED" }),
            );
        }
        let q = query_param(req.query.as_deref(), "q")
            .or_else(|| query_param(req.query.as_deref(), "query"))
            .unwrap_or_default();
        let tags = query_param(req.query.as_deref(), "tags")
            .map(|raw| split_csv_vec(&raw))
            .unwrap_or_default();
        let platform = query_param(req.query.as_deref(), "platform");
        return match well_known_discover(state_dir, &q, &tags, platform.as_deref()) {
            Ok((code, val)) => HttpResponse::json_status(code, &val),
            Err(err) => cli_err_to_http(&err),
        };
    }

    if req.path != checkin_path && req.path != renew_path && req.path != checkout_path {
        return HttpResponse::json_status(404, &json!({ "ok": false, "error": "NOT_FOUND" }));
    }
    if req.method != "POST" {
        return HttpResponse::json_status(
            405,
            &json!({ "ok": false, "error": "METHOD_NOT_ALLOWED" }),
        );
    }
    let Ok(envelope) = serde_json::from_slice::<Value>(&req.body) else {
        return HttpResponse::json_status(400, &json!({ "ok": false, "error": "LEASE_INVALID" }));
    };

    let outcome = if req.path == checkin_path {
        well_known_checkin(state_dir, &envelope)
    } else if req.path == renew_path {
        well_known_renew(state_dir, &envelope)
    } else {
        well_known_checkout(state_dir, &envelope)
    };

    match outcome {
        Ok((code, val)) => HttpResponse::json_status(code, &val),
        Err(err) => cli_err_to_http(&err),
    }
}

#[allow(clippy::too_many_lines)]
fn route_api_presence(
    req: &HttpRequest,
    shared_engine: &Arc<Mutex<FayGerEngine>>,
    state_dir: &Path,
) -> HttpResponse {
    let preferred_fay = shared_engine
        .lock()
        .ok()
        .and_then(|e| e.preferred_mounted_fay_id());

    match (req.method.as_str(), req.path.as_str()) {
        ("GET", "/api/v1/presence" | "/api/v1/presence/status") => map_cli_res(
            get_presence_status(state_dir, preferred_fay.as_deref()),
            false,
        ),
        ("POST", "/api/v1/presence/checkin") => {
            let body = parse_json_body(&req.body);
            let platform_id = body
                .get("platform_id")
                .or_else(|| body.get("platformId"))
                .or_else(|| body.get("platform"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            let owner_fay_id = body
                .get("owner_fay_id")
                .or_else(|| body.get("fay_id"))
                .or_else(|| body.get("ownerFayId"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .or(preferred_fay);
            let target_url = body
                .get("target_url")
                .or_else(|| body.get("url"))
                .or_else(|| body.get("targetUrl"))
                .and_then(Value::as_str)
                .map(str::to_owned);
            let role = body
                .get("role")
                .and_then(Value::as_str)
                .map(str::to_owned)
                .or_else(|| {
                    body.get("profile_card")
                        .or_else(|| body.get("profileCard"))
                        .and_then(|c| c.get("role"))
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                });
            let tags = extract_tags_flexible(&body);
            let summary = body
                .get("summary")
                .and_then(Value::as_str)
                .map(str::to_owned)
                .or_else(|| {
                    body.get("profile_card")
                        .or_else(|| body.get("profileCard"))
                        .and_then(|c| c.get("summary"))
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                });
            let ttl_sec = body
                .get("ttl_sec")
                .or_else(|| body.get("ttl_secs"))
                .or_else(|| body.get("ttlSec"))
                .and_then(Value::as_u64)
                .unwrap_or(CHANNEL_FACET_DEFAULT_TTL_SEC);

            let res = presence_checkin(
                state_dir,
                &CheckInInput {
                    owner_fay_id,
                    platform_id,
                    target_url,
                    role,
                    tags,
                    summary,
                    ttl_sec,
                },
            );
            if let Ok(ref r) = res {
                if let Ok(mut eng) = shared_engine.lock() {
                    let _ = eng.record_presence_audit(
                        "presence_checkin",
                        json!({
                            "platform_id": r.platform_id,
                            "channel_id": r.channel_id,
                            "target_url": r.target_url,
                            "expires_at_sec": r.expires_at_sec,
                        }),
                    );
                }
            }
            map_cli_res(res, false)
        }
        ("POST", "/api/v1/presence/renew") => {
            let body = parse_json_body(&req.body);
            let platform_id = body
                .get("platform_id")
                .or_else(|| body.get("platformId"))
                .or_else(|| body.get("platform"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let owner_fay_id = body
                .get("owner_fay_id")
                .or_else(|| body.get("fay_id"))
                .and_then(Value::as_str);
            let ttl_sec = body
                .get("ttl_sec")
                .or_else(|| body.get("ttl_secs"))
                .or_else(|| body.get("ttlSec"))
                .and_then(Value::as_u64)
                .unwrap_or(CHANNEL_FACET_DEFAULT_TTL_SEC);
            let res = presence_renew(state_dir, owner_fay_id, platform_id, ttl_sec);
            if let Ok(ref r) = res {
                if let Ok(mut eng) = shared_engine.lock() {
                    let _ = eng.record_presence_audit(
                        "presence_renew",
                        json!({
                            "platform_id": r.platform_id,
                            "channel_id": r.channel_id,
                            "expires_at_sec": r.expires_at_sec,
                        }),
                    );
                }
            }
            map_cli_res(res, false)
        }
        ("POST", "/api/v1/presence/checkout") => {
            let body = parse_json_body(&req.body);
            let platform_id = body
                .get("platform_id")
                .or_else(|| body.get("platformId"))
                .or_else(|| body.get("platform"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let mode_raw = body.get("mode").and_then(Value::as_str).unwrap_or("HIDE");
            let mode = match CheckoutMode::parse(mode_raw) {
                Ok(m) => m,
                Err(err) => return cli_err_to_http(&err),
            };
            let owner_fay_id = body
                .get("owner_fay_id")
                .or_else(|| body.get("fay_id"))
                .and_then(Value::as_str);
            let reason = body.get("reason").and_then(Value::as_str);
            let res = presence_checkout(state_dir, owner_fay_id, platform_id, mode, reason);
            if let Ok(ref r) = res {
                if let Ok(mut eng) = shared_engine.lock() {
                    let _ = eng.record_presence_audit(
                        "presence_checkout",
                        json!({
                            "platform_id": r.platform_id,
                            "channel_id": r.channel_id,
                            "mode": r.mode.as_str(),
                            "remote_checkout_ack": r.remote_checkout_ack,
                            "local_key_destroyed": r.local_key_destroyed,
                        }),
                    );
                }
            }
            map_cli_res(res, false)
        }
        ("POST", "/api/v1/presence/connect-peer") => {
            let body = parse_json_body(&req.body);
            let peer_id = body
                .get("peer_id")
                .or_else(|| body.get("peer"))
                .or_else(|| body.get("peerId"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let platform_id = body
                .get("platform_id")
                .or_else(|| body.get("platformId"))
                .or_else(|| body.get("platform"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let owner_fay_id = body
                .get("owner_fay_id")
                .or_else(|| body.get("fay_id"))
                .and_then(Value::as_str);
            let res = presence_connect_peer(state_dir, owner_fay_id, peer_id, platform_id);
            if let Ok(ref r) = res {
                if let Ok(mut eng) = shared_engine.lock() {
                    let _ = eng.record_presence_audit(
                        "presence_connect_peer",
                        json!({
                            "peer_id": r.peer_id,
                            "platform_id": platform_id,
                            "active_platforms": r.active_platforms,
                        }),
                    );
                }
            }
            map_cli_res(res, false)
        }
        ("POST", "/api/v1/presence/promote") => {
            let body = parse_json_body(&req.body);
            let peer_id = body
                .get("peer_id")
                .or_else(|| body.get("peer"))
                .or_else(|| body.get("peerId"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let from_platform = body
                .get("from_platform_id")
                .or_else(|| body.get("from_platform"))
                .or_else(|| body.get("fromPlatformId"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let owner_fay_id = body
                .get("owner_fay_id")
                .or_else(|| body.get("fay_id"))
                .and_then(Value::as_str);
            let res = presence_promote_peer(state_dir, owner_fay_id, peer_id, from_platform);
            if let Ok(ref r) = res {
                if let Ok(mut eng) = shared_engine.lock() {
                    let _ = eng.record_presence_audit(
                        "presence_promote_peer",
                        json!({
                            "peer_id": r.peer_id,
                            "from_platform_id": r.from_platform_id,
                            "target_platform_id": r.target_platform_id,
                            "direct_channel_id": r.direct_channel_id,
                        }),
                    );
                }
            }
            map_cli_res(res, false)
        }
        ("POST", "/api/v1/presence/demo-seed") => {
            let body = parse_json_body(&req.body);
            let owner_fay_id = body
                .get("owner_fay_id")
                .or_else(|| body.get("fay_id"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .or(preferred_fay);
            let res = presence_seed_demo_scenario(state_dir, owner_fay_id.as_deref());
            if res.is_ok() {
                if let Ok(mut eng) = shared_engine.lock() {
                    let _ = eng.record_presence_audit(
                        "presence_demo_seeded",
                        json!({ "peers": ["peer_alice_recruiter", "peer_bob_rustacean", "peer_carol_cofounder"] }),
                    );
                }
            }
            map_cli_res(res, false)
        }
        ("GET", "/api/v1/presence/discover") => {
            let q = query_param(req.query.as_deref(), "q")
                .or_else(|| query_param(req.query.as_deref(), "query"))
                .unwrap_or_default();
            let tags = query_param(req.query.as_deref(), "tags")
                .map(|raw| split_csv_vec(&raw))
                .unwrap_or_default();
            let url = query_param(req.query.as_deref(), "url");
            let platform = query_param(req.query.as_deref(), "platform");
            match presence_discover(state_dir, url.as_deref(), &q, &tags, platform.as_deref()) {
                Ok(listings) => HttpResponse::json_ok(&json!({ "ok": true, "listings": listings })),
                Err(err) => cli_err_to_http(&err),
            }
        }
        ("POST", "/api/v1/presence/discover") => {
            let body = parse_json_body(&req.body);
            let q = body
                .get("query")
                .or_else(|| body.get("q"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let tags = extract_tags_flexible(&body);
            let url = body
                .get("target_url")
                .or_else(|| body.get("url"))
                .and_then(Value::as_str);
            let platform = body.get("platform").and_then(Value::as_str);
            match presence_discover(state_dir, url, q, &tags, platform) {
                Ok(listings) => HttpResponse::json_ok(&json!({ "ok": true, "listings": listings })),
                Err(err) => cli_err_to_http(&err),
            }
        }
        ("POST" | "PUT", "/api/v1/presence/sandbox/outage") => {
            let body = parse_json_body(&req.body);
            let simulate_503 = body
                .get("simulate_503")
                .or_else(|| body.get("simulate503"))
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let res = set_sandbox_outage(state_dir, simulate_503);
            if res.is_ok() {
                if let Ok(mut eng) = shared_engine.lock() {
                    let _ = eng.record_presence_audit(
                        "presence_sandbox_outage_toggled",
                        json!({ "simulate_503": simulate_503 }),
                    );
                }
            }
            map_cli_res(res, false)
        }
        _ => HttpResponse::json_err(
            404,
            &format!("unknown presence endpoint: {} {}", req.method, req.path),
        ),
    }
}

fn query_param(raw_query: Option<&str>, key: &str) -> Option<String> {
    let qs = raw_query?;
    for pair in qs.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        if percent_decode(&k.replace('+', " ")) == key {
            return Some(percent_decode(&v.replace('+', " ")));
        }
    }
    None
}

fn split_csv_vec(raw: &str) -> Vec<String> {
    raw.split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .collect()
}

fn extract_tags_flexible(body: &Value) -> Vec<String> {
    if let Some(s) = body.get("tags").and_then(Value::as_str) {
        return split_csv_vec(s);
    }
    let direct = extract_string_vec(body, "tags");
    if !direct.is_empty() {
        return direct;
    }
    if let Some(card) = body.get("profile_card").or_else(|| body.get("profileCard")) {
        if let Some(s) = card.get("tags").and_then(Value::as_str) {
            return split_csv_vec(s);
        }
        return extract_string_vec(card, "tags");
    }
    Vec::new()
}
