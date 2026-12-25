use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Path as AxumPath, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::IntoResponse;
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use shared_protocol::crypto::{random_bytes, sha256_hex};
use shared_protocol::types::{ItemType, SettingPayload};
use subtle::ConstantTimeEq;
use tokio::sync::{oneshot, watch};
use uuid::Uuid;

use crate::storage::LocalStore;
use crate::tab_manager::SpaceKind;

pub const DEFAULT_AGENT_PORT: u16 = 47832;
const AGENT_SETTINGS_KEY: &str = "harbor:agent-settings";
const MAX_PENDING_REQUESTS: usize = 32;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentScope {
    #[serde(rename = "tabs:read")]
    TabsRead,
    #[serde(rename = "tabs:write")]
    TabsWrite,
    #[serde(rename = "page:read")]
    PageRead,
    #[serde(rename = "page:interact")]
    PageInteract,
    #[serde(rename = "page:eval")]
    PageEval,
}

impl AgentScope {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::TabsRead => "tabs:read",
            Self::TabsWrite => "tabs:write",
            Self::PageRead => "page:read",
            Self::PageInteract => "page:interact",
            Self::PageEval => "page:eval",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentRequestStatus {
    Pending,
    Approved,
    Denied,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApprovedAgentSession {
    pub id: Uuid,
    pub name: String,
    pub token_hash: String,
    pub scopes: Vec<AgentScope>,
    pub workspace: SpaceKind,
    pub created_at: i64,
    #[serde(default)]
    pub last_used_at: Option<i64>,
}

#[derive(Debug, Clone, Serialize)]
pub struct PublicAgentSession {
    pub id: Uuid,
    pub name: String,
    pub scopes: Vec<AgentScope>,
    pub workspace: SpaceKind,
    pub created_at: i64,
    pub last_used_at: Option<i64>,
}

#[derive(Debug, Clone, Serialize)]
pub struct PendingAgentRequest {
    pub id: Uuid,
    pub name: String,
    pub requested_scopes: Vec<AgentScope>,
    pub workspace: SpaceKind,
    pub status: AgentRequestStatus,
    pub created_at: i64,
    #[serde(skip_serializing)]
    pub issued_token: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentSettings {
    pub enabled: bool,
    pub port: u16,
    #[serde(default)]
    pub sessions: Vec<ApprovedAgentSession>,
}

impl Default for AgentSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            port: DEFAULT_AGENT_PORT,
            sessions: Vec::new(),
        }
    }
}

#[derive(Debug, Clone)]
pub enum AgentCommand {
    ListTabs {
        workspace: SpaceKind,
    },
    OpenTab {
        workspace: SpaceKind,
        url: String,
    },
    NavigateTab {
        workspace: SpaceKind,
        tab_id: u64,
        url: String,
    },
    SelectTab {
        workspace: SpaceKind,
        tab_id: u64,
    },
    CloseTab {
        workspace: SpaceKind,
        tab_id: u64,
    },
    EvalInTab {
        workspace: SpaceKind,
        tab_id: u64,
        script: String,
    },
}

pub type AgentDispatcher =
    Arc<dyn Fn(AgentCommand, oneshot::Sender<Result<Value, String>>) + Send + Sync>;
pub type StateListener = Arc<dyn Fn() + Send + Sync>;

#[derive(Clone)]
pub struct AgentService {
    store: Arc<Mutex<LocalStore>>,
    settings: Arc<Mutex<AgentSettings>>,
    pending: Arc<Mutex<Vec<PendingAgentRequest>>>,
    dispatcher: Arc<Mutex<Option<AgentDispatcher>>>,
    on_state_changed: Arc<Mutex<Option<StateListener>>>,
    shutdown_tx: Arc<Mutex<Option<watch::Sender<bool>>>>,
    runtime: tokio::runtime::Handle,
}

fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn setting_id() -> Uuid {
    let digest = sha256_hex(AGENT_SETTINGS_KEY.as_bytes());
    let mut bytes = [0u8; 16];
    for (i, slot) in bytes.iter_mut().enumerate() {
        *slot = u8::from_str_radix(&digest[i * 2..i * 2 + 2], 16).unwrap_or(0);
    }
    Uuid::from_bytes(bytes)
}

pub fn load_agent_settings(store: &LocalStore) -> AgentSettings {
    let id = setting_id();
    let Ok(records) = store.list_by_type(ItemType::Setting) else {
        return AgentSettings::default();
    };
    let Some(record) = records.into_iter().find(|r| r.id == id) else {
        return AgentSettings::default();
    };
    let Ok(payload) = serde_json::from_str::<SettingPayload>(&record.payload_json) else {
        return AgentSettings::default();
    };
    serde_json::from_str::<AgentSettings>(&payload.value).unwrap_or_default()
}

fn save_agent_settings(store: &LocalStore, settings: &AgentSettings) -> Result<(), String> {
    let payload = SettingPayload {
        key: AGENT_SETTINGS_KEY.to_string(),
        value: serde_json::to_string(settings).map_err(|e| e.to_string())?,
    };
    let id = setting_id();
    let updated_at = store
        .list_by_type(ItemType::Setting)
        .map_err(|e| e.to_string())?
        .into_iter()
        .find(|r| r.id == id)
        .map_or_else(now_unix, |r| now_unix().max(r.updated_at.saturating_add(1)));
    store
        .upsert_lww(
            id,
            ItemType::Setting,
            &serde_json::to_string(&payload).map_err(|e| e.to_string())?,
            false,
            false,
            updated_at,
        )
        .map(|_| ())
        .map_err(|e| e.to_string())
}

