// SPDX-License-Identifier: GPL-3.0-or-later
//! The workflows run only what somebody looked at (D-165): every action by
//! its full commit, with the release behind it in a comment that Dependabot
//! keeps (`# v1.2.3`). A tag can be moved to other code, a commit cannot.
//! Whether the two belong together is not checked: that needs the network.

use std::path::{Path, PathBuf};

use crate::Result;

const DEPENDABOT: &str = ".github/dependabot.yml";

/// Checks the workflows and actions among `files`.
pub(crate) fn check_files(root: &Path, files: &[PathBuf]) -> Result<Vec<String>> {
    let names: Vec<String> = files
        .iter()
        .map(|p| p.to_string_lossy().replace('\\', "/"))
        .collect();
    let read = |name: &str| {
        std::fs::read_to_string(root.join(name)).map_err(|e| format!("cannot read {name}: {e}"))
    };
    let mut problems = Vec::new();
    for name in names.iter().filter(|n| is_ours(n)) {
        problems.extend(
            check(&read(name)?, &names)
                .into_iter()
                .map(|(line, what)| format!("{name}:{line}: {what}")),
        );
    }
    problems.extend(not_updated(&names, &read(DEPENDABOT)?));
    Ok(problems)
}

/// The files with `uses:` in them: the YAML in `.github/` and any `action.yml`.
fn is_ours(path: &str) -> bool {
    let yaml = path.ends_with(".yml") || path.ends_with(".yaml");
    yaml && (path.starts_with(".github/") || is_action(path))
}

fn is_action(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or(path);
    name == "action.yml" || name == "action.yaml"
}

/// What is wrong in one file, with the line it is in. `ours` are the files
/// of the repository.
fn check(text: &str, ours: &[String]) -> Vec<(usize, &'static str)> {
    let lines: Vec<&str> = text.lines().collect();
    let mut problems = Vec::new();
    for (i, line) in lines.iter().enumerate() {
        if line.trim_start().starts_with('#') {
            continue;
        }
        let comment = line.rsplit_once(" #").map_or("", |(_, c)| c);
        let named = uses(line);
        let wrong = if named.is_empty() {
            // YAML has more ways to write a key than `uses` knows.
            references(line).find_map(|r| pin(r, comment, ours))
        } else {
            named.iter().find_map(|(_, r)| pin(r, comment, ours))
        };
        problems.extend(wrong.map(|what| (i + 1, what)));
        for (column, value) in named {
            let name = value.split('@').next().unwrap_or(value);
            if name.eq_ignore_ascii_case("actions/checkout")
                && !step(&lines, i, column).any(leaves_no_token)
            {
                problems.push((
                    i + 1,
                    "add `persist-credentials: false`: without it every later program of the job finds the token",
                ));
            }
        }
    }
    problems
}

/// Each key `uses` of a line: its column and its value.
fn uses(line: &str) -> Vec<(usize, &str)> {
    line.match_indices("uses")
        .filter_map(|(i, word)| {
            let before = line[..i].chars().next_back();
            let rest = line[i + word.len()..]
                .trim_start_matches(['"', '\''])
                .trim_start()
                .strip_prefix(':')?;
            // `[{ uses: a/b@… }, …]` too.
            let value = rest.split([',', '}', ']']).next().unwrap_or(rest);
            let value = value.split(" #").next().unwrap_or(value);
            before
                .is_none_or(|c| " \t{[,\"'".contains(c))
                .then(|| (i, value.trim().trim_matches(['"', '\''])))
        })
        .collect()
}

/// What looks like an action or an image, whatever key it belongs to.
fn references(line: &str) -> impl Iterator<Item = &str> {
    line.split(|c: char| c.is_whitespace() || "\"',{}[]".contains(c))
        .filter(|word| {
            let action = word.split_once('@').is_some_and(|(name, _)| {
                name.contains('/')
                    && name.split('/').all(|part| {
                        !part.is_empty()
                            && part
                                .chars()
                                .all(|c| c.is_ascii_alphanumeric() || "._-".contains(c))
                    })
            });
            action || word.starts_with("docker://")
        })
}

