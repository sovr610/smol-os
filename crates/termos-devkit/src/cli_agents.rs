// SPDX-License-Identifier: GPL-3.0-or-later
//! The coding CLIs that TermOS installs (M10d, D-084, D-094).
//!
//! Each vendor's official native binary, downloaded with the system's
//! `curl` (as mise is, D-053) and checked before it is kept:
//!
//! - **Claude Code** from Anthropic's release site: the channel's version
//!   (`stable`), then that release's `manifest.json`, which gives the
//!   SHA-256 of every platform's binary.
//! - **Codex CLI** from OpenAI's GitHub releases: the latest release's
//!   asset for this platform, with the SHA-256 digest GitHub publishes for
//!   it.
//! - **Gemini CLI** from Google's GitHub releases, in the same way (D-112).
//! - **Antigravity CLI** from Google's own server ([`crate::antigravity`]).
//!
//! They go to `<data>/agents/<name>/<version>/`, with a link in
//! `<data>/bin` (first on every pane's `PATH`), and are registered with
//! TermOS's MCP server (`termos mcp serve`).

use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::antigravity;
use crate::mise::{hash_file, sha256_file};

/// Anthropic's release site for Claude Code.
pub const CLAUDE_RELEASES: &str = "https://downloads.claude.ai/claude-code-releases";
/// OpenAI's latest Codex release, through GitHub's API.
pub const CODEX_LATEST: &str = "https://api.github.com/repos/openai/codex/releases/latest";
/// A tagged Codex release (`…/tags/rust-v0.46.0`).
pub const CODEX_TAGS: &str = "https://api.github.com/repos/openai/codex/releases/tags";
/// Gemini CLI's releases on GitHub (D-112).
pub const GEMINI_LATEST: &str =
    "https://api.github.com/repos/google-gemini/gemini-cli/releases/latest";
pub const GEMINI_TAGS: &str = "https://api.github.com/repos/google-gemini/gemini-cli/releases/tags";
/// The Node.js major version, from mise, that runs Gemini CLI (which needs
/// 20 or newer).
pub const GEMINI_NODE: &str = "node@22";

#[derive(Debug, thiserror::Error)]
pub enum AgentError {
    #[error("{0} is not offered for this computer ({1})")]
    Unsupported(&'static str, String),
    #[error("cannot download: {0}")]
    Fetch(String),
    #[error("the release information is not what TermOS expects: {0}")]
    Release(String),
    #[error(
        "the download does not match its checksum (expected {expected}, got {got}); nothing was installed"
    )]
    Checksum { expected: String, got: String },
    #[error("{0}")]
    Io(#[from] io::Error),
    #[error("{0}")]
    Setup(String),
}

/// The CLI agents TermOS installs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Tool {
    Claude,
    Codex,
    /// Gemini CLI (M11d, D-112): Google's JavaScript bundle, run by the
    /// Node.js mise installs.
    Gemini,
    /// Google's Antigravity CLI: only the user drives it (D-156).
    Antigravity,
}

impl Tool {
    /// What TermOS installs, in the order in which it looks for one to open
    /// by itself: who has another one is not sent to Google's terms.
    pub const ALL: [Tool; 4] = [Tool::Claude, Tool::Codex, Tool::Gemini, Tool::Antigravity];

    /// Those that can have several accounts, whose conversations TermOS finds
    /// and whose hooks it registers.
    pub const WITH_ACCOUNTS: [Tool; 3] = [Tool::Claude, Tool::Codex, Tool::Gemini];

    /// Whether only the user types into it and signs in there. TermOS opens
    /// it, and does nothing else with it.
    pub fn by_hand(self) -> bool {
        self == Tool::Antigravity
    }

    /// The name in commands (`termos agent install claude`).
    pub fn name(self) -> &'static str {
        match self {
            Tool::Claude => "claude",
            Tool::Codex => "codex",
            Tool::Gemini => "gemini",
            Tool::Antigravity => "antigravity",
        }
    }

    /// What one types in a shell to start it.
    pub fn command(self) -> &'static str {
        match self {
            Tool::Antigravity => "agy",
            _ => self.name(),
        }
    }

    pub fn title(self) -> &'static str {
        match self {
            Tool::Claude => "Claude Code",
            Tool::Codex => "Codex CLI",
            Tool::Gemini => "Gemini CLI",
            Tool::Antigravity => "Antigravity CLI",
        }
    }

    /// The program's file name: Gemini CLI's is TermOS's launcher, a
    /// script (`gemini.cmd` on Windows).
    pub fn program(self) -> String {
        match self {
            Tool::Gemini if cfg!(windows) => "gemini.cmd".to_owned(),
            Tool::Gemini => "gemini".to_owned(),
            _ => exe(self.command()),
        }
    }

    /// By its name, or by that of its program.
    pub fn from_name(name: &str) -> Option<Tool> {
        let mut all = Tool::ALL.into_iter();
        all.find(|t| t.name() == name || t.command() == name)
    }
}

fn exe(name: &str) -> String {
    if cfg!(windows) {
        format!("{name}.exe")
    } else {
        name.to_owned()
    }
}

/// The computer, as the vendors name it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Platform {
    /// `linux`, `macos` or `windows`.
    pub os: &'static str,
    /// `x86_64` or `aarch64`.
    pub arch: &'static str,
    /// A Linux without glibc (Alpine, TermOS's own images).
    pub musl: bool,
}

impl Platform {
    /// This computer.
    pub fn here() -> Platform {
        let musl = cfg!(target_env = "musl")
            || (cfg!(target_os = "linux")
                && std::fs::read_dir("/lib").is_ok_and(|d| {
                    d.flatten()
                        .any(|e| e.file_name().to_string_lossy().starts_with("ld-musl-"))
                }));
        Platform {
            os: std::env::consts::OS,
            arch: std::env::consts::ARCH,
            musl,
        }
    }

    pub(crate) fn describe(self) -> String {
        format!(
            "{} {}{}",
            self.os,
            self.arch,
            if self.musl { " (musl)" } else { "" }
        )
    }

    /// Claude Code's name for it (`linux-x64-musl`, `darwin-arm64`, …).
    pub fn claude(self) -> Option<String> {
        let arch = match self.arch {
            "x86_64" => "x64",
            "aarch64" => "arm64",
            _ => return None,
        };
        Some(match self.os {
            "linux" if self.musl => format!("linux-{arch}-musl"),
            "linux" => format!("linux-{arch}"),
            "macos" => format!("darwin-{arch}"),
            "windows" => format!("win32-{arch}"),
            _ => return None,
        })
    }

    /// Codex's target triple. Its Linux builds are static (musl): they
    /// run on glibc systems too.
    pub fn codex(self) -> Option<String> {
        let arch = match self.arch {
            "x86_64" | "aarch64" => self.arch,
            _ => return None,
        };
        Some(match self.os {
            "linux" => format!("{arch}-unknown-linux-musl"),
            "macos" => format!("{arch}-apple-darwin"),
            "windows" => format!("{arch}-pc-windows-msvc"),
            _ => return None,
        })
    }
}

/// How a release's file is packed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Packing {
    /// The program itself.
    Plain,
    TarGz,
    Zip,
}

/// What a download is checked against, in lowercase hex.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Sum {
    Sha256(String),
    Sha512(String),
}

impl Sum {
    pub(crate) fn sha256(hex: &str) -> Result<Self, AgentError> {
        check_hex(hex, 64).map(Self::Sha256)
    }

    pub(crate) fn sha512(hex: &str) -> Result<Self, AgentError> {
        check_hex(hex, 128).map(Self::Sha512)
    }

    pub fn hex(&self) -> &str {
        match self {
            Self::Sha256(hex) | Self::Sha512(hex) => hex,
        }
    }

    /// The same sum of `file`.
    fn of(&self, file: &Path) -> io::Result<String> {
        match self {
            Self::Sha256(_) => sha256_file(file),
            Self::Sha512(_) => hash_file::<sha2::Sha512>(file),
        }
    }
}

/// A release to install.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Release {
    pub tool: Tool,
    pub version: String,
    pub url: String,
    pub sum: Sum,
    pub packing: Packing,
    /// For an archive: the program's name in it (an archive can hold
    /// helper programs too).
    pub inner: Option<String>,
    /// A whole program folder, `bin/` and what goes with it, kept as it
    /// is: the program looks for its helpers beside itself.
    pub package: bool,
}

/// Downloads (the system's `curl`; fixtures in tests).
pub trait Fetch {
    /// The body of `url`.
    fn text(&self, url: &str) -> Result<String, AgentError>;
    /// Saves `url` to `dest`.
    fn file(&self, url: &str, dest: &Path) -> Result<(), AgentError>;
}

/// The system's `curl`, HTTPS only. A `GITHUB_TOKEN` in the environment is
/// sent to GitHub's API (more requests an hour), through curl's standard
/// input so other users cannot see it.
pub struct Curl;

