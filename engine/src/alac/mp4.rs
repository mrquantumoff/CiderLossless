use std::collections::VecDeque;
use std::io::Read;

use thiserror::Error;

use crate::alac::cbcs::{decrypt_sample_in_place, SubSamplePattern, TencInfo};
use crate::drm::{DrmError, FairPlayKeySession};

/// Standard PIFF UUID for `uuid`-wrapped `senc` boxes.
const UUID_SENC: [u8; 16] = [
    0xa2, 0x39, 0x4f, 0x52, 0x5a, 0x9b, 0x4f, 0x14, 0xa2, 0x44, 0x6c, 0x42, 0x7c, 0x64, 0x8d, 0xf4,
];

#[derive(Debug, Error)]
pub enum Mp4Error {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("DRM error: {0}")]
    Drm(#[from] DrmError),
    #[error("Malformed MP4 box: {0}")]
    Malformed(String),
    #[error("Unsupported encryption scheme: {0}")]
    UnsupportedScheme(String),
}

#[derive(Debug, Clone)]
pub struct RawBox {
    pub box_type: [u8; 4],
    pub payload: Vec<u8>,
}

impl RawBox {
    pub fn encoded_len(&self) -> usize {
        8 + self.payload.len()
    }

    pub fn encode(&self, out: &mut Vec<u8>) {
        let total = self.encoded_len() as u32;
        out.extend_from_slice(&total.to_be_bytes());
        out.extend_from_slice(&self.box_type);
        out.extend_from_slice(&self.payload);
    }

    pub fn to_bytes(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.encoded_len());
        self.encode(&mut out);
        out
    }
}

/// Reads a single top-level ISOBMFF box from `r`. Returns `Ok(None)` on clean EOF.
pub fn read_box<R: Read>(r: &mut R) -> Result<Option<RawBox>, Mp4Error> {
    let mut hdr = [0u8; 8];
    let mut read = 0usize;
    while read < 8 {
        match r.read(&mut hdr[read..])? {
            0 if read == 0 => return Ok(None),
            0 => {
                return Err(Mp4Error::Io(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "truncated box header",
                )))
            }
            n => read += n,
        }
    }

    let size32 = u32::from_be_bytes(hdr[0..4].try_into().unwrap()) as u64;
    let box_type: [u8; 4] = hdr[4..8].try_into().unwrap();
    let payload_len = if size32 == 1 {
        let mut ext = [0u8; 8];
        r.read_exact(&mut ext)?;
        let size64 = u64::from_be_bytes(ext);
        size64
            .checked_sub(16)
            .ok_or_else(|| Mp4Error::Malformed("invalid largesize box".into()))?
    } else if size32 >= 8 {
        size32 - 8
    } else {
        return Err(Mp4Error::Malformed(format!("invalid box size {size32}")));
    };

    if payload_len > 128 * 1024 * 1024 {
        return Err(Mp4Error::Malformed(format!("box payload too large: {payload_len}")));
    }

    let mut payload = vec![0u8; payload_len as usize];
    r.read_exact(&mut payload)?;
    Ok(Some(RawBox { box_type, payload }))
}

fn parse_children(data: &[u8]) -> Result<Vec<RawBox>, Mp4Error> {
    let mut children = Vec::new();
    let mut pos = 0usize;
    while pos + 8 <= data.len() {
        let size32 = u32::from_be_bytes(data[pos..pos + 4].try_into().unwrap()) as usize;
        let box_type: [u8; 4] = data[pos + 4..pos + 8].try_into().unwrap();
        let (hdr_len, total_len) = if size32 == 1 {
            if pos + 16 > data.len() {
                return Err(Mp4Error::Malformed("truncated largesize child box".into()));
            }
            let size64 = u64::from_be_bytes(data[pos + 8..pos + 16].try_into().unwrap()) as usize;
            (16, size64)
        } else {
            (8, size32)
        };
        if total_len < hdr_len || pos + total_len > data.len() {
            return Err(Mp4Error::Malformed("child box exceeds parent bounds".into()));
        }
        children.push(RawBox {
            box_type,
            payload: data[pos + hdr_len..pos + total_len].to_vec(),
        });
        pos += total_len;
    }
    Ok(children)
}

fn encode_children(children: &[RawBox]) -> Vec<u8> {
    let mut out = Vec::new();
    for c in children {
        c.encode(&mut out);
    }
    out
}

#[derive(Debug, Clone)]
pub struct InitInfo {
    pub init_bytes: Vec<u8>,
    pub tenc: Option<TencInfo>,
    pub default_sample_duration: u32,
    pub sample_rate: Option<u32>,
    pub bit_depth: Option<u32>,
    pub channels: Option<u32>,
}