pub fn validate_agent_url(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    let parsed = reqwest::Url::parse(trimmed)
        .map_err(|_| "Enter a valid http:// or https:// URL.".to_string())?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err("Agents may only access http:// or https:// URLs.".into());
    }
    if !parsed.has_host() || !parsed.username().is_empty() || parsed.password().is_some() {
        return Err("URL must include a host and cannot contain embedded credentials.".into());
    }
    Ok(parsed.into())
}

impl AgentService {
    pub fn new(store: Arc<Mutex<LocalStore>>, runtime: tokio::runtime::Handle) -> Self {
        let initial = {
            let guard = store.lock().expect("store lock");
            load_agent_settings(&guard)
        };
        let service = Self {
            store,
            settings: Arc::new(Mutex::new(initial)),
            pending: Arc::new(Mutex::new(Vec::new())),
            dispatcher: Arc::new(Mutex::new(None)),
            on_state_changed: Arc::new(Mutex::new(None)),
            shutdown_tx: Arc::new(Mutex::new(None)),
            runtime,
        };
        service.sync_listener();
        service
    }

    pub fn set_dispatcher(&self, dispatcher: AgentDispatcher) {
        *self.dispatcher.lock().unwrap() = Some(dispatcher);
    }

    pub fn set_state_listener(&self, listener: Arc<dyn Fn() + Send + Sync>) {
        *self.on_state_changed.lock().unwrap() = Some(listener);
    }

    fn notify_ui(&self) {
        let cb = self.on_state_changed.lock().unwrap().clone();
        if let Some(cb) = cb {
            cb();
        }
    }

    pub fn counts(&self) -> (bool, usize, usize) {
        let settings = self.settings.lock().unwrap();
        let pending = self
            .pending
            .lock()
            .unwrap()
            .iter()
            .filter(|r| r.status == AgentRequestStatus::Pending)
            .count();
        (settings.enabled, pending, settings.sessions.len())
    }

    pub fn state_snapshot(&self) -> Value {
        let settings = self.settings.lock().unwrap();
        let pending: Vec<PendingAgentRequest> = self
            .pending
            .lock()
            .unwrap()
            .iter()
            .filter(|r| r.status == AgentRequestStatus::Pending)
            .cloned()
            .collect();
        let sessions: Vec<PublicAgentSession> = settings
            .sessions
            .iter()
            .map(|s| PublicAgentSession {
                id: s.id,
                name: s.name.clone(),
                scopes: s.scopes.clone(),
                workspace: s.workspace,
                created_at: s.created_at,
                last_used_at: s.last_used_at,
            })
            .collect();
        json!({
            "enabled": settings.enabled,
            "port": settings.port,
            "pending": pending,
            "sessions": sessions,
        })
    }

    pub fn configure(&self, enabled: bool, port: u16) -> Result<(), String> {
        if port < 1024 {
            return Err("Choose a local port between 1024 and 65535.".into());
        }
        {
            let mut settings = self.settings.lock().unwrap();
            settings.enabled = enabled;
            settings.port = port;
            let store = self.store.lock().unwrap();
            save_agent_settings(&store, &settings)?;
        }
        self.sync_listener();
        self.notify_ui();
        Ok(())
    }

    pub fn request_access(
        &self,
        name: &str,
        requested_scopes: Vec<AgentScope>,
        workspace: SpaceKind,
    ) -> Result<PendingAgentRequest, String> {
        let clean_name = name.trim();
        if clean_name.is_empty() || clean_name.len() > 80 {
            return Err("Agent name must be 1 to 80 characters.".into());
        }
        let scopes = if requested_scopes.is_empty() {
            vec![AgentScope::TabsRead, AgentScope::PageRead]
        } else {
            requested_scopes
        };
        let req = PendingAgentRequest {
            id: Uuid::new_v4(),
            name: clean_name.to_string(),
            requested_scopes: scopes,
            workspace,
            status: AgentRequestStatus::Pending,
            created_at: now_unix(),
            issued_token: None,
        };
        let mut pending = self.pending.lock().unwrap();
        pending
            .retain(|r| r.status == AgentRequestStatus::Pending || now_unix() - r.created_at < 300);
        if pending.len() >= MAX_PENDING_REQUESTS {
            pending.remove(0);
        }
        pending.push(req.clone());
        drop(pending);
        self.notify_ui();
        Ok(req)
    }

    pub fn poll_request(&self, id: Uuid) -> Option<(AgentRequestStatus, Option<String>)> {
        let mut pending = self.pending.lock().unwrap();
        let entry = pending.iter_mut().find(|r| r.id == id)?;
        let token = entry.issued_token.take();
        Some((entry.status, token))
    }

