# Releasing TermOS

A release is a `v<version>` tag. The `release` workflow (D-077) builds
everything, checks it against the tag, and leaves a **draft** release on
GitHub for you to read through and publish.

## What a release carries

| File | What it is |
| --- | --- |
| `termos-<v>-linux-x86_64.tar.gz`, `…-linux-aarch64.tar.gz` | TermOS for a terminal on Linux (glibc 2.31 or newer) |
| `termos-<v>-linux-x86_64-musl.tar.gz`, `…-aarch64-musl.tar.gz` | The same, static: any Linux (no NVIDIA readings, D-079) |
| `termos-<v>-macos-arm64.tar.gz`, `…-macos-x86_64.tar.gz` | macOS 11 or newer |
| `termos-<v>-windows-x86_64.zip` | Windows 10 1809 or newer |
| `termos_<v>_amd64.deb`, `…_arm64.deb` | Debian and Ubuntu packages (glibc 2.31 or newer), with completions and the man page |
| `termos-<v>-1.x86_64.rpm`, `…aarch64.rpm` | Fedora packages, the same |
| `termos-<v>-x86_64.iso` | The live ISO: try TermOS, then `termos install` |
| `termos-<v>-<board>.img.zst` | Disk images: x86_64, aarch64-virt, rpi5, rpi4, rpi3, rpi-zero2w |
| `termos-<board>-<v>.raucb` | Update bundles, which `termos update` fetches |
| `termos-<v>-<board>-legal-info.tar.xz` | Buildroot's license report for each image |
| `SHA256SUMS` | Checksums of all of the above |

Every file also has a build attestation (Sigstore, through GitHub), so
anyone can check where it was built:

```sh
gh attestation verify termos-0.2.0-x86_64.iso --repo sovr610/smol-os \
  --signer-workflow sovr610/smol-os/.github/workflows/release.yml \
  --source-ref refs/tags/v0.2.0
```

The last two lines matter: without them, a file would pass too that another
workflow of this repository made, or a changed `release.yml` on some branch.

The programs are not code-signed for macOS or Windows yet
(D-077); docs/getting-started.md says how to open them anyway.

## The signing keys (once)

Update bundles are signed with your key, and images only install bundles
whose signature leads back to your CA (D-078). Make a CA and a signing
certificate for code signing, and keep `ca.key` somewhere safe and offline:
with it you can make a new signing certificate later.

Do it in a new folder **outside** the repository, so that no key is ever committed. It
needs `openssl`, which Linux and macOS have; on Windows use WSL.

```sh
openssl req -x509 -newkey rsa:4096 -nodes -days 7300 \
  -subj "/O=TermOS/CN=TermOS update CA" \
  -addext basicConstraints=critical,CA:TRUE -addext keyUsage=critical,keyCertSign,cRLSign \
  -keyout ca.key -out ca.pem
openssl req -newkey rsa:4096 -nodes -subj "/O=TermOS/CN=TermOS updates" \
  -keyout signing.key -out signing.csr
cat > signing.ext <<'EOF'
basicConstraints = critical, CA:FALSE
keyUsage = critical, digitalSignature
extendedKeyUsage = critical, codeSigning
subjectKeyIdentifier = hash
authorityKeyIdentifier = keyid, issuer
EOF
openssl x509 -req -in signing.csr -CA ca.pem -CAkey ca.key -CAcreateserial \
  -days 3650 -extfile signing.ext -out signing.pem
```

Then give GitHub three things. `ca.key` is not among them.

| What | File | Where |
| --- | --- | --- |
| `TERMOS_RAUC_CA` | `ca.pem` | a **variable** of the repository: it is no secret, every image carries it |
| `TERMOS_RAUC_CERT` | `signing.pem` | a **secret** of the environment `release` |
| `TERMOS_RAUC_KEY` | `signing.key` | a **secret** of the environment `release` |