impl Curl {
    fn run(url: &str, out: Option<&Path>) -> Result<Vec<u8>, AgentError> {
        let token = url
            .starts_with("https://api.github.com/")
            .then(|| std::env::var("GITHUB_TOKEN").or_else(|_| std::env::var("GH_TOKEN")))
            .and_then(Result::ok)
            .filter(|t| !t.is_empty());
        let mut cmd = Command::new(exe("curl"));
        cmd.args(["--fail", "--location", "--silent", "--show-error"])
            .args(["--proto", "=https", "--tlsv1.2", "--retry", "3"])
            .args(["--user-agent", "termos"]);
        if token.is_some() {
            cmd.args(["--header", "@-"]);
        }
        if let Some(dest) = out {
            cmd.arg("--output").arg(dest);
        }
        cmd.arg(url)
            .stdin(if token.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        // The images ship curl with mbedTLS (D-109); hosts have their own.
        let mut child = cmd.spawn().map_err(|e| {
            AgentError::Fetch(format!("cannot run curl ({e}); installing needs curl"))
        })?;
        if let (Some(t), Some(mut stdin)) = (token, child.stdin.take()) {
            use std::io::Write as _;
            let _ = writeln!(stdin, "Authorization: Bearer {t}");
        }
        let output = child
            .wait_with_output()
            .map_err(|e| AgentError::Fetch(format!("curl: {e}")))?;
        if !output.status.success() {
            let why = String::from_utf8_lossy(&output.stderr).trim().to_owned();
            return Err(AgentError::Fetch(format!("{url}: {why}")));
        }
        Ok(output.stdout)
    }
}

impl Fetch for Curl {
    fn text(&self, url: &str) -> Result<String, AgentError> {
        Curl::run(url, None).map(|b| String::from_utf8_lossy(&b).into_owned())
    }
    fn file(&self, url: &str, dest: &Path) -> Result<(), AgentError> {
        Curl::run(url, Some(dest)).map(|_| ())
    }
}

/// Claude Code's release for `platform`: `version`, or the `stable`
/// channel's.
pub fn claude_release(
    fetch: &dyn Fetch,
    platform: Platform,
    version: Option<&str>,
) -> Result<Release, AgentError> {
    let plat = platform
        .claude()
        .ok_or_else(|| AgentError::Unsupported("Claude Code", platform.describe()))?;
    let version = match version {
        Some(v) => v.to_owned(),
        None => fetch
            .text(&format!("{CLAUDE_RELEASES}/stable"))?
            .trim()
            .to_owned(),
    };
    check_version(&version)?;
    let manifest: Value =
        serde_json::from_str(&fetch.text(&format!("{CLAUDE_RELEASES}/{version}/manifest.json"))?)
            .map_err(|e| AgentError::Release(format!("manifest.json: {e}")))?;
    let sha256 = manifest
        .pointer(&format!("/platforms/{plat}/checksum"))
        .and_then(Value::as_str)
        .ok_or_else(|| {
            AgentError::Unsupported("Claude Code", format!("{plat}, not in the manifest"))
        })?;
    let sum = Sum::sha256(sha256)?;
    Ok(Release {
        tool: Tool::Claude,
        url: format!(
            "{CLAUDE_RELEASES}/{version}/{plat}/{}",
            if platform.os == "windows" {
                "claude.exe"
            } else {
                "claude"
            }
        ),
        version,
        sum,
        packing: Packing::Plain,
        inner: None,
        package: false,
    })
}

/// Codex CLI's release for `platform`: `version`, or the latest.
pub fn codex_release(
    fetch: &dyn Fetch,
    platform: Platform,
    version: Option<&str>,
) -> Result<Release, AgentError> {
    let triple = platform
        .codex()
        .ok_or_else(|| AgentError::Unsupported("Codex CLI", platform.describe()))?;
    let url = match version {
        Some(v) => {
            check_version(v)?;
            format!("{CODEX_TAGS}/rust-v{v}")
        }
        None => CODEX_LATEST.to_owned(),
    };
    let release: Value = serde_json::from_str(&fetch.text(&url)?)
        .map_err(|e| AgentError::Release(format!("the release: {e}")))?;
    let tag = release
        .get("tag_name")
        .and_then(Value::as_str)
        .ok_or_else(|| AgentError::Release("no tag_name".into()))?;
    let version = tag
        .trim_start_matches("rust-v")
        .trim_start_matches('v')
        .to_owned();
    check_version(&version)?;
    // The whole package, as OpenAI's own installer takes it (a `.tar.gz`
    // on Windows too), with the helpers Codex looks for beside itself
    // (D-132). Releases from before it: the CLI alone,
    // `codex-<triple>.tar.gz`, or `.zip` (Windows: the program inside is
    // `codex-<triple>.exe`); other programs in the release
    // (`codex-responses-api-proxy-…`) are not it.
    let package = format!("codex-package-{triple}.tar.gz");
    let mut wanted: Vec<(String, Packing)> = vec![(package.clone(), Packing::TarGz)];
    if platform.os == "windows" {
        wanted.extend([
            (format!("codex-{triple}.exe.zip"), Packing::Zip),
            (format!("codex-{triple}.zip"), Packing::Zip),
            (format!("codex-{triple}.exe.tar.gz"), Packing::TarGz),
        ]);
    } else {
        wanted.push((format!("codex-{triple}.tar.gz"), Packing::TarGz));
    }
    let assets = release
        .get("assets")
        .and_then(Value::as_array)
        .ok_or_else(|| AgentError::Release("no assets".into()))?;
    let (asset, packing) = wanted
        .iter()
        .find_map(|(name, packing)| {
            assets
                .iter()
                .find(|a| a.get("name").and_then(Value::as_str) == Some(name))
                .map(|a| (a, *packing))
        })
        .ok_or_else(|| {
            AgentError::Unsupported("Codex CLI", format!("{triple}, not in release {tag}"))
        })?;
    let whole = asset.get("name").and_then(Value::as_str) == Some(&package);
    let (url, sum) = github_download(asset)?;
    let exe = if platform.os == "windows" { ".exe" } else { "" };
    Ok(Release {
        tool: Tool::Codex,
        version,
        url,
        sum,
        packing,
        inner: Some(if whole {
            format!("codex{exe}")
        } else {
            format!("codex-{triple}{exe}")
        }),
        package: whole,
    })
}

/// A GitHub release asset's HTTPS download and the SHA-256 GitHub gives
/// for it (an asset without one is refused).
fn github_download(asset: &Value) -> Result<(String, Sum), AgentError> {
    let url = asset
        .get("browser_download_url")
        .and_then(Value::as_str)
        .filter(|u| u.starts_with("https://"))
        .ok_or_else(|| AgentError::Release("no download URL".into()))?
        .to_owned();
    let sha256 = asset
        .get("digest")
        .and_then(Value::as_str)
        .and_then(|d| d.strip_prefix("sha256:"))
        .ok_or_else(|| {
            AgentError::Release(format!(
                "GitHub gives no SHA-256 digest for {}; refusing an unchecked download",
                asset
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("the asset")
            ))
        })?;
    Ok((url, Sum::sha256(sha256)?))
}

/// Gemini CLI's release: its JavaScript bundle (`gemini-cli-bundle.zip`),
/// the same on every computer, which Node.js runs (D-112).
pub fn gemini_release(
    fetch: &dyn Fetch,
    platform: Platform,
    version: Option<&str>,
) -> Result<Release, AgentError> {
    if !matches!(platform.os, "linux" | "macos" | "windows")
        || !matches!(platform.arch, "x86_64" | "aarch64")
    {
        return Err(AgentError::Unsupported("Gemini CLI", platform.describe()));
    }
    let url = match version {
        Some(v) => {
            check_version(v)?;
            format!("{GEMINI_TAGS}/v{v}")
        }
        None => GEMINI_LATEST.to_owned(),
    };
    let release: Value = serde_json::from_str(&fetch.text(&url)?)
        .map_err(|e| AgentError::Release(format!("the release: {e}")))?;
    let tag = release
        .get("tag_name")
        .and_then(Value::as_str)
        .ok_or_else(|| AgentError::Release("no tag_name".into()))?;
    let version = tag.trim_start_matches('v').to_owned();
    check_version(&version)?;
    let asset = release
        .get("assets")
        .and_then(Value::as_array)
        .and_then(|a| {
            a.iter()
                .find(|a| a.get("name").and_then(Value::as_str) == Some("gemini-cli-bundle.zip"))
        })
        .ok_or_else(|| {
            AgentError::Release(format!("release {tag} has no gemini-cli-bundle.zip"))
        })?;
    let (url, sum) = github_download(asset)?;
    Ok(Release {
        tool: Tool::Gemini,
        version,
        url,
        sum,
        packing: Packing::Zip,
        inner: Some(GEMINI_SCRIPT.to_owned()),
        package: false,
    })
}

/// The bundle's entry point.
pub const GEMINI_SCRIPT: &str = "gemini.js";

/// TermOS's launcher for Gemini CLI: the Node.js mise installed, running
/// the bundle (paths quoted for the shell, or for `cmd`).
pub fn gemini_launcher(node: &Path, script: &Path) -> String {
    if cfg!(windows) {
        // Inside quotes only `%` is special to cmd (a user name may hold one).
        let q = |p: &Path| format!("\"{}\"", p.display().to_string().replace('%', "%%"));
        format!(
            "@echo off\r\nrem Gemini CLI, installed by TermOS: Node.js from mise runs its bundle.\r\n{} {} %*\r\n",
            q(node),
            q(script)
        )
    } else {
        let q = |p: &Path| format!("'{}'", p.display().to_string().replace('\'', "'\\''"));
        format!(
            "#!/bin/sh\n# Gemini CLI, installed by TermOS: Node.js from mise runs its bundle.\nexec {} {} \"$@\"\n",
            q(node),
            q(script)
        )
    }
}

/// A version is a plain name: it becomes part of URLs and a folder.
pub(crate) fn check_version(v: &str) -> Result<(), AgentError> {
    let plain = !v.is_empty()
        && v.len() <= 64
        && v.starts_with(|c: char| c.is_ascii_digit())
        && v.chars()
            .all(|c| c.is_ascii_alphanumeric() || ".-+".contains(c));
    if plain {
        Ok(())
    } else {
        Err(AgentError::Release(format!("version {v:?}")))
    }
}

fn check_hex(sha: &str, digits: usize) -> Result<String, AgentError> {
    if sha.len() == digits && sha.bytes().all(|b| b.is_ascii_hexdigit()) {
        Ok(sha.to_ascii_lowercase())
    } else {
        Err(AgentError::Release(format!("checksum {sha:?}")))
    }
}

/// `tool`'s release for this computer: `version`, or the newest.
pub fn release(
    fetch: &dyn Fetch,
    tool: Tool,
    platform: Platform,
    version: Option<&str>,
) -> Result<Release, AgentError> {
    match tool {
        Tool::Claude => claude_release(fetch, platform, version),
        Tool::Codex => codex_release(fetch, platform, version),
        Tool::Gemini => gemini_release(fetch, platform, version),
        Tool::Antigravity => {
            antigravity::release(fetch, platform, antigravity::has_glibc(), version)
        }
    }
}

/// The newest release of `tool` for this computer.
pub fn latest(fetch: &dyn Fetch, tool: Tool, platform: Platform) -> Result<Release, AgentError> {
    release(fetch, tool, platform, None)
}

/// Where TermOS keeps `tool`.
pub fn dir(data_dir: &Path, tool: Tool) -> PathBuf {
    data_dir.join("agents").join(tool.name())
}

/// The folder TermOS puts first on every pane's `PATH`, where its `tos`,
/// `claude` and `codex` are (links to `termos`, D-085, D-097).
pub fn bin_dir(data_dir: &Path) -> PathBuf {
    data_dir.join("bin")
}

/// An installed tool.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Installed {
    pub tool: Tool,
    pub version: String,
    /// The program.
    pub path: PathBuf,
}

/// What TermOS has installed of `tool`.
pub fn installed(data_dir: &Path, tool: Tool) -> Option<Installed> {
    let d = dir(data_dir, tool);
    let version = std::fs::read_to_string(d.join("current")).ok()?;
    let version = version.trim().to_owned();
    let path = program_in(&d.join(&version), tool)?;
    Some(Installed {
        tool,
        version,
        path,
    })
}

impl Installed {
    /// Whether it is `release`, as TermOS installs it now: a Codex without
    /// the rest of its package (TermOS before D-132) is not.
    pub fn is(&self, release: &Release) -> bool {
        self.version == release.version
            && (!release.package
                || self
                    .path
                    .parent()
                    .is_some_and(|d| d.file_name().is_some_and(|n| n == "bin")))
    }
}

/// The program in an installed version's folder: in a package's `bin`, or
/// at its top.
fn program_in(folder: &Path, tool: Tool) -> Option<PathBuf> {
    [
        folder.join("bin").join(tool.program()),
        folder.join(tool.program()),
    ]
    .into_iter()
    .find(|p| p.is_file())
}

/// Installs `release` (downloaded, checked, unpacked and made current).
/// Older versions are removed. TermOS's `claude` and `codex` in
/// `<data>/bin` are its own shims, which run the current version (D-097).
pub fn install(
    fetch: &dyn Fetch,
    data_dir: &Path,
    release: &Release,
    say: &mut dyn FnMut(&str),
) -> Result<Installed, AgentError> {
    install_with(fetch, data_dir, release, None, say)
}

/// [`install`], with the Node.js that runs Gemini CLI.
pub fn install_with(
    fetch: &dyn Fetch,
    data_dir: &Path,
    release: &Release,
    node: Option<&Path>,
    say: &mut dyn FnMut(&str),
) -> Result<Installed, AgentError> {
    let tool = release.tool;
    if tool == Tool::Gemini && node.is_none() {
        return Err(AgentError::Setup(
            "Gemini CLI needs Node.js (from mise)".into(),
        ));
    }
    let root = dir(data_dir, tool);
    std::fs::create_dir_all(&root)?;
    let work = root.join(format!(".{}.partial", release.version));
    let _ = std::fs::remove_dir_all(&work);
    let got = install_by_way_of(&work, fetch, &root, release, node, say);
    if got.is_err() {
        // It can be large, and the disk full.
        let _ = std::fs::remove_dir_all(&work);
    }
    got
}

