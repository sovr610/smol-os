// SPDX-License-Identifier: GPL-3.0-or-later
//! `.github/scripts/sign-bundles.sh`, which signs a release's update bundles
//! (D-078, D-165): with real keys, and with stand-ins for RAUC and unsquashfs,
//! whose bundles are text files. A rehearsal with images runs it with the real
//! ones.
#![cfg(target_os = "linux")]

use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU32, Ordering};

/// A stand-in bundle is the keyring of its image; a signed one says so below.
const RAUC: &str = r#"#!/bin/sh
[ -z "$CA$CERT$KEY" ] || { echo "the keys are in the environment" >&2; exit 1; }
case "$1" in
resign)
	[ "$2" = --no-verify ] || exit 1
	[ "$(stat -c %a "${4#--key=}")" = 600 ] || { echo "others can read the key" >&2; exit 1; }
	openssl pkey -in "${4#--key=}" -noout || exit 1
	{ cat "$5"; echo "signed: $(openssl x509 -noout -subject -in "${3#--cert=}")"; } >"$6"
	;;
--conf=*)
	[ "$2" = extract ] || exit 1
	grep -qx 'check-purpose=codesign' "${1#--conf=}" || exit 1
	grep -q '^signed: ' "$3" || { echo "not signed" >&2; exit 1; }
	mkdir "$4" && grep -v '^signed: ' "$3" >"$4/rootfs.squashfs"
	;;
*) exit 1 ;;
esac
"#;
const UNSQUASHFS: &str = r#"#!/bin/sh
[ "$1 $3" = "-cat etc/rauc/keyring.pem" ] && cat "$2"
"#;

struct Place(PathBuf);

impl Drop for Place {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// The three values, as GitHub hands them over: without the last line's end.
#[derive(Clone)]
struct Owner {
    ca: String,
    cert: String,
    key: String,
}

impl Place {
    fn new() -> Self {
        static N: AtomicU32 = AtomicU32::new(0);
        let dir = std::env::temp_dir().join(format!(
            "termos-sign-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        for d in ["bin", "in", "tmp"] {
            std::fs::create_dir_all(dir.join(d)).expect("mkdir");
        }
        for (name, text) in [("rauc", RAUC), ("unsquashfs", UNSQUASHFS)] {
            let f = dir.join("bin").join(name);
            std::fs::write(&f, text).expect("stand-in");
            std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        }
        Self(dir)
    }

    fn openssl(&self, args: &str) {
        let out = Command::new("openssl")
            .args(args.split(' '))
            .current_dir(&self.0)
            .output()
            .expect("openssl");
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    /// Keys as docs/releasing.md makes them, only of a faster kind.
    fn owner(&self, name: &str) -> Owner {
        let ec = "-newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes";
        self.openssl(&format!(
            "req -x509 {ec} -days 2 -subj /CN={name}-CA -addext basicConstraints=critical,CA:TRUE -keyout {name}-ca.key -out {name}-ca.pem"
        ));
        self.openssl(&format!(
            "req {ec} -subj /CN={name} -keyout {name}.key -out {name}.csr"
        ));
        std::fs::write(
            self.0.join("ext"),
            "basicConstraints = critical, CA:FALSE\nkeyUsage = critical, digitalSignature\nextendedKeyUsage = critical, codeSigning\n",
        )
        .expect("ext");
        self.openssl(&format!(
            "x509 -req -in {name}.csr -CA {name}-ca.pem -CAkey {name}-ca.key -CAcreateserial -days 2 -extfile ext -out {name}.pem"
        ));
        let read = |f: String| {
            let text = std::fs::read_to_string(self.0.join(f)).expect("pem");
            text.trim_end().to_owned()
        };
        Owner {
            ca: read(format!("{name}-ca.pem")),
            cert: read(format!("{name}.pem")),
            key: read(format!("{name}.key")),
        }
    }

    /// A bundle whose image trusts `ca`.
    fn bundle(&self, name: &str, ca: &str) {
        std::fs::write(self.0.join("in").join(name), format!("{ca}\n")).expect("bundle");
    }

    /// Runs the script: whether it passed, and what it said.
    fn sign(&self, o: &Owner) -> (bool, String) {
        let script =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../.github/scripts/sign-bundles.sh");
        let mut path = self.0.join("bin").into_os_string();
        path.push(":");
        path.push(std::env::var_os("PATH").expect("PATH"));
        let out = Command::new("bash")
            .arg(script)
            .arg(self.0.join("in"))
            .arg(self.0.join("out"))
            .env("PATH", path)
            .env("TMPDIR", self.0.join("tmp"))
            .env("CA", &o.ca)
            .env("CERT", &o.cert)
            .env("KEY", &o.key)
            .output()
            .expect("bash");
        let said = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            !said.contains(&o.key) || o.key.is_empty(),
            "the key is in the log"
        );
        let left = std::fs::read_dir(self.0.join("tmp")).expect("tmp").count();
        assert_eq!(left, 0, "the key's folder is still there: {said}");
        (out.status.success(), said)
    }
}

#[test]
fn every_bundle_is_signed_with_the_owners_key() {
    let p = Place::new();
    let owner = p.owner("owner");
    p.bundle("termos-x86_64-0.2.0.raucb", &owner.ca);
    p.bundle("termos-rpi5-0.2.0.raucb", &owner.ca);
    let (ok, said) = p.sign(&owner);
    assert!(ok, "{said}");
    for name in ["termos-x86_64-0.2.0.raucb", "termos-rpi5-0.2.0.raucb"] {
        let text = std::fs::read_to_string(p.0.join("out").join(name)).expect("signed");
        assert!(
            text.contains("signed: ") && text.contains("owner"),
            "{text}"
        );
    }
}

#[test]
fn what_is_not_set_is_named() {
    let p = Place::new();
    let owner = p.owner("owner");
    p.bundle("a.raucb", &owner.ca);
    let (ok, said) = p.sign(&Owner {
        cert: String::new(),
        key: String::new(),
        ..owner
    });
    assert!(!ok, "{said}");
    assert!(
        said.contains(
            "not set: the secret TERMOS_RAUC_CERT, the secret TERMOS_RAUC_KEY (docs/releasing.md)"
        ),
        "{said}"
    );
}

#[test]
fn keys_that_do_not_belong_together_sign_nothing() {
    let p = Place::new();
    let owner = p.owner("owner");
    let other = p.owner("other");
    p.bundle("a.raucb", &owner.ca);
    for (what, keys) in [
        (
            "was not signed by TERMOS_RAUC_CA",
            Owner {
                ca: other.ca.clone(),
                ..owner.clone()
            },
        ),
        (
            "must hold one certificate",
            Owner {
                ca: format!("{}\n{}", owner.ca, other.ca),
                ..owner.clone()
            },
        ),
        (
            "is not the key of TERMOS_RAUC_CERT",
            Owner {
                key: other.key.clone(),
                ..owner.clone()
            },
        ),
    ] {
        let (ok, said) = p.sign(&keys);
        assert!(!ok && said.contains(what), "{what}: {said}");
        assert!(!p.0.join("out").exists(), "{what}");
    }
}

#[test]
fn an_image_that_trusts_somebody_else_stops_the_release() {
    let p = Place::new();
    let owner = p.owner("owner");
    let other = p.owner("other");
    p.bundle("a.raucb", &format!("{}\n{}", owner.ca, other.ca));
    let (ok, said) = p.sign(&owner);
    assert!(!ok, "{said}");
    assert!(
        said.contains("the image in a.raucb trusts another CA"),
        "{said}"
    );
}

#[test]
fn a_release_without_bundles_stops() {
    let p = Place::new();
    let owner = p.owner("owner");
    let (ok, said) = p.sign(&owner);
    assert!(!ok && said.contains("no update bundles"), "{said}");
}
