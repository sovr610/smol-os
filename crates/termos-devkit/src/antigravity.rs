// SPDX-License-Identifier: GPL-3.0-or-later
//! Antigravity CLI, Google's `agy` (D-156).
//!
//! TermOS installs Google's own program and opens it. The user signs in and
//! types there; TermOS never reads its sign-in, and keeps one account, the
//! one that Google's program keeps for each user of a computer.
//!
//! A release is a version, then that version's `manifest.json` with an
//! address and a SHA-512 for each system. Both are on the server the program
//! comes from, and there is no signature: the sum finds a download that is
//! broken, not a server in other hands.

use std::io::Read as _;
use std::path::Path;

use serde_json::Value;

use crate::accounts::AuthStatus;
use crate::cli_agents::{AgentError, Fetch, Packing, Platform, Release, Sum, Tool, check_version};

/// Where Google keeps the releases.
pub const RELEASES: &str = "https://storage.googleapis.com/antigravity-public/antigravity-cli";

/// The program's name in Google's archives.
const INNER: &str = "antigravity";

/// Google's name for a computer it has a build for. `glibc`: programs that
/// need it run here ([`has_glibc`]).
pub fn platform(p: Platform, glibc: bool) -> Option<&'static str> {
    Some(match (p.os, p.arch) {
        ("linux", _) if !glibc => return None,
        ("linux", "x86_64") => "linux-x64",
        ("linux", "aarch64") => "linux-arm",
        ("macos", "x86_64") => "darwin-x64",
        ("macos", "aarch64") => "darwin-arm",
        ("windows", "x86_64") => "windows-x64",
        ("windows", "aarch64") => "windows-arm",
        _ => return None,
    })
}

/// Whether programs built for glibc start on this computer. Asked of the
/// system: TermOS itself can be a static build on any Linux.
pub fn has_glibc() -> bool {
    let loader = match std::env::consts::ARCH {
        "aarch64" => "/lib/ld-linux-aarch64.so.1",
        _ => "/lib64/ld-linux-x86-64.so.2",
    };
    !cfg!(target_os = "linux") || Path::new(loader).exists()
}

/// The release for `p`: `version`, or the newest.
pub fn release(
    fetch: &dyn Fetch,
    p: Platform,
    glibc: bool,
    version: Option<&str>,
) -> Result<Release, AgentError> {
    let title = Tool::Antigravity.title();
    let plat = platform(p, glibc).ok_or_else(|| AgentError::Unsupported(title, p.describe()))?;
    let version = match version {
        Some(v) => v.to_owned(),
        None => fetch.text(&format!("{RELEASES}/latest"))?.trim().to_owned(),
    };
    check_version(&version)?;
    let manifest = fetch.text(&format!("{RELEASES}/{version}/manifest.json"))?;
    release_from(&manifest, plat, &version)
}

/// What `manifest.json` says of `version` for `plat`.
pub fn release_from(manifest: &str, plat: &str, version: &str) -> Result<Release, AgentError> {
    let wrong = |what: String| AgentError::Release(format!("manifest.json: {what}"));
    let v: Value = serde_json::from_str(manifest).map_err(|e| wrong(e.to_string()))?;
    let said = v.get("version").and_then(Value::as_str);
    if said != Some(version) {
        let said = said.unwrap_or("none");
        return Err(wrong(format!("it is of version {said:?}, not {version}")));
    }
    let build = v
        .get("platforms")
        .and_then(|p| p.get(plat))
        .ok_or_else(|| {
            AgentError::Unsupported(
                Tool::Antigravity.title(),
                format!("{plat}, not in the manifest"),
            )
        })?;
    let text = |key: &str| build.get(key).and_then(Value::as_str);
    let url = text("url").unwrap_or_default();
    // Nowhere else, not by `..` either.
    let rest = url
        .strip_prefix(RELEASES)
        .and_then(|r| r.strip_prefix('/'))
        .filter(|r| !r.contains(".."))
        .filter(|r| {
            r.chars()
                .all(|c| c.is_ascii_alphanumeric() || "-_.+/".contains(c))
        });
    if rest.is_none_or(str::is_empty) {
        return Err(wrong(format!("the address {url:?}")));
    }
    let sum = Sum::sha512(text("sha512").unwrap_or_default())?;
    // Windows gets the program itself.
    let plain = plat.starts_with("windows");
    Ok(Release {
        tool: Tool::Antigravity,
        version: version.to_owned(),
        url: url.to_owned(),
        sum,
        packing: if plain {
            Packing::Plain
        } else {
            Packing::TarGz
        },
        inner: (!plain).then(|| INNER.to_owned()),
        package: false,
    })
}

