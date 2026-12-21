#![allow(
    clippy::needless_pass_by_value,
    reason = "fixture builders take owned values for readability"
)]

use crate::packs::web::ImageGenFuture;
use plakous_tools::{OperationContext, RetrievalError};
use std::error::Error;
use std::str::FromStr as _;
use std::sync::Mutex;

use plakous_model::{
    AttemptId, CallId, Clock, Digest, DigestDomain, FixedClock, RunId, Timestamp, ToolCorrelation,
    TurnId,
};
use plakous_tools::internal::{
    authorization_binding, authorization_grant, bind_effect_dispatch, executor, tool_context,
};
use plakous_tools::{
    EffectAuthorizationGrantSource, ExecutionEnvironment, ExecutionEnvironmentConfig,
    ExecutionEnvironmentScope, FrozenToolRegistry, ProgressSink, ToolInvocationRequest,
    ToolOutcomeKind, ToolOwnerClass, ToolPolicyRevision, ToolRegistryBuilder, ToolRegistryLimits,
    register_packs,
};

use super::*;

type TestResult<T = ()> = Result<T, Box<dyn Error>>;

/// A 2x3 PNG header.
const PNG: &[u8] = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR\0\0\0\x02\0\0\0\x03\x08\x06\0\0\0";

/// Answers every call with one fixed reply and records every request.
struct FakePort {
    reply: Result<Vec<u8>, RetrievalError>,
    max_edit_images: usize,
    takes_size: bool,
    requests: Mutex<Vec<ImageGenRequest>>,
}

impl FakePort {
    fn answering(reply: Result<Vec<u8>, RetrievalError>) -> Arc<Self> {
        Arc::new(Self {
            reply,
            max_edit_images: 5,
            takes_size: true,
            requests: Mutex::new(Vec::new()),
        })
    }

    fn requests(&self) -> Vec<ImageGenRequest> {
        self.requests.lock().map_or_default(|r| r.clone())
    }
}

impl ImageGenPort for FakePort {
    fn max_edit_images(&self) -> usize {
        self.max_edit_images
    }

    fn takes_size(&self) -> bool {
        self.takes_size
    }

    fn generate(&self, request: ImageGenRequest, _control: OperationContext) -> ImageGenFuture {
        if let Ok(mut requests) = self.requests.lock() {
            requests.push(request);
        }
        let reply = self.reply.clone();
        Box::pin(async move { reply })
    }
}

struct Workspace {
    dir: tempfile::TempDir,
    environment: Arc<ExecutionEnvironment>,
    registry: FrozenToolRegistry,
}

fn workspace(port: Arc<FakePort>) -> TestResult<Workspace> {
    let dir = tempfile::tempdir()?;
    let environment = Arc::new(ExecutionEnvironment::host(
        ExecutionEnvironmentScope::Run(RunId::from_str("00000000-0000-0000-0000-000000000901")?),
        dir.path(),
        ".",
        ExecutionEnvironmentConfig::default(),
    )?);
    let mut builder = ToolRegistryBuilder::new(ToolRegistryLimits::default());
    register_packs(
        &[Arc::new(ImageGenPack::new(port)) as Arc<dyn ToolPack>],
        &mut builder,
    )?;
    Ok(Workspace {
        dir,
        environment,
        registry: builder.freeze(),
    })
}

async fn call(workspace: &Workspace, arguments: Value) -> TestResult<ToolOutcome> {
    let ids = (
        RunId::from_str("00000000-0000-0000-0000-000000000901")?,
        TurnId::from_str("00000000-0000-0000-0000-000000000902")?,
        AttemptId::from_str("00000000-0000-0000-0000-000000000903")?,
        CallId::from_str("00000000-0000-0000-0000-000000000904")?,
    );
    let invocation = workspace.registry.prepare(ToolInvocationRequest::new(
        ids.0,
        ids.1,
        ids.2,
        ids.3,
        ToolName::new(TOOL_NAME)?,
        ToolCorrelation::default(),
        arguments.to_string(),
    ))?;
    let intent = Digest::sha256(DigestDomain::Snapshot, 1, &[b"image-gen-test-intent"])?;
    let claim = Digest::sha256(DigestDomain::Snapshot, 1, &[b"image-gen-test-claim"])?;
    let invocation = bind_effect_dispatch(invocation, intent, claim);
    let binding = authorization_binding(
        &invocation,
        workspace.environment.descriptor().clone(),
        ToolPolicyRevision::new("image-gen-test", 1)?,
    )?;
    let grant = authorization_grant(binding, EffectAuthorizationGrantSource::Policy);
    let clock: Arc<dyn Clock> = Arc::new(FixedClock::new(Timestamp::new(80, 0)?));
    let (progress, _receiver) = ProgressSink::channel(8, ids.3, Arc::clone(&clock))?;
    let context = tool_context(
        ids.0,
        ids.1,
        ids.2,
        plakous_model::CancellationToken::new(),
        None,
        clock,
        Arc::clone(&workspace.environment),
        grant,
        progress,
    );
    let executor = executor(&workspace.registry, &invocation)?;
    Ok(executor.execute(invocation, context).await?)
}

