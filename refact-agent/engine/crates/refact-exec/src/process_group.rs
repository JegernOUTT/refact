//! Whether a process-group signal refused with `EPERM` left the group with no live member.
//!
//! XNU's `killpg1` (bsd/kern/kern_sig.c) skips exited (zombie) members and answers `EPERM`
//! whenever it signalled no member, which covers both a group holding only its exited, still
//! unreaped leader and a group with a live member this process may not signal. Linux signals a
//! zombie and succeeds. So `EPERM` alone proves nothing: on Apple targets the group is listed
//! after the refusal and counts as gone only if every member listed has exited. A live member,
//! signalable or not, or a failed listing keeps the error. Elsewhere `EPERM` always stands.

use std::io;

/// State of one process-group member as listed by the kernel.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GroupMember {
    Exited,
    Live,
}

/// Whether a `kill(-pgid, _)` that failed with `errno` reached a group with no live member.
/// `list` runs only on Apple targets and only for `EPERM`, after the failed signal, so the
/// decision rests on the group as it is after the refusal.
pub fn eperm_left_no_live_member(
    errno: Option<i32>,
    list: impl FnOnce() -> io::Result<Vec<GroupMember>>,
) -> bool {
    errno == Some(libc::EPERM)
        && cfg!(target_vendor = "apple")
        && list().is_ok_and(|members| no_live_member(&members))
}

/// An empty list means every member was reaped meanwhile, which is the same as `ESRCH`.
pub fn no_live_member(members: &[GroupMember]) -> bool {
    members.iter().all(|member| *member == GroupMember::Exited)
}

/// Lists the members of process group `pgid`, zombies included, with
/// `sysctl({CTL_KERN, KERN_PROC, KERN_PROC_PGRP, pgid})`. XNU's `sysctl_prochandle`
/// (bsd/kern/kern_sysctl.c) walks both the live and the zombie process lists, filters on the
/// process group alone (no credential check for this selector) and copies `p_stat` out.
#[cfg(target_vendor = "apple")]
pub fn list_members(pgid: libc::pid_t) -> io::Result<Vec<GroupMember>> {
    // `struct kinfo_proc` on LP64 Darwin: 648 bytes, `kp_proc.p_stat` (char) at offset 36
    // (16-byte union, two pointers, `int p_flag`); see bsd/sys/proc.h `struct extern_proc` and
    // golang.org/x/sys/unix `SizeofKinfoProc = 0x288`.
    const KINFO_PROC_SIZE: usize = 648;
    const P_STAT_OFFSET: usize = 36;
    let mut mib = [libc::CTL_KERN, libc::KERN_PROC, libc::KERN_PROC_PGRP, pgid];
    // The kernel sizes the first answer with room for five more processes; ENOMEM means the
    // group outgrew it between the two calls.
    for _ in 0..4 {
        let mut size: libc::size_t = 0;
        // SAFETY: a size query; the kernel writes only `size`.
        if unsafe {
            libc::sysctl(
                mib.as_mut_ptr(),
                mib.len() as libc::c_uint,
                std::ptr::null_mut(),
                &mut size,
                std::ptr::null_mut(),
                0,
            )
        } != 0
        {
            return Err(io::Error::last_os_error());
        }
        let mut buffer = vec![0u8; size];
        let mut len = size;
        // SAFETY: `buffer` holds `len` writable bytes.
        if unsafe {
            libc::sysctl(
                mib.as_mut_ptr(),
                mib.len() as libc::c_uint,
                buffer.as_mut_ptr().cast(),
                &mut len,
                std::ptr::null_mut(),
                0,
            )
        } != 0
        {
            let error = io::Error::last_os_error();
            if error.raw_os_error() == Some(libc::ENOMEM) {
                continue;
            }
            return Err(error);
        }
        if len % KINFO_PROC_SIZE != 0 {
            return Err(io::Error::other(format!(
                "process group listing is {len} bytes, not whole kinfo_proc records"
            )));
        }
        return Ok(buffer[..len]
            .chunks_exact(KINFO_PROC_SIZE)
            .map(|record| {
                if u32::from(record[P_STAT_OFFSET]) == libc::SZOMB {
                    GroupMember::Exited
                } else {
                    GroupMember::Live
                }
            })
            .collect());
    }
    Err(io::Error::other(
        "process group kept growing while it was listed",
    ))
}

