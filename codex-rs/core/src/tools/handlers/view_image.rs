use codex_exec_server::GetMetadataOptions;
use codex_exec_server::ReadFileOptions;
use codex_protocol::items::ImageViewItem;
use codex_protocol::items::TurnItem;
use codex_protocol::models::DEFAULT_IMAGE_DETAIL;
use codex_protocol::models::FunctionCallOutputBody;
use codex_protocol::models::FunctionCallOutputContentItem;
use codex_protocol::models::FunctionCallOutputPayload;
use codex_protocol::models::ImageDetail;
use codex_protocol::models::ResponseInputItem;
use codex_protocol::models::ResponseItem;
use codex_protocol::openai_models::InputModality;
use codex_utils_image::data_url_from_bytes;
use codex_utils_path_uri::PathUri;
use serde::Deserialize;

use crate::compacted_image_store::load_compacted_image;
use crate::function_tool::FunctionCallError;
use crate::original_image_detail::can_request_original_image_detail;
use crate::session::session::Session;
use crate::tools::context::FunctionToolOutput;
use crate::tools::context::ToolInvocation;
use crate::tools::context::ToolOutput;
use crate::tools::context::ToolPayload;
use crate::tools::context::boxed_tool_output;
use crate::tools::handlers::parse_arguments;
use crate::tools::handlers::resolve_tool_environment;
use crate::tools::handlers::view_image_spec::ViewImageToolOptions;
use crate::tools::handlers::view_image_spec::create_view_image_tool;
use crate::tools::registry::CoreToolRuntime;
use crate::tools::registry::ToolExecutor;
use codex_tools::ToolName;
use codex_tools::ToolSpec;

pub struct ViewImageHandler {
    options: ViewImageToolOptions,
}

impl Default for ViewImageHandler {
    fn default() -> Self {
        Self {
            options: ViewImageToolOptions {
                can_request_original_image_detail: false,
                unified_image_budget: false,
                include_environment_id: false,
            },
        }
    }
}

impl ViewImageHandler {
    pub(crate) fn new(options: ViewImageToolOptions) -> Self {
        Self { options }
    }
}

const VIEW_IMAGE_UNSUPPORTED_MESSAGE: &str =
    "view_image is not allowed because you do not support image inputs";
const VIEW_IMAGE_INVALID_MESSAGE: &str =
    "unable to process image: invalid or unsupported image data";
const COMPACTED_IMAGE_LOADED_MARKER_PREFIX: &str = "[Loaded compacted image: ref=";

#[derive(Deserialize)]
struct ViewImageArgs {
    path: String,
    #[serde(default)]
    environment_id: Option<String>,
    detail: Option<String>,
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum ViewImageDetail {
    High,
    Original,
}

impl ToolExecutor<ToolInvocation> for ViewImageHandler {
    fn tool_name(&self) -> ToolName {
        ToolName::plain("view_image")
    }

    fn spec(&self) -> ToolSpec {
        create_view_image_tool(self.options)
    }

    fn supports_parallel_tool_calls(&self) -> bool {
        true
    }

    fn handle<'a>(&'a self, invocation: ToolInvocation) -> codex_tools::ToolExecutorFuture<'a>
    where
        ToolInvocation: 'a,
    {
        Box::pin(self.handle_call(invocation))
    }
}