    pub fn approve_request(
        &self,
        id: Uuid,
        scopes: Vec<AgentScope>,
        workspace: SpaceKind,
    ) -> Result<PublicAgentSession, String> {
        if scopes.is_empty() {
            return Err("Select at least one permission scope before approving.".into());
        }
        let raw_bytes = random_bytes::<32>().map_err(|e| e.to_string())?;
        let raw_token = format!("hbr_{}", URL_SAFE_NO_PAD.encode(raw_bytes));
        let token_hash = sha256_hex(raw_token.as_bytes());

        let name = {
            let mut pending = self.pending.lock().unwrap();
            let req = pending
                .iter_mut()
                .find(|r| r.id == id && r.status == AgentRequestStatus::Pending)
                .ok_or("Pending agent request not found.")?;
            req.status = AgentRequestStatus::Approved;
            req.issued_token = Some(raw_token);
            req.name.clone()
        };

        let session = ApprovedAgentSession {
            id: Uuid::new_v4(),
            name,
            token_hash,
            scopes,
            workspace,
            created_at: now_unix(),
            last_used_at: None,
        };
        let public = PublicAgentSession {
            id: session.id,
            name: session.name.clone(),
            scopes: session.scopes.clone(),
            workspace: session.workspace,
            created_at: session.created_at,
            last_used_at: session.last_used_at,
        };
        {
            let mut settings = self.settings.lock().unwrap();
            settings.sessions.push(session);
            let store = self.store.lock().unwrap();
            save_agent_settings(&store, &settings)?;
        }
        self.notify_ui();
        Ok(public)
    }

    pub fn deny_request(&self, id: Uuid) -> Result<(), String> {
        let mut pending = self.pending.lock().unwrap();
        let req = pending
            .iter_mut()
            .find(|r| r.id == id && r.status == AgentRequestStatus::Pending)
            .ok_or("Pending agent request not found.")?;
        req.status = AgentRequestStatus::Denied;
        req.issued_token = None;
        drop(pending);
        self.notify_ui();
        Ok(())
    }

    pub fn revoke_session(&self, id: Uuid) -> Result<(), String> {
        {
            let mut settings = self.settings.lock().unwrap();
            let before = settings.sessions.len();
            settings.sessions.retain(|s| s.id != id);
            if settings.sessions.len() == before {
                return Err("Agent session not found.".into());
            }
            let store = self.store.lock().unwrap();
            save_agent_settings(&store, &settings)?;
        }
        self.notify_ui();
        Ok(())
    }

    pub fn revoke_all(&self) -> Result<(), String> {
        {
            let mut settings = self.settings.lock().unwrap();
            settings.sessions.clear();
            let store = self.store.lock().unwrap();
            save_agent_settings(&store, &settings)?;
        }
        self.pending.lock().unwrap().clear();
        self.notify_ui();
        Ok(())
    }

    pub fn authenticate(
        &self,
        token: &str,
        required: AgentScope,
    ) -> Result<ApprovedAgentSession, StatusCode> {
        let candidate_hash = sha256_hex(token.as_bytes());
        let mut settings = self.settings.lock().unwrap();
        if !settings.enabled {
            return Err(StatusCode::SERVICE_UNAVAILABLE);
        }
        let found = settings.sessions.iter_mut().find(|s| {
            s.token_hash.len() == candidate_hash.len()
                && bool::from(s.token_hash.as_bytes().ct_eq(candidate_hash.as_bytes()))
        });
        let Some(session) = found else {
            return Err(StatusCode::UNAUTHORIZED);
        };
        if !session.scopes.contains(&required) {
            return Err(StatusCode::FORBIDDEN);
        }
        session.last_used_at = Some(now_unix());
        Ok(session.clone())
    }

    async fn dispatch(&self, cmd: AgentCommand) -> Result<Value, String> {
        let dispatcher = self
            .dispatcher
            .lock()
            .unwrap()
            .clone()
            .ok_or_else(|| "Browser runtime is not ready yet.".to_string())?;
        let (tx, rx) = oneshot::channel();
        dispatcher(cmd, tx);
        match tokio::time::timeout(std::time::Duration::from_secs(15), rx).await {
            Ok(Ok(res)) => res,
            Ok(Err(_)) => Err("Browser runtime dropped the request.".into()),
            Err(_) => Err("Timed out waiting for browser response.".into()),
        }
    }

    fn sync_listener(&self) {
        if let Some(tx) = self.shutdown_tx.lock().unwrap().take() {
            let _ = tx.send(true);
        }
        let (enabled, port) = {
            let s = self.settings.lock().unwrap();
            (s.enabled, s.port)
        };
        if !enabled {
            return;
        }
        let (tx, mut rx) = watch::channel(false);
        *self.shutdown_tx.lock().unwrap() = Some(tx);
        let svc = self.clone();
        self.runtime.spawn(async move {
            let addr = SocketAddr::from(([127, 0, 0, 1], port));
            let listener = match tokio::net::TcpListener::bind(addr).await {
                Ok(l) => l,
                Err(err) => {
                    tracing::error!(%addr, error = %err, "Failed binding local agent server");
                    return;
                }
            };
            tracing::info!(%addr, "Harbor local agent server listening");
            let app = router(svc);
            let _ = axum::serve(listener, app)
                .with_graceful_shutdown(async move {
                    let _ = rx.changed().await;
                })
                .await;
        });
    }
}