/// What `agy login --status` says, and the status that it ended with: 0 for
/// signed in, 1 for not. Without a network it ends with 1 too, and says that
/// it could not verify that; one that uses a key instead of an account does
/// the same. Another status comes from an `agy` without that command, before
/// 1.5.28.
pub fn status(text: &str, ended: Option<i32>) -> AuthStatus {
    if ended != Some(0) {
        let unsure = text.to_ascii_lowercase().contains("could not verify");
        let known = ended == Some(1) && !unsure;
        return AuthStatus {
            method: if known { "" } else { "no answer" }.to_owned(),
            ..AuthStatus::default()
        };
    }
    const SAYS: &str = "signed in as";
    let who = text.lines().map(str::trim).find_map(|l| {
        let (start, rest) = l.split_at_checked(SAYS.len())?;
        start.eq_ignore_ascii_case(SAYS).then_some(rest)
    });
    let who = who.unwrap_or_default().trim_start_matches(':').trim();
    // "you@example.com (Google AI Pro)".
    let (who, how) = match who.strip_suffix(')').and_then(|w| w.split_once(" (")) {
        Some((who, how)) => (who, how),
        None => (who, ""),
    };
    let short = |s: &str| -> String {
        let kept = s.chars().filter(|c| !c.is_control());
        kept.take(80).collect::<String>().trim().to_owned()
    };
    let how = short(how);
    AuthStatus {
        signed_in: true,
        method: if how.is_empty() {
            "Google account".to_owned()
        } else {
            how
        },
        who: Some(short(who)).filter(|w| !w.is_empty()),
    }
}

