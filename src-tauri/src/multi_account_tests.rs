use super::*;
use crate::official_accounts::{Store, tests::auth};
use serde_json::{Value, json};
use tempfile::tempdir;

fn write_live(home: &Path, token: &[u8]) {
    fs::write(home.join("auth.json"), token).unwrap();
    fs::write(
        home.join("config.toml"),
        "model='unchanged'\nmodel_reasoning_effort='high'\n[features]\nfixture=true\n",
    )
    .unwrap();
}
fn validate_same(auth: &[u8]) -> Result<Option<Vec<u8>>, Box<dyn Error>> {
    Ok(Some(auth.to_vec()))
}

#[test]
fn adding_accounts_preserves_live_files_and_deduplicates_existing_account() {
    let home = tempdir().unwrap();
    let home = home.path();
    let a = auth("space-a", "user-a", "a@example.invalid", "a-old");
    write_live(home, &a);
    let original_config = fs::read(home.join("config.toml")).unwrap();
    let progress = ProgressReporter::default();
    add_official_account_with(home, &progress, || {
        Ok(auth("space-b", "user-b", "b@example.invalid", "b-one"))
    })
    .unwrap();
    add_official_account_with(home, &progress, || {
        Ok(auth("space-c", "user-c", "c@example.invalid", "c-one"))
    })
    .unwrap();
    add_official_account_with(home, &progress, || {
        Ok(auth("space-a", "user-a", "a@example.invalid", "a-new"))
    })
    .unwrap();
    sync_official_accounts(home).unwrap();
    let rows = Store::new(home).list().unwrap();
    assert_eq!(rows.len(), 3);
    assert_eq!(
        rows.iter()
            .find(|a| a.identity.account == "space-a")
            .unwrap()
            .auth["tokens"]["refresh_token"],
        "a-new"
    );
    assert_eq!(fs::read(home.join("auth.json")).unwrap(), a);
    assert_eq!(fs::read(home.join("config.toml")).unwrap(), original_config);
    assert!(!home.join("cswitch-backups").exists());
    assert!(!home.join("cswitch-profiles/settings.json").exists());
    let state = list_provider_state_read_only(home).unwrap();
    assert_eq!(
        state.official_accounts.iter().filter(|a| a.active).count(),
        1
    );
    let public = serde_json::to_string(&state).unwrap();
    assert!(!public.contains("refresh_token"));
    assert!(!public.contains("a-new"));
}

#[test]
fn failed_or_cancelled_add_does_not_change_active_credentials() {
    let home = tempdir().unwrap();
    let token = auth("s", "u", "a@example.invalid", "old");
    write_live(home.path(), &token);
    assert!(
        add_official_account_with(home.path(), &ProgressReporter::default(), || Err(
            "官方登录已取消".into()
        ))
        .is_err()
    );
    assert_eq!(fs::read(home.path().join("auth.json")).unwrap(), token);
    assert_eq!(Store::new(home.path()).list().unwrap().len(), 1);
}

#[test]
fn selected_account_restores_official_settings_but_keeps_the_last_live_effort() {
    let dir = tempdir().unwrap();
    let home = dir.path();
    let path = home.join("config.toml");
    let profiles = ProfileStore::new(home);
    profiles
        .save_official_config(
            b"model='official'\nmodel_reasoning_effort='medium'\n[desktop]\nkeep=42\n",
        )
        .unwrap();
    let account = Store::new(home)
        .save(&auth("b", "b", "b@example.invalid", "b-token"))
        .unwrap();
    let custom = "model_provider='custom'\nmodel='other'\nmodel_reasoning_effort='high'\n";
    fs::write(&path, custom).unwrap();
    switch_official_account_with(
        home,
        &account.id,
        &ProgressReporter::default(),
        || {
            // Codex can persist the user's most recent picker choice while closing.
            fs::write(&path, format!(
                "{}[desktop]\nenabled-reasoning-efforts=['high','ultra']\nshow-ultra-in-model-picker-slider=true\n",
                custom.replace("'high'", "'ultra'")
            ))?;
            Ok(true)
        },
        validate_same,
    )
    .unwrap();
    let restored = fs::read_to_string(&path).unwrap();
    let doc = parse_config(&restored).unwrap();
    assert_eq!(doc["model_reasoning_effort"].as_str(), Some("ultra"));
    assert_eq!(doc["model"].as_str(), Some("official"));
    assert_eq!(doc["desktop"]["keep"].as_integer(), Some(42));
    assert_eq!(
        doc["desktop"]["show-ultra-in-model-picker-slider"].as_bool(),
        Some(true)
    );
    assert_eq!(
        doc["desktop"]["enabled-reasoning-efforts"][1].as_str(),
        Some("ultra")
    );
    assert_eq!(
        profiles.load_official_config().unwrap().unwrap(),
        restored.as_bytes()
    );
}

