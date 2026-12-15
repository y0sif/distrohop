//! The two ways a target gets its system, behind one trait.
//!
//! A backend builds a target's base; both then run it the same way
//! ([`sealed`]): a throwaway overlay on the sealed base, booted as one libvirt
//! domain in `qemu:///session` named by [`Target::domain`] (the target's own, or its
//! test VM's: [`crate::targets::Instance`]). What is common to any
//! domain lives outside the trait: the VM slots ([`crate::onevm`]), the safety check
//! of the defined XML ([`crate::libvirt::check_domain`], run again by the caller
//! after every boot), waiting for the desktop, screenshots.

mod bootc;
mod disk;
mod iso;
mod sealed;

use std::time::{Duration, Instant};

use anyhow::{Result, bail};

use crate::libvirt::{Size, Spice};
use crate::ssh::Ssh;
use crate::targets::{BackendSpec, Catalog, Target};
use crate::tools::Tools;

/// What `distrohop ls` shows about a target's base.
pub enum BaseState {
    Missing,
    /// A build started and did not finish.
    Partial,
    /// Built and sealed; bytes allocated on the host's disk.
    Sealed {
        bytes: u64,
    },
}

/// A boot that was started.
pub struct Booted {
    /// When the domain was started.
    pub started: Instant,
    /// For a fresh boot: how long throwing away the last run's state took.
    pub reset_took: Option<Duration>,
}

pub trait Backend {
    /// Builds the target's base with the host's `tools`: long, prints its progress.
    /// Fails when a base already exists.
    fn build(&self, tools: &Tools) -> Result<()>;

    /// Whether the base exists.
    fn base_state(&self) -> Result<BaseState>;

    /// Starts the target's domain and returns once it has started; the caller
    /// waits for the desktop. `fresh` first throws away all state of the last run
    /// (a reset); otherwise the last run's disk is kept. The domain has `size` and a
    /// SPICE display on 127.0.0.1 with `spice`'s extras, run by the host's `tools`. The
    /// caller holds a VM slot ([`crate::onevm`]), and this domain is not running unless
    /// `fresh`.
    fn boot(&self, fresh: bool, spice: Spice, size: Size, tools: &Tools) -> Result<Booted>;

    /// Deletes the run's disk and UEFI variables (the domain is not running).
    fn drop_run(&self);

    /// Shuts the target's domain down cleanly (a hard stop after a timeout).
    fn stop(&self) -> Result<()>;

    /// Stops a build VM that is not a libvirt domain, left by a build that was
    /// interrupted or killed; `true` when there was one.
    fn stop_build(&self) -> Result<bool> {
        Ok(false)
    }

    /// How to reach the guest's sshd.
    fn ssh(&self) -> Result<Ssh>;
}

/// Fails unless the target's base is built and sealed.
pub fn require_base(t: &Target, b: &dyn Backend) -> Result<()> {
    if !matches!(b.base_state()?, BaseState::Sealed { .. }) {
        bail!(
            "{0} has no base yet; build it first with `distrohop build {0}`",
            t.name
        );
    }
    Ok(())
}

pub fn human_bytes(b: u64) -> String {
    format!("{:.1} GiB", b as f64 / (1u64 << 30) as f64)
}

pub fn for_target<'a>(target: &'a Target, catalog: &'a Catalog) -> Result<Box<dyn Backend + 'a>> {
    Ok(match &target.backend {
        BackendSpec::Disk(spec) => Box::new(disk::Disk::new(target, spec, catalog)?),
        BackendSpec::Bootc(spec) => Box::new(bootc::Bootc::new(target, spec, catalog)?),
    })
}
