//! El programa entero contra máquinas de verdad. `scripts/kvm-test.sh` prepara lo que necesita.

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use common::{LIMIT, Named, mitosis, text};
use std::io::Write;
use std::process::{Child, Output, Stdio};
use std::time::{Duration, Instant};

fn run_script(script: &str) -> Output {
    let output = mitosis(&["run", LIMIT, "--", "sh", "-c", script]).output();
    output.unwrap()
}

#[test]
#[ignore = "needs /dev/kvm, a kernel, the agent and a base image"]
fn output_and_exit_code_come_out() {
    let output = run_script("uname -s; pwd; echo problem >&2; exit 5");
    assert_eq!(output.status.code(), Some(5));
    assert_eq!(text(&output.stdout), "Linux\n/root\n");
    assert_eq!(text(&output.stderr), "problem\n");
}

#[test]
#[ignore = "needs /dev/kvm, a kernel, the agent and a base image"]
fn a_lot_of_data_goes_in_and_out_intact() {
    let data: Vec<u8> = (0..20_000_000u32)
        .map(|n| (n.wrapping_mul(2_654_435_761) >> 24) as u8)
        .collect();
    let mut child = mitosis(&["run", LIMIT, "-i", "--", "cat"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let sent = data.clone();
    let writer = std::thread::spawn(move || stdin.write_all(&sent));
    let output = child.wait_with_output().unwrap();
    writer.join().unwrap().unwrap();
    assert!(output.status.success());
    assert!(output.stdout == data, "got {} bytes", output.stdout.len());
}

#[test]
#[ignore = "needs /dev/kvm, a kernel, the agent and a base image"]
fn the_system_inside_is_usable() {
    let output = run_script(
        "set -e; cd $(mktemp -d); git init -q .; git config user.email a@example.com
         git config user.name a; echo hi > file; git add file; git commit -qm first
         git log --format=%s; grep -c 'localhost' /etc/hosts; echo ok > /dev/shm/x; cat /dev/shm/x
         cat /sys/class/net/lo/flags",
    );
    assert_eq!(text(&output.stderr), "");
    assert_eq!(text(&output.stdout), "first\n2\nok\n0x9\n");
}

#[test]
#[ignore = "needs /dev/kvm, a kernel, the agent and a base image"]
fn the_kernel_file_systems_are_mounted_with_care() {
    let output = run_script("cat /proc/mounts");
    let mounts = text(&output.stdout);
    for (path, flags) in [
        ("/proc", &["nosuid", "nodev", "noexec"][..]),
        ("/sys", &["nosuid", "nodev", "noexec"]),
        ("/run", &["nosuid", "nodev"]),
        ("/dev/shm", &["nosuid", "nodev"]),
        ("/dev/pts", &["nosuid", "noexec"]),
        ("/dev", &["nosuid"]),
    ] {
        let mut lines = mounts
            .lines()
            .map(|line| line.split(' ').collect::<Vec<_>>());
        let mount = lines.find(|fields| fields[1] == path);
        let mount = mount.unwrap_or_else(|| panic!("no {path} in {mounts}"));
        let options: Vec<_> = mount[3].split(',').collect();
        assert!(flags.iter().all(|flag| options.contains(flag)), "{mount:?}");
    }
}

#[test]
#[ignore = "needs /dev/kvm, a kernel, the agent and a base image"]
fn what_a_machine_writes_is_gone_with_it() {
    let written = run_script("echo mine > /etc/mark && sync && cat /etc/mark");
    assert_eq!(text(&written.stdout), "mine\n");
    let after = run_script("test -e /etc/mark");
    assert_eq!(after.status.code(), Some(1));
}

#[test]
#[ignore = "needs /dev/kvm, a kernel, the agent and a base image"]
fn failures_say_what_happened() {
    let missing = mitosis(&["run", LIMIT, "--", "no-such-program"]).output();
    let missing = missing.unwrap();
    assert_eq!(missing.status.code(), Some(125));
    assert!(text(&missing.stderr).contains("cannot run no-such-program"));

    let slow = mitosis(&["run", "--timeout=1", "--", "sleep", "60"]).output();
    let slow = slow.unwrap();
    assert_eq!(slow.status.code(), Some(125));
    assert!(text(&slow.stderr).contains("did not finish in 1 s"));

    // El padre del programa es el agente: sin él, el invitado entra en pánico.
    let crash = run_script("kill -9 $PPID; sleep 60");
    assert_eq!(crash.status.code(), Some(125));
    let stderr = String::from_utf8_lossy(&crash.stderr);
    assert!(stderr.contains("Kernel panic"), "{stderr}");
}

#[test]
#[ignore = "needs /dev/kvm, a kernel, the agent and a base image"]
fn a_named_machine_serves_several_programs_and_keeps_its_disk() {
    let machine = Named::start("shared");
    let first = machine
        .exec("shared", &["sh", "-c", "echo kept > /mark"])
        .status();
    assert!(first.unwrap().success());

    let running: Vec<Child> = (0..16)
        .map(|n| {
            let script = format!("sleep 0.2; cat /mark; echo {n}");
            let mut command = machine.exec("shared", &["sh", "-c", &script]);
            command.stdout(Stdio::piped()).spawn().unwrap()
        })
        .collect();
    for (n, child) in running.into_iter().enumerate() {
        let output = child.wait_with_output().unwrap();
        assert_eq!(text(&output.stdout), format!("kept\n{n}\n"));
    }
    let unknown = machine.exec("other", &["true"]).output().unwrap();
    assert!(text(&unknown.stderr).contains("no machine called other"));
}

#[test]
#[ignore = "needs /dev/kvm, a kernel, the agent and a base image"]
fn two_machines_from_one_image_do_not_see_each_other() {
    let (one, two) = (Named::start("one"), Named::start("two"));
    for (machine, name) in [(&one, "one"), (&two, "two")] {
        let script = format!("test ! -e /mark && echo {name} > /mark && sync");
        let status = machine.exec(name, &["sh", "-c", &script]).status();
        assert!(status.unwrap().success());
    }
    for (machine, name) in [(&one, "one"), (&two, "two")] {
        let script = "echo 3 > /proc/sys/vm/drop_caches; cat /mark";
        let output = machine.exec(name, &["sh", "-c", script]).output().unwrap();
        assert_eq!(text(&output.stdout), format!("{name}\n"));
    }
}

#[test]
#[ignore = "needs /dev/kvm, a kernel, the agent and a base image"]
fn leaving_kills_the_program_inside() {
    let machine = Named::start("orphans");
    let mut client = machine.exec("orphans", &["sleep", "4321"]).spawn().unwrap();
    let count = || {
        let script = "ps -eo args | grep -c '^sleep 4321'";
        let output = machine.exec("orphans", &["sh", "-c", script]).output();
        text(&output.unwrap().stdout).trim().to_owned()
    };
    let wait_for = |expected: &str| {
        let start = Instant::now();
        while count() != expected {
            assert!(start.elapsed() < Duration::from_secs(5), "not {expected}");
        }
    };
    wait_for("1");
    client.kill().unwrap();
    client.wait().unwrap();
    wait_for("0");
}

#[test]
#[ignore = "needs /dev/kvm, a kernel, the agent and a base image"]
fn without_systemd_it_only_runs_if_told_to_go_without_limits() {
    let nowhere = tempfile::tempdir().unwrap();
    let run = |extra: &[&str]| {
        let arguments = [&["run", LIMIT], extra, &["--", "echo", "inside"]].concat();
        mitosis(&arguments)
            .env("XDG_RUNTIME_DIR", nowhere.path())
            .env_remove("DBUS_SESSION_BUS_ADDRESS")
            .output()
            .unwrap()
    };
    let refused = run(&[]);
    assert_eq!(refused.status.code(), Some(125));
    let stderr = text(&refused.stderr);
    assert!(stderr.contains("limiting memory and CPU"), "{stderr}");
    let accepted = run(&["--no-limits"]);
    assert_eq!(text(&accepted.stdout), "inside\n");
}

#[test]
#[ignore = "needs /dev/kvm, systemd, a kernel, the agent and a base image"]
fn a_machine_can_use_all_the_memory_it_was_given() {
    let script = "mount -o remount,size=100% /dev/shm
        head -c 420M /dev/urandom > /dev/shm/x && wc -c < /dev/shm/x";
    let output = run_script(script);
    assert_eq!(
        text(&output.stdout),
        "440401920\n",
        "{}",
        text(&output.stderr)
    );
}

#[test]
#[ignore = "needs /dev/kvm, a kernel, the agent and a base image"]
fn allowing_a_domain_keeps_the_rest_closed() {
    let script = "bash -c 'exec 3<>/dev/tcp/1.1.1.1/443' 2>&1; getent ahosts example.com; echo $?";
    // Reservado para no existir nunca: con Internet o sin él da igual.
    let arguments = ["run", LIMIT, "--allow", "mitosis.invalid:443", "--"];
    let output = mitosis(&[&arguments[..], &["sh", "-c", script]].concat()).output();
    let output = output.unwrap();
    let stdout = text(&output.stdout);
    assert!(stdout.contains("Connection refused"), "{stdout}");
    assert!(stdout.ends_with("\n2\n"), "{stdout}");

    let wrong = mitosis(&["run", "--allow", "1.1.1.1:443", "--", "true"]).output();
    let wrong = wrong.unwrap();
    assert_eq!(wrong.status.code(), Some(2));
    assert!(text(&wrong.stderr).contains("not a full domain name"));
}

#[test]
#[ignore = "needs /dev/kvm, a kernel, the agent and a base image"]
fn linux_uses_all_the_cpus_it_is_given() {
    // Lo más que admite el kernel invitado, y un número que no es potencia de dos.
    for cpus in ["16", "6"] {
        let script = "nproc
            cat /sys/devices/system/cpu/cpu0/topology/package_cpus_list
            cat /sys/devices/system/cpu/cpu*/topology/thread_siblings_list | sort -n | uniq | wc -l
            for cpu in $(seq 0 $(($(nproc) - 1))); do
                taskset -c $cpu sh -c 'read -r pid rest < /proc/self/stat; set -- $rest; shift 37; echo $1' &
            done | sort -n | uniq | wc -l
            dmesg | grep -iE 'error|warn|stall|lockup|unstable|mismatch|MTRRs disabled' || true";
        let arguments = ["run", LIMIT, "--cpus", cpus, "--", "bash", "-c", script];
        let output = mitosis(&arguments).output().unwrap();
        let last = cpus.parse::<u8>().unwrap() - 1;
        assert_eq!(
            text(&output.stdout),
            format!("{cpus}\n0-{last}\n{cpus}\n{cpus}\n"),
            "{}",
            text(&output.stderr)
        );
    }
}

/// Con varias vCPU, las interrupciones de un dispositivo salen de varios hilos. Si se perdiera una, quien
/// la espera no despertaría.
#[test]
#[ignore = "needs /dev/kvm, a kernel, the agent and a base image"]
fn several_cpus_share_the_disk_without_losing_anything() {
    let script = "set -e; cd /srv
        for n in 1 2 3 4 5 6 7 8; do
            (
                head -c 8M /dev/urandom > data$n
                sha256sum < data$n > sum$n
                sync data$n
                for round in 1 2 3 4 5; do
                    dd if=data$n iflag=direct bs=4k status=none | cmp - data$n
                    dd if=data$n iflag=direct bs=64k status=none | sha256sum | cmp - sum$n
                done
                echo right
            ) &
        done
        wait";
    let arguments = ["run", LIMIT, "--cpus", "4", "--", "sh", "-c", script];
    let output = mitosis(&arguments).output().unwrap();
    assert_eq!(
        text(&output.stdout),
        "right\n".repeat(8),
        "{}",
        text(&output.stderr)
    );
}
