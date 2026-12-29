//! Read-only OpenSSH subset. Never spawn ssh or evaluate commands.
use super::SshHostRecord;
use std::{
    fs,
    path::{Path, PathBuf},
};
#[derive(Default, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Profile {
    pub host: String,
    pub username: String,
    pub port: u16,
    pub keys: Vec<String>,
    pub identities_only: bool,
}
fn home() -> Result<PathBuf, String> {
    dirs::home_dir().ok_or_else(|| "找不到本机用户目录".into())
}
fn words(line: &str) -> Result<Vec<String>, String> {
    let mut out = vec![];
    let mut word = String::new();
    let mut quote = None;
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\\'
            && chars
                .peek()
                .is_some_and(|x| matches!(x, '"' | '\'' | ' ' | '#'))
        {
            word.push(chars.next().unwrap());
            continue;
        }
        if let Some(q) = quote {
            if c == q {
                quote = None
            } else {
                word.push(c)
            };
            continue;
        }
        if matches!(c, '"' | '\'') {
            quote = Some(c);
            continue;
        }
        if c == '#' && word.is_empty() {
            break;
        }
        if c.is_whitespace()
            || (c == '=' && (out.is_empty() || (out.len() == 1 && word.is_empty())))
        {
            if !word.is_empty() {
                out.push(std::mem::take(&mut word));
            }
        } else {
            word.push(c)
        }
    }
    if quote.is_some() {
        return Err("SSH Config 引号未闭合".into());
    }
    if !word.is_empty() {
        out.push(word)
    }
    Ok(out)
}
fn expand(home: &Path, raw: &str) -> Result<PathBuf, String> {
    if raw.contains(['%', '$'])
        || raw.starts_with('~') && !raw.starts_with("~/")
        || raw.starts_with("\\\\")
        || raw.starts_with("//")
    {
        return Err("SSH Config 不支持此路径展开".into());
    }
    Ok(if let Some(t) = raw.strip_prefix("~/") {
        home.join(t)
    } else {
        PathBuf::from(raw)
    })
}
#[derive(Default)]
struct Reader {
    names: Vec<String>,
    p: Profile,
    active: bool,
    found: bool,
    only: Option<bool>,
    files: usize,
    bytes: u64,
}
impl Reader {
    fn read(&mut self, home: &Path, file: &Path, alias: &str, depth: usize) -> Result<(), String> {
        self.files += 1;
        if depth > 12 || self.files > 128 {
            return Err("SSH Config Include 过深或文件过多".into());
        }
        let meta = fs::metadata(file).map_err(|_| "无法读取 ~/.ssh/config 或 Include 文件")?;
        self.bytes = self.bytes.saturating_add(meta.len());
        if !meta.is_file() || self.bytes > 2_097_152 {
            return Err("SSH Config 文件类型或大小无效".into());
        }
        let content = fs::read_to_string(file).map_err(|_| "请检查 SSH Config 文件编码")?;
        for line in content.trim_start_matches('\u{feff}').lines() {
            let fields = words(line)?;
            let Some((k, args)) = fields.split_first() else {
                continue;
            };
            let key = k.to_ascii_lowercase();
            let listing = alias.is_empty();
            if key == "host" {
                self.active = false;
                let mut excluded = false;
                for raw in args {
                    let neg = raw.starts_with('!');
                    let pat = raw.trim_start_matches('!');
                    if !neg && !pat.contains(['*', '?', '[']) {
                        if listing {
                            self.names.push(pat.to_string())
                        }
                        if pat.eq_ignore_ascii_case(alias) {
                            self.found = true;
                        }
                    }
                    if glob::Pattern::new(&pat.to_ascii_lowercase())
                        .map_err(|_| "Host 模式无效")?
                        .matches(&alias.to_ascii_lowercase())
                    {
                        if neg {
                            excluded = true
                        } else {
                            self.active = true
                        }
                    }
                }
                self.active &= !excluded;
                continue;
            }
            if key == "match" && !listing {
                return Err("暂不支持 Match，请使用手动配置".into());
            }
            if !listing && !self.active {
                continue;
            }
            if key == "include" {
                for path in args {
                    let p = home.join(".ssh").join(expand(home, path)?);
                    let pattern = p.to_str().ok_or("Include 路径无效")?;
                    if pattern.contains("**") {
                        return Err("不支持递归 Include 通配符".into());
                    }
                    for entry in glob::glob(pattern).map_err(|_| "Include 模式无效")? {
                        self.read(
                            home,
                            &entry.map_err(|_| "Include 文件不可读")?,
                            alias,
                            depth + 1,
                        )?;
                    }
                }
                continue;
            }
            if listing {
                continue;
            }
            let one = || {
                if args.len() == 1 {
                    Ok(args[0].clone())
                } else {
                    Err("SSH Config 参数数量无效")
                }
            };
            match key.as_str() {
                "hostname" if self.p.host.is_empty() => self.p.host = one()?,
                "user" if self.p.username.is_empty() => self.p.username = one()?,
                "port" if self.p.port == 0 => {
                    self.p.port = one()?.parse().map_err(|_| "SSH 端口无效")?;
                    if self.p.port == 0 {
                        return Err("SSH 端口无效".into());
                    }
                }
                "identityfile" => {
                    let p = expand(home, &one()?)?;
                    if !p.is_absolute() {
                        return Err("IdentityFile 需要绝对路径或 ~/ 路径".into());
                    }
                    self.p.keys.push(p.to_string_lossy().into_owned())
                }
                "identitiesonly" if self.only.is_none() => {
                    self.only = Some(match one()?.to_ascii_lowercase().as_str() {
                        "yes" => true,
                        "no" => false,
                        _ => return Err("IdentitiesOnly 参数无效".into()),
                    })
                }
                "hostname"
                | "user"
                | "port"
                | "identitiesonly"
                | "serveraliveinterval"
                | "serveralivecountmax"
                | "tcpkeepalive"
                | "loglevel"
                | "addkeystoagent"
                | "compression" => {}
                "proxyjump" | "proxycommand" => {
                    return Err("暂不支持 ProxyJump / ProxyCommand，已阻止直连".into())
                }
                _ => return Err("存在不支持的 SSH Config 指令，请改用手动配置".into()),
            }
        }
        Ok(())
    }
}
pub fn aliases() -> Result<Vec<String>, String> {
    let home = home()?;
    let mut reader = Reader::default();
    reader.read(&home, &home.join(".ssh/config"), "", 0)?;
    reader.names.sort();
    reader.names.dedup();
    Ok(reader.names)
}
fn load(home: &Path, alias: &str) -> Result<Profile, String> {
    if alias.is_empty() || alias.contains(['*', '?', '!', '[']) {
        return Err("请选择具体的 Host".into());
    }
    let mut reader = Reader {
        active: true,
        ..Default::default()
    };
    reader.read(home, &home.join(".ssh/config"), alias, 0)?;
    if !reader.found {
        return Err("SSH Config 中没有此 Host".into());
    }
    let mut p = reader.p;
    if p.host.is_empty() {
        p.host = alias.into()
    }
    if p.port == 0 {
        p.port = 22
    }
    if p.username.is_empty() {
        p.username = std::env::var(if cfg!(windows) { "USERNAME" } else { "USER" })
            .map_err(|_| "缺少 User")?
    }
    if p.host.contains(['%', '$']) || p.username.contains(['%', '$']) {
        return Err("不支持动态 HostName / User".into());
    }
    p.identities_only = reader.only.unwrap_or(false);
    Ok(p)
}
pub fn resolve(alias: &str) -> Result<Profile, String> {
    load(&home()?, alias)
}
pub fn checked(alias: &str, r: &SshHostRecord) -> Result<Profile, String> {
    let profile = resolve(alias)?;
    if profile.host != r.host || profile.port != r.port || profile.username != r.username {
        return Err("SSH Config 目标已变化，请重新编辑并确认设备".into());
    }
    Ok(profile)
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn includes_and_precedence() {
        let dir = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        let ssh = dir.join(".ssh");
        fs::create_dir_all(&ssh).unwrap();
        fs::write(
            ssh.join("config"),
            "Include *.conf\nHost * !other\n User default\n Port 23",
        )
        .unwrap();
        fs::write(ssh.join("a.conf"),"Host lab\n HostName=server.local\n User demo\n IdentityFile \"~/my key\"\n IdentitiesOnly yes\nHost other\n ProxyJump jump").unwrap();
        let p = load(&dir, "lab").unwrap();
        assert_eq!(
            (p.host.as_str(), p.username.as_str(), p.port),
            ("server.local", "demo", 23)
        );
        assert!(p.identities_only && p.keys[0].ends_with("my key"));
        assert!(load(&dir, "other").is_err());
        assert!(load(&dir, "missing").is_err());
        fs::write(ssh.join("config"), "Host lab\n Match exec bad").unwrap();
        assert!(load(&dir, "lab").is_err());
        fs::remove_dir_all(dir).unwrap();
    }
}
