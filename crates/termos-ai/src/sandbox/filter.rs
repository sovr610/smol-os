// SPDX-License-Identifier: GPL-3.0-or-later
//! The filter for system calls (seccomp, D-167): what a program in the
//! sandbox cannot ask the Linux kernel for.
//!
//! bubblewrap and Landlock decide about files and the network. Some calls go
//! past them: one types into the user's terminal, one reads the kernel's
//! keyring, some reach parts of the kernel in which many faults were found.
//! The helper has these refused last, just before it becomes the program.
//!
//! A list of what is refused, and every number after [`LAST`] is one the
//! kernel "does not have": a new call stays shut until somebody looked at it,
//! and programs go on as on an older kernel.
//!
//! The filter is a program for the kernel's packet filter, made here by hand:
//! the crate that makes them knows one answer for each filter, and ends every
//! 32-bit program. [`program`] is a pure function, so the tests run all three
//! tables on any computer.

/// What runs behind the filter.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Form {
    /// A command, a check, a plugin: no sandbox of its own inside.
    Command,
    /// An agent CLI ([`super::around`]), which makes sandboxes for its
    /// commands: namespaces and mounts stay.
    Cli,
}

/// The processors there is a list for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Machine {
    X86_64,
    Aarch64,
}

/// The highest number that is let through, on every processor (they are the
/// same everywhere since 424). 472 is `fchroot`, which can work without
/// rights.
///
/// **When kernels grow:** compare `arch/x86/entry/syscalls/syscall_64.tbl`,
/// `syscall_32.tbl` and `scripts/syscall.tbl` with those of Linux **v7.4**,
/// decide about each new line, give it a row below or not, and only then
/// raise this number and the version here. Look in `uapi/linux/sched.h` for
/// new flags of `clone` and `unshare`, too.
const LAST: u32 = 471;

// Linux's numbers, not this system's: the tests run on macOS and Windows,
// which count otherwise.
const EPERM: u32 = 1;
const ENOSYS: u32 = 38;
const EPROTONOSUPPORT: u32 = 93;
const EAFNOSUPPORT: u32 = 97;

/// What happens to a call.
#[derive(Clone, Copy, Debug)]
enum Rule {
    /// Refused with this error.
    No(u32),
    /// `ioctl`: not the two that type and paste into a terminal.
    Terminal,
    /// `socket`, `socketpair`: only the kinds that ordinary programs use.
    Socket,
    /// `socketcall`: what kind of socket it asks for is behind a pointer, so
    /// it can make none.
    SocketCall,
    /// `unshare`: only what is no namespace.
    Unshare,
    /// `clone`: no new namespace.
    Clone,
}

/// A call and its numbers.
struct Call {
    /// For who reads the table, and for the tests.
    #[cfg_attr(not(test), allow(dead_code))]
    name: &'static str,
    x86_64: Option<u32>,
    /// 32-bit programs on x86_64. A 64-bit program can ask this way, too.
    i386: Option<u32>,
    aarch64: Option<u32>,
    rule: Rule,
}

/// `-`: the call is not there.
macro_rules! number {
    (-) => {
        None
    };
    ($n:literal) => {
        Some($n)
    };
}

macro_rules! calls {
    ($($name:ident $x:tt $i:tt $a:tt $rule:expr;)*) => {
        &[$(Call {
            name: stringify!($name),
            x86_64: number!($x),
            i386: number!($i),
            aarch64: number!($a),
            rule: $rule,
        }),*]
    };
}