/// Reads the `ftyp` + `moov` init segment from `r`, extracts CBCS `tenc` encryption info,
/// strips `sinf`/`seig`/`seam`, deduplicates `stsd`, injects `mvex`/`trex`, and patches duration.
pub fn read_and_transform_init<R: Read>(r: &mut R, duration_ms: u64) -> Result<InitInfo, Mp4Error> {
    let mut ftyp: Option<RawBox> = None;
    let mut moov: Option<RawBox> = None;

    for _ in 0..64 {
        let Some(b) = read_box(r)? else {
            break;
        };
        match &b.box_type {
            b"ftyp" => ftyp = Some(b),
            b"moov" => {
                moov = Some(b);
                break;
            }
            _ => {}
        }
    }

    let mut moov = moov.ok_or_else(|| Mp4Error::Malformed("no moov box in init segment".into()))?;
    let mut moov_children = parse_children(&moov.payload)?;

    let mut tenc_out: Option<TencInfo> = None;
    let mut track_id: u32 = 1;
    let mut mvhd_timescale: u32 = 1000;
    let mut sample_rate: Option<u32> = None;
    let mut bit_depth: Option<u32> = None;
    let mut channels: Option<u32> = None;

    // 1. Patch mvhd duration
    for child in &mut moov_children {
        if &child.box_type == b"mvhd" {
            mvhd_timescale = patch_mvhd_duration(&mut child.payload, duration_ms);
        }
    }

    // 2. Transform trak -> tkhd, mdia -> mdhd, minf -> stbl -> stsd & sbgp/sgpd
    for child in &mut moov_children {
        if &child.box_type == b"trak" {
            let mut trak_children = parse_children(&child.payload)?;
            for tc in &mut trak_children {
                if &tc.box_type == b"tkhd" {
                    track_id = patch_tkhd_duration(&mut tc.payload, duration_ms, mvhd_timescale);
                } else if &tc.box_type == b"mdia" {
                    let mut mdia_children = parse_children(&tc.payload)?;
                    for mc in &mut mdia_children {
                        if &mc.box_type == b"mdhd" {
                            patch_mdhd_duration(&mut mc.payload, duration_ms);
                        } else if &mc.box_type == b"minf" {
                            let mut minf_children = parse_children(&mc.payload)?;
                            for minfc in &mut minf_children {
                                if &minfc.box_type == b"stbl" {
                                    let mut stbl_children = parse_children(&minfc.payload)?;
                                    stbl_children.retain(|b| !is_encryption_sample_group(b));
                                    for sc in &mut stbl_children {
                                        if &sc.box_type == b"stsd" {
                                            let (tenc, alac_meta) = transform_stsd(&mut sc.payload)?;
                                            if tenc.is_some() {
                                                tenc_out = tenc;
                                            }
                                            if let Some((sr, bd, ch)) = alac_meta {
                                                sample_rate = Some(sr);
                                                bit_depth = Some(bd);
                                                channels = Some(ch);
                                            }
                                        }
                                    }
                                    minfc.payload = encode_children(&stbl_children);
                                }
                            }
                            mc.payload = encode_children(&minf_children);
                        }
                    }
                    tc.payload = encode_children(&mdia_children);
                }
            }
            child.payload = encode_children(&trak_children);
        }
    }

    // 3. Inject mvex + trex if missing so VLC/ffmpeg know this is fragmented MP4.
    let has_mvex = moov_children.iter().any(|b| &b.box_type == b"mvex");
    let default_sample_duration = 4096u32;
    if !has_mvex {
        let mut trex_payload = Vec::with_capacity(24);
        trex_payload.extend_from_slice(&0u32.to_be_bytes()); // version + flags
        trex_payload.extend_from_slice(&track_id.to_be_bytes());
        trex_payload.extend_from_slice(&1u32.to_be_bytes()); // default_sample_description_index
        trex_payload.extend_from_slice(&default_sample_duration.to_be_bytes());
        trex_payload.extend_from_slice(&0u32.to_be_bytes()); // default_sample_size
        trex_payload.extend_from_slice(&0u32.to_be_bytes()); // default_sample_flags
        let trex = RawBox {
            box_type: *b"trex",
            payload: trex_payload,
        };
        moov_children.push(RawBox {
            box_type: *b"mvex",
            payload: trex.to_bytes(),
        });
    }

    moov.payload = encode_children(&moov_children);

    let mut init_bytes = Vec::new();
    if let Some(f) = ftyp {
        f.encode(&mut init_bytes);
    }
    moov.encode(&mut init_bytes);

    Ok(InitInfo {
        init_bytes,
        tenc: tenc_out,
        default_sample_duration,
        sample_rate,
        bit_depth,
        channels,
    })
}

fn is_encryption_sample_group(b: &RawBox) -> bool {
    if (&b.box_type == b"sbgp" || &b.box_type == b"sgpd") && b.payload.len() >= 8 {
        let grouping = &b.payload[4..8];
        return grouping == b"seig" || grouping == b"seam";
    }
    false
}

/// Transforms `stsd`: extracts `sinf`/`tenc`, renames `enca` -> `alac` (via `frma`),
/// strips `sinf`, deduplicates 2 identical entries to 1, and reads ALAC magic cookie metadata.
fn transform_stsd(payload: &mut Vec<u8>) -> Result<(Option<TencInfo>, Option<(u32, u32, u32)>), Mp4Error> {
    if payload.len() < 8 {
        return Err(Mp4Error::Malformed("stsd too short".into()));
    }
    let header = payload[0..4].to_vec(); // version + flags
    let entry_count = u32::from_be_bytes(payload[4..8].try_into().unwrap());
    let mut entries = parse_children(&payload[8..])?;
    if entries.is_empty() {
        return Err(Mp4Error::Malformed("stsd has no entries".into()));
    }

    let mut tenc_out: Option<TencInfo> = None;
    let mut alac_meta: Option<(u32, u32, u32)> = None;

    for entry in &mut entries {
        // AudioSampleEntry has 28-byte fixed header before child boxes:
        // 6 reserved + 2 data_ref_idx + 8 reserved + 2 ch + 2 sample_size + 4 pre_defined + 4 sample_rate (16.16)
        if entry.payload.len() < 28 {
            continue;
        }
        let fixed_hdr = entry.payload[..28].to_vec();
        let mut sub_boxes = parse_children(&entry.payload[28..])?;

        let mut original_format: Option<[u8; 4]> = None;
        for sb in &sub_boxes {
            if &sb.box_type == b"sinf" {
                let (frma, scheme, tenc) = parse_sinf(&sb.payload)?;
                if let Some(s) = scheme {
                    if s != *b"cbcs" {
                        return Err(Mp4Error::UnsupportedScheme(
                            String::from_utf8_lossy(&s).into_owned(),
                        ));
                    }
                }
                if frma.is_some() {
                    original_format = frma;
                }
                if tenc.is_some() {
                    tenc_out = tenc;
                }
            } else if &sb.box_type == b"alac" {
                alac_meta = parse_alac_cookie(&sb.payload);
            }
        }

        // Remove sinf and restore original sample entry type (e.g. enca -> alac)
        sub_boxes.retain(|b| &b.box_type != b"sinf");
        if let Some(orig) = original_format {
            entry.box_type = orig;
        }
        let mut new_payload = fixed_hdr;
        new_payload.extend_from_slice(&encode_children(&sub_boxes));
        entry.payload = new_payload;
    }

    // Deduplicate 2 identical entries to 1 (Apple Music ALAC uses 2 IV entries)
    if entry_count == 2 && entries.len() == 2 && entries[0].box_type == entries[1].box_type {
        entries.truncate(1);
    }

    let mut new_stsd = header;
    new_stsd.extend_from_slice(&(entries.len() as u32).to_be_bytes());
    new_stsd.extend_from_slice(&encode_children(&entries));
    *payload = new_stsd;

    Ok((tenc_out, alac_meta))
}

