// SPDX-License-Identifier: GPL-3.0-only
//! Starts a build without administrator rights when the runner has them. The
//! runner needs them for PresentMon, and a build is a program from anybody.
//! The build gets a copy of our own token in which the Administrators group
//! only counts for refusals, with the privileges and the integrity level of a
//! normal program. It stays the same account, in the same session.

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString, c_void};
use std::mem::{size_of, zeroed};
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::{Path, PathBuf};
use std::ptr::{null, null_mut};

use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_ACCESS_DENIED, GetLastError, HANDLE, HANDLE_FLAG_INHERIT, LocalFree,
    SetHandleInformation,
};
use windows_sys::Win32::Security::Authorization::{
    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
    ConvertStringSidToSidW, EXPLICIT_ACCESS_W, GRANT_ACCESS, GetSecurityInfo, NO_MULTIPLE_TRUSTEE,
    SDDL_REVISION_1, SE_WINDOW_OBJECT, SetEntriesInAclW, SetSecurityInfo, TRUSTEE_IS_SID,
    TRUSTEE_IS_UNKNOWN, TRUSTEE_W,
};
use windows_sys::Win32::Security::{
    ACL, CreateRestrictedToken, DACL_SECURITY_INFORMATION, GetLengthSid, GetSecurityDescriptorDacl,
    GetTokenInformation, LUA_TOKEN, NO_INHERITANCE, PSID, SECURITY_ATTRIBUTES, SID_AND_ATTRIBUTES,
    SetTokenInformation, TOKEN_ADJUST_DEFAULT, TOKEN_ASSIGN_PRIMARY, TOKEN_DEFAULT_DACL,
    TOKEN_DUPLICATE, TOKEN_ELEVATION, TOKEN_INFORMATION_CLASS, TOKEN_MANDATORY_LABEL, TOKEN_OWNER,
    TOKEN_QUERY, TOKEN_USER, TokenDefaultDacl, TokenElevation, TokenIntegrityLevel, TokenOwner,
    TokenUser,
};
use windows_sys::Win32::Storage::FileSystem::CreateDirectoryW;
use windows_sys::Win32::System::SystemInformation::GetSystemWindowsDirectoryW;
use windows_sys::Win32::System::Threading::{
    CREATE_NO_WINDOW, CREATE_SUSPENDED, CREATE_UNICODE_ENVIRONMENT, CreateProcessAsUserW,
    DeleteProcThreadAttributeList, EXTENDED_STARTUPINFO_PRESENT, GetCurrentProcess,
    GetCurrentThreadId, InitializeProcThreadAttributeList, OpenProcessToken,
    PROC_THREAD_ATTRIBUTE_HANDLE_LIST, PROCESS_INFORMATION, STARTF_USESTDHANDLES, STARTUPINFOEXW,
    STARTUPINFOW, UpdateProcThreadAttribute,
};

use super::game::last_error;

/// The integrity level of a program that was started normally.
const MEDIUM: &str = "S-1-16-8192";
const SE_GROUP_INTEGRITY: u32 = 0x20;
const READ_CONTROL: u32 = 0x0002_0000;
const WINSTA_ALL_ACCESS: u32 = 0x037F;
const DESKTOP_ALL_NON_ADMIN: u32 = 0x01FF;

#[link(name = "user32")]
unsafe extern "system" {
    fn GetProcessWindowStation() -> HANDLE;
    fn GetThreadDesktop(thread_id: u32) -> HANDLE;
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain([0]).collect()
}

fn own_token() -> Result<OwnedHandle, String> {
    let rights = TOKEN_DUPLICATE | TOKEN_ASSIGN_PRIMARY | TOKEN_QUERY | TOKEN_ADJUST_DEFAULT;
    let mut token: HANDLE = null_mut();
    // SAFETY: the new handle is our own.
    unsafe {
        if OpenProcessToken(GetCurrentProcess(), rights, &mut token) == 0 {
            return Err(last_error("reading our own rights"));
        }
        Ok(OwnedHandle::from_raw_handle(token))
    }
}