"Protections on GitHub" below goes through it click by click. Without the
variable a release stops at once. Without the secrets it stops when it comes to
sign the bundles, after about an hour and a half, and says which one is
missing; set them and choose **Re-run jobs** → **Re-run failed jobs**, and
nothing is built again. A release must not carry images that trust a throwaway
key.

The images are built with the CA alone. The key is used by one short job
(`sign`) on a fresh machine, where nothing of Buildroot ran. The job also
checks each bundle as an image does, and that the image in it trusts your CA.

To build signed images by hand, point `TERMOS_RAUC_KEYRING`,
`TERMOS_RAUC_CERT` and `TERMOS_RAUC_KEY` at the three files before
`cargo xtask image build`. Without them, `cargo xtask image` makes
development keys in `target/image/keys/`; images built with those accept
only bundles made with them.

## Protections on GitHub (once)

Three settings that only the owner of the repository can make (D-163). Make the first
before the first tag; it needs the files from above. The
workflows run without them, but then:

1. The signing key is in reach of everybody who can push a workflow.
2. An action can be used by a tag, which its owner, or who has taken it over,
   can move to other code.
3. The history of the default branch, or what a release's tag points to, can
   be rewritten.

The names of buttons are those of GitHub's documentation of December 2026.
They were read there, not tried on this repository; three are not in it and
are marked with (?). Where a page looks different, go by what the step is for.

All three are for a public repository. If this one is ever made private, the
Free plan has neither the first nor the third (the environment's secrets are
gone too), and Pro and Team have the first without your click.

Begin each time on the repository's page, <https://github.com/sovr610/smol-os>,
with **Settings** in the row of tabs under the repository's name. (Not the
settings of your account, behind your picture.)

### 1. The signing key opens for a release, with your click

**The CA, as a variable**

1. In the left sidebar, under "Security and quality": **Secrets and
   variables**, then **Actions**.
2. The tab **Variables**, then **New repository variable**.
3. Name: `TERMOS_RAUC_CA`. Value: all of `ca.pem`, from
   `-----BEGIN CERTIFICATE-----` to `-----END CERTIFICATE-----`. One
   certificate only.
4. **Add variable**.

**The environment**

1. In the left sidebar: **Environments**, then **New environment**. If a
   `release` is there already, a tag has made it, without any protection:
   click its name and go on with step 3.
2. Name: `release`, exactly so. **Configure environment**.
3. Tick **Required reviewers**, type your user name in the field and choose
   yourself. Leave **Prevent self-review** off: you push the tag yourself, and
   could not say yes to it.
4. Take the tick from **Allow administrators to bypass configured protection
   rules**.
5. **Save protection rules**.
6. In the menu **Deployment branches** (or "Deployment branches and tags"),
   choose **Selected branches and tags**. Click **Add deployment branch or tag
   rule**. "Ref type": **Tag**. Name pattern: `v*`. **Add rule**. No branch is
   in the list, so no branch gets the key.
7. Under **Environment secrets**: **Add environment secret**. Name:
   `TERMOS_RAUC_CERT`. Value: all of `signing.pem`. **Add secret**.
8. The same for `TERMOS_RAUC_KEY`, with all of `signing.key`.
9. If you had set secrets with these names before, delete the old ones: left
   sidebar, **Secrets and variables** → **Actions**, tab **Secrets**, the bin
   beside each `TERMOS_RAUC_…` under "Repository secrets". A secret there is
   in reach of every workflow on every branch.

**See that it works.** With the first tag (make it a release candidate, see
"Making a release"): when everything is built, the run stops at **Sign the
update bundles** and waits. Its page (**Actions** → **Release** → the run) says
that a review is requested. Click **Review deployments**, tick `release`, then
**Approve and deploy**. Say yes only to a tag that you made: **Reject** ends the
release, and nothing is signed. If the run did not stop there, step 3 is
missing.

**Undo.** Environments → the bin beside `release` → **I understand, delete this
environment**. That deletes the two secrets in it as well; keep your files.

### 2. Actions only by their full commit

Our workflows name each action by its commit, and `cargo xtask check-todos`
refuses others. This setting makes GitHub refuse them too, on every branch.

