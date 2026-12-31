//! `.ysm` containers: legacy YSGP V1/V2 (AES-128-CBC + zlib), the encrypted
//! legacy V3 (modified XChaCha + MT19937-64 + obfuscated zstd) and the new
//! YSGP2 chunk container (YSM 2.x, unencrypted with zstd chunks).

use crate::city::cityhash64_with_seed;
use aes::cipher::{BlockDecryptMut, KeyIvInit, block_padding::Pkcs7};
use md5::{Digest, Md5};
use std::io::Read;

type Aes128CbcDec = cbc::Decryptor<aes::Aes128>;

/// The magic at the start of a legacy container: ASCII `YSGP`.
const MAGIC: u32 = 0x5953_4750;
const VERSION_1: u32 = 1;
const VERSION_2: u32 = 2;

/// One decrypted container: its version and the files inside it, in archive order.
pub struct Container {
    pub version: u32,
    pub files: Vec<(String, Vec<u8>)>,
}

fn be_u32(data: &[u8], at: usize) -> Option<u32> {
    let bytes = data.get(at..at + 4)?;
    Some(u32::from_be_bytes(bytes.try_into().ok()?))
}

/// `java.util.Random`, the LCG V2 uses to derive the per-file key from the file's MD5.
struct JavaRandom {
    seed: u64,
}

impl JavaRandom {
    fn new(seed: i64) -> Self {
        Self {
            seed: (seed as u64 ^ 0x5DEEC_E66D) & ((1u64 << 48) - 1),
        }
    }
    fn next(&mut self, bits: u32) -> u32 {
        self.seed = self
            .seed
            .wrapping_mul(0x5DEEC_E66D)
            .wrapping_add(0xB)
            & ((1u64 << 48) - 1);
        (self.seed >> (48 - bits)) as u32
    }
    fn next_bytes(&mut self, out: &mut [u8]) {
        let mut i = 0;
        while i < out.len() {
            let mut rnd = self.next(32) as i32;
            let n = (out.len() - i).min(4);
            for _ in 0..n {
                out[i] = rnd as u8;
                rnd >>= 8;
                i += 1;
            }
        }
    }
}

fn aes_decrypt(key: &[u8], iv: &[u8], data: &[u8]) -> Result<Vec<u8>, String> {
    if data.is_empty() || data.len() % 16 != 0 {
        return Err(format!(
            "ciphertext length {} is not a whole number of blocks",
            data.len()
        ));
    }
    let mut buf = data.to_vec();
    let cipher = Aes128CbcDec::new_from_slices(key, iv).map_err(|e| e.to_string())?;
    let plain = cipher
        .decrypt_padded_mut::<Pkcs7>(&mut buf)
        .map_err(|_| "AES-CBC padding is invalid".to_owned())?;
    let len=plain.len();
    buf.truncate(len);
    Ok(buf)
}

const MAX_DECODED:usize=64<<20;
fn inflate(data: &[u8], limit:usize) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    flate2::read::ZlibDecoder::new(data).take((limit+1) as u64)
        .read_to_end(&mut out)
        .map_err(|e| format!("zlib: {e}"))?;
    if out.len()>limit {return Err("zlib model exceeds memory limit".into());}
    Ok(out)
}

fn base64_decode(text: &str) -> Result<String, String> {
    use base64::Engine as _;
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(text)
        .map_err(|e| format!("base64: {e}"))?;
    String::from_utf8(bytes).map_err(|e| format!("base64 name: {e}"))
}

fn md5_bytes(data: &[u8]) -> [u8; 16] {
    let digest = Md5::digest(data);
    let mut out = [0u8; 16];
    out.copy_from_slice(&digest);
    out
}

/// Reads a `YSGP` container of any supported generation. V1/V2 return their
/// archive files; V3 decrypts to the single binary model container; V4 (YSGP2)
/// returns its decoded chunks.
pub fn read(data: &[u8]) -> Result<Container, String> {
    if data.len()>MAX_DECODED {return Err("model input exceeds 64 MiB".into());}
    let Some(magic) = be_u32(data, 0) else {
        return Err("file is too short".into());
    };
    if magic != MAGIC {
        if data.starts_with(&V4_MAGIC) {
            let container = read_v4(data)?;
            return Ok(Container {
                version: 4,
                files: container.chunks,
            });
        }
        if data.starts_with(&[0xEF, 0xBB, 0xBF, b'Y', b'S', b'G', b'P', b'2']) {
            return Err("YSGP2 (YSM 2.x) .ysm is not supported yet".into());
        }
        if data.starts_with(&[0xEF, 0xBB, 0xBF, b'Y', b'S', b'G', b'P']) {
            let payload = read_v3(data)?;
            return Ok(Container {
                version: 3,
                files: vec![("decompressed".to_owned(), payload)],
            });
        }
        return Err("not a YSGP .ysm file".into());
    }
    let version = be_u32(data, 4).unwrap_or(0);
    if version != VERSION_1 && version != VERSION_2 {
        // A BOM-less V3 file passes the `YSGP` magic check and then reads
        // "\r\n\r\n" (or a line-ending-mangled variant) as its version word:
        // the same banner without the UTF-8 BOM some pipelines strip. Hand it
        // to the V3 reader, which parses either spelling and lets the file's
        // verification hash arbitrate — a mangled file then fails with the
        // honest corruption message instead of "unsupported version".
        if data[4..].starts_with(b"\r\n\r\n") || data[4..].starts_with(b"\n\n") {
            let payload = read_v3(data)?;
            return Ok(Container {
                version: 3,
                files: vec![("decompressed".to_owned(), payload)],
            });
        }
        return Err(format!("unsupported YSGP version {version}"));
    }
    if data.len() < 24 {
        return Err("file is too short for its header".into());
    }
    let payload = &data[24..];
    if &data[8..24] != md5_bytes(payload) {
        return Err("MD5 of the container does not match".into());
    }
    let files = if version == VERSION_1 {
        read_v1(payload)?
    } else {
        read_v2(payload)?
    };
    Ok(Container { version, files })
}