/// Whether this process has administrator rights in use.
pub fn has_admin() -> Result<bool, String> {
    let token = own_token()?;
    // SAFETY: a structure of the size that is given.
    unsafe {
        let mut elevation: TOKEN_ELEVATION = zeroed();
        let size = size_of::<TOKEN_ELEVATION>() as u32;
        let to = (&raw mut elevation).cast();
        if GetTokenInformation(token.as_raw_handle(), TokenElevation, to, size, &mut 0) == 0 {
            return Err(last_error("reading our own rights"));
        }
        Ok(elevation.TokenIsElevated != 0)
    }
}

/// Memory that Windows gave us.
struct Local(*mut c_void);

impl Drop for Local {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: from a function that says to free it so.
            unsafe { LocalFree(self.0) };
        }
    }
}

fn query_token_info(
    token: HANDLE,
    class: TOKEN_INFORMATION_CLASS,
    what: &str,
) -> Result<Vec<usize>, String> {
    let mut len: u32 = 0;
    // SAFETY: first call queries the required buffer size.
    unsafe { GetTokenInformation(token, class, null_mut(), 0, &mut len) };
    if len == 0 {
        return Err(last_error(what));
    }
    let mut buf = vec![0usize; (len as usize).div_ceil(size_of::<usize>())];
    let byte_len = (buf.len() * size_of::<usize>()) as u32;
    // SAFETY: buf is pointer-aligned and at least `len` bytes.
    if unsafe { GetTokenInformation(token, class, buf.as_mut_ptr().cast(), byte_len, &mut len) } == 0
    {
        return Err(last_error(what));
    }
    Ok(buf)
}

fn grant_window_object_access(handle: HANDLE, user_sid: PSID, access: u32) {
    if handle.is_null() || user_sid.is_null() {
        return;
    }
    let mut old_dacl: *mut ACL = null_mut();
    let mut old_sd: *mut c_void = null_mut();
    // SAFETY: query existing DACL; old_sd is freed with LocalFree via Local.
    let err = unsafe {
        GetSecurityInfo(
            handle,
            SE_WINDOW_OBJECT,
            DACL_SECURITY_INFORMATION,
            null_mut(),
            null_mut(),
            &mut old_dacl,
            null_mut(),
            &mut old_sd,
        )
    };
    if err != 0 {
        return;
    }
    let _sd = Local(old_sd);
    // A NULL DACL already grants full access to everyone; do not replace it with a single-ACE DACL.
    if old_dacl.is_null() {
        return;
    }
    let ea = EXPLICIT_ACCESS_W {
        grfAccessPermissions: access,
        grfAccessMode: GRANT_ACCESS,
        grfInheritance: NO_INHERITANCE,
        Trustee: TRUSTEE_W {
            pMultipleTrustee: null_mut(),
            MultipleTrusteeOperation: NO_MULTIPLE_TRUSTEE,
            TrusteeForm: TRUSTEE_IS_SID,
            TrusteeType: TRUSTEE_IS_UNKNOWN,
            ptstrName: user_sid.cast(),
        },
    };
    let mut new_dacl: *mut ACL = null_mut();
    // SAFETY: valid EXPLICIT_ACCESS_W and existing DACL; new_dacl freed with LocalFree via Local.
    if unsafe { SetEntriesInAclW(1, &ea, old_dacl, &mut new_dacl) } != 0 || new_dacl.is_null() {
        return;
    }
    let _dacl = Local(new_dacl.cast());
    // Best-effort: standard UAC desktops already allow the logon SID.
    unsafe {
        let _ = SetSecurityInfo(
            handle,
            SE_WINDOW_OBJECT,
            DACL_SECURITY_INFORMATION,
            null_mut(),
            null_mut(),
            new_dacl,
            null(),
        );
    }
}

