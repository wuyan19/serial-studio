//! Linux AppImage 更新，不初始化 Tauri 或图形环境。
use anyhow::{bail, ensure, Context, Result};
use base64::{engine::general_purpose::STANDARD, Engine};
use minisign_verify::{PublicKey, Signature};
use reqwest::blocking::Client;
use semver::Version;
use serde::Deserialize;
use std::{
    collections::HashMap,
    fs::{self, File},
    io::{Read, Write},
    path::{Path, PathBuf},
    time::Duration,
};
use tempfile::NamedTempFile;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Check,
    Install,
    Auto,
}

#[derive(Deserialize)]
struct Config {
    endpoints: Vec<String>,
    pubkey: String,
}

#[derive(Deserialize)]
struct Manifest {
    version: Version,
    platforms: HashMap<String, Asset>,
}

#[derive(Deserialize)]
struct Asset {
    url: String,
    signature: String,
}

fn config() -> Result<Config> {
    let mut root: serde_json::Value =
        serde_json::from_str(include_str!("../../tauri-app/tauri.conf.json"))?;
    Ok(serde_json::from_value(root["plugins"]["updater"].take())?)
}

fn decode(value: &str) -> Result<String> {
    Ok(String::from_utf8(STANDARD.decode(value.trim())?)?)
}

impl Manifest {
    fn asset(&self) -> Result<&Asset> {
        let key = format!("linux-{}", std::env::consts::ARCH);
        self.platforms
            .get(&format!("{key}-appimage"))
            .or_else(|| self.platforms.get(&key))
            .with_context(|| format!("没有适用于 {key} 的 AppImage"))
    }
}

fn get(client: &Client, url: &str, seconds: u64) -> Result<impl Read> {
    Ok(client
        .get(url)
        .timeout(Duration::from_secs(seconds))
        .send()?
        .error_for_status()?)
}

// 主站清单或下载失败时再试镜像。镜像滞后时不能把下载失败误报为已是最新版。
fn fetch(
    client: &Client,
    config: &Config,
    current: &Version,
    dir: Option<&Path>,
) -> Result<Option<(Version, Option<NamedTempFile>)>> {
    let mut newest = current.clone();
    let mut errors = Vec::new();
    for endpoint in &config.endpoints {
        let mut attempt = || -> Result<_> {
            let manifest: Manifest =
                serde_json::from_reader(get(client, endpoint, 20)?.take(1024 * 1024))?;
            if manifest.version.cmp_precedence(current).is_le() {
                ensure!(&newest == current, "镜像清单已过期");
                return Ok(None);
            }
            ensure!(manifest.version >= newest, "镜像清单已过期");
            newest = manifest.version.clone();
            let asset = manifest.asset()?;
            let file = if let Some(dir) = dir {
                eprintln!("正在下载 v{} …", manifest.version);
                let data = get(client, &asset.url, 300)?;
                Some(stage(dir, data, &config.pubkey, asset, &manifest.version)?)
            } else {
                None
            };
            Ok(Some((manifest.version, file)))
        };
        match attempt() {
            Ok(result) => return Ok(result),
            Err(err) => errors.push(format!("{endpoint}: {err:#}")),
        }
    }
    bail!("无法取得更新：{}", errors.join("\n"))
}