fn read_v1(payload: &[u8]) -> Result<Vec<(String, Vec<u8>)>, String> {
    let mut files = Vec::new();
    let mut remaining=MAX_DECODED;
    let mut offset = 0usize;
    while offset < payload.len() {
        let rest = &payload[offset..];
        let name_len = be_u32(rest, 0).ok_or("truncated name length")? as usize;
        let name = String::from_utf8_lossy(
            rest.get(4..4 + name_len).ok_or("truncated file name")?,
        )
        .into_owned();
        let at = 4 + name_len;
        let size = be_u32(rest, at).ok_or("truncated data length")? as usize;
        let key = rest.get(at + 4..at + 20).ok_or("truncated key")?;
        let iv = rest.get(at + 20..at + 36).ok_or("truncated iv")?;
        let cipher = rest.get(at + 36..at + 36 + size).ok_or("truncated data")?;
        let plain = aes_decrypt(key, iv, cipher)?;
        let decoded=inflate(&plain,remaining)?;
        remaining-=decoded.len();
        files.push((name,decoded));
        offset += at + 36 + size;
    }
    Ok(files)
}

fn read_v2(payload: &[u8]) -> Result<Vec<(String, Vec<u8>)>, String> {
    let mut files = Vec::new();
    let mut remaining=MAX_DECODED;
    let mut offset = 0usize;
    while offset < payload.len() {
        let rest = &payload[offset..];
        let name_len = be_u32(rest, 0).ok_or("truncated name length")? as usize;
        let name_b64 = rest.get(4..4 + name_len).ok_or("truncated file name")?;
        let name = base64_decode(&String::from_utf8_lossy(name_b64))?;
        let at = 4 + name_len;
        let size = be_u32(rest, at).ok_or("truncated data length")? as usize;
        let key_len = be_u32(rest, at + 4).ok_or("truncated key length")? as usize;
        if key_len != 0x20 {
            return Err(format!("V2 encrypted key length {key_len} is not 32"));
        }
        let cipher_key = rest.get(at + 8..at + 8 + key_len).ok_or("truncated key")?;
        let iv = rest
            .get(at + 8 + key_len..at + 8 + key_len + 16)
            .ok_or("truncated iv")?;
        let cipher = rest
            .get(at + 8 + key_len + 16..at + 8 + key_len + 16 + size)
            .ok_or("truncated data")?;
        // Key 2 is 16 bytes from java.util.Random seeded with the big-endian MD5 of the data.
        let md5 = md5_bytes(cipher);
        let mut seed: i64 = 0;
        for byte in md5 {
            seed = seed.wrapping_shl(8).wrapping_add(i64::from(byte));
        }
        let mut random = JavaRandom::new(seed);
        let mut key2 = [0u8; 16];
        random.next_bytes(&mut key2);
        let real_key = aes_decrypt(&key2, iv, cipher_key)?;
        if real_key.len() != 16 {
            return Err(format!("V2 file key length {} is not 16", real_key.len()));
        }
        let plain = aes_decrypt(&real_key, iv, cipher)?;
        let decoded=inflate(&plain,remaining)?;
        remaining-=decoded.len();
        files.push((name,decoded));
        offset += at + 8 + key_len + 16 + size;
    }
    Ok(files)
}

// ---------------------------------------------------------------------------
// Legacy V3: BOM + `YSGP...` text header, u32 crypto marker `3`, an encrypted
// binary body and a 64-byte tail (key[32] | iv[24] | CityHash64 file hash[8]).
// Body = ModifiedChaCha(SEED_RES_VERIFICATION) after MT19937-XOR; the result is
// a 16-bit masked padding length, padding, and an obfuscated zstd frame.
// ---------------------------------------------------------------------------

const SEED_RES_VERIFICATION: u64 = 0xA62B_1A2C_4384_2BC3;
const SEED_FILE_VERIFICATION: u64 = 0x9E55_99DB_80C6_7C29;