/// Our own token without the administrator rights.
fn reduced_token() -> Result<OwnedHandle, String> {
    let own = own_token()?;
    // SAFETY: all structures have the size that is given and live long enough.
    unsafe {
        let mut token: HANDLE = null_mut();
        let made = CreateRestrictedToken(
            own.as_raw_handle(),
            LUA_TOKEN,
            0,
            null(),
            0,
            null(),
            0,
            null(),
            &mut token,
        );
        if made == 0 {
            return Err(last_error("leaving out the administrator rights"));
        }
        let token = OwnedHandle::from_raw_handle(token);
        let set = |class, value: *const c_void, size: usize| {
            if SetTokenInformation(token.as_raw_handle(), class, value, size as u32) == 0 {
                return Err(last_error("setting the rights of the build"));
            }
            Ok(())
        };

        let user_buf =
            query_token_info(token.as_raw_handle(), TokenUser, "reading our own account")?;
        let user: PSID = (*user_buf.as_ptr().cast::<TOKEN_USER>()).User.Sid;
        if user.is_null() {
            return Err("our own account SID was null".into());
        }
        // What the build makes belongs to the user and not to the
        // administrators, and it can open its own objects again.
        let owner = TOKEN_OWNER { Owner: user };
        set(TokenOwner, (&raw const owner).cast(), size_of::<TOKEN_OWNER>())?;
        let mut text = null_mut();
        if ConvertSidToStringSidW(user, &mut text) == 0 || text.is_null() {
            return Err(last_error("reading our own account"));
        }
        let _text = Local(text.cast());
        let length = (0..).take_while(|i| *text.add(*i) != 0).count();
        let account = String::from_utf16_lossy(std::slice::from_raw_parts(text, length));
        let access = wide(&format!("D:(A;;GA;;;SY)(A;;GA;;;BA)(A;;GA;;;{account})"));
        let mut described = null_mut();
        let made = ConvertStringSecurityDescriptorToSecurityDescriptorW(
            access.as_ptr(),
            SDDL_REVISION_1,
            &mut described,
            null_mut(),
        );
        if made == 0 || described.is_null() {
            return Err(last_error("setting the rights of the build"));
        }
        let _described = Local(described);
        let (mut present, mut default) = (0, 0);
        let mut acl: *mut ACL = null_mut();
        if GetSecurityDescriptorDacl(described, &mut present, &mut acl, &mut default) == 0
            || present == 0
            || acl.is_null()
        {
            return Err(last_error("setting the rights of the build"));
        }
        let default_acl = TOKEN_DEFAULT_DACL { DefaultDacl: acl };
        let size = size_of::<TOKEN_DEFAULT_DACL>();
        set(TokenDefaultDacl, (&raw const default_acl).cast(), size)?;

        let mut level: PSID = null_mut();
        if ConvertStringSidToSidW(wide(MEDIUM).as_ptr(), &mut level) == 0 || level.is_null() {
            return Err(last_error("setting the rights of the build"));
        }
        let level_guard = Local(level);
        let sid_len = GetLengthSid(level) as usize;
        if sid_len == 0 {
            return Err("Medium integrity SID had zero length".into());
        }
        // Keep TOKEN_MANDATORY_LABEL and its SID bytes contiguous in one pointer-aligned buffer.
        let header_size = size_of::<TOKEN_MANDATORY_LABEL>();
        let total = header_size + sid_len;
        let mut buf = vec![0usize; total.div_ceil(size_of::<usize>())];
        let base_ptr = buf.as_mut_ptr().cast::<u8>();
        let inline_sid = base_ptr.add(header_size);
        std::ptr::copy_nonoverlapping(level.cast::<u8>(), inline_sid, sid_len);
        let label = TOKEN_MANDATORY_LABEL {
            Label: SID_AND_ATTRIBUTES { Sid: inline_sid.cast(), Attributes: SE_GROUP_INTEGRITY },
        };
        std::ptr::write(base_ptr.cast::<TOKEN_MANDATORY_LABEL>(), label);
        drop(level_guard);
        set(TokenIntegrityLevel, base_ptr.cast(), total)?;
        Ok(token)
    }
}

