# 实验五：并发与同步（ch8）

> 分支：`ch8`。按指导书 `chapter8/5exercise.rst`：本章只需在 ch8 框架上实现死锁检测（并补 `sys_get_time`），不要求合并 ch4–ch6 的代码改动。

## 1. 实验内容

| 项 | 说明 |
|---|---|
| `sys_enable_deadlock_detect` (ID 469) | 设置当前进程的死锁检测开关：`1` 开启、`0` 关闭、其它参数返回 -1 |
| 死锁检测 | 开启后 `mutex_lock` / `semaphore_down` 在获取资源前做安全性检查；若状态不安全，撤销本次请求并返回 `-0xDEAD`（-57005） |
| 阻塞/唤醒时的记录一致性 | 在 `mutex_unlock` / `semaphore_up` 的唤醒处转移 allocation、清除被唤醒线程的 need |
| `sys_get_time` (ID 169) | 按指导书例外补回；`TimeVal` 结构跨页时也能正确写入用户态 |

**功能总结（200 字以内）**：本章在 ch8 线程/进程框架上实现死锁检测：新增 `sys_enable_deadlock_detect`(469) 设置进程级开关；每线程记录当前持有的互斥锁/信号量（`*_alloc`）以及正在等待的那个请求（`*_need`）。`mutex_lock` / `semaphore_down` 在真正获取前，分别以互斥锁容量 1、信号量 `count.max(0)` 作为 Available[j]，由各线程的 alloc/need 构造 Allocation/Need 矩阵，执行银行家安全性检查；若不存在能让所有线程依次完成并释放资源的序列，则清除请求并返回 `-0xDEAD`，否则放行。`unlock`/`up` 唤醒等待者时同步转移分配记录，避免唤醒窗口的误判。另按本章要求补回 `sys_get_time`。

**完成用时**：约 40 分钟（2026-12-24 19:20–19:58，环境与 GitHub 提交前已完成；含读模板/测例核对，不含已就绪的 Docker 环境准备）。

## 2. 实验环境

- Docker 容器 `rcore-container-qemu8`，镜像内 QEMU 8.2.2，与评测环境一致
- Rust `nightly-2024-05-02`，target `riscv64gc-unknown-none-elf`
- 分支 `ch8`；`reports/lab1.md`–`lab4.md` 自上一章带入，本报告为 `reports/lab5.md`

## 3. 设计

### 3.1 资源的抽象：资源种类 m 与线程行 n

**锁与信号量都按「每进程一份、每线程一份分配」建模**：

- 资源种类 m：`ProcessControlBlockInner.mutex_list.len()`（或 `semaphore_list.len()`）。每个槽位是一个资源类型，互斥锁容量恒为 1，信号量容量来自 `Semaphore` 的创建值（可用量直接取当前 `count`）。
- 线程行 n：`tasks.len()`。`tasks` 是 `Vec<Option<Arc<TaskControlBlock>>>`，下标就是 tid；已退出/已回收的槽位为 `None`，该行在矩阵里保持全 0，自然会在 Finish 阶段归结。
- 每个线程的分配/需求记录放在 `TaskControlBlockInner` 中（因为持有与等待是线程粒度的）：
  - `mutex_alloc: Vec<usize>`：每获得一把锁 push 一次锁 id，释放时移除一项（同一把锁可重入时按次数计，正常情况下为 0/1）；
  - `mutex_need: Option<usize>`：该线程当前唯一正在请求的锁 id；
  - `sem_alloc: Vec<usize>`：每 `down` 成功一个许可 push 一次 sem id，允许重复（同一信号量可持有多个许可）；
  - `sem_need: Option<usize>`：当前唯一正在请求的信号量 id。
- 开关放在 `ProcessControlBlockInner.deadlock_detect: bool`；`new()` 与 `fork()` 都初始化为 `false`。mutex 与 semaphore **分开检测**（符合指导书「无需考虑二者混合死锁」的简化）。

为什么每线程只需要一个 `*_need`：线程在同步原语中一次只会在一个队列上阻塞，`down()`/`lock()` 返回后才会发出下一个请求；因此当前请求就是它的「Need」，而线程已持有的资源就是「Allocation」。

### 3.2 银行家式安全性检查

