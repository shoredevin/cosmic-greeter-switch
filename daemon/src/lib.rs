use cosmic_comp_config::output::randr;
use cosmic_config::CosmicConfigEntry;
use kdl::KdlDocument;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Read;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use zbus::Connection;

pub mod switch;

pub use cosmic_applets_config::time::TimeAppletConfig;

/// Serializes operations that temporarily assume another user's identity in
/// this process. `run_as_user` changes the effective UID/GID for the whole
/// process, so two concurrent calls would otherwise be able to interleave.
static RUN_AS_USER_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Avatars are small. Refuse anything larger so a user-controlled/corrupt
/// avatar file cannot exhaust the root daemon's memory or the D-Bus message.
const MAX_ICON_BYTES: u64 = 4 * 1024 * 1024;

pub async fn lock_run_as_user() -> tokio::sync::MutexGuard<'static, ()> {
    RUN_AS_USER_LOCK.lock().await
}
pub use cosmic_bg_config::state::State as BgState;
pub use cosmic_bg_config::{Color, Source as BgSource};
pub use cosmic_comp_config::{CosmicCompConfig, XkbConfig, ZoomConfig};
pub use cosmic_theme::{Theme, ThemeBuilder};

pub struct UserFilter {
    uid_min: u32,
    uid_max: u32,
    homed_uids: BTreeSet<u32>,
}

impl UserFilter {
    #[cfg(feature = "systemd")]
    async fn get_homed_uids() -> Result<BTreeSet<u32>, zbus::Error> {
        use zbus_systemd::home1;

        let connection = Connection::system().await?;
        let homed = home1::ManagerProxy::new(&connection).await?;

        let homed_uids = homed
            .list_homes()
            .await?
            .iter()
            .map(|(_, uid, ..)| *uid)
            .collect();

        Ok(homed_uids)
    }

    pub async fn new() -> Self {
        let login_defs_data = fs::read_to_string("/etc/login.defs").unwrap_or_default();
        let login_defs = whitespace_conf::parse(&login_defs_data);

        #[cfg(feature = "systemd")]
        let homed_uids = Self::get_homed_uids()
            .await
            .inspect_err(|e| {
                tracing::warn!("failed to list dynamic UIDs from systemd-homed: {e:?}")
            })
            .unwrap_or_default();
        #[cfg(not(feature = "systemd"))]
        let homed_uids = BTreeSet::new();

        Self {
            uid_min: login_defs
                .get("UID_MIN")
                .and_then(|x| x.parse::<u32>().ok())
                .unwrap_or(1000),
            uid_max: login_defs
                .get("UID_MAX")
                .and_then(|x| x.parse::<u32>().ok())
                .unwrap_or(65000),
            homed_uids,
        }
    }

    pub fn filter(&self, user: &pwd::Passwd) -> bool {
        if (user.uid < self.uid_min || user.uid > self.uid_max)
            && !self.homed_uids.contains(&user.uid)
        {
            // Skip system accounts
            return false;
        }

        match Path::new(&user.shell).file_name().and_then(|x| x.to_str()) {
            // Skip shell ending in false
            Some("false") => false,
            // Skip shell ending in nologin
            Some("nologin") => false,
            _ => true,
        }
    }
}

#[derive(Clone, Debug, Default, serde::Deserialize, serde::Serialize)]
pub struct UserData {
    pub uid: u32,
    pub name: String,
    pub full_name: String,
    pub icon_opt: Option<Vec<u8>>,
    pub theme_opt: Option<Theme>,
    pub theme_builder_opt: Option<ThemeBuilder>,
    pub bg_state: BgState,
    pub bg_path_data: BTreeMap<PathBuf, Vec<u8>>,
    pub xkb_config_opt: Option<XkbConfig>,
    pub time_applet_config: TimeAppletConfig,
    pub accessibility_zoom: ZoomConfig,
    pub kdl_output_lists: Vec<String>,
}

impl UserData {
    pub fn load_wallpapers_as_user(&mut self) {
        //TODO: reload changed background files?
        self.bg_path_data.retain(|path, _| {
            self.bg_state
                .wallpapers
                .iter()
                .any(|(_, source)| match source {
                    BgSource::Path(source_path) => source_path == path,
                    _ => false,
                })
        });
        for (_, source) in self.bg_state.wallpapers.iter() {
            //TODO: do not reread duplicate paths, cache data by path?
            if let BgSource::Path(path) = source
                && !self.bg_path_data.contains_key(path)
            {
                match fs::read(path) {
                    Ok(bytes) => {
                        self.bg_path_data.insert(path.clone(), bytes);
                    }
                    Err(err) => {
                        tracing::error!("failed to read wallpaper {:?}: {:?}", path, err);
                    }
                }
            }
        }
    }