#[test]
fn selected_account_retains_live_feature_edits_and_an_external_catalog() {
    let dir = tempdir().unwrap();
    let home = dir.path();
    let profiles = ProfileStore::new(home);
    profiles.save_official_config(
        b"model='official'\nmodel_catalog_json='old.json'\n[agents.old]\ndescription='removed'\n[features]\nmulti_agent=false\n",
    ).unwrap();
    let account = Store::new(home)
        .save(&auth("b", "b", "b@example.invalid", "b-token"))
        .unwrap();
    let path = home.join("config.toml");
    let live = "model_provider='custom'\nmodel='other'\nmodel_catalog_json='external.json'\n[model_providers.custom]\nname='third'\n[model_providers.other]\nname='user'\n[agents.reviewer]\ndescription='live'\n";
    fs::write(&path, live).unwrap();
    switch_official_account_with(
        home,
        &account.id,
        &ProgressReporter::default(),
        || Ok(true),
        validate_same,
    )
    .unwrap();
    let restored = fs::read_to_string(&path).unwrap();
    let doc = parse_config(&restored).unwrap();
    assert_eq!(doc["model"].as_str(), Some("official"));
    assert_eq!(doc["model_catalog_json"].as_str(), Some("external.json"));
    assert!(doc["agents"].get("old").is_none());
    assert!(doc.get("features").is_none());
    assert_eq!(
        doc["agents"]["reviewer"]["description"].as_str(),
        Some("live")
    );
    assert_eq!(
        doc["model_providers"]["other"]["name"].as_str(),
        Some("user")
    );
    assert!(doc["model_providers"].get("custom").is_none());
    assert_eq!(
        profiles.load_official_config().unwrap().unwrap(),
        restored.as_bytes()
    );
}

#[test]
fn switching_preserves_last_rotation_and_switches_only_selected_identity() {
    let home = tempdir().unwrap();
    let home = home.path();
    let a = auth("space-a", "user-a", "a@example.invalid", "a-old");
    write_live(home, &a);
    let store = Store::new(home);
    let old = store.save(&a).unwrap();
    let b = store
        .save(&auth("space-b", "user-b", "b@example.invalid", "b-old"))
        .unwrap();
    let config = fs::read(home.join("config.toml")).unwrap();
    switch_official_account_with(
        home,
        &b.id,
        &ProgressReporter::default(),
        || {
            fs::write(
                home.join("auth.json"),
                auth("space-a", "user-a", "a@example.invalid", "a-final"),
            )?;
            Ok(true)
        },
        |candidate| {
            assert_eq!(
                crate::official_accounts::identity(candidate).unwrap(),
                b.identity
            );
            Ok(Some(auth(
                "space-b",
                "user-b",
                "b@example.invalid",
                "b-refreshed",
            )))
        },
    )
    .unwrap();
    assert_eq!(
        store.load(&old.id).unwrap().auth["tokens"]["refresh_token"],
        "a-final"
    );
    assert_eq!(
        serde_json::from_slice::<Value>(&fs::read(home.join("auth.json")).unwrap()).unwrap()["tokens"]
            ["refresh_token"],
        "b-refreshed"
    );
    assert_eq!(fs::read(home.join("config.toml")).unwrap(), config);
    switch_official_account_with(
        home,
        &old.id,
        &ProgressReporter::default(),
        || Ok(true),
        validate_same,
    )
    .unwrap();
    assert_eq!(
        serde_json::from_slice::<Value>(&fs::read(home.join("auth.json")).unwrap()).unwrap()["tokens"]
            ["refresh_token"],
        "a-final"
    );
}

