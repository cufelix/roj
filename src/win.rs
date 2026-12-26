//! What Windows does differently: private folders, background processes and the firewall.
use anyhow::{Context, Result, ensure};
use std::{
    fs,
    io::Error,
    os::windows::{ffi::OsStrExt, process::CommandExt},
    path::Path,
    process::{Command, Stdio},
    ptr::null_mut,
};
use windows_sys::Win32::{
    Foundation::{HANDLE_FLAG_INHERIT, LocalFree, SetHandleInformation},
    Security::{
        Authorization::{
            ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW, GetNamedSecurityInfoW,
            SDDL_REVISION_1, SE_FILE_OBJECT, SetNamedSecurityInfoW,
        },
        DACL_SECURITY_INFORMATION, GetSecurityDescriptorDacl, OWNER_SECURITY_INFORMATION,
        PROTECTED_DACL_SECURITY_INFORMATION,
    },
};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const DETACHED_PROCESS: u32 = 0x8;
const CREATE_NEW_PROCESS_GROUP: u32 = 0x200;
const CREATE_BREAKAWAY_FROM_JOB: u32 = 0x0100_0000;

const SYSTEM: &str = "S-1-5-18";
const ADMINS: &str = "S-1-5-32-544";

/// A system tool by its full path, so that nothing of the same name elsewhere can take its place.
fn tool(name: &str) -> Result<Command> {
    let root = std::env::var_os("SystemRoot").context("SystemRoot is not set")?;
    let mut c = Command::new(Path::new(&root).join("System32").join(name));
    c.creation_flags(CREATE_NO_WINDOW).stdin(Stdio::null());
    Ok(c)
}

fn works(mut c: Command) -> Result<bool> {
    Ok(c.stdout(Stdio::null()).stderr(Stdio::null()).status()?.success())
}

fn wide(s: &std::ffi::OsStr) -> Vec<u16> {
    s.encode_wide().chain([0]).collect()
}

fn owner(path: &Path) -> Result<String> {
    let (name, mut sid, mut sd, mut text) = (wide(path.as_os_str()), null_mut(), null_mut(), null_mut());
    // SAFETY: `name` ends with a zero, `sid` points into `sd`, and both results are freed once, after their last use.
    unsafe {
        let (none, what) = (null_mut(), OWNER_SECURITY_INFORMATION);
        let e = GetNamedSecurityInfoW(name.as_ptr(), SE_FILE_OBJECT, what, &mut sid, none, null_mut(), null_mut(), &mut sd);
        ensure!(e == 0, "cannot read the owner of {}: {}", path.display(), Error::from_raw_os_error(e as i32));
        let ok = ConvertSidToStringSidW(sid, &mut text);
        LocalFree(sd);
        ensure!(ok != 0, "cannot read the owner of {}", path.display());
        let len = (0..).take_while(|i| *text.add(*i) != 0).count();
        let owner = String::from_utf16_lossy(std::slice::from_raw_parts(text, len));
        LocalFree(text.cast());
        Ok(owner)
    }
}

