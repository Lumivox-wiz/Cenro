//! 本机凭据：一个具名槽位一个文件，不进 `backup.json` / localStorage。
//!
//! 当前使用方是 WebDAV 密码（槽位 `webdav`）。前端只能保存、清除、查询「配没配」，
//! 读不到原值；发请求时由 Rust 侧补进内存里的配置。
//!
//! 平台差异写清楚，不假装做到了没做的事：
//!
//! - **Windows**：DPAPI（`CryptProtectData`，`CRYPTPROTECT_UI_FORBIDDEN`，当前用户作用域）。
//!   密文与 Windows 账户绑定——把 `secret-webdav.bin` 拷到别的机器或别的用户下解不开。
//!   没有引新依赖，直接对 `crypt32.dll` 声明 FFI：`keyring` 之类的 crate 在 Android 上没有
//!   实现，引进来只会换来「一个平台能用、另一个平台静默降级」的假象。
//! - **Android / Linux / macOS**：应用私有目录 + 文件权限 0600。
//!   Android 的应用私有目录本身就是沙箱边界（非 root 的其它应用读不到），
//!   但它**不等于** Keystore：拿到设备镜像或 root 之后仍然可读。要做真正的 Keystore，
//!   得在 `gen/android` 里写 Java + JNI，这一层留到有明确需求时再做，不在这里偷偷假装。

use std::path::{Path, PathBuf};

use crate::error::{AppError, Result};

/*
 * 一个具名槽位一个文件。名字只允许 ASCII 字母、数字、下划线与连字符：
 * 它最终会拼进文件名，放开的话 `../` 之类就能写到目录外面去。
 */
fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 32
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

fn path_of(data_dir: &Path, name: &str) -> PathBuf {
    data_dir.join(format!("secret-{name}.bin"))
}

/// 存一个具名凭据。传空字符串等同清除——「留空保存」不该留下一个空密文。
pub fn set_named(data_dir: &Path, name: &str, secret: &str) -> Result<()> {
    if !valid_name(name) {
        return Err(AppError::Other("凭据名不合法".into()));
    }
    let secret = secret.trim();
    if secret.is_empty() {
        return clear_named(data_dir, name);
    }
    let blob = encrypt(secret.as_bytes())?;
    std::fs::create_dir_all(data_dir)?;
    let path = path_of(data_dir, name);
    std::fs::write(&path, &blob)?;
    restrict(&path)?;
    Ok(())
}

/// 读一个具名凭据。解不开就当作没有——数据目录从 Windows 拷到 Android 时会走到这里，
/// 这时候正确的行为是「请重新填一次」，不是启动报错。
pub fn get_named(data_dir: &Path, name: &str) -> Option<String> {
    if !valid_name(name) {
        return None;
    }
    let blob = std::fs::read(path_of(data_dir, name)).ok()?;
    let raw = decrypt(&blob).ok()?;
    let text = String::from_utf8(raw).ok()?;
    let text = text.trim().to_string();
    if text.is_empty() {
        None
    } else {
        Some(text)
    }
}

/// 删掉一个具名凭据。文件本来就不存在也算成功——幂等。
pub fn clear_named(data_dir: &Path, name: &str) -> Result<()> {
    if !valid_name(name) {
        return Err(AppError::Other("凭据名不合法".into()));
    }
    match std::fs::remove_file(path_of(data_dir, name)) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(AppError::Io(e)),
    }
}

fn restrict(path: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perm = std::fs::metadata(path)?.permissions();
        perm.set_mode(0o600);
        std::fs::set_permissions(path, perm)?;
    }
    #[cfg(not(unix))]
    {
        // Windows 上真正的保护来自 DPAPI 密文，文件 ACL 只是附加层，不改也安全
        let _ = path;
    }
    Ok(())
}

#[cfg(windows)]
mod platform {
    use std::ffi::c_void;

    const UI_FORBIDDEN: u32 = 0x1;

    #[repr(C)]
    struct DataBlob {
        cb_data: u32,
        pb_data: *mut u8,
    }

    // 直接对系统 DLL 声明，而不是整包引入 windows-sys（那会带进一整套 feature 开关）
    #[link(name = "crypt32")]
    unsafe extern "system" {
        fn CryptProtectData(
            data_in: *const DataBlob,
            desc: *const u16,
            entropy: *const DataBlob,
            reserved: *mut c_void,
            prompt: *mut c_void,
            flags: u32,
            data_out: *mut DataBlob,
        ) -> i32;

        fn CryptUnprotectData(
            data_in: *const DataBlob,
            desc_out: *mut *mut u16,
            entropy: *const DataBlob,
            reserved: *mut c_void,
            prompt: *mut c_void,
            flags: u32,
            data_out: *mut DataBlob,
        ) -> i32;
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn LocalFree(mem: *mut c_void) -> *mut c_void;
    }

