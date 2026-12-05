use super::*;

#[test]
fn export_resolves_templates_and_profiles_without_transferring_native_authority() {
    let home = tempfile::tempdir().expect("test home");
    let paths = PlakPaths::explicit(home.path().to_owned());
    std::fs::create_dir(paths.user_agents_dir()).expect("agents dir");
    std::fs::create_dir(home.path().join("profiles")).expect("profiles dir");
    std::fs::write(
        paths.config_file(),
        concat!(
            "[root]\nagent = 'lead'\ncomposition = 'direct'\n",
            "[gateway]\nkey_file = '/private/marker-key'\n",
            "[tools.web_search]\nmax_uses = 3\nallowed_domains = ['example.test']\n",
        ),
    )
    .expect("config");
    std::fs::write(
        paths.user_agents_dir().join("lead.toml"),
        concat!(
            "account = 'chatgpt'\nmodel = 'gpt-5.6-luna'\neffort = 'low'\n",
            "on_mint = 'private-marker-command'\n[env]\nMARKER = 'private-marker-value'\n",
        ),
    )
    .expect("template");
    std::fs::write(
        paths.user_agents_dir().join("worker.toml"),
        "account = 'codex'\nmodel = 'gpt-5.6-luna'\ndescription = 'Implements changes'\n",
    )
    .expect("worker template");
    std::fs::write(
        home.path().join("profiles/review.toml"),
        "root = 'lead'\nworking_set = ['worker']\n",
    )
    .expect("profile");

    let settings = export_hosted_settings(&paths).expect("native export");
    assert_eq!(settings.default_profile.root.as_deref(), Some("lead"));
    assert_eq!(
        settings.default_profile.root_composition,
        Some(plakous_host_protocol::CompositionSelection::Direct)
    );
    assert_eq!(settings.profiles["review"].root.as_deref(), Some("lead"));
    assert_eq!(settings.profiles["review"].working_set, ["worker"]);
    assert_eq!(settings.profiles["review"].root_composition, None);
    assert!(settings.profiles.contains_key("multi-default"));
    assert_eq!(settings.tools.web_search_max_uses, 3);
    assert_eq!(settings.tools.web_search_allowed_domains, ["example.test"]);
    let lead = &settings.templates["lead"];
    assert_eq!(lead.account, "codex");
    assert_eq!(lead.model, "gpt-5.6-luna");
    assert!(lead.requires_native_mint);
    let encoded = serde_json::to_string(&settings).expect("settings JSON");
    assert!(!encoded.contains("marker"));
}