/// Refused in both forms. The columns: x86_64, i386, aarch64.
///
/// Left out on purpose, as developers need them: `ptrace` and its kin
/// (debuggers, LeakSanitizer), `personality` (gdb), `seccomp` (sandboxes
/// inside).
const EVERYWHERE: &[Call] = calls! {
    // Large and young parts of the kernel, behind many of the known ways out
    // of a sandbox.
    io_uring_setup      425 425 425 Rule::No(EPERM);
    io_uring_enter      426 426 426 Rule::No(EPERM);
    io_uring_register   427 427 427 Rule::No(EPERM);
    userfaultfd         323 374 282 Rule::No(EPERM);
    bpf                 321 357 280 Rule::No(EPERM);
    perf_event_open     298 336 241 Rule::No(EPERM);
    // The kernel's keyring is in no namespace: it is the user's.
    add_key             248 286 217 Rule::No(EPERM);
    request_key         249 287 218 Rule::No(EPERM);
    keyctl              250 288 219 Rule::No(EPERM);
    // Only root may do these. TermOS can run as root, and without bubblewrap
    // a command then keeps root's rights.
    init_module         175 128 105 Rule::No(EPERM);
    finit_module        313 350 273 Rule::No(EPERM);
    delete_module       176 129 106 Rule::No(EPERM);
    kexec_load          246 283 104 Rule::No(EPERM);
    kexec_file_load     320   - 294 Rule::No(EPERM);
    reboot              169  88 142 Rule::No(EPERM);
    swapon              167  87 224 Rule::No(EPERM);
    swapoff             168 115 225 Rule::No(EPERM);
    acct                163  51  89 Rule::No(EPERM);
    syslog              103 103 116 Rule::No(EPERM);
    open_by_handle_at   304 342 265 Rule::No(EPERM);
    settimeofday        164  79 170 Rule::No(EPERM);
    clock_settime       227 264 112 Rule::No(EPERM);
    clock_settime64       - 404   - Rule::No(EPERM);
    stime                 -  25   - Rule::No(EPERM);
    // They read the clock's settings, too, but which of both is behind a
    // pointer. Only programs that keep the time ask.
    adjtimex            159 124 171 Rule::No(EPERM);
    clock_adjtime       305 343 266 Rule::No(EPERM);
    clock_adjtime64       - 405   - Rule::No(EPERM);
    iopl                172 110   - Rule::No(EPERM);
    ioperm              173 101   - Rule::No(EPERM);
    modify_ldt          154 123   - Rule::No(EPERM);
    ioctl                16  54  29 Rule::Terminal;
    socket               41 359 198 Rule::Socket;
    socketpair           53 360 199 Rule::Socket;
    socketcall            - 102   - Rule::SocketCall;
};

/// Refused for a [`Form::Command`] besides: namespaces and mounts, with
/// which a program gets at parts of the kernel that are root's otherwise.
const NAMESPACES: &[Call] = calls! {
    mount               165  21  40 Rule::No(EPERM);
    umount                -  22   - Rule::No(EPERM);
    umount2             166  52  39 Rule::No(EPERM);
    pivot_root          155 217  41 Rule::No(EPERM);
    setns               308 346 268 Rule::No(EPERM);
    open_tree           428 428 428 Rule::No(EPERM);
    move_mount          429 429 429 Rule::No(EPERM);
    fsopen              430 430 430 Rule::No(EPERM);
    fsconfig            431 431 431 Rule::No(EPERM);
    fsmount             432 432 432 Rule::No(EPERM);
    fspick              433 433 433 Rule::No(EPERM);
    mount_setattr       442 442 442 Rule::No(EPERM);
    open_tree_attr      467 467 467 Rule::No(EPERM);
    unshare             272 310  97 Rule::Unshare;
    clone                56 120 220 Rule::Clone;
    // Its flags are behind a pointer. With this answer the C libraries and
    // languages take `clone`.
    clone3              435 435 435 Rule::No(ENOSYS);
};

/// `CLONE_VM`, `FS`, `FILES`, `SIGHAND`, `THREAD`, `SYSVSEM`: what `unshare`
/// takes that makes no namespace. The rest is refused, also what a later
/// kernel adds: Linux 7.4 has one with another name that makes one, too.
const UNSHARE_HARMLESS: u32 = 0x0005_0f00;

/// `CLONE_NEWNS`, `CGROUP`, `UTS`, `IPC`, `USER`, `PID`, `NET`. The other bits
/// belong to ordinary threads and programs, so these are named here.
const CLONE_NAMESPACES: u32 = 0x7e02_0000;

/// One instruction (`struct sock_filter`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Insn {
    code: u16,
    /// How many to skip when it is so, and when not.
    jt: u8,
    jf: u8,
    k: u32,
}

// The kernel remembers calls that are always allowed. It finds these out by
// itself, but knows only the instructions here.
const LOAD: u16 = 0x20;
const AND: u16 = 0x54;
const JUMP: u16 = 0x05;
const JUMP_EQUAL: u16 = 0x15;
const JUMP_GREATER: u16 = 0x25;
const JUMP_ANY_BIT: u16 = 0x45;
const RETURN: u16 = 0x06;

/// `SECCOMP_RET_…`
const ALLOW: u32 = 0x7fff_0000;
const ERRNO: u32 = 0x0005_0000;
const KILL: u32 = 0x8000_0000;

