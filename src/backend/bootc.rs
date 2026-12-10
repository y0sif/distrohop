//! The bootc backend: the target is an OCI image installed to a cached base disk
//! by `bcvk libvirt run`; `--replace` resets it. Not implemented yet.

use anyhow::{Result, bail};

use super::{Backend, BaseState, Booted};
use crate::ssh::Ssh;
use crate::targets::{BootcSpec, Target};

pub struct Bootc<'a> {
    target: &'a Target,
    #[allow(dead_code)]
    spec: &'a BootcSpec,
}

impl<'a> Bootc<'a> {
    pub fn new(target: &'a Target, spec: &'a BootcSpec) -> Bootc<'a> {
        Bootc { target, spec }
    }

    fn not_yet<T>(&self) -> Result<T> {
        bail!(
            "{}: the bootc backend is not implemented yet",
            self.target.name
        )
    }
}

impl Backend for Bootc<'_> {
    fn build(&self) -> Result<()> {
        self.not_yet()
    }

    fn base_state(&self) -> Result<BaseState> {
        self.not_yet()
    }

    fn boot(&self, _fresh: bool, _console: bool) -> Result<Booted> {
        self.not_yet()
    }

    fn stop(&self) -> Result<()> {
        self.not_yet()
    }

    fn ssh(&self) -> Result<Ssh> {
        self.not_yet()
    }
}
