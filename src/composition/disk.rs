//! The package and login fragments for each unattended installer. A complete
//! target using a stock recipe still gets that recipe's original desktop.
use super::Plan;
use crate::targets::Installer;

type Vars = Vec<(&'static str, String)>;

pub(super) fn resolve(distro: &str, desktop: &str) -> Option<Result<Plan, String>> {
    let vars = match distro {
        "ubuntu" | "mint" | "gentoo" if matches!(desktop, "hyprland" | "cosmic") => {
            let repo = if distro == "gentoo" {
                "Gentoo's main tree"
            } else {
                "the Ubuntu 24.04 repositories"
            };
            return Some(Err(format!("{desktop} is not packaged in {repo}")));
        }
        "ubuntu" | "mint" => apt(distro, desktop)?,
        "gentoo" => gentoo(desktop)?,
        "nixos" => nixos(desktop)?,
        _ => return None,
    };
    Some(Ok(Plan::Disk(vars)))
}

pub(crate) fn defaults(installer: Installer) -> Vars {
    match installer {
        Installer::UbuntuAutoinstall => ubuntu(
            include_str!("disk/ubuntu-gnome.yaml"),
            include_str!("disk/ubuntu-gnome.sh"),
            "ubuntu-desktop-minimal gdm3 gnome-shell",
        ),
        Installer::MintUbiquity => vec![(
            "@DESKTOP@",
            include_str!("disk/mint-cinnamon.sh").trim_end().into(),
        )],
        Installer::GentooLivecd => gentoo("sway").unwrap(),
        Installer::NixosInstall => nixos("gnome").unwrap(),
    }
}

// Indent every subsequent line like the first one in a YAML block or Nix module.
fn indent(text: &str, spaces: usize) -> String {
    text.trim_end()
        .replace('\n', &format!("\n{}", " ".repeat(spaces)))
}

fn ubuntu(packages: &str, setup: &str, verify: &str) -> Vars {
    vec![
        ("@PACKAGES@", indent(packages, 2)),
        ("@DESKTOP@", indent(setup, 6)),
        ("@VERIFY@", verify.into()),
    ]
}

fn lightdm(desktop: &str) -> String {
    let login = include_str!("disk/lightdm.sh").replace("@SESSION@", desktop);
    if desktop == "i3" {
        // Suppress i3-config-wizard, which takes the keyboard on first login.
        format!(
            "{login}install -D -m 0644 -o @USER@ /etc/i3/config /home/@USER@/.config/i3/config\nchown @USER@: /home/@USER@/.config /home/@USER@/.config/i3\n"
        )
    } else {
        login
    }
}

fn wayland(command: &str) -> String {
    include_str!("disk/wayland.sh").replace("@COMMAND@", command)
}

fn apt(distro: &str, desktop: &str) -> Option<Vars> {
    let (packages, login) = match desktop {
        "ratspace" => (
            "libseat1 libinput10 libxkbcommon0 libgbm1 libpixman-1-0 libfontconfig1",
            // Ubuntu's server package cleanup may already have removed curl.
            format!(
                "command -v curl >/dev/null || apt-get install -y curl\n{}\n{}",
                super::ratspace_install(),
                wayland("/usr/bin/distrohop-ratspace")
            ),
        ),
        "sway" => (
            "sway swaybg foot xwayland",
            wayland("env WLR_RENDERER=pixman WLR_NO_HARDWARE_CURSORS=1 sway"),
        ),
        "kde" => (
            "kde-plasma-desktop plasma-workspace-wayland libkf5config-bin konsole",
            wayland("startplasma-wayland"),
        ),
        "gnome" => (
            "gnome-session gdm3 gnome-shell gnome-terminal",
            format!(
                "{}\n{}",
                include_str!("disk/mint-gnome.sh"),
                include_str!("disk/ubuntu-gnome.sh")
            ),
        ),
        "i3" => (
            "i3-wm i3status xterm xdotool xorg lightdm lightdm-gtk-greeter",
            lightdm(desktop),
        ),
        "xfce" => (
            "xfce4 xfce4-terminal xfce4-power-manager xdotool xorg lightdm lightdm-gtk-greeter",
            lightdm(desktop),
        ),
        "cinnamon" => (
            "cinnamon-core gnome-terminal xorg lightdm lightdm-gtk-greeter",
            lightdm(desktop),
        ),
        _ => return None,
    };
    if distro == "mint" {
        // Ubiquity copies the Cinnamon ISO. Install the selected session into
        // that system while the live resolver and policy-rc.d are in place.
        return Some(vec![(
            "@DESKTOP@",
            format!(
                "in_target apt-get install -y --no-upgrade {packages}\nin_target sh -e <<'DESKTOP'\n{login}\nDESKTOP"
            ),
        )]);
    }
    // The server ISO lacks the networking, audio and graphics packages that
    // ubuntu-desktop-minimal normally pulls in. Keep its updater controls.
    let common = "network-manager desktop-file-utils update-manager-core ubuntu-release-upgrader-core snapd spice-vdagent \
                  dbus-user-session libglib2.0-bin pipewire-audio pipewire-bin wireplumber fonts-dejavu-core \
                  libgl1-mesa-dri libegl-mesa0 xkb-data";
    let packages_yaml = format!(
        "packages:\n  - {}",
        format!("{common} {packages}")
            .split_whitespace()
            .collect::<Vec<_>>()
            .join("\n  - ")
    );
    Some(ubuntu(&packages_yaml, &login, packages))
}

fn gentoo(desktop: &str) -> Option<Vars> {
    let (packages, command) = match desktop {
        "sway" => (
            "gui-wm/sway gui-apps/swaybg gui-terms/foot x11-base/xwayland",
            "sway",
        ),
        "ratspace" => (
            "sys-auth/seatd dev-libs/libinput media-libs/mesa x11-libs/libxkbcommon x11-libs/pixman media-libs/fontconfig net-misc/curl",
            "/usr/bin/distrohop-ratspace",
        ),
        "gnome" => (
            "gnome-base/gnome-light gnome-base/gdm x11-terms/gnome-terminal",
            "",
        ),
        "kde" => (
            "kde-plasma/plasma-meta kde-apps/konsole",
            "startplasma-wayland",
        ),
        "i3" => (
            "x11-wm/i3 x11-misc/i3status x11-terms/xterm x11-misc/xdotool x11-apps/xset",
            "",
        ),
        "xfce" => (
            "xfce-base/xfce4-meta x11-terms/xfce4-terminal xfce-base/xfce4-power-manager x11-misc/xdotool x11-apps/xset",
            "",
        ),
        "cinnamon" => (
            "gnome-extra/cinnamon x11-terms/gnome-terminal x11-apps/xset",
            "",
        ),
        _ => return None,
    };
    let mut use_flags = "";
    let mut verify = packages;
    let mut setup = String::new();
    let (packages, login) = if command.is_empty() {
        let (manager, dependencies, config) = if desktop == "gnome" {
            ("gdm", "", include_str!("disk/gentoo-gnome.sh").into())
        } else {
            (
                "lightdm",
                "x11-base/xorg-server x11-misc/lightdm x11-misc/lightdm-gtk-greeter",
                lightdm(desktop),
            )
        };
        setup = format!(
            "{config}echo 'DISPLAYMANAGER=\"{manager}\"' > /etc/conf.d/display-manager\nrc-update add display-manager default"
        );
        (
            format!("{packages} {dependencies} gui-libs/display-manager-init"),
            String::new(),
        )
    } else {
        let env = if desktop == "sway" {
            use_flags = "gui-wm/sway wallpapers";
            verify = "gui-wm/sway gui-libs/wlroots gui-terms/foot";
            setup = "mkdir -p /etc/sway/config.d\necho 'exec spice-vdagent' > /etc/sway/config.d/50-spice-vdagent.conf".into();
            "export WLR_RENDERER=pixman WLR_NO_HARDWARE_CURSORS=1"
        } else {
            if desktop == "ratspace" {
                setup = super::ratspace_install();
            }
            "export XDG_SESSION_TYPE=wayland"
        };
        let login = include_str!("disk/gentoo.sh")
            .trim_end()
            .replace("@ENVIRONMENT@", env)
            .replace("@COMMAND@", command);
        (packages.into(), login)
    };
    Some(vec![
        ("@USE@", use_flags.into()),
        ("@DESKTOP@", login),
        ("@PACKAGES@", packages),
        ("@SETUP@", setup),
        ("@VERIFY@", verify.into()),
    ])
}

fn nixos(desktop: &str) -> Option<Vars> {
    let config = match desktop {
        "gnome" => include_str!("disk/gnome.nix").into(),
        "ratspace" => include_str!("disk/ratspace.nix")
            .replace("@VERSION@", super::RATSPACE_VERSION)
            .replace("@URL@", &super::ratspace_url())
            .replace("@SHA256@", super::RATSPACE_SHA256)
            .replace("@LAUNCHER@", &indent(super::RATSPACE_START, 4)),
        _ => nix_session(desktop)?,
    };
    Some(vec![("@DESKTOP@", indent(&config, 2))])
}

fn nix_session(desktop: &str) -> Option<String> {
    let (session, module, packages) = match desktop {
        "sway" => ("sway", "programs.sway.enable = true;", "foot"),
        "hyprland" => ("hyprland", "programs.hyprland.enable = true;", "kitty"),
        "kde" => (
            "plasma",
            "services.desktopManager.plasma6.enable = true;",
            "kdePackages.konsole glib",
        ),
        "cosmic" => (
            "cosmic",
            "services.desktopManager.cosmic.enable = true;",
            "cosmic-term glib",
        ),
        "cinnamon" => (
            "cinnamon",
            "services.xserver.desktopManager.cinnamon.enable = true;\nprograms.gnome-terminal.enable = true;",
            "xset glib",
        ),
        "xfce" => (
            "xfce",
            "services.xserver.desktopManager.xfce.enable = true;",
            "xfce4-terminal xdotool xset glib",
        ),
        "i3" => (
            "none+i3",
            "services.xserver.windowManager.i3.enable = true;\nservices.xserver.windowManager.i3.configFile = \"${pkgs.i3}/etc/i3/config\";",
            "xterm i3status xdotool xset",
        ),
        _ => return None,
    };
    let dm = if matches!(desktop, "cinnamon" | "xfce" | "i3") {
        "services.xserver.enable = true;\nservices.xserver.displayManager.lightdm.enable = true;"
    } else {
        "services.displayManager.sddm.enable = true;\nservices.displayManager.sddm.wayland.enable = true;"
    };
    Some(format!(
        "{module}\n{dm}\nservices.displayManager.defaultSession = \"{session}\";\nservices.displayManager.autoLogin = {{ enable = true; user = \"@USER@\"; }};\nenvironment.systemPackages = with pkgs; [ {packages} ];"
    ))
}
