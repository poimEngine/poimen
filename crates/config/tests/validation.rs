use poimen_config::{
    Config, Source, ValidationLimits, ValidationMode, explain_key, resolve, resolve_with_lua,
};

const EXPLICIT: &str = include_str!("../../../tests/fixtures/config/validation-explicit.toml");
const ADAPTIVE: &str = include_str!("../../../tests/fixtures/config/validation-adaptive.toml");
const CONFLICT: &str = include_str!("../../../tests/fixtures/config/bad-validation-conflict.toml");

#[test]
fn validation_modes_are_separate_from_session_cap() {
    let absent = Config::parse("schema_version=1\n[session]\nmax_concurrent=5", "old").unwrap();
    assert_eq!(absent.validation, ValidationMode::Strict);
    assert_eq!(absent.session.max_concurrent, 5);
    let explicit = resolve(Some((EXPLICIT, "user.toml")), None).unwrap();
    assert_eq!(
        explicit.config.validation,
        ValidationMode::Explicit(ValidationLimits::new(3, 2).unwrap())
    );
    assert_eq!(explicit.config.session.max_concurrent, 7);
    for (key, value) in [
        ("mode", "explicit"),
        ("workers", "3"),
        ("max_concurrent", "2"),
    ] {
        assert_eq!(
            explain_key(&explicit, &format!("validation.{key}")).unwrap(),
            (value.to_string(), &Source::User("user.toml".into()))
        );
    }
    assert_eq!(
        Config::parse(ADAPTIVE, "user").unwrap().validation,
        ValidationMode::Adaptive
    );
    let lua = resolve_with_lua(
        None,
        Some(("poimen.setup({validation = {mode='adaptive'}})", "init.lua")),
        None,
    )
    .unwrap();
    assert_eq!(lua.config.validation, ValidationMode::Adaptive);
    assert!(resolve(None, Some((EXPLICIT, "project"))).is_err());
}

#[test]
fn invalid_limits_and_mixed_modes_fail_even_across_lua_layers() {
    assert!(Config::parse(CONFLICT, "bad").is_err());
    for bad in [
        "mode='unknown'",
        "mode='explicit'\nworkers=1",
        "mode='strict'\nworkers=1",
        "mode='explicit'\nworkers=0\nmax_concurrent=2",
        "mode='explicit'\nworkers=3\nmax_concurrent=-1",
        "mode='explicit'\nworkers=3\nmax_concurrent=65536",
    ] {
        assert!(Config::parse(&format!("schema_version=1\n[validation]\n{bad}"), "bad").is_err());
    }
    let adaptive = "poimen.setup({validation = {mode='adaptive'}})";
    let explicit = "poimen.setup({validation = {mode='explicit', workers=1, max_concurrent=4}})";
    for (toml, lua) in [(EXPLICIT, adaptive), (ADAPTIVE, explicit)] {
        assert!(
            resolve_with_lua(Some((toml, "config.toml")), Some((lua, "init.lua")), None).is_err()
        );
    }
    assert!(
        resolve_with_lua(
            None,
            Some((&format!("{adaptive}\n{explicit}"), "init.lua")),
            None
        )
        .is_err()
    );
}

#[test]
fn the_quota_of_conversations_is_the_users_and_has_limits() {
    let read = |text: &str| Config::parse(&format!("schema_version=1\n{text}"), "user");
    assert_eq!(read("").unwrap().threads.quota_mib, 256);
    let config = read("[threads]\nquota_mib=1024").unwrap();
    assert_eq!(config.threads.quota_mib, 1024);
    for wrong in ["quota_mib=0", "quota_mib=1048577", "quota=1"] {
        assert!(read(&format!("[threads]\n{wrong}")).is_err(), "{wrong}");
    }
}

#[test]
fn a_vendor_that_speaks_acp_names_its_permission_mode() {
    let read = |text: &str| Config::parse(&format!("schema_version=1\n{text}"), "user");
    let config = read("[vendors.talker]\ncommand='agent'\nacp_mode='ask'").unwrap();
    assert_eq!(config.vendors["talker"].acp_mode.as_deref(), Some("ask"));
    assert_eq!(config.vendors["claude"].acp_mode, None);
    for wrong in ["''", "'a\\nb'", "true"] {
        let wrong = wrong.replace('\'', "\"");
        assert!(
            read(&format!("[vendors.talker]\nacp_mode={wrong}")).is_err(),
            "{wrong}"
        );
    }
}

#[test]
fn a_conversation_gets_the_lowest_level_and_never_one_that_the_agent_lacks() {
    use poimen_config::PermissionCeiling::{Ask, Deny, Edit, Full};
    let read = |text: &str| Config::parse(&format!("schema_version=1\n{text}"), "user");
    let config = read(
        "[threads]\npermission_ceiling='edit'\n[roles.reader]\npermission_ceiling='full'\nread_only_default=true\n\
         [vendors.all]\nacp_mode='b'\nacp_modes={deny='a',ask='b',edit='c',full='d'}\n\
         [vendors.some]\nacp_mode='b'\nacp_modes={ask='b',full='d'}\n\
         [vendors.plain]\nacp_mode='b'",
    )
    .unwrap();
    assert_eq!(config.threads.permission_ceiling, Edit);
    assert_eq!(read("").unwrap().threads.permission_ceiling, Full);
    assert_eq!(config.roles["reader"].ceiling(), Deny);
    assert_eq!(config.roles["coder"].ceiling(), Edit);
    let [all, some, plain] = ["all", "some", "plain"].map(|v| &config.vendors[v]);
    let names = [(Deny, "a"), (Ask, "b"), (Edit, "c"), (Full, "d")];
    for (ceiling, _) in names {
        for (chosen, _) in names {
            let (level, name) = names[(chosen as usize).min(ceiling as usize)];
            assert_eq!(all.mode(Some(chosen), ceiling), Ok((Some(level), name)));
            let some = some.mode(Some(chosen), ceiling);
            match level {
                Ask | Full => assert_eq!(some, Ok((Some(level), name))),
                _ => assert_eq!(some, Err("mode_unavailable")),
            }
        }
    }
    // Without a choice it is `acp_mode`, lowered like any other.
    assert_eq!(all.mode(None, Full), Ok((Some(Ask), "b")));
    assert_eq!(all.mode(None, Deny), Ok((Some(Deny), "a")));
    assert_eq!(plain.mode(None, Full), Ok((None, "b")));
    assert_eq!(plain.mode(None, Edit), Err("mode_unclassified"));
    assert_eq!(plain.mode(Some(Ask), Full), Err("mode_unavailable"));
    assert_eq!(
        config.vendors["claude"].mode(None, Full),
        Err("not_structured")
    );
    for wrong in [
        "[threads]\npermission_ceiling='all'",
        "[vendors.x]\nacp_modes={all='a'}",
        "[vendors.x]\nacp_modes={ask=''}",
        "[vendors.x]\nacp_modes={ask='a',edit='a'}",
    ] {
        assert!(read(wrong).is_err(), "{wrong}");
    }
    let project = "schema_version=1\n[threads]\npermission_ceiling='deny'";
    assert!(poimen_config::resolve(None, Some((project, "project"))).is_err());
}