fn parse_sinf(payload: &[u8]) -> Result<(Option<[u8; 4]>, Option<[u8; 4]>, Option<TencInfo>), Mp4Error> {
    let children = parse_children(payload)?;
    let mut frma = None;
    let mut scheme = None;
    let mut tenc = None;

    for c in &children {
        match &c.box_type {
            b"frma" if c.payload.len() >= 4 => {
                frma = Some(c.payload[0..4].try_into().unwrap());
            }
            b"schm" if c.payload.len() >= 8 => {
                scheme = Some(c.payload[4..8].try_into().unwrap());
            }
            b"schi" => {
                for sc in parse_children(&c.payload)? {
                    if &sc.box_type == b"tenc" && sc.payload.len() >= 8 {
                        let version = sc.payload[0];
                        let (crypt, skip) = if version >= 1 {
                            let pattern = sc.payload[5];
                            (pattern >> 4, pattern & 0x0f)
                        } else {
                            (0, 0)
                        };
                        let iv_size = sc.payload[7];
                        tenc = Some(TencInfo {
                            default_crypt_byte_block: crypt,
                            default_skip_byte_block: skip,
                            default_per_sample_iv_size: iv_size,
                        });
                    }
                }
            }
            _ => {}
        }
    }

    Ok((frma, scheme, tenc))
}

/// Parses the ALACSpecificConfig inside the `alac` child box of an `alac` sample entry:
/// 4 bytes version/flags + 24 bytes ALACSpecificConfig:
///   [0..4] frameLength, [4] compatibleVersion, [5] bitDepth, [6..9] pb/mb/kb,
///   [9] numChannels, [10..12] maxRun, [12..16] maxFrameBytes, [16..20] avgBitRate, [20..24] sampleRate
fn parse_alac_cookie(payload: &[u8]) -> Option<(u32, u32, u32)> {
    if payload.len() < 28 {
        return None;
    }
    let cfg = &payload[4..28];
    let bit_depth = cfg[5] as u32;
    let channels = cfg[9] as u32;
    let sample_rate = u32::from_be_bytes(cfg[20..24].try_into().ok()?);
    if sample_rate > 0 && bit_depth > 0 {
        Some((sample_rate, bit_depth, channels))
    } else {
        None
    }
}

fn patch_mvhd_duration(payload: &mut [u8], duration_ms: u64) -> u32 {
    if payload.len() < 24 {
        return 1000;
    }
    let version = payload[0];
    if version == 0 && payload.len() >= 20 {
        let ts = u32::from_be_bytes(payload[12..16].try_into().unwrap());
        let ts_eff = if ts == 0 { 1000 } else { ts };
        if duration_ms > 0 {
            let dur = ((duration_ms * ts_eff as u64) / 1000) as u32;
            payload[16..20].copy_from_slice(&dur.to_be_bytes());
        }
        ts_eff
    } else if version == 1 && payload.len() >= 32 {
        let ts = u32::from_be_bytes(payload[20..24].try_into().unwrap());
        let ts_eff = if ts == 0 { 1000 } else { ts };
        if duration_ms > 0 {
            let dur = (duration_ms * ts_eff as u64) / 1000;
            payload[24..32].copy_from_slice(&dur.to_be_bytes());
        }
        ts_eff
    } else {
        1000
    }
}

fn patch_tkhd_duration(payload: &mut [u8], duration_ms: u64, mvhd_timescale: u32) -> u32 {
    if payload.len() < 24 {
        return 1;
    }
    let version = payload[0];
    if version == 0 && payload.len() >= 24 {
        let track_id = u32::from_be_bytes(payload[12..16].try_into().unwrap());
        if duration_ms > 0 {
            let dur = ((duration_ms * mvhd_timescale as u64) / 1000) as u32;
            payload[20..24].copy_from_slice(&dur.to_be_bytes());
        }
        track_id
    } else if version == 1 && payload.len() >= 36 {
        let track_id = u32::from_be_bytes(payload[20..24].try_into().unwrap());
        if duration_ms > 0 {
            let dur = (duration_ms * mvhd_timescale as u64) / 1000;
            payload[28..36].copy_from_slice(&dur.to_be_bytes());
        }
        track_id
    } else {
        1
    }
}

fn patch_mdhd_duration(payload: &mut [u8], duration_ms: u64) {
    if payload.len() < 20 || duration_ms == 0 {
        return;
    }
    let version = payload[0];
    if version == 0 && payload.len() >= 20 {
        let ts = u32::from_be_bytes(payload[12..16].try_into().unwrap());
        if ts > 0 {
            let dur = ((duration_ms * ts as u64) / 1000) as u32;
            payload[16..20].copy_from_slice(&dur.to_be_bytes());
        }
    } else if version == 1 && payload.len() >= 32 {
        let ts = u32::from_be_bytes(payload[20..24].try_into().unwrap());
        if ts > 0 {
            let dur = (duration_ms * ts as u64) / 1000;
            payload[24..32].copy_from_slice(&dur.to_be_bytes());
        }
    }
}

