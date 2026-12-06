use std::env;
use std::fs;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Command, ExitCode, Stdio};

fn run() -> Result<(), Box<dyn std::error::Error>> {
    let home = env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| "/data".into());
    let data = env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".local/share"));
    let config = env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".config"));
    let runtime = env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| "/tmp/agyproxy-runtime".into());
    for directory in [
        data.join("keyrings"),
        config.clone(),
        home.join(".gemini"),
        runtime.clone(),
    ] {
        fs::create_dir_all(&directory)?;
        fs::set_permissions(&directory, fs::Permissions::from_mode(0o700))?;
    }
    // This launcher is single-threaded and replaces itself with the requested command.
    unsafe {
        env::set_var("HOME", home);
        env::set_var("XDG_DATA_HOME", data);
        env::set_var("XDG_CONFIG_HOME", config);
        env::set_var("XDG_RUNTIME_DIR", &runtime);
    }
    if env::var_os("DBUS_SESSION_BUS_ADDRESS").is_none() {
        let socket = runtime.join("bus");
        if UnixStream::connect(&socket).is_err() {
            if socket.exists() {
                fs::remove_file(&socket)?;
            }
            let status = Command::new("dbus-daemon")
                .args(["--session", "--fork"])
                .arg(format!("--address=unix:path={}", socket.display()))
                .status()?;
            if !status.success() {
                return Err("D-Bus session failed to start".into());
            }
        }
        unsafe {
            env::set_var(
                "DBUS_SESSION_BUS_ADDRESS",
                format!("unix:path={}", socket.display()),
            );
        }
    }
    let mut keyring = Command::new("gnome-keyring-daemon")
        .args(["--unlock", "--components=secrets"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()?;
    keyring.stdin.take().unwrap().write_all(b"\n")?;
    if !keyring.wait()?.success() {
        return Err("Could not unlock the credential keyring".into());
    }
    let mut args = env::args_os().skip(1);
    let program = args.next().ok_or("No container command provided")?;
    Err(Command::new(program).args(args).exec().into())
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("Container startup failed: {error}");
            ExitCode::FAILURE
        }
    }
}