    fn load_icon_as_user(&mut self) {
        self.load_icon_as_user_impl(false);
    }

    fn load_icon_as_user_impl(&mut self, quiet: bool) {
        //TODO: use accountsservice?
        let icon_paths = [
            //IMPORTANT: This file is owned by root and safe to read (it won't be a link to /etc/shadow for example)
            // It may not exist if the user uses one of the system icons. In that case, we should read the
            // information in /var/lib/AccountsService/users, and then read the icon path as the user
            Path::new("/var/lib/AccountsService/icons").join(&self.name),
            // systemd-homed cache
            Path::new("/var/cache/systemd/home")
                .join(&self.name)
                .join("avatar"),
        ];

        for icon_path in icon_paths {
            match fs::OpenOptions::new()
                .read(true)
                // Do not follow symlinks
                .custom_flags(libc::O_NOFOLLOW)
                .open(&icon_path)
            {
                Ok(icon_file) => {
                    let Ok(metadata) = icon_file.metadata() else {
                        continue;
                    };
                    if !metadata.is_file() || metadata.len() > MAX_ICON_BYTES {
                        if quiet {
                            tracing::debug!("refusing non-file/oversized icon {icon_path:?}");
                        } else {
                            tracing::warn!("refusing non-file/oversized icon {icon_path:?}");
                        }
                        continue;
                    }

                    let mut icon_data = Vec::new();
                    match icon_file
                        .take(MAX_ICON_BYTES + 1)
                        .read_to_end(&mut icon_data)
                    {
                        Ok(count) => {
                            if icon_data.len() as u64 > MAX_ICON_BYTES {
                                if quiet {
                                    tracing::debug!("refusing oversized icon {icon_path:?}");
                                } else {
                                    tracing::warn!("refusing oversized icon {icon_path:?}");
                                }
                                continue;
                            }
                            icon_data.truncate(count);
                            self.icon_opt = Some(icon_data);
                            return;
                        }
                        Err(err) => {
                            if quiet {
                                tracing::debug!(
                                    "failed to read icon data {:?}: {:?}",
                                    icon_path,
                                    err
                                );
                            } else {
                                tracing::error!(
                                    "failed to read icon data {:?}: {:?}",
                                    icon_path,
                                    err
                                );
                            }
                        }
                    }
                }
                Err(err) => {
                    // A missing avatar is the normal case for most accounts.
                    if quiet {
                        tracing::debug!("failed to open icon {:?}: {:?}", icon_path, err);
                    } else {
                        tracing::warn!("failed to open icon {:?}: {:?}", icon_path, err);
                    }
                }
            }
        }

        if quiet {
            tracing::debug!("no icon found for user {:?}", self.name);
        } else {
            tracing::error!("failed to load icon for user {:?}", self.name);
        }
    }

