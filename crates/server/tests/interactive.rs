#![cfg(windows)]
use serde_json::{json, Value};
use ss_core::{
    PortIo, PortOpener, SerialConfig, SerialError, SerialEvent, SerialManager, SessionId,
};
use ss_server::{auth, interactive, AppState};
use std::{
    collections::VecDeque,
    io::{self, Read, Write},
    sync::{Arc, Mutex},
    time::Duration,
};
use uuid::Uuid;

#[derive(Clone, Default)]
struct Fake {
    rx: Arc<Mutex<VecDeque<u8>>>,
    writes: Arc<Mutex<Vec<Vec<u8>>>>,
}
impl Fake {
    fn echo(&self, bytes: &[u8]) {
        self.rx.lock().unwrap().extend(bytes)
    }
}
impl PortOpener for Fake {
    fn open(&self, _: &str, _: &SerialConfig) -> Result<Box<dyn PortIo>, SerialError> {
        Ok(Box::new(self.clone()))
    }
}
impl PortIo for Fake {
    fn supports_sensitive(&self) -> bool {
        true
    }
    fn write_sensitive(&mut self, data: &[u8]) -> io::Result<()> {
        self.write_all(data)
    }
    fn try_clone(&self) -> io::Result<Box<dyn PortIo>> {
        Ok(Box::new(self.clone()))
    }
}
impl Write for Fake {
    fn write(&mut self, b: &[u8]) -> io::Result<usize> {
        self.writes.lock().unwrap().push(b.to_vec());
        self.echo(b);
        self.echo(b"accepted\r\nESG#");
        Ok(b.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
impl Read for Fake {
    fn read(&mut self, b: &mut [u8]) -> io::Result<usize> {
        let mut data = self.rx.lock().unwrap();
        if data.is_empty() {
            return Err(io::ErrorKind::TimedOut.into());
        }
        let n = data.len().min(5);
        for byte in &mut b[..n] {
            *byte = data.pop_front().unwrap()
        }
        Ok(n)
    }
}

async fn call(state: &AppState, user: &str, name: &str, args: Value) -> Value {
    let msg = json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":name,"arguments":args}});
    let response = ss_server::mcp::handle_request_with(Some(user), &msg.to_string(), state)
        .await
        .unwrap();
    let text = response["result"]["content"][0]["text"].as_str().unwrap();
    serde_json::from_str(text).unwrap_or(json!(text))
}
fn edit(state: &AppState, params: Value) -> Value {
    interactive::manage(state, serde_json::from_value(params).unwrap()).unwrap()
}
async fn wait_for(check: impl Fn() -> bool) {
    tokio::time::timeout(Duration::from_secs(3), async {
        while !check() {
            tokio::time::sleep(Duration::from_millis(10)).await
        }
    })
    .await
    .unwrap()
}

use russh::server::{self, Auth, Session};
use russh::{Channel, ChannelId};
#[derive(Clone, Default)]
struct EchoSshServer;

impl server::Server for EchoSshServer {
    type Handler = Self;
    fn new_client(&mut self, _addr: Option<std::net::SocketAddr>) -> Self::Handler {
        self.clone()
    }
}

impl server::Handler for EchoSshServer {
    type Error = russh::Error;

    async fn auth_password(&mut self, _user: &str, password: &str) -> Result<Auth, Self::Error> {
        if password == "correct-password" {
            Ok(Auth::Accept)
        } else {
            Ok(Auth::Reject {
                proceed_with_methods: None,
                partial_success: false,
            })
        }
    }

    async fn channel_open_session(
        &mut self,
        _channel: Channel<russh::server::Msg>,
        reply: server::ChannelOpenHandle,
        _session: &mut Session,
    ) -> Result<(), Self::Error> {
        reply.accept().await;
        Ok(())
    }

    async fn pty_request(
        &mut self,
        channel: ChannelId,
        _term: &str,
        _col_width: u32,
        _row_height: u32,
        _pix_width: u32,
        _pix_height: u32,
        _modes: &[(russh::Pty, u32)],
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        session.channel_success(channel)?;
        Ok(())
    }

    async fn shell_request(
        &mut self,
        channel: ChannelId,
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        session.channel_success(channel)?;
        Ok(())
    }

    async fn data(
        &mut self,
        channel: ChannelId,
        data: &[u8],
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        for chunk in data.chunks(4) {
            session.data(channel, chunk.to_vec())?;
        }
        session.extended_data(channel, 1, b"accepted\r\nESG#".to_vec())?;
        Ok(())
    }
}

async fn ssh(state: &AppState) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let key =
        russh::keys::PrivateKey::random(&mut rand::rng(), russh::keys::ssh_key::Algorithm::Ed25519)
            .unwrap();
    let fp = key
        .public_key()
        .fingerprint(russh::keys::ssh_key::HashAlg::Sha256)
        .to_string();
    let config = Arc::new(server::Config {
        keys: vec![key],
        ..Default::default()
    });
    tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        let _ = server::run_stream(config, socket, EchoSshServer)
            .await
            .unwrap()
            .await;
    });
    let record=serde_json::from_value(json!({"id":"ssh-test","host":"127.0.0.1","port":port,"username":"test",
        "auth":{"type":"password","password":"correct-password"},"endpoints":[{"name":"shell","type":"shell"}]})).unwrap();
    ss_server::ssh::store::remember_fingerprint("127.0.0.1", port, &fp).unwrap();
    state.ssh.update_registry(vec![record]);
}