#[derive(Debug)]
pub struct Fragment {
    pub leading: Vec<RawBox>, // emsg, prft
    pub moof: RawBox,
    pub mdat: RawBox,
}

/// Reads the next `moof` + `mdat` fragment from `r`. Returns `Ok(None)` on clean EOF.
pub fn read_next_fragment<R: Read>(r: &mut R) -> Result<Option<Fragment>, Mp4Error> {
    let mut leading = Vec::new();
    let mut moof: Option<RawBox> = None;

    loop {
        match read_box(r)? {
            None => {
                if moof.is_some() || !leading.is_empty() {
                    return Err(Mp4Error::Io(std::io::Error::new(
                        std::io::ErrorKind::UnexpectedEof,
                        "moof without matching mdat",
                    )));
                }
                return Ok(None);
            }
            Some(b) => match &b.box_type {
                b"moof" => moof = Some(b),
                b"emsg" | b"prft" => leading.push(b),
                b"mdat" => {
                    let moof = moof.ok_or_else(|| Mp4Error::Malformed("mdat without preceding moof".into()))?;
                    return Ok(Some(Fragment {
                        leading,
                        moof,
                        mdat: b,
                    }));
                }
                _ => {} // ignore sidx/free/etc. mid-stream
            },
        }
    }
}

struct ParsedTrun {
    data_offset: Option<i32>,
    sample_sizes: Vec<u32>,
    total_duration: u64,
}

/// Decrypts a fragment's `mdat` samples in-place via FairPlay CBCS, strips encryption boxes
/// (`senc`, `saiz`, `saio`, `pssh`, `seig`/`seam`), patches `mfhd`, `tfhd`, `tfdt`, and
/// adjusts every `trun.data_offset` to match the resized `moof`.
///
/// Returns `(encoded_fragment_bytes, next_accumulated_tfdt)`.
pub fn decrypt_and_patch_fragment(
    mut frag: Fragment,
    tenc: Option<&TencInfo>,
    default_sample_duration: u32,
    seq_num: u32,
    accumulated_tfdt: u64,
    session: &mut dyn FairPlayKeySession,
) -> Result<(Vec<u8>, u64), Mp4Error> {
    let old_moof_size = frag.moof.encoded_len() as i32;
    let mut moof_children = parse_children(&frag.moof.payload)?;

    // Strip pssh boxes from moof
    moof_children.retain(|b| &b.box_type != b"pssh");

    let mut total_frag_duration = 0u64;

    for mc in &mut moof_children {
        if &mc.box_type == b"mfhd" && mc.payload.len() >= 8 {
            // Patch mfhd.sequence_number to 0-based seq_num for VLC
            mc.payload[4..8].copy_from_slice(&seq_num.to_be_bytes());
        } else if &mc.box_type == b"traf" {
            let mut traf_children = parse_children(&mc.payload)?;

            // 1. Parse and patch tfhd
            let mut tfhd_default_dur = default_sample_duration;
            let mut tfhd_default_size = 0u32;
            for tc in &mut traf_children {
                if &tc.box_type == b"tfhd" {
                    let (dur, size) = parse_and_patch_tfhd(&mut tc.payload, default_sample_duration)?;
                    tfhd_default_dur = dur;
                    tfhd_default_size = size;
                }
            }

            // 2. Parse all trun boxes
            let mut truns: Vec<ParsedTrun> = Vec::new();
            for tc in &traf_children {
                if &tc.box_type == b"trun" {
                    let parsed = parse_trun(&tc.payload, tfhd_default_dur, tfhd_default_size)?;
                    total_frag_duration += parsed.total_duration;
                    truns.push(parsed);
                }
            }

            // 3. Decrypt samples in mdat if tenc is present
            if let Some(tenc) = tenc {
                let subsamples = find_and_parse_senc(&traf_children, tenc.default_per_sample_iv_size)?;

                let mut sample_idx = 0usize;
                for trun in &truns {
                    // trun.data_offset is relative to the start of moof; mdat payload starts at old_moof_size + 8
                    let mut mdat_pos = match trun.data_offset {
                        Some(off) => {
                            let rel = off - old_moof_size - 8;
                            if rel < 0 {
                                return Err(Mp4Error::Malformed(format!("negative mdat offset {rel}")));
                            }
                            rel as usize
                        }
                        None => 0usize,
                    };

                    for &sz in &trun.sample_sizes {
                        let end = mdat_pos + sz as usize;
                        if end > frag.mdat.payload.len() {
                            return Err(Mp4Error::Malformed(format!(
                                "sample {sample_idx} exceeds mdat ({end} > {})",
                                frag.mdat.payload.len()
                            )));
                        }
                        let ss = subsamples
                            .as_ref()
                            .and_then(|v| v.get(sample_idx))
                            .map(|v| v.as_slice());
                        decrypt_sample_in_place(&mut frag.mdat.payload[mdat_pos..end], ss, tenc, session)?;
                        mdat_pos = end;
                        sample_idx += 1;
                    }
                }
            }

            // 4. Strip encryption boxes from traf
            traf_children.retain(|b| {
                if &b.box_type == b"senc" || &b.box_type == b"saiz" || &b.box_type == b"saio" {
                    return false;
                }
                if &b.box_type == b"uuid" && b.payload.len() >= 16 && b.payload[..16] == UUID_SENC {
                    return false;
                }
                !is_encryption_sample_group(b)
            });

            // 5. Patch or insert version-1 tfdt right before the first trun
            let tfdt_box = make_tfdt_v1(accumulated_tfdt);
            if let Some(existing) = traf_children.iter_mut().find(|b| &b.box_type == b"tfdt") {
                *existing = tfdt_box;
            } else {
                let insert_pos = traf_children
                    .iter()
                    .position(|b| &b.box_type == b"trun")
                    .unwrap_or(traf_children.len());
                traf_children.insert(insert_pos, tfdt_box);
            }

            mc.payload = encode_children(&traf_children);
        }
    }

    // Re-encode moof to determine its new size, then adjust every trun.data_offset by size_diff
    let temp_moof_payload = encode_children(&moof_children);
    let new_moof_size = (8 + temp_moof_payload.len()) as i32;
    let size_diff = new_moof_size - old_moof_size;

    if size_diff != 0 {
        for mc in &mut moof_children {
            if &mc.box_type == b"traf" {
                let mut traf_children = parse_children(&mc.payload)?;
                for tc in &mut traf_children {
                    if &tc.box_type == b"trun" {
                        adjust_trun_data_offset(&mut tc.payload, size_diff);
                    }
                }
                mc.payload = encode_children(&traf_children);
            }
        }
    }

    frag.moof.payload = encode_children(&moof_children);

    let mut out = Vec::with_capacity(frag.moof.encoded_len() + frag.mdat.encoded_len() + 64);
    for l in &frag.leading {
        l.encode(&mut out);
    }
    frag.moof.encode(&mut out);
    frag.mdat.encode(&mut out);

    Ok((out, accumulated_tfdt + total_frag_duration))
}