fn text_of(outcome: &ToolOutcome) -> String {
    outcome.joined_text()
}

fn images_in(outcome: &ToolOutcome) -> usize {
    outcome
        .parts()
        .iter()
        .filter(|part| matches!(part, ToolResultPart::Image(_)))
        .count()
}

#[test]
fn image_gen_is_a_serial_mutating_local_tool() -> TestResult {
    let pack = ImageGenPack::new(FakePort::answering(Ok(PNG.to_vec())));
    let [registration] = pack
        .registrations()?
        .try_into()
        .map_err(|_| "one registration")?;
    assert_eq!(registration.name().as_str(), "image_gen");
    assert_eq!(registration.owner(), &ToolOwnerClass::PlakLocal);
    assert!(registration.is_nested_eligible());
    let definition = registration.definition();
    assert_eq!(definition.effect(), ToolEffect::Mutating);
    assert_eq!(definition.concurrency(), ToolConcurrency::Serial);
    assert_eq!(definition.description(), PLAKOUS_WEB_IMAGE_GEN_DESCRIPTION);
    Ok(())
}

#[tokio::test]
async fn a_generated_image_is_written_and_shown() -> TestResult {
    let port = FakePort::answering(Ok(PNG.to_vec()));
    let workspace = workspace(Arc::clone(&port))?;
    std::fs::write(workspace.dir.path().join("in.png"), PNG)?;
    let outcome = call(
        &workspace,
        json!({"prompt": " a red fox ", "path": "out/fox.png", "size": "1024x1024",
               "edit_from": ["in.png"]}),
    )
    .await?;
    assert_eq!(outcome.kind(), ToolOutcomeKind::Success);
    assert_eq!(
        text_of(&outcome),
        format!(
            "image_gen wrote out/fox.png: media_type=image/png dimensions=2x3 bytes={}",
            PNG.len()
        )
    );
    assert_eq!(images_in(&outcome), 1);
    assert_eq!(
        outcome.presentation_subject(),
        Some("out/fox.png (1024x1024)")
    );
    assert_eq!(
        std::fs::read(workspace.dir.path().join("out/fox.png"))?,
        PNG
    );
    assert_eq!(
        port.requests(),
        [ImageGenRequest {
            prompt: "a red fox".to_owned(),
            size: Some("1024x1024".to_owned()),
            edit_from: vec![ImageGenSource {
                media_type: "image/png",
                bytes: PNG.to_vec(),
            }],
        }]
    );
    Ok(())
}

#[tokio::test]
async fn a_large_image_is_written_but_not_shown() -> TestResult {
    let mut large = PNG.to_vec();
    large.resize(usize::try_from(MAX_STANDARD_IMAGE_BYTES)? + 1, 0);
    let port = FakePort::answering(Ok(large.clone()));
    let workspace = workspace(port)?;
    let outcome = call(&workspace, json!({"prompt": "fox", "path": "fox.png"})).await?;
    assert_eq!(outcome.kind(), ToolOutcomeKind::Success);
    assert_eq!(images_in(&outcome), 0);
    assert!(text_of(&outcome).ends_with("is not shown; the file is in the workspace."));
    assert_eq!(std::fs::read(workspace.dir.path().join("fox.png"))?, large);
    Ok(())
}

#[tokio::test]
async fn an_existing_path_is_refused_before_the_request() -> TestResult {
    let port = FakePort::answering(Ok(PNG.to_vec()));
    let workspace = workspace(Arc::clone(&port))?;
    std::fs::write(workspace.dir.path().join("fox.png"), b"keep")?;
    let outcome = call(&workspace, json!({"prompt": "fox", "path": "fox.png"})).await?;
    assert_eq!(outcome.kind(), ToolOutcomeKind::Failure);
    assert!(text_of(&outcome).starts_with("image_gen refuses to write fox.png"));
    assert_eq!(
        std::fs::read(workspace.dir.path().join("fox.png"))?,
        b"keep"
    );
    assert_eq!(port.requests(), []);
    Ok(())
}

