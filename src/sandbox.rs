//! Runs one program inside a Windows AppContainer *and* a job object.
//!
//! * AppContainer: no access to the owner's files, no network, no other programs. It is the same
//!   boundary Windows uses for Store apps and browsers use for web pages. Only the folders passed
//!   as `read` and `write` are opened to it.
//! * Job object: hard limits on processor share and memory, no child processes, and the program
//!   is ended by Windows itself if this one goes away for any reason.
use anyhow::{Context, Result, bail};
use std::{ffi::OsStr, fs::File, mem::{size_of, zeroed}, os::windows::{ffi::OsStrExt, io::FromRawHandle}, path::Path, ptr::{null, null_mut}};
use windows_sys::Win32::{
    Foundation::*,
    Security::{Authorization::*, Isolation::*, *},
    Storage::FileSystem::*,
    System::{JobObjects::*, Pipes::CreatePipe, Threading::*},
};

fn wide(s: impl AsRef<OsStr>) -> Vec<u16> { s.as_ref().encode_wide().chain([0]).collect() }
fn last(what: &str) -> anyhow::Error { anyhow::anyhow!("{what}: {}", std::io::Error::last_os_error()) }

/// The capability named in the permissions of Windows' virtualisation device (\\Device\\VidExo).
const HYPERVISOR: &str = "S-1-15-3-1024-1350733694-1533467442-3402045280-1710179238-1008639688-2282869650-3611451526-669908847";

pub struct Limits {
    /// Share of the whole processor, 1..=100.
    pub cpu_percent: u32,
    /// Most memory the program may commit, in MB.
    pub memory_mb: u64,
}

pub struct Boxed {
    process: HANDLE,
    job: HANDLE,
    desk: HANDLE,
    pub pid: u32,
}
unsafe impl Send for Boxed {}
unsafe impl Sync for Boxed {}

#[derive(Default, Clone, Copy, Debug)]
pub struct Usage { pub cpu_100ns: u64, pub memory: u64, pub peak: u64, pub read: u64, pub written: u64 }

struct Sid(PSID);
impl Drop for Sid { fn drop(&mut self) { unsafe { FreeSid(self.0); } } }

fn container(name: &str) -> Result<Sid> {
    let (n, mut sid) = (wide(name), null_mut());
    unsafe {
        let hr = CreateAppContainerProfile(n.as_ptr(), n.as_ptr(), n.as_ptr(), null(), 0, &mut sid);
        if hr < 0 {
            let hr2 = DeriveAppContainerSidFromAppContainerName(n.as_ptr(), &mut sid);
            if hr2 < 0 { bail!("sandbox profile: {hr:#x} / {hr2:#x}"); }
        }
    }
    Ok(Sid(sid))
}

/// Adds one entry for the sandbox to a folder's permissions; existing entries stay as they are.
fn open_folder(path: &Path, sid: PSID, access: u32) -> Result<()> {
    let p = wide(path);
    unsafe {
        let (mut old, mut sd, mut new): (*mut ACL, PSECURITY_DESCRIPTOR, *mut ACL) = (null_mut(), null_mut(), null_mut());
        let e = GetNamedSecurityInfoW(p.as_ptr(), SE_FILE_OBJECT, DACL_SECURITY_INFORMATION, null_mut(), null_mut(), &mut old, null_mut(), &mut sd);
        if e != 0 { bail!("reading permissions of {}: {e}", path.display()); }
        let mut ea: EXPLICIT_ACCESS_W = zeroed();
        ea.grfAccessPermissions = access;
        ea.grfAccessMode = SET_ACCESS;
        ea.grfInheritance = SUB_CONTAINERS_AND_OBJECTS_INHERIT;
        ea.Trustee.TrusteeForm = TRUSTEE_IS_SID;
        ea.Trustee.TrusteeType = TRUSTEE_IS_WELL_KNOWN_GROUP;
        ea.Trustee.ptstrName = sid as *mut u16;
        let e = SetEntriesInAclW(1, &ea, old, &mut new);
        let e = if e == 0 { SetNamedSecurityInfoW(p.as_ptr() as *mut u16, SE_FILE_OBJECT, DACL_SECURITY_INFORMATION, null_mut(), null_mut(), new, null_mut()) } else { e };
        LocalFree(new as _);
        LocalFree(sd as _);
        if e != 0 { bail!("setting permissions of {}: {e}", path.display()); }
    }
    Ok(())
}

