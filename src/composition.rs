//! Installation steps for a desktop that doesn't need its own image or ISO.
//! Bootc installs in the build container, disk installers in the new system.
//! The launcher and the pinned release are shared across both paths.

pub(crate) mod disk;

pub(crate) const RATSPACE_VERSION: &str = "0.6.0";
const RATSPACE_SHA256: &str = "b941f489869012dbfc2cc69068da0a86fc70c8eebe736df64ffd07e4952ae3dd";
const RATSPACE_START: &str = include_str!("composition/ratspace/start.sh");

fn ratspace_url() -> String {
    format!(
        "https://github.com/orhun/ratspace/releases/download/v{RATSPACE_VERSION}/ratspace-linux-x86_64.tar.gz"
    )
}

fn ratspace_install() -> String {
    include_str!("composition/ratspace/install.sh")
        .replace("@@URL@@", &ratspace_url())
        .replace("@@SHA256@@", RATSPACE_SHA256)
        .replace("@@START@@", RATSPACE_START.trim_end())
}

#[derive(Debug, Clone)]
pub enum Plan {
    /// A desktop Containerfile between the distro and the test kit.
    Bootc(String),
    /// Installer template substitutions before the per-guest settings.
    Disk(Vec<(&'static str, String)>),
}

/// None leaves custom targets to the user's own definitions. A known incompatibility
/// has a reason so it can be shown before any downloads or changes to the VM.
pub fn resolve(distro: &str, desktop: &str) -> Option<Result<Plan, String>> {
    if !matches!(distro, "arch" | "fedora") {
        return disk::resolve(distro, desktop);
    }
    let (packages, command, install) = match desktop {
        "ratspace" => (
            match distro {
                "arch" => "seatd libinput libxkbcommon pixman fontconfig curl tar gzip",
                _ => "libseat libinput libxkbcommon pixman fontconfig mesa-libgbm tar gzip",
            },
            "/usr/bin/distrohop-ratspace",
            ratspace_install(),
        ),
        "hyprland" if distro == "fedora" => {
            return Some(Err("Fedora 45 does not package Hyprland".into()));
        }
        _ => return None,
    };
    let base = match distro {
        "arch" => include_str!("composition/arch.containerfile"),
        _ => include_str!("composition/fedora.containerfile"),
    };
    let layer = format!(
        "{base}\n{}",
        include_str!("composition/greetd.containerfile")
    )
    .replace("@PACKAGES@", packages)
    .replace("@COMMAND@", command)
    .replace("@INSTALL@", install.trim_end());
    Some(Ok(Plan::Bootc(layer)))
}
