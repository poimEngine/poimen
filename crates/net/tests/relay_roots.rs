//! Reading the certificates of `[mesh] relay_ca`: one to eight, from a small PEM file, or an error
//! that names the file.
#![cfg(feature = "iroh")]
use poimen_net::iroh_transport::load_relay_roots;
use std::path::PathBuf;

/// A certificate authority made for tests only (it expired long ago; it is only parsed).
const CA: &str = "-----BEGIN CERTIFICATE-----
MIIBnDCCAUGgAwIBAgIUGSg5e3NSUzoVKczegTTdkG2baxIwCgYIKoZIzj0EAwIw
GzEZMBcGA1UEAwwQbGItcmVsYXktdGVzdC1jYTAeFw0yNjEyMjUyMjU3NTlaFw0y
NjEyMjcyMjU3NTlaMBsxGTAXBgNVBAMMEGxiLXJlbGF5LXRlc3QtY2EwWTATBgcq
hkjOPQIBBggqhkjOPQMBBwNCAATN3aayAr17MGXPuz2Qk0VjgjihmIN/pm+ewWRD
Om4dOOx3dJLbpOfzUJOXvXiYRvKxL6qSgGSoItYG84EoixxXo2MwYTAdBgNVHQ4E
FgQUCYBOKcfn7J5qxJlt18eVFvDWHK8wHwYDVR0jBBgwFoAUCYBOKcfn7J5qxJlt
18eVFvDWHK8wDwYDVR0TAQH/BAUwAwEB/zAOBgNVHQ8BAf8EBAMCAgQwCgYIKoZI
zj0EAwIDSQAwRgIhAJ5ZiOrfpxjeLNAYZxWd4e5elpI+xQgqlvas019GjVJzAiEA
qPmZac6zXWsmqt6rB04AY2KnpGfDe3MbDj+clM0O56o=
-----END CERTIFICATE-----";

/// `n` copies of the certificate, one after the other.
fn many(n: usize) -> String {
    (0..n).map(|_| format!("{CA}\n")).collect()
}

fn dir(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("relay-roots-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

#[test]
fn a_pem_file_of_certificates_is_read_and_anything_else_names_the_file() {
    let d = dir("ok");
    let one = d.join("one.pem");
    std::fs::write(&one, CA).unwrap();
    let roots = load_relay_roots(&one).unwrap();
    assert_eq!(roots.len(), 1);
    assert_eq!(
        roots[0][0], 0x30,
        "a DER certificate starts with a sequence"
    );

    let eight = d.join("eight.pem");
    std::fs::write(&eight, many(8)).unwrap();
    assert_eq!(load_relay_roots(&eight).unwrap().len(), 8);

    for (name, body) in [
        ("nine.pem", many(9).into_bytes()),
        ("empty.pem", Vec::new()),
        ("text.pem", b"this is not a certificate".to_vec()),
        ("huge.pem", vec![b'#'; 70 * 1024]),
        (
            "broken.pem",
            b"-----BEGIN CERTIFICATE-----\n!!!!\n-----END CERTIFICATE-----\n".to_vec(),
        ),
    ] {
        let path = d.join(name);
        std::fs::write(&path, body).unwrap();
        let err = load_relay_roots(&path).expect_err(name);
        assert!(err.to_string().contains(name), "{name}: {err}");
    }
    let missing = d.join("missing.pem");
    assert!(
        load_relay_roots(&missing)
            .unwrap_err()
            .to_string()
            .contains("missing.pem")
    );
    // A directory is not a file.
    assert!(load_relay_roots(&d).is_err());
    let _ = std::fs::remove_dir_all(&d);
}