    pub fn encrypt(plain: &[u8]) -> Result<Vec<u8>, &'static str> {
        let mut input = DataBlob {
            cb_data: plain.len() as u32,
            pb_data: plain.as_ptr() as *mut u8,
        };
        let mut out = DataBlob {
            cb_data: 0,
            pb_data: std::ptr::null_mut(),
        };
        let ok = unsafe {
            CryptProtectData(
                &mut input,
                std::ptr::null(),
                std::ptr::null(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                UI_FORBIDDEN,
                &mut out,
            )
        };
        if ok == 0 {
            return Err("DPAPI 加密失败");
        }
        let bytes = unsafe { std::slice::from_raw_parts(out.pb_data, out.cb_data as usize).to_vec() };
        unsafe { LocalFree(out.pb_data as *mut c_void) };
        Ok(bytes)
    }

    pub fn decrypt(blob: &[u8]) -> Result<Vec<u8>, &'static str> {
        let mut input = DataBlob {
            cb_data: blob.len() as u32,
            pb_data: blob.as_ptr() as *mut u8,
        };
        let mut out = DataBlob {
            cb_data: 0,
            pb_data: std::ptr::null_mut(),
        };
        let ok = unsafe {
            CryptUnprotectData(
                &mut input,
                std::ptr::null_mut(),
                std::ptr::null(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                UI_FORBIDDEN,
                &mut out,
            )
        };
        if ok == 0 {
            return Err("DPAPI 解密失败");
        }
        let bytes = unsafe { std::slice::from_raw_parts(out.pb_data, out.cb_data as usize).to_vec() };
        unsafe { LocalFree(out.pb_data as *mut c_void) };
        Ok(bytes)
    }
}

#[cfg(not(windows))]
mod platform {
    // 没有系统凭据库可用：靠「应用私有目录 + 0600」这一层，见文件头的说明
    pub fn encrypt(plain: &[u8]) -> Result<Vec<u8>, &'static str> {
        Ok(plain.to_vec())
    }

    pub fn decrypt(blob: &[u8]) -> Result<Vec<u8>, &'static str> {
        Ok(blob.to_vec())
    }
}

fn encrypt(plain: &[u8]) -> Result<Vec<u8>> {
    platform::encrypt(plain).map_err(|e| AppError::Other(e.into()))
}

fn decrypt(blob: &[u8]) -> Result<Vec<u8>> {
    platform::decrypt(blob).map_err(|e| AppError::Other(e.into()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("cenro-secret-{name}"));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn roundtrips() {
        let d = dir("roundtrip");
        assert!(get_named(&d, "webdav").is_none());
        set_named(&d, "webdav", "  wd-pass-123  ").unwrap();
        // 前后空白要削掉：用户从网页复制密码时常带上
        assert_eq!(get_named(&d, "webdav").as_deref(), Some("wd-pass-123"));
    }

    #[test]
    fn clear_is_idempotent() {
        let d = dir("clear");
        set_named(&d, "webdav", "x").unwrap();
        clear_named(&d, "webdav").unwrap();
        assert!(get_named(&d, "webdav").is_none());
        // 再删一次不该报错
        clear_named(&d, "webdav").unwrap();
    }

    #[test]
    fn empty_secret_clears() {
        let d = dir("empty");
        set_named(&d, "webdav", "x").unwrap();
        set_named(&d, "webdav", "   ").unwrap();
        assert!(get_named(&d, "webdav").is_none());
    }

    #[test]
    fn garbage_file_is_not_a_credential() {
        let d = dir("garbage");
        std::fs::write(d.join("secret-webdav.bin"), b"\x00\x01\x02not-a-blob").unwrap();
        // 解不开就当没配过，不 panic、不报错
        assert!(get_named(&d, "webdav").is_none());
    }

    /// 两个槽位不能互相覆盖。
    #[test]
    fn named_secrets_are_isolated() {
        let d = dir("named");
        set_named(&d, "webdav", "wd-pass").unwrap();
        set_named(&d, "other", "other-pass").unwrap();

        assert_eq!(get_named(&d, "webdav").as_deref(), Some("wd-pass"));
        assert_eq!(get_named(&d, "other").as_deref(), Some("other-pass"));

        clear_named(&d, "webdav").unwrap();
        assert!(get_named(&d, "webdav").is_none());
        assert_eq!(get_named(&d, "other").as_deref(), Some("other-pass"));
    }

    /// 名字会拼进文件名，路径穿越必须被拒绝。
    #[test]
    fn bad_secret_name_is_rejected() {
        let d = dir("bad-name");
        assert!(set_named(&d, "../evil", "x").is_err());
        assert!(get_named(&d, "../evil").is_none());
        assert!(set_named(&d, "", "x").is_err());
    }

    #[cfg(windows)]
    #[test]
    fn windows_ciphertext_is_not_plaintext() {
        let d = dir("dpapi");
        set_named(&d, "webdav", "wd-plain-visible?").unwrap();
        let raw = std::fs::read(d.join("secret-webdav.bin")).unwrap();
        assert!(
            !raw.windows(4).any(|w| w == b"wd-p"),
            "密文里不该出现明文片段"
        );
    }
}
