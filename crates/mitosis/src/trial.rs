//! La prueba de un parche en un clon limpio: del clon donde trabajó el agente no cuenta nada más (ADR 0003).

use crate::excerpt::Excerpt;
use crate::patch::Patch;
use crate::project::{Inside, PROJECT_DIRECTORY, ProjectError, try_out};
use crate::supervisor::Running;
use mt_protocol::{ExitStatus, Output};
use std::io::Cursor;
use std::time::Duration;

const APPLY_LIMIT: Duration = Duration::from_secs(60);

#[derive(Debug)]
pub struct Trial {
    /// Cómo acabaron las pruebas, o por qué no acabaron.
    pub outcome: Result<ExitStatus, ProjectError>,
    /// Lo que dijeron, con tope y sin caracteres de control: aquí ya corre código del agente.
    pub output: String,
}

impl Trial {
    pub fn passed(&self) -> bool {
        matches!(self.outcome, Ok(ExitStatus::Code(0)))
    }
}

/// Aplica `patch` en el proyecto de `machine`, un clon recién sacado, y ejecuta allí `script`.
pub fn try_patch(machine: &Running, patch: &Patch, script: &str, limit: Duration) -> Trial {
    let mut said = Excerpt::default();
    let outcome = apply(machine, patch).and_then(|()| {
        try_out(machine, script, limit, |output| {
            let (Output::Stdout(data) | Output::Stderr(data)) = output;
            said.push(data);
            Ok(())
        })
    });
    Trial {
        outcome,
        output: said.into_text(),
    }
}

fn apply(machine: &Running, patch: &Patch) -> Result<(), ProjectError> {
    let input = Box::new(Cursor::new(patch.bytes.clone()));
    let arguments = ["git", "apply", "--whitespace=nowarn", "-"];
    let applied = Inside::within(machine, APPLY_LIMIT, |inside| {
        inside.quiet(&arguments, PROJECT_DIRECTORY, Some(input))
    })?;
    applied.map(drop).map_err(ProjectError::Fit)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_ending_well_is_passing() {
        for (outcome, expected) in [
            (Ok(ExitStatus::Code(0)), true),
            (Ok(ExitStatus::Code(1)), false),
            (Ok(ExitStatus::Signal(0)), false),
            (Err(ProjectError::PatchTooLarge(0)), false),
        ] {
            let trial = Trial {
                outcome,
                output: String::new(),
            };
            assert_eq!(trial.passed(), expected, "{trial:?}");
        }
    }
}
