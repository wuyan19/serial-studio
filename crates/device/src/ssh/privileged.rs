//! Dedicated SSH exec. No PTY, no shared shell, no output forwarding.
use super::{session, vault, SshHostRecord};
use russh::ChannelMsg;
use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Action {
    SudoCheck,
    ServiceStatus,
    RestartService,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Operation {
    pub action: Action,
    #[serde(default)]
    pub service: Option<String>,
}

impl Operation {
    fn command(&self) -> Option<String> {
        match (&self.action, &self.service) {
            (Action::SudoCheck, None) => Some("/usr/bin/true".into()),
            (Action::ServiceStatus | Action::RestartService, Some(unit))
                if unit.len() <= 128
                    && unit.ends_with(".service")
                    && unit.starts_with(|c: char| c.is_ascii_alphanumeric())
                    && unit
                        .bytes()
                        .all(|c| c.is_ascii_alphanumeric() || b"_.@-".contains(&c)) =>
            {
                let verb = if self.action == Action::ServiceStatus {
                    "is-active"
                } else {
                    "restart"
                };
                Some(format!("/usr/bin/systemctl --no-pager {verb} -- {unit}"))
            }
            _ => None,
        }
    }
    pub fn valid(&self) -> bool {
        self.command().is_some()
    }
}

// Only return a closed set of labels. Never include server text in a tool result.
fn reason(data: &[u8], marker: &str) -> Option<&'static str> {
    let contains = |needle: &str| data.windows(needle.len()).any(|s| s == needle.as_bytes());
    if ["not in the sudoers", "not allowed to", "may not run sudo"]
        .iter()
        .any(|x| contains(x))
    {
        Some("sudo_denied")
    } else if ["a password is required", "password is required to run sudo"]
        .iter()
        .any(|x| contains(x))
    {
        Some("needs_setup")
    } else if [
        "Sorry, try again",
        "incorrect password",
        "Authentication failure",
        "Authentication failed",
        "认证失败",
        marker,
    ]
    .iter()
    .any(|x| contains(x))
    {
        Some("sudo_auth_failed")
    } else if contains("must have a tty") || contains("terminal is required") {
        Some("tty_required")
    } else {
        None
    }
}

pub async fn run(
    r: &SshHostRecord,
    fp: &str,
    op: &Operation,
    ssh: &super::SshManager,
) -> Result<(u32, Option<&'static str>), &'static str> {
    let command = op.command().ok_or("invalid_action")?;
    if vault::fingerprint(r).as_deref() != Ok(fp) {
        return Err("trust_changed");
    }
    // 锚定本次核验过的指纹:即便经找回地址拨号,主机密钥也必须与它一致
    let handle = session::connect(
        r,
        Some(fp.into()),
        ssh.recovery(),
        ssh.dial(&r.id, crate::discovery::Origin::Exec),
        crate::discovery::Origin::Exec,
    )
    .await
    .map_err(|_| "ssh_failed")?
    .0;
    let mut channel = handle
        .channel_open_session()
        .await
        .map_err(|_| "channel_failed")?;
    let marker = format!("SS-{}:", uuid::Uuid::new_v4());
    let mut secret = match &r.sudo {
        Some(binding) if binding.fingerprint != fp => return Err("trust_changed"),
        Some(binding) => Some(
            vault::registry()
                .and_then(|reg| reg.resolve_for(&binding.id, ss_credentials::Purpose::Sudo))
                .map_err(|_| "sudo_denied")?
                .into_protected(),
        ),
        None => vault::read(r, fp, "sudo").ok(),
    };
    let cmd = if secret.is_some() {
        format!("/usr/bin/sudo -k -S -p '{marker}' -- {command}")
    } else {
        format!("/usr/bin/sudo -k -n -- {command}")
    };
    channel
        .exec(true, cmd)
        .await
        .map_err(|_| "outcome_unknown")?;
    let mut matched = 0;
    let mut diagnostic = Zeroizing::new(Vec::with_capacity(4096));
    while let Some(msg) = channel.wait().await {
        match msg {
            ChannelMsg::ExtendedData { ext: 1, data } if secret.is_some() => {
                if !marker.as_bytes()[matched..].starts_with(&data) {
                    return Err("unexpected_prompt");
                }
                matched += data.len();
                if matched == marker.len() {
                    let mut line = Zeroizing::new(secret.take().unwrap().as_bytes().to_vec());
                    line.push(b'\n');
                    channel
                        .data(&line[..])
                        .await
                        .map_err(|_| "outcome_unknown")?;
                    channel.eof().await.map_err(|_| "outcome_unknown")?;
                }
            }
            ChannelMsg::ExtendedData { ext: 1, data } => {
                let count = (4096 - diagnostic.len()).min(data.len());
                diagnostic.extend_from_slice(&data[..count]);
            }
            ChannelMsg::ExitStatus { exit_status } => {
                let status = if exit_status == 0 {
                    None
                } else {
                    reason(&diagnostic, &marker)
                };
                return Ok((exit_status, status));
            }
            ChannelMsg::Failure => return Err("exec_failed"),
            _ => {}
        }
    }
    Err("outcome_unknown")
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn fixed_diagnostics() {
        assert_eq!(
            reason(b"Sorry, try again.", "PROMPT"),
            Some("sudo_auth_failed")
        );
        assert_eq!(
            reason(b"sudo: a password is required", "PROMPT"),
            Some("needs_setup")
        );
        assert_eq!(reason(b"unknown text", "PROMPT"), None);
    }
    #[test]
    fn only_single_literal_unit() {
        for unit in [
            "--help.service",
            "x;id.service",
            "a b.service",
            "a\n.service",
            "a*.service",
            "/etc/x.service",
            "$(id).service",
        ] {
            assert!(!Operation {
                action: Action::RestartService,
                service: Some(unit.into())
            }
            .valid());
        }
    }
}
