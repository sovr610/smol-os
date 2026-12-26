// SPDX-License-Identifier: GPL-3.0-or-later
//! llama.cpp, run as `llama-server` subprocesses (O-6 → D-065): one per
//! loaded model, on a local port, behind the router.
//!
//! The binary is the user's own (`[models] llama-server`) or llama.cpp's
//! official release for this machine, which mise downloads and checks
//! against the SHA-256 sum GitHub has for the file (its `github:` backend, as
//! for other tools, D-053): Metal on Apple Silicon; Vulkan where a GPU and
//! the Vulkan loader are present; CPU otherwise. CUDA and ROCm are chosen
//! only by hand: they need a matching driver, and ROCm its own libraries,
//! while Vulkan runs on NVIDIA and AMD drivers alone.
//!
//! Each build has a folder of its own: mise keeps one per version, so after
//! a change of `[models] llama-cpp` it would go on with the old one.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use termos_core::config::models::LlamaBuild;
use termos_hw::accel::Accelerators;

use crate::fit::HostCache;

/// The llama.cpp repository mise installs from.
pub const REPO: &str = "ggml-org/llama.cpp";

/// The llama.cpp build TermOS installs: the newest that has a file for every
/// system TermOS names (`asset`). Builds after it have none for Macs with an
/// Intel processor, and one in four has a tag but no files at all (D-150).
/// llama.cpp's versioned releases (`v1.x`) have no binaries; each names a
/// nightly build that has them (D-071). TermOS moves this pin;
/// `[models] llama-cpp-version` overrides it.
pub const VERSION: &str = "b13171";

/// The build to use: the config's choice, else one from the hardware.
pub fn choose(config: LlamaBuild, hw: &Accelerators) -> LlamaBuild {
    if config != LlamaBuild::Auto {
        return config;
    }
    if hw.metal {
        LlamaBuild::Metal
    } else if hw.vulkan && !hw.gpus.is_empty() && hw.pi_model.is_none() {
        LlamaBuild::Vulkan
    } else {
        LlamaBuild::Cpu
    }
}

/// What a `llama-server` of the user's own is taken for, when the config
/// does not say it: made for the GPU that is there.
pub fn choose_own(config: LlamaBuild, hw: &Accelerators) -> LlamaBuild {
    if config != LlamaBuild::Auto {
        return config;
    }
    if hw.cuda && !hw.gpus.is_empty() {
        LlamaBuild::Cuda
    } else if hw.rocm {
        LlamaBuild::Rocm
    } else {
        choose(config, hw)
    }
}

/// Whether a build runs layers on a GPU.
pub fn uses_gpu(build: LlamaBuild) -> bool {
    !matches!(build, LlamaBuild::Cpu | LlamaBuild::Auto)
}

/// The files of a release for one build: names with `*`, as mise's options
/// take them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Asset {
    pub main: &'static str,
    /// CUDA's own libraries, which come apart.
    pub libraries: Option<&'static str>,
}