fn make_tfdt_v1(base_media_decode_time: u64) -> RawBox {
    let mut payload = Vec::with_capacity(12);
    payload.extend_from_slice(&[1, 0, 0, 0]); // version = 1, flags = 0
    payload.extend_from_slice(&base_media_decode_time.to_be_bytes());
    RawBox {
        box_type: *b"tfdt",
        payload,
    }
}

fn parse_and_patch_tfhd(payload: &mut [u8], fallback_dur: u32) -> Result<(u32, u32), Mp4Error> {
    if payload.len() < 8 {
        return Err(Mp4Error::Malformed("tfhd too short".into()));
    }
    let flags = u32::from_be_bytes([0, payload[1], payload[2], payload[3]]);
    // Patch track_id = 1 (Apple CDN sometimes mutates track_id mid-stream)
    payload[4..8].copy_from_slice(&1u32.to_be_bytes());

    let mut pos = 8usize;
    if flags & 0x000001 != 0 {
        pos += 8; // base_data_offset
    }
    if flags & 0x000002 != 0 {
        // Patch sample_description_index = 1 (we deduplicated stsd to 1 entry)
        if pos + 4 <= payload.len() {
            payload[pos..pos + 4].copy_from_slice(&1u32.to_be_bytes());
        }
        pos += 4;
    }
    let mut default_dur = fallback_dur;
    if flags & 0x000008 != 0 && pos + 4 <= payload.len() {
        let d = u32::from_be_bytes(payload[pos..pos + 4].try_into().unwrap());
        if d > 0 {
            default_dur = d;
        }
        pos += 4;
    }
    let mut default_size = 0u32;
    if flags & 0x000010 != 0 && pos + 4 <= payload.len() {
        default_size = u32::from_be_bytes(payload[pos..pos + 4].try_into().unwrap());
    }
    Ok((default_dur, default_size))
}

fn parse_trun(payload: &[u8], default_dur: u32, default_size: u32) -> Result<ParsedTrun, Mp4Error> {
    if payload.len() < 8 {
        return Err(Mp4Error::Malformed("trun too short".into()));
    }
    let flags = u32::from_be_bytes([0, payload[1], payload[2], payload[3]]);
    let sample_count = u32::from_be_bytes(payload[4..8].try_into().unwrap()) as usize;
    let mut pos = 8usize;

    let data_offset = if flags & 0x000001 != 0 {
        if pos + 4 > payload.len() {
            return Err(Mp4Error::Malformed("trun data_offset truncated".into()));
        }
        let off = i32::from_be_bytes(payload[pos..pos + 4].try_into().unwrap());
        pos += 4;
        Some(off)
    } else {
        None
    };

    if flags & 0x000004 != 0 {
        pos += 4; // first_sample_flags
    }

    let has_dur = flags & 0x000100 != 0;
    let has_size = flags & 0x000200 != 0;
    let has_flags = flags & 0x000400 != 0;
    let has_cto = flags & 0x000800 != 0;

    let mut sample_sizes = Vec::with_capacity(sample_count);
    let mut total_duration = 0u64;

    for _ in 0..sample_count {
        let dur = if has_dur {
            if pos + 4 > payload.len() {
                return Err(Mp4Error::Malformed("trun sample duration truncated".into()));
            }
            let d = u32::from_be_bytes(payload[pos..pos + 4].try_into().unwrap());
            pos += 4;
            d
        } else {
            default_dur
        };
        total_duration += dur as u64;

        let sz = if has_size {
            if pos + 4 > payload.len() {
                return Err(Mp4Error::Malformed("trun sample size truncated".into()));
            }
            let s = u32::from_be_bytes(payload[pos..pos + 4].try_into().unwrap());
            pos += 4;
            s
        } else {
            default_size
        };
        sample_sizes.push(sz);

        if has_flags {
            pos += 4;
        }
        if has_cto {
            pos += 4;
        }
    }

    Ok(ParsedTrun {
        data_offset,
        sample_sizes,
        total_duration,
    })
}

fn adjust_trun_data_offset(payload: &mut [u8], delta: i32) {
    if payload.len() < 12 {
        return;
    }
    let flags = u32::from_be_bytes([0, payload[1], payload[2], payload[3]]);
    if flags & 0x000001 != 0 {
        let cur = i32::from_be_bytes(payload[8..12].try_into().unwrap());
        let updated = cur.wrapping_add(delta);
        payload[8..12].copy_from_slice(&updated.to_be_bytes());
    }
}

