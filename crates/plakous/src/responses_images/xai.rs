use super::{
    Arc, ImageGenFuture, ImageGenPort, ImageGenRequest, OperationContext, ResponsesImageFlavor,
    error_of,
};
use plakous_providers::routes::xai_api::{
    ImageFlavor, ImageRequest, ImageSource, XAI_IMAGE_MODEL, XaiImages,
};

/// One session's xAI API or SuperGrok image generation as an [`ImageGenPort`].
pub struct XaiImagePort(Arc<XaiImages>);

impl XaiImagePort {
    /// Wraps the session's images executor.
    #[must_use]
    pub fn new(images: XaiImages) -> Self {
        Self(Arc::new(images))
    }
}

impl ImageGenPort for XaiImagePort {
    fn max_edit_images(&self) -> usize {
        ResponsesImageFlavor::Xai.max_edit_images()
    }

    fn takes_size(&self) -> bool {
        ResponsesImageFlavor::Xai.takes_size()
    }

    fn generate(&self, request: ImageGenRequest, control: OperationContext) -> ImageGenFuture {
        let images = Arc::clone(&self.0);
        Box::pin(async move {
            let request = ImageRequest {
                model: XAI_IMAGE_MODEL.into(),
                flavor: ImageFlavor::Xai,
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
