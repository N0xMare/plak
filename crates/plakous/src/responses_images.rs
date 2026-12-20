//! The neutral image generation port over the OpenAI API, Codex and xAI
//! API images executors.

use std::sync::Arc;

use crate::packs::web::{ImageGenFuture, ImageGenPort, ImageGenRequest};
use plakous_tools::OperationContext;

use plakous_providers::codec::side::{
    ImageFlavor as ResponsesImageFlavor, ImageRequest as ResponsesImageRequest,
    ImageSource as ResponsesImageSource,
};

use crate::retrieval_outcome::error_of;

/// Image generation bound to one route's model and edit limits.
pub struct ImagePort<E> {
    executor: Arc<E>,
    model: &'static str,
    flavor: ResponsesImageFlavor,
}

trait Generate: Send + Sync + 'static {
    fn run(
        &self,
        request: &ResponsesImageRequest,
        control: OperationContext,
    ) -> impl Future<Output = Result<Vec<u8>, plakous_providers::codec::side::SideError>> + Send;
}

impl<E: Generate> ImageGenPort for ImagePort<E> {
    fn max_edit_images(&self) -> usize {
        self.flavor.max_edit_images()
    }

    fn takes_size(&self) -> bool {
        self.flavor.takes_size()
    }

    fn generate(&self, request: ImageGenRequest, control: OperationContext) -> ImageGenFuture {
        let executor = Arc::clone(&self.executor);
        let request = lowered(self.model, self.flavor, request);
        Box::pin(async move {
            executor
                .run(&request, control)
                .await
                .map_err(|error| error_of(&error))
        })
    }
}

#[cfg(any(feature = "openai", feature = "codex"))]
use plakous_providers::routes::openai_api::OpenAiImages;

#[cfg(any(feature = "openai", feature = "codex"))]
impl Generate for OpenAiImages {
    async fn run(
        &self,
        request: &ResponsesImageRequest,
        control: OperationContext,
    ) -> Result<Vec<u8>, plakous_providers::codec::side::SideError> {
        self.generate(request, control.cancellation()).await
    }
}

/// OpenAI API image generation.
#[cfg(feature = "openai")]
pub type OpenAiImagePort = ImagePort<OpenAiImages>;

#[cfg(feature = "openai")]
impl OpenAiImagePort {
    /// Wraps the session's images executor.
    #[must_use]
    pub fn new(images: OpenAiImages) -> Self {
        Self {
            executor: Arc::new(images),
            model: plakous_providers::routes::openai_api::OPENAI_IMAGE_MODEL,
            flavor: ResponsesImageFlavor::OpenAi,
        }
    }
}

// Codex uses the same executor as OpenAI, but a different model and edit limit.
#[cfg(feature = "codex")]
pub(crate) fn codex(images: OpenAiImages) -> ImagePort<OpenAiImages> {
    ImagePort {
        executor: Arc::new(images),
        model: plakous_providers::routes::codex_oauth::CODEX_IMAGE_MODEL,
        flavor: ResponsesImageFlavor::Codex,
    }
}

#[cfg(any(feature = "xai", feature = "grok"))]
use plakous_providers::routes::xai_api::XaiImages;

/// xAI API and SuperGrok image generation.
#[cfg(any(feature = "xai", feature = "grok"))]
pub type XaiImagePort = ImagePort<XaiImages>;

#[cfg(any(feature = "xai", feature = "grok"))]
impl Generate for XaiImages {
    async fn run(
        &self,
        request: &ResponsesImageRequest,
        control: OperationContext,
    ) -> Result<Vec<u8>, plakous_providers::codec::side::SideError> {
        self.generate(request, control.cancellation()).await
    }
}

#[cfg(any(feature = "xai", feature = "grok"))]
impl XaiImagePort {
    /// Wraps the session's images executor.
    #[must_use]
    pub fn new(images: XaiImages) -> Self {
        Self {
            executor: Arc::new(images),
            model: plakous_providers::routes::xai_api::XAI_IMAGE_MODEL,
            flavor: ResponsesImageFlavor::Xai,
        }
    }
}

/// One image request on the route body.
fn lowered(
    model: &str,
    flavor: ResponsesImageFlavor,
    request: ImageGenRequest,
) -> ResponsesImageRequest {
    ResponsesImageRequest {
        model: model.to_owned(),
        flavor,
        prompt: request.prompt,
        size: request.size,
        edit_from: request
            .edit_from
            .into_iter()
            .map(|source| ResponsesImageSource {
                media_type: source.media_type.to_owned(),
                bytes: source.bytes,
            })
            .collect(),
    }
}

#[cfg(test)]
mod tests {
    use crate::packs::web::ImageGenSource;

    use super::*;

    #[test]
    fn requests_lower_onto_the_route_body() -> Result<(), Box<dyn std::error::Error>> {
        let request = ImageGenRequest {
            prompt: "a red fox".to_owned(),
            size: Some("1024x1024".to_owned()),
            edit_from: vec![ImageGenSource {
                media_type: "image/png",
                bytes: b"ab".to_vec(),
            }],
        };
        let body = lowered("gpt-image-2", ResponsesImageFlavor::OpenAi, request).body()?;
        assert_eq!(
            String::from_utf8(body)?,
            concat!(
                r#"{"images":[{"image_url":"data:image/png;base64,YWI="}],"#,
                r#""model":"gpt-image-2","n":1,"prompt":"a red fox","size":"1024x1024"}"#
            )
        );
        Ok(())
    }
}
