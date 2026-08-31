use super::*;
use codex_utils_absolute_path::AbsolutePathBuf;
use pretty_assertions::assert_eq;

const PNG_DATA_URL: &str = "data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR4nGNgYAAAAAMAASsJTYQAAAAASUVORK5CYII=";
const THREAD_ID: &str = "00000000-0000-0000-0000-000000000001";

fn store_limits(per_thread_bytes: u64, total_bytes: u64) -> CompactedImageStoreLimits {
    CompactedImageStoreLimits {
        per_thread_bytes,
        total_bytes,
    }
}

#[tokio::test]
async fn stored_images_are_deduplicated_and_verified_when_loaded() {
    let home = tempfile::tempdir().expect("create temp directory");
    let home = AbsolutePathBuf::from_absolute_path(home.path()).expect("absolute temp path");

    let first = store_inline_image(&home, THREAD_ID, PNG_DATA_URL)
        .await
        .expect("store image")
        .expect("image reference");
    let second = store_inline_image(&home, THREAD_ID, PNG_DATA_URL)
        .await
        .expect("store duplicate image")
        .expect("image reference");

    assert_eq!(first, second);
    assert_eq!(first.media_type, "image/png");
    let loaded = load_compacted_image(&home, &first.reference)
        .await
        .expect("load image")
        .expect("stored image");
    assert_eq!(
        loaded.bytes,
        decode_base64_image_data_url(PNG_DATA_URL)
            .expect("decode image")
            .expect("inline image")
            .bytes
    );
}

#[tokio::test]
async fn new_images_fail_closed_at_the_thread_store_limit_but_deduplicated_images_load() {
    let home = tempfile::tempdir().expect("create temp directory");
    let home = AbsolutePathBuf::from_absolute_path(home.path()).expect("absolute temp path");

    let stored = store_inline_image_with_limits(
        &home,
        THREAD_ID,
        PNG_DATA_URL,
        store_limits(u64::MAX, u64::MAX),
    )
    .await
    .expect("store image")
    .expect("image reference");
    let duplicate =
        store_inline_image_with_limits(&home, THREAD_ID, PNG_DATA_URL, store_limits(0, 0))
            .await
            .expect("reuse duplicate")
            .expect("image reference");
    assert_eq!(stored, duplicate);

    let other_data_url = PNG_DATA_URL.replace("JTYQ", "JTYR");
    let error = store_inline_image_with_limits(
        &home,
        THREAD_ID,
        &other_data_url,
        store_limits(0, u64::MAX),
    )
    .await
    .expect_err("new image should exceed the store limit");
    assert_eq!(error.kind(), io::ErrorKind::StorageFull);
}

#[tokio::test]
async fn new_images_fail_closed_at_the_global_store_limit() {
    let home = tempfile::tempdir().expect("create temp directory");
    let home = AbsolutePathBuf::from_absolute_path(home.path()).expect("absolute temp path");

    store_inline_image_with_limits(
        &home,
        THREAD_ID,
        PNG_DATA_URL,
        store_limits(u64::MAX, u64::MAX),
    )
    .await
    .expect("store first image")
    .expect("image reference");

    let other_thread = "00000000-0000-0000-0000-000000000002";
    let other_data_url = PNG_DATA_URL.replace("JTYQ", "JTYR");
    let error = store_inline_image_with_limits(
        &home,
        other_thread,
        &other_data_url,
        store_limits(u64::MAX, 0),
    )
    .await
    .expect_err("new image should exceed the global store limit");

    assert_eq!(error.kind(), io::ErrorKind::StorageFull);
}

#[tokio::test]
async fn compacted_image_references_reject_path_traversal() {
    let home = tempfile::tempdir().expect("create temp directory");
    let home = AbsolutePathBuf::from_absolute_path(home.path()).expect("absolute temp path");
    let reference = format!(
        "{COMPACTED_IMAGE_URI_PREFIX}{THREAD_ID}/../{}",
        "0".repeat(64)
    );

    let error = load_compacted_image(&home, &reference)
        .await
        .expect_err("traversal must fail");

    assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
}

#[tokio::test]
async fn compacted_image_store_rejects_path_traversal_in_thread_ids() {
    let home = tempfile::tempdir().expect("create temp directory");
    let home = AbsolutePathBuf::from_absolute_path(home.path()).expect("absolute temp path");

    let error = store_inline_image(&home, "../outside", PNG_DATA_URL)
        .await
        .expect_err("invalid thread id should be rejected");

    assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
    assert!(!home.as_path().join("outside").exists());
}

#[tokio::test]
async fn compacted_image_references_reject_modified_content() {
    let home = tempfile::tempdir().expect("create temp directory");
    let home = AbsolutePathBuf::from_absolute_path(home.path()).expect("absolute temp path");
    let image_reference = store_inline_image(&home, THREAD_ID, PNG_DATA_URL)
        .await
        .expect("store image")
        .expect("image reference");
    let loaded = load_compacted_image(&home, &image_reference.reference)
        .await
        .expect("load image")
        .expect("stored image");
    tokio::fs::write(loaded.path.as_path(), b"modified")
        .await
        .expect("modify stored image");

    let error = load_compacted_image(&home, &image_reference.reference)
        .await
        .expect_err("modified content must fail verification");

    assert_eq!(error.kind(), io::ErrorKind::InvalidData);
}