/// `xchacha_update_state`: folds a block hash into the cipher state and returns
/// the size of the next block (4096..8128 bytes).
fn xchacha_update_state(state: &mut [u32; 16], rounds: &mut u32, hash_v: u64) -> usize {
    *rounds = 10 * (hash_v % 3) as u32 + 10;
    let lo = (hash_v & 0xFFFF_FFFF) as u32;
    let hi = ((hash_v >> 32) & 0xFFFF_FFFF) as u32;
    for i in 4..16usize {
        if i % 2 == 0 {
            state[i] ^= lo;
        } else {
            state[i] ^= hi;
        }
    }
    (((hash_v & 0x3F) as usize | 0x40) << 6)
}

fn hchacha20(out: &mut [u8; 32], input: &[u8; 16], key: &[u8; 32], rounds: u32) {
    fn word(b: &[u8]) -> u32 {
        u32::from_le_bytes([b[0], b[1], b[2], b[3]])
    }
    let mut x = [0u32; 16];
    x[0] = 0x6170_7865;
    x[1] = 0x3320_646e;
    x[2] = 0x7962_2d32;
    x[3] = 0x6b20_6574;
    for i in 0..8 {
        x[4 + i] = word(&key[i * 4..]);
    }
    for i in 0..4 {
        x[12 + i] = word(&input[i * 4..]);
    }
    for _ in (0..rounds).step_by(2) {
        quarter_round(&mut x, 0, 4, 8, 12);
        quarter_round(&mut x, 1, 5, 9, 13);
        quarter_round(&mut x, 2, 6, 10, 14);
        quarter_round(&mut x, 3, 7, 11, 15);
        quarter_round(&mut x, 0, 5, 10, 15);
        quarter_round(&mut x, 1, 6, 11, 12);
        quarter_round(&mut x, 2, 7, 8, 13);
        quarter_round(&mut x, 3, 4, 9, 14);
    }
    for i in 0..4 {
        out[i * 4..i * 4 + 4].copy_from_slice(&x[i].to_le_bytes());
        out[16 + i * 4..16 + i * 4 + 4].copy_from_slice(&x[12 + i].to_le_bytes());
    }
}

fn quarter_round(x: &mut [u32; 16], a: usize, b: usize, c: usize, d: usize) {
    x[a] = x[a].wrapping_add(x[b]);
    x[d] = (x[d] ^ x[a]).rotate_left(16);
    x[c] = x[c].wrapping_add(x[d]);
    x[b] = (x[b] ^ x[c]).rotate_left(12);
    x[a] = x[a].wrapping_add(x[b]);
    x[d] = (x[d] ^ x[a]).rotate_left(8);
    x[c] = x[c].wrapping_add(x[d]);
    x[b] = (x[b] ^ x[c]).rotate_left(7);
}

/// The vendored XChaCha20 with a variable round count (10/20/30) chosen from a
/// CityHash of the key material.
struct XChaCha {
    input: [u32; 16],
    rounds: u32,
}

impl XChaCha {
    fn setup(key: &[u8], iv: &[u8; 24], rounds: u32) -> Self {
        let mut input = [0u32; 16];
        let mut subkey = [0u8; 32];
        let mut hchacha_input = [0u8; 16];
        hchacha_input.copy_from_slice(&iv[..16]);
        hchacha20(&mut subkey, &hchacha_input, key.try_into().unwrap(), rounds);
        input[0] = 0x6170_7865;
        input[1] = 0x3320_646e;
        input[2] = 0x7962_2d32;
        input[3] = 0x6b20_6574;
        for i in 0..8 {
            input[4 + i] = u32::from_le_bytes(subkey[i * 4..i * 4 + 4].try_into().unwrap());
        }
        input[14] = u32::from_le_bytes(iv[16..20].try_into().unwrap());
        input[15] = u32::from_le_bytes(iv[20..24].try_into().unwrap());
        Self { input, rounds }
    }

    /// XORs `data` in place with the keystream, advancing the counter like
    /// `xchacha_encrypt_bytes`/`xchacha_decrypt_bytes`.
    fn xor(&mut self, data: &mut [u8]) {
        let mut block = [0u32; 16];
        let mut key = self.input;
        let mut at = 0usize;
        while at < data.len() {
            let n = (data.len() - at).min(64);
            block.copy_from_slice(&key);
            for _ in (0..self.rounds).step_by(2) {
                quarter_round(&mut block, 0, 4, 8, 12);
                quarter_round(&mut block, 1, 5, 9, 13);
                quarter_round(&mut block, 2, 6, 10, 14);
                quarter_round(&mut block, 3, 7, 11, 15);
                quarter_round(&mut block, 0, 5, 10, 15);
                quarter_round(&mut block, 1, 6, 11, 12);
                quarter_round(&mut block, 2, 7, 8, 13);
                quarter_round(&mut block, 3, 4, 9, 14);
            }
            for i in 0..16 {
                block[i] = block[i].wrapping_add(key[i]);
            }
            for i in 0..n {
                data[at + i] ^= (block[i / 4] >> ((i % 4) * 8)) as u8;
            }
            key[12] = key[12].wrapping_add(1);
            if key[12] == 0 {
                key[13] = key[13].wrapping_add(1);
            }
            at += n;
        }
        self.input[12] = key[12];
        self.input[13] = key[13];
    }
}

