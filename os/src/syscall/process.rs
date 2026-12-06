//! Process management syscalls
use crate::mm::{translated_byte_buffer, PageTable, PTEFlags, VirtAddr};
use crate::task::{
    change_program_brk, current_user_token, exit_current_and_run_next, get_syscall_count,
    suspend_current_and_run_next,
};
use crate::timer::get_time_us;

#[repr(C)]
#[derive(Debug)]
pub struct TimeVal {
    pub sec: usize,
    pub usec: usize,
}

/// task exits and submit an exit code
pub fn sys_exit(_exit_code: i32) -> ! {
    trace!("kernel: sys_exit");
    exit_current_and_run_next();
    panic!("Unreachable in sys_exit!");
}

/// current task gives up resources for other tasks
pub fn sys_yield() -> isize {
    trace!("kernel: sys_yield");
    suspend_current_and_run_next();
    0
}

/// YOUR JOB: get time with second and microsecond
/// HINT: You might reimplement it with virtual memory management.
/// HINT: What if [`TimeVal`] is splitted by two pages ?
pub fn sys_get_time(ts: *mut TimeVal, _tz: usize) -> isize {
    let token = current_user_token();
    let us = get_time_us();
    let time_val = TimeVal {
        sec: us / 1_000_000,
        usec: us % 1_000_000,
    };

    // 把 TimeVal 当作 16 个字节，按页切片写入用户空间
    let src = unsafe {
        core::slice::from_raw_parts(
            &time_val as *const TimeVal as *const u8,
            core::mem::size_of::<TimeVal>(),
        )
    };
    let mut written = 0;
    for dst in translated_byte_buffer(token, ts as *const u8, src.len()).iter_mut() {
        let n = dst.len().min(src.len() - written);
        dst[..n].copy_from_slice(&src[written..written + n]);
        written += n;
        if written == src.len() {
            break;
        }
    }
    0
}


/// TODO: Finish sys_trace to pass testcases
/// HINT: You might reimplement it with virtual memory management.
/// 检查 addr 所在页是否对用户可见，并且满足读/写要求
fn user_page_accessible(token: usize, addr: usize, need_write: bool) -> bool {
    let page_table = PageTable::from_token(token);
    match page_table.translate(VirtAddr::from(addr).floor()) {
        Some(pte) => {
            let f = pte.flags();
            pte.is_valid()
                && f.contains(PTEFlags::U)
                && if need_write {
                    f.contains(PTEFlags::W)
                } else {
                    f.contains(PTEFlags::R)
                }
        }
        None => false,
    }
}

pub fn sys_trace(trace_request: usize, id: usize, data: usize) -> isize {
    let token = crate::task::current_user_token();
    match trace_request {
        0 => {
            if !user_page_accessible(token, id, false) {
                return -1;
            }
            match translated_byte_buffer(token, id as *const u8, 1).first() {
                Some(slice) if !slice.is_empty() => slice[0] as isize,
                _ => -1,
            }
        }
        1 => {
            if !user_page_accessible(token, id, true) {
                return -1;
            }
            match translated_byte_buffer(token, id as *const u8, 1).first_mut() {
                Some(slice) if !slice.is_empty() => {
                    slice[0] = data as u8;
                    0
                }
                _ => -1,
            }
        }
        2 => get_syscall_count(id),
        _ => -1,
    }
}


// YOUR JOB: Implement mmap.
pub fn sys_mmap(start: usize, len: usize, prot: usize) -> isize {
    crate::task::mmap(start, len, prot)
}
// YOUR JOB: Implement munmap.
pub fn sys_munmap(start: usize, len: usize) -> isize {
    crate::task::munmap(start, len)
}

/// change data segment size
pub fn sys_sbrk(size: i32) -> isize {
    trace!("kernel: sys_sbrk");
    if let Some(old_brk) = change_program_brk(size) {
        old_brk as isize
    } else {
        -1
    }
}