pub fn router(service: AgentService) -> Router {
    Router::new()
        .route("/api/v1/health", get(health_handler))
        .route("/api/v1/pair", post(pair_request_handler))
        .route("/api/v1/pair/{id}", get(pair_poll_handler))
        .route(
            "/api/v1/tabs",
            get(list_tabs_handler).post(open_tab_handler),
        )
        .route("/api/v1/tabs/{id}", delete(close_tab_handler))
        .route("/api/v1/tabs/{id}/navigate", post(navigate_tab_handler))
        .route("/api/v1/tabs/{id}/select", post(select_tab_handler))
        .route("/api/v1/tabs/{id}/content", get(read_page_handler))
        .route("/api/v1/tabs/{id}/click", post(click_handler))
        .route("/api/v1/tabs/{id}/type", post(type_handler))
        .route("/api/v1/tabs/{id}/scroll", post(scroll_handler))
        .route("/api/v1/tabs/{id}/eval", post(eval_handler))
        .route("/api/v1/ws", get(ws_handler))
        .route("/mcp", post(mcp_handler))
        .with_state(service)
}

fn bearer_token(headers: &HeaderMap) -> Option<&str> {
    let raw = headers
        .get(axum::http::header::AUTHORIZATION)?
        .to_str()
        .ok()?;
    raw.strip_prefix("Bearer ").map(str::trim)
}

async fn health_handler(State(svc): State<AgentService>) -> impl IntoResponse {
    let (enabled, pending, active) = svc.counts();
    Json(json!({
        "ok": true,
        "app": "Harbor Browser",
        "enabled": enabled,
        "pairing_required": true,
        "pending_requests": pending,
        "active_sessions": active,
    }))
}

#[derive(Deserialize)]
struct PairRequestBody {
    name: String,
    #[serde(default)]
    scopes: Vec<AgentScope>,
    #[serde(default = "default_space")]
    workspace: SpaceKind,
}

fn default_space() -> SpaceKind {
    SpaceKind::Personal
}

async fn pair_request_handler(
    State(svc): State<AgentService>,
    Json(body): Json<PairRequestBody>,
) -> impl IntoResponse {
    match svc.request_access(&body.name, body.scopes, body.workspace) {
        Ok(req) => (
            StatusCode::ACCEPTED,
            Json(json!({
                "request_id": req.id,
                "status": req.status,
                "message": "Approve this request in Harbor (harbor://agents)."
            })),
        )
            .into_response(),
        Err(err) => (StatusCode::BAD_REQUEST, Json(json!({ "error": err }))).into_response(),
    }
}

async fn pair_poll_handler(
    State(svc): State<AgentService>,
    AxumPath(id): AxumPath<Uuid>,
) -> impl IntoResponse {
    match svc.poll_request(id) {
        Some((status, token)) => (
            StatusCode::OK,
            Json(json!({ "status": status, "token": token })),
        )
            .into_response(),
        None => (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "Pairing request not found." })),
        )
            .into_response(),
    }
}

fn auth_or_err(
    svc: &AgentService,
    headers: &HeaderMap,
    scope: AgentScope,
) -> Result<ApprovedAgentSession, (StatusCode, Json<Value>)> {
    let Some(token) = bearer_token(headers) else {
        return Err((
            StatusCode::UNAUTHORIZED,
            Json(json!({ "error": "Missing Bearer token. Request access via POST /api/v1/pair." })),
        ));
    };
    svc.authenticate(token, scope).map_err(|code| {
        let msg = match code {
            StatusCode::FORBIDDEN => format!("Token lacks required scope '{}'.", scope.as_str()),
            StatusCode::SERVICE_UNAVAILABLE => "Local agent server is disabled.".into(),
            _ => "Invalid or revoked agent token.".into(),
        };
        (code, Json(json!({ "error": msg })))
    })
}

async fn list_tabs_handler(
    State(svc): State<AgentService>,
    headers: HeaderMap,
) -> impl IntoResponse {
    let session = match auth_or_err(&svc, &headers, AgentScope::TabsRead) {
        Ok(s) => s,
        Err(e) => return e.into_response(),
    };
    match svc
        .dispatch(AgentCommand::ListTabs {
            workspace: session.workspace,
        })
        .await
    {
        Ok(val) => Json(val).into_response(),
        Err(e) => (StatusCode::BAD_REQUEST, Json(json!({ "error": e }))).into_response(),
    }
}

#[derive(Deserialize)]
struct UrlBody {
    url: String,
}

async fn open_tab_handler(
    State(svc): State<AgentService>,
    headers: HeaderMap,
    Json(body): Json<UrlBody>,
) -> impl IntoResponse {
    let session = match auth_or_err(&svc, &headers, AgentScope::TabsWrite) {
        Ok(s) => s,
        Err(e) => return e.into_response(),
    };
    let url = match validate_agent_url(&body.url) {
        Ok(u) => u,
        Err(e) => return (StatusCode::BAD_REQUEST, Json(json!({ "error": e }))).into_response(),
    };
    match svc
        .dispatch(AgentCommand::OpenTab {
            workspace: session.workspace,
            url,
        })
        .await
    {
        Ok(val) => Json(val).into_response(),
        Err(e) => (StatusCode::BAD_REQUEST, Json(json!({ "error": e }))).into_response(),
    }
}

