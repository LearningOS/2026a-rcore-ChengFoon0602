//! Task management implementation
//!
//! Everything about task management, like starting and switching tasks is
//! implemented here.
//!
//! A single global instance of [`TaskManager`] called `TASK_MANAGER` controls
//! all the tasks in the operating system.
//!
//! Be careful when you see `__switch` ASM function in `switch.S`. Control flow around this function
//! might not be what you expect.

mod context;
mod switch;
#[allow(clippy::module_inception)]
mod task;

use crate::config::{MAX_SYSCALL_NUM, PAGE_SIZE};
use crate::mm::{MapPermission, VirtAddr, VirtPageNum};   // 新增
use crate::loader::{get_app_data, get_num_app};
use crate::sync::UPSafeCell;
use crate::trap::TrapContext;
use alloc::vec;                                  // 新增，为了 vec! 宏
use alloc::vec::Vec;
use lazy_static::*;
use switch::__switch;
pub use task::{TaskControlBlock, TaskStatus};

pub use context::TaskContext;

/// The task manager, where all the tasks are managed.
///
/// Functions implemented on `TaskManager` deals with all task state transitions
/// and task context switching. For convenience, you can find wrappers around it
/// in the module level.
///
/// Most of `TaskManager` are hidden behind the field `inner`, to defer
/// borrowing checks to runtime. You can see examples on how to use `inner` in
/// existing functions on `TaskManager`.
pub struct TaskManager {
    /// total number of tasks
    num_app: usize,
    /// use inner value to get mutable access
    inner: UPSafeCell<TaskManagerInner>,
}

/// The task manager inner in 'UPSafeCell'
struct TaskManagerInner {
    /// task list
    tasks: Vec<TaskControlBlock>,
    /// id of current `Running` task
    current_task: usize,
     /// 每个任务对每个 syscall 的调用次数
    syscall_cnt: Vec<[u32; MAX_SYSCALL_NUM]>,    // 新增
}

lazy_static! {
    /// a `TaskManager` global instance through lazy_static!
    pub static ref TASK_MANAGER: TaskManager = {
        println!("init TASK_MANAGER");
        let num_app = get_num_app();
        println!("num_app = {}", num_app);
        let mut tasks: Vec<TaskControlBlock> = Vec::new();
        for i in 0..num_app {
            tasks.push(TaskControlBlock::new(get_app_data(i), i));
        }
        TaskManager {
            num_app,
            inner: unsafe {
                UPSafeCell::new(TaskManagerInner {
                    tasks,
                    current_task: 0,
                    syscall_cnt: vec![[0; MAX_SYSCALL_NUM]; num_app],   // 新增
                })
            },
        }
    };
}

impl TaskManager {
    /// Run the first task in task list.
    ///
    /// Generally, the first task in task list is an idle task (we call it zero process later).
    /// But in ch4, we load apps statically, so the first task is a real app.
    fn run_first_task(&self) -> ! {
        let mut inner = self.inner.exclusive_access();
        let next_task = &mut inner.tasks[0];
        next_task.task_status = TaskStatus::Running;
        let next_task_cx_ptr = &next_task.task_cx as *const TaskContext;
        drop(inner);
        let mut _unused = TaskContext::zero_init();
        // before this, we should drop local variables that must be dropped manually
        unsafe {
            __switch(&mut _unused as *mut _, next_task_cx_ptr);
        }
        panic!("unreachable in run_first_task!");
    }

    /// Change the status of current `Running` task into `Ready`.
    fn mark_current_suspended(&self) {
        let mut inner = self.inner.exclusive_access();
        let cur = inner.current_task;
        inner.tasks[cur].task_status = TaskStatus::Ready;
    }

    /// Change the status of current `Running` task into `Exited`.
    fn mark_current_exited(&self) {
        let mut inner = self.inner.exclusive_access();
        let cur = inner.current_task;
        inner.tasks[cur].task_status = TaskStatus::Exited;
    }

    /// Find next task to run and return task id.
    ///
    /// In this case, we only return the first `Ready` task in task list.
    fn find_next_task(&self) -> Option<usize> {
        let inner = self.inner.exclusive_access();
        let current = inner.current_task;
        (current + 1..current + self.num_app + 1)
            .map(|id| id % self.num_app)
            .find(|id| inner.tasks[*id].task_status == TaskStatus::Ready)
    }

    /// Get the current 'Running' task's token.
    fn get_current_token(&self) -> usize {
        let inner = self.inner.exclusive_access();
        inner.tasks[inner.current_task].get_user_token()
    }

