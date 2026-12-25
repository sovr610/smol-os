// SPDX-License-Identifier: GPL-3.0-or-later
//! A Claude Code plugin with the language servers TermOS installed (D-134).
//!
//! Claude Code's own language plugins look for other programs, on `PATH`,
//! where TermOS does not put its servers (D-054). This one starts them with
//! the commands Neovim and Helix use, so Claude Code sees type errors after
//! its edits. It is loaded for one window at a time (`--plugin-dir`), and
//! only where the user said so: servers run a project's build scripts.
//!
//! The servers are in the manifest (`lspServers`). Each is a strict object
//! there: a key Claude Code does not know stops the whole plugin.

use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::{Map, Value, json};

use crate::editor::Resolved;

/// The plugin's name, as `/plugin` shows it.
const NAME: &str = "termos-language-servers";

/// How long a server may take to start (Java's reads the whole project).
const START_MS: u64 = 120_000;

/// The files a server gets, and what LSP calls their language, by Neovim's
/// file types.
fn extensions(server: &Resolved) -> Vec<(&'static str, &'static str)> {
    let mut out: Vec<(&str, &str)> = Vec::new();
    for ft in &server.filetypes {
        let more: &[(&str, &str)] = match ft.as_str() {
            "rust" => &[(".rs", "rust")],
            "c" => &[(".c", "c"), (".h", "c")],
            "cpp" => &[
                (".cpp", "cpp"),
                (".cc", "cpp"),
                (".cxx", "cpp"),
                (".hpp", "cpp"),
                (".hh", "cpp"),
            ],
            "zig" => &[(".zig", "zig")],
            "go" => &[(".go", "go")],
            "python" => &[(".py", "python"), (".pyi", "python")],
            "java" => &[(".java", "java")],
            "kotlin" => &[(".kt", "kotlin"), (".kts", "kotlin")],
            "cs" => &[(".cs", "csharp")],
            "javascript" => &[
                (".js", "javascript"),
                (".mjs", "javascript"),
                (".cjs", "javascript"),
            ],
            "javascriptreact" => &[(".jsx", "javascriptreact")],
            "typescript" => &[
                (".ts", "typescript"),
                (".mts", "typescript"),
                (".cts", "typescript"),
            ],
            "typescriptreact" => &[(".tsx", "typescriptreact")],
            // One language, two servers.
            "html" if server.name != "cssls" => &[(".html", "html")],
            "css" if server.name != "html" => &[(".css", "css")],
            "scss" if server.name != "html" => &[(".scss", "scss")],
            "lua" => &[(".lua", "lua")],
            "sh" => &[(".sh", "shellscript")],
            "bash" => &[(".bash", "shellscript")],
            _ => &[],
        };
        out.extend(more);
    }
    out
}

/// Whether `dir` is in a project of the server's (one of its root markers
/// is there or above, up to the repository's top).
fn in_project(server: &Resolved, dir: &Path) -> bool {
    for d in dir.ancestors() {
        if server.root_markers.iter().any(|m| d.join(m).exists()) {
            return true;
        }
        if d.join(".git").exists() {
            break;
        }
    }
    false
}

/// The servers for `dir`: one for each kind of file, the first that has
/// it. Of those that share files, Deno's in a Deno project, else Node's.
pub fn servers_for<'a>(all: &'a [Resolved], dir: &Path) -> Vec<&'a Resolved> {
    let deno = all.iter().any(|s| s.name == "denols" && in_project(s, dir));
    let mut taken: Vec<&str> = Vec::new();
    all.iter()
        .filter(|s| !s.needs_root || in_project(s, dir))
        .filter(|s| !(deno && s.name == "vtsls"))
        .filter(|s| {
            // Claude Code takes no program with a space in its path, unless
            // it starts with `/`.
            s.cmd
                .first()
                .is_some_and(|c| c.starts_with('/') || !c.contains(' '))
        })
        .filter(|s| {
            let new: Vec<&str> = extensions(s)
                .into_iter()
                .map(|(e, _)| e)
                .filter(|e| !taken.contains(e))
                .collect();
            taken.extend(&new);
            !new.is_empty()
        })
        .collect()
}

/// The plugin's manifest.
fn manifest(servers: &[&Resolved]) -> Value {
    let mut taken: Vec<&str> = Vec::new();
    let mut list = Map::new();
    for s in servers {
        let Some((program, args)) = s.cmd.split_first() else {
            continue;
        };
        let mut files = Map::new();
        for (ext, language) in extensions(s) {
            if !taken.contains(&ext) {
                taken.push(ext);
                files.insert(ext.to_owned(), Value::from(language));
            }
        }
        list.insert(
            s.name.clone(),
            json!({
                "command": program,
                "args": args,
                "extensionToLanguage": files,
                "startupTimeout": START_MS,
            }),
        );
    }
    json!({
        "name": NAME,
        "description": "The language servers TermOS installed (`termos lang`), for this window",
        "lspServers": list,
    })
}

