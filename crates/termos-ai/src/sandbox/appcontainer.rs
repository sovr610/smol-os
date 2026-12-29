// SPDX-License-Identifier: GPL-3.0-or-later
//! Windows: agent commands in an AppContainer (D-101, D-108), and plugins,
//! each in one of its own ([`super::plugin`], D-170).
//!
//! An AppContainer process reads what Windows lets every app read (the
//! system, Program Files) and nothing of the user's profile; it writes
//! nowhere it has not been granted, and has no network without the
//! `internetClient` capability. TermOS grants its container the
//! workspace and the `--write` folders (modify) and, read-only, the
//! toolchains a command needs: the folders on `PATH` inside the user's
//! profile (a `bin` or `shims` folder's parent, so `~/.cargo` and mise's
//! data come along), `~/.rustup`, the program itself when named by path,
//! and `--read` folders. Of a folder with something hidden in it
//! (`~/.cargo` with its `credentials.toml`), only what is around that.
//!
//! Granting a folder makes Windows rewrite the permissions of every file
//! in it, which takes a while for a big tree, so grants are kept (they
//! are for this container only) and recorded; `termos sandbox reset`
//! takes them all back and deletes the container.
//!
//! The command starts suspended in a job that ends with the helper, gets
//! the helper's console, and the helper waits for it and passes on its
//! exit code.

use std::path::{Path, PathBuf};

use termos_core::container;

use super::{Network, Spec, around};

/// The command line that has TermOS's helper run `argv` in the container:
/// what it may touch is granted by the helper, each folder where it is.
pub(super) fn helper_line(
    helper: &Path,
    spec: &Spec,
    binds: &[around::Bind],
    writable: &[PathBuf],
    protected: &[PathBuf],
    argv: &[String],
) -> Vec<String> {
    let mut v = vec![helper.display().to_string(), "sandbox-exec".into()];
    for w in writable {
        v.push("--write".into());
        v.push(w.display().to_string());
    }
    for r in &spec.readable {
        v.push("--read".into());
        v.push(r.display().to_string());
    }
    // Only what is granted can be read: these are for what is in there.
    for h in &spec.hidden {
        v.push("--hide".into());
        v.push(h.display().to_string());
    }
    // Nothing is mounted anywhere: each is granted where it really is.
    for b in binds {
        v.push(if b.write { "--write" } else { "--read" }.into());
        v.push(b.from.display().to_string());
    }
    for p in protected {
        v.push(
            if spec.git_writable {
                "--unprotect"
            } else {
                "--protect"
            }
            .into(),
        );
        v.push(p.display().to_string());
    }
    if spec.network == Network::Full {
        v.push("--net".into());
    }
    if spec.keep_env {
        v.push("--keep-env".into());
    }
    v.push("--".into());
    v.extend(argv.iter().cloned());
    v
}

/// A container, and the files in which TermOS writes down what it gave it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Place {
    pub name: String,
    pub record: PathBuf,
    /// Held while anything is granted or taken back, for whichever container:
    /// two that change one folder's list at once lose an entry.
    pub lock: PathBuf,
}

impl Place {
    pub(crate) fn agents(state_dir: &Path) -> Self {
        let dir = state_dir.join("sandbox");
        Self {
            name: container::for_agents(state_dir),
            record: dir.join("grants"),
            lock: dir.join("lock"),
        }
    }

    /// Of the plugin whose own folder is `data`, `<state>/plugins/<name>`. The
    /// record is beside it, where the plugin cannot write.
    pub(crate) fn plugin(data: &Path) -> Option<Self> {
        Some(Self {
            name: container::for_plugin(data)?,
            record: data.with_extension(RECORD),
            lock: data.parent()?.parent()?.join("sandbox").join("lock"),
        })
    }
}

/// No plugin's name has a dot.
const RECORD: &str = "grants";

/// The plugins that were given something, by their own folders in `root`.
pub(crate) fn plugins_with_grants(root: &Path) -> Vec<PathBuf> {
    let all = std::fs::read_dir(root).into_iter().flatten().flatten();
    let mut out: Vec<PathBuf> = all
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == RECORD))
        .map(|p| p.with_extension(""))
        .collect();
    out.sort();
    out
}

/// One argument quoted the way the C runtime reads a command line.
pub(crate) fn quote(arg: &str) -> String {
    if !arg.is_empty() && !arg.contains([' ', '\t', '\n', '\x0b', '"']) {
        return arg.to_owned();
    }
    let mut out = String::from('"');
    let mut backslashes = 0;
    for c in arg.chars() {
        match c {
            '\\' => backslashes += 1,
            '"' => {
                out.push_str(&"\\".repeat(backslashes * 2 + 1));
                out.push('"');
                backslashes = 0;
            }
            c => {
                out.push_str(&"\\".repeat(backslashes));
                backslashes = 0;
                out.push(c);
            }
        }
    }
    out.push_str(&"\\".repeat(backslashes * 2));
    out.push('"');
    out
}

/// The command line for `argv`.
pub(crate) fn command_line(argv: &[String]) -> String {
    argv.iter().map(|a| quote(a)).collect::<Vec<_>>().join(" ")
}

/// The toolchain folders to grant read access to: each `PATH` folder
/// inside `profile` (a `bin` or `shims` folder's parent instead, the
/// tool's home), and `~/.rustup`. Folders that do not exist are left out.
pub(crate) fn toolchain_folders(path: &[PathBuf], profile: &Path) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = Vec::new();
    let mut add = |p: PathBuf| {
        if p.is_dir() && p != profile && !out.iter().any(|o| p.starts_with(o)) {
            out.retain(|o| !o.starts_with(&p));
            out.push(p);
        }
    };
    for dir in path.iter().filter(|d| d.starts_with(profile)) {
        add(tool_home(dir).to_owned());
    }
    add(profile.join(".rustup"));
    out
}

/// The folder of the tool whose programs are in `dir`.
pub(crate) fn tool_home(dir: &Path) -> &Path {
    let name = dir.file_name().and_then(|n| n.to_str());
    let inner = ["bin", "shims"];
    match dir.parent() {
        Some(p) if name.is_some_and(|n| inner.iter().any(|i| n.eq_ignore_ascii_case(i))) => p,
        _ => dir,
    }
}

/// Adds to `out` what lets the container read `folder`, but for what is
/// `hidden` in there: where that is, the folder's names and each other thing
/// by itself. A program saves such a file by putting a new one in its place,
/// and that one has what its folder passes on: nothing.
pub(crate) fn read_around(folder: &Path, hidden: &[PathBuf], out: &mut Vec<Grant>) {
    let grant = |access| Grant {
        access,
        path: folder.to_owned(),
    };
    // As Windows compares names: `PATH` is often written in another case.
    let small = |p: &Path| PathBuf::from(p.to_string_lossy().to_lowercase());
    let here = small(folder);
    let inside: Vec<PathBuf> = hidden
        .iter()
        .map(|h| small(h))
        .filter(|h| *h != here && h.starts_with(&here))
        .collect();
    if inside.is_empty() {
        out.push(grant(Access::Read));
        return;
    }
    out.push(grant(Access::List));
    let mut entries: Vec<PathBuf> = std::fs::read_dir(folder)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .collect();
    entries.sort();
    for e in entries {
        // The names, not the paths: a hidden one is often written with `/`.
        let name = |p: &Path| small(Path::new(p.file_name().unwrap_or_default()));
        let its = name(&e);
        // An editor's copy has the same in it: `credentials.toml~`.
        let is_hidden = inside.iter().any(|h| {
            let named = its
                .to_string_lossy()
                .starts_with(&*name(h).to_string_lossy());
            h.parent() == Some(&here) && named
        });
        if !is_hidden {
            read_around(&e, hidden, out);
        }
    }
}

