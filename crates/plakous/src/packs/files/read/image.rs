//! Image reads: `read` of a PNG, JPEG, GIF or WebP file returns the image.
//!
//! Sniffing piggybacks on the first workspace read slice so ordinary text
//! reads incur zero extra runner round-trips. Job-output and skill paths stay
//! on the text path.

use plakous_model::{ImageBlock, ImageDetailHint, MediaSource};
use plakous_tools::{
    ImageSniffError, MAX_WORKSPACE_READ_SLICE_BYTES, ToolContext, ToolOutcome, ToolRuntimeError,
    ToolRuntimeErrorKind, WorkspaceReadCursor, WorkspaceReadSliceRequest, backend_runtime_error,
    content_runtime_error, operation_context, sniff_image,
};

const IMAGE_READS_UNAVAILABLE: &str = "image reads are unavailable in this build";
const IMAGE_BUDGET: &str = "image does not fit the 1 MiB tool-result budget even downscaled";

pub(super) fn is_image(bytes: &[u8]) -> bool {
    match sniff_image(bytes) {
        Ok(_) | Err(ImageSniffError::Dimensions) => true,
        Err(_) => false,
    }
}

/// Completes reading a workspace image from its already-fetched first slice
/// and normalizes it into an image tool outcome.
pub(super) async fn finish_image(
    context: &ToolContext,
    mut bytes: Vec<u8>,
    mut next: Option<WorkspaceReadCursor>,
) -> Result<ToolOutcome, ToolRuntimeError> {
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
    image_outcome(context, bytes).await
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
