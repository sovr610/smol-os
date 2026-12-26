// SPDX-License-Identifier: GPL-3.0-or-later
//! Downloads against a mock Hub: an interrupted transfer resumes where it
//! stopped, a checksum mismatch is rejected, gated repositories ask for a
//! token, and the cache keeps `huggingface_hub`'s layout.

// The client needs TLS support compiled in, even for plain HTTP (D-065).
#![cfg(feature = "tls")]

mod common;

use common::{COMMIT, MockHub, git_oid, sha256};
use secrecy::SecretString;
use termos_models::cache::{Cache, Progress, PullError};
use termos_models::hub::{Hub, HubError, RepoFile};

fn content(n: usize) -> Vec<u8> {
    (0..n).map(|i| (i * 7 % 251) as u8).collect()
}

fn rt() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime")
}

#[test]
fn an_interrupted_download_resumes() {
    let hub_srv = MockHub::start();
    let model = content(300_000);
    hub_srv.add("org/tiny-GGUF", "tiny-Q4_K_M.gguf", &model);
    hub_srv.add("org/tiny-GGUF", "README.md", b"# tiny\n");
    hub_srv
        .state
        .lock()
        .expect("lock")
        .cut_after
        .insert("tiny-Q4_K_M.gguf".into(), 100_000);
    let dir = tempfile::tempdir().expect("tempdir");
    let cache = Cache::new(dir.path().to_owned());
    let hub = Hub::at(&hub_srv.base, None).expect("hub");
    let rt = rt();
    let commit = rt
        .block_on(hub.commit("org/tiny-GGUF", "main"))
        .expect("commit");
    assert_eq!(commit, COMMIT);
    let files = rt
        .block_on(hub.files("org/tiny-GGUF", &commit))
        .expect("files");
    assert_eq!(files.len(), 2);
    let gguf = files
        .iter()
        .find(|f| f.path.ends_with(".gguf"))
        .expect("gguf");
    assert_eq!(gguf.sha256.as_deref(), Some(sha256(&model).as_str()));

    // The first try is cut off at 100 000 bytes; the part is kept.
    let mut last = Progress {
        done: 0,
        total: 0,
        resumed: 0,
    };
    let err = rt
        .block_on(cache.pull(&hub, "org/tiny-GGUF", &commit, gguf, &mut |p| last = p))
        .expect_err("cut off");
    assert!(err.to_string().contains("resume"), "{err}");
    let partial = cache
        .repo_dir("org/tiny-GGUF")
        .join("blobs")
        .join(format!("{}.incomplete", sha256(&model)));
    assert_eq!(
        std::fs::metadata(&partial).expect("part kept").len(),
        100_000
    );

    // The second asks for the rest only, and the result checks out.
    let path = rt
        .block_on(cache.pull(&hub, "org/tiny-GGUF", &commit, gguf, &mut |p| last = p))
        .expect("resumed");
    assert_eq!(last.resumed, 100_000);
    assert_eq!(last.done, 300_000);
    let log = hub_srv.state.lock().expect("lock").log.clone();
    assert!(
        log.iter()
            .any(|(p, r)| p.ends_with("tiny-Q4_K_M.gguf") && r.as_deref() == Some("bytes=100000-")),
        "{log:?}"
    );
    assert_eq!(std::fs::read(&path).expect("read"), model);
    assert!(!partial.exists());
    assert_eq!(
        path,
        cache
            .snapshot_dir("org/tiny-GGUF", COMMIT)
            .join("tiny-Q4_K_M.gguf")
    );
    #[cfg(unix)]
    assert_eq!(
        std::fs::read_link(&path).expect("a link"),
        std::path::PathBuf::from(format!("../../blobs/{}", sha256(&model)))
    );

    // A small file is checked against its git blob id.
    let readme = files
        .iter()
        .find(|f| f.path == "README.md")
        .expect("readme");
    assert_eq!(readme.git_oid, git_oid(b"# tiny\n"));
    let p = rt
        .block_on(cache.pull(&hub, "org/tiny-GGUF", &commit, readme, &mut |_| {}))
        .expect("readme");
    assert_eq!(std::fs::read(p).expect("read"), b"# tiny\n");

    // Pulling again downloads nothing.
    let before = hub_srv.state.lock().expect("lock").log.len();
    rt.block_on(cache.pull(&hub, "org/tiny-GGUF", &commit, gguf, &mut |_| {}))
        .expect("cached");
    assert_eq!(hub_srv.state.lock().expect("lock").log.len(), before);

    let repos = cache.repos();
    assert_eq!(repos.len(), 1);
    assert_eq!(repos[0].repo, "org/tiny-GGUF");
    assert_eq!(repos[0].snapshots[0].size(), 300_000 + 7);
}

