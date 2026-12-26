// Seccomp filters for the bubblewrap sandboxes (the sideview's web and Claude Code processes,
// flurry's ffmpeg thumbnails), handed to `bwrap --seccomp <fd>` as a raw `struct sock_filter`
// array. A deny list on top of the namespaces: the syscalls a sandboxed program never needs and
// kernel exploits like (new namespaces and mounts, ptrace, keyrings, bpf, userfaultfd, perf,
// module and kexec loading); everything else stays allowed. Syscalls of another ABI (i386 on
// x86_64, x32) are refused whole: a deny list keyed on the native numbers can't cover them.
// std + libc only: flurry includes it too, and tests it (CI can't build Servo).

use std::io::Write;
use std::os::fd::{FromRawFd, OwnedFd};

/// What else a sandbox refuses, beyond the common list.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Profile {
    /// Claude Code
    Tool,
    /// web content and media decoders
    Untrusted,
}

const RET_ALLOW: u32 = 0x7fff_0000;
const RET_ERRNO: u32 = 0x0005_0000;

const LD_W_ABS: u16 = 0x20; // BPF_LD | BPF_W | BPF_ABS
const JEQ_K: u16 = 0x15; // BPF_JMP | BPF_JEQ | BPF_K
const JGE_K: u16 = 0x35; // BPF_JMP | BPF_JGE | BPF_K
const JSET_K: u16 = 0x45; // BPF_JMP | BPF_JSET | BPF_K
const AND_K: u16 = 0x54; // BPF_ALU | BPF_AND | BPF_K
const RET_K: u16 = 0x06; // BPF_RET | BPF_K

// struct seccomp_data: nr, arch, instruction_pointer, args[6] (little-endian: an arg's low half first)
const OFF_NR: u32 = 0;
const OFF_ARCH: u32 = 4;
const OFF_ARG0: u32 = 16;
const OFF_ARG1: u32 = 24;
const OFF_ARG2: u32 = 32;
const OFF_ARG3: u32 = 40;

/// Newer than libc's list; the same number on every architecture.
const SYS_OPEN_TREE_ATTR: libc::c_long = 467;

/// personality() flags refused: READ_IMPLIES_EXEC, ADDR_NO_RANDOMIZE (the 0xffffffff query, which
/// has every bit, is let through first)
const PERSONALITY_BAD: u32 = 0x0040_0000 | 0x0004_0000;
const TIOCLINUX: u32 = 0x541c;
/// line discipline changes (a kernel attack surface) and console redirection
const TIOCSETD: u32 = 0x5423;
const TIOCCONS: u32 = 0x541d;
/// SOCK_TYPE_MASK: the type without SOCK_CLOEXEC and SOCK_NONBLOCK
const SOCK_TYPE: u32 = 0xf;

#[cfg(target_arch = "x86_64")]
const NATIVE_ARCH: Option<u32> = Some(0xc000_003e); // AUDIT_ARCH_X86_64
#[cfg(target_arch = "aarch64")]
const NATIVE_ARCH: Option<u32> = Some(0xc000_00b7); // AUDIT_ARCH_AARCH64
#[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
const NATIVE_ARCH: Option<u32> = None;

/// clone() flags that make namespaces (CLONE_NEWTIME shares its bit with the exit signal there).
const CLONE_NS: u32 =
    (libc::CLONE_NEWNS | libc::CLONE_NEWCGROUP | libc::CLONE_NEWUTS | libc::CLONE_NEWIPC | libc::CLONE_NEWUSER | libc::CLONE_NEWPID | libc::CLONE_NEWNET) as u32;

fn errno(e: i32) -> u32 {
    RET_ERRNO | (e as u32 & 0xffff)
}