#[test]
fn invalid_selected_account_does_not_fall_back_to_another_account() {
    let home = tempdir().unwrap();
    let home = home.path();
    let a = auth("a", "a", "a@example.invalid", "a-token");
    write_live(home, &a);
    let b = Store::new(home)
        .save(&auth("b", "b", "b@example.invalid", "b-token"))
        .unwrap();
    let err = switch_official_account_with(
        home,
        &b.id,
        &ProgressReporter::default(),
        || Ok(true),
        |_| Ok(None),
    )
    .unwrap_err();
    assert!(err.to_string().contains("失效"));
    assert_eq!(fs::read(home.join("auth.json")).unwrap(), a);
    assert!(!home.join("cswitch-backups").exists());
}

#[test]
fn close_failure_does_not_validate_or_overwrite_auth() {
    let home = tempdir().unwrap();
    let a = auth("a", "a", "a@example.invalid", "old");
    write_live(home.path(), &a);
    let b = Store::new(home.path())
        .save(&auth("b", "b", "b@example.invalid", "new"))
        .unwrap();
    assert!(
        switch_official_account_with(
            home.path(),
            &b.id,
            &ProgressReporter::default(),
            || Err("close denied".into()),
            |_| panic!("must not refresh before closing")
        )
        .is_err()
    );
    assert_eq!(fs::read(home.path().join("auth.json")).unwrap(), a);
}

#[test]
fn transaction_failure_keeps_rotated_target_token_and_original_live_account() {
    let home = tempdir().unwrap();
    let home = home.path();
    let a = auth("a", "a", "a@example.invalid", "a-old");
    write_live(home, &a);
    let b = Store::new(home)
        .save(&auth("b", "b", "b@example.invalid", "b-old"))
        .unwrap();
    fs::write(home.join("state_5.sqlite"), b"broken database").unwrap();
    assert!(
        switch_official_account_with(
            home,
            &b.id,
            &ProgressReporter::default(),
            || Ok(true),
            |_| Ok(Some(auth("b", "b", "b@example.invalid", "b-rotated")))
        )
        .is_err()
    );
    assert_eq!(
        Store::new(home).load(&b.id).unwrap().auth["tokens"]["refresh_token"],
        "b-rotated"
    );
    assert_eq!(fs::read(home.join("auth.json")).unwrap(), a);
}

#[test]
fn legacy_snapshot_and_live_auth_are_imported_as_separate_accounts() {
    let home = tempdir().unwrap();
    let home = home.path();
    let a = auth("a", "a", "a@example.invalid", "a-old");
    // Construct the pre-multi-account layout, not the new save hook.
    fs::create_dir_all(home.join("cswitch-profiles/official")).unwrap();
    fs::write(home.join("cswitch-profiles/official/auth.json"), &a).unwrap();
    fs::write(
        home.join("cswitch-profiles/official/config.toml"),
        b"model='old'\n",
    )
    .unwrap();
    write_live(home, &auth("b", "b", "b@example.invalid", "b-live"));
    sync_official_accounts(home).unwrap();
    sync_official_accounts(home).unwrap();
    assert_eq!(Store::new(home).list().unwrap().len(), 2);
}

