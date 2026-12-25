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
        ("ssh_port = 0", "ssh_port"),
        ("ssh_port = 70000", "ssh_port"),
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

mod switching {
    use poimen_config::mesh::set_mesh_in_toml;
    use std::os::unix::fs::PermissionsExt;

    fn dir(label: &str) -> std::path::PathBuf {
        let d =
            std::env::temp_dir().join(format!("poimen-mesh-edit-{label}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        std::fs::set_permissions(&d, std::fs::Permissions::from_mode(0o700)).unwrap();
        d
    }

    #[test]
    fn switching_on_creates_a_private_valid_file_and_keeps_the_other_sections() {
        let d = dir("on");
        let path = d.join("config.toml");
        let (on, relays) =
            set_mesh_in_toml(&path, true, Some(vec!["https://relay.example.com".into()])).unwrap();
        assert!(on && relays == ["https://relay.example.com"]);
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let c =
            poimen_config::Config::parse(&std::fs::read_to_string(&path).unwrap(), "t").unwrap();
        assert!(c.mesh.enabled && c.mesh.relays == ["https://relay.example.com"]);

        // Other sections survive; switching off keeps the relays; a second `enable` without relays keeps them too.
        let mut text = std::fs::read_to_string(&path).unwrap();
        text.push_str("\n[agents]\ndefault_provider = \"claude\"\n");
        std::fs::write(&path, text).unwrap();
        set_mesh_in_toml(&path, false, None).unwrap();
        let c =
            poimen_config::Config::parse(&std::fs::read_to_string(&path).unwrap(), "t").unwrap();
        assert!(!c.mesh.enabled);
        assert_eq!(c.agents.default_provider.as_deref(), Some("claude"));
        assert_eq!(c.mesh.relays, ["https://relay.example.com"]);
        set_mesh_in_toml(&path, true, None).unwrap();
        let c =
            poimen_config::Config::parse(&std::fs::read_to_string(&path).unwrap(), "t").unwrap();
        assert!(c.mesh.enabled && c.mesh.relays == ["https://relay.example.com"]);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_bad_relay_is_refused_and_the_file_is_left_as_it_was() {
        let d = dir("bad");
        let path = d.join("config.toml");
        set_mesh_in_toml(&path, true, Some(vec!["https://relay.example.com".into()])).unwrap();
        let before = std::fs::read_to_string(&path).unwrap();
        for bad in ["http://plain.example.com", "https://a b", "ftp://x"] {
            let err = set_mesh_in_toml(&path, true, Some(vec![bad.into()])).unwrap_err();
            assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput, "{bad}");
        }
        assert_eq!(std::fs::read_to_string(&path).unwrap(), before);
        // A file that is not a valid configuration is not made worse.
        let broken = "schema_version = 1\n[mesh]\nrelays = [\"http://plain.example.com\"]\n";
        std::fs::write(&path, broken).unwrap();
        assert!(set_mesh_in_toml(&path, true, None).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), broken);
        let _ = std::fs::remove_dir_all(&d);
    }
}

#[test]
fn the_ssh_port_is_off_unless_the_user_file_sets_it() {
    assert_eq!(Config::default().mesh.ssh_port, None);
    let toml = "schema_version = 1\n[mesh]\nssh_port = 2222\n";
    let r = resolve(Some((toml, "user.toml")), None).unwrap();
    assert_eq!(r.config.mesh.ssh_port, Some(2222));
    // A project file cannot point the tunnel somewhere.
    assert!(resolve(None, Some((toml, "proj.toml"))).is_err());
}

#[test]
fn a_relay_ca_is_an_absolute_path_from_the_user_file_only() {
    assert_eq!(Config::default().mesh.relay_ca, None);
    let toml = "schema_version = 1\n[mesh]\nrelay_ca = \"/home/ana/relay-ca.pem\"\n";
    let r = resolve(Some((toml, "user.toml")), None).unwrap();
    assert_eq!(
        r.config.mesh.relay_ca.as_deref(),
        Some("/home/ana/relay-ca.pem")
    );
    // A project file cannot make the machine trust an authority.
    assert!(resolve(None, Some((toml, "proj.toml"))).is_err());
    for bad in ["relay-ca.pem", "", "~/ca.pem", "/tmp/a\\nb.pem"] {
        let toml = format!("schema_version = 1\n[mesh]\nrelay_ca = \"{bad}\"\n");
        let err = resolve(Some((&toml, "user.toml")), None).expect_err(bad);
        assert!(err.to_string().contains("relay_ca"), "{bad}: {err}");
    }
}
