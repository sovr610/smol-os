// SPDX-License-Identifier: GPL-3.0-or-later
//! Steps of the release and package workflows that run nowhere before a real
//! release (D-165), run here with stand-ins for `gh`, `git` and `cargo`.
#![cfg(target_os = "linux")]

use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU32, Ordering};

fn repo() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("..")
}

/// The script of the step `name` in `job`.
fn script(workflow: &str, job: &str, name: &str) -> String {
    let path = repo().join(".github/workflows").join(workflow);
    let text = fs::read_to_string(path).expect("workflow");
    let after = |text: &str, line: &str| -> String {
        text.split_once(&format!("\n{line}\n"))
            .unwrap_or_else(|| panic!("{workflow}: no {line:?}"))
            .1
            .to_owned()
    };
    let step = after(
        &after(&text, &format!("  {job}:")),
        &format!("      - name: {name}"),
    );
    after(&step, "        run: |")
        .lines()
        .take_while(|l| l.is_empty() || l.starts_with("          "))
        .map(|l| format!("{}\n", l.get(10..).unwrap_or("")))
        .collect()
}

/// A folder with stand-ins on its PATH.
struct Place(PathBuf);

impl Drop for Place {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

impl Place {
    fn new() -> Self {
        static N: AtomicU32 = AtomicU32::new(0);
        let dir = std::env::temp_dir().join(format!(
            "termos-steps-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(dir.join("bin")).expect("mkdir");
        fs::create_dir_all(dir.join("tmp")).expect("mkdir");
        Self(dir)
    }

    fn write(&self, name: &str, text: &str) {
        let path = self.0.join(name);
        fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
        fs::write(path, text).expect("write");
    }

    /// A program that is not the real one.
    fn program(&self, name: &str, text: &str) {
        let name = format!("bin/{name}");
        self.write(&name, &format!("#!/bin/bash\n{text}\n"));
        let mode = fs::Permissions::from_mode(0o755);
        fs::set_permissions(self.0.join(name), mode).expect("chmod");
    }

    /// Runs `script` as GitHub does: whether it passed, and what it said.
    fn run(&self, script: &str, env: &[(&str, &str)]) -> (bool, String) {
        let path = format!(
            "{}:{}",
            self.0.join("bin").display(),
            std::env::var("PATH").expect("PATH")
        );
        let out = Command::new("bash")
            .args(["--noprofile", "--norc", "-e", "-c", script])
            .current_dir(&self.0)
            .env("PATH", path)
            .env("RUNNER_TEMP", self.0.join("tmp"))
            .envs(env.iter().copied())
            .output()
            .expect("bash");
        let said = [out.stdout, out.stderr].concat();
        (out.status.success(), String::from_utf8_lossy(&said).into())
    }

    fn read(&self, name: &str) -> String {
        fs::read_to_string(self.0.join(name)).unwrap_or_default()
    }

    fn names(&self, dir: &str) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(self.0.join(dir))
            .expect("dir")
            .map(|e| e.expect("entry").file_name().to_string_lossy().into())
            .collect();
        names.sort();
        names
    }
}

/// GitHub changes other characters in the names of a release's files, and
/// `SHA256SUMS` would name files that nobody finds there.
#[test]
fn packages_keep_their_names_on_github() {
    let package = script("release.yml", "linux-packages", "Package");
    for (version, file) in [
        ("0.2.0", "0.2.0"),
        ("0.2.0-rc.1", "0.2.0.rc.1"),
        ("0.2.0-rc.1-rehearsal", "0.2.0.rc.1.rehearsal"),
    ] {
        let p = Place::new();
        for arch in ["x86_64", "aarch64"] {
            let name = format!("termos-{version}-linux-{arch}");
            p.write(&format!("dl/{name}/termos"), "#!/bin/sh\necho text\n");
            let make = format!(
                "chmod +x dl/{name}/termos && tar -C dl -czf dl/{name}.tar.gz {name} && rm -r dl/{name}"
            );
            assert!(p.run(&make, &[]).0);
        }
        // The names that cargo-deb and cargo-generate-rpm give.
        p.program(
            "cargo",
            r#"all="$*"; arch=${all#*--target }; arch=${arch%%-*}
case "$1" in
deb) v=${all#*--deb-version }; v=${v%% *}
  case "$arch" in x86_64) arch=amd64 ;; *) arch=arm64 ;; esac
  echo x > "out/termos_${v}_$arch.deb" ;;
generate-rpm) v=${all#*version = \"}; v=${v%%\"*}
  echo x > "out/termos-$v-1.$arch.rpm" ;;
esac
echo "$v" >> versions"#,
        );
        let (ok, said) = p.run(&package, &[("V", version)]);
        assert!(ok, "{said}");
        assert_eq!(
            p.names("out"),
            [
                format!("termos-{file}-1.aarch64.rpm"),
                format!("termos-{file}-1.x86_64.rpm"),
                format!("termos_{file}_amd64.deb"),
                format!("termos_{file}_arm64.deb"),
            ]
        );
        // For apt and dnf a candidate is older than its release.
        let known = version.replace('-', "~");
        assert!(p.read("versions").lines().all(|v| v == known));
    }
}