async fn navigate_tab_handler(
    State(svc): State<AgentService>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<u64>,
    Json(body): Json<UrlBody>,
) -> impl IntoResponse {
    let session = match auth_or_err(&svc, &headers, AgentScope::TabsWrite) {
        Ok(s) => s,
        Err(e) => return e.into_response(),
    };
    let url = match validate_agent_url(&body.url) {
        Ok(u) => u,
        Err(e) => return (StatusCode::BAD_REQUEST, Json(json!({ "error": e }))).into_response(),
    };
    match svc
        .dispatch(AgentCommand::NavigateTab {
            workspace: session.workspace,
            tab_id: id,
            url,
        })
        .await
    {
        Ok(val) => Json(val).into_response(),
        Err(e) => (StatusCode::BAD_REQUEST, Json(json!({ "error": e }))).into_response(),
    }
}

async fn select_tab_handler(
    State(svc): State<AgentService>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<u64>,
) -> impl IntoResponse {
    let session = match auth_or_err(&svc, &headers, AgentScope::TabsWrite) {
        Ok(s) => s,
        Err(e) => return e.into_response(),
    };
    match svc
        .dispatch(AgentCommand::SelectTab {
            workspace: session.workspace,
            tab_id: id,
        })
        .await
    {
        Ok(val) => Json(val).into_response(),
        Err(e) => (StatusCode::BAD_REQUEST, Json(json!({ "error": e }))).into_response(),
    }
}

async fn close_tab_handler(
    State(svc): State<AgentService>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<u64>,
) -> impl IntoResponse {
    let session = match auth_or_err(&svc, &headers, AgentScope::TabsWrite) {
        Ok(s) => s,
        Err(e) => return e.into_response(),
    };
    match svc
        .dispatch(AgentCommand::CloseTab {
            workspace: session.workspace,
            tab_id: id,
        })
        .await
    {
        Ok(val) => Json(val).into_response(),
        Err(e) => (StatusCode::BAD_REQUEST, Json(json!({ "error": e }))).into_response(),
    }
}

fn read_page_script() -> String {
    r#"return {
        title: document.title,
        url: location.href,
        text: (document.body ? document.body.innerText : '').slice(0, 32000),
        links: Array.from(document.querySelectorAll('a[href]')).slice(0, 60).map(a => ({
            text: (a.innerText || '').trim().slice(0, 120),
            href: a.href
        }))
    };"#
    .to_string()
}

fn click_script(selector: &str) -> String {
    let sel = serde_json::to_string(selector).unwrap_or_else(|_| "\"\"".into());
    format!(
        r#"const el = document.querySelector({sel});
        if (!el) throw new Error('Element not found for selector');
        el.scrollIntoView({{ block: 'center' }});
        el.click();
        return {{ clicked: true }};"#
    )
}

fn type_script(selector: &str, text: &str, submit: bool) -> String {
    let sel = serde_json::to_string(selector).unwrap_or_else(|_| "\"\"".into());
    let val = serde_json::to_string(text).unwrap_or_else(|_| "\"\"".into());
    format!(
        r#"const el = document.querySelector({sel});
        if (!el) throw new Error('Element not found for selector');
        el.focus();
        el.value = {val};
        el.dispatchEvent(new Event('input', {{ bubbles: true }}));
        el.dispatchEvent(new Event('change', {{ bubbles: true }}));
        if ({submit}) {{
            if (el.form) el.form.requestSubmit ? el.form.requestSubmit() : el.form.submit();
        }}
        return {{ typed: true }};"#
    )
}

fn scroll_script(x: i64, y: i64) -> String {
    format!(
        r#"window.scrollBy({x}, {y});
        return {{ scrollX: window.scrollX, scrollY: window.scrollY }};"#
    )
}

async fn read_page_handler(
    State(svc): State<AgentService>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<u64>,
) -> impl IntoResponse {
    let session = match auth_or_err(&svc, &headers, AgentScope::PageRead) {
        Ok(s) => s,
        Err(e) => return e.into_response(),
    };
    match svc
        .dispatch(AgentCommand::EvalInTab {
            workspace: session.workspace,
            tab_id: id,
            script: read_page_script(),
        })
        .await
    {
        Ok(val) => Json(val).into_response(),
        Err(e) => (StatusCode::BAD_REQUEST, Json(json!({ "error": e }))).into_response(),
    }
}

#[derive(Deserialize)]
struct ClickBody {
    selector: String,
}

async fn click_handler(
    State(svc): State<AgentService>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<u64>,
    Json(body): Json<ClickBody>,
) -> impl IntoResponse {
    let session = match auth_or_err(&svc, &headers, AgentScope::PageInteract) {
        Ok(s) => s,
        Err(e) => return e.into_response(),
    };
    match svc
        .dispatch(AgentCommand::EvalInTab {
            workspace: session.workspace,
            tab_id: id,
            script: click_script(&body.selector),
        })
        .await
    {
        Ok(val) => Json(val).into_response(),
        Err(e) => (StatusCode::BAD_REQUEST, Json(json!({ "error": e }))).into_response(),
    }
}

#[derive(Deserialize)]
struct TypeBody {
    selector: String,
    text: String,
    #[serde(default)]
    submit: bool,
}

async fn type_handler(
    State(svc): State<AgentService>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<u64>,
    Json(body): Json<TypeBody>,
) -> impl IntoResponse {
    let session = match auth_or_err(&svc, &headers, AgentScope::PageInteract) {
        Ok(s) => s,
        Err(e) => return e.into_response(),
    };
    match svc
        .dispatch(AgentCommand::EvalInTab {
            workspace: session.workspace,
            tab_id: id,
            script: type_script(&body.selector, &body.text, body.submit),
        })
        .await
    {
        Ok(val) => Json(val).into_response(),
        Err(e) => (StatusCode::BAD_REQUEST, Json(json!({ "error": e }))).into_response(),
    }
}

