//! A stand-in for platforms without a supported service manager.

use n0_error::e;

use crate::{
    Error, RunState,
    daemon::Target,
    manager::{ServiceManager, ServiceStep},
    script::Shell,
    status::Observation,
};

/// No service manager, so every change fails.
#[derive(Debug)]
pub(crate) struct Unsupported;

impl ServiceManager for Unsupported {
    fn definition(&self, target: &Target<'_>) -> Result<Option<String>, Error> {
        Err(unsupported(target))
    }

    fn has_register_step(&self) -> bool {
        false
    }

    fn step_text(&self, step: ServiceStep, _target: &Target<'_>) -> String {
        step.text()
    }

    fn step_commands(
        &self,
        _step: ServiceStep,
        _target: &Target<'_>,
        _shell: Shell,
    ) -> Vec<String> {
        Vec::new()
    }

    fn register(&self, target: &Target<'_>) -> Result<(), Error> {
        Err(unsupported(target))
    }

    fn unregister(&self, target: &Target<'_>) -> Result<(), Error> {
        Err(unsupported(target))
    }

    fn start(&self, target: &Target<'_>) -> Result<(), Error> {
        Err(unsupported(target))
    }

    fn stop(&self, target: &Target<'_>) -> Result<(), Error> {
        Err(unsupported(target))
    }

    fn restart(&self, target: &Target<'_>) -> Result<(), Error> {
        Err(unsupported(target))
    }

    fn observe(&self, _target: &Target<'_>) -> Observation {
        RunState::Unknown.into()
    }

    #[cfg(feature = "clap")]
    fn is_present(&self) -> bool {
        false
    }
}

/// Returns the error for the target's scope.
fn unsupported(target: &Target<'_>) -> Error {
    e!(Error::Unsupported {
        scope: target.scope
    })
}