Do it only when the default branch has workflows with commits (look at any
file in `.github/workflows`: behind `uses:` are 40 digits and letters, not
`@v5`). Branches from before that, Dependabot's too, no longer run their checks
until they are brought up to date.

1. In the left sidebar: **Actions**, then **General**.
2. Under "Actions permissions", tick **Require actions to be pinned to a
   full-length commit SHA**. Leave the choice above it as it is.
3. **Save**.

**See that it works.** First, that ours run: tab **Actions** → **Languages** →
**Run workflow**, type `["go"]` for the languages, **Run workflow**. It must
begin and turn green. Then, if you like, that others do not: make a branch
`pins-try` with a file `.github/workflows/pins-try.yml`:

```yaml
on: push
jobs:
  try:
    runs-on: ubuntu-24.04
    steps:
      - uses: actions/checkout@v7
```

Its run must fail before it does anything, with a message about the full
commit SHA. Delete the branch afterwards.

**Undo.** The same page: take the tick away, **Save**.

### 3. Nobody rewrites the default branch or a release's tag

Two rulesets. Neither asks for pull requests or checks: ordinary pushes to the
default branch go on as before.

**The default branch**

1. In the left sidebar, under "Code, planning, and automation": **Rulesets**,
   then **Rulesets** again.
2. **New ruleset** → **New branch ruleset**.
3. "Ruleset name": `default branch`.
4. The button that says **Disabled** is the enforcement status: change it to
   **Active**.
5. Leave the "Bypass list" empty. Then the rules hold for you as well, and for
   every program that works with a token of yours.
6. "Target branches": **Add a target** → **Include default branch** (?).
7. "Branch protections": exactly these two are ticked, as they are from the
   beginning:
   - **Restrict deletions**
   - **Block force pushes**

   Above all leave these off: **Require a pull request before merging**,
   **Require status checks before merging** and **Restrict updates**. With any
   of them, nobody can push to the default branch directly any more.
8. **Create**.

**The tags of releases**

1. **Rulesets** again, **New ruleset** → **New tag ruleset**.
2. "Ruleset name": `release tags`. Status: **Active**. "Bypass list": empty.
3. "Target tags": **Add a target** → **Include by pattern** (?). Type `v*`,
   then **Add inclusion pattern** (?).
4. "Tag protections": tick these three, and nothing else:
   - **Restrict updates**: a tag stays on its commit
   - **Restrict deletions**: it is not made anew somewhere else
   - **Block force pushes**

   Leave **Restrict creations** off, or you cannot make a release.
5. **Create**.

A tag with a mistake can then not be used again. Take the next number
(`v0.2.0-rc.2`); numbers cost nothing.

**See that it works.** <https://github.com/sovr610/smol-os/rules> lists both as
active. To try them without touching anything that matters, open each ruleset,
add the target `rules-try` as a pattern, **Save changes**, and then:

```sh
git push origin HEAD:refs/heads/rules-try      # works
git push origin --delete refs/heads/rules-try  # must be refused
git push origin HEAD:refs/tags/rules-try       # works
git push origin --delete refs/tags/rules-try   # must be refused
```

Take `rules-try` out of both rulesets again, and the two delete commands work.
(The new branch starts our workflows once, as every push does. You can cancel
them under **Actions**.)
Then push a small commit to the default branch as usual: it must go through.

**Undo.** Open the ruleset, change **Active** to **Disabled**, **Save
changes**. To remove it: the three dots beside its name → **Delete ruleset**.
You need this once if the default branch is to get another name.

### What they do not stop

Somebody who is signed in as you, or has a token of yours with rights over the
repository's settings, can switch all of this off; a token that may approve
deployments can also give your click. So give programs tokens for one
repository, with only the rights they need. And a commit is only as good as
what it holds: read what Dependabot proposes before you merge it. It waits
seven days after a new version, because bad ones are mostly found by then.

## Rehearsing