/// A copy of a tool that runs with administrator rights, in a folder that only administrators can change. The build runs
/// as the same user as we do and may write where the tool lies: it could replace the tool after the check, or
/// put a DLL beside it. Both are gone when this is dropped.
pub struct ProtectedCopy {
    folder: PathBuf,
    pub file: PathBuf,
}

impl ProtectedCopy {
    /// Copies `file` if it has this SHA-256.
    pub fn new(file: &Path, sha256: &str) -> Result<ProtectedCopy, String> {
        use sha2::Digest as _;
        let said = |e: std::io::Error| format!("{}: {e}", file.display());
        let bytes = std::fs::read(file).map_err(said)?;
        let is: String =
            sha2::Sha256::digest(&bytes).iter().map(|b| format!("{b:02x}")).collect();
        if is != sha256 {
            return Err(format!("{} was changed after its check", file.display()));
        }
        let folder = protected_folder(&windows_temp()?, "O:BA")?;
        let copy = folder.join(file.file_name().unwrap_or_default());
        let copy = ProtectedCopy { folder, file: copy };
        std::fs::write(&copy.file, &bytes)
            .map_err(|e| format!("{}: {e}", copy.file.display()))?;
        Ok(copy)
    }
}

impl Drop for ProtectedCopy {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.file);
        let _ = std::fs::remove_dir(&self.folder);
    }
}

/// `Temp` of Windows itself. Nobody can move or delete there what is another account's.
fn windows_temp() -> Result<PathBuf, String> {
    let mut path = [0u16; 260];
    // SAFETY: writes at most as many characters as are given.
    let length = unsafe { GetSystemWindowsDirectoryW(path.as_mut_ptr(), path.len() as u32) };
    if length == 0 || length as usize >= path.len() {
        return Err(last_error("finding the folder of Windows"));
    }
    Ok(PathBuf::from(OsString::from_wide(&path[..length as usize])).join("Temp"))
}

/// Makes a new folder in `base` that only administrators can change. `OW` takes from its owner the right to change
/// the access. The tests give no `owner`: without administrator rights nobody can name one.
fn protected_folder(base: &Path, owner: &str) -> Result<PathBuf, String> {
    let access = wide(&format!(
        "{owner}D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;0x1200a9;;;OW)(A;OICI;0x1200a9;;;BU)"
    ));
    let now = std::time::UNIX_EPOCH.elapsed().map_or(0, |t| t.as_nanos());
    let folder = base.join(format!("MeridianRunner-{}-{now}", std::process::id()));
    let path: Vec<u16> = folder.as_os_str().encode_wide().chain([0]).collect();
    // SAFETY: all structures live until the call is over. It fails if the folder is there already.
    unsafe {
        let mut described = null_mut();
        let made = ConvertStringSecurityDescriptorToSecurityDescriptorW(
            access.as_ptr(),
            SDDL_REVISION_1,
            &mut described,
            null_mut(),
        );
        if made == 0 {
            return Err(last_error("making a protected folder"));
        }
        let _described = Local(described);
        let security = SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: described,
            bInheritHandle: 0,
        };
        if CreateDirectoryW(path.as_ptr(), &security) == 0 {
            return Err(last_error("making a protected folder"));
        }
    }
    Ok(folder)
}

/// Opens a file so that nobody can change, move or replace it as long as the answer lives.
pub fn hold(file: &Path) -> Result<std::fs::File, String> {
    use std::os::windows::fs::OpenOptionsExt;
    const FILE_SHARE_READ: u32 = 1;
    std::fs::OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ)
        .open(file)
        .map_err(|e| format!("{}: {e}", file.display()))
}

/// One argument as `CommandLineToArgvW` reads it back.
fn quoted(line: &mut Vec<u16>, argument: &OsStr) {
    const QUOTE: u16 = b'"' as u16;
    const SLASH: u16 = b'\\' as u16;
    let units: Vec<u16> = argument.encode_wide().collect();
    let plain = !units.is_empty() && !units.iter().any(|c| [32, 9, 10, 11, QUOTE].contains(c));
    if plain {
        line.extend(units);
        return;
    }
    line.push(QUOTE);
    let mut slashes = 0;
    for unit in units {
        if unit == QUOTE {
            line.extend(std::iter::repeat_n(SLASH, slashes + 1));
        }
        slashes = if unit == SLASH { slashes + 1 } else { 0 };
        line.push(unit);
    }
    line.extend(std::iter::repeat_n(SLASH, slashes));
    line.push(QUOTE);
}