#[test]
#[ignore = "uses CSWITCH_TEST_BINARY; multiple accounts on a fixed local route"]
fn resident_account_switch_keeps_port_config_history_and_forwards_selected_credentials() {
    use tiny_http::{Response, Server};
    let server = Server::http("127.0.0.1:0").unwrap();
    let base = format!("http://{}/v1", server.server_addr());
    let dir = tempdir().unwrap();
    let home = dir.path();
    let a = auth("a", "a", "a@example.invalid", "a-old");
    write_live(home, &a);
    fs::write(
        home.join("config.toml"),
        format!("model='fixture'\nmodel_reasoning_effort='ultra'\nopenai_base_url='{base}'\n"),
    )
    .unwrap();
    let store = Store::new(home);
    let arow = store.save(&a).unwrap();
    let b = store
        .save(&auth("b", "b", "b@example.invalid", "b-old"))
        .unwrap();
    activate_official_route_with_close(home, "openai", &ProgressReporter::default(), || Ok(true))
        .unwrap();
    let profiles = ProfileStore::new(home);
    let route = profiles.load_settings().unwrap().official_route.unwrap();
    let config = fs::read(home.join("config.toml")).unwrap();
    // Account changes must not open or migrate history at all.
    fs::write(home.join("state_5.sqlite"), b"history stays untouched").unwrap();
    switch_official_account_with(
        home,
        &b.id,
        &ProgressReporter::default(),
        || Ok(true),
        validate_same,
    )
    .unwrap();
    assert_eq!(fs::read(home.join("config.toml")).unwrap(), config);
    assert_eq!(
        fs::read(home.join("state_5.sqlite")).unwrap(),
        b"history stays untouched"
    );
    assert_eq!(
        profiles
            .load_settings()
            .unwrap()
            .official_route
            .unwrap()
            .local_base_url,
        route.local_base_url
    );
    let live: Value = serde_json::from_slice(&fs::read(home.join("auth.json")).unwrap()).unwrap();
    let token = live["tokens"]["access_token"].as_str().unwrap().to_owned();
    let expected = token.clone();
    let upstream = std::thread::spawn(move || {
        let req = server
            .recv_timeout(std::time::Duration::from_secs(15))
            .unwrap()
            .unwrap();
        assert_eq!(
            req.headers()
                .iter()
                .find(|h| h.field.equiv("authorization"))
                .unwrap()
                .value
                .as_str(),
            format!("Bearer {expected}")
        );
        assert_eq!(
            req.headers()
                .iter()
                .find(|h| h.field.equiv("chatgpt-account-id"))
                .unwrap()
                .value
                .as_str(),
            "b"
        );
        req.respond(Response::from_string("{}")).unwrap();
    });
    let result = reqwest::blocking::Client::builder()
        .no_proxy()
        .build()
        .unwrap()
        .post(format!("{}/responses", route.local_base_url))
        .bearer_auth(token)
        .header("chatgpt-account-id", "b")
        .json(&json!({"model":"fixture","input":"hello"}))
        .send()
        .unwrap();
    assert!(result.status().is_success());
    upstream.join().unwrap();
    let before = fs::read_dir(home.join("cswitch-backups")).unwrap().count();
    switch_official_account_with(
        home,
        &b.id,
        &ProgressReporter::default(),
        || panic!("same account must not close"),
        |_| panic!("same account stays live"),
    )
    .unwrap();
    assert_eq!(
        fs::read_dir(home.join("cswitch-backups")).unwrap().count(),
        before
    );
    // Switching to a different official account from a third-party outlet must
    // release its model catalog in the same transaction as the route change.
    for (target, previous) in [
        (&arow.id, None),
        (&b.id, Some("user.json")),
        (&arow.id, None),
    ] {
        let mut settings = profiles.load_settings().unwrap();
        settings.official_route.as_mut().unwrap().provider_id = "fixture".into();
        profiles.save_settings(&settings).unwrap();
        let mut text = std::str::from_utf8(&config).unwrap().to_owned();
        if let Some(previous) = previous {
            text.push_str(&format!("model_catalog_json='{previous}'\n"));
        }
        let routed = config::with_model_catalog(&text, Some(Path::new("managed.json"))).unwrap();
        fs::write(home.join("config.toml"), routed).unwrap();
        switch_official_account_with(
            home,
            target,
            &ProgressReporter::default(),
            || Ok(true),
            validate_same,
        )
        .unwrap();
        let current_route = profiles.load_settings().unwrap().official_route.unwrap();
        assert_eq!(current_route.provider_id, "openai");
        assert_eq!(current_route.local_base_url, route.local_base_url);
        let active = fs::read_to_string(home.join("config.toml")).unwrap();
        verify_route_config(&active, &current_route).unwrap();
        let snapshot =
            String::from_utf8(profiles.load_official_config().unwrap().unwrap()).unwrap();
        assert_eq!(
            config::provider_base_url(&snapshot, "openai")
                .unwrap()
                .as_deref(),
            Some(base.as_str())
        );
        for text in [active, snapshot] {
            let doc = parse_config(&text).unwrap();
            assert!(config::catalog_state(&doc).unwrap().is_none());
            assert_eq!(
                doc.get("model_catalog_json").and_then(|item| item.as_str()),
                previous
            );
            assert_eq!(doc["model_reasoning_effort"].as_str(), Some("ultra"));
        }
    }
    assert_eq!(
        fs::read(home.join("state_5.sqlite")).unwrap(),
        b"history stays untouched"
    );
    assert_eq!(
        crate::official_accounts::identity(&fs::read(home.join("auth.json")).unwrap())
            .unwrap()
            .account,
        "a"
    );
    gateway::stop(home).unwrap();
}

