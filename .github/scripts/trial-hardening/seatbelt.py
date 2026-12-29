# SPDX-License-Identifier: GPL-3.0-or-later
"""The Seatbelt rules that the design of M12d wants for a command on macOS.

Everything is refused that is not named. One rule is one string, so that the
trial can leave out one that this macOS does not know and say which. Paths go
in as parameters (`-D`): a string of more than 1,025 bytes makes the rules
invalid. The later rule wins, so what must hold comes last.

What programs need beside files comes from the rules of Codex 0.180.0
(`seatbelt_base_policy.sbpl`) and Anthropic's sandbox-runtime 0.0.84.
"""

import json
import os
import unicodedata

NETWORKS = ("none", "local", "local-any", "full")

SYSCTLS = """
hw.activecpu hw.busfrequency_compat hw.byteorder hw.cacheconfig
hw.cachelinesize_compat hw.cpufamily hw.cpufrequency hw.cpufrequency_compat
hw.cputype hw.l1dcachesize_compat hw.l1icachesize_compat hw.l2cachesize_compat
hw.l3cachesize_compat hw.logicalcpu hw.logicalcpu_max hw.machine hw.memsize
hw.model hw.ncpu hw.nperflevels hw.packages hw.pagesize hw.pagesize_compat
hw.physicalcpu hw.physicalcpu_max hw.tbfrequency_compat hw.vectorunit
kern.argmax kern.hostname kern.maxfilesperproc kern.maxproc kern.ngroups
kern.osproductversion kern.osrelease kern.ostype kern.osvariant_status
kern.osversion kern.secure_kernel kern.sysv.semmns kern.usrstack64 kern.version
machdep.cpu.brand_string sysctl.proc_cputype vm.loadavg
""".split()

SYSCTL_PREFIXES = """
hw.optional.arm hw.perflevel kern.proc.pgrp. kern.proc.pid. net.routetable.
""".split()

MACH = """
com.apple.system.opendirectoryd.libinfo com.apple.PowerManagement.control
com.apple.cfprefsd.daemon com.apple.cfprefsd.agent
""".split()

# With the network: names of folders, certificates and the network's settings.
# Not `com.apple.SecurityServer`, which has the keychain too.
MACH_NETWORK = """
com.apple.bsd.dirhelper com.apple.system.opendirectoryd.membership
com.apple.networkd com.apple.ocspd com.apple.trustd.agent
com.apple.SystemConfiguration.DNSConfiguration
com.apple.SystemConfiguration.configd
""".split()

# `_IOW('t', 114, char)`: types into the terminal.
TIOCSTI = 0x80017472


def text(value):
    """A string as the rules' language wants it."""
    return json.dumps(value, ensure_ascii=False)


def ancestors(path):
    """Every folder above `path`, but for `/`."""
    out = []
    while True:
        path = os.path.dirname(path)
        if path in ("", "/"):
            return out
        out.append(path)


class Rules:
    """`lines` are the rules, `params` what `-D` gives them."""

    def __init__(self, tag):
        self.tag = tag
        self.lines = ["(version 1)"]
        self.params = {}

    def allow(self, what):
        self.lines.append(f"(allow {what})")

    def deny(self, what):
        # The tag comes with each refusal in the system's log.
        self.lines.append(f"(deny {what} (with message {text(self.tag)}))")

    def path(self, kind, path):
        """The parameter for a path; the same path gets the same one."""
        for name, known in self.params.items():
            if known == path:
                return f"(param {text(name)})"
        name = f"{kind}_{len(self.params)}"
        self.params[name] = path
        return f"(param {text(name)})"

    def arguments(self):
        """What goes to `sandbox-exec` before the command."""
        out = ["-p", "\n".join(self.lines)]
        out += [f"-D{name}={path}" for name, path in self.params.items()]
        return out + ["--"]


