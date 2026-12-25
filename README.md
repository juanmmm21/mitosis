# mitosis

**A hypervisor written from scratch in Rust on top of KVM. It boots a Linux machine in about 40 ms, freezes it while it runs and makes clones in about 4 ms that share its memory and disk.**

Clones make it cheap to try the same thing several ways. `mitosis race` prepares a project once, gives the same task to several coding agents, each locked in its own clone, and tests every patch in a clean one.

![Three agents fix the same bug, each in its own clone; the three patches pass the tests and the smallest wins](docs/screenshots/race.png)

---

## What it does

- **Boots Linux directly**, without BIOS, bootloader, PCI or ACPI: an uncompressed kernel, a small static `init` and an ext4 image. From 1 to 16 virtual CPUs.
- **Freezes and clones running machines.** A frozen machine becomes a template that never changes. Its clones keep the page cache, the compiled dependencies and the programs that were running. A clone can be frozen and cloned again.
- **Locks every machine in.** Closed network by default, a process that cannot open files or sockets, and memory and CPU limits. No root needed at any point.
- **Runs agents outside and lets them work inside.** Claude Code stays on the host with its credentials, and the only tools it gets are the ones of its machine, over MCP.
- **Lets only a patch out.** The clone is thrown away; the changes are rebuilt by the host's git and judged in a fresh clone.

## Measured

On a Ryzen 7 7700X with Linux 7.0, 128 MiB machines running Debian, December 2026. Medians of 20 boots and 100 clones per run, two runs with one CPU and one with four:

| | 1 vCPU | 4 vCPUs |
| :--- | ---: | ---: |
| Boot until the first command is answered | 39–40 ms | 44 ms |
| Clone, ready to work | 3.8–4.5 ms | 4.0 ms |
| Clone until its first command is answered | 6.0–6.2 ms | 5.8 ms |
| Freeze a booted machine | 25–26 ms | 22 ms |
| Memory of each idle clone, in groups of 20 | 2.7 MiB | 3.9 MiB |

What a clone really costs is what it writes. With this repository as the project and four vCPUs, preparing the template took 13.8 s; after that, two clones at once each changed a crate, compiled it and ran its tests in 1.2 s, using about 320 MiB of memory and 101 MiB of disk apiece.

`scripts/bench.sh` and `scripts/bench-project.sh` repeat these measurements on your machine.

---

## How cloning works

1. The memory of a machine that boots is a `memfd`. To freeze it, mitosis stops the CPUs, serves what the guest had already asked of its devices, saves the state and **seals the `memfd` against writes**. The kernel refuses the seal while a writable map is left, so a bug cannot leave a template that changes.
2. A clone is a new process that maps that memory **privately**, creates a new KVM machine and restores the state. The kernel copies a page only when the clone writes to it.
3. The disk is a read-only image with layers on top. Freezing closes the current layer, and each clone starts an empty one. Memory and disk are frozen at the same instant, so the guest's page cache always matches its disk.
4. Two clones would wake up with the same random numbers, clock and identity. Before a clone counts as ready, the agent inside reseeds the kernel, sets the time and takes a new `machine-id` and `boot_id`.

```text
  repository ──> machine ──prepare──> frozen template (sealed memory + disk layers)
                                        │
                     ┌──────────────────┼──────────────────┐
                  clone 1            clone 2            clone 3      one agent each, no network
                     │                  │                  │
                  1.patch            2.patch            3.patch      all that comes out
                     │                  │                  │
                clean clone        clean clone        clean clone    original tests
                     └──────────────────┼──────────────────┘
                               the smallest that passes
```

## The cage

The guest is treated as hostile: every address, length and queue index it writes is checked, and a bad one stops the machine instead of crashing it.

![A machine without network cannot resolve a name; with --allow github.com:443 it reaches that domain and port](docs/screenshots/run.png)

- **Process.** Each machine is its own process, closed with Landlock and a seccomp allowlist before it reads anything. The files and sockets it needs arrive already open from the supervisor.
- **Network.** virtio-net, ARP, DNS and TCP are implemented in user space. `--allow crates.io:443` opens that exact name and port, never private networks or the host itself.
- **Limits.** Machines live in a systemd user scope with memory and CPU limits, and each has its own cgroup. A clone that does not fit is refused, and one that goes over is the only one killed.
- **Agent.** Before it works, Claude Code announces which tools it has. If there is any that is not mitosis's, it is stopped.
- **Fuzzing.** Six coverage-guided targets attack the devices and everything the supervisor reads from a machine.

### What it does not protect from

- A bug in KVM or in the system calls that stay allowed.
- Side channels: clones share physical memory, so do not use it to separate people who do not trust each other.
- Data leaving through a domain you allow, or another site behind the same address.
- A patch written to fool the tests. Read the winner before applying it.

---

## Getting started

You need:

