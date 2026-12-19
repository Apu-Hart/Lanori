use crate::paths::{AppPaths, is_reparse_or_symlink, write_file_atomic};
use base64::{Engine as _, engine::general_purpose::STANDARD as B64};
use ed25519_dalek::{Signature, Signer, SigningKey, VerifyingKey};
use rand_core::{OsRng, TryRngCore};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::PathBuf;
use zeroize::Zeroize;

#[cfg(test)]
use std::sync::atomic::{AtomicBool, Ordering};

#[cfg(test)]
static FORCE_DPAPI_PROTECT_FAIL: AtomicBool = AtomicBool::new(false);

#[derive(Clone, Debug, Serialize, Deserialize)]
struct IdentityEnvelope {
    version: u32,
    protection: String,
    public_key_hex: String,
    fingerprint: String,
    created_at_unix: u64,
    secret_key_b64: String,
    integrity_sha256: String,
}

#[derive(Clone)]
pub struct LocalIdentity {
    signing_key: SigningKey,
    pub public_key_hex: String,
    pub fingerprint: String,
    pub created_at_unix: u64,
    pub dpapi_protected: bool,
}

#[derive(Clone, Debug)]
pub enum IdentityLoadStatus {
    Loaded(Box<LocalIdentity>),
    Corrupted(String),
}

impl std::fmt::Debug for LocalIdentity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LocalIdentity")
            .field("fingerprint", &self.fingerprint)
            .field("dpapi_protected", &self.dpapi_protected)
            .finish()
    }
}

impl LocalIdentity {
    fn from_secret_bytes(
        secret: [u8; 32],
        created_at_unix: u64,
        dpapi_protected: bool,
    ) -> Self {
        let signing_key = SigningKey::from_bytes(&secret);
        let pub_bytes = signing_key.verifying_key().to_bytes();
        let public_key_hex = hex::encode(pub_bytes);
        let fingerprint = format_fingerprint(&pub_bytes);
        Self {
            signing_key,
            public_key_hex,
            fingerprint,
            created_at_unix,
            dpapi_protected,
        }
    }

    #[cfg(test)]
    pub fn test_identity(seed: u8) -> Self {
        Self::from_secret_bytes([seed; 32], 0, false)
    }

    pub fn sign_hex(&self, message: &[u8]) -> String {
        let sig = self.signing_key.sign(message);
        hex::encode(sig.to_bytes())
    }

    pub(crate) fn room_pin_slot(&self, code: &str) -> String {
        use sha2::{Digest, Sha256};

        // Domain separation keeps the private lookup distinct from room handshake signatures
        let mut input = b"terralink-local-room-pin-v1\0".to_vec();
        input.extend_from_slice(code.as_bytes());
        let signature = self.signing_key.sign(&input);
        format!("v1:{}", hex::encode(Sha256::digest(signature.to_bytes())))
    }

    pub fn verify_hex(pubkey_hex: &str, message: &[u8], sig_hex: &str) -> bool {
        let Ok(pk_bytes) = hex::decode(pubkey_hex) else { return false };
        let Ok(sig_bytes) = hex::decode(sig_hex) else { return false };
        let Ok(pk_arr): Result<[u8; 32], _> = pk_bytes.try_into() else { return false };
        let Ok(sig_arr): Result<[u8; 64], _> = sig_bytes.try_into() else { return false };
        let Ok(vk) = VerifyingKey::from_bytes(&pk_arr) else { return false };
        let sig = Signature::from_bytes(&sig_arr);
        vk.verify_strict(message, &sig).is_ok()
    }

    pub fn identity_file(paths: &AppPaths) -> PathBuf {
        paths.identity.join("identity.json")
    }