def build(
    tag,
    write=(),
    hidden=(),
    protected=(),
    network="none",
    sockets=(),
    own_sockets=(),
    see_hidden=False,
    extra=(),
):
    """The rules for one command.

    `write`, `hidden`, `protected` (not to be written inside `write`),
    `sockets` (may be connected to) and `own_sockets` (folders for the
    command's own ones) are real paths: the kernel compares those.
    `see_hidden` lets a command see that a hidden file is there. `extra` are
    whole rules, put before what must hold.
    """
    if network not in NETWORKS:
        raise ValueError(network)
    r = Rules(tag)
    r.deny("default")

    r.allow("process-exec")
    r.allow("process-fork")
    r.allow("signal (target same-sandbox)")
    r.allow("process-info* (target same-sandbox)")
    names = " ".join(f"(sysctl-name {text(n)})" for n in SYSCTLS)
    prefixes = " ".join(f"(sysctl-name-prefix {text(n)})" for n in SYSCTL_PREFIXES)
    r.allow(f"sysctl-read {names} {prefixes}")
    # Java asks for the processor this way; nothing is written.
    r.allow('sysctl-write (sysctl-name "kern.grade_cputype")')
    r.allow('iokit-open (iokit-registry-entry-class "RootDomainUserClient")')
    r.allow("mach-lookup " + " ".join(f"(global-name {text(n)})" for n in MACH))
    r.allow('ipc-posix-shm-read* (ipc-posix-name-prefix "apple.cfprefs.")')
    r.allow("user-preference-read")
    # Python's locks between processes.
    r.allow("ipc-posix-sem")
    # OpenMP.
    r.allow(
        "ipc-posix-shm-read-data ipc-posix-shm-write-create ipc-posix-shm-write-unlink "
        '(ipc-posix-name-regex #"^/__KMP_REGISTERED_LIB_[0-9]+$")'
    )

    r.allow("file-read*")
    r.allow('file-write-data (require-all (path "/dev/null") (vnode-type CHARACTER-DEVICE))')
    r.allow('file-write-data (literal "/dev/zero")')
    r.allow('file-read* file-write-data file-ioctl (literal "/dev/dtracehelper")')
    r.allow("pseudo-tty")
    r.allow('file-read* file-write* file-ioctl (literal "/dev/ptmx")')
    r.allow('file-read* file-write-data file-ioctl (literal "/dev/tty")')
    # A terminal that the command made itself has the extension; others only
    # answer what kind of terminal they are.
    r.allow(
        'file-read* file-write* (require-all (regex #"^/dev/ttys[0-9]+") '
        '(extension "com.apple.sandbox.pty"))'
    )
    r.allow('file-ioctl (regex #"^/dev/ttys[0-9]+")')
    for path in write:
        r.allow(f"file-write* (subpath {r.path('WRITE', path)})")

    if network == "full":
        r.allow("network-outbound")
        r.allow("network-inbound")
        r.allow("network-bind")
        # Every Unix socket would be open with it: the ssh agent, Docker,
        # TermOS's own.
        r.deny("network-outbound (remote unix-socket)")
        r.allow(
            'network-outbound (remote unix-socket (path-literal "/private/var/run/mDNSResponder"))'
        )
    elif network != "none":
        # Seatbelt knows only `localhost` and `*`. A server that listens on
        # `::ffff:127.0.0.1` is not on `localhost` for it.
        here = "*" if network == "local-any" else "localhost"
        r.allow(f'network-bind (local ip "{here}:*")')
        r.allow(f'network-inbound (local ip "{here}:*")')
        r.allow('network-outbound (remote ip "localhost:*")')
    if network != "none":
        r.allow("system-socket (require-all (socket-domain AF_SYSTEM) (socket-protocol 2))")
        r.allow("mach-lookup " + " ".join(f"(global-name {text(n)})" for n in MACH_NETWORK))
    if sockets or own_sockets:
        r.allow("system-socket (socket-domain AF_UNIX)")
    for path in sockets:
        r.allow(f"network-outbound (remote unix-socket (subpath {r.path('SOCKET', path)}))")
    for path in own_sockets:
        where = r.path("SOCKETS", path)
        r.allow(f"network-bind (local unix-socket (subpath {where}))")
        r.allow(f"network-inbound (local unix-socket (subpath {where}))")
        r.allow(f"network-outbound (remote unix-socket (subpath {where}))")

    r.lines += list(extra)

    # From here on, what must hold whatever was allowed above.
    r.deny('mach-lookup (xpc-service-name-prefix "")')
    for path in hidden:
        what = "file-read-data file-read-xattr" if see_hidden else "file-read*"
        r.deny(f"{what} file-write* (subpath {r.path('HIDDEN', path)})")
    for path in protected:
        r.deny(f"file-write* (subpath {r.path('PROTECTED', path)})")
    # Who renames a folder above takes what is in it out from under its rule.
    above = []
    for path in [*hidden, *protected]:
        above += [p for p in [path, *ancestors(path)] if p not in above]
    for path in above:
        r.deny(f"file-write-unlink (literal {r.path('ABOVE', path)})")
    # These two change a file through a descriptor that is only for reading
    # (F_MAKECOMPRESSED, F_TRANSFEREXTENTS).
    r.deny("system-fcntl (fcntl-command 80 110)")
    r.deny(f"file-ioctl (ioctl-command {TIOCSTI})")
    return r


def other_form(path):
    """The same name with its accents written the other way."""
    nfd = unicodedata.normalize("NFD", path)
    return nfd if nfd != path else unicodedata.normalize("NFC", path)