/// `gh` with the state of the release in a file.
const GH: &str = r#"echo "$*" >> log
case "$2" in
view) [ -f state ] && cat state ;;
delete) rm state ;;
create) [ ! -f state ] || touch two; echo true > state ;;
esac"#;

#[test]
fn a_draft_is_made_once_and_a_release_is_left_alone() {
    let draft = script("release.yml", "publish", "The draft");
    let p = Place::new();
    p.program("gh", GH);
    p.write("out/a", "a");
    let env = |v: &'static str, tag: &'static str| {
        [
            ("V", v),
            ("GITHUB_REF_NAME", tag),
            ("GITHUB_REPOSITORY", "o/r"),
        ]
    };
    // The second time is "Re-run failed jobs" after half of the files.
    for _ in 0..2 {
        let (ok, said) = p.run(&draft, &env("0.2.0", "v0.2.0"));
        assert!(ok, "{said}");
        assert!(!p.0.join("two").exists(), "two drafts: {}", p.read("log"));
    }
    let log = p.read("log");
    assert_eq!(log.matches("release create v0.2.0 out/a ").count(), 2);
    assert!(log.contains("--draft") && !log.contains("--prerelease"));
    assert!(!log.contains("--cleanup-tag"), "{log}");
    // Once the owner has published it.
    p.write("state", "false\n");
    let (ok, said) = p.run(&draft, &env("0.2.0", "v0.2.0"));
    assert!(!ok && said.contains("published already"), "{said}");
    assert_eq!(p.read("log").matches("create").count(), 2);

    let p = Place::new();
    p.program("gh", GH);
    p.write("out/a", "a");
    let (ok, said) = p.run(&draft, &env("0.2.0-rc.1", "v0.2.0-rc.1"));
    assert!(ok, "{said}");
    assert!(p.read("log").contains("--prerelease"));
}

#[test]
fn a_wrong_ca_is_noticed_at_once() {
    let check = script("release.yml", "version", "The owner's CA is set (D-078)");
    let p = Place::new();
    let make = "openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -days 2 \
                -subj /CN=ca -keyout ca.key -out ca.pem 2>/dev/null";
    assert!(p.run(make, &[]).0);
    let (ca, key) = (p.read("ca.pem"), p.read("ca.key"));
    let (ok, said) = p.run(&check, &[("CA", ca.trim_end())]);
    assert!(ok, "{said}");
    let half = &ca[..ca.len() / 2];
    let cut = format!("{half}\n-----END CERTIFICATE-----");
    for (what, wrong) in [
        ("nothing", String::new()),
        ("two", format!("{ca}{ca}")),
        ("its key too", format!("{ca}{key}")),
        ("a piece", cut),
    ] {
        let (ok, said) = p.run(&check, &[("CA", &wrong)]);
        assert!(!ok && said.contains("::error::"), "{what}: {said}");
    }
}

