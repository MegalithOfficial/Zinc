use std::{
    fs,
    io::Cursor,
    path::{Path, PathBuf},
};

use tar::{Archive, EntryType};

use crate::minisign::{parse_signature, verify_signature, Key};

pub enum ArchiveKind {
    TarXz,
    TarGz,
    Zip,
}

pub fn download_verify_and_extract(
    artifact_url: &str,
    signature_url: &str,
    key: &Key,
    dest_dir: &Path,
    kind: ArchiveKind,
    strip_components: usize,
) -> Result<(), String> {
    let signature_data = crate::http::fetch_bytes(signature_url)
        .map_err(|e| format!("failed to fetch signature {signature_url}: {e}"))?;
    let artifact_data = crate::http::fetch_bytes(artifact_url)
        .map_err(|e| format!("failed to fetch artifact {artifact_url}: {e}"))?;

    let signature = parse_signature(&signature_data)
        .map_err(|e| format!("{e} (signature url: {signature_url})"))?;
    if !verify_signature(key, &signature, &artifact_data) {
        return Err("minisign verification failed".into());
    }

    if dest_dir.exists() {
        fs::remove_dir_all(dest_dir).map_err(|e| format!("failed to remove existing dir: {e}"))?;
    }
    fs::create_dir_all(dest_dir).map_err(|e| format!("failed to create dir: {e}"))?;

    match kind {
        ArchiveKind::TarXz => extract_tar_xz(&artifact_data, dest_dir, strip_components)?,
        ArchiveKind::TarGz => extract_tar_gz(&artifact_data, dest_dir, strip_components)?,
        ArchiveKind::Zip => extract_zip(&artifact_data, dest_dir, strip_components)?,
    }

    Ok(())
}

fn extract_tar_xz(data: &[u8], dest_dir: &Path, strip_components: usize) -> Result<(), String> {
    let mut decompressed = Vec::new();
    lzma_rs::xz_decompress(&mut Cursor::new(data), &mut decompressed)
        .map_err(|e| format!("xz decompress failed: {e}"))?;
    let reader = Cursor::new(decompressed);
    extract_tar(reader, dest_dir, strip_components)
}

fn extract_tar_gz(data: &[u8], dest_dir: &Path, strip_components: usize) -> Result<(), String> {
    let reader = flate2::read::GzDecoder::new(Cursor::new(data));
    extract_tar(reader, dest_dir, strip_components)
}

fn extract_tar<R: std::io::Read>(
    reader: R,
    dest_dir: &Path,
    strip_components: usize,
) -> Result<(), String> {
    let mut archive = Archive::new(reader);
    for entry in archive
        .entries()
        .map_err(|e| format!("tar entries failed: {e}"))?
    {
        let mut entry = entry.map_err(|e| format!("tar entry failed: {e}"))?;
        let path = entry.path().map_err(|e| format!("tar path failed: {e}"))?;
        let stripped = strip_path_components(&path, strip_components)?;
        if stripped.as_os_str().is_empty() {
            continue;
        }
        let out_path = dest_dir.join(stripped);
        match entry.header().entry_type() {
            EntryType::Directory => {
                fs::create_dir_all(&out_path).map_err(|e| format!("create dir failed: {e}"))?;
            }
            EntryType::Regular => {
                if let Some(parent) = out_path.parent() {
                    fs::create_dir_all(parent).map_err(|e| format!("create dir failed: {e}"))?;
                }
                let mut outfile =
                    fs::File::create(&out_path).map_err(|e| format!("create file failed: {e}"))?;
                std::io::copy(&mut entry, &mut outfile)
                    .map_err(|e| format!("tar write failed: {e}"))?;
            }
            _ => {
                // Skip symlinks and special files to avoid unsupported ops in WASI.
            }
        }
    }
    Ok(())
}

fn extract_zip(data: &[u8], dest_dir: &Path, strip_components: usize) -> Result<(), String> {
    let reader = Cursor::new(data);
    let mut archive = zip::ZipArchive::new(reader).map_err(|e| format!("zip open failed: {e}"))?;
    for i in 0..archive.len() {
        let mut file = archive
            .by_index(i)
            .map_err(|e| format!("zip entry failed: {e}"))?;
        let path = match file.enclosed_name() {
            Some(p) => p.to_owned(),
            None => continue,
        };
        let stripped = strip_path_components(&path, strip_components)?;
        if stripped.as_os_str().is_empty() {
            continue;
        }
        let out_path = dest_dir.join(stripped);
        if file.name().ends_with('/') {
            fs::create_dir_all(&out_path).map_err(|e| format!("create dir failed: {e}"))?;
        } else {
            if let Some(parent) = out_path.parent() {
                fs::create_dir_all(parent).map_err(|e| format!("create dir failed: {e}"))?;
            }
            let mut outfile =
                fs::File::create(&out_path).map_err(|e| format!("create file failed: {e}"))?;
            std::io::copy(&mut file, &mut outfile)
                .map_err(|e| format!("write file failed: {e}"))?;
        }
    }
    Ok(())
}

fn strip_path_components(path: &Path, count: usize) -> Result<PathBuf, String> {
    let mut components = path.components();
    for _ in 0..count {
        components.next();
    }
    let mut out = PathBuf::new();
    for c in components {
        out.push(c.as_os_str());
    }
    Ok(out)
}