/// `ModifiedChaChaDecrypt`: the block size chain and round counts are driven by
/// CityHash64WithSeed of the key+iv, then of every decrypted block.
pub fn modified_chacha_decrypt(
    data: &[u8],
    key: &[u8],
    iv: &[u8; 24],
    seed: u64,
) -> Result<Vec<u8>, String> {
    if key.len() != 32 {
        return Err(format!("V3 key length {} is not 32", key.len()));
    }
    let mut key_iv = Vec::with_capacity(56);
    key_iv.extend_from_slice(key);
    key_iv.extend_from_slice(iv);
    let hash2 = cityhash64_with_seed(&key_iv, seed);

    let mut next_round_size = (((hash2 & 0x3f) | 0x40) as usize) << 6;
    let mut state = XChaCha::setup(key, iv, 10 * (hash2 % 3) as u32 + 10);
    let mut out = Vec::with_capacity(data.len());
    let mut block_pointer = 0usize;
    while block_pointer < data.len() {
        if block_pointer + next_round_size > data.len() {
            next_round_size = data.len() - block_pointer;
        }
        let mut chunk = data[block_pointer..block_pointer + next_round_size].to_vec();
        state.xor(&mut chunk);
        let res_hash = cityhash64_with_seed(&chunk, seed);
        next_round_size = xchacha_update_state(&mut state.input, &mut state.rounds, res_hash);
        out.extend_from_slice(&chunk);
        block_pointer += chunk.len();
    }
    Ok(out)
}

/// `std::mt19937_64` (Mersenne Twister, 64-bit), used as a keystream XOR.
pub struct Mt19937_64 {
    mt: [u64; 312],
    index: usize,
}

impl Mt19937_64 {
    pub fn new(seed: u64) -> Self {
        let mut mt = [0u64; 312];
        mt[0] = seed;
        for i in 1..312 {
            let prev = mt[i - 1];
            mt[i] = 6364_1362_2384_6793_005u64
                .wrapping_mul(prev ^ (prev >> 62))
                .wrapping_add(i as u64);
        }
        Self { mt, index: 312 }
    }

    pub fn next(&mut self) -> u64 {
        if self.index >= 312 {
            self.twist();
        }
        let x = self.mt[self.index];
        self.index += 1;
        let mut y = x ^ ((x >> 29) & 0x5555_5555_5555_5555);
        y ^= (y << 17) & 0x71D6_7FFF_EDA6_0000;
        y ^= (y << 37) & 0xFFF7_EEE0_0000_0000;
        y ^= y >> 43;
        y
    }

    fn twist(&mut self) {
        const UP: u64 = 0xFFFF_FFFF_8000_0000;
        const LOW: u64 = 0x7FFF_FFFF;
        for i in 0..312 {
            // In-place, exactly as [rand.eng.mers]/7 specifies: the second
            // half of the array reads values this pass already wrote.
            let combined = (self.mt[i] & UP) | (self.mt[(i + 1) % 312] & LOW);
            let x = combined >> 1;
            let mag = if combined & 1 != 0 {
                0xB502_6F5A_A966_19E9
            } else {
                0
            };
            self.mt[i] = self.mt[(i + 156) % 312] ^ x ^ mag;
        }
        self.index = 0;
    }
}

/// `MT19937Xor_Decrypt`: a `std::mt19937_64` seeded from CityHash of key+iv.
pub fn mt19937_xor_decrypt(data: &[u8], key: &[u8], iv: &[u8; 24]) -> Vec<u8> {
    let mut key_iv = Vec::with_capacity(56);
    key_iv.extend_from_slice(key);
    key_iv.extend_from_slice(iv);
    let seed = cityhash64_with_seed(&key_iv, 0xD017_CBBA_7B5D_3581);
    let mut mt = Mt19937_64::new(seed);
    let mut out = data.to_vec();
    let mut rnd = 0u64;
    let mut left = 0usize;
    for byte in out.iter_mut() {
        if left == 0 {
            rnd = mt.next();
            left = 8;
        }
        *byte ^= rnd as u8;
        rnd >>= 8;
        left -= 1;
    }
    out
}