impl ViewImageHandler {
    async fn handle_call(
        &self,
        invocation: ToolInvocation,
    ) -> Result<Box<dyn crate::tools::context::ToolOutput>, FunctionCallError> {
        if !invocation
            .turn
            .model_info()
            .input_modalities
            .contains(&InputModality::Image)
        {
            return Err(FunctionCallError::RespondToModel(
                VIEW_IMAGE_UNSUPPORTED_MESSAGE.to_string(),
            ));
        }

        let ToolInvocation {
            session,
            turn,
            step_context,
            payload,
            call_id,
            ..
        } = invocation;

        let arguments = match payload {
            ToolPayload::Function { arguments } => arguments,
            _ => {
                return Err(FunctionCallError::RespondToModel(
                    "view_image handler received unsupported payload".to_string(),
                ));
            }
        };

        let ViewImageArgs {
            path,
            environment_id,
            detail,
        } = parse_arguments(&arguments)?;
        // Keep accepting previously supported detail hints after they disappear from the schema.
        let detail = match detail.as_deref() {
            None => None,
            Some("high") => Some(ViewImageDetail::High),
            Some("original") => Some(ViewImageDetail::Original),
            Some(detail) => {
                return Err(FunctionCallError::RespondToModel(format!(
                    "view_image.detail only supports `high` or `original`; omit `detail` for default high resized behavior, got `{detail}`"
                )));
            }
        };

        let codex_home = session.get_config().await.codex_home.clone();
        let compacted_image = load_compacted_image(&codex_home, &path)
            .await
            .map_err(|error| {
                FunctionCallError::RespondToModel(format!(
                    "unable to load compacted image `{path}`: {error}"
                ))
            })?;
        if compacted_image.is_some()
            && compacted_image_is_already_loaded(session.as_ref(), &path).await
        {
            return Ok(boxed_tool_output(FunctionToolOutput::from_text(
                format!(
                    "Compacted image `{path}` is already loaded and remains available in the current model context."
                ),
                Some(true),
            )));
        }
        let compacted_image_reference = compacted_image.as_ref().map(|_| path.clone());
        let (path_uri, file_bytes) = if let Some(compacted_image) = compacted_image {
            (
                PathUri::from_abs_path(&compacted_image.path),
                compacted_image.bytes,
            )
        } else {
            let Some(turn_environment) =
                resolve_tool_environment(&step_context.environments, environment_id.as_deref())?
            else {
                return Err(FunctionCallError::RespondToModel(
                    "view_image is unavailable in this session".to_string(),
                ));
            };
            let path_uri = turn_environment.cwd().join(&path).map_err(|err| {
                FunctionCallError::RespondToModel(format!(
                    "unable to resolve image path `{path}` against environment cwd `{}`: {err}",
                    turn_environment.cwd(),
                ))
            })?;
            let model_visible_path = path_uri.inferred_native_path_string();
            let sandbox = turn_environment.sandbox_context(/*additional_permissions*/ None);
            let fs = turn_environment.environment.get_filesystem();

            let metadata = fs
                .get_metadata(&path_uri, GetMetadataOptions::default(), Some(&sandbox))
                .await
                .map_err(|error| {
                    FunctionCallError::RespondToModel(format!(
                        "unable to locate image at `{model_visible_path}`: {error}"
                    ))
                })?;

            if !metadata.is_file {
                return Err(FunctionCallError::RespondToModel(format!(
                    "image path `{model_visible_path}` is not a file"
                )));
            }
            let file_bytes = fs
                .read_file(&path_uri, ReadFileOptions::default(), Some(&sandbox))
                .await
                .map_err(|error| {
                    FunctionCallError::RespondToModel(format!(
                        "unable to read image at `{model_visible_path}`: {error}"
                    ))
                })?;
            (path_uri, file_bytes)
        };
        // Reject non-images before their bytes can reach code mode without changing
        // valid image bytes, metadata, or centralized image preparation.
        image::load_from_memory(&file_bytes).map_err(|_| {
            FunctionCallError::RespondToModel(VIEW_IMAGE_INVALID_MESSAGE.to_string())
        })?;

        let can_request_original_detail = can_request_original_image_detail(turn.model_info());
        let use_original_detail = self.options.unified_image_budget
            || can_request_original_detail && matches!(detail, Some(ViewImageDetail::Original));
        let image_detail = if use_original_detail {
            ImageDetail::Original
        } else {
            DEFAULT_IMAGE_DETAIL
        };

        // The history insertion path owns image preparation and resizing.
        let image_url = data_url_from_bytes("application/octet-stream", &file_bytes);

        let item = TurnItem::ImageView(ImageViewItem {
            id: call_id,
            path: path_uri,
        });
        session.emit_turn_item_started(turn.as_ref(), &item).await;
        session.emit_turn_item_completed(turn.as_ref(), item).await;

        Ok(boxed_tool_output(ViewImageOutput {
            image_url,
            image_detail,
            compacted_image_reference,
            unified_image_budget: self.options.unified_image_budget,
        }))
    }
}

