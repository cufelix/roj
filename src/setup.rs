//! `roj setup`: one command from a fresh binary to a node that starts by itself.
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::Duration,
};

use crate::ask;

const SKILL: &str = include_str!("../skill/roj/SKILL.md");
pub const INSTALL: &str = "curl -fsSL https://raw.githubusercontent.com/cufelix/roj/main/install.sh | sh";

/// How the node keeps running after this command ends.
enum Runs {
    /// Started by the system, also after a reboot.
    Service,
    /// Just a process, gone after a reboot.
    Process,
}

pub async fn setup(home: &Path, args: Vec<String>, ticket: Option<String>) -> Result<()> {
    ensure!(cfg!(unix), "setup supports Linux and macOS, start the node yourself with: roj up");
    fs::create_dir_all(home)?;
    let home = &home.canonicalize()?;
    for dir in install_skill()? {
        eprintln!("✓ skill for your agent: {}", dir.display());
    }
    let before = first(home, json!({"cmd": "peers"})).await.is_ok();
    let runs = start(home, args)?;
    let me = wait_up(home).await?;
    let name = me["name"].as_str().unwrap_or("roj");
    match runs {
        Runs::Service => eprintln!("✓ {name} is running and starts with the system"),
        Runs::Process if before => {
            eprintln!("! {name} was already running: stop that `roj up` and run this again to use a new version or options")
        }
        Runs::Process => {
            eprintln!("✓ {name} is running, but without a service manager: start `roj up` yourself after a reboot")
        }
    }
    let Some(ticket) = ticket else {
        let t = first(home, json!({"cmd": "invite", "ttl": 3600})).await?;
        let t = t["ticket"].as_str().context("no ticket")?;
        eprintln!("\nNow run this on the other machine (works once, for one hour):\n");
        println!("{INSTALL} -s -- {t}");
        eprintln!("\nAnother machine later: roj invite");
        return Ok(());
    };
    let joined = first(home, json!({"cmd": "join", "ticket": ticket.trim()})).await.with_context(|| {
        format!(
            "this machine is set up, but it could not join. Either:\n  \
             - allow the other machine's roj port (UDP and TCP, `roj peers` shows it there) in its firewall, or\n  \
             - turn it around: run `roj invite` here (port {}) and `roj join TICKET` there, or\n  \
             - without a shared network, run `roj setup --relay n0` on both machines and invite again\nReason",
            me["port"]
        )
    })?;
    let other = joined["joined"].as_str().unwrap_or("NODE");
    eprintln!("✓ joined {other}\n\nTry: roj send {other} \"hello\"");
    Ok(())
}

/// Stops the service and takes back what setup wrote. The identity in `home` stays.
pub fn remove(home: &Path) -> Result<()> {
    let home = &home.canonicalize().context("nothing is set up here")?;
    let s = service(home)?;
    if cfg!(target_os = "macos") {
        for domain in domains()? {
            quiet("launchctl", &["bootout", &format!("{domain}/{}", s.name)]);
        }
    } else {
        quiet("systemctl", &["--user", "disable", "--now", &s.name]);
    }
    if s.file.exists() {
        fs::remove_file(&s.file)?;
        eprintln!("✓ service removed");
    }
    for dir in skill_dirs()? {
        if dir.join("SKILL.md").exists() {
            fs::remove_file(dir.join("SKILL.md"))?;
            // Stays when somebody put more files there.
            let _ = fs::remove_dir(&dir);
        }
    }
    eprintln!("✓ skill removed\nLeft in place: {} (this machine's key and messages) and the binary", home.display());
    Ok(())
}

fn user_home() -> Result<PathBuf> {
    std::env::home_dir().context("no home directory")
}

fn skill_dirs() -> Result<Vec<PathBuf>> {
    let h = user_home()?;
    let agents = [".claude", ".codex"].iter().map(|d| h.join(d));
    Ok(agents.filter(|d| d.is_dir()).map(|d| d.join("skills/roj")).collect())
}

fn install_skill() -> Result<Vec<PathBuf>> {
    let dirs = skill_dirs()?;
    for d in &dirs {
        fs::create_dir_all(d)?;
        fs::write(d.join("SKILL.md"), SKILL)?;
    }
    Ok(dirs)
}

struct Service {
    name: String,
    file: PathBuf,
}

fn service(home: &Path) -> Result<Service> {
    let user = user_home()?;
    // A second node with its own home gets its own service.
    let own = user.canonicalize().is_ok_and(|u| home == u.join(".roj"));
    let tail = match own {
        true => String::new(),
        false => format!("-{}", &blake3::hash(home.as_os_str().as_encoded_bytes()).to_hex()[..8]),
    };
    Ok(if cfg!(target_os = "macos") {
        let name = format!("io.github.cufelix.roj{tail}");
        Service { file: user.join(format!("Library/LaunchAgents/{name}.plist")), name }
    } else {
        let name = format!("roj{tail}.service");
        Service { file: user.join(".config/systemd/user").join(&name), name }
    })
}

/// These go into a unit file and a plist. Refusing odd characters is simpler than two kinds of escaping.
fn plain(s: &str) -> Result<&str> {
    let ok = !s.is_empty() && s.chars().all(|c| c.is_alphanumeric() || " /._-:@+,[]~".contains(c));
    ensure!(ok, "{s:?} contains characters a service file cannot hold safely");
    Ok(s)
}

