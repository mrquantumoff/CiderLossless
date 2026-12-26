//! Sound Check loudness normalization, matching Cider's MKLite implementation:
//! Cider reads the `iTunNORM` tag from the track's preview file, converts it to a gain
//! relative to a -16 LUFS reference, retargets it to the normalization target (Cider's
//! default is -14 LUFS) and clamps it to ±12 dB.

const SOUNDCHECK_REFERENCE_LUFS: f64 = -16.0;
pub const DEFAULT_TARGET_LUFS: f64 = -14.0;
const MAX_BOOST_DB: f64 = 12.0;
const MAX_CUT_DB: f64 = -12.0;

/// The tag's own gain in dB (relative to the -16 LUFS reference), or `None` if unusable.
pub fn soundcheck_original_gain_db(itunnorm: &str) -> Option<f64> {
    let parts: Vec<u32> =
        itunnorm.split_whitespace().map(|p| u32::from_str_radix(p, 16).ok()).collect::<Option<_>>()?;
    if parts.len() < 10 {
        return None;
    }
    // Cider averages the second and third values; keep that so both players agree.
    let (l, r) = (parts[1] as f64, parts[2] as f64);
    let avg = match (l > 0.0, r > 0.0) {
        (true, true) => (l + r) / 2.0,
        (true, false) => l,
        (false, true) => r,
        (false, false) => return None,
    };
    Some(-10.0 * (avg / 1000.0).log10())
}

/// Gain in dB that brings a track with `original_gain_db` to `target_lufs`.
pub fn normalization_gain_db(original_gain_db: f64, target_lufs: f64) -> f64 {
    (original_gain_db + (target_lufs - SOUNDCHECK_REFERENCE_LUFS)).clamp(MAX_CUT_DB, MAX_BOOST_DB)
}

pub fn db_to_linear(db: f64) -> f64 {
    10f64.powf(db / 20.0)
}

/// Finds the `iTunNORM` freeform atom (`----` / `name` / `data`) in an MP4 file.
pub fn find_itunnorm(mp4: &[u8]) -> Option<String> {
    let name_at = find(mp4, b"iTunNORM")?;
    let rest = &mp4[name_at..];
    let data_at = find(rest, b"data")?;
    // `data` atom: size(4) "data"(4) type(4) locale(4) payload
    let atom_start = name_at + data_at.checked_sub(4)?;
    let size = u32::from_be_bytes(mp4.get(atom_start..atom_start + 4)?.try_into().ok()?) as usize;
    let payload = mp4.get(atom_start + 16..atom_start + size)?;
    let text = String::from_utf8_lossy(payload).trim_matches('\0').trim().to_string();
    (!text.is_empty()).then_some(text)
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

#[cfg(test)]
mod tests {
    use super::*;

    const NORM: &str = " 000004D2 000004D2 00002A3F 00002A3F 00024CA8 00024CA8 00007FFF 00007FFF 00024CA8 00024CA8";

    #[test]
    fn matches_cider_soundcheck_math() {
        // avg = (1234 + 10815) / 2 = 6024.5 -> -10*log10(6.0245) = -7.799 dB, +2 dB retarget
        let orig = soundcheck_original_gain_db(NORM).unwrap();
        let db = normalization_gain_db(orig, DEFAULT_TARGET_LUFS);
        assert!((db - (-5.799)).abs() < 0.01, "{db}");
        // A louder target raises the gain by the same number of dB.
        assert!((normalization_gain_db(orig, -9.0) - (db + 5.0)).abs() < 1e-9);
        assert!(soundcheck_original_gain_db("00 00").is_none());
        assert_eq!(
            normalization_gain_db(soundcheck_original_gain_db(" 0 1 1 0 0 0 0 0 0 0").unwrap(), -14.0),
            MAX_BOOST_DB
        );
    }

    #[test]
    fn extracts_itunnorm_from_freeform_atom() {
        let mut atom = Vec::new();
        atom.extend_from_slice(b"\0\0\0\x1cmean\0\0\0\0com.apple.iTunes");
        atom.extend_from_slice(b"\0\0\0\x14name\0\0\0\0iTunNORM");
        let payload = NORM.as_bytes();
        atom.extend_from_slice(&((16 + payload.len()) as u32).to_be_bytes());
        atom.extend_from_slice(b"data\0\0\0\x01\0\0\0\0");
        atom.extend_from_slice(payload);
        atom.extend_from_slice(b"\0\0\0\x08free");
        assert_eq!(find_itunnorm(&atom).as_deref(), Some(NORM.trim()));
    }
}
