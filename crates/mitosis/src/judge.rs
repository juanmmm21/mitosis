//! Quién gana una carrera: los parches que pasan las pruebas en un clon limpio, y de ellos el más pequeño.

use crate::Error;
use mitosis::{Ending, Patch, Prepared, Project, ProjectError, Supervisor, Trial, try_patch};
use std::fs;
use std::path::Path;
use std::time::{Duration, Instant};

/// Lo que entrega un agente.
pub struct Entry {
    pub number: u32,
    pub patch: Patch,
    /// Lo que tardó en hacerlo.
    pub elapsed: Duration,
}

pub struct Judge<'a> {
    pub project: &'a Project,
    pub prepared: &'a Prepared,
    pub supervisor: &'a Supervisor,
    /// Rutas cuyos cambios no cuentan.
    pub protected: &'a [String],
    pub test: &'a str,
    pub limit: Duration,
    /// Donde queda lo que dijeron las pruebas.
    pub folder: &'a Path,
}

/// Un parche ya probado, sin lo que no cuenta.
struct Judged {
    number: u32,
    patch: Patch,
    elapsed: Duration,
    passed: bool,
}

impl Judge<'_> {
    /// Los números de los que pasan, el mejor primero. De uno en uno: con otras a la vez, unas pruebas con plazos
    /// podrían fallar por falta de CPU.
    pub fn rank(&self, mut entries: Vec<Entry>) -> Result<Vec<u32>, Error> {
        // Entre dos iguales, el repetido es el que llegó después.
        entries.sort_by_key(|entry| entry.elapsed);
        let mut judged: Vec<Judged> = Vec::new();
        for entry in entries {
            let number = entry.number;
            let patch = match self.project.leave_out(&entry.patch, self.protected) {
                Ok(Some(patch)) => patch,
                Ok(None) => {
                    eprintln!("patch {number}: out, it only changes what is protected");
                    continue;
                }
                Err(error) => {
                    eprintln!("patch {number}: not judged: {error}");
                    continue;
                }
            };
            let note = if patch == entry.patch {
                ""
            } else {
                ", without its changes to what is protected"
            };
            let twin = judged.iter().find(|other| other.patch == patch);
            let passed = if let Some(twin) = twin {
                eprintln!("patch {number}: the same as patch {}{note}", twin.number);
                twin.passed
            } else {
                self.test(number, &patch, note)?
            };
            judged.push(Judged {
                number,
                patch,
                elapsed: entry.elapsed,
                passed,
            });
        }
        Ok(order(judged))
    }

    fn test(&self, number: u32, patch: &Patch, note: &str) -> Result<bool, Error> {
        let start = Instant::now();
        let trial = match self.supervisor.clone_of(&self.prepared.template) {
            Ok(machine) => try_patch(&machine, patch, self.test, self.limit),
            Err(error) => Trial {
                outcome: Err(ProjectError::from(error)),
                output: String::new(),
            },
        };
        let elapsed = start.elapsed().as_secs_f64();
        let path = self.folder.join(format!("{number}.log"));
        let mut place = String::new();
        if !trial.output.is_empty() {
            fs::write(&path, &trial.output).map_err(|source| Error::File {
                path: path.clone(),
                source,
            })?;
            place = format!("; what they said is in {}", path.display());
        }
        match &trial.outcome {
            _ if trial.passed() => {
                eprintln!("patch {number}: passes the tests{note}, {elapsed:.1} s");
            }
            Ok(status) => {
                let ending = Ending(*status);
                eprintln!(
                    "patch {number}: fails the tests{note} ({ending}), {elapsed:.1} s{place}"
                );
            }
            Err(error) => eprintln!("patch {number}: out{note}: {error}{place}"),
        }
        Ok(trial.passed())
    }
}

/// Un binario no tiene líneas: sin contarlo aparte, el parche más opaco parecería el más pequeño.
fn order(mut judged: Vec<Judged>) -> Vec<u32> {
    judged.retain(|one| one.passed);
    judged.sort_by_key(|Judged { patch, elapsed, .. }| {
        (patch.binaries, patch.added + patch.removed, *elapsed)
    });
    judged.iter().map(|one| one.number).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_smallest_that_passes_wins() {
        let one = |number, lines: (u64, u64), binaries, seconds, passed| Judged {
            number,
            patch: Patch {
                bytes: Vec::new(),
                files: 1,
                added: lines.0,
                removed: lines.1,
                binaries,
            },
            elapsed: Duration::from_secs(seconds),
            passed,
        };
        let judged = vec![
            one(1, (0, 0), 1, 1, true),
            one(2, (5, 5), 0, 1, true),
            one(3, (1, 0), 0, 1, false),
            one(4, (6, 0), 0, 9, true),
            one(5, (0, 6), 0, 3, true),
            one(6, (0, 7), 0, 1, true),
        ];
        assert_eq!(order(judged), [5, 4, 6, 2, 1]);
        assert!(order(Vec::new()).is_empty());
    }
}