fn unit(cmd: &[String]) -> Result<String> {
    let cmd = cmd.iter().map(|a| Ok(format!("\"{}\"", plain(a)?))).collect::<Result<Vec<_>>>()?.join(" ");
    Ok(format!(
        "[Unit]\nDescription=roj, mesh for agents\n\n[Service]\nExecStart={cmd}\nRestart=always\nRestartSec=2\n\n\
         [Install]\nWantedBy=default.target\n"
    ))
}

fn plist(name: &str, cmd: &[String], log: &str) -> Result<String> {
    let args = cmd.iter().map(|a| Ok(format!("<string>{}</string>", plain(a)?))).collect::<Result<Vec<_>>>()?.concat();
    let log = plain(log)?;
    Ok(format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<plist version=\"1.0\"><dict>\
         <key>Label</key><string>{name}</string><key>ProgramArguments</key><array>{args}</array>\
         <key>RunAtLoad</key><true/><key>KeepAlive</key><true/>\
         <key>StandardErrorPath</key><string>{log}</string></dict></plist>\n"
    ))
}

fn start(home: &Path, args: Vec<String>) -> Result<Runs> {
    let s = service(home)?;
    let text = |p: &Path| p.to_str().map(String::from).context("path is not UTF-8");
    let mut cmd = vec![text(&std::env::current_exe()?)?, "--home".into(), text(home)?, "up".into()];
    let given = !args.is_empty();
    cmd.extend(args);
    let log = text(&home.join("node.log"))?;
    // Running setup again, for example to update or to join, keeps the options given the first time.
    if given || !s.file.exists() {
        let body = if cfg!(target_os = "macos") { plist(&s.name, &cmd, &log)? } else { unit(&cmd)? };
        fs::create_dir_all(s.file.parent().context("no parent")?)?;
        fs::write(&s.file, body)?;
    }
    let started = if cfg!(target_os = "macos") { launchd(&s)? } else { systemd(&s) };
    if started {
        return Ok(Runs::Service);
    }
    fs::remove_file(&s.file)?;
    let log = fs::OpenOptions::new().create(true).append(true).open(log)?;
    let mut c = Command::new(&cmd[0]);
    c.args(&cmd[1..]).stdin(Stdio::null()).stdout(Stdio::null()).stderr(log);
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(&mut c, 0);
    // If a node already holds this home, the new one ends at once and the old one answers.
    c.spawn()?;
    Ok(Runs::Process)
}

fn quiet(cmd: &str, args: &[&str]) -> bool {
    let mut c = Command::new(cmd);
    c.args(args).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    c.status().is_ok_and(|s| s.success())
}

fn systemd(s: &Service) -> bool {
    let ok = quiet("systemctl", &["--user", "daemon-reload"])
        && quiet("systemctl", &["--user", "enable", &s.name])
        && quiet("systemctl", &["--user", "restart", &s.name]);
    if ok && !quiet("loginctl", &["enable-linger"]) {
        eprintln!("! it will stop when you log out; to prevent that: sudo loginctl enable-linger $USER");
    }
    ok
}

/// The desktop session first. Over ssh without one only the user domain exists.
fn domains() -> Result<[String; 2]> {
    let uid = String::from_utf8(Command::new("id").arg("-u").output()?.stdout)?;
    let uid = uid.trim();
    Ok([format!("gui/{uid}"), format!("user/{uid}")])
}

fn launchd(s: &Service) -> Result<bool> {
    let file = s.file.to_str().context("path is not UTF-8")?;
    let domains = domains()?;
    for d in &domains {
        quiet("launchctl", &["bootout", &format!("{d}/{}", s.name)]);
    }
    // bootout returns before the old one is gone and bootstrap fails until then.
    for _ in 0..10 {
        if domains.iter().any(|d| quiet("launchctl", &["bootstrap", d, file])) {
            return Ok(true);
        }
        std::thread::sleep(Duration::from_millis(500));
    }
    Ok(false)
}

async fn first(home: &Path, req: Value) -> Result<Value> {
    let mut got = None;
    ask(home, req, |v| {
        got.get_or_insert(v);
    })
    .await?;
    got.context("no answer")
}

async fn wait_up(home: &Path) -> Result<Value> {
    let mut last = None;
    for _ in 0..50 {
        match first(home, json!({"cmd": "peers"})).await {
            Ok(v) => return Ok(v),
            Err(e) => last = Some(e),
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    bail!("the node did not start: {:#}\nrun `roj up` to see why", last.context("no try")?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn service_files_cannot_be_injected() {
        let cmd = |a: &str| vec!["/home/me/my bin/roj".to_string(), "up".into(), a.into()];
        assert!(unit(&cmd("mac")).unwrap().contains("ExecStart=\"/home/me/my bin/roj\" \"up\" \"mac\"\n"));
        assert!(plist("x", &cmd("https://relay.example:443/"), "/l").is_ok());
        for bad in ["a\"b", "a\nExecStart=/bin/sh", "%h", "$HOME", "a</string>", "a\\", "&", ""] {
            assert!(unit(&cmd(bad)).is_err() && plist("x", &cmd(bad), "/l").is_err(), "{bad:?}");
        }
    }
}
