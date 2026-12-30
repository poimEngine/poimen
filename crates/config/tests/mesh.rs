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
    fn single_field_network_edits_preserve_access_and_can_restore_defaults() {
        use super::{Config, ID};
        use poimen_config::mesh::{MeshOption::*, edit_mesh_options};
        let dir = dir("single");
        let path = dir.join("config.toml");
        set_mesh_in_toml(&path, false, None).unwrap();
        std::fs::write(
            &path,
            format!("schema_version = 1\n[mesh]\nallowed = [\"{ID}\"]\nssh_port = 2222\n"),
        )
        .unwrap();
        let written =
            edit_mesh_options(&path, [Port(Some(7845)), Bind(Some("10.8.0.1".into()))]).unwrap();
        assert!(!written.enabled);
        assert_eq!(written.port, Some(7845));
        let before = std::fs::read_to_string(&path).unwrap();
        assert!(edit_mesh_options(&path, [Relays(vec!["http://invalid".into()])]).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), before);
        edit_mesh_options(&path, [Enabled(true)]).unwrap();
        let written = edit_mesh_options(&path, [Port(None), Bind(None)]).unwrap();
        assert!(written.enabled && written.port.is_none() && written.bind.is_none());
        let text = std::fs::read_to_string(&path).unwrap();
        let parsed = Config::parse(&text, "user.toml").unwrap();
        assert_eq!(parsed.mesh.allowed, [ID]);
        assert_eq!(parsed.mesh.ssh_port, Some(2222));
        std::fs::remove_dir_all(dir).unwrap();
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

#[test]
fn direct_mode_port_bind_and_advertise_are_validated_and_user_only() {
    use poimen_config::mesh::{MeshPatch, set_mesh_options_in_toml};

    assert_eq!(Config::default().mesh.port, None);
    assert_eq!(Config::default().mesh.bind, None);
    assert!(Config::default().mesh.advertise.is_empty());

    let toml = r#"
schema_version = 1
[mesh]
enabled = true
port = 7845
bind = "10.8.0.1"
advertise = ["203.0.113.10:7845", "[fd00::1]:7845"]
"#;
    let r = resolve(Some((toml, "user.toml")), None).unwrap();
    assert_eq!(r.config.mesh.port, Some(7845));
    assert_eq!(r.config.mesh.bind.as_deref(), Some("10.8.0.1"));
    assert_eq!(
        r.config.mesh.advertise,
        vec!["203.0.113.10:7845", "[fd00::1]:7845"]
    );
    // Project scope cannot set any [mesh] direct-mode keys.
    assert!(resolve(None, Some((toml, "proj.toml"))).is_err());

    // Invalid port = 0.
    let err = resolve(
        Some(("schema_version = 1\n[mesh]\nport = 0\n", "user.toml")),
        None,
    )
    .unwrap_err();
    assert!(err.to_string().contains("mesh.port"), "{err}");

    // Invalid bind addresses (unspecified, multicast, hostname, with port).
    for bad in [
        "0.0.0.0",
        "::",
        "224.0.0.1",
        "wg0",
        "10.8.0.1:7845",
        " 10.8.0.1",
    ] {
        let doc = format!("schema_version = 1\n[mesh]\nbind = \"{bad}\"\n");
        let err = resolve(Some((&doc, "user.toml")), None).expect_err(bad);
        assert!(err.to_string().contains("mesh.bind"), "{bad}: {err}");
    }

    // Invalid advertise addresses (missing port, port 0, unspecified IP, multicast, >8 entries).
    for bad in [
        "10.8.0.1",
        "10.8.0.1:0",
        "0.0.0.0:7845",
        "[::]:7845",
        "224.0.0.1:7845",
        "example.com:7845",
    ] {
        let doc = format!("schema_version = 1\n[mesh]\nadvertise = [\"{bad}\"]\n");
        let err = resolve(Some((&doc, "user.toml")), None).expect_err(bad);
        assert!(err.to_string().contains("mesh.advertise"), "{bad}: {err}");
    }
    let too_many = (1..=9)
        .map(|i| format!("\"10.8.0.{i}:7845\""))
        .collect::<Vec<_>>()
        .join(", ");
    let doc = format!("schema_version = 1\n[mesh]\nadvertise = [{too_many}]\n");
    let err = resolve(Some((&doc, "user.toml")), None).unwrap_err();
    assert!(err.to_string().contains("mesh.advertise"), "{err}");

    // `set_mesh_options_in_toml` writes valid options and refuses invalid ones atomically.
    let dir = std::env::temp_dir().join(format!("poimen-mesh-direct-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("config.toml");
    let written = set_mesh_options_in_toml(
        &path,
        MeshPatch {
            enabled: true,
            relays: None,
            port: Some(7845),
            bind: Some("10.8.0.1".into()),
            advertise: Some(vec!["10.8.0.1:7845".into()]),
        },
    )
    .unwrap();
    assert_eq!(written.port, Some(7845));
    assert_eq!(written.bind.as_deref(), Some("10.8.0.1"));
    assert_eq!(written.advertise, vec!["10.8.0.1:7845"]);

    let before = std::fs::read_to_string(&path).unwrap();
    assert!(
        set_mesh_options_in_toml(
            &path,
            MeshPatch {
                enabled: true,
                bind: Some("0.0.0.0".into()),
                ..Default::default()
            }
        )
        .is_err()
    );
    assert_eq!(std::fs::read_to_string(&path).unwrap(), before);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn client_listener_requires_a_user_address_independent_of_mesh() {
    let config = "schema_version = 1\n[mesh]\nclient_bind = \"127.0.0.1:7654\"\n";
    assert!(Config::default().mesh.client_bind.is_none());
    assert!(resolve(None, Some((config, "project.toml"))).is_err());
    let resolved = resolve(Some((config, "user.toml")), None).unwrap();
    assert_eq!(
        resolved.config.mesh.client_bind.as_deref(),
        Some("127.0.0.1:7654")
    );
    assert!(!resolved.config.mesh.enabled);
    assert!(resolve(Some((&config.replace("7654", "0"), "user.toml")), None).is_err());
}
