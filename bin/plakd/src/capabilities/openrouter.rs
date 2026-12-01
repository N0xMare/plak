use super::{ProductCapability, RouteDoctor};

pub(super) static OPENROUTER: ProductCapability = ProductCapability {
    route: &crate::hosted::capabilities::OPENROUTER,
    label: "OpenRouter",
    short_label: "OpenRouter",
    recommendation: None,
    doctor: Some(RouteDoctor::OpenRouterCatalog),
    preset: None,
};