/// `YsmZstd::wash`: rewrites the obfuscated block headers back into standard
/// zstd ones (block types rotated, sizes XORed with 0xD4E9) and clears the
/// frame checksum flag so the xxhash tail can be ignored.
pub fn ysm_zstd_wash(data: &[u8]) -> Result<Vec<u8>, String> {
    if data.len() < 5 {
        return Err("zstd data is too short".into());
    }
    let mut out = data.to_vec();
    let magic = u32::from_le_bytes(out[0..4].try_into().unwrap());
    if magic != 0xFD2F_B528 {
        return Err("not a zstd frame after decryption".into());
    }
    let fhd = out[4];
    out[4] = fhd & 0xFB;

    // Frame header length: FHD + window descriptor + dict id + frame content size.
    let fcs_field = fhd & 3;
    let single_segment = (fhd >> 5) & 1 == 1;
    let dict_id_size = match fhd & 3 {
        1 => 1,
        2 => 2,
        3 => 4,
        _ => 0,
    };
    let fcs_size = match (fhd >> 6) & 3 {
        0 if single_segment => 1,
        0 => 0,
        1 => 2,
        2 => 4,
        _ => 8,
    };
    let window_desc_size = usize::from(!single_segment);
    let frame_header_size = 1 + window_desc_size + dict_id_size + fcs_size;
    let mut offset = 4 + frame_header_size;

    while offset + 3 <= out.len() {
        let b0 = out[offset] as u32;
        let b1 = out[offset + 1] as u32;
        let b2 = out[offset + 2] as u32;
        let last_block = (b0 >> 7) & 1;
        let block_type_ysm = (b0 >> 5) & 3;
        let raw_size = ((b0 & 0x1F) << 16) | b1 | (b2 << 8);
        let c_size = raw_size ^ 0xD4E9;
        let block_type_std = match block_type_ysm {
            0 => 2, // compressed
            1 => 1, // RLE
            2 => 3, // reserved
            _ => 0, // raw
        };
        let std_header = last_block | (block_type_std << 1) | (c_size << 3);
        out[offset] = std_header as u8;
        out[offset + 1] = (std_header >> 8) as u8;
        out[offset + 2] = (std_header >> 16) as u8;
        let block_data_size = if block_type_std == 1 { 1 } else { c_size } as usize;
        offset += 3 + block_data_size;
        if last_block == 1 {
            break;
        }
    }
    Ok(out)
}

pub fn zstd_decompress(data: &[u8]) -> Result<Vec<u8>, String> {
    let mut decoder =
        ruzstd::decoding::StreamingDecoder::new(std::io::Cursor::new(data)).map_err(|e| format!("zstd: {e}"))?;
    let mut out = Vec::new();
    decoder.take((MAX_DECODED+1) as u64)
        .read_to_end(&mut out)
        .map_err(|e| format!("zstd: {e}"))?;
    if out.len()>MAX_DECODED {return Err("zstd model exceeds memory limit".into());}
    Ok(out)
}

/// Decrypts a legacy V3 `.ysm` to the decompressed binary model container
/// (what the reference parser stores in `m_decompressed`).
pub fn read_v3(full: &[u8]) -> Result<Vec<u8>, String> {
    // The UTF-8 BOM is part of the on-disk format, but some editors and
    // download pipelines strip it. Structure offsets are relative to the
    // banner either way; the verification hash covers what the writer wrote,
    // so it runs on `full` — with its BOM when the file has one.
    let body = full
        .strip_prefix(&[0xEF, 0xBB, 0xBF][..])
        .unwrap_or(full);
    if !body.starts_with(b"YSGP") {
        return Err("not a V3 YSGP file".into());
    }
    let data = body;
    let Some(header_len) = data.iter().position(|&b| b == 0) else {
        return Err("V3 header has no terminator".into());
    };
    let header = &data[..header_len];
    let pos = header
        .windows(8)
        .position(|w| w == b"<format>")
        .ok_or("V3 header has no <format>")?;
    let mut at = pos + 8;
    while at < header.len() && (header[at] == b' ' || header[at] == b'\t') {
        at += 1;
    }
    let start = at;
    while at < header.len() && header[at].is_ascii_digit() {
        at += 1;
    }
    if at == start {
        return Err("V3 <format> is not a number".into());
    }
    let _format: u32 = std::str::from_utf8(&header[start..at])
        .ok()
        .and_then(|s| s.parse().ok())
        .ok_or("bad <format>")?;

    if data.len() < 8 + 24 + 32 + 8 {
        return Err("V3 file is too short".into());
    }
    let tail = full.len() - 64;
    let key = &full[tail..tail + 32];
    let iv: [u8; 24] = full[tail + 32..tail + 56].try_into().unwrap();
    let file_hash = u64::from_le_bytes(full[tail + 56..tail + 64].try_into().unwrap());
    let expect = cityhash64_with_seed(&full[..full.len() - 8], SEED_FILE_VERIFICATION);
    if expect != file_hash {
        return Err("V3 file hash does not match".into());
    }

    let crypto = u32::from_le_bytes(
        data.get(header_len + 1..header_len + 5)
            .ok_or("V3 binary data is missing")?
            .try_into()
            .unwrap(),
    );
    if crypto != 3 {
        return Err(format!("V3 crypto marker is {crypto}, not 3"));
    }
    let binary = &data[header_len + 5..tail];

    let chacha = modified_chacha_decrypt(binary, key, &iv, SEED_RES_VERIFICATION)?;
    let xorred = mt19937_xor_decrypt(&chacha, key, &iv);
    if xorred.len() < 2 {
        return Err("V3 payload is too short".into());
    }
    let n = (u16::from_le_bytes([xorred[0], xorred[1]]) & 0x3ff) as usize;
    if xorred.len() < 2 + n {
        return Err("V3 payload padding exceeds data".into());
    }
    let washed = ysm_zstd_wash(&xorred[2 + n..])?;
    zstd_decompress(&washed)
}