- An x86_64 Linux host with read and write access to `/dev/kvm` and Landlock enabled. It has only been tested on AMD processors.
- A systemd user session, for the limits.
- Rust 1.95 or newer, Docker (only to build the kernel and the images) and git.
- [Claude Code](https://claude.com/claude-code), signed in, for `agent` and `race`.

```bash
git clone https://github.com/juanmmm21/mitosis.git && cd mitosis
rustup target add x86_64-unknown-linux-musl
cargo build --release --locked
export PATH="$PWD/target/release:$PATH"

# The first time it compiles the guest kernel and builds a Debian image. It also sets
# MITOSIS_KERNEL, MITOSIS_INIT and MITOSIS_DISK in this shell.
source scripts/guest-env.sh
mitosis run -- uname -a
```

The image comes from a Dockerfile, so any other will do. There is one with Rust:

```bash
guest/image/build.sh --context guest/rust --size 8G --output images/rust.ext4
```

To keep using it from anywhere, `scripts/install.sh` copies the executable to `~/.local/bin` and the kernel, the `init` and the Rust image (or the one you pass) to `~/.local/share/mitosis`. Their paths are written to `~/.config/mitosis/env`, to be loaded before running it:

```bash
scripts/install.sh
set -a; source ~/.config/mitosis/env; set +a
```

## Use

### Machines

```bash
mitosis run --cpus 4 --memory 1024 -- nproc          # boot, run and throw away
mitosis run --allow github.com:443 -- git ls-remote https://github.com/juanmmm21/mitosis.git

mitosis run --name box                               # stays up
mitosis exec box -- hostname                         # from another terminal
mitosis agent box "Write a script in /root that lists the ten largest files"
```

The image is never modified: what a machine writes disappears with it. `mitosis mcp box` serves `run`, `read_file`, `write_file`, `edit_file` and `search` to any MCP client.

### Races

From the folder of a Rust project with tests that fail:

```bash
MITOSIS_DISK=/path/to/mitosis/images/rust.ext4 mitosis race "Fix the bug in the parser" \
  --prepare "cargo test --no-run" --allow index.crates.io:443 --allow static.crates.io:443 \
  --test "cargo test --offline" --protect tests \
  --agents 3 --budget 0.50 --memory 2048 --output ../patches
```

- Only what is committed goes in, without its history. An ignored `.env` stays out.
- `--allow` is for preparing. The clones have no network.
- `--protect` names what an agent must not change; its patch is judged without those changes.
- `--budget` is mandatory and is split between the agents, in dollars at API prices. Claude Code checks it between turns, so the last turn can go over.
- `--output` keeps every patch, what each agent answered and what the tests said. Nothing is applied to your repository.
- Patches that pass are listed on standard output, best first: the fewest changed lines win. The exit code is 0 if there is a winner, 1 if no patch passes and 125 if something failed before.

### Is a race better than one agent?

In our test, hardly. Two real bugs from other projects went to 22 agents, each with a failing test they could run, and their patches were then checked with tests they had not seen. 20 of the 22 were right. All four races between Haiku agents had a correct winner, but the judge did not discard a single patch: the one that was wrong passed the test it could see. A race covers you when one agent comes back empty-handed; it does not make up for a weak test. That is a small sample, and [ADR 0003](docs/decisions/0003-jaula-agente-fuera-y-red-en-espacio-de-usuario.md) has the details.

---

## Inside the repository

```text
crates/
├── mt-kvm        KVM calls, guest memory, CPU state and the process cage; the only crate with unsafe
├── mt-devices    serial port, virtio-mmio, disk, vsock, and the network with its own TCP and DNS
├── mt-vm         kernel loading, CPUs, freezing and cloning
├── mt-protocol   messages between the host and the agent inside
├── mt-agent      init of the guest: runs programs, moves files, renews a clone's identity
└── mitosis       supervisor, limits, MCP server, races and command line
fuzz/             hostile inputs, in a workspace of its own
guest/            kernel configuration and the Dockerfiles of the images
docs/decisions/   why it is built this way, and every measurement (in Spanish)
```

There are no rust-vmm crates and no Firecracker or QEMU underneath: KVM provides the virtual CPU, its memory and its interrupt controllers, and the rest is in this repository. It is synchronous, with one process per machine and one thread per vCPU.

| Decision | |
| :--- | :--- |
| [0001](docs/decisions/0001-hipervisor-propio-sobre-kvm.md) | Own hypervisor on KVM, without root or rust-vmm |
| [0002](docs/decisions/0002-clonado-por-memoria-sellada-y-capas.md) | Cloning by sealing memory and stacking disk layers |
| [0003](docs/decisions/0003-jaula-agente-fuera-y-red-en-espacio-de-usuario.md) | The cage, the network, the races and how patches are judged |
| [0004](docs/decisions/0004-topes-de-memoria-y-cpu-por-familia.md) | Memory and CPU limits per family of machines |

## Development

```bash
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace      # no KVM needed
scripts/kvm-test.sh         # real machines
scripts/fuzz.sh 60          # hostile inputs, 60 s
```

CI runs them too, with real machines, except the test that needs Claude Code installed.

## Troubleshooting

- **`no access to /dev/kvm`**: turn on virtualization in the firmware, and add your user to the group that owns the device (usually `kvm`).
- **It cannot set the limits**: there is no systemd user session, as in some containers. `mitosis run --no-limits` works without them; `race` needs them.
- **A clone runs out of memory while compiling**: more CPUs compile more at once and use more memory. Raise `--memory`, and `--room` if you had set it.
- **The linker dies with `Bus error`**: the machine's disk is full. Build the image again with a larger `--size`; it only takes what it holds.
- **`the test command cannot run`**: the image lacks that program. Build one with what the project needs and pass it with `--disk`.

## License

[MIT](LICENSE)