/// What the container may do with a folder.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Access {
    Read,
    /// The names in a folder, and nothing that is in it.
    List,
    Write,
    /// Not write, in a folder it may write (a repository's `.git`, D-131).
    Protect,
    /// Windows was at it, and may not have come to the end: to be taken back,
    /// and good for nothing until then.
    Begun,
}

/// A grant TermOS made, as recorded for `termos sandbox reset`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Grant {
    pub access: Access,
    pub path: PathBuf,
}

/// The record's lines: `w`, `r`, `l` (its names), `p` (protected) or `b`
/// (begun), a tab, the path.
pub(crate) fn parse_grants(text: &str) -> Vec<Grant> {
    text.lines()
        .filter_map(|l| {
            let (kind, path) = l.split_once('\t')?;
            let access = match kind {
                "w" => Access::Write,
                "r" => Access::Read,
                "l" => Access::List,
                "p" => Access::Protect,
                "b" => Access::Begun,
                _ => return None,
            };
            Some(Grant {
                access,
                path: PathBuf::from(path),
            })
        })
        .collect()
}

pub(crate) fn grant_line(g: &Grant) -> String {
    format!(
        "{}\t{}\n",
        match g.access {
            Access::Write => "w",
            Access::Read => "r",
            Access::List => "l",
            Access::Protect => "p",
            Access::Begun => "b",
        },
        g.path.display()
    )
}

/// Whether `want` is covered by what is already granted (the same or a
/// containing folder, with write if `want` needs it). A protected path
/// is only covered by itself.
pub(crate) fn covered(granted: &[Grant], want: &Grant) -> bool {
    use Access::{Begun, List, Protect, Read, Write};
    granted.iter().any(|g| match want.access {
        Protect | Begun => g == want,
        Write => g.access == Write && want.path.starts_with(&g.path),
        Read => matches!(g.access, Read | Write) && want.path.starts_with(&g.path),
        // Not by a folder that can be read: what is in there is not to be.
        List => g == want || g.access == Write && want.path.starts_with(&g.path),
    })
}

/// Whether `want` has to be granted. What was granted by itself is looked at
/// (`has`: it still has the container's entry), as something new can be in its
/// place: many programs save a file so, and Python can be installed anew.
pub(crate) fn is_missing(granted: &[Grant], want: &Grant, has: impl Fn(&Path) -> bool) -> bool {
    !covered(granted, want) || granted.contains(want) && !has(&want.path)
}

/// Whether the access list `sddl` has an entry of its own for the container
/// `sid`, none that its folder passes on.
pub(crate) fn has_entry(sddl: &str, sid: &str) -> bool {
    entries(sddl).any(|[kind, flags, _, who]| kind == "A" && !flags.contains("ID") && who == sid)
}

/// Whether what has the access list `sddl` can be read by every app, as all in
/// Program Files.
pub(crate) fn is_open_to_apps(sddl: &str) -> bool {
    const READS: u32 = 0x0012_00a9;
    let reads = |rights: &str| match rights.strip_prefix("0x") {
        Some(n) => u32::from_str_radix(n, 16).is_ok_and(|n| n & READS == READS),
        None => ["FA", "GA", "GRGX", "FRFX"].contains(&rights),
    };
    entries(sddl).any(|[kind, flags, rights, who]| {
        // `IO`: only for what is in it.
        kind == "A" && !flags.contains("IO") && reads(rights) && who == "AC"
    })
}

/// The entries of an access list: kind, flags, rights, for whom.
fn entries(sddl: &str) -> impl Iterator<Item = [&str; 4]> {
    let list = sddl.split_once("D:").map_or("", |(_, l)| l);
    list.split('(').skip(1).filter_map(|e| {
        let mut parts = e.split(')').next()?.split(';');
        let (kind, flags, rights) = (parts.next()?, parts.next()?, parts.next()?);
        Some([kind, flags, rights, parts.nth(2)?])
    })
}

#[cfg(windows)]
pub(crate) use sys::{Container, Run, is_in_use, is_open, probe, take_back};

#[cfg(windows)]
mod sys {
    use std::ffi::OsString;
    use std::io;
    use std::os::windows::ffi::OsStrExt as _;
    use std::path::{Path, PathBuf};

