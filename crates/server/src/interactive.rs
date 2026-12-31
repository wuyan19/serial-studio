//! Global credential broker. A terminal lease belongs to exactly one request.
use crate::{
    access_http::{self, Grant},
    AppState,
};
use serde::Deserialize;
use serde_json::{json, Value};
use ss_core::isolation::Terminal;
use ss_credentials::{Credential, Registry, SensitiveInput, UnverifiedPolicy};
use std::{
    sync::Mutex,
    time::{Duration, Instant},
};
use uuid::Uuid;

#[derive(Default)]
pub(crate) struct Broker(Mutex<Vec<Request>>);

fn registry() -> Result<Registry, String> {
    crate::config::config_dir()
        .map(Registry::new)
        .ok_or_else(|| "无法打开密码目录".into())
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Edit {
    action: String,
    purposes: Option<Vec<ss_credentials::Purpose>>,
    unverified: Option<UnverifiedPolicy>,
    id: Option<String>,
    name: Option<String>,
    description: Option<String>,
    password: Option<String>,
    require_confirmation: Option<bool>,
}
pub fn manage(state: &AppState, edit: Edit) -> Result<Value, String> {
    let changed = edit
        .id
        .clone()
        .filter(|_| matches!(edit.action.as_str(), "save" | "delete"));
    let result = crate::ssh::managed::with_registry_lock(|| manage_locked(state, edit));
    if let (Ok(_), Some(id)) = (&result, changed) {
        crate::auth::revoke_credential(state, &id);
    }
    result
}
fn manage_locked(state: &AppState, edit: Edit) -> Result<Value, String> {
    let refs = crate::ssh::managed::references(&state.ssh);
    if refs.iter().any(|(id, purpose, ..)| {
        Some(id) == edit.id.as_ref()
            && (edit.action == "delete"
                || edit.purposes.as_ref().is_some_and(|p| !p.contains(purpose)))
    }) {
        return Err("请先解除 SSH 设备引用".into());
    }
    let password = edit.password.map(SensitiveInput::new).transpose()?;
    let mut list = state.access.interactive.0.lock().unwrap();
    let registry = registry()?;
    match edit.action.as_str() {
        "list" => {}
        "policy" => registry.set_policy(edit.unverified.ok_or("缺少访问策略")?)?,
        "save" => {
            registry.save_for(
                edit.id.as_deref(),
                edit.name.ok_or("缺少名称")?,
                edit.description.unwrap_or_default(),
                edit.require_confirmation.unwrap_or(true),
                password.as_ref(),
                edit.purposes,
            )?;
        }
        "delete" => registry.delete(edit.id.as_deref().ok_or("缺少 ID")?)?,
        _ => return Err("未知操作".into()),
    }
    if edit.action != "list" {
        for r in list.iter_mut().filter(|r| {
            (edit.action == "policy" && r.unverified)
                || (edit.action != "policy"
                    && r.row
                        .as_ref()
                        .is_some_and(|c| Some(&c.id) == edit.id.as_ref()))
        }) {
            r.stop("revoked");
        }
    }
    let (credentials, unverified) = registry.snapshot()?;
    Ok(json!({"credentials":credentials,"unverified":unverified,"references":refs}))
}

struct Request {
    id: String,
    session: String,
    unverified: bool,
    grant: Option<Grant>,
    revision: u64,
    port: String,
    name: Option<String>,
    row: Option<Credential>,
    reason: String,
    submit: bool,
    terminal: Option<Terminal>,
    status: &'static str,
    started: Instant,
}
impl Request {
    fn response(&self) -> Value {
        let mut result = json!({"request_id":self.id,"status":self.status});
        if self.status == "pending" {
            result["waiting_for"] = json!(if self.unverified {
                "user"
            } else if self.row.is_some() {
                "confirmation"
            } else {
                "password_input"
            })
        }
        result
    }
    fn set(&mut self, status: &'static str) {
        if self.status == status {
            return;
        }
        self.status = status;
        crate::auth::audit(
            json!({"time":chrono::Utc::now().to_rfc3339(),"request":self.id,"device":self.port,
            "authenticated":self.grant.is_some(),"unverified":self.unverified,"operation":"interactive","credential_id":self.row.as_ref().map(|c|&c.id),"status":status}),
        );
    }
    fn stop(&mut self, status: &'static str) {
        if let Some(t) = self.terminal.take() {
            let before = t.status();
            t.cancel();
            self.set(if before == "applied" {
                "applied"
            } else if t.status() == "outcome_unknown" {
                "outcome_unknown"
            } else {
                status
            });
        }
    }
    fn refresh(&mut self, state: &AppState) {
        let Some(t) = &self.terminal else { return };
        let status = t.status();
        if status == "applied" {
            self.stop(status)
        } else if self.started.elapsed()
            >= Duration::from_secs(if self.status == "applying" { 15 } else { 120 })
        {
            self.stop("expired")
        } else if self.revision != state.access.revision()
            || state.access.blocked_all()
            || access_http::restricted(state, &self.port)
            || self.grant.as_ref().is_some_and(|g| !g.current(state))
        {
            self.stop("revoked")
        } else if status == "disconnected" {
            self.stop(if self.status == "applying" {
                "outcome_unknown"
            } else {
                "disconnected"
            })
        } else if status == "outcome_unknown" {
            self.stop(status)
        } else {
            self.set(status)
        }
    }
    fn apply(&mut self, revision: u64, secret: SensitiveInput) -> Result<(), String> {
        let t = self.terminal.as_ref().ok_or("请求已结束")?;
        if !t.submit(revision, secret, self.submit) {
            self.stop("failed");
            return Err("输入失败".into());
        }
        self.started = Instant::now();
        self.set("applying");
        Ok(())
    }
}
pub(crate) fn revoke(state: &AppState, session: Option<&str>) {
    for r in state
        .access
        .interactive
        .0
        .lock()
        .unwrap()
        .iter_mut()
        .filter(|r| session.is_none_or(|s| r.session == s))
    {
        r.stop("revoked")
    }
}
pub(crate) fn pending(state: &AppState) -> Vec<Value> {
    let mut list = state.access.interactive.0.lock().unwrap();
    list.iter_mut()
        .filter_map(|r| {
            r.refresh(state);
            if r.status != "pending" {
                return None;
            }
            let (revision, preview) = r.terminal.as_ref()?.preview();
            Some(json!({
                "id": format!("{}/{}",r.id,revision),
                "target": r.port,
                "authenticated": r.grant.is_some(),
                "unverified": r.unverified,
                "operation": {"action":"interactive"},
                "credential": r.name,
                "reason": r.reason,
                "preview": preview,
                "missing": r.row.is_none(),
                "description": r.row.as_ref().map(|c|&c.description),
                "submit": r.submit,
                "status": r.status
            }))
        })
        .collect()
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct Answer {
    password: Option<String>,
    selected_id: Option<String>,
    save_as: Option<String>,
    require_confirmation: Option<bool>,
}
pub fn answer(state: &AppState, id: &str, decision: &str, answer: Answer) -> Result<(), String> {
    let input = answer.password.map(SensitiveInput::new).transpose()?;
    let mut list = state.access.interactive.0.lock().unwrap();
    let (id, revision) = id.split_once('/').ok_or("缺少终端预览版本")?;
    let revision = revision.parse::<u64>().map_err(|_| "预览已失效")?;
    let r = list.iter_mut().find(|r| r.id == id).ok_or("请求不存在")?;
    r.refresh(state);
    if r.status != "pending" {
        return Err("请求已结束".into());
    }
    if matches!(decision, "deny" | "revoke") {
        r.stop("denied");
        return Ok(());
    }
    let t = r.terminal.as_ref().ok_or("请求已结束")?;
    if t.preview().0 != revision {
        return Err("终端内容已变化，请重新确认".into());
    }
    let store = registry()?;
    let secret = match (decision, &r.row) {
        ("once", Some(c)) => {
            let secret = store.resolve(c)?;
            if !r.unverified && answer.require_confirmation == Some(false) {
                store.save(
                    Some(&c.id),
                    c.name.clone(),
                    c.description.clone(),
                    false,
                    None,
                )?;
            }
            secret
        }
        ("provide", None) => {
            if let Some(id) = answer.selected_id {
                let c = store
                    .list()?
                    .into_iter()
                    .find(|c| c.id == id)
                    .ok_or("密码已删除")?;
                let s = store.resolve(&c)?;
                r.row = Some(c);
                s
            } else {
                let s = input.ok_or("缺少密码")?;
                if let Some(name) = answer.save_as {
                    r.row = Some(store.save(
                        None,
                        name,
                        String::new(),
                        answer.require_confirmation.unwrap_or(true),
                        Some(&s),
                    )?);
                }
                s
            }
        }
        _ => return Err("无效操作".into()),
    };
    r.apply(revision, secret)
}
pub(crate) fn decide(state: &AppState, id: &str, decision: &str) -> Result<(), String> {
    answer(state, id, decision, Answer::default())
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    port: String,
    name: Option<String>,
    #[serde(default)]
    reason: String,
    submit: Option<bool>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Query {
    request_id: String,
    wait_ms: Option<u64>,
}

async fn status(
    state: &AppState,
    session: &str,
    grant: Option<&Grant>,
    unverified: bool,
    id: &str,
    cancel: bool,
    wait: u64,
) -> Value {
    let deadline = tokio::time::Instant::now() + Duration::from_millis(wait.min(30000));
    loop {
        {
            let mut list = state.access.interactive.0.lock().unwrap();
            let Some(r) = list.iter_mut().find(|r| {
                r.session == session
                    && r.unverified == unverified
                    && id == r.id
                    && r.grant.as_ref().map(|g| &g.token) == grant.map(|g| &g.token)
            }) else {
                return json!({"status":"not_found"});
            };
            r.refresh(state);
            if cancel {
                r.stop("cancelled")
            }
            if r.terminal.is_none() || tokio::time::Instant::now() >= deadline {
                return r.response();
            }
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}
pub(crate) async fn call(
    state: &AppState,
    name: &str,
    args: Value,
    session: Option<&str>,
    grant: Option<Grant>,
    local: bool,
) -> Value {
    let denied = json!({"status":"denied"});
    let invalid = json!({"status":"invalid_action"});
    let Some(session) = session.filter(|s| !s.is_empty()) else {
        return json!({"status":"session_required"});
    };
    if state.access.blocked_all()
        || state
            .mcp_extensions
            .iter()
            .any(|e| !e.builtin_tools_visible())
        || grant
            .as_ref()
            .is_some_and(|g| !g.authenticated(state, false))
    {
        return denied;
    }
    let unverified = !local && !grant.as_ref().is_some_and(|g| g.secure);
    if matches!(name, "credential_status" | "credential_cancel") {
        let Ok(q) = serde_json::from_value::<Query>(args) else {
            return invalid;
        };
        return status(
            state,
            session,
            grant.as_ref(),
            unverified,
            &q.request_id,
            name == "credential_cancel",
            q.wait_ms.unwrap_or(0),
        )
        .await;
    }
    let Ok(store) = registry() else {
        return json!({"status":"unavailable"});
    };
    if name == "credential_list" {
        if !args
            .as_object()
            .is_some_and(|o| o.iter().all(|(k, v)| k == "query" && v.is_string()))
        {
            return invalid;
        }
        let query = args["query"].as_str().unwrap_or_default().to_lowercase();
        let Ok((rows, policy)) = store.snapshot() else {
            return json!({"status":"unavailable"});
        };
        if unverified && !policy.allow_list {
            return denied;
        }
        let rows:Vec<_>=rows.into_iter().filter(|c|c.purposes.contains(&ss_credentials::Purpose::Interactive)).filter(|c|c.name.to_lowercase().contains(&query)||c.description.to_lowercase().contains(&query))
            .map(|c|json!({"name":c.name,"description":c.description,"require_confirmation":c.require_confirmation})).collect();
        return json!({"credentials":rows});
    }
    let Ok(input) = serde_json::from_value::<Input>(args) else {
        return invalid;
    };
    if input.port.is_empty()
        || input.reason.len() > 500
        || input.reason.chars().any(char::is_control)
        || input
            .name
            .as_ref()
            .is_some_and(|n| !ss_credentials::valid_name(n))
    {
        return invalid;
    }
    let port = state.manager.canon_key(&input.port);
    if access_http::restricted(state, &port) {
        return denied;
    }
    let revision = state.access.revision();
    let Some(terminal) = state.manager.isolate(&port).await else {
        return json!({"status":"busy_or_closed"});
    };
    if !terminal.supported() {
        return json!({"status":"unsupported_transport"});
    }
    let id = format!("interactive-{}", Uuid::new_v4());
    {
        let mut list = state.access.interactive.0.lock().unwrap();
        list.retain(|r| r.started.elapsed().as_secs() < 360);
        if list.len() >= 128 {
            return json!({"status":"rate_limited"});
        }
        let Ok((rows, policy)) = store.snapshot() else {
            return json!({"status":"unavailable"});
        };
        let row = rows.into_iter().find(|c| {
            c.purposes.contains(&ss_credentials::Purpose::Interactive)
                && Some(&c.name) == input.name.as_ref()
        });
        let mut r = Request {
            id: id.clone(),
            session: session.into(),
            unverified,
            grant: grant.clone(),
            revision,
            port,
            name: input.name,
            row,
            reason: input.reason,
            submit: input.submit.unwrap_or(true),
            terminal: Some(terminal),
            status: "",
            started: Instant::now(),
        };
        r.refresh(state);
        if r.terminal.is_none() {
            return r.response();
        }
        let allow_auto = !unverified || policy.allow_auto;
        if let Some(c) = r
            .row
            .as_ref()
            .filter(|c| allow_auto && !c.require_confirmation)
        {
            let Ok(secret) = store.resolve(c) else {
                r.stop("failed");
                return r.response();
            };
            let version = r.terminal.as_ref().unwrap().preview().0;
            if r.apply(version, secret).is_err() {
                return r.response();
            }
        } else {
            let notice = if r.row.is_some() {
                crate::auth::Notice::ConfirmPassword
            } else {
                crate::auth::Notice::ProvidePassword
            };
            let _ = state.access.notices.send(notice);
        }
        list.push(r);
    }
    let watcher = state.clone();
    let key = id.clone();
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_millis(250)).await;
            let mut rows = watcher.access.interactive.0.lock().unwrap();
            let Some(r) = rows.iter_mut().find(|r| r.id == key) else {
                break;
            };
            r.refresh(&watcher);
            if r.terminal.is_none() {
                break;
            }
        }
    });
    let immediate = status(state, session, grant.as_ref(), unverified, &id, false, 0).await;
    if immediate["status"] == "applying" {
        status(
            state,
            session,
            grant.as_ref(),
            unverified,
            &id,
            false,
            16000,
        )
        .await
    } else {
        immediate
    }
}
