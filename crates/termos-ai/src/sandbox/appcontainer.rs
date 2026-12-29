// SPDX-License-Identifier: GPL-3.0-or-later
//! Windows: agent commands in an AppContainer (D-101, D-108).
//!
//! An AppContainer process reads what Windows lets every app read (the
//! system, Program Files) and nothing of the user's profile; it writes
//! nowhere it has not been granted, and has no network without the
//! `internetClient` capability. TermOS grants its container the
//! workspace and the `--write` folders (modify) and, read-only, the
//! toolchains a command needs: the folders on `PATH` inside the user's
//! profile (a `bin` or `shims` folder's parent, so `~/.cargo` and mise's
//! data come along), `~/.rustup`, the program itself when named by path,
//! and `--read` folders.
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

/// The container for one TermOS installation (its state folder), so a
/// test's container is not the user's.
pub(crate) fn container_name(state_dir: &Path) -> String {
    let key = state_dir.to_string_lossy().to_lowercase();
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in key.bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("TermOS.Agents.{h:016x}")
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
    for dir in path {
        if !dir.starts_with(profile) {
            continue;
        }
        let home = match dir.file_name().and_then(|n| n.to_str()) {
            Some(n) if n.eq_ignore_ascii_case("bin") || n.eq_ignore_ascii_case("shims") => {
                dir.parent().map(Path::to_path_buf)
            }
            _ => Some(dir.clone()),
        };
        if let Some(h) = home {
            add(h);
        }
    }
    add(profile.join(".rustup"));
    out
}

/// What the container may do with a folder.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Access {
    Read,
    Write,
    /// Not write, in a folder it may write (a repository's `.git`, D-131).
    Protect,
}

/// A grant TermOS made, as recorded for `termos sandbox reset`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Grant {
    pub access: Access,
    pub path: PathBuf,
}

/// The record's lines: `w`, `r` or `p` (protected), a tab, the path.
pub(crate) fn parse_grants(text: &str) -> Vec<Grant> {
    text.lines()
        .filter_map(|l| {
            let (kind, path) = l.split_once('\t')?;
            let access = match kind {
                "w" => Access::Write,
                "r" => Access::Read,
                "p" => Access::Protect,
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
            Access::Protect => "p",
        },
        g.path.display()
    )
}

/// Whether `want` is covered by what is already granted (the same or a
/// containing folder, with write if `want` needs it). A protected path
/// is only covered by itself.
pub(crate) fn covered(granted: &[Grant], want: &Grant) -> bool {
    granted.iter().any(|g| match want.access {
        Access::Protect => g == want,
        Access::Write => g.access == Access::Write && want.path.starts_with(&g.path),
        Access::Read => g.access != Access::Protect && want.path.starts_with(&g.path),
    })
}

/// Whether `want`, which is [`covered`], is granted all the same: a file that
/// was granted by itself. Many programs save a file by putting a new one in its
/// place, and the grant went with the old one.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn is_granted_anew(granted: &[Grant], want: &Grant) -> bool {
    want.access == Access::Read && granted.contains(want) && want.path.is_file()
}

#[cfg(windows)]
pub(crate) use sys::{probe, reset, run};

#[cfg(windows)]
mod sys {
    use std::ffi::OsString;
    use std::io::{self, Write as _};
    use std::os::windows::ffi::OsStrExt as _;
    use std::path::{Path, PathBuf};

