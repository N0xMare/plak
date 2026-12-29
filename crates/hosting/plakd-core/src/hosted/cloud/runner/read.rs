//! One unkeyed read of a paired runner (chapter 01 §8.4), sent on a fresh
//! bound connection and only to a runner that advertises its capability.

use plakd_wire_types::projects::MachineRead;
use plakous::runner::protocol::{HostFrame, Refusal, RequestClass, RunnerFrame};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::Value;

use super::{Expected, Link, LinkError, Rpc, RunnerHost};

pub(super) struct Read {
    pub(super) capability: &'static str,
    pub(super) verb: &'static str,
    /// How long the runner may take to answer.
    pub(super) window_ms: u64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
enum Answer<T> {
    Ok(T),
    Err(Refused),
}

/// A workspace refusal: only its kind is passed on.
#[derive(Deserialize)]
struct Refused {
    kind: String,
}

/// Whether `kind` is spelled like a workspace refusal, so it is passed on.
fn refusal_kind(kind: &str) -> bool {
    (1..=32).contains(&kind.len())
        && kind
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte == b'_')
}

impl Read {
    /// Binds a connection as `expected`, asks and closes it.
    pub(super) async fn ask<T: DeserializeOwned>(
        &self,
        host: &dyn RunnerHost,
        expected: Expected,
        payload: Value,
    ) -> Result<MachineRead<T>, LinkError> {
        let link = Link::connect(host, expected).await?;
        let answer = self.exchange(host, &link, payload).await;
        link.close();
        answer
    }

    async fn exchange<T: DeserializeOwned>(
        &self,
        host: &dyn RunnerHost,
        link: &Link,
        payload: Value,
    ) -> Result<MachineRead<T>, LinkError> {
        let advertised = &link.hello().capabilities;
        if !advertised.iter().any(|name| name == self.capability) {
            return Ok(MachineRead::Unsupported);
        }
        let request = Rpc::new(self.verb, payload)?.request(
            link,
            RequestClass::BuildRead,
            None,
            self.window_ms,
        );
        let frame = HostFrame::Request(request);
        match link.exchange(host, frame, self.window_ms).await? {
            RunnerFrame::Result { payload, .. } => match serde_json::from_value(payload) {
                Ok(Answer::Ok(answer)) => Ok(MachineRead::Answered(answer)),
                Ok(Answer::Err(Refused { kind })) if refusal_kind(&kind) => {
                    Ok(MachineRead::Refused(kind))
                }
                _ => Err(LinkError::Refused("malformed answer to a read")),
            },
            RunnerFrame::Refused {
                refusal: Refusal::Unsupported { .. },
                ..
            } => Ok(MachineRead::Unsupported),
            _ => Err(LinkError::Refused("runner did not answer the read")),
        }
    }
}