#[derive(Deserialize)]
struct ScrollBody {
    #[serde(default)]
    x: i64,
    #[serde(default)]
    y: i64,
}

async fn scroll_handler(
    State(svc): State<AgentService>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<u64>,
    Json(body): Json<ScrollBody>,
) -> impl IntoResponse {
    let session = match auth_or_err(&svc, &headers, AgentScope::PageInteract) {
        Ok(s) => s,
        Err(e) => return e.into_response(),
    };
    match svc
        .dispatch(AgentCommand::EvalInTab {
            workspace: session.workspace,
            tab_id: id,
            script: scroll_script(body.x, body.y),
        })
        .await
    {
        Ok(val) => Json(val).into_response(),
        Err(e) => (StatusCode::BAD_REQUEST, Json(json!({ "error": e }))).into_response(),
    }
}

#[derive(Deserialize)]
struct EvalBody {
    script: String,
}

async fn eval_handler(
    State(svc): State<AgentService>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<u64>,
    Json(body): Json<EvalBody>,
) -> impl IntoResponse {
    let session = match auth_or_err(&svc, &headers, AgentScope::PageEval) {
        Ok(s) => s,
        Err(e) => return e.into_response(),
    };
    match svc
        .dispatch(AgentCommand::EvalInTab {
            workspace: session.workspace,
            tab_id: id,
            script: body.script,
        })
        .await
    {
        Ok(val) => Json(val).into_response(),
        Err(e) => (StatusCode::BAD_REQUEST, Json(json!({ "error": e }))).into_response(),
    }
}

async fn ws_handler(
    ws: WebSocketUpgrade,
    State(svc): State<AgentService>,
    headers: HeaderMap,
) -> impl IntoResponse {
    let Some(token) = bearer_token(&headers).map(str::to_owned) else {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({ "error": "Missing Bearer token." })),
        )
            .into_response();
    };
    if svc.authenticate(&token, AgentScope::TabsRead).is_err()
        && svc.authenticate(&token, AgentScope::PageRead).is_err()
    {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({ "error": "Invalid or revoked agent token." })),
        )
            .into_response();
    }
    ws.on_upgrade(move |socket| handle_ws(socket, svc, token))
}

async fn handle_ws(mut socket: WebSocket, svc: AgentService, token: String) {
    while let Some(Ok(Message::Text(text))) = socket.recv().await {
        let Ok(req) = serde_json::from_str::<Value>(&text) else {
            continue;
        };
        let id = req.get("id").cloned().unwrap_or(Value::Null);
        let method = req.get("method").and_then(Value::as_str).unwrap_or("");
        let params = req.get("params").cloned().unwrap_or_else(|| json!({}));
        let reply = match dispatch_tool(&svc, &token, method, params).await {
            Ok(result) => json!({ "jsonrpc": "2.0", "id": id, "result": result }),
            Err((_code, msg)) => {
                json!({ "jsonrpc": "2.0", "id": id, "error": { "code": -32000, "message": msg } })
            }
        };
        if socket
            .send(Message::Text(reply.to_string().into()))
            .await
            .is_err()
        {
            break;
        }
    }
}

async fn mcp_handler(
    State(svc): State<AgentService>,
    headers: HeaderMap,
    Json(req): Json<Value>,
) -> impl IntoResponse {
    let Some(token) = bearer_token(&headers) else {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({ "error": "Missing Bearer token. Pair via POST /api/v1/pair first." })),
        )
            .into_response();
    };
    let id = req.get("id").cloned().unwrap_or(Value::Null);
    let method = req.get("method").and_then(Value::as_str).unwrap_or("");
    let params = req.get("params").cloned().unwrap_or_else(|| json!({}));

    if method == "notifications/initialized" {
        return StatusCode::ACCEPTED.into_response();
    }
    if method == "initialize" {
        return Json(json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": {
                "protocolVersion": "2024-11-05",
                "capabilities": { "tools": {} },
                "serverInfo": { "name": "harbor-browser", "version": "1.0.0" }
            }
        }))
        .into_response();
    }
    if method == "tools/list" {
        return Json(json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": { "tools": mcp_tools() }
        }))
        .into_response();
    }
    if method == "tools/call" {
        let name = params.get("name").and_then(Value::as_str).unwrap_or("");
        let args = params
            .get("arguments")
            .cloned()
            .unwrap_or_else(|| json!({}));
        let resp = match dispatch_tool(&svc, token, name, args).await {
            Ok(val) => json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {
                    "content": [{ "type": "text", "text": serde_json::to_string_pretty(&val).unwrap_or_default() }]
                }
            }),
            Err((_code, msg)) => json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {
                    "isError": true,
                    "content": [{ "type": "text", "text": msg }]
                }
            }),
        };
        return Json(resp).into_response();
    }
    Json(json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": { "code": -32601, "message": format!("Unknown method: {method}") }
    }))
    .into_response()
}