/// Quotes one argument the way Windows programs read it back.
fn quote(a: &str) -> String {
    if !a.is_empty() && !a.contains([' ', '\t', '"']) { return a.into(); }
    let (mut o, mut slashes) = (String::from("\""), 0);
    for c in a.chars() {
        match c {
            '\\' => slashes += 1,
            '"' => { o.extend(std::iter::repeat_n('\\', slashes + 1)); slashes = 0 }
            _ => slashes = 0,
        }
        o.push(c);
    }
    o.extend(std::iter::repeat_n('\\', slashes));
    o + "\""
}

unsafe fn own_desktop(sid: PSID) -> Result<windows_sys::Win32::System::StationsAndDesktops::HDESK> {
    unsafe {
        let mut text = null_mut();
        if ConvertSidToStringSidW(sid, &mut text) == 0 { return Err(last("sandbox name")); }
        let n = (0..).take_while(|i| *text.add(*i) != 0).count();
        let sddl = format!("D:(A;;GA;;;SY)(A;;GA;;;IU)(A;;GA;;;{})S:(ML;;NW;;;LW)", String::from_utf16_lossy(std::slice::from_raw_parts(text, n)));
        LocalFree(text as _);
        let mut sd = null_mut();
        if ConvertStringSecurityDescriptorToSecurityDescriptorW(wide(&sddl).as_ptr(), 1, &mut sd, null_mut()) == 0 { return Err(last("desktop permissions")); }
        let sa = SECURITY_ATTRIBUTES { nLength: size_of::<SECURITY_ATTRIBUTES>() as u32, lpSecurityDescriptor: sd, bInheritHandle: 0 };
        let d = windows_sys::Win32::System::StationsAndDesktops::CreateDesktopW(wide("SpareRoom").as_ptr(), null(), null(), 0, GENERIC_ALL, &sa);
        LocalFree(sd as _);
        if d.is_null() { return Err(last("desktop")); }
        Ok(d)
    }
}

pub struct Pipes { pub stdin: File, pub stdout: File }