#[test]
fn saving_legacy_snapshot_never_overwrites_reauthenticated_live_identity() {
    let home = tempdir().unwrap();
    let old = auth("a", "a", "a@example.invalid", "old");
    write_live(home.path(), &old);
    let store = Store::new(home.path());
    store.sync_live(&old).unwrap();
    let fresh = store
        .save(&auth("a", "a", "a@example.invalid", "fresh"))
        .unwrap();
    ProfileStore::new(home.path())
        .save_official(b"model='fixture'", &old)
        .unwrap();
    assert_eq!(
        store.load(&fresh.id).unwrap().auth["tokens"]["refresh_token"],
        "fresh"
    );
}

#[test]
fn deleting_an_account_removes_only_its_snapshot_and_keeps_the_live_one() {
    let home = tempdir().unwrap();
    let home = home.path();
    let a = auth("space-a", "user-a", "a@example.invalid", "a-token");
    write_live(home, &a);
    let store = Store::new(home);
    let kept = store.save(&a).unwrap();
    let removed = store
        .save(&auth("space-b", "user-b", "b@example.invalid", "b-token"))
        .unwrap();
    let report = delete_official_account(home, &removed.id).unwrap();
    assert!(report.warnings.is_empty());
    let rows = store.list().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].id, kept.id);
    assert_eq!(fs::read(home.join("auth.json")).unwrap(), a);
    assert_eq!(
        list_provider_state_read_only(home)
            .unwrap()
            .official_accounts
            .len(),
        1
    );
    assert!(delete_official_account(home, &removed.id).is_err());
}

#[test]
fn the_account_backing_the_live_login_cannot_be_deleted() {
    let home = tempdir().unwrap();
    let home = home.path();
    let a = auth("space-a", "user-a", "a@example.invalid", "a-token");
    write_live(home, &a);
    let store = Store::new(home);
    let live = store.save(&a).unwrap();
    store
        .save(&auth("space-b", "user-b", "b@example.invalid", "b-token"))
        .unwrap();
    let error = delete_official_account(home, &live.id).unwrap_err();
    assert!(error.to_string().contains("当前正在使用"));
    assert_eq!(store.list().unwrap().len(), 2);
    assert_eq!(fs::read(home.join("auth.json")).unwrap(), a);
}

#[test]
fn an_account_becomes_deletable_once_another_line_is_active() {
    let home = tempdir().unwrap();
    let home = home.path();
    let a = auth("space-a", "user-a", "a@example.invalid", "a-token");
    write_live(home, &a);
    let store = Store::new(home);
    let previous = store.save(&a).unwrap();
    // Switching to an API provider replaces the live credential with an API key.
    fs::write(
        home.join("auth.json"),
        br#"{"OPENAI_API_KEY":"fixture-key"}"#,
    )
    .unwrap();
    let state = list_provider_state_read_only(home).unwrap();
    assert!(!state.official_accounts.iter().any(|account| account.active));
    delete_official_account(home, &previous.id).unwrap();
    assert!(store.list().unwrap().is_empty());
    assert_eq!(
        fs::read(home.join("auth.json")).unwrap(),
        br#"{"OPENAI_API_KEY":"fixture-key"}"#
    );
}

#[test]
fn interrupted_deletion_tombstones_are_cleaned_up_and_never_listed() {
    let home = tempdir().unwrap();
    let home = home.path();
    let store = Store::new(home);
    let row = store
        .save(&auth("space-a", "user-a", "a@example.invalid", "a-token"))
        .unwrap();
    store.delete(&row.id).unwrap();
    let tombstone = home
        .join("cswitch-profiles/official-accounts")
        .join(format!(".deleting-{}.json", row.id));
    fs::write(&tombstone, b"partial").unwrap();
    assert!(store.list().unwrap().is_empty());
    assert!(!tombstone.exists());
}
