use super::ProductCapability;

pub(super) static OPENAI: ProductCapability = ProductCapability {
    route: &crate::hosted::capabilities::OPENAI,
    label: "OpenAI",
    short_label: "OpenAI",
    recommendation: None,
    doctor: None,
    preset: None,
};