#[test]
fn a_checksum_mismatch_is_rejected() {
    let hub_srv = MockHub::start();
    let model = content(50_000);
    hub_srv.add("org/bad", "bad-Q8_0.gguf", &model);
    hub_srv
        .state
        .lock()
        .expect("lock")
        .corrupt
        .push("bad-Q8_0.gguf".into());
    let dir = tempfile::tempdir().expect("tempdir");
    let cache = Cache::new(dir.path().to_owned());
    let hub = Hub::at(&hub_srv.base, None).expect("hub");
    let rt = rt();
    let files = rt.block_on(hub.files("org/bad", COMMIT)).expect("files");
    let err = rt
        .block_on(cache.pull(&hub, "org/bad", COMMIT, &files[0], &mut |_| {}))
        .expect_err("mismatch");
    assert!(matches!(err, PullError::Checksum { .. }), "{err}");
    let blobs = cache.repo_dir("org/bad").join("blobs");
    assert_eq!(
        std::fs::read_dir(&blobs).expect("blobs").count(),
        0,
        "nothing kept"
    );
    assert!(
        !cache
            .snapshot_dir("org/bad", COMMIT)
            .join("bad-Q8_0.gguf")
            .exists()
    );
}

#[test]
fn gated_repositories_need_a_token_and_get_it() {
    let hub_srv = MockHub::start();
    hub_srv.add("org/gated", "m.gguf", &content(10));
    hub_srv.state.lock().expect("lock").token = Some("hf_test_token".into());
    let rt = rt();
    let anon = Hub::at(&hub_srv.base, None).expect("hub");
    let err = rt
        .block_on(anon.commit("org/gated", "main"))
        .expect_err("gated");
    assert!(matches!(err, HubError::Gated { .. }), "{err}");
    assert!(err.to_string().contains("HF_TOKEN"));
    let with = Hub::at(
        &hub_srv.base,
        Some(SecretString::from("hf_test_token".to_owned())),
    )
    .expect("hub");
    assert_eq!(
        rt.block_on(with.commit("org/gated", "main"))
            .expect("commit"),
        COMMIT
    );
    let err = rt
        .block_on(with.commit("org/missing", "main"))
        .expect_err("missing");
    assert!(matches!(err, HubError::NotFound { .. }), "{err}");
}

#[test]
fn removing_and_collecting() {
    let hub_srv = MockHub::start();
    hub_srv.add("org/a", "a-Q4_0.gguf", &content(4000));
    hub_srv.add("org/b", "b-Q4_0.gguf", &content(6000));
    let dir = tempfile::tempdir().expect("tempdir");
    let cache = Cache::new(dir.path().to_owned());
    let hub = Hub::at(&hub_srv.base, None).expect("hub");
    let rt = rt();
    for repo in ["org/a", "org/b"] {
        let files = rt.block_on(hub.files(repo, COMMIT)).expect("files");
        rt.block_on(cache.pull(&hub, repo, COMMIT, &files[0], &mut |_| {}))
            .expect("pull");
    }
    // An orphan blob is collected.
    let orphan = cache.repo_dir("org/a").join("blobs").join("deadbeef");
    std::fs::write(&orphan, b"x").expect("orphan");
    let (_, removed) = cache.gc(None);
    assert!(
        removed.iter().any(|r| r.contains("deadbeef")),
        "{removed:?}"
    );
    assert!(!orphan.exists());
    // Over a size limit, the least recently used repository goes.
    termos_models::cache::touch(&cache.snapshot_dir("org/b", COMMIT));
    std::thread::sleep(std::time::Duration::from_millis(20));
    termos_models::cache::touch(&cache.snapshot_dir("org/a", COMMIT));
    let (_, removed) = cache.gc(Some(5000));
    assert_eq!(removed, ["org/b"]);
    assert!(cache.remove("org/a").expect("rm") > 0);
    assert!(cache.repos().is_empty());
}

