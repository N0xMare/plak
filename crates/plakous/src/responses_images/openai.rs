use super::{
    Arc, ImageGenFuture, ImageGenPort, ImageGenRequest, OperationContext, ResponsesImageFlavor,
    error_of,
};
use plakous_providers::routes::openai_api::{
    ImageFlavor, ImageRequest, ImageSource, OPENAI_IMAGE_MODEL,
};

/// One session's OpenAI API image generation as an [`ImageGenPort`].
pub struct OpenAiImagePort(Arc<plakous_providers::routes::openai_api::OpenAiImages>);

impl OpenAiImagePort {
    /// Wraps the session's images executor.
    #[must_use]
    pub fn new(images: plakous_providers::routes::openai_api::OpenAiImages) -> Self {
        Self(Arc::new(images))
    }
}

impl ImageGenPort for OpenAiImagePort {
    fn max_edit_images(&self) -> usize {
        ResponsesImageFlavor::OpenAi.max_edit_images()
    }

    fn takes_size(&self) -> bool {
        ResponsesImageFlavor::OpenAi.takes_size()
    }

    fn generate(&self, request: ImageGenRequest, control: OperationContext) -> ImageGenFuture {
        let images = Arc::clone(&self.0);
        Box::pin(async move {
            let request = ImageRequest {
                model: OPENAI_IMAGE_MODEL.into(),
                flavor: ImageFlavor::OpenAi,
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