/// Refused with EPERM in every sandbox.
fn common() -> Vec<libc::c_long> {
    let mut v = vec![
        libc::SYS_ptrace,
        libc::SYS_process_vm_readv,
        libc::SYS_process_vm_writev,
        libc::SYS_keyctl,
        libc::SYS_add_key,
        libc::SYS_request_key,
        libc::SYS_bpf,
        libc::SYS_userfaultfd,
        libc::SYS_perf_event_open,
        libc::SYS_unshare,
        libc::SYS_setns,
        libc::SYS_mount,
        libc::SYS_umount2,
        libc::SYS_pivot_root,
        libc::SYS_chroot,
        libc::SYS_open_tree,
        libc::SYS_move_mount,
        libc::SYS_fsopen,
        libc::SYS_fsconfig,
        libc::SYS_fsmount,
        libc::SYS_fspick,
        libc::SYS_mount_setattr,
        SYS_OPEN_TREE_ATTR,
        libc::SYS_kexec_load,
        libc::SYS_kexec_file_load,
        libc::SYS_init_module,
        libc::SYS_finit_module,
        libc::SYS_delete_module,
        libc::SYS_swapon,
        libc::SYS_swapoff,
        libc::SYS_syslog,
        libc::SYS_acct,
        libc::SYS_quotactl,
        libc::SYS_quotactl_fd,
        libc::SYS_lookup_dcookie,
        libc::SYS_name_to_handle_at,
        libc::SYS_open_by_handle_at,
        libc::SYS_vhangup,
        libc::SYS_reboot,
        libc::SYS_settimeofday,
        libc::SYS_clock_settime,
        libc::SYS_clock_adjtime,
        libc::SYS_adjtimex,
        libc::SYS_sethostname,
        libc::SYS_setdomainname,
        libc::SYS_fanotify_init,
        libc::SYS_pidfd_getfd,
        libc::SYS_kcmp,
        libc::SYS_memfd_secret,
        libc::SYS_process_madvise,
        // hints: allocators and media code go on without them
        libc::SYS_mbind,
        libc::SYS_ioprio_set,
        // a favorite of kernel exploits; libuv (Claude Code) falls back to epoll without it
        libc::SYS_io_uring_setup,
        libc::SYS_io_uring_enter,
        libc::SYS_io_uring_register,
    ];
    #[cfg(target_arch = "x86_64")]
    v.extend([libc::SYS_iopl, libc::SYS_ioperm, libc::SYS_uselib, libc::SYS_modify_ldt]);
    v
}

fn ins(code: u16, jt: u8, jf: u8, k: u32) -> libc::sock_filter {
    libc::sock_filter { code, jt, jf, k }
}

