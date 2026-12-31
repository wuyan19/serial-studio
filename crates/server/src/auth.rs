//! Desktop approvals belong to an immutable operation, never to a shell.
use crate::{
    access_http::{self, Grant},
    ssh::{self, privileged::Operation, SshHostRecord},
    AppState,
};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    io::Write,
    sync::Mutex,
    time::{Duration, Instant},
};
use uuid::Uuid;

pub(crate) fn audit(event: Value) {
    if let Some(dir) = crate::config::config_dir() {
        if let Ok(mut f) = std::fs::OpenOptions::new()
            .append(true)
            .create(true)
            .open(dir.join("credential-audit.jsonl"))
        {
            if writeln!(f, "{event}").is_ok() {
                return;
            }
        }
    }
    tracing::warn!("凭据审计写入失败");
}
/// Desktop only. Never send request fields to the system notification history.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Notice {
    ConfirmPassword,
    ProvidePassword,
    ApproveSudo,
}

pub fn subscribe_notices(state: &AppState) -> tokio::sync::broadcast::Receiver<Notice> {
    state.access.notices.subscribe()
}

#[derive(Default)]
pub struct Broker(Mutex<Vec<Request>>);

struct Request {
    id: String,
    session: String,
    grant: Option<Grant>,
    revision: u64,
    port: String,
    host: SshHostRecord,
    fp: String,
    op: Operation,
    status: &'static str,
    code: Option<u32>,
    created: Instant,
    until: Option<Instant>,
    cancel: Option<tokio::sync::oneshot::Sender<()>>,
}
impl Request {
    fn current(&self, state: &AppState) -> bool {
        state.access.revision() == self.revision
            && !state.access.blocked_all()
            && !access_http::restricted(state, &self.port)
            && self.grant.as_ref().is_none_or(|g| g.current(state))
            && state.ssh.registry_snapshot().contains(&self.host)
            && ssh::store::known_fingerprint(&self.host.host, self.host.port).as_ref()
                == Some(&self.fp)
    }
    fn audit(&self) {
        let event = json!({"time":chrono::Utc::now().to_rfc3339(),"request":self.id,"device":self.host.id,
            "authenticated":self.grant.is_some(),"operation":self.op,"status":self.status,"exit_code":self.code});
        audit(event);
    }
    fn response(&self) -> Value {
        json!({"status":self.status,"request_id":self.id,"exit_code":self.code})
    }
    fn revoke(&mut self) {
        self.until = None;
        self.status = if self.cancel.take().is_some() {
            "outcome_unknown"
        } else {
            "revoked"
        };
        self.audit()
    }
}

fn clean(list: &mut Vec<Request>, state: &AppState) {
    for r in list.iter_mut() {
        if r.until.is_some_and(|u| Instant::now() >= u) {
            r.until = None
        }
        if (r.status == "approval_required" || r.until.is_some() || r.cancel.is_some())
            && !r.current(state)
        {
            r.revoke()
        }
        if r.status == "approval_required" && r.created.elapsed().as_secs() >= 60 {
            r.status = "expired";
            r.audit()
        }
    }
    list.retain(|r| r.created.elapsed().as_secs() < 360 || r.until.is_some());
}

pub fn revoke(state: &AppState, session: Option<&str>) {
    crate::interactive::revoke(state, session);
    let mut list = state.access.broker.0.lock().unwrap();
    for r in list
        .iter_mut()
        .filter(|r| session.is_none_or(|s| r.session == s))
    {
        if r.cancel.is_some() || r.until.is_some() || r.status == "approval_required" {
            r.revoke()
        }
    }
}

pub(crate) fn revoke_credential(state: &AppState, id: &str) {
    use ssh::SshAuthRecord::{Encrypted, Shared};
    let mut list = state.access.broker.0.lock().unwrap();
    for r in list.iter_mut() {
        let login = matches!(&r.host.auth, Shared { credential_id, .. } | Encrypted { credential_id, .. } if credential_id == id);
        let sudo = r.host.sudo.as_ref().is_some_and(|s| s.id == id);
        if (login || sudo)
            && (r.cancel.is_some() || r.until.is_some() || r.status == "approval_required")
        {
            r.revoke();
        }
    }
}

pub fn pending(state: &AppState) -> Vec<Value> {
    let mut list = state.access.broker.0.lock().unwrap();
    clean(&mut list, state);
    list.iter()
        .filter(|r| r.status == "approval_required" || r.until.is_some() || r.cancel.is_some())
        .map(|r| {
            json!({"id":r.id,"target":format!("{}@{}:{}",r.host.username,r.host.host,r.host.port),
        "fingerprint":r.fp,"operation":r.op,"status":r.status,"authenticated":r.grant.is_some(),
        "remaining":r.until.map(|u|u.saturating_duration_since(Instant::now()).as_secs())})
        })
        .chain(crate::interactive::pending(state))
        .collect()
}

pub fn decide(state: &AppState, id: &str, decision: &str) -> Result<(), String> {
    if id.starts_with("interactive-") {
        return crate::interactive::decide(state, id, decision);
    }
    let mut list = state.access.broker.0.lock().unwrap();
    clean(&mut list, state);
    let r = list.iter_mut().find(|r| r.id == id).ok_or("请求不存在")?;
    if decision == "revoke" {
        r.revoke();
        return Ok(());
    }
    if r.status != "approval_required" {
        return Err("请求已处理或已失效".into());
    }
    match decision {
        "deny" => {
            r.status = "denied";
            r.audit();
            return Ok(());
        }
        "once" => {}
        "timed" if r.grant.is_some() => r.until = Some(Instant::now() + Duration::from_secs(300)),
        _ => return Err("限时授权需要已验证的客户端".into()),
    }
    start(state, r);
    Ok(())
}