    /// Load local room signing identity, reading existing files in their original format
    pub fn load_or_create(paths: &AppPaths) -> IdentityLoadStatus {
        let file = Self::identity_file(paths);
        if is_reparse_or_symlink(&file) {
            return IdentityLoadStatus::Corrupted("身份文件为符号链接 已拒绝加载".into());
        }
        if !file.exists() {
            match Self::generate_and_save(paths) {
                Ok(id) => return IdentityLoadStatus::Loaded(Box::new(id)),
                Err(e) => return IdentityLoadStatus::Corrupted(e),
            }
        }
        let raw = match fs::read_to_string(&file) {
            Ok(s) => s,
            Err(_) => return IdentityLoadStatus::Corrupted("无法读取身份文件 已保留原文件".into()),
        };
        let env: IdentityEnvelope = match serde_json::from_str(&raw) {
            Ok(e) => e,
            Err(_) => return IdentityLoadStatus::Corrupted("身份文件已损坏 已保留原文件".into()),
        };
        if env.version != 1 {
            return IdentityLoadStatus::Corrupted("不支持的身份文件版本".into());
        }
        let expected_tag = envelope_integrity_tag(&env);
        if expected_tag != env.integrity_sha256 {
            return IdentityLoadStatus::Corrupted("身份文件校验未通过 已保留原文件".into());
        }
        let encoded_secret = match B64.decode(&env.secret_key_b64) {
            Ok(b) => b,
            Err(_) => return IdentityLoadStatus::Corrupted("身份密钥编码损坏".into()),
        };

        let mut secret_bytes = match env.protection.as_str() {
            "dpapi-v1" => match dpapi_unprotect(&encoded_secret) {
                Ok(plain) => plain,
                Err(_) => {
                    return IdentityLoadStatus::Corrupted("系统密钥保护解封失败 已保留原文件".into())
                }
            },
            "raw-v1" => encoded_secret,
            _ => return IdentityLoadStatus::Corrupted("未知密钥保护格式".into()),
        };

        let Ok(mut secret_arr): Result<[u8; 32], _> = secret_bytes.as_slice().try_into() else {
            secret_bytes.zeroize();
            return IdentityLoadStatus::Corrupted("身份私钥长度无效".into());
        };
        secret_bytes.zeroize();

        let id = Self::from_secret_bytes(
            secret_arr,
            env.created_at_unix,
            env.protection == "dpapi-v1",
        );
        secret_arr.zeroize();

        if id.public_key_hex != env.public_key_hex {
            return IdentityLoadStatus::Corrupted("身份公私钥不匹配 已保留原文件".into());
        }

        IdentityLoadStatus::Loaded(Box::new(id))
    }

    pub fn generate_and_save(paths: &AppPaths) -> Result<Self, String> {
        let mut secret = [0u8; 32];
        OsRng
            .try_fill_bytes(&mut secret)
            .map_err(|_| "身份保存失败".to_string())?;
        let created_at = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let id = Self::from_secret_bytes(secret, created_at, cfg!(target_os = "windows"));
        secret.zeroize();
        id.save(paths)?;
        Ok(id)
    }

    /// Back up a corrupt identity file before generating a new one
    pub fn rebuild_after_explicit_confirmation(paths: &AppPaths) -> Result<Self, String> {
        let file = Self::identity_file(paths);
        if file.exists() && !is_reparse_or_symlink(&file) {
            let ts = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0);
            let backup = paths.identity.join(format!("identity.corrupt.{ts}.bak"));
            let _ = fs::rename(&file, &backup);
        }
        Self::generate_and_save(paths)
    }

    pub fn save(&self, paths: &AppPaths) -> Result<(), String> {
        let mut raw_secret = self.signing_key.to_bytes();

        #[cfg(target_os = "windows")]
        let (protection, payload) = {
            // Security invariant: never fall back to plaintext or Base64 `raw-v1` on Windows, abort on DPAPI failure
            let blob = dpapi_protect(&raw_secret).map_err(|_| {
                raw_secret.zeroize();
                "身份保存失败".to_string()
            })?;
            raw_secret.zeroize();
            ("dpapi-v1".to_string(), blob)
        };

        #[cfg(not(target_os = "windows"))]
        let (protection, payload) = {
            let v = raw_secret.to_vec();
            raw_secret.zeroize();
            ("raw-v1".to_string(), v)
        };

        let mut env = IdentityEnvelope {
            version: 1,
            protection,
            public_key_hex: self.public_key_hex.clone(),
            fingerprint: self.fingerprint.clone(),
            created_at_unix: self.created_at_unix,
            secret_key_b64: B64.encode(payload),
            integrity_sha256: String::new(),
        };
        env.integrity_sha256 = envelope_integrity_tag(&env);
        let json = serde_json::to_string_pretty(&env).map_err(|_| "身份保存失败".to_string())?;
        write_file_atomic(&Self::identity_file(paths), json.as_bytes())
            .map_err(|_| "身份保存失败".to_string())
    }
}

fn envelope_integrity_tag(env: &IdentityEnvelope) -> String {
    let payload = format!(
        "terralink-id-v1\0{}\0{}\0{}\0{}\0{}\0{}",
        env.version,
        env.protection,
        env.public_key_hex,
        env.fingerprint,
        env.created_at_unix,
        env.secret_key_b64
    );
    hex::encode(crate::easytier::sha256_bytes_pub(payload.as_bytes()))
}

fn format_fingerprint(pub_bytes: &[u8; 32]) -> String {
    let digest = crate::easytier::sha256_bytes_pub(pub_bytes);
    let h = hex::encode(&digest[..8]);
    format!("{}-{}-{}-{}", &h[0..4], &h[4..8], &h[8..12], &h[12..16])
}