fn find_and_parse_senc(
    traf_children: &[RawBox],
    iv_size: u8,
) -> Result<Option<Vec<Vec<SubSamplePattern>>>, Mp4Error> {
    let senc_payload = traf_children.iter().find_map(|b| {
        if &b.box_type == b"senc" {
            Some(b.payload.as_slice())
        } else if &b.box_type == b"uuid" && b.payload.len() >= 20 && b.payload[..16] == UUID_SENC {
            Some(&b.payload[16..])
        } else {
            None
        }
    });

    let Some(data) = senc_payload else {
        return Ok(None);
    };
    if data.len() < 8 {
        return Err(Mp4Error::Malformed("senc box too short".into()));
    }

    let flags = u32::from_be_bytes([0, data[1], data[2], data[3]]);
    let sample_count = u32::from_be_bytes(data[4..8].try_into().unwrap()) as usize;
    let has_subsamples = (flags & 0x02) != 0;
    if !has_subsamples {
        return Ok(None);
    }

    let mut pos = 8usize;
    let mut out = Vec::with_capacity(sample_count);
    for _ in 0..sample_count {
        pos += iv_size as usize;
        if pos + 2 > data.len() {
            return Err(Mp4Error::Malformed("senc subsample_count truncated".into()));
        }
        let sub_count = u16::from_be_bytes(data[pos..pos + 2].try_into().unwrap()) as usize;
        pos += 2;
        let mut patterns = Vec::with_capacity(sub_count);
        for _ in 0..sub_count {
            if pos + 6 > data.len() {
                return Err(Mp4Error::Malformed("senc subsample entry truncated".into()));
            }
            let clear_bytes = u16::from_be_bytes(data[pos..pos + 2].try_into().unwrap());
            let protected_bytes = u32::from_be_bytes(data[pos + 2..pos + 6].try_into().unwrap());
            pos += 6;
            patterns.push(SubSamplePattern {
                clear_bytes,
                protected_bytes,
            });
        }
        out.push(patterns);
    }

    Ok(Some(out))
}

#[derive(Debug, Clone)]
pub struct AlacStreamConfig {
    pub magic_cookie: Vec<u8>,
    pub sample_rate: u32,
    pub bit_depth: u32,
    pub channels: u32,
    pub default_sample_duration: u32,
    pub default_sample_size: u32,
}

/// Streams raw ALAC packets sequentially from a decrypted fragmented MP4 (`ftyp`/`moov` + `moof`/`mdat`).
pub struct Mp4AlacReader<R: Read> {
    reader: R,
    config: AlacStreamConfig,
    pending_packets: VecDeque<Vec<u8>>,
    eof: bool,
}