fn mcp_tools() -> Value {
    json!([
        { "name": "harbor_list_tabs", "description": "List open tabs in the approved Harbor workspace.", "inputSchema": { "type": "object", "properties": {} } },
        { "name": "harbor_open_tab", "description": "Open an http/https URL in a new tab.", "inputSchema": { "type": "object", "properties": { "url": { "type": "string" } }, "required": ["url"] } },
        { "name": "harbor_navigate", "description": "Navigate an existing tab to an http/https URL.", "inputSchema": { "type": "object", "properties": { "tab_id": { "type": "integer" }, "url": { "type": "string" } }, "required": ["tab_id", "url"] } },
        { "name": "harbor_select_tab", "description": "Focus an existing tab.", "inputSchema": { "type": "object", "properties": { "tab_id": { "type": "integer" } }, "required": ["tab_id"] } },
        { "name": "harbor_close_tab", "description": "Close an existing tab.", "inputSchema": { "type": "object", "properties": { "tab_id": { "type": "integer" } }, "required": ["tab_id"] } },
        { "name": "harbor_read_page", "description": "Read title, URL, text, and links from an http/https tab.", "inputSchema": { "type": "object", "properties": { "tab_id": { "type": "integer" } }, "required": ["tab_id"] } },
        { "name": "harbor_click", "description": "Click an element matching a CSS selector in a tab.", "inputSchema": { "type": "object", "properties": { "tab_id": { "type": "integer" }, "selector": { "type": "string" } }, "required": ["tab_id", "selector"] } },
        { "name": "harbor_type", "description": "Type text into an input matching a CSS selector.", "inputSchema": { "type": "object", "properties": { "tab_id": { "type": "integer" }, "selector": { "type": "string" }, "text": { "type": "string" }, "submit": { "type": "boolean" } }, "required": ["tab_id", "selector", "text"] } },
        { "name": "harbor_scroll", "description": "Scroll a tab by (x, y) pixels.", "inputSchema": { "type": "object", "properties": { "tab_id": { "type": "integer" }, "x": { "type": "integer" }, "y": { "type": "integer" } }, "required": ["tab_id"] } },
        { "name": "harbor_eval", "description": "Execute JavaScript in a tab (requires page:eval scope).", "inputSchema": { "type": "object", "properties": { "tab_id": { "type": "integer" }, "script": { "type": "string" } }, "required": ["tab_id", "script"] } }
    ])
}

async fn dispatch_tool(
    svc: &AgentService,
    token: &str,
    method: &str,
    params: Value,
) -> Result<Value, (StatusCode, String)> {
    let tab_id = params.get("tab_id").and_then(Value::as_u64);
    let (scope, cmd) = match method {
        "harbor_list_tabs" => {
            let s = svc
                .authenticate(token, AgentScope::TabsRead)
                .map_err(|c| (c, "Unauthorized or missing tabs:read scope.".into()))?;
            (
                s.scopes,
                AgentCommand::ListTabs {
                    workspace: s.workspace,
                },
            )
        }
        "harbor_open_tab" => {
            let s = svc
                .authenticate(token, AgentScope::TabsWrite)
                .map_err(|c| (c, "Unauthorized or missing tabs:write scope.".into()))?;
            let raw = params.get("url").and_then(Value::as_str).unwrap_or("");
            let url = validate_agent_url(raw).map_err(|e| (StatusCode::BAD_REQUEST, e))?;
            (
                s.scopes,
                AgentCommand::OpenTab {
                    workspace: s.workspace,
                    url,
                },
            )
        }
        "harbor_navigate" => {
            let s = svc
                .authenticate(token, AgentScope::TabsWrite)
                .map_err(|c| (c, "Unauthorized or missing tabs:write scope.".into()))?;
            let id = tab_id.ok_or((StatusCode::BAD_REQUEST, "tab_id is required.".into()))?;
            let raw = params.get("url").and_then(Value::as_str).unwrap_or("");
            let url = validate_agent_url(raw).map_err(|e| (StatusCode::BAD_REQUEST, e))?;
            (
                s.scopes,
                AgentCommand::NavigateTab {
                    workspace: s.workspace,
                    tab_id: id,
                    url,
                },
            )
        }
        "harbor_select_tab" => {
            let s = svc
                .authenticate(token, AgentScope::TabsWrite)
                .map_err(|c| (c, "Unauthorized or missing tabs:write scope.".into()))?;
            let id = tab_id.ok_or((StatusCode::BAD_REQUEST, "tab_id is required.".into()))?;
            (
                s.scopes,
                AgentCommand::SelectTab {
                    workspace: s.workspace,
                    tab_id: id,
                },
            )
        }
        "harbor_close_tab" => {
            let s = svc
                .authenticate(token, AgentScope::TabsWrite)
                .map_err(|c| (c, "Unauthorized or missing tabs:write scope.".into()))?;
            let id = tab_id.ok_or((StatusCode::BAD_REQUEST, "tab_id is required.".into()))?;
            (
                s.scopes,
                AgentCommand::CloseTab {
                    workspace: s.workspace,
                    tab_id: id,
                },
            )
        }
        "harbor_read_page" => {
            let s = svc
                .authenticate(token, AgentScope::PageRead)
                .map_err(|c| (c, "Unauthorized or missing page:read scope.".into()))?;
            let id = tab_id.ok_or((StatusCode::BAD_REQUEST, "tab_id is required.".into()))?;
            (
                s.scopes,
                AgentCommand::EvalInTab {
                    workspace: s.workspace,
                    tab_id: id,
                    script: read_page_script(),
                },
            )
        }
        "harbor_click" => {
            let s = svc
                .authenticate(token, AgentScope::PageInteract)
                .map_err(|c| (c, "Unauthorized or missing page:interact scope.".into()))?;
            let id = tab_id.ok_or((StatusCode::BAD_REQUEST, "tab_id is required.".into()))?;
            let sel = params
                .get("selector")
                .and_then(Value::as_str)
                .ok_or((StatusCode::BAD_REQUEST, "selector is required.".into()))?;
            (
                s.scopes,
                AgentCommand::EvalInTab {
                    workspace: s.workspace,
                    tab_id: id,
                    script: click_script(sel),
                },
            )
        }
        "harbor_type" => {
            let s = svc
                .authenticate(token, AgentScope::PageInteract)
                .map_err(|c| (c, "Unauthorized or missing page:interact scope.".into()))?;
            let id = tab_id.ok_or((StatusCode::BAD_REQUEST, "tab_id is required.".into()))?;
            let sel = params
                .get("selector")
                .and_then(Value::as_str)
                .ok_or((StatusCode::BAD_REQUEST, "selector is required.".into()))?;
            let text = params
                .get("text")
                .and_then(Value::as_str)
                .ok_or((StatusCode::BAD_REQUEST, "text is required.".into()))?;
            let submit = params
                .get("submit")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            (
                s.scopes,
                AgentCommand::EvalInTab {
                    workspace: s.workspace,
                    tab_id: id,
                    script: type_script(sel, text, submit),
                },
            )
        }
        "harbor_scroll" => {
            let s = svc
                .authenticate(token, AgentScope::PageInteract)
                .map_err(|c| (c, "Unauthorized or missing page:interact scope.".into()))?;
            let id = tab_id.ok_or((StatusCode::BAD_REQUEST, "tab_id is required.".into()))?;
            let x = params.get("x").and_then(Value::as_i64).unwrap_or(0);
            let y = params.get("y").and_then(Value::as_i64).unwrap_or(0);
            (
                s.scopes,
                AgentCommand::EvalInTab {
                    workspace: s.workspace,
                    tab_id: id,
                    script: scroll_script(x, y),
                },
            )
        }
        "harbor_eval" => {
            let s = svc
                .authenticate(token, AgentScope::PageEval)
                .map_err(|c| (c, "Unauthorized or missing page:eval scope.".into()))?;
            let id = tab_id.ok_or((StatusCode::BAD_REQUEST, "tab_id is required.".into()))?;
            let script = params
                .get("script")
                .and_then(Value::as_str)
                .ok_or((StatusCode::BAD_REQUEST, "script is required.".into()))?;
            (
                s.scopes,
                AgentCommand::EvalInTab {
                    workspace: s.workspace,
                    tab_id: id,
                    script: script.to_string(),
                },
            )
        }
        _ => return Err((StatusCode::NOT_FOUND, format!("Unknown tool: {method}"))),
    };
    let _ = scope;
    svc.dispatch(cmd)
        .await
        .map_err(|e| (StatusCode::BAD_REQUEST, e))
}