/// [`install_with`], in the folder `work` first.
fn install_by_way_of(
    work: &Path,
    fetch: &dyn Fetch,
    root: &Path,
    release: &Release,
    node: Option<&Path>,
    say: &mut dyn FnMut(&str),
) -> Result<Installed, AgentError> {
    let tool = release.tool;
    std::fs::create_dir_all(work)?;
    let download = work.join("download");
    say(&format!(
        "downloading {} {}…",
        tool.title(),
        release.version
    ));
    fetch.file(&release.url, &download)?;
    let got = release.sum.of(&download)?;
    if got != release.sum.hex() {
        return Err(AgentError::Checksum {
            expected: release.sum.hex().to_owned(),
            got,
        });
    }
    say("checksum verified");
    let program = work.join(tool.program());
    let target = root.join(&release.version);
    match release.packing {
        Packing::Zip if tool == Tool::Gemini => {
            unpack_zip(&download, work)?;
            let _ = std::fs::remove_file(&download);
            let Some(script) = find_file(work, GEMINI_SCRIPT, 3) else {
                return Err(AgentError::Release(format!(
                    "the bundle has no {GEMINI_SCRIPT}; nothing was installed"
                )));
            };
            // Where it will be once the folder is in place.
            let relative = script.strip_prefix(work).unwrap_or(&script).to_owned();
            let node = node.unwrap_or(Path::new("node"));
            std::fs::write(&program, gemini_launcher(node, &target.join(relative)))?;
        }
        Packing::Plain => std::fs::rename(&download, &program)?,
        Packing::TarGz | Packing::Zip => {
            if release.packing == Packing::Zip {
                unpack_zip(&download, work)?;
            } else {
                unpack(&download, work)?;
            }
            let _ = std::fs::remove_file(&download);
            if release.package && !work.join("bin").join(tool.program()).is_file() {
                return Err(AgentError::Release(format!(
                    "the package has no bin/{}; nothing was installed",
                    tool.program()
                )));
            }
            // The program by its exact name; helpers beside it stay.
            let inner = release.inner.as_deref().unwrap_or(tool.command());
            let Some(found) = find_file(work, inner, 3) else {
                return Err(AgentError::Release(format!(
                    "the archive has no {inner}; nothing was installed"
                )));
            };
            if !release.package && found != program {
                std::fs::rename(&found, &program)?;
            }
        }
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let program = program_in(work, tool).unwrap_or(program);
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755))?;
    }
    let _ = std::fs::remove_dir_all(&target);
    std::fs::rename(work, &target)?;
    std::fs::write(root.join("current"), format!("{}\n", release.version))?;
    // Older versions go (one still running stays until next time).
    if let Ok(entries) = std::fs::read_dir(root) {
        for e in entries.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            if e.path().is_dir() && name != release.version && !name.starts_with('.') {
                let _ = std::fs::remove_dir_all(e.path());
            }
        }
    }
    let path = program_in(&target, tool).unwrap_or_else(|| target.join(tool.program()));
    Ok(Installed {
        tool,
        version: release.version.clone(),
        path,
    })
}

/// The file named `name` under `dir`, at most `depth` folders down.
fn find_file(dir: &Path, name: &str, depth: u32) -> Option<PathBuf> {
    let entries: Vec<PathBuf> = std::fs::read_dir(dir)
        .ok()?
        .flatten()
        .map(|e| e.path())
        .collect();
    entries
        .iter()
        .find(|p| p.is_file() && p.file_name().is_some_and(|n| n == name))
        .cloned()
        .or_else(|| {
            (depth > 0)
                .then(|| {
                    entries
                        .iter()
                        .filter(|p| p.is_dir())
                        .find_map(|d| find_file(d, name, depth - 1))
                })
                .flatten()
        })
}

/// Unpacks a zip file (names that would leave `into` are refused by the
/// `zip` crate).
fn unpack_zip(archive: &Path, into: &Path) -> Result<(), AgentError> {
    let file = std::fs::File::open(archive)?;
    let mut zip = zip::ZipArchive::new(file)
        .map_err(|e| AgentError::Setup(format!("cannot read the download: {e}")))?;
    zip.extract(into)
        .map_err(|e| AgentError::Setup(format!("cannot unpack the download: {e}")))
}

fn unpack(archive: &Path, into: &Path) -> Result<(), AgentError> {
    // `tar` reads both: GNU or BSD tar on Unix, bsdtar (which also reads
    // zip files) on Windows 10 and later.
    let status = Command::new(exe("tar"))
        .arg("-xf")
        .arg(archive)
        .arg("-C")
        .arg(into)
        .stdin(Stdio::null())
        .status()
        .map_err(|e| AgentError::Setup(format!("cannot run tar: {e}")))?;
    if status.success() {
        Ok(())
    } else {
        Err(AgentError::Setup(format!(
            "cannot unpack the download ({status})"
        )))
    }
}

/// Removes `tool`: its versions.
pub fn remove(data_dir: &Path, tool: Tool) -> io::Result<bool> {
    let root = dir(data_dir, tool);
    let had = root.exists();
    if had {
        gone(&root, 25)?;
    }
    Ok(had)
}

/// Removes `dir`. Windows keeps a program's file for a moment after it has
/// ended, and while a virus scanner looks at it: tried again, `tries` times,
/// 200 ms apart.
fn gone(dir: &Path, tries: usize) -> io::Result<()> {
    /// `ERROR_ACCESS_DENIED` and `ERROR_SHARING_VIOLATION`.
    const IN_USE: [Option<i32>; 2] = [Some(5), Some(32)];
    for left in (0..tries).rev() {
        match std::fs::remove_dir_all(dir) {
            Err(e) if cfg!(windows) && IN_USE.contains(&e.raw_os_error()) => {
                if left == 0 {
                    return Err(io::Error::new(
                        e.kind(),
                        format!(
                            "{} is still in use ({e}): close its windows, then try again",
                            dir.display()
                        ),
                    ));
                }
                std::thread::sleep(std::time::Duration::from_millis(200));
            }
            done => return done,
        }
    }
    Ok(())
}

/// The command lines that register `termos mcp serve` with `tool`, run
/// with the installed program (`claude mcp add`); `None` for tools set up
/// by editing their config ([`codex_config`]).
pub fn mcp_register(tool: Tool, program: &Path, termos: &Path) -> Option<Vec<Vec<String>>> {
    let p = program.display().to_string();
    let t = termos.display().to_string();
    match tool {
        Tool::Claude => Some(vec![
            // Replaced, so a moved termos is picked up.
            vec![
                p.clone(),
                "mcp".into(),
                "remove".into(),
                "--scope".into(),
                "user".into(),
                "termos".into(),
            ],
            vec![
                p,
                "mcp".into(),
                "add".into(),
                "--scope".into(),
                "user".into(),
                "termos".into(),
                "--".into(),
                t,
                "mcp".into(),
                "serve".into(),
            ],
        ]),
        // Through its own command: its file can hold comments, and keys of
        // other servers.
        Tool::Antigravity => Some(vec![
            vec![p.clone(), "mcp".into(), "remove".into(), "termos".into()],
            vec![
                p,
                "mcp".into(),
                "add".into(),
                "termos".into(),
                "--".into(),
                t,
                "mcp".into(),
                "serve".into(),
            ],
        ]),
        Tool::Codex | Tool::Gemini => None,
    }
}

/// The variable that keeps `tool` from updating itself: TermOS updates the
/// copy it has installed. Gemini CLI has a setting for it.
pub fn no_updates(tool: Tool) -> Option<(&'static str, &'static str)> {
    match tool {
        Tool::Claude => Some(("DISABLE_AUTOUPDATER", "1")),
        // Before 1.6.2 it knew no other word.
        Tool::Antigravity => Some(("AGY_CLI_DISABLE_AUTO_UPDATE", "true")),
        Tool::Codex | Tool::Gemini => None,
    }
}

/// What `termos mcp serve` needs from the agent's environment: the
/// server, session and pane (`$TERMOS`, `$TERMOS_PANE`) and TermOS's
/// folders.
pub const MCP_FORWARDED: &[&str] = &[
    "TERMOS",
    "TERMOS_PANE",
    "XDG_RUNTIME_DIR",
    "XDG_STATE_HOME",
    "XDG_CONFIG_HOME",
    "XDG_DATA_HOME",
];

/// How long Codex waits for one call. TermOS's own tools say themselves when
/// they have waited long enough, sooner than this; Codex's limit was once
/// shorter.
const CODEX_CALL_SECONDS: i64 = 600;

/// Codex's `config.toml` with `[mcp_servers.termos]` running
/// `termos mcp serve`. The rest of the file is kept as it is, and so is what
/// the user has set in that table: their limits, and what may run unasked.
/// What is right already is not written again: a note can stand beside it.
pub fn codex_config(existing: &str, termos: &Path) -> Result<String, AgentError> {
    use toml_edit::{Array, Item, Table, TableLike, Value, value};
    fn set(table: &mut dyn TableLike, key: &str, mut new: Value) {
        if let Some(old) = table.get(key).and_then(Item::as_value) {
            *new.decor_mut() = old.decor().clone();
        }
        table.insert(key, Item::Value(new));
    }
    let mut doc: toml_edit::DocumentMut = existing
        .parse()
        .map_err(|e| AgentError::Setup(format!("~/.codex/config.toml does not parse: {e}")))?;
    let not_a_table =
        |what: &str| AgentError::Setup(format!("`{what}` in ~/.codex/config.toml is not a table"));
    let servers = doc
        .entry("mcp_servers")
        .or_insert_with(|| {
            let mut t = Table::new();
            t.set_implicit(true);
            Item::Table(t)
        })
        .as_table_mut()
        .ok_or_else(|| not_a_table("mcp_servers"))?;
    let own = servers
        .entry("termos")
        .or_insert_with(|| Item::Table(Table::new()))
        .as_table_like_mut()
        .ok_or_else(|| not_a_table("mcp_servers.termos"))?;
    let program = termos.display().to_string();
    if own.get("command").and_then(Item::as_str) != Some(&program) {
        set(own, "command", program.into());
    }
    let args = own.get("args").and_then(Item::as_array);
    let args = args.into_iter().flatten().map(Value::as_str);
    if !args.eq([Some("mcp"), Some("serve")]) {
        set(own, "args", Array::from_iter(["mcp", "serve"]).into());
    }
    // Codex starts MCP servers with an emptied environment; these tell
    // `termos mcp serve` which TermOS, session and pane it serves. Two chats
    // with other values here get a server each.
    if !own.get("env_vars").is_some_and(Item::is_array) {
        own.insert("env_vars", value(Array::new()));
    }
    if let Some(vars) = own.get_mut("env_vars").and_then(Item::as_array_mut) {
        for v in MCP_FORWARDED {
            if !vars.iter().any(|had| had.as_str() == Some(v)) {
                vars.push(*v);
            }
        }
    }
    own.entry("tool_timeout_sec")
        .or_insert_with(|| value(CODEX_CALL_SECONDS));
    // Codex remembers the tool and not the command: "allow for this session"
    // would cover any other. So it asks each time, unless the user has said
    // how it asks for these tools.
    if own.get("default_tools_approval_mode").is_none() {
        let tools = own.entry("tools").or_insert_with(|| {
            let mut t = Table::new();
            t.set_implicit(true);
            Item::Table(t)
        });
        let run = tools
            .as_table_like_mut()
            .ok_or_else(|| not_a_table("mcp_servers.termos.tools"))?
            .entry("run_in_pane")
            .or_insert_with(|| Item::Table(Table::new()));
        run.as_table_like_mut()
            .ok_or_else(|| not_a_table("mcp_servers.termos.tools.run_in_pane"))?
            .entry("approval_mode")
            .or_insert_with(|| value("prompt"));
    }
    Ok(with_its_line_ends(existing, &doc))
}

/// `doc` as text. The parser makes all line ends `\n`; a file that had
/// Windows' keeps them.
pub(crate) fn with_its_line_ends(before: &str, doc: &toml_edit::DocumentMut) -> String {
    let text = doc.to_string();
    let breaks = before.matches('\n').count();
    if breaks > 0 && before.matches("\r\n").count() == breaks {
        text.replace("\r\n", "\n").replace('\n', "\r\n")
    } else {
        text
    }
}

