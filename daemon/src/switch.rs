// Copyright 2026 COSMIC Greeter contributors
// SPDX-License-Identifier: GPL-3.0-only

//! Privileged account switching support.
//!
//! The lock screen runs as the user whose session is locked. It cannot
//! authenticate another account (PAM only allows a user to verify their own
//! password through `unix_chkpwd`), and it cannot allocate a VT or register a
//! display-manager session. This module runs inside the root
//! `cosmic-greeter-daemon` and provides those privileges:
//!
//! * if the requested user already has a session on the seat, activate it;
//! * otherwise start an additional `greetd` instance on a free VT. `greetd`
//!   displays the normal COSMIC login screen, authenticates the requested user
//!   through PAM, and starts their session. The original session is left
//!   untouched and keeps running on its own VT.

use color_eyre::eyre::{Result, WrapErr, bail, eyre};
use std::collections::BTreeSet;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use tracing::{error, info, warn};
use zbus::Connection;
use zbus::zvariant::OwnedObjectPath;

const DEFAULT_SEAT: &str = "seat0";
// This must be a root-owned top-level directory under /run. Do not put it
// below /run/cosmic-greeter: that directory is owned by the cosmic-greeter
// user, who could rename the child and replace it with a symlink, redirecting
// generated configs/runfiles to an attacker-controlled directory.
const DEFAULT_RUN_DIR: &str = "/run/cosmic-greeter-switch";
const DEFAULT_TEMPLATE: &str = "/etc/cosmic-greeter/switch-greetd.toml";

/// Serialize VT allocation and greeter startup. Concurrent requests for two
/// different users must not race for the same free VT.
static SWITCH_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// The built-in template is used if the distribution did not install one. The
/// NixOS module (and packaging examples in this repository) install a template
/// containing absolute paths, which is required on systems without `/usr/bin`.
const BUILTIN_TEMPLATE: &str = r#"[terminal]
vt = @VT@
# The daemon performs the switch itself after the unit is started so the new
# session is created on an already-active VT.
switch = false

[general]
runfile = "/run/cosmic-greeter-switch/switch-greetd.run"
source_profile = true
# Matches the PAM service shipped by the Debian/Fedora packaging. The NixOS
# module installs a template that leaves this at greetd's default instead.
service = "cosmic-greeter"

[default_session]
user = "cosmic-greeter"
command = "env COSMIC_GREETER_PRESELECT_USER=@USERNAME@ cosmic-greeter-start"
"#;

#[zbus::proxy(
    interface = "org.freedesktop.login1.Manager",
    default_service = "org.freedesktop.login1",
    default_path = "/org/freedesktop/login1"
)]
trait LogindManager {
    #[allow(clippy::type_complexity)]
    async fn list_sessions(
        &self,
    ) -> zbus::Result<Vec<(String, u32, String, String, OwnedObjectPath)>>;
}

#[zbus::proxy(
    interface = "org.freedesktop.login1.Session",
    default_service = "org.freedesktop.login1"
)]
trait LogindSession {
    #[zbus(property)]
    fn class(&self) -> zbus::Result<String>;

    #[zbus(property)]
    fn active(&self) -> zbus::Result<bool>;

    #[zbus(property)]
    fn tty(&self) -> zbus::Result<String>;

    #[zbus(property)]
    fn state(&self) -> zbus::Result<String>;
}

#[zbus::proxy(
    interface = "org.freedesktop.login1.Seat",
    default_service = "org.freedesktop.login1"
)]
trait LogindSeat {
    async fn activate_session(&self, session_id: &str) -> zbus::Result<()>;

    async fn switch_to(&self, vtnr: u32) -> zbus::Result<()>;

    #[zbus(property)]
    fn active_session(&self) -> zbus::Result<(String, OwnedObjectPath)>;
}

#[zbus::proxy(
    interface = "org.freedesktop.systemd1.Manager",
    default_service = "org.freedesktop.systemd1",
    default_path = "/org/freedesktop/systemd1"
)]
trait SystemdManager {
    async fn get_unit(&self, name: &str) -> zbus::Result<OwnedObjectPath>;

