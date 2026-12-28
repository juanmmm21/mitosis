use crate::server::RequestError;
use mt_protocol::{CHUNK_SIZE, FromGuest, ProtocolError, Search, write_message};
use regex_lite::Regex;
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::fd::AsFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

/// Un fichero mayor no suele ser código.
const MAX_FILE: u64 = 8 << 20;
/// Lo que se enseña de cada línea; las de un fichero minificado pueden tener megas.
const MAX_LINE: usize = 300;
/// Lo que se mira para saber si un fichero es de texto.
const SNIFFED: usize = 8 << 10;

/// Busca en un fichero o en una carpeta entera y manda cada línea que coincide como `ruta:número:texto`.
///
/// No entra en `.git`, en los enlaces, en otros sistemas de ficheros ni en lo que no sea texto. Va aquí y
/// no con el `grep` de la imagen porque el de una mínima no sabe saltarse nada de eso.
pub fn search<S: Copy + Write + AsFd>(stream: S, request: &Search) -> Result<(), RequestError> {
    let pattern =
        Regex::new(&request.pattern).map_err(|error| RequestError::Refused(error.to_string()))?;
    let path = Path::new(OsStr::from_bytes(&request.path));
    let refused = |error: &io::Error| RequestError::refused(&path.display().to_string(), error);
    let start = fs::metadata(path).map_err(|error| refused(&error))?;
    let mut matches = Matches {
        stream,
        pending: Vec::new(),
    };
    if start.is_dir() {
        // Solo el primero: lo que no se deje leer más abajo no estropea el resto.
        fs::read_dir(path).map_err(|error| refused(&error))?;
        walk(path, start.dev(), &request.name, |file| {
            search_file(file, &pattern, &mut matches)
        })?;
    } else if start.is_file() {
        search_file(path, &pattern, &mut matches)?;
    } else {
        // Abrir una tubería con nombre esperaría para siempre a que alguien escribiera.
        let reason = format!("{}: not a file or a directory", path.display());
        return Err(RequestError::Refused(reason));
    }
    matches.finish()
}

/// Pasa por `visit` los ficheros normales de `root`, siempre en el mismo orden.
fn walk(
    root: &Path,
    device: u64,
    name: &str,
    mut visit: impl FnMut(&Path) -> Result<(), RequestError>,
) -> Result<(), RequestError> {
    let name: Vec<char> = name.chars().collect();
    let mut pending = vec![root.to_owned()];
    while let Some(path) = pending.pop() {
        let Ok(metadata) = fs::symlink_metadata(&path) else {
            continue;
        };
        if metadata.is_dir() && metadata.dev() == device {
            let mut inside: Vec<PathBuf> = fs::read_dir(&path)
                .into_iter()
                .flatten()
                .flatten()
                .filter(|entry| entry.file_name() != ".git")
                .map(|entry| entry.path())
                .collect();
            // Al revés, porque se saca por el final.
            inside.sort_unstable_by(|one, other| other.cmp(one));
            pending.append(&mut inside);
        } else if metadata.is_file() && metadata.len() <= MAX_FILE {
            let own: Vec<char> = path
                .file_name()
                .map(|own| own.to_string_lossy().chars().collect())
                .unwrap_or_default();
            if name.is_empty() || fits(&name, &own) {
                visit(&path)?;
            }
        }
    }
    Ok(())
}

/// Si `name` encaja con un patrón de `*` y `?`. Solo vuelve al último asterisco: así el tiempo no se dispara.
fn fits(pattern: &[char], name: &[char]) -> bool {
    let (mut at, mut seen) = (0, 0);
    let mut last_star = None;
    while seen < name.len() {
        match pattern.get(at) {
            Some('*') => {
                last_star = Some((at, seen));
                at += 1;
            }
            Some(wanted) if *wanted == '?' || *wanted == name[seen] => {
                at += 1;
                seen += 1;
            }
            _ => {
                let Some((star, taken)) = last_star else {
                    return false;
                };
                last_star = Some((star, taken + 1));
                at = star + 1;
                seen = taken + 1;
            }
        }
    }
    pattern[at..].iter().all(|rest| *rest == '*')
}

