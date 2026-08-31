use crate::compacted_image_store::StoredCompactedImage;
use crate::compacted_image_store::store_inline_image;
use codex_history::ResponseItemEnvelope;
use codex_protocol::models::ContentItem;
use codex_protocol::models::FunctionCallOutputBody;
use codex_protocol::models::FunctionCallOutputContentItem;
use codex_protocol::models::ResponseItem;
use codex_utils_absolute_path::AbsolutePathBuf;

/// Prevent inline image payloads from being copied into every replacement history.
///
/// Remote image URLs remain usable and compact. Inline images are stored by content hash and
/// replaced with bounded references that `view_image` can resolve if exact visual details are
/// needed later. Function/custom-tool image outputs are covered as well as ordinary messages so
/// repeated visual tool loops cannot bypass the compaction boundary.
pub(crate) async fn externalize_inline_images_from_history(
    history: &mut [ResponseItemEnvelope],
    codex_home: &AbsolutePathBuf,
    thread_id: &str,
) -> CompactedImageStats {
    let mut stats = CompactedImageStats::default();

    for envelope in history {
        match &mut envelope.item {
            ResponseItem::Message { content, .. } => {
                rewrite_message_content(content, codex_home, thread_id, &mut stats).await;
            }
            ResponseItem::FunctionCallOutput { output, .. }
            | ResponseItem::CustomToolCallOutput { output, .. } => {
                if let FunctionCallOutputBody::ContentItems(content) = &mut output.body {
                    rewrite_tool_output_content(content, codex_home, thread_id, &mut stats).await;
                }
            }
            _ => {}
        }
    }

    if stats.total() > 0 {
        tracing::info!(
            externalized_inline_image_count = stats.externalized,
            omitted_inline_image_count = stats.omitted,
            externalized_inline_image_bytes = stats.externalized_bytes,
            omitted_inline_image_encoded_bytes = stats.omitted_encoded_bytes,
            "externalized inline images from compacted replacement history"
        );
    }

    stats
}

async fn rewrite_message_content(
    content: &mut Vec<ContentItem>,
    codex_home: &AbsolutePathBuf,
    thread_id: &str,
    stats: &mut CompactedImageStats,
) {
    let original_content = std::mem::take(content);
    let mut rewritten_content = Vec::with_capacity(original_content.len());
    for content_item in original_content {
        let ContentItem::InputImage { image_url, detail } = content_item else {
            rewritten_content.push(content_item);
            continue;
        };

        match store_inline_image(codex_home, thread_id, &image_url).await {
            Ok(Some(stored_image)) => {
                rewritten_content.push(ContentItem::InputText {
                    text: compacted_image_reference_placeholder(&stored_image),
                });
                stats.record_externalized(&stored_image);
            }
            Ok(None) => {
                rewritten_content.push(ContentItem::InputImage { image_url, detail });
            }
            Err(error) => {
                record_store_failure(&error, &image_url, stats);
                rewritten_content.push(ContentItem::InputText {
                    text: compacted_image_unavailable_placeholder(image_url.len()),
                });
            }
        }
    }
    *content = rewritten_content;
}

async fn rewrite_tool_output_content(
    content: &mut Vec<FunctionCallOutputContentItem>,
    codex_home: &AbsolutePathBuf,
    thread_id: &str,
    stats: &mut CompactedImageStats,
) {
    let original_content = std::mem::take(content);
    let mut rewritten_content = Vec::with_capacity(original_content.len());
    for content_item in original_content {
        let FunctionCallOutputContentItem::InputImage { image_url, detail } = content_item else {
            rewritten_content.push(content_item);
            continue;
        };

        match store_inline_image(codex_home, thread_id, &image_url).await {
            Ok(Some(stored_image)) => {
                rewritten_content.push(FunctionCallOutputContentItem::InputText {
                    text: compacted_image_reference_placeholder(&stored_image),
                });
                stats.record_externalized(&stored_image);
            }
            Ok(None) => {
                rewritten_content
                    .push(FunctionCallOutputContentItem::InputImage { image_url, detail });
            }
            Err(error) => {
                record_store_failure(&error, &image_url, stats);
                rewritten_content.push(FunctionCallOutputContentItem::InputText {
                    text: compacted_image_unavailable_placeholder(image_url.len()),
                });
            }
        }
    }
    *content = rewritten_content;
}

fn record_store_failure(error: &std::io::Error, image_url: &str, stats: &mut CompactedImageStats) {
    tracing::warn!(
        %error,
        "failed to store inline image; replacing it with an unavailable placeholder"
    );
    stats.omitted += 1;
    stats.omitted_encoded_bytes = stats.omitted_encoded_bytes.saturating_add(image_url.len());
}