    // systemd 262 declares this as `asbb -> a(sss)` (the boolean
    // `carries_install_info` output was removed from the introspection).
    async fn mask_unit_files(
        &self,
        files: &[&str],
        runtime: bool,
        force: bool,
    ) -> zbus::Result<Vec<(String, String, String)>>;

    async fn stop_unit(&self, name: &str, mode: &str) -> zbus::Result<OwnedObjectPath>;
}

#[zbus::proxy(
    interface = "org.freedesktop.systemd1.Unit",
    default_service = "org.freedesktop.systemd1"
)]
trait SystemdUnit {
    #[zbus(property)]
    fn active_state(&self) -> zbus::Result<String>;
}

struct SwitchConfig {
    seat: String,
    run_dir: PathBuf,
    template: PathBuf,
    greetd: String,
    systemd_run: String,
}

impl SwitchConfig {
    fn from_env() -> Self {
        Self {
            seat: std::env::var("COSMIC_GREETER_SEAT").unwrap_or_else(|_| DEFAULT_SEAT.to_string()),
            run_dir: std::env::var_os("COSMIC_GREETER_RUN_DIR")
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from(DEFAULT_RUN_DIR)),
            template: std::env::var_os("COSMIC_GREETER_GREETD_TEMPLATE")
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from(DEFAULT_TEMPLATE)),
            greetd: resolve_program(
                "COSMIC_GREETER_GREETD",
                &[
                    "/run/current-system/sw/bin/greetd",
                    "/usr/bin/greetd",
                    "/usr/sbin/greetd",
                    "greetd",
                ],
            ),
            systemd_run: resolve_program(
                "COSMIC_GREETER_SYSTEMD_RUN",
                &[
                    "/run/current-system/sw/bin/systemd-run",
                    "/usr/bin/systemd-run",
                    "/bin/systemd-run",
                    "systemd-run",
                ],
            ),
        }
    }
}

fn resolve_program(env_key: &str, candidates: &[&str]) -> String {
    if let Some(value) = std::env::var_os(env_key) {
        return value.to_string_lossy().into_owned();
    }
    for candidate in candidates {
        if candidate.contains('/') && Path::new(candidate).exists() {
            return (*candidate).to_string();
        }
    }
    candidates.last().copied().unwrap_or_default().to_string()
}

/// Usernames are passed to `greetd`'s TOML configuration, which is in turn
/// evaluated by a shell. Keep this strictly to the portable username charset so
/// no quoting can escape into the generated configuration.
fn validate_username(username: &str) -> Result<()> {
    if username.is_empty()
        || username.starts_with('-')
        || !username
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
    {
        bail!("invalid username {username:?}");
    }
    Ok(())
}

async fn session_proxy<'a>(
    connection: &'a Connection,
    path: OwnedObjectPath,
) -> Result<LogindSessionProxy<'a>> {
    Ok(LogindSessionProxy::builder(connection)
        .path(path)?
        .build()
        .await?)
}

async fn seat_proxy<'a>(connection: &'a Connection, seat: &str) -> Result<LogindSeatProxy<'a>> {
    let path = format!("/org/freedesktop/login1/seat/{seat}");
    Ok(LogindSeatProxy::builder(connection)
        .path(path)?
        .build()
        .await?)
}

/// Return the users that have a real (non-greeter) session on the seat.
pub async fn logged_in_uids(seat: &str) -> Result<BTreeSet<u32>> {
    let connection = Connection::system().await?;
    let manager = LogindManagerProxy::new(&connection).await?;
    let mut uids = BTreeSet::new();

    for (_id, uid, _user, session_seat, path) in manager.list_sessions().await? {
        if session_seat != seat {
            continue;
        }
        let Ok(session) = session_proxy(&connection, path).await else {
            continue;
        };
        if matches!(session.class().await.as_deref(), Ok("user"))
            && session.state().await.unwrap_or_default() != "closing"
        {
            uids.insert(uid);
        }
    }

    Ok(uids)
}