按指导书：银行家算法检查是否存在一个线程完成序列，使每个线程的当前需求都能被满足，完成后释放它占有的全部资源，最终所有线程都 Finish（安全）；否则不安全，说明当前请求会导向死锁。

- **Available**：
  - 互斥锁：`available[j] = 1.saturating_sub(持有 mutex j 的线程数)`，容量 1；
  - 信号量：`available[j] = sem_j.count.max(0)`（`count` 为负表示有等待者透支，按 0 计）。
- **Allocation[i][j]**：线程 i 的 `*_alloc` 中资源 id 为 j 的出现次数。
- **Need[i][j]**：线程 i 的 `*_need == Some(j)` 时置 1，否则 0。
- 安全性判定：`Work = Available`，反复找满足 `Finish[i] == false` 且对所有 j 有 `Need[i][j] <= Work[j]` 的线程 i；找到则 `Work[j] += Allocation[i][j]`、`Finish[i] = true`；无法再推进时，所有 Finish 为 true 即安全。

> 关键点：请求到达时 `*_need` 已置好，**请求本身还未记入 allocation**。因此不安全判定的语义是「当前状态 + 这条待满足请求」没有安全完成序列，例如单线程重复 lock 自己已持有的互斥锁（`ch8_deadlock_mutex1`）：Available=0，Need=1，无任何线程可完成 → 不安全 → `-0xDEAD`；而经典的两线程互锁环，在环闭合的最后一个 `lock/down` 前检查时会判不安全并拒绝该请求。

### 3.3 分配记录的维护与唤醒窗口

- **`mutex_lock` / `semaphore_down`**：先把当前线程的 `*_need` 置为请求 id；若进程开启了检测，则调用 `mutex_deadlock_check()` / `semaphore_deadlock_check()`；不安全就把 `need` 清回 `None` 并返回 `-0xDEAD`；安全才调用实际 `mutex.lock()` / `sem.down()`。
- **立即成功路径**：`lock()`/`down()` 直接返回后，`*_need` 仍为 `Some(id)`，此时把它清 `None` 并向 `*_alloc` push 一项。
- **阻塞-唤醒路径**：线程在 `MutexBlocking::lock` / `Semaphore::down` 阻塞时不持有新资源；唤醒它的 `unlock` / `up` 在把线程挂回就绪队列时**同步完成持有权转移**：原线程 `*_alloc` 移除一个 id，被唤醒线程 `*_alloc` 增加一个 id 且 `*_need = None`。因此等被唤醒线程恢复执行、`lock()`/`down()` 返回时，`*_need` 已经为 `None`，不会重复登记。
- 这样设计的原因：`MutexBlocking::unlock` 在有等待者时保持 `locked = true` 直接把锁交给等待者（所有权移交，不置回 false）；`Semaphore::up` 在 `count <= 0` 时 `count += 1` 唤醒一个等待者。若等被唤醒线程恢复后才更新 allocation，则从 `unlock/up` 到被调度之间，检测逻辑会看到「可用量 +1 而持有量没增加」的窗口：在 `ch8_deadlock_sem2` 中多个线程被同时唤醒后，可能把已被承诺出去的许可误算为 Available，进而把合法状态误判为不安全（或反之漏判）。

- 互斥锁与信号量分别在 `Mutex` trait 增加一个带默认实现的只读方法 `peek_woken(&self) -> Option<Arc<TaskControlBlock>>`（`MutexSpin` 返回 `None`；`MutexBlocking` 返回 `wait_queue.front().cloned()`），这样 `sys_mutex_unlock` 能在调用 `unlock()` 前知道将被唤醒的是谁；信号量则通过 `SemaphoreInner` 的 pub 字段 `count`、`wait_queue` 预取队首，再调 `up()`。
- `sys_semaphore_down` 返回后通过 `if task.need == Some(sem_id)` 区分「立即成功」（需要登记）与「睡眠后被唤醒」（已由 up 登记）两种路径，避免同一许可被记两次。

### 3.4 `sys_get_time`：虚存下处理 `TimeVal` 跨页

ch8 的每个进程有自己的 `MemorySet`，当前线程的用户地址需要经当前任务所属进程的页表转换。用 `current_user_token()` 取得 token，再用 `translated_byte_buffer(token, ts as *const u8, 16)` 拿到按页切分的若干可写切片，把本地 `TimeVal { sec, usec }` 逐字节拷进去：16 字节若横跨两页，切片会被分成两段，逐段按剩余长度拷贝即可。最后返回 0。

