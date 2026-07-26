// =====================================================================
//  crypto.rs
//  ---------------------------------------------------------------------
//  DPAPI 密码加密：Windows Data Protection API。
//
//  为什么用 DPAPI：
//    - 密钥由 Windows 管理（绑定用户登录凭据），无需在代码中硬编码密钥
//    - 加密数据只能在同一用户账户下解密（跨用户/跨机器无法解密）
//    - 系统级安全，无需引入额外加密库
//
//  存储：密码以 base64(DPAPI加密blob) 形式存入 settings.json
//  读取：base64 解码 → DPAPI 解密 → 明文密码（仅内存中）
// =====================================================================

use base64::{Engine, engine::general_purpose::STANDARD as BASE64};

/// DPAPI 加密密码。返回 base64 编码的加密数据，可直接存入配置。
///
/// 注意：当前保存流程未接入加密（密码以明文/兼容形式存储），
/// 保留此函数待商店上架前接入保存时加密。
#[allow(dead_code)]
pub fn encrypt_password(plaintext: &str) -> Result<String, String> {
    let plaintext_bytes = plaintext.as_bytes();
    let encrypted = dpapi_encrypt(plaintext_bytes)?;
    Ok(BASE64.encode(&encrypted))
}

/// DPAPI 解密密码。输入 base64 编码的加密数据，返回明文密码。
pub fn decrypt_password(ciphertext_b64: &str) -> Result<String, String> {
    // 空字符串或明文密码（兼容旧配置）：直接返回
    if ciphertext_b64.is_empty() {
        return Ok(String::new());
    }
    // 如果不是 base64（明文密码），直接返回
    let encrypted = match BASE64.decode(ciphertext_b64) {
        Ok(data) => data,
        Err(_) => return Ok(ciphertext_b64.to_string()),
    };
    let plaintext = dpapi_decrypt(&encrypted)?;
    String::from_utf8(plaintext).map_err(|e| format!("UTF-8 解码失败: {e}"))
}

#[cfg(windows)]
#[allow(dead_code)]
fn dpapi_encrypt(data: &[u8]) -> Result<Vec<u8>, String> {
    use windows::Win32::Security::Cryptography::{
        CryptProtectData, CRYPT_INTEGER_BLOB,
    };

    let in_blob = CRYPT_INTEGER_BLOB {
        cbData: data.len() as u32,
        pbData: data.as_ptr() as *mut _,
    };
    let mut out_blob = CRYPT_INTEGER_BLOB { cbData: 0, pbData: std::ptr::null_mut() };

    let result = unsafe {
        CryptProtectData(
            &in_blob,
            None,
            None,
            None,
            None,
            0,
            &mut out_blob,
        )
    };

    if result.is_err() {
        return Err(format!("CryptProtectData 失败: {:?}", result));
    }

    let encrypted = unsafe {
        let slice = std::slice::from_raw_parts(out_blob.pbData, out_blob.cbData as usize);
        slice.to_vec()
    };

    // 释放 DPAPI 分配的内存（CryptProtectData 用 LocalAlloc 分配，需 LocalFree 释放）
    unsafe {
        local_free(out_blob.pbData);
    }

    Ok(encrypted)
}

#[cfg(windows)]
fn dpapi_decrypt(data: &[u8]) -> Result<Vec<u8>, String> {
    use windows::Win32::Security::Cryptography::{
        CryptUnprotectData, CRYPT_INTEGER_BLOB,
    };

    let in_blob = CRYPT_INTEGER_BLOB {
        cbData: data.len() as u32,
        pbData: data.as_ptr() as *mut _,
    };
    let mut out_blob = CRYPT_INTEGER_BLOB { cbData: 0, pbData: std::ptr::null_mut() };

    let result = unsafe {
        CryptUnprotectData(
            &in_blob,
            None,
            None,
            None,
            None,
            0,
            &mut out_blob,
        )
    };

    if result.is_err() {
        return Err(format!("CryptUnprotectData 失败: {:?}", result));
    }

    let plaintext = unsafe {
        let slice = std::slice::from_raw_parts(out_blob.pbData, out_blob.cbData as usize);
        slice.to_vec()
    };

    unsafe {
        local_free(out_blob.pbData);
    }

    Ok(plaintext)
}

/// 调用 kernel32 LocalFree 释放 DPAPI 分配的内存
#[cfg(windows)]
unsafe fn local_free(ptr: *mut u8) {
    unsafe extern "system" {
        fn LocalFree(h: *mut std::ffi::c_void) -> *mut std::ffi::c_void;
    }
    unsafe { LocalFree(ptr as *mut std::ffi::c_void) };
}

#[cfg(not(windows))]
#[allow(dead_code)]
fn dpapi_encrypt(_data: &[u8]) -> Result<Vec<u8>, String> {
    Err("DPAPI 仅支持 Windows".into())
}

#[cfg(not(windows))]
fn dpapi_decrypt(_data: &[u8]) -> Result<Vec<u8>, String> {
    Err("DPAPI 仅支持 Windows".into())
}