/// Our own environment with the changes, as Windows takes it: sorted, and
/// upper and lower case are the same name.
fn environment(changes: &[(String, Option<String>)]) -> Result<Vec<u16>, String> {
    let key = |name: &OsStr| name.to_string_lossy().to_uppercase();
    let mut all: BTreeMap<String, (OsString, OsString)> =
        std::env::vars_os().map(|(name, value)| (key(&name), (name, value))).collect();
    for (name, value) in changes {
        if name.contains('\0') {
            return Err("an environment variable name has a zero in it".into());
        }
        if let Some(value) = value
            && value.contains('\0')
        {
            return Err(format!("environment variable '{name}' has a zero in it"));
        }
        let name = OsString::from(name);
        match value {
            Some(value) => all.insert(key(&name), (name, value.into())),
            None => all.remove(&key(&name)),
        };
    }
    let mut block = vec![];
    for (name, value) in all.values() {
        block.extend(name.encode_wide().chain([u16::from(b'=')]).chain(value.encode_wide()));
        block.push(0);
    }
    block.extend([0, 0]);
    Ok(block)
}

/// Says which handles a new program gets. Without it the program gets all that can be handed on, and the pipes
/// that the app reads our answers from are among them.
struct HandleList<'a> {
    memory: Vec<usize>,
    _handles: &'a [HANDLE],
}

impl<'a> HandleList<'a> {
    /// `handles` has each handle once.
    fn new(handles: &'a [HANDLE]) -> Result<HandleList<'a>, String> {
        let said = || last_error("choosing the files of the build");
        let mut size = 0;
        // SAFETY: the first call only tells the size. The list points to `handles`, which outlives it.
        unsafe {
            InitializeProcThreadAttributeList(null_mut(), 1, 0, &mut size);
            if size == 0 {
                return Err(said());
            }
            let mut memory = vec![0usize; size.div_ceil(size_of::<usize>())];
            if InitializeProcThreadAttributeList(memory.as_mut_ptr().cast(), 1, 0, &mut size) == 0 {
                return Err(said());
            }
            let mut list = HandleList { memory, _handles: handles };
            let which = PROC_THREAD_ATTRIBUTE_HANDLE_LIST as usize;
            let (from, bytes) = (handles.as_ptr().cast(), size_of_val(handles));
            if UpdateProcThreadAttribute(list.get(), 0, which, from, bytes, null_mut(), null()) == 0 {
                return Err(said());
            }
            Ok(list)
        }
    }

    fn get(&mut self) -> *mut c_void {
        self.memory.as_mut_ptr().cast()
    }
}

impl Drop for HandleList<'_> {
    fn drop(&mut self) {
        // SAFETY: it was set up in `new`.
        unsafe { DeleteProcThreadAttributeList(self.get()) };
    }
}

