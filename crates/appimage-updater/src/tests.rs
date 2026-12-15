use super::*;
use tempfile::tempdir;

const HEADER: &[u8] = b"\x7fELF\x02\x01\x01\x00AI\x02";

#[cfg(unix)]
#[test]
fn install_preserves_mode_and_existing_readers() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempdir()?;
    let path = dir.path().join("studio");
    fs::write(&path, HEADER)?;
    fs::set_permissions(&path, fs::Permissions::from_mode(0o750))?;
    let mut running = File::open(&path)?;
    let target = Target::lock(path.clone())?;
    let mut staged = NamedTempFile::new_in(dir.path())?;
    staged.write_all(b"new")?;
    target.install(staged)?;
    let mut original = Vec::new();
    running.read_to_end(&mut original)?;
    assert_eq!(original, HEADER);
    assert_eq!(fs::read(&path)?, b"new");
    assert_eq!(fs::metadata(path)?.permissions().mode() & 0o777, 0o750);
    Ok(())
}

#[test]
fn rejects_non_appimage_and_concurrent_updates() -> Result<()> {
    let dir = tempdir()?;
    let path = dir.path().join("studio");
    fs::write(&path, b"not an AppImage")?;
    assert!(Target::lock(path.clone()).is_err());
    fs::write(&path, HEADER)?;
    let target = Target::lock(path.clone())?;
    assert!(Target::lock(path.clone()).is_err());
    drop(target);
    assert_eq!(fs::read(path)?, HEADER);
    Ok(())
}

#[test]
fn check_only_uses_current_architecture_and_skips_download() -> Result<()> {
    let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
    let address = listener.local_addr()?;
    let key = format!("linux-{}-appimage", std::env::consts::ARCH);
    let server = std::thread::spawn(move || {
        for version in ["0.9.0", "1.0.0", "1.1.0"] {
            let (mut socket, _) = listener.accept().unwrap();
            let mut request = [0; 4096];
            let _ = socket.read(&mut request).unwrap();
            let body = serde_json::json!({
                "version": version,
                "platforms": { &key: { "url": "invalid", "signature": "invalid" } }
            });
            write!(socket, "HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n{body}").unwrap();
        }
    });
    let _ = rustls::crypto::ring::default_provider().install_default();
    let client = Client::builder().no_proxy().build()?;
    let mut cfg = config()?;
    cfg.endpoints = vec!["invalid".into(), format!("http://{address}")];
    let current = Version::new(1, 0, 0);
    for expected in [None, None, Some(Version::new(1, 1, 0))] {
        let result = fetch(&client, &cfg, &current, None)?;
        assert_eq!(
            result.map(|(v, file)| {
                assert!(file.is_none());
                v
            }),
            expected
        );
    }
    server.join().unwrap();
    Ok(())
}

#[test]
fn invalid_signature_leaves_old_file_and_no_temp_files() -> Result<()> {
    let dir = tempdir()?;
    let path = dir.path().join("studio");
    fs::write(&path, HEADER)?;
    let asset = Asset {
        url: String::new(),
        signature: "invalid".into(),
    };
    assert!(stage(
        dir.path(),
        &b"corrupt"[..],
        &config()?.pubkey,
        &asset,
        &Version::new(1, 0, 0)
    )
    .is_err());
    assert_eq!(fs::read(path)?, HEADER);
    assert_eq!(fs::read_dir(dir.path())?.count(), 1);
    Ok(())
}

// 离线验收：传入同一版本的 latest.json 和 AppImage，仅替换测试目录下的副本。
#[test]
#[ignore = "requires SS_TEST_MANIFEST and SS_TEST_APPIMAGE"]
fn signed_release() -> Result<()> {
    let dir = tempdir()?;
    let path = dir.path().join("studio");
    fs::write(&path, HEADER)?;
    let target = Target::lock(path.clone())?;
    let config = config()?;
    let manifest: Manifest =
        serde_json::from_reader(File::open(std::env::var("SS_TEST_MANIFEST")?)?)?;
    let asset = manifest.asset()?;
    let source = std::env::var("SS_TEST_APPIMAGE")?;
    let verify = |version: &Version, input: &mut dyn Read| {
        stage(dir.path(), input, &config.pubkey, asset, version)
    };
    assert!(verify(&manifest.version, &mut File::open(&source)?.take(4096)).is_err());
    assert!(verify(&Version::new(999, 0, 0), &mut File::open(&source)?).is_err());
    assert_eq!(fs::read_dir(dir.path())?.count(), 1);
    let staged = verify(&manifest.version, &mut File::open(&source)?)?;
    target.install(staged)?;
    assert_eq!(fs::metadata(path)?.len(), fs::metadata(source)?.len());
    Ok(())
}
