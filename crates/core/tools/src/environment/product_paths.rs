//! The names an embedding product gives its files on the host.

use super::{ExecutionEnvironmentError, ExecutionEnvironmentErrorKind};

const DEFAULT_APPLICATION: &str = "plakous";
const MAX_APPLICATION_BYTES: usize = 32;

/// Names an embedding product gives its home, its state and the temporary
/// entries the host backend creates for it.
///
/// One application name yields every name, so they cannot disagree: the
/// `<APP>_HOME` variable, the `.<app>` directory under the user's home, the
/// `<app>` directory under the XDG state home, and the `.<app>-` prefix of
/// temporary entries. The default application is `plakous`.
///
/// This is live host policy, not descriptor identity material.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProductPaths {
    application: String,
}

impl ProductPaths {
    /// Names the product's paths after `application`.
    ///
    /// # Errors
    /// Rejects a name that is not 1 to 32 bytes of a lowercase ASCII letter
    /// followed by lowercase ASCII letters, digits or hyphens.
    pub fn for_application(application: &str) -> Result<Self, ExecutionEnvironmentError> {
        let bytes = application.as_bytes();
        let valid = bytes.len() <= MAX_APPLICATION_BYTES
            && bytes.first().is_some_and(u8::is_ascii_lowercase)
            && bytes
                .iter()
                .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || *byte == b'-');
        if !valid {
            return Err(ExecutionEnvironmentError::new(
                ExecutionEnvironmentErrorKind::Workspace,
                "product application name is invalid",
            ));
        }
        Ok(Self {
            application: application.to_owned(),
        })
    }

    /// The application name every other name derives from.
    #[must_use]
    pub fn application(&self) -> &str {
        &self.application
    }

    /// The environment variable naming the product home: `<APP>_HOME`, with
    /// the name upper-cased and its hyphens as underscores.
    #[must_use]
    pub fn home_variable(&self) -> String {
        let name = self.application.to_ascii_uppercase().replace('-', "_");
        format!("{name}_HOME")
    }

    /// The product home's name under the user's home: `.<app>`.
    #[must_use]
    pub fn home_directory(&self) -> String {
        format!(".{}", self.application)
    }

    /// The product's directory name under the XDG state home: `<app>`.
    #[must_use]
    pub fn state_directory(&self) -> &str {
        &self.application
    }

    /// The name of one temporary entry: `.<app>-<purpose>-<process>-<sequence>`.
    #[cfg(unix)]
    pub(super) fn temporary_name(&self, purpose: &str, sequence: u64) -> String {
        format!(
            ".{}-{purpose}-{}-{sequence}",
            self.application,
            std::process::id()
        )
    }
}

impl Default for ProductPaths {
    fn default() -> Self {
        Self {
            application: DEFAULT_APPLICATION.to_owned(),
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "unit tests")]
mod tests {
    use super::ProductPaths;

    #[test]
    fn one_application_name_yields_every_product_name() {
        let paths = ProductPaths::for_application("my-agent2").unwrap();
        assert_eq!(paths.application(), "my-agent2");
        assert_eq!(paths.home_variable(), "MY_AGENT2_HOME");
        assert_eq!(paths.home_directory(), ".my-agent2");
        assert_eq!(paths.state_directory(), "my-agent2");
        #[cfg(unix)]
        assert_eq!(
            paths.temporary_name("mutation", 7),
            format!(".my-agent2-mutation-{}-7", std::process::id())
        );

        let library = ProductPaths::default();
        assert_eq!(library.home_variable(), "PLAKOUS_HOME");
        assert_eq!(library.home_directory(), ".plakous");
        assert_eq!(library.state_directory(), "plakous");
    }

    #[test]
    fn an_application_name_cannot_spell_a_path_or_another_variable() {
        for refused in [
            "",
            "Plak",
            "1plak",
            "-plak",
            "plak_home",
            "plak/state",
            "..",
            "plak\0",
            "a23456789012345678901234567890123",
        ] {
            assert!(ProductPaths::for_application(refused).is_err(), "{refused}");
        }
        assert!(ProductPaths::for_application("a2345678901234567890123456789012").is_ok());
    }
}