/// Starts `exe` suspended and without administrator rights: its process and
/// the ID of it. Of our open files it gets the three for its input and output.
pub fn start_reduced(
    exe: &Path,
    args: &[String],
    env: &[(String, Option<String>)],
    folder: &Path,
    output: &std::fs::File,
    errors: &std::fs::File,
) -> Result<(OwnedHandle, u32), String> {
    let token = reduced_token()?;
    let full = |path: &Path| std::path::absolute(path).map_err(|e| e.to_string());
    let (exe, folder) = (full(exe)?, full(folder)?);
    let input = std::fs::File::open("NUL").map_err(|e| e.to_string())?;
    let mut line = vec![];
    quoted(&mut line, exe.as_os_str());
    for argument in args {
        line.push(32);
        quoted(&mut line, OsStr::new(argument));
    }
    line.push(0);
    if line[..line.len() - 1].contains(&0) {
        return Err("an argument has a zero in it".into());
    }
    let path = |path: &Path| path.as_os_str().encode_wide().chain([0]).collect::<Vec<u16>>();
    let (exe, folder, block) = (path(&exe), path(&folder), environment(env)?);
    // Best-effort grant non-admin interactive access to the current window station and desktop
    // so user32.dll initialization succeeds on non-split elevated accounts (e.g. CI runners).
    if let Ok(user_buf) =
        query_token_info(token.as_raw_handle(), TokenUser, "reading our own account")
    {
        // SAFETY: user_buf holds a valid TOKEN_USER populated by GetTokenInformation.
        let user_sid: PSID = unsafe { (*user_buf.as_ptr().cast::<TOKEN_USER>()).User.Sid };
        // SAFETY: process window station and thread desktop borrowed handles (must not be closed).
        let winsta = unsafe { GetProcessWindowStation() };
        let desk = unsafe { GetThreadDesktop(GetCurrentThreadId()) };
        grant_window_object_access(winsta, user_sid, READ_CONTROL | WINSTA_ALL_ACCESS);
        grant_window_object_access(desk, user_sid, READ_CONTROL | DESKTOP_ALL_NON_ADMIN);
    }
    let files = [&input, output, errors].map(|file| file.as_raw_handle());
    let mut given = files.to_vec();
    given.sort_unstable();
    given.dedup();
    let mut list = HandleList::new(&given)?;
    // SAFETY: all buffers live until the call is over; the new handles are ours.
    unsafe {
        let inherit = |yes: bool| {
            files.iter().all(|file| {
                let flag = if yes { HANDLE_FLAG_INHERIT } else { 0 };
                SetHandleInformation(*file, HANDLE_FLAG_INHERIT, flag) != 0
            })
        };
        if !inherit(true) {
            return Err(last_error("giving the build its output files"));
        }
        let mut all: STARTUPINFOEXW = zeroed();
        all.lpAttributeList = list.get();
        let how = &mut all.StartupInfo;
        how.cb = size_of::<STARTUPINFOEXW>() as u32;
        how.dwFlags = STARTF_USESTDHANDLES;
        [how.hStdInput, how.hStdOutput, how.hStdError] = files;
        let mut made: PROCESS_INFORMATION = zeroed();
        let ok = CreateProcessAsUserW(
            token.as_raw_handle(),
            exe.as_ptr(),
            line.as_mut_ptr(),
            null(),
            null(),
            1,
            CREATE_NO_WINDOW
                | CREATE_SUSPENDED
                | CREATE_UNICODE_ENVIRONMENT
                | EXTENDED_STARTUPINFO_PRESENT,
            block.as_ptr().cast(),
            folder.as_ptr(),
            (&raw const all).cast::<STARTUPINFOW>(),
            &mut made,
        );
        let error = GetLastError();
        inherit(false);
        if ok == 0 {
            let hint = if error == ERROR_ACCESS_DENIED {
                ". A build is started without administrator rights, and the account that Meridian \
                 runs as may not use its folder without them. Start Meridian normally, from your \
                 own account"
            } else {
                ""
            };
            return Err(format!("Windows error {error}{hint}"));
        }
        CloseHandle(made.hThread);
        Ok((OwnedHandle::from_raw_handle(made.hProcess), made.dwProcessId))
    }
}

#[cfg(test)]
mod tests {
    use std::os::windows::process::CommandExt;

    use windows_sys::Win32::System::Threading::{INFINITE, WaitForSingleObject};

    use super::super::tree::Tree;
    use super::*;

    fn system(name: &str) -> std::path::PathBuf {
        Path::new(&std::env::var_os("SystemRoot").unwrap()).join("System32").join(name)
    }

