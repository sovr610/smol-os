// SPDX-License-Identifier: GPL-3.0-or-later
//! The few calls of Windows that the trial needs: containers, access lists,
//! starting programs in a job, and pipes. As `appcontainer.rs` and
//! `local/windows.rs` of the product do it, where they do.

use std::ffi::{OsStr, OsString, c_void};
use std::fs::File;
use std::io;
use std::os::windows::ffi::{OsStrExt as _, OsStringExt as _};
use std::os::windows::io::{AsRawHandle as _, FromRawHandle as _, OwnedHandle, RawHandle};
use std::path::{Path, PathBuf};
use std::ptr::{null, null_mut};
use std::time::{Duration, Instant};

use tokio::net::windows::named_pipe::{NamedPipeServer, ServerOptions};
use windows_sys::Win32::Foundation::{
    HANDLE, HANDLE_FLAG_INHERIT, INVALID_HANDLE_VALUE, LocalFree, SetHandleInformation,
    WAIT_OBJECT_0,
};
use windows_sys::Win32::Security::Authorization::{
    ConvertSecurityDescriptorToStringSecurityDescriptorW, ConvertSidToStringSidW,
    ConvertStringSecurityDescriptorToSecurityDescriptorW, EXPLICIT_ACCESS_W, GetNamedSecurityInfoW,
    NO_MULTIPLE_TRUSTEE, REVOKE_ACCESS, SDDL_REVISION_1, SE_FILE_OBJECT, SET_ACCESS,
    SetEntriesInAclW, SetNamedSecurityInfoW, TRUSTEE_IS_SID, TRUSTEE_IS_WELL_KNOWN_GROUP,
    TRUSTEE_W,
};
use windows_sys::Win32::Security::Isolation::{
    CreateAppContainerProfile, DeleteAppContainerProfile,
    DeriveAppContainerSidFromAppContainerName, GetAppContainerFolderPath,
};
use windows_sys::Win32::Security::{
    ACL, CreateWellKnownSid, DACL_SECURITY_INFORMATION, FreeSid, GetSecurityDescriptorDacl,
    GetTokenInformation, NO_INHERITANCE, PROTECTED_DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR,
    PSID, SECURITY_ATTRIBUTES, SECURITY_CAPABILITIES, SECURITY_MAX_SID_SIZE, SID_AND_ATTRIBUTES,
    SUB_CONTAINERS_AND_OBJECTS_INHERIT, SetFileSecurityW, TOKEN_QUERY, TOKEN_USER, TokenUser,
    WELL_KNOWN_SID_TYPE, WinCapabilityInternetClientSid,
    WinCapabilityPrivateNetworkClientServerSid,
};
use windows_sys::Win32::Storage::FileSystem::{
    DELETE, FILE_GENERIC_EXECUTE, FILE_GENERIC_READ, FILE_GENERIC_WRITE, PIPE_ACCESS_DUPLEX,
    SYNCHRONIZE,
};
use windows_sys::Win32::System::Com::CoTaskMemFree;
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
    SetInformationJobObject, TerminateJobObject,
};
use windows_sys::Win32::System::Pipes::{
    CreateNamedPipeW, GetNamedPipeClientProcessId, PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE,
};
use windows_sys::Win32::System::Threading::{
    CREATE_SUSPENDED, CREATE_UNICODE_ENVIRONMENT, CreateProcessW, DeleteProcThreadAttributeList,
    EXTENDED_STARTUPINFO_PRESENT, GetCurrentProcess, GetExitCodeProcess,
    InitializeProcThreadAttributeList, LPPROC_THREAD_ATTRIBUTE_LIST, OpenProcess, OpenProcessToken,
    PROC_THREAD_ATTRIBUTE_SECURITY_CAPABILITIES, PROCESS_INFORMATION,
    PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_TERMINATE, ResumeThread, STARTF_USESTDHANDLES,
    STARTUPINFOEXW, STARTUPINFOW, TerminateProcess, UpdateProcThreadAttribute, WaitForSingleObject,
};

use crate::text;

/// `HRESULT_FROM_WIN32(ERROR_ALREADY_EXISTS)`.
const ALREADY_EXISTS: i32 = 0x8007_00B7_u32 as i32;
/// A capability SID's attribute: in force.
const SE_GROUP_ENABLED: u32 = 0x4;

fn wide(s: impl AsRef<OsStr>) -> Vec<u16> {
    s.as_ref().encode_wide().chain(std::iter::once(0)).collect()
}

