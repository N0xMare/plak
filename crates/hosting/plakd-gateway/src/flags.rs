//! `<home>/gateway/flags.json`: the kill switch. The gateway is its only writer.

use std::path::Path;

use plakous::gateway::protocol::GatewayAccount;
use plakous::gateway::protocol::scope::CallerId;

use super::io_file::write_private;
use plakous::auth::private_fs::WriteError;

#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
struct File {
    version: u32,
    disabled_all: bool,
    disabled_accounts: Vec<String>,
    disabled_callers: Vec<String>,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct Flags {
    path: std::path::PathBuf,
    disabled_all: bool,
    accounts: Vec<GatewayAccount>,
    callers: Vec<CallerId>,
}

impl Flags {
    pub(crate) fn load(path: &Path) -> Result<Self, String> {
        let input = match super::io_file::read_private(path) {
            Ok(input) => input,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Self {
                    path: path.to_path_buf(),
                    ..Self::default()
                });
            }
            Err(error) => return Err(error.to_string()),
        };
        let file: File = serde_json::from_reader(std::io::BufReader::new(input))
            .map_err(|error| error.to_string())?;
        if file.version != 1 {
            return Err("flags.json version is not 1".to_owned());
        }
        Ok(Self {
            path: path.to_path_buf(),
            disabled_all: file.disabled_all,
            accounts: file
                .disabled_accounts
                .into_iter()
                .map(GatewayAccount::new)
                .collect::<Result<Vec<_>, _>>()
                .map_err(|error| error.to_string())?,
            callers: file
                .disabled_callers
                .into_iter()
                .map(CallerId::new)
                .collect::<Result<Vec<_>, _>>()
                .map_err(|error| error.to_string())?,
        })
    }

    pub(crate) fn disabled_all(&self) -> bool {
        self.disabled_all
    }

    pub(crate) fn account_disabled(&self, account: &GatewayAccount) -> bool {
        self.accounts.iter().any(|disabled| disabled == account)
    }

    pub(crate) fn caller_disabled(&self, caller: &CallerId) -> bool {
        self.callers.iter().any(|disabled| disabled == caller)
    }

    pub(crate) fn disable_all(&mut self) -> Result<(), WriteError> {
        self.disabled_all = true;
        self.store()
    }

    pub(crate) fn disable_account(&mut self, account: GatewayAccount) -> Result<(), WriteError> {
        if !self.accounts.contains(&account) {
            self.accounts.push(account);
        }
        self.store()
    }

    pub(crate) fn disable_caller(&mut self, caller: CallerId) -> Result<(), WriteError> {
        if !self.callers.contains(&caller) {
            self.callers.push(caller);
        }
        self.store()
    }

    pub(crate) fn enable_all(&mut self) -> Result<(), WriteError> {
        self.update(|next| next.disabled_all = false)
    }

    pub(crate) fn enable_account(&mut self, account: &GatewayAccount) -> Result<(), WriteError> {
        self.update(|next| next.accounts.retain(|disabled| disabled != account))
    }

    pub(crate) fn enable_caller(&mut self, caller: &CallerId) -> Result<(), WriteError> {
        self.update(|next| next.callers.retain(|disabled| disabled != caller))
    }

    /// Rename changes the visible flags even if the directory sync fails.
    fn update(&mut self, change: impl FnOnce(&mut Self)) -> Result<(), WriteError> {
        let mut next = self.clone();
        change(&mut next);
        let saved = next.store();
        if !matches!(saved, Err(WriteError::Refused(_))) {
            *self = next;
        }
        saved
    }

    pub(crate) fn summary(&self) -> String {
        format!(
            "all={} accounts={} callers={}",
            self.disabled_all,
            self.accounts.len(),
            self.callers.len()
        )
    }

    fn store(&self) -> Result<(), WriteError> {
        let file = File {
            version: 1,
            disabled_all: self.disabled_all,
            disabled_accounts: self.accounts.iter().map(ToString::to_string).collect(),
            disabled_callers: self
                .callers
                .iter()
                .map(|id| id.as_str().to_owned())
                .collect(),
        };
        let bytes = serde_json::to_vec_pretty(&file).map_err(std::io::Error::other)?;
        write_private(&self.path, &bytes)
    }
}