### 3.5 与前章节的关系

按指导书，本章框架在进程/线程、资源管理、文件系统、管道等方面已完整，**不要求合并 ch4–ch6 的实验内容**。因此只保留并补回 `sys_get_time`；`sys_mmap`/`sys_munmap`/`sys_spawn`/`sys_set_priority` 仍保持模板占位，`sys_thread_create`、`sys_waittid`、`sys_fork`、`sys_exec`、`sys_waitpid`、`sys_pipe` 等已由 ch8 模板实现。这是 ch8 与前几章迁移量差别最大的地方：**不迁移反而是要求**。

## 4. 关键实现

### 4.1 线程/进程记录字段

```rust
// os/src/task/task.rs
pub struct TaskControlBlockInner {
    // ...原有字段...
    pub mutex_alloc: Vec<usize>,
    pub mutex_need: Option<usize>,
    pub sem_alloc: Vec<usize>,
    pub sem_need: Option<usize>,
}

// 在 TaskControlBlock::new 的初始化中补：
mutex_alloc: Vec::new(),
mutex_need: None,
sem_alloc: Vec::new(),
sem_need: None,
```

```rust
// os/src/task/process.rs
pub struct ProcessControlBlockInner {
    // ...原有字段...
    pub deadlock_detect: bool,
}
// ProcessControlBlock::new 与 fork 的两个初始化字面量都加：deadlock_detect: false,
```

### 4.2 安全性检查

```rust
fn bankers_is_safe(
    available: Vec<usize>,
    allocation: Vec<Vec<usize>>,
    need: Vec<Vec<usize>>,
) -> bool {
    let n = allocation.len();
    if n == 0 || available.is_empty() {
        return true;
    }
    let m = available.len();
    let mut work = available;
    let mut finish = vec![false; n];
    let mut changed = true;
    while changed {
        changed = false;
        for i in 0..n {
            if finish[i] {
                continue;
            }
            if (0..m).all(|j| need[i][j] <= work[j]) {
                for j in 0..m {
                    work[j] += allocation[i][j];
                }
                finish[i] = true;
                changed = true;
            }
        }
    }
    finish.iter().all(|&f| f)
}

impl ProcessControlBlock {
    /// mutex 版本：容量固定为 1，Available[j] = 1 - 持有数
    pub fn mutex_deadlock_check(&self) -> bool {
        let inner = self.inner_exclusive_access();
        let m = inner.mutex_list.len();
        let n = inner.tasks.len();
        if m == 0 || n == 0 {
            return true;
        }
        let mut allocation = vec![vec![0usize; m]; n];
        let mut need = vec![vec![0usize; m]; n];
        let mut held = vec![0usize; m];
        for (i, task_opt) in inner.tasks.iter().enumerate() {
            if let Some(task) = task_opt {
                let task_inner = task.inner_exclusive_access();
                for &mid in task_inner.mutex_alloc.iter() {
                    if mid < m {
                        allocation[i][mid] += 1;
                        held[mid] += 1;
                    }
                }
                if let Some(mid) = task_inner.mutex_need {
                    if mid < m {
                        need[i][mid] = 1;
                    }
                }
            }
        }
        let available: Vec<usize> = (0..m)
            .map(|j| 1usize.saturating_sub(held[j]))
            .collect();
        bankers_is_safe(available, allocation, need)
    }

    /// semaphore 版本：Available[j] = 当前 count.max(0)
    pub fn semaphore_deadlock_check(&self) -> bool {
        let inner = self.inner_exclusive_access();
        let m = inner.semaphore_list.len();
        let n = inner.tasks.len();
        if m == 0 || n == 0 {
            return true;
        }
        let mut allocation = vec![vec![0usize; m]; n];
        let mut need = vec![vec![0usize; m]; n];
        let mut available = vec![0usize; m];
        for (j, sem_opt) in inner.semaphore_list.iter().enumerate() {
            if let Some(sem) = sem_opt {
                let sem_inner = sem.inner.exclusive_access();
                if sem_inner.count > 0 {
                    available[j] = sem_inner.count as usize;
                }
            }
        }
        for (i, task_opt) in inner.tasks.iter().enumerate() {
            if let Some(task) = task_opt {
                let task_inner = task.inner_exclusive_access();
                for &sid in task_inner.sem_alloc.iter() {
                    if sid < m {
                        allocation[i][sid] += 1;
                    }
                }
                if let Some(sid) = task_inner.sem_need {
                    if sid < m {
                        need[i][sid] = 1;
                    }
                }
            }
        }
        bankers_is_safe(available, allocation, need)
    }
}
```