// Test-only CA, scoped to this test process. The real device TLS client verifies the certificate.
async fn remote(state: &AppState, remote: &AppState, dir: &std::path::Path) {
    use hyper_util::{rt::TokioIo, service::TowerToHyperService};
    use tokio_rustls::{
        rustls::{
            self,
            pki_types::{pem::PemObject, CertificateDer, PrivateKeyDer},
        },
        TlsAcceptor,
    };
    let git_ssl = r"C:\Program Files\Git\usr\bin\openssl.exe";
    let ssl = if std::path::Path::new(git_ssl).exists() {
        git_ssl
    } else {
        "openssl"
    };
    let run = |args: &str| {
        let output = std::process::Command::new(ssl)
            .current_dir(dir)
            .args(args.split_whitespace())
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "test certificate generation failed"
        );
    };
    run("req -x509 -newkey rsa:2048 -nodes -keyout ca.key -out ca.pem -days 1 -subj /CN=TestCA -addext basicConstraints=critical,CA:TRUE");
    run("req -newkey rsa:2048 -nodes -keyout server.key -out server.csr -subj /CN=localhost");
    std::fs::write(
        dir.join("ext"),
        "subjectAltName=IP:127.0.0.1\nextendedKeyUsage=serverAuth\n",
    )
    .unwrap();
    run("x509 -req -in server.csr -CA ca.pem -CAkey ca.key -CAcreateserial -out server.pem -days 1 -extfile ext");
    std::env::set_var("SSL_CERT_FILE", dir.join("ca.pem"));
    let config = rustls::ServerConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .unwrap()
    .with_no_client_auth()
    .with_single_cert(
        vec![CertificateDer::from_pem_file(dir.join("server.pem")).unwrap()],
        PrivateKeyDer::from_pem_file(dir.join("server.key")).unwrap(),
    )
    .unwrap();
    let acceptor = TlsAcceptor::from(Arc::new(config));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let app = ss_server::mark_secure(ss_server::create_router(remote.clone()));
    tokio::spawn(async move {
        loop {
            let (socket, _) = listener.accept().await.unwrap();
            let socket = acceptor.accept(socket).await.unwrap();
            let service = TowerToHyperService::new(app.clone());
            tokio::spawn(async move {
                let _ = hyper::server::conn::http1::Builder::new()
                    .serve_connection(TokioIo::new(socket), service)
                    .with_upgrades()
                    .await;
            });
        }
    });
    state.devices.update_registry(&[ss_core::RemoteDevice {
        mac: None,
        id: "relay".into(),
        host: "127.0.0.1".into(),
        port,
        secure_port: Some(port),
        verify_http: false,
        tls_only: true,
        nickname: None,
    }]);
    state.devices.start();
    wait_for(|| state.devices.device_states().iter().any(|d| d.online)).await;
}