async fn find_user_session(
    connection: &Connection,
    seat: &str,
    username: &str,
) -> Result<Option<String>> {
    let manager = LogindManagerProxy::new(connection).await?;
    let mut fallback = None;

    for (id, _uid, user, session_seat, path) in manager.list_sessions().await? {
        if user != username || session_seat != seat {
            continue;
        }

        let Ok(session) = session_proxy(connection, path).await else {
            continue;
        };
        if !matches!(session.class().await.as_deref(), Ok("user")) {
            continue;
        }
        if session.state().await.unwrap_or_default() == "closing" {
            continue;
        }
        if session.active().await.unwrap_or(false) {
            return Ok(Some(id));
        }
        fallback.get_or_insert(id);
    }

    Ok(fallback)
}

async fn activate_session(connection: &Connection, seat: &str, session_id: &str) -> Result<()> {
    let seat = seat_proxy(connection, seat).await?;
    seat.activate_session(session_id).await?;
    Ok(())
}

async fn active_session_id(connection: &Connection, seat: &str) -> Option<String> {
    let seat = seat_proxy(connection, seat).await.ok()?;
    let (id, _path) = seat.active_session().await.ok()?;
    if id.is_empty() { None } else { Some(id) }
}

fn spawn_switch_watchdog(
    connection: &Connection,
    seat: &str,
    unit: &str,
    vt: u32,
    username: &str,
    previous_session: Option<String>,
) {
    let Some(previous_session) = previous_session else {
        return;
    };

    let connection = connection.clone();
    let seat = seat.to_string();
    let unit = unit.to_string();
    let username = username.to_string();

    tokio::spawn(async move {
        // If greetd could not start the greeter, do not leave the user on a
        // dead VT; put the previous session back. A greetd unit can be
        // "active" while its greeter session is already gone, so check the
        // session rather than just the unit.
        tokio::time::sleep(std::time::Duration::from_secs(15)).await;

        // The target user's session is authoritative. A transient logind/TTY
        // query failure must never make us switch away from a live session.
        match find_user_session(&connection, &seat, &username).await {
            Ok(Some(session_id)) => {
                info!("target session {session_id} is live; leaving VT {vt} alone");
                return;
            }
            Ok(None) => {}
            Err(err) => {
                warn!("could not check target session for {username}: {err}; not switching");
                return;
            }
        }

        match switch_session_healthy(&connection, &seat, vt, &username).await {
            Some(true) => return,
            Some(false) => {}
            None => {
                warn!("could not verify VT {vt} health; not switching");
                return;
            }
        }

        // If greetd is still running, leave it alone. It may still be starting
        // the greeter or retrying; the next switch request will health-check it.
        match unit_is_active(&connection, &unit).await {
            Ok(true) => {
                info!("switch greeter {unit} is still active on VT {vt}; not switching");
                return;
            }
            Ok(false) => {}
            Err(err) => {
                warn!("could not query unit {unit}: {err}; not switching");
                return;
            }
        }

        warn!("switch greeter {unit} has no healthy session; returning to {previous_session}");
        if let Err(err) = activate_session(&connection, &seat, &previous_session).await {
            error!("failed to return to previous session {previous_session}: {err}");
        }
    });
}

async fn switch_vt(connection: &Connection, seat: &str, vt: u32) -> Result<()> {
    let seat = seat_proxy(connection, seat).await?;
    seat.switch_to(vt).await?;
    Ok(())
}

/// Stop and runtime-mask the text getty on a VT we are about to use for a
/// graphical greeter. Without this, logind's `autovt@ttyN` starts a login
/// prompt as soon as the VT becomes active, and the user lands on a tty
/// instead of the COSMIC greeter.
fn getty_units(vt: u32) -> [String; 2] {
    [
        format!("getty@tty{vt}.service"),
        format!("autovt@tty{vt}.service"),
    ]
}