impl Boxed {
    pub fn spawn(profile: &str, exe: &Path, args: &[String], dir: &Path, read: &[&Path], write: &[&Path], log: &Path, lim: &Limits) -> Result<(Self, Pipes)> {
        let sid = container(profile)?;
        for p in read { open_folder(p, sid.0, FILE_GENERIC_READ | FILE_GENERIC_EXECUTE)?; }
        for p in write { open_folder(p, sid.0, FILE_GENERIC_READ | FILE_GENERIC_WRITE | DELETE)?; }
        unsafe {
            let job = CreateJobObjectW(null(), null());
            if job.is_null() { return Err(last("job object")); }
            let mut me = Self { process: null_mut(), job, pid: 0, desk: null_mut() };
            let mut ext: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = zeroed();
            ext.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE | JOB_OBJECT_LIMIT_ACTIVE_PROCESS | JOB_OBJECT_LIMIT_JOB_MEMORY
                | JOB_OBJECT_LIMIT_DIE_ON_UNHANDLED_EXCEPTION | JOB_OBJECT_LIMIT_PRIORITY_CLASS;
            ext.BasicLimitInformation.ActiveProcessLimit = 1;
            ext.BasicLimitInformation.PriorityClass = BELOW_NORMAL_PRIORITY_CLASS; // the owner's own programs go first
            ext.JobMemoryLimit = (lim.memory_mb as usize) << 20;
            if SetInformationJobObject(job, JobObjectExtendedLimitInformation, &ext as *const _ as _, size_of_val(&ext) as u32) == 0 { return Err(last("job limits")); }
            let ui: u32 = 0xff; // every desktop restriction: clipboard, other windows, display settings, logging off
            if SetInformationJobObject(job, JobObjectBasicUIRestrictions, &ui as *const _ as _, 4) == 0 { return Err(last("job desktop limits")); }
            me.set_cpu(lim.cpu_percent)?;

            let sa = SECURITY_ATTRIBUTES { nLength: size_of::<SECURITY_ATTRIBUTES>() as u32, lpSecurityDescriptor: null_mut(), bInheritHandle: 1 };
            let (mut in_r, mut in_w, mut out_r, mut out_w) = (null_mut(), null_mut(), null_mut(), null_mut());
            if CreatePipe(&mut in_r, &mut in_w, &sa, 0) == 0 || CreatePipe(&mut out_r, &mut out_w, &sa, 0) == 0 { return Err(last("pipes")); }
            SetHandleInformation(in_w, HANDLE_FLAG_INHERIT, 0);
            SetHandleInformation(out_r, HANDLE_FLAG_INHERIT, 0);
            let err = CreateFileW(wide(log).as_ptr(), GENERIC_WRITE, FILE_SHARE_READ, &sa, CREATE_ALWAYS, 0, null_mut());
            if err == INVALID_HANDLE_VALUE { return Err(last("log file")); }

            // The single permission this sandbox gets: Windows' own capability for using the hypervisor.
            // Deliberately absent: internet, home network, files, devices.
            let mut hv = null_mut();
            if ConvertStringSidToSidW(wide(HYPERVISOR).as_ptr(), &mut hv) == 0 { return Err(last("hypervisor permission")); }
            let mut cap = [SID_AND_ATTRIBUTES { Sid: hv, Attributes: 4 /* SE_GROUP_ENABLED */ }];
            let mut caps = SECURITY_CAPABILITIES { AppContainerSid: sid.0, Capabilities: cap.as_mut_ptr(), CapabilityCount: 1, Reserved: 0 };
            let mut handles = [in_r, out_w, err];
            let mut jobs = [job];
            let mut size = 0usize;
            InitializeProcThreadAttributeList(null_mut(), 3, 0, &mut size);
            let mut mem = vec![0u64; size.div_ceil(8)];
            let list = mem.as_mut_ptr() as LPPROC_THREAD_ATTRIBUTE_LIST;
            if InitializeProcThreadAttributeList(list, 3, 0, &mut size) == 0
                || UpdateProcThreadAttribute(list, 0, PROC_THREAD_ATTRIBUTE_SECURITY_CAPABILITIES as usize, &mut caps as *mut _ as _, size_of_val(&caps), null_mut(), null()) == 0
                || UpdateProcThreadAttribute(list, 0, PROC_THREAD_ATTRIBUTE_HANDLE_LIST as usize, handles.as_mut_ptr() as _, size_of_val(&handles), null_mut(), null()) == 0
                || UpdateProcThreadAttribute(list, 0, PROC_THREAD_ATTRIBUTE_JOB_LIST as usize, jobs.as_mut_ptr() as _, size_of_val(&jobs), null_mut(), null()) == 0
            { return Err(last("sandbox attributes")); }
            let mut si: STARTUPINFOEXW = zeroed();
            si.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
            si.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
            (si.StartupInfo.hStdInput, si.StartupInfo.hStdOutput, si.StartupInfo.hStdError) = (in_r, out_w, err);
            si.lpAttributeList = list;
            // a desktop of its own: whatever window it opens can never appear on the owner's screen
            let desk = own_desktop(sid.0)?;
            let mut desk_name = wide("WinSta0\\SpareRoom");
            si.StartupInfo.lpDesktop = desk_name.as_mut_ptr();
            let line = std::iter::once(exe.to_string_lossy().into_owned()).chain(args.iter().cloned()).map(|a| quote(&a)).collect::<Vec<_>>().join(" ");
            // a clean environment: nothing about the owner's account is passed on
            let root = std::env::var("SystemRoot").unwrap_or("C:\\Windows".into());
            // (Windows itself needs LOCALAPPDATA to set the sandbox up, and replaces it with the sandbox's own folder)
            let local = std::env::var("LOCALAPPDATA").unwrap_or_default();
            let env: Vec<u16> = format!("LOCALAPPDATA={local}\0PATH={root}\\System32\0SystemRoot={root}\0TEMP={0}\0TMP={0}\0\0", dir.display()).encode_utf16().collect();
            let mut pi: PROCESS_INFORMATION = zeroed();
            let ok = CreateProcessW(wide(exe).as_ptr(), wide(&line).as_mut_ptr(), null(), null(), 1,
                EXTENDED_STARTUPINFO_PRESENT | CREATE_UNICODE_ENVIRONMENT | CREATE_NO_WINDOW, env.as_ptr() as _, wide(dir).as_ptr(), &si.StartupInfo, &mut pi);
            let e = std::io::Error::last_os_error();
            DeleteProcThreadAttributeList(list);
            LocalFree(hv as _);
            me.desk = desk; // Windows removes a desktop as soon as nobody holds it
            for h in [in_r, out_w, err] { CloseHandle(h); }
            let pipes = Pipes { stdin: File::from_raw_handle(in_w as _), stdout: File::from_raw_handle(out_r as _) };
            if ok == 0 { return Err(e).context("starting the sandboxed program"); }
            CloseHandle(pi.hThread);
            (me.process, me.pid) = (pi.hProcess, pi.dwProcessId);
            Ok((me, pipes))
        }
    }