    pub fn load_config_as_user(&mut self) {
        self.icon_opt = None;
        self.theme_opt = None;
        self.theme_builder_opt = None;
        self.bg_state = Default::default();
        self.xkb_config_opt = None;
        self.time_applet_config = Default::default();

        self.load_icon_as_user();

        let mut is_dark = true;
        match cosmic_theme::ThemeMode::config() {
            Ok(helper) => match cosmic_theme::ThemeMode::get_entry(&helper) {
                Ok(theme_mode) => {
                    is_dark = theme_mode.is_dark;
                }
                Err((errs, theme_mode)) => {
                    tracing::error!("failed to load cosmic-theme config: {:?}", errs);
                    is_dark = theme_mode.is_dark;
                }
            },
            Err(err) => {
                tracing::error!("failed to create cosmic-theme mode helper: {:?}", err);
            }
        }

        match if is_dark {
            cosmic_theme::Theme::dark_config()
        } else {
            cosmic_theme::Theme::light_config()
        } {
            Ok(helper) => match cosmic_theme::Theme::get_entry(&helper) {
                Ok(theme) => {
                    self.theme_opt = Some(theme);
                }
                Err((errs, theme)) => {
                    tracing::error!("failed to load cosmic-theme config: {:?}", errs);
                    self.theme_opt = Some(theme);
                }
            },
            Err(err) => {
                tracing::error!("failed to create cosmic-theme config helper: {:?}", err);
            }
        }

        match if is_dark {
            cosmic_theme::ThemeBuilder::dark_config()
        } else {
            cosmic_theme::ThemeBuilder::light_config()
        } {
            Ok(helper) => match cosmic_theme::ThemeBuilder::get_entry(&helper) {
                Ok(theme) => {
                    self.theme_builder_opt = Some(theme);
                }
                Err((errs, theme)) => {
                    tracing::error!("failed to load cosmic-theme builder config: {:?}", errs);
                    self.theme_builder_opt = Some(theme);
                }
            },
            Err(err) => {
                tracing::error!(
                    "failed to create cosmic-theme builder config helper: {:?}",
                    err
                );
            }
        }

        //TODO: fallback to background config if background state is not set?
        match cosmic_bg_config::state::State::state() {
            Ok(helper) => match cosmic_bg_config::state::State::get_entry(&helper) {
                Ok(state) => {
                    self.bg_state = state;
                }
                Err((errs, state)) => {
                    tracing::error!("failed to load cosmic-bg state: {:?}", errs);
                    self.bg_state = state;
                }
            },
            Err(err) => {
                tracing::error!("failed to create cosmic-bg state helper: {:?}", err);
            }
        }
        if self.bg_state.wallpapers.is_empty() {
            self.bg_state.wallpapers.push((
                String::new(),
                BgSource::Path(
                    Path::new("/var/cache/systemd/home")
                        .join(&self.name)
                        .join("login-background"),
                ),
            ));
        }
        self.load_wallpapers_as_user();

        match cosmic_config::Config::new("com.system76.CosmicComp", CosmicCompConfig::VERSION) {
            Ok(config_handler) => {
                match CosmicCompConfig::get_entry(&config_handler) {
                    Ok(config) => {
                        self.xkb_config_opt = Some(config.xkb_config);
                        self.accessibility_zoom = config.accessibility_zoom;
                    }
                    Err((errs, config)) => {
                        tracing::error!("errors loading cosmic-comp config: {:?}", errs);
                        self.xkb_config_opt = Some(config.xkb_config);
                        self.accessibility_zoom = config.accessibility_zoom;
                    }
                };
            }
            Err(err) => {
                tracing::error!("failed to create cosmic-comp config handler: {}", err);
            }
        };

        let xdg = xdg::BaseDirectories::new();
        self.kdl_output_lists = xdg
            .get_state_home()
            .map(|mut s| {
                s.push("cosmic-comp/outputs.ron");
                let lists = randr::load_outputs(Some(&s));
                lists
                    .into_iter()
                    .map(|l| KdlDocument::from(l).to_string())
                    .collect()
            })
            .unwrap_or_default();

        match cosmic_config::Config::new("com.system76.CosmicAppletTime", TimeAppletConfig::VERSION)
        {
            Ok(config_handler) => match TimeAppletConfig::get_entry(&config_handler) {
                Ok(config) => {
                    self.time_applet_config = config;
                }
                Err((errs, config)) => {
                    tracing::error!("failed to load time applet config: {:?}", errs);
                    self.time_applet_config = config;
                }
            },
            Err(err) => {
                tracing::error!(
                    "failed to create CosmicAppletTime config handler: {:?}",
                    err
                );
            }
        };
    }
}

/// Minimal per-user information needed to render an account switcher. Unlike
/// [`UserData`] this does not include wallpapers or theme data, which keeps the
/// response small and safe to load while the session is locked.
#[derive(Clone, Debug, Default, serde::Deserialize, serde::Serialize)]
pub struct UserSummary {
    pub uid: u32,
    pub name: String,
    pub full_name: String,
    pub icon_opt: Option<Vec<u8>>,
    /// Whether this user currently has a non-greeter session on the seat.
    pub logged_in: bool,
}

impl UserData {
    /// Load only the user's avatar. This is used by [`UserSummary`] so the
    /// daemon does not have to load each user's full desktop configuration.
    pub fn load_icon_only(&mut self) {
        self.load_icon_as_user_impl(true);
    }
}

impl From<pwd::Passwd> for UserData {
    fn from(user: pwd::Passwd) -> Self {
        let mut full_name = user
            .gecos
            .as_ref()
            .and_then(|gecos| gecos.split(',').next())
            .map(|x| x.to_string())
            .unwrap_or_default();
        if full_name.is_empty() {
            full_name = user.name.clone();
        }
        Self {
            uid: user.uid,
            name: user.name.clone(),
            full_name,
            ..Default::default()
        }
    }
}