### 4.3 互斥锁 / 信号量 syscall 的记录维护（以 lock、unlock 与 down、up 为例）

```rust
// Mutex trait 增加默认方法（MutexBlocking 返回 wait_queue.front().cloned()）
pub trait Mutex: Sync + Send {
    fn lock(&self);
    fn unlock(&self);
    fn peek_woken(&self) -> Option<Arc<TaskControlBlock>> {
        None
    }
}
```

```rust
// sys_mutex_lock（节选）
let task = current_task().unwrap();
{
    let mut task_inner = task.inner_exclusive_access();
    task_inner.mutex_need = Some(mutex_id);
}
let enabled = process.inner_exclusive_access().deadlock_detect;
if enabled && !process.mutex_deadlock_check() {
    task.inner_exclusive_access().mutex_need = None;
    return -0xDEAD;
}
mutex.lock();
{
    let mut task_inner = task.inner_exclusive_access();
    if task_inner.mutex_need == Some(mutex_id) {
        task_inner.mutex_need = None;
        task_inner.mutex_alloc.push(mutex_id);
    }
}
0
```

```rust
// sys_mutex_unlock（节选）：先 peek 将被唤醒的线程，再 unlock，最后转移分配
let woken = mutex.peek_woken();
mutex.unlock();
if let Some(task) = current_task() {
    let mut task_inner = task.inner_exclusive_access();
    remove_one_alloc(&mut task_inner.mutex_alloc, mutex_id);
}
if let Some(woken_task) = woken {
    let mut woken_inner = woken_task.inner_exclusive_access();
    woken_inner.mutex_alloc.push(mutex_id);
    woken_inner.mutex_need = None;
}
0
```

```rust
// sys_semaphore_down（节选）：先登记 need → 检查 → down → 仅立即成功路径登记 alloc
let task = current_task().unwrap();
{
    let mut task_inner = task.inner_exclusive_access();
    task_inner.sem_need = Some(sem_id);
}
let enabled = process.inner_exclusive_access().deadlock_detect;
if enabled && !process.semaphore_deadlock_check() {
    task.inner_exclusive_access().sem_need = None;
    return -0xDEAD;
}
sem.down();
{
    let mut task_inner = task.inner_exclusive_access();
    if task_inner.sem_need == Some(sem_id) {
        task_inner.sem_need = None;
        task_inner.sem_alloc.push(sem_id);
    }
}
0
```

```rust
// sys_semaphore_up（节选）：预取将被唤醒的队首，up 后做反向转移
let woken = {
    let sem_inner = sem.inner.exclusive_access();
    if sem_inner.count < 0 && !sem_inner.wait_queue.is_empty() {
        sem_inner.wait_queue.front().cloned()
    } else {
        None
    }
};
sem.up();
if let Some(task) = current_task() {
    let mut task_inner = task.inner_exclusive_access();
    remove_one_alloc(&mut task_inner.sem_alloc, sem_id);
}
if let Some(woken_task) = woken {
    let mut woken_inner = woken_task.inner_exclusive_access();
    woken_inner.sem_alloc.push(sem_id);
    woken_inner.sem_need = None;
}
0
```

### 4.4 `sys_enable_deadlock_detect` 与 `sys_get_time`

```rust
pub fn sys_enable_deadlock_detect(enabled: usize) -> isize {
    trace!("kernel: sys_enable_deadlock_detect");
    let process = current_process();
    let mut process_inner = process.inner_exclusive_access();
    match enabled {
        0 => process_inner.deadlock_detect = false,
        1 => process_inner.deadlock_detect = true,
        _ => return -1,
    }
    0
}
```

```rust
pub fn sys_get_time(ts: *mut TimeVal, _tz: usize) -> isize {
    let token = current_user_token();
    let us = get_time_us();
    let time_val = TimeVal {
        sec: us / 1_000_000,
        usec: us % 1_000_000,
    };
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
```

## 5. 测试结果

