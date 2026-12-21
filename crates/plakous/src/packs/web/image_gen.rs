//! `image_gen`: one image generation or edit through the session's route,
//! written into the workspace.
//!
//! A call validates its arguments, refuses an output path that already
//! exists, reads its edit inputs from the workspace, and hands one
//! [`ImageGenRequest`] to the session's [`ImageGenPort`], which sends one
//! images request on the session's own route, account and credential. The
//! returned image is written through the workspace mutation seam, which
//! keeps it contained and never overwrites a file. The tool is mutating: a
//! crash after its claim is an unknown outcome, never replayed, so a
//! generation is never paid for twice by recovery.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use plakous_model::{
    ImageBlock, MediaSource, TextBlock, ToolConcurrency, ToolDefinition, ToolEffect,
    ToolInputContract, ToolName, ToolOutputContract, ToolResultPart,
};
use plakous_tools::{
    ExecutionBackendErrorKind, MAX_STANDARD_IMAGE_BYTES, MenuEntry, PassthroughPack,
    RegisteredToolId, RetrievalErrorKind, ToolContext, ToolExecutor, ToolExecutorId, ToolFuture,
    ToolInvocation, ToolOutcome, ToolPack, ToolRegistration, ToolRuntimeError,
    ToolRuntimeErrorKind, WorkspaceExpectedFileState, WorkspaceMutation,
    WorkspaceMutationTransaction, WorkspaceReadSliceRequest, WorkspaceReplacement, object_schema,
    operation_context,
};
use serde::Deserialize;
use serde_json::{Value, json};

/// `image_gen` description on a route that takes a size.
pub const PLAKOUS_WEB_IMAGE_GEN_DESCRIPTION: &str = "Generate an image from a text prompt, or edit existing images, and save it as a new file in the workspace. prompt describes the image or the change to make. path is the new file to write; an existing file is never overwritten. size is WIDTHxHEIGHT, for example 1024x1024, or auto; omit it where the route takes no size. edit_from lists workspace PNG, JPEG or WebP files to edit. Each call sends one paid image request through the session's provider. The result names the file and its media type, dimensions and byte size, and shows the image when it is at most 196608 bytes.";

/// `image_gen` description on a route that takes no size, whose schema
/// offers none.
pub const PLAKOUS_WEB_IMAGE_GEN_SIZELESS_DESCRIPTION: &str = "Generate an image from a text prompt, or edit existing images, and save it as a new file in the workspace. prompt describes the image or the change to make. path is the new file to write; an existing file is never overwritten. This route chooses the image size. edit_from lists workspace PNG, JPEG or WebP files to edit. Each call sends one paid image request through the session's provider. The result names the file and its media type, dimensions and byte size, and shows the image when it is at most 196608 bytes.";
use crate::packs::web::{SEMANTIC_VERSION, invalid, registration_error, require_text};

use crate::packs::web::{
    MAX_IMAGE_EDIT_INPUT_BYTES, MAX_IMAGE_EDIT_INPUTS, MAX_IMAGE_PROMPT_BYTES,
};

const TOOL_NAME: &str = "image_gen";
const MAX_PATH_BYTES: usize = 1024;

use crate::packs::web::{ImageGenPort, ImageGenRequest, ImageGenSource};

/// The `image_gen` tool: one registration, appended after the core menu in
/// every vocabulary under the same name.
#[derive(Clone)]
pub struct ImageGenPack {
    port: Arc<dyn ImageGenPort>,
}

impl ImageGenPack {
    /// Binds `image_gen` to the route's `port`.
    #[must_use]
    pub fn new(port: Arc<dyn ImageGenPort>) -> Self {
        Self { port }
    }

