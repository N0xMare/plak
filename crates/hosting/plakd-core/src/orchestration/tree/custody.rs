//! Tree custody: the claim one coordinator generation holds over its tree
//! (spec 03 §14). The Durable Object store mints it at admission and proves
//! every write against it.

/// One host process image: its process id and a nonce drawn at start, so a
/// reused process id is still another instance. Text form `<pid>-<16 hex>`.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct HostInstance {
    pid: u32,
    nonce: u64,
}

impl HostInstance {
    /// Admits exactly the text form [`Self::generate`] writes.
    ///
    /// # Errors
    ///
    /// Refuses anything else.
    pub fn parse(text: &str) -> Result<Self, String> {
        let invalid = || "custody host instance is not <pid>-<16 hex>".to_owned();
        let (pid, nonce) = text.split_once('-').ok_or_else(invalid)?;
        let canonical_pid = !pid.is_empty()
            && pid.bytes().all(|byte| byte.is_ascii_digit())
            && (pid == "0" || !pid.starts_with('0'));
        let canonical_nonce = nonce.len() == 16
            && nonce
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte));
        if !canonical_pid || !canonical_nonce {
            return Err(invalid());
        }
        Ok(Self {
            pid: pid.parse().map_err(|_| invalid())?,
            nonce: u64::from_str_radix(nonce, 16).map_err(|_| invalid())?,
        })
    }

    /// The instance's process id.
    #[must_use]
    pub const fn pid(self) -> u32 {
        self.pid
    }
}

impl std::fmt::Display for HostInstance {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{}-{:016x}", self.pid, self.nonce)
    }
}

/// One host process, as custody names it.
#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct CustodyHost {
    /// The host's stable identity, the same across its restarts.
    pub host_id: String,
    /// This process image.
    pub instance: HostInstance,
    /// The holding binary's build id, when it knows one.
    pub binary: Option<String>,
    /// The machine the process runs on, so liveness can tell a holder on
    /// this machine from one elsewhere.
    pub host_name: String,
}

/// The proof a holder carries: the tree, itself, and the fence its take
/// minted.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CustodyClaim {
    /// The tree in custody.
    pub tree_id: String,
    /// The holder this claim names.
    pub host: CustodyHost,
    /// The fence the take minted.
    pub fence: u64,
}