async fn mask_getty_for_vt(connection: &Connection, vt: u32) -> Result<()> {
    let manager = SystemdManagerProxy::new(connection).await?;
    let units = getty_units(vt);
    let refs: Vec<&str> = units.iter().map(String::as_str).collect();

    manager.mask_unit_files(&refs, true, true).await?;
    for unit in &units {
        // Ignore "not loaded" and similar errors: masking is the important part.
        let _ = manager.stop_unit(unit, "replace").await;
    }

    Ok(())
}

/// A switch greeter is only reusable if it actually has a live greeter session
/// on its VT, or if the requested user has already logged in there. A greetd
/// unit can remain "active" after its greeter session has closed (for example
/// if cosmic-comp failed); switching to such a unit leaves the user on a
/// dead/tty VT.
async fn switch_session_healthy(
    connection: &Connection,
    seat: &str,
    vt: u32,
    target_user: &str,
) -> Option<bool> {
    let manager = match LogindManagerProxy::new(connection).await {
        Ok(manager) => manager,
        Err(err) => {
            warn!("could not query logind sessions: {err}");
            return None;
        }
    };
    let sessions = match manager.list_sessions().await {
        Ok(sessions) => sessions,
        Err(err) => {
            warn!("could not list logind sessions: {err}");
            return None;
        }
    };
    let expected_tty = format!("tty{vt}");

    for (_id, _uid, user, session_seat, path) in sessions {
        if session_seat != seat {
            continue;
        }
        let Ok(session) = session_proxy(connection, path).await else {
            continue;
        };
        let Ok(tty) = session.tty().await else {
            continue;
        };
        if tty != expected_tty {
            continue;
        }
        let class = session.class().await.unwrap_or_default();
        let is_target = (class == "greeter") || (class == "user" && user == target_user);
        if !is_target {
            continue;
        }
        let state = session.state().await.unwrap_or_default();
        if state != "closing" {
            return Some(true);
        }
    }

    Some(false)
}

async fn stop_unit_and_wait(connection: &Connection, unit: &str) -> Result<()> {
    let manager = SystemdManagerProxy::new(connection).await?;
    let _ = manager.stop_unit(unit, "replace").await;

    for _ in 0..50 {
        if !unit_is_active(connection, unit).await.unwrap_or(false) {
            return Ok(());
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }

    bail!("timed out stopping stale switch greeter {unit}")
}

async fn unit_is_active(connection: &Connection, unit: &str) -> Result<bool> {
    let manager = SystemdManagerProxy::new(connection).await?;
    let path = match manager.get_unit(unit).await {
        Ok(path) => path,
        // Unit not loaded at all.
        Err(zbus::Error::MethodError(_, _, _)) => return Ok(false),
        Err(err) => return Err(err.into()),
    };
    let unit_proxy = SystemdUnitProxy::builder(connection)
        .path(path)?
        .build()
        .await?;
    let state = unit_proxy.active_state().await?;
    Ok(matches!(
        state.as_str(),
        "active" | "activating" | "reloading"
    ))
}

fn unit_name(uid: u32) -> String {
    format!("cosmic-greeter-switch-{uid}.service")
}

fn vt_file(config: &SwitchConfig, uid: u32) -> PathBuf {
    config.run_dir.join(format!("switch-{uid}.vt"))
}

fn config_file(config: &SwitchConfig, uid: u32) -> PathBuf {
    config.run_dir.join(format!("switch-{uid}.toml"))
}

fn read_vt(config: &SwitchConfig, uid: u32) -> Option<u32> {
    fs::read_to_string(vt_file(config, uid))
        .ok()
        .and_then(|s| s.trim().parse().ok())
}

fn prepare_run_dir(path: &Path) -> Result<()> {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if !meta.is_dir() {
                bail!("{} exists but is not a directory", path.display());
            }
            if meta.uid() != 0 {
                bail!("{} is not owned by root", path.display());
            }
            fs::set_permissions(path, fs::Permissions::from_mode(0o700))
                .wrap_err_with(|| format!("failed to set permissions on {}", path.display()))?;
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            fs::create_dir_all(path)
                .wrap_err_with(|| format!("failed to create {}", path.display()))?;
            let meta = fs::symlink_metadata(path)
                .wrap_err_with(|| format!("failed to inspect {}", path.display()))?;
            if !meta.is_dir() || meta.uid() != 0 {
                bail!(
                    "{} was not created as a root-owned directory",
                    path.display()
                );
            }
            fs::set_permissions(path, fs::Permissions::from_mode(0o700))
                .wrap_err_with(|| format!("failed to set permissions on {}", path.display()))?;
        }
        Err(err) => {
            return Err(err).wrap_err_with(|| format!("failed to inspect {}", path.display()));
        }
    }
    Ok(())
}