/// Codex's settings folder: `$CODEX_HOME`, else `~/.codex`.
pub fn codex_home(get: &dyn Fn(&str) -> Option<String>, home: Option<&Path>) -> Option<PathBuf> {
    get("CODEX_HOME")
        .filter(|h| !h.is_empty())
        .map(PathBuf::from)
        .or_else(|| home.map(|h| h.join(".codex")))
}

/// Claude Code's settings file, which holds its user-scope MCP servers:
/// `$CLAUDE_CONFIG_DIR/.claude.json`, else `~/.claude.json`.
pub fn claude_settings(
    get: &dyn Fn(&str) -> Option<String>,
    home: Option<&Path>,
) -> Option<PathBuf> {
    get("CLAUDE_CONFIG_DIR")
        .filter(|h| !h.is_empty())
        .map(|d| PathBuf::from(d).join(".claude.json"))
        .or_else(|| home.map(|h| h.join(".claude.json")))
}

/// Whether TermOS's MCP server is registered in `tool`'s settings (the
/// file's text); only that one entry is looked at.
pub fn registered(tool: Tool, settings: &str) -> bool {
    match tool {
        Tool::Claude | Tool::Gemini | Tool::Antigravity => serde_json::from_str::<Value>(settings)
            .ok()
            .is_some_and(|v| v.pointer("/mcpServers/termos").is_some()),
        Tool::Codex => settings
            .parse::<toml_edit::DocumentMut>()
            .ok()
            .is_some_and(|d| d.get("mcp_servers").and_then(|s| s.get("termos")).is_some()),
    }
}

/// Gemini CLI's `settings.json` as an object (empty when there is none).
fn gemini_object(existing: &str) -> Result<serde_json::Map<String, Value>, AgentError> {
    if existing.trim().is_empty() {
        return Ok(serde_json::Map::new());
    }
    match serde_json::from_str::<Value>(existing) {
        Ok(Value::Object(m)) => Ok(m),
        _ => Err(AgentError::Setup(
            "Gemini CLI's settings.json does not parse as plain JSON (comments?); not changed"
                .into(),
        )),
    }
}

fn object_at<'a>(
    m: &'a mut serde_json::Map<String, Value>,
    key: &str,
) -> &'a mut serde_json::Map<String, Value> {
    let v = m
        .entry(key.to_owned())
        .or_insert_with(|| Value::Object(serde_json::Map::new()));
    if !v.is_object() {
        *v = Value::Object(serde_json::Map::new());
    }
    v.as_object_mut().expect("made an object above")
}

/// Gemini CLI's `settings.json` with `mcpServers.termos` running `termos
/// mcp serve` (the rest kept). With `managed` (TermOS's install), its own
/// updates and update notices are turned off: `termos agent update`
/// updates it.
pub fn gemini_settings(existing: &str, termos: &Path, managed: bool) -> Result<String, AgentError> {
    let mut m = gemini_object(existing)?;
    object_at(&mut m, "mcpServers").insert(
        "termos".into(),
        serde_json::json!({
            "command": termos.display().to_string(),
            "args": ["mcp", "serve"],
        }),
    );
    if managed {
        let general = object_at(&mut m, "general");
        general.insert("enableAutoUpdate".into(), Value::Bool(false));
        general.insert("enableAutoUpdateNotification".into(), Value::Bool(false));
    }
    serde_json::to_string_pretty(&Value::Object(m))
        .map(|t| t + "\n")
        .map_err(|e| AgentError::Setup(e.to_string()))
}

/// Gemini CLI's `settings.json` without `mcpServers.termos`.
pub fn gemini_settings_without(existing: &str) -> Result<String, AgentError> {
    let mut m = gemini_object(existing)?;
    if let Some(Value::Object(servers)) = m.get_mut("mcpServers") {
        servers.remove("termos");
    }
    serde_json::to_string_pretty(&Value::Object(m))
        .map(|t| t + "\n")
        .map_err(|e| AgentError::Setup(e.to_string()))
}

/// Gemini CLI's `settings.json` signing in with `kind` (`oauth-personal`:
/// a Google account; `gemini-api-key`: `GEMINI_API_KEY`), so it does not
/// ask which.
pub fn gemini_auth(existing: &str, kind: &str) -> Result<String, AgentError> {
    let mut m = gemini_object(existing)?;
    let security = object_at(&mut m, "security");
    object_at(security, "auth").insert("selectedType".into(), Value::String(kind.into()));
    serde_json::to_string_pretty(&Value::Object(m))
        .map(|t| t + "\n")
        .map_err(|e| AgentError::Setup(e.to_string()))
}

/// Codex's `config.toml` without `[mcp_servers.termos]`.
pub fn codex_config_without(existing: &str) -> Result<String, AgentError> {
    let mut doc: toml_edit::DocumentMut = existing
        .parse()
        .map_err(|e| AgentError::Setup(format!("~/.codex/config.toml does not parse: {e}")))?;
    if let Some(servers) = doc
        .get_mut("mcp_servers")
        .and_then(|s| s.as_table_like_mut())
    {
        servers.remove("termos");
    }
    Ok(with_its_line_ends(existing, &doc))
}

/// What marks TermOS's hooks in a CLI's settings (D-116).
const HOOK_MARK: &str = " agent event --cli ";

/// The first Claude Code with an `Interrupt` hook. An older one shows a
/// warning at every start for a hook it does not know.
const CLAUDE_INTERRUPT: (u32, u32, u32) = (2, 1, 335);

/// The first Claude Code that runs a hook's program itself, with its
/// arguments. An older one would run it without them.
const CLAUDE_ARGS: (u32, u32, u32) = (2, 1, 139);

/// How long a hook may take that hears of a request for a permission: the
/// user can answer that from TermOS. In seconds; both CLIs' own limit.
pub const ASKS_FOR: u64 = 600;

/// Tells such a hook that it has that long, in place of the event's JSON. A
/// CLI can still run the hook that an earlier TermOS registered, for a few
/// seconds: that one must not begin to wait. And an earlier TermOS can come
/// back (an update that is undone): it takes a word for JSON that is broken,
/// and does nothing. An unknown option would end it with an error, which
/// Codex takes for a no.
pub const WAITS: &str = "waits";

/// What everyone who reads a hooks file understands.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct HookForm {
    /// The `Interrupt` event of Claude Code.
    pub interrupt: bool,
    /// A program and its arguments, run without a shell. Without Git Bash
    /// PowerShell runs the hooks on Windows, and takes a path in quotes for a
    /// text: a hook whose path has a space in it never ran, and a request for
    /// a permission was denied for that.
    pub args: bool,
}

impl HookForm {
    /// For Claude Code `version` (`2.1.352`) and nobody else.
    pub fn of_claude(version: &str) -> Self {
        Self {
            interrupt: at_least(version, CLAUDE_INTERRUPT),
            args: cfg!(windows) && at_least(version, CLAUDE_ARGS),
        }
    }
}

/// The first Claude Code whose command sandbox TermOS counts on: it has the
/// fixes that protect a worktree's repository.
pub const CLAUDE_SANDBOX: (u32, u32, u32) = (2, 1, 325);

/// Whether Claude Code `version` has a command sandbox that holds in a
/// worktree.
pub fn has_command_sandbox(version: &str) -> bool {
    at_least(version, CLAUDE_SANDBOX)
}

/// The first Claude Code that TermOS runs in a sandbox of its own (D-159):
/// it saves its `.claude.json` in place where the file cannot be replaced,
/// as one that is mounted.
pub const CLAUDE_BOX: (u32, u32, u32) = (2, 1, 348);

/// Whether Claude Code `version` works in TermOS's sandbox.
pub fn fits_the_box(version: &str) -> bool {
    at_least(version, CLAUDE_BOX)
}

/// The version in what a CLI's `--version` prints: `2.1.352 (Claude Code)`,
/// `codex-cli 0.180.0`.
pub fn version_said(text: &str) -> Option<&str> {
    text.split_whitespace().find(|w| {
        let mut parts = w.split('.');
        let number = |p: Option<&str>| p.is_some_and(|p| p.parse::<u32>().is_ok());
        number(parts.next()) && number(parts.next())
    })
}

/// Runs `cmd` without input, for at most `limit`, and gives what it printed.
/// A CLI that waits for something (a prompt it cannot show) does not hold
/// TermOS up, nor does what it starts and leaves running with its output
/// open (an updater).
pub fn output_within(mut cmd: Command, limit: Duration) -> io::Result<Output> {
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let (stdout, stderr) = (reader(child.stdout.take()), reader(child.stderr.take()));
    let start = Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if start.elapsed() > limit {
            let _ = child.kill();
            let _ = child.wait();
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                format!("it did not finish within {} seconds", limit.as_secs()),
            ));
        }
        std::thread::sleep(Duration::from_millis(5));
    };
    Ok(Output {
        status,
        stdout: stdout(),
        stderr: stderr(),
    })
}

/// Reads `from` on a thread of its own. What is returned gives what there
/// was, once the program has ended: all of it, unless another one still has
/// it open.
fn reader(from: Option<impl io::Read + Send + 'static>) -> impl FnOnce() -> Vec<u8> {
    let kept = Arc::new(Mutex::new(Vec::new()));
    let into = Arc::downgrade(&kept);
    let (open, ended) = mpsc::channel::<()>();
    std::thread::spawn(move || {
        let _open = open;
        let Some(mut from) = from else { return };
        let mut part = [0; 8192];
        while let Ok(n @ 1..) = from.read(&mut part) {
            // Nobody waits for it any more.
            let Some(into) = into.upgrade() else { return };
            if let Ok(mut all) = into.lock() {
                all.extend_from_slice(&part[..n]);
            }
        }
    });
    move || {
        let _ = ended.recv_timeout(Duration::from_millis(500));
        kept.lock()
            .map(|mut all| std::mem::take(&mut *all))
            .unwrap_or_default()
    }
}

/// Whether `version` (`1.2.3`, or `1.2.3-x`) is `least` or newer.
pub fn at_least(version: &str, least: (u32, u32, u32)) -> bool {
    let mut parts = version
        .split(['.', '-', '+'])
        .map(|p| p.parse::<u32>().unwrap_or(0));
    let mut next = || parts.next().unwrap_or(0);
    (next(), next(), next()) >= least
}

/// The events TermOS's hooks listen to: a prompt for permission or a
/// question (needs you), the end of a turn (done), a prompt submitted
/// (working again), a turn the user stopped (where the CLI tells of it), and
/// the start and end of a conversation (for restoring it).
pub fn hook_events(tool: Tool, form: HookForm) -> Vec<&'static str> {
    let mut events = base_hook_events(tool).to_vec();
    if form.interrupt && tool == Tool::Claude {
        events.push("Interrupt");
    }
    events
}

fn base_hook_events(tool: Tool) -> &'static [&'static str] {
    match tool {
        Tool::Claude => &[
            "SessionStart",
            "SessionEnd",
            "UserPromptSubmit",
            "PermissionRequest",
            "Notification",
            "Stop",
            "StopFailure",
        ],
        // One that does not know `Interrupt` says nothing about it.
        Tool::Codex => &[
            "SessionStart",
            "SessionEnd",
            "UserPromptSubmit",
            "PermissionRequest",
            "Stop",
            "Interrupt",
        ],
        Tool::Gemini => &[
            "SessionStart",
            "SessionEnd",
            "BeforeAgent",
            "Notification",
            "AfterAgent",
        ],
        // It says itself how it stands (OSC 7501).
        Tool::Antigravity => &[],
    }
}

/// The file the hooks go in, in the account's folder: Claude Code's and
/// Gemini CLI's `settings.json`, Codex's `hooks.json`.
pub fn hooks_file(tool: Tool) -> &'static str {
    match tool {
        Tool::Codex | Tool::Antigravity => "hooks.json",
        Tool::Claude | Tool::Gemini => "settings.json",
    }
}