pub fn sanitize_nickname(raw: &str) -> String {
    raw.chars()
        .filter(|c| !c.is_control())
        .collect::<String>()
        .trim()
        .chars()
        .take(24)
        .collect()
}

pub(crate) const MAX_NICKNAME_CHARS: usize = 6;

fn nickname_char(c: char) -> bool {
    c.is_ascii_alphanumeric()
        || c == '〇'
        || (c.is_alphabetic()
            && matches!(c,
                '\u{3400}'..='\u{4DBF}' | '\u{4E00}'..='\u{9FFF}' | '\u{F900}'..='\u{FAFF}'
                | '\u{20000}'..='\u{2FA1F}' | '\u{30000}'..='\u{3347F}'))
}

pub(crate) fn filter_nickname(raw: &str, limit: usize) -> String {
    raw.chars().filter(|&c| nickname_char(c)).take(limit).collect()
}

pub(crate) fn valid_nickname(name: &str) -> bool {
    (2..=MAX_NICKNAME_CHARS).contains(&name.chars().count()) && name.chars().all(nickname_char)
}

#[cfg(target_os = "windows")]
fn dpapi_protect(plain: &[u8]) -> Result<Vec<u8>, ()> {
    #[cfg(test)]
    if FORCE_DPAPI_PROTECT_FAIL.load(Ordering::SeqCst) {
        return Err(());
    }
    use winapi::um::dpapi::{CRYPTPROTECT_UI_FORBIDDEN, CryptProtectData};
    use winapi::um::winbase::LocalFree;
    use winapi::um::wincrypt::CRYPTOAPI_BLOB;

    let mut input = CRYPTOAPI_BLOB {
        cbData: plain.len() as u32,
        pbData: plain.as_ptr() as *mut u8,
    };
    let mut output = CRYPTOAPI_BLOB {
        cbData: 0,
        pbData: std::ptr::null_mut(),
    };
    let entropy_bytes = b"TerraLink-Identity-DPAPI-v1";
    let mut entropy = CRYPTOAPI_BLOB {
        cbData: entropy_bytes.len() as u32,
        pbData: entropy_bytes.as_ptr() as *mut u8,
    };
    let ok = unsafe {
        CryptProtectData(
            &mut input,
            std::ptr::null(),
            &mut entropy,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut output,
        )
    };
    if ok == 0 || output.pbData.is_null() {
        return Err(());
    }
    let slice = unsafe { std::slice::from_raw_parts(output.pbData, output.cbData as usize) };
    let vec = slice.to_vec();
    unsafe { LocalFree(output.pbData as *mut _) };
    Ok(vec)
}

#[cfg(target_os = "windows")]
fn dpapi_unprotect(cipher: &[u8]) -> Result<Vec<u8>, ()> {
    use winapi::um::dpapi::{CRYPTPROTECT_UI_FORBIDDEN, CryptUnprotectData};
    use winapi::um::winbase::LocalFree;
    use winapi::um::wincrypt::CRYPTOAPI_BLOB;

    let mut input = CRYPTOAPI_BLOB {
        cbData: cipher.len() as u32,
        pbData: cipher.as_ptr() as *mut u8,
    };
    let mut output = CRYPTOAPI_BLOB {
        cbData: 0,
        pbData: std::ptr::null_mut(),
    };
    let entropy_bytes = b"TerraLink-Identity-DPAPI-v1";
    let mut entropy = CRYPTOAPI_BLOB {
        cbData: entropy_bytes.len() as u32,
        pbData: entropy_bytes.as_ptr() as *mut u8,
    };
    let ok = unsafe {
        CryptUnprotectData(
            &mut input,
            std::ptr::null_mut(),
            &mut entropy,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut output,
        )
    };
    if ok == 0 || output.pbData.is_null() {
        return Err(());
    }
    let slice = unsafe { std::slice::from_raw_parts(output.pbData, output.cbData as usize) };
    let vec = slice.to_vec();
    unsafe { LocalFree(output.pbData as *mut _) };
    Ok(vec)
}

#[cfg(not(target_os = "windows"))]
fn dpapi_protect(_plain: &[u8]) -> Result<Vec<u8>, ()> {
    Err(())
}