fn search_file<S: Copy + Write + AsFd>(
    path: &Path,
    pattern: &Regex,
    matches: &mut Matches<S>,
) -> Result<(), RequestError> {
    matches.check_listener()?;
    // Lo que no se deja leer se salta, como lo que no es texto.
    let Ok(file) = File::open(path) else {
        return Ok(());
    };
    // El tope otra vez, por si crece mientras se lee.
    let mut input = BufReader::with_capacity(SNIFFED, file.take(MAX_FILE));
    if input.fill_buf().is_ok_and(|start| start.contains(&0)) {
        return Ok(());
    }
    let mut line = Vec::new();
    for number in 1u64.. {
        line.clear();
        if !matches!(input.read_until(b'\n', &mut line), Ok(1..)) {
            break;
        }
        let text = String::from_utf8_lossy(&line);
        let text = text.trim_end_matches(['\n', '\r']);
        if pattern.is_match(text) {
            matches.add(path, number, text)?;
        }
    }
    Ok(())
}

struct Matches<S> {
    stream: S,
    pending: Vec<u8>,
}

impl<S: Copy + Write + AsFd> Matches<S> {
    fn add(&mut self, path: &Path, number: u64, text: &str) -> Result<(), RequestError> {
        self.pending.extend_from_slice(path.as_os_str().as_bytes());
        let shown: String = text.chars().take(MAX_LINE).collect();
        let cut = if shown.len() < text.len() { "…" } else { "" };
        let rest = format!(":{number}:{shown}{cut}\n");
        self.pending.extend_from_slice(rest.as_bytes());
        if self.pending.len() >= CHUNK_SIZE {
            self.send()?;
        }
        Ok(())
    }

    fn send(&mut self) -> Result<(), RequestError> {
        let data = FromGuest::Data(std::mem::take(&mut self.pending));
        Ok(write_message(&mut self.stream, &data)?)
    }

    fn finish(mut self) -> Result<(), RequestError> {
        if !self.pending.is_empty() {
            self.send()?;
        }
        Ok(write_message(&mut self.stream, &FromGuest::Done)?)
    }