impl CoreToolRuntime for ViewImageHandler {
    fn is_builtin_control_tool(&self) -> bool {
        true
    }
}

pub struct ViewImageOutput {
    image_url: String,
    image_detail: ImageDetail,
    compacted_image_reference: Option<String>,
    unified_image_budget: bool,
}

impl ToolOutput for ViewImageOutput {
    fn log_output(&self) -> String {
        format!("<image data URL omitted: {} bytes>", self.image_url.len())
    }

    fn success_for_logging(&self) -> bool {
        true
    }

    fn to_response_item(&self, call_id: &str, _payload: &ToolPayload) -> ResponseInputItem {
        let mut content =
            Vec::with_capacity(1 + usize::from(self.compacted_image_reference.is_some()));
        if let Some(reference) = &self.compacted_image_reference {
            content.push(FunctionCallOutputContentItem::InputText {
                text: compacted_image_loaded_marker(reference),
            });
        }
        content.push(FunctionCallOutputContentItem::InputImage {
            image_url: self.image_url.clone(),
            detail: Some(self.image_detail),
        });
        let body = FunctionCallOutputBody::ContentItems(content);
        let output = FunctionCallOutputPayload {
            body,
            success: Some(true),
        };

        ResponseInputItem::FunctionCallOutput {
            call_id: call_id.to_string(),
            output,
        }
    }

    fn code_mode_result(&self, _payload: &ToolPayload) -> serde_json::Value {
        if self.unified_image_budget {
            serde_json::json!({ "image_url": self.image_url })
        } else {
            serde_json::json!({
                "image_url": self.image_url,
                "detail": self.image_detail
            })
        }
    }
}

fn compacted_image_loaded_marker(reference: &str) -> String {
    format!(
        "{COMPACTED_IMAGE_LOADED_MARKER_PREFIX}{reference}. The image that follows remains available in the current model context.]"
    )
}

async fn compacted_image_is_already_loaded(session: &Session, reference: &str) -> bool {
    session
        .clone_history()
        .await
        .raw_items()
        .any(|item| response_item_contains_loaded_compacted_image(item, reference))
}