impl<R: Read> Mp4AlacReader<R> {
    pub fn open(mut reader: R) -> Result<Self, Mp4Error> {
        let mut moov: Option<RawBox> = None;
        for _ in 0..64 {
            let Some(b) = read_box(&mut reader)? else {
                break;
            };
            if &b.box_type == b"moov" {
                moov = Some(b);
                break;
            }
        }
        let moov = moov.ok_or_else(|| Mp4Error::Malformed("no moov box in MP4 stream".into()))?;
        let moov_children = parse_children(&moov.payload)?;

        let mut magic_cookie: Option<Vec<u8>> = None;
        let mut meta: Option<(u32, u32, u32)> = None;
        let mut default_sample_duration = 4096u32;
        let mut default_sample_size = 0u32;

        for child in &moov_children {
            if &child.box_type == b"trak" {
                for tc in parse_children(&child.payload)? {
                    if &tc.box_type == b"mdia" {
                        for mc in parse_children(&tc.payload)? {
                            if &mc.box_type == b"minf" {
                                for minfc in parse_children(&mc.payload)? {
                                    if &minfc.box_type == b"stbl" {
                                        for sc in parse_children(&minfc.payload)? {
                                            if &sc.box_type == b"stsd" {
                                                if let Some((cookie, parsed_meta)) =
                                                    extract_alac_from_stsd(&sc.payload)?
                                                {
                                                    magic_cookie = Some(cookie);
                                                    meta = parsed_meta;
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            } else if &child.box_type == b"mvex" {
                for mc in parse_children(&child.payload)? {
                    if &mc.box_type == b"trex" && mc.payload.len() >= 20 {
                        let dur = u32::from_be_bytes(mc.payload[12..16].try_into().unwrap());
                        let sz = u32::from_be_bytes(mc.payload[16..20].try_into().unwrap());
                        if dur > 0 {
                            default_sample_duration = dur;
                        }
                        if sz > 0 {
                            default_sample_size = sz;
                        }
                    }
                }
            }
        }

        let magic_cookie =
            magic_cookie.ok_or_else(|| Mp4Error::Malformed("no ALAC magic cookie found in stsd".into()))?;
        let (sample_rate, bit_depth, channels) = meta
            .ok_or_else(|| Mp4Error::Malformed("invalid ALAC magic cookie metadata".into()))?;

        Ok(Self {
            reader,
            config: AlacStreamConfig {
                magic_cookie,
                sample_rate,
                bit_depth,
                channels,
                default_sample_duration,
                default_sample_size,
            },
            pending_packets: VecDeque::new(),
            eof: false,
        })
    }

    pub fn config(&self) -> &AlacStreamConfig {
        &self.config
    }

    pub fn next_packet(&mut self) -> Result<Option<Vec<u8>>, Mp4Error> {
        loop {
            if let Some(pkt) = self.pending_packets.pop_front() {
                return Ok(Some(pkt));
            }
            if self.eof {
                return Ok(None);
            }
            let Some(frag) = read_next_fragment(&mut self.reader)? else {
                self.eof = true;
                return Ok(None);
            };
            self.extract_fragment_packets(frag)?;
        }
    }

    fn extract_fragment_packets(&mut self, frag: Fragment) -> Result<(), Mp4Error> {
        let moof_size = frag.moof.encoded_len() as i32;
        let moof_children = parse_children(&frag.moof.payload)?;

        for mc in &moof_children {
            if &mc.box_type != b"traf" {
                continue;
            }
            let traf_children = parse_children(&mc.payload)?;
            let mut tfhd_dur = self.config.default_sample_duration;
            let mut tfhd_size = self.config.default_sample_size;

            for tc in &traf_children {
                if &tc.box_type == b"tfhd" {
                    let (dur, sz) = parse_tfhd_readonly(&tc.payload, tfhd_dur, tfhd_size)?;
                    tfhd_dur = dur;
                    tfhd_size = sz;
                }
            }

            let mut mdat_pos = 0usize;
            for tc in &traf_children {
                if &tc.box_type != b"trun" {
                    continue;
                }
                let trun = parse_trun(&tc.payload, tfhd_dur, tfhd_size)?;
                if let Some(off) = trun.data_offset {
                    let rel = off - moof_size - 8;
                    if rel < 0 {
                        return Err(Mp4Error::Malformed(format!("negative mdat offset {rel}")));
                    }
                    mdat_pos = rel as usize;
                }
                for &sz in &trun.sample_sizes {
                    let end = mdat_pos + sz as usize;
                    if end > frag.mdat.payload.len() {
                        return Err(Mp4Error::Malformed(format!(
                            "ALAC sample exceeds mdat ({end} > {})",
                            frag.mdat.payload.len()
                        )));
                    }
                    self.pending_packets
                        .push_back(frag.mdat.payload[mdat_pos..end].to_vec());
                    mdat_pos = end;
                }
            }
        }
        Ok(())
    }
}

type ExtractedAlac = Option<(Vec<u8>, Option<(u32, u32, u32)>)>;

fn extract_alac_from_stsd(payload: &[u8]) -> Result<ExtractedAlac, Mp4Error> {
    if payload.len() < 8 {
        return Err(Mp4Error::Malformed("stsd too short".into()));
    }
    let entries = parse_children(&payload[8..])?;
    for entry in &entries {
        if &entry.box_type != b"alac" || entry.payload.len() < 28 {
            continue;
        }
        for sb in parse_children(&entry.payload[28..])? {
            if &sb.box_type == b"alac" && sb.payload.len() >= 28 {
                let cookie = if sb.payload.len() >= 52
                    && (sb.payload.len() == 52 || &sb.payload[32..36] == b"chan")
                {
                    sb.payload[4..52].to_vec()
                } else {
                    sb.payload[4..28].to_vec()
                };
                let meta = parse_alac_cookie(&sb.payload);
                return Ok(Some((cookie, meta)));
            }
        }
    }
    Ok(None)
}

fn parse_tfhd_readonly(
    payload: &[u8],
    fallback_dur: u32,
    fallback_size: u32,
) -> Result<(u32, u32), Mp4Error> {
    if payload.len() < 8 {
        return Err(Mp4Error::Malformed("tfhd too short".into()));
    }
    let flags = u32::from_be_bytes([0, payload[1], payload[2], payload[3]]);
    let mut pos = 8usize;
    if flags & 0x000001 != 0 {
        pos += 8;
    }
    if flags & 0x000002 != 0 {
        pos += 4;
    }
    let mut default_dur = fallback_dur;
    if flags & 0x000008 != 0 && pos + 4 <= payload.len() {
        let d = u32::from_be_bytes(payload[pos..pos + 4].try_into().unwrap());
        if d > 0 {
            default_dur = d;
        }
        pos += 4;
    }
    let mut default_size = fallback_size;
    if flags & 0x000010 != 0 && pos + 4 <= payload.len() {
        let s = u32::from_be_bytes(payload[pos..pos + 4].try_into().unwrap());
        if s > 0 {
            default_size = s;
        }
    }
    Ok((default_dur, default_size))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    struct MockFairPlay(u8);
    impl FairPlayKeySession for MockFairPlay {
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

    fn make_box(ty: &[u8; 4], payload: Vec<u8>) -> RawBox {
        RawBox {
            box_type: *ty,
            payload,
        }
    }

    #[test]
    fn transforms_init_and_decrypts_cbcs_fragment() {
        // Build a synthetic ftyp + moov with 2 enca entries containing sinf(cbcs)
        let ftyp = make_box(b"ftyp", b"iso5\x00\x00\x00\x01iso5mp41".to_vec());

        let mut mvhd_p = vec![0u8; 20];
        mvhd_p[12..16].copy_from_slice(&1000u32.to_be_bytes()); // timescale = 1000
        let mvhd = make_box(b"mvhd", mvhd_p);

        let mut tkhd_p = vec![0u8; 24];
        tkhd_p[12..16].copy_from_slice(&1u32.to_be_bytes()); // track_id = 1
        let tkhd = make_box(b"tkhd", tkhd_p);

        let mut mdhd_p = vec![0u8; 20];
        mdhd_p[12..16].copy_from_slice(&44100u32.to_be_bytes());
        let mdhd = make_box(b"mdhd", mdhd_p);

        // sinf -> frma(alac) + schm(cbcs) + schi -> tenc(version=1, crypt=0, skip=0, iv=0)
        let frma = make_box(b"frma", b"alac".to_vec());
        let mut schm_p = vec![0u8; 8];
        schm_p[4..8].copy_from_slice(b"cbcs");
        let schm = make_box(b"schm", schm_p);
        let tenc_p = vec![1, 0, 0, 0, 0, 0, 1, 0]; // version=1, pattern=0, isProtected=1, ivSize=0
        let schi = make_box(b"schi", make_box(b"tenc", tenc_p).to_bytes());
        let sinf = make_box(b"sinf", encode_children(&[frma, schm, schi]));

        // ALAC cookie (44100 Hz, 24-bit, 2 ch)
        let mut alac_p = vec![0u8; 28];
        alac_p[4 + 5] = 24; // bitDepth
        alac_p[4 + 9] = 2; // channels
        alac_p[4 + 20..4 + 24].copy_from_slice(&44100u32.to_be_bytes());
        let alac_box = make_box(b"alac", alac_p);

        let mut enca_p = vec![0u8; 28];
        enca_p.extend_from_slice(&encode_children(&[alac_box, sinf]));
        let enca1 = make_box(b"enca", enca_p.clone());
        let enca2 = make_box(b"enca", enca_p);

        let mut stsd_p = vec![0u8; 8];
        stsd_p[4..8].copy_from_slice(&2u32.to_be_bytes());
        stsd_p.extend_from_slice(&encode_children(&[enca1, enca2]));
        let stsd = make_box(b"stsd", stsd_p);

        let stbl = make_box(b"stbl", stsd.to_bytes());
        let minf = make_box(b"minf", stbl.to_bytes());
        let mdia = make_box(b"mdia", encode_children(&[mdhd, minf]));
        let trak = make_box(b"trak", encode_children(&[tkhd, mdia]));
        let moov = make_box(b"moov", encode_children(&[mvhd, trak]));

        // Build a synthetic moof + mdat with 1 sample of 32 bytes encrypted with XOR 0x5A
        let mfhd = make_box(b"mfhd", vec![0, 0, 0, 0, 0, 0, 0, 1]); // seq = 1
        let tfhd = make_box(b"tfhd", vec![0, 0, 0, 0x02, 0, 0, 0, 2, 0, 0, 0, 2]); // track=2, sdi=2
        let senc = make_box(b"senc", vec![0, 0, 0, 0, 0, 0, 0, 1]); // 1 sample, no subsamples

        // Placeholder trun with data_offset=0, sample_count=1, sample_size=32
        let mut trun_p = vec![0, 0, 0x02, 0x01, 0, 0, 0, 1]; // flags: data_offset + sample_size
        trun_p.extend_from_slice(&0i32.to_be_bytes()); // data_offset patched below
        trun_p.extend_from_slice(&32u32.to_be_bytes()); // sample_size = 32
        let trun = make_box(b"trun", trun_p);

        let traf = make_box(b"traf", encode_children(&[tfhd, senc, trun]));
        let mut moof = make_box(b"moof", encode_children(&[mfhd, traf]));
        let orig_moof_len = moof.encoded_len() as i32;

        // Patch trun data_offset to orig_moof_len + 8 (start of mdat payload)
        let mut moof_c = parse_children(&moof.payload).unwrap();
        let mut traf_c = parse_children(&moof_c[1].payload).unwrap();
        adjust_trun_data_offset(&mut traf_c[2].payload, orig_moof_len + 8);
        moof_c[1].payload = encode_children(&traf_c);
        moof.payload = encode_children(&moof_c);

        let mdat = make_box(b"mdat", vec![0x5Au8; 32]);

        let mut stream = Vec::new();
        ftyp.encode(&mut stream);
        moov.encode(&mut stream);
        moof.encode(&mut stream);
        mdat.encode(&mut stream);

        let mut cursor = Cursor::new(stream);
        let init = read_and_transform_init(&mut cursor, 180_000).unwrap();
        assert!(init.tenc.is_some());
        assert_eq!(init.sample_rate, Some(44100));
        assert_eq!(init.bit_depth, Some(24));
        assert_eq!(init.channels, Some(2));
        // Ensure enca was converted to alac and mvex was injected
        assert!(init.init_bytes.windows(4).any(|w| w == b"mvex"));
        assert!(!init.init_bytes.windows(4).any(|w| w == b"sinf"));
        assert!(!init.init_bytes.windows(4).any(|w| w == b"enca"));

        let frag = read_next_fragment(&mut cursor).unwrap().unwrap();
        let mut mock = MockFairPlay(0x5A);
        let (out_frag, next_tfdt) =
            decrypt_and_patch_fragment(frag, init.tenc.as_ref(), init.default_sample_duration, 0, 0, &mut mock)
                .unwrap();
        assert_eq!(next_tfdt, 4096);
        assert!(!out_frag.windows(4).any(|w| w == b"senc"));
        assert!(out_frag.windows(4).any(|w| w == b"tfdt"));

        // Verify mdat payload is now all zeros (0x5A ^ 0x5A)
        let mut out_cur = Cursor::new(out_frag.clone());
        let out_moof = read_box(&mut out_cur).unwrap().unwrap();
        let out_mdat = read_box(&mut out_cur).unwrap().unwrap();
        assert_eq!(&out_moof.box_type, b"moof");
        assert_eq!(&out_mdat.box_type, b"mdat");
        assert!(out_mdat.payload.iter().all(|&b| b == 0));

        // Verify Mp4AlacReader extracts magic cookie and decrypted packets from combined stream
        let mut combined = init.init_bytes;
        combined.extend_from_slice(&out_frag);
        let mut alac_reader = Mp4AlacReader::open(Cursor::new(combined)).unwrap();
        assert_eq!(alac_reader.config().sample_rate, 44100);
        assert_eq!(alac_reader.config().bit_depth, 24);
        assert_eq!(alac_reader.config().channels, 2);
        assert_eq!(alac_reader.config().magic_cookie.len(), 24);
        let pkt = alac_reader.next_packet().unwrap().unwrap();
        assert_eq!(pkt.len(), 32);
        assert!(pkt.iter().all(|&b| b == 0));
        assert!(alac_reader.next_packet().unwrap().is_none());
    }
}
