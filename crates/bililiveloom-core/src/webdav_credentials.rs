//! Windows Credential Manager access for immutable WebDAV credential versions.

#[cfg(windows)]
fn target_name(id: &str, base_url: &str, username: &str) -> Result<Vec<u16>, String> {
    let id = uuid::Uuid::parse_str(id).map_err(|_| "WebDAV 凭据引用无效")?;
    let binding = serde_json::to_vec(&(base_url.trim().trim_end_matches('/'), username.trim()))
        .map_err(|_| "无法生成 WebDAV 凭据标识")?;
    let digest = ring::digest::digest(&ring::digest::SHA256, &binding);
    let scope: String = digest.as_ref().iter().map(|byte| format!("{byte:02x}")).collect();
    Ok(format!("BiliLiveLoom/WebDAV/{id}/{scope}").encode_utf16().chain(Some(0)).collect())
}

#[cfg(windows)]
pub(crate) fn store(id: &str, base_url: &str, username: &str, password: &str) -> Result<(), String> {
    use windows_sys::Win32::Security::Credentials::*;
    let mut target = target_name(id, base_url, username)?;
    if password.is_empty() || password.len() > CRED_MAX_CREDENTIAL_BLOB_SIZE as usize
        || password.chars().any(char::is_control)
    {
        return Err("WebDAV 密码长度无效或包含控制字符".into());
    }
    let credential = CREDENTIALW {
        Type: CRED_TYPE_GENERIC,
        TargetName: target.as_mut_ptr(),
        CredentialBlobSize: password.len() as u32,
        CredentialBlob: password.as_ptr().cast_mut(),
        Persist: CRED_PERSIST_LOCAL_MACHINE,
        ..Default::default()
    };
    if unsafe { CredWriteW(&credential, 0) } == 0 {
        return Err(format!("无法保存 WebDAV 凭据：{}", std::io::Error::last_os_error()));
    }
    Ok(())
}

#[cfg(windows)]
pub(crate) fn read(id: &str, base_url: &str, username: &str) -> Result<String, String> {
    use windows_sys::Win32::Security::Credentials::*;
    let target = target_name(id, base_url, username)?;
    let mut credential = std::ptr::null_mut();
    if unsafe { CredReadW(target.as_ptr(), CRED_TYPE_GENERIC, 0, &mut credential) } == 0 {
        return Err("找不到 WebDAV 凭据，请在同步器中重新绑定后再提交".into());
    }
    struct NativeCredential(*mut CREDENTIALW);
    impl Drop for NativeCredential {
        fn drop(&mut self) { unsafe { CredFree(self.0.cast()) }; }
    }
    let guard = NativeCredential(credential);
    let entry = unsafe { &*guard.0 };
    if entry.CredentialBlob.is_null() || entry.CredentialBlobSize == 0 {
        return Err("WebDAV 凭据为空，请重新绑定".into());
    }
    let bytes = unsafe { std::slice::from_raw_parts(entry.CredentialBlob, entry.CredentialBlobSize as usize) };
    String::from_utf8(bytes.to_vec()).map_err(|_| "WebDAV 凭据格式无效，请重新绑定".into())
}

#[cfg(windows)]
pub(crate) fn remove_failed_save(id: &str, base_url: &str, username: &str) {
    use windows_sys::Win32::Security::Credentials::{CredDeleteW, CRED_TYPE_GENERIC};
    if let Ok(target) = target_name(id, base_url, username) {
        unsafe { CredDeleteW(target.as_ptr(), CRED_TYPE_GENERIC, 0) };
    }
}

#[cfg(not(windows))]
pub(crate) fn store(_id: &str, _base_url: &str, _username: &str, _password: &str) -> Result<(), String> {
    Err("当前系统不支持 Windows 凭据管理器".into())
}

#[cfg(not(windows))]
pub(crate) fn read(_id: &str, _base_url: &str, _username: &str) -> Result<String, String> {
    Err("当前系统不支持 Windows 凭据管理器".into())
}

#[cfg(not(windows))]
pub(crate) fn remove_failed_save(_id: &str, _base_url: &str, _username: &str) {}

#[cfg(all(test, windows))]
#[test]
#[ignore = "requires an interactive Windows credential store"]
fn windows_credential_roundtrip_is_bound_to_origin_and_username() {
    const URL: &str = "https://example.invalid/storage";
    const USER: &str = "synthetic-sync-probe";
    struct Cleanup(String);
    impl Drop for Cleanup {
        fn drop(&mut self) { remove_failed_save(&self.0, URL, USER); }
    }
    let id = Cleanup(uuid::Uuid::new_v4().to_string());
    store(&id.0, URL, USER, "temporary-test-value").unwrap();
    assert_eq!(read(&id.0, URL, USER).unwrap(), "temporary-test-value");
    assert!(read(&id.0, "https://different.invalid/storage", USER).is_err());
    assert!(read(&id.0, URL, "different-user").is_err());
    remove_failed_save(&id.0, URL, USER);
    assert!(read(&id.0, URL, USER).is_err());
}