/// Writes the plugin with `servers` and returns its folder, for
/// `--plugin-dir`. One folder for each set of servers, so windows with
/// different ones do not share it.
pub fn write(data_dir: &Path, servers: &[&Resolved]) -> io::Result<PathBuf> {
    use sha2::Digest as _;
    let text = serde_json::to_string_pretty(&manifest(servers))?;
    let hash: String = sha2::Sha256::digest(&text)
        .iter()
        .take(4)
        .map(|b| format!("{b:02x}"))
        .collect();
    let all = data_dir.join("claude-lsp");
    let dir = all.join(hash);
    let file = dir.join(".claude-plugin").join("plugin.json");
    // Written again each time: its age says when it was last used.
    if let Some(d) = file.parent() {
        std::fs::create_dir_all(d)?;
    }
    let tmp = file.with_extension(format!("tmp-{}", std::process::id()));
    std::fs::write(&tmp, &text)?;
    std::fs::rename(&tmp, &file)?;
    // Those of servers replaced long ago go.
    for e in std::fs::read_dir(&all)?.flatten() {
        let old = std::fs::metadata(e.path().join(".claude-plugin/plugin.json"))
            .and_then(|m| m.modified())
            .is_ok_and(|t| {
                t.elapsed()
                    .is_ok_and(|a| a > Duration::from_secs(90 * 86400))
            });
        if old {
            let _ = std::fs::remove_dir_all(e.path());
        }
    }
    Ok(dir)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::editor::resolve;
    use crate::lang::parse_ls;

    const LS: &str = r#"{
        "rust": [{"version": "1.90.0", "install_path": "/m", "active": true}],
        "node": [{"version": "24.1.0", "install_path": "/m", "active": true}],
        "deno": [{"version": "2.5.0", "install_path": "/m", "active": true}],
        "python": [{"version": "3.13.1", "install_path": "/m", "active": true}],
        "uv": [{"version": "0.9.0", "install_path": "/m", "active": true}],
        "npm:@vtsls/language-server": [{"version": "0.3.0", "install_path": "/m", "active": true}],
        "npm:vscode-langservers-extracted": [{"version": "4.10.0", "install_path": "/m", "active": true}],
        "pipx:basedpyright": [{"version": "1.31.0", "install_path": "/m", "active": true}],
        "npm:basedpyright": [{"version": "1.31.0", "install_path": "/m", "active": true}],
        "ruff": [{"version": "0.14.0", "install_path": "/m", "active": true}]
    }"#;

    #[test]
    fn the_plugin_starts_what_the_editors_start() {
        let dir = tempfile::tempdir().expect("tempdir");
        let project = dir.path().join("web");
        std::fs::create_dir_all(project.join("src")).expect("mkdir");
        std::fs::write(project.join("package.json"), "{}").expect("write");
        let (all, _) = resolve(Path::new("/opt/m x/mise"), &parse_ls(LS));
        let node = servers_for(&all, &project.join("src"));
        let names: Vec<&str> = node.iter().map(|s| s.name.as_str()).collect();
        assert!(
            names.contains(&"vtsls") && !names.contains(&"denols"),
            "{names:?}"
        );
        assert!(names.contains(&"html") && names.contains(&"cssls"));
        // A Deno project: its own server, for the same files.
        std::fs::write(project.join("deno.json"), "{}").expect("write");
        let deno = servers_for(&all, &project);
        let names: Vec<&str> = deno.iter().map(|s| s.name.as_str()).collect();
        assert!(
            names.contains(&"denols") && !names.contains(&"vtsls"),
            "{names:?}"
        );
        // Outside of both: neither.
        let none = servers_for(&all, dir.path());
        assert!(none.iter().all(|s| s.name != "vtsls" && s.name != "denols"));

        let at = write(dir.path(), &node).expect("written");
        let text = std::fs::read_to_string(at.join(".claude-plugin/plugin.json")).expect("read");
        let v: Value = serde_json::from_str(&text).expect("json");
        assert_eq!(v["name"], NAME);
        let list = v["lspServers"].as_object().expect("servers");
        assert_eq!(list.len(), node.len());
        let mut seen = Vec::new();
        for s in &node {
            let c = list[&s.name].as_object().expect("a server");
            // Strict objects: only keys Claude Code documents.
            let keys: Vec<&str> = c.keys().map(String::as_str).collect();
            assert_eq!(
                keys,
                ["args", "command", "extensionToLanguage", "startupTimeout"]
            );
            assert_eq!(c["command"], s.cmd[0]);
            assert_eq!(c["args"], json!(s.cmd[1..]));
            for ext in c["extensionToLanguage"].as_object().expect("files").keys() {
                assert!(ext.starts_with('.') && !seen.contains(ext), "{ext}");
                seen.push(ext.clone());
            }
        }
        assert!(
            seen.contains(&".tsx".to_owned()) && seen.contains(&".css".to_owned()),
            "{seen:?}"
        );
        // The same servers: the same folder. Others: another.
        assert_eq!(write(dir.path(), &node).expect("written"), at);
        assert_ne!(write(dir.path(), &deno).expect("written"), at);

        // Windows: a program with a space in its path is not taken.
        let (all, _) = resolve(Path::new(r"C:\Program Files\mise.exe"), &parse_ls(LS));
        assert!(servers_for(&all, &project).is_empty());
    }
}
