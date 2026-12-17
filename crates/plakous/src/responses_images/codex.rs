use super::{
    Arc, ImageGenFuture, ImageGenPort, ImageGenRequest, OperationContext, ResponsesImageFlavor,
    error_of,
};
use plakous_providers::routes::codex_oauth::CODEX_IMAGE_MODEL;
use plakous_providers::routes::openai_api::{ImageFlavor, ImageRequest, ImageSource};

/// One session's Codex subscription image generation as an [`ImageGenPort`].
pub struct CodexImagePort(Arc<plakous_providers::routes::codex_oauth::CodexImages>);

impl CodexImagePort {
    /// Wraps the session's images executor.
    #[must_use]
    pub fn new(images: plakous_providers::routes::codex_oauth::CodexImages) -> Self {
        Self(Arc::new(images))
    }
}

impl ImageGenPort for CodexImagePort {
    fn max_edit_images(&self) -> usize {
        ResponsesImageFlavor::Codex.max_edit_images()
    }

    fn takes_size(&self) -> bool {
        ResponsesImageFlavor::Codex.takes_size()
    }

    fn generate(&self, request: ImageGenRequest, control: OperationContext) -> ImageGenFuture {
        let images = Arc::clone(&self.0);
        Box::pin(async move {
            let request = ImageRequest {
                model: CODEX_IMAGE_MODEL.into(),
                flavor: ImageFlavor::Codex,
                prompt: request.prompt,
                size: request.size,
                edit_from: request
                    .edit_from
                    .into_iter()
                    .map(|source| ImageSource {
                        media_type: source.media_type.into(),
                        bytes: source.bytes,
                    })
                    .collect(),
            };
            images
                .generate(&request, control.cancellation())
                .await
                .map_err(|error| error_of(&error))
        })
    }
}
