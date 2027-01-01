//! Offline verification for the release rehearsal. No download or installation.
use base64::{engine::general_purpose::STANDARD, Engine};
use minisign_verify::{PublicKey, Signature};
use std::{env, fs};

fn main() -> anyhow::Result<()> {
    let args: Vec<_> = env::args_os().collect();
    let decode = |i: usize| -> anyhow::Result<String> {
        Ok(String::from_utf8(STANDARD.decode(fs::read_to_string(&args[i])?.trim())?)?)
    };
    let key = PublicKey::decode(&decode(1)?)?;
    let sig = Signature::decode(&decode(2)?)?;
    key.verify(&fs::read(&args[3])?, &sig, false)?;
    Ok(())
}