    /// The schema offers `size` only where the route takes one, so a model
    /// is never shown an argument its route refuses.
    fn registration(&self) -> Result<ToolRegistration, ToolRuntimeError> {
        let takes_size = self.port.takes_size();
        let definition = ToolDefinition::new(
            ToolName::new(TOOL_NAME).map_err(registration_error("image_gen name is invalid"))?,
            SEMANTIC_VERSION,
            if takes_size {
                PLAKOUS_WEB_IMAGE_GEN_DESCRIPTION
            } else {
                PLAKOUS_WEB_IMAGE_GEN_SIZELESS_DESCRIPTION
            },
            ToolInputContract::structured(schema(takes_size))
                .map_err(registration_error("image_gen schema is invalid"))?,
            ToolOutputContract::portable_model_content(),
            ToolConcurrency::Serial,
            ToolEffect::Mutating,
        )
        .map_err(registration_error("image_gen definition is invalid"))?;
        Ok(ToolRegistration::new(
            RegisteredToolId::new("plakous.web.image_gen.v1")
                .map_err(registration_error("image_gen id is invalid"))?,
            ToolExecutorId::new("plakous.web.image_gen.executor.v1")
                .map_err(registration_error("image_gen executor id is invalid"))?,
            plakous_tools::ToolExecutorBindingIdentity::new(1, &[super::ISSUER, b"image_gen"])
                .map_err(registration_error("image_gen binding identity is invalid"))?,
            definition,
            Arc::new(ImageGenTool {
                port: Arc::clone(&self.port),
            }),
        )
        .nested_eligible())
    }
}

impl ToolPack for ImageGenPack {
    fn id(&self) -> &'static str {
        "plakous.web.image_gen.v1"
    }

    fn registrations(&self) -> Result<Vec<ToolRegistration>, ToolRuntimeError> {
        Ok(vec![self.registration()?])
    }

    fn menu(&self) -> Result<Vec<MenuEntry>, ToolRuntimeError> {
        let name =
            ToolName::new(TOOL_NAME).map_err(registration_error("image_gen name is invalid"))?;
        PassthroughPack::appended_menu(&[name])
    }
}

fn schema(takes_size: bool) -> Value {
    let mut properties = json!({
        "prompt": {"type": "string", "minLength": 1, "maxLength": MAX_IMAGE_PROMPT_BYTES},
        "path": {"type": "string", "minLength": 1, "maxLength": MAX_PATH_BYTES},
        "edit_from": {
            "type": "array",
            "items": {"type": "string", "minLength": 1, "maxLength": MAX_PATH_BYTES},
            "maxItems": MAX_IMAGE_EDIT_INPUTS
        }
    });
    if takes_size {
        properties["size"] = json!({"type": "string", "minLength": 4, "maxLength": 11});
    }
    object_schema(properties, &["prompt", "path"])
}

/// The extension `path` should carry for `media_type`, when it names an
/// image extension of another type. A path without an image extension is
/// left as the model wrote it.
fn retyped_extension(path: &Path, media_type: &str) -> Option<&'static str> {
    let named = path.extension()?.to_str()?.to_ascii_lowercase();
    let (expected, accepted): (&'static str, &[&str]) = match media_type {
        "image/png" => ("png", &["png"]),
        "image/jpeg" => ("jpg", &["jpg", "jpeg"]),
        "image/webp" => ("webp", &["webp"]),
        "image/gif" => ("gif", &["gif"]),
        _ => return None,
    };
    let image = ["png", "jpg", "jpeg", "webp", "gif"].contains(&named.as_str());
    (image && !accepted.contains(&named.as_str())).then_some(expected)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Arguments {
    prompt: String,
    path: String,
    size: Option<String>,
    #[serde(default)]
    edit_from: Vec<String>,
}

/// One validated call.
#[derive(Debug)]
struct Call {
    prompt: String,
    /// The output path as the model wrote it, for the result.
    shown: String,
    path: PathBuf,
    size: Option<String>,
    edit_from: Vec<(String, PathBuf)>,
}

impl Call {
    fn parse(
        arguments: Value,
        context: &ToolContext,
        port: &dyn ImageGenPort,
    ) -> Result<Self, ToolRuntimeError> {
        let arguments: Arguments = serde_json::from_value(arguments)
            .map_err(|_| invalid("image_gen arguments are invalid"))?;
        let prompt = require_text(&arguments.prompt, MAX_IMAGE_PROMPT_BYTES, "prompt")?;
        let shown = require_text(&arguments.path, MAX_PATH_BYTES, "path")?;
        let path = context.workspace().relative_input(&shown)?;
        let size = arguments.size.map(|size| size.trim().to_owned());
        if let Some(size) = &size {
            if !valid_size(size) {
                return Err(invalid("size must be WIDTHxHEIGHT or auto"));
            }
            if !port.takes_size() {
                return Err(invalid("size is not available on this route; omit it"));
            }
        }
        if arguments.edit_from.len() > port.max_edit_images() {
            return Err(ToolRuntimeError::new(
                ToolRuntimeErrorKind::InvalidArguments,
                format!(
                    "edit_from names {} images; this route edits at most {}",
                    arguments.edit_from.len(),
                    port.max_edit_images()
                ),
            ));
        }
        let edit_from = arguments
            .edit_from
            .iter()
            .map(|input| {
                let shown = require_text(input, MAX_PATH_BYTES, "edit_from")?;
                let path = context.workspace().relative_input(&shown)?;
                Ok((shown, path))
            })
            .collect::<Result<Vec<_>, ToolRuntimeError>>()?;
        Ok(Self {
            prompt,
            shown,
            path,
            size,
            edit_from,
        })
    }