本地评测（`export CARGO_NET_OFFLINE=true; make -C ci-user test CHAPTER=8`）输出摘要：

```
Test passed1602446451: 25/25
make restore
make[1]: Entering directory '/mnt/ci-user'
Restoring original files from temp-* dirs
make[1]: Leaving directory '/mnt/ci-user'
Report for lab1 found.
Report for lab2 found.
Report for lab3 found.
Report for lab4 found.
Report for lab5 needed. Add your report to reports/lab5.pdf or reports/lab5.md
make: *** [Makefile:121: test] Error 1
```

`Error 1` 只因为本报告尚未放进仓库时的报告存在性检查；测试部分 25/25 已全部通过。

三个新功能测例的通过标志（`rCore-Tutorial-Test` 源码）：

| 测例 | 期望输出 | 说明 |
|---|---|---|
| `ch8_deadlock_mutex1` | `deadlock test mutex 1 OK!` | 单线程连续两次 `mutex_lock(mid)`，第二次必须得到 `-0xDEAD`，随后 `mutex_unlock` 正常 |
| `ch8_deadlock_sem1` | `deadlock test semaphore 1 OK!` | 3 线程各占部分信号量后形成环形等待，至少一个线程 `down` 拿到 `-0xDEAD` 并退出，主线程断言 `failed > 0` |
| `ch8_deadlock_sem2` | `deadlock test semaphore 2 OK!` | 4 线程、2 种资源各 2 份，有释放者但无环，所有子线程退出码 0、主线程断言 `failed == 0` |

此外 `ch8_usertest` 打包的前章基础测例（ch2b 基础/异常、ch3b yield、ch5b exit/fork、ch6b filetest_simple、ch7b pipetest）以及 `ch8b_mpsc_sem`、`ch8b_phil_din_mutex`、`ch8b_race_adder_mutex_spin`、`ch8b_sync_sem`、`ch8b_test_condvar`、`ch8b_threads`、`ch8b_threads_arg` 全部通过；`ch8b_phil_din_mutex` 等未开启检测的测例在 `deadlock_detect=false` 下行为与模板一致。

判分侧 `ci-user` 的 25/25 还包括对 `FAIL`/`failed` 等负向字符串的“不能出现”检查（见 checker 的 `[...] []` 匹配规则）；`make restore` 表示 checker 已还原临时文件、正常退出检查阶段。

## 6. 遇到的问题

1. **本章不需要也不能整段迁移前章代码**：习惯性想执行 `cherry-pick` 或搬 `spawn/mmap` 时，对照 Guide 才发现 ch8 明确写着「不要求合并之前实验内容（除 `sys_get_time` 以外）」。ch8 的 PCB/TCB 是进程-线程两级的新架构，硬搬会破坏 `tasks`、`fd_table`、资源分配器等；因此只补 `sys_get_time`，其余占位保持原样。
2. **信号量唤醒窗口的误判**：最初若只在 `sys_semaphore_down` 返回后登记分配，`up` 唤醒等待者到等待者被调度之间，`sem.count` 已经增加但 `sem_alloc` 未记，`ch8_deadlock_sem2` 会把已承诺的许可当作可用资源，造成安全性判断波动（这也是第 3.3 节必须把转移放在 `unlock`/`up` 处的原因）。`MutexBlocking::unlock` 同样有所有权移交语义，因此互斥锁也照此处理。
3. **重复登记**：`semaphore_down` 在「立即成功」和「阻塞后被唤醒」两条路径都返回 0，必须用 `sem_need == Some(sem_id)` 区分是否已在 `up` 处登记过，否则分配计数会翻倍，直接导致后续判断出错。
4. **`#![deny(missing_docs)]` 与 `#![deny(warnings)]`**：所有新增 `pub` 字段、方法（如 `ProcessControlBlock::mutex_deadlock_check`）都必须有 `///` 文档注释；辅助函数 `remove_one_alloc`、`bankers_is_safe` 保持私有，避免触发 missing_docs。

## 7. 问答题

### 7.1 主线程（0 号线程）退出时，需要回收的资源有哪些？其他线程的 TCB 可能在哪些位置被引用，分别是否需要回收，为什么？

**（一）需要回收的资源**

主线程 tid=0 调用 `exit_current_and_run_next` 时表示整个进程结束。按 ch8 `task/mod.rs` 的退出路径，需要处理（并已处理）的资源有：