#[test]
fn the_model_is_chosen_not_what_belongs_to_it() {
    use termos_core::config::models::Context;
    use termos_hw::accel::Accelerators;
    use termos_models::catalog::{self, Kind, ModelRef};
    use termos_models::gguf::{self, Value as G};

    // A repository as they are today: what drafts answers is in a folder that
    // comes first by name, and is quantized the same.
    let hub_srv = MockHub::start();
    let header = |layers| {
        gguf::build(
            &[
                ("general.architecture", G::Str("llama".into())),
                ("llama.block_count", G::U64(layers)),
                ("llama.context_length", G::U64(65_536)),
                ("llama.embedding_length", G::U64(64)),
                ("llama.attention.head_count", G::U64(4)),
            ],
            0,
        )
    };
    let mut model = header(2);
    model.extend(std::iter::repeat_n(7u8, 200_000));
    hub_srv.add("org/m-GGUF", "MTP/mtp-m-Q4_0.gguf", &header(1));
    hub_srv.add("org/m-GGUF", "m-Q4_0.gguf", &model);
    let hub = Hub::at(&hub_srv.base, None).expect("hub");
    let hw = Accelerators {
        memory_total: 8 << 30,
        memory_available: 8 << 30,
        ..Accelerators::default()
    };
    for name in ["org/m-GGUF:q4_0", "org/m-GGUF"] {
        let r = ModelRef::parse(name, None).expect("reference");
        let planned = rt().block_on(catalog::plan(&hub, &r, &hw, false, Context::Auto));
        let file = "m-Q4_0.gguf".to_owned();
        assert_eq!(planned.expect("a plan").kind, Kind::Gguf { file });
    }
}

#[test]
fn a_search_says_the_licence_and_can_leave_out_large_models() {
    let hub_srv = MockHub::start();
    hub_srv.add("org/coder-GGUF", "coder-Q4_K_M.gguf", b"x");
    hub_srv.add("org/talker-GGUF", "talker-Q4_K_M.gguf", b"x");
    let about = |v| ("org/coder-GGUF".to_owned(), v);
    hub_srv.state.lock().expect("lock").about.extend([about(
        serde_json::json!({"tags": ["gguf", "license:apache-2.0"], "gated": "manual"}),
    )]);
    let hub = Hub::at(&hub_srv.base, None).expect("hub");
    let rt = rt();
    let found = rt
        .block_on(hub.search_up_to("", true, 7, Some(12)))
        .expect("found");
    assert_eq!(found.len(), 2);
    assert_eq!(found[0].licence(), Some("apache-2.0"));
    assert!(found[0].is_gated() && !found[1].is_gated());
    assert_eq!(found[1].licence(), None);
    let asked = hub_srv.state.lock().expect("lock").log[0].0.clone();
    for part in [
        "filter=gguf",
        "limit=7",
        "num_parameters=max%3A12B",
        "expand=tags",
    ] {
        assert!(asked.contains(part), "{asked}");
    }
    let found = rt.block_on(hub.search("CODER", true, 7)).expect("found");
    assert_eq!(found.len(), 1);
    let asked = hub_srv.state.lock().expect("lock").log[1].0.clone();
    assert!(!asked.contains("num_parameters"), "{asked}");
}

/// The repository's one file, and where its unfinished download is.
fn one(srv: &MockHub, cache: &Cache, model: &[u8]) -> (Hub, RepoFile, std::path::PathBuf) {
    srv.add("org/one", "one-Q4_K_M.gguf", model);
    let hub = Hub::at(&srv.base, None).expect("hub");
    let files = rt().block_on(hub.files("org/one", COMMIT)).expect("files");
    let blobs = cache.repo_dir("org/one").join("blobs");
    std::fs::create_dir_all(&blobs).expect("mkdir");
    let part = blobs.join(format!("{}.incomplete", sha256(model)));
    (hub, files[0].clone(), part)
}