// ---------------------------------------------------------------------------
// YSGP2 (YSM 2.x): UTF-8 BOM + `YSGP2\n\n` magic, a NUL-terminated summary
// line, a 64-byte header, a property list, a chunk table and aligned chunk
// data. Not encrypted; `zstd` chunks decompress as standard frames.
// ---------------------------------------------------------------------------

const V4_MAGIC: [u8; 10] = [0xEF, 0xBB, 0xBF, b'Y', b'S', b'G', b'P', b'2', b'\n', b'\n'];
const V4_MAX_DECODED_CHUNK: usize = MAX_DECODED;

pub struct V4Container {
    pub version: String,
    pub schema: String,
    pub chunks: Vec<(String, Vec<u8>)>,
}

struct V4Cursor<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> V4Cursor<'a> {
    fn new(data: &'a [u8], pos: usize) -> Self {
        Self { data, pos }
    }
    fn take(&mut self, n: usize) -> Result<&'a [u8], String> {
        if self.pos + n > self.data.len() {
            return Err("YSGP2 data is truncated".into());
        }
        let out = &self.data[self.pos..self.pos + n];
        self.pos += n;
        Ok(out)
    }
    fn u8(&mut self) -> Result<u8, String> {
        Ok(self.take(1)?[0])
    }
    fn u16(&mut self) -> Result<u16, String> {
        Ok(u16::from_le_bytes(self.take(2)?.try_into().unwrap()))
    }
    fn i16(&mut self) -> Result<i16, String> {
        Ok(i16::from_le_bytes(self.take(2)?.try_into().unwrap()))
    }
    fn i32(&mut self) -> Result<i32, String> {
        Ok(i32::from_le_bytes(self.take(4)?.try_into().unwrap()))
    }
    fn fixed_string(&mut self, width: usize) -> Result<String, String> {
        let raw = self.take(width)?;
        let end = raw.iter().position(|&b| b == 0).unwrap_or(width);
        Ok(String::from_utf8_lossy(&raw[..end]).into_owned())
    }
    fn short_string(&mut self) -> Result<String, String> {
        let len = self.u8()? as usize;
        Ok(String::from_utf8_lossy(self.take(len)?).into_owned())
    }
}

/// Decodes a YSGP2 container: the chunk table plus every chunk's payload
/// (`zstd` chunks decompressed, `raw` chunks copied).
pub fn read_v4(data: &[u8]) -> Result<V4Container, String> {
    read_v4_cached(data, None)
}