    /// The host-only label: the output path and the requested size.
    fn subject(&self) -> String {
        match &self.size {
            Some(size) => format!("{} ({size})", self.shown),
            None => self.shown.clone(),
        }
    }
}

fn valid_size(size: &str) -> bool {
    if size == "auto" {
        return true;
    }
    let Some((width, height)) = size.split_once('x') else {
        return false;
    };
    let dimension = |text: &str| {
        (2..=5).contains(&text.len())
            && !text.starts_with('0')
            && text.bytes().all(|byte| byte.is_ascii_digit())
    };
    dimension(width) && dimension(height)
}

struct ImageGenTool {
    port: Arc<dyn ImageGenPort>,
}

impl ToolExecutor for ImageGenTool {
    fn execute(self: Arc<Self>, invocation: ToolInvocation, context: ToolContext) -> ToolFuture {
        Box::pin(async move {
            context.check_cancelled()?;
            let call = Call::parse(
                invocation.arguments().value().as_ref().clone(),
                &context,
                self.port.as_ref(),
            )?;
            let subject = call.subject();
            let _ = context.progress().report(&subject, None, None);
            let outcome = generate(&self.port, &call, &context).await?;
            Ok(outcome.with_presentation_subject(subject))
        })
    }
}

async fn generate(
    port: &Arc<dyn ImageGenPort>,
    call: &Call,
    context: &ToolContext,
) -> Result<ToolOutcome, ToolRuntimeError> {
    // Refused before the paid request; the write below refuses a file that
    // appeared since.
    match read_one_slice(context, call.path.clone(), 1).await {
        Err(ExecutionBackendErrorKind::NotFound) => {}
        Ok(_) | Err(_) => {
            return ToolOutcome::failure_text(format!(
                "image_gen refuses to write {}: the path already exists or is not writable; \
                 choose a new path",
                call.shown
            ));
        }
    }
    let mut edit_from = Vec::with_capacity(call.edit_from.len());
    for (shown, path) in &call.edit_from {
        match read_input(context, path).await {
            Ok(source) => edit_from.push(source),
            Err(reason) => {
                return ToolOutcome::failure_text(format!(
                    "image_gen cannot edit {shown}: {reason}"
                ));
            }
        }
    }
    let request = ImageGenRequest {
        prompt: call.prompt.clone(),
        size: call.size.clone(),
        edit_from,
    };
    let bytes = match port.generate(request, operation_context(context)).await {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == RetrievalErrorKind::Cancelled => {
            return Err(ToolRuntimeError::new(
                ToolRuntimeErrorKind::Cancelled,
                error.message(),
            ));
        }
        Err(error) => return ToolOutcome::failure_text(format!("image_gen failed: {error}")),
    };
    let Ok(header) = plakous_tools::sniff_image(&bytes) else {
        return ToolOutcome::failure_text(
            "image_gen failed: the provider returned bytes that are not a supported image",
        );
    };
    // The route chose the image's type; a file named for another type is
    // written under the extension of the type it holds. When that name is
    // taken, the requested one is kept, and the result names the real type.
    let mut shown = call.shown.clone();
    let mut note = None;
    let retyped = retyped_extension(&call.path, header.media_type());
    let written = match retyped {
        Some(extension) => {
            let renamed = Path::new(&call.shown)
                .with_extension(extension)
                .display()
                .to_string();
            match write_new(context, &call.path.with_extension(extension), bytes.clone()).await {
                Ok(()) => {
                    note = Some(format!(
                        "The route returned {}, so the file is {renamed}, not {}.",
                        header.media_type(),
                        call.shown
                    ));
                    shown = renamed;
                    Ok(())
                }
                Err(error)
                    if error.kind() == ExecutionBackendErrorKind::Conflict
                        && error.proven_no_effect() =>
                {
                    context.check_cancelled()?;
                    note = Some(format!(
                        "The route returned {}; {} keeps the extension asked for because \
                     {renamed} cannot be written.",
                        header.media_type(),
                        call.shown
                    ));
                    write_new(context, &call.path, bytes.clone()).await
                }
                Err(error) => {
                    shown = renamed;
                    Err(error)
                }
            }
        }
        None => write_new(context, &call.path, bytes.clone()).await,
    };
    if let Err(error) = written {
        let message = error.message().as_str();
        if error.kind() == ExecutionBackendErrorKind::Cancelled {
            return Err(ToolRuntimeError::new(
                ToolRuntimeErrorKind::Cancelled,
                message,
            ));
        }
        if !error.proven_no_effect() {
            return ToolOutcome::outcome_unknown_text(format!(
                "image_gen generated an image but could not confirm writing {shown}: {message}"
            ));
        }
        return ToolOutcome::failure_text(format!(
            "image_gen generated an image but could not confirm writing {shown}: {message}"
        ));
    }
    let dimensions = header.dimensions().map_or_else(
        || String::from("unknown"),
        |(width, height)| format!("{width}x{height}"),
    );
    let mut text = format!(
        "image_gen wrote {shown}: media_type={} dimensions={dimensions} bytes={}",
        header.media_type(),
        bytes.len()
    );
    if let Some(note) = note {
        let _ = write!(text, "\n{note}");
    }
    let inline = bytes.len() as u64 <= MAX_STANDARD_IMAGE_BYTES;
    if !inline {
        let _ = write!(
            text,
            "\nThe image is larger than {MAX_STANDARD_IMAGE_BYTES} bytes and is not shown; \
             the file is in the workspace."
        );
    }
    let unreturnable = |error| {
        ToolRuntimeError::from_sensitive_source(
            ToolRuntimeErrorKind::Execution,
            "image_gen result could not be returned",
            &error,
        )
    };
    let mut parts = vec![ToolResultPart::Text(
        TextBlock::new(text, None).map_err(unreturnable)?,
    )];
    if inline {
        parts.push(ToolResultPart::Image(
            ImageBlock::new(
                header.media_type(),
                MediaSource::bytes(bytes).map_err(unreturnable)?,
            )
            .map_err(unreturnable)?,
        ));
    }
    ToolOutcome::success(parts)
}