/// The filter program for `profile`. Every refusal is a jeq/ret pair, so no jump goes further
/// than one instruction whatever the list's length.
pub fn program(profile: Profile) -> Vec<libc::sock_filter> {
    let Some(arch) = NATIVE_ARCH else {
        return vec![ins(RET_K, 0, 0, RET_ALLOW)];
    };
    let mut rules: Vec<(libc::c_long, u32)> = common().into_iter().map(|nr| (nr, errno(libc::EPERM))).collect();
    let _ = profile; // both refuse the same since io_uring went into the common list
    // glibc's pthread_create and posix_spawn fall back to clone() on ENOSYS (not on EPERM), whose
    // flags a filter can read (clone3's sit behind a pointer)
    rules.push((libc::SYS_clone3, errno(libc::ENOSYS)));

    let mut p = vec![ins(LD_W_ABS, 0, 0, OFF_ARCH), ins(JEQ_K, 1, 0, arch), ins(RET_K, 0, 0, errno(libc::EPERM)), ins(LD_W_ABS, 0, 0, OFF_NR)];
    #[cfg(target_arch = "x86_64")]
    p.extend([ins(JGE_K, 0, 1, 0x4000_0000), ins(RET_K, 0, 0, errno(libc::EPERM))]); // x32
    // syscalls refused by argument: each block decides its syscall alone. First, ioctl ahead of all:
    // the kernel skips the filter for syscalls it always allows, but runs it for these (the GPU's ioctls)
    p.extend([
        // ioctl: no typing into, poking, re-disciplining or redirecting the console to a terminal it was handed
        ins(JEQ_K, 0, 7, libc::SYS_ioctl as u32),
        ins(LD_W_ABS, 0, 0, OFF_ARG1),
        ins(JEQ_K, 4, 0, libc::TIOCSTI as u32),
        ins(JEQ_K, 3, 0, TIOCLINUX),
        ins(JEQ_K, 2, 0, TIOCSETD),
        ins(JEQ_K, 1, 0, TIOCCONS),
        ins(RET_K, 0, 0, RET_ALLOW),
        ins(RET_K, 0, 0, errno(libc::EPERM)),
        // socket: local, TCP, UDP and route netlink (address lookups) only; the rest is rarely used kernel
        // code (AF_ALG, vsock, Bluetooth, netfilter's netlink, SCTP, raw sockets...)
        ins(JEQ_K, 0, 20, libc::SYS_socket as u32),
        ins(LD_W_ABS, 0, 0, OFF_ARG0),
        ins(JEQ_K, 17, 0, libc::AF_UNIX as u32),
        ins(JEQ_K, 5, 0, libc::AF_INET as u32),
        ins(JEQ_K, 4, 0, libc::AF_INET6 as u32),
        ins(JEQ_K, 0, 2, libc::AF_NETLINK as u32),
        ins(LD_W_ABS, 0, 0, OFF_ARG2),
        ins(JEQ_K, 12, 0, libc::NETLINK_ROUTE as u32),
        ins(RET_K, 0, 0, errno(libc::EAFNOSUPPORT)),
        // (IP: by type, its protocol or 0)
        ins(LD_W_ABS, 0, 0, OFF_ARG1),
        ins(AND_K, 0, 0, SOCK_TYPE),
        ins(JEQ_K, 0, 3, libc::SOCK_STREAM as u32),
        ins(LD_W_ABS, 0, 0, OFF_ARG2),
        ins(JEQ_K, 6, 0, libc::IPPROTO_TCP as u32),
        ins(JEQ_K, 5, 4, 0),
        ins(JEQ_K, 0, 3, libc::SOCK_DGRAM as u32),
        ins(LD_W_ABS, 0, 0, OFF_ARG2),
        ins(JEQ_K, 2, 0, libc::IPPROTO_UDP as u32),
        ins(JEQ_K, 1, 0, 0),
        ins(RET_K, 0, 0, errno(libc::EPROTONOSUPPORT)),
        ins(RET_K, 0, 0, RET_ALLOW),
        // setsockopt: no protocol of the kernel's on top of TCP (its TLS)
        ins(JEQ_K, 0, 6, libc::SYS_setsockopt as u32),
        ins(LD_W_ABS, 0, 0, OFF_ARG1),
        ins(JEQ_K, 0, 3, libc::IPPROTO_TCP as u32),
        ins(LD_W_ABS, 0, 0, OFF_ARG2),
        ins(JEQ_K, 0, 1, libc::TCP_ULP as u32),
        ins(RET_K, 0, 0, errno(libc::EPERM)),
        ins(RET_K, 0, 0, RET_ALLOW),
        // socketpair makes sockets of any family too
        ins(JEQ_K, 0, 4, libc::SYS_socketpair as u32),
        ins(LD_W_ABS, 0, 0, OFF_ARG0),
        ins(JEQ_K, 1, 0, libc::AF_UNIX as u32),
        ins(RET_K, 0, 0, errno(libc::EAFNOSUPPORT)),
        ins(RET_K, 0, 0, RET_ALLOW),
        // send: no out-of-band byte. Nothing here uses it, and on local sockets it was a way out of browser sandboxes
        ins(JEQ_K, 0, 2, libc::SYS_sendmsg as u32),
        ins(LD_W_ABS, 0, 0, OFF_ARG2),
        ins(JSET_K, 4, 5, libc::MSG_OOB as u32),
        ins(JEQ_K, 1, 0, libc::SYS_sendto as u32),
        ins(JEQ_K, 0, 4, libc::SYS_sendmmsg as u32),
        ins(LD_W_ABS, 0, 0, OFF_ARG3),
        ins(JSET_K, 0, 1, libc::MSG_OOB as u32),
        ins(RET_K, 0, 0, errno(libc::EOPNOTSUPP)),
        ins(RET_K, 0, 0, RET_ALLOW),
        ins(JEQ_K, 0, 4, libc::SYS_clone as u32),
        ins(LD_W_ABS, 0, 0, OFF_ARG0),
        ins(JSET_K, 0, 1, CLONE_NS),
        ins(RET_K, 0, 0, errno(libc::EPERM)),
        ins(RET_K, 0, 0, RET_ALLOW),
        // personality: no executable heap/stack, no ASLR off (queries and PER_LINUX stay fine)
        ins(JEQ_K, 0, 5, libc::SYS_personality as u32),
        ins(LD_W_ABS, 0, 0, OFF_ARG0),
        ins(JEQ_K, 2, 0, 0xffff_ffff),
        ins(JSET_K, 0, 1, PERSONALITY_BAD),
        ins(RET_K, 0, 0, errno(libc::EPERM)),
        ins(RET_K, 0, 0, RET_ALLOW),
    ]);
    for (nr, ret) in rules {
        p.extend([ins(JEQ_K, 0, 1, nr as u32), ins(RET_K, 0, 0, ret)]);
    }
    p.push(ins(RET_K, 0, 0, RET_ALLOW));
    p
}