1. **各线程的 `TaskUserRes`**（`res: Option<TaskUserRes>`）：包含线程自己的 tid、用户栈映射与 trap context 映射。对 `process_inner.tasks` 中每个未回收线程执行 `task_inner.res.take()` 收集到 `recycle_res`，释放哈希锁后统一 drop；`TaskUserRes::drop` 依次 `dealloc_tid()`（归还 `RecycleAllocator` 的 tid 位图）与 `dealloc_user_res()`（从 `memory_set` 的 `areas` 中移除该线程的用户栈与 trap_cx 两个 `MapArea`）。**必须先 dealloc user res 再回收整个地址空间**，否则同一页会被释放两次或找不到对应区域。
2. **进程地址空间**：`process_inner.memory_set.recycle_data_pages()` 清空所有 `MapArea`，`MapArea` 中的 `data_frames: BTreeMap<VPN, FrameTracker>` drop 后调用 `frame_dealloc` 把所有用户页帧还给物理页帧分配器（包括 ELF 的 code/data、用户栈、trap context、堆及所有线程映射）。
3. **所有线程的内核栈**：每个 `TaskControlBlock` 持有 `kstack: KernelStack`；`KernelStack::drop` 会从 `KERNEL_SPACE` 卸载对应的内核栈映射并把 kstack id 归还 `KSTACK_ALLOCATOR`。它随 TCB 的 `Arc` 引用归零而回收（当前 tid=0 的内核栈因 `stop_task` 延迟回收，见下文）。
4. **tids 与 `task_res_allocator`**：所有线程的 tid 由 `TaskUserRes::drop` 归还 `RecycleAllocator`；进程自己的 `task_res_allocator` 随 PCB 一起释放。
5. **其他线程的 TCB 与任务队列/定时器引用**：对每个 tasks 里的线程调用 `remove_inactive_task`，即 `remove_task`（从就绪队列删除）与 `remove_timer`（从全局 TIMERS 堆删除），随后 `process_inner.tasks.clear()` 丢弃进程持有的所有 `Arc<TCB>`。
6. **文件描述符表**：`fd_table.clear()`，释放每个 `Option<Arc<dyn File>>` 的引用；普通文件关闭、管道端引用计数减一，管道缓冲区等资源随之释放。
7. **信号量与互斥锁等同步资源对象**：`mutex_list` / `semaphore_list` / `condvar_list` 随 `ProcessControlBlock` 的 inner 最终 drop；释放对象内部等待队列中的 `Arc<TCB>` 引用（见下一部分）。
8. **进程 PID 与进程表**：`remove_from_pid2process(pid)` 从全局 `PID2PCB` 移除，打断「PCB → pid → PCB」的循环强引用；`PidHandle::drop` 归还将 pid 号给 `PID_ALLOCATOR`。
9. **子进程**：遍历 `process_inner.children` 将每个子进程的 `parent` 改指向 `INITPROC` 并 push 到 `INITPROC` 的 children 中，然后 `process_inner.children.clear()`；这是父进程退出后孤儿的托管，不是回收子进程本身。
10. **进程状态与 PCB 本身**：标记 `process_inner.is_zombie = true`、记录 `exit_code`；PCB 还需留给父进程 `waitpid` 读取退出码与回收，所以**此时不立刻彻底释放 PCB**，等父进程 `waitpid` 把 `children` 里的 `Arc<PCB>` 移除后才 drop。

**（二）其他线程的 TCB 可能在哪些位置被引用；哪些需要回收、为什么**

`TaskControlBlock` 在系统里以 `Arc<TaskControlBlock>` 形式被多处持有（全部已核对 ch8 源码）：