The workflow can also be run by hand (Actions → Release → Run workflow),
and runs by itself when a push changes it or a patched crate
(`third_party/`) on any branch. It builds and packages the same files,
named `…-<version>-rehearsal…`, and keeps them as the run's artifact for a
week instead of making a release; nothing is attested. The images (about an
hour and a half) are built only when the run asks for them. They trust
development keys, and their bundles are signed with those by the script that
signs a release's: do one rehearsal with images before the first release, as
that script is tried nowhere else.

A rehearsal never gets your keys or a token that can write to the repository,
whoever starts it. The jobs with those run for a tag only.

## Package channels

The `.deb` and `.rpm` are made by the `release` workflow itself, and each
is installed on a clean Ubuntu, Debian or Fedora (x86_64 and arm64) before
the draft is made. The other channels follow once you **publish** the
release: the `packages` workflow fills in each manifest from the release's
`SHA256SUMS` and installs it on a clean runner. Then a second job publishes it
if that channel's secret is set (Secrets and variables → Actions); without the
secret it says so in a notice and stops. A pre-release (`v0.2.0-rc.1`) is
tested and not published; the AUR's package is left out, as Arch has no such
versions.

These secrets are in reach of everybody who can push a workflow to any branch.
So give each token only what its channel needs.

| Channel | Secret | What it needs |
| --- | --- | --- |
| Homebrew | `HOMEBREW_TAP_TOKEN` | A repository `sovr610/homebrew-termos` and a fine-grained token that may write its contents |
| Scoop | `SCOOP_BUCKET_TOKEN` | A repository `sovr610/scoop-termos` and a token that may write its contents |
| winget | `WINGET_TOKEN` | A classic token with `public_repo`, for `wingetcreate` to open a pull request to microsoft/winget-pkgs from your fork |
| AUR | `AUR_SSH_KEY` | An AUR account that owns `termos-bin`, and the private half of the SSH key registered with it |
| Nix | none | The flake in this repository; `nix flake lock` once and commit `flake.lock` |

A classic token with `public_repo` can write to every public repository of its
account, this one too. For winget, a token of a second account that has
nothing but the fork is safer.

The manifests' sources are in `packaging/`; run the workflow by hand
(Actions → Packages → Run workflow, with the tag) to publish again.

## The gallery's key

The gallery (docs/gallery.md) trusts only keys built into TermOS. Make
the key once, offline, with a TermOS build:

```sh
termos gallery keygen gallery.key
```

It prints a line for `KEYS` in `crates/termos-apps/src/gallery.rs`;
commit it, and releases from then on trust the gallery. Keep
`gallery.key` with `ca.key`: entries are signed with it (`termos gallery
sign index.json --key gallery.key`) after you review them.

## Making a release

The very first tag should be a release candidate (`0.2.0-rc.1`): the jobs that
sign and publish run for a tag only, so nothing has tried them before. A
version with a `-` becomes a pre-release: `termos update` does not find it, and
the package channels do not get it.

1. Set the version in `Cargo.toml` (`[workspace.package] version`), run
   `cargo xtask ci`, and commit.
2. Tag the commit and push the tag:

   ```sh
   git tag v0.2.0
   git push origin v0.2.0
   ```

3. The `release` workflow builds for about an hour and a half (the images
   take the longest). If the tag and `Cargo.toml` disagree, it stops at
   once.
4. When everything is built and tested, it waits for you: **Review
   deployments** on the run's page, `release`, **Approve and deploy**. Then it
   signs the update bundles and makes the draft.
5. Read the draft on GitHub's releases page. Its text says only how to install: put
   above it what changes for users, and what may stop working, from
   `docs/release-notes/<version>.md`. Then publish it. TermOS
   machines see it the next time someone runs `termos update check`.

If a job fails for a reason outside (the network, a missing secret): **Re-run
jobs** → **Re-run failed jobs**, and say yes again if `sign` is among them. When
the job `Draft release` runs again it replaces its draft, with what you
changed in it; a published release it leaves alone.
