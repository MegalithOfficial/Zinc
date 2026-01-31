use base64::Engine;
use blake2::{Blake2b512, Digest};
use ed25519_dalek::{Signature, VerifyingKey};

#[derive(Clone)]
pub struct Key {
    pub id: [u8; 8],
    pub key: VerifyingKey,
}

#[derive(Clone)]
pub struct ParsedSignature {
    pub algorithm: [u8; 2],
    pub key_id: [u8; 8],
    pub signature: Signature,
    pub trusted_comment: Vec<u8>,
    pub global_signature: Signature,
}

pub fn parse_key_b64(key_string: &str) -> Result<Key, String> {
    let key_info = base64::engine::general_purpose::STANDARD
        .decode(key_string)
        .map_err(|e| format!("invalid base64 key: {e}"))?;
    if key_info.len() < 10 {
        return Err("invalid minisign key: too short".into());
    }

    let mut id = [0u8; 8];
    id.copy_from_slice(&key_info[2..10]);

    let key_bytes = &key_info[10..];
    let key = VerifyingKey::from_bytes(
        key_bytes
            .try_into()
            .map_err(|_| "invalid public key length")?,
    )
    .map_err(|e| format!("invalid public key: {e}"))?;

    Ok(Key { id, key })
}

pub fn parse_signature(sig_buf: &[u8]) -> Result<ParsedSignature, String> {
    let untrusted_header = b"untrusted comment:";
    let trusted_header = b"trusted comment:";

    let mut start = 0usize;
    if sig_buf.len() >= 3 && sig_buf[0..3] == [0xEF, 0xBB, 0xBF] {
        start = 3; // UTF-8 BOM
    }
    while start < sig_buf.len() && sig_buf[start].is_ascii_whitespace() {
        start += 1;
    }

    if !sig_buf[start..].starts_with(untrusted_header) {
        let preview = preview_bytes(sig_buf);
        return Err(format!(
            "invalid minisign signature: bad untrusted comment header (starts with: {preview})"
        ));
    }

    let mut cursor = start + untrusted_header.len();
    if cursor < sig_buf.len() && sig_buf[cursor] == b' ' {
        cursor += 1;
    }
    let untrusted_end = find_newline(sig_buf, cursor)?;
    cursor = untrusted_end + 1;

    let sig_info_end = find_newline(sig_buf, cursor)?;
    let sig_info_b64 = &sig_buf[cursor..trim_crlf_end(sig_buf, cursor, sig_info_end)];
    let sig_info = base64::engine::general_purpose::STANDARD
        .decode(sig_info_b64)
        .map_err(|e| format!("invalid minisign signature: {e}"))?;
    cursor = sig_info_end + 1;

    if sig_info.len() < 10 + 64 {
        return Err("invalid minisign signature: bad signature info length".into());
    }

    let mut algorithm = [0u8; 2];
    algorithm.copy_from_slice(&sig_info[0..2]);

    let mut key_id = [0u8; 8];
    key_id.copy_from_slice(&sig_info[2..10]);

    let mut sig_bytes = [0u8; 64];
    sig_bytes.copy_from_slice(&sig_info[10..74]);
    let signature = Signature::from_bytes(&sig_bytes);

    if !sig_buf[cursor..].starts_with(trusted_header) {
        return Err("invalid minisign signature: bad trusted comment header".into());
    }
    cursor += trusted_header.len();
    if cursor < sig_buf.len() && sig_buf[cursor] == b' ' {
        cursor += 1;
    }

    let trusted_end = find_newline(sig_buf, cursor)?;
    let trusted_comment = sig_buf[cursor..trim_crlf_end(sig_buf, cursor, trusted_end)].to_vec();
    cursor = trusted_end + 1;

    let global_sig_end = find_newline_or_end(sig_buf, cursor);
    let global_sig_b64 = &sig_buf[cursor..trim_crlf_end(sig_buf, cursor, global_sig_end)];
    let global_sig_bytes = base64::engine::general_purpose::STANDARD
        .decode(global_sig_b64)
        .map_err(|e| format!("invalid minisign signature: {e}"))?;
    if global_sig_bytes.len() != 64 {
        return Err("invalid minisign signature: bad global signature length".into());
    }
    let mut global_sig = [0u8; 64];
    global_sig.copy_from_slice(&global_sig_bytes);
    let global_signature = Signature::from_bytes(&global_sig);

    if global_sig_end < sig_buf.len() && sig_buf[global_sig_end..].len() > 1 {
        return Err("invalid minisign signature: trailing bytes".into());
    }

    Ok(ParsedSignature {
        algorithm,
        key_id,
        signature,
        trusted_comment,
        global_signature,
    })
}

pub fn verify_signature(key: &Key, signature: &ParsedSignature, file_content: &[u8]) -> bool {
    if signature.key_id != key.id {
        return false;
    }

    let signed_content: Vec<u8> = if signature.algorithm == *b"ED" {
        Blake2b512::digest(file_content).to_vec()
    } else {
        file_content.to_vec()
    };

    if key
        .key
        .verify_strict(&signed_content, &signature.signature)
        .is_err()
    {
        return false;
    }

    let mut global_signed = Vec::with_capacity(64 + signature.trusted_comment.len());
    global_signed.extend_from_slice(&signature.signature.to_bytes());
    global_signed.extend_from_slice(&signature.trusted_comment);

    key.key
        .verify_strict(&global_signed, &signature.global_signature)
        .is_ok()
}

fn find_newline(buf: &[u8], start: usize) -> Result<usize, String> {
    buf[start..]
        .iter()
        .position(|b| *b == b'\n')
        .map(|p| start + p)
        .ok_or_else(|| "invalid minisign signature: missing newline".into())
}

fn find_newline_or_end(buf: &[u8], start: usize) -> usize {
    buf[start..]
        .iter()
        .position(|b| *b == b'\n')
        .map(|p| start + p)
        .unwrap_or(buf.len())
}

fn trim_crlf_end(buf: &[u8], start: usize, end: usize) -> usize {
    if end > start && buf[end - 1] == b'\r' {
        end - 1
    } else {
        end
    }
}

fn preview_bytes(buf: &[u8]) -> String {
    let mut out = String::new();
    for &b in buf.iter().take(32) {
        let ch = if b.is_ascii_graphic() || b == b' ' {
            b as char
        } else {
            '.'
        };
        out.push(ch);
    }
    out
}
