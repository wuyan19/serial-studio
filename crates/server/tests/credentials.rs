#![cfg(windows)]
use russh::{
    server::{self, Auth, Session},
    Channel, ChannelId,
};
use serde_json::{json, Value};
use ss_server::{
    auth,
    ssh::{self, SshAuthRecord, SshHostRecord},
    AppState,
};
use std::{sync::Arc, time::Duration};
use uuid::Uuid;

struct Fake {
    login: String,
    sudo: String,
}
impl server::Handler for Fake {
    type Error = russh::Error;
    async fn auth_publickey(
        &mut self,
        _: &str,
        _: &russh::keys::PublicKey,
    ) -> Result<Auth, Self::Error> {
        Ok(Auth::Accept)
    }
    async fn auth_password(&mut self, _: &str, password: &str) -> Result<Auth, Self::Error> {
        Ok(if password == self.login {
            Auth::Accept
        } else {
            Auth::Reject {
                proceed_with_methods: None,
                partial_success: false,
            }
        })
    }
    async fn channel_open_session(
        &mut self,
        _: Channel<server::Msg>,
        reply: server::ChannelOpenHandle,
        _: &mut Session,
    ) -> Result<(), Self::Error> {
        reply.accept().await;
        Ok(())
    }
    async fn exec_request(
        &mut self,
        id: ChannelId,
        data: &[u8],
        s: &mut Session,
    ) -> Result<(), Self::Error> {
        let cmd = std::str::from_utf8(data).unwrap();
        assert!(!cmd.contains(&self.sudo) && !cmd.contains(&self.login));
        let marker = cmd
            .strip_prefix("/usr/bin/sudo -k -S -p '")
            .unwrap()
            .strip_suffix("' -- /usr/bin/true")
            .unwrap();
        s.channel_success(id)?;
        for part in marker.as_bytes().chunks(4) {
            s.extended_data(id, 1, part.to_vec())?;
        }
        Ok(())
    }
    async fn data(
        &mut self,
        id: ChannelId,
        data: &[u8],
        s: &mut Session,
    ) -> Result<(), Self::Error> {
        assert!(data == format!("{}\n", self.sudo).as_bytes());
        // Deliberately echo the credential on both streams.
        s.data(id, data.to_vec())?;
        s.extended_data(id, 1, data.to_vec())?;
        s.exit_status_request(id, 0)?;
        s.close(id)?;
        Ok(())
    }
}

async fn call(state: &AppState, session: &str, name: &str, args: Value) -> Value {
    let message = json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":name,"arguments":args}});
    let result = ss_server::mcp::handle_request_with(Some(session), &message.to_string(), state)
        .await
        .unwrap();
    serde_json::from_str(result["result"]["content"][0]["text"].as_str().unwrap()).unwrap()
}