/// The text at `p`, up to its zero.
///
/// # Safety
/// `p` points to UTF-16 that ends with a zero.
unsafe fn read_wide(p: *const u16) -> OsString {
    // SAFETY: as the caller promises.
    unsafe {
        let len = (0..).take_while(|&i| *p.add(i) != 0).count();
        OsString::from_wide(std::slice::from_raw_parts(p, len))
    }
}

fn system(code: u32) -> io::Result<()> {
    match code {
        0 => Ok(()),
        code => Err(io::Error::from_raw_os_error(code as i32)),
    }
}

fn sid_text(sid: PSID) -> io::Result<String> {
    let mut text = null_mut();
    // SAFETY: a valid SID and a place for the string, freed with LocalFree.
    unsafe {
        if ConvertSidToStringSidW(sid, &mut text) == 0 {
            return Err(io::Error::last_os_error());
        }
        let out = read_wide(text).to_string_lossy().into_owned();
        LocalFree(text.cast());
        Ok(out)
    }
}

/// The SID of the user whose process this is.
fn user_of(process: HANDLE) -> io::Result<String> {
    let mut token = null_mut();
    // SAFETY: an open process handle and a place for the token.
    if unsafe { OpenProcessToken(process, TOKEN_QUERY, &mut token) } == 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the token just opened is ours.
    let token = unsafe { OwnedHandle::from_raw_handle(token) };
    // A SID has at most 68 bytes; 64-bit words keep the structure aligned.
    let mut data = [0u64; 32];
    let mut size = 0;
    // SAFETY: a buffer of the size given, which outlives the use of the SID.
    unsafe {
        if GetTokenInformation(
            token.as_raw_handle(),
            TokenUser,
            data.as_mut_ptr().cast(),
            std::mem::size_of_val(&data) as u32,
            &mut size,
        ) == 0
        {
            return Err(io::Error::last_os_error());
        }
        sid_text((*data.as_ptr().cast::<TOKEN_USER>()).User.Sid)
    }
}

pub fn current_user() -> io::Result<String> {
    // SAFETY: a pseudo handle that is always valid.
    user_of(unsafe { GetCurrentProcess() })
}

/// The user at the other end of a server's pipe, as TermOS's server asks.
pub fn client_user(pipe: RawHandle) -> io::Result<String> {
    let mut pid = 0;
    // SAFETY: an open, connected pipe and a place for the number.
    if unsafe { GetNamedPipeClientProcessId(pipe, &mut pid) } == 0 {
        return Err(io::Error::last_os_error());
    }
    user_of(open_process(pid, PROCESS_QUERY_LIMITED_INFORMATION)?.as_raw_handle())
}

fn open_process(pid: u32, rights: u32) -> io::Result<OwnedHandle> {
    // SAFETY: a plain call; the handle is checked and then ours.
    unsafe {
        let handle = OpenProcess(rights, 0, pid);
        if handle.is_null() {
            return Err(io::Error::last_os_error());
        }
        Ok(OwnedHandle::from_raw_handle(handle))
    }
}

/// A process that is watched by its number: whether it has ended.
pub struct Watched(OwnedHandle);

impl Watched {
    pub fn new(pid: u32) -> io::Result<Self> {
        open_process(pid, SYNCHRONIZE | PROCESS_TERMINATE).map(Self)
    }

    pub fn ends_within(&self, limit: Duration) -> bool {
        // SAFETY: an open handle with the right to wait.
        unsafe {
            WaitForSingleObject(self.0.as_raw_handle(), limit.as_millis() as u32) == WAIT_OBJECT_0
        }
    }

    pub fn end(&self) {
        // SAFETY: an open handle with the right to end it.
        unsafe { TerminateProcess(self.0.as_raw_handle(), 1) };
    }
}

/// What a container may have besides the files granted to it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Capability {
    Internet,
    PrivateNetwork,
}

impl Capability {
    pub fn name(self) -> &'static str {
        match self {
            Self::Internet => "internetClient",
            Self::PrivateNetwork => "privateNetworkClientServer",
        }
    }

    fn kind(self) -> WELL_KNOWN_SID_TYPE {
        match self {
            Self::Internet => WinCapabilityInternetClientSid,
            Self::PrivateNetwork => WinCapabilityPrivateNetworkClientServerSid,
        }
    }
}

/// What a container may do with a path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Access {
    Read,
    Write,
}