| 位置 | 是否需在主线程退出时清理 | 原因 |
|---|---|---|
| `ProcessControlBlockInner.tasks: Vec<Option<Arc<TCB>>>` | ✅ `tasks.clear()` | 进程的线程表是 TCB 的主持有者；不清则整个线程结构及 kstack 都不会析构 |
| `TASK_MANAGER.ready_queue: VecDeque<Arc<TCB>>`（`task/manager.rs`） | ✅ `remove_task(task)` | 其他 Ready/被 `suspend` 放回队列的线程若留在队列，调度器之后还会把它们取出来运行；此时其进程地址空间/内存已被回收、`process` 只剩 `Weak` 无法 upgrade，一运行就 panic。同时队列里的 `Arc` 也让 TCB 和 kstack 泄漏 |
| 全局 `TIMERS: BinaryHeap<TimerCondVar>` 中 `TimerCondVar.task: Arc<TCB>`（`task/timer.rs`） | ✅ `remove_timer(task)` | 正在 `sys_sleep` 的线程被挂在定时器堆里；不清除的话时钟中断到来时会 `wakeup_task` 一个属于已销毁进程的线程，导致调度已退出任务/panic，且 `Arc` 与 kstack 泄漏 |
| `MutexBlockingInner.wait_queue`、`SemaphoreInner.wait_queue`、`CondvarInner.wait_queue: VecDeque<Arc<TCB>>` | ❌ 不需要逐个删除，随进程对象销毁自然释放 | 这些同步对象存放在 `ProcessControlBlockInner` 的 `mutex_list`/`semaphore_list`/`condvar_list` 中，是进程私有资源（ch8 注释也说明无需考虑混合/跨进程）；当 PCB 的 inner 释放时，这些 list 与内部对象一起 drop，等待队列中的 `Arc<TCB>` 会被释放。对应线程的 `res` 已在前面的 `tasks` 循环里统一回收，因此不会导致用户态资源泄漏 |
| `TASK_MANAGER.stop_task: Option<Arc<TCB>>` | ⏸ 故意暂不回收 | `add_stopping_task(task)` 将刚退出的任务（tid=0 的当前任务）留一个引用，防止在上下文切换（`__switch`）尚未完全离开它的内核栈前就被析构复用，避免内核栈被提前释放/覆盖。等下一次有任务进入 stopping 状态（`add_stop` 直接覆盖）或调度结束时，前一个 `Arc` 才会 drop；这是有意的延迟回收，不属于泄漏 |
| `PROCESSOR.current: Option<Arc<TCB>>` | 主线程自身在退出时已被 `take_current_task()` 取走 | 它是正在运行的线程引用；`exit_current_and_run_next` 先 take 出当前任务并清空 `current`，所以不会残留。其它线程不可能同时是 current（单核、非抢占内核） |
| `TaskControlBlockInner.res: Option<TaskUserRes>` 内的 `process: Weak<PCB>`、TCB 的 `process: Weak<PCB>` | 不需要（不持有强引用） | 都是 `Weak`，避免「PCB 持有 tasks 强引用 + TCB 持有 PCB 强引用」的环；强引用方向只有 PCB → TCB |
| 系统调用栈上/函数局部变量中的 `Arc<TCB>` 克隆 | 函数返回即释放 | 生命周期局限于当前系统调用（如 `current_task().unwrap()` 的局部分支），自然释放 |

结论：真正需要主动撤销的「外部强引用」是 `ready_queue` 与 `TIMERS` 这两处全局结构（代码通过 `remove_inactive_task` 统一调用 `remove_task` + `remove_timer`）；进程内部的 `tasks` 清空即可；同步等待队列随进程资源析构；`stop_task` 是内核栈切换安全所需的延迟保留；`Weak` 不构成回收障碍。

### 7.2 对比 Mutex1 与 Mutex2：二者有什么区别？可能导致什么问题？

| 维度 | Mutex1 | Mutex2 |
|---|---|---|
| `lock` 结构 | `loop { ... }`：若 `locked` 则入队阻塞，被唤醒后**回到循环重新检查 `locked`**，只有抢到才 `break` 返回 | `if locked { 入队; block; } else { locked = true; }`：**没有循环**；被唤醒后直接从 `lock()` 返回，不再检查（隐含假设「唤醒即拿到锁」） |
| `unlock` 对 `locked` 的处理 | 先 `locked = false`，再若队列非空 `pop_front` 并 `add_task(waking)` | 若队列非空，**不置 `locked = false`**，`locked` 保持 `true`，只 `pop_front` + `add_task`；只有队列为空才置 `false` |
| 语义 | **释放后竞争（barging / optimistic）**：锁被真正释放，所有等待者及新来者重新竞争 | **所有权移交（ownership handoff）**：解锁者把锁直接交给队首等待者 |
| 等待队列公平性 | 被唤醒者可能在运行前被新来线程抢走锁，再次入队；可能饥饿、多次上下文切换 | 队首被唤醒后保证拿到锁（不会被新来者插队），近似 FIFO 公平 |