/// The program as `bwrap --seccomp` reads it: the raw array, in a memfd at offset 0. One per
/// sandbox started (bwrap reads it to the end).
pub fn memfd(profile: Profile) -> std::io::Result<OwnedFd> {
    let fd = unsafe { libc::memfd_create(c"flurry-seccomp".as_ptr(), libc::MFD_CLOEXEC) };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    let fd = unsafe { OwnedFd::from_raw_fd(fd) };
    let prog = program(profile);
    let bytes = unsafe { std::slice::from_raw_parts(prog.as_ptr().cast::<u8>(), std::mem::size_of_val(prog.as_slice())) };
    let mut f = std::fs::File::from(fd);
    f.write_all(bytes)?;
    std::io::Seek::rewind(&mut f)?;
    Ok(f.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Runs `f` in a forked child under the filter; its exit code comes back.
    fn under_filter(profile: Profile, f: fn() -> i32) -> i32 {
        let prog = program(profile);
        let fprog = libc::sock_fprog { len: prog.len() as u16, filter: prog.as_ptr() as *mut _ };
        unsafe {
            let pid = libc::fork();
            assert!(pid >= 0);
            if pid == 0 {
                // only raw syscalls from here: the test harness has other threads
                if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0 || libc::syscall(libc::SYS_seccomp, 1 /* SECCOMP_SET_MODE_FILTER */, 0, &fprog) != 0 {
                    libc::_exit(100);
                }
                libc::_exit(f());
            }
            let mut status = 0;
            libc::waitpid(pid, &mut status, 0);
            assert!(libc::WIFEXITED(status), "child died: {status:#x}");
            libc::WEXITSTATUS(status)
        }
    }

    fn errno_now() -> i32 {
        unsafe { *libc::__errno_location() }
    }

    #[test]
    fn short_jumps() {
        for profile in [Profile::Tool, Profile::Untrusted] {
            let p = program(profile);
            assert!(p.len() < u16::MAX as usize);
            assert!(p.iter().enumerate().all(|(at, i)| i.code & 7 != 5 || at + 1 + (i.jt.max(i.jf) as usize) < p.len()));
            assert_eq!(p.last().unwrap().k, RET_ALLOW);
        }
    }

    #[test]
    fn refuses_namespaces_and_ptrace() {
        let code = under_filter(Profile::Tool, || unsafe {
            if libc::getpid() <= 0 {
                return 1;
            }
            if libc::unshare(libc::CLONE_NEWUSER) != -1 || errno_now() != libc::EPERM {
                return 2;
            }
            if libc::ptrace(libc::PTRACE_TRACEME, 0, 0, 0) != -1 || errno_now() != libc::EPERM {
                return 3;
            }
            if libc::syscall(libc::SYS_clone3, std::ptr::null::<u8>(), 0) != -1 || errno_now() != libc::ENOSYS {
                return 4;
            }
            // clone with a namespace flag: refused; a plain fork-like clone still works
            if libc::syscall(libc::SYS_clone, (libc::CLONE_NEWNET | libc::SIGCHLD) as libc::c_ulong, 0, 0, 0, 0) != -1 || errno_now() != libc::EPERM {
                return 5;
            }
            let pid = libc::syscall(libc::SYS_clone, libc::SIGCHLD as libc::c_ulong, 0, 0, 0, 0);
            if pid == 0 {
                libc::_exit(0);
            }
            if pid < 0 {
                return 6;
            }
            let mut st = 0;
            libc::waitpid(pid as i32, &mut st, 0);
            if libc::syscall(libc::SYS_keyctl, 0, 0) != -1 || errno_now() != libc::EPERM {
                return 7;
            }
            0
        });
        assert_eq!(code, 0);
    }

    #[test]
    fn refuses_io_uring() {
        fn try_uring() -> i32 {
            let mut params = [0u8; 120];
            let r = unsafe { libc::syscall(libc::SYS_io_uring_setup, 1, params.as_mut_ptr()) };
            if r >= 0 {
                return 0;
            }
            if errno_now() == libc::EPERM { 1 } else { 2 }
        }
        assert_eq!(under_filter(Profile::Untrusted, try_uring), 1);
        assert_eq!(under_filter(Profile::Tool, try_uring), 1);
    }

    #[test]
    fn refuses_by_argument() {
        let code = under_filter(Profile::Untrusted, || unsafe {
            if libc::syscall(libc::SYS_personality, 0xffff_ffffu64) == -1 {
                return 1;
            }
            if libc::syscall(libc::SYS_personality, 0x0040_0000u64) != -1 || errno_now() != libc::EPERM {
                return 2;
            }
            if libc::syscall(libc::SYS_ioctl, 0, libc::TIOCSTI, c"x".as_ptr()) != -1 || errno_now() != libc::EPERM {
                return 3;
            }
            if libc::syscall(libc::SYS_kcmp, 0, 0, 0, 0, 0) != -1 || errno_now() != libc::EPERM {
                return 4;
            }
            for req in [TIOCSETD, TIOCCONS] {
                if libc::syscall(libc::SYS_ioctl, 0, req as u64, 0) != -1 || errno_now() != libc::EPERM {
                    return 6;
                }
            }
            // other ioctls pass the filter (ENOTTY/EBADF from the kernel, not EPERM)
            if libc::syscall(libc::SYS_ioctl, -1, libc::FIONREAD, 0) != -1 || errno_now() == libc::EPERM {
                return 5;
            }
            for family in [libc::AF_BLUETOOTH, libc::AF_ALG, libc::AF_VSOCK] {
                if libc::socket(family, libc::SOCK_SEQPACKET, 0) != -1 || errno_now() != libc::EAFNOSUPPORT {
                    return 7;
                }
            }
            for family in [libc::AF_UNIX, libc::AF_INET] {
                if libc::socket(family, libc::SOCK_STREAM, 0) < 0 {
                    return 8;
                }
            }
            if libc::socket(libc::AF_NETLINK, libc::SOCK_RAW, libc::NETLINK_ROUTE) < 0 {
                return 9;
            }
            for proto in [libc::NETLINK_NETFILTER, libc::NETLINK_XFRM, libc::NETLINK_GENERIC, libc::NETLINK_SOCK_DIAG] {
                if libc::socket(libc::AF_NETLINK, libc::SOCK_RAW, proto) != -1 || errno_now() != libc::EAFNOSUPPORT {
                    return 10;
                }
            }
            let mut pair = [0; 2];
            if libc::socketpair(libc::AF_UNIX, libc::SOCK_STREAM, 0, pair.as_mut_ptr()) != 0 {
                return 11;
            }
            if libc::send(pair[0], c"x".as_ptr().cast(), 1, libc::MSG_NOSIGNAL) != 1 {
                return 18;
            }
            let mut msg: libc::mmsghdr = std::mem::zeroed();
            for sent in [
                libc::send(pair[0], c"x".as_ptr().cast(), 1, libc::MSG_OOB) as i32,
                libc::sendmsg(pair[0], &msg.msg_hdr, libc::MSG_OOB) as i32,
                libc::sendmmsg(pair[0], &mut msg, 1, libc::MSG_OOB as _),
            ] {
                if sent != -1 || errno_now() != libc::EOPNOTSUPP {
                    return 19;
                }
            }
            if libc::sendmsg(pair[0], &msg.msg_hdr, 0) != 0 || libc::sendmmsg(pair[0], &mut msg, 1, 0) != 1 {
                return 20;
            }
            for family in [libc::AF_VSOCK, libc::AF_TIPC] {
                if libc::socketpair(family, libc::SOCK_SEQPACKET, 0, pair.as_mut_ptr()) != -1 || errno_now() != libc::EAFNOSUPPORT {
                    return 12;
                }
            }
            // IP: TCP and UDP, under either name (sockets stay open: the process ends here)
            for (kind, proto) in [(libc::SOCK_STREAM, 0), (libc::SOCK_STREAM, libc::IPPROTO_TCP), (libc::SOCK_DGRAM, 0), (libc::SOCK_DGRAM, libc::IPPROTO_UDP)] {
                if libc::socket(libc::AF_INET, kind | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK, proto) < 0 {
                    return 14;
                }
            }
            for family in [libc::AF_INET, libc::AF_INET6] {
                for (kind, proto) in [
                    (libc::SOCK_STREAM, libc::IPPROTO_SCTP),
                    (libc::SOCK_STREAM, libc::IPPROTO_MPTCP),
                    (libc::SOCK_SEQPACKET, libc::IPPROTO_SCTP),
                    (libc::SOCK_DCCP, libc::IPPROTO_DCCP),
                    (libc::SOCK_DGRAM, libc::IPPROTO_UDPLITE),
                    (libc::SOCK_DGRAM, libc::IPPROTO_ICMP),
                    (libc::SOCK_DGRAM, 115 /* L2TP */),
                    (libc::SOCK_RAW, libc::IPPROTO_ICMP),
                    (libc::SOCK_RAW | libc::SOCK_CLOEXEC, libc::IPPROTO_RAW),
                    (10 /* SOCK_PACKET */, 0),
                ] {
                    if libc::socket(family, kind, proto) != -1 || errno_now() != libc::EPROTONOSUPPORT {
                        return 15;
                    }
                }
            }
            let (tcp, on) = (libc::socket(libc::AF_INET, libc::SOCK_STREAM, 0), 1i32);
            if libc::setsockopt(tcp, libc::IPPROTO_TCP, libc::TCP_NODELAY, (&raw const on).cast(), 4) != 0
                || libc::setsockopt(tcp, libc::SOL_SOCKET, libc::SO_KEEPALIVE, (&raw const on).cast(), 4) != 0
            {
                return 16;
            }
            if libc::setsockopt(tcp, libc::IPPROTO_TCP, libc::TCP_ULP, c"tls".as_ptr().cast(), 3) != -1 || errno_now() != libc::EPERM {
                return 17;
            }
            for nr in [libc::SYS_process_madvise, libc::SYS_mbind, libc::SYS_ioprio_set] {
                if libc::syscall(nr, 0, 0, 0, 0, 0, 0) != -1 || errno_now() != libc::EPERM {
                    return 13;
                }
            }
            0
        });
        assert_eq!(code, 0);
    }

    #[test]
    fn memfd_holds_the_program() {
        use std::io::Read;
        let fd = memfd(Profile::Untrusted).unwrap();
        let mut bytes = vec![];
        std::fs::File::from(fd).read_to_end(&mut bytes).unwrap();
        assert_eq!(bytes.len(), program(Profile::Untrusted).len() * 8);
    }
}