fn write_file(path: &Path, contents: &str, mode: u32) -> Result<()> {
    let mut file = OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .mode(mode)
        // The parent directory is root-owned, but do not follow links even if
        // that invariant is ever broken.
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
        .wrap_err_with(|| format!("failed to open {}", path.display()))?;
    file.write_all(contents.as_bytes())
        .wrap_err_with(|| format!("failed to write {}", path.display()))?;
    Ok(())
}

fn render_template(template: &str, username: &str, vt: u32) -> Result<String> {
    validate_username(username)?;
    if !template.contains("@USERNAME@") {
        bail!("greetd template is missing the @USERNAME@ placeholder");
    }
    if !template.contains("@VT@") {
        bail!("greetd template is missing the @VT@ placeholder");
    }
    Ok(template
        .replace("@USERNAME@", username)
        .replace("@VT@", &vt.to_string()))
}

/// Ask the kernel for an unused VT. This is the same mechanism `greetd` itself
/// uses for `vt = "next"`; doing it here lets us report and later re-activate
/// the VT.
fn next_vt() -> Option<u32> {
    let tty0 = OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/tty0")
        .ok()?;
    // VT_OPENQRY from linux/vt.h
    const VT_OPENQRY: libc::c_ulong = 0x5600;
    let mut next: libc::c_long = 0;
    let result = unsafe { libc::ioctl(tty0.as_raw_fd(), VT_OPENQRY, &mut next) };
    if result == 0 && next > 1 {
        Some(next as u32)
    } else {
        None
    }
}

async fn fallback_vt(connection: &Connection, seat: &str) -> Option<u32> {
    let mut used: BTreeSet<u32> = BTreeSet::new();

    if let Ok(active) = fs::read_to_string("/sys/class/tty/tty0/active")
        && let Some(vt) = active
            .trim()
            .strip_prefix("tty")
            .and_then(|s| s.parse().ok())
    {
        used.insert(vt);
    }

    if let Ok(manager) = LogindManagerProxy::new(connection).await
        && let Ok(sessions) = manager.list_sessions().await
    {
        for (_id, _uid, _user, session_seat, path) in sessions {
            if session_seat != seat {
                continue;
            }
            if let Ok(session) = session_proxy(connection, path).await
                && let Ok(tty) = session.tty().await
                && let Some(vt) = tty.strip_prefix("tty").and_then(|s| s.parse().ok())
            {
                used.insert(vt);
            }
        }
    }

    (2..=63).find(|vt| !used.contains(vt) && Path::new(&format!("/dev/tty{vt}")).exists())
}

