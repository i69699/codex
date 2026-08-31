use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use codex_utils_absolute_path::AbsolutePathBuf;
use sha2::Digest;
use sha2::Sha256;
use std::io;
use std::io::Write;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Mutex;

pub(crate) const COMPACTED_IMAGE_URI_PREFIX: &str = "codex-image://";

const COMPACTED_IMAGE_DIR: &str = "compacted-images";
const MAX_COMPACTED_IMAGE_BYTES: usize = 50 * 1024 * 1024;
const MAX_BASE64_PAYLOAD_BYTES: usize = (MAX_COMPACTED_IMAGE_BYTES / 3 + 1) * 4;
const MAX_COMPACTED_IMAGE_BYTES_PER_THREAD: u64 = 256 * 1024 * 1024;
const MAX_COMPACTED_IMAGE_BYTES_TOTAL: u64 = 1024 * 1024 * 1024;

static COMPACTED_IMAGE_STORE_WRITE_LOCK: Mutex<()> = Mutex::new(());

#[derive(Clone, Copy)]
struct CompactedImageStoreLimits {
    per_thread_bytes: u64,
    total_bytes: u64,
}

const DEFAULT_STORE_LIMITS: CompactedImageStoreLimits = CompactedImageStoreLimits {
    per_thread_bytes: MAX_COMPACTED_IMAGE_BYTES_PER_THREAD,
    total_bytes: MAX_COMPACTED_IMAGE_BYTES_TOTAL,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StoredCompactedImage {
    pub(crate) reference: String,
    pub(crate) media_type: String,
    pub(crate) byte_len: usize,
}

#[derive(Debug)]
pub(crate) struct LoadedCompactedImage {
    pub(crate) path: AbsolutePathBuf,
    pub(crate) bytes: Vec<u8>,
}

pub(crate) async fn store_inline_image(
    codex_home: &AbsolutePathBuf,
    thread_id: &str,
    image_url: &str,
) -> io::Result<Option<StoredCompactedImage>> {
    store_inline_image_with_limits(codex_home, thread_id, image_url, DEFAULT_STORE_LIMITS).await
}

async fn store_inline_image_with_limits(
    codex_home: &AbsolutePathBuf,
    thread_id: &str,
    image_url: &str,
    limits: CompactedImageStoreLimits,
) -> io::Result<Option<StoredCompactedImage>> {
    validate_thread_id(thread_id)?;
    let Some(decoded) = decode_base64_image_data_url(image_url)? else {
        return Ok(None);
    };
    let digest = Sha256::digest(&decoded.bytes);
    let hash = format!("{digest:x}");
    let file_name = format!("{hash}.{}", decoded.extension);
    let store_root = codex_home.join(COMPACTED_IMAGE_DIR);
    let directory = store_root.join(thread_id);
    let path = directory.join(&file_name);

    persist_content_addressed_file(store_root, directory, path, decoded.bytes, limits).await?;

    Ok(Some(StoredCompactedImage {
        reference: format!("{COMPACTED_IMAGE_URI_PREFIX}{thread_id}/{file_name}"),
        media_type: decoded.media_type,
        byte_len: decoded.byte_len,
    }))
}

pub(crate) async fn load_compacted_image(
    codex_home: &AbsolutePathBuf,
    image_reference: &str,
) -> io::Result<Option<LoadedCompactedImage>> {
    let Some((path, expected_hash)) =
        resolve_compacted_image_reference(codex_home, image_reference)?
    else {
        return Ok(None);
    };

    let metadata = tokio::fs::metadata(path.as_path()).await?;
    if !metadata.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "compacted image reference does not point to a file",
        ));
    }
    if metadata.len() > MAX_COMPACTED_IMAGE_BYTES as u64 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "compacted image exceeds the maximum supported size",
        ));
    }

    let bytes = tokio::fs::read(path.as_path()).await?;
    let actual_hash = format!("{:x}", Sha256::digest(&bytes));
    if actual_hash != expected_hash {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "compacted image content hash does not match its reference",
        ));
    }

    Ok(Some(LoadedCompactedImage { path, bytes }))
}

