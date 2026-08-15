use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use codex_utils_absolute_path::AbsolutePathBuf;
use sha2::Digest;
use sha2::Sha256;
use std::io;
use std::io::Write;

pub(crate) const COMPACTED_IMAGE_URI_PREFIX: &str = "codex-image://";

const COMPACTED_IMAGE_DIR: &str = "compacted-images";
const MAX_COMPACTED_IMAGE_BYTES: usize = 50 * 1024 * 1024;
const MAX_BASE64_PAYLOAD_BYTES: usize = (MAX_COMPACTED_IMAGE_BYTES / 3 + 1) * 4;

#[derive(Debug)]
pub(crate) struct LoadedCompactedImage {
    pub(crate) path: AbsolutePathBuf,
    pub(crate) bytes: Vec<u8>,
}

pub(crate) async fn store_inline_image(
    codex_home: &AbsolutePathBuf,
    thread_id: &str,
    image_url: &str,
) -> io::Result<Option<String>> {
    let Some((bytes, extension)) = decode_base64_image_data_url(image_url)? else {
        return Ok(None);
    };
    let digest = Sha256::digest(&bytes);
    let hash = format!("{digest:x}");
    let file_name = format!("{hash}.{extension}");
    let directory = codex_home.join(COMPACTED_IMAGE_DIR).join(thread_id);
    let path = directory.join(&file_name);

    persist_content_addressed_file(directory, path, bytes).await?;

    Ok(Some(format!(
        "{COMPACTED_IMAGE_URI_PREFIX}{thread_id}/{file_name}"
    )))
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
    directory: AbsolutePathBuf,
    path: AbsolutePathBuf,
    bytes: Vec<u8>,
) -> io::Result<()> {
    if tokio::fs::try_exists(path.as_path()).await? {
        return Ok(());
    }

    tokio::task::spawn_blocking(move || {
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

fn decode_base64_image_data_url(image_url: &str) -> io::Result<Option<(Vec<u8>, &'static str)>> {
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

    let extension = match media_type.to_ascii_lowercase().as_str() {
        "image/png" => "png",
        "image/jpeg" | "image/jpg" => "jpg",
        "image/webp" => "webp",
        "image/gif" => "gif",
        _ => "img",
    };
    Ok(Some((bytes, extension)))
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
    if thread_id.is_empty()
        || thread_id.len() > 64
        || !thread_id
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() || byte == b'-')
        || file_name.contains('/')
        || file_name.contains('\\')
    {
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

fn invalid_reference() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        "invalid compacted image reference",
    )
}

#[cfg(test)]
#[path = "compacted_image_store_tests.rs"]
mod tests;