/// The manifests of a release, filled in as the job `render` does it.
fn rendered() -> Place {
    let p = Place::new();
    let sums: String = [
        "macos-arm64.tar.gz",
        "macos-x86_64.tar.gz",
        "linux-x86_64.tar.gz",
        "linux-aarch64.tar.gz",
        "windows-x86_64.zip",
    ]
    .iter()
    .enumerate()
    .map(|(i, f)| format!("{}  termos-0.2.0-{f}\n", i.to_string().repeat(64)))
    .collect();
    p.write("SHA256SUMS", &sums);
    let render = format!(
        "{}/.github/scripts/render-packaging.sh 0.2.0 SHA256SUMS out",
        repo().display()
    );
    let (ok, said) = p.run(&render, &[]);
    assert!(ok, "{said}");
    p
}

/// What `makepkg --printsrcinfo` makes of a PKGBUILD, for the fields ours
/// has. The job `aur` compares with the real one.
const PRINTSRCINFO: &str = r#". out/aur/PKGBUILD
echo "pkgbase = $pkgname"
for f in pkgdesc pkgver pkgrel url arch license depends optdepends provides conflicts \
  {source,sha256sums}_x86_64 {source,sha256sums}_aarch64; do
  declare -n values=$f
  for v in "${values[@]}"; do printf '\t%s = %s\n' "$f" "$v"; done
done
echo; echo "pkgname = $pkgname""#;

#[test]
fn the_aurs_description_is_that_of_its_package() {
    let p = rendered();
    let (ok, said) = p.run(PRINTSRCINFO, &[]);
    assert!(ok, "{said}");
    assert_eq!(p.read("out/aur/SRCINFO").trim_end(), said.trim_end());
}

/// `git` that knows whether something changed.
const GIT: &str = r#"echo "$*" >> "$LOG"
case "$1" in
clone) mkdir -p "$3" ;;
diff) [ -z "$CHANGED" ] ;;
commit) [ -n "$CHANGED" ] || { echo "nothing to commit"; exit 1; } ;;
esac"#;

#[test]
fn a_channel_that_has_the_version_already_is_no_failure() {
    for (job, step, secret) in [
        ("homebrew-publish", "Push the formula", "TOKEN"),
        ("scoop-publish", "Push the manifest", "TOKEN"),
        ("aur-publish", "Push the package", "KEY"),
    ] {
        let push = script("packages.yml", job, step);
        let p = rendered();
        p.program("git", GIT);
        let log = p.0.join("log");
        let log = log.to_str().expect("utf-8");
        let run = |secret_value: &str, changed: &str| {
            let _ = fs::remove_file(log);
            let _ = fs::remove_dir_all(p.0.join("aur-repo"));
            let env = [
                (secret, secret_value),
                ("TAG", "v0.2.0"),
                ("LOG", log),
                ("CHANGED", changed),
            ];
            let (ok, said) = p.run(&push, &env);
            assert!(ok, "{job}: {said}");
            assert!(secret_value.is_empty() || !said.contains(secret_value));
            (said, p.read("log"))
        };
        let (said, did) = run("", "yes");
        assert!(
            said.contains("::notice::") && did.is_empty(),
            "{job}: {did}"
        );
        let (_, did) = run("not-a-real-secret", "yes");
        assert!(
            did.contains("commit -m termos 0.2.0") && did.contains("\npush"),
            "{job}: {did}"
        );
        let (_, did) = run("not-a-real-secret", "");
        assert!(!did.contains("\npush"), "{job}: {did}");
        if job == "aur-publish" {
            assert_eq!(p.names("aur-repo"), [".SRCINFO", "PKGBUILD"]);
        }
    }
}