async fn persist_content_addressed_file(
    store_root: AbsolutePathBuf,
    directory: AbsolutePathBuf,
    path: AbsolutePathBuf,
    bytes: Vec<u8>,
    limits: CompactedImageStoreLimits,
) -> io::Result<()> {
    tokio::task::spawn_blocking(move || {
        let _guard = COMPACTED_IMAGE_STORE_WRITE_LOCK
            .lock()
            .map_err(|_| io::Error::other("compacted image store lock is poisoned"))?;
        if path.as_path().try_exists()? {
            return Ok(());
        }

        let image_bytes = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
        let thread_bytes = directory_tree_file_bytes(directory.as_path())?;
        if thread_bytes.saturating_add(image_bytes) > limits.per_thread_bytes {
            return Err(io::Error::new(
                io::ErrorKind::StorageFull,
                "compacted image store reached its per-thread size limit",
            ));
        }
        let total_bytes = directory_tree_file_bytes(store_root.as_path())?;
        if total_bytes.saturating_add(image_bytes) > limits.total_bytes {
            return Err(io::Error::new(
                io::ErrorKind::StorageFull,
                "compacted image store reached its global size limit",
            ));
        }

        std::fs::create_dir_all(directory.as_path())?;
        let mut temporary = tempfile::NamedTempFile::new_in(directory.as_path())?;
        temporary.write_all(&bytes)?;
        temporary.as_file_mut().sync_all()?;
        match temporary.persist_noclobber(path.as_path()) {
            Ok(_) => Ok(()),
            Err(error) if error.error.kind() == io::ErrorKind::AlreadyExists => Ok(()),
            Err(error) => Err(error.error),
        }
    })
    .await
    .map_err(|error| io::Error::other(format!("compacted image writer failed: {error}")))?
}

fn directory_tree_file_bytes(root: &Path) -> io::Result<u64> {
    let mut pending = vec![PathBuf::from(root)];
    let mut total = 0u64;
    while let Some(directory) = pending.pop() {
        let entries = match std::fs::read_dir(&directory) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        for entry in entries {
            let entry = entry?;
            let file_type = entry.file_type()?;
            if file_type.is_symlink() {
                continue;
            }
            if file_type.is_dir() {
                pending.push(entry.path());
            } else if file_type.is_file() {
                total = total.saturating_add(entry.metadata()?.len());
            }
        }
    }
    Ok(total)
}

struct DecodedInlineImage {
    bytes: Vec<u8>,
    media_type: String,
    extension: &'static str,
    byte_len: usize,
}

fn decode_base64_image_data_url(image_url: &str) -> io::Result<Option<DecodedInlineImage>> {
    let Some((metadata, payload)) = image_url.split_once(',') else {
        return Ok(None);
    };
    let Some(scheme) = metadata.get(..5) else {
        return Ok(None);
    };
    if !scheme.eq_ignore_ascii_case("data:") {
        return Ok(None);
    }

    let Some(metadata) = metadata.get(5..) else {
        return Ok(None);
    };
    let mut parts = metadata.split(';');
    let Some(media_type) = parts.next() else {
        return Ok(None);
    };
    if !media_type
        .get(..6)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("image/"))
        || !parts.any(|part| part.eq_ignore_ascii_case("base64"))
    {
        return Ok(None);
    }
    if payload.len() > MAX_BASE64_PAYLOAD_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "inline image exceeds the maximum supported size",
        ));
    }

    let bytes = BASE64_STANDARD.decode(payload).map_err(|error| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("invalid inline image Base64 payload: {error}"),
        )
    })?;
    if bytes.len() > MAX_COMPACTED_IMAGE_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "inline image exceeds the maximum supported size",
        ));
    }

    let media_type = media_type.to_ascii_lowercase();
    let extension = match media_type.as_str() {
        "image/png" => "png",
        "image/jpeg" | "image/jpg" => "jpg",
        "image/webp" => "webp",
        "image/gif" => "gif",
        _ => "img",
    };
    let byte_len = bytes.len();
    Ok(Some(DecodedInlineImage {
        bytes,
        media_type,
        extension,
        byte_len,
    }))
}

fn resolve_compacted_image_reference(
    codex_home: &AbsolutePathBuf,
    image_reference: &str,
) -> io::Result<Option<(AbsolutePathBuf, String)>> {
    let Some(reference) = image_reference.strip_prefix(COMPACTED_IMAGE_URI_PREFIX) else {
        return Ok(None);
    };
    let Some((thread_id, file_name)) = reference.split_once('/') else {
        return Err(invalid_reference());
    };
    validate_thread_id(thread_id)?;
    if file_name.contains('/') || file_name.contains('\\') {
        return Err(invalid_reference());
    }

    let Some((hash, extension)) = file_name.split_once('.') else {
        return Err(invalid_reference());
    };
    if hash.len() != 64
        || !hash.bytes().all(|byte| byte.is_ascii_hexdigit())
        || !matches!(extension, "png" | "jpg" | "webp" | "gif" | "img")
    {
        return Err(invalid_reference());
    }

    let path = codex_home
        .join(COMPACTED_IMAGE_DIR)
        .join(thread_id)
        .join(file_name);
    Ok(Some((path, hash.to_ascii_lowercase())))
}

fn validate_thread_id(thread_id: &str) -> io::Result<()> {
    if thread_id.is_empty()
        || thread_id.len() > 64
        || !thread_id
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() || byte == b'-')
    {
        return Err(invalid_reference());
    }
    Ok(())
}

fn invalid_reference() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        "invalid compacted image reference",
    )
}

#[cfg(test)]
#[path = "compacted_image_store_tests.rs"]
mod tests;