    /// Runs it to its end, and answers with what it printed.
    fn run(name: &str, args: &[&str], env: &[(String, Option<String>)]) -> String {
        let out = std::env::temp_dir().join(format!(
            "runner-rights-{}-{:?}.txt",
            std::process::id(),
            std::thread::current().id()
        ));
        let file = std::fs::File::create(&out).unwrap();
        let args: Vec<String> = args.iter().map(|a| a.to_string()).collect();
        let folder = std::env::temp_dir();
        let (process, pid) =
            start_reduced(&system(name), &args, env, &folder, &file, &file).unwrap();
        let _tree = Tree::of(&process, pid).unwrap();
        // SAFETY: a valid handle.
        unsafe { WaitForSingleObject(process.as_raw_handle(), INFINITE) };
        drop(file);
        let said = String::from_utf8_lossy(&std::fs::read(&out).unwrap()).into_owned();
        std::fs::remove_file(&out).unwrap();
        said
    }

    #[test]
    fn nobody_without_administrator_rights_changes_a_protected_folder() {
        let writes = |folder: &Path| {
            let script = format!("echo x>\"{}\"", folder.join("new.dll").display());
            run("cmd.exe", &["/d", "/c", &script], &[]);
            folder.join("new.dll").exists()
        };
        let own = std::env::temp_dir().join(format!("runner-open-{}", std::process::id()));
        std::fs::create_dir_all(&own).unwrap();
        assert!(!own.join("new.dll").exists());
        std::fs::write(own.join("tool.exe"), "tool").unwrap();
        let admin = has_admin().unwrap();
        let folder = protected_folder(&own, if admin { "O:BA" } else { "" }).unwrap();
        assert!(!writes(&folder));
        if !admin {
            assert!(std::fs::write(folder.join("new.dll"), "x").is_err());
        }
        std::fs::remove_dir(&folder).unwrap();
        let file = own.join("tool.exe");
        let sha = super::super::capture::sha256(&file).unwrap();
        assert!(ProtectedCopy::new(&file, "00").is_err());
        if admin {
            let copy = ProtectedCopy::new(&file, &sha).unwrap();
            assert_eq!(std::fs::read(&copy.file).unwrap(), b"tool");
            assert!(!writes(&copy.folder));
            let folder = copy.folder.clone();
            drop(copy);
            assert!(!folder.exists());
        }
        let held = hold(&file).unwrap();
        assert!(std::fs::write(&file, "other").is_err());
        assert!(std::fs::rename(&file, own.join("moved.exe")).is_err());
        assert!(std::fs::rename(&own, own.with_extension("moved")).is_err());
        assert_eq!(std::fs::read(&file).unwrap(), b"tool");
        drop(held);
        std::fs::remove_dir_all(&own).unwrap();
    }

    /// Also when the tests run without administrator rights. With them, as on
    /// the build server, this is the whole point.
    #[test]
    fn a_reduced_program_has_no_administrator_rights() {
        let groups = run("whoami.exe", &["/groups", "/fo", "csv", "/nh"], &[]);
        assert!(groups.contains("S-1-16-8192") && !groups.contains("S-1-16-12288"), "{groups}");
        for privilege in ["SeDebugPrivilege", "SeLoadDriverPrivilege", "SeTakeOwnershipPrivilege"] {
            let all = run("whoami.exe", &["/priv", "/fo", "csv", "/nh"], &[]);
            assert!(all.contains("SeChangeNotifyPrivilege") && !all.contains(privilege), "{all}");
        }
        // It fails for everybody but an administrator, in every language.
        let answer = run("cmd.exe", &["/d", "/c", "net session >nul 2>&1 && echo yes || echo no"], &[]);
        assert_eq!(answer.trim(), "no");
    }

    #[test]
    fn the_environment_and_the_arguments_arrive() {
        let env = [
            ("RUNNER_RIGHTS".to_string(), Some("a b".to_string())),
            ("systemdrive".to_string(), None),
        ];
        let args = ["/d", "/c", "echo", "%RUNNER_RIGHTS%,%SystemDrive%,%SystemRoot:~1,1%"];
        assert_eq!(run("cmd.exe", &args, &env).trim(), "a b,%SystemDrive%,:");
    }