/// Whether the `agy` in this file only starts Antigravity's editor, which
/// brings a script of the same name. That is no agent for a terminal.
pub fn is_the_editors(file: &Path) -> bool {
    // As the scripts of the editor it was made from do.
    const MARK: &[u8] = b"ELECTRON_RUN_AS_NODE";
    let mut start = Vec::new();
    let read = std::fs::File::open(file).and_then(|f| f.take(16 * 1024).read_to_end(&mut start));
    read.is_ok() && start.windows(MARK.len()).any(|w| w == MARK)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    /// As Google's of 26 December 2026, with other sums.
    fn manifest(version: &str) -> String {
        let build = |plat: &str, file: &str| {
            let url = format!("{RELEASES}/{version}-4697710159331328/{plat}/{file}");
            (
                plat.to_owned(),
                serde_json::json!({ "url": url, "sha512": "AB".repeat(64) }),
            )
        };
        let all: BTreeMap<String, Value> = [
            build("linux-x64", "cli_linux_x64.tar.gz"),
            build("linux-arm", "cli_linux_arm64.tar.gz"),
            build("android-arm", "cli_android_arm64.tar.gz"),
            build("darwin-x64", "cli_mac_x64.tar.gz"),
            build("darwin-arm", "cli_mac_arm64.tar.gz"),
            build("windows-x64", "cli_windows_x64.exe"),
            build("windows-arm", "cli_windows_arm64.exe"),
        ]
        .into();
        serde_json::json!({ "version": version, "platforms": all }).to_string()
    }

    struct Google {
        texts: BTreeMap<String, String>,
        file: Vec<u8>,
    }

    impl Google {
        fn with(manifest: &str) -> Self {
            Self {
                texts: BTreeMap::from([
                    (format!("{RELEASES}/latest"), "9.9.9\n".to_owned()),
                    (
                        format!("{RELEASES}/9.9.9/manifest.json"),
                        manifest.to_owned(),
                    ),
                    (
                        format!("{RELEASES}/9.9.8/manifest.json"),
                        self::manifest("9.9.8"),
                    ),
                ]),
                file: Vec::new(),
            }
        }
    }

    impl Fetch for Google {
        fn text(&self, url: &str) -> Result<String, AgentError> {
            let text = self.texts.get(url).cloned();
            text.ok_or_else(|| AgentError::Fetch(format!("{url}: 404")))
        }
        fn file(&self, _: &str, dest: &Path) -> Result<(), AgentError> {
            Ok(std::fs::write(dest, &self.file)?)
        }
    }

    const fn on(os: &'static str, arch: &'static str) -> Platform {
        Platform {
            os,
            arch,
            musl: false,
        }
    }

    #[test]
    fn a_release_is_read_from_googles_manifest() {
        let google = Google::with(&manifest("9.9.9"));
        for (os, arch, file, packing) in [
            (
                "linux",
                "x86_64",
                "linux-x64/cli_linux_x64.tar.gz",
                Packing::TarGz,
            ),
            (
                "linux",
                "aarch64",
                "linux-arm/cli_linux_arm64.tar.gz",
                Packing::TarGz,
            ),
            (
                "macos",
                "x86_64",
                "darwin-x64/cli_mac_x64.tar.gz",
                Packing::TarGz,
            ),
            (
                "macos",
                "aarch64",
                "darwin-arm/cli_mac_arm64.tar.gz",
                Packing::TarGz,
            ),
            (
                "windows",
                "x86_64",
                "windows-x64/cli_windows_x64.exe",
                Packing::Plain,
            ),
            (
                "windows",
                "aarch64",
                "windows-arm/cli_windows_arm64.exe",
                Packing::Plain,
            ),
        ] {
            let r = release(&google, on(os, arch), true, None).expect("a release");
            assert_eq!(r.version, "9.9.9");
            assert_eq!(
                r.url,
                format!("{RELEASES}/9.9.9-4697710159331328/{file}"),
                "{os}"
            );
            assert_eq!(r.sum, Sum::Sha512("ab".repeat(64)));
            assert_eq!(r.packing, packing);
            let inner = (packing == Packing::TarGz).then_some("antigravity");
            assert_eq!(r.inner.as_deref(), inner);
        }
        // One that was named: the newest is not asked for.
        let mut google = google;
        google.texts.remove(&format!("{RELEASES}/latest"));
        let named = release(&google, on("linux", "x86_64"), true, Some("9.9.8"));
        assert_eq!(named.expect("a release").version, "9.9.8");
        for v in ["../../x", "latest", ""] {
            let bad = release(&google, on("linux", "x86_64"), true, Some(v));
            assert!(matches!(bad, Err(AgentError::Release(_))), "{v}");
        }
    }

    #[test]
    fn a_manifest_that_does_not_fit_is_refused() {
        let good = manifest("9.9.9");
        let read = |text: &str| release_from(text, "linux-x64", "9.9.9");
        assert!(read(&good).is_ok());
        let sum = "AB".repeat(64);
        let start = format!("{RELEASES}/9.9.9-");
        for (what, bad) in [
            ("no JSON", "<html>".to_owned()),
            ("another version", manifest("9.9.8")),
            (
                "another server",
                good.replace(&start, "https://example.com/9.9.9-"),
            ),
            (
                "another folder",
                good.replace(&start, &format!("{RELEASES}/../other/9.9.9-")),
            ),
            (
                "the same in other letters",
                good.replace(&start, &format!("{RELEASES}/%2e%2e/other/9.9.9-")),
            ),
            (
                "a name that only begins so",
                good.replace(&start, &format!("{RELEASES}-other/9.9.9-")),
            ),
            ("a short sum", good.replace(&sum, &"AB".repeat(32))),
            ("no hex digits", good.replace(&sum, &"xy".repeat(64))),
            ("no sum", good.replace("sha512", "sha256")),
        ] {
            let e = read(&bad).expect_err(what);
            assert!(matches!(e, AgentError::Release(_)), "{what}: {e}");
        }
        let e = release_from(&good, "linux-riscv", "9.9.9").expect_err("not there");
        assert!(matches!(e, AgentError::Unsupported(..)), "{e}");
    }

    #[test]
    fn glibc_decides_not_how_termos_was_built() {
        let google = Google::with(&manifest("9.9.9"));
        let static_build = Platform {
            musl: true,
            ..on("linux", "x86_64")
        };
        assert!(release(&google, static_build, true, None).is_ok());
        let e = release(&google, on("linux", "x86_64"), false, None).expect_err("none");
        assert!(matches!(e, AgentError::Unsupported(..)), "{e}");
        // Others have no such thing.
        assert!(release(&google, on("macos", "aarch64"), false, None).is_ok());
        for (os, arch) in [("android", "aarch64"), ("linux", "riscv64")] {
            assert_eq!(platform(on(os, arch), true), None, "{os}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn it_is_installed_as_agy() {
        use crate::cli_agents::{install, installed};
        use std::process::Command;
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(dir.path().join("antigravity"), "#!/bin/sh\necho fixture\n").expect("write");
        let archive = dir.path().join("cli.tar.gz");
        let tar = Command::new("tar")
            .arg("-czf")
            .arg(&archive)
            .arg("-C")
            .arg(dir.path())
            .arg("antigravity")
            .status();
        assert!(tar.expect("tar").success());
        let sum = crate::mise::hash_file::<sha2::Sha512>(&archive).expect("a sum");
        let mut google = Google::with(&manifest("9.9.9").replace(&"AB".repeat(64), &sum));
        google.file = std::fs::read(&archive).expect("read");
        let data = dir.path().join("data");
        let r = release(&google, on("linux", "x86_64"), true, None).expect("a release");
        let got = install(&google, &data, &r, &mut |_| {}).expect("installed");
        assert_eq!(got.path, data.join("agents/antigravity/9.9.9/agy"));
        assert_eq!(installed(&data, Tool::Antigravity), Some(got.clone()));
        let text = std::fs::read_to_string(&got.path).expect("read");
        assert!(text.contains("echo fixture"));
        // Something else than Google's sum says: nothing changes.
        google.file.push(b'x');
        let newer = Release {
            version: "9.9.10".into(),
            ..r
        };
        let e = install(&google, &data, &newer, &mut |_| {}).expect_err("refused");
        assert!(matches!(e, AgentError::Checksum { .. }), "{e}");
        // It is Google's, and cannot be unpacked: the disk is full, say. What
        // there is of it does not stay on it.
        google.file = b"half of an archive".to_vec();
        std::fs::write(&archive, &google.file).expect("write");
        let sum = crate::mise::hash_file::<sha2::Sha512>(&archive).expect("a sum");
        let newer = Release {
            sum: Sum::Sha512(sum),
            ..newer
        };
        install(&google, &data, &newer, &mut |_| {}).expect_err("not an archive");
        assert_eq!(installed(&data, Tool::Antigravity), Some(got));
        let there = std::fs::read_dir(data.join("agents/antigravity")).expect("read");
        let names: Vec<_> = there.flatten().map(|e| e.file_name()).collect();
        assert_eq!(names.len(), 2, "the version and its name: {names:?}");
    }

    #[test]
    fn the_editors_launcher_is_not_the_cli() {
        let dir = tempfile::tempdir().expect("tempdir");
        let is = |text: &[u8]| {
            let file = dir.path().join("agy");
            std::fs::write(&file, text).expect("write");
            is_the_editors(&file)
        };
        assert!(is(
            b"#!/usr/bin/env bash\nCLI=\"$DIR/out/cli.js\"\nELECTRON_RUN_AS_NODE=1 \"$ELECTRON\" \"$CLI\" \"$@\"\n"
        ));
        // Homebrew's starts the CLI.
        assert!(!is(
            b"#!/bin/bash\nAGY_CLI_DISABLE_AUTO_UPDATE=\"true\" exec \"/opt/homebrew/Caskroom/antigravity-cli/9.9.9/antigravity\" \"$@\"\n"
        ));
        assert!(!is(b"\x7fELF\x02\x01\x01"));
        assert!(!is_the_editors(&dir.path().join("none")));
    }

    #[test]
    fn what_login_status_says() {
        let line = |text: &str, ended| status(text, Some(ended)).line();
        assert_eq!(
            line("Signed in as you@example.com (Google AI Pro)\n", 0),
            "signed in: Google AI Pro · you@example.com"
        );
        for said in [
            "Signed in as you@example.com",
            "Signed in as: you@example.com\n",
        ] {
            assert_eq!(line(said, 0), "signed in: Google account · you@example.com");
        }
        for other in ["", "Alles gut.", "é", "Signed in as "] {
            assert_eq!(line(other, 0), "signed in: Google account", "{other}");
        }
        assert_eq!(line("Not signed in.", 1), "not signed in");
        assert_eq!(status("", Some(1)), AuthStatus::default());
        for (text, ended) in [
            ("Could not verify the sign-in: no network", Some(1)),
            ("flag provided but not defined: -status", Some(2)),
            ("", None),
        ] {
            let s = status(text, ended);
            assert_eq!((s.signed_in, s.method.as_str()), (false, "no answer"));
        }
        let s = status("signed in as \x1b[1myou\x07 (a\x1bb)", Some(0));
        assert!(!s.line().contains(char::is_control), "{:?}", s.line());
    }

    proptest::proptest! {
        /// A manifest with something else somewhere is refused or read, and
        /// what comes out of it is Google's address and a whole sum.
        #[test]
        fn any_manifest_and_any_answer_are_read(at in 0usize..2000, cut in 0usize..40, new in ".{0,12}") {
            let good = manifest("9.9.9");
            let from = good.floor_char_boundary(at.min(good.len()));
            let to = good.floor_char_boundary((from + cut).min(good.len()));
            let text = format!("{}{new}{}", &good[..from], &good[to..]);
            if let Ok(r) = release_from(&text, "linux-x64", "9.9.9") {
                assert!(r.url.starts_with(RELEASES) && r.sum.hex().len() == 128);
            }
            for said in [format!("Signed in as {new}"), format!("Signed in as {new} ({new})")] {
                assert!(!status(&said, Some(0)).line().contains(char::is_control));
            }
        }
    }
}
