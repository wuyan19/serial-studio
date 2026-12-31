//! 独立测试进程使用自己的注册表。仅连接本地回环 SSH 服务。
#[path = "common/discovery.rs"]
mod discovery;
use discovery::{candidate, discovered, recovery, MAC};
use russh::{
    keys::{
        ssh_key::{Algorithm, HashAlg, LineEnding},
        PrivateKey,
    },
    server::{self, Auth, Session},
    Channel,
};
use ss_server::ssh::{store, SshAuthRecord, SshHostRecord, SshManager};
use std::sync::Arc;

struct Local;
impl server::Handler for Local {
    type Error = russh::Error;
    async fn auth_publickey(
        &mut self,
        _: &str,
        _: &russh::keys::PublicKey,
    ) -> Result<Auth, Self::Error> {
        Ok(Auth::Accept)
    }
    async fn pty_request(
        &mut self,
        channel: russh::ChannelId,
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
        channel: russh::ChannelId,
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        session.channel_success(channel)?;
        Ok(())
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
}

#[tokio::test]
async fn authenticated_recovery_requires_explicit_current_confirmation() {
    let dir = std::env::temp_dir().join(format!("ss-recovered-{}", uuid::Uuid::new_v4()));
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
        while let Ok((socket, _)) = listener.accept().await {
            let config = config.clone();
            tokio::spawn(async move {
                let _ = server::run_stream(config, socket, Local)
                    .await
                    .unwrap()
                    .await;
            });
        }
    });
    let key_path = dir.join("identity");
    PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519)
        .unwrap()
        .write_openssh_file(&key_path, LineEnding::LF)
        .unwrap();
    let old = store::ensure_default_endpoints(SshHostRecord {
        id: "node".into(),
        host: "127.0.0.2".into(),
        port,
        nickname: Some("demo".into()),
        username: "user".into(),
        mac: Some(MAC.into()),
        sudo: None,
        allow_legacy_mac: false,
        auth: SshAuthRecord::Key {
            key_path: key_path.to_string_lossy().into_owned(),
        },
        endpoints: vec![],
    });
    store::save(&[old.clone()]).unwrap();
    store::remember_fingerprint(&old.host, port, &fp).unwrap();
    let found = discovered(&[candidate(1)]);
    found
        .foreign
        .lock()
        .unwrap()
        .push(old.host.parse().unwrap());
    let mgr = Arc::new(SshManager::from_registry().with_recovery(recovery(&found)));
    let mut rx = mgr.recovery().subscribe();
    mgr.test_connection(old.clone()).await.unwrap();
    let first = rx.try_recv().unwrap().save_token.unwrap();
    let manager = mgr.clone();
    let _terminal = tokio::task::spawn_blocking(move || {
        manager.open_blocking("node", "shell", &ss_core::SerialConfig::default())
    })
    .await
    .unwrap()
    .unwrap();
    let active = mgr.online_peer(&old.id, &old.host, port).await.unwrap();
    let token = rx.try_recv().unwrap().save_token.unwrap();
    assert!(mgr.save_recovered(&old.id, &first).is_err());
    assert_eq!(store::load(), vec![old.clone()]);
    let ip = "127.0.0.1";
    assert!(store::known_fingerprint(ip, port).is_none());
    store::remember_fingerprint(ip, port, "SHA256:other").unwrap();
    assert!(mgr
        .save_recovered(&old.id, &token)
        .unwrap_err()
        .contains("指纹"));
    assert_eq!(store::load(), vec![old.clone()]);
    assert_eq!(store::known_fingerprint(ip, port).unwrap(), "SHA256:other");
    // 清除本测试人为引入的冲突，恢复到只有原地址受信任的状态。
    std::fs::remove_file(dir.join("ssh_known_hosts.json")).unwrap();
    store::remember_fingerprint(&old.host, port, &fp).unwrap();
    mgr.save_recovered(&old.id, &token).unwrap();
    assert!(mgr.save_recovered(&old.id, &token).is_err());
    let mut expected = old.clone();
    expected.host = ip.into();
    assert_eq!(mgr.registry_snapshot(), vec![expected.clone()]);
    assert_eq!(store::load(), vec![expected.clone()]);
    assert_eq!(store::known_fingerprint(ip, port).unwrap(), fp);
    assert_eq!(store::known_fingerprint(&old.host, port).unwrap(), fp);
    assert_eq!(mgr.online_peer(&old.id, ip, port).await, Some(active));
    mgr.test_connection(expected).await.unwrap();
    assert!(rx.try_recv().is_err());
    std::fs::remove_dir_all(dir).unwrap();
}
