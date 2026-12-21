// Seccomp filters for the bubblewrap sandboxes (the sideview's web and Claude Code processes,
// flurry's ffmpeg thumbnails), handed to `bwrap --seccomp <fd>` as a raw `struct sock_filter`
// array. A deny list on top of the namespaces: the syscalls a sandboxed program never needs and
// kernel exploits like (new namespaces and mounts, ptrace, keyrings, bpf, userfaultfd, perf,
// module and kexec loading); everything else stays allowed. Untrusted code also gets a socket
// family allowlist (see untrusted_args). Syscalls of another ABI (i386 on
// x86_64, x32) are refused whole: a deny list keyed on the native numbers can't cover them.
// std + libc only: flurry includes it too, and tests it (CI can't build Servo).

use std::io::Write;
use std::os::fd::{FromRawFd, OwnedFd};

/// What else a sandbox refuses, beyond the common list.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Profile {
    /// Claude Code (Node/Bun: libuv may use io_uring, falls back on its own)
    Tool,
    /// web content and media decoders: no io_uring either
    Untrusted,
}

const RET_ALLOW: u32 = 0x7fff_0000;
const RET_ERRNO: u32 = 0x0005_0000;

const LD_W_ABS: u16 = 0x20; // BPF_LD | BPF_W | BPF_ABS
const JEQ_K: u16 = 0x15; // BPF_JMP | BPF_JEQ | BPF_K
const JGE_K: u16 = 0x35; // BPF_JMP | BPF_JGE | BPF_K
const JSET_K: u16 = 0x45; // BPF_JMP | BPF_JSET | BPF_K
const RET_K: u16 = 0x06; // BPF_RET | BPF_K

// struct seccomp_data: nr, arch, instruction_pointer, args[6] (little-endian: an arg's low half first)
const OFF_NR: u32 = 0;
const OFF_ARCH: u32 = 4;
const OFF_ARG0: u32 = 16;
const OFF_ARG2: u32 = 32;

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
        // another process's descriptors, memory advice and kernel-object comparisons (the pid
        // namespace already limits them to the sandbox: needless all the same)
        libc::SYS_kcmp,
        libc::SYS_pidfd_getfd,
        libc::SYS_process_madvise,
        // secret memory, NUMA policy, I/O priority: nothing here needs them (mbind's EPERM is a
        // hint refused, which allocators ignore)
        libc::SYS_memfd_secret,
        libc::SYS_mbind,
        libc::SYS_ioprio_set,
    ];
    #[cfg(target_arch = "x86_64")]
    v.extend([libc::SYS_iopl, libc::SYS_ioperm, libc::SYS_uselib, libc::SYS_modify_ldt]);
    v
}

/// Untrusted code's sockets: the families web content, its resolver (getaddrinfo's
/// AI_ADDRCONFIG asks NETLINK_ROUTE) and media decoders use. Everything else (AF_VSOCK, AF_ALG,
/// AF_PACKET, netfilter and other netlink protocols: recurring kernel exploit entry points) gets
/// EAFNOSUPPORT, which programs take as "not built in". `personality` may only be queried
/// (ADDR_NO_RANDOMIZE and the like stay off). No jump goes past its own block (at most ten).
fn untrusted_args() -> Vec<libc::sock_filter> {
    let no_family = errno(libc::EAFNOSUPPORT);
    vec![
        // socket(family, type, protocol)
        ins(JEQ_K, 0, 10, libc::SYS_socket as u32),
        ins(LD_W_ABS, 0, 0, OFF_ARG0),
        ins(JEQ_K, 3, 0, libc::AF_UNIX as u32),
        ins(JEQ_K, 2, 0, libc::AF_INET as u32),
        ins(JEQ_K, 1, 0, libc::AF_INET6 as u32),
        ins(JEQ_K, 1, 4, libc::AF_NETLINK as u32),
        ins(RET_K, 0, 0, RET_ALLOW),
        ins(LD_W_ABS, 0, 0, OFF_ARG2),
        ins(JEQ_K, 0, 1, libc::NETLINK_ROUTE as u32),
        ins(RET_K, 0, 0, RET_ALLOW),
        ins(RET_K, 0, 0, no_family),
        // socketpair: Unix only
        ins(JEQ_K, 0, 4, libc::SYS_socketpair as u32),
        ins(LD_W_ABS, 0, 0, OFF_ARG0),
        ins(JEQ_K, 0, 1, libc::AF_UNIX as u32),
        ins(RET_K, 0, 0, RET_ALLOW),
        ins(RET_K, 0, 0, no_family),
        // personality(0xffffffff) reads it; anything else would set it
        ins(JEQ_K, 0, 4, libc::SYS_personality as u32),
        ins(LD_W_ABS, 0, 0, OFF_ARG0),
        ins(JEQ_K, 0, 1, 0xffff_ffff),
        ins(RET_K, 0, 0, RET_ALLOW),
        ins(RET_K, 0, 0, errno(libc::EPERM)),
    ]
}