/// The release files for a build on this platform, or why there are none.
pub fn asset(build: LlamaBuild, os: &str, arch: &str) -> Result<Asset, String> {
    use LlamaBuild::{Auto, Cpu, Cuda, Metal, Rocm, Vulkan};
    let one = |main| Asset {
        main,
        libraries: None,
    };
    let cuda = |main, libraries| Asset {
        main,
        libraries: Some(libraries),
    };
    Ok(match (os, arch, build) {
        ("linux", "x86_64", Cpu | Auto) => one("llama-*-bin-ubuntu-x64.*"),
        ("linux", "x86_64", Vulkan) => one("llama-*-bin-ubuntu-vulkan-x64.*"),
        // CUDA 12 runs on older drivers too; there is none for Arm.
        ("linux", "x86_64", Cuda) => cuda(
            "llama-*-bin-ubuntu-cuda-12.*-x64.*",
            "cudart-llama-*-bin-ubuntu-cuda-12.*-x64.*",
        ),
        ("linux", "x86_64", Rocm) => one("llama-*-bin-ubuntu-rocm-*-x64.*"),
        ("linux", "aarch64", Cpu | Auto) => one("llama-*-bin-ubuntu-arm64.*"),
        ("linux", "aarch64", Vulkan) => one("llama-*-bin-ubuntu-vulkan-arm64.*"),
        ("linux", "aarch64", Cuda) => cuda(
            "llama-*-bin-ubuntu-cuda-13.*-arm64.*",
            "cudart-llama-*-bin-ubuntu-cuda-13.*-arm64.*",
        ),
        ("macos", "aarch64", Metal | Cpu | Auto) => one("llama-*-bin-macos-arm64.*"),
        ("macos", "x86_64", Cpu | Auto) => one("llama-*-bin-macos-x64.*"),
        ("windows", "x86_64", Cpu | Auto) => one("llama-*-bin-win-cpu-x64.*"),
        ("windows", "x86_64", Vulkan) => one("llama-*-bin-win-vulkan-x64.*"),
        ("windows", "x86_64", Cuda) => cuda(
            "llama-*-bin-win-cuda-12.*-x64.*",
            "cudart-llama-bin-win-cuda-12.*-x64.*",
        ),
        ("windows", "x86_64", Rocm) => one("llama-*-bin-win-rocm-*-x64.*"),
        ("windows", "aarch64", Cpu | Auto) => one("llama-*-bin-win-cpu-arm64.*"),
        ("windows", "aarch64", Vulkan) => one("llama-*-bin-win-vulkan-arm64.*"),
        (_, _, b) => {
            return Err(format!(
                "llama.cpp publishes no {b} build for {os} {arch}: set [models] llama-cpp to another build, \
                 or [models] llama-server to a llama-server you built"
            ));
        }
    })
}

/// The mise tool for a build: `github:ggml-org/llama.cpp[asset_pattern=…]@<version>`.
pub fn mise_tool(build: LlamaBuild, os: &str, arch: &str, version: &str) -> Result<String, String> {
    let a = asset(build, os, arch)?;
    let libraries = a
        .libraries
        .map(|l| format!(",additional_asset_patterns={l}"))
        .unwrap_or_default();
    Ok(format!(
        "github:{REPO}[asset_pattern={}{libraries}]@{version}",
        a.main
    ))
}

/// Finds mise, or fetches it. It may take a while: a download.
pub type FindMise = Arc<dyn Fn() -> Result<PathBuf, String> + Send + Sync>;

/// Where `llama-server` comes from.
#[derive(Clone)]
pub enum Source {
    /// A binary given in the config.
    Path(PathBuf),
    /// llama.cpp's release, which mise puts into `dir` the first time.
    Release {
        tool: String,
        dir: PathBuf,
        mise: FindMise,
    },
}

impl std::fmt::Debug for Source {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Path(p) => f.debug_tuple("Path").field(p).finish(),
            Self::Release { tool, dir, .. } => f
                .debug_struct("Release")
                .field("tool", tool)
                .field("dir", dir)
                .finish_non_exhaustive(),
        }
    }
}

/// Finds `llama-server` below an install folder.
pub fn find_server(dir: &Path) -> Option<PathBuf> {
    let name = if cfg!(windows) {
        "llama-server.exe"
    } else {
        "llama-server"
    };
    let mut stack = vec![dir.to_owned()];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d).into_iter().flatten().flatten() {
            let p = e.path();
            if p.is_dir() {
                stack.push(p);
            } else if e.file_name() == name {
                return Some(p);
            }
        }
    }
    None
}

impl Source {
    /// The `llama-server` binary, installing it first if it comes from
    /// mise. Blocking (mise downloads); call it off the event loop.
    pub fn binary(&self) -> Result<PathBuf, String> {
        match self {
            Self::Path(p) => {
                if p.is_file() {
                    Ok(p.clone())
                } else {
                    Err(format!(
                        "[models] llama-server: {} does not exist",
                        p.display()
                    ))
                }
            }
            Self::Release { tool, dir, mise } => {
                if let Some(server) = find_server(dir) {
                    return Ok(server);
                }
                install(&mise()?, tool, dir)?;
                if tool.contains("cudart") && !has_cuda_libraries(dir) {
                    tracing::warn!(
                        "this mise did not fetch CUDA's own libraries (it may be too old): \
                         llama.cpp uses the GPU only if CUDA is installed"
                    );
                }
                find_server(dir).ok_or_else(|| {
                    format!("no llama-server in llama.cpp's release ({})", dir.display())
                })
            }
        }
    }
}

