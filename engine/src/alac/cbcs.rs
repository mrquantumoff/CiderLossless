use crate::drm::{DrmError, FairPlayKeySession};

#[derive(Debug, Clone, Copy)]
pub struct SubSamplePattern {
    pub clear_bytes: u16,
    pub protected_bytes: u32,
}

#[derive(Debug, Clone, Copy)]
pub struct TencInfo {
    pub default_crypt_byte_block: u8,
    pub default_skip_byte_block: u8,
    pub default_per_sample_iv_size: u8,
}

/// Decrypts a single CBCS-encrypted sample in-place using the active FairPlay key session.
/// Mirrors Adam-desktop's `cbcsDecryptSample` / `cbcsFullSubsampleDecrypt` / `cbcsStripeDecrypt`.
pub fn decrypt_sample_in_place(
    sample: &mut [u8],
    subsamples: Option<&[SubSamplePattern]>,
    tenc: &TencInfo,
    session: &mut dyn FairPlayKeySession,
) -> Result<(), DrmError> {
    let crypt_len = (tenc.default_crypt_byte_block as usize) * 16;
    let skip_len = (tenc.default_skip_byte_block as usize) * 16;

    match subsamples {
        None | Some([]) => decrypt_raw(sample, crypt_len, skip_len, session),
        Some(patterns) => {
            let mut pos = 0usize;
            for ss in patterns {
                pos = pos.saturating_add(ss.clear_bytes as usize);
                let prot = ss.protected_bytes as usize;
                if prot == 0 {
                    continue;
                }
                if pos.saturating_add(prot) > sample.len() {
                    return Err(DrmError::DecryptFailed(-100));
                }
                decrypt_raw(&mut sample[pos..pos + prot], crypt_len, skip_len, session)?;
                pos += prot;
            }
            Ok(())
        }
    }
}

fn decrypt_raw(
    data: &mut [u8],
    crypt_len: usize,
    skip_len: usize,
    session: &mut dyn FairPlayKeySession,
) -> Result<(), DrmError> {
    if skip_len == 0 || crypt_len == 0 {
        // Full subsample CBCS encryption (Apple Music ALAC)
        let trunc = data.len() & !0x0f;
        if trunc == 0 {
            return Ok(());
        }
        session.decrypt_in_place(&mut data[..trunc])
    } else {
        // Pattern (stripe) CBCS encryption
        let size = data.len();
        if size < crypt_len {
            return Ok(());
        }
        let mut stripe_buf = Vec::new();
        let mut pos = 0usize;
        while size - pos >= crypt_len {
            stripe_buf.extend_from_slice(&data[pos..pos + crypt_len]);
            pos += crypt_len;
            if size - pos < skip_len {
                break;
            }
            pos += skip_len;
        }
        if stripe_buf.is_empty() {
            return Ok(());
        }
        session.decrypt_in_place(&mut stripe_buf)?;
        let mut out_pos = 0usize;
        let mut pos = 0usize;
        while size - pos >= crypt_len {
            data[pos..pos + crypt_len].copy_from_slice(&stripe_buf[out_pos..out_pos + crypt_len]);
            out_pos += crypt_len;
            pos += crypt_len;
            if size - pos < skip_len {
                break;
            }
            pos += skip_len;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct XorSession(u8);
    impl FairPlayKeySession for XorSession {
        fn open_key(&mut self, _adam_id: &str, _key_uri: &str) -> Result<(), DrmError> {
            Ok(())
        }
        fn decrypt_in_place(&mut self, data: &mut [u8]) -> Result<(), DrmError> {
            for b in data.iter_mut() {
                *b ^= self.0;
            }
            Ok(())
        }
    }

    #[test]
    fn full_subsample_decrypt_truncates_to_16_byte_blocks() {
        let mut data = vec![0xAAu8; 37]; // 32 bytes encrypted + 5 trailing clear bytes
        let tenc = TencInfo {
            default_crypt_byte_block: 0,
            default_skip_byte_block: 0,
            default_per_sample_iv_size: 0,
        };
        let mut sess = XorSession(0xFF);
        decrypt_sample_in_place(&mut data, None, &tenc, &mut sess).unwrap();
        assert!(data[..32].iter().all(|&b| b == 0x55));
        assert!(data[32..].iter().all(|&b| b == 0xAA));
    }

    #[test]
    fn subsample_patterns_preserve_clear_prefix() {
        let mut data = vec![0x11u8; 40];
        let patterns = [SubSamplePattern {
            clear_bytes: 8,
            protected_bytes: 32,
        }];
        let tenc = TencInfo {
            default_crypt_byte_block: 0,
            default_skip_byte_block: 0,
            default_per_sample_iv_size: 0,
        };
        let mut sess = XorSession(0xFF);
        decrypt_sample_in_place(&mut data, Some(&patterns), &tenc, &mut sess).unwrap();
        assert!(data[..8].iter().all(|&b| b == 0x11));
        assert!(data[8..40].iter().all(|&b| b == 0xEE));
    }
}
