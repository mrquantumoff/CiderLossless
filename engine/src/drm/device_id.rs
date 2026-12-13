use std::path::Path;

use rand::RngCore;

const DEVICE_INFO_PREFIX: &str = "Music/4.9/Android/10/Samsung S9/7663313/en-US/en-US/";
const DEVICE_ID_FILE: &str = "device-id";

/// Returns the persistent 9-field Android device info string expected by Apple's
/// FairPlay library. Generates a random 64-bit hex Android ID on first run and
/// persists it in `base_dir/device-id`.
pub fn device_info(base_dir: &Path) -> std::io::Result<String> {
    let id = persistent_android_id(base_dir)?;
    Ok(format!("{DEVICE_INFO_PREFIX}{id}"))
}

fn persistent_android_id(base_dir: &Path) -> std::io::Result<String> {
    let path = base_dir.join(DEVICE_ID_FILE);
    if let Ok(raw) = std::fs::read_to_string(&path) {
        let trimmed = raw.trim();
        if is_valid_android_id(trimmed) {
            return Ok(trimmed.to_string());
        }
    }

    std::fs::create_dir_all(base_dir)?;
    let mut bytes = [0u8; 8];
    rand::rng().fill_bytes(&mut bytes);
    let id = hex::encode(bytes);
    std::fs::write(&path, format!("{id}\n"))?;
    Ok(id)
}

fn is_valid_android_id(s: &str) -> bool {
    s.len() == 16 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generates_and_reuses_device_id() {
        let dir = std::env::temp_dir().join(format!("cider-lossless-devid-{}", uuid::Uuid::new_v4()));
        let first = device_info(&dir).unwrap();
        let second = device_info(&dir).unwrap();
        assert_eq!(first, second);
        assert!(first.starts_with(DEVICE_INFO_PREFIX));
        let suffix = &first[DEVICE_INFO_PREFIX.len()..];
        assert!(is_valid_android_id(suffix));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
