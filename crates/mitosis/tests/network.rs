//! La red cerrada, con máquinas de verdad. `scripts/kvm-test.sh` prepara lo que necesitan.

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use common::{boot, shell, supervisor};
use mitosis::Running;
use std::io::ErrorKind;
use std::net::{Ipv4Addr, TcpListener, UdpSocket};

/// Todo lo que se intenta tiene que fallar, y deprisa: callar dejaría cada intento esperando minutos.
fn check_that_it_is_closed(machine: &Running, port: u16) {
    // La tarjeta está puesta y la puerta de enlace, localizada.
    let setup = shell(
        machine,
        "cat /sys/class/net/eth0/address /sys/class/net/eth0/operstate
         awk '$1 == \"eth0\" { print $2, $3, $8 }' /proc/net/route",
    );
    assert!(setup.starts_with("02:6d:74:73:73:02\n"), "{setup}");
    // Direcciones en hexadecimal y al revés: por defecto a 10.0.2.1, y 10.0.2.0/30 directa.
    assert!(
        setup.contains("00000000 0102000A 00000000\n"),
        "no gateway: {setup}"
    );
    assert!(
        setup.contains("0002000A 00000000 FCFFFFFF\n"),
        "no network: {setup}"
    );

    // Un sitio de internet, la puerta de enlace, una red local, una VPN y el servicio de claves de las nubes.
    for address in [
        "1.1.1.1",
        "10.0.2.1",
        "192.168.1.1",
        "100.64.0.1",
        "169.254.169.254",
    ] {
        let call =
            format!("timeout 5 bash -c 'exec 3<>/dev/tcp/{address}/{port}' 2>&1; echo \"code $?\"");
        let said = shell(machine, &call);
        assert!(
            said.contains("Connection refused") && said.ends_with("code 1\n"),
            "{address}: {said}"
        );
        // El primer envío siempre sale; el rechazo se ve al leer.
        let datagram = format!(
            "timeout 5 bash -c 'exec 3<>/dev/udp/{address}/{port}; echo x >&3; read -r -u 3' 2>&1
             echo \"code $?\""
        );
        let said = shell(machine, &datagram);
        assert!(
            said.contains("No route to host") && said.ends_with("code 1\n"),
            "{address}: {said}"
        );
    }
    let arp = shell(machine, "cat /proc/net/arp");
    assert!(arp.contains("02:6d:74:73:73:01"), "{arp}");
    // Tramas mayores de lo que admite la tarjeta: se pierden sin llevarse por delante la máquina.
    let oversized = "echo 9000 > /sys/class/net/eth0/mtu
         head -c 5000 /dev/zero > /dev/shm/big
         timeout 5 bash -c 'cat /dev/shm/big > /dev/udp/1.1.1.1/9' && echo sent
         echo 1500 > /sys/class/net/eth0/mtu";
    assert_eq!(shell(machine, oversized), "sent\n");
    // Dentro sí que hay red: la que usan los tests de cualquier proyecto.
    let local = "perl -MIO::Socket::INET -e '
        $s = IO::Socket::INET->new(Listen => 1, LocalAddr => \"127.0.0.1\") or die $!;
        $c = IO::Socket::INET->new(PeerAddr => \"127.0.0.1\", PeerPort => $s->sockport) or die $!;
        print \"local\"'";
    assert_eq!(shell(machine, local), "local");
}

#[test]
#[ignore = "needs /dev/kvm, a kernel, the agent and a base image"]
fn the_network_is_closed_and_says_so_at_once() {
    // En todas las direcciones de este equipo: si algo se escapara, aquí se vería.
    let tcp = TcpListener::bind((Ipv4Addr::UNSPECIFIED, 0)).unwrap();
    tcp.set_nonblocking(true).unwrap();
    let port = tcp.local_addr().unwrap().port();
    let udp = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, port)).unwrap();
    udp.set_nonblocking(true).unwrap();

    let original = boot();
    check_that_it_is_closed(&original, port);
    let template = original.freeze().unwrap();
    // A la vez y con la misma dirección las dos.
    let clones = [(); 2].map(|()| supervisor().clone_of(&template).unwrap());
    for clone in &clones {
        check_that_it_is_closed(clone, port);
    }

    assert_eq!(tcp.accept().unwrap_err().kind(), ErrorKind::WouldBlock);
    let received = udp.recv_from(&mut [0; 16]).unwrap_err();
    assert_eq!(received.kind(), ErrorKind::WouldBlock);
}

#[test]
#[ignore = "needs /dev/kvm, a kernel, the agent and a base image"]
fn traffic_does_not_stop_a_machine_from_freezing() {
    let mut machine = boot();
    shell(
        &machine,
        "setsid bash -c 'while :; do
             (exec 3<>/dev/tcp/1.1.1.1/80) && touch /srv/open
             echo >> /srv/tries
         done' > /dev/null 2>&1 < /dev/null &
         until test -s /srv/tries; do sleep 0.001; done",
    );
    for _ in 0..10 {
        let template = machine.freeze().unwrap();
        machine = supervisor().clone_of(&template).unwrap();
        // Sigue intentándolo donde estaba, y la tarjeta le sigue contestando.
        let progress = "tries=$(stat -c %s /srv/tries)
             for i in $(seq 5000); do
                 test $(stat -c %s /srv/tries) -gt $((tries + 3)) && { echo alive; break; }
                 sleep 0.001
             done
             test ! -e /srv/open";
        assert_eq!(shell(&machine, progress), "alive\n");
    }
}