struct Cleanup(std::path::PathBuf);
impl Drop for Cleanup {
    fn drop(&mut self) {
        let store = ss_credentials::Registry::new(self.0.clone());
        for c in store.list().unwrap_or_default() {
            let _ = store.delete(&c.id);
        }
        for file in ["ca.key", "server.key"] {
            let _ = std::fs::remove_file(self.0.join(file));
        }
    }
}
fn public_bytes(rx: &mut tokio::sync::broadcast::Receiver<SerialEvent>) -> String {
    let mut bytes = vec![];
    while let Ok(e) = rx.try_recv() {
        if let SerialEvent::DataReceived { data, .. } = e {
            bytes.extend(data)
        }
    }
    String::from_utf8(bytes).unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn global_credentials_local_remote_ssh_matrix() {
    let dir = std::env::temp_dir().join(format!("ss-matrix-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    std::env::set_var("SERIAL_STUDIO_CONFIG_DIR", &dir);
    let _cleanup = Cleanup(dir.clone());
    let mut local = ss_server::create_state();
    let fake = Fake::default();
    local.runtime.manager = Arc::new(SerialManager::new(
        local.event_bus.clone(),
        Arc::new(fake.clone()),
    ));
    let hub = ss_server::create_state();
    let mut peer = ss_server::create_state();
    peer.runtime.instance_id = "relay".into();
    let serial = Fake::default();
    peer.runtime.manager = Arc::new(SerialManager::new(
        peer.event_bus.clone(),
        Arc::new(serial.clone()),
    ));
    remote(&hub, &peer, &dir).await;
    ssh(&hub).await;
    let secrets: Vec<_> = (0..6).map(|_| Uuid::new_v4().to_string()).collect();
    let clean = |s: &str| {
        assert!(
            secrets.iter().all(|secret| !s.contains(secret)),
            "plaintext detected"
        )
    };
    for (i, name) in ["auto", "ask"].iter().enumerate() {
        clean(&edit(&hub,json!({"action":"save","name":name,"password":secrets[i],"require_confirmation":i==1})).to_string());
    }
    let names = call(&hub, "A", "credential_list", json!({})).await;
    assert_eq!(names["credentials"].as_array().unwrap().len(), 2);
    clean(&names.to_string());
    let mut remote_events = peer.event_bus.subscribe();
    for (n, (state, port)) in [
        (&local, "MOCK"),
        (&hub, "relay::COM7"),
        (&hub, "ssh-test::shell@2"),
    ]
    .into_iter()
    .enumerate()
    {
        let holder = SessionId::next();
        state
            .manager
            .acquire(port.into(), SerialConfig::default(), holder)
            .await
            .unwrap();
        let mut events = state.event_bus.subscribe();
        let mut notices = auth::subscribe_notices(state);
        let mut observed = String::new();
        for (i, name) in ["auto", "ask", "new"].into_iter().enumerate() {
            let input = json!({"port":port,"name":name,"submit":i!=2,"reason":"mock"});
            let reply = call(state, "A", "credential_request", input).await;
            clean(&reply.to_string());
            let result = if i == 0 {
                assert!(auth::pending(state).is_empty());
                reply
            } else {
                assert_eq!(reply["status"], "pending");
                assert_eq!(
                    reply["waiting_for"],
                    if i == 1 {
                        "confirmation"
                    } else {
                        "password_input"
                    }
                );
                let id = &reply["request_id"];
                assert_eq!(
                    call(state, "B", "credential_cancel", json!({"request_id":id})).await["status"],
                    "not_found"
                );
                assert!(state.manager.write(port.into(), "x".into()).await.is_err());
                if n == 1 {
                    assert!(peer.manager.write("COM7".into(), "x".into()).await.is_err());
                }
                let pending = auth::pending(state);
                clean(&format!("{pending:?}"));
                let version = pending[0]["id"].as_str().unwrap();
                if i == 1 {
                    auth::decide(state, version, "once").unwrap()
                } else {
                    let mut answer = json!({"password":secrets[n+2]});
                    if n == 2 {
                        answer["save_as"] = json!("saved")
                    }
                    interactive::answer(
                        state,
                        version,
                        "provide",
                        serde_json::from_value(answer).unwrap(),
                    )
                    .unwrap();
                }
                assert!(auth::decide(state, version, "once").is_err());
                call(
                    state,
                    "A",
                    "credential_status",
                    json!({"request_id":id,"wait_ms":5000}),
                )
                .await
            };
            match i {
                1 => assert_eq!(notices.try_recv().unwrap(), auth::Notice::ConfirmPassword),
                2 => assert_eq!(notices.try_recv().unwrap(), auth::Notice::ProvidePassword),
                _ => {}
            }
            assert!(matches!(
                notices.try_recv(),
                Err(tokio::sync::broadcast::error::TryRecvError::Empty)
            ));
            clean(&result.to_string());
            assert_eq!(result["status"], "applied", "{port} / {name}");
            let matches = state
                .manager
                .grep_buffer_bytes(port, b"ESG#".to_vec(), 3000)
                .await
                .unwrap();
            assert!(!matches.is_empty(), "prompt was not delivered at {port}");
            for (_, bytes) in matches {
                clean(&String::from_utf8_lossy(&bytes));
            }
            let text = call(
                state,
                "B",
                "serial_read",
                json!({"port":port,"timeout_ms":50}),
            )
            .await
            .to_string();
            clean(&text);
            assert!(
                text.contains("[redacted]") && text.contains("ESG#"),
                "missing filtered reply at {port}"
            );
            observed.push_str(&public_bytes(&mut events));
            clean(&observed);
            assert_eq!(observed.matches("ESG#").count(), i + 1, "{port} / {name}");
            assert_eq!(observed.matches("[redacted]").count(), i + 1);
            if n != 2 {
                let expected = format!(
                    "{}{}",
                    if i == 2 { &secrets[n + 2] } else { &secrets[i] },
                    if i == 2 { "" } else { "\n" }
                );
                let device = if n == 0 { &fake } else { &serial };
                assert!(device.writes.lock().unwrap()[i] == expected.as_bytes());
            }
        }
        if n == 1 {
            let downstream = public_bytes(&mut remote_events);
            clean(&downstream);
            assert_eq!(downstream.matches("[redacted]").count(), 3);
            clean(
                &String::from_utf8(peer.manager.drain_buffer("COM7", 10).await.unwrap()).unwrap(),
            );
        }
        if n == 0 {
            let private = edit(
                state,
                json!({"action":"save","name":"private","password":secrets[5],"purposes":["login"],"require_confirmation":false}),
            );
            let private_id = private["credentials"]
                .as_array()
                .unwrap()
                .iter()
                .find(|r| r["name"] == "private")
                .unwrap()["id"]
                .clone();
            let hidden = call(
                state,
                "A",
                "credential_request",
                json!({"port":port,"name":"private"}),
            )
            .await;
            assert_eq!(hidden["waiting_for"], "password_input");
            let version = auth::pending(state)[0]["id"].as_str().unwrap().to_string();
            assert!(interactive::answer(
                state,
                &version,
                "provide",
                serde_json::from_value(json!({"selected_id":private_id})).unwrap()
            )
            .is_err());
            assert_eq!(fake.writes.lock().unwrap().len(), 3);
            call(
                state,
                "A",
                "credential_cancel",
                json!({"request_id":hidden["request_id"]}),
            )
            .await;
            edit(state, json!({"action":"delete","id":private_id}));
            let prompt = call(
                state,
                "A",
                "credential_request",
                json!({"port":port,"name":"ask"}),
            )
            .await;
            let stale = auth::pending(state)[0]["id"].as_str().unwrap().to_owned();
            fake.echo(b"prompt changed");
            wait_for(|| auth::pending(state)[0]["id"] != stale).await;
            assert!(auth::decide(state, &stale, "once").is_err());
            let query = json!({"request_id":prompt["request_id"]});
            assert_eq!(
                call(state, "A", "credential_cancel", query).await["status"],
                "cancelled"
            );
            assert_eq!(fake.writes.lock().unwrap().len(), 3);
            grant_ownership::check(state.clone(),false).await;
            unverified_http(state, &secrets).await;
            clean(&public_bytes(&mut events));
        }
        let unnamed = call(state, "A", "credential_request", json!({"port":port})).await;
        assert_eq!(unnamed["waiting_for"], "password_input");
        assert_eq!(
            call(
                state,
                "A",
                "credential_cancel",
                json!({"request_id":unnamed["request_id"]})
            )
            .await["status"],
            "cancelled"
        );
        state.manager.release_all(holder).await;
    }
    // A legacy or cleartext link must not fall back to ordinary writes.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let mut plain = peer.clone();
    plain.runtime.instance_id = "legacy".into();
    tokio::spawn(async move {
        let _ = axum::serve(listener, ss_server::create_router(plain)).await;
    });
    hub.devices.update_registry(&[ss_core::RemoteDevice {
        mac: None,
        id: "legacy".into(),
        host: "127.0.0.1".into(),
        port,
        secure_port: None,
        verify_http: false,
        tls_only: false,
        nickname: None,
    }]);
    wait_for(|| hub.devices.device_states().iter().any(|d| d.online)).await;
    let holder = SessionId::next();
    hub.manager
        .acquire("legacy::COM7".into(), SerialConfig::default(), holder)
        .await
        .unwrap();
    let result = call(
        &hub,
        "A",
        "credential_request",
        json!({"port":"legacy::COM7","name":"auto"}),
    )
    .await;
    assert_eq!(result["status"], "unsupported_transport");
    assert_eq!(serial.writes.lock().unwrap().len(), 3);
    hub.manager.release_all(holder).await;
    let saved = call(&local, "A", "credential_list", json!({"query":"saved"})).await;
    assert_eq!(saved["credentials"][0]["require_confirmation"], true);
    assert_eq!(
        call(&hub, "A", "credential_list", json!({})).await["credentials"]
            .as_array()
            .unwrap()
            .len(),
        3
    );
    // A new physical connection can choose an existing password without persisting
    // an extra copy. Edits revoke a pending approval.
    let holder = SessionId::next();
    local
        .manager
        .acquire("MOCK".into(), SerialConfig::default(), holder)
        .await
        .unwrap();
    let catalog = edit(&local, json!({"action":"list"}));
    let selected = catalog["credentials"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["name"] == "saved")
        .unwrap();
    let reply = call(&local, "A", "credential_request", json!({"port":"MOCK"})).await;
    let id = auth::pending(&local)[0]["id"].as_str().unwrap().to_owned();
    interactive::answer(
        &local,
        &id,
        "provide",
        serde_json::from_value(json!({"selected_id": selected["id"]})).unwrap(),
    )
    .unwrap();
    let result = call(
        &local,
        "A",
        "credential_status",
        json!({"request_id":reply["request_id"],"wait_ms":3000}),
    )
    .await;
    assert_eq!(result["status"], "applied");
    assert!(fake.writes.lock().unwrap().last().unwrap() == format!("{}\n", secrets[4]).as_bytes());
    wait_for(|| fake.rx.lock().unwrap().is_empty()).await;
    let reply = call(
        &local,
        "A",
        "credential_request",
        json!({"port":"MOCK","name":"saved"}),
    )
    .await;
    edit(
        &local,
        json!({"action":"save","id":selected["id"],"name":"renamed","require_confirmation":false}),
    );
    assert_eq!(
        call(
            &local,
            "A",
            "credential_status",
            json!({"request_id":reply["request_id"]})
        )
        .await["status"],
        "revoked"
    );
    assert!(auth::pending(&local).is_empty());
    assert_eq!(
        call(
            &local,
            "A",
            "credential_request",
            json!({"port":"MOCK","name":"renamed"})
        )
        .await["status"],
        "applied"
    );
    edit(&local, json!({"action":"delete","id":selected["id"]}));
    assert_eq!(
        call(&local, "A", "credential_list", json!({"query":"renamed"})).await["credentials"],
        json!([])
    );
    local.manager.release_all(holder).await;
    for file in ["credentials.json", "credential-audit.jsonl"] {
        clean(&std::fs::read_to_string(dir.join(file)).unwrap());
    }
}

#[path = "common/mcp_client.rs"]
mod mcp_client;

async fn unverified_http(state: &AppState, secrets: &[String]) {
    use mcp_client::*;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    // Keep traffic on loopback but supply a remote peer to the production router.
    let peer: std::net::SocketAddr = "192.0.2.42:30001".parse().unwrap();
    let router = ss_server::create_router(state.clone())
        .layer(axum::Extension(axum::extract::ConnectInfo(peer)));
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let init = || async {
        let (_, headers, _) = initialize(addr).await;
        let session = session_id_of(&headers);
        post_mcp(
            addr,
            &[("Mcp-Session-Id", &session)],
            r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
        )
        .await;
        session
    };
    let a = init().await;
    let b = init().await;
    let invoke = |session: String, name: &'static str, args: Value| async move {
        let msg = json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":name,"arguments":args}});
        let (_, _, body) = post_mcp(addr, &[("Mcp-Session-Id", &session)], &msg.to_string()).await;
        assert!(secrets
            .iter()
            .all(|s| !String::from_utf8_lossy(&body).contains(s)));
        let result = first_message(&body);
        serde_json::from_str::<Value>(result["result"]["content"][0]["text"].as_str().unwrap())
            .unwrap()
    };
    let policy = |allow_list: bool, allow_auto: bool| {
        let value = json!({"allow_list":allow_list,"allow_auto":allow_auto});
        edit(state, json!({"action":"policy","unverified":value}));
        assert_eq!(edit(state, json!({"action":"list"}))["unverified"], value);
    };
    let list = || invoke(a.clone(), "credential_list", json!({}));
    let request = |name: &str| {
        invoke(
            a.clone(),
            "credential_request",
            json!({"port":"MOCK","name":name}),
        )
    };
    assert_eq!(list().await["status"], "denied");
    let pending = request("auto").await;
    assert_eq!(pending["waiting_for"], "user");
    assert_eq!(auth::pending(state)[0]["unverified"], true);
    let query = json!({"request_id":pending["request_id"]});
    for tool in ["credential_status", "credential_cancel"] {
        assert_eq!(
            invoke(b.clone(), tool, query.clone()).await["status"],
            "not_found"
        );
    }
    assert_eq!(
        invoke(a.clone(), "credential_status", query.clone()).await["status"],
        "pending"
    );
    policy(true, false);
    assert_eq!(
        invoke(a.clone(), "credential_status", query).await["status"],
        "revoked"
    );
    assert_eq!(list().await["credentials"].as_array().unwrap().len(), 2);
    for name in ["auto", "unknown"] {
        let result = request(name).await;
        assert_eq!(result["waiting_for"], "user");
        assert_eq!(auth::pending(state)[0]["missing"], name == "unknown");
        assert_eq!(
            invoke(
                a.clone(),
                "credential_cancel",
                json!({"request_id":result["request_id"]})
            )
            .await["status"],
            "cancelled"
        );
    }
    // Wait for all bytes of the previous simulated response before approving the next prompt.
    let wait_prompt = || async {
        let hits = state
            .manager
            .grep_buffer_bytes("MOCK", b"ESG#".to_vec(), 3000)
            .await
            .unwrap();
        assert!(!hits.is_empty());
        let output = state.manager.drain_buffer("MOCK", 10).await.unwrap();
        assert!(secrets
            .iter()
            .all(|s| !String::from_utf8_lossy(&output).contains(s)));
    };
    state.manager.drain_buffer("MOCK", 10).await.unwrap();
    policy(false, true);
    assert_eq!(list().await["status"], "denied");
    assert_eq!(request("auto").await["status"], "applied");
    wait_prompt().await;
    policy(true, true);
    assert!(list().await["credentials"].is_array());
    let result = request("ask").await;
    assert_eq!(result["status"], "pending");
    let id = auth::pending(state)[0]["id"].as_str().unwrap().to_owned();
    auth::decide(state, &id, "once").unwrap();
    assert_eq!(
        invoke(
            a.clone(),
            "credential_status",
            json!({"request_id":result["request_id"],"wait_ms":5000})
        )
        .await["status"],
        "applied"
    );
    wait_prompt().await;
    policy(false, false);
    server.abort();
}

#[path = "common/grant_ownership.rs"]
mod grant_ownership;