fn pin(value: &str, comment: &str, ours: &[String]) -> Option<&'static str> {
    if let Some(path) = value
        .strip_prefix("./")
        .or_else(|| value.strip_prefix("$/"))
    {
        let here = ours.iter().any(|f| {
            f == path || (is_action(f) && f.rsplit_once('/').is_some_and(|(dir, _)| dir == path))
        });
        return (!here).then_some(
            "name an action or a workflow of this repository: what a step fetched has no commit here",
        );
    }
    if let Some(image) = value.strip_prefix("docker://") {
        let pinned = image
            .split_once("@sha256:")
            .is_some_and(|(_, d)| is_hex(d, 64));
        return (!pinned).then_some("name the image by its digest: `docker://image@sha256:…`");
    }
    if !value
        .split_once('@')
        .is_some_and(|(_, commit)| is_hex(commit, 40))
    {
        return Some(
            "name the full commit, and the release behind it: `owner/action@<40 digits> # v1.2.3`",
        );
    }
    let version = comment.trim().strip_prefix('v').is_some_and(|v| {
        let parts: Vec<&str> = v.split('.').collect();
        parts.len() == 3
            && parts
                .iter()
                .all(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
    });
    (!version).then_some("name the release behind the commit, and nothing more: `# v1.2.3`")
}

fn leaves_no_token(line: &str) -> bool {
    let code = line.split('#').next().unwrap_or(line);
    code.contains("persist-credentials: false")
}