#[tokio::test]
async fn an_output_beneath_a_non_directory_is_refused_before_the_request() -> TestResult {
    let port = FakePort::answering(Ok(PNG.to_vec()));
    let workspace = workspace(Arc::clone(&port))?;
    std::fs::write(workspace.dir.path().join("not-a-dir"), b"x")?;
    let outcome = call(
        &workspace,
        json!({"prompt": "fox", "path": "not-a-dir/out.png"}),
    )
    .await?;
    assert_eq!(outcome.kind(), ToolOutcomeKind::Failure);
    assert!(text_of(&outcome).starts_with("image_gen refuses to write not-a-dir/out.png"));
    assert_eq!(port.requests(), []);
    Ok(())
}

#[tokio::test]
async fn an_edit_input_beneath_a_non_directory_does_not_exist() -> TestResult {
    let port = FakePort::answering(Ok(PNG.to_vec()));
    let workspace = workspace(Arc::clone(&port))?;
    std::fs::write(workspace.dir.path().join("not-a-dir"), b"x")?;
    let outcome = call(
        &workspace,
        json!({"prompt": "fox", "path": "out.png", "edit_from": ["not-a-dir/in.png"]}),
    )
    .await?;
    assert_eq!(
        text_of(&outcome),
        "image_gen cannot edit not-a-dir/in.png: the file does not exist"
    );
    assert_eq!(port.requests(), []);
    assert!(!workspace.dir.path().join("out.png").exists());
    Ok(())
}

#[tokio::test]
async fn paths_outside_the_workspace_are_refused_before_the_request() -> TestResult {
    let port = FakePort::answering(Ok(PNG.to_vec()));
    let workspace = workspace(Arc::clone(&port))?;
    for arguments in [
        json!({"prompt": "fox", "path": "../fox.png"}),
        json!({"prompt": "fox", "path": "/etc/fox.png"}),
        json!({"prompt": "fox", "path": "fox.png", "edit_from": ["../in.png"]}),
    ] {
        assert!(
            call(&workspace, arguments.clone()).await.is_err(),
            "{arguments}"
        );
    }
    assert_eq!(port.requests(), []);
    Ok(())
}

#[tokio::test]
async fn arguments_the_route_cannot_serve_are_refused() -> TestResult {
    let port = Arc::new(FakePort {
        reply: Ok(PNG.to_vec()),
        max_edit_images: 1,
        takes_size: false,
        requests: Mutex::new(Vec::new()),
    });
    let workspace = workspace(Arc::clone(&port))?;
    // The schema offers no size here, so the call is refused before it runs.
    call(
        &workspace,
        json!({"prompt": "fox", "path": "a.png", "size": "1024x1024"}),
    )
    .await
    .err()
    .ok_or("a size was accepted on a route that takes none")?;
    let error = call(
        &workspace,
        json!({"prompt": "fox", "path": "a.png", "edit_from": ["x.png", "y.png"]}),
    )
    .await
    .err()
    .ok_or("accepted")?;
    assert!(
        error
            .to_string()
            .contains("edit_from names 2 images; this route edits at most 1"),
        "{error}"
    );
    let outcome = call(
        &workspace,
        json!({"prompt": "fox", "path": "a.png", "edit_from": ["missing.png"]}),
    )
    .await?;
    assert_eq!(
        text_of(&outcome),
        "image_gen cannot edit missing.png: the file does not exist"
    );
    assert_eq!(port.requests(), []);
    Ok(())
}

#[test]
fn sizes_are_width_by_height_or_auto() {
    for size in ["auto", "1024x1024", "1536x1024", "64x64"] {
        assert!(valid_size(size), "{size}");
    }
    for size in [
        "",
        "1024",
        "0x1",
        "01024x1024",
        "1024X1024",
        "x1024",
        "123456x1",
    ] {
        assert!(!valid_size(size), "{size}");
    }
}

#[tokio::test]
async fn provider_failures_and_non_images_write_nothing() -> TestResult {
    for (reply, message) in [
        (
            Err(RetrievalError::new(
                RetrievalErrorKind::Rejected,
                "the provider refused the side request (HTTP 400)",
            )),
            "image_gen failed: the provider refused the side request (HTTP 400)",
        ),
        (
            Ok(b"<html>".to_vec()),
            "image_gen failed: the provider returned bytes that are not a supported image",
        ),
    ] {
        let workspace = workspace(FakePort::answering(reply))?;
        let outcome = call(&workspace, json!({"prompt": "fox", "path": "fox.png"})).await?;
        assert_eq!(outcome.kind(), ToolOutcomeKind::Failure);
        assert_eq!(text_of(&outcome), message);
        assert!(!workspace.dir.path().join("fox.png").exists());
    }
    Ok(())
}