/// Puts the release into `dir`: beside it first, so that a download broken
/// off never looks like an install.
fn install(mise: &Path, tool: &str, dir: &Path) -> Result<(), String> {
    let parent = dir.parent().ok_or("no folder for llama.cpp")?;
    let failed =
        |e: std::io::Error| format!("cannot install llama.cpp into {}: {e}", dir.display());
    std::fs::create_dir_all(parent).map_err(failed)?;
    let name = dir.file_name().unwrap_or_default().to_string_lossy();
    let beside = parent.join(format!(".{name}.{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&beside);
    let out = std::process::Command::new(mise)
        .args(["install-into", tool])
        .arg(&beside)
        // Not in a project's folder, whose own mise settings would count.
        .current_dir(parent)
        .stdin(std::process::Stdio::null())
        .output()
        .map_err(|e| format!("cannot run mise: {e}"));
    let done = out.and_then(|out| {
        if !out.status.success() {
            return Err(format!(
                "mise could not install llama.cpp ({tool}): {}",
                String::from_utf8_lossy(&out.stderr).trim()
            ));
        }
        match std::fs::rename(&beside, dir) {
            // Somebody else was faster.
            Err(_) if find_server(dir).is_some() => Ok(()),
            moved => moved.map_err(failed),
        }
    });
    let _ = std::fs::remove_dir_all(&beside);
    done
}

/// CUDA's libraries are in a folder of their archive (Linux) or beside the
/// server (Windows).
fn has_cuda_libraries(dir: &Path) -> bool {
    std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .any(|e| e.file_name().to_string_lossy().contains("cudart"))
}

/// The folders with the shared libraries a server needs: its own, and
/// CUDA's, which come in one beside it.
pub fn library_dirs(server: &Path, source: &Source) -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = server.parent().map(Path::to_owned).into_iter().collect();
    if let Source::Release { dir, .. } = source {
        for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            let p = e.path();
            if p.is_dir() && e.file_name().to_string_lossy().starts_with("cudart") {
                dirs.push(p);
            }
        }
    }
    dirs
}

/// Whether what a server said last tells of memory it did not get. The
/// texts are llama.cpp's own and its GPU libraries'.
pub fn out_of_memory(last_words: &str) -> bool {
    let words = last_words.to_ascii_lowercase();
    [
        "failed to allocate",
        "unable to allocate",
        "cannot allocate memory",
        "out of memory",
        "outofdevicememory",
        "outofhostmemory",
        "bad_alloc",
        "not enough memory",
    ]
    .iter()
    .any(|w| words.contains(w))
}

/// The environment variable llama-server reads its API key from (it is
/// kept off the command line, which every local user can read).
pub const KEY_VAR: &str = "LLAMA_API_KEY";

/// How to start `llama-server` for one model (its key goes in
/// [`KEY_VAR`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Launch {
    pub model: PathBuf,
    pub alias: String,
    pub port: u16,
    pub context: u64,
    /// What it may keep in system memory, as it was counted.
    pub host: HostCache,
    /// Every layer on the CPU. Else llama.cpp places them, in the memory
    /// that is free when it loads.
    pub cpu_only: bool,
    /// The model has a large table that was not counted: it is read from the
    /// disk as needed. By default some GPU builds load it whole.
    pub table_on_disk: bool,
    /// Use the model's own chat template (Jinja).
    pub jinja: bool,
    /// An embedding model.
    pub embeddings: bool,
}