/// The programs that TermOS's hooks in a hooks file (its text) run, however old
/// they are.
pub fn hook_programs(existing: &str) -> Vec<PathBuf> {
    let read = serde_json::from_str::<Value>(existing).ok();
    let hooks = read.as_ref().and_then(|v| v.get("hooks")?.as_object());
    let groups = hooks.into_iter().flat_map(|h| h.values());
    let groups = groups.filter_map(Value::as_array).flatten();
    let all = groups.filter_map(|g| g.get("hooks")?.as_array()).flatten();
    all.filter(|h| is_ours(h))
        .filter_map(|h| h.get("command")?.as_str())
        .map(|c| c.split_once(HOOK_MARK).map_or(c, |(program, _)| program))
        .map(|program| PathBuf::from(program.trim_matches('"')))
        .collect()
}

/// The command a hook runs: `termos agent event --cli claude`.
pub fn hook_command(termos: &Path, tool: Tool) -> String {
    // Forward slashes on Windows: Claude Code runs hooks in Git Bash,
    // which would read backslashes as escapes; cmd and PowerShell take
    // either.
    let path = termos.display().to_string();
    let path = if cfg!(windows) {
        path.replace('\\', "/")
    } else {
        path
    };
    // Quoted only when it must be: PowerShell would take a quoted path
    // as a string, not a command.
    let plain = path
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || "/\\:._-+".contains(c));
    let program = if plain { path } else { format!("\"{path}\"") };
    format!("{program}{HOOK_MARK}{}", tool.name())
}

/// A settings object (empty when there is none).
fn json_object(existing: &str, what: &str) -> Result<serde_json::Map<String, Value>, AgentError> {
    if existing.trim().is_empty() {
        return Ok(serde_json::Map::new());
    }
    match serde_json::from_str::<Value>(existing) {
        Ok(Value::Object(m)) => Ok(m),
        _ => Err(AgentError::Setup(format!(
            "{what} does not parse as plain JSON (comments?); not changed"
        ))),
    }
}

/// Whether a hook in a CLI's settings is TermOS's, in either form.
fn is_ours(hook: &Value) -> bool {
    let command = hook.get("command").and_then(Value::as_str);
    let args = hook.get("args").and_then(Value::as_array);
    let args: Vec<&str> = args
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    command.is_some_and(|c| format!("{c} {} ", args.join(" ")).contains(HOOK_MARK))
}

/// Takes TermOS's hooks out of an event's list, leaving others'.
fn strip_event(groups: &mut Value) {
    let Value::Array(list) = groups else {
        return;
    };
    // Codex knows the hooks that the user trusts by their places: only a group
    // that was TermOS's goes.
    list.retain_mut(|group| {
        let Some(Value::Array(inner)) = group.get_mut("hooks") else {
            return true;
        };
        let before = inner.len();
        inner.retain(|h| !is_ours(h));
        inner.len() == before || !inner.is_empty()
    });
}

fn without_empty(hooks: &mut serde_json::Map<String, Value>) {
    hooks.retain(|_, v| v.as_array().is_none_or(|l| !l.is_empty()));
}

/// Puts TermOS's hook into an event's list: where the older one is, else at
/// the end. Codex knows a hook that the user trusts by its place, so no other
/// one may move.
fn put_hook(list: &mut Vec<Value>, hook: Value) {
    let mut hook = Some(hook);
    for group in list.iter_mut() {
        if let Some(Value::Array(inner)) = group.get_mut("hooks") {
            inner.retain_mut(|h| {
                if !is_ours(h) {
                    return true;
                }
                hook.take().map(|new| *h = new).is_some()
            });
        }
    }
    if let Some(hook) = hook {
        list.push(serde_json::json!({ "hooks": [hook] }));
    }
}

/// TermOS's hook for `event`.
fn hook_for(termos: &Path, tool: Tool, event: &str, form: HookForm) -> Value {
    let asks = event == "PermissionRequest" && tool != Tool::Gemini;
    let waits = asks.then_some(WAITS);
    let mut hook = if form.args && tool == Tool::Claude {
        let args: Vec<&str> = ["agent", "event", "--cli", tool.name()]
            .into_iter()
            .chain(waits)
            .collect();
        serde_json::json!({
            "type": "command",
            "command": termos.display().to_string(),
            "args": args,
        })
    } else {
        let mut command = hook_command(termos, tool);
        if let Some(waits) = waits {
            command = format!("{command} {waits}");
        }
        serde_json::json!({ "type": "command", "command": command })
    };
    // Claude Code and Codex count seconds; TermOS answers at once, but for
    // what the user is asked. Codex allows its SessionEnd hooks 3 s, and warns
    // about more.
    match tool {
        Tool::Claude if asks => {
            hook["timeout"] = Value::from(ASKS_FOR);
            // On Windows without Git Bash a hook that fails denies the
            // request. An older Claude Code does not mind the word.
            hook["onFailure"] = Value::from("continue");
        }
        Tool::Claude => hook["timeout"] = Value::from(10),
        Tool::Codex if asks => {
            hook["timeout"] = Value::from(ASKS_FOR);
            // Its window says so while its own question waits.
            hook["statusMessage"] = Value::from("asking you in TermOS");
        }
        Tool::Codex => hook["timeout"] = Value::from(3),
        Tool::Gemini | Tool::Antigravity => {}
    }
    hook
}

fn pretty(m: serde_json::Map<String, Value>) -> Result<String, AgentError> {
    serde_json::to_string_pretty(&Value::Object(m))
        .map(|t| t + "\n")
        .map_err(|e| AgentError::Setup(e.to_string()))
}

/// `tool`'s hooks file (its text) with TermOS's hooks running `termos`
/// (older ones replaced; everything else kept).
pub fn with_hooks(
    tool: Tool,
    existing: &str,
    termos: &Path,
    form: HookForm,
) -> Result<String, AgentError> {
    let mut m = json_object(existing, hooks_file(tool))?;
    let hooks = object_at(&mut m, "hooks");
    let events = hook_events(tool, form);
    for (event, groups) in hooks.iter_mut() {
        if !events.contains(&event.as_str()) {
            strip_event(groups);
        }
    }
    without_empty(hooks);
    for event in events {
        let list = hooks
            .entry(event.to_owned())
            .or_insert_with(|| Value::Array(Vec::new()));
        if !list.is_array() {
            *list = Value::Array(Vec::new());
        }
        if let Value::Array(l) = list {
            put_hook(l, hook_for(termos, tool, event, form));
        }
    }
    pretty(m)
}

/// `tool`'s hooks file without TermOS's hooks.
pub fn without_hooks(tool: Tool, existing: &str) -> Result<String, AgentError> {
    let mut m = json_object(existing, hooks_file(tool))?;
    if let Some(Value::Object(hooks)) = m.get_mut("hooks") {
        hooks.values_mut().for_each(strip_event);
        without_empty(hooks);
        if hooks.is_empty() {
            m.remove("hooks");
        }
    }
    pretty(m)
}