    use windows_sys::Win32::Foundation::{
        CloseHandle, DUPLICATE_SAME_ACCESS, DuplicateHandle, HANDLE, HLOCAL, LocalFree,
        WAIT_OBJECT_0,
    };
    use windows_sys::Win32::Security::Authorization::{
        ConvertSidToStringSidW, EXPLICIT_ACCESS_W, GetNamedSecurityInfoW, NO_MULTIPLE_TRUSTEE,
        REVOKE_ACCESS, SE_FILE_OBJECT, SET_ACCESS, SetEntriesInAclW, SetNamedSecurityInfoW,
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
        Access, Grant, command_line, container_name, covered, grant_line, is_granted_anew,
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
        let display = wide("TermOS agents".as_ref());
        let about = wide("Commands that TermOS's AI agents run".as_ref());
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
            Access::Read => FILE_GENERIC_READ | FILE_GENERIC_EXECUTE,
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
            grfInheritance: if path.is_dir() {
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

    fn grants_file(state_dir: &Path) -> PathBuf {
        state_dir.join("sandbox").join("grants")
    }

    /// Grants what `wanted` asks for that is not granted yet, and records it.
    fn ensure_grants(state_dir: &Path, sid: &Sid, wanted: &[Grant]) -> io::Result<()> {
        let file = grants_file(state_dir);
        let mut granted = parse_grants(&std::fs::read_to_string(&file).unwrap_or_default());
        let before = granted.clone();
        for g in wanted {
            let known = covered(&granted, g);
            if known && !is_granted_anew(&granted, g) || !g.path.exists() {
                continue;
            }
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
                set_access(&old.path, sid, Access::Write, false)?;
            }
            match set_access(&g.path, sid, g.access, false) {
                Ok(()) if known => {}
                Ok(()) => {
                    if let Some(dir) = file.parent() {
                        std::fs::create_dir_all(dir)?;
                    }
                    let mut f = std::fs::OpenOptions::new()
                        .create(true)
                        .append(true)
                        .open(&file)?;
                    f.write_all(grant_line(g).as_bytes())?;
                    granted.push(g.clone());
                }
                // The workspace must be granted; a toolchain folder that
                // cannot be (another user's, a protected one) is left out.
                Err(e) if g.access != Access::Read => {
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

    /// `sandbox-exec --probe`: whether the container can be made.
    pub(crate) fn probe(state_dir: &Path) -> Result<(), String> {
        container(&container_name(state_dir))
            .map(drop)
            .map_err(|e| e.to_string())
    }

    /// Takes back every recorded grant and deletes the container. Returns
    /// how many grants were taken back.
    #[allow(unsafe_code)]
    pub(crate) fn reset(state_dir: &Path) -> io::Result<usize> {
        let name = container_name(state_dir);
        let file = grants_file(state_dir);
        let grants = parse_grants(&std::fs::read_to_string(&file).unwrap_or_default());
        let mut done = 0;
        if !grants.is_empty() {
            let sid = container(&name)?;
            for g in &grants {
                // A folder that is gone has nothing left to take back.
                if !g.path.exists() {
                    done += 1;
                    continue;
                }
                match set_access(&g.path, &sid, g.access, true) {
                    Ok(()) => done += 1,
                    Err(e) => eprintln!("cannot take back {}: {e}", g.path.display()),
                }
            }
        }
        let _ = std::fs::remove_file(&file);
        let wname = wide(name.as_ref());
        // SAFETY: a valid name; a container that is not there is fine.
        unsafe { DeleteAppContainerProfile(wname.as_ptr()) };
        Ok(done)
    }

    /// The container's own temporary folder.
    #[allow(unsafe_code)]
    fn temp_dir(sid: &Sid) -> Option<PathBuf> {
        let mut text: windows_sys::core::PWSTR = std::ptr::null_mut();
        // SAFETY: a valid SID; the string is freed with LocalFree.
        if unsafe { ConvertSidToStringSidW(sid.0, &mut text) } == 0 {
            return None;
        }
        let mut folder: windows_sys::core::PWSTR = std::ptr::null_mut();
        // SAFETY: the SID string just made and a place for the path.
        let hr = unsafe { GetAppContainerFolderPath(text, &mut folder) };
        // SAFETY: from ConvertSidToStringSidW.
        unsafe { LocalFree(text as HLOCAL) };
        if hr < 0 || folder.is_null() {
            return None;
        }
        // SAFETY: a NUL-terminated string from GetAppContainerFolderPath.
        let path = unsafe {
            let len = (0..).take_while(|&i| *folder.add(i) != 0).count();
            <OsString as std::os::windows::ffi::OsStringExt>::from_wide(std::slice::from_raw_parts(
                folder, len,
            ))
        };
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

    /// Runs `argv` in the container and returns its exit code.
    #[allow(unsafe_code)]
    pub(crate) fn run(
        state_dir: &Path,
        argv: &[String],
        wanted: &[Grant],
        unprotect: &[PathBuf],
        net: bool,
        env: &[(OsString, OsString)],
    ) -> io::Result<u32> {
        let sid = container(&container_name(state_dir))?;
        ensure_grants(state_dir, &sid, wanted)?;
        // Writable for this command only (a git command the user agreed
        // to). The record goes first: if this helper is stopped halfway,
        // the next command protects it again.
        for path in unprotect {
            forget_protection(state_dir, path)?;
            set_access(path, &sid, Access::Protect, true)?;
        }
        let code = run_contained(&sid, argv, net, env);
        let again: Vec<Grant> = unprotect
            .iter()
            .map(|path| Grant {
                access: Access::Protect,
                path: path.clone(),
            })
            .collect();
        ensure_grants(state_dir, &sid, &again)?;
        code
    }

    /// Takes `path`'s protection out of the record.
    fn forget_protection(state_dir: &Path, path: &Path) -> io::Result<()> {
        let file = grants_file(state_dir);
        let text = std::fs::read_to_string(&file).unwrap_or_default();
        let kept: String = parse_grants(&text)
            .iter()
            .filter(|g| !(g.access == Access::Protect && g.path == path))
            .map(grant_line)
            .collect();
        if kept == text {
            return Ok(());
        }
        std::fs::write(&file, kept)
    }

    #[allow(unsafe_code)]
    fn run_contained(
        sid: &Sid,
        argv: &[String],
        net: bool,
        env: &[(OsString, OsString)],
    ) -> io::Result<u32> {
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
        let cwd = std::env::current_dir()?;
        let wcwd = wide(cwd.as_os_str());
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

    /// The container's temporary folder, for the command's TEMP and TMP.
    pub(crate) fn temp(state_dir: &Path) -> Option<PathBuf> {
        container(&container_name(state_dir))
            .ok()
            .and_then(|sid| temp_dir(&sid))
    }
}

#[cfg(windows)]
pub(crate) use sys::temp;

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
                       --write /state --read /settings";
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
    fn names_and_quoting() {
        let a = container_name(Path::new(r"C:\Users\me\AppData\Local\termos"));
        assert!(a.starts_with("TermOS.Agents.") && a.len() == 30, "{a}");
        assert_eq!(
            a,
            container_name(Path::new(r"c:\users\ME\AppData\Local\termos"))
        );
        assert_ne!(a, container_name(Path::new(r"C:\tmp\test")));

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

    /// `~/.claude/settings.json` is saved as a new file that takes its place.
    #[test]
    fn a_file_is_granted_at_each_start() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (file, folder) = (dir.path().join("settings.json"), dir.path().join("skills"));
        std::fs::write(&file, "{}").expect("write");
        std::fs::create_dir(&folder).expect("mkdir");
        let read = |path: &Path| Grant {
            access: Access::Read,
            path: path.to_owned(),
        };
        let granted = [read(&file), read(&folder)];
        assert!(is_granted_anew(&granted, &read(&file)));
        // What is put into a folder gets the grant from it.
        assert!(!is_granted_anew(&granted, &read(&folder)));
        assert!(!is_granted_anew(&[read(dir.path())], &read(&file)));
    }
}