    use windows_sys::Win32::Foundation::{
        CloseHandle, DUPLICATE_SAME_ACCESS, DuplicateHandle, HANDLE, HLOCAL, LocalFree,
        WAIT_OBJECT_0,
    };
    use windows_sys::Win32::Security::Authorization::{
        ConvertSecurityDescriptorToStringSecurityDescriptorW, ConvertSidToStringSidW,
        EXPLICIT_ACCESS_W, GetNamedSecurityInfoW, NO_MULTIPLE_TRUSTEE, REVOKE_ACCESS,
        SDDL_REVISION_1, SE_FILE_OBJECT, SET_ACCESS, SetEntriesInAclW, SetNamedSecurityInfoW,
        TRUSTEE_IS_SID, TRUSTEE_IS_WELL_KNOWN_GROUP, TRUSTEE_W,
    };
    use windows_sys::Win32::Security::Isolation::{
        CreateAppContainerProfile, DeleteAppContainerProfile,
        DeriveAppContainerSidFromAppContainerName, GetAppContainerFolderPath,
    };
    use windows_sys::Win32::Security::{
        ACCESS_ALLOWED_ACE, ACE_HEADER, ACL, ACL_SIZE_INFORMATION, AclSizeInformation,
        AddAccessAllowedAceEx, AddAce, CreateWellKnownSid, DACL_SECURITY_INFORMATION, EqualSid,
        FreeSid, GetAce, GetAclInformation, GetLengthSid, INHERITED_ACE, InitializeAcl,
        NO_INHERITANCE, PROTECTED_DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID,
        SECURITY_CAPABILITIES, SECURITY_MAX_SID_SIZE, SID_AND_ATTRIBUTES,
        SUB_CONTAINERS_AND_OBJECTS_INHERIT, UNPROTECTED_DACL_SECURITY_INFORMATION,
        WinCapabilityInternetClientSid,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        DELETE, FILE_GENERIC_EXECUTE, FILE_GENERIC_READ, FILE_GENERIC_WRITE,
    };
    use windows_sys::Win32::System::Console::{
        GetStdHandle, STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, SetConsoleCtrlHandler,
    };
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
        SetInformationJobObject,
    };
    use windows_sys::Win32::System::Threading::{
        CREATE_SUSPENDED, CREATE_UNICODE_ENVIRONMENT, CreateProcessW,
        DeleteProcThreadAttributeList, EXTENDED_STARTUPINFO_PRESENT, GetCurrentProcess,
        GetExitCodeProcess, INFINITE, InitializeProcThreadAttributeList,
        LPPROC_THREAD_ATTRIBUTE_LIST, PROC_THREAD_ATTRIBUTE_SECURITY_CAPABILITIES,
        PROCESS_INFORMATION, ResumeThread, STARTF_USESTDHANDLES, STARTUPINFOEXW,
        UpdateProcThreadAttribute, WaitForSingleObject,
    };

    use super::{
        Access, Grant, Place, command_line, grant_line, has_entry, is_missing, is_open_to_apps,
        parse_grants,
    };

    /// `HRESULT_FROM_WIN32(ERROR_ALREADY_EXISTS)`.
    const ALREADY_EXISTS: i32 = 0x8007_00B7_u32 as i32;
    /// A capability SID's attribute: in force (`SE_GROUP_ENABLED`).
    const SE_GROUP_ENABLED: u32 = 0x4;

    fn wide(s: &std::ffi::OsStr) -> Vec<u16> {
        s.encode_wide().chain(std::iter::once(0)).collect()
    }

    /// An AppContainer SID, freed when dropped.
    struct Sid(PSID);

    impl Drop for Sid {
        #[allow(unsafe_code)]
        fn drop(&mut self) {
            // SAFETY: the SID came from CreateAppContainerProfile or
            // DeriveAppContainerSidFromAppContainerName, freed with FreeSid
            // once.
            unsafe { FreeSid(self.0) };
        }
    }

    /// The container's SID, making the container if needed.
    #[allow(unsafe_code)]
    fn container(name: &str) -> io::Result<Sid> {
        let wname = wide(name.as_ref());
        let (display, about) = if name.starts_with("TermOS.Plugin.") {
            ("TermOS plugin", "A plugin of TermOS")
        } else {
            ("TermOS agents", "Commands that TermOS's AI agents run")
        };
        let (display, about) = (wide(display.as_ref()), wide(about.as_ref()));
        let mut sid: PSID = std::ptr::null_mut();
        // SAFETY: valid strings, no capabilities, a place for the SID.
        let hr = unsafe {
            CreateAppContainerProfile(
                wname.as_ptr(),
                display.as_ptr(),
                about.as_ptr(),
                std::ptr::null(),
                0,
                &mut sid,
            )
        };
        if hr == ALREADY_EXISTS {
            // SAFETY: a valid name and a place for the SID.
            let hr = unsafe { DeriveAppContainerSidFromAppContainerName(wname.as_ptr(), &mut sid) };
            if hr < 0 {
                return Err(io::Error::other(format!(
                    "cannot find the container ({hr:#x})"
                )));
            }
        } else if hr < 0 {
            return Err(io::Error::other(format!(
                "cannot make the container ({hr:#x})"
            )));
        }
        Ok(Sid(sid))
    }

    /// Adds (or with `revoke`, removes) the container's access to `path`.
    #[allow(unsafe_code)]
    fn set_access(path: &Path, sid: &Sid, access: Access, revoke: bool) -> io::Result<()> {
        let wpath = wide(path.as_os_str());
        let mut old: *mut ACL = std::ptr::null_mut();
        let mut sd: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
        // SAFETY: a valid path; the DACL points into `sd`, freed below.
        let err = unsafe {
            GetNamedSecurityInfoW(
                wpath.as_ptr(),
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &mut old,
                std::ptr::null_mut(),
                &mut sd,
            )
        };
        if err != 0 {
            return Err(io::Error::from_raw_os_error(err as i32));
        }
        let rights = match access {
            // Not FILE_DELETE_CHILD here: it would let the container delete
            // or rename a protected folder. Everything inside inherits
            // DELETE, which is enough for the rest.
            Access::Write => FILE_GENERIC_READ | FILE_GENERIC_WRITE | FILE_GENERIC_EXECUTE | DELETE,
            Access::Read | Access::List | Access::Begun => FILE_GENERIC_READ | FILE_GENERIC_EXECUTE,
            Access::Protect => return set_protection(path, sid, !revoke),
        };
        let ea = EXPLICIT_ACCESS_W {
            grfAccessPermissions: if revoke { 0 } else { rights },
            grfAccessMode: if revoke {
                REVOKE_ACCESS
            } else {
                // Replaces what an earlier TermOS granted here.
                SET_ACCESS
            },
            grfInheritance: if path.is_dir() && access != Access::List {
                SUB_CONTAINERS_AND_OBJECTS_INHERIT
            } else {
                NO_INHERITANCE
            },
            Trustee: TRUSTEE_W {
                pMultipleTrustee: std::ptr::null_mut(),
                MultipleTrusteeOperation: NO_MULTIPLE_TRUSTEE,
                TrusteeForm: TRUSTEE_IS_SID,
                TrusteeType: TRUSTEE_IS_WELL_KNOWN_GROUP,
                ptstrName: sid.0.cast(),
            },
        };
        let mut new: *mut ACL = std::ptr::null_mut();
        // SAFETY: one entry, the old DACL (still owned by `sd`), and a place
        // for the new one, freed with LocalFree.
        let err = unsafe { SetEntriesInAclW(1, &ea, old, &mut new) };
        // SAFETY: `sd` came from GetNamedSecurityInfoW; `old` is not used
        // after this.
        unsafe { LocalFree(sd as HLOCAL) };
        if err != 0 {
            return Err(io::Error::from_raw_os_error(err as i32));
        }
        // SAFETY: a valid path and the new DACL; Windows passes inheritable
        // entries on to everything inside.
        let err = unsafe {
            SetNamedSecurityInfoW(
                wpath.as_ptr(),
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                new,
                std::ptr::null(),
            )
        };
        // SAFETY: `new` came from SetEntriesInAclW.
        unsafe { LocalFree(new as HLOCAL) };
        if err != 0 {
            return Err(io::Error::from_raw_os_error(err as i32));
        }
        Ok(())
    }

    /// Takes `path` out of what its folder passes on: everyone keeps the
    /// access they have, and the container only reads. (A deny entry does
    /// nothing: Windows skips those for a container.) With `on` false, the
    /// folder's access applies again.
    #[allow(unsafe_code)]
    fn set_protection(path: &Path, sid: &Sid, on: bool) -> io::Result<()> {
        let wpath = wide(path.as_os_str());
        let mut old: *mut ACL = std::ptr::null_mut();
        let mut sd: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
        // SAFETY: a valid path; the DACL points into `sd`, freed below.
        let err = unsafe {
            GetNamedSecurityInfoW(
                wpath.as_ptr(),
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &mut old,
                std::ptr::null_mut(),
                &mut sd,
            )
        };
        if err != 0 {
            return Err(io::Error::from_raw_os_error(err as i32));
        }
        let new = without_container(old, sid, on.then(|| path.is_dir()));
        let done = new.and_then(|mut new| {
            let inheritance = if on {
                PROTECTED_DACL_SECURITY_INFORMATION
            } else {
                UNPROTECTED_DACL_SECURITY_INFORMATION
            };
            // SAFETY: a valid path and an ACL built below; Windows passes
            // its entries on to everything inside.
            let err = unsafe {
                SetNamedSecurityInfoW(
                    wpath.as_ptr(),
                    SE_FILE_OBJECT,
                    DACL_SECURITY_INFORMATION | inheritance,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    new.as_mut_ptr().cast(),
                    std::ptr::null(),
                )
            };
            if err == 0 {
                Ok(())
            } else {
                Err(io::Error::from_raw_os_error(err as i32))
            }
        });
        // SAFETY: from GetNamedSecurityInfoW; `old` is not used after this.
        unsafe { LocalFree(sd as HLOCAL) };
        done
    }

    /// A copy of `old` without the container's entries, all of them the
    /// file's own, each once; with `reads` (whether for a folder), the
    /// container may read.
    #[allow(unsafe_code)]
    fn without_container(old: *const ACL, sid: &Sid, reads: Option<bool>) -> io::Result<Vec<u32>> {
        if old.is_null() {
            // No DACL: everyone has every access.
            return Err(io::Error::other("the file has no access list"));
        }
        let mut info = ACL_SIZE_INFORMATION::default();
        // SAFETY: a valid ACL and a buffer of the size given.
        if unsafe {
            GetAclInformation(
                old,
                (&raw mut info).cast(),
                std::mem::size_of::<ACL_SIZE_INFORMATION>() as u32,
                AclSizeInformation,
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: a valid SID.
        let sid_len = unsafe { GetLengthSid(sid.0) } as usize;
        let bytes =
            info.AclBytesInUse as usize + std::mem::size_of::<ACCESS_ALLOWED_ACE>() + sid_len;
        // Whole 32-bit words: an ACL is aligned to them.
        let mut new = vec![0u32; bytes.div_ceil(4)];
        let acl: *mut ACL = new.as_mut_ptr().cast();
        // SAFETY: a valid ACL.
        let revision = u32::from(unsafe { (*old).AclRevision });
        // SAFETY: a zeroed, aligned buffer of the size given.
        if unsafe { InitializeAcl(acl, (new.len() * 4) as u32, revision) } == 0 {
            return Err(io::Error::last_os_error());
        }
        let mut seen: Vec<Vec<u8>> = Vec::new();
        for i in 0..info.AceCount {
            let mut ace: *mut std::ffi::c_void = std::ptr::null_mut();
            // SAFETY: an index below the count, and a place for the pointer.
            if unsafe { GetAce(old, i, &mut ace) } == 0 {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: every entry starts with a header that has its size.
            let (kind, size) = unsafe {
                let h = ace.cast::<ACE_HEADER>();
                ((*h).AceType, usize::from((*h).AceSize))
            };
            // Allowed (0) and denied (1) entries: a header, the rights, the
            // SID. Others are kept as they are.
            // SAFETY: such an entry's SID starts at its ninth byte.
            let is_container =
                kind <= 1 && unsafe { EqualSid(ace.cast::<u8>().add(8).cast(), sid.0) } != 0;
            if is_container {
                continue;
            }
            // SAFETY: the entry's own size.
            let mut copy = unsafe { std::slice::from_raw_parts(ace.cast::<u8>(), size) }.to_vec();
            // The second byte is the flags. Its own now, not passed on.
            copy[1] &= !(INHERITED_ACE as u8);
            if seen.contains(&copy) {
                continue;
            }
            // SAFETY: a whole entry; the buffer has room for all of them.
            if unsafe { AddAce(acl, revision, u32::MAX, copy.as_ptr().cast(), size as u32) } == 0 {
                return Err(io::Error::last_os_error());
            }
            seen.push(copy);
        }
        if let Some(folder) = reads {
            let flags = if folder {
                SUB_CONTAINERS_AND_OBJECTS_INHERIT
            } else {
                NO_INHERITANCE
            };
            // SAFETY: a valid SID, and room for the entry (above).
            if unsafe {
                AddAccessAllowedAceEx(
                    acl,
                    revision,
                    flags,
                    FILE_GENERIC_READ | FILE_GENERIC_EXECUTE,
                    sid.0,
                )
            } == 0
            {
                return Err(io::Error::last_os_error());
            }
        }
        Ok(new)
    }

    /// The access list of `path`, as text.
    #[allow(unsafe_code)]
    pub(super) fn sddl(path: &Path) -> io::Result<String> {
        let wpath = wide(path.as_os_str());
        let mut sd: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
        // SAFETY: a valid path and a place for the descriptor, freed below.
        let err = unsafe {
            GetNamedSecurityInfoW(
                wpath.as_ptr(),
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &mut sd,
            )
        };
        if err != 0 {
            return Err(io::Error::from_raw_os_error(err as i32));
        }
        let mut text: windows_sys::core::PWSTR = std::ptr::null_mut();
        // SAFETY: the descriptor just read and a place for the string.
        let ok = unsafe {
            ConvertSecurityDescriptorToStringSecurityDescriptorW(
                sd,
                SDDL_REVISION_1,
                DACL_SECURITY_INFORMATION,
                &mut text,
                std::ptr::null_mut(),
            )
        };
        let failed = io::Error::last_os_error();
        // SAFETY: from GetNamedSecurityInfoW, not used after this.
        unsafe { LocalFree(sd as HLOCAL) };
        if ok == 0 {
            return Err(failed);
        }
        // SAFETY: the string just made, which ends with a zero.
        let out = unsafe { read_wide(text) };
        // SAFETY: as its document says.
        unsafe { LocalFree(text as HLOCAL) };
        Ok(out.to_string_lossy().into_owned())
    }

    /// Whether every app can read `path`.
    pub(crate) fn is_open(path: &Path) -> bool {
        sddl(path).is_ok_and(|s| is_open_to_apps(&s))
    }

    /// The text at `p`, up to its zero.
    ///
    /// # Safety
    /// `p` points to UTF-16 that ends with a zero.
    #[allow(unsafe_code)]
    unsafe fn read_wide(p: *const u16) -> OsString {
        // SAFETY: as the caller promises.
        unsafe {
            let len = (0..).take_while(|&i| *p.add(i) != 0).count();
            <OsString as std::os::windows::ffi::OsStringExt>::from_wide(std::slice::from_raw_parts(
                p, len,
            ))
        }
    }

    /// Waits until nobody else changes what a container may.
    fn alone(place: &Place) -> io::Result<std::fs::File> {
        let dirs = [place.lock.parent(), place.record.parent()];
        for dir in dirs.into_iter().flatten() {
            std::fs::create_dir_all(dir)?;
        }
        // Windows locks no file that was opened to append only.
        let mut open = std::fs::OpenOptions::new();
        let open = open.create(true).truncate(false).write(true);
        let file = open.open(&place.lock)?;
        file.lock()?;
        Ok(file)
    }

    /// A container that is there, and may have been given something.
    pub(crate) struct Container {
        place: Place,
        sid: Sid,
        /// The SID as text.
        name: String,
    }

    impl Container {
        /// Makes it, if needed.
        #[allow(unsafe_code)]
        pub(crate) fn make(place: Place) -> io::Result<Self> {
            let sid = container(&place.name)?;
            let mut text: windows_sys::core::PWSTR = std::ptr::null_mut();
            // SAFETY: a valid SID and a place for the string.
            if unsafe { ConvertSidToStringSidW(sid.0, &mut text) } == 0 {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: the string just made, which ends with a zero.
            let name = unsafe { read_wide(text) }.to_string_lossy().into_owned();
            // SAFETY: from ConvertSidToStringSidW, not used after this.
            unsafe { LocalFree(text as HLOCAL) };
            Ok(Self { place, sid, name })
        }

        /// Grants what `wanted` asks for that is not granted yet, and records
        /// it. `opens` hears of each that is about to be. A folder that cannot
        /// be given to read is left out and said, but an error if `whole`.
        pub(crate) fn grant(
            &self,
            wanted: &[Grant],
            whole: bool,
            opens: &dyn Fn(&Grant),
        ) -> io::Result<()> {
            let _alone = alone(&self.place)?;
            let file = &self.place.record;
            let mut granted = parse_grants(&std::fs::read_to_string(file).unwrap_or_default());
            let before = granted.clone();
            let has = |p: &Path| sddl(p).is_ok_and(|s| has_entry(&s, &self.name));
            for g in wanted {
                if !is_missing(&granted, g, has) || !g.path.exists() {
                    continue;
                }
                opens(g);
                // A folder an earlier TermOS granted has the right to delete
                // what is in it, protected or not: granted again without.
                if g.access == Access::Protect
                    && let Some(old) = before
                        .iter()
                        .find(|b| b.access == Access::Write && g.path.starts_with(&b.path))
                    && !granted
                        .iter()
                        .any(|p| p.access == Access::Protect && p.path.starts_with(&old.path))
                {
                    set_access(&old.path, &self.sid, Access::Write, false)?;
                }
                let known = granted.contains(g);
                let write = |all: &[Grant]| {
                    std::fs::write(file, all.iter().map(grant_line).collect::<String>())
                };
                // This helper can be stopped halfway through a big folder.
                let begun = Grant {
                    access: Access::Begun,
                    path: g.path.clone(),
                };
                if !known && g.access != Access::Protect && !granted.contains(&begun) {
                    granted.push(begun.clone());
                    write(&granted)?;
                }
                let done = set_access(&g.path, &self.sid, g.access, false);
                if done.is_ok() && !known {
                    // An earlier TermOS may have given all that is in it.
                    let old = |o: &Grant| g.access == Access::List && o.access == Access::Read;
                    granted.retain(|o| o.path != g.path || *o != begun && !old(o));
                    granted.push(g.clone());
                    write(&granted)?;
                } else if done.is_err() && granted.contains(&begun) {
                    // Refused at once: nothing was changed.
                    granted.retain(|o| *o != begun);
                    write(&granted)?;
                }
                match done {
                    Ok(()) => {}
                    // The workspace must be granted; a toolchain folder that
                    // cannot be (another user's, a protected one) is left out.
                    Err(e) if whole || matches!(g.access, Access::Write | Access::Protect) => {
                        return Err(io::Error::other(format!(
                            "cannot give the sandbox {}: {e}",
                            g.path.display()
                        )));
                    }
                    Err(e) => eprintln!(
                        "termos sandbox-exec: not readable inside: {}: {e}",
                        g.path.display()
                    ),
                }
            }
            Ok(())
        }

        /// Takes `path`'s protection back, and out of the record. The record
        /// goes first: if this helper is stopped halfway, the next command
        /// protects it again.
        fn unprotect(&self, path: &Path) -> io::Result<()> {
            let _alone = alone(&self.place)?;
            let file = &self.place.record;
            let text = std::fs::read_to_string(file).unwrap_or_default();
            let kept: String = parse_grants(&text)
                .iter()
                .filter(|g| !(g.access == Access::Protect && g.path == path))
                .map(grant_line)
                .collect();
            if kept != text {
                std::fs::write(file, kept)?;
            }
            set_access(path, &self.sid, Access::Protect, true)
        }

        /// Runs `argv` in the container and returns its exit code.
        pub(crate) fn run(&self, run: &Run<'_>) -> io::Result<u32> {
            // For [`is_in_use`].
            let _record = std::fs::File::open(&self.place.record);
            // Writable for this command only (a git command the user agreed
            // to).
            for path in run.unprotect {
                self.unprotect(path)?;
            }
            let code = run_contained(&self.sid, run);
            let again: Vec<Grant> = run
                .unprotect
                .iter()
                .map(|path| Grant {
                    access: Access::Protect,
                    path: path.clone(),
                })
                .collect();
            if !again.is_empty() {
                self.grant(&again, false, &|_| {})?;
            }
            code
        }

        /// The variables for a program inside: ours for which `keeps` says so,
        /// and its own temporary folder.
        pub(crate) fn variables(&self, keeps: &dyn Fn(&str) -> bool) -> Vec<(OsString, OsString)> {
            let temp = temp_dir(&self.name);
            let is_temp = |k: &str| k.eq_ignore_ascii_case("TEMP") || k.eq_ignore_ascii_case("TMP");
            let mut env: Vec<(OsString, OsString)> = std::env::vars_os()
                .filter(|(k, _)| {
                    k.to_str()
                        .is_none_or(|k| keeps(k) && !(temp.is_some() && is_temp(k)))
                })
                .collect();
            for name in ["TEMP", "TMP"] {
                env.extend(temp.iter().map(|t| (name.into(), t.clone().into())));
            }
            env
        }
    }

    /// A program for a container.
    pub(crate) struct Run<'a> {
        pub(crate) argv: &'a [String],
        /// Where it starts.
        pub(crate) folder: &'a Path,
        /// What it may change this once.
        pub(crate) unprotect: &'a [PathBuf],
        pub(crate) net: bool,
        pub(crate) env: &'a [(OsString, OsString)],
        /// Called when it is there, just before it begins.
        pub(crate) begins: &'a dyn Fn(),
    }

    /// `sandbox-exec --probe`: whether the container can be made.
    pub(crate) fn probe(state_dir: &Path) -> Result<(), String> {
        container(&Place::agents(state_dir).name)
            .map(drop)
            .map_err(|e| e.to_string())
    }

    /// Takes back every recorded grant and deletes the container, unless
    /// `still` says that it is needed. Returns how many grants were taken back.
    /// What could not be stays in the record, for the next time.
    pub(crate) fn take_back(place: &Place, still: &dyn Fn() -> bool) -> io::Result<usize> {
        let _alone = alone(place)?;
        if still() {
            return Ok(0);
        }
        let mut grants = parse_grants(&std::fs::read_to_string(&place.record).unwrap_or_default());
        let (all, mut failed) = (grants.len(), Vec::new());
        if !grants.is_empty() {
            let sid = container(&place.name)?;
            grants.retain(|g| {
                // A folder that is gone has nothing left to take back.
                if g.path.exists()
                    && let Err(e) = set_access(&g.path, &sid, g.access, true)
                {
                    failed.push(format!("{}: {e}", g.path.display()));
                    return true;
                }
                false
            });
        }
        let deleted = delete(&place.name);
        if let Err(e) = &deleted {
            tracing::warn!("cannot delete the container {}: {e}", place.name);
        }
        let gone = std::fs::exists(&place.record).is_ok_and(|there| !there);
        match grants.is_empty() && deleted.is_ok() {
            true if gone => {}
            true => std::fs::remove_file(&place.record)?,
            false => {
                let left: String = grants.iter().map(grant_line).collect();
                std::fs::write(&place.record, left)?;
            }
        }
        if failed.is_empty() {
            return Ok(all);
        }
        let failed = failed.join("; ");
        Err(io::Error::other(format!("cannot take back {failed}")))
    }

    #[allow(unsafe_code)]
    fn delete(container: &str) -> io::Result<()> {
        let name = wide(container.as_ref());
        let mut tries = 10;
        loop {
            // SAFETY: a valid name; a container that is not there is fine.
            let hr = unsafe { DeleteAppContainerProfile(name.as_ptr()) };
            tries -= 1;
            if hr >= 0 {
                return Ok(());
            }
            if tries == 0 {
                return Err(io::Error::other(format!("{hr:#x}")));
            }
            // What ran in it was only just ended, and may have files open.
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
    }

    /// Whether a plugin runs with what `place` was given: its helper has the
    /// record open.
    pub(crate) fn is_in_use(place: &Place) -> bool {
        use std::os::windows::fs::OpenOptionsExt as _;
        const ERROR_SHARING_VIOLATION: i32 = 32;
        // Others look into files too, for a moment: a scanner.
        (0..10).all(|i| {
            if i > 0 {
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
            let mut alone = std::fs::OpenOptions::new();
            let alone = alone.read(true).share_mode(0).open(&place.record);
            alone.is_err_and(|e| e.raw_os_error() == Some(ERROR_SHARING_VIOLATION))
        })
    }

    /// The own temporary folder of the container `sid`.
    #[allow(unsafe_code)]
    fn temp_dir(sid: &str) -> Option<PathBuf> {
        let sid = wide(sid.as_ref());
        let mut folder: windows_sys::core::PWSTR = std::ptr::null_mut();
        // SAFETY: the SID as text and a place for the path.
        let hr = unsafe { GetAppContainerFolderPath(sid.as_ptr(), &mut folder) };
        if hr < 0 || folder.is_null() {
            return None;
        }
        // SAFETY: a NUL-terminated string from GetAppContainerFolderPath.
        let path = unsafe { read_wide(folder) };
        // SAFETY: the path's buffer, which the caller frees with
        // CoTaskMemFree.
        unsafe { windows_sys::Win32::System::Com::CoTaskMemFree(folder.cast()) };
        let temp = PathBuf::from(path).join("Temp");
        std::fs::create_dir_all(&temp).ok()?;
        Some(temp)
    }

    /// Ctrl+C reaches the command too; the helper waits for it to end.
    extern "system" fn ignore_ctrl(_kind: u32) -> windows_sys::core::BOOL {
        1
    }

    /// An inheritable copy of one of our standard handles.
    #[allow(unsafe_code)]
    fn inheritable(which: u32) -> HANDLE {
        // SAFETY: GetStdHandle has no preconditions.
        let h = unsafe { GetStdHandle(which) };
        let mut dup: HANDLE = std::ptr::null_mut();
        // SAFETY: our own process and handle; the copy is closed by the
        // caller after CreateProcessW.
        let ok = unsafe {
            DuplicateHandle(
                GetCurrentProcess(),
                h,
                GetCurrentProcess(),
                &mut dup,
                0,
                1,
                DUPLICATE_SAME_ACCESS,
            )
        };
        if ok == 0 { std::ptr::null_mut() } else { dup }
    }

    #[allow(unsafe_code)]
    fn run_contained(sid: &Sid, run: &Run<'_>) -> io::Result<u32> {
        let Run {
            argv,
            folder,
            net,
            env,
            ..
        } = *run;
        // The network, if asked for.
        let mut cap_sid = vec![0u8; SECURITY_MAX_SID_SIZE as usize];
        let mut size = SECURITY_MAX_SID_SIZE;
        // SAFETY: a buffer of SECURITY_MAX_SID_SIZE bytes.
        if unsafe {
            CreateWellKnownSid(
                WinCapabilityInternetClientSid,
                std::ptr::null_mut(),
                cap_sid.as_mut_ptr().cast(),
                &mut size,
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        let mut caps = [SID_AND_ATTRIBUTES {
            Sid: cap_sid.as_mut_ptr().cast(),
            Attributes: SE_GROUP_ENABLED,
        }];
        let sc = SECURITY_CAPABILITIES {
            AppContainerSid: sid.0,
            Capabilities: if net {
                caps.as_mut_ptr()
            } else {
                std::ptr::null_mut()
            },
            CapabilityCount: u32::from(net),
            Reserved: 0,
        };

        // One attribute: the security capabilities.
        let mut list_size = 0usize;
        // SAFETY: asking for the size only (the call fails by design).
        unsafe { InitializeProcThreadAttributeList(std::ptr::null_mut(), 1, 0, &mut list_size) };
        let mut list = vec![0usize; list_size.div_ceil(std::mem::size_of::<usize>()) + 1];
        let attrs: LPPROC_THREAD_ATTRIBUTE_LIST = list.as_mut_ptr().cast();
        // SAFETY: a buffer of at least `list_size` bytes, suitably aligned.
        if unsafe { InitializeProcThreadAttributeList(attrs, 1, 0, &mut list_size) } == 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `sc` and what it points to outlive CreateProcessW below.
        if unsafe {
            UpdateProcThreadAttribute(
                attrs,
                0,
                PROC_THREAD_ATTRIBUTE_SECURITY_CAPABILITIES as usize,
                (&raw const sc).cast(),
                std::mem::size_of::<SECURITY_CAPABILITIES>(),
                std::ptr::null_mut(),
                std::ptr::null(),
            )
        } == 0
        {
            let e = io::Error::last_os_error();
            // SAFETY: initialised above.
            unsafe { DeleteProcThreadAttributeList(attrs) };
            return Err(e);
        }

        let handles = [
            inheritable(STD_INPUT_HANDLE),
            inheritable(STD_OUTPUT_HANDLE),
            inheritable(STD_ERROR_HANDLE),
        ];
        let mut si = STARTUPINFOEXW::default();
        si.StartupInfo.cb = u32::try_from(std::mem::size_of::<STARTUPINFOEXW>()).expect("small");
        si.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
        si.StartupInfo.hStdInput = handles[0];
        si.StartupInfo.hStdOutput = handles[1];
        si.StartupInfo.hStdError = handles[2];
        si.lpAttributeList = attrs;

        let mut cmdline: Vec<u16> = wide(command_line(argv).as_ref());
        let mut block: Vec<u16> = Vec::new();
        for (k, v) in env {
            block.extend(k.encode_wide());
            block.push(u16::from(b'='));
            block.extend(v.encode_wide());
            block.push(0);
        }
        block.push(0);
        let wcwd = wide(folder.as_os_str());
        let mut pi = PROCESS_INFORMATION::default();
        // SAFETY: a mutable command line, the attribute list and handles
        // prepared above, a valid environment block and folder.
        let ok = unsafe {
            CreateProcessW(
                std::ptr::null(),
                cmdline.as_mut_ptr(),
                std::ptr::null(),
                std::ptr::null(),
                1,
                EXTENDED_STARTUPINFO_PRESENT | CREATE_UNICODE_ENVIRONMENT | CREATE_SUSPENDED,
                block.as_ptr().cast(),
                wcwd.as_ptr(),
                &si.StartupInfo,
                &mut pi,
            )
        };
        let spawn_error = (ok == 0).then(io::Error::last_os_error);
        // SAFETY: initialised above and no longer needed.
        unsafe { DeleteProcThreadAttributeList(attrs) };
        for h in handles {
            if !h.is_null() {
                // SAFETY: copies made for the child, which has its own now.
                unsafe { CloseHandle(h) };
            }
        }
        if let Some(e) = spawn_error {
            return Err(e);
        }

        // A job that ends the command (and what it starts) with us.
        // SAFETY: default security, no name.
        let job = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
        if !job.is_null() {
            let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
            limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            // SAFETY: an open job, a limits structure of the stated size,
            // and the suspended process.
            unsafe {
                SetInformationJobObject(
                    job,
                    JobObjectExtendedLimitInformation,
                    (&raw const limits).cast(),
                    u32::try_from(std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>())
                        .expect("small"),
                );
                AssignProcessToJobObject(job, pi.hProcess);
            }
        }
        (run.begins)();
        // SAFETY: a handler that returns, registered for this process only.
        unsafe { SetConsoleCtrlHandler(Some(ignore_ctrl), 1) };
        let mut code = 1u32;
        // SAFETY: the handles CreateProcessW returned, closed once each.
        unsafe {
            ResumeThread(pi.hThread);
            CloseHandle(pi.hThread);
            if WaitForSingleObject(pi.hProcess, INFINITE) == WAIT_OBJECT_0 {
                GetExitCodeProcess(pi.hProcess, &mut code);
            }
            CloseHandle(pi.hProcess);
            if !job.is_null() {
                CloseHandle(job);
            }
        }
        Ok(code)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_line_for_the_helper() {
        let bind = |from: &str, write| around::Bind {
            from: from.into(),
            to: "/elsewhere".into(),
            write,
        };
        let mut spec = Spec {
            workspace: "/ws".into(),
            writable: vec!["/cache".into()],
            readable: vec!["/tools".into()],
            hidden: vec!["/home/.ssh".into()],
            hide_sockets: true,
            network: Network::Local,
            cwd: "/ws".into(),
            keep_env: false,
            git_writable: false,
        };
        let line = |spec: &Spec| {
            let binds = [bind("/state", true), bind("/settings", false)];
            let writable = ["/ws".into(), "/cache".into()];
            let argv = ["make".to_owned(), "all".into()];
            let git = ["/ws/.git".into()];
            helper_line(Path::new("/termos"), spec, &binds, &writable, &git, &argv).join(" ")
        };
        let folders = "/termos sandbox-exec --write /ws --write /cache --read /tools \
                       --hide /home/.ssh --write /state --read /settings";
        assert_eq!(
            line(&spec),
            format!("{folders} --protect /ws/.git -- make all")
        );
        (spec.network, spec.keep_env, spec.git_writable) = (Network::Full, true, true);
        assert_eq!(
            line(&spec),
            format!("{folders} --unprotect /ws/.git --net --keep-env -- make all")
        );
    }

    #[test]
    fn quoting() {
        let argv: Vec<String> = [
            r"C:\Windows\system32\cmd.exe",
            "/D",
            "%TERMOS_COMMAND%",
            "a b",
            r#"say "hi""#,
            r"C:\dir with space\",
            "",
        ]
        .iter()
        .map(|s| (*s).to_owned())
        .collect();
        assert_eq!(
            command_line(&argv),
            r#"C:\Windows\system32\cmd.exe /D %TERMOS_COMMAND% "a b" "say \"hi\"" "C:\dir with space\\" """#
        );
    }

    #[test]
    fn toolchains_and_the_grant_record() {
        let dir = tempfile::tempdir().expect("tempdir");
        let profile = dir.path().join("me");
        for d in [
            ".cargo/bin",
            ".rustup",
            "AppData/Local/mise/shims",
            "tools",
            "other",
        ] {
            std::fs::create_dir_all(profile.join(d)).expect("mkdir");
        }
        let path = vec![
            profile.join(".cargo/bin"),
            profile.join("AppData/Local/mise/shims"),
            profile.join("tools"),
            profile.clone(),
            dir.path().join("elsewhere"),
            PathBuf::from(r"C:\Windows\System32"),
        ];
        assert_eq!(
            toolchain_folders(&path, &profile),
            vec![
                profile.join(".cargo"),
                profile.join("AppData/Local/mise"),
                profile.join("tools"),
                profile.join(".rustup"),
            ]
        );

        let granted = parse_grants("w\tC:\\ws\nr\tC:\\Users\\me\\.cargo\nx\tbad\nnot a line\n");
        assert_eq!(granted.len(), 2);
        let want = |access, p: &str| Grant {
            access,
            path: PathBuf::from(p),
        };
        use Access::{Protect, Read, Write};
        assert_eq!(grant_line(&granted[0]), "w\tC:\\ws\n");
        if cfg!(windows) {
            assert!(covered(&granted, &want(Write, r"C:\ws\sub")));
            assert!(covered(&granted, &want(Read, r"C:\Users\me\.cargo\bin")));
            assert!(!covered(&granted, &want(Write, r"C:\Users\me\.cargo")));
        }
        assert!(!covered(&granted, &want(Read, "C:\\other")));
        // Protection is recorded for itself; it covers nothing else.
        let git = want(Protect, "C:\\ws\\.git");
        assert!(!covered(&granted, &git));
        let line = grant_line(&git);
        assert_eq!(line, "p\tC:\\ws\\.git\n");
        let granted = parse_grants(&line);
        assert!(covered(&granted, &git));
        assert!(!covered(&granted, &want(Read, "C:\\ws\\.git")));
    }

    /// `~/.claude/settings.json` is saved as a new file that takes its place,
    /// and Python can be installed anew where it was.
    #[test]
    fn what_was_granted_by_itself_is_granted_again_when_it_is_new() {
        let grant = |access, path: &str| Grant {
            access,
            path: path.into(),
        };
        use Access::{List, Protect, Read, Write};
        let granted = [
            grant(Read, "/set.json"),
            grant(Write, "/ws"),
            grant(Protect, "/ws/.git"),
            grant(List, "/cargo"),
        ];
        let (new, same) = (|_: &Path| false, |_: &Path| true);
        for g in &granted {
            assert!(is_missing(&granted, g, new), "{g:?}");
            assert!(!is_missing(&granted, g, same), "{g:?}");
        }
        // What is in a folder gets the grant from it.
        assert!(!is_missing(&granted, &grant(Read, "/ws/a"), new));
        for g in [grant(Read, "/cargo/bin"), grant(List, "/other")] {
            assert!(is_missing(&granted, &g, same), "{g:?}");
        }
        // An earlier TermOS gave all of it: its names only from now on.
        let all = [grant(Read, "/cargo")];
        assert!(is_missing(&all, &grant(List, "/cargo"), same));
        // The user named it to be written.
        let written = [grant(Write, "/cargo")];
        assert!(!is_missing(&written, &grant(List, "/cargo"), same));
        assert_eq!(parse_grants(&grant_line(&granted[3])), granted[3..]);
        // One that was stopped halfway.
        let begun = parse_grants("b\t/py\n");
        assert_eq!(begun, [grant(Access::Begun, "/py")]);
        assert!(is_missing(&begun, &grant(Read, "/py"), same));
    }

    /// `~/.cargo` with the key for crates.io in it.
    #[test]
    fn what_is_hidden_in_a_toolchain_is_not_granted() {
        let dir = tempfile::tempdir().expect("tempdir");
        let cargo = dir.path().join(".cargo");
        for d in ["bin", "registry/index", "deep/er"] {
            std::fs::create_dir_all(cargo.join(d)).expect("mkdir");
        }
        let files = [
            "config.toml",
            "credentials.toml",
            "Credentials.toml~",
            "deep/key",
            "deep/er/x",
        ];
        for f in files {
            std::fs::write(cargo.join(f), "").expect("write");
        }
        let around = |hidden: &[&str]| {
            let hidden: Vec<PathBuf> = hidden.iter().map(|h| dir.path().join(h)).collect();
            let mut out = Vec::new();
            read_around(&cargo, &hidden, &mut out);
            let line = |g: &Grant| {
                let p = g.path.strip_prefix(dir.path()).expect("in there");
                format!("{:?} {}", g.access, p.display()).replace('\\', "/")
            };
            out.iter().map(line).collect::<Vec<_>>()
        };
        // `PATH` may write it `.Cargo`.
        let some = [".CARGO/credentials.toml", ".cargo/credentials", ".ssh"];
        let expected = [
            "List .cargo",
            "Read .cargo/bin",
            "Read .cargo/config.toml",
            "Read .cargo/deep",
            "Read .cargo/registry",
        ];
        assert_eq!(around(&some), expected);
        assert_eq!(
            around(&[".cargo/deep/key"])[5..],
            [
                "List .cargo/deep",
                "Read .cargo/deep/er",
                "Read .cargo/registry"
            ]
        );
        // Asked for by its name, or beside.
        assert_eq!(around(&[".cargo", ".cargo-old/x"]), ["Read .cargo"]);
    }

    #[test]
    fn access_lists_are_read() {
        let one = "S-1-15-2-1-2-3-4-5-6-7";
        let own = format!("D:AI(A;OICIID;FA;;;SY)(A;OICI;0x1200a9;;;{one})");
        let passed_on = format!("D:PAI(A;ID;0x1200a9;;;{one})");
        assert!(has_entry(&own, one) && !has_entry(&passed_on, one));
        assert!(!has_entry(&own, "S-1-15-2-1-2-3-4-5-6-8"));
        assert!(!has_entry(&format!("D:(D;;FA;;;{one})"), one));
        assert!(!has_entry("", one) && !has_entry("D:NO_ACCESS_CONTROL", one));
        // As Program Files is, and what is in it.
        let programs = "O:SYG:SYD:PAI(A;;FA;;;SY)(A;;0x1200a9;;;AC)(A;OICIIO;GXGR;;;AC)";
        assert!(is_open_to_apps(programs));
        assert!(is_open_to_apps("D:AI(A;ID;0x1200a9;;;AC)"));
        assert!(is_open_to_apps("D:AI(A;ID;FA;;;AC)"));
        for no in [
            "D:AI(A;OICIIO;0x1200a9;;;AC)",
            "D:AI(A;ID;0x120089;;;AC)",
            "D:AI(A;ID;0x1200a9;;;BU)",
            "D:AI(D;ID;0x1200a9;;;AC)",
        ] {
            assert!(!is_open_to_apps(no), "{no}");
        }
    }

    #[test]
    fn the_records_are_beside_what_a_plugin_can_write() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().join("plugins");
        std::fs::create_dir_all(root.join("clock")).expect("mkdir");
        let clock = Place::plugin(&root.join("clock")).expect("a place");
        assert!(!clock.record.starts_with(root.join("clock")));
        assert_eq!(clock.lock, Place::agents(dir.path()).lock, "one for all");
        assert_eq!(plugins_with_grants(&root), Vec::<PathBuf>::new());
        std::fs::write(&clock.record, "").expect("write");
        assert_eq!(plugins_with_grants(&root), [root.join("clock")]);
    }

    /// On Windows itself: what a container can read, by the access lists.
    #[cfg(windows)]
    mod here {
        use super::*;

        /// The list of `p`, by another program than the one that is tested.
        fn icacls(p: &Path) -> String {
            let out = std::process::Command::new("icacls").arg(p).output();
            out.map_or_else(
                |e| e.to_string(),
                |o| String::from_utf8_lossy(&o.stdout).into_owned(),
            )
        }

        fn write(p: &Path, text: &str) {
            std::fs::create_dir_all(p.parent().expect("a folder")).expect("mkdir");
            std::fs::write(p, text).expect("write");
        }

        #[test]
        fn grants_go_around_a_key_and_are_taken_back() {
            let dir = tempfile::tempdir().expect("tempdir");
            // By its long name, not `RUNNER~1`: some look that up, and what is
            // above is closed.
            let cargo = crate::policy::canonical(dir.path()).join(".cargo");
            let (key, config) = (cargo.join("credentials.toml"), cargo.join("config.toml"));
            let tool = cargo.join("bin").join("tool.txt");
            for f in [&key, &config, &tool] {
                write(f, "x");
            }
            let place = Place::agents(dir.path());
            let inside = Container::make(place.clone())
                .unwrap_or_else(|e| panic!("step: making the container: {e}"));
            // PowerShell in the container says whether it can read a file:
            // `cmd` would look at the folders above first.
            let reads = |step: &str, f: &Path| {
                let line = format!("[IO.File]::ReadAllText('{}')", f.display());
                let argv = ["powershell.exe", "-NoProfile", "-Command", &line];
                let env = inside.variables(&|_| true);
                let argv = argv.map(str::to_owned);
                let code = inside.run(&Run {
                    argv: &argv,
                    folder: &cargo,
                    unprotect: &[],
                    net: false,
                    env: &env,
                    begins: &|| {},
                });
                let code = code.unwrap_or_else(|e| panic!("step: {step}: PowerShell: {e}"));
                println!("{step}: {}: PowerShell ended with {code:#x}", f.display());
                code == 0
            };
            // As TermOS did before.
            let all = Grant {
                access: Access::Read,
                path: cargo.clone(),
            };
            let give = |step: &str, wanted: &[Grant]| {
                inside
                    .grant(wanted, true, &|g| println!("{step}: opens {g:?}"))
                    .unwrap_or_else(|e| panic!("step: {step}: {e}"));
            };
            give("all of it", std::slice::from_ref(&all));
            assert!(reads("all of it", &key), "{}", icacls(&key));

            let around = || {
                let mut out = Vec::new();
                read_around(&cargo, std::slice::from_ref(&key), &mut out);
                out
            };
            give("around the key", &around());
            assert!(!reads("around", &key), "the key: {}", icacls(&key));
            assert!(reads("around", &config), "{}", icacls(&config));
            assert!(reads("around", &tool), "{}", icacls(&tool));

            // Saved as many programs do, while a command may be at work.
            for f in [&key, &config] {
                let new = cargo.join("new.tmp");
                write(&new, "y");
                std::fs::rename(&new, f).expect("rename");
            }
            assert!(!reads("a new key", &key), "{}", icacls(&key));
            give("again", &around());
            assert!(!reads("again", &key), "{}", icacls(&key));
            assert!(reads("again", &config), "{}", icacls(&config));
            let record = std::fs::read_to_string(&place.record).expect("a record");
            assert!(!record.lines().any(|l| l.starts_with('b')), "{record}");
            assert!(!is_in_use(&place), "nothing runs");
            let open = std::fs::File::open(&place.record).expect("open");
            assert!(is_in_use(&place), "a plugin's helper has it open");
            drop(open);
            // Nothing is granted that is there already.
            inside
                .grant(&around(), true, &|g| panic!("opened again: {g:?}"))
                .expect("nothing to do");

            let taken = take_back(&place, &|| true).expect("looks");
            assert_eq!(taken, 0, "somebody needs it");
            let taken = take_back(&place, &|| false);
            let taken = taken.unwrap_or_else(|e| panic!("step: taking back: {e}"));
            assert!(taken >= 3, "{taken}");
            let sid = container::sid(&place.name).expect("a SID");
            let sid = sid.expect("on Windows");
            for p in [&cargo, &tool, &config] {
                let list = sys::sddl(p).expect("a list");
                assert!(!list.contains(sid.as_str()), "{}: {list}", p.display());
            }
            assert!(!place.record.exists(), "the record is gone");
        }

        #[test]
        fn the_systems_programs_are_open_to_every_app() {
            let root = std::env::var("SystemRoot").expect("a system");
            let cmd = Path::new(&root).join("System32").join("cmd.exe");
            assert!(is_open(&cmd), "{}", icacls(&cmd));
            let dir = tempfile::tempdir().expect("tempdir");
            assert!(!is_open(dir.path()), "{}", icacls(dir.path()));
        }
    }
}
