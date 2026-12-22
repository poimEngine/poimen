use poimen_config::{
    Config, MachineRole, builtin_patterns, load, render_pattern_ascii_tree,
    validate_private_wireguard_address,
};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static COUNTER: AtomicU64 = AtomicU64::new(0);

fn temp_dir(label: &str) -> PathBuf {
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir =
        std::env::temp_dir().join(format!("poimen-cfg-mp-{label}-{}-{n}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&dir)
        .unwrap();
    dir
}

fn write_private(path: &Path, content: &str) {
    if let Some(p) = path.parent() {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(p)
            .unwrap();
    }
    let mut f = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)
        .unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
    f.write_all(content.as_bytes()).unwrap();
}

#[test]
fn wireguard_validator_accepts_private_vpn_ips_and_rejects_public_ips() {
    for good in [
        "10.0.0.1",
        "100.64.0.2",
        "172.16.4.5",
        "192.168.50.10",
        "127.0.0.1",
        "fd00::1",
        "::1",
    ] {
        assert!(
            validate_private_wireguard_address(good).is_ok(),
            "expected private VPN IP {good} to be accepted"
        );
    }
    for bad in [
        "8.8.8.8",
        "1.1.1.1",
        "203.0.113.5",
        "2001:4860:4860::8888",
        "example.com",
    ] {
        assert!(
            validate_private_wireguard_address(bad).is_err(),
            "expected public/unvalidated address {bad} to be rejected"
        );
    }
}

#[test]
fn machines_and_patterns_parse_in_toml_and_project_cannot_define_machines() {
    let root = temp_dir("mp");
    let xdg = root.join("xdg");
    let user_toml = xdg.join("poimen").join("config.toml");
    let proj_toml = root.join("repo").join(".poimen").join("config.toml");

    write_private(
        &user_toml,
        r#"schema_version = 1

[machines.hetzner-wg]
address = "10.66.0.2"
port = 22
role = "spoke"
user = "apolo"
wireguard_iface = "wg0"

[patterns.release-check]
description = "Audit and test before tagging."
steps = [
  { role = "auditor", task_hint = "Check permissions and secrets" },
  { role = "tester", task_hint = "Run full workspace tests" },
]
"#,
    );

    let uid = fs::metadata(&root).unwrap().uid();
    let res = load(&xdg, None, uid).expect("valid user machines & patterns");
    let m = &res.config.machines["hetzner-wg"];
    assert_eq!(m.address, "10.66.0.2");
    assert_eq!(m.role, MachineRole::Spoke);
    assert_eq!(m.wireguard_iface.as_deref(), Some("wg0"));

    assert_eq!(builtin_patterns().len(), 3);
    assert!(res.config.patterns.contains_key("feature-flow"));
    assert!(res.config.patterns.contains_key("release-check"));
    let tree = render_pattern_ascii_tree(&res.config.patterns["feature-flow"]);
    assert!(tree.iter().any(|l| l.contains("[brain]")));
    assert!(tree.iter().any(|l| l.contains("[reviewer]")));

    // Public IP in [machines] must be rejected even at user scope.
    assert!(
        Config::parse(
            "schema_version = 1\n[machines.public-bad]\naddress = \"8.8.8.8\"\n",
            "bad.toml"
        )
        .is_err()
    );

    // Project scope defining [machines] must be rejected.
    write_private(
        &proj_toml,
        "schema_version = 1\n[machines.sneaky]\naddress = \"10.0.0.9\"\n",
    );
    let err = load(&xdg, Some(&proj_toml), uid).expect_err("project [machines] must fail");
    assert!(err.to_string().contains("machines"));

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn machine_ssh_options_are_validated_in_toml_and_lua() {
    use poimen_config::resolve_with_lua;
    let prefix = "schema_version = 1\n[machines.dev]\naddress = '10.0.0.1'\n";
    for (field, value) in [
        ("user", "-user"),
        ("user", "two words"),
        ("wireguard_iface", "-iface"),
        ("wireguard_iface", "a/b"),
        ("remote_poimen_bin", "two words"),
        ("remote_poimen_bin", "poimen;"),
        ("remote_poimen_bin", "../bin"),
        ("remote_poimen_bin", ""),
        ("remote_poimen_bin", "a$b"),
    ] {
        let text = format!("{prefix}{field} = '{value}'");
        let err = resolve_with_lua(Some((&text, "config.toml")), None, None).unwrap_err();
        assert_eq!(err.key, Some(format!("machines.dev.{field}")));
    }
    let valid = format!(
        "{prefix}user = 'user.name'\nwireguard_iface = 'wg-0'\nremote_poimen_bin = '/usr/local/bin/poimen'"
    );
    resolve_with_lua(Some((&valid, "config.toml")), None, None).unwrap();
    let lua = "return {machines = {dev = {address = '10.0.0.1', user = '-user'}}}";
    assert!(resolve_with_lua(None, Some((lua, "init.lua")), None).is_err());
}
