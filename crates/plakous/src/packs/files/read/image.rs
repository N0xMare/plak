//! Image reads: `read` of a PNG, JPEG, GIF or WebP file returns the image.
//!
//! Only workspace paths are sniffed. Job-output and skill paths stay on the
//! text path. A successful image is not a text-read observation.

use std::path::{Path, PathBuf};

use plakous_model::{ImageBlock, ImageDetailHint, MediaSource};
use plakous_tools::{
    ImageSniffError, MAX_WORKSPACE_READ_SLICE_BYTES, ToolContext, ToolOutcome, ToolRuntimeError,
    ToolRuntimeErrorKind, WorkspaceReadSliceRequest, backend_runtime_error, content_runtime_error,
    operation_context, sniff_image,
};

const IMAGE_READS_UNAVAILABLE: &str = "image reads are unavailable in this build";
const IMAGE_BUDGET: &str = "image does not fit the 1 MiB tool-result budget even downscaled";

/// First read used to decide whether the file is an image. A non-image stops
/// here so the text read is the only read of the rest of the file. An image
/// is read whole: the workspace read refuses a file over its 16 MiB bound
/// before the first slice, and every resume is pinned to that content.
const SNIFF_BYTES: u64 = 8 * 1024;

/// The image outcome when `path` is a workspace image, else `None`.
pub(super) async fn read_image(
    context: &ToolContext,
    path: &Path,
) -> Result<Option<ToolOutcome>, ToolRuntimeError> {
    let Ok(path) = super::relative_workspace_path(context, path) else {
        return Ok(None);
    };
    match load_image(context, path).await? {
        Some(bytes) => image_outcome(context, bytes).await.map(Some),
        None => Ok(None),
    }
}

fn is_image(bytes: &[u8]) -> bool {
    match sniff_image(bytes) {
        Ok(_) | Err(ImageSniffError::Dimensions) => true,
        Err(_) => false,
    }
}

async fn load_image(
    context: &ToolContext,
    path: PathBuf,
) -> Result<Option<Vec<u8>>, ToolRuntimeError> {
    let request =
        WorkspaceReadSliceRequest::start(path, SNIFF_BYTES).map_err(backend_runtime_error)?;
    context.check_cancelled()?;
    let slice = context
        .environment()
        .read_workspace(request, operation_context(context))
        .await
        .map_err(backend_runtime_error)?;
    if !is_image(slice.bytes()) {
        return Ok(None);
    }
    let mut bytes = slice.bytes().to_vec();
    let mut next = slice.next().cloned();
    while let Some(cursor) = next {
        let request = WorkspaceReadSliceRequest::resume(cursor, MAX_WORKSPACE_READ_SLICE_BYTES)
            .map_err(backend_runtime_error)?;
        context.check_cancelled()?;
        let slice = context
            .environment()
            .read_workspace(request, operation_context(context))
            .await
            .map_err(backend_runtime_error)?;
        bytes.extend_from_slice(slice.bytes());
        next = slice.next().cloned();
    }
    Ok(Some(bytes))
}

async fn image_outcome(
    context: &ToolContext,
    bytes: Vec<u8>,
) -> Result<ToolOutcome, ToolRuntimeError> {
    let Some(session) = plakous_tools::internal::visual_read(context.environment()) else {
        return ToolOutcome::failure_text(IMAGE_READS_UNAVAILABLE);
    };
    if !session.accepts_images() {
        return ToolOutcome::failure_text(session.image_refusal());
    }
    let Some(normalizer) = session.normalizer() else {
        return ToolOutcome::failure_text(IMAGE_READS_UNAVAILABLE);
    };
    context.check_cancelled()?;
    let prepared = plakous_tools::internal::normalize_tool_image(
        normalizer,
        Ok(bytes),
        context.cancellation(),
    )
    .await
    .map_err(|error| {
        if error.kind() == ToolRuntimeErrorKind::Cancelled {
            error
        } else {
            ToolRuntimeError::new(
                ToolRuntimeErrorKind::Execution,
                "image normalization task failed",
            )
        }
    })?;
    context.check_cancelled()?;
    let prepared = match prepared {
        Ok(prepared) => prepared,
        Err(error) => return ToolOutcome::failure_text(error),
    };
    let image = ImageBlock::with_detail(
        prepared.media_type(),
        MediaSource::bytes(prepared.bytes().to_vec()).map_err(content_runtime_error)?,
        Some(ImageDetailHint::High),
    )
    .map_err(content_runtime_error)?;
    match ToolOutcome::success(vec![plakous_model::ToolResultPart::Image(image)]) {
        Ok(outcome) => Ok(plakous_tools::internal::mark_tool_images_prepared(outcome)),
        Err(_) => ToolOutcome::failure_text(IMAGE_BUDGET),
    }
}
