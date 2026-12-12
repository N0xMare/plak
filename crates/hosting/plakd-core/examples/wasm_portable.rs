use plakd_core::hosted::{
    activity,
    child_prompts::ChildAssignmentStart,
    effort,
    line_settings::{HostedSettingsError, admit_hosted_settings, resolve_line, resolve_profile},
};
use plakd_wire_types::HostedSettings;
use plakous::agent::HarnessProfileSpec;
use plakous::prompts::identity::PromptWorkspace;
use plakous::tools::CompiledSurface;

const _: fn(&str) -> bool = activity::is_topology_tool;
const _: fn(&str) -> Option<&'static str> = effort::parse;

fn check_line(
    settings: &HostedSettings,
    surface: &CompiledSurface,
    workspace: PromptWorkspace<'_>,
) -> Result<Option<HarnessProfileSpec>, HostedSettingsError> {
    use plakd_core::hosted::line_settings::{CatalogFollow, Followed};
    use plakous::subscriptions::NativeToolMode;
    admit_hosted_settings(settings)?;
    let profile = resolve_profile(settings, None)?;
    profile
        .root
        .map(|(_, template)| {
            let account = template
                .account
                .parse()
                .map_err(|_| HostedSettingsError::InvalidInput("invalid account".into()))?;
            resolve_line(
                settings,
                template,
                account,
                "paired",
                profile.root_composition,
                false,
                CatalogFollow {
                    followed: Followed::Row(NativeToolMode::Direct),
                    cells_cannot_serve: false,
                },
            )?
            .prompt_profile(settings.subagents, surface, workspace)
        })
        .transpose()
}

fn main() {}

const _: fn(
    &HostedSettings,
    &CompiledSurface,
    PromptWorkspace<'_>,
) -> Result<Option<HarnessProfileSpec>, HostedSettingsError> = check_line;
const _: fn(&ChildAssignmentStart<'static>) -> String = ChildAssignmentStart::render;

#[cfg(target_arch = "wasm32")]
#[allow(
    dead_code,
    reason = "type-checked on wasm32 against any object SQL database"
)]
mod portable {
    use plakd_core::hosted::cloud::{Expectations, Object, Result, RevisionCodec, sql::Database};
    use plakd_core::hosted::{
        product::{CommandEffect, EffectOutcome, SessionRow},
        sessions::projector::{ProductIntents, ReadCache, SessionViews, ViewWrites, project},
    };
    use plakd_core::orchestration::{
        cell_budget::CellAgentBudget, epoch::OrchestrationSnapshot, store::DoTreeStore,
        tree::ProductAgentTree,
    };

    fn tree_store<D: Database + Send + Sync>(database: D) {
        if let Ok((store, _)) = DoTreeStore::open_object(
            "tree".to_owned(),
            database,
            "tree:tree".to_owned(),
            RevisionCodec::initial(1),
            0,
        ) {
            let _ = store.product_session("root");
            let _ = store.product_views("root");
            let _ = store.product_intents("root");
        }
        let views = SessionViews::empty();
        let _ = ViewWrites::between(&views, &views);
        let _ = project(
            views,
            &ProductIntents::default(),
            &[],
            &ReadCache::default(),
        );
        let _ = size_of::<(CommandEffect, EffectOutcome, SessionRow)>();
        let _ = ProductAgentTree::append_epoch;
        let _ = ProductAgentTree::pending_mail;
        let _ = ProductAgentTree::place_genesis_root;
        let _ = CellAgentBudget::for_snapshot(&OrchestrationSnapshot::unpinned("tuple"));
    }

    fn object_protocol<D: Database>(database: &D) -> Result<()> {
        database.transaction(|tx| {
            let object = Object::admit(
                tx,
                "line".to_owned(),
                RevisionCodec::initial(1),
                0,
                |_, _| Ok(()),
            )?;
            let protocol = object.bind(tx)?;
            protocol.enqueue(
                "tree",
                "committed-effect",
                Expectations::default(),
                0,
                |_| Ok(serde_json::Value::Null),
            )?;
            let _ = protocol.next_alarm()?;
            Ok(())
        })
    }
}