fn start(state: &AppState, r: &mut Request) {
    let (tx, rx) = tokio::sync::oneshot::channel();
    r.cancel = Some(tx);
    r.status = "running";
    r.audit();
    let (state, id, host, fp, op) = (
        state.clone(),
        r.id.clone(),
        r.host.clone(),
        r.fp.clone(),
        r.op.clone(),
    );
    let mut policy = state.access.subscribe();
    let rev = r.revision;
    tokio::spawn(async move {
        let result = tokio::select! {
            biased;
            _=rx=>return,
            _=policy.wait_for(|v|*v!=rev)=>Err("outcome_unknown"),
            _=tokio::time::sleep(Duration::from_secs(30))=>Err("outcome_unknown"),
            result=ssh::privileged::run(&host,&fp,&op,&state.ssh)=>result,
        };
        let mut list = state.access.broker.0.lock().unwrap();
        if let Some(r) = list.iter_mut().find(|r| r.id == id && r.cancel.is_some()) {
            r.cancel = None;
            r.status = match result {
                Ok((0, _)) => "succeeded",
                Ok((_, status)) => status.unwrap_or("failed"),
                Err(e) => e,
            };
            r.created = Instant::now();
            r.code = result.ok().map(|(code, _)| code);
            if r.status != "succeeded" {
                r.until = None
            }
            r.audit();
        }
    });
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Args {
    port: String,
    action: ssh::privileged::Action,
    #[serde(default)]
    args: Unit,
}
#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct Unit {
    service: Option<String>,
}

pub(crate) fn call(
    state: &AppState,
    name: &str,
    args: Value,
    session: Option<&str>,
    grant: Option<Grant>,
) -> Value {
    let Some(session) = session.filter(|s| !s.is_empty()) else {
        return json!({"status":"session_required"});
    };
    if state.access.blocked_all()
        || state
            .mcp_extensions
            .iter()
            .any(|e| !e.builtin_tools_visible())
    {
        return json!({"status":"denied"});
    }
    if grant
        .as_ref()
        .is_some_and(|g| !g.authenticated(state, false))
    {
        return json!({"status":"denied"});
    }
    if args.get("token").is_some() {
        return json!({"status":"invalid_action"});
    }
    let owner = |r: &Request| {
        r.session == session
            && r.grant.as_ref().map(|g| &g.token) == grant.as_ref().map(|g| &g.token)
    };
    let mut list = state.access.broker.0.lock().unwrap();
    clean(&mut list, state);
    if name == "auth_status" {
        return list
            .iter()
            .find(|r| owner(r) && args["request_id"] == r.id)
            .map(Request::response)
            .unwrap_or(json!({"status":"not_found"}));
    }
    let port = state
        .manager
        .canon_key(args["port"].as_str().unwrap_or_default());
    let (dev, ep) = ss_core::split_port_key(&port);
    let Some(host) = state
        .ssh
        .registry_snapshot()
        .into_iter()
        .find(|h| h.id == dev && h.endpoints.iter().any(|e| e.name == ep))
        .filter(|_| !access_http::restricted(state, &port))
    else {
        return json!({"status":"denied"});
    };
    let Some(fp) = ssh::store::known_fingerprint(&host.host, host.port) else {
        return json!({"status":"needs_setup"});
    };
    if name == "auth_actions" {
        return json!({"actions":["sudo_check","service_status","restart_service"],"approval":"desktop"});
    }
    let Ok(input) = serde_json::from_value::<Args>(args) else {
        return json!({"status":"invalid_action"});
    };
    let op = Operation {
        action: input.action,
        service: input.args.service,
    };
    if input.port.is_empty() || !op.valid() {
        return json!({"status":"invalid_action"});
    }
    if list.len() >= 128 {
        return json!({"status":"rate_limited"});
    }
    let mut permitted = None;
    for r in list
        .iter_mut()
        .filter(|r| r.host.host == host.host && r.host.username == host.username)
    {
        if r.cancel.is_some()
            || r.status == "approval_required"
            || r.created.elapsed().as_secs() < 3
            || (r.created.elapsed().as_secs() < 30
                && matches!(
                    r.status,
                    "failed"
                        | "ssh_failed"
                        | "sudo_auth_failed"
                        | "sudo_denied"
                        | "outcome_unknown"
                ))
        {
            return json!({"status":"rate_limited"});
        }
        if owner(r)
            && r.host == host
            && r.port == port
            && r.fp == fp
            && r.op == op
            && r.until.is_some()
        {
            permitted = r.until.take()
        }
    }
    let mut r = Request {
        id: Uuid::new_v4().to_string(),
        session: session.into(),
        grant,
        revision: state.access.revision(),
        port,
        host,
        fp,
        op,
        status: "approval_required",
        code: None,
        created: Instant::now(),
        until: permitted,
        cancel: None,
    };
    if !r.current(state) {
        return json!({"status":"denied"});
    }
    if permitted.is_some() {
        start(state, &mut r)
    } else {
        r.audit()
    }
    let response = r.response();
    list.push(r);
    if permitted.is_none() {
        let _ = state.access.notices.send(Notice::ApproveSudo);
    }
    response
}