fn stage(
    dir: &Path,
    mut data: impl Read,
    key: &str,
    asset: &Asset,
    version: &Version,
) -> Result<NamedTempFile> {
    let key = PublicKey::decode(&decode(key)?)?;
    let signature = Signature::decode(&decode(&asset.signature)?)?;
    let mut verifier = key.verify_stream(&signature)?;
    let mut file = NamedTempFile::new_in(dir)?;
    let mut buf = [0u8; 65536];
    let mut size = 0u64;
    loop {
        let n = data.read(&mut buf)?;
        if n == 0 {
            break;
        }
        size += n as u64;
        ensure!(size <= 512 * 1024 * 1024, "更新包过大");
        verifier.update(&buf[..n]);
        file.write_all(&buf[..n])?;
    }
    verifier.finalize().context("AppImage 签名校验失败")?;
    // Tauri 的可信注释也在签名范围内，防止用旧包或其他平台的签名包冒充新版。
    let arch = match std::env::consts::ARCH {
        "x86_64" => "amd64",
        "aarch64" => "aarch64",
        other => other,
    };
    let expected = format!("file:Serial Studio_{version}_{arch}.AppImage");
    let comment = signature.trusted_comment();
    ensure!(
        comment.split('\t').any(|s| s == expected)
            && comment
                .split('\t')
                .any(|s| s == format!("version:{version}")),
        "签名中的平台或版本不匹配"
    );
    file.as_file().sync_all()?;
    Ok(file)
}

pub fn run(mode: Mode) -> Result<()> {
    let current = Version::parse(env!("CARGO_PKG_VERSION"))?;
    let _ = rustls::crypto::ring::default_provider().install_default();
    let client = Client::builder()
        .https_only(true)
        .user_agent(format!("serial-studio/{current}"))
        .connect_timeout(Duration::from_secs(10))
        .build()?;
    let target = if mode == Mode::Check {
        None
    } else {
        Some(Target::open()?)
    };
    let dir = target.as_ref().and_then(|t| t.path.parent());
    let Some((version, file)) = fetch(&client, &config()?, &current, dir)? else {
        println!("当前版本 v{current}，没有可用更新");
        return Ok(());
    };
    println!("可用更新：v{current} → v{version}");
    if let (Some(target), Some(file)) = (target, file) {
        let path = target.install(file)?;
        println!("已更新至 v{version}：{}", path.display());
        if mode == Mode::Auto {
            restart(&path)?;
        } else {
            println!("已运行的服务需重启后生效");
        }
    }
    Ok(())
}

struct Target {
    path: PathBuf,
    original: File,
}

impl Target {
    fn open() -> Result<Self> {
        let path = std::env::var_os("APPIMAGE").context("请直接运行 Linux AppImage 进行升级")?;
        Self::lock(fs::canonicalize(path)?)
    }

    fn lock(path: PathBuf) -> Result<Self> {
        let mut original = File::open(&path)?;
        original.try_lock().context("另一个更新任务正在运行")?;
        let mut header = [0; 11];
        original.read_exact(&mut header)?;
        ensure!(
            &header[..4] == b"\x7fELF" && &header[8..] == b"AI\x02",
            "当前文件不是 AppImage"
        );
        Ok(Self { path, original })
    }

    fn install(self, file: NamedTempFile) -> Result<PathBuf> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::{MetadataExt, PermissionsExt};
            let old = self.original.metadata()?;
            let now = fs::metadata(&self.path)?;
            ensure!(
                old.ino() == now.ino() && old.dev() == now.dev(),
                "更新期间原文件已被替换"
            );
            file.as_file()
                .set_permissions(fs::Permissions::from_mode(old.mode() & 0o777))?;
        }
        // Windows 测试环境不允许替换打开的文件。Linux 保持锁直到替换完成。
        #[cfg(windows)]
        drop(self.original);
        file.persist(&self.path).context("原地替换 AppImage 失败")?;
        Ok(self.path)
    }
}

#[cfg(unix)]
fn restart(path: &Path) -> Result<()> {
    use std::os::unix::process::CommandExt;
    // exec 保留 systemd 跟踪的 PID，去掉 --auto-update 避免循环检查。
    let err = std::process::Command::new(path)
        .arg("--no-gui")
        .env_remove("APPIMAGE")
        .env_remove("APPDIR")
        .exec();
    Err(err).context("启动新版失败")
}

#[cfg(not(unix))]
fn restart(_: &Path) -> Result<()> {
    bail!("仅支持 Linux AppImage")
}

#[cfg(test)]
mod tests;