/// Like mode 0700: only this user, administrators and the system. Files inside inherit it.
pub fn private_dir(dir: &Path) -> Result<()> {
    let out = tool("whoami.exe")?.args(["/user", "/fo", "csv", "/nh"]).output()?;
    let out = String::from_utf8_lossy(&out.stdout);
    let sid = out.trim().rsplit(',').next().unwrap_or("").trim_matches('"');
    ensure!(sid.starts_with("S-1-"), "cannot find out who the current user is");
    // Whoever made it before us could have left a key in it that they know.
    let content = fs::read_dir(dir)?.map(|e| Ok(e?.path())).collect::<Result<Vec<_>>>()?;
    for p in std::iter::once(dir.to_path_buf()).chain(content) {
        ensure!(!fs::symlink_metadata(&p)?.is_symlink(), "{} is a link, use the real folder", p.display());
        let owner = owner(&p)?;
        ensure!([sid, SYSTEM, ADMINS].contains(&&*owner), "{} belongs to somebody else ({owner})", p.display());
    }
    // P: nothing from the parent folder. This replaces the whole list, entries of others do not survive.
    let list = [sid, SYSTEM, ADMINS].map(|s| format!("(A;OICI;FA;;;{s})")).concat();
    let (list, name) = (wide(format!("D:P{list}").as_ref()), wide(dir.as_os_str()));
    let (mut sd, mut dacl, mut present, mut default) = (null_mut(), null_mut(), 0, 0);
    // SAFETY: both strings end with a zero, `dacl` points into `sd`, which is freed once, after its last use.
    let e = unsafe {
        ensure!(
            ConvertStringSecurityDescriptorToSecurityDescriptorW(list.as_ptr(), SDDL_REVISION_1, &mut sd, null_mut()) != 0,
            "cannot describe the permissions"
        );
        let what = DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION;
        let ok = GetSecurityDescriptorDacl(sd, &mut present, &mut dacl, &mut default) != 0 && present != 0;
        // Without a list everybody would get in, so never pass on a missing one.
        let e = if ok && !dacl.is_null() {
            SetNamedSecurityInfoW(name.as_ptr(), SE_FILE_OBJECT, what, null_mut(), null_mut(), dacl, null_mut())
        } else {
            1
        };
        LocalFree(sd);
        e
    };
    ensure!(e == 0, "cannot make {} private, is it on an NTFS disk? {}", dir.display(), Error::from_raw_os_error(e as i32));
    Ok(())
}

/// Programs started from here on get none of the handles this one was given. Otherwise whoever reads our output,
/// or that of the shell above us, would wait for the background node to end.
// ponytail: std cannot start a process without passing handles on. Theirs are small multiples of four, so it is
// enough to go through them; use `CommandExt::inherit_handles` once it is stable.
pub fn keep_handles_from_children() {
    for h in (4..1usize << 20).step_by(4) {
        // SAFETY: only changes a flag; a handle that does not exist makes the call fail, which is fine.
        unsafe { SetHandleInformation(h as *mut _, HANDLE_FLAG_INHERIT, 0) };
    }
}

/// Starts this same command again without `--detach`, in the background and without a window.
// ponytail: after a crash it starts at the next login; a real Windows service needs an administrator.
pub fn detach(home: &Path) -> Result<()> {
    fs::create_dir_all(home)?;
    private_dir(home)?;
    keep_handles_from_children();
    let start = |flags: u32| -> Result<std::process::Child> {
        let log = fs::OpenOptions::new().create(true).append(true).open(home.join("node.log"))?;
        let mut c = Command::new(std::env::current_exe()?);
        c.args(std::env::args_os().skip(1).filter(|a| a != "--detach"));
        c.stdin(Stdio::null()).stdout(Stdio::null()).stderr(log);
        Ok(c.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP | flags).spawn()?)
    };
    // An ssh session or an agent may end everything it started. Not every one lets us leave.
    start(CREATE_BREAKAWAY_FROM_JOB).or_else(|_| start(0))?;
    Ok(())
}

/// Lets other machines in through Windows Firewall. Returns what an administrator has to run if we may not.
pub fn open_firewall() -> Result<Option<String>> {
    let exe = std::env::current_exe()?;
    let run = |args: &[&str]| {
        let mut c = tool("netsh.exe")?;
        c.args(["advfirewall", "firewall"]).args(args);
        works(c)
    };
    let program = format!("program={}", exe.display());
    let add = ["add", "rule", "name=roj", "dir=in", "action=allow", "profile=any", &program];
    if run(&["show", "rule", "name=roj"])? || run(&add)? {
        return Ok(None);
    }
    Ok(Some(format!("netsh {}\"{}\"", "advfirewall firewall add rule name=roj dir=in action=allow profile=any program=", exe.display())))
}

/// Returns what an administrator has to run if we may not.
pub fn close_firewall() -> Result<Option<&'static str>> {
    let run = |what: &str| {
        let mut c = tool("netsh.exe")?;
        c.args(["advfirewall", "firewall", what, "rule", "name=roj"]);
        works(c)
    };
    let left = !run("delete")? && run("show")?;
    Ok(left.then_some("netsh advfirewall firewall delete rule name=roj"))
}