    #[test]
    fn a_reduced_program_gets_no_other_open_file() {
        use std::os::windows::fs::OpenOptionsExt;
        let file = |name: &str| {
            std::env::temp_dir().join(format!("runner-handles-{}-{name}.txt", std::process::id()))
        };
        let (secret, out) = (file("secret"), file("out"));
        let mut alone = std::fs::OpenOptions::new();
        alone.write(true).create(true).share_mode(0);
        let ours = alone.open(&secret).unwrap();
        // SAFETY: our own handle.
        let set = unsafe {
            SetHandleInformation(ours.as_raw_handle(), HANDLE_FLAG_INHERIT, HANDLE_FLAG_INHERIT)
        };
        assert!(set != 0 && alone.open(&secret).is_err());
        let output = std::fs::File::create(&out).unwrap();
        // It stays suspended, and has its handles from the start.
        let folder = std::env::temp_dir();
        let (process, _) =
            start_reduced(&system("whoami.exe"), &[], &[], &folder, &output, &output).unwrap();
        drop(ours);
        // Other tests start programs too, which get it for the moment that they run.
        let free = (0..100).any(|_| {
            std::thread::sleep(std::time::Duration::from_millis(100));
            alone.open(&secret).is_ok()
        });
        // SAFETY: a valid handle.
        unsafe {
            windows_sys::Win32::System::Threading::TerminateProcess(process.as_raw_handle(), 1);
            WaitForSingleObject(process.as_raw_handle(), INFINITE);
        }
        drop(output);
        let _ = (std::fs::remove_file(&secret), std::fs::remove_file(&out));
        assert!(free, "the build has a file of ours that is not for it");
    }

    /// The same as the standard library makes of them.
    #[test]
    fn arguments_are_quoted_as_usual() {
        for text in ["", "a", "a b", "a\"b", "a b\\", "a\\\\\"b c\\\\", "\\\\pc\\x", "a\tb"] {
            let mut ours = vec![];
            quoted(&mut ours, OsStr::new(text));
            let line: Vec<u16> = "x ".encode_utf16().chain(ours).chain([0]).collect();
            assert_eq!(read_back(&line), ["x", text], "{text:?}");
        }
    }

    fn read_back(line: &[u16]) -> Vec<String> {
        #[link(name = "shell32")]
        unsafe extern "system" {
            fn CommandLineToArgvW(line: *const u16, count: *mut i32) -> *mut *mut u16;
        }
        // SAFETY: the line ends with a zero, and Windows tells the count.
        unsafe {
            let mut count = 0;
            let list = CommandLineToArgvW(line.as_ptr(), &mut count);
            let _list = Local(list.cast());
            let one = |i: usize| {
                let text = *list.add(i);
                let length = (0..).take_while(|i| *text.add(*i) != 0).count();
                String::from_utf16_lossy(std::slice::from_raw_parts(text, length))
            };
            (0..count as usize).map(one).collect()
        }
    }

    #[test]
    fn a_program_that_is_not_there_is_an_error() {
        let file = std::fs::File::open("NUL").unwrap();
        let folder = std::env::temp_dir();
        assert!(start_reduced(&system("no-such.exe"), &[], &[], &folder, &file, &file).is_err());
    }

    #[test]
    fn environment_rejects_embedded_nuls() {
        assert!(environment(&[("BAD\0NAME".into(), Some("v".into()))]).is_err());
        assert!(environment(&[("OK".into(), Some("bad\0val".into()))]).is_err());
        assert!(environment(&[("OK".into(), Some("good".into()))]).is_ok());
    }

    /// `net session` is only a fair question if the answer depends on the rights.
    #[test]
    fn our_own_rights_are_read_from_windows() {
        let own = std::process::Command::new(system("whoami.exe"))
            .args(["/groups", "/fo", "csv", "/nh"])
            .creation_flags(CREATE_NO_WINDOW)
            .output()
            .unwrap();
        let high = String::from_utf8_lossy(&own.stdout).contains("S-1-16-12288");
        assert_eq!(has_admin().unwrap(), high);
    }
}
