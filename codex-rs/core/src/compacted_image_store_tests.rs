use super::*;
use codex_utils_absolute_path::AbsolutePathBuf;
use pretty_assertions::assert_eq;

const PNG_DATA_URL: &str = "data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR4nGNgYAAAAAMAASsJTYQAAAAASUVORK5CYII=";
const THREAD_ID: &str = "019fd65e-fe3f-7522-817f-121004c34c03";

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
    let loaded = load_compacted_image(&home, &first)
        .await
        .expect("load image")
        .expect("stored image");
    assert_eq!(
        loaded.bytes,
        decode_base64_image_data_url(PNG_DATA_URL)
            .expect("decode image")
            .expect("inline image")
            .0
    );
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
async fn compacted_image_references_reject_modified_content() {
    let home = tempfile::tempdir().expect("create temp directory");
    let home = AbsolutePathBuf::from_absolute_path(home.path()).expect("absolute temp path");
    let image_reference = store_inline_image(&home, THREAD_ID, PNG_DATA_URL)
        .await
        .expect("store image")
        .expect("image reference");
    let loaded = load_compacted_image(&home, &image_reference)
        .await
        .expect("load image")
        .expect("stored image");
    tokio::fs::write(loaded.path.as_path(), b"modified")
        .await
        .expect("modify stored image");

    let error = load_compacted_image(&home, &image_reference)
        .await
        .expect_err("modified content must fail verification");

    assert_eq!(error.kind(), io::ErrorKind::InvalidData);
}