/// `AUDIT_ARCH_…`
const X86_64: u32 = 0xc000_003e;
const I386: u32 = 0x4000_0003;
const AARCH64: u32 = 0xc000_00b7;

/// Where things are in `struct seccomp_data`.
const NUMBER: u32 = 0;
const ARCH: u32 = 4;

/// The lower half of argument `n`, on the little-endian processors here. The
/// kernel reads no more of the ones that decide: they are 32 bits wide, but
/// for [`Rule::Unshare`]'s.
const fn argument(n: u32) -> u32 {
    16 + 8 * n
}

const fn plain(code: u16, k: u32) -> Insn {
    let (jt, jf) = (0, 0);
    Insn { code, jt, jf, k }
}

const fn load(at: u32) -> Insn {
    plain(LOAD, at)
}

const fn end(answer: u32) -> Insn {
    plain(RETURN, answer)
}

const fn refuse(errno: u32) -> Insn {
    end(ERRNO | errno)
}

/// Skips `jt` when the loaded value is `k`, else `jf`.
const fn is(k: u32, jt: u8, jf: u8) -> Insn {
    let code = JUMP_EQUAL;
    Insn { code, jt, jf, k }
}

/// Skips `jt` when the loaded value is above `k`, else `jf`.
const fn greater(k: u32, jt: u8, jf: u8) -> Insn {
    let code = JUMP_GREATER;
    Insn { code, jt, jf, k }
}

/// Skips `jt` when the loaded value has one of the bits, else `jf`.
const fn has(k: u32, jt: u8, jf: u8) -> Insn {
    let code = JUMP_ANY_BIT;
    Insn { code, jt, jf, k }
}

/// How far a conditional jump goes to be past `block`.
fn length(block: &[Insn]) -> u8 {
    u8::try_from(block.len()).expect("a block is short")
}

/// Argument `n` is one of `values`, or the call is refused.
fn only(n: u32, values: &[u32], errno: u32) -> Vec<Insn> {
    let mut out = vec![load(argument(n))];
    let past = 1..=values.len();
    out.extend(
        values
            .iter()
            .zip(past.rev())
            .map(|(v, past)| is(*v, u8::try_from(past).expect("a block is short"), 0)),
    );
    out.extend([refuse(errno), end(ALLOW)]);
    out
}

/// What decides about one call. Each way through ends with an answer.
fn block(rule: Rule) -> Vec<Insn> {
    match rule {
        Rule::No(errno) => vec![refuse(errno)],
        Rule::Terminal => vec![
            load(argument(1)),
            is(0x5412, 1, 0), // TIOCSTI: types a character
            is(0x541c, 0, 1), // TIOCLINUX: pastes, on a console
            refuse(EPERM),
            end(ALLOW),
        ],
        Rule::Socket => {
            // Routes and addresses, lists of sockets, devices that come and
            // go, and the generic kind. Not the firewall's. (Not EPERM: sudo
            // and PAM take this as a kernel without audit.)
            let netlink = only(2, &[0, 4, 15, 16], EPROTONOSUPPORT);
            // The usual one of its type, ICMP, TCP, UDP, ICMPv6, MPTCP. SCTP,
            // SMC and L2TP are large and rare, as are the families below.
            let mut internet = vec![
                load(argument(1)),
                plain(AND, 0xf),
                // Up to SOCK_RAW. SOCK_PACKET is raw frames (AF_PACKET) under
                // an old name.
                greater(3, 0, 1),
                refuse(EPROTONOSUPPORT),
            ];
            internet.extend(only(2, &[0, 1, 6, 17, 58, 262], EPROTONOSUPPORT));
            let mut out = vec![
                load(argument(0)),
                is(1, 0, 1), // AF_UNIX
                end(ALLOW),
                is(16, 0, length(&netlink)), // AF_NETLINK
            ];
            out.extend(netlink);
            out.extend([
                is(2, 1, 0),                  // AF_INET
                is(10, 0, length(&internet)), // AF_INET6
            ]);
            out.extend(internet);
            out.push(refuse(EAFNOSUPPORT));
            out
        }
        Rule::SocketCall => vec![
            load(argument(0)),
            is(1, 1, 0), // socket
            is(8, 0, 1), // socketpair
            refuse(EPERM),
            end(ALLOW),
        ],
        Rule::Unshare => vec![
            load(argument(0)),
            has(!UNSHARE_HARMLESS, 2, 0),
            // The kernel knows no flags in the upper half yet.
            load(argument(0) + 4),
            is(0, 1, 0),
            refuse(EPERM),
            end(ALLOW),
        ],
        Rule::Clone => vec![
            load(argument(0)),
            has(CLONE_NAMESPACES, 0, 1),
            refuse(EPERM),
            end(ALLOW),
        ],
    }
}