fn spawn_detached(config: &SwitchConfig, config_path: &Path) -> Result<()> {
    // Fallback for systems without systemd. The process is not moved out of
    // the daemon's cgroup, so document that systemd-run is strongly preferred.
    warn!("systemd-run not available, starting greetd as a direct child");
    let mut command = Command::new(&config.greetd);
    command
        .arg("--config")
        .arg(config_path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::inherit());
    unsafe {
        command.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    let mut child = command
        .spawn()
        .wrap_err_with(|| format!("failed to start {}", config.greetd))?;
    let child_pid = child.id();
    std::thread::spawn(move || {
        let _ = child.wait();
        info!("switch greeter process {child_pid} exited");
    });
    Ok(())
}

async fn start_greeter(
    connection: &Connection,
    config: &SwitchConfig,
    uid: u32,
    username: &str,
) -> Result<()> {
    let unit = unit_name(uid);
    let previous_session = active_session_id(connection, &config.seat).await;

    // A session may have appeared between switch_user's check and this call.
    if let Some(session_id) = find_user_session(connection, &config.seat, username).await? {
        info!("activating existing session {session_id} for {username}");
        activate_session(connection, &config.seat, &session_id).await?;
        return Ok(());
    }

    if unit_is_active(connection, &unit).await.unwrap_or(false) {
        if let Some(vt) = read_vt(config, uid) {
            match switch_session_healthy(connection, &config.seat, vt, username).await {
                Some(true) => {
                    info!("switching to existing greeter on VT {vt} for {username}");
                    switch_vt(connection, &config.seat, vt).await?;
                    return Ok(());
                }
                Some(false) => {
                    warn!(
                        "switch greeter {unit} is active but has no healthy session; restarting it"
                    );
                    stop_unit_and_wait(connection, &unit).await?;
                }
                None => {
                    // Do not tear down a possibly healthy greeter because a
                    // transient logind query failed.
                    warn!("could not verify existing greeter on VT {vt}; reusing it");
                    switch_vt(connection, &config.seat, vt).await?;
                    return Ok(());
                }
            }
        } else {
            warn!("switch greeter {unit} is active without a VT map; restarting it");
            stop_unit_and_wait(connection, &unit).await?;
        }
    }

    let vt = match next_vt() {
        Some(vt) => vt,
        None => fallback_vt(connection, &config.seat)
            .await
            .ok_or_else(|| eyre!("no free virtual terminal available"))?,
    };

    // Keep logind from starting a text getty when this VT becomes active. The
    // greeter needs to own the VT; otherwise the user is left at a tty.
    if let Err(err) = mask_getty_for_vt(connection, vt).await {
        warn!("failed to mask getty on VT {vt}: {err}");
    } else {
        info!("masked text getty on VT {vt}");
    }

    prepare_run_dir(&config.run_dir)?;

    let template = fs::read_to_string(&config.template).unwrap_or_else(|err| {
        warn!(
            "failed to read greetd template {}: {err}; using built-in template",
            config.template.display()
        );
        BUILTIN_TEMPLATE.to_string()
    });
    let rendered = render_template(&template, username, vt)?;

    let config_path = config_file(config, uid);
    write_file(&config_path, &rendered, 0o600)?;
    write_file(&vt_file(config, uid), &vt.to_string(), 0o600)?;

    let unit = unit_name(uid);
    let description = format!("COSMIC switch-user greeter for {username}");
    let mut command = Command::new(&config.systemd_run);
    command
        .args(["--collect", "--unit", &unit, "--description", &description])
        .arg(format!("--property=Conflicts=getty@tty{vt}.service"))
        .arg(format!("--property=After=getty@tty{vt}.service"))
        // If greetd exits because its greeter failed to start, retry it like
        // the main greetd.service does at boot. A stale/hung unit is handled
        // by the health check above on the next switch.
        .arg("--property=Restart=always")
        .arg("--property=RestartSec=1")
        .arg("--property=StartLimitBurst=5")
        .arg("--property=StartLimitIntervalSec=30")
        .arg("--")
        .arg(&config.greetd)
        .arg("--config")
        .arg(&config_path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());

    let output = match command.output() {
        Ok(output) => output,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            spawn_detached(config, &config_path)?;
            switch_vt(connection, &config.seat, vt).await?;
            spawn_switch_watchdog(
                connection,
                &config.seat,
                &unit,
                vt,
                username,
                previous_session,
            );
            info!("started detached switch greeter for {username} on VT {vt}");
            return Ok(());
        }
        Err(err) => {
            return Err(err).wrap_err_with(|| format!("failed to run {}", config.systemd_run));
        }
    };

    if !output.status.success() {
        // A concurrent request may have won the race. If the unit is active,
        // re-use it instead of surfacing a confusing failure.
        if unit_is_active(connection, &unit).await.unwrap_or(false) {
            if let Some(existing_vt) = read_vt(config, uid) {
                switch_vt(connection, &config.seat, existing_vt).await?;
            }
            return Ok(());
        }
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!(
            "failed to start switch greeter for {username} on VT {vt}: {}",
            stderr.trim()
        );
    }

    // greetd is configured with `switch = false`; it waits for the VT to
    // become active before creating the greeter session. Switching here means
    // logind grants the new session device access on a VT that is already
    // active, avoiding a gap in which neither compositor has DRM access.
    switch_vt(connection, &config.seat, vt).await?;
    spawn_switch_watchdog(
        connection,
        &config.seat,
        &unit,
        vt,
        username,
        previous_session,
    );
    info!("started switch greeter for {username} on VT {vt} ({unit})");
    Ok(())
}