    /// Changes the processor share while the program runs.
    pub fn set_cpu(&self, percent: u32) -> Result<()> {
        unsafe {
            let mut c: JOBOBJECT_CPU_RATE_CONTROL_INFORMATION = zeroed();
            c.ControlFlags = JOB_OBJECT_CPU_RATE_CONTROL_ENABLE | JOB_OBJECT_CPU_RATE_CONTROL_HARD_CAP;
            c.Anonymous.CpuRate = percent.clamp(1, 100) * 100;
            if SetInformationJobObject(self.job, JobObjectCpuRateControlInformation, &c as *const _ as _, size_of_val(&c) as u32) == 0 { return Err(last("processor limit")); }
        }
        Ok(())
    }

    pub fn usage(&self) -> Usage {
        unsafe {
            let mut a: JOBOBJECT_BASIC_AND_IO_ACCOUNTING_INFORMATION = zeroed();
            QueryInformationJobObject(self.job, JobObjectBasicAndIoAccountingInformation, &mut a as *mut _ as _, size_of_val(&a) as u32, null_mut());
            let mut m: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = zeroed();
            QueryInformationJobObject(self.job, JobObjectExtendedLimitInformation, &mut m as *mut _ as _, size_of_val(&m) as u32, null_mut());
            let mut p: windows_sys::Win32::System::ProcessStatus::PROCESS_MEMORY_COUNTERS = zeroed();
            windows_sys::Win32::System::ProcessStatus::K32GetProcessMemoryInfo(self.process, &mut p, size_of_val(&p) as u32);
            Usage { cpu_100ns: (a.BasicInfo.TotalUserTime + a.BasicInfo.TotalKernelTime) as u64, memory: p.WorkingSetSize as u64, peak: m.PeakJobMemoryUsed as u64,
                read: a.IoInfo.ReadTransferCount, written: a.IoInfo.WriteTransferCount }
        }
    }

    pub fn exited(&self) -> Option<u32> {
        unsafe {
            if WaitForSingleObject(self.process, 0) != WAIT_OBJECT_0 { return None; }
            let mut c = 0;
            GetExitCodeProcess(self.process, &mut c);
            Some(c)
        }
    }

    /// Lets every other program's graphics work go before this one's.
    /// Windows refuses until the program has started using the card; then this answers true.
    pub fn graphics_last(&self) -> bool {
        #[link(name = "gdi32")]
        unsafe extern "system" { fn D3DKMTSetProcessSchedulingPriorityClass(p: HANDLE, class: i32) -> i32; }
        unsafe { D3DKMTSetProcessSchedulingPriorityClass(self.process, 0) >= 0 }
    }

    /// Ends it at once. Does not need the program to answer.
    pub fn kill(&self) { unsafe { TerminateJobObject(self.job, 1); } }
}
impl Drop for Boxed { fn drop(&mut self) { unsafe { CloseHandle(self.job); if !self.process.is_null() { CloseHandle(self.process); } if !self.desk.is_null() { windows_sys::Win32::System::StationsAndDesktops::CloseDesktop(self.desk); } } } }

/// Removes the sandbox profile from Windows (used by uninstall).
pub fn forget(profile: &str) { unsafe { DeleteAppContainerProfile(wide(profile).as_ptr()); } }