/// A container, deleted at the end.
pub struct Container {
    name: String,
    sid: PSID,
    pub text: String,
}

impl Drop for Container {
    fn drop(&mut self) {
        let name = wide(&self.name);
        // SAFETY: the SID came from the calls in `make`, which FreeSid frees;
        // a valid name.
        unsafe {
            FreeSid(self.sid);
            DeleteAppContainerProfile(name.as_ptr());
        }
    }
}

impl Container {
    pub fn make(name: &str) -> io::Result<Self> {
        let (wname, about) = (wide(name), wide("TermOS trial"));
        let mut sid = null_mut();
        // SAFETY: valid strings, no capabilities, a place for the SID.
        let mut hr = unsafe {
            CreateAppContainerProfile(
                wname.as_ptr(),
                about.as_ptr(),
                about.as_ptr(),
                null(),
                0,
                &mut sid,
            )
        };
        if hr == ALREADY_EXISTS {
            // SAFETY: a valid name and a place for the SID.
            hr = unsafe { DeriveAppContainerSidFromAppContainerName(wname.as_ptr(), &mut sid) };
        }
        if hr < 0 {
            return Err(io::Error::other(format!("no container ({hr:#x})")));
        }
        Ok(Self {
            name: name.to_owned(),
            sid,
            text: sid_text(sid)?,
        })
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    /// The temporary folder that Windows keeps for it.
    pub fn temp(&self) -> io::Result<PathBuf> {
        let sid = wide(&self.text);
        let mut folder = null_mut();
        // SAFETY: the SID as text and a place for the path, freed as its
        // document says.
        let path = unsafe {
            let hr = GetAppContainerFolderPath(sid.as_ptr(), &mut folder);
            if hr < 0 || folder.is_null() {
                return Err(io::Error::other(format!("no folder ({hr:#x})")));
            }
            let path = PathBuf::from(read_wide(folder));
            CoTaskMemFree(folder.cast());
            path
        }
        .join("Temp");
        std::fs::create_dir_all(&path)?;
        Ok(path)
    }

    pub fn grant(&self, path: &Path, access: Access) -> io::Result<()> {
        let rights = match access {
            Access::Read => FILE_GENERIC_READ | FILE_GENERIC_EXECUTE,
            Access::Write => FILE_GENERIC_READ | FILE_GENERIC_WRITE | FILE_GENERIC_EXECUTE | DELETE,
        };
        self.set(path, Some(rights), path.is_dir())
    }

    pub fn revoke(&self, path: &Path) -> io::Result<()> {
        self.set(path, None, false)
    }

    fn set(&self, path: &Path, rights: Option<u32>, inherit: bool) -> io::Result<()> {
        let old = Security::of(path)?;
        let entry = EXPLICIT_ACCESS_W {
            grfAccessPermissions: rights.unwrap_or(0),
            grfAccessMode: if rights.is_some() {
                SET_ACCESS
            } else {
                REVOKE_ACCESS
            },
            grfInheritance: if inherit {
                SUB_CONTAINERS_AND_OBJECTS_INHERIT
            } else {
                NO_INHERITANCE
            },
            Trustee: TRUSTEE_W {
                pMultipleTrustee: null_mut(),
                MultipleTrusteeOperation: NO_MULTIPLE_TRUSTEE,
                TrusteeForm: TRUSTEE_IS_SID,
                TrusteeType: TRUSTEE_IS_WELL_KNOWN_GROUP,
                ptstrName: self.sid.cast(),
            },
        };
        let mut new: *mut ACL = null_mut();
        // SAFETY: one entry whose SID lives in `self`, the old list, which
        // lives in `old`, and a place for the new one.
        system(unsafe { SetEntriesInAclW(1, &entry, old.list, &mut new) })?;
        let done = set_list(path, new, 0);
        // SAFETY: from SetEntriesInAclW.
        unsafe { LocalFree(new.cast()) };
        done
    }

    /// Lets it ask what a folder is, and nothing about what is inside. Returns
    /// the access list of before, for [`put_back`].
    pub fn look(&self, folder: &Path) -> io::Result<String> {
        let old = Security::of(folder)?.text()?;
        // FILE_READ_ATTRIBUTES and SYNCHRONIZE.
        put_back(folder, &text::with(&old, "0x100080", &self.text))?;
        Ok(old)
    }

    /// Takes one file out of what its folder grants the container.
    pub fn hide(&self, path: &Path) -> io::Result<()> {
        let sddl = text::without(&Security::of(path)?.text()?, &self.text);
        let new = Security::from_text(&sddl)?;
        set_list(path, new.list, PROTECTED_DACL_SECURITY_INFORMATION)
    }
}

/// Gives a folder this access list and touches nothing in it:
/// `SetNamedSecurityInfoW` would go through everything below, for `C:\Users`
/// or `C:\` the whole disk.
pub fn put_back(folder: &Path, sddl: &str) -> io::Result<()> {
    let (path, new) = (wide(folder), Security::from_text(sddl)?);
    // SAFETY: a valid path and descriptor.
    if unsafe { SetFileSecurityW(path.as_ptr(), DACL_SECURITY_INFORMATION, new.descriptor) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn set_list(path: &Path, list: *const ACL, more: u32) -> io::Result<()> {
    let path = wide(path);
    // SAFETY: a valid path and an access list; Windows passes on to what is
    // inside what is to be inherited.
    system(unsafe {
        SetNamedSecurityInfoW(
            path.as_ptr(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION | more,
            null_mut(),
            null_mut(),
            list,
            null(),
        )
    })
}

/// A security descriptor and the access list in it.
struct Security {
    descriptor: PSECURITY_DESCRIPTOR,
    list: *mut ACL,
}

// SAFETY: never changed after it was made; Windows only reads it.
unsafe impl Send for Security {}

impl Drop for Security {
    fn drop(&mut self) {
        // SAFETY: both ways to make one allocate with LocalAlloc.
        unsafe { LocalFree(self.descriptor) };
    }
}

impl Security {
    fn of(path: &Path) -> io::Result<Self> {
        let path = wide(path);
        let (mut list, mut descriptor) = (null_mut(), null_mut());
        // SAFETY: a valid path; the list points into the descriptor.
        system(unsafe {
            GetNamedSecurityInfoW(
                path.as_ptr(),
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION,
                null_mut(),
                null_mut(),
                &mut list,
                null_mut(),
                &mut descriptor,
            )
        })?;
        Ok(Self { descriptor, list })
    }

    fn from_text(sddl: &str) -> io::Result<Self> {
        let sddl = wide(sddl);
        let mut descriptor = null_mut();
        let (mut list, mut present, mut default) = (null_mut(), 0, 0);
        // SAFETY: a string with its zero, and places for the results; the list
        // points into the descriptor.
        unsafe {
            if ConvertStringSecurityDescriptorToSecurityDescriptorW(
                sddl.as_ptr(),
                SDDL_REVISION_1,
                &mut descriptor,
                null_mut(),
            ) == 0
            {
                return Err(io::Error::last_os_error());
            }
            GetSecurityDescriptorDacl(descriptor, &mut present, &mut list, &mut default);
        }
        Ok(Self { descriptor, list })
    }

    fn text(&self) -> io::Result<String> {
        let mut text = null_mut();
        // SAFETY: a valid descriptor and a place for the string.
        unsafe {
            if ConvertSecurityDescriptorToStringSecurityDescriptorW(
                self.descriptor,
                SDDL_REVISION_1,
                DACL_SECURITY_INFORMATION,
                &mut text,
                null_mut(),
            ) == 0
            {
                return Err(io::Error::last_os_error());
            }
            let out = read_wide(text).to_string_lossy().into_owned();
            LocalFree(text.cast());
            Ok(out)
        }
    }
}

/// Makes the instances of one pipe, as `local/windows.rs` does.
pub struct PipeMaker {
    name: String,
    security: Security,
}

impl PipeMaker {
    pub fn new(name: &str, sddl: &str) -> io::Result<Self> {
        Ok(Self {
            name: name.to_owned(),
            security: Security::from_text(sddl)?,
        })
    }

    /// Needs a tokio runtime around it.
    pub fn make(&self, first: bool) -> io::Result<NamedPipeServer> {
        let mut options = ServerOptions::new();
        options
            .first_pipe_instance(first)
            .reject_remote_clients(true);
        let mut attributes = SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: self.security.descriptor,
            bInheritHandle: 0,
        };
        // SAFETY: valid attributes whose descriptor lives in `self`.
        unsafe {
            options.create_with_security_attributes_raw(
                &self.name,
                (&raw mut attributes).cast::<c_void>(),
            )
        }
    }
}

/// Tries to make a pipe, or another instance of one that is there.
pub fn make_pipe(name: &str) -> io::Result<()> {
    let name = wide(name);
    // SAFETY: a valid name, Windows's default security; the handle is ours.
    unsafe {
        let pipe = CreateNamedPipeW(
            name.as_ptr(),
            PIPE_ACCESS_DUPLEX,
            PIPE_TYPE_BYTE | PIPE_REJECT_REMOTE_CLIENTS,
            255,
            4096,
            4096,
            0,
            null(),
        );
        if pipe == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        drop(OwnedHandle::from_raw_handle(pipe));
    }
    Ok(())
}

/// Where and how a program starts.
pub struct Start<'a> {
    pub container: Option<&'a Container>,
    pub capabilities: &'a [Capability],
    pub folder: &'a Path,
    /// What it says goes into this file.
    pub out: &'a Path,
    /// In a job that ends it with everything it started.
    pub job: bool,
}

pub struct Child {
    process: OwnedHandle,
    job: Option<OwnedHandle>,
}

impl Child {
    /// Its exit code, unless it needs longer than `limit`.
    pub fn wait(&self, limit: Duration) -> Option<u32> {
        let mut code = 0;
        // SAFETY: the open handle of our child.
        unsafe {
            if WaitForSingleObject(self.process.as_raw_handle(), limit.as_millis() as u32)
                != WAIT_OBJECT_0
            {
                return None;
            }
            GetExitCodeProcess(self.process.as_raw_handle(), &mut code);
        }
        Some(code)
    }

    /// Ends the job; without one, only the program itself.
    pub fn end(&self) {
        // SAFETY: open handles of ours.
        unsafe {
            match &self.job {
                Some(job) => TerminateJobObject(job.as_raw_handle(), 1),
                None => TerminateProcess(self.process.as_raw_handle(), 1),
            }
        };
    }
}

fn new_job() -> io::Result<OwnedHandle> {
    let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
    limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
    // SAFETY: no name, default security; a structure of the size given.
    unsafe {
        let job = CreateJobObjectW(null(), null());
        if job.is_null() {
            return Err(io::Error::last_os_error());
        }
        let job = OwnedHandle::from_raw_handle(job);
        if SetInformationJobObject(
            job.as_raw_handle(),
            JobObjectExtendedLimitInformation,
            (&raw const limits).cast(),
            std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        ) == 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(job)
    }
}

/// A file that the child gets as one of its standard handles.
fn for_child(file: &File) -> io::Result<HANDLE> {
    let handle = file.as_raw_handle();
    // SAFETY: an open handle of ours.
    if unsafe { SetHandleInformation(handle, HANDLE_FLAG_INHERIT, HANDLE_FLAG_INHERIT) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(handle)
}

/// Our variables, with the container's own temporary folder.
fn environment(temp: Option<&Path>) -> Vec<u16> {
    let mut block = Vec::new();
    let mut add = |name: &OsStr, value: &OsStr| {
        block.extend(name.encode_wide());
        block.push(u16::from(b'='));
        block.extend(value.encode_wide());
        block.push(0);
    };
    for (name, value) in std::env::vars_os() {
        let upper = name.to_string_lossy().to_uppercase();
        if temp.is_some() && (upper == "TEMP" || upper == "TMP") {
            continue;
        }
        add(&name, &value);
    }
    if let Some(temp) = temp {
        add(OsStr::new("TEMP"), temp.as_os_str());
        add(OsStr::new("TMP"), temp.as_os_str());
    }
    block.push(0);
    block
}

/// Starts `argv`, whose first word is the path of a program.
pub fn start(argv: &[String], how: &Start) -> io::Result<Child> {
    let mut sids: Vec<Vec<u8>> = Vec::new();
    for capability in how.capabilities {
        let mut size = SECURITY_MAX_SID_SIZE;
        let mut sid = vec![0u8; size as usize];
        // SAFETY: a buffer of the size given.
        if unsafe {
            CreateWellKnownSid(
                capability.kind(),
                null_mut(),
                sid.as_mut_ptr().cast(),
                &mut size,
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        sids.push(sid);
    }
    let mut capabilities: Vec<SID_AND_ATTRIBUTES> = sids
        .iter_mut()
        .map(|sid| SID_AND_ATTRIBUTES {
            Sid: sid.as_mut_ptr().cast(),
            Attributes: SE_GROUP_ENABLED,
        })
        .collect();
    let security = how.container.map(|c| SECURITY_CAPABILITIES {
        AppContainerSid: c.sid,
        Capabilities: if capabilities.is_empty() {
            null_mut()
        } else {
            capabilities.as_mut_ptr()
        },
        CapabilityCount: capabilities.len() as u32,
        Reserved: 0,
    });

    let mut size = 0;
    // SAFETY: asks for the size only, and fails by design.
    unsafe { InitializeProcThreadAttributeList(null_mut(), 1, 0, &mut size) };
    let mut words = vec![0usize; size.div_ceil(std::mem::size_of::<usize>()) + 1];
    let list: LPPROC_THREAD_ATTRIBUTE_LIST = words.as_mut_ptr().cast();
    // SAFETY: a buffer of at least that size, aligned.
    if unsafe { InitializeProcThreadAttributeList(list, 1, 0, &mut size) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let started = start_with(argv, how, security.as_ref(), list);
    // SAFETY: made above, and used no more.
    unsafe { DeleteProcThreadAttributeList(list) };
    started
}

fn start_with(
    argv: &[String],
    how: &Start,
    security: Option<&SECURITY_CAPABILITIES>,
    list: LPPROC_THREAD_ATTRIBUTE_LIST,
) -> io::Result<Child> {
    if let Some(security) = security {
        // SAFETY: a list with room for one; `security` outlives the start.
        if unsafe {
            UpdateProcThreadAttribute(
                list,
                0,
                PROC_THREAD_ATTRIBUTE_SECURITY_CAPABILITIES as usize,
                std::ptr::from_ref(security).cast(),
                std::mem::size_of::<SECURITY_CAPABILITIES>(),
                null_mut(),
                null(),
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
    }
    let input = File::open("NUL")?;
    let output = File::create(how.out)?;
    let mut info = STARTUPINFOEXW::default();
    let extended = how.container.is_some();
    info.StartupInfo.cb = if extended {
        std::mem::size_of::<STARTUPINFOEXW>()
    } else {
        std::mem::size_of::<STARTUPINFOW>()
    } as u32;
    info.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
    info.StartupInfo.hStdInput = for_child(&input)?;
    info.StartupInfo.hStdOutput = for_child(&output)?;
    info.StartupInfo.hStdError = info.StartupInfo.hStdOutput;
    info.lpAttributeList = list;

    let line = argv.iter().map(|a| text::quote(a)).collect::<Vec<_>>();
    let mut line = wide(line.join(" "));
    let temp = how.container.map(Container::temp).transpose()?;
    let environment = environment(temp.as_deref());
    let folder = wide(how.folder);
    let job = how.job.then(new_job).transpose()?;
    let mut made = PROCESS_INFORMATION::default();
    let mut flags = CREATE_UNICODE_ENVIRONMENT | CREATE_SUSPENDED;
    if extended {
        flags |= EXTENDED_STARTUPINFO_PRESENT;
    }
    // SAFETY: a command line that may be written, the list, handles,
    // variables and folder made above, all alive until the call returns.
    let ok = unsafe {
        CreateProcessW(
            null(),
            line.as_mut_ptr(),
            null(),
            null(),
            1,
            flags,
            environment.as_ptr().cast(),
            folder.as_ptr(),
            &info.StartupInfo,
            &mut made,
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: both handles came from CreateProcessW and are ours.
    let (process, thread) = unsafe {
        (
            OwnedHandle::from_raw_handle(made.hProcess),
            OwnedHandle::from_raw_handle(made.hThread),
        )
    };
    let child = Child { process, job };
    if let Some(job) = &child.job {
        // SAFETY: an open job and our child, which has not run yet.
        if unsafe { AssignProcessToJobObject(job.as_raw_handle(), child.process.as_raw_handle()) }
            == 0
        {
            let e = io::Error::last_os_error();
            // SAFETY: our child, which must not run outside the job.
            unsafe { TerminateProcess(child.process.as_raw_handle(), 1) };
            return Err(e);
        }
    }
    // SAFETY: the child's first thread, which waits.
    unsafe { ResumeThread(thread.as_raw_handle()) };
    Ok(child)
}

/// Waits until `there` gives something, looking again and again.
pub fn until<T>(limit: Duration, mut there: impl FnMut() -> Option<T>) -> Option<T> {
    let end = Instant::now() + limit;
    loop {
        if let Some(found) = there() {
            return Some(found);
        }
        if Instant::now() > end {
            return None;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}