/// The schema's properties of the pack's one registration over `port`.
fn schema_properties(port: Arc<FakePort>) -> TestResult<(Vec<String>, String)> {
    let [registration] = ImageGenPack::new(port)
        .registrations()?
        .try_into()
        .map_err(|_| "one registration")?;
    let definition = registration.definition();
    let ToolInputContract::Structured(schema) = definition.input() else {
        return Err("image_gen takes structured input".into());
    };
    let properties = schema.document().value()["properties"]
        .as_object()
        .ok_or("properties")?
        .keys()
        .cloned()
        .collect();
    Ok((properties, definition.description().to_owned()))
}

/// A route that takes no size, such as xAI's, is never shown one.
#[test]
fn the_schema_offers_size_only_where_the_route_takes_one() -> TestResult {
    let sized = FakePort::answering(Ok(PNG.to_vec()));
    let (properties, description) = schema_properties(sized)?;
    assert!(
        properties.iter().any(|name| name == "size"),
        "{properties:?}"
    );
    assert_eq!(description, PLAKOUS_WEB_IMAGE_GEN_DESCRIPTION);
    let sizeless = Arc::new(FakePort {
        reply: Ok(PNG.to_vec()),
        max_edit_images: 1,
        takes_size: false,
        requests: Mutex::new(Vec::new()),
    });
    let (properties, description) = schema_properties(sizeless)?;
    assert_eq!(properties, ["edit_from", "path", "prompt"]);
    assert_eq!(description, PLAKOUS_WEB_IMAGE_GEN_SIZELESS_DESCRIPTION);
    assert!(!description.contains("size is"), "{description}");
    Ok(())
}

/// A JPEG header with a 4x5 SOF0 frame.
const JPEG: &[u8] =
    b"\xff\xd8\xff\xc0\x00\x11\x08\x00\x05\x00\x04\x03\x01\x22\x00\x02\x11\x01\x03\x11\x01";

/// The route chose JPEG for a path named `.png`: the file is written as
/// `.jpg`, and the result says so. A path whose `.jpg` is taken keeps the
/// name asked for, and the result still names the real type.
#[tokio::test]
async fn a_file_is_named_for_the_type_the_route_returned() -> TestResult {
    let workspace = workspace(FakePort::answering(Ok(JPEG.to_vec())))?;
    let outcome = call(
        &workspace,
        json!({"prompt": "circle", "path": "art/circle.png"}),
    )
    .await?;
    assert_eq!(outcome.kind(), ToolOutcomeKind::Success);
    assert_eq!(
        std::fs::read(workspace.dir.path().join("art/circle.jpg"))?,
        JPEG
    );
    assert!(!workspace.dir.path().join("art/circle.png").exists());
    assert_eq!(
        text_of(&outcome),
        format!(
            "image_gen wrote art/circle.jpg: media_type=image/jpeg dimensions=4x5 bytes={}\n\
             The route returned image/jpeg, so the file is art/circle.jpg, not art/circle.png.",
            JPEG.len()
        )
    );

    std::fs::create_dir(workspace.dir.path().join("directory.jpg"))?;
    let refused = call(
        &workspace,
        json!({"prompt":"circle", "path":"directory.png"}),
    )
    .await?;
    assert_eq!(refused.kind(), ToolOutcomeKind::Failure);
    assert!(!workspace.dir.path().join("directory.png").exists());
    std::fs::write(workspace.dir.path().join("taken.jpg"), b"other")?;
    let outcome = call(&workspace, json!({"prompt": "circle", "path": "taken.png"})).await?;
    assert_eq!(std::fs::read(workspace.dir.path().join("taken.png"))?, JPEG);
    assert!(text_of(&outcome).contains("media_type=image/jpeg"));
    assert!(text_of(&outcome).contains("taken.png keeps the extension asked for"));

    // A `.jpeg` name, or one without an image extension, is kept.
    for path in ["photo.jpeg", "raw.bin"] {
        let outcome = call(&workspace, json!({"prompt": "circle", "path": path})).await?;
        assert_eq!(std::fs::read(workspace.dir.path().join(path))?, JPEG);
        assert!(text_of(&outcome).starts_with(&format!("image_gen wrote {path}:")));
    }
    Ok(())
}