impl Launch {
    pub fn args(&self) -> Vec<String> {
        let mut a = vec![
            "--model".into(),
            self.model.display().to_string(),
            "--host".into(),
            "127.0.0.1".into(),
            "--port".into(),
            self.port.to_string(),
            "--ctx-size".into(),
            self.context.to_string(),
            // One conversation at a time has all of the context. By default
            // four share it, and a full one ends them all.
            "--parallel".into(),
            "1".into(),
            "--cache-ram".into(),
            self.host.ram_mib.to_string(),
            "--ctx-checkpoints".into(),
            self.host.checkpoints.to_string(),
            "--alias".into(),
            self.alias.clone(),
        ];
        if self.cpu_only {
            a.extend(["--n-gpu-layers".into(), "0".into()]);
        }
        if self.table_on_disk {
            a.extend(["--lazy-mode".into(), "on".into()]);
        }
        if self.jinja {
            a.push("--jinja".into());
        }
        if self.embeddings {
            a.push("--embeddings".into());
        }
        a
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use termos_hw::GpuVendor;
    use termos_hw::accel::GpuMemory;

    fn hw(os: &str) -> Accelerators {
        Accelerators {
            os: os.into(),
            arch: "x86_64".into(),
            ..Accelerators::default()
        }
    }

    #[test]
    fn builds_follow_the_hardware() {
        let mut a = hw("linux");
        assert_eq!(choose(LlamaBuild::Auto, &a), LlamaBuild::Cpu);
        a.gpus.push(GpuMemory {
            name: "g".into(),
            vendor: GpuVendor::Amd,
            total: Some(1),
            free: Some(1),
        });
        assert_eq!(
            choose(LlamaBuild::Auto, &a),
            LlamaBuild::Cpu,
            "a GPU without Vulkan"
        );
        a.vulkan = true;
        assert_eq!(choose(LlamaBuild::Auto, &a), LlamaBuild::Vulkan);
        assert_eq!(
            choose(LlamaBuild::Cpu, &a),
            LlamaBuild::Cpu,
            "the config wins"
        );
        let mut w = hw("windows");
        w.cuda = true;
        assert_eq!(
            choose(LlamaBuild::Auto, &w),
            LlamaBuild::Cpu,
            "CUDA's runtime may be missing"
        );
        w.vulkan = true;
        w.gpus = a.gpus.clone();
        assert_eq!(
            choose(LlamaBuild::Auto, &w),
            LlamaBuild::Vulkan,
            "the driver brings Vulkan"
        );
        let mut m = hw("macos");
        m.metal = true;
        assert_eq!(choose(LlamaBuild::Auto, &m), LlamaBuild::Metal);
        let mut pi = hw("linux");
        pi.vulkan = true;
        pi.gpus = a.gpus.clone();
        pi.pi_model = Some("Raspberry Pi 5".into());
        assert_eq!(
            choose(LlamaBuild::Auto, &pi),
            LlamaBuild::Cpu,
            "a Pi runs llama.cpp on its CPU"
        );
    }

    #[test]
    fn a_server_of_your_own_uses_the_gpu_that_is_there() {
        let mut a = hw("linux");
        assert_eq!(choose_own(LlamaBuild::Auto, &a), LlamaBuild::Cpu);
        a.gpus.push(GpuMemory {
            name: "g".into(),
            vendor: GpuVendor::Nvidia,
            total: Some(1),
            free: Some(1),
        });
        a.cuda = true;
        assert_eq!(choose_own(LlamaBuild::Auto, &a), LlamaBuild::Cuda);
        assert_eq!(choose_own(LlamaBuild::Cpu, &a), LlamaBuild::Cpu);
        (a.cuda, a.rocm) = (false, true);
        assert_eq!(choose_own(LlamaBuild::Auto, &a), LlamaBuild::Rocm);
        assert!(uses_gpu(LlamaBuild::Cuda) && !uses_gpu(LlamaBuild::Cpu));
    }

    /// `*` stands for any text, as in mise.
    fn matches(pattern: &str, name: &str) -> bool {
        match pattern.split_once('*') {
            None => pattern == name,
            Some((before, after)) => name.strip_prefix(before).is_some_and(|rest| {
                (0..=rest.len())
                    .filter(|i| rest.is_char_boundary(*i))
                    .any(|i| matches(after, &rest[i..]))
            }),
        }
    }

    const BUILDS: [LlamaBuild; 5] = [
        LlamaBuild::Cpu,
        LlamaBuild::Vulkan,
        LlamaBuild::Cuda,
        LlamaBuild::Rocm,
        LlamaBuild::Metal,
    ];

    /// Every name TermOS gives mise, with the files of a release it means.
    fn named(files: &[String]) -> Vec<(String, Vec<&str>)> {
        let mut out = Vec::new();
        for os in ["linux", "macos", "windows"] {
            for arch in ["x86_64", "aarch64"] {
                for build in BUILDS {
                    let Ok(a) = asset(build, os, arch) else {
                        continue;
                    };
                    for pattern in [Some(a.main), a.libraries].into_iter().flatten() {
                        let found = files.iter().map(String::as_str);
                        let found = found.filter(|f| matches(pattern, f)).collect();
                        out.push((format!("{os} {arch} {build}: {pattern}"), found));
                    }
                }
            }
        }
        out
    }

    #[test]
    fn every_named_build_has_one_file_in_the_release() {
        // The files of the pinned release. Each could be downloaded when the
        // list was made; that there is a tag says nothing (D-150).
        let files: Vec<String> = include_str!("../tests/fixtures/llama-release.txt")
            .lines()
            .filter(|l| !l.starts_with('#'))
            .map(|l| l.replace("{tag}", VERSION))
            .collect();
        let named = named(&files);
        assert_eq!(named.len(), 19, "{named:#?}");
        for (what, found) in &named {
            assert_eq!(found.len(), 1, "{what}: {found:?}");
        }
        // Every system has at least the CPU build.
        for os in ["linux", "macos", "windows"] {
            for arch in ["x86_64", "aarch64"] {
                assert!(asset(LlamaBuild::Cpu, os, arch).is_ok(), "{os} {arch}");
            }
        }
    }

    /// The same against the release itself (the `models` job of CI, which
    /// has GitHub's API): its names, and a SHA-256 sum for each, which is what
    /// mise checks a download against.
    #[test]
    #[ignore = "needs the release's metadata in TERMOS_LLAMA_RELEASE"]
    fn the_release_itself_has_them_with_sums() {
        let path = std::env::var("TERMOS_LLAMA_RELEASE").expect("TERMOS_LLAMA_RELEASE");
        let text = std::fs::read(path).expect("the release's metadata");
        let release: serde_json::Value = serde_json::from_slice(&text).expect("json");
        assert_eq!(release["tag_name"], VERSION);
        let assets = release["assets"].as_array().expect("assets");
        let name = |a: &serde_json::Value| a["name"].as_str().unwrap_or_default().to_owned();
        let files: Vec<String> = assets.iter().map(name).collect();
        for (what, found) in named(&files) {
            assert_eq!(found.len(), 1, "{what}: {found:?} of {files:#?}");
            let sum = assets
                .iter()
                .find(|a| name(a) == found[0])
                .and_then(|a| a["digest"].as_str())
                .and_then(|d| d.strip_prefix("sha256:"))
                .unwrap_or_default();
            assert!(
                sum.len() == 64 && sum.chars().all(|c| c.is_ascii_hexdigit()),
                "{what}: no SHA-256 sum: {sum:?}"
            );
            println!("{sum}  {}", found[0]);
        }
    }

    #[test]
    fn tools_and_arguments() {
        assert_eq!(
            mise_tool(LlamaBuild::Cpu, "linux", "x86_64", VERSION).expect("tool"),
            "github:ggml-org/llama.cpp[asset_pattern=llama-*-bin-ubuntu-x64.*]@b13171"
        );
        assert_eq!(
            mise_tool(LlamaBuild::Cuda, "linux", "aarch64", "b1").expect("tool"),
            "github:ggml-org/llama.cpp[asset_pattern=llama-*-bin-ubuntu-cuda-13.*-arm64.*,\
             additional_asset_patterns=cudart-llama-*-bin-ubuntu-cuda-13.*-arm64.*]@b1"
        );
        let none = asset(LlamaBuild::Metal, "linux", "x86_64").expect_err("none");
        assert!(none.contains("no metal build") && none.contains("llama-server"));
        let mut l = Launch {
            model: PathBuf::from("/m/x.gguf"),
            alias: "org/x".into(),
            port: 4242,
            context: 32_768,
            host: HostCache {
                ram_mib: 512,
                checkpoints: 8,
            },
            cpu_only: false,
            table_on_disk: false,
            jinja: true,
            embeddings: false,
        };
        // Without `--n-gpu-layers`, llama.cpp places the layers itself.
        assert_eq!(
            l.args().join(" "),
            "--model /m/x.gguf --host 127.0.0.1 --port 4242 --ctx-size 32768 --parallel 1 \
             --cache-ram 512 --ctx-checkpoints 8 --alias org/x --jinja"
        );
        l.cpu_only = true;
        l.table_on_disk = true;
        assert!(
            l.args()
                .join(" ")
                .contains(" --n-gpu-layers 0 --lazy-mode on ")
        );
    }

    #[test]
    fn a_failure_for_memory_is_told_from_others() {
        for words in [
            "ggml_backend_alloc_ctx_tensors_from_buft: failed to allocate CPU buffer of size 4294967296",
            "ggml_backend_cuda_buffer_type_alloc_buffer: allocating 4096.00 MiB on device 0: cudaMalloc failed: out of memory",
            "error loading model: unable to allocate Vulkan0 buffer",
            "vk::Device::allocateMemory: ErrorOutOfDeviceMemory",
            "terminate called after throwing an instance of 'std::bad_alloc'",
        ] {
            assert!(out_of_memory(words), "{words}");
        }
        for words in [
            "error loading model architecture: unknown model architecture: 'x'",
            "srv start: couldn't bind HTTP server socket, hostname: 127.0.0.1, port: 1",
            "llama_params_fit: failed to fit params to free device memory: n_gpu_layers already set by user to 0, abort",
            "",
        ] {
            assert!(!out_of_memory(words), "{words}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_release_is_installed_once_into_its_own_folder() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let dir = tempfile::tempdir().expect("tempdir");
        let mise = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fake_mise.sh");
        let asked = Arc::new(AtomicUsize::new(0));
        let source = |build: &str| Source::Release {
            tool: format!("github:x[asset_pattern={build}]@b1"),
            dir: dir.path().join("llama.cpp").join(build),
            mise: {
                let (mise, asked) = (mise.clone(), Arc::clone(&asked));
                Arc::new(move || {
                    asked.fetch_add(1, Ordering::Relaxed);
                    Ok(mise.clone())
                })
            },
        };
        let cpu = source("cpu").binary().expect("installed");
        assert_eq!(cpu, dir.path().join("llama.cpp/cpu/llama-server"));
        // There already: mise is not even looked for.
        assert_eq!(source("cpu").binary(), Ok(cpu));
        assert_eq!(asked.load(Ordering::Relaxed), 1);
        // Another build is another folder, with CUDA's libraries beside it.
        let cuda = source("cuda");
        let server = cuda.binary().expect("installed");
        let text = std::fs::read_to_string(&server).expect("read");
        assert!(text.contains("asset_pattern=cuda"), "{text}");
        assert_eq!(
            library_dirs(&server, &cuda),
            [
                dir.path().join("llama.cpp/cuda"),
                dir.path().join("llama.cpp/cuda/cudart-libraries")
            ]
        );
        // One that fails says why and leaves nothing behind.
        let e = source("broken").binary().expect_err("fails");
        assert!(e.contains("no such asset"), "{e}");
        let left: Vec<_> = std::fs::read_dir(dir.path().join("llama.cpp"))
            .expect("dir")
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n != "cpu" && n != "cuda")
            .collect();
        assert!(left.is_empty(), "{left:?}");
    }

    #[test]
    fn the_server_is_found_in_any_layout() {
        let dir = tempfile::tempdir().expect("tempdir");
        let name = if cfg!(windows) {
            "llama-server.exe"
        } else {
            "llama-server"
        };
        std::fs::create_dir_all(dir.path().join("build/bin")).expect("mkdir");
        std::fs::write(dir.path().join("build/bin").join(name), b"").expect("write");
        assert_eq!(
            find_server(dir.path()),
            Some(dir.path().join("build/bin").join(name))
        );
        assert!(Source::Path(dir.path().join("nope")).binary().is_err());
    }
}