/// Never consulted off Apple targets: `eperm_left_no_live_member` keeps `EPERM` there.
#[cfg(not(target_vendor = "apple"))]
pub fn list_members(_pgid: libc::pid_t) -> io::Result<Vec<GroupMember>> {
    Err(io::Error::from(io::ErrorKind::Unsupported))
}

#[cfg(test)]
mod tests {
    use super::*;
    use GroupMember::{Exited, Live};

    #[test]
    fn only_a_group_without_live_members_is_gone() {
        assert!(no_live_member(&[Exited]), "exited leader alone");
        assert!(
            no_live_member(&[Exited, Exited]),
            "exited leader and exited descendant"
        );
        assert!(no_live_member(&[]), "everything reaped since the refusal");
        assert!(!no_live_member(&[Live]), "leader alive but not signalable");
        assert!(
            !no_live_member(&[Exited, Live]),
            "exited leader, unsignalable descendant"
        );
    }

    #[test]
    fn eperm_is_rechecked_against_the_listing_on_apple_only() {
        let listed = |members: Vec<GroupMember>| move || Ok(members);
        assert_eq!(
            eperm_left_no_live_member(Some(libc::EPERM), listed(vec![Exited])),
            cfg!(target_vendor = "apple")
        );
        assert_eq!(
            eperm_left_no_live_member(Some(libc::EPERM), listed(vec![])),
            cfg!(target_vendor = "apple")
        );
        assert!(!eperm_left_no_live_member(
            Some(libc::EPERM),
            listed(vec![Exited, Live])
        ));
        assert!(!eperm_left_no_live_member(
            Some(libc::EPERM),
            listed(vec![Live])
        ));
        assert!(!eperm_left_no_live_member(Some(libc::EPERM), || {
            Err(io::Error::from(io::ErrorKind::PermissionDenied))
        }));
        // Only EPERM is reinterpreted; the listing is not even consulted otherwise.
        let unused = || -> io::Result<Vec<GroupMember>> { panic!("listed for a non-EPERM error") };
        assert!(!eperm_left_no_live_member(Some(libc::ESRCH), unused));
        assert!(!eperm_left_no_live_member(Some(libc::EINVAL), unused));
        assert!(!eperm_left_no_live_member(None, unused));
    }

    #[cfg(not(target_vendor = "apple"))]
    #[test]
    fn eperm_never_consults_the_listing_off_apple() {
        let unused = || -> io::Result<Vec<GroupMember>> { panic!("listed off Apple") };
        assert!(!eperm_left_no_live_member(Some(libc::EPERM), unused));
    }

    /// macOS: a running leader is listed live; once it exits, unreaped, it is listed exited.
    #[cfg(target_vendor = "apple")]
    #[test]
    fn listing_reports_a_live_then_exited_group_leader() {
        use std::io::Write;
        use std::os::unix::process::CommandExt;
        let mut leader = std::process::Command::new("sh")
            .args(["-c", "read line"])
            .stdin(std::process::Stdio::piped())
            .process_group(0)
            .spawn()
            .unwrap();
        let pgid = leader.id() as libc::pid_t;
        assert_eq!(list_members(pgid).unwrap(), vec![Live]);
        leader.stdin.take().unwrap().write_all(b"done\n").unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        while list_members(pgid).unwrap() != vec![Exited] {
            assert!(
                std::time::Instant::now() < deadline,
                "leader not listed as exited"
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        leader.wait().unwrap();
    }
}
