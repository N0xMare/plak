use super::{
    NativeSubscriptionError, SubscriptionPaths, SubscriptionState, new_random_identity,
    read_private_bounded, write_private_atomic,
};

/// Serializes first use, which mints and persists the installation's id.
static DEVICE_ID: std::sync::Mutex<()> = std::sync::Mutex::new(());

impl SubscriptionPaths {
    pub(in crate::subscriptions) fn claude_client_device_id(
        &self,
    ) -> Result<
        plakous_providers::routes::claude_oauth::ClaudeClientDeviceId,
        NativeSubscriptionError,
    > {
        self.prepare()?;
        let path = self.layout_root().join("client-device-id");
        let _guard = DEVICE_ID
            .lock()
            .map_err(|_| NativeSubscriptionError::Internal)?;
        let value = match read_private_bounded(&path) {
            Ok(bytes) => {
                String::from_utf8(bytes).map_err(|_| NativeSubscriptionError::UnsafeStorage)?
            }
            Err(NativeSubscriptionError::AcceptanceRequired) => {
                let value = new_random_identity()?;
                write_private_atomic(&path, value.as_bytes())?;
                value
            }
            Err(error) => return Err(error),
        };
        plakous_providers::routes::claude_oauth::ClaudeClientDeviceId::new(value)
            .map_err(|_| NativeSubscriptionError::UnsafeStorage)
    }
}
impl SubscriptionState {
    pub(in crate::subscriptions) fn claude_client_device_id(
        &self,
    ) -> Result<
        plakous_providers::routes::claude_oauth::ClaudeClientDeviceId,
        NativeSubscriptionError,
    > {
        self.paths.claude_client_device_id()
    }
}