#[cfg(test)]
mod tests {
    use super::{AgentRequestStatus, AgentScope, AgentService, validate_agent_url};
    use crate::storage::LocalStore;
    use crate::tab_manager::SpaceKind;
    use axum::http::StatusCode;
    use std::sync::{Arc, Mutex};

    #[test]
    fn agent_pairing_approval_scopes_and_revocation() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let dir = std::env::temp_dir().join(format!("harbor-agent-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let store = Arc::new(Mutex::new(
            LocalStore::test_store(&dir.join("test.db")).unwrap(),
        ));
        let svc = AgentService::new(store, rt.handle().clone());
        svc.configure(true, 47899).unwrap();

        let req = svc
            .request_access(
                "Local Claude",
                vec![AgentScope::TabsRead, AgentScope::PageRead],
                SpaceKind::Personal,
            )
            .unwrap();
        assert_eq!(
            svc.poll_request(req.id),
            Some((AgentRequestStatus::Pending, None))
        );

        let session = svc
            .approve_request(
                req.id,
                vec![AgentScope::TabsRead, AgentScope::PageRead],
                SpaceKind::Personal,
            )
            .unwrap();
        let (status, token) = svc.poll_request(req.id).unwrap();
        assert_eq!(status, AgentRequestStatus::Approved);
        let token = token.expect("one-time token");
        assert_eq!(
            svc.poll_request(req.id),
            Some((AgentRequestStatus::Approved, None))
        );

        assert!(svc.authenticate(&token, AgentScope::TabsRead).is_ok());
        assert_eq!(
            svc.authenticate(&token, AgentScope::PageEval).unwrap_err(),
            StatusCode::FORBIDDEN
        );

        svc.revoke_session(session.id).unwrap();
        assert_eq!(
            svc.authenticate(&token, AgentScope::TabsRead).unwrap_err(),
            StatusCode::UNAUTHORIZED
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn agent_url_validator_blocks_internal_schemes() {
        assert!(validate_agent_url("https://example.com/path").is_ok());
        assert!(validate_agent_url("http://localhost:3000").is_ok());
        assert!(validate_agent_url("harbor://logins").is_err());
        assert!(validate_agent_url("file:///C:/Windows/win.ini").is_err());
        assert!(validate_agent_url("javascript:alert(1)").is_err());
    }
}
