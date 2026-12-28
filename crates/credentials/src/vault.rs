use zeroize::Zeroizing;
const UNAVAILABLE: &str = "凭据不存在或系统凭据库不可用";
#[cfg(windows)]
mod backend {
    use super::*;
    use windows_sys::Win32::Security::Credentials::*;
    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain([0]).collect()
    }
    pub fn put(key: &str, value: &str, transient: bool) -> Result<(), String> {
        let mut name = wide(key);
        let mut user = wide("Serial Studio");
        let mut blob = Zeroizing::new(value.as_bytes().to_vec());
        let cred = CREDENTIALW {
            Type: CRED_TYPE_GENERIC,
            Persist: if transient {
                CRED_PERSIST_SESSION
            } else {
                CRED_PERSIST_LOCAL_MACHINE
            },
            TargetName: name.as_mut_ptr(),
            UserName: user.as_mut_ptr(),
            CredentialBlob: blob.as_mut_ptr(),
            CredentialBlobSize: blob.len() as u32,
            ..Default::default()
        };
        // All buffers outlive the synchronous call.
        if unsafe { CredWriteW(&cred, 0) } == 0 {
            Err(UNAVAILABLE.into())
        } else {
            Ok(())
        }
    }
    pub fn read(key: &str) -> Result<Zeroizing<String>, String> {
        optional(key)?.ok_or_else(|| UNAVAILABLE.into())
    }
    fn optional(key: &str) -> Result<Option<Zeroizing<String>>, String> {
        use zeroize::Zeroize;
        let mut ptr = std::ptr::null_mut();
        // CredRead owns a single allocation including the blob. Copy before freeing.
        unsafe {
            if CredReadW(wide(key).as_ptr(), CRED_TYPE_GENERIC, 0, &mut ptr) == 0 {
                if std::io::Error::last_os_error().raw_os_error() == Some(1168) {
                    return Ok(None);
                }
                return Err(UNAVAILABLE.into());
            }
            let c = &*ptr;
            let result = if c.CredentialBlobSize == 0 || c.CredentialBlob.is_null() {
                None
            } else {
                let bytes =
                    std::slice::from_raw_parts_mut(c.CredentialBlob, c.CredentialBlobSize as usize);
                let value = std::str::from_utf8(bytes)
                    .ok()
                    .map(|s| Zeroizing::new(s.to_owned()));
                bytes.zeroize();
                value
            };
            CredFree(ptr.cast());
            result.map(Some).ok_or_else(|| UNAVAILABLE.into())
        }
    }
    pub fn remove(key: &str) -> Result<(), String> {
        if unsafe { CredDeleteW(wide(key).as_ptr(), CRED_TYPE_GENERIC, 0) } != 0
            || std::io::Error::last_os_error().raw_os_error() == Some(1168)
        {
            Ok(())
        } else {
            Err(UNAVAILABLE.into())
        }
    }
}
#[cfg(not(windows))]
mod backend {
    use super::*;
    pub fn read(_: &str) -> Result<Zeroizing<String>, String> {
        Err(UNAVAILABLE.into())
    }
    pub fn put(_: &str, _: &str, _: bool) -> Result<(), String> {
        Err(UNAVAILABLE.into())
    }
    pub fn remove(_: &str) -> Result<(), String> {
        Err(UNAVAILABLE.into())
    }
}

pub use backend::{put, read, remove};
