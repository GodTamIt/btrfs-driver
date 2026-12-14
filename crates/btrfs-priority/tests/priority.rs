//! Request priority and worker scope contracts.

use std::panic::catch_unwind;

use btrfs_priority::Priority;

#[test]
fn worker_returns_results_and_propagates_panics() {
    let before = Priority::current();
    let value = String::from("read");
    assert_eq!(Priority::Background.run(|| value), "read");
    assert_eq!(Priority::current(), before);
    assert!(catch_unwind(|| Priority::Interactive.run(|| panic!("worker failed"))).is_err());
    assert_eq!(Priority::current(), before);
}

#[cfg(target_os = "linux")]
mod linux {
    use super::*;

    #[allow(
        unsafe_code,
        reason = "observe the exact kernel setting, including implicit priority"
    )]
    fn worker_ioprio() -> Option<u16> {
        // SAFETY: IOPRIO_WHO_PROCESS (1) with ID zero queries only this thread.
        let value = unsafe { libc::syscall(libc::SYS_ioprio_get, 1, 0) };
        u16::try_from(value).ok()
    }

    fn supported() -> bool {
        let Some(before) = worker_ioprio() else {
            return false;
        };
        if before != 0 && before != 3 << 13 && before & !7 != 2 << 13 {
            return false;
        }
        // Probe the host separately: a sandbox can allow queries but deny changes.
        #[allow(
            unsafe_code,
            reason = "probe permission to set the worker's current priority"
        )]
        // SAFETY: ID zero targets this test thread, and the setting is unchanged.
        let result = unsafe { libc::syscall(libc::SYS_ioprio_set, 1, 0, i32::from(before)) };
        result == 0
    }

    #[test]
    fn scopes_restore_exact_io_priority_on_return_and_unwind() {
        if !supported() {
            return;
        }
        let before = worker_ioprio();
        Priority::Background.run(|| {
            assert_eq!(worker_ioprio(), Some((2 << 13) | 7));
            assert_eq!(Priority::current(), Priority::Background);
            Priority::Normal.run(|| assert_eq!(worker_ioprio(), Some((2 << 13) | 4)));
            assert_eq!(worker_ioprio(), Some(Priority::Background.ioprio()));
            assert_eq!(Priority::Interactive.run(worker_ioprio), Some(2 << 13));
            let result = catch_unwind(|| Priority::Interactive.run(|| panic!("read failed")));
            assert!(result.is_err());
            assert_eq!(worker_ioprio(), Some(Priority::Background.ioprio()));
        });
        assert_eq!(worker_ioprio(), before);
    }

    #[test]
    fn requester_tid_selects_another_thread_but_zero_never_selects_self() {
        if !supported() {
            return;
        }
        // SAFETY: gettid takes no arguments and returns the calling thread's Linux ID.
        #[allow(
            unsafe_code,
            reason = "FUSE identifies the requesting thread by kernel TID"
        )]
        let tid = unsafe { libc::gettid() } as u32;
        Priority::Interactive.run(|| {
            assert_eq!(Priority::for_thread(0), Priority::Normal);
            assert_eq!(Priority::for_thread(u32::MAX), Priority::Normal);
            assert_eq!(Priority::for_thread(i32::MAX as u32), Priority::Normal);
            std::thread::spawn(move || {
                Priority::Background.run(|| {
                    assert_eq!(Priority::current(), Priority::Background);
                    assert_eq!(Priority::for_thread(tid), Priority::Interactive);
                });
            })
            .join()
            .unwrap();
        });
    }
}