/// What decides about the calls of one processor, numbered by `number`.
fn table(form: Form, number: fn(&Call) -> Option<u32>) -> Vec<Insn> {
    let mut out = vec![
        load(NUMBER),
        // A debugger that skips a call writes this number.
        is(u32::MAX, 0, 1),
        end(ALLOW),
        greater(LAST, 0, 1),
        refuse(ENOSYS),
    ];
    let more = match form {
        Form::Command => NAMESPACES,
        Form::Cli => &[],
    };
    for call in EVERYWHERE.iter().chain(more) {
        if let Some(n) = number(call) {
            let block = block(call.rule);
            out.push(is(n, 0, length(&block)));
            out.extend(block);
        }
    }
    out.push(end(ALLOW));
    out
}

/// The filter for `machine`. Programs of any other processor (the kernel says
/// which one a call is for) are ended: their numbers mean something else.
fn program(machine: Machine, form: Form) -> Vec<Insn> {
    let mut out = vec![load(ARCH)];
    match machine {
        Machine::X86_64 => {
            let native = table(form, |c| c.x86_64);
            let to_i386 = u32::try_from(native.len()).expect("a table is short");
            out.extend([
                is(X86_64, 3, 0),
                is(I386, 1, 0),
                end(KILL),
                // The conditional jumps reach 255 instructions at most.
                plain(JUMP, to_i386),
            ]);
            out.extend(native);
            out.extend(table(form, |c| c.i386));
        }
        Machine::Aarch64 => {
            // 32-bit ARM has numbers of its own and private calls far above
            // [`LAST`], and nothing here can try them.
            out.extend([is(AARCH64, 1, 0), end(KILL)]);
            out.extend(table(form, |c| c.aarch64));
        }
    }
    out
}

/// Puts this thread, and all it starts, behind the filter for good. `Err`: why
/// it is not there, in words.
pub(super) fn limit(form: Form) -> Result<(), String> {
    let machine = if cfg!(target_endian = "big") {
        None
    } else if cfg!(target_arch = "x86_64") {
        Some(Machine::X86_64)
    } else if cfg!(target_arch = "aarch64") {
        Some(Machine::Aarch64)
    } else {
        None
    };
    let machine = machine.ok_or("TermOS has no list for this processor")?;
    install(&program(machine, form))
}

#[cfg(target_os = "linux")]
fn install(program: &[Insn]) -> Result<(), String> {
    let mut code: Vec<libc::sock_filter> = program
        .iter()
        .map(|i| libc::sock_filter {
            code: i.code,
            jt: i.jt,
            jf: i.jf,
            k: i.k,
        })
        .collect();
    let program = libc::sock_fprog {
        len: u16::try_from(code.len()).map_err(|_| "the filter is too long")?,
        filter: code.as_mut_ptr(),
    };
    // Without `SPEC_ALLOW`, kernels before 5.16 make everything behind a
    // filter slower, against a fault of the processor. Before 4.17 they do not
    // know it.
    let error = match ask(&program, libc::SECCOMP_FILTER_FLAG_SPEC_ALLOW) {
        Err(e) if e.raw_os_error() == Some(libc::EINVAL) => ask(&program, 0),
        said => said,
    };
    error.map_err(|e| match e.raw_os_error() {
        Some(libc::ENOSYS | libc::EINVAL) => "this kernel has no seccomp filters".to_owned(),
        _ => format!("the kernel refuses the filter: {e}"),
    })
}

/// The call itself. No crate here has it: rustix can only switch the mode on,
/// without a filter.
#[cfg(target_os = "linux")]
#[allow(unsafe_code)]
fn ask(program: &libc::sock_fprog, flags: libc::c_ulong) -> std::io::Result<()> {
    let checked = |r: libc::c_long| match r {
        0 => Ok(()),
        _ => Err(std::io::Error::last_os_error()),
    };
    // The kernel reads whole registers.
    let (yes, no): (libc::c_ulong, libc::c_ulong) = (1, 0);
    // SAFETY: takes numbers only. It keeps programs from gaining rights when
    // they start, without which the kernel takes no filter from a user.
    checked(unsafe { libc::prctl(libc::PR_SET_NO_NEW_PRIVS, yes, no, no, no) }.into())?;
    // SAFETY: `program` points to `len` instructions, which live until the
    // call is over; the kernel only reads them, and takes a copy.
    checked(unsafe {
        libc::syscall(
            libc::SYS_seccomp,
            libc::SECCOMP_SET_MODE_FILTER,
            flags,
            std::ptr::from_ref(program),
        )
    })
}