fn ins(code: u16, jt: u8, jf: u8, k: u32) -> libc::sock_filter {
    libc::sock_filter { code, jt, jf, k }
}

/// The filter program for `profile`. Every refusal is a jeq/ret pair, so no jump goes further
/// than one instruction whatever the list's length (the argument checks: within their block).
pub fn program(profile: Profile) -> Vec<libc::sock_filter> {
    let Some(arch) = NATIVE_ARCH else {
        return vec![ins(RET_K, 0, 0, RET_ALLOW)];
    };
    let mut rules: Vec<(libc::c_long, u32)> = common().into_iter().map(|nr| (nr, errno(libc::EPERM))).collect();
    if profile == Profile::Untrusted {
        rules.extend([libc::SYS_io_uring_setup, libc::SYS_io_uring_enter, libc::SYS_io_uring_register].map(|nr| (nr, errno(libc::EPERM))));
    }
    // glibc's pthread_create and posix_spawn fall back to clone() on ENOSYS (not on EPERM), whose
    // flags a filter can read (clone3's sit behind a pointer)
    rules.push((libc::SYS_clone3, errno(libc::ENOSYS)));

    let mut p = vec![ins(LD_W_ABS, 0, 0, OFF_ARCH), ins(JEQ_K, 1, 0, arch), ins(RET_K, 0, 0, errno(libc::EPERM)), ins(LD_W_ABS, 0, 0, OFF_NR)];
    #[cfg(target_arch = "x86_64")]
    p.extend([ins(JGE_K, 0, 1, 0x4000_0000), ins(RET_K, 0, 0, errno(libc::EPERM))]); // x32
    for (nr, ret) in rules {
        p.extend([ins(JEQ_K, 0, 1, nr as u32), ins(RET_K, 0, 0, ret)]);
    }
    if profile == Profile::Untrusted {
        p.extend(untrusted_args());
    }
    p.extend([
        ins(JEQ_K, 0, 3, libc::SYS_clone as u32),
        ins(LD_W_ABS, 0, 0, OFF_ARG0),
        ins(JSET_K, 0, 1, CLONE_NS),
        ins(RET_K, 0, 0, errno(libc::EPERM)),
        ins(RET_K, 0, 0, RET_ALLOW),
    ]);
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
            assert!(p.iter().all(|i| i.jt <= 10 && i.jf <= 10));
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
    fn io_uring_only_for_untrusted() {
        fn try_uring() -> i32 {
            let mut params = [0u8; 120];
            let r = unsafe { libc::syscall(libc::SYS_io_uring_setup, 1, params.as_mut_ptr()) };
            if r >= 0 {
                return 0;
            }
            if errno_now() == libc::EPERM { 1 } else { 2 }
        }
        assert_eq!(under_filter(Profile::Untrusted, try_uring), 1);
        // allowed by the filter (the kernel itself may still refuse it: not EPERM from us, or EPERM
        // from a sysctl, so only the untrusted case is checked strictly)
        let _ = under_filter(Profile::Tool, try_uring);
    }

    #[test]
    fn untrusted_socket_families_and_kernel_helpers() {
        use std::sync::atomic::{AtomicU32, Ordering};
        const ALLOWED: [(i32, i32, i32); 4] = [
            (libc::AF_UNIX, libc::SOCK_STREAM, 0),
            (libc::AF_INET, libc::SOCK_STREAM, 0),
            (libc::AF_INET6, libc::SOCK_STREAM, 0),
            (libc::AF_NETLINK, libc::SOCK_RAW, libc::NETLINK_ROUTE),
        ];
        /// the allowed families this machine has without the filter (a host may lack IPv6)
        static NATIVE: AtomicU32 = AtomicU32::new(0);
        let open = |(fam, ty, proto): (i32, i32, i32)| unsafe {
            let fd = libc::socket(fam, ty | libc::SOCK_CLOEXEC, proto);
            libc::close(fd);
            fd >= 0
        };
        NATIVE.store(ALLOWED.iter().enumerate().filter(|(_, a)| open(**a)).map(|(i, _)| 1 << i).sum(), Ordering::Relaxed);
        fn probe() -> i32 {
            unsafe {
                // the families web content, its resolver and ffmpeg use
                for (i, (fam, ty, proto)) in ALLOWED.into_iter().enumerate() {
                    let fd = libc::socket(fam, ty | libc::SOCK_CLOEXEC, proto);
                    if fd < 0 && NATIVE.load(Ordering::Relaxed) & (1 << i) != 0 {
                        return 10 + fam;
                    }
                    libc::close(fd);
                }
                // what kernel exploits reach for
                for (fam, ty, proto) in [
                    (libc::AF_VSOCK, libc::SOCK_STREAM, 0),
                    (libc::AF_ALG, libc::SOCK_SEQPACKET, 0),
                    (libc::AF_PACKET, libc::SOCK_RAW, 0),
                    (libc::AF_NETLINK, libc::SOCK_RAW, libc::NETLINK_NETFILTER),
                    (libc::AF_NETLINK, libc::SOCK_RAW, 16 /* NETLINK_GENERIC */),
                ] {
                    if libc::socket(fam, ty, proto) != -1 || errno_now() != libc::EAFNOSUPPORT {
                        return 2;
                    }
                }
                let mut pair = [0; 2];
                if libc::socketpair(libc::AF_UNIX, libc::SOCK_STREAM, 0, pair.as_mut_ptr()) != 0 {
                    return 3;
                }
                if libc::socketpair(libc::AF_VSOCK, libc::SOCK_STREAM, 0, pair.as_mut_ptr()) != -1 || errno_now() != libc::EAFNOSUPPORT {
                    return 4;
                }
                for nr in [libc::SYS_kcmp, libc::SYS_pidfd_getfd, libc::SYS_process_madvise, libc::SYS_memfd_secret, libc::SYS_mbind, libc::SYS_ioprio_set] {
                    if libc::syscall(nr, 0, 0, 0, 0, 0, 0) != -1 || errno_now() != libc::EPERM {
                        return 5;
                    }
                }
                #[cfg(target_arch = "x86_64")]
                if libc::syscall(libc::SYS_modify_ldt, 0, 0, 0) != -1 || errno_now() != libc::EPERM {
                    return 6;
                }
                // personality: a query only
                if libc::personality(0xffff_ffff) < 0 {
                    return 7;
                }
                if libc::personality(libc::ADDR_NO_RANDOMIZE as libc::c_ulong) != -1 || errno_now() != libc::EPERM {
                    return 8;
                }
            }
            0
        }
        assert_eq!(under_filter(Profile::Untrusted, probe), 0);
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