#[tokio::test]
async fn mixed_legacy_passwords_migrate_independently_and_retry() {
    let _lock = TEST_LOCK.lock().await;
    let dir = std::env::temp_dir().join(format!("ss-mixed-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    std::env::set_var("SERIAL_STUDIO_CONFIG_DIR", &dir);
    let file = dir.join("ssh_hosts.json");
    let first = Uuid::new_v4().to_string();
    let pending = Uuid::new_v4().to_string();
    let host = |id: &str, password: &str| json!({
        "id": id, "host": id, "port": 22, "username": "test",
        "auth": {"type": "password", "password": password}
    });
    let legacy = [host("ready", &first), host("pending", &pending), host("empty", "")];
    std::fs::write(&file, serde_json::to_vec(&legacy).unwrap()).unwrap();
    ssh::store::remember_fingerprint("ready", 22, "SHA256:first").unwrap();
    let state = ss_server::create_state();
    let mut saved = state.ssh.registry_snapshot();
    assert!(matches!(saved[0].auth, SshAuthRecord::Shared { .. }));
    assert!(matches!(&saved[1].auth, SshAuthRecord::Password { password } if password.is_empty()));
    assert!(!serde_json::to_string(&saved).unwrap().contains(&pending));
    let mut changed = saved.clone();
    changed[1].username = "other".into();
    assert!(ssh::managed::save(&state.ssh, changed, true, None).is_err());
    saved[0].nickname = Some("renamed".into());
    ssh::managed::save(&state.ssh, saved.clone(), true, None).unwrap();
    assert!(state.ssh.set_ssh_alias("ready", "shell", Some("alias".into())).unwrap());
    saved = state.ssh.registry_snapshot();
    let disk = std::fs::read_to_string(&file).unwrap();
    assert!(!disk.contains(&first) && disk.contains(&pending));
    ssh::store::remember_fingerprint("pending", 22, "SHA256:second").unwrap();
    let retried = ss_server::create_state().ssh.registry_snapshot();
    assert_eq!(retried[0], saved[0]);
    let reg = ss_credentials::Registry::new(dir.clone());
    assert_eq!(reg.list().unwrap().len(), 2);
    for (r, expected) in retried.iter().zip([first, pending]) {
        let SshAuthRecord::Shared { credential_id, .. } = &r.auth else { panic!() };
        let secret = reg.resolve_for(credential_id, ss_credentials::Purpose::Login).unwrap();
        assert!(secret.into_protected().as_str() == expected);
        assert!(!std::fs::read_to_string(&file).unwrap().contains(&expected));
        reg.delete(credential_id).unwrap();
    }
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn vault_migration_approval_and_echo_isolation() {
    let _lock = TEST_LOCK.lock().await;
    let dir = std::env::temp_dir().join(format!("ss-vault-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    std::env::set_var("SERIAL_STUDIO_CONFIG_DIR", &dir);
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
    let login = Uuid::new_v4().to_string();
    let sudo = Uuid::new_v4().to_string();
    let server = Fake {
        login: login.clone(),
        sudo: sudo.clone(),
    };
    tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        server::run_stream(config, socket, server)
            .await
            .unwrap()
            .await
            .unwrap();
    });
    let record:SshHostRecord=serde_json::from_value(json!({"id":"device","host":"127.0.0.1","port":port,"username":"test","auth":{"type":"password","password":login},"endpoints":[{"name":"shell","type":"shell"}]})).unwrap();
    let file = dir.join("ssh_hosts.json");
    std::fs::write(&file, serde_json::to_vec(&[&record]).unwrap()).unwrap();
    ssh::store::remember_fingerprint(&record.host, port, &fp).unwrap();
    assert!(ssh::vault::set_sudo(&record, "wrong", Some(sudo.clone())).is_err());
    ssh::vault::set_sudo(&record, &fp, Some(sudo.clone())).unwrap();
    let state = ss_server::create_state();
    let saved = state.ssh.registry_snapshot();
    assert!(matches!(saved[0].auth, SshAuthRecord::Shared { .. }));
    assert!(saved[0].sudo.is_some());
    assert!(!format!("{record:?}").contains(&login));
    let global = ss_credentials::Registry::new(dir.clone());
    let rows = global.list().unwrap();
    assert_eq!(rows.len(), 2);
    let public = serde_json::to_string(&ssh::managed::summary(saved.clone())).unwrap();
    assert!(!public.contains(&login) && !public.contains(&sudo));
    for row in &rows {
        assert!(!public.contains(&row.id));
        assert!(global.resolve(row).is_err());
        assert_eq!(row.purposes.len(), 1);
        let edit = serde_json::from_value(json!({"action":"delete","id":row.id})).unwrap();
        assert!(ss_server::interactive::manage(&state, edit).is_err());
    }
    let visible = call(&state, "A", "credential_list", json!({})).await;
    assert_eq!(visible["credentials"], json!([]));
    ssh::managed::save(&state.ssh, saved.clone(), true, None).unwrap();
    assert_eq!(saved, state.ssh.registry_snapshot());
    assert!(ssh::managed::save(&state.ssh, saved.clone(), false, None).is_err());
    assert!(ssh::managed::save(&state.ssh, vec![record.clone()], true, Some("wrong")).is_err());
    let mut copy = saved.clone();
    copy[0].username = "other".into();
    assert!(ssh::managed::save(&state.ssh, copy, true, None).is_err());
    assert_eq!(saved, state.ssh.registry_snapshot());
    let mut wrong = saved.clone();
    if let SshAuthRecord::Shared { credential_id, .. } = &mut wrong[0].auth {
        *credential_id = saved[0].sudo.as_ref().unwrap().id.clone();
    }
    assert!(ssh::managed::save(&state.ssh, wrong, true, Some(&fp)).is_err());
    grant_ownership::check(state.clone(),true).await;
    let args = json!({"port":"device::shell","action":"sudo_check"});
    let mut spoof = args.clone();
    spoof["token"] = json!("attacker");
    assert_eq!(
        call(&state, "A", "auth_run", spoof).await["status"],
        "invalid_action"
    );
    let reply = call(&state, "A", "auth_run", args.clone()).await;
    assert_eq!(reply["status"], "approval_required");
    let id = reply["request_id"].as_str().unwrap();
    let query = json!({"request_id":id});
    assert_eq!(
        call(&state, "B", "auth_status", query.clone()).await["status"],
        "not_found"
    );
    assert_eq!(
        call(&state, "A", "auth_run", args).await["status"],
        "rate_limited"
    );
    assert!(auth::decide(&state, id, "timed").is_err());
    let ui = auth::pending(&state);
    auth::decide(&state, id, "once").unwrap();
    assert!(auth::decide(&state, id, "once").is_err());
    let result = tokio::time::timeout(Duration::from_secs(8), async {
        loop {
            let v = call(&state, "A", "auth_status", query.clone()).await;
            if v["status"] != "running" {
                break v;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .unwrap();
    let output = format!("{ui:?} {reply} {result}");
    for secret in [&login, &sudo] {
        assert!(!output.contains(secret));
        for path in [
            &file,
            &dir.join("credential-audit.jsonl"),
            &dir.join("credentials.json"),
        ] {
            assert!(!std::fs::read_to_string(path).unwrap().contains(secret));
        }
    }
    assert!(state.manager.list_open_ports().await.is_empty());
    // One UUID may serve two explicitly granted purposes without changing MCP visibility.
    let shared = rows
        .iter()
        .find(|r| r.purposes.contains(&ss_credentials::Purpose::Login))
        .unwrap();
    let edit = serde_json::from_value(
        json!({"action":"save","id":shared.id,"name":shared.name,"purposes":["login","sudo"]}),
    )
    .unwrap();
    ss_server::interactive::manage(&state, edit).unwrap();
    let mut linked = saved.clone();
    linked[0].sudo.as_mut().unwrap().id = shared.id.clone();
    ssh::managed::save(&state.ssh, linked, true, Some(&fp)).unwrap();
    assert_eq!(
        ssh::managed::references(&state.ssh)
            .iter()
            .filter(|(id, _, _, host_id)| id == &shared.id && host_id == "device")
            .count(),
        2
    );
    assert_eq!(
        call(&state, "A", "credential_list", json!({})).await["credentials"],
        json!([])
    );
    let mut replacement = record.clone();
    let new_secret = Uuid::new_v4().to_string();
    replacement.auth = SshAuthRecord::Password {
        password: new_secret.clone(),
    };
    ssh::managed::save(&state.ssh, vec![replacement], true, Some(&fp)).unwrap();
    assert_ne!(saved, state.ssh.registry_snapshot());
    assert!(!std::fs::read_to_string(&file)
        .unwrap()
        .contains(&new_secret));
    // Use an independent broker so replay throttling cannot mask trust revocation.
    let other = ss_server::create_state();
    let request = call(
        &other,
        "B",
        "auth_run",
        json!({"port":"device::shell","action":"sudo_check"}),
    )
    .await;
    ssh::store::remember_fingerprint(&record.host, port, "changed").unwrap();
    assert!(auth::decide(&other, request["request_id"].as_str().unwrap(), "once").is_err());
    assert!(auth::pending(&other).is_empty());
    ssh::store::remember_fingerprint(&record.host, port, &fp).unwrap();
    ssh::managed::save(&state.ssh, vec![], true, None).unwrap();
    assert!(!ssh::vault::sudo_configured(&record));
    for row in global.list().unwrap() {
        global.delete(&row.id).unwrap();
    }
    assert_eq!(result["status"], "succeeded");
}

#[tokio::test]
#[ignore = "requires an existing trusted endpoint and a local SSH Config alias"]
async fn live_config_login() {
    let _lock = TEST_LOCK.lock().await;
    let name = std::env::var("SS_TEST_LOCAL_HOST").unwrap();
    let alias = std::env::var("SS_TEST_ALIAS").unwrap();
    let mut record = ssh::store::load()
        .into_iter()
        .find(|h| {
            h.host == name
                && matches!(
                    h.auth,
                    SshAuthRecord::Key { .. } | SshAuthRecord::Config { .. }
                )
        })
        .expect("missing trusted key endpoint");
    let fp = ssh::store::known_fingerprint(&record.host, record.port).expect("missing trusted pin");
    assert!(ssh::profile::aliases().unwrap().contains(&alias));
    ssh::profile::checked(&alias, &record)
        .expect("SSH Config target differs from registered endpoint");
    let dir = std::env::temp_dir().join(format!("ss-live-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    std::env::set_var("SERIAL_STUDIO_CONFIG_DIR", &dir);
    record.id = Uuid::new_v4().to_string();
    record.sudo = None;
    ssh::store::remember_fingerprint(&record.host, record.port, &fp).unwrap();
    for auth in [
        match &record.auth {
            SshAuthRecord::Key { .. } => record.auth.clone(),
            _ => SshAuthRecord::Key {
                key_path: std::env::home_dir()
                    .unwrap()
                    .join(".ssh/id_ed25519")
                    .to_string_lossy()
                    .into_owned(),
            },
        },
        SshAuthRecord::Auto {
            keys: vec![],
            identities_only: false,
        },
        SshAuthRecord::Config { alias },
    ] {
        record.auth = auth;
        let label = ssh::auth_label_of(&record.auth);
        let now = std::time::Instant::now();
        if ssh::session::test_connection(record.clone(), &ss_server::discovery::Recovery::local()).await.is_err() {
            panic!("trusted {label} login failed")
        }
        println!("verified {label} login {} ms", now.elapsed().as_millis());
    }
    let state = ss_server::create_state();
    ssh::managed::save(&state.ssh, vec![record.clone()], true, None).unwrap();
    let port = format!("{}::shell", record.id);
    ss_server::remotes_store::save(&[serde_json::from_value(
        json!({"id":"fixture","host":name,"port":18700}),
    )
    .unwrap()])
    .unwrap();
    let device = ss_server::device_links::Device {
        id: Uuid::new_v4().to_string(),
        name: "Eddie".into(),
        primary_host: Some(name),
        alternate_hosts: vec![],
        members: vec![format!("ssh:{}", record.id), "service:fixture".into()],
    };
    let mut wrong = device.clone();
    wrong.primary_host = Some("elsewhere.invalid".into());
    assert!(ss_server::device_links::save(vec![wrong]).is_err());
    ss_server::device_links::save(vec![device.clone()]).unwrap();
    assert_eq!(ss_server::device_links::load().unwrap(), vec![device]);
    for tool in ["port_open", "port_close"] {
        if tool == "port_close" {
            // Detaching the still-open connection must preserve the existing route.
            ss_server::device_links::save(vec![]).unwrap();
        }
        let msg = json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":tool,"arguments":{"port":port}}});
        let r = ss_server::mcp::handle_request_with(Some("live"), &msg.to_string(), &state)
            .await
            .unwrap();
        assert!(r["result"]["isError"] != true && r["error"].is_null());
        assert_eq!(
            state.manager.list_open_ports().await.len(),
            usize::from(tool == "port_open")
        );
    }
    println!("MCP config endpoint opened and closed");
    std::fs::remove_dir_all(dir).unwrap();
}
#[tokio::test]
async fn encrypted_identity_uses_only_key_passphrase() {
    use russh::keys::{
        ssh_key::{Algorithm, HashAlg, LineEnding},
        PrivateKey,
    };
    use ss_credentials::{Purpose, Registry, SensitiveInput};
    let _lock = TEST_LOCK.lock().await;
    let dir = std::env::temp_dir().join(format!("ss-identity-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    std::env::set_var("SERIAL_STUDIO_CONFIG_DIR", &dir);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let key = PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519).unwrap();
    let fp = key.public_key().fingerprint(HashAlg::Sha256).to_string();
    let config = Arc::new(server::Config {
        keys: vec![key],
        ..Default::default()
    });
    tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        let _ = server::run_stream(
            config,
            socket,
            Fake {
                login: String::new(),
                sudo: String::new(),
            },
        )
        .await
        .unwrap()
        .await;
    });
    let key_path = dir.join("identity");
    let pass = Uuid::new_v4().to_string();
    PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519)
        .unwrap()
        .encrypt(&mut rand::rng(), pass.as_bytes())
        .unwrap()
        .write_openssh_file(&key_path, LineEnding::LF)
        .unwrap();
    let registry = Registry::new(dir.clone());
    let secret = SensitiveInput::new(pass.clone()).unwrap();
    let row = registry
        .save_for(
            None,
            "test".into(),
            String::new(),
            true,
            Some(&secret),
            Some(vec![Purpose::KeyPassphrase]),
        )
        .unwrap();
    let state = ss_server::create_state();
    let host:SshHostRecord=serde_json::from_value(json!({"id":"lab","host":"127.0.0.1","port":port,"username":"demo","auth":{"type":"encrypted","keyPath":key_path,"credentialId":row.id}})).unwrap();
    ssh::managed::save(&state.ssh, vec![host], true, Some(&fp)).unwrap();
    let saved = state.ssh.registry_snapshot().remove(0);
    let result = ssh::session::test_connection(saved, &ss_server::discovery::Recovery::local()).await;
    let list = call(&state, "a", "credential_list", json!({})).await;
    assert_eq!(list["credentials"], json!([]));
    assert!(!std::fs::read_to_string(dir.join("ssh_hosts.json"))
        .unwrap()
        .contains(&pass));
    registry.delete(&row.id).unwrap();
    std::fs::remove_dir_all(dir).unwrap();
    assert!(result.is_ok());
}
#[tokio::test]
async fn draft_login_requires_matching_confirmation_and_leaves_no_binding() {
    use ss_credentials::{Purpose, Registry, SensitiveInput};
    use ssh::managed::test_draft;

    let _lock = TEST_LOCK.lock().await;
    let dir = std::env::temp_dir().join(format!("ss-draft-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    std::env::set_var("SERIAL_STUDIO_CONFIG_DIR", &dir);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let key = russh::keys::PrivateKey::random(
        &mut rand::rng(),
        russh::keys::ssh_key::Algorithm::Ed25519,
    ).unwrap();
    let fp = key.public_key().fingerprint(russh::keys::ssh_key::HashAlg::Sha256).to_string();
    let config = Arc::new(server::Config { keys: vec![key], ..Default::default() });
    let login = Uuid::new_v4().to_string();
    let registry = Registry::new(dir.clone());
    let row = registry.save_for(
        None, "draft".into(), String::new(), true,
        Some(&SensitiveInput::new(login.clone()).unwrap()), Some(vec![Purpose::Login]),
    ).unwrap();
    let server = tokio::spawn(async move {
        while let Ok((socket, _)) = listener.accept().await {
            let fake = Fake { login: login.clone(), sudo: String::new() };
            if let Ok(running) = server::run_stream(config.clone(), socket, fake).await {
                let _ = running.await;
            }
        }
    });
    let manager = ssh::SshManager::empty();
    let mut draft: SshHostRecord = serde_json::from_value(json!({
        "id":"", "host":"127.0.0.1", "port":port, "username":"test",
        "auth":{"type":"shared", "credentialId":row.id, "fingerprint":fp}
    })).unwrap();
    let pending = test_draft(&manager, draft.clone(), None).await.unwrap();
    assert_eq!(pending.as_ref(), Some(&fp));
    assert!(test_draft(&manager, draft.clone(), Some("wrong".into())).await.is_err());
    assert_eq!(test_draft(&manager, draft.clone(), pending).await.unwrap(), None);
    assert!(ssh::store::known_fingerprint(&draft.host, port).is_none());
    assert!(!dir.join("ssh_hosts.json").exists());
    assert!(manager.registry_snapshot().is_empty());
    ssh::store::remember_fingerprint(&draft.host, port, "changed").unwrap();
    assert!(test_draft(&manager, draft.clone(), Some(fp)).await.is_err());
    draft.auth = SshAuthRecord::Password { password: String::new() };
    assert!(test_draft(&manager, draft, None).await.is_err());
    server.abort();
    registry.delete(&row.id).unwrap();
    std::fs::remove_dir_all(dir).unwrap();
}

static TEST_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[tokio::test]
#[ignore = "run separately with SS_TEST_LOCAL_HOST and a trusted key endpoint"]
async fn live_mcp_sudo_check() {
    let _lock = TEST_LOCK.lock().await;
    let name = std::env::var("SS_TEST_LOCAL_HOST").unwrap();
    let mut host = ssh::store::load()
        .into_iter()
        .find(|r| r.host == name && matches!(r.auth, SshAuthRecord::Key { .. }))
        .expect("missing SSH key endpoint");
    let fp = ssh::store::known_fingerprint(&host.host, host.port).expect("untrusted endpoint");
    // Unique binding prevents any read of an existing sudo password.
    host.id = Uuid::new_v4().to_string();
    let dir = std::env::temp_dir().join(format!("ss-mcp-live-{}", host.id));
    std::env::set_var("SERIAL_STUDIO_CONFIG_DIR", &dir);
    ssh::store::remember_fingerprint(&host.host, host.port, &fp).unwrap();
    let state = ss_server::create_state();
    state.ssh.update_registry(vec![host.clone()]);
    let port = format!("{}::shell", host.id);
    let open = serde_json::json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"port_open","arguments":{"port":port}}});
    let reply = ss_server::mcp::handle_request_with(Some("live"), &open.to_string(), &state)
        .await
        .unwrap();
    assert_ne!(reply["result"]["isError"], true);
    assert_eq!(state.manager.list_open_ports().await.len(), 1);
    println!("MCP port_open authenticated with trusted SSH key");
    let mut close = open;
    close["params"]["name"] = json!("port_close");
    ss_server::mcp::handle_request_with(Some("live"), &close.to_string(), &state)
        .await
        .unwrap();
    assert!(state.manager.list_open_ports().await.is_empty());
    let interactive = std::env::var("SS_TEST_NATIVE_PROMPT").as_deref() == Ok("1");
    let guard = interactive.then(|| {
        let secret = prompt(&host);
        let guard = ssh::vault::temporary_sudo(&host, &fp, &secret).unwrap();
        assert!(ssh::vault::sudo_configured(&host));
        guard
    });
    let actions = call(&state, "live", "auth_actions", json!({"port":port})).await;
    assert!(actions["actions"].is_array());
    let reply = call(
        &state,
        "live",
        "auth_run",
        json!({"port":port,"action":"sudo_check"}),
    )
    .await;
    assert_eq!(reply["status"], "approval_required");
    let id = reply["request_id"].as_str().unwrap();
    auth::decide(&state, id, "once").unwrap();
    loop {
        let value = call(&state, "live", "auth_status", json!({"request_id":id})).await;
        if value["status"] != "running" {
            drop(guard);
            assert!(!ssh::vault::sudo_configured(&host));
            println!(
                "Temporary binding absent after cleanup, status={}, exit_code={}",
                value["status"], value["exit_code"]
            );
            if interactive {
                assert_eq!(value["status"], "succeeded");
            }
            assert!(value["exit_code"].is_u64());
            assert_eq!(value.as_object().unwrap().len(), 3);
            println!(
                "MCP approved sudo_check, exit_code={}, no stdout/stderr",
                value["exit_code"]
            );
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

fn prompt(host: &SshHostRecord) -> zeroize::Zeroizing<String> {
    use windows_sys::Win32::Security::Credentials::*;
    use zeroize::Zeroizing;
    let wide = |s: &str| s.encode_utf16().chain([0]).collect::<Vec<_>>();
    let title = wide("Serial Studio · 单次 sudo 验证");
    let text = wide(&format!(
        "{}@{} 仅验证 sudo /usr/bin/true。临时凭据将在测试后删除。",
        host.username, host.host
    ));
    let target = wide(&host.host);
    let info = CREDUI_INFOW {
        cbSize: std::mem::size_of::<CREDUI_INFOW>() as u32,
        pszCaptionText: title.as_ptr(),
        pszMessageText: text.as_ptr(),
        ..Default::default()
    };
    let mut user = wide(&host.username);
    user.resize(514, 0);
    let mut secret = Zeroizing::new(vec![0u16; 257]);
    let mut save = 0;
    println!("Waiting for native Windows credential dialog");
    // WinCred writes only into the live, bounded buffers. Never print input or pass via argv.
    let code = unsafe {
        CredUIPromptForCredentialsW(
            &info,
            target.as_ptr(),
            std::ptr::null(),
            0,
            user.as_mut_ptr(),
            user.len() as u32,
            secret.as_mut_ptr(),
            secret.len() as u32,
            &mut save,
            CREDUI_FLAGS_GENERIC_CREDENTIALS
                | CREDUI_FLAGS_ALWAYS_SHOW_UI
                | CREDUI_FLAGS_DO_NOT_PERSIST,
        )
    };
    assert_eq!(
        code, 0,
        "Windows credential prompt cancelled or unavailable"
    );
    let len = secret.iter().position(|x| *x == 0).unwrap();
    Zeroizing::new(String::from_utf16(&secret[..len]).expect("invalid input encoding"))
}

#[path = "common/grant_ownership.rs"]
mod grant_ownership;
#[path = "common/mcp_client.rs"]
mod mcp_client;