fn compacted_image_reference_placeholder(stored_image: &StoredCompactedImage) -> String {
    format!(
        "[Historical image externalized after compaction: type={}, bytes={}, ref={}. Use `view_image` with this ref if exact visual details are needed.]",
        stored_image.media_type, stored_image.byte_len, stored_image.reference
    )
}

fn compacted_image_unavailable_placeholder(encoded_bytes: usize) -> String {
    format!(
        "[Historical inline image omitted after compaction because it could not be stored safely: encoded_bytes={encoded_bytes}, recovery=unavailable.]"
    )
}

#[derive(Default)]
pub(crate) struct CompactedImageStats {
    pub(crate) externalized: usize,
    pub(crate) omitted: usize,
    pub(crate) externalized_bytes: usize,
    pub(crate) omitted_encoded_bytes: usize,
}

impl CompactedImageStats {
    fn total(&self) -> usize {
        self.externalized + self.omitted
    }

    fn record_externalized(&mut self, stored_image: &StoredCompactedImage) {
        self.externalized += 1;
        self.externalized_bytes = self
            .externalized_bytes
            .saturating_add(stored_image.byte_len);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use codex_protocol::models::FunctionCallOutputPayload;
    use codex_utils_image::data_url_from_bytes;
    use pretty_assertions::assert_eq;

    const THREAD_ID: &str = "00000000-0000-0000-0000-000000000001";

    fn image_data_url() -> String {
        data_url_from_bytes("image/png", b"small-image")
    }

    #[tokio::test]
    async fn externalizes_message_and_tool_output_images() {
        let home = tempfile::tempdir().expect("create temp directory");
        let home = AbsolutePathBuf::from_absolute_path(home.path()).expect("absolute temp path");
        let image_url = image_data_url();
        let remote_url = "https://example.com/image.png".to_string();
        let mut history = vec![
            ResponseItemEnvelope::new(ResponseItem::Message {
                id: None,
                role: "user".to_string(),
                content: vec![ContentItem::InputImage {
                    image_url: image_url.clone(),
                    detail: None,
                }],
                phase: None,
                internal_chat_message_metadata_passthrough: None,
            }),
            ResponseItemEnvelope::new(ResponseItem::FunctionCallOutput {
                id: None,
                call_id: Some("call-1".to_string()),
                name: Some("view_image".to_string()),
                namespace: None,
                output: FunctionCallOutputPayload::from_content_items(vec![
                    FunctionCallOutputContentItem::InputImage {
                        image_url,
                        detail: None,
                    },
                    FunctionCallOutputContentItem::InputImage {
                        image_url: remote_url.clone(),
                        detail: None,
                    },
                ]),
                internal_chat_message_metadata_passthrough: None,
            }),
        ];

        let stats = externalize_inline_images_from_history(&mut history, &home, THREAD_ID).await;

        assert_eq!(stats.externalized, 2);
        let ResponseItem::Message { content, .. } = &history[0].item else {
            panic!("expected message");
        };
        assert!(matches!(
            content.as_slice(),
            [ContentItem::InputText { text }] if text.contains("codex-image://")
        ));
        let ResponseItem::FunctionCallOutput { output, .. } = &history[1].item else {
            panic!("expected tool output");
        };
        let FunctionCallOutputBody::ContentItems(items) = &output.body else {
            panic!("expected structured output");
        };
        assert!(matches!(
            items.first(),
            Some(FunctionCallOutputContentItem::InputText { text })
                if text.contains("codex-image://")
        ));
        assert_eq!(
            items.get(1),
            Some(&FunctionCallOutputContentItem::InputImage {
                image_url: remote_url,
                detail: None,
            })
        );
    }

    #[tokio::test]
    async fn replaces_unstorable_inline_images_with_bounded_placeholders() {
        let home = tempfile::tempdir().expect("create temp directory");
        let home = AbsolutePathBuf::from_absolute_path(home.path()).expect("absolute temp path");
        let invalid_image_url = "data:image/png;base64,not-valid-base64%%%".to_string();
        let mut history = vec![ResponseItemEnvelope::new(ResponseItem::Message {
            id: None,
            role: "user".to_string(),
            content: vec![ContentItem::InputImage {
                image_url: invalid_image_url.clone(),
                detail: None,
            }],
            phase: None,
            internal_chat_message_metadata_passthrough: None,
        })];

        let stats = externalize_inline_images_from_history(&mut history, &home, THREAD_ID).await;

        assert_eq!(stats.externalized, 0);
        assert_eq!(stats.omitted, 1);
        let ResponseItem::Message { content, .. } = &history[0].item else {
            panic!("expected message");
        };
        let [ContentItem::InputText { text }] = content.as_slice() else {
            panic!("expected bounded placeholder");
        };
        assert_eq!(
            text,
            &compacted_image_unavailable_placeholder(invalid_image_url.len())
        );
        assert!(!text.contains(&invalid_image_url));
    }
}