/// Activate an existing session for `username` if there is one. Returns
/// `false` when the caller should proceed with a normal login/new session.
pub async fn resume_user_session(username: &str) -> Result<bool> {
    validate_username(username)?;
    let seat = std::env::var("COSMIC_GREETER_SEAT").unwrap_or_else(|_| DEFAULT_SEAT.to_string());
    let connection = Connection::system()
        .await
        .wrap_err("logind is required for user switching")?;

    let Some(session_id) = find_user_session(&connection, &seat, username).await? else {
        return Ok(false);
    };

    info!("resuming existing session {session_id} for {username}");
    activate_session(&connection, &seat, &session_id).await?;
    Ok(true)
}

/// Switch to `username`, creating a new login session if they do not have one.
pub async fn switch_user(username: &str) -> Result<()> {
    validate_username(username)?;

    if std::env::var_os("COSMIC_GREETER_DISABLE_SWITCH").is_some() {
        bail!("user switching is disabled by configuration");
    }

    let _guard = SWITCH_LOCK.lock().await;
    let config = SwitchConfig::from_env();
    let connection = Connection::system()
        .await
        .wrap_err("logind is required for user switching")?;

    if let Some(session_id) = find_user_session(&connection, &config.seat, username).await? {
        info!("activating existing session {session_id} for {username}");
        activate_session(&connection, &config.seat, &session_id).await?;
        return Ok(());
    }

    // Verify that this is a real, display-manager-eligible account before
    // starting a privileged greetd instance for it.
    let filter = crate::UserFilter::new().await;
    let user = /* unsafe */ {
        pwd::Passwd::iter()
            .find(|user| user.name == username)
            .filter(|user| filter.filter(user))
    }
    .ok_or_else(|| eyre!("unknown or invalid user {username:?}"))?;

    start_greeter(&connection, &config, user.uid, &user.name).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn username_validation() {
        assert!(validate_username("alice").is_ok());
        assert!(validate_username("a.b-c_d").is_ok());
        assert!(validate_username("").is_err());
        assert!(validate_username("-rf").is_err());
        assert!(validate_username("a b").is_err());
        assert!(validate_username("a'b").is_err());
        assert!(validate_username("a\nb").is_err());
    }

    #[test]
    fn template_rendering() {
        let rendered = render_template(
            "[terminal]\nvt = @VT@\n[default_session]\ncommand = \"env X=@USERNAME@ foo\"\n",
            "alice",
            7,
        )
        .unwrap();
        assert!(rendered.contains("vt = 7"));
        assert!(rendered.contains("X=alice"));
        assert!(!rendered.contains("@VT@"));
        assert!(!rendered.contains("@USERNAME@"));
    }

    #[test]
    fn getty_unit_names_include_tty_prefix() {
        let units = getty_units(2);
        assert_eq!(units[0], "getty@tty2.service");
        assert_eq!(units[1], "autovt@tty2.service");
    }

    #[test]
    fn missing_placeholder_is_an_error() {
        assert!(render_template("vt = @VT@\n", "alice", 2).is_err());
        assert!(render_template("user = @USERNAME@\n", "alice", 2).is_err());
    }
}