**各自的潜在问题**：

- **Mutex1**：因为 `unlock` 先将 `locked=false` 再唤醒，等待者被唤醒后到真正被调度运行之间，新来的线程（或另一个 CPU 上的线程）可以先一步看到 false 并拿到锁；被唤醒者恢复后在 `loop` 中发现 `locked=true`，只能重新入队阻塞。**正确的互斥性不受影响**（循环重新检查保证了这一点，而且对虚假唤醒也健壮），但存在：
  1. **不公平/饥饿**：若持续有新线程到达，队首等待者可能被无限插队；
  2. **性能损失**：每次被插队就多一次上下文切换/入队，「唤醒即跑」的预期被破坏。
- **Mutex2**：依赖两条强前提——「等待者只可能被本锁的 `unlock` 唤醒，且恰好唤醒一次」与「被唤醒者一定会被调度执行」。
  1. **非授予式唤醒会破坏互斥**：若出现虚假唤醒、信号打断、超时/取消、重复唤醒、或别处错误地 `wakeup_task` 了该线程，等待者从未重新检查 `locked`，会**没有持锁就进入临界区**，多个线程同时进入 → 违背互斥语义。相比之下 Mutex1 的 `loop` 会把这种非授予唤醒消化掉；
  2. **临界区外无法再验证**：若被唤醒线程在运行前被取消/退出，而 `unlock` 已把 `locked` 保持为 true，**锁永远无法释放**；
  3. **调度依赖**：`locked` 保持 true 期间任何新线程都无法获得锁（哪怕当前没有线程在临界区执行），若被唤醒者长期得不到调度，其它线程也被动阻塞。

**为什么本实验模板的 `MutexBlocking` 采用 Mutex2 风格仍是对的**：ch8 是单核、内核不可抢占、没有信号/虚假唤醒/线程取消的原型内核；`MutexBlocking` 的 `lock` 只有 `if`，`unlock` 走所有权移交，唤醒只来自对应 `unlock` 且被唤醒线程很快会被调度，因此互斥性成立且省去循环重检、避免插队。但在真实系统（多核、支持信号/超时/取消）中应使用 Mutex1 的循环重检结构（可再加上所有权移交的公平优化），或明确保证没有非授予唤醒。由于我实现死锁检测时要跟踪持有/等待状态，Mutex2 的移交语义还要求在 `unlock` 时同步把 allocation 转给被唤醒者，否则中间窗口的 `locked`/持有记录不一致。

## 8. 荣誉准则

1. 在完成本次实验的过程（含此前学习的过程）中，我曾分别与 **以下各位** 就（与本次实验相关的）以下方面做过交流，还在代码中对应的位置以注释形式记录了具体的交流对象及内容：

   *work Buddy*

2. 此外，我也参考了 **以下资料**，还在代码中对应的位置以注释形式记录了具体的参考来源及内容：

   *(https://rcore-os.cn/rCore-Tutorial-Book-v3/)*

3. 我独立完成了本次实验除以上方面之外的所有工作，包括代码与文档。

   我清楚地知道，从以上方面获得的信息在一定程度上降低了实验难度，可能会影响起评分。

4. 我从未使用过他人的代码，不管是原封不动地复制，还是经过了某些等价转换。

   我未曾也不会向他人（含此后各届同学）复制或公开我的实验代码，我有义务妥善保管好它们。

   我提交至本实验的评测系统的代码，均无意于破坏或妨碍任何计算机系统的正常运转。

   我清楚地知道，以上情况均为本课程纪律所禁止，若违反，对应的实验成绩将按“-100”分计。

---

## 9. 对本次实验的反馈（选填）

本章的框架重构（PCB/TCB 分离、线程与进程资源）很值得学习，死锁检测题目本身代码量不大但需要理解现有同步原语的唤醒语义。建议指导书在作业开头补充一句「ch8 只需实现死锁检测与 sys_get_time，不用迁移前章内容」更醒目；并在死锁检测的提示中强调「阻塞线程被唤醒时持有资源发生转移，跟踪结构要在唤醒处同步更新」，这正是 `ch8_deadlock_sem2` 容易随机失败的原因。另外问答 2 的两个 Mutex 对比很能考察所有权移交与条件循环的区别，建议保留。