pub fn read_v4_cached(data: &[u8], cached: Option<Container>) -> Result<V4Container, String> {
    if !data.starts_with(&V4_MAGIC) {
        return Err("not a YSGP2 file".into());
    }
    let summary_start = V4_MAGIC.len();
    let Some(summary_len) = data[summary_start..].iter().position(|&b| b == 0) else {
        return Err("YSGP2 summary has no terminator".into());
    };
    let header_offset = summary_start + summary_len + 1;

    let mut header = V4Cursor::new(data, header_offset);
    let header_size = header.u16()? as usize;
    if header_size < 64 {
        return Err(format!("YSGP2 header size {header_size} is below the minimum"));
    }
    let major = header.u8()?;
    let minor = header.u16()?;
    let patch = header.u16()?;
    let qualifier = header.fixed_string(13)?;
    let schema = header.fixed_string(32)?;
    let property_count = header.i16()?;
    let chunk_count = header.i16()?;
    let property_size = header.i32()? as usize;
    let table_size = header.i32()? as usize;
    if property_count < 0 || chunk_count <= 0 || table_size == 0 {
        return Err("YSGP2 header has invalid sizes".into());
    }

    let property_offset = header_offset + header_size;
    let table_offset = property_offset + property_size;
    let data_offset = table_offset + table_size;
    if data_offset > data.len() {
        return Err("YSGP2 chunk table exceeds the file".into());
    }

    let mut properties = V4Cursor::new(data, property_offset);
    for _ in 0..property_count {
        let _type = properties.i16()?;
        let _name = properties.short_string()?;
    }

    // Container 0.1.x (pre-1.0) is the current YSGP2 schema; reject unknown
    // future majors rather than silently mis-decoding their chunk tables.
    if major > 1 || (major == 0 && minor > 1) {
        return Err(format!("YSGP2 container version {major}.{minor}.{patch} is not supported"));
    }

    let mut table = V4Cursor::new(data, table_offset);
    let mut entries = Vec::new();
    let mut cursor = data_offset;
    let mut decoded_total=0usize;
    for index in 0..chunk_count {
        let type_ = table.short_string()?;
        let encoding = table.short_string()?;
        let size = table.i32()?;
        let decode_size = table.i32()?;
        let _flags = table.i32()?;
        let shift = table.u8()?;
        let hash: [u8; 32] = table.take(32)?.try_into().unwrap();
        if size < 0 || shift > 8 {
            return Err("YSGP2 chunk table has an invalid entry".into());
        }
        let alignment = 1usize << shift;
        let offset = cursor + (alignment - cursor % alignment) % alignment;
        if offset > data.len() || size as usize > data.len() - offset {
            return Err("YSGP2 chunk data is out of bounds".into());
        }
        if index == 0 {
            // `AssetContainerReader`: the first chunk must be `verification`,
            // with a zero hash and a 32-byte BLAKE3 preamble digest plus a
            // little-endian signature length.
            if type_ != "verification" || hash != [0u8; 32] || size < 34 || shift != 0 {
                return Err("YSGP2 verification chunk descriptor is invalid".into());
            }
        }
        let decoded=if encoding=="zstd" {
            if decode_size<0 {return Err("negative YSGP2 decoded size".into());}
            decode_size as usize
        } else {size as usize};
        decoded_total=decoded_total.checked_add(decoded).ok_or("YSGP2 size overflow")?;
        if decoded_total>MAX_DECODED {return Err("YSGP2 model exceeds 64 MiB decoded limit".into());}
        cursor = offset + size as usize;
        entries.push((type_, encoding, offset, size as usize, decode_size, hash));
    }
    if entries.first().is_none_or(|(type_, ..)| type_ != "verification") {
        return Err("YSGP2 verification chunk is missing".into());
    }

    let mut chunks = Vec::new();
    let mut cached = cached.filter(|c| c.version == 4).map(|c| c.files.into_iter());
    for (index, (type_, encoding, offset, size, decode_size, hash)) in entries.iter().enumerate() {
        let stored = &data[*offset..*offset + *size];
        let candidate = cached.as_mut().and_then(|entries| entries.next());
        let payload = if encoding == "zstd" {
            if *decode_size < 0 || *decode_size as usize > V4_MAX_DECODED_CHUNK {
                return Err(format!("YSGP2 chunk {type_} has an invalid decode size"));
            }
            // Verify decoded bytes against the original authenticated chunk
            // table. Never substitute a cached verification chunk, or a
            // chunk whose original hash is absent.
            let decoded = match candidate {
                Some((name, payload)) if index != 0 && hash != &[0u8;32]
                    && name == *type_ && payload.len() == *decode_size as usize
                    && blake3::hash(&payload).as_bytes() == hash => payload,
                _ => zstd_decompress(stored)?,
            };
            if decoded.len() != *decode_size as usize {
                return Err(format!(
                    "YSGP2 chunk {type_} decoded to {} bytes, expected {decode_size}",
                    decoded.len()
                ));
            }
            decoded
        } else {
            stored.to_vec()
        };
        if index == 0 {
            if encoding != "BLAKE3" && encoding != "ED25519" {
                return Err(format!("YSGP2 verification method {encoding} is not supported"));
            }
            let expected: [u8; 32] = payload[..32].try_into().unwrap();
            let sig_len = u16::from_le_bytes(payload[32..34].try_into().unwrap()) as usize;
            if 34 + sig_len != payload.len() {
                return Err("YSGP2 verification signature length is invalid".into());
            }
            let input = &data[..data_offset];
            let actual = blake3::hash(input);
            if actual.as_bytes() != &expected {
                return Err("YSGP2 preamble verification failed".into());
            }
            let status = crate::signature::verify(input, &payload[34..]);
            if crate::signature::strict()
                && matches!(
                    status,
                    crate::signature::Status::Untrusted | crate::signature::Status::Malformed
                )
            {
                return Err(format!("YSGP2 Ed25519 signature verification failed: {status:?}"));
            }
        } else if hash != &[0u8; 32] && blake3::hash(&payload).as_bytes() != hash {
            return Err(format!("YSGP2 chunk {type_} data hash mismatch"));
        }
        chunks.push((type_.clone(), payload));
    }

    let mut version = format!("{major}.{minor}.{patch}");
    if !qualifier.is_empty() {
        version.push('-');
        version.push_str(&qualifier);
    }
    Ok(V4Container {
        version,
        schema,
        chunks: chunks,
    })
}

/// Test-only helper: wash an obfuscated frame and decompress it.
pub fn ysm_zstd_decode(data: &[u8]) -> Result<Vec<u8>, String> {
    zstd_decompress(&ysm_zstd_wash(data)?)
}