/// Whether TermOS's hooks are in a hooks file (its text) just as
/// [`with_hooks`] writes them: another program, time limit or form is not the
/// same.
pub fn hooks_registered(tool: Tool, existing: &str, termos: &Path, form: HookForm) -> bool {
    let read = |text: &str| serde_json::from_str::<Value>(text).ok();
    let now = read(existing);
    let wanted = with_hooks(tool, existing, termos, form);
    now.is_some() && now == wanted.ok().as_deref().and_then(read)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    #[cfg(unix)]
    #[test]
    fn a_cli_that_hangs_or_leaves_something_running_is_not_waited_for() {
        let run = |line: &str, millis: u64| {
            let mut c = Command::new("sh");
            c.args(["-c", line]);
            output_within(c, Duration::from_millis(millis))
        };
        let start = Instant::now();
        let err = run("exec sleep 30", 200).expect_err("gave up");
        assert!(err.to_string().contains("did not finish"), "{err}");
        // More than a pipe holds.
        let out = run("head -c 300000 /dev/zero; echo no >&2; exit 3", 10_000).expect("ran");
        assert_eq!((out.stdout.len(), out.status.code()), (300_000, Some(3)));
        assert_eq!(out.stderr, b"no\n");
        let out = run("echo done; sleep 20 & echo $! >&2", 10_000).expect("ran");
        let pid = String::from_utf8_lossy(&out.stderr).trim().to_owned();
        let _ = Command::new("kill").arg(pid).status();
        assert_eq!(out.stdout, b"done\n");
        assert!(start.elapsed() < Duration::from_secs(10));
    }

    /// Recorded release data and downloads.
    struct Fixture {
        texts: BTreeMap<String, String>,
        files: BTreeMap<String, Vec<u8>>,
        asked: Mutex<Vec<String>>,
    }

    impl Fetch for Fixture {
        fn text(&self, url: &str) -> Result<String, AgentError> {
            self.asked.lock().expect("asked").push(url.to_owned());
            self.texts
                .get(url)
                .cloned()
                .ok_or_else(|| AgentError::Fetch(format!("{url}: 404")))
        }
        fn file(&self, url: &str, dest: &Path) -> Result<(), AgentError> {
            self.asked.lock().expect("asked").push(url.to_owned());
            let body = self
                .files
                .get(url)
                .ok_or_else(|| AgentError::Fetch(format!("{url}: 404")))?;
            std::fs::write(dest, body).map_err(AgentError::Io)
        }
    }

    fn sha(bytes: &[u8]) -> String {
        use sha2::{Digest, Sha256};
        Sha256::digest(bytes)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect()
    }

    const LINUX: Platform = Platform {
        os: "linux",
        arch: "x86_64",
        musl: false,
    };

    #[test]
    fn each_cli_is_known_by_its_name_and_its_program() {
        for tool in Tool::ALL {
            assert_eq!(Tool::from_name(tool.name()), Some(tool));
            assert_eq!(Tool::from_name(tool.command()), Some(tool));
            assert!(tool.program().starts_with(tool.command()), "{tool:?}");
        }
        assert_eq!(Tool::from_name("agy"), Some(Tool::Antigravity));
        assert_eq!(Tool::Antigravity.name(), "antigravity");
        assert_eq!(dir(Path::new("d"), Tool::Antigravity).file_name(), {
            Some("antigravity".as_ref())
        });
        // Which has an account, hooks and conversations TermOS knows of, and
        // which only the user drives.
        for tool in Tool::ALL {
            assert_ne!(Tool::WITH_ACCOUNTS.contains(&tool), tool.by_hand());
            assert_eq!(hook_events(tool, HookForm::default()).is_empty(), {
                tool.by_hand()
            });
        }
        assert_eq!(
            no_updates(Tool::Antigravity),
            Some(("AGY_CLI_DISABLE_AUTO_UPDATE", "true"))
        );
        assert_eq!(no_updates(Tool::Codex), None);
    }

    #[test]
    fn platforms_are_named_as_each_vendor_names_them() {
        let p = |os, arch, musl| Platform { os, arch, musl };
        assert_eq!(
            p("linux", "x86_64", false).claude().as_deref(),
            Some("linux-x64")
        );
        assert_eq!(
            p("linux", "aarch64", true).claude().as_deref(),
            Some("linux-arm64-musl")
        );
        assert_eq!(
            p("macos", "aarch64", false).claude().as_deref(),
            Some("darwin-arm64")
        );
        assert_eq!(
            p("windows", "x86_64", false).claude().as_deref(),
            Some("win32-x64")
        );
        assert_eq!(p("linux", "riscv64", false).claude(), None);
        assert_eq!(
            p("linux", "x86_64", false).codex().as_deref(),
            Some("x86_64-unknown-linux-musl"),
            "static builds run on glibc too"
        );
        assert_eq!(
            p("macos", "x86_64", false).codex().as_deref(),
            Some("x86_64-apple-darwin")
        );
        assert_eq!(
            p("windows", "aarch64", false).codex().as_deref(),
            Some("aarch64-pc-windows-msvc")
        );
        assert_eq!(Tool::from_name("codex"), Some(Tool::Codex));
        assert_eq!(Tool::from_name("gemini"), Some(Tool::Gemini));
        assert_eq!(Tool::from_name("aider"), None);
    }

    /// A zip of `files` (name, contents).
    #[cfg(unix)]
    fn zip_of(files: &[(&str, &[u8])]) -> Vec<u8> {
        use std::io::Write as _;
        let mut out = std::io::Cursor::new(Vec::new());
        {
            let mut z = zip::ZipWriter::new(&mut out);
            for (name, body) in files {
                z.start_file(*name, zip::write::SimpleFileOptions::default())
                    .expect("start");
                z.write_all(body).expect("write");
            }
            z.finish().expect("finish");
        }
        out.into_inner()
    }

    #[cfg(unix)]
    #[test]
    fn gemini_is_its_bundle_run_by_node() {
        let dir = tempfile::tempdir().expect("tempdir");
        let bytes = zip_of(&[
            ("bundle/gemini.js", b"console.log('fixture')\n"),
            ("bundle/policies/read-only.toml", b"x\n"),
        ]);
        let url = "https://github.com/google-gemini/gemini-cli/releases/download/v0.67.0/gemini-cli-bundle.zip";
        let release_json = |digest: Option<String>| {
            let mut asset = serde_json::json!({
                "name": "gemini-cli-bundle.zip",
                "browser_download_url": url,
            });
            if let Some(d) = digest {
                asset["digest"] = serde_json::Value::String(d);
            }
            serde_json::json!({"tag_name": "v0.67.0", "assets": [asset]}).to_string()
        };
        let f = Fixture {
            texts: BTreeMap::from([(
                GEMINI_LATEST.to_owned(),
                release_json(Some(format!("sha256:{}", sha(&bytes)))),
            )]),
            files: BTreeMap::from([(url.to_owned(), bytes.clone())]),
            asked: Mutex::default(),
        };
        let r = latest(&f, Tool::Gemini, LINUX).expect("release");
        assert_eq!((r.version.as_str(), r.packing), ("0.67.0", Packing::Zip));
        let data = dir.path().join("data");
        // No Node.js: nothing is installed.
        assert!(install(&f, &data, &r, &mut |_| {}).is_err());
        // A stand-in Node.js that says what it was asked to run.
        let node = dir.path().join("node it");
        std::fs::write(&node, b"#!/bin/sh\necho \"node $*\"\n").expect("write");
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&node, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        }
        let got = install_with(&f, &data, &r, Some(&node), &mut |_| {}).expect("installed");
        assert!(got.path.ends_with("0.67.0/gemini"));
        assert_eq!(
            installed(&data, Tool::Gemini).map(|i| i.version).as_deref(),
            Some("0.67.0")
        );
        let script = dir
            .path()
            .join("data/agents/gemini/0.67.0/bundle/gemini.js");
        assert!(
            script.is_file()
                && dir
                    .path()
                    .join("data/agents/gemini/0.67.0/bundle/policies/read-only.toml")
                    .is_file()
        );
        let out = (0..50)
            .find_map(
                |_| match Command::new(&got.path).arg("--version").output() {
                    Err(e) if e.kind() == io::ErrorKind::ExecutableFileBusy => {
                        std::thread::sleep(std::time::Duration::from_millis(20));
                        None
                    }
                    other => Some(other),
                },
            )
            .expect("settled")
            .expect("runs");
        assert_eq!(
            String::from_utf8_lossy(&out.stdout).trim(),
            format!("node {} --version", script.display())
        );
        // A bundle without its digest is refused.
        let f = Fixture {
            texts: BTreeMap::from([(GEMINI_LATEST.to_owned(), release_json(None))]),
            files: BTreeMap::new(),
            asked: Mutex::default(),
        };
        let err = latest(&f, Tool::Gemini, LINUX).expect_err("no digest");
        assert!(err.to_string().contains("no SHA-256"), "{err}");
    }

    #[test]
    fn gemini_settings_get_termos_and_their_sign_in_method() {
        let before = r#"{"theme":"Dracula","mcpServers":{"mine":{"command":"x"}}}"#;
        let after = gemini_settings(before, Path::new("/t/termos"), true).expect("edit");
        let v: Value = serde_json::from_str(&after).expect("json");
        assert_eq!(v["theme"], "Dracula");
        assert_eq!(v["mcpServers"]["mine"]["command"], "x");
        assert_eq!(v["mcpServers"]["termos"]["command"], "/t/termos");
        assert_eq!(
            v["mcpServers"]["termos"]["args"],
            serde_json::json!(["mcp", "serve"])
        );
        assert_eq!(v["general"]["enableAutoUpdate"], false);
        assert!(registered(Tool::Gemini, &after));
        let removed = gemini_settings_without(&after).expect("remove");
        assert!(!registered(Tool::Gemini, &removed));
        assert!(removed.contains("mine"));
        let keyed = gemini_auth("", "gemini-api-key").expect("auth");
        assert!(
            keyed.contains("\"selectedType\": \"gemini-api-key\""),
            "{keyed}"
        );
        assert!(gemini_settings("// a comment\n{}", Path::new("/t"), false).is_err());
        let launcher = gemini_launcher(Path::new("/n/o'de%x"), Path::new("/b/gemini.js"));
        if cfg!(windows) {
            assert!(
                launcher.contains("\"/n/o'de%%x\" \"/b/gemini.js\" %*"),
                "{launcher}"
            );
        } else {
            assert!(
                launcher.contains("exec '/n/o'\\''de%x' '/b/gemini.js' \"$@\""),
                "{launcher}"
            );
        }
    }

    fn claude_fixture(binary: &[u8], checksum: &str) -> Fixture {
        let manifest = serde_json::json!({
            "version": "9.9.9",
            "platforms": {
                "linux-x64": { "checksum": checksum, "size": binary.len() },
                "darwin-arm64": { "checksum": "0".repeat(64), "size": 1 },
            }
        });
        Fixture {
            texts: BTreeMap::from([
                (format!("{CLAUDE_RELEASES}/stable"), "9.9.9\n".to_owned()),
                (
                    format!("{CLAUDE_RELEASES}/9.9.9/manifest.json"),
                    manifest.to_string(),
                ),
            ]),
            files: BTreeMap::from([(
                format!("{CLAUDE_RELEASES}/9.9.9/linux-x64/claude"),
                binary.to_vec(),
            )]),
            asked: Mutex::default(),
        }
    }

    #[test]
    fn claude_installs_from_the_manifest_and_is_removed() {
        let dir = tempfile::tempdir().expect("tempdir");
        let binary = b"#!/bin/sh\necho 9.9.9 (Claude Code)\n";
        let f = claude_fixture(binary, &sha(binary));
        let release = latest(&f, Tool::Claude, LINUX).expect("release");
        assert_eq!(release.version, "9.9.9");
        assert_eq!(
            release.url,
            format!("{CLAUDE_RELEASES}/9.9.9/linux-x64/claude")
        );
        let mut said = Vec::new();
        let got =
            install(&f, dir.path(), &release, &mut |s| said.push(s.to_owned())).expect("installed");
        assert_eq!(std::fs::read(&got.path).expect("read"), binary);
        assert_eq!(installed(dir.path(), Tool::Claude), Some(got.clone()));
        assert!(said.iter().any(|s| s == "checksum verified"));
        // Another platform is not in this manifest's fixture download.
        let mac = Platform {
            os: "macos",
            arch: "aarch64",
            musl: false,
        };
        assert!(latest(&f, Tool::Claude, mac).is_ok());
        let musl = Platform {
            musl: true,
            ..LINUX
        };
        assert!(matches!(
            latest(&f, Tool::Claude, musl),
            Err(AgentError::Unsupported(..))
        ));
        assert!(remove(dir.path(), Tool::Claude).expect("removed"));
        assert_eq!(installed(dir.path(), Tool::Claude), None);
        assert!(!dir.path().join("agents/claude").exists());
    }

    #[test]
    fn a_bad_checksum_installs_nothing() {
        let dir = tempfile::tempdir().expect("tempdir");
        let f = claude_fixture(b"tampered", &sha(b"the real one"));
        let release = latest(&f, Tool::Claude, LINUX).expect("release");
        let err = install(&f, dir.path(), &release, &mut |_| {}).expect_err("refused");
        assert!(matches!(err, AgentError::Checksum { .. }), "{err}");
        assert_eq!(installed(dir.path(), Tool::Claude), None);
        assert!(!dir.path().join("agents/claude/9.9.9").exists());
        // A manifest that is not JSON, a version that is not one.
        let mut bad = claude_fixture(b"x", &sha(b"x"));
        bad.texts
            .insert(format!("{CLAUDE_RELEASES}/stable"), "<html>".to_owned());
        assert!(matches!(
            latest(&bad, Tool::Claude, LINUX),
            Err(AgentError::Release(_))
        ));
        // A version asked for: no channel, and only plain names.
        let f = claude_fixture(b"x", &sha(b"x"));
        let r = super::release(&f, Tool::Claude, LINUX, Some("9.9.9")).expect("pinned");
        assert_eq!(r.version, "9.9.9");
        assert!(
            !f.asked
                .lock()
                .expect("asked")
                .iter()
                .any(|u| u.ends_with("/stable"))
        );
        for v in ["../../etc", "latest", "", "9.9.9/linux-x64"] {
            assert!(
                super::release(&f, Tool::Claude, LINUX, Some(v)).is_err(),
                "{v}"
            );
        }
    }

    fn codex_release_json(name: &str, digest: Option<&str>) -> String {
        let mut asset = serde_json::json!({
            "name": name,
            "browser_download_url": format!("https://github.com/openai/codex/releases/download/rust-v0.166.0/{name}"),
        });
        if let Some(d) = digest {
            asset["digest"] = Value::from(d);
        }
        serde_json::json!({
            "tag_name": "rust-v0.166.0",
            "assets": [
                {
                    "name": "codex-responses-api-proxy-x86_64-unknown-linux-musl.tar.gz",
                    "browser_download_url": "https://github.com/x",
                    "digest": format!("sha256:{}", "1".repeat(64)),
                },
                asset,
            ]
        })
        .to_string()
    }

    #[test]
    fn codex_comes_from_the_github_release_with_its_digest() {
        let f = Fixture {
            texts: BTreeMap::from([(
                CODEX_LATEST.to_owned(),
                codex_release_json(
                    "codex-x86_64-unknown-linux-musl.tar.gz",
                    Some(&format!("sha256:{}", "A".repeat(64))),
                ),
            )]),
            files: BTreeMap::new(),
            asked: Mutex::default(),
        };
        let r = latest(&f, Tool::Codex, LINUX).expect("release");
        assert_eq!(r.version, "0.166.0");
        assert_eq!(r.packing, Packing::TarGz);
        assert_eq!(r.sum, Sum::Sha256("a".repeat(64)));
        assert!(r.url.ends_with("/codex-x86_64-unknown-linux-musl.tar.gz"));
        // A version asked for is looked up by its tag.
        let err = super::release(&f, Tool::Codex, LINUX, Some("0.1.0")).expect_err("not recorded");
        assert!(err.to_string().contains("tags/rust-v0.1.0"), "{err}");
        // No digest: no unchecked download.
        let f = Fixture {
            texts: BTreeMap::from([(
                CODEX_LATEST.to_owned(),
                codex_release_json("codex-x86_64-unknown-linux-musl.tar.gz", None),
            )]),
            files: BTreeMap::new(),
            asked: Mutex::default(),
        };
        let err = latest(&f, Tool::Codex, LINUX).expect_err("refused");
        assert!(err.to_string().contains("no SHA-256"), "{err}");
    }

    #[cfg(unix)]
    #[test]
    fn codex_is_unpacked_from_its_archive() {
        let dir = tempfile::tempdir().expect("tempdir");
        let src = dir.path().join("src");
        std::fs::create_dir_all(&src).expect("mkdir");
        // A helper program that sorts first must not be taken for it.
        std::fs::write(src.join("codex-a-helper"), b"#!/bin/sh\necho helper\n").expect("write");
        std::fs::write(
            src.join("codex-x86_64-unknown-linux-musl"),
            b"#!/bin/sh\necho codex-cli 0.166.0\n",
        )
        .expect("write");
        let archive = dir.path().join("codex.tar.gz");
        let ok = Command::new("tar")
            .arg("-czf")
            .arg(&archive)
            .arg("-C")
            .arg(&src)
            .args(["codex-a-helper", "codex-x86_64-unknown-linux-musl"])
            .status()
            .expect("tar");
        assert!(ok.success());
        let bytes = std::fs::read(&archive).expect("read");
        let name = "codex-x86_64-unknown-linux-musl.tar.gz";
        let release_json = codex_release_json(name, Some(&format!("sha256:{}", sha(&bytes))));
        let url = format!("https://github.com/openai/codex/releases/download/rust-v0.166.0/{name}");
        let f = Fixture {
            texts: BTreeMap::from([(CODEX_LATEST.to_owned(), release_json)]),
            files: BTreeMap::from([(url, bytes)]),
            asked: Mutex::default(),
        };
        let data = dir.path().join("data");
        let r = latest(&f, Tool::Codex, LINUX).expect("release");
        let got = install(&f, &data, &r, &mut |_| {}).expect("installed");
        assert!(got.path.ends_with("0.166.0/codex"));
        // Just written: briefly "busy" to run while another test thread
        // forks; only that is retried.
        let out = (0..50)
            .find_map(|_| match Command::new(&got.path).output() {
                Err(e) if e.kind() == io::ErrorKind::ExecutableFileBusy => {
                    std::thread::sleep(std::time::Duration::from_millis(20));
                    None
                }
                other => Some(other),
            })
            .expect("settled")
            .expect("runs");
        assert_eq!(String::from_utf8_lossy(&out.stdout), "codex-cli 0.166.0\n");
    }

    /// OpenAI's package: the program in `bin/`, its helpers beside it, all
    /// where they were.
    #[cfg(unix)]
    #[test]
    fn codexs_package_keeps_its_folders() {
        let dir = tempfile::tempdir().expect("tempdir");
        let src = dir.path().join("src");
        std::fs::create_dir_all(src.join("bin")).expect("mkdir");
        std::fs::write(src.join("codex-package.json"), b"{}").expect("write");
        std::fs::write(src.join("bin/codex"), b"#!/bin/sh\n").expect("write");
        std::fs::write(src.join("bin/codex-code-mode-host"), b"x").expect("write");
        let archive = dir.path().join("codex.tar.gz");
        let pack = |files: &[&str]| {
            let ok = Command::new("tar")
                .arg("-czf")
                .arg(&archive)
                .arg("-C")
                .arg(&src)
                .args(files)
                .status()
                .expect("tar");
            assert!(ok.success());
            std::fs::read(&archive).expect("read")
        };
        let name = "codex-package-x86_64-unknown-linux-musl.tar.gz";
        let fixture = |bytes: Vec<u8>| {
            let url =
                format!("https://github.com/openai/codex/releases/download/rust-v0.166.0/{name}");
            Fixture {
                texts: BTreeMap::from([(
                    CODEX_LATEST.to_owned(),
                    codex_release_json(name, Some(&format!("sha256:{}", sha(&bytes)))),
                )]),
                files: BTreeMap::from([(url, bytes)]),
                asked: Mutex::default(),
            }
        };
        let data = dir.path().join("data");
        // One without the program where it belongs is refused.
        let f = fixture(pack(&["codex-package.json"]));
        let r = latest(&f, Tool::Codex, LINUX).expect("release");
        assert!(r.package);
        assert!(install(&f, &data, &r, &mut |_| {}).is_err());
        assert!(installed(&data, Tool::Codex).is_none());

        let f = fixture(pack(&["codex-package.json", "bin"]));
        let r = latest(&f, Tool::Codex, LINUX).expect("release");
        // The same version, installed as the program alone, is replaced.
        let bare = super::dir(&data, Tool::Codex);
        std::fs::create_dir_all(bare.join("0.166.0")).expect("mkdir");
        std::fs::write(bare.join("0.166.0").join(Tool::Codex.program()), b"x").expect("write");
        std::fs::write(bare.join("current"), "0.166.0\n").expect("write");
        assert!(!installed(&data, Tool::Codex).expect("installed").is(&r));
        let got = install(&f, &data, &r, &mut |_| {}).expect("installed");
        assert!(got.is(&r));
        assert!(got.path.ends_with("0.166.0/bin/codex"));
        assert_eq!(installed(&data, Tool::Codex), Some(got.clone()));
        let folder = got.path.ancestors().nth(2).expect("the version's folder");
        assert!(folder.join("codex-package.json").is_file());
        assert!(folder.join("bin/codex-code-mode-host").is_file());
    }

    /// Codex gives chats with the same values of these one server between
    /// them, and a server without them the environment of nobody. Without
    /// the pane, one agent would act as another.
    #[test]
    fn codex_hands_on_whose_server_it_is() {
        let after = codex_config("", Path::new("/t")).expect("made");
        let doc: toml_edit::DocumentMut = after.parse().expect("parses");
        let vars = doc["mcp_servers"]["termos"]["env_vars"].as_array();
        let vars: Vec<&str> = vars
            .into_iter()
            .flatten()
            .filter_map(|v| v.as_str())
            .collect();
        for needed in ["TERMOS", "TERMOS_PANE"] {
            assert!(vars.contains(&needed), "{after}");
        }
    }

    /// What the user has set in TermOS's own table is theirs.
    #[test]
    fn codex_keeps_the_users_settings_for_termos() {
        let before = "[mcp_servers.termos]\ncommand = \"/old/termos\"\nargs = [\"mcp\", \"serve\"]\n\
            env_vars = [\"TERMOS\", \"MY_OWN\", { name = \"FAR\", source = \"remote\" }]\n\
            # not longer than this\ntool_timeout_sec = 90\nenabled = false\n\n\
            [mcp_servers.termos.tools.read_pane]\napproval_mode = \"approve\"\n\n\
            [mcp_servers.termos.tools.run_in_pane]\noutput_token_limit = 900\n";
        let after = codex_config(before, Path::new("/new/termos")).expect("edited");
        for kept in [
            "command = \"/new/termos\"",
            "\"MY_OWN\"",
            "{ name = \"FAR\", source = \"remote\" }",
            "# not longer than this\ntool_timeout_sec = 90",
            "enabled = false",
            "[mcp_servers.termos.tools.read_pane]\napproval_mode = \"approve\"",
            "output_token_limit = 900\napproval_mode = \"prompt\"",
        ] {
            assert!(after.contains(kept), "{kept}: {after}");
        }
        assert_eq!(after.matches("TERMOS_PANE").count(), 1, "{after}");
        assert_eq!(after.matches("\"TERMOS\"").count(), 1, "{after}");
        // What they said about this tool, or about all of them, stands.
        for said in [
            "[mcp_servers.termos.tools.run_in_pane]\napproval_mode = \"approve\"\n",
            "[mcp_servers.termos]\ndefault_tools_approval_mode = \"approve\"\n",
            "[mcp_servers]\ntermos = { tools = { run_in_pane = { approval_mode = \"auto\" } } }\n",
        ] {
            let after = codex_config(said, Path::new("/t")).expect("edited");
            assert!(!after.contains("prompt"), "{after}");
            assert!(after.contains("TERMOS_PANE"), "{after}");
            after.parse::<toml_edit::DocumentMut>().expect("parses");
        }
        assert!(codex_config("[mcp_servers]\ntermos = 3\n", Path::new("/t")).is_err());
    }

    /// A Codex window brings the table up to date each time it opens: the
    /// user's notes and line ends are there afterwards.
    #[test]
    fn codex_keeps_the_notes_in_its_settings() {
        let before = "[mcp_servers.termos] # by TermOS\ncommand = '/t' # the program\n\
            args = [\n  \"mcp\", # a\n  \"serve\",\n]\n\
            env_vars = [\n  # mine\n  \"MY_OWN\",\n  \"TERMOS\", # its socket\n]\n";
        let after = codex_config(before, Path::new("/t")).expect("edited");
        let (own, vars) = before.split_once("env_vars").expect("both");
        assert!(after.starts_with(own), "{after}");
        for note in ["# mine\n  \"MY_OWN\"", "# its socket"] {
            assert!(vars.contains(note) && after.contains(note), "{after}");
        }
        assert_eq!(after.matches("\"TERMOS\"").count(), 1, "{after}");
        assert!(after.contains("\"TERMOS_PANE\""), "{after}");
        assert_eq!(codex_config(&after, Path::new("/t")).expect("again"), after);
        let moved = codex_config(&after, Path::new("/new")).expect("edited");
        assert_eq!(moved, after.replace("'/t'", "\"/new\""));

        let windows = after.replace('\n', "\r\n");
        assert_eq!(
            codex_config(&windows, Path::new("/new")).expect("edited"),
            moved.replace('\n', "\r\n")
        );
        let left = codex_config_without("a = 1\r\n[mcp_servers.termos]\r\nb = 2\r\n");
        assert_eq!(left.expect("removed"), "a = 1\r\n");
    }

    #[test]
    fn mcp_registration() {
        let termos = Path::new("/opt/termos/termos");
        let lines = mcp_register(Tool::Claude, Path::new("/d/claude"), termos).expect("claude");
        assert_eq!(
            lines[1].join(" "),
            "/d/claude mcp add --scope user termos -- /opt/termos/termos mcp serve"
        );
        assert!(mcp_register(Tool::Codex, Path::new("/d/codex"), termos).is_none());
        let lines = mcp_register(Tool::Antigravity, Path::new("/d/agy"), termos);
        let lines: Vec<String> = lines.expect("lines").iter().map(|l| l.join(" ")).collect();
        assert_eq!(
            lines,
            [
                "/d/agy mcp remove termos",
                "/d/agy mcp add termos -- /opt/termos/termos mcp serve"
            ]
        );
        let before = "# my settings\nmodel = \"fixture-model\"\n\n[mcp_servers.other]\ncommand = \"other\"\n";
        let after = codex_config(before, termos).expect("edited");
        assert!(
            after.starts_with("# my settings\nmodel = \"fixture-model\""),
            "{after}"
        );
        assert!(after.contains("[mcp_servers.other]"));
        assert!(after.contains("[mcp_servers.termos]\ncommand = \"/opt/termos/termos\"\nargs = [\"mcp\", \"serve\"]\nenv_vars = [\"TERMOS\", \"TERMOS_PANE\""), "{after}");
        assert!(after.contains("\ntool_timeout_sec = 600\n\n[mcp_servers.termos.tools.run_in_pane]\napproval_mode = \"prompt\"\n"), "{after}");
        // Again: the same, not twice.
        assert_eq!(codex_config(&after, termos).expect("edited"), after);
        assert!(codex_config("not = [toml", termos).is_err());
        assert!(registered(Tool::Codex, &after));
        let removed = codex_config_without(&after).expect("removed");
        assert!(!registered(Tool::Codex, &removed));
        assert!(removed.contains("[mcp_servers.other]"), "{removed}");
        assert!(registered(
            Tool::Claude,
            r#"{"numStartups": 3, "mcpServers": {"termos": {"type": "stdio", "command": "/t"}}}"#
        ));
        assert!(!registered(Tool::Claude, r#"{"mcpServers": {}}"#));
        assert!(!registered(Tool::Claude, "not json"));
        let env = |k: &str| (k == "CODEX_HOME").then(|| "/c".to_owned());
        assert_eq!(
            codex_home(&env, Some(Path::new("/h"))),
            Some(PathBuf::from("/c"))
        );
        assert_eq!(
            claude_settings(&env, Some(Path::new("/h"))),
            Some(PathBuf::from("/h/.claude.json"))
        );
    }

    #[test]
    fn hooks_are_added_replaced_and_removed() {
        let termos = Path::new("/opt/termos/termos");
        let none = HookForm::default();
        let interrupt = HookForm {
            interrupt: true,
            args: false,
        };
        let before = r#"{"theme":"dark","hooks":{"Stop":[{"hooks":[{"type":"command","command":"say done"}]}]}}"#;
        let after = with_hooks(Tool::Claude, before, termos, none).expect("adds");
        let v: Value = serde_json::from_str(&after).expect("json");
        assert_eq!(v["theme"], "dark");
        // The user's own Stop hook stays, beside TermOS's.
        let stop = v["hooks"]["Stop"].as_array().expect("list");
        assert_eq!(stop.len(), 2);
        assert_eq!(stop[0]["hooks"][0]["command"], "say done");
        assert_eq!(
            stop[1]["hooks"][0]["command"],
            "/opt/termos/termos agent event --cli claude"
        );
        assert_eq!(stop[1]["hooks"][0]["timeout"], 10);
        assert!(hooks_registered(Tool::Claude, &after, termos, none));
        assert!(!hooks_registered(
            Tool::Claude,
            &after,
            Path::new("/elsewhere/termos"),
            none
        ));
        // A Claude Code that has `Interrupt` gets it; with one that does
        // not know it around, it goes again.
        assert!(!hooks_registered(Tool::Claude, &after, termos, interrupt));
        let newer = with_hooks(Tool::Claude, &after, termos, interrupt).expect("adds");
        assert!(newer.contains("Interrupt"));
        assert!(hooks_registered(Tool::Claude, &newer, termos, interrupt));
        assert!(!hooks_registered(Tool::Claude, &newer, termos, none));
        assert!(HookForm::of_claude("2.1.352").interrupt);
        assert_eq!(HookForm::of_claude("2.1.138"), none);
        assert_eq!(HookForm::of_claude("2.1.139").args, cfg!(windows));
        assert!(at_least("0.156.0-alpha.2", (0, 156, 0)) && !at_least("0.99", (0, 156, 0)));
        assert!(has_command_sandbox("2.1.325") && !has_command_sandbox("2.1.324"));
        assert_eq!(version_said("2.1.358 (Claude Code)\n"), Some("2.1.358"));
        assert_eq!(version_said("codex-cli 0.180.0"), Some("0.180.0"));
        assert_eq!(version_said("command not found"), None);
        // Again (TermOS moved): replaced, not doubled.
        let moved =
            with_hooks(Tool::Claude, &after, Path::new("/new place/termos"), none).expect("adds");
        let v: Value = serde_json::from_str(&moved).expect("json");
        assert_eq!(v["hooks"]["Stop"].as_array().map(Vec::len), Some(2));
        assert_eq!(
            v["hooks"]["PermissionRequest"][0]["hooks"][0]["command"],
            "\"/new place/termos\" agent event --cli claude waits"
        );
        // Removed: only the user's hook is left.
        let removed = without_hooks(Tool::Claude, &moved).expect("removes");
        let v: Value = serde_json::from_str(&removed).expect("json");
        assert_eq!(
            v["hooks"],
            serde_json::json!({"Stop":[{"hooks":[{"type":"command","command":"say done"}]}]})
        );
        // From nothing, and back to nothing.
        let fresh = with_hooks(Tool::Gemini, "", termos, interrupt).expect("adds");
        assert!(!fresh.contains("Interrupt"));
        let v: Value = serde_json::from_str(&fresh).expect("json");
        assert!(
            v["hooks"]["AfterAgent"][0]["hooks"][0]
                .get("timeout")
                .is_none()
        );
        assert_eq!(
            without_hooks(Tool::Gemini, &fresh).expect("removes"),
            "{}\n"
        );
        assert!(with_hooks(Tool::Codex, "// comment\n{}", termos, none).is_err());
        assert_eq!(hooks_file(Tool::Codex), "hooks.json");
    }

    /// A request for a permission may wait for the user, everything else is
    /// quick; and no failure of TermOS's is an answer.
    #[test]
    fn the_hook_that_asks_may_wait() {
        let termos = Path::new("/opt/termos/termos");
        for (tool, others) in [(Tool::Claude, 10), (Tool::Codex, 3)] {
            let text = with_hooks(tool, "", termos, HookForm::default()).expect("adds");
            let v: Value = serde_json::from_str(&text).expect("json");
            for (event, groups) in v["hooks"].as_object().expect("events") {
                let hook = &groups[0]["hooks"][0];
                let asks = event == "PermissionRequest";
                let limit = if asks { 600 } else { others };
                assert_eq!(hook["timeout"], limit, "{event}");
                let continues = hook["onFailure"] == "continue";
                assert_eq!(continues, asks && tool == Tool::Claude, "{event}");
                // Only a hook that has the time is told so.
                let command = hook["command"].as_str().expect("a command");
                assert_eq!(command.ends_with(" waits"), asks, "{event}");
                let says = hook.get("statusMessage").is_some();
                assert_eq!(says, asks && tool == Tool::Codex, "{event}");
            }
            // What an earlier TermOS wrote is not the same, and is changed.
            let old = text
                .replace(" waits", "")
                .replace("\"timeout\": 600", &format!("\"timeout\": {others}"))
                .replace("\"onFailure\": \"continue\",", "");
            assert_ne!(old, text);
            assert!(hook_programs(&old).iter().all(|p| p == termos));
            assert!(!hooks_registered(tool, &old, termos, HookForm::default()));
            let mended = with_hooks(tool, &old, termos, HookForm::default()).expect("adds");
            assert_eq!(mended, text);
        }
        let codex = with_hooks(Tool::Codex, "", termos, HookForm::default()).expect("adds");
        assert!(codex.contains("\"Interrupt\""), "a turn stopped with Esc");
        let theirs = r#"{"hooks":{"Stop":[{"hooks":[{"type":"command","command":"say done"}]}]}}"#;
        for none in [theirs, "", "// no JSON"] {
            assert!(hook_programs(none).is_empty(), "{none}");
        }
    }

    /// Codex keeps the user's trust by a hook's event and place: the user's
    /// own hooks stay where they are when TermOS's changes.
    #[test]
    fn a_hook_is_replaced_in_its_place() {
        let termos = Path::new("/opt/termos/termos");
        let mark = "/old/termos agent event --cli codex";
        let theirs = |name: &str| serde_json::json!({ "type": "command", "command": name });
        let ours = serde_json::json!({ "type": "command", "command": mark, "timeout": 3 });
        let before = serde_json::json!({ "hooks": {
            "PermissionRequest": [
                { "hooks": [theirs("first")] },
                { "hooks": [theirs("second"), ours, theirs("third")] },
                { "hooks": [ours] },
                { "matcher": "Bash", "hooks": [theirs("last")] },
            ],
            "PreToolUse": [{ "hooks": [theirs("other")] }],
        }});
        let after = with_hooks(
            Tool::Codex,
            &before.to_string(),
            termos,
            HookForm::default(),
        );
        let after: Value = serde_json::from_str(&after.expect("adds")).expect("json");
        let place = |v: &Value, name: &str| {
            let groups = v["hooks"]["PermissionRequest"].as_array().expect("groups");
            groups.iter().enumerate().find_map(|(g, group)| {
                let hooks = group["hooks"].as_array()?;
                let at = hooks.iter().position(|h| h["command"] == name)?;
                Some((g, at))
            })
        };
        for name in ["first", "second", "third", "last"] {
            assert_eq!(place(&before, name), place(&after, name), "{name}");
        }
        let new = "/opt/termos/termos agent event --cli codex waits";
        assert_eq!(place(&after, new), Some((1, 1)));
        assert_eq!(place(&after, mark), None, "the second one of ours is gone");
        assert_eq!(after["hooks"]["PreToolUse"], before["hooks"]["PreToolUse"]);
        let text = after.to_string();
        assert!(hooks_registered(
            Tool::Codex,
            &text,
            termos,
            HookForm::default()
        ));
        let gone = without_hooks(Tool::Codex, &text).expect("removes");
        assert!(!gone.contains("agent event") && gone.contains("last"));
        // An empty group of the user's holds a place as well.
        let empty = serde_json::json!({ "hooks": {
            "PreToolUse": [{ "hooks": [] }, { "hooks": [theirs("other")] }],
        }});
        let empty_too = with_hooks(Tool::Codex, &empty.to_string(), termos, HookForm::default());
        let empty_too: Value = serde_json::from_str(&empty_too.expect("adds")).expect("json");
        assert_eq!(
            empty_too["hooks"]["PreToolUse"],
            empty["hooks"]["PreToolUse"]
        );
    }

    /// Without a shell nothing has to be quoted. TermOS knows its hook in
    /// both forms.
    #[test]
    fn a_hook_can_name_its_program_and_arguments() {
        let termos = Path::new("C:/Users/Jo Doe/termos.exe");
        let args = HookForm {
            interrupt: true,
            args: true,
        };
        let shell = with_hooks(Tool::Claude, "", termos, HookForm::default()).expect("adds");
        assert!(shell.contains("\\\"C:/Users/Jo Doe/termos.exe\\\" agent event"));
        let text = with_hooks(Tool::Claude, &shell, termos, args).expect("adds");
        let v: Value = serde_json::from_str(&text).expect("json");
        let groups = v["hooks"]["PermissionRequest"].as_array().expect("groups");
        assert_eq!(groups.len(), 1, "in the place of the other form");
        let hook = &groups[0]["hooks"][0];
        assert_eq!(hook["command"], "C:/Users/Jo Doe/termos.exe");
        assert_eq!(
            hook["args"],
            serde_json::json!(["agent", "event", "--cli", "claude", "waits"])
        );
        let stop = &v["hooks"]["Stop"][0]["hooks"][0]["args"];
        assert_eq!(
            *stop,
            serde_json::json!(["agent", "event", "--cli", "claude"])
        );
        assert!(hooks_registered(Tool::Claude, &text, termos, args));
        for text in [&shell, &text] {
            assert!(hook_programs(text).iter().all(|p| p == termos), "{text}");
        }
        assert!(!hooks_registered(
            Tool::Claude,
            &text,
            termos,
            HookForm::default()
        ));
        assert_eq!(without_hooks(Tool::Claude, &text).expect("removes"), "{}\n");
        // Codex and Gemini CLI know no such form.
        let codex = with_hooks(Tool::Codex, "", termos, args).expect("adds");
        assert!(!codex.contains("\"args\""));
    }

    /// Windows does not remove a file that somebody has open. This one is let
    /// go after a moment, as a program's is that has just ended.
    #[cfg(windows)]
    #[test]
    fn what_was_in_use_until_now_is_removed() {
        use std::os::windows::fs::OpenOptionsExt as _;
        let data = tempfile::tempdir().expect("tempdir");
        let root = dir(data.path(), Tool::Antigravity);
        std::fs::create_dir_all(&root).expect("mkdir");
        let file = root.join("agy.exe");
        std::fs::write(&file, "x").expect("write");
        let open = |f: &Path| {
            let mut o = std::fs::OpenOptions::new();
            o.read(true).share_mode(0).open(f).expect("open")
        };
        let held = open(&file);
        let e = gone(&root, 2).expect_err("in use");
        assert!(e.to_string().contains("still in use"), "{e}");
        std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(500));
            drop(held);
        });
        assert!(remove(data.path(), Tool::Antigravity).expect("removed"));
        assert!(!root.exists());
    }
}