fn is_hex(s: &str, len: usize) -> bool {
    s.len() == len && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// The lines of the step that line `at` belongs to, whose keys begin at `column`.
fn step<'a>(lines: &'a [&'a str], at: usize, column: usize) -> impl Iterator<Item = &'a str> {
    let outside = |l: &&str| !l.trim().is_empty() && l.len() - l.trim_start().len() < column;
    // The step's first line is the one with the dash: outside, and part of it.
    let first = lines[..=at].iter().rposition(outside).unwrap_or(at);
    let end = lines[at + 1..]
        .iter()
        .position(outside)
        .map_or(lines.len(), |n| at + 1 + n);
    lines[first..end].iter().copied()
}

/// Actions of our own that Dependabot does not look into: it knows the
/// workflows by itself, and other folders only by name.
fn not_updated(files: &[String], dependabot: &str) -> Vec<String> {
    let named: Vec<&str> = dependabot
        .lines()
        .map(|l| {
            l.trim()
                .trim_start_matches("- ")
                .trim_matches(['"', '\''])
                .trim_end_matches('/')
        })
        .collect();
    files
        .iter()
        .filter(|f| is_action(f))
        .filter_map(|f| f.rsplit_once('/'))
        .filter(|(folder, _)| !named.contains(&format!("/{folder}").as_str()))
        .map(|(folder, _)| {
            format!("{DEPENDABOT}: add `/{folder}` to the folders of `github-actions`: it has an action with pins of its own")
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const COMMIT: &str = "3d3c42e5aac5ba805825da76410c181273ba90b1";

    fn problems(text: &str) -> Vec<usize> {
        let ours = [".github/scripts/x/action.yml", ".github/workflows/x.yml"].map(String::from);
        check(text, &ours)
            .into_iter()
            .map(|(line, _)| line)
            .collect()
    }

    #[test]
    fn an_action_is_named_by_its_full_commit_and_its_release() {
        let digest = "a".repeat(64);
        for good in [
            format!("- uses: a/b@{COMMIT} # v7.0.1"),
            format!("- uses: a/b/c@{COMMIT} # v7.0.1"),
            format!("- uses: 'a/b@{COMMIT}' # v7.0.1"),
            format!("- {{ uses: a/b@{COMMIT} }} # v7.0.1"),
            format!("- {{ uses: a/b@{COMMIT}, with: {{ x: y }} }} # v7.0.1"),
            format!("uses: docker://alpine@sha256:{digest}"),
            "uses: $/.github/scripts/x".into(),
            "uses: ./.github/workflows/x.yml".into(),
            "# - uses: a/b@v1".into(),
            "- name: reuses: x".into(),
            "- name: it uses a tool".into(),
            "run: git clone https://x:$T@example.com/a/b.git && npm i @a/b@1".into(),
        ] {
            assert_eq!(problems(&good), [0_usize; 0], "{good}");
        }
        let mut missed = vec![
            "- uses: a/b@v7".to_owned(),
            "- uses: a/b".into(),
            "- uses:".into(),
            "- uses: a/b@main # v7.0.1".into(),
            "- { uses: a/b@main }".into(),
            "- \"uses\": a/b@v1".into(),
            "- uses : a/b@v1".into(),
            "- uses: docker://alpine:3".into(),
            "image: 'docker://alpine:3'".into(),
            "steps: [uses: a/b@v1]".into(),
            "-\tuses: a/b@v1".into(),
            format!("steps: [{{ uses: a/b@{COMMIT} }}, {{ uses: a/b@v1 }}] # v7.0.1"),
            "- \"\\x75ses\": a/b@v1".into(),
            "  : a/b/c@main".into(),
            "- { name: 'nr #1', uses: a/b@v1 }".into(),
            // Not here: something that an earlier step got.
            "- uses: ./elsewhere".into(),
            "- uses: $/.github/workflows/none.yml".into(),
            format!("- uses: a/b@{}", &COMMIT[..7]),
            format!("- uses: a/b@{COMMIT}"),
            format!("- uses: a/b@{COMMIT} # v7"),
            format!("- uses: a/b@{COMMIT} # v7.0.1, checked"),
        ];
        missed.retain(|bad| problems(bad) != [1]);
        assert_eq!(missed, [""; 0]);
    }

    #[test]
    fn a_checkout_leaves_no_token_behind() {
        let co = format!("actions/checkout@{COMMIT} # v7.0.1");
        let good = format!(
            "    steps:
      - uses: {co}
        with:
          ref: x

          persist-credentials: false
      - name: The code
        with:
          persist-credentials: false
        uses: {co}
"
        );
        assert_eq!(problems(&good), [0_usize; 0]);
        // Not the setting of the step before or behind it.
        let bad = format!(
            "    steps:
      - uses: a/b@{COMMIT} # v1.0.0
        with:
          persist-credentials: false
      - uses: {co}
      - uses: a/b@{COMMIT} # v1.0.0
        with:
          persist-credentials: false
      - uses: {co}
        with:
          persist-credentials: true # not persist-credentials: false
      - uses: Actions/Checkout@{COMMIT} # v7.0.1
"
        );
        assert_eq!(problems(&bad), [5, 9, 12]);
        let short = format!("    steps: [uses: actions/checkout@{COMMIT}] # v7.0.1");
        assert_eq!(problems(&short), [1]);
    }

    #[test]
    fn dependabot_is_told_of_every_action_of_our_own() {
        let files = [
            ".github/actions/one/action.yml",
            ".github/actions/two/action.yaml",
            "action.yml",
            "docs/interaction.yml",
        ]
        .map(String::from);
        let dependabot = "    directories:\n      - /\n      - \"/.github/actions/one/\"\n";
        let missing = not_updated(&files, dependabot);
        assert_eq!(missing.len(), 1, "{missing:?}");
        assert!(missing[0].contains("`/.github/actions/two`"), "{missing:?}");
    }

    fn workflow(name: &str) -> String {
        let path = crate::repo::root().join(".github/workflows").join(name);
        let text = std::fs::read_to_string(path).expect("workflow");
        // Comments may say anything.
        text.lines()
            .filter(|l| !l.trim_start().starts_with('#'))
            .map(|l| format!("{l}\n"))
            .collect()
    }

    /// What is above the jobs, and each job with its lines.
    fn jobs(text: &str) -> (String, Vec<(String, String)>) {
        let (top, rest) = text.split_once("\njobs:\n").expect("jobs");
        let mut jobs: Vec<(String, String)> = Vec::new();
        for line in rest.lines() {
            match line.strip_prefix("  ").and_then(|l| l.strip_suffix(':')) {
                Some(name) if !name.starts_with(' ') => jobs.push((name.into(), String::new())),
                _ => {
                    let (_, body) = jobs.last_mut().expect("a job first");
                    body.push_str(line);
                    body.push('\n');
                }
            }
        }
        (top.into(), jobs)
    }

    fn names(jobs: &[(String, String)], with: &str) -> Vec<String> {
        jobs.iter()
            .filter(|(_, body)| body.contains(with))
            .map(|(name, _)| name.clone())
            .collect()
    }

    /// A rehearsal runs for every branch that changes the workflow, also for
    /// Dependabot's, with new actions that nobody has read.
    #[test]
    fn only_a_tag_gets_a_token_that_writes_and_the_owners_keys() {
        let (top, jobs) = jobs(&workflow("release.yml"));
        assert!(top.contains("\npermissions:\n  contents: read\n"), "{top}");
        assert!(top.contains("\ncache-mode: none\n"), "{top}");
        assert_eq!(names(&jobs, "write"), ["publish"]);
        assert_eq!(names(&jobs, "secrets."), ["sign"]);
        assert_eq!(names(&jobs, "environment: release\n"), ["sign"]);
        let body = |name: &str| &jobs.iter().find(|(n, _)| n == name).expect(name).1;
        for name in ["sign", "publish"] {
            assert!(
                body(name).contains("\n    if: github.ref_type == 'tag'\n"),
                "{name}"
            );
        }
        assert!(body("publish").contains("needs: [version, sign]"));
        // Nothing of the repository runs beside that token, nor Buildroot
        // beside the keys.
        assert!(!body("publish").contains("actions/checkout@"));
        assert!(!body("sign").contains("cargo"));
    }

    #[test]
    fn what_a_package_test_downloads_is_not_beside_a_token() {
        let (_, jobs) = jobs(&workflow("packages.yml"));
        assert_eq!(
            names(&jobs, "secrets."),
            [
                "homebrew-publish",
                "scoop-publish",
                "winget-publish",
                "aur-publish"
            ]
        );
        for (name, body) in jobs.iter().filter(|(n, _)| n.ends_with("-publish")) {
            assert!(
                body.contains("if: ${{ !contains(needs.render.outputs.version, '-') }}"),
                "{name} would publish a pre-release"
            );
            // An image named by a tag is a download without a checksum.
            assert!(!body.contains("container:"), "{name}");
        }
    }

    /// Without `permissions` a workflow gets what the repository's settings
    /// say, which may be a token that writes.
    #[test]
    fn no_other_workflow_has_a_token_that_writes() {
        for name in all().iter().filter(|n| *n != "release.yml") {
            let text = workflow(name);
            assert!(
                text.contains("\npermissions:\n  contents: read\n"),
                "{name}"
            );
            assert!(
                !text.contains(": write") && !text.contains("write-all"),
                "{name}"
            );
        }
    }

    /// Text in `${{ }}` becomes part of the script. What stands in the file
    /// itself (the targets of a matrix) may, what comes from outside may not.
    #[test]
    fn what_is_typed_in_is_no_part_of_a_script() {
        let ours = "../scripts/trial-codex/action.yml".to_owned();
        for name in all().iter().chain([&ours]) {
            let own_matrix = ["ci.yml", "release.yml"].contains(&name.as_str());
            let mut script = None;
            for line in workflow(name).lines() {
                let indent = line.len() - line.trim_start().len();
                if script.is_some_and(|i| !line.is_empty() && indent <= i) {
                    script = None;
                }
                if line
                    .trim_start()
                    .trim_start_matches("- ")
                    .starts_with("run:")
                {
                    script = Some(indent);
                }
                let line = if own_matrix {
                    line.replace("${{ matrix.", "")
                        .replace("${{ endsWith(matrix.", "")
                } else {
                    line.to_owned()
                };
                assert!(script.is_none() || !line.contains("${{"), "{name}: {line}");
            }
        }
    }

    fn all() -> Vec<String> {
        let dir = crate::repo::root().join(".github/workflows");
        let names: Vec<String> = std::fs::read_dir(dir)
            .expect("workflows")
            .map(|e| e.expect("entry").file_name().to_string_lossy().into_owned())
            .collect();
        assert!(names.len() > 5, "{names:?}");
        names
    }
}