#[test]
fn v4_cached_chunk_is_verified_against_original_and_bad_cache_falls_back() {
    fn entry(out:&mut Vec<u8>, kind:&str, encoding:&str, len:usize, decoded:usize, hash:[u8;32]) {
        out.push(kind.len() as u8);out.extend_from_slice(kind.as_bytes());
        out.push(encoding.len() as u8);out.extend_from_slice(encoding.as_bytes());
        out.extend_from_slice(&(len as i32).to_le_bytes());
        out.extend_from_slice(&(decoded as i32).to_le_bytes());
        out.extend_from_slice(&0i32.to_le_bytes()); out.push(0);out.extend_from_slice(&hash);
    }
    let plain=b"sample decoded geometry and animation data";
    let mut compressed=vec![0x28,0xb5,0x2f,0xfd,0x20,plain.len() as u8];
    let block=((plain.len() as u32)<<3)|1;
    compressed.extend_from_slice(&block.to_le_bytes()[..3]);compressed.extend_from_slice(plain);
    assert_eq!(zstd_decompress(&compressed).unwrap(),plain);
    let mut table=Vec::new();
    entry(&mut table,"verification","BLAKE3",34,34,[0;32]);
    entry(&mut table,"sample","zstd",compressed.len(),plain.len(),*blake3::hash(plain).as_bytes());
    let mut source=V4_MAGIC.to_vec();source.push(0);
    let header=source.len();source.extend_from_slice(&64u16.to_le_bytes());
    source.push(0);source.extend_from_slice(&1u16.to_le_bytes());source.extend_from_slice(&0u16.to_le_bytes());
    source.extend_from_slice(&[0;13]);source.extend_from_slice(&[0;32]);
    source.extend_from_slice(&0i16.to_le_bytes());source.extend_from_slice(&2i16.to_le_bytes());
    source.extend_from_slice(&0i32.to_le_bytes());source.extend_from_slice(&(table.len() as i32).to_le_bytes());
    assert_eq!(source.len()-header,64);
    source.extend_from_slice(&table);
    let digest=*blake3::hash(&source).as_bytes();source.extend_from_slice(&digest);source.extend_from_slice(&0u16.to_le_bytes());
    source.extend_from_slice(&compressed);
    let cold=read_v4(&source).unwrap();
    let cache=Container{version:4,files:cold.chunks.clone()};
    assert_eq!(read_v4_cached(&source,Some(cache)).unwrap().chunks,cold.chunks);
    let mut bad=Container{version:4,files:cold.chunks.clone()};bad.files[1].1[0]^=1;
    assert_eq!(read_v4_cached(&source,Some(bad)).unwrap().chunks,cold.chunks);
    let mut modified=source.clone();modified[header+7]^=1;
    assert!(read_v4_cached(&modified,Some(Container{version:4,files:cold.chunks})).is_err());
}

#[test]
fn v1_decoded_cache_roundtrip_skips_repeated_aes_and_inflate() {
    use aes::cipher::BlockEncryptMut;
    use std::io::Write;
    let plain: Vec<u8> = (0..(1024*1024)).map(|i|(i%251) as u8).collect();
    let mut zlib = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
    zlib.write_all(&plain).unwrap();
    let compressed = zlib.finish().unwrap();
    let key = [3u8;16];let iv = [7u8;16];
    let mut buffer=vec![0;compressed.len()+16];buffer[..compressed.len()].copy_from_slice(&compressed);
    let encrypted=cbc::Encryptor::<aes::Aes128>::new_from_slices(&key,&iv).unwrap()
        .encrypt_padded_mut::<Pkcs7>(&mut buffer,compressed.len()).unwrap().to_vec();
    let name=b"main.json";let mut payload=Vec::new();
    payload.extend_from_slice(&(name.len() as u32).to_be_bytes());payload.extend_from_slice(name);
    payload.extend_from_slice(&(encrypted.len() as u32).to_be_bytes());payload.extend_from_slice(&key);
    payload.extend_from_slice(&iv);payload.extend_from_slice(&encrypted);
    let mut source=b"YSGP".to_vec();source.extend_from_slice(&1u32.to_be_bytes());
    source.extend_from_slice(&md5_bytes(&payload));source.extend_from_slice(&payload);
    let before=std::time::Instant::now();let cold=read(&source).unwrap();let cold_time=before.elapsed();
    assert_eq!(cold.files[0].1,plain);
    let digest=blake3::hash(&source);
    let packet=crate::storage::DecodedCache::encode(digest.as_bytes(),&cold).unwrap();
    let before=std::time::Instant::now();
    let warm=crate::storage::DecodedCache::decode(digest.as_bytes(),&packet).unwrap();
    let warm_time=before.elapsed();
    assert_eq!(warm.files,cold.files);
    println!("synthetic 1 MiB cold AES+inflate {cold_time:?}; warm cache validate+decode {warm_time:?} (no filesystem I/O)");
}

#[test]
fn zlib_limit_rejects_expansion_before_full_output() {
    use std::io::Write;
    let mut enc=flate2::write::ZlibEncoder::new(Vec::new(),flate2::Compression::default());
    enc.write_all(&[7u8;4096]).unwrap();
    let packed=enc.finish().unwrap();
    assert!(inflate(&packed,1024).is_err());
    assert_eq!(inflate(&packed,4096).unwrap(),vec![7u8;4096]);
}