fn response_item_contains_loaded_compacted_image(item: &ResponseItem, reference: &str) -> bool {
    let output = match item {
        ResponseItem::FunctionCallOutput { output, .. }
        | ResponseItem::CustomToolCallOutput { output, .. } => output,
        _ => return false,
    };
    let FunctionCallOutputBody::ContentItems(content) = &output.body else {
        return false;
    };
    let expected_marker = compacted_image_loaded_marker(reference);
    let has_marker = content.iter().any(|item| {
        matches!(
            item,
            FunctionCallOutputContentItem::InputText { text } if text == &expected_marker
        )
    });
    has_marker
        && content
            .iter()
            .any(|item| matches!(item, FunctionCallOutputContentItem::InputImage { .. }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::compacted_image_store::store_inline_image;
    use crate::config::PermissionProfileSnapshot;
    use crate::environment_selection::TurnEnvironmentState;
    use crate::session::step_context::StepContext;
    use crate::session::tests::make_session_and_context;
    use crate::session::turn_context::TurnEnvironment;
    use crate::tools::context::ToolCallSource;
    use crate::tools::context::ToolInvocation;
    use crate::turn_diff_tracker::TurnDiffTracker;
    use codex_protocol::models::PermissionProfile;
    use codex_utils_absolute_path::AbsolutePathBuf;
    use codex_utils_path_uri::PathUri;
    use core_test_support::TempDirExt;
    use image::ImageBuffer;
    use image::ImageFormat;
    use image::Rgba;
    use pretty_assertions::assert_eq;
    use serde_json::json;
    use std::io::Cursor;
    use std::sync::Arc;
    use tokio::sync::Mutex;

    fn replace_primary_environment_cwd(turn: &mut crate::TurnContext, cwd: AbsolutePathBuf) {
        let mut current = turn
            .environments
            .turn_environments()
            .next()
            .cloned()
            .expect("default local turn environment");
        current.config_mut().workspace_roots.clear();
        let mut selection = current.selection;
        selection.cwd = PathUri::from_abs_path(&cwd);
        selection.workspace_roots.clear();
        turn.environments.environments[0] = TurnEnvironmentState::Ready(TurnEnvironment::new(
            selection,
            current.config_origin,
            current.environment,
            current.shell,
        ));
    }

    fn tiny_png() -> Vec<u8> {
        let image = ImageBuffer::from_pixel(
            /*width*/ 1,
            /*height*/ 1,
            Rgba([255u8, 0, 0, 255]),
        );
        let mut bytes = Vec::new();
        image
            .write_to(&mut Cursor::new(&mut bytes), ImageFormat::Png)
            .expect("encode test image");
        bytes
    }

    #[test]
    fn log_preview_omits_image_data() {
        let output = ViewImageOutput {
            image_url: "data:image/png;base64,AAA".to_string(),
            image_detail: DEFAULT_IMAGE_DETAIL,
            compacted_image_reference: None,
            unified_image_budget: false,
        };

        assert_eq!(output.log_output(), "<image data URL omitted: 25 bytes>");
    }

    #[test]
    fn code_mode_result_returns_image_url_object() {
        let output = ViewImageOutput {
            image_url: "data:image/png;base64,AAA".to_string(),
            image_detail: DEFAULT_IMAGE_DETAIL,
            compacted_image_reference: None,
            unified_image_budget: false,
        };

        let result = output.code_mode_result(&ToolPayload::Function {
            arguments: "{}".to_string(),
        });

        assert_eq!(
            result,
            json!({
                "image_url": "data:image/png;base64,AAA",
                "detail": "high",
            })
        );
    }

    #[tokio::test]
    async fn handle_passes_sandbox_context_for_local_filesystem_reads() {
        let (session, mut turn) = make_session_and_context().await;
        let image_dir = tempfile::tempdir().expect("create image temp dir");
        let image_cwd = image_dir.abs();

        replace_primary_environment_cwd(&mut turn, image_cwd.clone());
        let image_path = image_cwd.join("image.png");
        std::fs::write(image_path.as_path(), tiny_png()).expect("write test image");
        Arc::make_mut(&mut turn.config)
            .permissions
            .set_permission_profile(PermissionProfile::Disabled)
            .expect("set thread permission profile");
        let TurnEnvironmentState::Ready(environment) = &mut turn.environments.environments[0]
        else {
            panic!("primary environment should be ready");
        };
        environment.config_mut().permission_profile =
            PermissionProfileSnapshot::legacy(PermissionProfile::read_only());
        let turn = Arc::new(turn);

        let result = ViewImageHandler::default()
            .handle(ToolInvocation {
                session: Arc::new(session),
                step_context: StepContext::for_test(Arc::clone(&turn)),
                turn,
                cancellation_token: tokio_util::sync::CancellationToken::new(),
                tracker: Arc::new(Mutex::new(TurnDiffTracker::new())),
                call_id: "call-view-image".to_string(),
                tool_name: codex_tools::ToolName::plain("view_image"),
                source: ToolCallSource::Direct,
                payload: ToolPayload::Function {
                    arguments: json!({ "path": "image.png" }).to_string(),
                },
            })
            .await;

        let Err(FunctionCallError::RespondToModel(message)) = result else {
            panic!("expected sandboxed filesystem error");
        };
        assert!(
            message.contains("sandboxed filesystem operations require configured runtime paths"),
            "{message}"
        );
    }

    #[tokio::test]
    async fn handle_rejects_unsupported_detail() {
        let (session, turn) = make_session_and_context().await;
        let turn = Arc::new(turn);

        let result = ViewImageHandler::default()
            .handle(ToolInvocation {
                session: Arc::new(session),
                step_context: StepContext::for_test(Arc::clone(&turn)),
                turn,
                cancellation_token: tokio_util::sync::CancellationToken::new(),
                tracker: Arc::new(Mutex::new(TurnDiffTracker::new())),
                call_id: "call-view-image".to_string(),
                tool_name: codex_tools::ToolName::plain("view_image"),
                source: ToolCallSource::Direct,
                payload: ToolPayload::Function {
                    arguments: json!({ "path": "image.png", "detail": "low" }).to_string(),
                },
            })
            .await;

        let Err(FunctionCallError::RespondToModel(message)) = result else {
            panic!("expected unsupported detail error");
        };
        assert_eq!(
            message,
            "view_image.detail only supports `high` or `original`; omit `detail` for default high resized behavior, got `low`"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn handle_loads_compacted_image_references_once_per_active_context() {
        let (session, turn) = make_session_and_context().await;
        let codex_home = session.get_config().await.codex_home.clone();
        let image_data_url = data_url_from_bytes("image/png", &tiny_png());
        let image_reference = store_inline_image(
            &codex_home,
            &session.thread_id().to_string(),
            &image_data_url,
        )
        .await
        .expect("store compacted image")
        .expect("compacted image reference");
        let image_reference = image_reference.reference;
        let session = Arc::new(session);
        let turn = Arc::new(turn);

        let output = ViewImageHandler::default()
            .handle(ToolInvocation {
                session: Arc::clone(&session),
                step_context: StepContext::for_test(Arc::clone(&turn)),
                turn: Arc::clone(&turn),
                cancellation_token: tokio_util::sync::CancellationToken::new(),
                tracker: Arc::new(Mutex::new(TurnDiffTracker::new())),
                call_id: "call-view-compacted-image".to_string(),
                tool_name: codex_tools::ToolName::plain("view_image"),
                source: ToolCallSource::Direct,
                payload: ToolPayload::Function {
                    arguments: json!({ "path": image_reference }).to_string(),
                },
            })
            .await
            .expect("compacted image reference should load");

        let response = output.to_response_item(
            "call-view-compacted-image",
            &ToolPayload::Function {
                arguments: "{}".to_string(),
            },
        );
        let ResponseInputItem::FunctionCallOutput { output, .. } = &response else {
            panic!("expected function call output");
        };
        let FunctionCallOutputBody::ContentItems(items) = &output.body else {
            panic!("expected image content output");
        };
        let [
            FunctionCallOutputContentItem::InputText { text },
            FunctionCallOutputContentItem::InputImage { image_url, .. },
        ] = items.as_slice()
        else {
            panic!("expected reference marker and one image output");
        };
        assert_eq!(text, &compacted_image_loaded_marker(&image_reference));
        assert!(image_url.starts_with("data:application/octet-stream;base64,"));

        let response_item: ResponseItem = response.into();
        session
            .record_conversation_items(turn.as_ref(), std::slice::from_ref(&response_item))
            .await;

        let duplicate = ViewImageHandler::default()
            .handle(ToolInvocation {
                session,
                step_context: StepContext::for_test(Arc::clone(&turn)),
                turn,
                cancellation_token: tokio_util::sync::CancellationToken::new(),
                tracker: Arc::new(Mutex::new(TurnDiffTracker::new())),
                call_id: "call-view-compacted-image-again".to_string(),
                tool_name: codex_tools::ToolName::plain("view_image"),
                source: ToolCallSource::Direct,
                payload: ToolPayload::Function {
                    arguments: json!({ "path": image_reference }).to_string(),
                },
            })
            .await
            .expect("duplicate compacted image reference should be recognized");
        let duplicate_response = duplicate.to_response_item(
            "call-view-compacted-image-again",
            &ToolPayload::Function {
                arguments: "{}".to_string(),
            },
        );
        let ResponseInputItem::FunctionCallOutput { output, .. } = duplicate_response else {
            panic!("expected duplicate function call output");
        };
        let FunctionCallOutputBody::Text(text) = output.body else {
            panic!("expected text-only duplicate output");
        };
        assert!(text.contains("already loaded"));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn handle_reports_missing_compacted_image_references_to_the_model() {
        let (session, turn) = make_session_and_context().await;
        let codex_home = session.get_config().await.codex_home.clone();
        let image_data_url = data_url_from_bytes("image/png", &tiny_png());
        let stored = store_inline_image(
            &codex_home,
            &session.thread_id().to_string(),
            &image_data_url,
        )
        .await
        .expect("store compacted image")
        .expect("compacted image reference");
        let loaded = load_compacted_image(&codex_home, &stored.reference)
            .await
            .expect("load compacted image")
            .expect("stored compacted image");
        std::fs::remove_file(loaded.path.as_path()).expect("remove compacted image");
        let session = Arc::new(session);
        let turn = Arc::new(turn);

        let result = ViewImageHandler::default()
            .handle(ToolInvocation {
                session,
                step_context: StepContext::for_test(Arc::clone(&turn)),
                turn,
                cancellation_token: tokio_util::sync::CancellationToken::new(),
                tracker: Arc::new(Mutex::new(TurnDiffTracker::new())),
                call_id: "call-view-missing-compacted-image".to_string(),
                tool_name: codex_tools::ToolName::plain("view_image"),
                source: ToolCallSource::Direct,
                payload: ToolPayload::Function {
                    arguments: json!({ "path": stored.reference }).to_string(),
                },
            })
            .await;

        let Err(FunctionCallError::RespondToModel(message)) = result else {
            panic!("expected missing compacted image error");
        };
        assert!(message.contains("unable to load compacted image"));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn handle_accepts_explicit_high_detail() {
        let (session, mut turn) = make_session_and_context().await;
        let image_dir = tempfile::tempdir().expect("create image temp dir");
        let image_cwd = image_dir.abs();

        replace_primary_environment_cwd(&mut turn, image_cwd.clone());
        let image_path = image_cwd.join("image.png");
        std::fs::write(image_path.as_path(), tiny_png()).expect("write test image");
        let TurnEnvironmentState::Ready(environment) = &mut turn.environments.environments[0]
        else {
            panic!("primary environment should be ready");
        };
        environment.config_mut().permission_profile =
            PermissionProfileSnapshot::legacy(PermissionProfile::Disabled);
        let turn = Arc::new(turn);

        let result = ViewImageHandler::default()
            .handle(ToolInvocation {
                session: Arc::new(session),
                step_context: StepContext::for_test(Arc::clone(&turn)),
                turn,
                cancellation_token: tokio_util::sync::CancellationToken::new(),
                tracker: Arc::new(Mutex::new(TurnDiffTracker::new())),
                call_id: "call-view-image".to_string(),
                tool_name: codex_tools::ToolName::plain("view_image"),
                source: ToolCallSource::Direct,
                payload: ToolPayload::Function {
                    arguments: json!({ "path": "image.png", "detail": "high" }).to_string(),
                },
            })
            .await;

        result.expect("explicit high detail should be accepted");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn handle_rejects_invalid_image_before_returning_output_to_code_mode() {
        let (session, mut turn) = make_session_and_context().await;
        let image_dir = tempfile::tempdir().expect("create image temp dir");
        let image_cwd = image_dir.abs();

        replace_primary_environment_cwd(&mut turn, image_cwd.clone());
        let image_path = image_cwd.join("not-an-image.txt");
        std::fs::write(image_path.as_path(), b"arbitrary file contents")
            .expect("write invalid image");
        let TurnEnvironmentState::Ready(environment) = &mut turn.environments.environments[0]
        else {
            panic!("primary environment should be ready");
        };
        environment.config_mut().permission_profile =
            PermissionProfileSnapshot::legacy(PermissionProfile::Disabled);
        let turn = Arc::new(turn);

        let result = ViewImageHandler::default()
            .handle(ToolInvocation {
                session: Arc::new(session),
                step_context: StepContext::for_test(Arc::clone(&turn)),
                turn,
                cancellation_token: tokio_util::sync::CancellationToken::new(),
                tracker: Arc::new(Mutex::new(TurnDiffTracker::new())),
                call_id: "call-view-image".to_string(),
                tool_name: codex_tools::ToolName::plain("view_image"),
                source: ToolCallSource::CodeMode {
                    cell_id: "cell-1".to_string(),
                    runtime_tool_call_id: "tool-1".to_string(),
                },
                payload: ToolPayload::Function {
                    arguments: json!({ "path": "not-an-image.txt" }).to_string(),
                },
            })
            .await;

        let Err(FunctionCallError::RespondToModel(message)) = result else {
            panic!("expected invalid image error");
        };
        assert_eq!(message, VIEW_IMAGE_INVALID_MESSAGE);
    }
}