/// The first slice of a workspace file of at most `max` bytes, and whether
/// more follows.
async fn read_one_slice(
    context: &ToolContext,
    path: PathBuf,
    max: u64,
) -> Result<(Vec<u8>, bool), ExecutionBackendErrorKind> {
    let request = WorkspaceReadSliceRequest::start(path, max).map_err(|error| error.kind())?;
    let slice = context
        .environment()
        .read_workspace(request, operation_context(context))
        .await
        .map_err(|error| error.kind())?;
    Ok((slice.bytes().as_ref().to_vec(), slice.next().is_some()))
}

async fn read_input(context: &ToolContext, path: &Path) -> Result<ImageGenSource, String> {
    let (bytes, more) = read_one_slice(context, path.to_path_buf(), MAX_IMAGE_EDIT_INPUT_BYTES)
        .await
        .map_err(|kind| match kind {
            // A parent that is not a directory names nothing, same as a path
            // that is not there.
            ExecutionBackendErrorKind::NotFound | ExecutionBackendErrorKind::NotADirectory => {
                "the file does not exist".to_owned()
            }
            _ => "the file cannot be read".to_owned(),
        })?;
    if more {
        return Err(format!(
            "the file exceeds {MAX_IMAGE_EDIT_INPUT_BYTES} bytes"
        ));
    }
    match plakous_tools::sniff_image(&bytes) {
        Ok(header) if header.media_type() != "image/gif" => Ok(ImageGenSource {
            media_type: header.media_type(),
            bytes,
        }),
        _ => Err("the file is not a PNG, JPEG or WebP image".to_owned()),
    }
}

async fn write_new(
    context: &ToolContext,
    path: &Path,
    bytes: Vec<u8>,
) -> Result<(), plakous_tools::ExecutionBackendError> {
    let mutation = WorkspaceMutation::new(
        path.to_path_buf(),
        WorkspaceExpectedFileState::Missing,
        WorkspaceReplacement::content(bytes),
    )?;
    let transaction = WorkspaceMutationTransaction::new([mutation])?;
    context
        .environment()
        .mutate_workspace(transaction, operation_context(context))
        .await
        .map(|_| ())
}

#[cfg(test)]
mod tests;