    /// Si ya no hay nadie al otro lado, no se sigue: sin coincidencias no se escribe, y no se notaría.
    fn check_listener(&self) -> Result<(), RequestError> {
        let mut fds = [PollFd::new(&self.stream, PollFlags::RDHUP)];
        let gone = matches!(poll(&mut fds, Some(&Timespec::default())), Ok(1..));
        if gone {
            let error = io::Error::from(io::ErrorKind::ConnectionAborted);
            return Err(ProtocolError::Io(error).into());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mt_protocol::{Client, ClientError, ToGuest, read_message};
    use std::os::unix::net::UnixStream;
    use std::thread;

    fn find(pattern: &str, path: &Path, name: &str) -> Result<String, ClientError> {
        let (ours, theirs) = UnixStream::pair().unwrap();
        let agent = thread::spawn(move || {
            let mut stream = &theirs;
            let Some(ToGuest::Search(request)) = read_message(&mut stream).unwrap() else {
                panic!("not a search")
            };
            if let Err(RequestError::Refused(reason)) = search(&theirs, &request) {
                write_message(&mut stream, &FromGuest::Failed(reason)).unwrap();
            }
        });
        let request = Search {
            pattern: pattern.to_owned(),
            path: path.as_os_str().as_bytes().to_vec(),
            name: name.to_owned(),
        };
        let mut found = Vec::new();
        let result = Client::new(ours).search(request, &mut found);
        agent.join().unwrap();
        assert_eq!(result?, found.len() as u64);
        let folder = format!("{}/", path.display());
        Ok(String::from_utf8(found).unwrap().replace(&folder, ""))
    }

    #[test]
    fn finds_lines_and_skips_what_is_not_source() {
        let folder = tempfile::tempdir().unwrap();
        let root = folder.path();
        for (name, contents) in [
            ("a.rs", &b"fn one() {}\nlet x = 1;\r\nfn two() {}"[..]),
            ("deep/er/b.rs", b"  fn three() {}\n"),
            ("deep/c.txt", b"fn four() {}\n"),
            (".git/d.rs", b"fn hidden() {}\n"),
            ("binary.rs", b"fn hidden() {}\n\0"),
            (".hidden.rs", b"fn five() {}\n"),
        ] {
            let path = root.join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, contents).unwrap();
        }
        // Enorme, aunque por el principio parezca texto.
        let huge = root.join("huge.rs");
        fs::write(&huge, "fn hidden() {}\n".repeat(1000)).unwrap();
        let huge = File::options().write(true).open(huge).unwrap();
        huge.set_len(MAX_FILE + 1).unwrap();
        // Sin esto, un enlace a la propia carpeta sería dar vueltas para siempre.
        std::os::unix::fs::symlink(root, root.join("loop")).unwrap();

        assert_eq!(
            find(r"^\s*fn \w+", root, "*.rs").unwrap(),
            ".hidden.rs:1:fn five() {}\na.rs:1:fn one() {}\na.rs:3:fn two() {}\ndeep/er/b.rs:1:  fn three() {}\n"
        );
        assert_eq!(
            find("four", root, "").unwrap(),
            "deep/c.txt:1:fn four() {}\n"
        );
        assert_eq!(find("1;$", root, "").unwrap(), "a.rs:2:let x = 1;\n");
        assert_eq!(find("nothing", root, "").unwrap(), "");
        let one = find("fn", &root.join("a.rs"), "").unwrap();
        assert_eq!(one.lines().count(), 2);
        for (pattern, path) in [
            ("(", root),
            ("x", &root.join("missing")),
            ("x", Path::new("/dev/null")),
        ] {
            let result = find(pattern, path, "");
            assert!(matches!(result, Err(ClientError::Refused(_))));
        }
    }

    #[test]
    fn long_lines_are_cut_and_many_matches_arrive_whole() {
        let folder = tempfile::tempdir().unwrap();
        let line = format!("x{}\n", "ñ".repeat(1000));
        fs::write(folder.path().join("min.js"), line.repeat(500)).unwrap();
        let found = find("^x", folder.path(), "").unwrap();
        assert_eq!(found.lines().count(), 500);
        assert!(found.lines().all(|line| line.ends_with("ñ…")));
        assert!(found.lines().all(|line| line.chars().count() < 330));
    }

    #[test]
    fn nobody_listening_stops_the_search() {
        let folder = tempfile::tempdir().unwrap();
        fs::write(folder.path().join("file"), "text").unwrap();
        let (ours, theirs) = UnixStream::pair().unwrap();
        drop(ours);
        let request = Search {
            pattern: "nothing".to_owned(),
            path: folder.path().as_os_str().as_bytes().to_vec(),
            name: String::new(),
        };
        let result = search(&theirs, &request);
        let Err(RequestError::Connection(ProtocolError::Io(error))) = result else {
            panic!("{result:?}")
        };
        // Antes de mirar nada, y no al ir a contar lo encontrado.
        assert_eq!(error.kind(), io::ErrorKind::ConnectionAborted);
    }

    #[test]
    fn names_with_wildcards() {
        let fits = |pattern: &str, name: &str| {
            let [pattern, name] = [pattern, name].map(|text| text.chars().collect::<Vec<_>>());
            super::fits(&pattern, &name)
        };
        for (pattern, name) in [
            ("*.rs", "main.rs"),
            ("*", ""),
            ("a*b*c", "aXbYbZc"),
            ("?ñ*", "añb"),
            ("test_?.py", "test_1.py"),
        ] {
            assert!(fits(pattern, name), "{pattern} {name}");
        }
        for (pattern, name) in [
            ("*.rs", "main.rst"),
            ("?", ""),
            ("a*b", "ac"),
            ("Main", "main"),
        ] {
            assert!(!fits(pattern, name), "{pattern} {name}");
        }
        assert!(!fits(&"*a".repeat(30), &"a".repeat(29)));
    }
}
