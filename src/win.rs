//! What Windows does differently: private folders, background processes and the firewall.
use anyhow::{Context, Result, ensure};
use std::{
    fs,
    os::windows::process::CommandExt,
    path::Path,
    process::{Command, Stdio},
};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const DETACHED_PROCESS: u32 = 0x8;
const CREATE_NEW_PROCESS_GROUP: u32 = 0x200;
const CREATE_BREAKAWAY_FROM_JOB: u32 = 0x0100_0000;
const HANDLE_FLAG_INHERIT: u32 = 1;

#[link(name = "kernel32")]
unsafe extern "system" {
    fn SetHandleInformation(handle: *mut std::ffi::c_void, mask: u32, flags: u32) -> i32;
}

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

/// Like mode 0700: only this user, administrators and the system. Files inside inherit it.
pub fn private_dir(dir: &Path) -> Result<()> {
    let out = tool("whoami.exe")?.args(["/user", "/fo", "csv", "/nh"]).output()?;
    let out = String::from_utf8_lossy(&out.stdout);
    let sid = out.trim().rsplit(',').next().unwrap_or("").trim_matches('"');
    ensure!(sid.starts_with("S-1-"), "cannot find out who the current user is");
    let mut c = tool("icacls.exe")?;
    c.arg(dir).args(["/inheritance:r", "/grant:r"]);
    c.args([sid, "S-1-5-18", "S-1-5-32-544"].map(|s| format!("*{s}:(OI)(CI)F")));
    ensure!(works(c)?, "cannot make {} private, it has to be on an NTFS disk and belong to you", dir.display());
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

pub fn close_firewall() -> Result<()> {
    let mut c = tool("netsh.exe")?;
    c.args(["advfirewall", "firewall", "delete", "rule", "name=roj"]);
    works(c).map(|_| ())
}
