use poimen_config::{Config, resolve, resolve_with_lua};

const ID: &str = "3e09b428403e09b428403e09b428403e09b428403e09b428403e09b428403e09";

#[test]
fn the_network_is_off_by_default() {
    let c = Config::default();
    assert!(!c.mesh.enabled);
    assert!(c.mesh.relays.is_empty() && c.mesh.allowed.is_empty());
}

#[test]
fn a_user_file_can_turn_it_on_and_ids_are_lowercased() {
    let upper = ID.to_ascii_uppercase();
    let toml = format!(
        "schema_version = 1\n[mesh]\nenabled = true\nrelays = [\"https://relay.example.com\"]\nallowed = [\"{upper}\"]\n"
    );
    let r = resolve(Some((&toml, "user.toml")), None).unwrap();
    assert!(r.config.mesh.enabled);
    assert_eq!(r.config.mesh.relays, vec!["https://relay.example.com"]);
    assert_eq!(r.config.mesh.allowed, vec![ID]);
}

#[test]
fn bad_values_are_refused_with_the_key_name() {
    for (body, key) in [
        ("relays = [\"http://plain.example.com\"]", "mesh.relays"),
        ("relays = [\"https://a b\"]", "mesh.relays"),
        ("allowed = [\"abc\"]", "mesh.allowed"),
        (
            "allowed = [\"zz09b428403e09b428403e09b428403e09b428403e09b428403e09b428403e09\"]",
            "mesh.allowed",
        ),
        ("enabled = \"yes\"", "enabled"),
    ] {
        let toml = format!("schema_version = 1\n[mesh]\n{body}\n");
        let err = resolve(Some((&toml, "user.toml")), None).expect_err(body);
        assert!(err.to_string().contains(key), "{body}: {err}");
    }
    let many = (0..9)
        .map(|i| format!("\"https://r{i}.example.com\""))
        .collect::<Vec<_>>()
        .join(",");
    let toml = format!("schema_version = 1\n[mesh]\nrelays = [{many}]\n");
    assert!(resolve(Some((&toml, "user.toml")), None).is_err());
}

#[test]
fn a_project_file_cannot_touch_the_network() {
    let proj = "schema_version = 1\n[mesh]\nenabled = true\n";
    let err = resolve(None, Some((proj, "proj.toml"))).expect_err("project mesh");
    assert!(err.to_string().contains("mesh"), "{err}");
    // Nor can it switch it off silently: any `[mesh]` key at project scope is refused.
    let proj = "schema_version = 1\n[mesh]\nenabled = false\n";
    assert!(resolve(None, Some((proj, "proj.toml"))).is_err());
}

#[test]
fn lua_follows_the_same_rules() {
    let lua = "poimen.setup({ mesh = { enabled = true, relays = { 'https://r.example.com' } } })";
    let r = resolve_with_lua(None, Some((lua, "init.lua")), None).unwrap();
    assert!(r.config.mesh.enabled);
    let bad = "poimen.setup({ mesh = { relays = { 'ftp://r' } } })";
    assert!(resolve_with_lua(None, Some((bad, "init.lua")), None).is_err());
}