#[cfg(not(target_os = "linux"))]
fn install(_program: &[Insn]) -> Result<(), String> {
    Err("this system has no such filter".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    const ENDS: u32 = KILL;
    const NOT_PERMITTED: u32 = ERRNO | EPERM;
    const NOT_THERE: u32 = ERRNO | ENOSYS;
    const FORMS: [Form; 2] = [Form::Command, Form::Cli];

    /// The processor of the filter, the one a call is for, and its column.
    type Table = (Machine, u32, fn(&Call) -> Option<u32>);
    const TABLES: [Table; 3] = [
        (Machine::X86_64, X86_64, |c| c.x86_64),
        (Machine::X86_64, I386, |c| c.i386),
        (Machine::Aarch64, AARCH64, |c| c.aarch64),
    ];

    /// What the kernel's interpreter does with the instructions used here.
    /// Panics on what the kernel would refuse to load.
    fn answer(program: &[Insn], arch: u32, nr: u32, args: [u64; 6]) -> u32 {
        let mut data = vec![nr, arch, 0, 0];
        for a in args {
            data.extend([a as u32, (a >> 32) as u32]);
        }
        let (mut at, mut loaded) = (0, 0u32);
        loop {
            let i = program.get(at).expect("ran out of the program");
            at += 1;
            let jump = |yes: bool| usize::from(if yes { i.jt } else { i.jf });
            match i.code {
                LOAD => {
                    assert_eq!(i.k % 4, 0);
                    loaded = data[i.k as usize / 4];
                }
                AND => loaded &= i.k,
                JUMP => at += i.k as usize,
                JUMP_EQUAL => at += jump(loaded == i.k),
                JUMP_GREATER => at += jump(loaded > i.k),
                JUMP_ANY_BIT => at += jump(loaded & i.k != 0),
                RETURN => return i.k,
                other => panic!("unknown instruction {other:#x}"),
            }
        }
    }

    fn number(name: &str, column: fn(&Call) -> Option<u32>) -> Option<u32> {
        let all = EVERYWHERE.iter().chain(NAMESPACES);
        column(all.clone().find(|c| c.name == name).expect(name))
    }

    /// `name` with these arguments, on every processor that has it.
    fn all(form: Form, name: &str, args: &[u64], want: u32) {
        let mut six = [0; 6];
        six[..args.len()].copy_from_slice(args);
        for (machine, arch, column) in TABLES {
            if let Some(nr) = number(name, column) {
                let got = answer(&program(machine, form), arch, nr, six);
                assert_eq!(got, want, "{form:?} {arch:#x} {name} {args:#x?}: {got:#x}");
            }
        }
    }

    #[test]
    fn each_call_gets_its_answer() {
        // Written out: a row that is lost from the table is lost here, too.
        let everywhere = "io_uring_setup io_uring_enter io_uring_register userfaultfd bpf \
            perf_event_open add_key request_key keyctl init_module finit_module delete_module \
            kexec_load kexec_file_load reboot swapon swapoff acct syslog open_by_handle_at \
            settimeofday clock_settime clock_settime64 stime adjtimex clock_adjtime \
            clock_adjtime64 iopl ioperm modify_ldt";
        let namespaces = "mount umount umount2 pivot_root setns open_tree move_mount fsopen \
            fsconfig fsmount fspick mount_setattr open_tree_attr";
        for name in everywhere.split_whitespace() {
            for form in FORMS {
                all(form, name, &[], NOT_PERMITTED);
            }
        }
        for name in namespaces.split_whitespace() {
            all(Form::Command, name, &[], NOT_PERMITTED);
            all(Form::Cli, name, &[], ALLOW);
        }
        all(Form::Command, "clone3", &[], NOT_THERE);
        all(Form::Cli, "clone3", &[], ALLOW);
        // read, execve, ptrace, seccomp, personality.
        for (n, numbers) in [
            [0, 59, 101, 317, 135],
            [3, 11, 26, 354, 136],
            [63, 221, 117, 277, 92],
        ]
        .into_iter()
        .enumerate()
        {
            let (machine, arch, _) = TABLES[n];
            for (nr, form) in numbers.into_iter().flat_map(|n| FORMS.map(|f| (n, f))) {
                assert_eq!(answer(&program(machine, form), arch, nr, [0; 6]), ALLOW);
            }
        }
    }

    #[test]
    fn arguments_decide() {
        // The kernel does not look at the upper half of these.
        const HIGH: u64 = 1 << 32;
        for form in FORMS {
            for (request, want) in [
                (0x5412, NOT_PERMITTED),
                (0x5412 | HIGH, NOT_PERMITTED),
                (0x541c, NOT_PERMITTED),
                (0x5401, ALLOW), // TCGETS
                (0x5413, ALLOW), // TIOCGWINSZ
            ] {
                all(form, "ioctl", &[0, request], want);
            }
            const STREAM: u64 = 1;
            const RAW: u64 = 3;
            const PACKET: u64 = 10;
            const CLOEXEC: u64 = 0o200_0000;
            let family = ERRNO | EAFNOSUPPORT;
            let protocol = ERRNO | EPROTONOSUPPORT;
            for (args, want) in [
                ([1, STREAM, 0], ALLOW),
                ([2, STREAM | CLOEXEC, 6], ALLOW),
                ([2, 2, 17], ALLOW),
                ([2, STREAM, 262], ALLOW), // MPTCP
                ([10, STREAM, 6], ALLOW),
                ([2, 2, 1], ALLOW),   // ping
                ([10, 2, 58], ALLOW), // the same for IPv6
                ([2, PACKET, 0x300], protocol),
                ([2, PACKET | CLOEXEC, 0x300], protocol),
                ([2 | HIGH, PACKET | HIGH, 0x300], protocol),
                ([2, STREAM, 132], protocol),  // SCTP
                ([10, 5, 0], protocol),        // SCTP without its name
                ([2, STREAM, 256], protocol),  // SMC, which is AF_SMC, too
                ([2, 6, 33], protocol),        // DCCP
                ([2, 2, 115], protocol),       // L2TP
                ([17, RAW, 0x300], family),    // AF_PACKET
                ([38, 5, 0], family),          // AF_ALG
                ([38 | HIGH, 5, 0], family),   //
                ([40, STREAM, 0], family),     // AF_VSOCK
                ([31, 5, 0], family),          // AF_BLUETOOTH
                ([0, STREAM, 0], family),      // AF_UNSPEC
                ([0xffff_ffff, 0, 0], family), //
                ([16, RAW, 0], ALLOW),
                ([16, RAW, 4], ALLOW),
                ([16, RAW, 15], ALLOW),
                ([16, RAW, 16], ALLOW),
                ([16, RAW, 6], protocol),  // XFRM
                ([16, RAW, 9], protocol),  // audit
                ([16, RAW, 12], protocol), // netfilter
                ([16, RAW, 12 | HIGH], protocol),
            ] {
                all(form, "socket", &args, want);
                all(form, "socketpair", &args, want);
            }
            for (call, want) in [(1, NOT_PERMITTED), (8, NOT_PERMITTED), (3, ALLOW)] {
                all(form, "socketcall", &[call], want);
            }
        }
        for (flags, want) in [
            (0, ALLOW),
            (0x200, ALLOW), // CLONE_FS
            (0x400, ALLOW), // CLONE_FILES
            (0x2_0000, NOT_PERMITTED),
            (0x1000_0000, NOT_PERMITTED),
            (0x80, NOT_PERMITTED),      // CLONE_NEWTIME
            (0x10_0000, NOT_PERMITTED), // UNSHARE_EMPTY_MNTNS
            (HIGH, NOT_PERMITTED),
        ] {
            all(Form::Command, "unshare", &[flags], want);
            all(Form::Cli, "unshare", &[flags], ALLOW);
        }
        for (flags, want) in [
            (0x3d_0f00, ALLOW),        // a thread
            (0x4111, ALLOW),           // vfork, SIGCHLD
            (0x0120_0011, ALLOW),      // fork
            (0x2_0011, NOT_PERMITTED), // NEWNS
            (0x0200_0011, NOT_PERMITTED),
            (0x0400_0011, NOT_PERMITTED),
            (0x0800_0011, NOT_PERMITTED),
            (0x1000_0011, NOT_PERMITTED),
            (0x2000_0011, NOT_PERMITTED),
            (0x4000_0011, NOT_PERMITTED),
        ] {
            all(Form::Command, "clone", &[flags], want);
            all(Form::Cli, "clone", &[flags], ALLOW);
        }
    }

    /// The kernel's own interpreter against the one above, for each number of
    /// this processor. Nothing is really asked for: a filter below ours answers
    /// what ours lets through.
    #[cfg(all(
        target_os = "linux",
        any(target_arch = "x86_64", target_arch = "aarch64")
    ))]
    #[test]
    #[allow(unsafe_code)]
    fn the_kernel_says_the_same() {
        const LET_THROUGH: u32 = ERRNO | 999;
        // In the sixth argument, which no call of the test's own has.
        const MINE: u32 = 0x7e57_ca11;
        let below = [
            load(argument(5)),
            is(MINE, 0, 1),
            end(LET_THROUGH),
            end(ALLOW),
        ];
        let ask = |nr: libc::c_long, [a, b, c]: [u64; 3]| {
            // SAFETY: with `MINE` one of the two filters answers, and the
            // kernel does nothing with the numbers.
            let r = unsafe { libc::syscall(nr, a, b, c, 0u64, 0u64, u64::from(MINE)) };
            let error = std::io::Error::last_os_error().raw_os_error();
            // `MINE` stays in its register, where the C library's own calls
            // do not clear it.
            // SAFETY: `getpid` takes no arguments.
            unsafe { libc::syscall(libc::SYS_getpid, 0u64, 0u64, 0u64, 0u64, 0u64, 0u64) };
            let error = error.filter(|_| r == -1);
            error.map(|e| ERRNO | e.unsigned_abs())
        };
        let (machine, arch, _) = TABLES[if cfg!(target_arch = "x86_64") { 0 } else { 2 }];
        for form in FORMS {
            // Filters belong to a thread, and end with it.
            let run = move || {
                if let Err(e) = install(&below).and_then(|()| limit(form)) {
                    assert!(std::env::var_os("TERMOS_REQUIRE_SANDBOX").is_none(), "{e}");
                    eprintln!("SKIPPED: {e}");
                    return;
                }
                // Before asking for anything that does something.
                assert_eq!(ask(libc::SYS_getpid, [0; 3]), Some(LET_THROUGH));
                let program = program(machine, form);
                let high = 1 << 32;
                let args = [
                    [0, 0, 0],
                    [1, 1, 0],
                    [2, 1, 6],
                    [2, 1, 132],
                    [2, 10, 0x300],
                    [10 | high, 3, 58 | high],
                    [16, 3, 12],
                    [16, 3, 15],
                    [40, 1, 0],
                    [0x1000_0000, 0x5412, 0],
                    [0x3d_0f00, 0x5412 | high, 0],
                    [0x200 | high, 0x541c, 0],
                    [u64::MAX; 3],
                ];
                let more = [
                    0x4000_0000,
                    0x4000_0010,
                    0x4000_0029,
                    u32::MAX - 1,
                    u32::MAX,
                ];
                // The kernel asks no filter about these two of x86_64's: only its
                // own probes use them, and end every other program.
                let probes = |nr: &u32| arch == X86_64 && [335, 336].contains(nr);
                for nr in (0..600).chain(more).filter(|nr| !probes(nr)) {
                    for [a, b, c] in args {
                        let want = match answer(&program, arch, nr, [a, b, c, 0, 0, MINE.into()]) {
                            ALLOW => LET_THROUGH,
                            other => other,
                        };
                        let got = ask(nr as libc::c_long, [a, b, c]);
                        assert_eq!(got, Some(want), "{form:?} {nr} {a:#x} {b:#x} {c:#x}");
                    }
                }
            };
            std::thread::spawn(run).join().expect("the same");
        }
    }

    #[test]
    fn what_nobody_looked_at_is_not_there() {
        for (machine, arch, _) in TABLES {
            for form in FORMS {
                let p = program(machine, form);
                // `fchroot`, the next one, x32's own and x32's getpid.
                for nr in [472, 473, 512, 547, 0x4000_0027, u32::MAX - 1] {
                    assert_eq!(answer(&p, arch, nr, [0; 6]), NOT_THERE, "{nr}");
                }
                assert_eq!(answer(&p, arch, 471, [0; 6]), ALLOW);
                assert_eq!(answer(&p, arch, u32::MAX, [0; 6]), ALLOW);
            }
        }
    }

    #[test]
    fn another_processor_ends_the_program() {
        const ARM: u32 = 0x4000_0028;
        const AARCH64_BIG: u32 = 0x8000_00b7;
        for form in FORMS {
            for (machine, others) in [
                (Machine::X86_64, [AARCH64, ARM, 0]),
                (Machine::Aarch64, [ARM, I386, AARCH64_BIG]),
            ] {
                for arch in others {
                    // Its getpid, whatever that is here.
                    let p = program(machine, form);
                    assert_eq!(answer(&p, arch, 20, [0; 6]), ENDS, "{arch:#x}");
                }
            }
        }
    }

    /// The kernel takes 4096 instructions at most.
    #[test]
    fn the_filter_is_short() {
        for (machine, ..) in TABLES {
            for form in FORMS {
                assert!(program(machine, form).len() < 400);
            }
        }
    }

    proptest! {
        /// An agent CLI may all that a command may. And whatever is asked, the
        /// filter ends with one of these answers.
        #[test]
        fn the_cli_form_refuses_nothing_more(
            table in 0..TABLES.len(),
            other in proptest::option::weighted(0.1, any::<u32>()),
            nr in prop_oneof![0u32..600, any::<u32>()],
            args in any::<[u64; 6]>(),
            small in any::<[u8; 3]>(),
        ) {
            let (machine, arch, _) = TABLES[table];
            let arch = other.unwrap_or(arch);
            let mut args = args;
            // Half of them small, as the real ones are.
            if small[0] % 2 == 0 {
                args[..3].copy_from_slice(&small.map(|b| u64::from(b % 48)));
            }
            let command = answer(&program(machine, Form::Command), arch, nr, args);
            let cli = answer(&program(machine, Form::Cli), arch, nr, args);
            prop_assert!(command != ALLOW || cli == ALLOW);
            let known = [
                ALLOW, KILL, NOT_PERMITTED, NOT_THERE,
                ERRNO | EAFNOSUPPORT, ERRNO | EPROTONOSUPPORT,
            ];
            prop_assert!(known.contains(&command) && known.contains(&cli));
        }
    }

    /// The column of this computer against the numbers the C library has.
    #[cfg(all(
        target_os = "linux",
        target_env = "gnu",
        any(target_arch = "x86_64", target_arch = "aarch64")
    ))]
    #[test]
    fn numbers_are_the_systems() {
        macro_rules! same {
            ($($name:ident)*) => {{
                $(
                    let column: fn(&Call) -> Option<u32> = if cfg!(target_arch = "x86_64") {
                        |c| c.x86_64
                    } else {
                        |c| c.aarch64
                    };
                    let name = stringify!($name).trim_start_matches("SYS_");
                    let ours = number(name, column).map(libc::c_long::from);
                    assert_eq!(ours, Some(libc::$name), "{name}");
                )*
                [$(stringify!($name)),*].len()
            }};
        }
        let both = same!(
            SYS_io_uring_setup SYS_io_uring_enter SYS_io_uring_register SYS_userfaultfd SYS_bpf
            SYS_perf_event_open SYS_add_key SYS_request_key SYS_keyctl SYS_init_module
            SYS_finit_module SYS_delete_module SYS_kexec_load SYS_kexec_file_load SYS_reboot
            SYS_swapon SYS_swapoff SYS_acct SYS_syslog SYS_open_by_handle_at SYS_settimeofday
            SYS_clock_settime SYS_adjtimex SYS_clock_adjtime SYS_ioctl SYS_socket SYS_socketpair SYS_mount SYS_umount2
            SYS_pivot_root SYS_setns SYS_open_tree SYS_move_mount SYS_fsopen SYS_fsconfig
            SYS_fsmount SYS_fspick SYS_mount_setattr SYS_unshare SYS_clone SYS_clone3
        );
        #[cfg(target_arch = "x86_64")]
        let more = same!(SYS_iopl SYS_ioperm SYS_modify_ldt);
        #[cfg(target_arch = "aarch64")]
        let more = 0;
        // All but `open_tree_attr`, which the library does not name yet, and
        // those only 32-bit programs have.
        let native = |c: &&Call| match cfg!(target_arch = "x86_64") {
            true => c.x86_64.is_some(),
            false => c.aarch64.is_some(),
        };
        let all = EVERYWHERE.iter().chain(NAMESPACES).filter(native).count();
        assert_eq!(all, both + more + 1);
    }
}
