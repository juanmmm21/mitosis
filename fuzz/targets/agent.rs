#![no_main]
//! Lo que contesta el agente, leído por quien le ha pedido algo desde fuera de la jaula.

use libfuzzer_sys::fuzz_target;
use mt_protocol::{Client, ClientError, Command, ENTROPY_SIZE, Output, Renewal, Search};
use std::io::Write;
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::time::Duration;

const LIMIT: Duration = Duration::from_secs(5);

fuzz_target!(|input: (u8, &[u8])| {
    let (request, answers) = input;
    let (ours, mut theirs) = UnixStream::pair().expect("socket");
    // Si no cabe entero, se queda en un mensaje a medias.
    theirs.set_nonblocking(true).expect("socket");
    let _ = theirs.write(answers);
    theirs.shutdown(Shutdown::Write).expect("socket");

    let client = Client::new(ours);
    let mut received = Vec::new();
    let result = match request % 5 {
        0 => client
            .run(Command::default(), None, |output| {
                let (Output::Stdout(data) | Output::Stderr(data)) = output;
                received.write_all(data)
            })
            .map(|_| ()),
        1 => client.read_file(b"/file", &mut received).map(|size| {
            assert_eq!(size, received.len() as u64);
        }),
        2 => client.write_file(b"/file", None, &b"contents"[..]),
        3 => client.search(Search::default(), &mut received).map(|size| {
            assert_eq!(size, received.len() as u64);
        }),
        _ => {
            let renewal = Renewal {
                entropy: [0; ENTROPY_SIZE],
                time: Duration::ZERO,
            };
            client.renew(renewal, LIMIT)
        }
    };
    assert!(received.len() <= answers.len());
    if let Err(ClientError::Refused(reason)) = result {
        assert!(!reason.contains(char::is_control));
    }
});
