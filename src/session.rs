use rand_core::{OsRng, TryRngCore};
use std::time::{SystemTime, UNIX_EPOCH};

pub fn random_id_hex(bytes: usize) -> String {
    let mut value = vec![0u8; bytes];
    OsRng.try_fill_bytes(&mut value).expect("system CSPRNG unavailable");
    hex::encode(value)
}

pub fn now_unix_secs() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs()
}