#[cfg(not(target_os = "windows"))]
fn dpapi_unprotect(_cipher: &[u8]) -> Result<Vec<u8>, ()> {
    Err(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    static DPAPI_TEST_LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn nickname_keeps_han_letters_and_digits_within_the_limit() {
        assert_eq!(filter_nickname("中 A文!㐀B字𠮷", MAX_NICKNAME_CHARS), "中A文㐀B字");
        assert_eq!(filter_nickname("𠮷中文", 1), "𠮷");
        assert!(valid_nickname("白桦1A𠮷"));
        assert!(valid_nickname("21"));
        for invalid in [" ", "桦", "一二三四五六七", "白桦!", "白 桦", "白桦\n"] {
            assert!(!valid_nickname(invalid));
        }
    }

    #[test]
    fn dpapi_identity_persists_signs_and_fails_closed_on_corruption() {
        let _g = DPAPI_TEST_LOCK.lock().unwrap();
        FORCE_DPAPI_PROTECT_FAIL.store(false, Ordering::SeqCst);

        let dir = std::env::temp_dir().join(format!("terralink-id-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let paths = AppPaths::from_root(dir.clone()).unwrap();

        let id1 = match LocalIdentity::load_or_create(&paths) {
            IdentityLoadStatus::Loaded(id) => id,
            IdentityLoadStatus::Corrupted(e) => panic!("expected fresh identity: {e}"),
        };
        #[cfg(target_os = "windows")]
        assert!(id1.dpapi_protected, "Windows identity MUST use DPAPI protection");

        let sig = id1.sign_hex(b"hello-terralink");
        assert!(LocalIdentity::verify_hex(&id1.public_key_hex, b"hello-terralink", &sig));
        assert!(!LocalIdentity::verify_hex(&id1.public_key_hex, b"tampered", &sig));

        let id2 = match LocalIdentity::load_or_create(&paths) {
            IdentityLoadStatus::Loaded(id) => id,
            IdentityLoadStatus::Corrupted(e) => panic!("expected reload: {e}"),
        };
        assert_eq!(id1.public_key_hex, id2.public_key_hex);

        // Fail closed on corrupt identity files and preserve raw bytes for diagnosis
        let file = LocalIdentity::identity_file(&paths);
        let corrupt = b"{\"broken\": true";
        fs::write(&file, corrupt).unwrap();
        assert!(matches!(
            LocalIdentity::load_or_create(&paths),
            IdentityLoadStatus::Corrupted(_)
        ));
        assert_eq!(fs::read(&file).unwrap(), corrupt);

        let id3 = LocalIdentity::rebuild_after_explicit_confirmation(&paths).unwrap();
        assert_ne!(id3.public_key_hex, id1.public_key_hex);
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn windows_dpapi_failure_never_writes_plaintext_and_legacy_identity_stays_in_place() {
        let _g = DPAPI_TEST_LOCK.lock().unwrap();
        let dir = std::env::temp_dir().join(format!("terralink-dpapi-legacy-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let paths = AppPaths::from_root(dir.clone()).unwrap();

        // Fail closed on initial DPAPI failure without writing any file
        FORCE_DPAPI_PROTECT_FAIL.store(true, Ordering::SeqCst);
        let res = LocalIdentity::generate_and_save(&paths);
        FORCE_DPAPI_PROTECT_FAIL.store(false, Ordering::SeqCst);
        assert_eq!(res.unwrap_err(), "身份保存失败");
        assert!(!LocalIdentity::identity_file(&paths).exists(), "must NEVER write raw-v1 fallback on Windows");

        // Construct a legacy `raw-v1` identity file for compatibility testing
        let mut legacy_secret = [0x42u8; 32];
        let legacy_sk = SigningKey::from_bytes(&legacy_secret);
        let legacy_pk = hex::encode(legacy_sk.verifying_key().to_bytes());
        let legacy_fp = format_fingerprint(&legacy_sk.verifying_key().to_bytes());
        let mut raw_env = IdentityEnvelope {
            version: 1,
            protection: "raw-v1".into(),
            public_key_hex: legacy_pk.clone(),
            fingerprint: legacy_fp,
            created_at_unix: 1_760_000_000,
            secret_key_b64: B64.encode(legacy_secret),
            integrity_sha256: String::new(),
        };
        legacy_secret.zeroize();
        raw_env.integrity_sha256 = envelope_integrity_tag(&raw_env);
        let raw_json = serde_json::to_string_pretty(&raw_env).unwrap();
        fs::write(LocalIdentity::identity_file(&paths), &raw_json).unwrap();

        FORCE_DPAPI_PROTECT_FAIL.store(true, Ordering::SeqCst);
        let legacy = LocalIdentity::load_or_create(&paths);
        FORCE_DPAPI_PROTECT_FAIL.store(false, Ordering::SeqCst);
        let IdentityLoadStatus::Loaded(legacy) = legacy else {
            panic!("expected existing room identity");
        };
        assert!(!legacy.dpapi_protected);
        assert_eq!(legacy.public_key_hex, legacy_pk);
        assert_eq!(fs::read_to_string(LocalIdentity::identity_file(&paths)).unwrap(), raw_json);

        let _ = fs::remove_dir_all(&dir);
    }

}
