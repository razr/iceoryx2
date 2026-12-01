// Copyright (c) 2026 Contributors to the Eclipse Foundation
//
// See the NOTICE file(s) distributed with this work for additional
// information regarding copyright ownership.
//
// This program and the accompanying materials are made available under the
// terms of the Apache Software License 2.0 which is available at
// https://www.apache.org/licenses/LICENSE-2.0, or the MIT license
// which is available at https://opensource.org/licenses/MIT.
//
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! Keeps the `fcntl()` record locks of this process alive on VxWorks.
//!
//! VxWorks releases all record locks a process holds on a file whenever a descriptor of
//! that file is closed in the process, and its I/O system opens and closes files on its
//! own: `readdir()` `lstat()`s every entry it returns, and `stat()`, `access()` and
//! `chmod()` by path are an open, an ioctl and a close. A process that lists the
//! directory of a file it holds a lock on, or `stat()`s that file, loses the lock.
//! iceoryx2's `ProcessGuard` (the node monitor) does exactly that, so other processes
//! then see a live node as dead and remove it.
//!
//! This module remembers every lock set through [`crate::posix::fcntl()`] and sets the
//! locks again right after each call that can release them. Between the release and
//! the restore the lock is not held; another process that checks it in that window
//! still sees it as free.

use core::cell::UnsafeCell;
use core::sync::atomic::{AtomicBool, Ordering};

use crate::posix::types::*;

const MAX_RECORD_LOCKS: usize = 64;

#[derive(Clone, Copy)]
struct Record {
    fd: int,
    l_type: short,
    l_whence: short,
    l_start: off_t,
    l_len: off_t,
}

const NO_RECORD: Record = Record {
    fd: -1,
    l_type: 0,
    l_whence: 0,
    l_start: 0,
    l_len: 0,
};

struct Registry {
    busy: AtomicBool,
    records: UnsafeCell<[Record; MAX_RECORD_LOCKS]>,
}

unsafe impl Sync for Registry {}

static REGISTRY: Registry = Registry {
    busy: AtomicBool::new(false),
    records: UnsafeCell::new([NO_RECORD; MAX_RECORD_LOCKS]),
};

impl Registry {
    /// Runs `f` on the records. The section only copies a few records and makes no
    /// system call, so a spin lock is enough.
    fn with<R>(&self, f: impl FnOnce(&mut [Record; MAX_RECORD_LOCKS]) -> R) -> R {
        while self
            .busy
            .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            core::hint::spin_loop();
        }
        let result = f(unsafe { &mut *self.records.get() });
        self.busy.store(false, Ordering::Release);
        result
    }
}

/// Records the outcome of a successful `fcntl(fd, F_SETLK/F_SETLKW, lock)`.
pub(crate) fn lock_was_set(fd: int, lock: &flock) {
    if lock.l_type == crate::posix::F_UNLCK as short {
        forget(fd);
        return;
    }

    let record = Record {
        fd,
        l_type: lock.l_type,
        l_whence: lock.l_whence,
        l_start: lock.l_start,
        l_len: lock.l_len,
    };
    REGISTRY.with(|records| {
        if let Some(slot) = records.iter_mut().find(|r| r.fd == fd) {
            *slot = record;
        } else if let Some(slot) = records.iter_mut().find(|r| r.fd == -1) {
            *slot = record;
        }
    });
}

/// Forgets the lock of `fd`, before `fd` is closed or after its lock was released.
pub(crate) fn forget(fd: int) {
    REGISTRY.with(|records| {
        for r in records.iter_mut().filter(|r| r.fd == fd) {
            *r = NO_RECORD;
        }
    });
}

/// Sets all remembered locks again. Call it after every call that can make VxWorks
/// release them. Keeps `errno` of the call before.
pub(crate) fn restore() {
    let records = REGISTRY.with(|records| *records);
    if records.iter().all(|r| r.fd == -1) {
        return;
    }

    let saved_errno = unsafe { libc::errnoGet() };
    for r in records.iter().filter(|r| r.fd != -1) {
        let mut lock = flock {
            l_type: r.l_type,
            l_whence: r.l_whence,
            l_start: r.l_start,
            l_len: r.l_len,
            l_pid: 0,
        };
        unsafe {
            libc::fcntl(r.fd, crate::posix::F_SETLK, &mut lock as *mut flock);
        }
    }
    unsafe { libc::errnoSet(saved_errno) };
}
