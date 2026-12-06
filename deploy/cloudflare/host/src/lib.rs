//! Cloudflare platform bindings for the preview hosted host.

#![cfg(target_arch = "wasm32")]

mod database;
mod tree;

use js_sys::Function;
use plakd_core::hosted::cloud::sql::{Error, SchemaStep, Sql, admit};
use wasm_bindgen::prelude::{JsError, wasm_bindgen};

use database::DoDatabase;

/// Revision written to new and older stores.
const WRITE_REVISION: u64 = 1;
/// Highest stored revision this build reads. Raise it only with a schema
/// for that revision; a newer store answers `retry_later` without a write.
const READABLE_REVISION: u64 = 1;

/// Stable admission identity for each class's store.
#[wasm_bindgen]
pub enum ObjectKind {
    Home,
    Tree,
    Line,
}

/// Result of the core admission transaction. JavaScript maps it to an RPC reply.
#[wasm_bindgen]
pub struct AdmissionReply {
    #[wasm_bindgen(readonly)]
    pub revision: u64,
    #[wasm_bindgen(readonly)]
    pub generation: Option<u64>,
    #[wasm_bindgen(readonly)]
    pub supported_revision: Option<u64>,
}

/// Opens one Durable Object instance through the core SQL admission port.
#[wasm_bindgen]
pub fn admit_object(host: Function, kind: ObjectKind) -> Result<AdmissionReply, JsError> {
    let database = DoDatabase::new(host)?;
    let app = match kind {
        ObjectKind::Home => "home",
        ObjectKind::Tree => "tree",
        ObjectKind::Line => "line",
    };
    match admit(
        &database,
        app,
        WRITE_REVISION,
        READABLE_REVISION,
        |tx, step| schema(tx, step),
    ) {
        Ok(admission) => Ok(AdmissionReply {
            revision: admission.schema_revision(),
            generation: Some(admission.generation()),
            supported_revision: None,
        }),
        Err(Error::NewerRevision { stored, readable }) => Ok(AdmissionReply {
            revision: stored,
            generation: None,
            supported_revision: Some(readable),
        }),
        Err(error) => Err(error.into()),
    }
}

/// Revision 1 holds only the admission table. An object is created only when
/// it has no other tables, and an existing catalog must match exactly.
fn schema(tx: &impl Sql, step: SchemaStep) -> Result<(), Error> {
    match step {
        SchemaStep::Create(1) | SchemaStep::Validate(1) => {
            let mut foreign = false;
            tx.visit(
                "SELECT name FROM sqlite_schema WHERE type='table' AND name<>'cloud_admission'
                    AND substr(name,1,7)<>'sqlite_' AND substr(name,1,4)<>'_cf_'",
                &[],
                |_| {
                    foreign = true;
                    Ok(())
                },
            )?;
            if foreign {
                Err(Error::Admission)
            } else {
                Ok(())
            }
        }
        _ => Err(Error::Admission),
    }
}