/// The start page and `termos model pull` in a pane, at the same time: both
/// wrote into the same file, and gigabytes were thrown away.
#[test]
fn one_file_is_fetched_by_one_at_a_time() {
    let srv = MockHub::start();
    let model = content(400_000);
    let dir = tempfile::tempdir().expect("tempdir");
    let cache = Cache::new(dir.path().to_owned());
    let (hub, file, part) = one(&srv, &cache, &model);
    srv.state.lock().expect("lock").slow = Some(std::time::Duration::from_millis(30));
    let rt = rt();
    let second = std::cell::RefCell::new(None);
    let went = rt.block_on(async {
        let begun = tokio::sync::Notify::new();
        let mut on = |_| begun.notify_one();
        let first = cache.pull(&hub, "org/one", COMMIT, &file, &mut on);
        let other = async {
            begun.notified().await;
            let mut on = |_| {};
            let went = cache.pull(&hub, "org/one", COMMIT, &file, &mut on).await;
            *second.borrow_mut() = Some(went);
        };
        tokio::join!(first, other).0
    });
    let path = went.expect("the first one is not disturbed");
    assert!(std::fs::read(path).expect("read") == model);
    let second = second.into_inner().expect("it was tried");
    assert!(matches!(second, Err(PullError::Busy { .. })), "{second:?}");
    assert!(!part.exists());
    // Afterwards it is simply there.
    let again = rt.block_on(cache.pull(&hub, "org/one", COMMIT, &file, &mut |_| {}));
    assert!(again.is_ok());
}

/// More than the whole file is there (two wrote at once, before): it is not
/// kept in front of the new download.
#[test]
fn too_much_of_a_file_is_thrown_away() {
    let srv = MockHub::start();
    let model = content(50_000);
    let dir = tempfile::tempdir().expect("tempdir");
    let cache = Cache::new(dir.path().to_owned());
    let (hub, file, part) = one(&srv, &cache, &model);
    std::fs::write(&part, vec![1u8; 60_000]).expect("write");
    let path = rt()
        .block_on(cache.pull(&hub, "org/one", COMMIT, &file, &mut |_| {}))
        .expect("downloaded");
    assert!(std::fs::read(path).expect("read") == model, "spoiled");
}

/// What is here of a large model takes a while to read. It is shown at once,
/// and between the pieces the user can stop it.
#[test]
fn reading_what_is_here_can_be_stopped() {
    use std::future::Future as _;
    use std::task::Poll;
    let srv = MockHub::start();
    let model = content(9_000_000);
    let dir = tempfile::tempdir().expect("tempdir");
    let cache = Cache::new(dir.path().to_owned());
    let (_, file, part) = one(&srv, &cache, &model);
    std::fs::write(&part, &model[..8_000_000]).expect("write");
    // Nobody is there: once all is read, the download fails at once.
    let nobody = Hub::at("http://127.0.0.1:9", None).expect("hub");
    let mut done = Vec::new();
    let reads = rt().block_on(async {
        let mut on = |p: Progress| done.push(p.done);
        let mut pull = std::pin::pin!(cache.pull(&nobody, "org/one", COMMIT, &file, &mut on));
        let mut times = 0;
        std::future::poll_fn(|cx| {
            times += 1;
            match pull.as_mut().poll(cx) {
                Poll::Pending if times < 7 => Poll::Pending,
                Poll::Pending => Poll::Ready(true),
                Poll::Ready(_) => Poll::Ready(false),
            }
        })
        .await
    });
    assert!(reads, "it was read to its end in one go");
    assert_eq!(done, [8_000_000]);
}

/// A refusal leaves nothing behind that looks like a download.
#[test]
fn a_refused_file_leaves_nothing_behind() {
    let srv = MockHub::start();
    let dir = tempfile::tempdir().expect("tempdir");
    let cache = Cache::new(dir.path().to_owned());
    let (hub, file, part) = one(&srv, &cache, &content(5_000));
    srv.state.lock().expect("lock").token = Some("fixture".into());
    let went = rt().block_on(cache.pull(&hub, "org/one", COMMIT, &file, &mut |_| {}));
    assert!(matches!(went, Err(PullError::Hub(_))), "{went:?}");
    assert!(!part.exists());
}
