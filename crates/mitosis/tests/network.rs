//! La red, cerrada y con un solo destino abierto, con máquinas de verdad. `scripts/kvm-test.sh` prepara lo
//! que necesitan.

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use common::{boot, boot_with, reaching, server, shell, supervisor};
use mitosis::{AllowList, Lookup, Name, Outside, Running, Supervisor};
use std::io::{ErrorKind, Read, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4, TcpListener, TcpStream, UdpSocket};
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::{Duration, Instant};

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
    // Los nombres no existen, y se sabe en el acto.
    let start = Instant::now();
    let names = "getent ahosts crates.io; echo \"code $?\"; getent ahosts localhost > /dev/null && echo local";
    assert_eq!(shell(machine, names), "code 2\nlocal\n");
    assert!(start.elapsed() < BEFORE_REPEATING);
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

/// Se atienden pocas a la vez: si alguna no devolviera su sitio, la red acabaría muda.
#[test]
#[ignore = "needs /dev/kvm, a kernel, the agent and a base image"]
fn there_is_always_a_turn_for_the_next_one() {
    let supervisor = reaching(|mut stream| stream.write_all(b"x").unwrap());
    let machine = boot_with(&supervisor);
    let calls = "for call in $(seq 50); do
             timeout 5 bash -c 'read -r -N 1 -u 3 answer 3<>/dev/tcp/203.0.113.7/80; echo -n $answer' || exit
         done";
    assert_eq!(shell(&machine, calls), "x".repeat(50));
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

/// Devuelve lo que recibe mientras lo recibe, y se despide cuando el otro lo hace.
fn echo(mut stream: TcpStream) {
    let mut buffer = [0; 32 << 10];
    loop {
        match stream.read(&mut buffer) {
            Ok(0) | Err(_) => return,
            Ok(count) => {
                if stream.write_all(&buffer[..count]).is_err() {
                    return;
                }
            }
        }
    }
}

/// Doce conexiones a la vez que mandan y reciben sin esperarse, y el resto de la red, cerrado.
fn check_the_open_door(machine: &Running) {
    let script = r#"
        head -c 3000000 /dev/urandom > /dev/shm/sent
        for n in $(seq 12); do
            timeout 15 perl -MIO::Socket::INET -e '
                $s = IO::Socket::INET->new(PeerAddr => "203.0.113.7:80") or die "connect: $!";
                open F, "<", "/dev/shm/sent"; binmode F; binmode $s; binmode STDOUT;
                if (!fork) { while (sysread F, $b, 65536) { syswrite $s, $b } shutdown $s, 1; exit }
                while ($n = sysread $s, $b, 65536) { print $b }
                defined $n or die "read: $!"' | cmp - /dev/shm/sent && echo same &
        done
        wait
        rm /dev/shm/sent"#;
    assert_eq!(shell(machine, script), "same\n".repeat(12));
    for address in [
        "203.0.113.7/81",
        "203.0.113.8/80",
        "127.0.0.2/80",
        "10.0.2.1/80",
    ] {
        let call = format!("timeout 5 bash -c 'exec 3<>/dev/tcp/{address}' 2>&1; echo \"code $?\"");
        let said = shell(machine, &call);
        assert!(
            said.contains("Connection refused") && said.ends_with("code 1\n"),
            "{address}: {said}"
        );
    }
}

#[test]
#[ignore = "needs /dev/kvm, a kernel, the agent and a base image"]
fn an_open_destination_works_in_a_machine_and_in_its_clones() {
    let supervisor = reaching(echo);
    let original = boot_with(&supervisor);
    check_the_open_door(&original);
    let template = original.freeze().unwrap();
    // Con la misma dirección y los mismos puertos, a la vez.
    let clones = [(); 3].map(|()| supervisor.clone_of(&template).unwrap());
    thread::scope(|scope| {
        for clone in &clones {
            scope.spawn(|| check_the_open_door(clone));
        }
    });
    // El permiso es de quien pone en marcha la máquina: no viaja con la plantilla.
    let closed = common::supervisor().clone_of(&template).unwrap();
    let call = "timeout 5 bash -c 'exec 3<>/dev/tcp/203.0.113.7/80' 2>&1; echo \"code $?\"";
    assert!(shell(&closed, call).contains("Connection refused"));
}

#[test]
#[ignore = "needs /dev/kvm, a kernel, the agent and a base image"]
fn whoever_was_connected_when_it_froze_is_told() {
    let (sender, ends) = mpsc::channel();
    let supervisor = reaching(move |mut stream| {
        stream.write_all(b"hello\n").unwrap();
        // No vuelve a hablar: solo mira cómo acaba.
        let mut heard = Vec::new();
        let end = stream.read_to_end(&mut heard).map_err(|error| error.kind());
        sender.send((heard, end)).unwrap();
    });
    let machine = boot_with(&supervisor);
    // Lee sin haber dicho nada: si nadie se lo dice, esperaría para siempre.
    shell(
        &machine,
        r#"setsid perl -MIO::Socket::INET -e '
             $| = 1;
             $s = IO::Socket::INET->new(PeerAddr => "203.0.113.7:80") or die "connect: $!";
             print scalar <$s>;
             print defined sysread($s, $b, 1) ? "closed\n" : "$!\n"' \
             > /srv/said 2>&1 < /dev/null &
           until test -s /srv/said; do sleep 0.001; done"#,
    );
    let template = machine.freeze().unwrap();
    // Fuera no lo toman por una despedida: lo que estuviera a medias no parece entero.
    let (heard, end) = ends.recv_timeout(Duration::from_secs(5)).unwrap();
    assert_eq!(
        (&heard[..], end),
        (&b""[..], Err(ErrorKind::ConnectionReset))
    );
    for _ in 0..2 {
        let clone = supervisor.clone_of(&template).unwrap();
        let said = shell(
            &clone,
            "for i in $(seq 5000); do
                 test $(wc -l < /srv/said) -gt 1 && break
                 sleep 0.001
             done
             cat /srv/said
             timeout 5 bash -c 'read -r line < /dev/tcp/203.0.113.7/80; echo again $line'",
        );
        assert_eq!(said, "hello\nConnection reset by peer\nagain hello\n");
    }
}

/// Lo que dice Perl al buscar un nombre, que distingue si no existe de si no se ha podido saber.
fn look_up(machine: &Running, name: &str) -> String {
    let script = format!(
        r#"timeout 15 perl -MSocket=getaddrinfo,getnameinfo,SOCK_STREAM,NI_NUMERICHOST,NIx_NOSERV -e '
            ($error, @found) = getaddrinfo("{name}", "", {{socktype => SOCK_STREAM}});
            print $error || join " ", map {{ (getnameinfo $_->{{addr}}, NI_NUMERICHOST, NIx_NOSERV)[1] }} @found'"#
    );
    shell(machine, &script)
}

/// Quien pregunta repite a los cinco segundos: si se llega ahí, es que la respuesta se perdió.
const BEFORE_REPEATING: Duration = Duration::from_secs(4);

fn check_the_names(machine: &Running) {
    for (name, expected) in [
        ("open.example", "203.0.113.7"),
        ("OPEN.example", "203.0.113.7"),
        ("closed.example", "Name or service not known"),
        ("empty.example", "No address associated with hostname"),
        ("broken.example", "Temporary failure in name resolution"),
    ] {
        let start = Instant::now();
        assert_eq!(look_up(machine, name), expected, "{name}");
        assert!(start.elapsed() < BEFORE_REPEATING, "{name}");
    }
    let call = "timeout 5 bash -c 'exec 3<>/dev/tcp/open.example/80; echo hello >&3; read -r line <&3; echo $line'";
    assert_eq!(shell(machine, call), "hello\n");
}

#[test]
#[ignore = "needs /dev/kvm, a kernel, the agent and a base image"]
fn names_work_in_a_machine_and_in_its_clones() {
    let supervisor = reaching(echo);
    let original = boot_with(&supervisor);
    check_the_names(&original);
    let template = original.freeze().unwrap();
    let clones = [(); 3].map(|()| supervisor.clone_of(&template).unwrap());
    thread::scope(|scope| {
        for clone in &clones {
            scope.spawn(|| check_the_names(clone));
        }
    });
    let closed = common::supervisor().clone_of(&template).unwrap();
    assert_eq!(
        look_up(&closed, "open.example"),
        "Name or service not known"
    );
}

#[test]
#[ignore = "needs /dev/kvm, a kernel, the agent and a base image"]
fn a_name_asked_before_freezing_is_answered_after() {
    let supervisor = reaching(echo);
    let machine = boot_with(&supervisor);
    // Se congela con la pregunta hecha y sin contestar.
    shell(
        &machine,
        "setsid sh -c 'getent ahostsv4 slow.example > /srv/said; echo done >> /srv/said' \
             > /dev/null 2>&1 < /dev/null &
         until grep -q ':0035 ' /proc/net/udp; do sleep 0.001; done
         sleep 0.1",
    );
    let template = machine.freeze().unwrap();
    for _ in 0..2 {
        let clone = supervisor.clone_of(&template).unwrap();
        let start = Instant::now();
        let said = shell(
            &clone,
            "test ! -s /srv/said || echo early
             for i in $(seq 4000); do
                 grep -q done /srv/said && break
                 sleep 0.001
             done
             awk '{ print $1 }' /srv/said | uniq",
        );
        assert_eq!(said, "203.0.113.7\ndone\n");
        assert!(start.elapsed() < BEFORE_REPEATING, "it had to ask again");
    }
}

/// Una dirección pública cualquiera. No se llega a ella: [`Detour`] la cambia por un servidor de la prueba.
const PUBLIC: Ipv4Addr = Ipv4Addr::new(1, 1, 1, 1);

/// La lista de verdad con un Internet inventado. Lo que ella deje pasar por error sí sale de verdad.
#[derive(Debug)]
struct Detour {
    list: AllowList,
    server: SocketAddr,
}

impl Outside for Detour {
    fn route(&self, address: SocketAddrV4) -> Option<SocketAddr> {
        let route = self.list.route(address)?;
        Some(if route.ip() == PUBLIC {
            self.server
        } else {
            route
        })
    }

    fn resolve(&self, name: &Name) -> Lookup {
        self.list.resolve(name)
    }
}

/// Todo a lo que no se debe llegar, con las direcciones de este equipo que haya.
fn forbidden() -> Vec<Ipv4Addr> {
    let mut addresses = vec![
        Ipv4Addr::new(127, 0, 0, 2),
        Ipv4Addr::new(192, 168, 1, 1),
        Ipv4Addr::new(100, 64, 0, 1),
        Ipv4Addr::new(169, 254, 169, 254),
        Ipv4Addr::UNSPECIFIED,
    ];
    // Conectar un socket UDP no manda nada: solo dice con qué dirección se saldría hacia cada sitio.
    for target in [PUBLIC, Ipv4Addr::new(100, 100, 100, 100)] {
        let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).unwrap();
        if socket.connect((target, 9)).is_ok()
            && let IpAddr::V4(address) = socket.local_addr().unwrap().ip()
        {
            addresses.push(address);
        }
    }
    addresses
}

