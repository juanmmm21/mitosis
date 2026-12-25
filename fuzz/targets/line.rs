#![no_main]
//! Lo que el supervisor lee de una máquina que quiere salir. Él no está encerrado.

use libfuzzer_sys::fuzz_target;
use mt_devices::{Line, Lookup, Request};
use rustix::net::{RecvFlags, SendFlags, recv, send};

/// Número de llamada y clase.
const HEADER: usize = 5;

fuzz_target!(|message: &[u8]| {
    let (line, switchboard) = Line::new().expect("line");
    send(&line, message, SendFlags::NOSIGNAL).expect("send");
    let Some(call) = switchboard.next_call().expect("next call") else {
        return;
    };
    let answered = match &call.request {
        Request::Connect(address) => {
            let port = address.port().to_le_bytes();
            assert_eq!(
                message[HEADER..],
                [&address.ip().octets()[..], &port].concat()
            );
            switchboard.connected(&call, None)
        }
        Request::Resolve(name) => {
            let name = name.as_str().as_bytes();
            assert!(message[HEADER..].eq_ignore_ascii_case(name));
            switchboard.resolved(&call, &Lookup::Unknown)
        }
    };
    answered.expect("answer");
    let mut answer = [0; HEADER + 1];
    let (_, len) = recv(&line, &mut answer[..], RecvFlags::DONTWAIT).expect("recv");
    assert_eq!(len, HEADER);
    assert_eq!(answer[..4], message[..4]);
});
