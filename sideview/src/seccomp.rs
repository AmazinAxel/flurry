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

#[cfg(target_arch = "x86_64")]
const NATIVE_ARCH: Option<u32> = Some(0xc000_003e); // AUDIT_ARCH_X86_64
#[cfg(target_arch = "aarch64")]
const NATIVE_ARCH: Option<u32> = Some(0xc000_00b7); // AUDIT_ARCH_AARCH64
#[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
const NATIVE_ARCH: Option<u32> = None;

/// clone() flags that make namespaces (CLONE_NEWTIME shares its bit with the exit signal there).
const CLONE_NS: u32 = (libc::CLONE_NEWNS
    | libc::CLONE_NEWCGROUP
    | libc::CLONE_NEWUTS
    | libc::CLONE_NEWIPC
    | libc::CLONE_NEWUSER
    | libc::CLONE_NEWPID
    | libc::CLONE_NEWNET) as u32;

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
    ];
    #[cfg(target_arch = "x86_64")]
    v.extend([libc::SYS_iopl, libc::SYS_ioperm, libc::SYS_uselib]);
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
                if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0
                    || libc::syscall(libc::SYS_seccomp, 1 /* SECCOMP_SET_MODE_FILTER */, 0, &fprog) != 0
                {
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
            assert!(p.iter().all(|i| i.jt <= 3 && i.jf <= 3));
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
    fn memfd_holds_the_program() {
        use std::io::Read;
        let fd = memfd(Profile::Untrusted).unwrap();
        let mut bytes = vec![];
        std::fs::File::from(fd).read_to_end(&mut bytes).unwrap();
        assert_eq!(bytes.len(), program(Profile::Untrusted).len() * 8);
    }
}