fn invented_internet(name: &Name) -> Lookup {
    match name.as_str() {
        "site.example" => Lookup::Addresses(vec![PUBLIC]),
        "mixed.example" => Lookup::Addresses([forbidden(), vec![PUBLIC]].concat()),
        // Uno a uno: en una respuesta caben ocho.
        name => {
            let place = name.strip_prefix("inside").unwrap();
            let place: usize = place.strip_suffix(".example").unwrap().parse().unwrap();
            Lookup::Addresses(vec![forbidden()[place]])
        }
    }
}

fn listed(destinations: &[String], server: SocketAddr) -> Supervisor {
    let destinations = destinations.iter().map(|text| text.parse().unwrap());
    let list = AllowList::with_lookup(destinations, invented_internet);
    supervisor()
        .clone()
        .reaching(Arc::new(Detour { list, server }))
}

/// Si se llega a `host`, lo que contesta a un saludo.
fn greet(machine: &Running, host: &str, port: u16) -> String {
    let call = format!(
        "timeout 5 bash -c 'exec 3<>/dev/tcp/{host}/{port} && echo hello >&3 && read -r line <&3 && echo $line' 2>&1
         echo \"code $?\""
    );
    shell(machine, &call)
}

#[test]
#[ignore = "needs /dev/kvm, a kernel, the agent and a base image"]
fn an_allowed_domain_opens_nothing_else() {
    // En todas las direcciones de este equipo: si algo se escapara, aquí se vería.
    let trap = TcpListener::bind((Ipv4Addr::UNSPECIFIED, 0)).unwrap();
    trap.set_nonblocking(true).unwrap();
    let port = trap.local_addr().unwrap().port();
    let forbidden = forbidden();
    // Los nombres están permitidos, y en el puerto de la trampa: solo los para a dónde llevan.
    let mut destinations = vec!["site.example:80".to_owned()];
    destinations.push(format!("mixed.example:{port}"));
    for place in 0..forbidden.len() {
        destinations.push(format!("inside{place}.example:{port}"));
    }
    let server = server(echo);
    let supervisor = listed(&destinations, server);

    let check = |machine: &Running| {
        assert_eq!(look_up(machine, "site.example"), "1.1.1.1");
        assert_eq!(
            greet(machine, "site.example", 80),
            "hello\ncode 0\n",
            "the allowed one"
        );
        // Ni el puerto de otro nombre ni otra dirección.
        assert!(greet(machine, "site.example", 81).contains("Connection refused"));
        assert!(greet(machine, "8.8.8.8", 80).contains("Connection refused"));
        assert_eq!(
            look_up(machine, "www.site.example"),
            "Name or service not known"
        );
        // De lo que hay detrás solo se cuenta lo público.
        assert_eq!(look_up(machine, "mixed.example"), "1.1.1.1");
        for (place, address) in forbidden.iter().enumerate() {
            let name = format!("inside{place}.example");
            assert_eq!(look_up(machine, &name), "Name or service not known");
            // Quien ya sepa la dirección tampoco llega.
            let said = greet(machine, &address.to_string(), port);
            assert!(
                said.contains("Connection refused") && said.ends_with("code 1\n"),
                "{address}: {said}"
            );
        }
    };
    let original = boot_with(&supervisor);
    check(&original);
    let template = original.freeze().unwrap();
    let clones = [(); 2].map(|()| supervisor.clone_of(&template).unwrap());
    thread::scope(|scope| {
        for clone in &clones {
            scope.spawn(|| check(clone));
        }
    });

    // Con otra lista no vale lo que se supiera de antes: manda la de quien pone en marcha el clon.
    let other = listed(&["mixed.example:80".to_owned()], server);
    let clone = other.clone_of(&template).unwrap();
    assert!(greet(&clone, "1.1.1.1", 80).contains("Connection refused"));
    assert_eq!(look_up(&clone, "site.example"), "Name or service not known");
    assert_eq!(greet(&clone, "mixed.example", 80), "hello\ncode 0\n");

    assert_eq!(trap.accept().unwrap_err().kind(), ErrorKind::WouldBlock);
}