    /// Get the current 'Running' task's trap contexts.
    fn get_current_trap_cx(&self) -> &'static mut TrapContext {
        let inner = self.inner.exclusive_access();
        inner.tasks[inner.current_task].get_trap_cx()
    }

    /// Change the current 'Running' task's program break
    pub fn change_current_program_brk(&self, size: i32) -> Option<usize> {
        let mut inner = self.inner.exclusive_access();
        let cur = inner.current_task;
        inner.tasks[cur].change_program_brk(size)
    }

    /// Switch current `Running` task to the task we have found,
    /// or there is no `Ready` task and we can exit with all applications completed
    fn run_next_task(&self) {
        if let Some(next) = self.find_next_task() {
            let mut inner = self.inner.exclusive_access();
            let current = inner.current_task;
            inner.tasks[next].task_status = TaskStatus::Running;
            inner.current_task = next;
            let current_task_cx_ptr = &mut inner.tasks[current].task_cx as *mut TaskContext;
            let next_task_cx_ptr = &inner.tasks[next].task_cx as *const TaskContext;
            drop(inner);
            // before this, we should drop local variables that must be dropped manually
            unsafe {
                __switch(current_task_cx_ptr, next_task_cx_ptr);
            }
            // go back to user mode
        } else {
            panic!("All applications completed!");
        }
    }
    /// 匿名映射：把 [start, start+len) 映射到新分配的物理页
    pub fn mmap(&self, start: usize, len: usize, prot: usize) -> isize {
        if start % PAGE_SIZE != 0 || prot & !0x7 != 0 || prot & 0x7 == 0 {
            return -1;
        }
        let mut inner = self.inner.exclusive_access();
        let cur = inner.current_task;
        let task = &mut inner.tasks[cur];

        let start_vpn = start / PAGE_SIZE;
        let end_vpn = (start + len + PAGE_SIZE - 1) / PAGE_SIZE;

        // 区间内不能已有映射
        for i in start_vpn..end_vpn {
            if let Some(pte) = task.memory_set.translate(VirtPageNum(i)) {
                if pte.is_valid() {
                    return -1;
                }
            }
        }

        if end_vpn > start_vpn {
            let mut perm = MapPermission::U;
            if prot & 0b001 != 0 {
                perm |= MapPermission::R;
            }
            if prot & 0b010 != 0 {
                perm |= MapPermission::W;
            }
            if prot & 0b100 != 0 {
                perm |= MapPermission::X;
            }
            task.memory_set
                .insert_framed_area(VirtAddr::from(start), VirtAddr::from(start + len), perm);
        }
        0
    }

    /// 解除 [start, start+len) 的映射，要求区间内每页都已映射
    pub fn munmap(&self, start: usize, len: usize) -> isize {
        if start % PAGE_SIZE != 0 {
            return -1;
        }
        let mut inner = self.inner.exclusive_access();
        let cur = inner.current_task;
        let task = &mut inner.tasks[cur];

        let start_vpn = start / PAGE_SIZE;
        let end_vpn = (start + len + PAGE_SIZE - 1) / PAGE_SIZE;

        for i in start_vpn..end_vpn {
            match task.memory_set.translate(VirtPageNum(i)) {
                Some(pte) if pte.is_valid() => {}
                _ => return -1,
            }
        }
        task.memory_set
            .unmap_pages(VirtPageNum(start_vpn), VirtPageNum(end_vpn));
        0
    }
}

/// Run the first task in task list.
pub fn run_first_task() {
    TASK_MANAGER.run_first_task();
}

/// Switch current `Running` task to the task we have found,
/// or there is no `Ready` task and we can exit with all applications completed
fn run_next_task() {
    TASK_MANAGER.run_next_task();
}

/// Change the status of current `Running` task into `Ready`.
fn mark_current_suspended() {
    TASK_MANAGER.mark_current_suspended();
}

/// Change the status of current `Running` task into `Exited`.
fn mark_current_exited() {
    TASK_MANAGER.mark_current_exited();
}

/// Suspend the current 'Running' task and run the next task in task list.
pub fn suspend_current_and_run_next() {
    mark_current_suspended();
    run_next_task();
}

/// Exit the current 'Running' task and run the next task in task list.
pub fn exit_current_and_run_next() {
    mark_current_exited();
    run_next_task();
}

/// Get the current 'Running' task's token.
pub fn current_user_token() -> usize {
    TASK_MANAGER.get_current_token()
}

/// Get the current 'Running' task's trap contexts.
pub fn current_trap_cx() -> &'static mut TrapContext {
    TASK_MANAGER.get_current_trap_cx()
}

/// Change the current 'Running' task's program break
pub fn change_program_brk(size: i32) -> Option<usize> {
    TASK_MANAGER.change_current_program_brk(size)
}

/// 记录一次系统调用。必须在 `syscall()` 分发之前调用，
/// 这样 sys_trace 查自己（410）时，本次调用也已经算进去了。
pub fn inc_syscall_count(syscall_id: usize) {
    if syscall_id >= MAX_SYSCALL_NUM {
        return;
    }
    let mut inner = TASK_MANAGER.inner.exclusive_access();
    let cur = inner.current_task;
    inner.syscall_cnt[cur][syscall_id] += 1;
}

/// 查询当前任务对 `syscall_id` 的调用次数
pub fn get_syscall_count(syscall_id: usize) -> isize {
    if syscall_id >= MAX_SYSCALL_NUM {
        return 0;
    }
    let inner = TASK_MANAGER.inner.exclusive_access();
    let cur = inner.current_task;
    inner.syscall_cnt[cur][syscall_id] as isize
}

/// 当前任务的匿名映射
pub fn mmap(start: usize, len: usize, prot: usize) -> isize {
    TASK_MANAGER.mmap(start, len, prot)
}

/// 当前任务的解除映射
pub fn munmap(start: usize, len: usize) -> isize {
    TASK_MANAGER.munmap(start, len)
}


